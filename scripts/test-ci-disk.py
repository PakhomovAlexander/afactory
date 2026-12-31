#!/usr/bin/env python3
"""CI disk provisioning tests: fake privilege commands, real filesystem safety checks."""
import contextlib
import fcntl
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parent.parent
TOOL = ROOT / 'scripts/ci-disk.py'
SPEC = importlib.util.spec_from_file_location('ci_disk', TOOL)
disk = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(disk)


class CiDisk(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.slots_root = self.root / 'worker-slots'
        self.env = dict(GITHUB_ACTIONS='true', RUNNER_OS='Linux',
                        RUNNER_ENVIRONMENT='github-hosted', ImageOS='ubuntu24')
        for name in ('GITHUB_WORKSPACE', 'RUNNER_TEMP', 'HOME', 'RUNNER_TOOL_CACHE'):
            path = self.root / name
            path.mkdir()
            (path / 'keep').write_text('protected')
            self.env[name] = str(path)
        self.sdks = (self.root / 'android', self.root / 'dotnet', self.root / 'swift',
                     self.root / 'jvm', self.root / 'az', self.root / 'powershell')
        for path in self.sdks:
            path.mkdir()
            (path / 'payload').write_text('SDK')

    def prepare(self, free=41 * disk.GIB, command=None, *,
                inodes=1_000_000, tmpfs_free=8 * disk.GIB, archive_mode=False, env=None):
        target_env = self.env if env is None else env
        with (patch.object(disk.platform, 'system', return_value='Linux'),
              patch.object(disk, 'UNUSED_SDKS', self.sdks),
              patch.object(disk.subprocess, 'run', side_effect=command) as run,
              patch.object(disk.shutil, 'disk_usage') as usage,
              patch.object(disk, 'free_inodes', return_value=inodes),
              patch.object(disk, 'tmpfs_free_bytes', return_value=tmpfs_free),
              contextlib.redirect_stdout(io.StringIO()) as output):
            usage.return_value.free = free
            disk.prepare(target_env, archive_mode=archive_mode, slots_root=self.slots_root)
        return run, output.getvalue()

    def test_only_fixed_unused_sdk_payloads_are_eligible(self):
        self.assertEqual(tuple(map(str, disk.UNUSED_SDKS)), (
            '/usr/local/lib/android', '/usr/share/dotnet', '/usr/local/.ghcup', '/opt/ghc',
            '/usr/share/swift', '/usr/lib/jvm', '/opt/az', '/opt/microsoft/powershell'))

    def test_local_mac_self_hosted_and_unknown_images_never_dispatch_commands(self):
        # Run the actual entrypoint: even a fake sudo must never be reached.
        fakebin = self.root / 'bin'
        fakebin.mkdir()
        marker = self.root / 'called'
        for name in ('sudo', 'df'):
            tool = fakebin / name
            tool.write_text('#!/bin/sh\nprintf called > "$MARKER"\nexit 99\n')
            tool.chmod(0o755)
        cases = ({}, {'RUNNER_OS': 'macOS'}, {'GITHUB_ACTIONS': 'false'},
                 {'RUNNER_ENVIRONMENT': 'self-hosted'}, {'ImageOS': 'unknown'})
        for changes in cases:
            env = dict(self.env, PATH=str(fakebin), MARKER=str(marker))
            if not changes:
                env.pop('GITHUB_ACTIONS')
            env.update(changes)
            result = subprocess.run([sys.executable, '-I', str(TOOL)], env=env,
                                    text=True, capture_output=True, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('skipped', result.stdout)
            self.assertFalse(marker.exists())
        with patch.object(disk.platform, 'system', return_value='Darwin'):
            self.assertFalse(disk.hosted_linux(self.env))

    def test_hosted_cleanup_skips_sdk_removal_when_headroom_already_satisfied(self):
        run, output = self.prepare(free=41 * disk.GIB)
        self.assertEqual([call.args[0] for call in run.call_args_list], [
            ['df', '-h', '--', '/', self.env['GITHUB_WORKSPACE'], self.env['RUNNER_TEMP']],
            ['df', '-h', '--', '/', self.env['GITHUB_WORKSPACE'], self.env['RUNNER_TEMP']],
        ])
        self.assertIn('skipping SDK cleanup', output)
        for sdk in self.sdks:
            self.assertTrue((sdk / 'payload').exists())
        for name in ('GITHUB_WORKSPACE', 'RUNNER_TEMP', 'HOME', 'RUNNER_TOOL_CACHE'):
            self.assertEqual((Path(self.env[name]) / 'keep').read_text(), 'protected')

    def test_hosted_cleanup_has_before_after_diagnostics_and_exact_commands(self):
        removed = []

        def command(argv, **kwargs):
            if argv[0] == 'sudo':
                removed.append(argv[-1])

        def usage(_path):
            free = 41 * disk.GIB if len(removed) >= len(self.sdks) else 20 * disk.GIB
            return type('U', (), {'free': free})()

        with (patch.object(disk.platform, 'system', return_value='Linux'),
              patch.object(disk, 'UNUSED_SDKS', self.sdks),
              patch.object(disk.subprocess, 'run', side_effect=command) as run,
              patch.object(disk.shutil, 'disk_usage', side_effect=usage),
              patch.object(disk, 'free_inodes', return_value=1_000_000),
              patch.object(disk, 'tmpfs_free_bytes', return_value=8 * disk.GIB),
              contextlib.redirect_stdout(io.StringIO()) as output):
            disk.prepare(self.env, slots_root=self.slots_root)
        text = output.getvalue()
        self.assertEqual([call.args[0] for call in run.call_args_list], [
            ['df', '-h', '--', '/', self.env['GITHUB_WORKSPACE'], self.env['RUNNER_TEMP']],
            *[['sudo', '-n', 'rm', '-rf', '--one-file-system', '--', str(p)] for p in self.sdks],
            ['df', '-h', '--', '/', self.env['GITHUB_WORKSPACE'], self.env['RUNNER_TEMP']],
        ])
        self.assertTrue(all(call.kwargs == {'check': True} for call in run.call_args_list))
        self.assertIn('before SDK cleanup', text)
        self.assertIn('after SDK cleanup', text)
        self.assertIn('free=41.0 GiB; reclaimed=21.0 GiB', text)
        for name in ('GITHUB_WORKSPACE', 'RUNNER_TEMP', 'HOME', 'RUNNER_TOOL_CACHE'):
            self.assertEqual((Path(self.env[name]) / 'keep').read_text(), 'protected')

    def test_hosted_cleanup_stops_once_headroom_threshold_is_reached(self):
        removed = []

        def command(argv, **kwargs):
            if argv[0] == 'sudo':
                removed.append(argv[-1])

        def usage(_path):
            free = 41 * disk.GIB if len(removed) >= 2 else 20 * disk.GIB
            return type('U', (), {'free': free})()

        with (patch.object(disk.platform, 'system', return_value='Linux'),
              patch.object(disk, 'UNUSED_SDKS', self.sdks),
              patch.object(disk.subprocess, 'run', side_effect=command) as run,
              patch.object(disk.shutil, 'disk_usage', side_effect=usage),
              patch.object(disk, 'free_inodes', return_value=1_000_000),
              patch.object(disk, 'tmpfs_free_bytes', return_value=8 * disk.GIB),
              contextlib.redirect_stdout(io.StringIO()) as output):
            disk.prepare(self.env, slots_root=self.slots_root)
        self.assertEqual([Path(p) for p in removed], list(self.sdks[:2]))
        self.assertIn('stopping SDK cleanup', output.getvalue())
        self.assertEqual(len(run.call_args_list), 4)  # df + 2 sudo + df

    def test_missing_sdk_is_skipped_without_broadening_cleanup(self):
        self.sdks = (self.root / 'absent',)
        with (patch.object(disk.platform, 'system', return_value='Linux'),
              patch.object(disk, 'UNUSED_SDKS', self.sdks),
              patch.object(disk.subprocess, 'run') as run,
              patch.object(disk.shutil, 'disk_usage', side_effect=[
                  *[SimpleNamespace(free=20 * disk.GIB)] * 3,
                  *[SimpleNamespace(free=41 * disk.GIB)] * 3,
              ]),
              patch.object(disk, 'free_inodes', return_value=1_000_000),
              patch.object(disk, 'tmpfs_free_bytes', return_value=8 * disk.GIB),
              contextlib.redirect_stdout(io.StringIO()) as output):
            disk.prepare(self.env, slots_root=self.slots_root)
        self.assertEqual(len(run.call_args_list), 2)  # Only df, never sudo.
        self.assertTrue(all(call.args[0][0] == 'df' for call in run.call_args_list))
        self.assertNotIn('skipping SDK cleanup', output.getvalue())
        self.assertIn('free=41.0 GiB', output.getvalue())

    def test_less_than_build_headroom_plus_production_floor_fails(self):
        with self.assertRaisesRegex(ValueError, '40 GiB free before build'):
            self.prepare(free=40 * disk.GIB - 1)
        self.prepare(free=40 * disk.GIB)

    def test_archive_mode_requires_additional_4_gib_reserve(self):
        with self.assertRaisesRegex(ValueError, '44 GiB'):
            self.prepare(free=44 * disk.GIB - 1, archive_mode=True)
        self.prepare(free=44 * disk.GIB, archive_mode=True)
        env_archive = dict(self.env, AF_ARCHIVE_MODE='1')
        with self.assertRaisesRegex(ValueError, '44 GiB'):
            self.prepare(free=43 * disk.GIB, env=env_archive)
        self.prepare(free=44 * disk.GIB, env=env_archive)

    def test_insufficient_inodes_triggers_cleanup_and_fails_closed(self):
        with self.assertRaisesRegex(ValueError, 'insufficient_inodes'):
            self.prepare(free=50 * disk.GIB, inodes=disk.REQUIRED_FREE_INODES - 1)
        self.prepare(free=50 * disk.GIB, inodes=disk.REQUIRED_FREE_INODES)

    def test_insufficient_tmpfs_fails_closed(self):
        with self.assertRaisesRegex(ValueError, 'insufficient_tmpfs'):
            self.prepare(free=50 * disk.GIB, tmpfs_free=4 * disk.GIB - 1)
        self.prepare(free=50 * disk.GIB, tmpfs_free=4 * disk.GIB)

    def test_check_only_verifies_bytes_inodes_tmpfs_without_sudo(self):
        with (patch.object(disk.shutil, 'disk_usage', return_value=SimpleNamespace(free=50 * disk.GIB)),
              patch.object(disk, 'free_inodes', return_value=600_000),
              patch.object(disk, 'tmpfs_free_bytes', return_value=6 * disk.GIB),
              patch.object(disk.subprocess, 'run') as run):
            disk.prepare({}, check_only=True)
            run.assert_not_called()
        with (patch.object(disk.shutil, 'disk_usage', return_value=SimpleNamespace(free=50 * disk.GIB)),
              patch.object(disk, 'free_inodes', return_value=499_999),
              patch.object(disk, 'tmpfs_free_bytes', return_value=6 * disk.GIB)):
            with self.assertRaisesRegex(ValueError, 'insufficient_inodes'):
                disk.prepare({}, check_only=True)

    def test_reclaim_skips_live_locked_slot_and_reclaims_crashed_slot(self):
        slots = self.root / 'slots'
        slots.mkdir(mode=0o700)
        live_slot = slots / 'slot-0'
        live_slot.mkdir(mode=0o700)
        (live_slot / 'active-scratch.tmp').write_text('in-use')
        live_lock = live_slot / '.af-slot.lock'
        live_lock.write_text('{"pid": 1}\n')

        crashed_slot = slots / 'slot-1'
        crashed_slot.mkdir(mode=0o700)
        (crashed_slot / 'stale-scratch.tmp').write_text('orphan')
        crashed_lock = crashed_slot / '.af-slot.lock'
        crashed_lock.write_text('{"pid": 999999}\n')

        # Spawn a real child holding fcntl.flock on slot-0/.af-slot.lock.
        ready = self.root / 'locked.ready'
        release = self.root / 'locked.release'
        holder_code = (
            'import fcntl, os, pathlib, sys, time\n'
            'fd = os.open(sys.argv[1], os.O_RDWR)\n'
            'fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)\n'
            'pathlib.Path(sys.argv[2]).write_text("locked")\n'
            'while not pathlib.Path(sys.argv[3]).exists(): time.sleep(0.02)\n'
        )
        holder = subprocess.Popen(
            [sys.executable, '-I', '-c', holder_code, str(live_lock), str(ready), str(release)]
        )
        try:
            deadline = time.monotonic() + 5.0
            while not ready.exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue(ready.exists(), 'holder failed to acquire lock')

            report = disk.reclaim_unlocked_worker_slots(slots)
            self.assertEqual(report['errors'], [])
            self.assertEqual(report['skipped_live'], [str(live_slot)])
            self.assertEqual(report['reclaimed'], [str(crashed_slot)])
            # Live slot and its scratch MUST survive completely untouched.
            self.assertTrue((live_slot / 'active-scratch.tmp').exists())
            self.assertFalse(crashed_slot.exists())

            # Hard-kill holder (simulated crash): kernel releases flock; reclaim now cleans slot-0.
            holder.kill()
            holder.wait(timeout=5)
            report2 = disk.reclaim_unlocked_worker_slots(slots)
            self.assertEqual(report2['errors'], [])
            self.assertEqual(report2['reclaimed'], [str(live_slot)])
            self.assertFalse(live_slot.exists())
        finally:
            release.touch()
            if holder.poll() is None:
                holder.kill()
                holder.wait(timeout=5)

    def test_reclaim_refuses_symlink_lock_and_symlink_root(self):
        target_dir = self.root / 'real-dir'
        target_dir.mkdir()
        link_root = self.root / 'link-slots'
        link_root.symlink_to(target_dir, target_is_directory=True)
        with self.assertRaisesRegex(ValueError, 'symlink'):
            disk.reclaim_unlocked_worker_slots(link_root)

        slots = self.root / 'safe-slots'
        slots.mkdir(mode=0o700)
        slot0 = slots / 'slot-0'
        slot0.mkdir(mode=0o700)
        outside = self.root / 'outside.txt'
        outside.write_text('keep')
        (slot0 / '.af-slot.lock').symlink_to(outside)
        report = disk.reclaim_unlocked_worker_slots(slots)
        self.assertTrue(report['errors'])
        self.assertTrue(outside.exists())
        self.assertTrue(slot0.exists())

    def test_each_filesystem_must_have_headroom(self):
        with (patch.object(disk, 'diagnostics', return_value={
                Path('/'): 50 * disk.GIB,
                Path(self.env['GITHUB_WORKSPACE']): 50 * disk.GIB,
                Path(self.env['RUNNER_TEMP']): 9 * disk.GIB}),
              self.assertRaisesRegex(ValueError, '40 GiB free before build')):
            self.prepare()

    def test_missing_or_relative_runner_paths_refuse_before_commands(self):
        for name in ('GITHUB_WORKSPACE', 'RUNNER_TEMP', 'HOME', 'RUNNER_TOOL_CACHE'):
            for value in ('', 'relative', str(self.root / 'missing')):
                with self.subTest(name=name, value=value):
                    env = dict(self.env, **{name: value})
                    with self.assertRaisesRegex(ValueError, name):
                        disk.protected_paths(env)

    def test_protected_state_and_its_ancestors_or_descendants_are_refused(self):
        for sdk in self.sdks:
            for protected in (sdk, sdk / 'workspace', sdk.parent):
                with (patch.object(disk, 'UNUSED_SDKS', self.sdks),
                      self.assertRaisesRegex(ValueError, 'overlaps protected')):
                    disk.cleanup_paths([protected])
        # Resolved aliases to the checkout cannot bypass overlap protection.
        alias = self.root / 'workspace-alias'
        alias.symlink_to(self.sdks[1], target_is_directory=True)
        self.env['GITHUB_WORKSPACE'] = str(alias)
        with (patch.object(disk, 'UNUSED_SDKS', self.sdks),
              self.assertRaisesRegex(ValueError, 'overlaps protected')):
            disk.cleanup_paths(disk.protected_paths(self.env))

    def test_symlink_leaf_dangling_link_and_ancestor_refuse_before_any_cleanup(self):
        link = self.root / 'link'
        for target in (self.sdks[0], self.root / 'missing'):
            link.symlink_to(target, target_is_directory=True)
            for path in (link, link / 'child'):
                self.sdks = (self.root / 'android', path)
                with (patch.object(disk.platform, 'system', return_value='Linux'),
                      patch.object(disk, 'UNUSED_SDKS', self.sdks),
                      patch.object(disk.subprocess, 'run') as run,
                      self.assertRaisesRegex(ValueError, 'symlink')):
                    disk.prepare(self.env, slots_root=self.slots_root)
                run.assert_not_called()
            link.unlink()

    def test_mounts_and_non_directory_payloads_are_refused(self):
        with (patch.object(Path, 'is_mount', return_value=True),
              patch.object(disk, 'UNUSED_SDKS', self.sdks),
              self.assertRaisesRegex(ValueError, 'ordinary directory')):
            disk.cleanup_paths([])
        file = self.root / 'file'
        file.write_text('keep')
        with (patch.object(disk, 'UNUSED_SDKS', (file,)),
              self.assertRaisesRegex(ValueError, 'ordinary directory')):
            disk.cleanup_paths([])

    def test_failed_cleanup_is_fatal_and_still_prints_after_diagnostics(self):
        calls = []

        def command(argv, **kwargs):
            calls.append(argv)
            if argv[0] == 'sudo':
                raise subprocess.CalledProcessError(1, argv)

        with self.assertRaises(subprocess.CalledProcessError):
            self.prepare(free=20 * disk.GIB, command=command)
        self.assertEqual([call[0] for call in calls], ['df', 'sudo', 'df'])

    def test_rust_validation_and_release_build_jobs_prepare_disk_before_build_or_cache(self):
        workflow = (ROOT / '.github/workflows/validate.yml').read_text()
        jobs = {}
        for line in workflow.splitlines():
            if line.startswith('  ') and not line.startswith('   ') and line.endswith(':'):
                name = line.strip()[:-1]
                jobs[name] = []
            elif jobs:
                jobs[name].append(line)
        prepared = set()
        for name, lines in jobs.items():
            body = '\n'.join(lines)
            if 'scripts/ci-disk.py' in body:
                prepared.add(name)
                self.assertIn("if: runner.os == 'Linux' && runner.environment == 'github-hosted'", body)
                if 'rustup toolchain install' in body:
                    self.assertLess(body.index('scripts/ci-disk.py'), body.index('rustup toolchain install'))
                if './.github/actions/cargo-cache' in body:
                    self.assertLess(body.index('scripts/ci-disk.py'), body.index('./.github/actions/cargo-cache'))
        self.assertEqual(prepared, {
            'base', 'classes', 'container-probes', 'telemetry-runtime-smoke',
            'base-lint-policy', 'build-test-archive', 'classes-sharded', 'build-release-bin',
        })
        self.assertNotIn('ci-disk.py', (ROOT / 'scripts/verify.sh').read_text())

        release_wf = (ROOT / '.github/workflows/release.yml').read_text()
        build_job = release_wf.split('\n  build:\n', 1)[1].split('\n  publish:\n', 1)[0]
        self.assertIn('scripts/ci-disk.py', build_job)
        self.assertIn("if: runner.os == 'Linux' && runner.environment == 'github-hosted'", build_job)
        self.assertLess(build_job.index('scripts/ci-disk.py'), build_job.index('rustup toolchain install'))
        self.assertLess(build_job.index('scripts/ci-disk.py'), build_job.index('./.github/actions/cargo-cache'))


if __name__ == '__main__':
    unittest.main()
