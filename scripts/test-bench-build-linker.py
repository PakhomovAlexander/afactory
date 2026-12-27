#!/usr/bin/env python3
"""Unit and contract tests for scripts/bench-build-linker.py (#723)."""

from __future__ import annotations

import gc
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import warnings

sys.dont_write_bytecode = True

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / 'scripts' / 'bench-build-linker.py'


def _load_module():
    spec = importlib.util.spec_from_file_location('bench_build_linker', SCRIPT_PATH)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


BENCH = _load_module()


class BenchBuildLinkerTests(unittest.TestCase):
    def test_validate_cargo_target_dir_refuses_tmp_tmpdir_and_home_cache(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake_home = root / 'home'
            fake_tmp = root / 'custom-tmp'
            fake_cache = fake_home / '.cache' / 'af-target'
            # Simulate a checkout / AF sandbox living inside both /tmp and $TMPDIR.
            fake_repo = fake_tmp / 'af-sandbox-checkout'
            fake_repo_target = fake_repo / 'target'
            fake_repo_target.mkdir(parents=True, exist_ok=True)
            safe_target = fake_repo_target / 'bench-build-linker-unit-test'

            # External paths under /tmp, $TMPDIR, and ~/.cache must be refused.
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    Path('/tmp/af-leaked-target'),
                    repo_root=fake_repo,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    fake_tmp / 'nested-target',
                    repo_root=fake_repo,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    fake_cache,
                    repo_root=fake_repo,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )
            # Sibling prefix collision and `..` escape outside `<repo_root>/target` must be refused.
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    fake_repo / 'target-evil',
                    repo_root=fake_repo,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    fake_repo_target / '..',
                    repo_root=fake_repo,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )

            # Paths resolving strictly inside `<repo_root>/target` are permitted even when
            # `<repo_root>` itself lives under `/tmp` or `$TMPDIR`.
            self.assertEqual(
                BENCH.validate_cargo_target_dir(
                    safe_target,
                    repo_root=fake_repo,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                ),
                safe_target.resolve(),
            )
            self.assertEqual(
                BENCH.validate_cargo_target_dir(
                    fake_repo_target,
                    repo_root=fake_repo,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                ),
                fake_repo_target.resolve(),
            )
            # DEFAULT_TARGET_DIR under the live REPO_ROOT is permitted even on /tmp checkouts,
            # without creating any files inside REPO_ROOT.
            self.assertEqual(
                BENCH.validate_cargo_target_dir(
                    BENCH.DEFAULT_TARGET_DIR,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                ),
                BENCH.DEFAULT_TARGET_DIR.resolve(),
            )

            # Symlinks inside `<repo_root>/target` escaping into /tmp, $TMPDIR, or ~/.cache
            # must still be refused after resolve().
            for name, dest in (
                ('escape-tmp', Path('/tmp')),
                ('escape-tmpdir', fake_tmp),
                ('escape-cache', fake_home / '.cache'),
            ):
                dest.mkdir(parents=True, exist_ok=True) if dest != Path('/tmp') else None
                sym_path = fake_repo_target / name
                sym_path.symlink_to(dest)
                with self.assertRaises(BENCH.BenchmarkContractError):
                    BENCH.validate_cargo_target_dir(
                        sym_path / 'escaped-target',
                        repo_root=fake_repo,
                        home_dir=fake_home,
                        tmpdir=str(fake_tmp),
                    )

            # A symlink at `<repo_root>/target` itself escaping into /tmp must also be refused.
            sym_repo = fake_tmp / 'repo-with-symlink-target'
            sym_repo.mkdir(parents=True, exist_ok=True)
            (sym_repo / 'target').symlink_to(Path('/tmp'))
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    sym_repo / 'target' / 'escaped-via-target-link',
                    repo_root=sym_repo,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )

    def test_analyze_workspace_metadata_computes_blast_radius_and_recommendations(self):
        fake_metadata = {
            'packages': [
                {
                    'name': 'core-types',
                    'manifest_path': '/repo/crates/core-types/Cargo.toml',
                    'targets': [{'kind': ['lib']}],
                    'dependencies': [],
                },
                {
                    'name': 'core-macros',
                    'manifest_path': '/repo/crates/core-macros/Cargo.toml',
                    'targets': [{'kind': ['proc-macro']}],
                    'dependencies': [{'name': 'core-types', 'kind': None}],
                },
                {
                    'name': 'mid-lib',
                    'manifest_path': '/repo/crates/mid-lib/Cargo.toml',
                    'targets': [{'kind': ['lib']}],
                    'dependencies': [
                        {'name': 'core-types', 'kind': None},
                        {'name': 'core-macros', 'kind': None},
                    ],
                },
                {
                    'name': 'app-bin',
                    'manifest_path': '/repo/crates/app-bin/Cargo.toml',
                    'targets': [{'kind': ['bin']}],
                    'dependencies': [
                        {'name': 'mid-lib', 'kind': None},
                        {'name': 'core-types', 'kind': 'dev'},
                    ],
                },
            ]
        }
        graph = BENCH.analyze_workspace_metadata(fake_metadata)
        self.assertEqual(graph['workspace_crate_count'], 4)
        self.assertEqual(graph['max_dag_depth'], 3)
        by_name = {c['name']: c for c in graph['crates']}
        self.assertEqual(by_name['core-types']['transitive_dependents'], 3)
        self.assertEqual(by_name['core-types']['direct_dependents'], 2)
        self.assertTrue(by_name['core-macros']['is_proc_macro'])
        rec_strategies = {r['crate']: r['strategy'] for r in graph['recommendations']}
        self.assertEqual(rec_strategies['core-macros'], 'isolate-proc-macro')
        self.assertIn('core-types', rec_strategies)

    def test_parse_cargo_timings_html_and_ndjson_critical_path(self):
        units = [
            {'i': 0, 'name': 'af-contracts', 'target': 'lib', 'start': 0.0, 'duration': 4.0, 'rmeta_time': 1.5, 'unlocked_units': [1, 2]},
            {'i': 1, 'name': 'af-store', 'target': 'lib', 'start': 1.5, 'duration': 6.0, 'rmeta_time': 2.0, 'unlocked_units': [3]},
            {'i': 2, 'name': 'af-redact', 'target': 'lib', 'start': 1.5, 'duration': 2.0, 'rmeta_time': 1.0, 'unlocked_units': [3]},
            {'i': 3, 'name': 'af', 'target': 'bin af', 'start': 7.5, 'duration': 5.0, 'rmeta_time': 1.0, 'unlocked_units': []},
        ]
        html = (
            '<!DOCTYPE html><html><script>\n'
            f'const UNIT_DATA = {json.dumps(units)};\n'
            'const CONCURRENCY_DATA = [{"t": 0.0, "active": 1}, {"t": 2.0, "active": 2}];\n'
            '</script></html>'
        )
        with tempfile.TemporaryDirectory() as td:
            html_path = Path(td) / 'cargo-timing.html'
            html_path.write_text(html, encoding='utf-8')
            parsed = BENCH.parse_cargo_timings(html_path)
            self.assertEqual(parsed['source_format'], 'cargo-html')
            self.assertEqual(parsed['unit_count'], 4)
            self.assertEqual(parsed['peak_active_units'], 2)
            self.assertEqual([c['name'] for c in parsed['critical_path']], ['af-contracts', 'af-store', 'af'])
            self.assertAlmostEqual(parsed['critical_path_duration_s'], 15.0, places=3)

            # Also verify NDJSON format (--timings=json)
            ndjson_path = Path(td) / 'timings.ndjson'
            ndjson_path.write_text(
                '\n'.join(json.dumps({'reason': 'timing-info', **u}) for u in units) + '\n',
                encoding='utf-8',
            )
            parsed_nd = BENCH.parse_cargo_timings(ndjson_path)
            self.assertEqual(parsed_nd['source_format'], 'cargo-ndjson')
            self.assertEqual([c['name'] for c in parsed_nd['critical_path']], ['af-contracts', 'af-store', 'af'])

            # Pipelined unlocked_rmeta_units uses rmeta_time rather than full parent duration.
            pipelined = [
                {'i': 0, 'name': 'af-contracts', 'target': 'lib', 'start': 0.0, 'duration': 4.0, 'rmeta_time': 1.5, 'unlocked_rmeta_units': [1]},
                {'i': 1, 'name': 'af-store', 'target': 'lib', 'start': 1.5, 'duration': 6.0, 'rmeta_time': 2.0, 'unlocked_rmeta_units': []},
            ]
            pipe_html = Path(td) / 'cargo-timing-pipelined.html'
            pipe_html.write_text(f'<script>const UNIT_DATA = {json.dumps(pipelined)};</script>', encoding='utf-8')
            parsed_pipe = BENCH.parse_cargo_timings(pipe_html)
            self.assertAlmostEqual(parsed_pipe['critical_path_duration_s'], 7.5, places=3)
            self.assertEqual(parsed_pipe['critical_path'][0]['edge_to_next'], 'rmeta')

    def test_production_switch_gate_enforces_speedup_rss_debuginfo_and_reproducibility(self):
        base_lld_dbg = {
            'linker': 'rust-lld',
            'profile': 'debug-test',
            'threads': 2,
            'status': 'measured',
            'median_wall_s': 10.0,
            'peak_maxrss_kib': 800_000,
            'binary_bytes': 12_000_000,
            'debuginfo': {'fidelity_ok': True},
            'reproducible': True,
            'fresh_link_verified': True,
            'sha256_digests': ['a' * 64, 'a' * 64],
        }
        good_mold_dbg = {
            'linker': 'mold',
            'profile': 'debug-test',
            'threads': 2,
            'status': 'measured',
            'median_wall_s': 6.0,
            'peak_maxrss_kib': 900_000,
            'binary_bytes': 11_900_000,
            'debuginfo': {'fidelity_ok': True},
            'reproducible': True,
            'fresh_link_verified': True,
            'sha256_digests': ['b' * 64, 'b' * 64],
        }
        base_lld_rel = {**base_lld_dbg, 'profile': 'release-lto', 'sha256_digests': ['c' * 64, 'c' * 64]}
        good_mold_rel = {**good_mold_dbg, 'profile': 'release-lto', 'sha256_digests': ['d' * 64, 'd' * 64]}
        full_good = [base_lld_dbg, good_mold_dbg, base_lld_rel, good_mold_rel]

        # Passes all criteria across BOTH debug-test and release-lto -> recommend switch.
        gate_ok = BENCH.evaluate_production_switch_gate(full_good)
        self.assertTrue(gate_ok['switch_recommended'], gate_ok)
        self.assertEqual(gate_ok['target_linker'], 'mold')

        # Single-profile only (omitting release-lto or debug-test) MUST reject switch.
        gate_only_dbg = BENCH.evaluate_production_switch_gate([base_lld_dbg, good_mold_dbg])
        self.assertFalse(gate_only_dbg['switch_recommended'])
        self.assertIn('release-lto', ' '.join(gate_only_dbg['reasons']))

        gate_only_rel = BENCH.evaluate_production_switch_gate([base_lld_rel, good_mold_rel])
        self.assertFalse(gate_only_rel['switch_recommended'])
        self.assertIn('debug-test', ' '.join(gate_only_rel['reasons']))

        # Duplicate (linker, profile, threads) cell MUST reject switch.
        gate_dup = BENCH.evaluate_production_switch_gate([*full_good, {**good_mold_dbg, 'median_wall_s': 5.0}])
        self.assertFalse(gate_dup['switch_recommended'])
        self.assertIn('duplicate', ' '.join(gate_dup['reasons']))

        # Non-finite (NaN / Inf) median_wall_s MUST reject switch.
        for bad_wall in (float('nan'), float('inf'), float('-inf')):
            gate_nan = BENCH.evaluate_production_switch_gate(
                [base_lld_dbg, {**good_mold_dbg, 'median_wall_s': bad_wall}, base_lld_rel, good_mold_rel]
            )
            self.assertFalse(gate_nan['switch_recommended'])
            self.assertIn('median_wall_s', ' '.join(gate_nan['reasons']))

        # Missing fresh_link_verified (omitted, not just False) or missing sha256_digests MUST reject switch.
        mold_no_fresh = {k: v for k, v in good_mold_dbg.items() if k != 'fresh_link_verified'}
        gate_no_fresh = BENCH.evaluate_production_switch_gate(
            [base_lld_dbg, mold_no_fresh, base_lld_rel, good_mold_rel]
        )
        self.assertFalse(gate_no_fresh['switch_recommended'])
        self.assertIn('fresh relink', ' '.join(gate_no_fresh['reasons']))

        lld_no_fresh = {k: v for k, v in base_lld_dbg.items() if k != 'fresh_link_verified'}
        gate_lld_no_fresh = BENCH.evaluate_production_switch_gate(
            [lld_no_fresh, good_mold_dbg, base_lld_rel, good_mold_rel]
        )
        self.assertFalse(gate_lld_no_fresh['switch_recommended'])
        self.assertIn('fresh relink', ' '.join(gate_lld_no_fresh['reasons']))

        mold_no_digests = {k: v for k, v in good_mold_dbg.items() if k != 'sha256_digests'}
        gate_no_digests = BENCH.evaluate_production_switch_gate(
            [base_lld_dbg, mold_no_digests, base_lld_rel, good_mold_rel]
        )
        self.assertFalse(gate_no_digests['switch_recommended'])
        self.assertIn('sha256_digests', ' '.join(gate_no_digests['reasons']))

        # Fails reproducibility -> reject switch.
        bad_repro = {**good_mold_dbg, 'reproducible': False}
        gate_repro = BENCH.evaluate_production_switch_gate([base_lld_dbg, bad_repro, base_lld_rel, good_mold_rel])
        self.assertFalse(gate_repro['switch_recommended'])
        self.assertIn('reproducibility', ' '.join(gate_repro['reasons']))

        # Fails debuginfo fidelity -> reject switch.
        bad_dbg = {**good_mold_dbg, 'debuginfo': {'fidelity_ok': False}}
        gate_dbg = BENCH.evaluate_production_switch_gate([base_lld_dbg, bad_dbg, base_lld_rel, good_mold_rel])
        self.assertFalse(gate_dbg['switch_recommended'])
        self.assertIn('debuginfo', ' '.join(gate_dbg['reasons']))

        # Exceeds B6 2.5 GiB RSS ceiling -> reject switch.
        bad_rss = {**good_mold_rel, 'peak_maxrss_kib': BENCH.LINK_MAX_RSS_CEILING_KIB + 1}
        gate_rss = BENCH.evaluate_production_switch_gate([base_lld_dbg, good_mold_dbg, base_lld_rel, bad_rss])
        self.assertFalse(gate_rss['switch_recommended'])
        self.assertIn('RSS ceiling', ' '.join(gate_rss['reasons']))

        # Insufficient speedup (<1.15x) -> reject switch.
        slow_mold = {**good_mold_dbg, 'median_wall_s': 9.5}
        gate_slow = BENCH.evaluate_production_switch_gate([base_lld_dbg, slow_mold, base_lld_rel, good_mold_rel])
        self.assertFalse(gate_slow['switch_recommended'])

        # Unavailable mold -> honestly keep rust-lld.
        unavail_mold = {'linker': 'mold', 'profile': 'debug-test', 'threads': 2, 'status': 'unavailable'}
        gate_unavail = BENCH.evaluate_production_switch_gate([base_lld_dbg, unavail_mold])
        self.assertFalse(gate_unavail['switch_recommended'])
        self.assertEqual(gate_unavail['target_linker'], 'rust-lld')

        # Partial failure: mold passes debug-test with 1.67x speedup but fails release-lto -> MUST reject switch.
        rel_mold_failed = {
            'linker': 'mold',
            'profile': 'release-lto',
            'threads': 2,
            'status': 'failed',
            'reason': 'LTO link error',
        }
        gate_partial_fail = BENCH.evaluate_production_switch_gate([base_lld_dbg, good_mold_dbg, base_lld_rel, rel_mold_failed])
        self.assertFalse(gate_partial_fail['switch_recommended'])
        self.assertEqual(gate_partial_fail['target_linker'], 'rust-lld')
        self.assertIn('failed', ' '.join(gate_partial_fail['reasons']))

        # Missing matched cell for a second baseline rust-lld cell -> MUST reject switch.
        gate_unmatched = BENCH.evaluate_production_switch_gate([base_lld_dbg, good_mold_dbg, base_lld_rel])
        self.assertFalse(gate_unmatched['switch_recommended'])
        self.assertIn('missing measured mold cell', ' '.join(gate_unmatched['reasons']))

        # Incomplete baseline: rust-lld failed on release-lto -> MUST reject switch.
        rel_lld_failed = {
            'linker': 'rust-lld',
            'profile': 'release-lto',
            'threads': 2,
            'status': 'failed',
            'reason': 'baseline failure',
        }
        gate_bad_base = BENCH.evaluate_production_switch_gate([base_lld_dbg, good_mold_dbg, rel_lld_failed])
        self.assertFalse(gate_bad_base['switch_recommended'])
        self.assertIn('baseline rust-lld', ' '.join(gate_bad_base['reasons']))

        # Zero or missing peak_maxrss_kib on mold MUST fail closed (cannot bypass B6 ceiling).
        zero_rss_mold = {**good_mold_dbg, 'peak_maxrss_kib': 0}
        gate_zero_rss = BENCH.evaluate_production_switch_gate([base_lld_dbg, zero_rss_mold, base_lld_rel, good_mold_rel])
        self.assertFalse(gate_zero_rss['switch_recommended'])
        self.assertIn('peak_maxrss_kib', ' '.join(gate_zero_rss['reasons']))

        # Unverified fresh relink on mold MUST fail closed.
        stale_mold = {**good_mold_dbg, 'fresh_link_verified': False}
        gate_stale = BENCH.evaluate_production_switch_gate([base_lld_dbg, stale_mold, base_lld_rel, good_mold_rel])
        self.assertFalse(gate_stale['switch_recommended'])
        self.assertIn('fresh relink', ' '.join(gate_stale['reasons']))

    def test_inspect_debuginfo_fidelity_fallback_and_missing_binary(self):
        with tempfile.TemporaryDirectory() as td:
            missing = Path(td) / 'no-such-bin'
            res_missing = BENCH.inspect_debuginfo_fidelity(missing, expected_debug=True)
            self.assertFalse(res_missing['fidelity_ok'])
            self.assertFalse(res_missing['binary_exists'])

            fake_elf = Path(td) / 'fake-bin'
            fake_elf.write_bytes(b'\x7fELF...fake....debug_line...debug_info...')
            with mock.patch.object(BENCH.shutil, 'which', return_value=None):
                res_ok = BENCH.inspect_debuginfo_fidelity(fake_elf, expected_debug=True)
            self.assertTrue(res_ok['fidelity_ok'])
            self.assertTrue(res_ok['has_debug_line'])
            self.assertEqual(res_ok['tool'], 'elf-bytes-scan')

            stripped_elf = Path(td) / 'stripped-bin'
            stripped_elf.write_bytes(b'\x7fELF...stripped...')
            with mock.patch.object(BENCH.shutil, 'which', return_value=None):
                res_stripped_dbg = BENCH.inspect_debuginfo_fidelity(stripped_elf, expected_debug=True)
                res_stripped_rel = BENCH.inspect_debuginfo_fidelity(stripped_elf, expected_debug=False)
            self.assertFalse(res_stripped_dbg['fidelity_ok'])
            self.assertTrue(res_stripped_rel['fidelity_ok'])

            # Missing .debug_line (line table) even when .debug_info is present must fail fidelity.
            no_line_table = Path(td) / 'no-line-table-bin'
            no_line_table.write_bytes(b'\x7fELF...fake....debug_info...')
            with mock.patch.object(BENCH.shutil, 'which', return_value=None):
                res_no_line = BENCH.inspect_debuginfo_fidelity(no_line_table, expected_debug=True)
            self.assertFalse(res_no_line['fidelity_ok'])
            self.assertFalse(res_no_line['has_debug_line'])
            self.assertTrue(res_no_line['has_debug_info'])

            # Mach-O __debug_line / __debug_info sections parsed via objdump MUST match.
            fake_macho = Path(td) / 'fake-macho'
            fake_macho.write_bytes(b'\xcf\xfa\xed\xfe')
            fake_objdump_proc = mock.Mock(
                returncode=0,
                stdout='  0 __debug_line  00001000 00000000\n  1 __debug_info  00002000 00001000\n',
            )
            with (
                mock.patch.object(
                    BENCH.shutil,
                    'which',
                    side_effect=lambda name: '/usr/bin/objdump' if name == 'objdump' else None,
                ),
                mock.patch.object(BENCH.subprocess, 'run', return_value=fake_objdump_proc),
            ):
                res_macho = BENCH.inspect_debuginfo_fidelity(fake_macho, expected_debug=True)
            self.assertTrue(res_macho['fidelity_ok'])
            self.assertEqual(res_macho['tool'], 'objdump')

    def test_build_linker_rustflags_and_schema_check_fail_closed(self):
        info = {'linker': 'rust-lld', 'fuse_ld_arg': 'lld'}
        dbg_flags = BENCH.build_linker_rustflags(linker_info=info, threads=2, profile='debug-test')
        self.assertIn('-C link-arg=-fuse-ld=lld', dbg_flags)
        self.assertIn('-C link-arg=-Wl,--threads=2', dbg_flags)
        self.assertNotIn('-C lto=thin', dbg_flags)
        self.assertNotIn('-C codegen-units=1', dbg_flags)
        self.assertEqual(BENCH.build_linker_profile_env('debug-test'), {})

        rel_flags = BENCH.build_linker_rustflags(
            linker_info=info, threads=4, profile='release-lto', shim_dir=Path('/fake/shim')
        )
        self.assertIn('-C link-arg=-B/fake/shim', rel_flags)
        self.assertIn('-C link-arg=-Wl,--threads=4', rel_flags)
        # LTO/codegen-units MUST NOT be injected into global RUSTFLAGS (would collide with
        # Cargo's `-C embed-bitcode=no` on host build.rs / proc-macro / non-LTO rlibs).
        self.assertFalse(any('-C lto' in f for f in rel_flags), rel_flags)
        self.assertFalse(any('-C codegen-units' in f for f in rel_flags), rel_flags)
        self.assertEqual(
            BENCH.build_linker_profile_env('release-lto'),
            {
                'CARGO_PROFILE_RELEASE_LTO': 'thin',
                'CARGO_PROFILE_RELEASE_CODEGEN_UNITS': '1',
            },
        )

        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report({'schema': 'wrong/1', 'generated_at': '2026-12-23T00:00:00Z'})
        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report({'schema': BENCH.SCHEMA, 'generated_at': '2026-12-23T00:00:00Z'})
        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report(
                {
                    'schema': BENCH.SCHEMA,
                    'generated_at': '2026-12-23T00:00:00Z',
                    'timings': {'unit_count': 1, 'critical_path': [{'name': 'a'}], 'total_wall_s': None},
                }
            )
        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report(
                {
                    'schema': BENCH.SCHEMA,
                    'generated_at': '2026-12-23T00:00:00Z',
                    'linker': {
                        'results': [{'linker': 'rust-lld', 'status': 'measured'}],
                        'production_switch_gate': {'switch_recommended': False},
                    },
                }
            )
        # Forged production_switch_gate contradicting linker.results MUST fail closed.
        forged_gate_report = {
            'schema': BENCH.SCHEMA,
            'generated_at': '2026-12-23T00:00:00Z',
            'linker': {
                'results': [
                    {
                        'linker': 'rust-lld',
                        'profile': 'debug-test',
                        'threads': 2,
                        'status': 'measured',
                        'median_wall_s': 10.0,
                        'peak_maxrss_kib': 500_000,
                        'binary_bytes': 10_000_000,
                        'debuginfo': {'fidelity_ok': True},
                        'reproducible': True,
                        'sha256_digests': ['a' * 64, 'a' * 64],
                        'fresh_link_verified': True,
                    },
                    {
                        'linker': 'mold',
                        'profile': 'debug-test',
                        'threads': 2,
                        'status': 'measured',
                        'median_wall_s': 9.8,
                        'peak_maxrss_kib': 500_000,
                        'binary_bytes': 10_000_000,
                        'debuginfo': {'fidelity_ok': True},
                        'reproducible': True,
                        'sha256_digests': ['b' * 64, 'b' * 64],
                        'fresh_link_verified': True,
                    },
                ],
                'production_switch_gate': {
                    'switch_recommended': True,
                    'target_linker': 'mold',
                },
            },
        }
        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report(forged_gate_report)

        # Forged reproducible=True contradicting differing sha256_digests MUST fail closed.
        forged_repro_report = json.loads(json.dumps(forged_gate_report))
        forged_repro_report['linker']['production_switch_gate'] = {
            'switch_recommended': False,
            'target_linker': 'rust-lld',
        }
        BENCH.validate_report(forged_repro_report)
        forged_repro_report['linker']['results'][1]['sha256_digests'] = ['b' * 64, 'c' * 64]
        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report(forged_repro_report)

        # Missing required fresh_link_verified or sha256_digests on measured cell MUST fail closed.
        missing_fresh = json.loads(json.dumps(forged_gate_report))
        missing_fresh['linker']['production_switch_gate'] = {'switch_recommended': False, 'target_linker': 'rust-lld'}
        del missing_fresh['linker']['results'][0]['fresh_link_verified']
        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report(missing_fresh)

        missing_digests = json.loads(json.dumps(forged_gate_report))
        missing_digests['linker']['production_switch_gate'] = {'switch_recommended': False, 'target_linker': 'rust-lld'}
        del missing_digests['linker']['results'][1]['sha256_digests']
        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report(missing_digests)

        # Duplicate (linker, profile, threads) cell MUST fail closed in validate_report.
        dup_cell_report = json.loads(json.dumps(forged_gate_report))
        dup_cell_report['linker']['production_switch_gate'] = {'switch_recommended': False, 'target_linker': 'rust-lld'}
        dup_cell_report['linker']['results'].append(json.loads(json.dumps(dup_cell_report['linker']['results'][1])))
        with self.assertRaises(BENCH.BenchmarkContractError):
            BENCH.validate_report(dup_cell_report)

        # Non-finite floats (NaN / Inf) in timings or linker cells MUST fail closed in validate_report.
        for bad_float in (float('nan'), float('inf')):
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_report(
                    {
                        'schema': BENCH.SCHEMA,
                        'generated_at': '2026-12-23T00:00:00Z',
                        'timings': {'unit_count': 1, 'critical_path': [{'name': 'a'}], 'total_wall_s': bad_float},
                    }
                )
            nan_linker_report = json.loads(json.dumps(forged_gate_report))
            nan_linker_report['linker']['production_switch_gate'] = {'switch_recommended': False, 'target_linker': 'rust-lld'}
            nan_linker_report['linker']['results'][0]['median_wall_s'] = bad_float
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_report(nan_linker_report)

    def test_run_with_maxrss_updates_returncode_without_resource_warning(self):
        with tempfile.TemporaryDirectory() as td, warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter('always', ResourceWarning)
            rc, stdout, stderr, wall_s, maxrss_kib = BENCH._run_with_maxrss(
                [sys.executable, '-I', '-c', 'import sys; print("ok"); sys.stderr.write("err\\n"); sys.exit(3)'],
                cwd=Path(td),
                env=os.environ.copy(),
            )
            gc.collect()
        resource_warnings = [w for w in caught if issubclass(w.category, ResourceWarning)]
        self.assertEqual(resource_warnings, [], f'unexpected ResourceWarning: {resource_warnings}')
        self.assertEqual(rc, 3)
        self.assertEqual(stdout.strip(), 'ok')
        self.assertEqual(stderr.strip(), 'err')
        self.assertGreaterEqual(wall_s, 0.0)
        self.assertGreater(maxrss_kib, 0)

    def test_cli_roundtrip_graph_timings_parse_only_and_linker_probe(self):
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            env = os.environ.copy()
            env['PYTHONDONTWRITEBYTECODE'] = '1'
            cargo_bin = str(Path.home() / '.cargo' / 'bin')
            if cargo_bin not in env.get('PATH', '').split(':'):
                env['PATH'] = f"{cargo_bin}:{env.get('PATH', '')}"

            graph_json = tmp / 'graph.json'
            graph_md = tmp / 'graph.md'
            proc = subprocess.run(
                [sys.executable, '-I', '-B', str(SCRIPT_PATH), 'graph', '--output', str(graph_json), '--markdown', str(graph_md)],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(graph_md.read_text(encoding='utf-8').startswith('# #723'))

            chk = subprocess.run(
                [sys.executable, '-I', '-B', str(SCRIPT_PATH), 'schema-check', '--input', str(graph_json)],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(chk.returncode, 0, chk.stderr)

            # Parse-only timings joined with real workspace graph
            fake_html = tmp / 'cargo-timing.html'
            units = [
                {'i': 0, 'name': 'af-contracts', 'target': 'lib', 'start': 0.0, 'duration': 3.5, 'rmeta_time': 1.2, 'unlocked_units': [1]},
                {'i': 1, 'name': 'af-store', 'target': 'lib', 'start': 1.2, 'duration': 4.0, 'rmeta_time': 1.5, 'unlocked_units': []},
            ]
            fake_html.write_text(f'<script>const UNIT_DATA = {json.dumps(units)};</script>', encoding='utf-8')
            timings_json = tmp / 'timings.json'
            tproc = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    'timings', '--parse-only', str(fake_html), '--with-graph',
                    '--output', str(timings_json),
                ],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(tproc.returncode, 0, tproc.stderr)
            tdata = json.loads(timings_json.read_text(encoding='utf-8'))
            self.assertGreater(len(tdata['timings']['refactor_priorities']), 0)
            self.assertEqual(tdata['timings']['refactor_priorities'][0]['crate'], 'af-contracts')

            # Linker probe-only mode
            probe_json = tmp / 'probe.json'
            lproc = subprocess.run(
                [sys.executable, '-I', '-B', str(SCRIPT_PATH), 'linker', '--probe-only', '--output', str(probe_json)],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(lproc.returncode, 0, lproc.stderr)
            pdata = json.loads(probe_json.read_text(encoding='utf-8'))
            self.assertFalse(pdata['linker']['production_switch_gate']['switch_recommended'])

    def test_invalidate_target_link_artifacts_clears_target_deps_and_fingerprints_only(self):
        with tempfile.TemporaryDirectory() as td:
            cell_target = Path(td) / 'cell-target'
            dbg = cell_target / 'debug'
            deps = dbg / 'deps'
            fp = dbg / '.fingerprint'
            deps.mkdir(parents=True)
            fp.mkdir(parents=True)

            # Target crate `af`: top-level bin hardlinked to deps/af-<hash1>, unit test, integ test
            bin_hash = '1111222233334444'
            unit_hash = '5555666677778888'
            integ_hash = '9999aaaabbbbcccc'
            bs_hash = 'dddd000011112222'
            dep_lib_hash = '3333444455556666'
            sibling_bin_hash = '777788889999aaaa'

            deps_bin = deps / f'af-{bin_hash}'
            deps_bin.write_bytes(b'\x7fELF-bin')
            (deps / f'af-{bin_hash}.d').write_text('depinfo', encoding='utf-8')
            top_bin = dbg / 'af'
            os.link(deps_bin, top_bin)

            deps_unit = deps / f'af-{unit_hash}'
            deps_unit.write_bytes(b'\x7fELF-unit')
            (deps / f'af-{unit_hash}.d').write_text('depinfo', encoding='utf-8')

            deps_integ = deps / f'integ-{integ_hash}'
            deps_integ.write_bytes(b'\x7fELF-integ')
            (deps / f'integ-{integ_hash}.d').write_text('depinfo', encoding='utf-8')

            # Fingerprints for target crate `af` (bin, unit test, integ test, build script)
            for h, fname in (
                (bin_hash, 'bin-af'),
                (unit_hash, 'test-bin-af'),
                (integ_hash, 'test-integration-test-integ'),
                (bs_hash, 'run-build-script-build-script-build'),
            ):
                d = fp / f'af-{h}'
                d.mkdir()
                (d / fname).write_text('fp', encoding='utf-8')

            # Dependency crate `af-store` and sibling crate `af-gateway` (both share `af-` prefix!)
            dep_rlib = deps / f'libaf_store-{dep_lib_hash}.rlib'
            dep_rlib.write_bytes(b'rlib-bytes')
            dep_fp = fp / f'af-store-{dep_lib_hash}'
            dep_fp.mkdir()
            (dep_fp / 'lib-af_store').write_text('fp', encoding='utf-8')

            sib_bin = deps / f'af_gateway-{sibling_bin_hash}'
            sib_bin.write_bytes(b'\x7fELF-sibling')
            sib_fp = fp / f'af-gateway-{sibling_bin_hash}'
            sib_fp.mkdir()
            (sib_fp / 'bin-af-gateway').write_text('fp', encoding='utf-8')

            artifacts = [
                {
                    'target_name': 'af',
                    'kinds': ['bin'],
                    'is_test': False,
                    'executable': str(top_bin),
                    'filenames': [str(top_bin)],
                    'fresh': False,
                },
                {
                    'target_name': 'af',
                    'kinds': ['bin'],
                    'is_test': True,
                    'executable': str(deps_unit),
                    'filenames': [str(deps_unit)],
                    'fresh': False,
                },
                {
                    'target_name': 'integ',
                    'kinds': ['test'],
                    'is_test': True,
                    'executable': str(deps_integ),
                    'filenames': [str(deps_integ)],
                    'fresh': False,
                },
            ]

            stats = BENCH.invalidate_target_link_artifacts(
                cell_target,
                profile='debug-test',
                package='af',
                bin_name='af',
                artifacts=artifacts,
            )
            self.assertEqual(stats['removed_fingerprints'], 3)
            self.assertFalse(top_bin.exists())
            self.assertFalse(deps_bin.exists())
            self.assertFalse((deps / f'af-{bin_hash}.d').exists())
            self.assertFalse(deps_unit.exists())
            self.assertFalse(deps_integ.exists())
            self.assertFalse((fp / f'af-{bin_hash}').exists())
            self.assertFalse((fp / f'af-{unit_hash}').exists())
            self.assertFalse((fp / f'af-{integ_hash}').exists())

            # Build-script fingerprint and dependency/sibling crates stay warm and untouched.
            self.assertTrue((fp / f'af-{bs_hash}').exists())
            self.assertTrue(dep_rlib.exists())
            self.assertTrue(dep_fp.exists())
            self.assertTrue(sib_bin.exists())
            self.assertTrue(sib_fp.exists())

    def test_verify_fresh_link_executables_fail_closed_and_covers_debug_tests(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            rel_bin = root / 'release' / 'af'
            rel_bin.parent.mkdir(parents=True)
            rel_bin.write_bytes(b'\x7fELF-rel')
            dbg_bin = root / 'debug' / 'af'
            dbg_unit = root / 'debug' / 'deps' / 'af-1111222233334444'
            dbg_integ = root / 'debug' / 'deps' / 'integ-5555666677778888'
            dbg_unit.parent.mkdir(parents=True)
            dbg_bin.write_bytes(b'\x7fELF-dbg-bin')
            dbg_unit.write_bytes(b'\x7fELF-dbg-unit')
            dbg_integ.write_bytes(b'\x7fELF-dbg-integ')

            def _art(pkg_id, name, kinds, is_test, exe, fresh):
                return json.dumps(
                    {
                        'reason': 'compiler-artifact',
                        'package_id': pkg_id,
                        'target': {'name': name, 'kind': kinds},
                        'profile': {'test': is_test},
                        'executable': str(exe) if exe else None,
                        'filenames': [str(exe)] if exe else [],
                        'fresh': fresh,
                    }
                )

            dep_fresh = _art('path+file:///repo/crates/af-store#0.16.0', 'af_store', ['lib'], False, None, True)
            af_pkg = 'path+file:///repo/crates/af#0.16.0'

            # release-lto: fresh=False passes while dependency crate is fresh=True.
            ok_rel_stdout = '\n'.join([dep_fresh, _art(af_pkg, 'af', ['bin'], False, rel_bin, False)])
            measured, _ = BENCH.verify_fresh_link_executables(
                ok_rel_stdout, package='af', profile='release-lto', bin_name='af'
            )
            self.assertEqual([m['executable'] for m in measured], [str(rel_bin)])

            # release-lto: fresh=True MUST fail closed.
            stale_rel_stdout = '\n'.join([dep_fresh, _art(af_pkg, 'af', ['bin'], False, rel_bin, True)])
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.verify_fresh_link_executables(
                    stale_rel_stdout, package='af', profile='release-lto', bin_name='af'
                )

            # debug-test: must cover profile.test=True executables in deps/ and reject fresh=True.
            ok_dbg_stdout = '\n'.join(
                [
                    dep_fresh,
                    _art(af_pkg, 'af', ['bin'], False, dbg_bin, False),
                    _art(af_pkg, 'af', ['bin'], True, dbg_unit, False),
                    _art(af_pkg, 'integ', ['test'], True, dbg_integ, False),
                ]
            )
            measured_dbg, all_dbg = BENCH.verify_fresh_link_executables(
                ok_dbg_stdout, package='af', profile='debug-test', bin_name='af'
            )
            self.assertEqual(len(all_dbg), 3)
            self.assertEqual(
                {m['executable'] for m in measured_dbg},
                {str(dbg_unit), str(dbg_integ)},
            )

            # debug-test: only non-test bin emitted (no test executable) MUST fail closed.
            no_test_stdout = _art(af_pkg, 'af', ['bin'], False, dbg_bin, False)
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.verify_fresh_link_executables(
                    no_test_stdout, package='af', profile='debug-test', bin_name='af'
                )

            # debug-test: one test executable fresh=True MUST fail closed.
            partial_fresh_stdout = '\n'.join(
                [
                    _art(af_pkg, 'af', ['bin'], False, dbg_bin, False),
                    _art(af_pkg, 'af', ['bin'], True, dbg_unit, True),
                    _art(af_pkg, 'integ', ['test'], True, dbg_integ, False),
                ]
            )
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.verify_fresh_link_executables(
                    partial_fresh_stdout, package='af', profile='debug-test', bin_name='af'
                )

    def test_run_linker_benchmarks_enforces_fresh_relink_and_inspects_debug_test_binaries(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake_repo = root / 'repo'
            target_root = fake_repo / 'target' / 'bench-build-linker'
            fake_repo.mkdir(parents=True)

            fake_lld_info = {
                'linker': 'rust-lld',
                'available': True,
                'path': None,
                'fuse_ld_arg': 'lld',
                'source': 'mock',
            }

            def _make_fake_runner(
                *,
                force_fresh_on_iter: int | None = None,
                corrupt_test_debuginfo: bool = False,
                nondeterministic_test_bytes: bool = False,
            ):
                calls: list[list[str]] = []
                iter_idx = {'n': 0}

                def _runner(cmd, *, cwd, env):
                    calls.append(list(cmd))
                    self.assertIn('--message-format=json', cmd)
                    self.assertNotIn('CARGO_ENCODED_RUSTFLAGS', env)
                    self.assertNotIn('-C lto', env.get('RUSTFLAGS', ''))
                    self.assertNotIn('-C codegen-units', env.get('RUSTFLAGS', ''))
                    cell = Path(env['CARGO_TARGET_DIR'])
                    is_debug = 'test' in cmd
                    if is_debug:
                        self.assertNotIn('CARGO_PROFILE_RELEASE_LTO', env)
                        self.assertNotIn('CARGO_PROFILE_RELEASE_CODEGEN_UNITS', env)
                    else:
                        self.assertEqual(env.get('CARGO_PROFILE_RELEASE_LTO'), 'thin')
                        self.assertEqual(env.get('CARGO_PROFILE_RELEASE_CODEGEN_UNITS'), '1')
                    prof_dir = cell / ('debug' if is_debug else 'release')
                    deps = prof_dir / 'deps'
                    fp = prof_dir / '.fingerprint'
                    deps.mkdir(parents=True, exist_ok=True)
                    fp.mkdir(parents=True, exist_ok=True)

                    call_n = iter_idx['n']
                    iter_idx['n'] += 1
                    is_measured = call_n > 0

                    bin_hash = 'aaaa1111bbbb2222'
                    unit_hash = 'cccc3333dddd4444'
                    integ_hash = 'eeee5555ffff6666'

                    # On measured iterations, invalidation must have cleared target deps/ and fingerprints.
                    if is_measured:
                        self.assertFalse((fp / f'af-{bin_hash}').exists())
                        self.assertFalse((deps / f'af-{bin_hash}').exists())
                        if is_debug:
                            self.assertFalse((fp / f'af-{unit_hash}').exists())
                            self.assertFalse((deps / f'af-{unit_hash}').exists())
                            self.assertFalse((fp / f'af-{integ_hash}').exists())
                            self.assertFalse((deps / f'integ-{integ_hash}').exists())

                    fresh = force_fresh_on_iter == call_n
                    af_pkg = f'path+file://{fake_repo}/crates/af#0.16.0'
                    dep_pkg = f'path+file://{fake_repo}/crates/af-store#0.16.0'

                    # Create/keep dependency crate intact across iterations.
                    dep_rlib = deps / 'libaf_store-9999000011112222.rlib'
                    if not dep_rlib.exists():
                        dep_rlib.write_bytes(b'dep-rlib')
                    dep_fp = fp / 'af-store-9999000011112222'
                    dep_fp.mkdir(exist_ok=True)
                    (dep_fp / 'lib-af_store').write_text('fp', encoding='utf-8')

                    msgs = [
                        {
                            'reason': 'compiler-artifact',
                            'package_id': dep_pkg,
                            'target': {'name': 'af_store', 'kind': ['lib']},
                            'profile': {'test': False},
                            'executable': None,
                            'filenames': [str(dep_rlib)],
                            'fresh': is_measured,
                        }
                    ]

                    if is_debug:
                        # Top-level binary has debug sections; test binaries live in deps/.
                        top_bin = prof_dir / 'af'
                        deps_bin = deps / f'af-{bin_hash}'
                        deps_bin.write_bytes(b'\x7fELF...top-bin....debug_line...debug_info...')
                        top_bin.unlink(missing_ok=True)
                        os.link(deps_bin, top_bin)
                        (fp / f'af-{bin_hash}').mkdir(exist_ok=True)
                        (fp / f'af-{bin_hash}' / 'bin-af').write_text('fp', encoding='utf-8')

                        unit_exe = deps / f'af-{unit_hash}'
                        unit_payload = b'\x7fELF...unit....debug_line...debug_info...'
                        if nondeterministic_test_bytes and call_n == 2:
                            unit_payload += b'DRIFT'
                        unit_exe.write_bytes(unit_payload)
                        (fp / f'af-{unit_hash}').mkdir(exist_ok=True)
                        (fp / f'af-{unit_hash}' / 'test-bin-af').write_text('fp', encoding='utf-8')

                        integ_exe = deps / f'integ-{integ_hash}'
                        integ_payload = (
                            b'\x7fELF...integ-stripped...'
                            if corrupt_test_debuginfo
                            else b'\x7fELF...integ....debug_line...debug_info...'
                        )
                        integ_exe.write_bytes(integ_payload)
                        (fp / f'af-{integ_hash}').mkdir(exist_ok=True)
                        (fp / f'af-{integ_hash}' / 'test-integration-test-integ').write_text(
                            'fp', encoding='utf-8'
                        )

                        msgs.extend(
                            [
                                {
                                    'reason': 'compiler-artifact',
                                    'package_id': af_pkg,
                                    'target': {'name': 'af', 'kind': ['bin']},
                                    'profile': {'test': False},
                                    'executable': str(top_bin),
                                    'filenames': [str(top_bin)],
                                    'fresh': fresh,
                                },
                                {
                                    'reason': 'compiler-artifact',
                                    'package_id': af_pkg,
                                    'target': {'name': 'af', 'kind': ['bin']},
                                    'profile': {'test': True},
                                    'executable': str(unit_exe),
                                    'filenames': [str(unit_exe)],
                                    'fresh': fresh,
                                },
                                {
                                    'reason': 'compiler-artifact',
                                    'package_id': af_pkg,
                                    'target': {'name': 'integ', 'kind': ['test']},
                                    'profile': {'test': True},
                                    'executable': str(integ_exe),
                                    'filenames': [str(integ_exe)],
                                    'fresh': fresh,
                                },
                            ]
                        )
                    else:
                        top_bin = prof_dir / 'af'
                        deps_bin = deps / f'af-{bin_hash}'
                        deps_bin.write_bytes(b'\x7fELF...release-bin...')
                        top_bin.unlink(missing_ok=True)
                        os.link(deps_bin, top_bin)
                        (fp / f'af-{bin_hash}').mkdir(exist_ok=True)
                        (fp / f'af-{bin_hash}' / 'bin-af').write_text('fp', encoding='utf-8')
                        msgs.append(
                            {
                                'reason': 'compiler-artifact',
                                'package_id': af_pkg,
                                'target': {'name': 'af', 'kind': ['bin']},
                                'profile': {'test': False},
                                'executable': str(top_bin),
                                'filenames': [str(top_bin)],
                                'fresh': fresh,
                            }
                        )

                    stdout = '\n'.join(json.dumps(m) for m in msgs) + '\n'
                    return 0, stdout, '', 1.25, 450_000

                return _runner, calls

            # 1. Happy path: debug-test + release-lto both verify fresh links and pass,
            # even when ambient CARGO_ENCODED_RUSTFLAGS is set in the environment.
            runner_ok, calls_ok = _make_fake_runner()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        'CARGO_ENCODED_RUSTFLAGS': '-C\x1fopt-level=0',
                        'CARGO_PROFILE_RELEASE_LTO': 'fat',
                        'CARGO_PROFILE_RELEASE_CODEGEN_UNITS': '16',
                    },
                ),
                mock.patch.object(BENCH, 'discover_linker', return_value=fake_lld_info),
                mock.patch.object(BENCH, '_run_with_maxrss', side_effect=runner_ok),
                mock.patch.object(
                    BENCH.shutil,
                    'which',
                    side_effect=lambda name: '/usr/bin/cargo' if name == 'cargo' else None,
                ),
            ):
                data = BENCH.run_linker_benchmarks(
                    linkers=['rust-lld'],
                    threads_list=[2],
                    profiles=['debug-test', 'release-lto'],
                    target_dir=target_root,
                    package='af',
                    bin_name='af',
                    iterations=2,
                    repo_root=fake_repo,
                )
            self.assertEqual(len(calls_ok), 6)  # 2 profiles * (1 warmup + 2 measured)
            by_prof = {r['profile']: r for r in data['results']}
            self.assertEqual(by_prof['debug-test']['status'], 'measured')
            self.assertTrue(by_prof['debug-test']['fresh_link_verified'])
            self.assertTrue(by_prof['debug-test']['reproducible'])
            self.assertTrue(by_prof['debug-test']['debuginfo']['fidelity_ok'])
            self.assertEqual(by_prof['debug-test']['debuginfo']['checked_binaries'], 2)
            self.assertEqual(
                set(by_prof['debug-test']['linked_executables']),
                {'af-cccc3333dddd4444', 'integ-eeee5555ffff6666'},
            )
            self.assertEqual(by_prof['release-lto']['status'], 'measured')
            self.assertTrue(by_prof['release-lto']['fresh_link_verified'])
            self.assertTrue(by_prof['release-lto']['reproducible'])

            # 2. Fail closed when Cargo reports fresh=True on a measured iteration.
            runner_fresh, _ = _make_fake_runner(force_fresh_on_iter=1)
            with (
                mock.patch.object(BENCH, 'discover_linker', return_value=fake_lld_info),
                mock.patch.object(BENCH, '_run_with_maxrss', side_effect=runner_fresh),
                mock.patch.object(
                    BENCH.shutil,
                    'which',
                    side_effect=lambda name: '/usr/bin/cargo' if name == 'cargo' else None,
                ),
            ):
                data_fresh = BENCH.run_linker_benchmarks(
                    linkers=['rust-lld'],
                    threads_list=[2],
                    profiles=['release-lto'],
                    target_dir=target_root / 'fresh-fail',
                    package='af',
                    bin_name='af',
                    iterations=2,
                    repo_root=fake_repo,
                )
            self.assertEqual(data_fresh['results'][0]['status'], 'failed')
            self.assertIn('fresh=True', data_fresh['results'][0]['reason'])

            # 3. Debuginfo check inspects test binaries in deps/ (catches stripped test exe).
            runner_dbg_fail, _ = _make_fake_runner(corrupt_test_debuginfo=True)
            with (
                mock.patch.object(BENCH, 'discover_linker', return_value=fake_lld_info),
                mock.patch.object(BENCH, '_run_with_maxrss', side_effect=runner_dbg_fail),
                mock.patch.object(
                    BENCH.shutil,
                    'which',
                    side_effect=lambda name: '/usr/bin/cargo' if name == 'cargo' else None,
                ),
            ):
                data_dbg = BENCH.run_linker_benchmarks(
                    linkers=['rust-lld'],
                    threads_list=[2],
                    profiles=['debug-test'],
                    target_dir=target_root / 'dbg-fail',
                    package='af',
                    bin_name='af',
                    iterations=2,
                    repo_root=fake_repo,
                )
            self.assertEqual(data_dbg['results'][0]['status'], 'measured')
            self.assertFalse(data_dbg['results'][0]['debuginfo']['fidelity_ok'])
            self.assertIn('integ-eeee5555ffff6666', data_dbg['results'][0]['debuginfo']['detail'])

            # 4. Reproducibility check hashes test binaries in deps/ (catches byte drift).
            runner_drift, _ = _make_fake_runner(nondeterministic_test_bytes=True)
            with (
                mock.patch.object(BENCH, 'discover_linker', return_value=fake_lld_info),
                mock.patch.object(BENCH, '_run_with_maxrss', side_effect=runner_drift),
                mock.patch.object(
                    BENCH.shutil,
                    'which',
                    side_effect=lambda name: '/usr/bin/cargo' if name == 'cargo' else None,
                ),
            ):
                data_drift = BENCH.run_linker_benchmarks(
                    linkers=['rust-lld'],
                    threads_list=[2],
                    profiles=['debug-test'],
                    target_dir=target_root / 'repro-drift',
                    package='af',
                    bin_name='af',
                    iterations=2,
                    repo_root=fake_repo,
                )
            self.assertEqual(data_drift['results'][0]['status'], 'measured')
            self.assertFalse(data_drift['results'][0]['reproducible'])

    def test_run_linker_benchmarks_shims_ld_lld_and_ld_mold_with_dash_b_flag(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake_repo = root / 'repo'
            target_root = fake_repo / 'target' / 'bench-build-linker'
            fake_bin_dir = root / 'fake-linkers'
            fake_repo.mkdir(parents=True)
            fake_bin_dir.mkdir(parents=True)
            fake_lld = fake_bin_dir / 'rust-lld'
            fake_mold = fake_bin_dir / 'mold'
            fake_lld.write_text('#!/bin/sh\n', encoding='utf-8')
            fake_mold.write_text('#!/bin/sh\n', encoding='utf-8')

            discovered_map = {
                'rust-lld': {
                    'linker': 'rust-lld',
                    'available': True,
                    'path': str(fake_lld),
                    'fuse_ld_arg': 'lld',
                    'source': 'mock',
                },
                'mold': {
                    'linker': 'mold',
                    'available': True,
                    'path': str(fake_mold),
                    'fuse_ld_arg': 'mold',
                    'source': 'mock',
                },
            }

            seen_env: dict[str, dict[str, str]] = {}

            def _fake_run(cmd, *, cwd, env):
                cell = Path(env['CARGO_TARGET_DIR'])
                lk = 'mold' if '-fuse-ld=mold' in env['RUSTFLAGS'] else 'rust-lld'
                seen_env[lk] = dict(env)
                rel = cell / 'release'
                rel.mkdir(parents=True, exist_ok=True)
                exe = rel / 'af'
                exe.write_bytes(b'\x7fELF-rel')
                msg = json.dumps(
                    {
                        'reason': 'compiler-artifact',
                        'package_id': f'path+file://{fake_repo}/crates/af#0.16.0',
                        'target': {'name': 'af', 'kind': ['bin']},
                        'profile': {'test': False},
                        'executable': str(exe),
                        'filenames': [str(exe)],
                        'fresh': False,
                    }
                )
                return 0, msg + '\n', '', 1.0, 200_000

            with (
                mock.patch.object(BENCH, 'discover_linker', side_effect=lambda lk: discovered_map[lk]),
                mock.patch.object(BENCH, '_run_with_maxrss', side_effect=_fake_run),
                mock.patch.object(
                    BENCH.shutil,
                    'which',
                    side_effect=lambda name: '/usr/bin/cargo' if name == 'cargo' else None,
                ),
            ):
                BENCH.run_linker_benchmarks(
                    linkers=['rust-lld', 'mold'],
                    threads_list=[2],
                    profiles=['release-lto'],
                    target_dir=target_root,
                    package='af',
                    bin_name='af',
                    iterations=2,
                    repo_root=fake_repo,
                )

            for lk, shim_name, expected_target in (
                ('rust-lld', 'ld.lld', fake_lld),
                ('mold', 'ld.mold', fake_mold),
            ):
                self.assertIn(lk, seen_env)
                cell = Path(seen_env[lk]['CARGO_TARGET_DIR'])
                shim_dir = cell / '.linker-shim'
                shim_link = shim_dir / shim_name
                self.assertTrue(shim_link.is_symlink(), f'missing symlink {shim_link}')
                self.assertEqual(shim_link.resolve(), expected_target.resolve())
                self.assertIn(f'-C link-arg=-B{shim_dir}', seen_env[lk]['RUSTFLAGS'])
                self.assertTrue(seen_env[lk]['PATH'].startswith(f'{shim_dir}:'))
                self.assertEqual(seen_env[lk].get('CARGO_PROFILE_RELEASE_LTO'), 'thin')
                self.assertEqual(seen_env[lk].get('CARGO_PROFILE_RELEASE_CODEGEN_UNITS'), '1')
                self.assertNotIn('-C lto', seen_env[lk]['RUSTFLAGS'])

    def test_run_cargo_timings_clean_refuses_repo_root_home_and_ancestors(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            fake_home = root / 'home'
            fake_repo = fake_home / 'projects' / 'af'
            fake_repo.mkdir(parents=True)
            sentinel_repo = fake_repo / 'Cargo.toml'
            sentinel_repo.write_text('[workspace]\n', encoding='utf-8')
            sentinel_home = fake_home / '.bashrc'
            sentinel_home.write_text('# keep\n', encoding='utf-8')

            # Safe paths inside `<repo_root>/target` pass the clean guard.
            BENCH._guard_clean_target_dir(
                fake_repo / 'target' / 'bench-build-linker',
                repo_root=fake_repo,
                home_dir=fake_home,
            )
            BENCH._guard_clean_target_dir(
                fake_repo / 'target',
                repo_root=fake_repo,
                home_dir=fake_home,
            )

            # repo_root, $HOME, their ancestors, and `/` MUST fail closed — even with allow_external=True.
            for dangerous in (fake_repo, fake_repo.parent, fake_home, Path('/')):
                with self.assertRaises(BENCH.BenchmarkContractError):
                    BENCH._guard_clean_target_dir(
                        dangerous,
                        repo_root=fake_repo,
                        home_dir=fake_home,
                    )
                with (
                    mock.patch.object(BENCH.Path, 'home', return_value=fake_home),
                    mock.patch.object(BENCH.shutil, 'rmtree') as mock_rmtree,
                ):
                    with self.assertRaises(BENCH.BenchmarkContractError):
                        BENCH.run_cargo_timings(
                            mode='build',
                            target_dir=dangerous,
                            repo_root=fake_repo,
                            clean_first=True,
                            allow_external_target_dir=True,
                        )
                    mock_rmtree.assert_not_called()

            self.assertTrue(sentinel_repo.exists())
            self.assertTrue(sentinel_home.exists())

    def test_run_linker_benchmarks_real_workspace_with_lib_proc_macro_and_build_rs(self):
        """Non-mocked regression test: release-lto must succeed with lib, proc-macro, and build.rs."""
        cargo = BENCH.shutil.which('cargo')
        self.assertIsNotNone(cargo, 'cargo must be available on PATH')
        lld_info = BENCH.discover_linker('rust-lld')

        with tempfile.TemporaryDirectory() as td:
            ws = Path(td) / 'ws'
            (ws / 'dep-lib' / 'src').mkdir(parents=True)
            (ws / 'dep-macro' / 'src').mkdir(parents=True)
            (ws / 'app' / 'src').mkdir(parents=True)

            toolchain_toml = REPO_ROOT / 'rust-toolchain.toml'
            if toolchain_toml.is_file():
                (ws / 'rust-toolchain.toml').write_text(
                    toolchain_toml.read_text(encoding='utf-8'), encoding='utf-8'
                )

            (ws / 'Cargo.toml').write_text(
                '[workspace]\n'
                'members = ["dep-lib", "dep-macro", "app"]\n'
                'resolver = "2"\n',
                encoding='utf-8',
            )
            (ws / 'dep-lib' / 'Cargo.toml').write_text(
                '[package]\nname = "dep-lib"\nversion = "0.1.0"\nedition = "2021"\n',
                encoding='utf-8',
            )
            (ws / 'dep-lib' / 'src' / 'lib.rs').write_text(
                'pub fn answer() -> u32 { 40 }\n',
                encoding='utf-8',
            )
            (ws / 'dep-macro' / 'Cargo.toml').write_text(
                '[package]\nname = "dep-macro"\nversion = "0.1.0"\nedition = "2021"\n'
                '[lib]\nproc-macro = true\n',
                encoding='utf-8',
            )
            (ws / 'dep-macro' / 'src' / 'lib.rs').write_text(
                'extern crate proc_macro;\n'
                'use proc_macro::TokenStream;\n'
                '#[proc_macro]\n'
                'pub fn bonus(_input: TokenStream) -> TokenStream {\n'
                '    "2u32".parse().unwrap()\n'
                '}\n',
                encoding='utf-8',
            )
            (ws / 'app' / 'Cargo.toml').write_text(
                '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n'
                '[dependencies]\ndep-lib = { path = "../dep-lib" }\ndep-macro = { path = "../dep-macro" }\n',
                encoding='utf-8',
            )
            (ws / 'app' / 'build.rs').write_text(
                'fn main() {\n'
                '    println!("cargo:rustc-env=APP_BUILD_TAG=ok");\n'
                '}\n',
                encoding='utf-8',
            )
            (ws / 'app' / 'src' / 'main.rs').write_text(
                'fn compute() -> u32 { dep_lib::answer() + dep_macro::bonus!() }\n'
                'fn main() {\n'
                '    println!("{} {}", env!("APP_BUILD_TAG"), compute());\n'
                '}\n'
                '#[cfg(test)]\n'
                'mod tests {\n'
                '    #[test]\n'
                '    fn checks_compute() { assert_eq!(super::compute(), 42); }\n'
                '}\n',
                encoding='utf-8',
            )

            gen = subprocess.run(
                [cargo, 'generate-lockfile', '--offline'],
                cwd=str(ws),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(gen.returncode, 0, gen.stderr)

            if sys.platform == 'linux' and lld_info.get('available'):
                bench = BENCH.run_linker_benchmarks(
                    linkers=['rust-lld'],
                    threads_list=[2],
                    profiles=['debug-test', 'release-lto'],
                    target_dir=ws / 'target' / 'bench-build-linker',
                    package='app',
                    bin_name='app',
                    iterations=2,
                    repo_root=ws,
                )
                by_prof = {r['profile']: r for r in bench['results']}
                for prof in ('debug-test', 'release-lto'):
                    cell = by_prof[prof]
                    self.assertEqual(cell['status'], 'measured', cell)
                    self.assertTrue(cell['fresh_link_verified'], cell)
                    self.assertTrue(cell['reproducible'], cell)
                    self.assertEqual(len(cell['sha256_digests']), 2, cell)
                    self.assertGreater(cell['binary_bytes'], 0, cell)
                self.assertTrue(by_prof['debug-test']['debuginfo']['fidelity_ok'], by_prof['debug-test'])
            else:
                # Non-Linux hosts (e.g. macOS): still verify release-lto Cargo profile env compiles
                # lib + proc-macro + build.rs without `-C embed-bitcode=no` vs `-C lto` conflict.
                env = os.environ.copy()
                env.pop('CARGO_ENCODED_RUSTFLAGS', None)
                env.update(BENCH.build_linker_profile_env('release-lto'))
                env['CARGO_TARGET_DIR'] = str(ws / 'target' / 'bench-build-linker')
                env['RUSTFLAGS'] = f'--remap-path-prefix={ws}=/af-src'
                proc = subprocess.run(
                    [cargo, 'build', '--locked', '--release', '-p', 'app', '--bin', 'app'],
                    cwd=str(ws),
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)


if __name__ == '__main__':
    unittest.main()
