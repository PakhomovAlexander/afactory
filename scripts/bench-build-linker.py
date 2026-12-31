#!/usr/bin/env python3
"""#723 Build-refactoring & linker benchmark analyzer (Phase 3).

Supports four deterministic subcommands:
  - graph:       Analyze workspace crate fan-in / rebuild blast radius via `cargo metadata`
                 and emit prioritized #723 crate-split / feature-gating recommendations.
  - timings:     Run `cargo build --locked --timings` and/or `cargo test --locked --no-run
                 --timings` (or parse an existing Cargo timings HTML/JSON artifact with
                 `--parse-only`) to extract critical-path crates and rebuild edges.
  - linker:      Benchmark `rust-lld` vs `mold` across thread counts (default `2,4`) on
                 representative Linux `debug-test` and `release-lto` profiles, measuring:
                   1. wall time (median/min/max)
                   2. peak RSS (`maxrss_kib`)
                   3. binary size (`binary_bytes`)
                   4. debuginfo / line-table fidelity (`.debug_line`, `.debug_info`, etc.)
                   5. build reproducibility (repeated clean-link SHA-256 parity)
                 Evaluates an explicit production-switch gate against the B6 2.5 GiB
                 per-link RAM ceiling and fidelity/reproducibility invariants.
  - report:      Render combined JSON (`af.bench-build-linker/1`) and Markdown report.
  - schema-check: Validate an `af.bench-build-linker/1` JSON report fail-closed.

Safety invariants:
  - Never uses `/tmp`, `$TMPDIR`, or `~/.cache` for `CARGO_TARGET_DIR` (AGENTS.md).
  - Never fabricates or silently substitutes missing linkers (`mold` absent -> `unavailable`).
  - Zero network calls, zero repository mutations.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any

sys.dont_write_bytecode = True

SCHEMA = 'af.bench-build-linker/1'
REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_TARGET_DIR = REPO_ROOT / 'target' / 'bench-build-linker'

# B6 per-link RAM ceiling from IMPLEMENTATION-PLAN.md (2.5 GiB).
LINK_MAX_RSS_CEILING_KIB = int(2.5 * 1024 * 1024)

UNIT_DATA_PREFIX_RE = re.compile(r'const\s+UNIT_DATA\s*=\s*')
CONCURRENCY_DATA_PREFIX_RE = re.compile(r'const\s+CONCURRENCY_DATA\s*=\s*')

SUPPORTED_LINKERS = ('rust-lld', 'mold')
SUPPORTED_PROFILES = ('debug-test', 'release-lto')
_UTC_TIMESTAMP_RE = re.compile(r'^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$')
_SHA256_RE = re.compile(r'^[0-9a-f]{64}$')


def _is_strict_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_finite_number(value: Any) -> bool:
    return (
        not isinstance(value, bool)
        and isinstance(value, (int, float))
        and math.isfinite(float(value))
    )


def _is_sha256(value: Any) -> bool:
    return isinstance(value, str) and bool(_SHA256_RE.match(value))


class BenchmarkContractError(Exception):
    """Raised when safety, schema, or invocation invariants fail closed."""


def _now_utc() -> str:
    return time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())


def _canonical_json(data: Any) -> str:
    return json.dumps(data, indent=2, sort_keys=True, allow_nan=False) + '\n'


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open('rb') as handle:
        while True:
            chunk = handle.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _is_relative_to(path: Path, parent: Path) -> bool:
    try:
        path.relative_to(parent)
        return True
    except ValueError:
        return False


def validate_cargo_target_dir(
    target_dir: Path,
    *,
    repo_root: Path | None = None,
    allow_external: bool = False,
    home_dir: Path | None = None,
    tmpdir: str | None = None,
) -> Path:
    """Enforce AGENTS.md: never place CARGO_TARGET_DIR under /tmp, $TMPDIR, or ~/.cache.

    Paths that resolve strictly inside `<repo_root>/target` (without escaping via
    symlinks or `..`) are permitted even when the checkout or AF sandbox itself
    lives under `/tmp` or `$TMPDIR`.
    """
    resolved = target_dir.expanduser().resolve()
    if allow_external:
        return resolved

    effective_repo = (repo_root if repo_root is not None else REPO_ROOT).expanduser().resolve()
    # Keep the `target` component unresolved so a symlink at `<repo_root>/target`
    # pointing into /tmp, $TMPDIR, or ~/.cache cannot bypass the check.
    repo_target_root = effective_repo / 'target'
    if resolved == repo_target_root or _is_relative_to(resolved, repo_target_root):
        return resolved

    forbidden_roots: list[tuple[str, Path]] = [
        ('/tmp', Path('/tmp').resolve()),
    ]
    raw_tmp = tmpdir if tmpdir is not None else os.environ.get('TMPDIR')
    if raw_tmp:
        forbidden_roots.append(('$TMPDIR', Path(raw_tmp).expanduser().resolve()))
    home = home_dir if home_dir is not None else Path.home()
    forbidden_roots.append(('~/.cache', (home / '.cache').resolve()))

    for label, root in forbidden_roots:
        if resolved == root or _is_relative_to(resolved, root):
            raise BenchmarkContractError(
                f'refusing CARGO_TARGET_DIR under {label} ({resolved}); '
                'build inside the checkout target/ directory instead'
            )
    return resolved


def _run_with_maxrss(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
) -> tuple[int, str, str, float, int]:
    """Run a subprocess and capture exact wall seconds and child ru_maxrss in KiB."""
    start = time.monotonic()
    with (
        tempfile.TemporaryFile(mode='w+b') as out_f,
        tempfile.TemporaryFile(mode='w+b') as err_f,
    ):
        reaped = False
        proc = subprocess.Popen(
            cmd,
            cwd=str(cwd),
            env=env,
            stdout=out_f,
            stderr=err_f,
        )
        try:
            _, status, rusage = os.wait4(proc.pid, 0)
            reaped = True
            wall_seconds = time.monotonic() - start
            if os.WIFEXITED(status):
                returncode = os.WEXITSTATUS(status)
            elif os.WIFSIGNALED(status):
                returncode = -os.WTERMSIG(status)
            else:
                returncode = 1
            proc.returncode = returncode
        finally:
            if not reaped and proc.returncode is None:
                try:
                    proc.kill()
                except OSError:
                    pass
                try:
                    proc.wait()
                except OSError:
                    pass
        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read().decode('utf-8', errors='replace')
        stderr = err_f.read().decode('utf-8', errors='replace')

    # Linux wait4 reports ru_maxrss in KiB; macOS reports bytes.
    raw_maxrss = int(rusage.ru_maxrss)
    maxrss_kib = raw_maxrss // 1024 if sys.platform == 'darwin' else raw_maxrss
    return returncode, stdout, stderr, wall_seconds, maxrss_kib


# ---------------------------------------------------------------------------
# 1. Workspace crate graph & #723 rebuild blast-radius analysis
# ---------------------------------------------------------------------------


def analyze_workspace_metadata(metadata: dict[str, Any]) -> dict[str, Any]:
    """Compute direct/transitive rebuild blast radius and depth for workspace crates."""
    packages = metadata.get('packages')
    if not isinstance(packages, list) or not packages:
        raise BenchmarkContractError('cargo metadata contains no workspace packages')

    workspace_names = {p['name'] for p in packages if isinstance(p, dict) and 'name' in p}
    fwd: dict[str, set[str]] = {name: set() for name in workspace_names}
    rev: dict[str, set[str]] = {name: set() for name in workspace_names}
    kinds: dict[str, list[str]] = {}
    manifest_paths: dict[str, str] = {}

    for pkg in packages:
        name = pkg['name']
        manifest_paths[name] = str(pkg.get('manifest_path', ''))
        pkg_kinds: set[str] = set()
        for tgt in pkg.get('targets', []):
            for k in tgt.get('kind', []):
                pkg_kinds.add(str(k))
        kinds[name] = sorted(pkg_kinds)
        for dep in pkg.get('dependencies', []):
            dep_name = dep.get('name')
            # Only workspace path dependencies (normal/build, excluding dev-only cycles for rebuild fan-in)
            dep_kind = dep.get('kind')
            if dep_name in workspace_names and dep_name != name and dep_kind != 'dev':
                fwd[name].add(dep_name)
                rev[dep_name].add(name)

    def _transitive(start: str, adj: dict[str, set[str]]) -> set[str]:
        seen: set[str] = set()
        stack = list(adj[start])
        while stack:
            cur = stack.pop()
            if cur not in seen:
                seen.add(cur)
                stack.extend(adj[cur])
        return seen

    depth_memo: dict[str, int] = {}

    def _depth(node: str, visiting: set[str]) -> int:
        if node in depth_memo:
            return depth_memo[node]
        if node in visiting:
            return 0
        visiting.add(node)
        best = 0
        for dep in fwd[node]:
            best = max(best, 1 + _depth(dep, visiting))
        visiting.remove(node)
        depth_memo[node] = best
        return best

    crates: list[dict[str, Any]] = []
    total = len(workspace_names)
    for name in sorted(workspace_names):
        direct_deps = sorted(fwd[name])
        direct_dependents = sorted(rev[name])
        trans_dependents = sorted(_transitive(name, rev))
        blast_ratio = round(len(trans_dependents) / total, 4) if total else 0.0
        crates.append(
            {
                'name': name,
                'kinds': kinds[name],
                'is_proc_macro': 'proc-macro' in kinds[name],
                'direct_deps': len(direct_deps),
                'direct_dependents': len(direct_dependents),
                'transitive_dependents': len(trans_dependents),
                'blast_radius_ratio': blast_ratio,
                'dag_depth': _depth(name, set()),
                'direct_dep_names': direct_deps,
                'direct_dependent_names': direct_dependents,
            }
        )

    crates_by_blast = sorted(
        crates,
        key=lambda c: (-c['transitive_dependents'], -c['direct_dependents'], c['name']),
    )

    recommendations: list[dict[str, Any]] = []
    for entry in crates_by_blast:
        if entry['blast_radius_ratio'] >= 0.40 or entry['is_proc_macro']:
            if entry['is_proc_macro']:
                strategy = 'isolate-proc-macro'
                rationale = (
                    f"{entry['name']} is a proc-macro crate affecting "
                    f"{entry['transitive_dependents']}/{total} crates; keep minimal dependencies "
                    'and avoid workspace-version churn.'
                )
            elif entry['direct_dependents'] >= 10:
                strategy = 'split-narrow-traits-and-types'
                rationale = (
                    f"{entry['name']} has high direct fan-in ({entry['direct_dependents']} direct, "
                    f"{entry['transitive_dependents']}/{total} transitive); splitting rarely-changing "
                    'schema/ID types from fast-changing helpers cuts incremental rebuild edges.'
                )
            else:
                strategy = 'feature-gate-or-decouple-leaves'
                rationale = (
                    f"{entry['name']} sits on {entry['transitive_dependents']}/{total} transitive "
                    'rebuild paths; audit non-essential features and keep public API surface stable.'
                )
            recommendations.append(
                {
                    'crate': entry['name'],
                    'strategy': strategy,
                    'direct_dependents': entry['direct_dependents'],
                    'transitive_dependents': entry['transitive_dependents'],
                    'blast_radius_ratio': entry['blast_radius_ratio'],
                    'rationale': rationale,
                }
            )

    max_depth = max((c['dag_depth'] for c in crates), default=0)
    return {
        'workspace_crate_count': total,
        'max_dag_depth': max_depth,
        'top_blast_radius': crates_by_blast[:15],
        'crates': crates,
        'recommendations': recommendations,
    }


def collect_workspace_graph(repo_root: Path = REPO_ROOT) -> dict[str, Any]:
    cargo = shutil.which('cargo')
    if not cargo:
        raise BenchmarkContractError('cargo not found on PATH')
    proc = subprocess.run(
        [cargo, 'metadata', '--no-deps', '--format-version', '1'],
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise BenchmarkContractError(f'cargo metadata failed: {proc.stderr.strip()}')
    return analyze_workspace_metadata(json.loads(proc.stdout))


# ---------------------------------------------------------------------------
# 2. Cargo --timings parser (HTML UNIT_DATA and JSON lines) & critical-path DAG
# ---------------------------------------------------------------------------


def _extract_js_array(text: str, prefix_re: re.Pattern[str]) -> list[Any] | None:
    match = prefix_re.search(text)
    if not match:
        return None
    decoder = json.JSONDecoder()
    try:
        value, _ = decoder.raw_decode(text, match.end())
    except json.JSONDecodeError as exc:
        raise BenchmarkContractError(f'malformed embedded timing JSON array: {exc}') from exc
    if not isinstance(value, list):
        raise BenchmarkContractError('embedded timing payload is not a JSON array')
    return value


def parse_cargo_timings(path: Path, *, graph: dict[str, Any] | None = None) -> dict[str, Any]:
    """Parse Cargo timing output from stable HTML (`const UNIT_DATA = [...]`) or JSON/NDJSON."""
    text = path.read_text(encoding='utf-8')
    units: list[dict[str, Any]] = []
    concurrency: list[dict[str, Any]] = []
    source_format = 'unknown'

    raw_units = _extract_js_array(text, UNIT_DATA_PREFIX_RE)
    if raw_units is not None:
        source_format = 'cargo-html'
        for idx, item in enumerate(raw_units):
            if not isinstance(item, dict):
                continue
            units.append(_normalize_timing_unit(item, fallback_idx=idx))
        raw_conc = _extract_js_array(text, CONCURRENCY_DATA_PREFIX_RE)
        if raw_conc is not None:
            concurrency = [c for c in raw_conc if isinstance(c, dict)]
    else:
        stripped = text.strip()
        if not stripped:
            raise BenchmarkContractError(f'empty timings file: {path}')
        if stripped.startswith('[') or stripped.startswith('{'):
            try:
                parsed = json.loads(stripped)
                source_format = 'cargo-json'
                raw_list = parsed if isinstance(parsed, list) else parsed.get('units', [])
                for idx, item in enumerate(raw_list):
                    if isinstance(item, dict):
                        units.append(_normalize_timing_unit(item, fallback_idx=idx))
            except json.JSONDecodeError:
                # Cargo --timings=json emits NDJSON records.
                source_format = 'cargo-ndjson'
                idx = 0
                for line in stripped.splitlines():
                    line = line.strip()
                    if not line:
                        continue
                    rec = json.loads(line)
                    if isinstance(rec, dict) and (
                        rec.get('reason') in (None, 'timing-info', 'unit')
                        or 'duration' in rec
                    ):
                        units.append(_normalize_timing_unit(rec, fallback_idx=idx))
                        idx += 1
        else:
            raise BenchmarkContractError(f'unrecognized cargo timings format in {path}')

    if not units:
        raise BenchmarkContractError(f'no timing units parsed from {path}')

    return summarize_timings(units, source_format=source_format, concurrency=concurrency, graph=graph)


def _normalize_timing_unit(item: dict[str, Any], *, fallback_idx: int) -> dict[str, Any]:
    idx = int(item.get('i', fallback_idx))
    name = str(item.get('name') or item.get('package_name') or f'unit-{idx}')
    version = str(item.get('version', ''))
    target = str(item.get('target', ''))
    mode = str(item.get('mode', 'todo'))
    start = float(item.get('start', 0.0))
    duration = float(item.get('duration', 0.0))
    rmeta_time = item.get('rmeta_time')
    rmeta_val = float(rmeta_time) if rmeta_time is not None else None
    if not math.isfinite(start) or start < 0.0:
        raise BenchmarkContractError(f'non-finite or negative timing start for {name!r}: {start!r}')
    if not math.isfinite(duration) or duration < 0.0:
        raise BenchmarkContractError(f'non-finite or negative timing duration for {name!r}: {duration!r}')
    if rmeta_val is not None and (not math.isfinite(rmeta_val) or rmeta_val < 0.0):
        raise BenchmarkContractError(f'non-finite or negative rmeta_time for {name!r}: {rmeta_val!r}')
    codegen_val = max(0.0, duration - rmeta_val) if rmeta_val is not None else None

    raw_full = item.get('unlocked_units') or []
    unlocked_full = sorted({u for u in raw_full if isinstance(u, int)}) if isinstance(raw_full, list) else []
    raw_rmeta = item.get('unlocked_rmeta_units') or []
    unlocked_rmeta = (
        sorted({u for u in raw_rmeta if isinstance(u, int) and u not in unlocked_full})
        if isinstance(raw_rmeta, list)
        else []
    )

    features = item.get('features') or []
    return {
        'i': idx,
        'name': name,
        'version': version,
        'target': target,
        'mode': mode,
        'start': round(start, 4),
        'end': round(start + duration, 4),
        'duration': round(duration, 4),
        'rmeta_time': round(rmeta_val, 4) if rmeta_val is not None else None,
        'codegen_time': round(codegen_val, 4) if codegen_val is not None else None,
        'unlocked_units': unlocked_full,
        'unlocked_rmeta_units': unlocked_rmeta,
        'features': [str(f) for f in features] if isinstance(features, list) else [],
    }


def summarize_timings(
    units: list[dict[str, Any]],
    *,
    source_format: str,
    concurrency: list[dict[str, Any]] | None = None,
    graph: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Compute top slow crates, exact critical path, and concurrency metrics."""
    by_id: dict[int, dict[str, Any]] = {u['i']: u for u in units}
    total_wall = max((u['end'] for u in units), default=0.0)
    total_cpu_time = sum(u['duration'] for u in units)

    # Reconstruct critical path through full and pipelined rmeta DAG edges.
    # Full edges carry weight=parent.duration; pipelined rmeta edges carry weight=parent.rmeta_time.
    predecessors: dict[int, list[tuple[int, float, str]]] = {u['i']: [] for u in units}
    indegree: dict[int, int] = {u['i']: 0 for u in units}
    children: dict[int, list[int]] = {u['i']: [] for u in units}
    for u in units:
        uid = u['i']
        for child_id in u['unlocked_units']:
            if child_id in predecessors and child_id != uid:
                predecessors[child_id].append((uid, u['duration'], 'full'))
                children[uid].append(child_id)
                indegree[child_id] += 1
        rmeta_w = u['rmeta_time'] if u['rmeta_time'] is not None else u['duration']
        for child_id in u.get('unlocked_rmeta_units', ()):
            if child_id in predecessors and child_id != uid:
                predecessors[child_id].append((uid, rmeta_w, 'rmeta'))
                children[uid].append(child_id)
                indegree[child_id] += 1

    # Kahn topological sort with deterministic (start, end, i) priority; append any remainder deterministically.
    ready = sorted(
        (uid for uid, deg in indegree.items() if deg == 0),
        key=lambda uid: (by_id[uid]['start'], by_id[uid]['end'], uid),
    )
    topo_order: list[int] = []
    while ready:
        uid = ready.pop(0)
        topo_order.append(uid)
        for cid in children[uid]:
            indegree[cid] -= 1
            if indegree[cid] == 0:
                ready.append(cid)
                ready.sort(key=lambda nid: (by_id[nid]['start'], by_id[nid]['end'], nid))
    if len(topo_order) < len(units):
        seen_topo = set(topo_order)
        rest = sorted(
            (u['i'] for u in units if u['i'] not in seen_topo),
            key=lambda uid: (by_id[uid]['start'], by_id[uid]['end'], uid),
        )
        topo_order.extend(rest)

    # Dynamic programming: dp_start[u] is longest weighted path reaching the start of unit u;
    # total path ending at u has cost dp_start[u] + u.duration.
    dp_start: dict[int, float] = {}
    dp_prev: dict[int, tuple[int, float, str] | None] = {}
    for uid in topo_order:
        best_prev: tuple[int, float, str] | None = None
        best_cost = 0.0
        for pid, edge_w, edge_kind in predecessors[uid]:
            if pid in dp_start:
                cand = dp_start[pid] + edge_w
                if cand > best_cost:
                    best_cost = cand
                    best_prev = (pid, edge_w, edge_kind)
        dp_start[uid] = best_cost
        dp_prev[uid] = best_prev

    end_node = max(
        topo_order,
        key=lambda uid: (dp_start[uid] + by_id[uid]['duration'], by_id[uid]['end'], -uid),
    )
    crit_duration = round(dp_start[end_node] + by_id[end_node]['duration'], 4)
    crit_chain: list[dict[str, Any]] = []
    cur: int | None = end_node
    via_edge: str | None = None
    seen_guard: set[int] = set()
    while cur is not None and cur not in seen_guard:
        seen_guard.add(cur)
        u = by_id[cur]
        crit_chain.append(
            {
                'i': u['i'],
                'name': u['name'],
                'target': u['target'],
                'start': u['start'],
                'duration': u['duration'],
                'rmeta_time': u['rmeta_time'],
                'codegen_time': u['codegen_time'],
                'edge_to_next': via_edge,
            }
        )
        prev_info = dp_prev.get(cur)
        if prev_info is None:
            cur = None
            via_edge = None
        else:
            cur, _w, via_edge = prev_info
    crit_chain.reverse()

    # Aggregate per crate name across targets/units.
    crate_agg: dict[str, dict[str, Any]] = {}
    for u in units:
        entry = crate_agg.setdefault(
            u['name'],
            {
                'name': u['name'],
                'units': 0,
                'total_duration_s': 0.0,
                'max_unit_duration_s': 0.0,
                'total_rmeta_s': 0.0,
                'total_codegen_s': 0.0,
                'unlocked_count': 0,
            },
        )
        entry['units'] += 1
        entry['total_duration_s'] += u['duration']
        entry['max_unit_duration_s'] = max(entry['max_unit_duration_s'], u['duration'])
        if u['rmeta_time'] is not None:
            entry['total_rmeta_s'] += u['rmeta_time']
        if u['codegen_time'] is not None:
            entry['total_codegen_s'] += u['codegen_time']
        entry['unlocked_count'] += len(u['unlocked_units']) + len(u.get('unlocked_rmeta_units', ()))

    top_crates = sorted(
        (
            {
                **v,
                'total_duration_s': round(v['total_duration_s'], 4),
                'max_unit_duration_s': round(v['max_unit_duration_s'], 4),
                'total_rmeta_s': round(v['total_rmeta_s'], 4),
                'total_codegen_s': round(v['total_codegen_s'], 4),
            }
            for v in crate_agg.values()
        ),
        key=lambda c: (-c['total_duration_s'], c['name']),
    )

    blast_by_crate: dict[str, int] = {}
    if graph:
        for c in graph.get('crates', []):
            blast_by_crate[c['name']] = int(c.get('transitive_dependents', 0))

    refactor_priorities: list[dict[str, Any]] = []
    for c in top_crates:
        blast = blast_by_crate.get(c['name'], 0)
        if blast > 0:
            # Impact score = unit build cost * (1 + transitive dependents)
            score = round(c['total_duration_s'] * (1 + blast), 3)
            refactor_priorities.append(
                {
                    'crate': c['name'],
                    'total_duration_s': c['total_duration_s'],
                    'transitive_dependents': blast,
                    'rebuild_impact_score': score,
                }
            )
    refactor_priorities.sort(key=lambda r: (-r['rebuild_impact_score'], r['crate']))

    avg_parallelism = round(total_cpu_time / total_wall, 3) if total_wall > 0 else 0.0
    peak_active = max((int(c.get('active', 0)) for c in (concurrency or [])), default=0)

    return {
        'source_format': source_format,
        'unit_count': len(units),
        'total_wall_s': round(total_wall, 4),
        'total_cpu_s': round(total_cpu_time, 4),
        'avg_parallelism': avg_parallelism,
        'peak_active_units': peak_active,
        'critical_path_duration_s': crit_duration,
        'critical_path': crit_chain,
        'top_slow_crates': top_crates[:15],
        'refactor_priorities': refactor_priorities[:10],
    }


