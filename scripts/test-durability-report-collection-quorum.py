#!/usr/bin/env python3
"""Exercise local Report capture and signed catch-up through a cluster quorum fault."""
import hashlib
import os
from pathlib import Path
import re
import sys
import tempfile
import unittest
from unittest import mock

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts/durability-e2e"))
from native_report_collection import run


def resolve_verified_af_binary(default_path):
    bin_env = os.environ.get("AF_TEST_BIN")
    sha_env = os.environ.get("AF_TEST_BIN_SHA256")
    if bin_env is None and sha_env is None:
        return Path(os.environ.get("AF_DURABILITY_BINARY", default_path))
    if not bin_env or not sha_env:
        raise ValueError("AF_TEST_BIN and AF_TEST_BIN_SHA256 must both be set and non-empty")
    path = Path(bin_env)
    if not path.is_absolute():
        raise ValueError(f"AF_TEST_BIN must be an absolute path: {bin_env!r}")
    expected = sha_env.removeprefix("sha256:")
    if not re.fullmatch(r"[0-9a-f]{64}", expected):
        raise ValueError(f"AF_TEST_BIN_SHA256 is not a lowercase 64-hex SHA-256: {sha_env!r}")
    resolved = path.resolve(strict=True)
    if not resolved.is_file():
        raise ValueError(f"AF_TEST_BIN is not a regular file: {resolved}")
    digest = hashlib.sha256()
    with resolved.open("rb") as stream:
        for chunk in iter(lambda: stream.read(65536), b""):
            digest.update(chunk)
    actual = digest.hexdigest()
    if actual != expected:
        raise ValueError(f"AF_TEST_BIN digest mismatch for {resolved}: expected {expected}, actual {actual}")
    return resolved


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
        binary = resolve_verified_af_binary(target / "debug/af")
        with trial_scratch(target) as scratch:
            trial = run(str(binary.resolve(strict=True)), ROOT, work_base=scratch, quorum_only=True)
            self.assertTrue((trial / "quorum-witness.json").is_file())
            self.assertTrue((trial / "native-after-catch-up.json").is_file())
            self.assertTrue((trial / "schedule-witness.json").is_file())


if __name__ == "__main__":
    unittest.main()
