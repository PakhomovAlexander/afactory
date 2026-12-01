#!/usr/bin/env python3
"""Check history classification independently of the CLI workload."""
from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent / "durability-e2e"))
from native_infra_recovery import (  # noqa: E402
    BATCH, IncompleteHistory, ZERO, negative_controls, verify_history,
)


def history():
    unit = {"instances": 1, "vcpu": 1, "ramGiB": 2, "diskGiB": 8}
    children = [{"allocation_id": child, "broker_key": f"key-{child}"} for child in "abc"]
    provider = [{"vmid": 608 + i, "name": f"task-{608 + i}", "node": node,
                 "task": f"key-{child}"} for i, (node, child) in enumerate(zip("db", "ab"))]
    vm = {key: provider[0][key] for key in ("vmid", "name", "node")}
    initial = [{"phase": "create_pending", "desired": unit, "accounted": unit.copy(),
                "allocation_plan_id": "plan", "approved_by": "first", "vm": None, **child}
               for child in children]
    initial[0].update(phase="allocated", vm=vm.copy())
    partial = deepcopy(initial)
    partial[1]["phase"] = "needs_review"
    partial[2].update(phase="refused", accounted=ZERO.copy())
    released = deepcopy(partial)
    released[0].update(phase="released", accounted={**ZERO, "diskGiB": 9}, release={
        "plan_id": "release", "shutdown_verified": True, "retained_disk_gib": 8.00390625,
    })
    plan = {"id": "plan", "effect": {"capacity_revision": 0, "children": children,
                                    "per_instance": unit,
                                    "total": {key: value * 3 for key, value in unit.items()}}}
    loser = {"id": "loser", "effect": {"capacity_revision": 0}}
    shutdown = {**provider[0], "power": "stopped", "state": "released"}
    release = {"id": "release", "effect": {"kind": "release", "allocation_id": "a", "vm": vm.copy()}}

    def view(rows, consent):
        return {"allocations": rows, "consent": consent, "cluster_workers": 0,
                "authority": {"cluster_enrollment": False},
                "reserved": {key: sum(row["accounted"][key] for row in rows) for key in ZERO}}

    return {"case": BATCH, "pending": view(initial, plan), "before_release": view(partial, plan),
            "released": view(released, release), "competing_consent": loser,
            "reservation_journal": {"capacity_revision": 1, "plans": {"plan": plan, "loser": loser},
                                    "allocations": {row["allocation_id"]: row for row in initial}},
            "provider_create_effects": provider, "provider_release_effects": [shutdown],
            "shutdown_witnesses": [{**shutdown, "charged": {"ssd_gib": 8.00390625}}]}


class InfrastructureHistoryTests(unittest.TestCase):
    def test_expected_case_and_negative_controls(self):
        trial = history()
        verify_history(trial)
        self.assertEqual(negative_controls(trial), {
            "wrong_physical_host": "rejected", "adopt_unconfirmed_vm": "rejected",
            "release_wrong_child": "rejected", "erase_retained_disk": "rejected",
            "missing_shutdown_witness": "incomplete evidence",
        })
        verify_history(trial)

    def test_release_effect_without_independent_shutdown_is_incomplete(self):
        trial = history()
        trial["shutdown_witnesses"][0]["power"] = "running"
        with self.assertRaisesRegex(IncompleteHistory, "missing independent shutdown"):
            verify_history(trial)


if __name__ == "__main__":
    unittest.main()
