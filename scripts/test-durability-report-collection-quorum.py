#!/usr/bin/env python3
"""Exercise local Report capture and signed catch-up through a cluster quorum fault."""
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts/durability-e2e"))
from native_report_collection import run


def trial_scratch(target):
    scratch = os.environ.get("AF_DURABILITY_SCRATCH") or os.environ.get("AF_CHECK_SCRATCH")
    prefix = "af-report-quorum-"
    if scratch:
        scratch_root = Path(scratch).resolve()
        if scratch_root.is_relative_to(ROOT):
            raise ValueError(f"quorum scratch must be outside the source tree: {scratch_root}")
        return tempfile.TemporaryDirectory(prefix=prefix, dir=scratch_root)

    # Prefer the gate's writable disk volume for the native Task's production disk floor.
    scratch_root = (target / "af-report-quorum-scratch").resolve()
    if not scratch_root.is_relative_to(ROOT):
        try:
            scratch_root.mkdir(mode=0o700, parents=True, exist_ok=True)
            return tempfile.TemporaryDirectory(prefix=prefix, dir=scratch_root)
        except OSError:
            pass

    scratch_root = Path(tempfile.gettempdir()).resolve()
    if scratch_root.is_relative_to(ROOT):
        raise ValueError(f"quorum scratch must be outside the source tree: {scratch_root}")
    return tempfile.TemporaryDirectory(prefix=prefix, dir=scratch_root)


@unittest.skipUnless(sys.platform == "linux", "native durability harness requires Linux")
class ReportCollectionQuorum(unittest.TestCase):
    def test_scratch_stays_outside_source(self):
        with tempfile.TemporaryDirectory() as directory, mock.patch.dict(os.environ, clear=True):
            base = Path(directory).resolve()
            source = base / "source"
            source.mkdir()
            target = base / "target"
            unavailable = base / "unavailable"
            unavailable.touch()
            with mock.patch(__name__ + ".ROOT", source):
                for candidate, parent in (
                    (target, target / "af-report-quorum-scratch"),
                    (source / "target", Path(tempfile.gettempdir()).resolve()),
                    (unavailable, Path(tempfile.gettempdir()).resolve()),
                ):
                    with self.subTest(target=candidate), trial_scratch(candidate) as scratch:
                        self.assertEqual(Path(scratch).parent, parent)
            self.assertEqual(list(source.iterdir()), [])

    def test_capture_and_catch_up_preserve_native_task_history(self):
        target = Path(os.environ.get("AF_GATE_NEXTEST_TARGET")
                      or os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
        binary = Path(os.environ.get("AF_DURABILITY_BINARY", target / "debug/af"))
        with trial_scratch(target) as scratch:
            trial = run(str(binary.resolve(strict=True)), ROOT, work_base=scratch, quorum_only=True)
            self.assertTrue((trial / "quorum-witness.json").is_file())
            self.assertTrue((trial / "native-after-catch-up.json").is_file())
            self.assertTrue((trial / "schedule-witness.json").is_file())


if __name__ == "__main__":
    unittest.main()
