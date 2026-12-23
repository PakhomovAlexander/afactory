#!/usr/bin/env python3
"""Unit and contract tests for scripts/bench-build-linker.py (#723)."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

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
            # Must be genuinely outside /tmp, fake_tmp, and fake_home/.cache even when default TMPDIR=/tmp.
            safe_target = REPO_ROOT / 'target' / 'bench-build-linker-unit-test'

            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    Path('/tmp/af-leaked-target'),
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    fake_tmp / 'nested-target',
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )
            with self.assertRaises(BENCH.BenchmarkContractError):
                BENCH.validate_cargo_target_dir(
                    fake_cache,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                )
            self.assertEqual(
                BENCH.validate_cargo_target_dir(
                    safe_target,
                    home_dir=fake_home,
                    tmpdir=str(fake_tmp),
                ),
                safe_target.resolve(),
            )
            # Symlink under repo target/ escaping into /tmp must still be refused after resolve().
            sym_parent = REPO_ROOT / 'target' / 'tmp'
            sym_parent.mkdir(parents=True, exist_ok=True)
            sym_path = sym_parent / f'bench-symlink-escape-{os.getpid()}'
            sym_path.unlink(missing_ok=True)
            try:
                sym_path.symlink_to(Path('/tmp'))
                with self.assertRaises(BENCH.BenchmarkContractError):
                    BENCH.validate_cargo_target_dir(
                        sym_path / 'escaped-target',
                        home_dir=fake_home,
                        tmpdir=str(fake_tmp),
                    )
            finally:
                sym_path.unlink(missing_ok=True)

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
        base_lld = {
            'linker': 'rust-lld',
            'profile': 'debug-test',
            'threads': 2,
            'status': 'measured',
            'median_wall_s': 10.0,
            'peak_maxrss_kib': 800_000,
            'binary_bytes': 12_000_000,
            'debuginfo': {'fidelity_ok': True},
            'reproducible': True,
        }
        good_mold = {
            'linker': 'mold',
            'profile': 'debug-test',
            'threads': 2,
            'status': 'measured',
            'median_wall_s': 6.0,
            'peak_maxrss_kib': 900_000,
            'binary_bytes': 11_900_000,
            'debuginfo': {'fidelity_ok': True},
            'reproducible': True,
        }

        # Passes all 4 criteria -> recommend switch.
        gate_ok = BENCH.evaluate_production_switch_gate([base_lld, good_mold])
        self.assertTrue(gate_ok['switch_recommended'])
        self.assertEqual(gate_ok['target_linker'], 'mold')

        # Fails reproducibility -> reject switch.
        bad_repro = {**good_mold, 'reproducible': False}
        gate_repro = BENCH.evaluate_production_switch_gate([base_lld, bad_repro])
        self.assertFalse(gate_repro['switch_recommended'])
        self.assertIn('reproducibility', ' '.join(gate_repro['reasons']))

        # Fails debuginfo fidelity -> reject switch.
        bad_dbg = {**good_mold, 'debuginfo': {'fidelity_ok': False}}
        gate_dbg = BENCH.evaluate_production_switch_gate([base_lld, bad_dbg])
        self.assertFalse(gate_dbg['switch_recommended'])
        self.assertIn('debuginfo', ' '.join(gate_dbg['reasons']))

        # Exceeds B6 2.5 GiB RSS ceiling -> reject switch.
        bad_rss = {**good_mold, 'peak_maxrss_kib': BENCH.LINK_MAX_RSS_CEILING_KIB + 1}
        gate_rss = BENCH.evaluate_production_switch_gate([base_lld, bad_rss])
        self.assertFalse(gate_rss['switch_recommended'])
        self.assertIn('RSS ceiling', ' '.join(gate_rss['reasons']))

        # Insufficient speedup (<1.15x) -> reject switch.
        slow_mold = {**good_mold, 'median_wall_s': 9.5}
        gate_slow = BENCH.evaluate_production_switch_gate([base_lld, slow_mold])
        self.assertFalse(gate_slow['switch_recommended'])

        # Unavailable mold -> honestly keep rust-lld.
        unavail_mold = {'linker': 'mold', 'profile': 'debug-test', 'threads': 2, 'status': 'unavailable'}
        gate_unavail = BENCH.evaluate_production_switch_gate([base_lld, unavail_mold])
        self.assertFalse(gate_unavail['switch_recommended'])
        self.assertEqual(gate_unavail['target_linker'], 'rust-lld')

        # Partial failure: mold passes debug-test with 1.67x speedup but fails release-lto -> MUST reject switch.
        rel_lld = {**base_lld, 'profile': 'release-lto'}
        rel_mold_failed = {
            'linker': 'mold',
            'profile': 'release-lto',
            'threads': 2,
            'status': 'failed',
            'reason': 'LTO link error',
        }
        gate_partial_fail = BENCH.evaluate_production_switch_gate([base_lld, good_mold, rel_lld, rel_mold_failed])
        self.assertFalse(gate_partial_fail['switch_recommended'])
        self.assertEqual(gate_partial_fail['target_linker'], 'rust-lld')
        self.assertIn('failed', ' '.join(gate_partial_fail['reasons']))

        # Missing matched cell for a second baseline rust-lld cell -> MUST reject switch.
        gate_unmatched = BENCH.evaluate_production_switch_gate([base_lld, good_mold, rel_lld])
        self.assertFalse(gate_unmatched['switch_recommended'])
        self.assertIn('missing measured mold cell', ' '.join(gate_unmatched['reasons']))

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

    def test_build_linker_rustflags_and_schema_check_fail_closed(self):
        info = {'linker': 'rust-lld', 'fuse_ld_arg': 'lld'}
        dbg_flags = BENCH.build_linker_rustflags(linker_info=info, threads=2, profile='debug-test')
        self.assertIn('-C link-arg=-fuse-ld=lld', dbg_flags)
        self.assertIn('-C link-arg=-Wl,--threads=2', dbg_flags)
        self.assertNotIn('-C lto=thin', dbg_flags)

        rel_flags = BENCH.build_linker_rustflags(linker_info=info, threads=4, profile='release-lto')
        self.assertIn('-C lto=thin', rel_flags)
        self.assertIn('-C link-arg=-Wl,--threads=4', rel_flags)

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


if __name__ == '__main__':
    unittest.main()
