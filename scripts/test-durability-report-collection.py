#!/usr/bin/env python3
"""Run the cold-process Report Collection case against the checked AF binary."""
import hashlib
import os
from pathlib import Path
import re
import sys
import tempfile
import unittest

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


@unittest.skipUnless(sys.platform == "linux", "native durability harness requires Linux")
class ReportCollectionDurability(unittest.TestCase):
    def test_cold_collection_crash_replay_and_task_isolation(self):
        target = Path(os.environ.get("AF_GATE_NEXTEST_TARGET",
                                     os.environ.get("CARGO_TARGET_DIR", ROOT / "target")))
        binary = resolve_verified_af_binary(target / "debug/af")
        scratch_root = os.environ.get("AF_DURABILITY_SCRATCH") or os.environ.get("AF_CHECK_SCRATCH")
        with tempfile.TemporaryDirectory(prefix="af-durability-cases-", dir=scratch_root) as scratch:
            trial = run(str(binary.resolve(strict=True)), ROOT, work_base=scratch)
            self.assertTrue((trial / "recovered-run.json").is_file())
            self.assertTrue((trial / "quorum-witness.json").is_file())


if __name__ == "__main__":
    unittest.main()
