#!/usr/bin/env python3
"""Collect, analyze, validate, and report CI & Release SLO telemetry (stdlib only).

Implements Phase 0 / Blocker B9 telemetry with:
- Intent-level observation records (af.ci-release-intent-observation/1) joining Release PRs,
  CI workflow runs/attempts, Release workflow runs/attempts, GitHub Releases, and Pin PRs.
- Explicit separation of measured, censored_incomplete, and unobservable_historical intervals
  (preventing survivor bias and restricting historical claims to reconstructible timestamps).
- Safe skipped/missing/negative GitHub timestamp classification (never emitting negative durations).
- Phase-level timing breakdown (runner acquisition, dependency restore, compilation, linking,
  archive transfer, shard execution, signing, qualification, merge/Pin wait).
- Exact Clopper-Pearson binomial confidence intervals (two-sided 95% and one-sided 95% LCB)
  segmented by channel, worker type, and cache state.

Usage:
  scripts/ci-release-slo.py collect --repo OWNER/REPO --output raw.json [options]
  scripts/ci-release-slo.py analyze --input raw.json --output slo.json [--markdown slo.md]
  scripts/ci-release-slo.py report --input slo.json [--output slo.md]
  scripts/ci-release-slo.py schema-check --input slo.json
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import datetime as dt
import json
import math
from pathlib import Path
import re
import subprocess
import sys

sys.dont_write_bytecode = True

RAW_SCHEMA = 'af.ci-release-slo-raw/1'
REPORT_SCHEMA = 'af.ci-release-slo/1'
INTENT_SCHEMA = 'af.ci-release-intent-observation/1'

# Planning SLO ceilings from IMPLEMENTATION-PLAN.md (seconds).
SLO_CAPS_SECONDS = {
    'rc': 20 * 60,
    'stable': 35 * 60,
    'stable_ceiling': 40 * 60,
}

# Exact binomial sample size for 95% one-sided LCB > 0.98 with 0 failures: 0.05**(1/149) = 0.98009.
REQUIRED_CLEAN_RUNS_98_LCB95 = 149

PHASES = (
    'runner_acquisition',
    'dependency_restore',
    'compilation',
    'linking',
    'archive_transfer',
    'shard_execution',
    'signing',
    'qualification',
    'merge_and_pin_wait',
)

CHANNELS = ('rc', 'stable', 'pin_pr', 'ordinary_pr', 'main_push', 'other')
WORKER_TYPES = (
    'github-hosted-linux',
    'github-hosted-macos',
    'github-hosted-windows',
    'macos-release',
    'worker-04',
    'unknown',
)
CACHE_STATES = ('warm', 'cold', 'sccache-fallback', 'unknown')

VERSION_RE = re.compile(r'v?(\d+\.\d+\.\d+(?:-rc\.\d+)?)')
PIN_BRANCH_RE = re.compile(r'^release/pin-v(\d+\.\d+\.\d+(?:-rc\.\d+)?)$')
RELEASE_BRANCH_RE = re.compile(r'^release/v(\d+\.\d+\.\d+(?:-rc\.\d+)?)$')
RELEASE_TAG_RE = re.compile(r'^v(\d+\.\d+\.\d+(?:-rc\.\d+)?)$')
PIN_TITLE_RE = re.compile(r'\bPin\s+af\s+v?(\d+\.\d+\.\d+(?:-rc\.\d+)?)\b', re.I)
RELEASE_TITLE_RE = re.compile(r'\brelease:\s*v?(\d+\.\d+\.\d+(?:-rc\.\d+)?)\b', re.I)
MERGE_RELEASE_TITLE_RE = re.compile(
    r'Merge pull request #\d+ from [^/\s]+/release/v(\d+\.\d+\.\d+(?:-rc\.\d+)?)',
    re.I,
)
MERGE_PIN_TITLE_RE = re.compile(
    r'Merge pull request #\d+ from [^/\s]+/release/pin-v(\d+\.\d+\.\d+(?:-rc\.\d+)?)',
    re.I,
)


def parse_ts(value):
    """Parse an ISO-8601 UTC timestamp string into an aware datetime, or return None."""
    if not value or not isinstance(value, str):
        return None
    text = value.strip()
    if not text:
        return None
    if text.endswith('Z'):
        text = text[:-1] + '+00:00'
    try:
        parsed = dt.datetime.fromisoformat(text)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=dt.timezone.utc)
    return parsed.astimezone(dt.timezone.utc)


def format_seconds(seconds):
    """Render seconds as concise human-readable duration (e.g. '12m 34s' or 'N/A')."""
    if seconds is None:
        return 'N/A'
    total = int(round(seconds))
    hours, rem = divmod(total, 3600)
    minutes, secs = divmod(rem, 60)
    if hours > 0:
        return f'{hours}h {minutes:02d}m {secs:02d}s'
    if minutes > 0:
        return f'{minutes}m {secs:02d}s'
    return f'{secs}s'


def measure_interval(start, end, *, conclusion=None, status=None):
    """Measure a non-negative duration while explicitly classifying skipped/missing/negative anomalies."""
    if conclusion == 'skipped':
        return {'seconds': None, 'status': 'skipped'}
    start_dt = parse_ts(start) if not isinstance(start, dt.datetime) else start
    end_dt = parse_ts(end) if not isinstance(end, dt.datetime) else end
    if status in ('queued', 'in_progress', 'waiting', 'pending', 'requested'):
        return {'seconds': None, 'status': 'in_progress'}
    if start_dt is None or end_dt is None:
        return {'seconds': None, 'status': 'missing_timestamp'}
    delta = (end_dt - start_dt).total_seconds()
    if delta < 0:
        return {
            'seconds': None,
            'status': 'invalid_negative_timestamp',
            'raw_delta_seconds': round(delta, 3),
        }
    return {'seconds': round(delta, 3), 'status': 'measured'}


def percentile(values, pct):
    """Compute R-7 linear-interpolated percentile (0..100) on finite non-negative numbers."""
    clean = sorted(float(v) for v in values if v is not None and math.isfinite(v) and v >= 0)
    if not clean:
        return None
    if len(clean) == 1:
        return round(clean[0], 3)
    rank = (pct / 100.0) * (len(clean) - 1)
    low = int(math.floor(rank))
    high = int(math.ceil(rank))
    if low == high:
        return round(clean[low], 3)
    weight = rank - low
    return round(clean[low] + (clean[high] - clean[low]) * weight, 3)


def summarize_durations(values):
    """Summarize measured non-negative durations in seconds."""
    clean = sorted(float(v) for v in values if v is not None and math.isfinite(v) and v >= 0)
    if not clean:
        return {'count': 0, 'min': None, 'p50': None, 'p95': None, 'max': None, 'mean': None}
    return {
        'count': len(clean),
        'min': round(clean[0], 3),
        'p50': percentile(clean, 50),
        'p95': percentile(clean, 95),
        'max': round(clean[-1], 3),
        'mean': round(sum(clean) / len(clean), 3),
    }


def _binomial_tail_upper(k, n, p):
    """P(X >= k) for X ~ Binomial(n, p), computed via stable log-space summation."""
    if k <= 0:
        return 1.0
    if k > n:
        return 0.0
    if p <= 0.0:
        return 0.0
    if p >= 1.0:
        return 1.0
    log_p = math.log(p)
    log_q = math.log1p(-p)
    log_n_fact = math.lgamma(n + 1)
    total = 0.0
    for j in range(k, n + 1):
        log_term = (log_n_fact - math.lgamma(j + 1) - math.lgamma(n - j + 1)
                    + j * log_p + (n - j) * log_q)
        total += math.exp(log_term)
    return min(1.0, max(0.0, total))


def _binomial_tail_lower(k, n, p):
    """P(X <= k) for X ~ Binomial(n, p), computed via stable log-space summation."""
    if k < 0:
        return 0.0
    if k >= n:
        return 1.0
    if p <= 0.0:
        return 1.0
    if p >= 1.0:
        return 0.0
    log_p = math.log(p)
    log_q = math.log1p(-p)
    log_n_fact = math.lgamma(n + 1)
    total = 0.0
    for j in range(0, k + 1):
        log_term = (log_n_fact - math.lgamma(j + 1) - math.lgamma(n - j + 1)
                    + j * log_p + (n - j) * log_q)
        total += math.exp(log_term)
    return min(1.0, max(0.0, total))


def _bisect_monotone(fn, target, lo=0.0, hi=1.0, *, increasing=True, iters=60):
    for _ in range(iters):
        mid = (lo + hi) * 0.5
        val = fn(mid)
        if increasing:
            if val < target:
                lo = mid
            else:
                hi = mid
        else:
            if val > target:
                lo = mid
            else:
                hi = mid
    return (lo + hi) * 0.5


def binomial_ci_95(successes, trials):
    """Exact Clopper-Pearson 95% two-sided CI and 95% one-sided lower confidence bound."""
    if trials <= 0:
        return {
            'successes': 0,
            'trials': 0,
            'rate': None,
            'ci95_lower': None,
            'ci95_upper': None,
            'lcb95_one_sided': None,
        }
    if successes < 0 or successes > trials:
        raise ValueError(f'invalid binomial counts: successes={successes}, trials={trials}')
    rate = successes / trials
    if successes == 0:
        lcb_two = 0.0
        lcb_one = 0.0
    elif successes == trials:
        lcb_two = 0.025 ** (1.0 / trials)
        lcb_one = 0.05 ** (1.0 / trials)
    else:
        lcb_two = _bisect_monotone(lambda p: _binomial_tail_upper(successes, trials, p), 0.025, increasing=True)
        lcb_one = _bisect_monotone(lambda p: _binomial_tail_upper(successes, trials, p), 0.05, increasing=True)
    if successes == trials:
        ucb_two = 1.0
    elif successes == 0:
        ucb_two = 1.0 - (0.025 ** (1.0 / trials))
    else:
        ucb_two = _bisect_monotone(lambda p: _binomial_tail_lower(successes, trials, p), 0.025, increasing=False)
    return {
        'successes': successes,
        'trials': trials,
        'rate': round(rate, 6),
        'ci95_lower': round(lcb_two, 6),
        'ci95_upper': round(ucb_two, 6),
        'lcb95_one_sided': round(lcb_one, 6),
    }


def extract_release_version(branch=None, title=None, tag=None):
    """Extract (kind, version) where kind is 'pin_pr', 'rc', 'stable', or None."""
    branch = (branch or '').strip()
    title = (title or '').strip()
    tag = (tag or '').strip()
    if tag:
        m = RELEASE_TAG_RE.match(tag)
        if m:
            ver = m.group(1)
            return ('rc' if '-rc.' in ver else 'stable'), ver
    m = PIN_BRANCH_RE.match(branch)
    if m:
        return 'pin_pr', m.group(1)
    m = RELEASE_BRANCH_RE.match(branch)
    if m:
        ver = m.group(1)
        return ('rc' if '-rc.' in ver else 'stable'), ver
    m = PIN_TITLE_RE.search(title)
    if m:
        return 'pin_pr', m.group(1)
    m = MERGE_PIN_TITLE_RE.search(title)
    if m:
        return 'pin_pr', m.group(1)
    m = MERGE_RELEASE_TITLE_RE.search(title)
    if m:
        ver = m.group(1)
        return ('rc' if '-rc.' in ver else 'stable'), ver
    m = RELEASE_TITLE_RE.search(title)
    if m:
        ver = m.group(1)
        return ('rc' if '-rc.' in ver else 'stable'), ver
    return None, None


def classify_channel(run):
    """Classify a workflow run into CHANNELS."""
    branch = run.get('head_branch') or run.get('headBranch') or ''
    title = run.get('display_title') or run.get('displayTitle') or ''
    event = run.get('event') or ''
    kind, _ = extract_release_version(branch=branch, title=title,
                                      tag=branch if event == 'push' and branch.startswith('v') else '')
    if kind in ('rc', 'stable', 'pin_pr'):
        return kind
    if event == 'push' and branch == 'main':
        return 'main_push'
    if event in ('pull_request', 'pull_request_target', 'merge_group'):
        return 'ordinary_pr'
    return 'other'


def classify_worker_type(job):
    """Classify a workflow job into WORKER_TYPES from runner labels, runner name, and job name."""
    labels = [str(x).lower() for x in (job.get('labels') or [])]
    runner_name = str(job.get('runner_name') or '').lower()
    runner_group = str(job.get('runner_group_name') or '').lower()
    job_name = str(job.get('name') or '').lower()

    if 'macos-release' in labels or 'macos-release' in runner_group:
        return 'macos-release'
    if 'worker-04' in labels or 'worker-04' in runner_name:
        return 'worker-04'
    if any(l.startswith('macos') or l == 'darwin' for l in labels):
        return 'github-hosted-macos'
    if any(l.startswith('windows') for l in labels):
        return 'github-hosted-windows'
    if any(l.startswith('ubuntu') or l == 'linux' for l in labels):
        return 'github-hosted-linux'
    if 'macos' in job_name or 'apple-darwin' in job_name:
        return 'github-hosted-macos'
    if 'windows' in job_name or 'pc-windows' in job_name:
        return 'github-hosted-windows'
    if 'ubuntu' in job_name or 'linux' in job_name:
        return 'github-hosted-linux'
    return 'unknown'


def classify_cache_state(job, cache_metrics=None):
    """Determine cache state ('warm', 'cold', 'sccache-fallback', 'unknown') without guessing."""
    if isinstance(cache_metrics, dict):
        if cache_metrics.get('sccache_circuit_open') or cache_metrics.get('sccache_fallback'):
            return 'sccache-fallback'
        hit = cache_metrics.get('cache_hit')
        if hit is True:
            return 'warm'
        if hit is False:
            return 'cold'
    explicit = job.get('cache_state')
    if explicit in CACHE_STATES:
        return explicit
    steps = job.get('steps') or []
    for step in steps:
        name = str(step.get('name') or '').lower()
        concl = step.get('conclusion')
        if 'probe optional compiler cache' in name and concl == 'failure':
            return 'sccache-fallback'
    return 'unknown'


def classify_step_phase(step_name, job_name=''):
    """Map a GitHub Actions step name or ci-step.py label to a canonical phase bucket."""
    name = str(step_name or '').strip().lower()
    jname = str(job_name or '').strip().lower()
    if not name:
        return 'other'
    # Ignore GitHub Actions housekeeping steps.
    if name in ('set up job', 'complete job') or name.startswith('post '):
        return 'other'
    if any(k in name for k in ('linker-wrapper', 'ld.lld', 'rust-lld', 'mold', 'link ')):
        return 'linking'
    if any(k in name for k in (
            'upload-artifact', 'download-artifact', 'retain ', 'upload ', 'download ',
            'nextest archive', 'extract archive', 'archive pack', 'persist native bundle')):
        return 'archive_transfer'
    if any(k in name for k in ('checksum and sign', 'restore original signed', 'sign-bundle', 'minisign -s')):
        return 'signing'
    if any(k in name for k in (
            'qualify', 'check receipt and package matches', 'prove, plan, and package',
            'release-smoke', 'cli-smoke', 'verify checksums', 'darwin-proof')):
        return 'qualification'
    if any(k in name for k in (
            'checkout', 'setup-python', 'toolchain', 'cargo-cache', 'sccache-cache',
            'save sccache', 'save cargo', 'probe optional compiler cache',
            'install ', 'prepare hosted linux disk', 'prepare-linux', 'ci-disk',
            'require ci-triggering', 'resolve exact class', 'resolve reviewed',
            'decide whether this commit')):
        return 'dependency_restore'
    if any(k in name for k in (
            'always-on format', 'clippy', 'fmt', 'lint', 'build', 'compile',
            'test-build', 'release-build')):
        return 'compilation'
    if any(k in name for k in (
            'nextest', 'test', 'class ', 'probe', 'smoke', 'podcast',
            'confinement', 'bundle and receipt', 'status boundary', 'sandbox',
            'telemetry', 'aggregate', 'open the pin-only pr', 'publish')):
        if 'publish' in name and 'release' in jname:
            return 'signing'
        return 'shard_execution'
    return 'other'


def analyze_job(job, *, workflow_name='', channel='other'):
    """Analyze one GitHub Actions job record and its steps safely."""
    conclusion = job.get('conclusion')
    status = job.get('status')
    anomalies = []

    wall = measure_interval(job.get('started_at'), job.get('completed_at'),
                            conclusion=conclusion, status=status)
    if wall['status'] not in ('measured', 'skipped'):
        anomalies.append({'job_id': job.get('id'), 'job_name': job.get('name'),
                          'field': 'job_wall', **wall})

    queue = measure_interval(job.get('created_at'), job.get('started_at'),
                             conclusion=conclusion, status=None if job.get('started_at') else status)
    if queue['status'] == 'invalid_negative_timestamp':
        anomalies.append({'job_id': job.get('id'), 'job_name': job.get('name'),
                          'field': 'runner_acquisition', **queue})

    phase_seconds = {phase: 0.0 for phase in PHASES}
    phase_observed = {phase: False for phase in PHASES}
    if queue['status'] == 'measured':
        phase_seconds['runner_acquisition'] = queue['seconds']
        phase_observed['runner_acquisition'] = True

    steps_analyzed = []
    for step in (job.get('steps') or []):
        step_iv = measure_interval(step.get('started_at'), step.get('completed_at'),
                                   conclusion=step.get('conclusion'), status=step.get('status'))
        phase = classify_step_phase(step.get('name'), job.get('name') or '')
        if step_iv['status'] == 'invalid_negative_timestamp':
            anomalies.append({'job_id': job.get('id'), 'job_name': job.get('name'),
                              'step_name': step.get('name'), 'field': 'step_wall', **step_iv})
        elif step_iv['status'] == 'measured' and phase in phase_seconds:
            phase_seconds[phase] = round(phase_seconds[phase] + step_iv['seconds'], 3)
            phase_observed[phase] = True
        steps_analyzed.append({
            'name': step.get('name'),
            'phase': phase,
            'conclusion': step.get('conclusion'),
            'duration': step_iv,
        })

    worker_type = classify_worker_type(job)
    cache_state = classify_cache_state(job, job.get('cache_metrics'))
    return {
        'id': job.get('id'),
        'name': job.get('name'),
        'run_id': job.get('run_id'),
        'run_attempt': job.get('run_attempt', 1),
        'workflow': workflow_name,
        'channel': channel,
        'worker_type': worker_type,
        'cache_state': cache_state,
        'status': status,
        'conclusion': conclusion,
        'created_at': job.get('created_at'),
        'started_at': job.get('started_at'),
        'completed_at': job.get('completed_at'),
        'wall': wall,
        'runner_acquisition': queue,
        'phases': {p: (phase_seconds[p] if phase_observed[p] else None) for p in PHASES},
        'anomalies': anomalies,
        'steps': steps_analyzed,
    }


def parse_ci_step_jsonl(paths):
    """Parse local af.ci-step/1 and af.linker-metric/1 JSONL files into phase durations."""
    phase_totals = {p: 0.0 for p in PHASES}
    phase_counts = {p: 0 for p in PHASES}
    records = []
    for path_str in paths:
        path = Path(path_str)
        if not path.exists():
            raise ValueError(f'ci-step metrics file does not exist: {path}')
        for lineno, raw_line in enumerate(path.read_text(encoding='utf-8').splitlines(), 1):
            line = raw_line.strip()
            if not line:
                continue
            try:
                rec = json.loads(line)
            except json.JSONDecodeError as exc:
                raise ValueError(f'{path}:{lineno}: invalid JSON: {exc}') from exc
            if not isinstance(rec, dict):
                continue
            schema = rec.get('schema')
            elapsed = rec.get('elapsed_seconds')
            if elapsed is None or not isinstance(elapsed, (int, float)) or elapsed < 0:
                continue
            if schema == 'af.linker-metric/1':
                phase = 'linking'
            elif schema == 'af.ci-step/1':
                phase = classify_step_phase(rec.get('label', ''), '')
                if phase == 'other':
                    phase = 'compilation'
            else:
                continue
            if phase in phase_totals:
                phase_totals[phase] = round(phase_totals[phase] + float(elapsed), 3)
                phase_counts[phase] += 1
            records.append({
                'schema': schema,
                'label': rec.get('label'),
                'phase': phase,
                'elapsed_seconds': round(float(elapsed), 3),
                'exit_code': rec.get('exit_code'),
            })
    return {
        'record_count': len(records),
        'phase_totals_seconds': {p: (phase_totals[p] if phase_counts[p] else None) for p in PHASES},
        'phase_record_counts': phase_counts,
    }


def _run_summary(run, jobs_by_run):
    rid = run.get('id') or run.get('databaseId')
    channel = classify_channel(run)
    wf_name = run.get('name') or run.get('workflowName') or ''
    max_attempt = int(run.get('run_attempt') or run.get('attempt') or 1)
    conclusion = run.get('conclusion') or ''
    status = run.get('status') or ''
    created_at = run.get('created_at') or run.get('createdAt')
    updated_at = run.get('updated_at') or run.get('updatedAt')
    run_started_at = run.get('run_started_at') or created_at

    # Analyze all jobs across all attempts of this run if present.
    raw_jobs = jobs_by_run.get(rid, [])
    analyzed_jobs = [analyze_job(j, workflow_name=wf_name, channel=channel) for j in raw_jobs]

    # Measure run wall from created_at -> max(job.completed_at) or updated_at when completed.
    end_ts = updated_at
    completed_job_times = [
        parse_ts(j['completed_at']) for j in analyzed_jobs
        if j['wall']['status'] == 'measured' and j['completed_at']
    ]
    if completed_job_times and status == 'completed':
        end_ts = max(completed_job_times).isoformat().replace('+00:00', 'Z')
    wall = measure_interval(created_at, end_ts, conclusion=conclusion, status=status)

    # First-pass means attempt 1 succeeded with no failed/cancelled attempt-1 jobs.
    if max_attempt == 1 and status == 'completed':
        first_pass = conclusion == 'success'
    elif max_attempt > 1:
        first_pass = False
    else:
        first_pass = None

    total_job_s = sum(j['wall']['seconds'] for j in analyzed_jobs if j['wall']['status'] == 'measured')
    # Wasted runner time: all jobs in non-winning attempts + all failed/cancelled jobs in any attempt.
    wasted_job_s = 0.0
    for j in analyzed_jobs:
        if j['wall']['status'] != 'measured':
            continue
        is_failed_job = j['conclusion'] in ('failure', 'cancelled', 'timed_out', 'startup_failure')
        is_superseded = (max_attempt > 1 and j['run_attempt'] < max_attempt and conclusion != 'success')
        is_retry_attempt = j['run_attempt'] > 1
        if is_failed_job or is_superseded or is_retry_attempt or conclusion in ('failure', 'cancelled', 'timed_out'):
            wasted_job_s += j['wall']['seconds']

    return {
        'run_id': rid,
        'workflow': wf_name,
        'workflow_path': run.get('path') or '',
        'event': run.get('event') or '',
        'head_branch': run.get('head_branch') or run.get('headBranch') or '',
        'head_sha': run.get('head_sha') or run.get('headSha') or '',
        'display_title': run.get('display_title') or run.get('displayTitle') or '',
        'channel': channel,
        'status': status,
        'conclusion': conclusion or None,
        'max_attempt': max_attempt,
        'created_at': created_at,
        'run_started_at': run_started_at,
        'updated_at': updated_at,
        'wall': wall,
        'first_pass': first_pass,
        'eventual_success': (conclusion == 'success') if status == 'completed' else None,
        'total_runner_minutes': round(total_job_s / 60.0, 2),
        'wasted_runner_minutes': round(wasted_job_s / 60.0, 2),
        'jobs': analyzed_jobs,
    }


def _intent_interval(start_ts, end_ts, *, complete, incomplete_reason='censored_incomplete'):
    if start_ts is None:
        return {'seconds': None, 'status': 'missing_timestamp'}
    if end_ts is None:
        return {'seconds': None, 'status': incomplete_reason}
    iv = measure_interval(start_ts, end_ts)
    if iv['status'] != 'measured':
        return iv
    if not complete:
        return {'seconds': iv['seconds'], 'status': 'measured'}
    return iv


def build_intent_observations(raw, analyzed_runs):
    """Join Release PRs, Releases, CI/Release runs, and Pin PRs into intent-level records.

    Directly addresses Astra Major finding: never rely on workflow runs alone; join PRs,
    releases, and Pin PRs, retain failed/cancelled/abandoned/in-progress intents in the
    denominator, and mark unobservable pre-Phase-2 admission timestamps explicitly.
    """
    intents = {}

    def ensure_intent(version, channel_hint=None):
        if version not in intents:
            ch = channel_hint or ('rc' if '-rc.' in version else 'stable')
            intents[version] = {
                'schema': INTENT_SCHEMA,
                'intent_id': f'release:v{version}',
                'version': version,
                'tag': f'v{version}',
                'channel': ch,
                'admitted_at': None,
                'release_pr': None,
                'pin_pr': None,
                'github_release': None,
                'release_ci_runs': [],
                'release_workflow_runs': [],
                'pin_ci_runs': [],
            }
        return intents[version]

    # Optional Phase 2+ durable intent admission timestamps if supplied.
    for rec in (raw.get('intent_admissions') or []):
        ver = rec.get('version')
        if ver:
            it = ensure_intent(ver)
            it['admitted_at'] = rec.get('admitted_at')

    for pr in (raw.get('pull_requests') or []):
        head_ref = (pr.get('head') or {}).get('ref') if isinstance(pr.get('head'), dict) else pr.get('headRefName', '')
        title = pr.get('title') or ''
        kind, ver = extract_release_version(branch=head_ref, title=title)
        if not ver:
            continue
        it = ensure_intent(ver, channel_hint=None if kind == 'pin_pr' else kind)
        entry = {
            'number': pr.get('number'),
            'state': pr.get('state'),
            'draft': bool(pr.get('draft') or pr.get('isDraft')),
            'created_at': pr.get('created_at') or pr.get('createdAt'),
            'merged_at': pr.get('merged_at') or pr.get('mergedAt'),
            'closed_at': pr.get('closed_at') or pr.get('closedAt'),
            'head_ref': head_ref,
            'head_sha': ((pr.get('head') or {}).get('sha')
                         if isinstance(pr.get('head'), dict) else pr.get('headRefOid')),
            'merge_commit_sha': (pr.get('merge_commit_sha')
                                 or ((pr.get('mergeCommit') or {}).get('oid')
                                     if isinstance(pr.get('mergeCommit'), dict) else None)),
            'labels': sorted(
                (l['name'] if isinstance(l, dict) else str(l)) for l in (pr.get('labels') or [])
            ),
        }
        if kind == 'pin_pr':
            it['pin_pr'] = entry
        else:
            it['release_pr'] = entry

    for rel in (raw.get('releases') or []):
        tag = rel.get('tag_name') or ''
        kind, ver = extract_release_version(tag=tag)
        if not ver:
            continue
        it = ensure_intent(ver, channel_hint=kind)
        it['github_release'] = {
            'tag_name': tag,
            'prerelease': bool(rel.get('prerelease')),
            'draft': bool(rel.get('draft')),
            'created_at': rel.get('created_at'),
            'published_at': rel.get('published_at'),
            'target_commitish': rel.get('target_commitish'),
        }

    # Index merged SHAs to versions so main-push Release runs join cleanly.
    merged_sha_to_ver = {}
    for ver, it in intents.items():
        rpr = it.get('release_pr')
        if rpr and rpr.get('merge_commit_sha'):
            merged_sha_to_ver[rpr['merge_commit_sha']] = ver
        rel = it.get('github_release')
        if rel and rel.get('target_commitish') and len(rel['target_commitish']) == 40:
            merged_sha_to_ver[rel['target_commitish']] = ver

    for run in analyzed_runs:
        wf = (run.get('workflow') or '').lower()
        kind, ver = extract_release_version(
            branch=run.get('head_branch'),
            title=run.get('display_title'),
            tag=run.get('head_branch') if run.get('event') == 'push' and str(run.get('head_branch')).startswith('v') else '',
        )
        if not ver and run.get('head_sha') in merged_sha_to_ver:
            ver = merged_sha_to_ver[run['head_sha']]
            kind = intents[ver]['channel']
        if not ver:
            continue
        it = ensure_intent(ver, channel_hint=None if kind == 'pin_pr' else kind)
        compact = {
            'run_id': run['run_id'],
            'workflow': run['workflow'],
            'event': run['event'],
            'head_sha': run['head_sha'],
            'status': run['status'],
            'conclusion': run['conclusion'],
            'max_attempt': run['max_attempt'],
            'created_at': run['created_at'],
            'updated_at': run['updated_at'],
            'wall': run['wall'],
            'first_pass': run['first_pass'],
            'total_runner_minutes': run['total_runner_minutes'],
            'wasted_runner_minutes': run['wasted_runner_minutes'],
        }
        if kind == 'pin_pr':
            it['pin_ci_runs'].append(compact)
        elif wf == 'release' or run.get('event') == 'push':
            it['release_workflow_runs'].append(compact)
        else:
            it['release_ci_runs'].append(compact)

    pr_created_times = [
        parse_ts(pr.get('created_at') or pr.get('createdAt'))
        for pr in (raw.get('pull_requests') or [])
    ]
    pr_created_times = [t for t in pr_created_times if t is not None]
    oldest_pr_window = min(pr_created_times) if pr_created_times else None

    observations = []
    for ver in sorted(intents.keys()):
        it = intents[ver]
        rpr = it['release_pr']
        ppr = it['pin_pr']
        rel = it['github_release']

        published = bool(rel and not rel.get('draft') and rel.get('published_at'))
        pin_merged = bool(ppr and ppr.get('merged_at'))
        pr_merged = bool(rpr and rpr.get('merged_at'))
        pr_closed_unmerged = bool(rpr and rpr.get('state', '').lower() == 'closed' and not pr_merged)
        rel_pub_dt = parse_ts(rel.get('published_at')) if rel else None
        outside_pr_window = bool(
            published and rpr is None and ppr is None
            and not it['release_ci_runs'] and not it['release_workflow_runs'] and not it['pin_ci_runs']
            and oldest_pr_window is not None and rel_pub_dt is not None and rel_pub_dt < oldest_pr_window
        )

        if outside_pr_window:
            status = 'published_outside_pr_window'
        elif published and pin_merged:
            status = 'completed_pinned'
        elif published and ppr:
            pin_failed = any(r['conclusion'] in ('failure', 'timed_out') for r in it['pin_ci_runs'])
            status = 'published_pin_failed' if pin_failed else 'published_pin_pending'
        elif published:
            status = 'published_pin_pending'
        elif pr_merged:
            status = 'merged_unpublished'
        elif pr_closed_unmerged:
            status = 'abandoned'
        elif any(r['conclusion'] == 'cancelled' for r in it['release_ci_runs']):
            status = 'pr_cancelled'
        elif any(r['conclusion'] == 'failure' for r in it['release_ci_runs']):
            status = 'pr_failed'
        else:
            status = 'pr_open'

        pr_created = rpr.get('created_at') if rpr else None
        pr_merged_at = rpr.get('merged_at') if rpr else None
        rel_created_at = rel.get('created_at') if rel else None
        rel_published_at = rel.get('published_at') if rel else None
        pin_created_at = ppr.get('created_at') if ppr else None
        pin_merged_at = ppr.get('merged_at') if ppr else None

        if it['admitted_at']:
            admission_iv = _intent_interval(it['admitted_at'], pin_merged_at, complete=pin_merged)
        else:
            admission_iv = {
                'seconds': None,
                'status': 'unobservable_historical',
                'reason': (
                    'Pre-Phase-2 historical intent: human-approval / automation admission '
                    'timestamp is not recorded by GitHub; restrict claims to reconstructible '
                    'intervals until Phase 2 durable release queue lands.'
                ),
            }

        intervals = {
            'admission_to_pin_merged': admission_iv,
            'pr_created_to_merged': _intent_interval(pr_created, pr_merged_at, complete=pr_merged),
            'merge_to_published': _intent_interval(pr_merged_at, rel_published_at, complete=published),
            'tag_to_published': _intent_interval(rel_created_at, rel_published_at, complete=published),
            'published_to_pin_created': _intent_interval(rel_published_at, pin_created_at, complete=bool(pin_created_at)),
            'published_to_pin_merged': _intent_interval(rel_published_at, pin_merged_at, complete=pin_merged),
            'pr_created_to_published': _intent_interval(pr_created, rel_published_at, complete=published),
            'pr_created_to_pin_merged': _intent_interval(pr_created, pin_merged_at, complete=pin_merged),
        }

        def stage_first_pass(runs_list):
            if not runs_list:
                return None
            # All runs for the stage must be completed and first_pass == True, and only 1 run.
            if len(runs_list) == 1 and runs_list[0]['first_pass'] is True:
                return True
            if any(r['first_pass'] is False for r in runs_list) or len(runs_list) > 1:
                return False
            return None

        fp_rel_ci = stage_first_pass(it['release_ci_runs'])
        fp_rel_wf = stage_first_pass(it['release_workflow_runs'])
        fp_pin_ci = stage_first_pass(it['pin_ci_runs'])
        fp_e2e = (status == 'completed_pinned' and fp_rel_ci is True
                  and fp_rel_wf is True and fp_pin_ci is True)

        all_runs = it['release_ci_runs'] + it['release_workflow_runs'] + it['pin_ci_runs']
        revs = sorted({
            s for s in [
                rpr.get('head_sha') if rpr else None,
                rpr.get('merge_commit_sha') if rpr else None,
                rel.get('target_commitish') if rel else None,
                ppr.get('head_sha') if ppr else None,
                *(r.get('head_sha') for r in all_runs),
            ] if s
        })

        observations.append({
            'schema': INTENT_SCHEMA,
            'intent_id': it['intent_id'],
            'version': ver,
            'tag': it['tag'],
            'channel': it['channel'],
            'status': status,
            'is_complete': status == 'completed_pinned',
            'is_published': published,
            'denominator_included': True,
            'workflow_revisions': revs,
            'release_pr': rpr,
            'pin_pr': ppr,
            'github_release': rel,
            'intervals': intervals,
            'first_pass': {
                'release_ci': fp_rel_ci,
                'release_workflow': fp_rel_wf,
                'pin_ci': fp_pin_ci,
                'end_to_end': fp_e2e,
            },
            'runs': {
                'release_ci': it['release_ci_runs'],
                'release_workflow': it['release_workflow_runs'],
                'pin_ci': it['pin_ci_runs'],
            },
            'total_runner_minutes': round(sum(r['total_runner_minutes'] for r in all_runs), 2),
            'wasted_runner_minutes': round(sum(r['wasted_runner_minutes'] for r in all_runs), 2),
        })
    return observations


def summarize_intent_interval(observations, interval_key, cap_seconds=None):
    """Compute both measured-only latency stats AND censored-aware SLO compliance (zero survivor bias)."""
    total = len(observations)
    measured = []
    n_censored = 0
    n_unobservable = 0
    n_missing = 0
    within_cap = 0

    for obs in observations:
        iv = obs['intervals'].get(interval_key, {})
        st = iv.get('status')
        sec = iv.get('seconds')
        if st == 'measured' and sec is not None:
            measured.append(sec)
            if cap_seconds is not None and sec <= cap_seconds:
                within_cap += 1
        elif st == 'censored_incomplete':
            n_censored += 1
        elif st == 'unobservable_historical':
            n_unobservable += 1
        else:
            n_missing += 1

    result = {
        'interval': interval_key,
        'total_intents': total,
        'n_measured': len(measured),
        'n_censored_incomplete': n_censored,
        'n_unobservable': n_unobservable,
        'n_missing_timestamp': n_missing,
        'completed_only_seconds': summarize_durations(measured),
    }
    if cap_seconds is not None:
        # Denominator includes measured + censored_incomplete (never drops failed/abandoned/in-progress).
        denom = len(measured) + n_censored
        result['slo_cap_seconds'] = cap_seconds
        result['within_slo_cap'] = binomial_ci_95(within_cap, denom)
    return result


def analyze(raw, *, ci_step_files=None):
    """Produce canonical af.ci-release-slo/1 telemetry report from raw GitHub snapshot."""
    if not isinstance(raw, dict):
        raise ValueError('raw input must be a JSON object')

    jobs_by_run = {}
    for run_id_str, job_list in (raw.get('jobs_by_run') or {}).items():
        jobs_by_run[int(run_id_str)] = job_list

    analyzed_runs = [_run_summary(r, jobs_by_run) for r in (raw.get('workflow_runs') or [])]
    all_jobs = [j for r in analyzed_runs for j in r['jobs']]

    # Aggregate timestamp anomalies cleanly.
    anomaly_counts = {'skipped': 0, 'invalid_negative_timestamp': 0,
                      'missing_timestamp': 0, 'in_progress': 0}
    anomaly_samples = []
    for j in all_jobs:
        if j['wall']['status'] == 'skipped':
            anomaly_counts['skipped'] += 1
        for a in j['anomalies']:
            st = a.get('status')
            if st in anomaly_counts:
                anomaly_counts[st] += 1
            if len(anomaly_samples) < 50:
                anomaly_samples.append(a)

    # Segment runs by channel.
    by_channel = {}
    for ch in CHANNELS:
        ch_runs = [r for r in analyzed_runs if r['channel'] == ch]
        if not ch_runs:
            continue
        completed = [r for r in ch_runs if r['status'] == 'completed']
        fp_known = [r for r in ch_runs if r['first_pass'] is not None]
        fp_ok = sum(1 for r in fp_known if r['first_pass'])
        ev_ok = sum(1 for r in completed if r['eventual_success'])
        by_channel[ch] = {
            'run_count': len(ch_runs),
            'completed_count': len(completed),
            'in_progress_or_queued_count': len(ch_runs) - len(completed),
            'wall_seconds': summarize_durations(
                [r['wall']['seconds'] for r in ch_runs if r['wall']['status'] == 'measured']
            ),
            'first_pass_rate': binomial_ci_95(fp_ok, len(fp_known)),
            'eventual_success_rate': binomial_ci_95(ev_ok, len(completed)),
            'total_runner_minutes': round(sum(r['total_runner_minutes'] for r in ch_runs), 2),
            'wasted_runner_minutes': round(sum(r['wasted_runner_minutes'] for r in ch_runs), 2),
        }

    # Segment jobs by worker_type and cache_state.
    by_worker_type = {}
    for wt in WORKER_TYPES:
        wt_jobs = [j for j in all_jobs if j['worker_type'] == wt]
        if not wt_jobs:
            continue
        by_worker_type[wt] = {
            'job_count': len(wt_jobs),
            'measured_count': sum(1 for j in wt_jobs if j['wall']['status'] == 'measured'),
            'skipped_count': sum(1 for j in wt_jobs if j['wall']['status'] == 'skipped'),
            'wall_seconds': summarize_durations(
                [j['wall']['seconds'] for j in wt_jobs if j['wall']['status'] == 'measured']
            ),
            'runner_acquisition_seconds': summarize_durations(
                [j['runner_acquisition']['seconds'] for j in wt_jobs
                 if j['runner_acquisition']['status'] == 'measured']
            ),
            'total_runner_minutes': round(
                sum(j['wall']['seconds'] for j in wt_jobs if j['wall']['status'] == 'measured') / 60.0, 2
            ),
        }

    by_cache_state = {}
    for cs in CACHE_STATES:
        cs_jobs = [j for j in all_jobs if j['cache_state'] == cs]
        if not cs_jobs:
            continue
        by_cache_state[cs] = {
            'job_count': len(cs_jobs),
            'wall_seconds': summarize_durations(
                [j['wall']['seconds'] for j in cs_jobs if j['wall']['status'] == 'measured']
            ),
        }

    # Phase-level breakdown across all jobs.
    by_phase = {}
    for phase in PHASES:
        vals = [j['phases'][phase] for j in all_jobs if j['phases'][phase] is not None]
        by_phase[phase] = summarize_durations(vals)

    # Top slowest job names (p50 / p95 / max) for bottleneck ranking.
    jobs_by_name = {}
    for j in all_jobs:
        if j['wall']['status'] == 'measured':
            jobs_by_name.setdefault(j['name'], []).append(j['wall']['seconds'])
    slowest_jobs = []
    for name, vals in jobs_by_name.items():
        stats = summarize_durations(vals)
        slowest_jobs.append({'job_name': name, **stats})
    slowest_jobs.sort(key=lambda row: (row['p95'] or 0.0, row['max'] or 0.0), reverse=True)

    # Intent-level observations.
    intents = build_intent_observations(raw, analyzed_runs)
    intents_by_channel = {}
    for ch in ('rc', 'stable'):
        ch_all = [o for o in intents if o['channel'] == ch]
        ch_intents = [o for o in ch_all if o['status'] != 'published_outside_pr_window']
        if not ch_intents:
            continue
        cap = SLO_CAPS_SECONDS[ch]
        fp_e2e_ok = sum(1 for o in ch_intents if o['first_pass']['end_to_end'])
        pub_ok = sum(1 for o in ch_intents if o['is_published'])
        pinned_ok = sum(1 for o in ch_intents if o['is_complete'])
        intents_by_channel[ch] = {
            'total_intents': len(ch_intents),
            'outside_pr_window_count': len(ch_all) - len(ch_intents),
            'published_intents': pub_ok,
            'completed_pinned_intents': pinned_ok,
            'incomplete_or_failed_intents': len(ch_intents) - pinned_ok,
            'first_pass_end_to_end': binomial_ci_95(fp_e2e_ok, len(ch_intents)),
            'intervals': {
                'admission_to_pin_merged': summarize_intent_interval(ch_intents, 'admission_to_pin_merged', cap),
                'pr_created_to_published': summarize_intent_interval(ch_intents, 'pr_created_to_published', cap),
                'pr_created_to_pin_merged': summarize_intent_interval(ch_intents, 'pr_created_to_pin_merged', cap),
                'merge_to_published': summarize_intent_interval(ch_intents, 'merge_to_published', cap),
                'published_to_pin_merged': summarize_intent_interval(ch_intents, 'published_to_pin_merged'),
                'tag_to_published': summarize_intent_interval(ch_intents, 'tag_to_published'),
            },
            'total_runner_minutes': round(sum(o['total_runner_minutes'] for o in ch_intents), 2),
            'wasted_runner_minutes': round(sum(o['wasted_runner_minutes'] for o in ch_intents), 2),
        }
        # Populate merge_and_pin_wait phase stats from observed intents.
        pin_waits = [
            o['intervals']['published_to_pin_merged']['seconds']
            for o in intents
            if o['intervals']['published_to_pin_merged']['status'] == 'measured'
        ]
        if pin_waits:
            by_phase['merge_and_pin_wait'] = summarize_durations(pin_waits)

    workflow_revisions = sorted({r['head_sha'] for r in analyzed_runs if r.get('head_sha')})
    ci_step_summary = parse_ci_step_jsonl(ci_step_files) if ci_step_files else None

    return {
        'schema': REPORT_SCHEMA,
        'generated_at': dt.datetime.now(dt.timezone.utc).isoformat().replace('+00:00', 'Z'),
        'repository': raw.get('repository') or 'unknown',
        'collected_at': raw.get('collected_at'),
        'slo_targets': {
            'rc_cap_seconds': SLO_CAPS_SECONDS['rc'],
            'stable_p95_target_seconds': SLO_CAPS_SECONDS['stable'],
            'stable_ceiling_seconds': SLO_CAPS_SECONDS['stable_ceiling'],
            'required_clean_runs_for_98_lcb95': REQUIRED_CLEAN_RUNS_98_LCB95,
        },
        'corpus': {
            'workflow_runs_count': len(analyzed_runs),
            'jobs_count': len(all_jobs),
            'intents_count': len(intents),
            'workflow_revisions_count': len(workflow_revisions),
            'workflow_revisions_sample': workflow_revisions[:20],
        },
        'timestamp_anomalies': {
            'counts': anomaly_counts,
            'samples': anomaly_samples,
        },
        'segments': {
            'by_channel': by_channel,
            'by_worker_type': by_worker_type,
            'by_cache_state': by_cache_state,
        },
        'phases_seconds': by_phase,
        'slowest_jobs': slowest_jobs[:25],
        'intents_summary_by_channel': intents_by_channel,
        'intents': intents,
        'local_ci_steps': ci_step_summary,
    }


def validate_report(report):
    """Fail-closed schema and invariant verification for af.ci-release-slo/1 reports."""
    required_top = {
        'schema', 'generated_at', 'repository', 'slo_targets', 'corpus',
        'timestamp_anomalies', 'segments', 'phases_seconds', 'slowest_jobs',
        'intents_summary_by_channel', 'intents',
    }
    if not isinstance(report, dict):
        raise ValueError('report must be a JSON object')
    missing = required_top - set(report.keys())
    if missing:
        raise ValueError(f'missing required report fields: {sorted(missing)}')
    if report['schema'] != REPORT_SCHEMA:
        raise ValueError(f'unexpected schema {report["schema"]!r}, expected {REPORT_SCHEMA!r}')

    # Ensure zero negative measured durations anywhere in phases or slowest jobs.
    for phase, stats in report['phases_seconds'].items():
        if phase not in PHASES:
            raise ValueError(f'unknown phase {phase!r}')
        for stat_key in ('min', 'p50', 'p95', 'max', 'mean'):
            val = stats.get(stat_key)
            if val is not None and val < 0:
                raise ValueError(f'negative duration in phase {phase}.{stat_key}: {val}')

    # Ensure every intent stays in denominator and uses valid schema.
    for obs in report['intents']:
        if obs.get('schema') != INTENT_SCHEMA:
            raise ValueError(f'invalid intent schema: {obs.get("schema")!r}')
        if obs.get('denominator_included') is not True:
            raise ValueError(f'intent {obs.get("intent_id")} omitted from denominator')
        for ikey, iv in (obs.get('intervals') or {}).items():
            if iv.get('status') == 'measured' and (iv.get('seconds') is None or iv['seconds'] < 0):
                raise ValueError(f'intent {obs.get("intent_id")} has invalid measured interval {ikey}')
    return True


def render_markdown(report):
    """Render a concise Markdown summary from an af.ci-release-slo/1 JSON report."""
    lines = [
        f"# CI & Release SLO Telemetry Summary (`{report['repository']}`)",
        '',
        f"- **Schema:** `{report['schema']}`",
        f"- **Collected at:** `{report.get('collected_at') or 'N/A'}`",
        f"- **Corpus:** {report['corpus']['workflow_runs_count']} workflow runs, "
        f"{report['corpus']['jobs_count']} jobs, {report['corpus']['intents_count']} release intents, "
        f"{report['corpus']['workflow_revisions_count']} unique workflow head SHAs",
        f"- **Timestamp anomalies handled safely:** "
        f"skipped={report['timestamp_anomalies']['counts']['skipped']}, "
        f"invalid_negative={report['timestamp_anomalies']['counts']['invalid_negative_timestamp']}, "
        f"missing={report['timestamp_anomalies']['counts']['missing_timestamp']}, "
        f"in_progress={report['timestamp_anomalies']['counts']['in_progress']}",
        '',
        '## 1. Workflow Run Segments by Channel',
        '',
        '| Channel | Runs | Completed | p50 Wall | p95 Wall | Max Wall | First-Pass Rate (95% LCB) | Eventual Pass | Runner Min | Wasted Min |',
        '|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|',
    ]
    for ch, row in report['segments']['by_channel'].items():
        fp = row['first_pass_rate']
        ev = row['eventual_success_rate']
        fp_str = (f"{fp['successes']}/{fp['trials']} ({fp['rate']*100:.1f}%, LCB95={fp['lcb95_one_sided']*100:.1f}%)"
                  if fp['trials'] else 'N/A')
        ev_str = f"{ev['successes']}/{ev['trials']} ({ev['rate']*100:.1f}%)" if ev['trials'] else 'N/A'
        w = row['wall_seconds']
        lines.append(
            f"| `{ch}` | {row['run_count']} | {row['completed_count']} | "
            f"{format_seconds(w['p50'])} | {format_seconds(w['p95'])} | {format_seconds(w['max'])} | "
            f"{fp_str} | {ev_str} | {row['total_runner_minutes']:.1f} | {row['wasted_runner_minutes']:.1f} |"
        )

    lines.extend([
        '',
        '## 2. Release Intents by Channel (Censored-Aware, Zero Survivor Bias)',
        '',
        '| Channel | Intents | Published | Pinned | First-Pass E2E (95% LCB) | PR->Published p50 / p95 | Merge->Published p50 / p95 | Published->Pin p50 / p95 |',
        '|---|---:|---:|---:|---:|---:|---:|---:|',
    ])
    for ch, row in report['intents_summary_by_channel'].items():
        fp = row['first_pass_end_to_end']
        fp_str = f"{fp['successes']}/{fp['trials']} ({fp['rate']*100:.1f}%, LCB95={fp['lcb95_one_sided']*100:.1f}%)"
        p2p = row['intervals']['pr_created_to_published']['completed_only_seconds']
        m2p = row['intervals']['merge_to_published']['completed_only_seconds']
        p2pin = row['intervals']['published_to_pin_merged']['completed_only_seconds']
        lines.append(
            f"| `{ch}` | {row['total_intents']} | {row['published_intents']} | {row['completed_pinned_intents']} | "
            f"{fp_str} | {format_seconds(p2p['p50'])} / {format_seconds(p2p['p95'])} | "
            f"{format_seconds(m2p['p50'])} / {format_seconds(m2p['p95'])} | "
            f"{format_seconds(p2pin['p50'])} / {format_seconds(p2pin['p95'])} |"
        )

    lines.extend([
        '',
        '## 3. Worker Pool & Queue Breakdown',
        '',
        '| Worker Type | Jobs | Measured | Skipped | Queue p50 / p95 | Wall p50 / p95 / Max | Runner Min |',
        '|---|---:|---:|---:|---:|---:|---:|',
    ])
    for wt, row in report['segments']['by_worker_type'].items():
        q = row['runner_acquisition_seconds']
        w = row['wall_seconds']
        lines.append(
            f"| `{wt}` | {row['job_count']} | {row['measured_count']} | {row['skipped_count']} | "
            f"{format_seconds(q['p50'])} / {format_seconds(q['p95'])} | "
            f"{format_seconds(w['p50'])} / {format_seconds(w['p95'])} / {format_seconds(w['max'])} | "
            f"{row['total_runner_minutes']:.1f} |"
        )

    lines.extend([
        '',
        '## 4. Phase-Level Breakdown (All Jobs)',
        '',
        '| Phase | Samples | p50 | p95 | Max |',
        '|---|---:|---:|---:|---:|',
    ])
    for phase in PHASES:
        st = report['phases_seconds'][phase]
        lines.append(
            f"| `{phase}` | {st['count']} | {format_seconds(st['p50'])} | "
            f"{format_seconds(st['p95'])} | {format_seconds(st['max'])} |"
        )

    lines.extend([
        '',
        '## 5. Top Slowest Jobs (by p95 Wall)',
        '',
        '| Job Name | Samples | p50 | p95 | Max |',
        '|---|---:|---:|---:|---:|',
    ])
    for row in report['slowest_jobs'][:15]:
        lines.append(
            f"| `{row['job_name']}` | {row['count']} | {format_seconds(row['p50'])} | "
            f"{format_seconds(row['p95'])} | {format_seconds(row['max'])} |"
        )

    return '\n'.join(lines) + '\n'


def _gh_api_json(endpoint):
    out = subprocess.check_output(['gh', 'api', endpoint], text=True, timeout=30)
    return json.loads(out)


def collect_github(repo, *, ci_limit=30, release_limit=25, pr_limit=50,
                   release_count=20, max_job_attempts_per_run=5, workers=6):
    """Read-only collection of authenticated CI, Release, PR, and Release histories via gh CLI."""
    if not re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', repo):
        raise ValueError(f'invalid repository selector: {repo!r}')

    ci_runs = _gh_api_json(
        f'repos/{repo}/actions/workflows/ci.yml/runs?per_page={min(100, ci_limit)}'
    ).get('workflow_runs', [])[:ci_limit]
    rel_runs = _gh_api_json(
        f'repos/{repo}/actions/workflows/release.yml/runs?per_page={min(100, release_limit)}'
    ).get('workflow_runs', [])[:release_limit]

    all_runs = ci_runs + rel_runs

    def fetch_run_jobs(run):
        rid = run['id']
        max_att = int(run.get('run_attempt') or 1)
        attempts = sorted({1, *range(max(1, max_att - max_job_attempts_per_run + 1), max_att + 1)})
        run_jobs = []
        seen_job_ids = set()
        for att in attempts:
            try:
                page = _gh_api_json(f'repos/{repo}/actions/runs/{rid}/attempts/{att}/jobs?per_page=100')
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
                continue
            for job in page.get('jobs', []):
                if job['id'] not in seen_job_ids:
                    seen_job_ids.add(job['id'])
                    run_jobs.append(job)
        run_jobs.sort(key=lambda j: (j.get('run_attempt', 1), j.get('id', 0)))
        return str(rid), run_jobs

    jobs_by_run = {}
    with ThreadPoolExecutor(max_workers=max(1, min(8, workers))) as pool:
        for rid_str, run_jobs in pool.map(fetch_run_jobs, all_runs):
            jobs_by_run[rid_str] = run_jobs

    prs = _gh_api_json(
        f'repos/{repo}/pulls?state=all&sort=updated&direction=desc&per_page={min(100, pr_limit)}'
    )[:pr_limit]
    releases = _gh_api_json(
        f'repos/{repo}/releases?per_page={min(100, release_count)}'
    )[:release_count]

    return {
        'schema': RAW_SCHEMA,
        'repository': repo,
        'collected_at': dt.datetime.now(dt.timezone.utc).isoformat().replace('+00:00', 'Z'),
        'workflow_runs': all_runs,
        'jobs_by_run': jobs_by_run,
        'pull_requests': prs,
        'releases': releases,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description='AFactory CI & Release SLO telemetry tool')
    sub = parser.add_subparsers(dest='cmd', required=True)

    p_col = sub.add_parser('collect', help='Collect read-only GitHub Actions & Release histories via gh')
    p_col.add_argument('--repo', default='PakhomovAlexander/afactory')
    p_col.add_argument('--ci-limit', type=int, default=30)
    p_col.add_argument('--release-limit', type=int, default=25)
    p_col.add_argument('--pr-limit', type=int, default=60)
    p_col.add_argument('--release-count', type=int, default=20)
    p_col.add_argument('--max-attempts', type=int, default=4)
    p_col.add_argument('--output', required=True, type=Path)

    p_ana = sub.add_parser('analyze', help='Analyze raw snapshot JSON into af.ci-release-slo/1')
    p_ana.add_argument('--input', required=True, type=Path)
    p_ana.add_argument('--ci-steps', action='append', default=[], help='Optional af.ci-step/1 JSONL files')
    p_ana.add_argument('--output', required=True, type=Path)
    p_ana.add_argument('--markdown', type=Path, default=None)

    p_rep = sub.add_parser('report', help='Render Markdown report from analyzed SLO JSON')
    p_rep.add_argument('--input', required=True, type=Path)
    p_rep.add_argument('--output', type=Path, default=None)

    p_chk = sub.add_parser('schema-check', help='Validate an af.ci-release-slo/1 JSON report')
    p_chk.add_argument('--input', required=True, type=Path)

    args = parser.parse_args(argv)
    if args.cmd == 'collect':
        raw = collect_github(
            args.repo,
            ci_limit=args.ci_limit,
            release_limit=args.release_limit,
            pr_limit=args.pr_limit,
            release_count=args.release_count,
            max_job_attempts_per_run=args.max_attempts,
        )
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(raw, indent=2, sort_keys=True) + '\n', encoding='utf-8')
        print(f'collected {len(raw["workflow_runs"])} runs, {len(raw["releases"])} releases -> {args.output}')
        return 0

    if args.cmd == 'analyze':
        raw = json.loads(args.input.read_text(encoding='utf-8'))
        report = analyze(raw, ci_step_files=args.ci_steps)
        validate_report(report)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2, sort_keys=True) + '\n', encoding='utf-8')
        if args.markdown:
            args.markdown.parent.mkdir(parents=True, exist_ok=True)
            args.markdown.write_text(render_markdown(report), encoding='utf-8')
        print(f'analyzed {report["corpus"]["workflow_runs_count"]} runs, '
              f'{report["corpus"]["intents_count"]} intents -> {args.output}')
        return 0

    if args.cmd == 'report':
        report = json.loads(args.input.read_text(encoding='utf-8'))
        validate_report(report)
        md = render_markdown(report)
        if args.output:
            args.output.parent.mkdir(parents=True, exist_ok=True)
            args.output.write_text(md, encoding='utf-8')
        else:
            sys.stdout.write(md)
        return 0

    if args.cmd == 'schema-check':
        report = json.loads(args.input.read_text(encoding='utf-8'))
        validate_report(report)
        print(f'OK: {args.input} conforms to {REPORT_SCHEMA}')
        return 0

    return 2


if __name__ == '__main__':
    sys.exit(main())
