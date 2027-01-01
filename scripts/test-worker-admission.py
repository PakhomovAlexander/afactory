#!/usr/bin/env python3
"""Unit and process-level contract tests for B6/B8 worker admission, linker semaphore, and umask guards."""
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parent.parent
ADMISSION_PATH = ROOT / 'scripts' / 'worker-admission.py'
LINKER_PY_PATH = ROOT / 'scripts' / 'ci-linker-wrapper.py'
LINKER_SH_PATH = ROOT / 'scripts' / 'ci-linker-wrapper.sh'
GATE_OWNER_PATH = ROOT / 'scripts' / 'gate-owner.py'
SANDBOX_RUNNER_PATH = ROOT / 'scripts' / 'run-sandbox-release-contract.py'


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


wa = _load('worker_admission', ADMISSION_PATH)
lw = _load('ci_linker_wrapper', LINKER_PY_PATH)


def _proc_alive(pid: int) -> bool:
    if sys.platform == 'linux':
        try:
            raw = Path(f'/proc/{pid}/stat').read_bytes()
            state = raw[raw.rindex(b')') + 1:].split()[0]
            return state != b'Z'
        except (FileNotFoundError, ProcessLookupError):
            return False
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def _until(predicate, timeout: float = 6.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        val = predicate()
        if val:
            return val
        time.sleep(0.02)
    raise AssertionError('condition timed out')


def _read_launched_lease(lock_path: Path) -> dict | None:
    # The supervisor rewrites metadata in place on the inode it keeps locked.
    try:
        lease = json.loads(lock_path.read_text())
    except json.JSONDecodeError:
        return None
    return lease if lease['child_pid'] is not None else None


def _spawn_patched_supervisor(
    slots_dir: Path,
    cmd: list[str],
    *,
    ram_gib: float = 16.0,
    vcpus: int = 4,
    disk_bytes: int = 80 * wa.GIB,
    inodes: int = 1_000_000,
    tmpfs_bytes: int = 16 * wa.GIB,
    max_slots: int | None = None,
    heartbeat_seconds: float = 0.1,
    env: dict | None = None,
    extra_args: list[str] | None = None,
) -> subprocess.Popen:
    """Spawn a real worker-admission.py supervisor subprocess with controlled host capacity metrics."""
    driver = (
        'import importlib.util, sys\n'
        'from unittest.mock import patch\n'
        'spec = importlib.util.spec_from_file_location("wa", sys.argv[1])\n'
        'mod = importlib.util.module_from_spec(spec)\n'
        'spec.loader.exec_module(mod)\n'
        'ram, vcpus, disk_b, inodes, tmp_b = (\n'
        '    float(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5]), int(sys.argv[6])\n'
        ')\n'
        'def fake_statvfs(path):\n'
        '    p = str(path)\n'
        '    fb = tmp_b if p == "/tmp" or p.endswith("/fake-tmp") else disk_b\n'
        '    return {"path": p, "free_bytes": fb, "free_inodes": inodes, "total_inodes": inodes * 2}\n'
        'with patch.object(mod, "detect_usable_ram_gib", return_value=ram), \\\n'
        '     patch.object(mod, "detect_vcpus", return_value=vcpus), \\\n'
        '     patch.object(mod, "statvfs_metrics", side_effect=fake_statvfs):\n'
        '    sys.exit(mod.main(sys.argv[7:]))\n'
    )
    argv = [
        'supervise',
        '--slots-dir', str(slots_dir),
        '--heartbeat-seconds', str(heartbeat_seconds),
        '--gate-owner', str(GATE_OWNER_PATH),
    ]
    if max_slots is not None:
        argv.extend(['--max-slots', str(max_slots)])
    if extra_args:
        argv.extend(extra_args)
    argv.append('--')
    argv.extend(cmd)
    run_env = dict(os.environ if env is None else env)
    return subprocess.Popen(
        [
            sys.executable, '-I', '-B', '-c', driver,
            str(ADMISSION_PATH),
            str(ram_gib), str(vcpus), str(disk_bytes), str(inodes), str(tmpfs_bytes),
            *argv,
        ],
        env=run_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def _spawn_patched_linker(
    args: list[str],
    *,
    host_ram_gib: float = 8.4,
    env: dict | None = None,
) -> subprocess.Popen:
    """Spawn ci-linker-wrapper.py with a controlled host RAM ceiling."""
    driver = (
        'import importlib.util, sys\n'
        'from unittest.mock import patch\n'
        'spec = importlib.util.spec_from_file_location("lw", sys.argv[1])\n'
        'mod = importlib.util.module_from_spec(spec)\n'
        'spec.loader.exec_module(mod)\n'
        'with patch.object(mod, "detect_host_usable_ram_gib", return_value=float(sys.argv[2])):\n'
        '    sys.exit(mod.main(sys.argv[3:]))\n'
    )
    run_env = dict(os.environ if env is None else env)
    return subprocess.Popen(
        [sys.executable, '-I', '-B', '-c', driver, str(LINKER_PY_PATH), str(host_ram_gib), *args],
        env=run_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


class AdmissionFormulasAndThresholds(unittest.TestCase):
    def test_memory_ceiling_rejects_below_4_5_gib_without_forcing_one(self):
        for low_ram in (0.5, 2.0, 3.8, 4.0, 4.49, 4.499):
            with self.subTest(ram_gib=low_ram):
                with self.assertRaises(wa.AdmissionError) as ctx:
                    wa.compute_max_link_slots(low_ram)
                self.assertEqual(ctx.exception.reason, 'insufficient_ram')
                with self.assertRaises(lw.LinkerAdmissionError) as lctx:
                    lw.compute_max_link_slots(low_ram)
                self.assertEqual(lctx.exception.reason, 'insufficient_ram')

        expected = [
            (4.5, 1),   # floor(0.60 * 4.5 / 2.5) = floor(1.08) = 1
            (8.3, 1),   # floor(0.60 * 8.3 / 2.5) = floor(1.992) = 1
            (8.4, 2),   # floor(0.60 * 8.4 / 2.5) = floor(2.016) = 2
            (12.5, 3),  # floor(0.60 * 12.5 / 2.5) = floor(3.0) = 3
            (16.0, 3),  # floor(0.60 * 16.0 / 2.5) = floor(3.84) = 3
            (32.0, 7),  # floor(0.60 * 32.0 / 2.5) = floor(7.68) = 7
        ]
        for ram_gib, slots in expected:
            with self.subTest(ram_gib=ram_gib):
                self.assertEqual(wa.compute_max_link_slots(ram_gib), slots)
                self.assertEqual(lw.compute_max_link_slots(ram_gib), slots)
                # Requested AF_LINKER_MAX_SLOTS can tighten but never exceed the RAM ceiling.
                self.assertEqual(lw.compute_max_link_slots(ram_gib, requested_max=99), slots)
                self.assertEqual(lw.compute_max_link_slots(ram_gib, requested_max=1), 1)

    def test_cargo_build_jobs_formula(self):
        self.assertEqual(wa.compute_cargo_build_jobs(8, 16.0), 8)
        self.assertEqual(wa.compute_cargo_build_jobs(8, 10.0), 5)
        self.assertEqual(wa.compute_cargo_build_jobs(4, 16.0), 4)
        self.assertEqual(wa.compute_cargo_build_jobs(4, 4.5), 2)
        self.assertEqual(wa.compute_cargo_build_jobs(1, 32.0), 1)
        self.assertEqual(wa.compute_cargo_build_jobs(4, 1.0), 1)

    def test_disk_inode_tmpfs_and_archive_reserve_thresholds(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_tmp = root / 'fake-tmp'
            fake_tmp.mkdir()

            def check(disk_b, inodes, tmp_b, archive=False):
                def fake_statvfs(path):
                    p = Path(path).resolve()
                    if p == fake_tmp.resolve():
                        return {'path': str(p), 'free_bytes': tmp_b, 'free_inodes': inodes, 'total_inodes': inodes}
                    return {'path': str(p), 'free_bytes': disk_b, 'free_inodes': inodes, 'total_inodes': inodes}

                with patch.object(wa, 'statvfs_metrics', side_effect=fake_statvfs):
                    return wa.check_disk_inodes_and_tmpfs([root], tmp_path=fake_tmp, archive_mode=archive)

            # Standard boundaries
            check(40 * wa.GIB, 500_000, 4 * wa.GIB, archive=False)
            with self.assertRaises(wa.AdmissionError) as ctx:
                check(40 * wa.GIB - 1, 500_000, 4 * wa.GIB, archive=False)
            self.assertEqual(ctx.exception.reason, 'insufficient_disk')

            # Archive mode adds explicit 4 GiB reserve (44 GiB total)
            with self.assertRaises(wa.AdmissionError) as ctx:
                check(44 * wa.GIB - 1, 500_000, 4 * wa.GIB, archive=True)
            self.assertEqual(ctx.exception.reason, 'insufficient_disk')
            check(44 * wa.GIB, 500_000, 4 * wa.GIB, archive=True)

            # Inode boundary (500,000)
            with self.assertRaises(wa.AdmissionError) as ctx:
                check(50 * wa.GIB, 499_999, 4 * wa.GIB)
            self.assertEqual(ctx.exception.reason, 'insufficient_inodes')

            # /tmp tmpfs boundary (4 GiB)
            with self.assertRaises(wa.AdmissionError) as ctx:
                check(50 * wa.GIB, 500_000, 4 * wa.GIB - 1)
            self.assertEqual(ctx.exception.reason, 'insufficient_tmpfs')

    def test_tmpdir_inside_git_worktree_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            repo = root / 'repo'
            (repo / '.git').mkdir(parents=True)
            nested = repo / 'sub' / 'tmp'
            nested.mkdir(parents=True)
            outside = root / 'outside-tmp'
            outside.mkdir()

            with self.assertRaises(wa.AdmissionError) as ctx:
                wa.validate_tmpdir_outside_git(nested)
            self.assertEqual(ctx.exception.reason, 'tmpdir_inside_git_worktree')

            # Worktree .git file (like git worktree) is also rejected.
            wt = root / 'wt'
            wt.mkdir()
            (wt / '.git').write_text('gitdir: /somewhere\n')
            with self.assertRaises(wa.AdmissionError) as ctx:
                wa.validate_tmpdir_outside_git(wt / 'scratch')
            self.assertEqual(ctx.exception.reason, 'tmpdir_inside_git_worktree')

            # Outside any Git worktree passes.
            wa.validate_tmpdir_outside_git(outside)

    def test_capability_probes_report_and_enforce_required(self):
        caps = wa.probe_capabilities(required=('git', 'loopback', 'ps'))
        self.assertTrue(caps['git'])
        self.assertTrue(caps['loopback'])
        self.assertTrue(caps['ps'])
        self.assertIn('minisign', caps)
        self.assertIn('cargo-nextest', caps)
        self.assertIn('bwrap', caps)

        with patch.object(wa.shutil, 'which', return_value=None):
            with self.assertRaises(wa.AdmissionError) as ctx:
                wa.probe_capabilities(required=('git', 'minisign'))
            self.assertEqual(ctx.exception.reason, 'missing_capability')
            self.assertIn('git', ctx.exception.detail)
            self.assertIn('minisign', ctx.exception.detail)

    def test_nested_cgroup_v2_limits_are_discovered_from_proc_self_cgroup(self):
        with tempfile.TemporaryDirectory() as tmp:
            cg_root = Path(tmp) / 'cgroup'
            leaf = cg_root / 'system.slice' / 'worker.service'
            leaf.mkdir(parents=True)
            (cg_root / 'system.slice' / 'memory.max').write_text(str(8 * wa.GIB) + '\n')
            (leaf / 'memory.max').write_text(str(6 * wa.GIB) + '\n')
            (cg_root / 'system.slice' / 'cpu.max').write_text('400000 100000\n')
            (leaf / 'cpu.max').write_text('200000 100000\n')

            dirs = [leaf, cg_root / 'system.slice', cg_root]
            with patch.object(wa.sys, 'platform', 'linux'), \
                 patch.object(wa, '_cgroup_v2_dirs', return_value=dirs), \
                 patch.object(lw.sys, 'platform', 'linux'), \
                 patch.object(lw, '_cgroup_v2_dirs', return_value=dirs), \
                 patch.object(wa.os, 'cpu_count', return_value=16), \
                 patch.object(wa.os, 'sched_getaffinity', return_value=set(range(16)), create=True):
                self.assertEqual(wa.detect_cgroup_ram_bytes(32 * wa.GIB), 6 * wa.GIB)
                self.assertEqual(lw.detect_cgroup_ram_bytes(32 * wa.GIB), 6 * wa.GIB)
                self.assertEqual(wa.detect_vcpus(), 2)

    def test_tmpdir_on_tmp_tmpfs_uses_tmpfs_threshold_not_40_gib_disk_floor(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            env = {'AF_GATE_TARGET_DIR': str(root / 'target'), 'TMPDIR': '/tmp', 'RUNNER_TEMP': str(root / 'rtemp')}
            with patch.object(wa, '_same_device', side_effect=lambda l, r: str(l) == '/tmp'):
                paths = wa.resolve_gate_disk_paths(env)
            self.assertNotIn(Path('/tmp'), paths)
            self.assertIn(Path(env['AF_GATE_TARGET_DIR']), paths)
            self.assertIn(Path(env['RUNNER_TEMP']), paths)


class LongLivedSupervisorAndUnifiedLock(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='af-wa-test-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.slots = self.root / 'slots'

    def test_lease_observation_waits_for_complete_child_metadata(self):
        self.slots.mkdir(mode=0o700)
        lease = wa.SlotLease.acquire(
            self.slots, 1, job_id='fixture', ram_reserved_gib=8.0,
            usable_ram_gib=16.0, vcpus=4, cargo_build_jobs=4,
            max_link_slots=3, capabilities={},
        )
        self.addCleanup(lease.release)
        self.assertIsNone(_read_launched_lease(lease.lock_path))
        truncate = os.ftruncate

        def observe_truncated_lease(fd, length):
            truncate(fd, length)
            with self.assertRaises(json.JSONDecodeError) as error:
                json.loads(lease.lock_path.read_text())
            self.assertEqual(error.exception.pos, 0)
            self.assertIsNone(_read_launched_lease(lease.lock_path))

        with patch.object(wa.os, 'ftruncate', side_effect=observe_truncated_lease) as observed:
            lease.update(child_pid=os.getpid())
        observed.assert_called_once()
        self.assertEqual(_read_launched_lease(lease.lock_path)['child_pid'], os.getpid())

    def test_supervisor_holds_unified_slot_lock_updates_heartbeat_and_passes_env(self):
        ready = self.root / 'child.ready'
        release = self.root / 'child.release'
        env_out = self.root / 'child.env.json'
        child_script = (
            'import json, os, pathlib, sys, time\n'
            'pathlib.Path(sys.argv[1]).write_text(json.dumps(dict(os.environ)))\n'
            'pathlib.Path(sys.argv[2]).write_text(str(os.getpid()))\n'
            'while not pathlib.Path(sys.argv[3]).exists(): time.sleep(0.02)\n'
            'sys.exit(0)\n'
        )
        gate_target = self.root / 'custom-gate-target'
        env = dict(os.environ, AF_GATE_TARGET_DIR=str(gate_target), CARGO_TARGET_DIR=str(self.root / 'other-target'))
        proc = _spawn_patched_supervisor(
            self.slots,
            [sys.executable, '-I', '-B', '-c', child_script, str(env_out), str(ready), str(release)],
            ram_gib=16.0,
            vcpus=4,
            max_slots=2,
            heartbeat_seconds=0.1,
            env=env,
        )
        try:
            lock_path = self.slots / 'slot-0' / '.af-slot.lock'
            lease_before = _until(lambda: ready.exists() and _read_launched_lease(lock_path))
            self.assertTrue(lock_path.is_file())

            # 1. Verify flock on <slot_dir>/.af-slot.lock is HELD while child is alive.
            fd = os.open(lock_path, os.O_RDONLY)
            try:
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                os.close(fd)

            # 2. Verify lease metadata and heartbeat update.
            self.assertEqual(lease_before['schema'], 'af.worker-slot-lease/1')
            self.assertEqual(lease_before['slot_id'], 0)
            self.assertEqual(lease_before['scratch_dir'], str(self.slots / 'slot-0'))
            self.assertEqual(lease_before['lock_path'], str(lock_path))
            self.assertEqual(lease_before['cargo_build_jobs'], 4)
            self.assertEqual(lease_before['max_link_slots'], 3)
            self.assertIsNotNone(lease_before['child_pid'])
            mtime_before = lock_path.stat().st_mtime_ns
            _until(lambda: lock_path.stat().st_mtime_ns > mtime_before, timeout=2.0)

            # 3. Verify child received computed env AND preserved AF_GATE_TARGET_DIR / CARGO_TARGET_DIR.
            child_env = json.loads(env_out.read_text())
            self.assertEqual(child_env['PYTHONDONTWRITEBYTECODE'], '1')
            self.assertEqual(child_env['CARGO_BUILD_JOBS'], '4')
            self.assertEqual(child_env['AF_LINKER_MAX_SLOTS'], '3')
            self.assertEqual(child_env['AF_SLOT_SCRATCH'], str(self.slots / 'slot-0'))
            self.assertEqual(child_env['AF_SLOT_LOCK_PATH'], str(lock_path))
            self.assertEqual(child_env['AF_GATE_TARGET_DIR'], str(gate_target))
            self.assertEqual(child_env['CARGO_TARGET_DIR'], str(self.root / 'other-target'))

            # 4. Concurrent reclaim MUST skip live slot-0 while reclaiming an unlocked stale slot-1.
            stale = self.slots / 'slot-1'
            stale.mkdir(mode=0o700)
            (stale / 'junk').write_text('stale')
            (stale / '.af-slot.lock').write_text('{"pid": 999999}\n')
            reclaim_res = wa.reclaim_stale_slots(self.slots)
            self.assertEqual(reclaim_res['skipped_live'], [str(self.slots / 'slot-0')])
            self.assertEqual(reclaim_res['reclaimed'], [str(stale)])
            self.assertTrue(lock_path.exists())
            self.assertFalse(stale.exists())

            # 5. Concurrent second supervisor takes slot-1; third fails with slot_unavailable (75).
            ready2 = self.root / 'child2.ready'
            proc2 = _spawn_patched_supervisor(
                self.slots,
                [sys.executable, '-I', '-B', '-c',
                 'import pathlib, sys, time; pathlib.Path(sys.argv[1]).write_text("1"); '
                 'exec("while not pathlib.Path(sys.argv[2]).exists(): time.sleep(0.02)")',
                 str(ready2), str(release)],
                ram_gib=16.0, vcpus=4, max_slots=2,
            )
            try:
                _until(lambda: ready2.exists())
                self.assertTrue((self.slots / 'slot-1' / '.af-slot.lock').is_file())
                proc3 = _spawn_patched_supervisor(
                    self.slots, [sys.executable, '-c', 'pass'],
                    ram_gib=16.0, vcpus=4, max_slots=2,
                )
                out3, err3 = proc3.communicate(timeout=10)
                self.assertEqual(proc3.returncode, 75, out3 + err3)
                self.assertIn('slot_unavailable', err3)
            finally:
                release.touch()
                proc2.communicate(timeout=10)

            out, err = proc.communicate(timeout=10)
            self.assertEqual(proc.returncode, 0, out + err)

            # 6. After supervisor exit, flock is released and slot-0 is reclaimable.
            final_reclaim = wa.reclaim_stale_slots(self.slots)
            self.assertIn(str(self.slots / 'slot-0'), final_reclaim['reclaimed'])
            self.assertFalse((self.slots / 'slot-0').exists())
        finally:
            release.touch()
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            for stream in (proc.stdout, proc.stderr):
                if stream is not None:
                    stream.close()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux PR_SET_PDEATHSIG + subreaper required')
    def test_supervisor_sigkill_reaps_surviving_detached_children_and_releases_lock(self):
        # Child spawns a detached grandchild in a new session (setsid), then sleeps.
        # Sending SIGKILL directly to the supervisor must:
        #   1) Immediately release .af-slot.lock so reclaim cleans it cleanly;
        #   2) Deliver PR_SET_PDEATHSIG(SIGTERM) to gate-owner.py, which kills & reaps
        #      both the child and the escaped grandchild.
        child_pid_file = self.root / 'child.pid'
        grand_pid_file = self.root / 'grand.pid'
        spawn_code = (
            'import os, pathlib, sys, time\n'
            'pid = os.fork()\n'
            'if pid == 0:\n'
            '    os.setsid()\n'
            '    pathlib.Path(sys.argv[2]).write_text(str(os.getpid()))\n'
            '    time.sleep(60)\n'
            '    os._exit(0)\n'
            'pathlib.Path(sys.argv[1]).write_text(str(os.getpid()))\n'
            'time.sleep(60)\n'
        )
        proc = _spawn_patched_supervisor(
            self.slots,
            [sys.executable, '-I', '-B', '-c', spawn_code, str(child_pid_file), str(grand_pid_file)],
            ram_gib=16.0, vcpus=4, max_slots=1,
        )
        try:
            _until(lambda: child_pid_file.exists() and grand_pid_file.exists())
            child_pid = int(child_pid_file.read_text())
            grand_pid = int(grand_pid_file.read_text())
            self.assertTrue(_proc_alive(child_pid))
            self.assertTrue(_proc_alive(grand_pid))

            # Hard-kill supervisor (owner death).
            os.kill(proc.pid, signal.SIGKILL)
            self.assertEqual(proc.wait(timeout=5), -signal.SIGKILL)

            # Surviving child and detached grandchild must be terminated and reaped.
            _until(lambda: not _proc_alive(child_pid) and not _proc_alive(grand_pid), timeout=6.0)

            # Unified slot lock must be released by kernel and reclaimable cleanly.
            reclaim = wa.reclaim_stale_slots(self.slots)
            self.assertEqual(reclaim['errors'], [])
            self.assertEqual(reclaim['reclaimed'], [str(self.slots / 'slot-0')])
            self.assertFalse((self.slots / 'slot-0').exists())
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            for stream in (proc.stdout, proc.stderr):
                if stream is not None:
                    stream.close()
            for pid_file in (child_pid_file, grand_pid_file):
                if pid_file.exists():
                    try:
                        os.kill(int(pid_file.read_text()), signal.SIGKILL)
                    except ProcessLookupError:
                        pass

    def test_supervisor_rejects_below_4_5_gib_ram_at_cli(self):
        proc = _spawn_patched_supervisor(
            self.slots, [sys.executable, '-c', 'pass'],
            ram_gib=4.4, vcpus=4,
        )
        out, err = proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 75, out + err)
        self.assertIn('insufficient_ram', err)

    def test_reclaim_stale_slots_never_deletes_concurrently_acquired_lockless_slot(self):
        self.slots.mkdir(mode=0o700, exist_ok=True)
        # 1. Empty old lockless slot is reclaimed atomically via rmdir.
        empty_slot = self.slots / 'slot-0'
        empty_slot.mkdir(mode=0o700)
        # 2. Non-empty old lockless slot is reclaimed via O_CREAT|O_EXCL + flock.
        junk_slot = self.slots / 'slot-1'
        junk_slot.mkdir(mode=0o700)
        (junk_slot / 'leftover').write_text('stale')
        # 3. Old lockless slot concurrently acquired by a live SlotLease right as reclaim inspects it
        #    MUST be skipped as live and MUST NEVER be renamed or deleted.
        race_slot = self.slots / 'slot-2'
        race_slot.mkdir(mode=0o700)

        live_lease = None
        real_rmdir = wa.os.rmdir

        def rmdir_with_concurrent_acquire(path, *args, **kwargs):
            nonlocal live_lease
            if not kwargs.get('dir_fd') and Path(path) == race_slot and live_lease is None:
                live_lease = wa.SlotLease._try_acquire_slot(
                    self.slots,
                    2,
                    job_id='race-worker',
                    ram_reserved_gib=4.5,
                    usable_ram_gib=16.0,
                    vcpus=4,
                    cargo_build_jobs=4,
                    max_link_slots=2,
                    capabilities={},
                    lease_ttl_seconds=60.0,
                )
                assert live_lease is not None
            return real_rmdir(path, *args, **kwargs)

        try:
            with patch.object(wa.os, 'rmdir', side_effect=rmdir_with_concurrent_acquire):
                res = wa.reclaim_stale_slots(self.slots, uninitialized_grace_seconds=0.0)
            self.assertEqual(res['errors'], [])
            self.assertIn(str(empty_slot), res['reclaimed'])
            self.assertIn(str(junk_slot), res['reclaimed'])
            self.assertEqual(res['skipped_live'], [str(race_slot)])
            self.assertFalse(empty_slot.exists())
            self.assertFalse(junk_slot.exists())
            self.assertTrue(race_slot.is_dir())
            self.assertTrue((race_slot / '.af-slot.lock').is_file())
            self.assertIsNotNone(live_lease)
            # Live lease must still hold the exclusive flock on slot-2.
            probe_fd = os.open(race_slot / '.af-slot.lock', os.O_RDONLY)
            try:
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(probe_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                os.close(probe_fd)
        finally:
            if live_lease is not None:
                live_lease.release()

    def test_try_acquire_slot_retries_on_st_nlink_zero_and_rejects_hardlink(self):
        self.slots.mkdir(mode=0o700, exist_ok=True)
        real_fstat = wa.os.fstat
        calls = {'count': 0}

        def fstat_unlink_once(fd):
            st = real_fstat(fd)
            calls['count'] += 1
            if calls['count'] == 1:
                lock_path = self.slots / 'slot-0' / '.af-slot.lock'
                lock_path.unlink()
                return real_fstat(fd)  # st_nlink == 0 after concurrent unlink
            return st

        with patch.object(wa.os, 'fstat', side_effect=fstat_unlink_once):
            lease = wa.SlotLease._try_acquire_slot(
                self.slots,
                0,
                job_id='retry-worker',
                ram_reserved_gib=4.5,
                usable_ram_gib=16.0,
                vcpus=4,
                cargo_build_jobs=4,
                max_link_slots=2,
                capabilities={},
                lease_ttl_seconds=60.0,
            )
        try:
            self.assertIsNotNone(lease)
            self.assertEqual(calls['count'], 2)
            self.assertTrue((self.slots / 'slot-0' / '.af-slot.lock').is_file())
        finally:
            if lease is not None:
                lease.release()

        # Hardlink (st_nlink > 1) must still fail closed with coordination_unavailable.
        hard_slot = self.slots / 'slot-1'
        hard_slot.mkdir(mode=0o700)
        hard_lock = hard_slot / '.af-slot.lock'
        hard_lock.write_text('x')
        hard_alias = self.root / 'hardlink-alias'
        os.link(hard_lock, hard_alias)
        with self.assertRaises(wa.AdmissionError) as ctx:
            wa.SlotLease._try_acquire_slot(
                self.slots,
                1,
                job_id='hardlink-worker',
                ram_reserved_gib=4.5,
                usable_ram_gib=16.0,
                vcpus=4,
                cargo_build_jobs=4,
                max_link_slots=2,
                capabilities={},
                lease_ttl_seconds=60.0,
            )
        self.assertEqual(ctx.exception.reason, 'coordination_unavailable')


class PortableLinkerSemaphore(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='af-linker-test-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.slot_dir = self.root / 'linker-slots'

    def test_linker_wrapper_rejects_under_4_5_gib_without_running_linker(self):
        marker = self.root / 'linker-ran'
        fake_cc = self.root / 'fake-cc'
        fake_cc.write_text(f'#!/bin/sh\ntouch "{marker}"\nexit 0\n')
        fake_cc.chmod(0o755)
        # 1. Explicit tightening below 4.5 GiB via AF_WORKER_USABLE_RAM_GIB is refused even on a 16 GiB host.
        env = dict(
            os.environ,
            AF_WORKER_USABLE_RAM_GIB='4.4',
            AF_LINKER_SLOT_DIR=str(self.slot_dir),
            AF_REAL_LINKER=str(fake_cc),
        )
        proc = _spawn_patched_linker(['-o', 'out'], host_ram_gib=16.0, env=env)
        out, err = proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 75, out + err)
        self.assertIn('insufficient_ram', err)
        self.assertFalse(marker.exists())

        # 2. AF_WORKER_USABLE_RAM_GIB can NEVER raise the ceiling above real host RAM (<4.5 GiB stays refused).
        env_inflated = dict(env, AF_WORKER_USABLE_RAM_GIB='64.0')
        proc2 = _spawn_patched_linker(['-o', 'out'], host_ram_gib=3.8, env=env_inflated)
        out2, err2 = proc2.communicate(timeout=10)
        self.assertEqual(proc2.returncode, 75, out2 + err2)
        self.assertIn('insufficient_ram', err2)
        self.assertFalse(marker.exists())

        # 3. Direct POSIX shim invocation with AF_WORKER_USABLE_RAM_GIB=4.4 refuses without running linker.
        res = subprocess.run([str(LINKER_SH_PATH), '-o', 'out'], env=env, capture_output=True, text=True)
        self.assertEqual(res.returncode, 75)
        self.assertIn('insufficient_ram', res.stderr)
        self.assertFalse(marker.exists())

    def test_linker_semaphore_bounds_concurrency_in_linker_and_exec_modes(self):
        # With 8.4 GiB -> max_link_slots = 2; cap to 1 via AF_LINKER_MAX_SLOTS=1 and launch 3 workers.
        active_file = self.root / 'active.log'
        metrics_file = self.root / 'linker-metrics.jsonl'
        worker = self.root / 'fake-linker'
        worker.write_text(
            f'#!{sys.executable}\n'
            'import fcntl, json, os, pathlib, sys, time\n'
            'log = pathlib.Path(sys.argv[1])\n'
            'lock = pathlib.Path(str(log) + ".lk")\n'
            'def bump(delta):\n'
            '    fd = os.open(lock, os.O_RDWR | os.O_CREAT, 0o600)\n'
            '    try:\n'
            '        fcntl.flock(fd, fcntl.LOCK_EX)\n'
            '        data = json.loads(log.read_text()) if log.exists() else {"cur": 0, "max": 0, "done": 0}\n'
            '        data["cur"] += delta\n'
            '        data["max"] = max(data["max"], data["cur"])\n'
            '        if delta < 0: data["done"] += 1\n'
            '        log.write_text(json.dumps(data))\n'
            '    finally:\n'
            '        os.close(fd)\n'
            'bump(1)\n'
            'time.sleep(0.15)\n'
            'bump(-1)\n'
        )
        worker.chmod(0o755)

        for mode in ('linker', 'exec'):
            with self.subTest(mode=mode):
                active_file.unlink(missing_ok=True)
                metrics_file.unlink(missing_ok=True)
                env = dict(
                    os.environ,
                    AF_WORKER_USABLE_RAM_GIB='8.4',
                    AF_LINKER_MAX_SLOTS='1',
                    AF_LINKER_SLOT_DIR=str(self.slot_dir / mode),
                    AF_LINKER_METRICS=str(metrics_file),
                    AF_REAL_LINKER=str(worker),
                )
                if mode == 'linker':
                    args = [str(active_file)]
                else:
                    args = ['--exec', '--', str(worker), str(active_file)]
                procs = [_spawn_patched_linker(args, host_ram_gib=8.4, env=env) for _ in range(3)]
                try:
                    for p in procs:
                        out, err = p.communicate(timeout=15)
                        self.assertEqual(p.returncode, 0, out + err)
                finally:
                    for p in procs:
                        if p.poll() is None:
                            p.kill()
                            p.wait(timeout=5)
                        for stream in (p.stdout, p.stderr):
                            if stream is not None:
                                stream.close()
                stats = json.loads(active_file.read_text())
                self.assertEqual(stats['done'], 3)
                self.assertEqual(stats['max'], 1, 'semaphore failed to bound concurrent links to 1')
                records = [json.loads(line) for line in metrics_file.read_text().splitlines()]
                self.assertEqual(len(records), 3)
                self.assertTrue(all(r['mode'] == mode and r['max_slots'] == 1 for r in records))

    def test_linker_wrapper_propagates_nonzero_exit_code(self):
        fake_cc = self.root / 'fail-cc'
        fake_cc.write_text('#!/bin/sh\nexit 17\n')
        fake_cc.chmod(0o755)
        env = dict(
            os.environ,
            AF_WORKER_USABLE_RAM_GIB='8.0',
            AF_LINKER_SLOT_DIR=str(self.slot_dir),
            AF_REAL_LINKER=str(fake_cc),
        )
        proc = _spawn_patched_linker(['-o', 'out'], host_ram_gib=8.0, env=env)
        out, err = proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 17, out + err)

    def test_linker_wrapper_metrics_round_trip_through_ci_release_slo(self):
        slo = _load('ci_release_slo', ROOT / 'scripts' / 'ci-release-slo.py')
        metrics_file = self.root / 'round-trip-linker-metrics.jsonl'
        fake_cc = self.root / 'fake-rust-lld'
        fake_cc.write_text('#!/bin/sh\nsleep 0.02\nexit 0\n')
        fake_cc.chmod(0o755)
        env = dict(
            os.environ,
            AF_WORKER_USABLE_RAM_GIB='8.4',
            AF_LINKER_SLOT_DIR=str(self.slot_dir / 'rt'),
            AF_LINKER_METRICS=str(metrics_file),
            AF_REAL_LINKER=str(fake_cc),
        )
        for args in (['-o', 'out'], ['--exec', '--', str(fake_cc), '-o', 'out']):
            proc = _spawn_patched_linker(args, host_ram_gib=8.4, env=env)
            out, err = proc.communicate(timeout=10)
            self.assertEqual(proc.returncode, 0, out + err)

        records = [json.loads(line) for line in metrics_file.read_text(encoding='utf-8').splitlines()]
        self.assertEqual(len(records), 2)
        for rec in records:
            self.assertEqual(rec['schema'], 'af.linker-metric/1')
            self.assertEqual(rec['label'], 'fake-rust-lld')
            self.assertIsInstance(rec['elapsed_seconds'], (int, float))
            self.assertEqual(rec['elapsed_seconds'], rec['link_seconds'])
            self.assertGreaterEqual(rec['elapsed_seconds'], 0.0)

        parsed = slo.parse_ci_step_jsonl([str(metrics_file)])
        self.assertEqual(parsed['record_count'], 2)
        self.assertEqual(parsed['phase_record_counts']['linking'], 2)
        self.assertIsNotNone(parsed['phase_totals_seconds']['linking'])
        self.assertGreater(parsed['phase_totals_seconds']['linking'], 0.0)

    def test_linker_wrapper_exec_reentrant_host_link_does_not_deadlock(self):
        metrics_file = self.root / 'reentrant-linker-metrics.jsonl'
        slot_dir = self.slot_dir / 'reentrant'
        fake_cc = self.root / 'fake-host-cc'
        fake_cc.write_text('#!/bin/sh\nexit 0\n')
        fake_cc.chmod(0o755)
        nested_builder = self.root / 'fake-zigbuild'
        nested_builder.write_text(
            f'#!/bin/sh\nset -eu\nexec "{LINKER_SH_PATH}" -o host-build-script\n'
        )
        nested_builder.chmod(0o755)
        env = dict(
            os.environ,
            AF_WORKER_USABLE_RAM_GIB='6.0',
            AF_LINKER_MAX_SLOTS='1',
            AF_LINKER_WAIT_TIMEOUT='2.0',
            AF_LINKER_SLOT_DIR=str(slot_dir),
            AF_LINKER_METRICS=str(metrics_file),
            AF_REAL_LINKER=str(fake_cc),
        )
        # Outer --exec holds the sole linker slot; nested host linker must reuse it without deadlocking.
        proc = _spawn_patched_linker(['--exec', '--', str(nested_builder)], host_ram_gib=6.0, env=env)
        out, err = proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 0, out + err)

        records = [json.loads(line) for line in metrics_file.read_text(encoding='utf-8').splitlines()]
        self.assertEqual(len(records), 2)
        inner = next(r for r in records if r['mode'] == 'linker')
        outer = next(r for r in records if r['mode'] == 'exec')
        self.assertTrue(inner.get('reentrant'))
        self.assertEqual(inner['slot_id'], outer['slot_id'])
        self.assertEqual(inner['wait_seconds'], 0.0)

        # Forged/stale AF_LINKER_SLOT_HELD_* (when no ancestor holds that slot) must NOT bypass admission.
        ready = self.root / 'holder-ready'
        blocker = self.root / 'hold-slot'
        blocker.write_text(f'#!/bin/sh\n: > "{ready}"\nsleep 1.0\nexit 0\n')
        blocker.chmod(0o755)
        holder = _spawn_patched_linker(['--exec', '--', str(blocker)], host_ram_gib=6.0, env=env)
        try:
            deadline = time.monotonic() + 5.0
            while not ready.is_file() and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertTrue(ready.is_file(), 'holder never acquired slot')
            forged_env = dict(
                env,
                AF_LINKER_WAIT_TIMEOUT='0.15',
                AF_LINKER_SLOT_HELD_DIR=str(slot_dir.resolve()),
                AF_LINKER_SLOT_HELD_ID='0',
                AF_LINKER_SLOT_HELD_PID=str(os.getpid()),  # not the actual flock holder pid
            )
            forged = _spawn_patched_linker(['-o', 'forged'], host_ram_gib=6.0, env=forged_env)
            f_out, f_err = forged.communicate(timeout=10)
            self.assertEqual(forged.returncode, 75, f_out + f_err)
            self.assertIn('linker_slot_timeout', f_err)
        finally:
            holder.communicate(timeout=10)


class UmaskAndVerifyIntegration(unittest.TestCase):
    def test_umask_matrix_0077_0022_0002_in_sandbox_runner(self):
        # Exercises worker-admission.py, verify-body.sh, and ci-linker-wrapper.sh across 0077/0022/0002
        # inside a .git-free private 0700 sandbox copy of the repo.
        res = subprocess.run(
            [sys.executable, '-I', str(SANDBOX_RUNNER_PATH), '--umask-matrix-only'],
            cwd=ROOT, capture_output=True, text=True, timeout=60,
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

    def test_verify_body_preserves_af_gate_target_dir_precedence(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            scripts = root / 'scripts'
            scripts.mkdir()
            for name in ('verify-body.sh', 'worker-admission.py'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            (root / 'bin').mkdir()
            calls = root / 'calls.json'
            make = root / 'bin' / 'make'
            make.write_text(
                f'#!{sys.executable}\n'
                'import json, os, pathlib\n'
                'cur_umask = os.umask(0o022); os.umask(cur_umask)\n'
                'pathlib.Path(os.environ["CALLS"]).write_text(json.dumps({\n'
                '  "CARGO_TARGET_DIR": os.environ["CARGO_TARGET_DIR"],\n'
                '  "AF_GATE_NEXTEST_TARGET": os.environ["AF_GATE_NEXTEST_TARGET"],\n'
                '  "PYTHONDONTWRITEBYTECODE": os.environ.get("PYTHONDONTWRITEBYTECODE"),\n'
                '  "CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS"),\n'
                '  "umask": f"{cur_umask:04o}",\n'
                '}))\n'
            )
            make.chmod(0o755)
            base_env = {
                'PATH': f"{root / 'bin'}{os.pathsep}{os.environ['PATH']}",
                'HOME': str(root / 'home'),
                'XDG_CACHE_HOME': str(root / 'xdg-cache'),
                'CALLS': str(calls),
            }
            (root / 'home').mkdir()

            # 1. AF_GATE_TARGET_DIR wins over CARGO_TARGET_DIR and XDG_CACHE_HOME.
            gate_dir = root / 'gate-wins'
            cargo_dir = root / 'cargo-second'
            res = subprocess.run(
                ['bash', '-c', 'umask 0002 && exec bash "$1"', 't', str(scripts / 'verify-body.sh')],
                cwd=root,
                env={**base_env, 'AF_GATE_TARGET_DIR': str(gate_dir), 'CARGO_TARGET_DIR': str(cargo_dir)},
                capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            obs1 = json.loads(calls.read_text())
            self.assertEqual(obs1['CARGO_TARGET_DIR'], str(gate_dir))
            self.assertEqual(obs1['AF_GATE_NEXTEST_TARGET'], str(gate_dir))
            self.assertEqual(obs1['PYTHONDONTWRITEBYTECODE'], '1')
            self.assertTrue(int(obs1['CARGO_BUILD_JOBS']) >= 1)
            self.assertEqual(obs1['umask'], '0022')

            # 2. Without AF_GATE_TARGET_DIR, CARGO_TARGET_DIR wins over XDG_CACHE_HOME; 0077 preserved.
            res = subprocess.run(
                ['bash', '-c', 'umask 0077 && exec bash "$1"', 't', str(scripts / 'verify-body.sh')],
                cwd=root,
                env={**base_env, 'CARGO_TARGET_DIR': str(cargo_dir)},
                capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            obs2 = json.loads(calls.read_text())
            self.assertEqual(obs2['CARGO_TARGET_DIR'], str(cargo_dir))
            self.assertEqual(obs2['umask'], '0077')

            # 3. Without either, falls back to XDG_CACHE_HOME/af/gate-target.
            res = subprocess.run(
                ['bash', str(scripts / 'verify-body.sh')],
                cwd=root, env=base_env, capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            obs3 = json.loads(calls.read_text())
            self.assertEqual(obs3['CARGO_TARGET_DIR'], str(root / 'xdg-cache' / 'af' / 'gate-target'))

    def test_verify_sh_and_workflows_wire_supervisor_and_linker_wrapper(self):
        verify_sh = (ROOT / 'scripts/verify.sh').read_text()
        self.assertEqual(
            verify_sh.splitlines()[-1],
            'exec python3 "$scripts_dir/worker-admission.py" supervise '
            '--gate-owner "$scripts_dir/gate-owner.py" -- bash "$scripts_dir/verify-body.sh" "$@"',
        )

        validate = (ROOT / '.github/workflows/validate.yml').read_text()
        self.assertIn('scripts/worker-admission.py supervise', validate)
        self.assertIn('CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=$PWD/scripts/ci-linker-wrapper.sh', validate)
        self.assertIn('CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=$PWD/scripts/ci-linker-wrapper.sh', validate)
        self.assertIn('-C link-arg=-fuse-ld=lld -C link-arg=-Wl,--threads=2', validate)
        # Ensure --threads=2 is scoped strictly to x86_64-unknown-linux-gnu, never global RUSTFLAGS.
        for line in validate.splitlines():
            if '--threads=2' in line:
                self.assertIn('CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS', line)

        release = (ROOT / '.github/workflows/release.yml').read_text()
        self.assertIn('scripts/worker-admission.py supervise', release)
        self.assertIn('scripts/ci-linker-wrapper.py --exec --', release)
        self.assertIn('CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER="$PWD/scripts/ci-linker-wrapper.sh"', release)


class ProcessGroupSupervisionAndUsernsTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix='af-pgroup-sup-')
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def _spawn_leader_with_child(self, *, child_ignores_term: bool, leader_exits_immediately: bool):
        pid_file = self.root / f'child-{time.monotonic_ns()}.pid'
        child_code = (
            'import os, pathlib, signal, time\n'
            + ('signal.signal(signal.SIGTERM, signal.SIG_IGN)\n' if child_ignores_term else '')
            + f'pathlib.Path({str(pid_file)!r}).write_text(str(os.getpid()))\n'
            'time.sleep(30)\n'
        )
        leader_code = (
            'import subprocess, sys, time\n'
            f'subprocess.Popen([sys.executable, "-c", {child_code!r}])\n'
            + ('sys.exit(0)\n' if leader_exits_immediately else 'time.sleep(30)\n')
        )
        leader = subprocess.Popen(
            [sys.executable, '-c', leader_code],
            process_group=0,
        )
        child_pid = _until(
            lambda: int(pid_file.read_text().strip()) if pid_file.is_file() and pid_file.read_text().strip() else None,
            timeout=5.0,
        )
        self.assertIsNotNone(child_pid, 'child process never started')
        return leader, child_pid

    def test_pgroup_supervision_waits_for_sigterm_ignoring_child_after_leader_exits(self):
        leader, child_pid = self._spawn_leader_with_child(
            child_ignores_term=True,
            leader_exits_immediately=False,
        )
        cancelled: list[int] = []

        def _trigger_cancel():
            time.sleep(0.05)
            cancelled.append(signal.SIGTERM)

        t = threading.Thread(target=_trigger_cancel, daemon=True)
        t.start()
        start = time.monotonic()
        try:
            code = wa._supervise_process_group(
                leader,
                cancelled,
                drain_seconds=0.1,
                term_seconds=0.25,
                kill_seconds=2.0,
                poll_seconds=0.02,
            )
            elapsed = time.monotonic() - start
        finally:
            try:
                os.killpg(leader.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            if leader.poll() is None:
                leader.wait(timeout=5)
        t.join(timeout=2)

        self.assertEqual(code, -signal.SIGTERM)
        self.assertGreaterEqual(elapsed, 0.20, 'must not return early when leader dies before child')
        self.assertFalse(_proc_alive(child_pid), 'SIGTERM-ignoring child survived PGID teardown')
        self.assertFalse(wa._pgroup_alive(leader.pid), 'process group still alive after return')

    def test_pgroup_supervision_reaps_lingering_orphan_after_normal_leader_exit(self):
        leader, child_pid = self._spawn_leader_with_child(
            child_ignores_term=True,
            leader_exits_immediately=True,
        )
        try:
            code = wa._supervise_process_group(
                leader,
                [],
                drain_seconds=0.15,
                term_seconds=0.15,
                kill_seconds=2.0,
                poll_seconds=0.02,
            )
        finally:
            try:
                os.killpg(leader.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            if leader.poll() is None:
                leader.wait(timeout=5)

        self.assertEqual(code, 125)
        self.assertFalse(_proc_alive(child_pid), 'lingering orphan child survived normal-exit drain')
        self.assertFalse(wa._pgroup_alive(leader.pid), 'process group still alive after return')

    def test_pgroup_supervision_finally_kills_group_even_when_leader_already_exited(self):
        leader, child_pid = self._spawn_leader_with_child(
            child_ignores_term=True,
            leader_exits_immediately=True,
        )
        _until(lambda: leader.poll() is not None, timeout=5.0)
        self.assertIsNotNone(leader.poll(), 'leader should already have exited')
        self.assertTrue(_proc_alive(child_pid))

        real_sleep = time.sleep
        calls = {'n': 0}

        def _boom_once(secs):
            calls['n'] += 1
            if calls['n'] == 1:
                raise RuntimeError('simulated supervision interruption')
            real_sleep(secs)

        try:
            with patch.object(wa.time, 'sleep', side_effect=_boom_once):
                with self.assertRaisesRegex(RuntimeError, 'simulated supervision interruption'):
                    wa._supervise_process_group(
                        leader,
                        [],
                        drain_seconds=5.0,
                        term_seconds=5.0,
                        kill_seconds=2.0,
                        poll_seconds=0.02,
                    )
        finally:
            try:
                os.killpg(leader.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            if leader.poll() is None:
                leader.wait(timeout=5)

        self.assertFalse(_proc_alive(child_pid), 'finally block must SIGKILL surviving PGID members even after leader exit')
        self.assertFalse(wa._pgroup_alive(leader.pid))

    def test_verify_directory_safety_userns_overflowuid_guard(self):
        fake_stat_sticky_65534 = os.stat_result((stat.S_IFDIR | 0o1777, 0, 0, 1, 65534, 65534, 0, 0, 0, 0))
        fake_stat_nosticky_65534 = os.stat_result((stat.S_IFDIR | 0o0777, 0, 0, 1, 65534, 65534, 0, 0, 0, 0))
        fake_stat_other_uid = os.stat_result((stat.S_IFDIR | 0o1777, 0, 0, 1, 1000, 1000, 0, 0, 0, 0))

        # Outside userns (overflow helper returns None): 65534 is rejected.
        with patch.object(wa.os, 'lstat', return_value=fake_stat_sticky_65534), \
                patch.object(wa, '_linux_unmapped_root_overflow_uid', return_value=None):
            with self.assertRaises(wa.AdmissionError):
                wa._verify_directory_safety(Path('/tmp'), require_root=True)

        # Inside unmapped-root userns (overflow helper returns 65534): sticky 65534 is accepted,
        # non-sticky 65534 and non-overflow UID 1000 are still rejected.
        with patch.object(wa.os, 'lstat', return_value=fake_stat_sticky_65534), \
                patch.object(wa, '_linux_unmapped_root_overflow_uid', return_value=65534):
            wa._verify_directory_safety(Path('/tmp'), require_root=True)

        with patch.object(wa.os, 'lstat', return_value=fake_stat_nosticky_65534), \
                patch.object(wa, '_linux_unmapped_root_overflow_uid', return_value=65534):
            with self.assertRaises(wa.AdmissionError):
                wa._verify_directory_safety(Path('/tmp'), require_root=True)

        with patch.object(wa.os, 'lstat', return_value=fake_stat_other_uid), \
                patch.object(wa, '_linux_unmapped_root_overflow_uid', return_value=65534):
            with self.assertRaises(wa.AdmissionError):
                wa._verify_directory_safety(Path('/tmp'), require_root=True)


if __name__ == '__main__':
    unittest.main()
