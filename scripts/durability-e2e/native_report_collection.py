"""Qualify native Project Report collection with cold clients and durable witnesses."""
import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from contextlib import closing
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from cluster_artifacts import refused, success
from cluster_metadata import offline_trial
from native_recovery import process, until
from native_smoke import prepare, write_json


def task_witness(task, database):
    """Read the actual journal independently of the native Task projection."""
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
        journal = tuple(db.iterdump())
    return {
        "journal_sha256": hashlib.sha256("\n".join(journal).encode()).hexdigest(),
        "task": {key: task[key] for key in (
            "plan_id", "state", "attempts", "chargeable_tokens", "execution_records"
        )},
    }


def qualify_quorum(cluster, capture_during_outage, register):
    """Run cold AF clients through quorum loss and restoration."""
    # Use the native metadata CLI against the three-voter etcd wire fixture. Only
    # the survivor remains reachable and it cannot serve linearizable operations.
    context = ("--context", cluster.context)
    healthy = success(cluster.call("status", *context))
    assert healthy["metadata"] == "ready"
    client_env = {name: cluster.env[name] for name in ("PATH", "XDG_CONFIG_HOME")}
    registration = register(context, client_env, lose_reply=True)
    journal = json.loads(cluster.hook.with_suffix(".json").read_bytes())
    ant_key = f"/af/distributed/{cluster.profile['namespace']}/v1/ants/outage-reports"
    recorded = journal["rows"][ant_key]
    assert recorded["version"] == "1" and recorded["mod_revision"] == recorded["create_revision"]
    voter, *stopped = cluster.voters
    request = cluster.operation("during-outage", "advance_epoch", worker="report-witness",
                                expected_epoch=0)
    cluster.control("stop_two", survivor=voter)
    try:
        sample = cluster.control("sample")
        assert {name for name, state in sample["voters"].items() if state["running"]} == {voter}
        for stopped_voter in stopped:
            refused(cluster.metadata("probe", stopped_voter), "unavailable")
        reachable = success(cluster.metadata("probe", voter))
        outage_status = cluster.call("status", *context, "--voter", voter)
        refused(outage_status, "unavailable")
        outage_read = cluster.snapshot(voter, request["id"])
        outage_write = cluster.apply(request, voter)
        refused(outage_read, "unavailable")
        refused(outage_write, "ambiguous", "unavailable")
        during = capture_during_outage(client_env)
    finally:
        cluster.control("restore")
    restored = success(cluster.call("status", *context))
    assert restored["metadata"] == "ready"
    assert register(context, client_env) == registration
    assert json.loads(cluster.hook.with_suffix(".json").read_bytes())["rows"][ant_key] == recorded
    assert success(cluster.snapshot(voter, request["id"]))["receipt"] is None
    success(cluster.apply(request, voter))
    assert success(cluster.snapshot(voter, request["id"]))["receipt"] is not None
    return {
        "healthy": healthy, "sample": sample, "survivor": reachable,
        "status": outage_status, "read": outage_read, "write": outage_write,
        "restored": restored, "during": during, "registration": registration,
    }


