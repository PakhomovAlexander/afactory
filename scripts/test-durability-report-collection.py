#!/usr/bin/env python3
"""Run the cold-process Report Collection case against the checked AF binary."""
import os
from pathlib import Path
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts/durability-e2e"))
from native_report_collection import run


@unittest.skipUnless(sys.platform == "linux", "native durability harness requires Linux")
class ReportCollectionDurability(unittest.TestCase):
    def test_cold_collection_crash_replay_and_task_isolation(self):
        target = Path(os.environ.get("AF_GATE_NEXTEST_TARGET",
                                     os.environ.get("CARGO_TARGET_DIR", ROOT / "target")))
        binary = Path(os.environ.get("AF_DURABILITY_BINARY", target / "debug/af"))
        scratch_root = os.environ.get("AF_DURABILITY_SCRATCH") or os.environ.get("AF_CHECK_SCRATCH")
        with tempfile.TemporaryDirectory(prefix="af-durability-cases-", dir=scratch_root) as scratch:
            trial = run(str(binary.resolve(strict=True)), ROOT, work_base=scratch)
            self.assertTrue((trial / "recovered-run.json").is_file())
            self.assertTrue((trial / "quorum-witness.json").is_file())


if __name__ == "__main__":
    unittest.main()
