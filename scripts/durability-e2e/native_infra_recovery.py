"""Qualify the real CLI's infrastructure recovery against disposable broker history."""
import argparse
from copy import deepcopy
import json
import math
import os
import platform
from pathlib import Path

from native_recovery import process
from native_smoke import new_trial, write_json


SINGLE = "infra-lost-create-acknowledgement"
BATCH = "infra-batch-lost-create-acknowledgement"
FILTER = (
    "binary_id(af::it) & (test(=fleet::lifecycle_recovers_cross_client_with_cas_and_verified_retained_disk)"
    " | test(=fleet::lifecycle_recovers_batch_and_releases_only_the_owned_child)"
    " | test(=fleet::lifecycle_authenticates_original_vm608_receipts_after_upgrade))"
)
DIMENSIONS = ("instances", "vcpu", "ramGiB", "diskGiB")
ZERO = dict.fromkeys(DIMENSIONS, 0)


class InvalidHistory(ValueError):
    pass


class IncompleteHistory(InvalidHistory):
    pass


def require(condition, message):
    if not condition:
        raise InvalidHistory(message)


def identity(row):
    return row["node"], row["vmid"], row["name"]


def indexed(rows, field):
    result = {row[field]: row for row in rows}
    require(len(result) == len(rows), f"duplicate {field} in history")
    return result


def check_accounting(view):
    require(view["reserved"] == {
        key: sum(row["accounted"][key] for row in view["allocations"]) for key in DIMENSIONS
    }, "pool reservation does not equal child accounting")
    require(view["cluster_workers"] == 0 and not view["authority"]["cluster_enrollment"],
            "physical capacity acquired enrollment authority")


def verify_history(history):
    before = history["before_release"]
    after = history["released"]
    pending = history["pending"]
    for view in (pending, before, after):
        check_accounting(view)

    held = indexed(pending["allocations"], "allocation_id")
    old = indexed(before["allocations"], "allocation_id")
    new = indexed(after["allocations"], "allocation_id")
    require(held.keys() == old.keys() == new.keys(), "allocation identities moved during recovery")
    creates = indexed(history["provider_create_effects"], "task")
    indexed(history["provider_create_effects"], "vmid")
    planned = pending["consent"]["effect"]
    if history["case"] == BATCH:
        children = planned["children"]
        require(len(children) == 3 and len(creates) == 2, "batch create effect count differs")
        chosen, uncertain, refused = [entry["allocation_id"] for entry in children]
        phases = ["allocated", "needs_review", "refused"]
        require([old[row["allocation_id"]]["phase"] for row in children] == phases,
                "batch did not produce the three expected settlement outcomes")
        require(set(creates) == {children[0]["broker_key"], children[1]["broker_key"]},
                "batch provider effects differ from the attempted children")
        require(planned["total"] == pending["reserved"], "whole batch was not reserved at create")
        require(held[chosen]["vm"] == old[chosen]["vm"]
                and held[chosen]["phase"] == "allocated"
                and all(held[child]["vm"] is None and held[child]["phase"] == "create_pending"
                        for child in (uncertain, refused)),
                "pending batch exposed an unconfirmed VM identity")
        require(old[uncertain]["accounted"] == planned["per_instance"]
                and old[refused]["accounted"] == ZERO, "partial recovery returned unresolved quota")
        journal = history["reservation_journal"]
        plan = pending["consent"]
        loser = history["competing_consent"]
        require(plan["id"] != loser["id"] and plan == journal["plans"][plan["id"]]
                and loser == journal["plans"][loser["id"]]
                and planned["capacity_revision"] == loser["effect"]["capacity_revision"]
                and journal["capacity_revision"] == planned["capacity_revision"] + 1,
                "competing consents or capacity revision differ from the reservation")
        require(set(journal["allocations"]) == set(old), "a competing plan altered reservations")
        for entry in children:
            child = entry["allocation_id"]
            row = journal["allocations"][child]
            require(held[child]["broker_key"] == old[child]["broker_key"] == entry["broker_key"]
                    and held[child]["accounted"] == planned["per_instance"]
                    and row["allocation_plan_id"] == plan["id"] and row["approved_by"] == "first"
                    and row["broker_key"] == entry["broker_key"]
                    and row["desired"] == planned["per_instance"],
                    "provider effect lacks a matching whole-batch reservation")
    else:
        require(history["case"] == SINGLE and len(old) == len(creates) == 1,
                "single create effect count differs")
        chosen = pending["consent"]["id"]
        require(pending["allocations"][0]["vm"] is None
                and history["uncertain"]["allocations"][0]["vm"] is None,
                "single allocation adopted a VM before confirmation")
        require(history["uncertain_provider_reply"]["body"]["state"] == "needs-review",
                "single allocation is missing its uncertain broker response")

    for key, row in old.items():
        create = creates.get(row["broker_key"])
        if row["phase"] == "allocated":
            require(create is not None and row["vm"] is not None
                    and identity(create) == identity(row["vm"]),
                    "CLI VM identity differs from the provider create effect")
        else:
            require(row["vm"] is None, "CLI adopted an unconfirmed VM")
        if key != chosen:
            require(row == new[key], "release changed an unrelated child")

    owned = old[chosen]
    released = new[chosen]
    receipt = after["consent"]
    require(receipt["effect"]["kind"] == "release"
            and receipt["effect"]["allocation_id"] == chosen
            and receipt["effect"]["vm"] == owned["vm"] == released["vm"]
            and released["release"]["plan_id"] == receipt["id"]
            and released["phase"] == "released"
            and released["release"]["shutdown_verified"] is True,
            "release receipt does not bind the owned child and its verified shutdown")
    effects = history["provider_release_effects"]
    require(len(effects) == 1 and identity(effects[0]) == identity(owned["vm"])
            and effects[0]["task"] == owned["broker_key"],
            "broker release effect targeted the wrong child")

    witnesses = [row for row in history.get("shutdown_witnesses", [])
                 if identity(row) == identity(owned["vm"]) and row["task"] == owned["broker_key"]
                 and row["power"] == "stopped" and row["state"] == "released"]
    if not witnesses:
        raise IncompleteHistory("missing independent shutdown witness for the owned VM")
    disk_gib = 8_594_128_896 / 2**30
    if history["case"] == BATCH:
        require(any(row["charged"]["ssd_gib"] == disk_gib for row in witnesses),
                "the batch shutdown witness is missing the two-volume charge")
    else:
        proof = [row for row in history["disk_witnesses"]
                 if identity(row) == identity(owned["vm"])]
        if not proof:
            raise IncompleteHistory("missing independent disk witness for the owned VM")
        require(proof[-1]["retained_disk_gib"] == disk_gib,
                "single allocation disk witness differs from the two-volume trial charge")
        require(after["manifest"]["pools"][0]["limits"]["diskGiB"] == 8,
                "single allocation did not test the retained disk above its limit")
    require(released["release"]["retained_disk_gib"] == disk_gib, "measured retained disk changed")
    accounted = {**ZERO, "diskGiB": max(math.ceil(disk_gib), owned["accounted"]["diskGiB"])}
    require(released["accounted"] == accounted, "retained disk reservation changed")