def _guard_clean_target_dir(
    validated_target: Path,
    *,
    repo_root: Path = REPO_ROOT,
    home_dir: Path | None = None,
) -> None:
    """Refuse destructive `--clean` deletion of repo_root, $HOME, filesystem root, or their ancestors."""
    resolved_target = validated_target.expanduser().resolve()
    if resolved_target == resolved_target.parent:
        raise BenchmarkContractError(
            f'refusing --clean on filesystem root ({resolved_target})'
        )
    resolved_repo = repo_root.expanduser().resolve()
    if resolved_target == resolved_repo or _is_relative_to(resolved_repo, resolved_target):
        raise BenchmarkContractError(
            f'refusing --clean on repo_root or its ancestor ({resolved_target})'
        )
    resolved_home = (home_dir if home_dir is not None else Path.home()).expanduser().resolve()
    if resolved_target == resolved_home or _is_relative_to(resolved_home, resolved_target):
        raise BenchmarkContractError(
            f'refusing --clean on $HOME or its ancestor ({resolved_target})'
        )


def run_cargo_timings(
    *,
    mode: str,
    target_dir: Path,
    repo_root: Path = REPO_ROOT,
    package: str | None = None,
    jobs: int | None = None,
    clean_first: bool = False,
    allow_external_target_dir: bool = False,
    graph: dict[str, Any] | None = None,
) -> tuple[dict[str, Any], Path]:
    """Execute `cargo build --timings` or `cargo test --no-run --timings` and parse output."""
    validated_target = validate_cargo_target_dir(
        target_dir,
        repo_root=repo_root,
        allow_external=allow_external_target_dir,
    )
    if clean_first:
        _guard_clean_target_dir(validated_target, repo_root=repo_root)
    cargo = shutil.which('cargo')
    if not cargo:
        raise BenchmarkContractError('cargo not found on PATH')

    if clean_first and validated_target.exists():
        shutil.rmtree(validated_target)
    validated_target.mkdir(parents=True, exist_ok=True)

    cmd = [cargo]
    if mode == 'build':
        cmd.extend(['build', '--locked', '--timings'])
    elif mode == 'test-no-run':
        cmd.extend(['test', '--locked', '--no-run', '--timings'])
    else:
        raise BenchmarkContractError(f'unsupported timings mode: {mode}')

    if package:
        cmd.extend(['-p', package])
    else:
        cmd.append('--workspace')
    if jobs is not None:
        cmd.extend(['-j', str(jobs)])

    env = os.environ.copy()
    env['CARGO_TARGET_DIR'] = str(validated_target)
    env['PYTHONDONTWRITEBYTECODE'] = '1'

    rc, _stdout, stderr, wall_s, maxrss_kib = _run_with_maxrss(cmd, cwd=repo_root, env=env)
    if rc != 0:
        raise BenchmarkContractError(f'cargo {mode} --timings failed (rc={rc}): {stderr[-1000:]}')

    timings_dir = validated_target / 'cargo-timings'
    html_files = sorted(timings_dir.glob('cargo-timing*.html'), key=lambda p: p.stat().st_mtime)
    if not html_files:
        raise BenchmarkContractError(f'no cargo-timing*.html generated in {timings_dir}')
    latest = html_files[-1]
    summary = parse_cargo_timings(latest, graph=graph)
    summary['mode'] = mode
    summary['package'] = package or 'workspace'
    summary['command_wall_s'] = round(wall_s, 4)
    summary['command_maxrss_kib'] = maxrss_kib
    summary['timings_file'] = str(latest)
    return summary, latest