def run(binary, source, *, work_base=None, quorum_only=False):
    root, task_af, base_env, _, _ = prepare(
        binary, source, "green", work_base=work_base, debug_account=True)
    repo = root / "repo"
    cluster = offline_trial(Path(binary), root / "quorum")
    context = ("--context", cluster.context)
    success(cluster.call("init", "--infra", cluster.context, "--apply", cluster.plan["plan_id"]))
    assert success(cluster.call("status", *context))["metadata"] == "ready"
    client_env = {name: cluster.env[name] for name in ("PATH", "XDG_CONFIG_HOME")}
    base_env.update(client_env)
    task = "pagination-cli"
    task_plan = json.loads((root / "task-plan.json").read_bytes())
    task_af("task-run", "task-state", "task", "run", task,
            "--confirm-plan", task_plan["plan_id"])

    def witness(label):
        record = task_af(label, "task-state", "task", "show", task)
        return task_witness(record, root / "task-state/events.sqlite")

    native_before = witness("native-before")
    assert native_before["task"]["attempts"] > 0, native_before
    assert native_before["task"]["state"]["outcome"] == "verified", native_before
    write_json(root / "native-witness-before.json", native_before)

    # Each client has a separate state volume. AF starts a fresh process for every observation.
    homes = {name: root / f"{name}-state" for name in ("authority", "first", "second", "excluded")}
    for home in homes.values():
        home.mkdir(mode=0o700)
    outsider = root / "unrelated"
    outsider.mkdir(mode=0o700)
    for args in (["init", "-qb", "main"], ["-c", "user.name=Other Customer",
                "-c", "user.email=other@example.invalid", "commit", "--allow-empty", "-qm", "Other"]):
        subprocess.run(["git", *args], cwd=outsider, env=base_env, check=True)

    def env(name):
        return {**base_env, "XDG_STATE_HOME": str(homes[name])}

    def argv(*args):
        return [binary, *map(str, args)]

    def af(name, *args, fail=None, environment=None):
        result = subprocess.run(argv(*args), cwd=outsider if name == "excluded" else repo,
                                env={**env(name), **(environment or {})}, capture_output=True,
                                text=True, timeout=30)
        if fail is not None:
            assert result.returncode != 0 and fail in result.stderr, result
            return None
        assert result.returncode == 0, result
        return json.loads(result.stdout)

    def capture(name, report, *, environment=None):
        evidence = root / f"{name}-{report}.txt"
        evidence.write_text(f"independent evidence from {name} for {report}\n")
        receipt = af(name, "report", "record", "--report-id", report, "--title", "Fixture fault",
                     "--observed", "Same independently observed fault",
                     "--evidence-file", evidence, "--json", environment=environment)
        assert receipt["data"]["authority_receipt"] is None
        write_json(root / f"local-{name}-{report}.json", receipt)

    for name, report in (("first", "report-a"), ("second", "report-b"), ("excluded", "outside")):
        capture(name, report)
    assert not (homes["authority"] / "af/project").exists()
    projects = {name: af(name, "project", "show", "--json") for name in homes}
    project = projects["authority"]["project_id"]
    stores = {name: Path(info["store"]) for name, info in projects.items()}
    assert projects["excluded"]["project_id"] != project

    fixture = Path(__file__).with_name("manifests") / "report-collection-keys.json"
    keys = json.loads(fixture.read_bytes())["keys"]
    for name, fixture_key in keys.items():
        key = root / f"{name}.key"
        key.write_text("untrusted comment: synthetic test secret key\n" + fixture_key["secret"] + "\n")
        key.chmod(0o600)
        fixture_key["path"] = key
        write_json(stores[name] / "backlog-intake-v1.json", {
            "schema": "af/backlog-intake-policy@1",
            "project_id": projects[name]["project_id"],
            "authority_key": keys["authority"]["public"],
            "producer_key": None if name == "authority" else fixture_key["public"],
            "enrolled_keys": [keys[p]["public"] for p in ("first", "second")]
            if name == "authority" else [],
        })
    definition = af("authority", "report", "collection-scenario")
    grant = {
        "schema": "af/report-collection-grant@1",
        "project_id": project,
        "destination": str(stores["authority"]),
        "authority_key": keys["authority"]["public"],
        "scenario_id": definition["scenario_id"],
        "report_type": "af/BacklogReport@1",
        "fields": ["observed", "evidence_ids"],
        "retention_ms": 3_600_000,
        "analysis_budget": 3,
        "origins": [
            {"producer_key": keys[name]["public"],
             "mount": {"state_home": str(homes[name]), "signing_key": str(keys[name]["path"])}}
            for name in ("first", "second")
        ],
    }

    def install(config):
        data = json.dumps(config).encode()
        for store in stores.values():
            (store / "report-collection-grant-v1.json").write_bytes(data)
        return "sha256:" + hashlib.sha256(b"review.kernel/content-id/v1\0" + data).hexdigest()

    pin = install(grant)
    collection = ("report", "collection", "--grant-id", pin)
    authority_key = ("--key", keys["authority"]["path"])

    def central(*args, **kw):
        return af("authority", *collection, *args, **kw)

    def outbox(name, *, native=False):
        if native:
            return af(name, "backlog", "outbox", "--json")["data"]["report_ids"]
        return af(name, *collection, "outbox")

    def native_delivery(name, report):
        packet = af(name, "backlog", "export", report, "--key", keys[name]["path"])
        exchange = root / f"native-{name}.json"
        write_json(exchange, packet)
        receipt = af("authority", "backlog", "accept", exchange, *authority_key)
        write_json(exchange, receipt)
        af(name, "backlog", "ack", exchange, "--json")

    def observe_quorum():
        ant_path = root / "collection-ant.json"
        policy_path = root / "collection-ant-policy.json"
        write_json(ant_path, {
            "schema": "af/ant@12",
            "id": "outage-reports",
            "scenario": definition["bundle"],
            "inputs": {port: {"type": "text", "value": value} for port, value in {
                "subject": project, "revision": pin, "body": "*",
                "key": str(keys["authority"]["path"]),
            }.items()},
            "schedule": {"kind": "interval", "seconds": 60, "start_unix_ms": 1_800_000_000_000},
            "owner": "test-owner",
            "notification": "test-report-inbox",
            "execution": {
                "overlap": "skip", "missed": "skip", "lateness_ms": 500,
                "per_run": {"max_tokens": 0, "max_wall_ms": 120_000, "max_dispatches": 1},
                "rolling_tokens": 0, "rolling_window_ms": 60_000,
            },
        })
        write_json(policy_path, {
            "schema": "af/scenario-policy@8", "adapters": {}, "task_plans": [],
            "task_templates": [], "decision_keys": {}, "nightly_releases": {},
            "performance_publications": {}, "file_roots": [str(stores["authority"])],
            "implementation_startup": None,
        })
        policy_path.chmod(0o600)

        def register(context, client_env, *, lose_reply=False):
            def ant(*args, fail=None):
                return af("authority", "ant", *args, *context, "--json",
                          environment=client_env, fail=fail)

            flags = ("--file", ant_path, "--authority", policy_path)
            plan = ant("validate", *flags)
            assert plan["mode"] == "disabled" and plan["analysis_budget"] == 3
            ant("add", *flags, "--confirm-pin", plan["pin"]["revision"],
                fail="confirm the exact cluster Ant registration")
            args = ("add", *flags, "--confirm-pin", plan["confirmation"])
            if lose_reply:
                read_fd, write_fd = os.pipe()
                os.close(read_fd)
                try:
                    lost = subprocess.run(argv("ant", *args, *context, "--json"),
                                          cwd=repo, env={**env("authority"), **client_env},
                                          stdout=write_fd, stderr=subprocess.PIPE, timeout=30)
                finally:
                    os.close(write_fd)
                assert lost.returncode != 0
                assert ant("show", "outage-reports") == plan
            assert ant(*args) == plan
            assert ant("show", "outage-reports") == plan
            return plan

        def capture_during_outage(client_env):
            capture("second", "offline-capture", environment=client_env)
            assert "offline-capture" in outbox("second")
            native_during = witness("native-during-quorum-loss")
            assert native_during == native_before
            return native_during

        quorum = qualify_quorum(cluster, capture_during_outage, register)
        write_json(root / "quorum-witness.json", quorum)

    def qualify_schedule():
        clock = cluster.hook.with_name("chronyc")
        correction = clock.with_suffix(".offset")
        correction.write_text("4")
        clock.write_text(
            "#!/usr/bin/python3\n"
            "import pathlib, sys, time\n"
            "assert sys.argv[1:] == ['-n', '-c', 'tracking']\n"
            "offset = pathlib.Path(__file__).with_suffix('.offset').read_text()\n"
            "print(f'ABCDEF12,192.0.2.1,2,{time.time():.6f},{offset},0,0,0,0,0,0,0,32,Normal')\n"
        )
        clock.chmod(0o700)

        # Observe the native Task first and complete the pinned manual Scenario before Ant work.
        assert witness("schedule-task-prerequisite") == native_before
        current_grant = collection[-1]
        manual = central("run", *authority_key, "--run-id", "schedule-prerequisite",
                         environment=client_env)
        assert manual["grant_id"] == current_grant and manual["paid_inference_calls"] == 0
        write_json(root / "schedule-manual-prerequisite.json", manual)
        assert outbox("second") == []

        def ant(*args, fail=None):
            return af("authority", "ant", *args, *context, "--json", environment=client_env, fail=fail)

        def now_ms():
            return time.time_ns() // 1_000_000

        def wait_past(ms):
            while (remaining := ms - now_ms()) > 0:
                time.sleep(remaining / 1000)

        delayed = os.environ.get("AF_DURABILITY_SCHEDULE_DELAY") == "1"
        timing = {}

        policy_path = root / "collection-ant-policy.json"
        ant_path = root / "scheduled-report-definition.json"
        definition_body = json.loads((root / "collection-ant.json").read_bytes())
        definition_body["id"] = "scheduled-reports"
        definition_body["inputs"]["revision"]["value"] = current_grant
        definition_body["inputs"]["body"]["value"] = "*"
        # Leave time for cold registration and enable, the leader change, and both
        # pre-due ticks. The first due tick still uses this same real UTC instant.
        start = now_ms() + 15_000
        # Budget real time after the first due tick for both lost replies,
        # failover, cold recovery and the pause race. Keep the old lateness bound.
        period = 20_000
        next_due = start + period
        definition_body["schedule"].update(seconds=period // 1000, start_unix_ms=start)
        definition_body["execution"]["lateness_ms"] = 7_750
        write_json(ant_path, definition_body)
        flags = ("--file", ant_path, "--authority", policy_path)
        plan = ant("validate", *flags)
        ant("add", *flags, "--confirm-pin", plan["confirmation"])
        ant_id = "scheduled-reports"
        tick = ("tick", "--ant", ant_id)
        assert ant("show", ant_id)["mode"] == "disabled"
        correction.write_text("0")
        assert ant("enable", ant_id)["mode"] == "enabled"

        baseline_analyses = len(central("show")["analyses"])
        prefix = f"/af/distributed/{cluster.profile['namespace']}/v1/"
        state_file = cluster.hook.with_suffix(".json")

        def records(kind):
            return {key: (row, json.loads(base64.b64decode(row["value"])))
                    for key, row in json.loads(state_file.read_bytes())["rows"].items()
                    if key.startswith(prefix + kind + "/")}

        def observe(label, due, *, at=None, **details):
            if at is None:
                at = now_ms()
            observation = {
                "unix_ms": at, "due_unix_ms": due, "offset_ms": at - due,
                "runs": len(records("ant-runs")), **details,
            }
            timing[label] = observation
            print(f"schedule {label}: {json.dumps(observation)}", flush=True)
            return at

        # Replace the leader before the due instant. Its controller reports a clock
        # correction outside the admitted bound, so it cannot spend the standing grant.
        cluster.control("isolate_leader", voter="a")
        correction.write_text("4")
        if delayed:
            time.sleep(3.1)
        before_uncertain_tick = observe("uncertain-tick-start", start)
        assert before_uncertain_tick < start, (before_uncertain_tick, start)
        ant(*tick, fail="clock uncertainty")
        observe("uncertain-tick-refused", start)
        assert records("ant-runs") == {}
        correction.write_text("0")
        observe("pre-due-tick-start", start)
        pre_due = ant("tick")
        after_pre_due_tick = observe("pre-due-tick-returned", start, modes={
            record["pin"]["definition"]["id"]: record["mode"] for record in pre_due
        })
        assert {record["pin"]["definition"]["id"] for record in pre_due} == {
            "outage-reports", "scheduled-reports",
        }
        assert after_pre_due_tick < start, (after_pre_due_tick, start)
        assert records("ant-runs") == {}

        # Lose the reply on both sides of the linearization point. The second
        # fault exposes the independently observed atomic reservation and child.
        wait_past(start + 550)
        for commit in (False, True):
            cluster.control("arm_reply_loss", operation="report-admission", commit=commit,
                            key_prefix=prefix + "ant-occurrences/")
            fault = "lost-committed-reply" if commit else "lost-uncommitted-reply"
            observe(f"{fault}-tick-start", start)
            ant(*tick, fail="acknowledgement lost")
            observe(fault, start)
            assert cluster.control("disarm_reply_loss")["forwarded"] == commit
            assert len(records("ant-runs")) == int(commit)
        reserved = ant("show", ant_id)["active"]
        (occurrence_row, occurrence), = records("ant-occurrences").values()
        (run_row, run), = records("ant-runs").values()
        assert occurrence == reserved and occurrence["outcome"] == "reserved"
        assert run_row["create_revision"] == occurrence_row["create_revision"]
        assert run["id"] == reserved["reservation"]["run_id"] and run["dispatches"] == 1
        assert reserved["reservation"]["reserved_tokens"] == 0

        def recover_tick():
            states = ant(*tick)
            return now_ms(), [state["mode"] for state in states]

        cluster.control("isolate_leader", voter="b")
        observe("recovery-ticks-start", next_due)
        with ThreadPoolExecutor(max_workers=2) as pool:
            recovered = [pool.submit(recover_tick) for _ in range(2)]
        for index, future in enumerate(recovered, start=1):
            returned, modes = future.result()
            observe(f"recovery-tick-{index}-returned", next_due, at=returned, modes=modes)
        assert ant("show", ant_id)["active"] is None
        (_, child), = records("ant-runs").values()
        assert child["id"] == run["id"] and child["status"] == "succeeded"
        assert child["execution_id"] == run["execution_id"] and child["dispatches"] == 1
        assert child["task_charges"] == {}
        ledger = central("show")
        assert len(ledger["analyses"]) == baseline_analyses + 1
        assert all(item["paid_inference_calls"] == 0 for item in ledger["analyses"])

        # Race a cold tick with pause and require acknowledgement before the next due instant.
        if delayed:
            time.sleep(8.1)
        observe("pause-race-start", next_due)
        with ThreadPoolExecutor(max_workers=2) as pool:
            racing = pool.submit(ant, *tick)
            paused = pool.submit(ant, "pause", ant_id).result()
            pause_returned = now_ms()
            pause_tick = racing.result()
        pause_race_finished = now_ms()
        observe("pause-returned", next_due, at=pause_returned, mode=paused["mode"])
        observe("pause-race-finished", next_due, at=pause_race_finished,
                modes=[state["mode"] for state in pause_tick])
        assert paused["mode"] == "paused" and pause_race_finished < next_due, timing
        capture("second", "captured-while-paused", environment=client_env)
        assert "captured-while-paused" in outbox("second")
        wait_past(next_due + 550)
        observe("paused-tick-start", next_due)
        paused_tick = ant(*tick)[0]
        observe("paused-tick-returned", next_due, mode=paused_tick["mode"])
        skipped = paused_tick["recent"][-1]
        assert skipped["outcome"] == "skipped_paused" and skipped["reservation"] is None
        assert ant("show", ant_id, "--occurrence", skipped["id"]) == skipped
        assert len(records("ant-runs")) == 1 and central("show") == ledger

        # Change the schedule while a cold controller tries to tick another
        # due instant from the paused generation.
        wait_past(start + 2 * period + 550)
        replacement_start = now_ms() + 8_000
        definition_body["schedule"]["start_unix_ms"] = replacement_start
        write_json(ant_path, definition_body)
        replacement_flags = (*flags, "--replace")
        replacement = ant("validate", *replacement_flags)
        unconfirmed = ("add", *replacement_flags, "--confirm-pin", plan["confirmation"])
        ant(*unconfirmed, fail="confirm the exact cluster Ant replacement")
        confirmed = ("add", *replacement_flags, "--confirm-pin", replacement["confirmation"])

        def race_tick():
            result = subprocess.run(argv("ant", *tick, *context, "--json"), cwd=repo,
                                    env={**env("authority"), **client_env}, capture_output=True,
                                    text=True, timeout=30)
            returned = now_ms()
            if result.returncode:
                assert "Cluster Ant state changed" in result.stderr, result
                return returned, {"error": result.stderr.strip(), "exit_code": result.returncode}
            (state,) = json.loads(result.stdout)
            assert state["mode"] == "paused"
            return returned, {"mode": state["mode"]}

        if delayed:
            time.sleep(2.6)
        observe("replacement-race-start", replacement_start)
        with ThreadPoolExecutor(max_workers=2) as pool:
            racing = pool.submit(race_tick)
            installed = pool.submit(ant, *confirmed).result()
            tick_returned, tick_details = racing.result()
        observe("replacement-race-tick-returned", replacement_start, at=tick_returned, **tick_details)
        installed = ant("show", ant_id)
        assert ant(*confirmed) == installed
        assert installed["ant_incarnation"] == plan["ant_incarnation"]
        cutover_latest = installed["cutover"]["latest_unix_ms"]
        observe("replacement-cutover-upper-bound", replacement_start,
                at=cutover_latest, mode=installed["mode"], generation=installed["schedule_generation"])
        assert installed["schedule_generation"] == 2 and installed["mode"] == "paused"
        assert cutover_latest < replacement_start, timing
        assert ant("show", ant_id, "--occurrence", skipped["id"]) == skipped
        assert sorted(binding["schedule_generation"] for _, binding in
                      records("ant-generations").values()
                      if binding["ant_incarnation"] == plan["ant_incarnation"]) == [1, 2]
        ant("enable", ant_id)
        wait_past(replacement_start + 550)
        for label in ("replacement-first-tick", "replacement-replay-tick"):
            observe(f"{label}-start", replacement_start)
            state, = ant(*tick)
            observe(f"{label}-returned", replacement_start, mode=state["mode"])
        assert len(records("ant-runs")) == 2
        collected = central("show")
        assert outbox("second") == []
        assert len(collected["analyses"]) == baseline_analyses + 2
        assert all(analysis["paid_inference_calls"] == 0 for analysis in collected["analyses"])
        assert sum(row["source"]["report_id"] == "captured-while-paused"
                   for row in collected["ledger"]) == 1
        assert witness("schedule-native-after") == native_before
        write_json(root / "schedule-witness.json", {
            "initial": plan, "admission": reserved, "run": child, "paused": skipped,
            "replacement": installed, "ending": ant("show", ant_id), "collection": collected,
            "timing": timing,
        })

    if quorum_only:
        assert outbox("second") == ["report-b"]
        observe_quorum()
        assert outbox("second") == ["offline-capture", "report-b"]
        exchange = root / "outage-catch-up.json"

        # Catch up through the same signed file exchange a disconnected producer uses.
        def deliver_projection():
            packet = af("second", *collection, "export", "offline-capture", "--key",
                        keys["second"]["path"])
            write_json(exchange, packet)
            receipt = central("accept", exchange, *authority_key)
            assert receipt["body"]["source"] == packet["body"]["source"]
            assert receipt == central("accept", exchange, *authority_key)
            write_json(exchange, receipt)
            af("second", *collection, "ack", exchange)
            assert outbox("second") == ["report-b"]
            row, = central("show")["ledger"]
            assert row["source"] == packet["body"]["source"]
            return receipt, row

        receipt, row = deliver_projection()
        assert "title" not in row["fields"]
        grant["fields"].append("title")
        collection = ("report", "collection", "--grant-id", install(grant))
        assert outbox("second") == ["offline-capture", "report-b"]
        af("second", *collection, "ack", exchange, fail="does not cover the exact local Report")
        expanded, updated = deliver_projection()
        assert expanded["body"]["source"] == receipt["body"]["source"]
        assert expanded["body"]["sequence"] == "2" and receipt["body"]["sequence"] == "1"
        assert updated["fields"] == {**row["fields"], "title": "Fixture fault"}
        assert witness("native-after-catch-up") == native_before
        qualify_schedule()
        return root

    native_delivery("first", "report-a")
    assert outbox("first", native=True) == [] and outbox("first") == ["report-a"]
    packet = af("first", *collection, "export", "report-a", "--key", keys["first"]["path"])
    packet_file = root / "collection-submission.json"
    write_json(packet_file, packet)
    origin_a = packet["body"]["source"]["producer_incarnation"]
    af("excluded", *collection, "export", "outside", "--key", keys["excluded"]["path"],
       fail="grant scope")

    read_fd, write_fd = os.pipe()
    os.close(read_fd)
    try:
        lost = subprocess.run(argv(*collection, "accept", packet_file, *authority_key),
                              cwd=repo, env=env("authority"), stdout=write_fd,
                              stderr=subprocess.PIPE, timeout=30)
    finally:
        os.close(write_fd)
    committed = central("show")
    assert lost.returncode != 0 and len(committed["ledger"]) == 1
    assert outbox("first") == ["report-a"] and outbox("second") == ["report-b"]
    receipt = central("accept", packet_file, *authority_key)
    assert receipt == central("accept", packet_file, *authority_key)
    assert committed["ledger"] == central("show")["ledger"]
    write_json(root / "committed-after-ack-loss.json", committed)
    write_json(root / "replayed-collection-receipt.json", receipt)

    detached = root / "first-detached"
    homes["first"].rename(detached)
    progress = central("run", *authority_key, "--run-id", "available-origin")
    assert progress["coverage"][origin_a]["lag"] is None
    assert progress["coverage"][origin_a]["pending"]
    assert progress["observation_count"] == 2
    assert len(central("show")["ledger"]) == 2
    assert outbox("second") == [] and outbox("second", native=True) == ["report-b"]
    native_delivery("second", "report-b")
    assert outbox("second", native=True) == []
    detached.rename(homes["first"])
    assert outbox("first") == ["report-a"]
    af("first", *collection, "ack", root / "replayed-collection-receipt.json")
    assert outbox("first") == []
    write_json(root / "disconnected-origin-progress.json", progress)

    observe_quorum()

    # Kill the coordinator with a prepared analysis revision already committed.
    barrier_root = root / "barriers"
    marker = barrier_root / "report-collection-analysis-1"
    marker.mkdir(parents=True)
    run_args = (*collection, "run", *authority_key, "--run-id", "analysis-recovery",
                "--batch-id", "original-window")
    analysis_env = {**env("authority"), "AF_TEST_WAIT_OBSERVATION_BARRIER": str(barrier_root)}
    checkpoint = stores["authority"] / "report-collection-v3.json"
    with process(argv(*run_args), root / "interrupted-analysis.log", cwd=repo,
                 env=analysis_env) as analysis:
        until(25, (marker / "ready").is_file, analysis, "durable analysis reservation")
        prepared = json.loads(checkpoint.read_bytes())["batches"]["original-window"]
        assert prepared["revisions"]["initial"] == {"split": [], "groups": None}
        run_before = af("authority", "scenario", "show", "analysis-recovery", "--json")
        analysis.kill()
        assert analysis.wait(timeout=5) == -signal.SIGKILL
    write_json(root / "prepared-analysis.json", prepared)
    write_json(root / "interrupted-run.json", run_before)

    # Advance the ledger separately before retrying so a newly frozen batch would differ.
    capture("first", "later")
    advanced = central("run", *authority_key)
    assert advanced["observation_count"] == 4
    assert outbox("second") == []
    assert central("run", *authority_key, "--run-id", "available-origin") == progress
    result = af("authority", *run_args)
    assert result["batch"] == prepared["frozen"]
    recovered = central("show")
    assert recovered["batches"] == [prepared["frozen"]]
    assert recovered["batches"][0]["analysis_budget"] == 3
    assert recovered["batches"][0]["cutoff"] == 3
    assert recovered["analyses"][0]["paid_inference_calls"] == 0
    group, = recovered["analyses"][0]["items"]
    assert len(group["sources"]) == 3
    assert len({row["source"]["producer_incarnation"] for row in group["sources"]}) == 2
    assert len({row["fields"]["evidence_ids"][0] for row in group["sources"]}) == 3
    split = central("analyze", "original-window", "split", "--split", "2")
    assert len(split["analyses"][1]["items"]) == 2
    reanalysis = central("analyze", "original-window", "third")
    assert reanalysis["analyses"][2]["items"][0]["sources"] == group["sources"]
    assert {row["source"]["report_id"] for row in recovered["ledger"]} == {
        "report-a", "report-b", "offline-capture", "later"
    }
    assert outbox("excluded", native=True) == ["outside"]
    assert outbox("first") == outbox("second") == []

    recorded = af("authority", "scenario", "show", "analysis-recovery", "--json")
    assert recorded["status"] == "succeeded"
    assert recorded["execution_id"] == run_before["execution_id"]
    assert recorded["dispatches"] == run_before["dispatches"] == 1
    old_intent, = run_before["frames"]["root"]["steps"][0]["intents"]
    new_intent, = recorded["frames"]["root"]["steps"][0]["intents"]
    assert new_intent["id"] == old_intent["id"]
    assert recorded["limits"]["max_tokens"] == 0 and recorded["task_charges"] == {}
    evidence = json.loads(recorded["frames"]["root"]["outputs"]["collection"]["value"]["evidence"])
    assert evidence["grant_id"] == pin and evidence["batch"] == prepared["frozen"]
    write_json(root / "recovered-run.json", recorded)
    write_json(root / "reanalysis.json", reanalysis)

    # The shipped bundle also runs through the ordinary Ant admission, enable and pause controls.
    policy = root / "collection-policy.json"
    write_json(policy, {"schema": "af/scenario-policy@8", "adapters": {}, "task_plans": [],
                        "task_templates": [], "decision_keys": {},
                        "file_roots": [str(stores["authority"])]})
    policy.chmod(0o600)
    ant_file = root / "collection-ant.json"
    slot = time.time_ns() // 1_000_000 + 2500
    ant = {
        "schema": "af/ant@12", "id": "report-fixture", "scenario": definition["bundle"],
        "inputs": {key: {"type": "text", "value": str(value)} for key, value in (
            ("subject", project), ("revision", pin), ("body", "."), ("key", keys["authority"]["path"])
        )},
        "schedule": {"kind": "interval", "seconds": 10, "start_unix_ms": slot},
        "owner": "fixture", "notification": "local:fixture",
        "execution": {"overlap": "skip", "missed": "skip", "lateness_ms": 1000,
                      "per_run": definition["bundle"]["definitions"]["report-collection"]["limits"],
                      "rolling_tokens": 0, "rolling_window_ms": 120_000},
    }
    write_json(ant_file, ant)
    spec = ("--file", ant_file, "--authority", policy, "--json")
    ant_pin = af("authority", "ant", "validate", *spec)["revision"]
    af("authority", "ant", "add", *spec, "--confirm-pin", ant_pin)
    af("authority", "ant", "enable", "report-fixture", "--json")
    tick = af("authority", "ant", "tick", "--now", slot, "--json")
    assert len(tick["started"]) == 1 and not tick["refused"]
    ant_run, = tick["runs"].values()
    assert ant_run["status"] == "succeeded" and ant_run["ant"] == "report-fixture"
    af("authority", "ant", "pause", "report-fixture", "--now", slot + 1, "--json")
    paused = af("authority", "ant", "tick", "--now", slot + 10_000, "--json")
    assert paused["started"] == []
    write_json(root / "ant-tick.json", tick)
    write_json(root / "ant-paused.json", paused)

    qualify_schedule()

    # A current grant without the second origin suppresses that origin and its joint items.
    grant["origins"].pop()
    revoked_pin = install(grant)
    revoked = af("authority", "report", "collection", "--grant-id", revoked_pin, "show")
    assert len(revoked["ledger"]) == 2 and len(revoked["coverage"]) == 1
    native_after = witness("native-after")
    write_json(root / "native-witness-after.json", native_after)
    assert native_after == native_before, "Report collection changed the native Task journal or spend"
    return root


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda path: str(Path(path).resolve(strict=True)))
    parser.add_argument("source", type=Path)
    options = parser.parse_args()
    run(options.binary, options.source.resolve())
