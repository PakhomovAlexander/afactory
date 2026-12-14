"""Native regression for the host-selected MSVC launcher. Run on Windows."""

import contextlib
import ctypes
import json
import os
from pathlib import Path
import queue
import re
import subprocess
import threading
import unittest

PHASES = ("profile", "directory", "image", "running")
PROOF = {"raw_socket_denied": True, "read_only_mapping": True, "job_kill": True}


@unittest.skipUnless(os.name == "nt", "requires Windows AppContainer, WFP and JobObjects")
class WindowsCleanup(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.helper = Path(os.environ["AF_WIN_CONFINEMENT_HELPER"]).resolve(strict=True)
        cls.staging_root = Path(os.environ["LOCALAPPDATA"])

    @contextlib.contextmanager
    def launch(self, phase):
        child = subprocess.Popen(
            [str(self.helper), str(512 * 1024 * 1024), "", str(self.helper),
             "--cleanup-probe", phase],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env={},
        )
        lines = queue.Queue()
        reader = threading.Thread(target=lambda: lines.put(child.stderr.readline()), daemon=True)
        reader.start()
        try:
            line = lines.get(timeout=15).decode("ascii").strip()
            marker = re.fullmatch(
                rf"cleanup-probe {phase} (af\.worker\.[0-9a-fA-F-]{{36}})", line,
            )
            self.assertIsNotNone(marker, line)
            yield child, marker[1]
        finally:
            if child.poll() is None:
                child.kill()
            reader.join(timeout=10)
            self.assertFalse(reader.is_alive(), "launcher pipes stayed open")
            child.communicate(timeout=10)

    def assert_removed(self, name):
        with self.assertRaises(FileNotFoundError):
            (self.staging_root / name).lstat()

        # A fresh create succeeds only after the earlier registration is gone.
        # Delete solely the profile this assertion successfully created.
        userenv = ctypes.WinDLL("userenv")
        sid = ctypes.c_void_p()
        status = userenv.CreateAppContainerProfile(
            ctypes.c_wchar_p(name), "AF cleanup regression", "Cleanup verification",
            None, 0, ctypes.byref(sid),
        )
        self.assertEqual(status, 0, f"cannot recreate {name}: {status:#x}")
        try:
            self.assertEqual(userenv.DeleteAppContainerProfile(ctypes.c_wchar_p(name)), 0)
        finally:
            ctypes.WinDLL("advapi32").FreeSid(sid)

    def test_normal_exit_removes_profile_and_image(self):
        with self.launch("normal") as (child, name):
            output, errors = child.communicate(timeout=10)
            self.assertEqual(child.returncode, 0, errors)
            self.assertEqual(int.from_bytes(output[:4], "big"), len(output[4:]))
            self.assertEqual(json.loads(output[4:]), PROOF)
            self.assert_removed(name)

    def test_forced_cancellation_at_each_allocation(self):
        for phase in PHASES:
            with self.subTest(phase=phase), self.launch(phase) as (child, name):
                child.kill()
                child.communicate(timeout=10)
                self.assertNotEqual(child.returncode, 0)
                self.assert_removed(name)

    def test_timeout_cleanup_preserves_concurrent_run(self):
        with self.launch("running") as (child, name):
            with self.launch("image") as (other, other_name):
                self.assertNotEqual(name, other_name)
                with self.assertRaises(subprocess.TimeoutExpired):
                    child.wait(timeout=0.1)
                child.kill()
                child.communicate(timeout=10)
                self.assertNotEqual(child.returncode, 0)
                self.assert_removed(name)
                self.assertIsNone(other.poll())
                self.assertTrue((self.staging_root / other_name / "worker.exe").is_file())
                other.kill()
                other.communicate(timeout=10)
                self.assert_removed(other_name)


if __name__ == "__main__":
    unittest.main(verbosity=2)