# ---------------------------------------------------------------------------
# 3. Linker benchmark (`rust-lld` vs `mold` with `-Wl,--threads=2,4`)
# ---------------------------------------------------------------------------


def discover_linker(linker: str, *, rustc: str | None = None) -> dict[str, Any]:
    """Locate `rust-lld` (from pinned rustup sysroot or PATH) or `mold` (from PATH)."""
    if linker not in SUPPORTED_LINKERS:
        raise BenchmarkContractError(f'unsupported linker: {linker}')

    if linker == 'rust-lld':
        rustc_bin = rustc or shutil.which('rustc')
        if rustc_bin:
            proc = subprocess.run(
                [rustc_bin, '--print', 'sysroot'],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0:
                sysroot = Path(proc.stdout.strip())
                host_proc = subprocess.run(
                    [rustc_bin, '-vV'], capture_output=True, text=True, check=False
                )
                host = 'x86_64-unknown-linux-gnu'
                for line in host_proc.stdout.splitlines():
                    if line.startswith('host:'):
                        host = line.split(':', 1)[1].strip()
                        break
                candidates = [
                    sysroot / 'lib' / 'rustlib' / host / 'bin' / 'gcc-ld' / 'ld.lld',
                    sysroot / 'lib' / 'rustlib' / host / 'bin' / 'rust-lld',
                ]
                for cand in candidates:
                    if cand.is_file() and os.access(cand, os.X_OK):
                        return {
                            'linker': linker,
                            'available': True,
                            'path': str(cand),
                            'fuse_ld_arg': 'lld',
                            'source': 'rustup-sysroot',
                        }
        for name in ('ld.lld', 'rust-lld'):
            found = shutil.which(name)
            if found:
                return {
                    'linker': linker,
                    'available': True,
                    'path': found,
                    'fuse_ld_arg': 'lld',
                    'source': 'path',
                }
        return {
            'linker': linker,
            'available': False,
            'path': None,
            'fuse_ld_arg': 'lld',
            'reason': 'rust-lld / ld.lld not found in rustup sysroot or PATH',
        }

    # mold
    mold_path = shutil.which('mold') or shutil.which('ld.mold')
    if mold_path:
        ver_proc = subprocess.run([mold_path, '--version'], capture_output=True, text=True, check=False)
        return {
            'linker': 'mold',
            'available': True,
            'path': mold_path,
            'fuse_ld_arg': 'mold',
            'version': ver_proc.stdout.strip() if ver_proc.returncode == 0 else '',
            'source': 'path',
        }
    return {
        'linker': 'mold',
        'available': False,
        'path': None,
        'fuse_ld_arg': 'mold',
        'reason': 'mold executable not found on PATH',
    }


def inspect_debuginfo_fidelity(binary_path: Path, *, expected_debug: bool = True) -> dict[str, Any]:
    """Inspect ELF/Mach-O sections to verify line-table / DWARF debuginfo fidelity."""
    if not binary_path.is_file():
        return {
            'binary_exists': False,
            'has_debug_line': False,
            'has_debug_info': False,
            'debug_sections': [],
            'tool': None,
            'fidelity_ok': False,
            'detail': f'binary missing: {binary_path}',
        }

    readelf = shutil.which('readelf')
    objdump = shutil.which('objdump')
    sections: list[str] = []
    tool_used: str | None = None

    if readelf:
        tool_used = 'readelf'
        proc = subprocess.run(
            [readelf, '-W', '-S', str(binary_path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0:
            for line in proc.stdout.splitlines():
                m = re.search(r'\s((?:\.|__)[A-Za-z0-9_.\-]+)\s', line)
                if m and m.group(1).startswith(('.debug', '.zdebug', '__debug')):
                    sections.append(m.group(1))
    elif objdump:
        tool_used = 'objdump'
        proc = subprocess.run(
            [objdump, '-h', str(binary_path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0:
            for line in proc.stdout.splitlines():
                m = re.search(r'\s((?:\.|__)[A-Za-z0-9_.\-]+)\s', line)
                if m and m.group(1).startswith(('.debug', '.zdebug', '__debug')):
                    sections.append(m.group(1))
    else:
        # Pure-Python ELF section name fallback when readelf/objdump are absent.
        tool_used = 'elf-bytes-scan'
        data = binary_path.read_bytes()
        for sec in (b'.debug_line', b'.debug_info', b'.debug_abbrev', b'.debug_str'):
            if sec in data:
                sections.append(sec.decode('ascii'))

    sections = sorted(set(sections))
    has_debug_line = any(s in sections for s in ('.debug_line', '.zdebug_line', '__debug_line'))
    has_debug_info = any(s in sections for s in ('.debug_info', '.zdebug_info', '__debug_info'))
    fidelity_ok = (has_debug_line and has_debug_info) if expected_debug else True

    return {
        'binary_exists': True,
        'has_debug_line': has_debug_line,
        'has_debug_info': has_debug_info,
        'debug_sections': sections,
        'tool': tool_used,
        'fidelity_ok': fidelity_ok,
        'detail': 'ok' if fidelity_ok else 'missing required .debug_line and/or .debug_info sections',
    }


def build_linker_rustflags(
    *,
    linker_info: dict[str, Any],
    threads: int,
    profile: str,
    repo_root: Path = REPO_ROOT,
    shim_dir: Path | None = None,
) -> list[str]:
    """Build deterministic RUSTFLAGS for a linker benchmark cell.

    `release-lto` LTO and codegen-unit settings are intentionally applied via
    `build_linker_profile_env` (`CARGO_PROFILE_RELEASE_LTO=thin` and
    `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1`) rather than global `RUSTFLAGS`,
    so Cargo embeds bitcode for release target units without colliding with
    `-C embed-bitcode=no` on host build scripts, proc-macros, or non-LTO rlibs.
    """
    if threads < 1:
        raise BenchmarkContractError(f'linker threads must be >= 1, got {threads}')
    if profile not in SUPPORTED_PROFILES:
        raise BenchmarkContractError(f'unsupported profile: {profile}')

    fuse_ld = linker_info['fuse_ld_arg']
    flags: list[str] = []
    if shim_dir is not None:
        flags.append(f'-C link-arg=-B{shim_dir}')
    flags.extend(
        [
            f'-C link-arg=-fuse-ld={fuse_ld}',
            f'-C link-arg=-Wl,--threads={threads}',
            f'--remap-path-prefix={repo_root}=/af-src',
        ]
    )
    return flags


def build_linker_profile_env(profile: str) -> dict[str, str]:
    """Build Cargo profile environment overrides for a linker benchmark profile."""
    if profile not in SUPPORTED_PROFILES:
        raise BenchmarkContractError(f'unsupported profile: {profile}')
    if profile == 'release-lto':
        return {
            'CARGO_PROFILE_RELEASE_LTO': 'thin',
            'CARGO_PROFILE_RELEASE_CODEGEN_UNITS': '1',
        }
    return {}


def evaluate_production_switch_gate(
    results: list[dict[str, Any]],
    *,
    max_rss_ceiling_kib: int = LINK_MAX_RSS_CEILING_KIB,
) -> dict[str, Any]:
    """Evaluate whether switching default Linux linker from rust-lld to mold is justified."""
    lld_all = [r for r in results if r.get('linker') == 'rust-lld']
    lld_cells = [r for r in lld_all if r.get('status') == 'measured']
    mold_all = [r for r in results if r.get('linker') == 'mold']
    mold_cells = [r for r in mold_all if r.get('status') == 'measured']

    if not lld_cells:
        return {
            'switch_recommended': False,
            'target_linker': 'rust-lld',
            'reasons': ['missing baseline rust-lld measurements'],
        }
    if not mold_cells:
        return {
            'switch_recommended': False,
            'target_linker': 'rust-lld',
            'reasons': ['mold unavailable or unmeasured; retaining pinned rust-lld'],
        }

    blockers: list[str] = []
    comparisons: list[dict[str, Any]] = []

    seen_keys: set[tuple[Any, Any, Any]] = set()
    for r in results:
        r_key = (r.get('linker'), r.get('profile'), r.get('threads'))
        if r_key in seen_keys:
            blockers.append(
                f'duplicate linker cell for ({r_key[0]}, {r_key[1]}, threads={r_key[2]})'
            )
        else:
            seen_keys.add(r_key)

    by_key_lld: dict[tuple[Any, Any], dict[str, Any]] = {}
    for r in lld_cells:
        by_key_lld.setdefault((r['profile'], r['threads']), r)
    by_key_mold: dict[tuple[Any, Any], dict[str, Any]] = {}
    for r in mold_cells:
        by_key_mold.setdefault((r['profile'], r['threads']), r)

    for lc in lld_all:
        if lc.get('status') != 'measured':
            blockers.append(
                f"baseline rust-lld ({lc.get('profile')}, threads={lc.get('threads')}) "
                f"status={lc.get('status')!r}: {lc.get('reason', 'incomplete baseline')}"
            )
        else:
            if lc.get('fresh_link_verified') is not True:
                blockers.append(
                    f"baseline rust-lld ({lc.get('profile')}, threads={lc.get('threads')}) "
                    'did not verify fresh relink'
                )
            lld_digests = lc.get('sha256_digests')
            if (
                not isinstance(lld_digests, list)
                or len(lld_digests) < 2
                or not all(_is_sha256(d) for d in lld_digests)
            ):
                blockers.append(
                    f"baseline rust-lld ({lc.get('profile')}, threads={lc.get('threads')}) "
                    'missing valid >=2 sha256_digests'
                )

    for mc in mold_all:
        if mc.get('status') != 'measured':
            blockers.append(
                f"mold ({mc.get('profile')}, threads={mc.get('threads')}) "
                f"{mc.get('status')}: {mc.get('reason', 'build/link error')}"
            )

    for key in sorted(by_key_lld):
        if key not in by_key_mold:
            blockers.append(
                f'missing measured mold cell for baseline rust-lld ({key[0]}, threads={key[1]})'
            )

    for mc in mold_cells:
        key = (mc['profile'], mc['threads'])
        if mc.get('fresh_link_verified') is not True:
            blockers.append(
                f"mold ({mc['profile']}, threads={mc['threads']}) did not verify fresh relink"
            )
        if mc.get('reproducible') is not True:
            blockers.append(f"mold ({mc['profile']}, threads={mc['threads']}) failed reproducibility check")
        mold_digests = mc.get('sha256_digests')
        if (
            not isinstance(mold_digests, list)
            or len(mold_digests) < 2
            or not all(_is_sha256(d) for d in mold_digests)
        ):
            blockers.append(
                f"mold ({mc['profile']}, threads={mc['threads']}) missing valid >=2 sha256_digests"
            )
        elif len(set(mold_digests)) != 1:
            blockers.append(
                f"mold ({mc['profile']}, threads={mc['threads']}) sha256_digests diverged across iterations"
            )
        if not isinstance(mc.get('debuginfo'), dict) or mc['debuginfo'].get('fidelity_ok') is not True:
            blockers.append(f"mold ({mc['profile']}, threads={mc['threads']}) failed debuginfo/line-table fidelity")
        rss_val = mc.get('peak_maxrss_kib')
        if not _is_strict_int(rss_val) or rss_val <= 0:
            blockers.append(
                f"mold ({mc['profile']}, threads={mc['threads']}) reported invalid peak_maxrss_kib ({rss_val!r})"
            )
        elif rss_val > max_rss_ceiling_kib:
            blockers.append(
                f"mold ({mc['profile']}, threads={mc['threads']}) exceeded B6 RSS ceiling "
                f"({rss_val} > {max_rss_ceiling_kib} KiB)"
            )
        mold_wall = mc.get('median_wall_s')
        if not _is_finite_number(mold_wall) or float(mold_wall) <= 0:
            blockers.append(
                f"mold ({mc['profile']}, threads={mc['threads']}) reported invalid median_wall_s"
            )
            continue
        lc = by_key_lld.get(key)
        if lc is None:
            blockers.append(
                f"missing measured baseline rust-lld cell for mold ({key[0]}, threads={key[1]})"
            )
            continue
        lld_wall = lc.get('median_wall_s')
        if not _is_finite_number(lld_wall) or float(lld_wall) <= 0:
            blockers.append(
                f"baseline rust-lld ({key[0]}, threads={key[1]}) reported invalid median_wall_s"
            )
            continue
        speedup = round(float(lld_wall) / float(mold_wall), 3)
        comparisons.append(
            {
                'profile': mc['profile'],
                'threads': mc['threads'],
                'lld_median_wall_s': lld_wall,
                'mold_median_wall_s': mold_wall,
                'speedup_ratio': speedup,
                'lld_maxrss_kib': lc.get('peak_maxrss_kib'),
                'mold_maxrss_kib': rss_val,
                'lld_binary_bytes': lc.get('binary_bytes'),
                'mold_binary_bytes': mc.get('binary_bytes'),
            }
        )

    covered_profiles = {c['profile'] for c in comparisons}
    missing_profiles = [p for p in SUPPORTED_PROFILES if p not in covered_profiles]
    if missing_profiles:
        blockers.append(
            f'missing required profile coverage for production switch: {", ".join(missing_profiles)}'
        )

    if blockers:
        return {
            'switch_recommended': False,
            'target_linker': 'rust-lld',
            'reasons': blockers,
            'comparisons': comparisons,
        }

    if not comparisons:
        return {
            'switch_recommended': False,
            'target_linker': 'rust-lld',
            'reasons': ['no matched (profile, threads) rust-lld vs mold pairs'],
            'comparisons': [],
        }

    faster_all = all(c['speedup_ratio'] >= 1.15 for c in comparisons)
    if faster_all:
        return {
            'switch_recommended': True,
            'target_linker': 'mold',
            'reasons': [
                'mold achieved >=1.15x wall-time speedup across all matched debug-test and '
                'release-lto cells while satisfying B6 RSS ceiling, debuginfo fidelity, and '
                'deterministic reproducibility'
            ],
            'comparisons': comparisons,
        }
    return {
        'switch_recommended': False,
        'target_linker': 'rust-lld',
        'reasons': [
            'mold wall-time improvement below 1.15x switch threshold on at least one profile; '
            'retain pinned rust-lld to avoid extra toolchain surface'
        ],
        'comparisons': comparisons,
    }


_FINGERPRINT_HASH_RE = re.compile(r'^[0-9a-f]{8,}$')


def _package_id_matches(package_id: str, package: str) -> bool:
    """Return True if a Cargo `compiler-artifact` package_id identifies `package`."""
    if not package:
        return True
    if not isinstance(package_id, str) or not package_id:
        return False
    # Legacy Cargo package_id: "<pkg> <ver> (<source>)"
    if package_id.startswith(f'{package} '):
        return True
    # Cargo 1.77+ PkgIdSpec: "<url>#<pkg>@<ver>" or "<url>/<pkg>#<ver>"
    base, sep, frag = package_id.partition('#')
    if sep:
        if '@' in frag:
            return frag.split('@', 1)[0] == package
        return base.rstrip('/').rsplit('/', 1)[-1] == package
    return False


def parse_cargo_executable_artifacts(
    stdout: str,
    *,
    package: str,
) -> list[dict[str, Any]]:
    """Parse `--message-format=json` compiler-artifact executable records for `package`."""
    artifacts: list[dict[str, Any]] = []
    for line in stdout.splitlines():
        line = line.strip()
        if not line or not line.startswith('{'):
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(rec, dict) or rec.get('reason') != 'compiler-artifact':
            continue
        exe = rec.get('executable')
        if not isinstance(exe, str) or not exe.strip():
            continue
        if not _package_id_matches(str(rec.get('package_id', '')), package):
            continue
        target = rec.get('target') if isinstance(rec.get('target'), dict) else {}
        prof = rec.get('profile') if isinstance(rec.get('profile'), dict) else {}
        raw_fresh = rec.get('fresh')
        fresh = raw_fresh if isinstance(raw_fresh, bool) else None
        raw_kinds = target.get('kind')
        kinds = [str(k) for k in raw_kinds] if isinstance(raw_kinds, list) else []
        raw_filenames = rec.get('filenames')
        filenames = (
            [str(f) for f in raw_filenames if isinstance(f, str)]
            if isinstance(raw_filenames, list)
            else []
        )
        artifacts.append(
            {
                'package_id': str(rec.get('package_id', '')),
                'target_name': str(target.get('name', '')),
                'kinds': kinds,
                'is_test': bool(prof.get('test', False)),
                'executable': exe,
                'filenames': filenames,
                'fresh': fresh,
            }
        )
    artifacts.sort(
        key=lambda a: (
            a['target_name'],
            tuple(a['kinds']),
            a['is_test'],
            a['executable'],
        )
    )
    return artifacts


def verify_fresh_link_executables(
    stdout: str,
    *,
    package: str,
    profile: str,
    bin_name: str,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Fail closed unless Cargo freshly linked (`fresh == False`) the target executable(s)."""
    all_pkg_executables = parse_cargo_executable_artifacts(stdout, package=package)
    if profile == 'release-lto':
        measured = [
            a
            for a in all_pkg_executables
            if not a['is_test'] and 'bin' in a['kinds'] and a['target_name'] == bin_name
        ]
        if not measured:
            raise BenchmarkContractError(
                f'no compiler-artifact executable emitted for package {package!r} bin {bin_name!r}'
            )
    elif profile == 'debug-test':
        measured = [a for a in all_pkg_executables if a['is_test']]
        if not measured:
            raise BenchmarkContractError(
                f'no test compiler-artifact executable (profile.test=true) emitted for package {package!r}'
            )
    else:
        raise BenchmarkContractError(f'unsupported profile: {profile}')

    for art in all_pkg_executables:
        if art['fresh'] is not False:
            raise BenchmarkContractError(
                f"clean-relink invariant violated: Cargo reported fresh={art['fresh']!r} "
                f"for executable {art['executable']} (target={art['target_name']!r})"
            )

    for art in measured:
        exe_path = Path(art['executable'])
        if not exe_path.is_file():
            raise BenchmarkContractError(f'linked executable missing on disk: {exe_path}')

    return measured, all_pkg_executables


def invalidate_target_link_artifacts(
    cell_target: Path,
    *,
    profile: str,
    package: str,
    bin_name: str,
    artifacts: list[dict[str, Any]] | None = None,
) -> dict[str, int]:
    """Remove target crate's executables, `deps/` binaries, and fingerprints for a fresh relink.

    Preserves dependency crates' `deps/` and `.fingerprint/` entries (and build-script / lib
    fingerprints) so dependency compilation stays warm while forcing Cargo to invoke a fresh link.
    """
    resolved_cell = cell_target.expanduser().resolve()
    prof_dir = resolved_cell / ('release' if profile == 'release-lto' else 'debug')
    deps_dir = prof_dir / 'deps'
    fp_dir = prof_dir / '.fingerprint'

    files_to_unlink: set[Path] = set()
    collected_hashes: set[str] = set()

    def _add_if_inside_cell(path: Path) -> None:
        try:
            resolved = path.expanduser().resolve()
        except OSError:
            return
        if _is_relative_to(resolved, resolved_cell):
            files_to_unlink.add(resolved)

    for art in artifacts or []:
        exe = art.get('executable')
        if isinstance(exe, str) and exe:
            _add_if_inside_cell(Path(exe))
        for fn in art.get('filenames') or []:
            if isinstance(fn, str) and fn:
                _add_if_inside_cell(Path(fn))

    for direct_name in (bin_name, f'{bin_name}.exe'):
        direct = prof_dir / direct_name
        if direct.exists() or direct.is_symlink():
            _add_if_inside_cell(direct)

    inodes: set[tuple[int, int]] = set()
    for p in list(files_to_unlink):
        if p.is_file():
            try:
                st = p.stat()
            except OSError:
                continue
            inodes.add((st.st_dev, st.st_ino))
            if p.parent == deps_dir and '-' in p.name:
                tail = p.name.rsplit('-', 1)[1].split('.', 1)[0]
                if _FINGERPRINT_HASH_RE.match(tail):
                    collected_hashes.add(tail)

    if deps_dir.is_dir() and inodes:
        for entry in deps_dir.iterdir():
            if not entry.is_file():
                continue
            try:
                st = entry.stat()
            except OSError:
                continue
            if (st.st_dev, st.st_ino) in inodes:
                files_to_unlink.add(entry)
                if '-' in entry.name:
                    tail = entry.name.rsplit('-', 1)[1].split('.', 1)[0]
                    if _FINGERPRINT_HASH_RE.match(tail):
                        collected_hashes.add(tail)

    removed_fingerprints = 0
    prefix = f'{package}-'
    bin_names = {bin_name, bin_name.replace('-', '_')}
    release_bin_prefixes = tuple(
        p for bn in bin_names for p in (f'bin-{bn}', f'dep-bin-{bn}')
    )
    if fp_dir.is_dir():
        for entry in fp_dir.iterdir():
            if not entry.is_dir() or not entry.name.startswith(prefix):
                continue
            suffix = entry.name[len(prefix):]
            if not _FINGERPRINT_HASH_RE.match(suffix):
                continue
            try:
                names = [f.name for f in entry.iterdir()]
            except OSError:
                continue
            if profile == 'release-lto':
                is_target_fp = suffix in collected_hashes or any(
                    n == bp or n == f'{bp}.json'
                    for n in names
                    for bp in release_bin_prefixes
                )
            else:
                is_target_fp = suffix in collected_hashes or any(
                    n.startswith(('bin-', 'test-', 'dep-bin-', 'dep-test-'))
                    for n in names
                )
            if is_target_fp:
                collected_hashes.add(suffix)
                shutil.rmtree(entry, ignore_errors=True)
                removed_fingerprints += 1

    removed_files = 0
    for p in files_to_unlink:
        if p.is_file() or p.is_symlink():
            p.unlink(missing_ok=True)
            removed_files += 1
        dfile = p.with_name(p.name + '.d')
        if dfile.is_file() or dfile.is_symlink():
            dfile.unlink(missing_ok=True)
            removed_files += 1

    if deps_dir.is_dir() and collected_hashes:
        for entry in deps_dir.iterdir():
            if any(
                entry.name.endswith(f'-{h}') or f'-{h}.' in entry.name
                for h in collected_hashes
            ):
                if entry.is_dir() and not entry.is_symlink():
                    shutil.rmtree(entry, ignore_errors=True)
                else:
                    entry.unlink(missing_ok=True)
                removed_files += 1

    return {
        'removed_files': removed_files,
        'removed_fingerprints': removed_fingerprints,
    }


def _digest_executables(executables: list[dict[str, Any]]) -> str:
    """Compute a deterministic SHA-256 digest across one or more linked executables."""
    if len(executables) == 1:
        return _sha256_file(Path(executables[0]['executable']))
    h = hashlib.sha256()
    for art in executables:
        exe = Path(art['executable'])
        entry = (
            f"{art['target_name']}:{','.join(art['kinds'])}:"
            f"{exe.name}:{_sha256_file(exe)}\n"
        )
        h.update(entry.encode('utf-8'))
    return h.hexdigest()


def _inspect_executables_debuginfo(
    exe_paths: list[Path],
    *,
    expected_debug: bool,
) -> dict[str, Any]:
    """Inspect debuginfo fidelity across one or more linked executables (fail-closed)."""
    if len(exe_paths) == 1:
        return inspect_debuginfo_fidelity(exe_paths[0], expected_debug=expected_debug)
    per_bin = [inspect_debuginfo_fidelity(p, expected_debug=expected_debug) for p in exe_paths]
    failed = [p.name for p, r in zip(exe_paths, per_bin) if not r['fidelity_ok']]
    all_sections = sorted({s for r in per_bin for s in r.get('debug_sections', [])})
    tools = sorted({str(r['tool']) for r in per_bin if r.get('tool')})
    fidelity_ok = all(r['fidelity_ok'] for r in per_bin)
    return {
        'binary_exists': all(r['binary_exists'] for r in per_bin),
        'has_debug_line': all(r['has_debug_line'] for r in per_bin),
        'has_debug_info': all(r['has_debug_info'] for r in per_bin),
        'debug_sections': all_sections,
        'tool': tools[0] if len(tools) == 1 else (','.join(tools) if tools else None),
        'fidelity_ok': fidelity_ok,
        'checked_binaries': len(exe_paths),
        'detail': (
            'ok'
            if fidelity_ok
            else f"missing required .debug_line and/or .debug_info sections in: {', '.join(failed)}"
        ),
    }


def run_linker_benchmarks(
    *,
    linkers: list[str],
    threads_list: list[int],
    profiles: list[str],
    target_dir: Path,
    package: str = 'af',
    bin_name: str = 'af',
    iterations: int = 2,
    jobs: int | None = None,
    repo_root: Path = REPO_ROOT,
    allow_external_target_dir: bool = False,
) -> dict[str, Any]:
    """Run controlled rust-lld vs mold link benchmarks across profiles and thread counts."""
    validated_target = validate_cargo_target_dir(
        target_dir,
        repo_root=repo_root,
        allow_external=allow_external_target_dir,
    )
    cargo = shutil.which('cargo')
    if not cargo:
        raise BenchmarkContractError('cargo not found on PATH')
    if iterations < 2:
        raise BenchmarkContractError('iterations must be >= 2 to prove link reproducibility')

    discovered = {lk: discover_linker(lk) for lk in linkers}
    results: list[dict[str, Any]] = []

    for lk in linkers:
        info = discovered[lk]
        for profile in profiles:
            for threads in threads_list:
                if not info['available']:
                    results.append(
                        {
                            'linker': lk,
                            'profile': profile,
                            'threads': threads,
                            'status': 'unavailable',
                            'reason': info.get('reason', 'linker not available'),
                        }
                    )
                    continue

                cell_target = validated_target / f'linker-{lk}-{profile}-t{threads}'
                cell_target.mkdir(parents=True, exist_ok=True)

                # Prepare isolated -B / PATH shim so `-fuse-ld=lld` and `-fuse-ld=mold`
                # deterministically resolve to the discovered `ld.lld` / `ld.mold` binary.
                shim_dir = cell_target / '.linker-shim'
                shim_dir.mkdir(parents=True, exist_ok=True)
                use_shim = False
                if info.get('path'):
                    shim_name = f"ld.{info['fuse_ld_arg']}"
                    shim_bin = shim_dir / shim_name
                    if shim_bin.exists() or shim_bin.is_symlink():
                        shim_bin.unlink()
                    shim_bin.symlink_to(info['path'])
                    use_shim = True

                rustflags = ' '.join(
                    build_linker_rustflags(
                        linker_info=info,
                        threads=threads,
                        profile=profile,
                        repo_root=repo_root,
                        shim_dir=(shim_dir if use_shim else None),
                    )
                )
                env = os.environ.copy()
                env.pop('CARGO_ENCODED_RUSTFLAGS', None)
                env.pop('CARGO_PROFILE_RELEASE_LTO', None)
                env.pop('CARGO_PROFILE_RELEASE_CODEGEN_UNITS', None)
                env.update(build_linker_profile_env(profile))
                env['CARGO_TARGET_DIR'] = str(cell_target)
                env['RUSTFLAGS'] = rustflags
                env['PATH'] = f"{shim_dir}:{env.get('PATH', '')}"
                env['PYTHONDONTWRITEBYTECODE'] = '1'

                if profile == 'debug-test':
                    cmd = [
                        cargo, 'test', '--locked', '--no-run',
                        '-p', package, '--message-format=json',
                    ]
                else:
                    cmd = [
                        cargo, 'build', '--locked', '--release',
                        '-p', package, '--bin', bin_name, '--message-format=json',
                    ]
                if jobs is not None:
                    cmd.extend(['-j', str(jobs)])
                    env['CARGO_BUILD_JOBS'] = str(jobs)

                # Warm compile dependencies once, then measure clean-relink iterations.
                warm_rc, warm_stdout, warm_err, _, _ = _run_with_maxrss(cmd, cwd=repo_root, env=env)
                if warm_rc != 0:
                    results.append(
                        {
                            'linker': lk,
                            'profile': profile,
                            'threads': threads,
                            'status': 'failed',
                            'reason': f'warmup build failed (rc={warm_rc}): {warm_err[-500:]}',
                        }
                    )
                    continue

                last_pkg_executables = parse_cargo_executable_artifacts(
                    warm_stdout, package=package
                )

                wall_samples: list[float] = []
                maxrss_samples: list[int] = []
                digests: list[str] = []
                binary_bytes = 0
                debuginfo: dict[str, Any] = {}
                linked_executables: list[str] = []

                failed_reason: str | None = None
                for _it in range(iterations):
                    # Remove target crate's executables, deps/ binaries, and fingerprints so
                    # Cargo performs a real fresh link while keeping dependency crates warm.
                    invalidate_target_link_artifacts(
                        cell_target,
                        profile=profile,
                        package=package,
                        bin_name=bin_name,
                        artifacts=last_pkg_executables,
                    )

                    rc, stdout, stderr, wall_s, maxrss_kib = _run_with_maxrss(
                        cmd, cwd=repo_root, env=env
                    )
                    if rc != 0:
                        failed_reason = f'link iteration failed (rc={rc}): {stderr[-500:]}'
                        break
                    try:
                        measured_exes, last_pkg_executables = verify_fresh_link_executables(
                            stdout,
                            package=package,
                            profile=profile,
                            bin_name=bin_name,
                        )
                    except BenchmarkContractError as exc:
                        failed_reason = str(exc)
                        break

                    exe_paths = [Path(a['executable']) for a in measured_exes]
                    wall_samples.append(round(wall_s, 4))
                    maxrss_samples.append(maxrss_kib)
                    binary_bytes = sum(p.stat().st_size for p in exe_paths)
                    digests.append(_digest_executables(measured_exes))
                    linked_executables = [p.name for p in exe_paths]
                    iter_debuginfo = _inspect_executables_debuginfo(
                        exe_paths,
                        expected_debug=(profile == 'debug-test'),
                    )
                    if not debuginfo or debuginfo.get('fidelity_ok', False):
                        debuginfo = iter_debuginfo

                if failed_reason:
                    results.append(
                        {
                            'linker': lk,
                            'profile': profile,
                            'threads': threads,
                            'status': 'failed',
                            'reason': failed_reason,
                        }
                    )
                    continue

                results.append(
                    {
                        'linker': lk,
                        'profile': profile,
                        'threads': threads,
                        'status': 'measured',
                        'iterations': iterations,
                        'wall_samples_s': wall_samples,
                        'median_wall_s': round(statistics.median(wall_samples), 4),
                        'min_wall_s': min(wall_samples),
                        'max_wall_s': max(wall_samples),
                        'peak_maxrss_kib': max(maxrss_samples),
                        'binary_bytes': binary_bytes,
                        'linked_executables': linked_executables,
                        'fresh_link_verified': True,
                        'debuginfo': debuginfo,
                        'sha256_digests': digests,
                        'reproducible': len(set(digests)) == 1 and len(digests) == iterations,
                    }
                )

    gate = evaluate_production_switch_gate(results)
    return {
        'package': package,
        'bin_name': bin_name,
        'discovered_linkers': discovered,
        'results': results,
        'production_switch_gate': gate,
    }


# ---------------------------------------------------------------------------
# 4. Schema validation & Markdown rendering
# ---------------------------------------------------------------------------


def _attach_refactor_priorities(
    timings: dict[str, Any],
    graph: dict[str, Any] | None,
) -> dict[str, Any]:
    if not graph:
        return timings
    blast_by_crate = {c['name']: int(c.get('transitive_dependents', 0)) for c in graph.get('crates', [])}
    priorities: list[dict[str, Any]] = []
    for c in timings.get('top_slow_crates', []):
        blast = blast_by_crate.get(c['name'], 0)
        if blast > 0:
            priorities.append(
                {
                    'crate': c['name'],
                    'total_duration_s': c['total_duration_s'],
                    'transitive_dependents': blast,
                    'rebuild_impact_score': round(c['total_duration_s'] * (1 + blast), 3),
                }
            )
    priorities.sort(key=lambda r: (-r['rebuild_impact_score'], r['crate']))
    timings['refactor_priorities'] = priorities[:10]
    return timings


def validate_report(report: dict[str, Any]) -> None:
    """Fail-closed schema validation for `af.bench-build-linker/1` reports."""
    if not isinstance(report, dict):
        raise BenchmarkContractError('report must be a JSON object')
    if report.get('schema') != SCHEMA:
        raise BenchmarkContractError(f"invalid schema: expected {SCHEMA!r}, got {report.get('schema')!r}")
    generated_at = report.get('generated_at')
    if not isinstance(generated_at, str) or not _UTC_TIMESTAMP_RE.match(generated_at):
        raise BenchmarkContractError('missing or invalid UTC generated_at timestamp')

    sections_present = [k for k in ('graph', 'timings', 'linker') if report.get(k) is not None]
    if not sections_present:
        raise BenchmarkContractError('report must contain at least one of graph, timings, or linker')

    if report.get('graph') is not None:
        g = report['graph']
        if not isinstance(g, dict):
            raise BenchmarkContractError('graph must be a JSON object')
        if not _is_strict_int(g.get('workspace_crate_count')) or g['workspace_crate_count'] < 1:
            raise BenchmarkContractError('graph.workspace_crate_count must be >= 1')
        if not isinstance(g.get('top_blast_radius'), list):
            raise BenchmarkContractError('graph.top_blast_radius must be a list')
        if not isinstance(g.get('recommendations'), list):
            raise BenchmarkContractError('graph.recommendations must be a list')

    if report.get('timings') is not None:
        t = report['timings']
        if not isinstance(t, dict):
            raise BenchmarkContractError('timings must be a JSON object')
        if not _is_strict_int(t.get('unit_count')) or t['unit_count'] < 1:
            raise BenchmarkContractError('timings.unit_count must be >= 1')
        if not isinstance(t.get('critical_path'), list) or not t['critical_path']:
            raise BenchmarkContractError('timings.critical_path must be non-empty')
        wall_val = t.get('total_wall_s')
        if not _is_finite_number(wall_val) or float(wall_val) < 0:
            raise BenchmarkContractError('timings.total_wall_s must be a finite non-negative number')
        for opt_num in ('total_cpu_s', 'avg_parallelism', 'critical_path_duration_s'):
            if opt_num in t:
                val = t[opt_num]
                if not _is_finite_number(val) or float(val) < 0:
                    raise BenchmarkContractError(f'timings.{opt_num} must be a finite non-negative number')

    if report.get('linker') is not None:
        lk = report['linker']
        if not isinstance(lk, dict):
            raise BenchmarkContractError('linker must be a JSON object')
        if not isinstance(lk.get('results'), list) or not lk['results']:
            raise BenchmarkContractError('linker.results must be non-empty')
        gate = lk.get('production_switch_gate')
        if not isinstance(gate, dict) or not isinstance(gate.get('switch_recommended'), bool):
            raise BenchmarkContractError('linker.production_switch_gate.switch_recommended must be bool')
        seen_cells: set[tuple[str, str, int]] = set()
        for cell in lk['results']:
            if not isinstance(cell, dict):
                raise BenchmarkContractError('linker result cell must be an object')
            if cell.get('linker') not in SUPPORTED_LINKERS:
                raise BenchmarkContractError(f"invalid linker cell linker: {cell.get('linker')!r}")
            if cell.get('profile') not in SUPPORTED_PROFILES:
                raise BenchmarkContractError(f"invalid linker cell profile: {cell.get('profile')!r}")
            if not _is_strict_int(cell.get('threads')) or cell['threads'] < 1:
                raise BenchmarkContractError(f"invalid linker cell threads: {cell.get('threads')!r}")
            cell_key = (cell['linker'], cell['profile'], cell['threads'])
            if cell_key in seen_cells:
                raise BenchmarkContractError(
                    f'duplicate linker result cell for (linker={cell_key[0]!r}, '
                    f'profile={cell_key[1]!r}, threads={cell_key[2]})'
                )
            seen_cells.add(cell_key)
            if cell.get('status') not in ('measured', 'probed', 'unavailable', 'failed'):
                raise BenchmarkContractError(f"invalid linker cell status: {cell.get('status')!r}")
            if cell['status'] == 'measured':
                for req in (
                    'median_wall_s', 'peak_maxrss_kib', 'binary_bytes', 'debuginfo',
                    'reproducible', 'fresh_link_verified', 'sha256_digests',
                ):
                    if req not in cell:
                        raise BenchmarkContractError(f'measured linker cell missing required field {req!r}')
                if not _is_finite_number(cell['median_wall_s']) or float(cell['median_wall_s']) <= 0:
                    raise BenchmarkContractError('measured linker cell median_wall_s must be finite > 0')
                for opt_wall in ('min_wall_s', 'max_wall_s'):
                    if opt_wall in cell and (not _is_finite_number(cell[opt_wall]) or float(cell[opt_wall]) <= 0):
                        raise BenchmarkContractError(f'measured linker cell {opt_wall} must be finite > 0')
                if 'wall_samples_s' in cell:
                    ws = cell['wall_samples_s']
                    if not isinstance(ws, list) or not ws or not all(_is_finite_number(v) and float(v) > 0 for v in ws):
                        raise BenchmarkContractError('measured linker cell wall_samples_s must contain finite > 0 numbers')
                if not _is_strict_int(cell['peak_maxrss_kib']) or cell['peak_maxrss_kib'] <= 0:
                    raise BenchmarkContractError('measured linker cell peak_maxrss_kib must be int > 0')
                if not _is_strict_int(cell['binary_bytes']) or cell['binary_bytes'] <= 0:
                    raise BenchmarkContractError('measured linker cell binary_bytes must be int > 0')
                if not isinstance(cell['reproducible'], bool):
                    raise BenchmarkContractError('measured linker cell reproducible must be bool')
                if not isinstance(cell['debuginfo'], dict) or not isinstance(cell['debuginfo'].get('fidelity_ok'), bool):
                    raise BenchmarkContractError('measured linker cell debuginfo.fidelity_ok must be bool')
                if cell['fresh_link_verified'] is not True:
                    raise BenchmarkContractError('measured linker cell fresh_link_verified must be True')
                digests = cell['sha256_digests']
                if not isinstance(digests, list) or len(digests) < 2 or not all(_is_sha256(d) for d in digests):
                    raise BenchmarkContractError('measured linker cell sha256_digests must contain >= 2 valid 64-hex SHA-256 digests')
                expected_repro = len(set(digests)) == 1
                if cell['reproducible'] != expected_repro:
                    raise BenchmarkContractError('measured linker cell reproducible flag contradicts sha256_digests')

        expected_gate = evaluate_production_switch_gate(lk['results'])
        if gate['switch_recommended'] != expected_gate['switch_recommended']:
            raise BenchmarkContractError(
                'linker.production_switch_gate.switch_recommended contradicts linker.results '
                f"(reported {gate['switch_recommended']}, computed {expected_gate['switch_recommended']})"
            )
        if gate.get('target_linker') != expected_gate['target_linker']:
            raise BenchmarkContractError(
                'linker.production_switch_gate.target_linker contradicts linker.results '
                f"(reported {gate.get('target_linker')!r}, computed {expected_gate['target_linker']!r})"
            )


def render_markdown(report: dict[str, Any]) -> str:
    validate_report(report)
    lines: list[str] = [
        '# #723 Build-Refactoring & Linker Benchmark Report',
        '',
        f"- **Schema:** `{report['schema']}`",
        f"- **Generated (UTC):** `{report['generated_at']}`",
        '',
    ]

    if report.get('graph'):
        g = report['graph']
        lines.extend(
            [
                '## 1. Workspace Crate Graph & Rebuild Blast Radius',
                '',
                f"- **Workspace crates:** `{g['workspace_crate_count']}`",
                f"- **Max DAG depth:** `{g['max_dag_depth']}`",
                '',
                '| Crate | Direct Deps | Direct Dependents | Transitive Dependents | Blast Ratio | DAG Depth |',
                '|---|---:|---:|---:|---:|---:|',
            ]
        )
        for c in g['top_blast_radius'][:10]:
            lines.append(
                f"| `{c['name']}` | {c['direct_deps']} | {c['direct_dependents']} | "
                f"{c['transitive_dependents']} | {c['blast_radius_ratio']:.1%} | {c['dag_depth']} |"
            )
        lines.append('')
        if g['recommendations']:
            lines.append('### #723 Refactoring Candidates')
            lines.append('')
            for rec in g['recommendations'][:10]:
                lines.append(f"- **`{rec['crate']}`** (`{rec['strategy']}`): {rec['rationale']}")
            lines.append('')

    if report.get('timings'):
        t = report['timings']
        lines.extend(
            [
                '## 2. Cargo `--timings` Critical Path',
                '',
                f"- **Units:** `{t['unit_count']}` (`{t['source_format']}`)",
                f"- **Total wall:** `{t['total_wall_s']:.2f}s` | **Total CPU:** `{t['total_cpu_s']:.2f}s` | **Avg parallelism:** `{t['avg_parallelism']:.2f}x`",
                f"- **Critical-path sum:** `{t['critical_path_duration_s']:.2f}s` ({len(t['critical_path'])} units)",
                '',
                '| Crate | Units | Total Duration (s) | Max Unit (s) | Unlocked Edges |',
                '|---|---:|---:|---:|---:|',
            ]
        )
        for c in t['top_slow_crates'][:10]:
            lines.append(
                f"| `{c['name']}` | {c['units']} | {c['total_duration_s']:.2f} | "
                f"{c['max_unit_duration_s']:.2f} | {c['unlocked_count']} |"
            )
        lines.append('')

    if report.get('linker'):
        lk = report['linker']
        gate = lk['production_switch_gate']
        lines.extend(
            [
                '## 3. Linker Benchmark (`rust-lld` vs `mold`)',
                '',
                f"- **Target package/bin:** `{lk.get('package')}` / `{lk.get('bin_name')}`",
                f"- **Production switch recommended:** `{gate['switch_recommended']}` -> `{gate['target_linker']}`",
                f"- **Gate reasons:** {'; '.join(gate.get('reasons', []))}",
                '',
                '| Linker | Profile | Threads | Status | Median Wall (s) | Peak RSS (KiB) | Binary (Bytes) | Debuginfo OK | Reproducible |',
                '|---|---|---:|---|---:|---:|---:|---|---|',
            ]
        )
        for r in lk['results']:
            if r['status'] == 'measured':
                lines.append(
                    f"| `{r['linker']}` | `{r['profile']}` | {r['threads']} | `measured` | "
                    f"{r['median_wall_s']:.3f} | {r['peak_maxrss_kib']} | {r['binary_bytes']} | "
                    f"{r['debuginfo'].get('fidelity_ok')} | {r['reproducible']} |"
                )
            else:
                lines.append(
                    f"| `{r['linker']}` | `{r['profile']}` | {r['threads']} | `{r['status']}` | "
                    f"— | — | — | — | — ({r.get('reason', '')}) |"
                )
        lines.append('')

    return '\n'.join(lines)


def _write_outputs(report: dict[str, Any], output: Path | None, markdown: Path | None) -> None:
    validate_report(report)
    rendered_json = _canonical_json(report)
    if output:
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(rendered_json, encoding='utf-8')
    else:
        sys.stdout.write(rendered_json)
    if markdown:
        markdown.parent.mkdir(parents=True, exist_ok=True)
        markdown.write_text(render_markdown(report), encoding='utf-8')


def _parse_csv_ints(raw: str) -> list[int]:
    vals = [int(x.strip()) for x in raw.split(',') if x.strip()]
    if not vals or any(v < 1 for v in vals):
        raise BenchmarkContractError(f'invalid thread list: {raw!r}')
    return vals


def _parse_csv_strs(raw: str, allowed: tuple[str, ...]) -> list[str]:
    vals = [x.strip() for x in raw.split(',') if x.strip()]
    if not vals:
        raise BenchmarkContractError('empty selection list')
    bad = [v for v in vals if v not in allowed]
    if bad:
        raise BenchmarkContractError(f'unsupported values {bad!r}; allowed: {allowed}')
    return vals


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description='#723 build-refactoring & linker benchmark analyzer')
    sub = parser.add_subparsers(dest='cmd', required=True)

    p_graph = sub.add_parser('graph', help='Analyze workspace crate dependency fan-in and rebuild blast radius')
    p_graph.add_argument('--repo-root', type=Path, default=REPO_ROOT)
    p_graph.add_argument('--output', type=Path)
    p_graph.add_argument('--markdown', type=Path)

    p_timings = sub.add_parser('timings', help='Run or parse cargo --timings')
    p_timings.add_argument('--mode', choices=('build', 'test-no-run'), default='build')
    p_timings.add_argument('--parse-only', type=Path, help='Parse existing cargo-timing*.html or JSON without compiling')
    p_timings.add_argument('--with-graph', action='store_true', help='Join timings with workspace blast-radius graph')
    p_timings.add_argument('--target-dir', type=Path, default=None)
    p_timings.add_argument('--repo-root', type=Path, default=REPO_ROOT)
    p_timings.add_argument('--package', default=None)
    p_timings.add_argument('--jobs', type=int, default=None)
    p_timings.add_argument('--clean', action='store_true')
    p_timings.add_argument('--output', type=Path)
    p_timings.add_argument('--markdown', type=Path)

    p_linker = sub.add_parser('linker', help='Benchmark rust-lld vs mold across profiles and thread counts')
    p_linker.add_argument('--linkers', default='rust-lld,mold')
    p_linker.add_argument('--threads', default='2,4')
    p_linker.add_argument('--profiles', default='debug-test,release-lto')
    p_linker.add_argument('--package', default='af')
    p_linker.add_argument('--bin-name', default='af')
    p_linker.add_argument('--iterations', type=int, default=2)
    p_linker.add_argument('--jobs', type=int, default=None)
    p_linker.add_argument('--target-dir', type=Path, default=None)
    p_linker.add_argument('--repo-root', type=Path, default=REPO_ROOT)
    p_linker.add_argument('--probe-only', action='store_true', help='Only probe linker availability without building')
    p_linker.add_argument('--output', type=Path)
    p_linker.add_argument('--markdown', type=Path)

    p_report = sub.add_parser('report', help='Render Markdown from an existing af.bench-build-linker/1 JSON report')
    p_report.add_argument('--input', type=Path, required=True)
    p_report.add_argument('--markdown', type=Path)

    p_check = sub.add_parser('schema-check', help='Validate an af.bench-build-linker/1 JSON report fail-closed')
    p_check.add_argument('--input', type=Path, required=True)

    args = parser.parse_args(argv)

    try:
        if args.cmd == 'graph':
            graph = collect_workspace_graph(args.repo_root)
            report = {'schema': SCHEMA, 'generated_at': _now_utc(), 'graph': graph}
            _write_outputs(report, args.output, args.markdown)
            return 0

        if args.cmd == 'timings':
            graph = collect_workspace_graph(args.repo_root) if args.with_graph else None
            if args.parse_only:
                timings = parse_cargo_timings(args.parse_only, graph=graph)
            else:
                target_dir = (
                    args.target_dir
                    if args.target_dir is not None
                    else (args.repo_root / 'target' / 'bench-build-linker')
                )
                timings, _ = run_cargo_timings(
                    mode=args.mode,
                    target_dir=target_dir,
                    repo_root=args.repo_root,
                    package=args.package,
                    jobs=args.jobs,
                    clean_first=args.clean,
                    graph=graph,
                )
            report: dict[str, Any] = {'schema': SCHEMA, 'generated_at': _now_utc(), 'timings': timings}
            if graph:
                report['graph'] = graph
            _write_outputs(report, args.output, args.markdown)
            return 0

        if args.cmd == 'linker':
            linkers = _parse_csv_strs(args.linkers, SUPPORTED_LINKERS)
            threads_list = _parse_csv_ints(args.threads)
            profiles = _parse_csv_strs(args.profiles, SUPPORTED_PROFILES)
            if args.probe_only:
                discovered = {lk: discover_linker(lk) for lk in linkers}
                probe_results = [
                    {
                        'linker': lk,
                        'profile': prof,
                        'threads': th,
                        'status': 'probed' if discovered[lk]['available'] else 'unavailable',
                        'reason': (
                            'probe-only mode (linker available; build skipped)'
                            if discovered[lk]['available']
                            else discovered[lk].get('reason', 'linker unavailable')
                        ),
                    }
                    for lk in linkers
                    for prof in profiles
                    for th in threads_list
                ]
                linker_data = {
                    'package': args.package,
                    'bin_name': args.bin_name,
                    'discovered_linkers': discovered,
                    'results': probe_results,
                    'production_switch_gate': evaluate_production_switch_gate(probe_results),
                }
            else:
                target_dir = (
                    args.target_dir
                    if args.target_dir is not None
                    else (args.repo_root / 'target' / 'bench-build-linker')
                )
                linker_data = run_linker_benchmarks(
                    linkers=linkers,
                    threads_list=threads_list,
                    profiles=profiles,
                    target_dir=target_dir,
                    package=args.package,
                    bin_name=args.bin_name,
                    iterations=args.iterations,
                    jobs=args.jobs,
                    repo_root=args.repo_root,
                )
            report = {'schema': SCHEMA, 'generated_at': _now_utc(), 'linker': linker_data}
            _write_outputs(report, args.output, args.markdown)
            return 0

        if args.cmd == 'report':
            report = json.loads(args.input.read_text(encoding='utf-8'))
            md = render_markdown(report)
            if args.markdown:
                args.markdown.parent.mkdir(parents=True, exist_ok=True)
                args.markdown.write_text(md, encoding='utf-8')
            else:
                sys.stdout.write(md)
            return 0

        if args.cmd == 'schema-check':
            report = json.loads(args.input.read_text(encoding='utf-8'))
            validate_report(report)
            sys.stdout.write(f'schema-check OK: {SCHEMA}\n')
            return 0

    except (BenchmarkContractError, OSError, json.JSONDecodeError) as exc:
        sys.stderr.write(f'bench-build-linker: {exc}\n')
        return 2

    return 2


if __name__ == '__main__':
    raise SystemExit(main())