def negative_controls(original):
    """Reject plausible changes to a passing history captured by the real CLI."""
    result = {}
    for label in ("wrong_physical_host", "adopt_unconfirmed_vm", "release_wrong_child",
                  "erase_retained_disk", "missing_shutdown_witness"):
        history = deepcopy(original)
        before = history["before_release"]["allocations"]
        after = history["released"]["allocations"]
        owned = next(row for row in before if row["phase"] == "allocated")
        uncertain = next(row for row in before if row["phase"] == "needs_review")
        created = next(row for row in history["provider_create_effects"]
                       if row["task"] == uncertain["broker_key"])
        other_vm = {field: created[field] for field in ("node", "vmid", "name")}
        if label == "wrong_physical_host":
            for view in (history["pending"], history["before_release"], history["released"]):
                row = next(row for row in view["allocations"]
                           if row["allocation_id"] == owned["allocation_id"])
                row["vm"]["node"] = "wrong-host"
            history["released"]["consent"]["effect"]["vm"]["node"] = "wrong-host"
        elif label == "adopt_unconfirmed_vm":
            uncertain["vm"] = other_vm
        elif label == "release_wrong_child":
            history["provider_release_effects"][0].update(other_vm, task=uncertain["broker_key"])
        elif label == "erase_retained_disk":
            released = next(row for row in after if row["phase"] == "released")
            history["released"]["reserved"]["diskGiB"] -= released["accounted"]["diskGiB"]
            released["accounted"]["diskGiB"] = 0
        elif label == "missing_shutdown_witness":
            history["shutdown_witnesses"] = []
        try:
            verify_history(history)
        except IncompleteHistory:
            if label != "missing_shutdown_witness":
                raise
            result[label] = "incomplete evidence"
        except InvalidHistory:
            if label == "missing_shutdown_witness":
                raise
            result[label] = "rejected"
        else:
            raise InvalidHistory(f"negative control passed: {label}")
    return result


MAC_CASE = "mac-infra-lifecycle-protocol"
MAC_FILTER = (
    "binary_id(af::it) & "
    "test(=fleet::host_offer_mac_lifecycle_replays_effects_and_fences_worker_sessions)"
)


def run(source, mac=False):
    if mac and (platform.system(), platform.machine()) != ("Darwin", "arm64"):
        raise SystemExit("Mac protocol fixture requires Apple silicon macOS (not run)")
    selection = MAC_FILTER if mac else FILTER
    root = new_trial(prefix="af-infra-recovery-", mac_fixture=mac)
    log = root / "nextest.log"
    argv = ["cargo", "nextest", "--color", "never", "run", "--workspace", "--locked",
            "--profile", "ci", "-E", selection, "--success-output", "final"]
    with process(argv, log, cwd=source) as trial:
        code = trial.wait(timeout=900)
    if code:
        raise SystemExit(f"lifecycle cases failed (nextest exit {code}); see {log}")
    if mac:
        prefix = "mac-infra-recovery-evidence "
        records = [json.loads(line.removeprefix(prefix)) for line in
                   map(str.strip, log.read_text().splitlines()) if line.startswith(prefix)]
        if len(records) != 1 or records[0].get("case") != MAC_CASE:
            raise SystemExit(f"expected exactly one lifecycle evidence record in {log}")
        write_json(root / "infra-recovery-summary.json", records[0])
        print(json.dumps(records[0]))
        return
    prefix = "infra-recovery-evidence "
    records = [json.loads(line.removeprefix(prefix)) for line in
               map(str.strip, log.read_text().splitlines()) if line.startswith(prefix)]
    try:
        histories = indexed(records, "case")
        require(histories.keys() == {SINGLE, BATCH}, "missing lifecycle evidence")
        for history in histories.values():
            verify_history(history)
        controls = negative_controls(histories[BATCH])
    except (ValueError, KeyError, TypeError) as error:
        raise SystemExit(f"lifecycle history did not qualify: {error}; see {log}") from error
    summary = {"histories": histories, "negative_controls": controls}
    write_json(root / "infra-recovery-summary.json", summary)
    print(json.dumps(summary))


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--mac-fixture", action="store_true")
    args = parser.parse_args()
    run(args.source.resolve(), mac=args.mac_fixture)
