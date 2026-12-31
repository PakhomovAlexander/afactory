#!/usr/bin/env python3
"""Resolve, audit, run and report reviewable validation classes (stdlib only)."""
import argparse
from contextlib import contextmanager
import datetime as dt
from decimal import Decimal
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent.parent
CATALOG_ROOT = ROOT
sys.path.insert(0, str(Path(__file__).resolve().parent))
import devrec_records  # noqa: E402
QUARANTINE = ROOT / '.config/test-quarantine.json'
DURATIONS = ROOT / '.config/test-durations.json'
TASK_GATE = ROOT / '.config/task-gate.json'
TASK_GATE_SCHEMA = 'af.task-gate/1'
DURATIONS_SCHEMA = 'af.test-durations/1'
ARCHIVE_MANIFEST_SCHEMA = 'af.test-archive-manifest/1'
SHARD_PLAN_SCHEMA = 'af.test-shard-plan/1'
SHARD_RECEIPT_SCHEMA = 'af.test-shard-receipt/1'
ARCHIVE_WORKFLOW_JOBS = frozenset({
    'base-lint-policy',
    'build-test-archive',
    'base-smoke',
    'classes-sharded',
    'build-release-bin',
})
CLASSES = ('functional', 'e2e', 'uix', 'perf')
IGNORED_REASONS = ('live-container', 'live-provider', 'namespace-child',
                   'manual-measurement', 'subprocess-helper')
FAST = list(CLASSES[:3])
KNOWN_LABELS = frozenset({*(f'test:{c}' for c in CLASSES), *(f'no-{c}' for c in CLASSES),
                          'release:fast', 'release:full'})
# A listed test classifies as this, and no plan selects it (ADR-0268).
QUARANTINED = 'quarantine'
QUARANTINE_LIMIT = 20
QUARANTINE_DAYS = 14
SCHEMA = 'af.test-plan/4'
BINDING = 'af.release-tests/4'
RECEIPT = 'af.test-class-receipt/4'
RECEIPT_KINDS = (
    'functional',
    'e2e',
    'uix',
    'perf',
    'base',
    'base-lint-policy',
    'base-smoke',
    'container-probes',
    'telemetry-build-smoke',
    'telemetry-runtime-smoke',
    'afl-native-reference',
)
RECEIPT_FIELDS = frozenset({
    'schema', 'plan', 'plan_sha256', 'platform', 'kind', 'class', 'shard_id',
    'run_id', 'run_attempt', 'job_id', 'job_name', 'candidate_sha',
    'workflow_ref_sha', 'harness_digest', 'artifact_digest', 'status',
})
QUALIFICATION_IDENTITY_SCHEMA = 'af.release-qualification-identity/1'
COMMIT_IDENTITY_FIELDS = (
    'pr_head_sha',
    'synthetic_merge_sha',
    'merge_group_sha',
    'landed_sha',
    'peeled_tag_sha',
)
CANDIDATE_QUALIFICATION_CONTEXTS = ('release_pr', 'merge_group')
REQUIRED_RELEASE_PLATFORMS = ('Linux', 'macOS')
TAGGED_CONTEXT = {'release': 'tagged_release', 'release_pr': 'tagged_release_pr'}
CONTEXTS = ('pr', 'gate', 'release_pr', 'merge_group', 'local', 'release', *TAGGED_CONTEXT.values())
STRICT_FLAKE_CONTEXTS = frozenset({
    'release_pr', 'release', 'tagged_release', 'tagged_release_pr', 'merge_group',
})
PERF_VARIANTS = (
    ('trace', 'af-contracts/perf-trace,af-contracts/perf-calibration',
     'binary_id(=af-contracts) & test(perf_)'),
    ('calibration', 'af-runtime/perf-calibration',
     'binary_id(=af-runtime::perf_probe) & test(calibration_build)'),
)
# What each feature variant's fixed selector reaches: (binary, test name substring). The
# Makefile's perf-feature-tests runs the same selectors through cargo test.
FEATURE_SELECTORS = {'trace': ('af-contracts', 'perf_'),
                     'calibration': ('af-runtime::perf_probe', 'calibration_build')}
FILTER_OPTIONS = ('-E', '--filterset', '--filter-expr')
NESTED_FIXTURES_DIR = 'nested-fixtures'
DIAGNOSTICS_DIR = 'diagnostics'
FIRST_FAILURE_DIAGNOSTICS_DIR = Path(DIAGNOSTICS_DIR) / 'first-failure'
ISOLATED_JUNIT_SUBDIRS = frozenset({NESTED_FIXTURES_DIR, DIAGNOSTICS_DIR})
JUNIT_SIDECAR_SCHEMA = 'af.junit-sidecar/1'
JUNIT_SIDECAR_FILENAME = 'junit-manifest.json'
OUTER_GATE_SCRUB_ENV = (
    'AF_GATE_NEXTEST_TARGET',
    'AF_GATE_NEXTEST_RUN',
    'AF_GATE_DIAGNOSTICS_DIR',
    'AF_FOCUSED_TEST_EVIDENCE',
    'AF_GATE_TEST_REPORT',
    'AF_CHECK_REPORT',
    'GITHUB_STEP_SUMMARY',
)
# `call()` wraps `scripts/ci-step.py`, which reads `AF_CHECK_REPORT`,
# `AF_FOCUSED_TEST_EVIDENCE`, and `GITHUB_STEP_SUMMARY` for the outer step record;
# `scripts/test-class-python.py` scrubs all of `OUTER_GATE_SCRUB_ENV` before loading
# or executing the Python test script itself.
PYTHON_CALL_SCRUB_ENV = (
    'AF_GATE_NEXTEST_TARGET',
    'AF_GATE_NEXTEST_RUN',
    'AF_GATE_DIAGNOSTICS_DIR',
    'AF_GATE_TEST_REPORT',
)


def read(path):
    return json.loads(Path(path).read_text())


def write(path, value):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + '\n')


def catalog(root=None, *, projected=None):
    groups = ('binaries', 'modules', 'overrides', 'scripts', 'utilities',
              'always_on_scripts', 'exact', 'ignored', 'hosted_checks')
    records = devrec_records.project(root or CATALOG_ROOT) if projected is None else projected
    unknown = {family for family in records if family.startswith('tests-')} - {'tests-' + group for group in groups}
    if unknown:
        raise ValueError(f'unknown test catalog record families: {sorted(unknown)}')
    value = {'schema': 'af.test-catalog/1'}
    for group in groups:
        entries = devrec_records.bodies(records, 'tests-' + group)
        if group in ('utilities', 'always_on_scripts'):
            if any(type(order) is not int or order < 0 for order in entries.values()):
                raise ValueError(f'invalid {group} test catalog order')
            entries = sorted(entries, key=lambda key: (entries[key], key))
        else:
            allowed = IGNORED_REASONS if group == 'ignored' else CLASSES
            if any(classification not in allowed for classification in entries.values()):
                raise ValueError(f'unknown {group} class or reason in test catalog')
        if group in ('modules', 'overrides'):
            nested = {}
            for key, classification in sorted(entries.items()):
                binary, _, selector = key.partition(' ')
                if not binary or not selector or ' ' in selector:
                    raise ValueError(f'invalid {group} test catalog selector: {key!r}')
                nested.setdefault(binary, {})[selector] = classification
            entries = nested
        value[group] = entries
    return value


def catalog_bytes(root=None, *, projected=None):
    if projected is not None:
        return devrec_records.json_bytes(catalog(root, projected=projected))
    return devrec_records.json_bytes(catalog(root) if root is not None else catalog())


def quarantine_today():
    """Today's date for the expiry guard; AF_TEST_QUARANTINE_TODAY (YYYY-MM-DD) replaces the clock."""
    value = os.getenv('AF_TEST_QUARANTINE_TODAY')
    if value is None:
        return dt.date.today()
    try:
        if re.fullmatch(r'\d{4}-\d{2}-\d{2}', value):
            return dt.date.fromisoformat(value)
    except ValueError:
        pass
    raise ValueError(f'AF_TEST_QUARANTINE_TODAY={value!r} is not a YYYY-MM-DD date')


def quarantine(cat=None, today=None, value=None, *, allow_expired=False):
    """Validate the quarantine file and return its tests: identity -> entry.

    Every refusal names the entry and the fix. The inventory guard runs in partition.
    Only confirm/apply recovery inputs may allow expiry; resulting catalogs stay strict."""
    cat = cat or catalog()
    today = today or quarantine_today()
    if value is None:
        value = read(QUARANTINE)
    where = '.config/test-quarantine.json'
    if (not isinstance(value, dict) or set(value) != {'schema', 'tests'}
            or value['schema'] != 'af.test-quarantine/1' or not isinstance(value['tests'], dict)):
        raise ValueError(f'{where}: unsupported test quarantine; fix: write '
                         '{"schema": "af.test-quarantine/1", "tests": {...}}')
    tests = value['tests']
    if len(tests) > QUARANTINE_LIMIT:
        raise ValueError(f'{where}: {len(tests)} entries, at most {QUARANTINE_LIMIT}: {sorted(tests)}; '
                         'fix: fix and remove a quarantined test before adding another')

    def date(identity, entry, field):
        text = entry.get(field)
        try:
            if isinstance(text, str) and re.fullmatch(r'\d{4}-\d{2}-\d{2}', text):
                return dt.date.fromisoformat(text)
        except ValueError:
            pass
        raise ValueError(f'{where}: {identity}: `{field}` {text!r} is not a YYYY-MM-DD date; '
                         'fix: write an ISO date')

    for identity, entry in tests.items():
        def refuse(problem, fix):
            raise ValueError(f'{where}: {identity}: {problem}; fix: {fix}')
        if not re.fullmatch(r'[A-Za-z0-9_:./-]+ [A-Za-z0-9_:]+', identity):
            refuse('not a `<binary_id> <test name>` nextest identity',
                   'name the test the way the DevRec tests-exact records does')
        binary, name = identity.split(' ')
        for label, (selected, pattern) in FEATURE_SELECTORS.items():
            if binary == selected and pattern in name:
                refuse(f'the {label} feature build\'s fixed selector `{selected}` `{pattern}` runs it, and '
                       'quarantine covers the default-feature inventory only',
                       'fix the test, or exclude it from its feature selector by hand')
        if not isinstance(entry, dict):
            refuse('entry is not an object', 'write state, since, expires, evidence and optional issue')
        unknown = sorted(set(entry) - {'state', 'since', 'expires', 'evidence', 'issue'})
        if unknown:
            refuse(f'unknown field {unknown}', 'keep only state, since, expires, evidence and issue')
        missing = sorted({'state', 'since', 'expires', 'evidence'} - set(entry))
        if missing:
            refuse(f'missing field {missing}', 'write state, since, expires and evidence')
        if entry['state'] not in ('quarantined', 'flaky'):
            refuse(f'state {entry["state"]!r} is neither quarantined nor flaky',
                   'write "quarantined" or "flaky"')
        since, expires = date(identity, entry, 'since'), date(identity, entry, 'expires')
        # A difference, not `since + 14 days`: that sum overflows near 9999-12-31.
        if not dt.timedelta(0) < expires - since <= dt.timedelta(days=QUARANTINE_DAYS):
            refuse(f'expires {expires} is not after since {since} and at most {QUARANTINE_DAYS} days after it',
                   f'set expires within {QUARANTINE_DAYS} days after since')
        evidence = entry['evidence']
        if (not isinstance(evidence, list) or not evidence
                or not all(isinstance(t, str) and re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_-]{0,127}', t)
                           for t in evidence)):
            refuse('evidence is not a non-empty list of af Task IDs',
                   'list the Tasks whose structured check reports show the test flaky')
        if 'issue' in entry and (type(entry['issue']) is not int or entry['issue'] < 1):
            refuse(f'issue {entry["issue"]!r} is not a positive integer', 'write the GitHub issue number')
        if expires < today and not allow_expired:
            refuse(f'expired on {expires} (today is {today})',
                   'fix the test and remove the entry, or confirm it again and renew since and expires')
        if identity in cat['ignored']:
            refuse('an #[ignore] test cannot be quarantined', 'remove the entry')
    return tests


def quarantine_exclusion(held):
    """The nextest filter that leaves every quarantined identity out, or None when none is held."""
    if not held:
        return None
    clauses = [f'(binary_id(={binary}) & test(={name}))'
               for binary, name in sorted(identity.split(' ') for identity in held)]
    return 'not (' + ' | '.join(clauses) + ')'


def strict_flakes_enabled(plan, *, strict_flakes=False):
    """Return True when strict flake enforcement applies to `plan`."""
    return bool(strict_flakes) or plan['context'] in STRICT_FLAKE_CONTEXTS


def is_stable_version(version):
    """Return True for a non-RC semantic release version (`X.Y.Z`)."""
    return isinstance(version, str) and bool(re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+', version))


def quarantine_disallowed(plan):
    """Return True when channel policy forbids omitting active quarantined tests.

    Stable releases (including Stable release PRs and tagged releases) and full
    release-channel / merge-group runs must not omit quarantined tests.
    """
    context = plan['context']
    if context not in STRICT_FLAKE_CONTEXTS:
        return False
    if plan['profile'] == 'full':
        return True
    return is_stable_version(plan.get('version'))


def check_channel_quarantine(plan, held=None, cat=None):
    """Enforce channel quarantine policy before partitioning, execution, or aggregation."""
    held = quarantine(cat) if held is None else held
    if held and quarantine_disallowed(plan):
        raise ValueError(
            f'.config/test-quarantine.json: active quarantined tests {sorted(held)} '
            f'are disallowed for {plan["context"]} ({plan["profile"]}); '
            'fix: fix and remove quarantined entries before a Stable or full release')
    return held


def gate_arguments(arguments, held, *, strict_flakes=False, offline=False, diagnostics_dir=None):
    """nextest-gate.py's arguments for the full gate's unplanned run (`make test`): the caller's,
    plus strict/offline/diagnostics options and the quarantine exclusion when an entry is held,
    so an empty file with default options changes nothing."""
    if any(a in FILTER_OPTIONS or a.startswith(tuple(o + '=' for o in FILTER_OPTIONS)) for a in arguments):
        raise ValueError('nextest-gate: the quarantine exclusion is this run\'s only filter; fix: run '
                         'scripts/nextest-gate.py with an explicit filter instead (make test-repeat)')
    prefix = []
    if diagnostics_dir is not None and '--diagnostics-dir' not in arguments and not any(
            a.startswith('--diagnostics-dir=') for a in arguments):
        prefix.extend(['--diagnostics-dir', str(diagnostics_dir)])
    if strict_flakes and '--strict-flakes' not in arguments:
        prefix.append('--strict-flakes')
    if offline and '--offline' not in arguments:
        prefix.append('--offline')
    exclusion = quarantine_exclusion(held)
    return [*prefix, *arguments, '-E', exclusion] if exclusion else [*prefix, *arguments]


def schema_documents():
    """Infrastructure contracts; generated JSON Schema parity is checked even on fast plans."""
    def obj(properties, required=None):
        return {'type': 'object', 'additionalProperties': False,
                'properties': properties, 'required': list(properties) if required is None else required}

    def mapping(value):
        return {'type': 'object', 'additionalProperties': value}

    text = {'type': 'string'}
    nullable = {'type': ['string', 'null']}
    kind = {'enum': list(CLASSES)}
    names = {'type': 'array', 'items': text, 'uniqueItems': True}
    primary = mapping(kind)
    cat = obj({'schema': {'const': 'af.test-catalog/1'}, 'binaries': primary,
               'modules': mapping(primary), 'overrides': mapping(primary), 'scripts': primary,
               'utilities': names, 'always_on_scripts': names, 'exact': primary, 'hosted_checks': primary,
               'ignored': mapping({'enum': list(IGNORED_REASONS)})})
    plan = obj({'schema': {'const': SCHEMA}, 'profile': {'enum': ['full', 'fast', 'custom']},
                'context': {'enum': list(CONTEXTS)}, 'sha': nullable, 'version': nullable,
                'labels': names, 'selected': {'type': 'array', 'items': kind,
                                             'minItems': 1, 'uniqueItems': True},
                'catalog_sha256': {'type': 'string', 'pattern': '^[a-f0-9]{64}$'},
                'classes': obj({c: obj({'selected': {'type': 'boolean'}, 'reason': text,
                                       'state': {'enum': ['SELECTED', 'NOT RUN']}}) for c in CLASSES})})
    release_plan_doc = obj({**plan['properties'], 'context': {'enum': ['release', 'release_pr']}})
    binding = obj({'schema': {'const': BINDING}, 'sha': text, 'version': text,
                   'source_pr': {'anyOf': [{'type': 'null'}, obj({'repository': text,
                       'number': {'type': 'integer', 'minimum': 1}, 'merge_commit_sha': text,
                       'base': text, 'head': text, 'merged_at': text})]}, 'plan': release_plan_doc})
    receipt_kind = {'enum': list(RECEIPT_KINDS)}
    hex64 = {'type': 'string', 'pattern': '^[a-f0-9]{64}$'}
    sha_or_null = {'anyOf': [{'type': 'string', 'pattern': '^[a-f0-9]{40,64}$'}, {'type': 'null'}]}
    digest_or_null = {'anyOf': [{'type': 'string', 'pattern': '^sha256:[a-f0-9]{64}$'}, {'type': 'null'}]}
    positive = {'type': 'integer', 'minimum': 1}
    pos_or_null = {'anyOf': [positive, {'type': 'null'}]}
    receipt = obj({
        'schema': {'const': RECEIPT},
        'plan': plan,
        'plan_sha256': hex64,
        'platform': {'type': 'string', 'pattern': '^[A-Za-z0-9._-]+$'},
        'kind': receipt_kind,
        'class': {'anyOf': [kind, {'type': 'null'}]},
        'shard_id': {'type': 'string', 'pattern': '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$'},
        'run_id': pos_or_null,
        'run_attempt': pos_or_null,
        'job_id': pos_or_null,
        'job_name': nullable,
        'candidate_sha': sha_or_null,
        'workflow_ref_sha': sha_or_null,
        'harness_digest': digest_or_null,
        'artifact_digest': digest_or_null,
        'status': {'const': 'success'},
    })
    day = {'type': 'string', 'pattern': r'^\d{4}-\d{2}-\d{2}$'}
    held = obj({'state': {'enum': ['quarantined', 'flaky']}, 'since': day, 'expires': day,
                'evidence': {'type': 'array', 'minItems': 1, 'items': {
                    'type': 'string', 'pattern': '^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$'}},
                'issue': {'type': 'integer', 'minimum': 1}}, ['state', 'since', 'expires', 'evidence'])
    quarantined = obj({'schema': {'const': 'af.test-quarantine/1'},
                       'tests': {'type': 'object', 'maxProperties': QUARANTINE_LIMIT,
                                 'propertyNames': {'pattern': '^[A-Za-z0-9_:./-]+ [A-Za-z0-9_:]+$'},
                                 'additionalProperties': held}})
    # scripts/test-quarantine.py confirm writes it and its apply reads it.
    count = {'type': 'integer', 'minimum': 0}
    result = obj({'failures': count, 'failed_runs': {'type': 'array', 'items': positive, 'uniqueItems': True},
                  'classification': {'enum': ['flaky', 'always_fails', 'clean']},
                  'first_failure': {'anyOf': [{'type': 'null'}, obj({
                      'run': positive, 'output': text, 'truncated': {'type': 'boolean'}})]}})
    confirmed = obj({'schema': {'const': 'af.test-quarantine-confirm/1'}, 'commit': text, 'today': day,
                     'host': obj({'system': text, 'machine': text, 'cpus': positive,
                                  'test_threads': positive}),
                     'load': obj({'selection': {'enum': ['functional', 'none']}, 'runs': count}),
                     'runs': positive,
                     'tests': {'type': 'object', 'minProperties': 1, 'maxProperties': QUARANTINE_LIMIT,
                               'propertyNames': {'pattern': '^[A-Za-z0-9_:./-]+ [A-Za-z0-9_:]+$'},
                               'additionalProperties': result}})
    gate_cfg = obj({'schema': {'const': TASK_GATE_SCHEMA},
                    'labels': {'type': 'array', 'items': {'enum': sorted(KNOWN_LABELS)},
                               'minItems': 1, 'uniqueItems': True},
                    'exclude_release_steps': {'type': 'array', 'uniqueItems': True,
                                              'items': {'type': 'string',
                                                        'pattern': '^[a-z0-9]+(?:-[a-z0-9]+)*$'}}})
    sha256_hex = {'type': 'string', 'pattern': '^[a-f0-9]{64}$'}
    nonempty = {'type': 'string', 'minLength': 1}
    test_pair = {'type': 'array', 'items': nonempty, 'minItems': 2, 'maxItems': 2}
    durations_cfg = obj({
        'schema': {'const': DURATIONS_SCHEMA},
        'default_seconds': {'type': 'number', 'exclusiveMinimum': 0},
        'durations': {
            'type': 'object',
            'patternProperties': {'^[A-Za-z0-9_:./-]+ [A-Za-z0-9_:]+$': {'type': 'number', 'minimum': 0}},
            'additionalProperties': False,
        },
    })
    file_digest = obj({'path': nonempty, 'sha256': sha256_hex})
    feature_archive = obj({'features': nonempty, 'archive': file_digest, 'inventory': file_digest})
    archive_manifest = obj({
        'schema': {'const': ARCHIVE_MANIFEST_SCHEMA},
        'platform': nonempty,
        'plan_sha256': sha256_hex,
        'rustc_version': nonempty,
        'archive': file_digest,
        'af_binary': file_digest,
        'inventory': file_digest,
        'feature_archives': mapping(feature_archive),
    })
    shard_entry = obj({
        'class': kind,
        'shard_id': count,
        'shard_count': positive,
        'tests': {'type': 'array', 'items': test_pair},
        'python_scripts': names,
        'feature_variants': names,
        'estimated_seconds': {'type': 'number', 'minimum': 0},
        'manifest_sha256': sha256_hex,
    })
    class_shards = obj({
        'shard_count': positive,
        'expected_test_count': positive,
        'shards': {'type': 'array', 'minItems': 1, 'items': shard_entry},
    })
    matrix_row = obj({
        'os': nonempty,
        'platform': nonempty,
        'class': kind,
        'shard_id': count,
        'shard_count': positive,
    })
    shard_plan = obj({
        'schema': {'const': SHARD_PLAN_SCHEMA},
        'platform': nonempty,
        'plan': plan,
        'plan_sha256': sha256_hex,
        'archive_manifest_sha256': sha256_hex,
        'inventory_sha256': sha256_hex,
        'durations_sha256': sha256_hex,
        'af_binary_sha256': sha256_hex,
        'classes': {
            'type': 'object',
            'minProperties': 1,
            'properties': {c: class_shards for c in CLASSES},
            'additionalProperties': False,
        },
        'matrix': obj({'include': {'type': 'array', 'items': matrix_row}}),
    })
    shard_receipt = obj({
        'schema': {'const': SHARD_RECEIPT_SCHEMA},
        'plan': plan,
        'platform': nonempty,
        'class': kind,
        'shard_id': count,
        'shard_count': positive,
        'shard_plan_sha256': sha256_hex,
        'manifest_sha256': sha256_hex,
        'executable_sha256': sha256_hex,
        'observed_tests': {'type': 'array', 'items': test_pair},
        'feature_variants': mapping({'type': 'array', 'items': test_pair}),
        'status': {'const': 'success'},
    })
    return {f'{name}-v{version}.json': {'$schema': 'https://json-schema.org/draft/2020-12/schema',
                                      '$id': f'urn:af:schema:{name}:{version}', **document}
            for name, version, document in [('task-gate', 1, gate_cfg),
                                            ('test-class-catalog', 1, cat), ('test-class-plan', 4, plan),
                                            ('release-test-binding', 4, binding),
                                            ('test-class-receipt', 4, receipt),
                                            ('test-durations', 1, durations_cfg),
                                            ('test-archive-manifest', 1, archive_manifest),
                                            ('test-shard-plan', 1, shard_plan),
                                            ('test-shard-receipt', 1, shard_receipt),
                                            ('test-quarantine', 1, quarantined),
                                            ('test-quarantine-confirm', 1, confirmed)]}


def schema_parity(rewrite=False):
    for name, document in schema_documents().items():
        path = ROOT / 'schemas' / name
        rendered = json.dumps(document, indent=2, sort_keys=True) + '\n'
        if rewrite:
            path.write_text(rendered)
        elif path.read_text() != rendered:
            raise ValueError(f'{path}: schema parity drift')


def resolve(labels=(), context='local', sha=None, version=None):
    """Positive labels replace defaults; negatives subtract. Contradictions never win."""
    if context not in CONTEXTS:
        raise ValueError('unknown selection context')
    if not isinstance(labels, (list, tuple)) or not all(isinstance(x, str) for x in labels):
        raise ValueError('labels must be strings')
    if any(value is not None and not isinstance(value, str) for value in (sha, version)):
        raise ValueError('SHA/version must be strings or null')
    labels = sorted(set(labels))
    for label in labels:
        if label.startswith(('test:', 'no-', 'release:')) and label not in KNOWN_LABELS:
            raise ValueError(f'unknown reserved class label: {label!r}')
    positive = {c for c in CLASSES if f'test:{c}' in labels}
    negative = {c for c in CLASSES if f'no-{c}' in labels}
    if positive & negative:
        raise ValueError('contradictory class labels')
    fast, full = 'release:fast' in labels, 'release:full' in labels
    if fast and full:
        raise ValueError('contradictory release profiles')
    if full and (negative or (positive and positive != set(CLASSES))):
        raise ValueError('release:full refuses exclusions or a partial allowlist')
    defaults = FAST if context in ('pr', 'gate', 'release_pr', 'merge_group', 'tagged_release_pr') else list(CLASSES)
    if fast:
        defaults = FAST
    selection = set(CLASSES) if full else (positive or set(defaults)) - negative
    e2e_reason = None
    if context in TAGGED_CONTEXT.values():
        match = re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?', version or '')
        if not match:
            raise ValueError('tagged release requires a stable or RC version')
        if match[1]:
            selection.discard('e2e')
            e2e_reason = 'release candidate tag excludes e2e and its Linux container probes'
        else:
            selection.add('e2e')
            e2e_reason = 'stable release tag requires e2e on Linux and macOS and Linux container probes'
    selected = [c for c in CLASSES if c in selection]
    profile = 'full' if selected == list(CLASSES) else 'fast' if selected == FAST else 'custom'
    if not selected:
        raise ValueError('empty test selection')
    return {'schema': SCHEMA, 'profile': profile, 'context': context, 'sha': sha,
            'version': version, 'labels': labels, 'selected': selected,
            'catalog_sha256': hashlib.sha256(catalog_bytes()).hexdigest(),
            'classes': {c: {'selected': c in selected,
                            'reason': e2e_reason if c == 'e2e' and e2e_reason else
                            'release:full' if full else
                            'explicit exclusion' if c in negative else
                            'explicit allowlist' if positive and c in positive else
                            'outside explicit allowlist' if positive else
                            'profile default' if c in selected else 'outside profile default',
                            'state': 'SELECTED' if c in selected else 'NOT RUN'} for c in CLASSES}}


def validate_plan(plan):
    if plan.get('schema') != SCHEMA:
        raise ValueError('unsupported test plan')
    expected = resolve(plan['labels'], plan['context'], plan['sha'], plan['version'])
    if plan != expected:
        raise ValueError('test plan differs from resolver/catalog')
    return plan


def event_labels(event):
    if 'pull_request' in event:
        return [item['name'] for item in event['pull_request']['labels']]
    if 'merge_group' in event:
        return []
    raise KeyError('pull_request')


def event_context(event):
    if 'pull_request' not in event and 'merge_group' in event:
        return 'merge_group'
    pr = event['pull_request']
    if pr.get('base', {}).get('ref', '').startswith('af-gate/'):
        return 'gate'
    return 'release_pr' if pr.get('head', {}).get('ref', '').startswith('release/v') else 'pr'


def check_release_pr(event):
    if 'pull_request' not in event:
        return
    branch = event['pull_request'].get('head', {}).get('ref', '')
    if not branch.startswith('release/v'):
        return
    version = branch[len('release/v'):]
    manifest = re.search(r'^version = "([^"]+)"$', (ROOT / 'Cargo.toml').read_text(), re.M)
    if manifest is None or manifest.group(1) != version:
        raise ValueError('release PR branch/version mismatch')


def release_plan(annotation, sha, version):
    # A lightweight/manual tag or unrelated annotation carries no fast authority.
    if 'af.release-tests/' not in annotation:
        return resolve([], TAGGED_CONTEXT['release'], sha, version)
    try:
        binding = json.loads(annotation.strip())
    except json.JSONDecodeError as error:
        raise ValueError('malformed release selection annotation') from error
    if set(binding) != {'schema', 'sha', 'version', 'source_pr', 'plan'} or binding['schema'] != BINDING:
        raise ValueError('invalid release selection annotation')
    if binding['sha'] != sha or binding['version'] != version:
        raise ValueError('release selection SHA/version mismatch')
    validate_source_pr(binding['source_pr'], sha, version)
    plan = validate_plan(binding['plan'])
    context = 'release_pr' if binding['source_pr'] is not None else 'release'
    if plan['context'] != context or plan['sha'] != sha or plan['version'] != version:
        raise ValueError('release plan binding mismatch')
    if binding['source_pr'] is None and plan != resolve([], 'release', sha, version):
        raise ValueError('release labels require exact merged PR provenance')
    return resolve(plan['labels'], TAGGED_CONTEXT[context], sha, version)


def validate_source_pr(source, sha, version):
    if source is None:
        return
    fields = {'repository', 'number', 'merge_commit_sha', 'base', 'head', 'merged_at'}
    if not isinstance(source, dict) or set(source) != fields:
        raise ValueError('invalid release PR provenance')
    if (not isinstance(source['repository'], str)
            or not re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', source['repository'])
            or type(source['number']) is not int or source['number'] < 1
            or source['merge_commit_sha'] != sha or source['base'] != 'main'
            or source['head'] != 'release/v' + version
            or not isinstance(source['merged_at'], str) or not source['merged_at']):
        raise ValueError('release PR provenance does not match SHA/version/main')


def _is_git_sha(value):
    return isinstance(value, str) and bool(re.fullmatch(r'[0-9a-f]{40}', value))


def _is_digest(value):
    return isinstance(value, str) and bool(re.fullmatch(r'(?:sha256:)?[0-9a-f]{64}', value))


def _selection_labels(labels):
    return sorted({label for label in labels if label.startswith(('release:', 'test:', 'no-'))})


def release_channel(version):
    match = re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?', version or '')
    if not match:
        raise ValueError(f'invalid release version: {version!r}')
    return 'rc' if match[1] else 'stable'


def build_qualification_identity(*, repository, version, commit_sha, tree_sha,
                                 commit_identities, candidate_context, labels,
                                 pr_numbers, merge_group_members=(),
                                 harness_digest, devrec_digest, verified_matrix,
                                 required_targets, catalog_sha256=None):
    """Build a canonical af.release-qualification-identity/1 object."""
    channel = release_channel(version)
    normalized_labels = sorted(set(labels))
    candidate_plan = resolve(normalized_labels, candidate_context, commit_sha, version)
    identities = {field: commit_identities.get(field) for field in COMMIT_IDENTITY_FIELDS}
    normalized_matrix = {
        platform: sorted(set(classes))
        for platform, classes in sorted(verified_matrix.items())
    }
    normalized_members = []
    for member in merge_group_members:
        normalized_members.append({
            'number': member['number'],
            'head_sha': member['head_sha'],
            'head_ref': member['head_ref'],
            'base_ref': member['base_ref'],
            'labels': sorted(set(member.get('labels', ()))),
        })
    normalized_members.sort(key=lambda item: item['number'])
    identity = {
        'schema': QUALIFICATION_IDENTITY_SCHEMA,
        'repository': repository,
        'version': version,
        'channel': channel,
        'commit_sha': commit_sha,
        'tree_sha': tree_sha,
        'commit_identities': identities,
        'candidate_context': candidate_context,
        'release_profile': candidate_plan['profile'],
        'labels': normalized_labels,
        'pr_numbers': sorted(set(pr_numbers)),
        'merge_group_members': normalized_members,
        'catalog_sha256': catalog_sha256 or candidate_plan['catalog_sha256'],
        'harness_digest': harness_digest,
        'devrec_digest': devrec_digest,
        'verified_matrix': normalized_matrix,
        'required_targets': sorted(set(required_targets)),
    }
    return validate_qualification_identity(identity)


def validate_qualification_identity(identity):
    """Validate an af.release-qualification-identity/1 document; fail closed on drift."""
    required = {
        'schema', 'repository', 'version', 'channel', 'commit_sha', 'tree_sha',
        'commit_identities', 'candidate_context', 'release_profile', 'labels',
        'pr_numbers', 'merge_group_members', 'catalog_sha256', 'harness_digest',
        'devrec_digest', 'verified_matrix', 'required_targets',
    }
    if not isinstance(identity, dict) or set(identity) != required:
        raise ValueError('invalid af.release-qualification-identity/1 shape')
    if identity['schema'] != QUALIFICATION_IDENTITY_SCHEMA:
        raise ValueError('unsupported qualification identity schema')
    if (not isinstance(identity['repository'], str)
            or not re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', identity['repository'])):
        raise ValueError('invalid qualification repository')
    expected_channel = release_channel(identity['version'])
    if identity['channel'] != expected_channel:
        raise ValueError('qualification channel disagrees with version')
    if not _is_git_sha(identity['commit_sha']) or not _is_git_sha(identity['tree_sha']):
        raise ValueError('qualification commit_sha and tree_sha must be 40-hex SHAs')
    identities = identity['commit_identities']
    if not isinstance(identities, dict) or set(identities) != set(COMMIT_IDENTITY_FIELDS):
        raise ValueError('invalid qualification commit_identities')
    for field, value in identities.items():
        if value is not None and not _is_git_sha(value):
            raise ValueError(f'invalid commit identity {field}')
    if (identities['synthetic_merge_sha'] is not None
            and identities['synthetic_merge_sha'] == identity['commit_sha']):
        raise ValueError('synthetic_merge_sha can never be promoted as candidate commit_sha')
    if identity['candidate_context'] not in CANDIDATE_QUALIFICATION_CONTEXTS:
        raise ValueError('qualification candidate_context must be release_pr or merge_group')
    if identity['release_profile'] not in ('fast', 'full', 'custom'):
        raise ValueError('invalid qualification release_profile')
    labels = identity['labels']
    if (not isinstance(labels, list) or not all(isinstance(x, str) for x in labels)
            or labels != sorted(set(labels))):
        raise ValueError('qualification labels must be a sorted unique string list')
    pr_numbers = identity['pr_numbers']
    if (not isinstance(pr_numbers, list) or not pr_numbers
            or not all(type(n) is int and n >= 1 for n in pr_numbers)
            or pr_numbers != sorted(set(pr_numbers))):
        raise ValueError('qualification pr_numbers must be a non-empty sorted unique positive integer list')
    members = identity['merge_group_members']
    if not isinstance(members, list):
        raise ValueError('qualification merge_group_members must be a list')
    member_fields = {'number', 'head_sha', 'head_ref', 'base_ref', 'labels'}
    seen_members = []
    for member in members:
        if not isinstance(member, dict) or set(member) != member_fields:
            raise ValueError('invalid merge_group_members entry')
        if (type(member['number']) is not int or member['number'] < 1
                or not _is_git_sha(member['head_sha'])
                or not isinstance(member['head_ref'], str) or not member['head_ref']
                or not isinstance(member['base_ref'], str) or not member['base_ref']
                or not isinstance(member['labels'], list)
                or not all(isinstance(x, str) for x in member['labels'])
                or member['labels'] != sorted(set(member['labels']))):
            raise ValueError('invalid merge_group_members field values')
        seen_members.append(member['number'])
    if seen_members != sorted(set(seen_members)):
        raise ValueError('merge_group_members must be sorted and unique by PR number')
    if not isinstance(identity['catalog_sha256'], str) or not re.fullmatch(r'[0-9a-f]{64}', identity['catalog_sha256']):
        raise ValueError('invalid qualification catalog_sha256')
    if not _is_digest(identity['harness_digest']) or not _is_digest(identity['devrec_digest']):
        raise ValueError('invalid qualification harness_digest or devrec_digest')
    matrix = identity['verified_matrix']
    if not isinstance(matrix, dict) or not matrix:
        raise ValueError('qualification verified_matrix must be a non-empty mapping')
    for platform, classes in matrix.items():
        if (not isinstance(platform, str) or not platform
                or not isinstance(classes, list) or not classes
                or classes != sorted(set(classes))
                or any(c not in CLASSES for c in classes)):
            raise ValueError(f'invalid verified_matrix entry for platform {platform!r}')
    targets = identity['required_targets']
    if (not isinstance(targets, list) or not targets
            or not all(isinstance(t, str) and t for t in targets)
            or targets != sorted(set(targets))):
        raise ValueError('qualification required_targets must be a non-empty sorted unique list')
    return identity


def qualification_identity_digest(identity):
    validated = validate_qualification_identity(identity)
    canonical = json.dumps(validated, sort_keys=True, separators=(',', ':')).encode('utf-8')
    return 'sha256:' + hashlib.sha256(canonical).hexdigest()


def verify_candidate_to_tag_transition(candidate_attestation, remote_tag_binding,
                                       final_tagged_plan, *,
                                       expected_tree_sha=None,
                                       expected_harness_digest=None,
                                       expected_devrec_digest=None,
                                       expected_targets=None,
                                       required_platforms=REQUIRED_RELEASE_PLATFORMS):
    """Verify that pre-merge candidate qualification evidence safely covers an exact remote tag.

    Returns a structured verdict dict with `reuse_attested` (bool), `reasons` (list[str]),
    and `checks` (dict). Never silently equates differing contexts; fails closed on any gap.
    """
    reasons = []
    checks = {}

    def fail(code, detail):
        reasons.append(f'{code}: {detail}')
        return {
            'schema': 'af.release-transition-verdict/1',
            'reuse_attested': False,
            'reasons': reasons,
            'checks': checks,
            'qualification_digest': None,
        }

    # 1. Validate authoritative final_tagged_plan
    try:
        validate_plan(final_tagged_plan)
    except (ValueError, KeyError, TypeError) as error:
        return fail('invalid_final_tagged_plan', str(error))
    if final_tagged_plan['context'] not in TAGGED_CONTEXT.values():
        return fail('non_tagged_final_plan', f"expected tagged context, got {final_tagged_plan['context']!r}")
    checks['final_tagged_plan_valid'] = True

    # 2. Extract and validate candidate qualification identity
    if not isinstance(candidate_attestation, dict):
        return fail('invalid_candidate_attestation', 'candidate attestation must be a JSON object')
    if candidate_attestation.get('schema') == QUALIFICATION_IDENTITY_SCHEMA:
        qid = candidate_attestation
    else:
        qid = candidate_attestation.get('qualification_identity')
    try:
        qid = validate_qualification_identity(qid)
    except (ValueError, KeyError, TypeError) as error:
        return fail('invalid_qualification_identity', str(error))
    # Cross-check top-level attestation envelope fields if present
    if candidate_attestation is not qid:
        for field in ('repository', 'commit_sha', 'tree_sha', 'harness_digest', 'devrec_digest'):
            if field in candidate_attestation and candidate_attestation[field] != qid[field]:
                return fail('attestation_envelope_mismatch', f'envelope {field} differs from qualification_identity')
        if ('qualification_digest' in candidate_attestation
                and candidate_attestation['qualification_digest'] != qualification_identity_digest(qid)):
            return fail('qualification_digest_mismatch', 'envelope qualification_digest does not match canonical identity')
    checks['qualification_identity_valid'] = True

    # 3. Validate remote_tag_binding structure and 5 commit identities
    if not isinstance(remote_tag_binding, dict):
        return fail('invalid_remote_tag_binding', 'remote_tag_binding must be an object')
    tag = remote_tag_binding.get('tag')
    version = remote_tag_binding.get('version')
    peeled_tag_sha = remote_tag_binding.get('peeled_tag_sha')
    landed_sha = remote_tag_binding.get('landed_sha')
    binding_tree_sha = remote_tag_binding.get('tree_sha')
    binding_harness = remote_tag_binding.get('harness_digest')
    binding_devrec = remote_tag_binding.get('devrec_digest')
    binding_targets = remote_tag_binding.get('required_targets')
    source_pr = remote_tag_binding.get('source_pr')
    binding_labels = remote_tag_binding.get('labels')

    if not version or tag != 'v' + version:
        return fail('tag_version_mismatch', f'tag {tag!r} does not match version {version!r}')
    if not (_is_git_sha(peeled_tag_sha) and _is_git_sha(landed_sha) and _is_git_sha(binding_tree_sha)):
        return fail('invalid_tag_commit_identities', 'peeled_tag_sha, landed_sha, and tree_sha must be 40-hex SHAs')

    # Never promote a synthetic PR merge commit
    if (qid['commit_identities']['synthetic_merge_sha'] is not None
            and qid['commit_identities']['synthetic_merge_sha'] in (peeled_tag_sha, landed_sha, qid['commit_sha'])):
        return fail('synthetic_merge_forbidden', 'synthetic PR merge SHA cannot be promoted')

    # Exact SHA preservation: peeled_tag_sha == landed_sha == candidate commit_sha == final plan sha
    if not (peeled_tag_sha == landed_sha == qid['commit_sha'] == final_tagged_plan['sha']):
        return fail(
            'commit_sha_mismatch',
            f"exact SHA mismatch: peeled={peeled_tag_sha}, landed={landed_sha}, "
            f"attested={qid['commit_sha']}, plan={final_tagged_plan['sha']}",
        )
    checks['exact_sha_match'] = True

    # Exact tree, version, channel, catalog, harness, devrec, and target policy
    if binding_tree_sha != qid['tree_sha'] or (expected_tree_sha is not None and binding_tree_sha != expected_tree_sha):
        return fail('tree_sha_mismatch', 'tree_sha differs between candidate attestation and remote tag')
    if version != qid['version'] or version != final_tagged_plan['version']:
        return fail('version_mismatch', 'version differs across attestation, tag binding, and plan')
    if release_channel(version) != qid['channel']:
        return fail('channel_mismatch', 'channel differs between tag version and candidate attestation')
    if qid['catalog_sha256'] != final_tagged_plan['catalog_sha256']:
        return fail('catalog_digest_mismatch', 'test catalog digest changed since candidate validation')
    if not _is_digest(binding_harness) or binding_harness != qid['harness_digest']:
        return fail('harness_digest_mismatch', 'harness_digest differs between candidate and tag')
    if expected_harness_digest is not None and binding_harness != expected_harness_digest:
        return fail('harness_digest_mismatch', 'harness_digest differs from expected trusted harness')
    if not _is_digest(binding_devrec) or binding_devrec != qid['devrec_digest']:
        return fail('devrec_digest_mismatch', 'devrec_digest differs between candidate and tag')
    if expected_devrec_digest is not None and binding_devrec != expected_devrec_digest:
        return fail('devrec_digest_mismatch', 'devrec_digest differs from expected trusted DevRec policy')
    if (not isinstance(binding_targets, list)
            or sorted(set(binding_targets)) != qid['required_targets']
            or (expected_targets is not None and sorted(set(expected_targets)) != qid['required_targets'])):
        return fail('required_targets_mismatch', 'required release targets differ between candidate and tag')
    checks['policy_and_digests_match'] = True

    # 4. Unambiguous PR / merge-group provenance and unchanged labels
    if source_pr is None:
        return fail('missing_source_pr_provenance', 'manual/unbound tag without merged release PR cannot reuse candidate attestation')
    try:
        validate_source_pr(source_pr, landed_sha, version)
    except ValueError as error:
        return fail('invalid_source_pr', str(error))
    if source_pr['repository'] != qid['repository']:
        return fail('repository_mismatch', 'source_pr repository differs from candidate attestation')

    if qid['candidate_context'] == 'release_pr':
        if qid['commit_identities']['pr_head_sha'] != landed_sha:
            return fail('pr_head_sha_mismatch', 'release_pr promotion requires landed_sha == pr_head_sha')
        if qid['pr_numbers'] != [source_pr['number']]:
            return fail('ambiguous_pr_membership', 'release_pr attestation must match exactly the merged release PR')
    elif qid['candidate_context'] == 'merge_group':
        if qid['commit_identities']['merge_group_sha'] != landed_sha:
            return fail('merge_group_sha_mismatch', 'merge_group promotion requires landed_sha == merge_group_sha')
        members = qid['merge_group_members']
        if len(members) != 1:
            return fail('ambiguous_merge_group_membership', 'merge_group release promotion requires exactly one unambiguous release PR')
        member = members[0]
        if (member['number'] != source_pr['number']
                or member['base_ref'] != 'main'
                or member['head_ref'] != 'release/v' + version
                or qid['pr_numbers'] != [source_pr['number']]):
            return fail('ambiguous_merge_group_membership', 'merge_group member does not unambiguously match merged release PR')
        if member['labels'] != qid['labels']:
            return fail('release_labels_changed', 'merge_group member labels differ from candidate qualification labels')
    else:
        return fail('unsupported_candidate_context', f"unsupported candidate context {qid['candidate_context']!r}")
    checks['unambiguous_pr_provenance'] = True

    if not isinstance(binding_labels, list) or not all(isinstance(x, str) for x in binding_labels):
        return fail('invalid_binding_labels', 'remote_tag_binding.labels must be a list of strings')
    norm_binding_labels = sorted(set(binding_labels))
    if (norm_binding_labels != qid['labels']
            or _selection_labels(norm_binding_labels) != _selection_labels(qid['labels'])
            or final_tagged_plan['labels'] != norm_binding_labels):
        return fail(
            'release_labels_changed',
            f"labels changed between candidate ({qid['labels']}) and merged tag binding ({norm_binding_labels})",
        )
    expected_candidate_plan = resolve(qid['labels'], qid['candidate_context'], qid['commit_sha'], version)
    if qid['release_profile'] != expected_candidate_plan['profile']:
        return fail('candidate_profile_drift', 'candidate release_profile differs from resolved candidate plan')
    expected_final = resolve(norm_binding_labels, TAGGED_CONTEXT['release_pr'], landed_sha, version)
    if final_tagged_plan != expected_final:
        return fail('tagged_plan_transition_mismatch', 'final_tagged_plan differs from authoritative tagged_release_pr resolution')
    checks['labels_and_profile_consistent'] = True

    # 5. Complete (platform, class) superset coverage proof
    if not required_platforms:
        return fail('invalid_required_platforms', 'required_platforms must be non-empty')
    required_pairs = {
        (platform, cls)
        for platform in required_platforms
        for cls in final_tagged_plan['selected']
    }
    verified_pairs = {
        (platform, cls)
        for platform, classes in qid['verified_matrix'].items()
        for cls in classes
    }
    missing_pairs = sorted(required_pairs - verified_pairs)
    if missing_pairs:
        return fail('incomplete_platform_class_coverage', f'missing verified coverage: {missing_pairs}')
    if qid['channel'] == 'stable':
        if 'e2e' not in final_tagged_plan['selected']:
            return fail('stable_missing_e2e', 'stable release tag must require e2e')
        missing_stable_e2e = [p for p in required_platforms if (p, 'e2e') not in verified_pairs]
        if missing_stable_e2e:
            return fail('stable_missing_e2e_coverage', f'missing stable e2e coverage on {missing_stable_e2e}')
    if 'release:full' in norm_binding_labels:
        full_pairs = {(platform, cls) for platform in required_platforms for cls in CLASSES}
        if qid['release_profile'] != 'full' or not full_pairs <= verified_pairs:
            return fail('full_profile_coverage_incomplete', 'release:full requires all classes verified on all required platforms')
    checks['complete_superset_coverage'] = True

    return {
        'schema': 'af.release-transition-verdict/1',
        'reuse_attested': True,
        'reasons': [],
        'checks': checks,
        'qualification_digest': qualification_identity_digest(qid),
        'candidate_context': qid['candidate_context'],
        'final_context': final_tagged_plan['context'],
        'required_pairs_count': len(required_pairs),
        'verified_pairs_count': len(verified_pairs),
    }


def classify(binary, name, cat=None, held=None):
    """One default per registered binary; optional explicit top-module overrides.

    A quarantined identity (`held`, the quarantine file's tests) wins over every catalog rule."""
    cat = cat or catalog()
    held = quarantine(cat) if held is None else held
    if binary + ' ' + name in held:
        return QUARANTINED
    if binary + ' ' + name in cat['exact']:
        return cat['exact'][binary + ' ' + name]
    if binary in cat['modules']:
        module = name.split('::')[0]
        try:
            return cat['modules'][binary][module]
        except KeyError:
            raise ValueError(f'unclassified module {binary}: {module}') from None
    if binary not in cat['binaries']:
        raise ValueError(f'unclassified test binary {binary}')
    overrides = cat['overrides'].get(binary, {})
    matches = [c for prefix, c in overrides.items() if name.startswith(prefix)]
    if len(matches) > 1:
        raise ValueError(f'overlapping catalog overrides: {binary}: {name}')
    return matches[0] if matches else cat['binaries'][binary]


def partition(inventory, cat=None, held=None, *, plan=None):
    cat = cat or catalog()
    held = quarantine(cat) if held is None else held
    if plan is not None:
        held = check_channel_quarantine(plan, held=held, cat=cat)
    entries = []
    for binary, suite in inventory['rust-suites'].items():
        if binary not in cat['binaries'] and binary not in cat['modules']:
            raise ValueError(f'unclassified test binary {binary}, even if it has no tests yet')
        if suite.get('status') == 'skipped':
            raise ValueError(f'inventory unexpectedly skipped binary {binary}')
        for name, test in suite['testcases'].items():
            if test['ignored'] and binary + ' ' + name in held:
                raise ValueError(f'.config/test-quarantine.json: {binary} {name}: an #[ignore] test '
                                 'cannot be quarantined; fix: remove the entry')
            ignored = cat['ignored'].get(binary + ' ' + name)
            if test['ignored'] != (ignored is not None):
                raise ValueError(f'ignored-test policy drift: {binary}: {name}')
            kind = classify(binary, name, cat, held)
            if kind not in (*CLASSES, QUARANTINED):
                raise ValueError(f'invalid class {kind}')
            entries.append({'binary': binary, 'test': name, 'class': kind,
                            'ignored': test['ignored'], 'ignored_policy': ignored})
    if not entries:
        raise ValueError('empty test inventory')
    identities = {(e['binary'], e['test']) for e in entries}
    if len(identities) != len(entries):
        raise ValueError('duplicate test identities')
    absent = sorted(set(held) - {b + ' ' + n for b, n in identities})
    if absent:
        raise ValueError(f'.config/test-quarantine.json: {absent[0]}: not in the test inventory; '
                         'fix: correct the identity or remove the entry')
    return entries


def filterset(entries, selected):
    """Generate exact, disjoint filters from the audited inventory; no name heuristics."""
    grouped = {}
    for entry in entries:
        grouped.setdefault(entry['binary'], []).append(entry)
    clauses = []
    for binary, tests in sorted(grouped.items()):
        names = [e['test'] for e in tests if e['class'] in selected]
        if not names:
            continue
        # Rust names are safe nextest literals; refuse expansion to a filter expression.
        if not re.fullmatch(r'[A-Za-z0-9_:./-]+', binary):
            raise ValueError('unsupported binary identity')
        for name in names:
            if not re.fullmatch(r'[A-Za-z0-9_:]+', name):
                raise ValueError(f'unsupported test identity {name!r}')
        roots = {}
        for entry in tests:
            roots.setdefault(entry['test'].split('::')[0], []).append(entry)
        patterns = []
        for root, members in sorted(roots.items()):
            chosen = [e['test'] for e in members if e['class'] in selected]
            if chosen and len(chosen) == len(members) and all('::' in n for n in chosen):
                patterns.append(re.escape(root) + '::')
            else:
                patterns.extend(re.escape(n) + '$' for n in chosen)
        pattern = '|'.join(patterns)
        clauses.append(f'(binary_id(={binary}) & test(/^({pattern})/))')
    return ' | '.join(clauses) or 'none()'


def release_check_steps(makefile=None):
    """Ordered release-check step labels declared in Makefile."""
    text = (ROOT / 'Makefile').read_text() if makefile is None else makefile
    target = text.split('release-check:\n', 1)[1].split('\n\n', 1)[0]
    steps = re.findall(r'--stage release ([a-z0-9]+(?:-[a-z0-9]+)*)\b', target)
    if not steps or len(steps) != len(set(steps)):
        raise ValueError('Makefile release-check steps missing or duplicated')
    return steps


def task_gate(value=None, path=None, labels=None, exclude_steps=(), include_steps=(), makefile=None):
    """Validate the local Task gate config and return (plan, excluded_release_steps)."""
    source = TASK_GATE if path is None else Path(path)
    where = str(source.relative_to(ROOT)) if source.is_relative_to(ROOT) else str(source)
    if value is None:
        value = read(source)
    if (not isinstance(value, dict)
            or set(value) != {'schema', 'labels', 'exclude_release_steps'}
            or value['schema'] != TASK_GATE_SCHEMA):
        raise ValueError(f'{where}: unsupported task gate config; fix: write '
                         '{"schema": "af.task-gate/1", "labels": [...], "exclude_release_steps": [...]}')
    cfg_labels = value['labels']
    if (not isinstance(cfg_labels, list) or not cfg_labels
            or not all(isinstance(x, str) and x for x in cfg_labels)
            or len(set(cfg_labels)) != len(cfg_labels)):
        raise ValueError(f'{where}: `labels` must be a non-empty list of unique strings')
    cfg_steps = value['exclude_release_steps']
    if (not isinstance(cfg_steps, list)
            or not all(isinstance(x, str) and re.fullmatch(r'[a-z0-9]+(?:-[a-z0-9]+)*', x) for x in cfg_steps)
            or len(set(cfg_steps)) != len(cfg_steps)):
        raise ValueError(f'{where}: `exclude_release_steps` must be a list of unique step names')
    known = set(release_check_steps(makefile))
    effective_labels = list(labels) if labels else list(cfg_labels)
    if any(not isinstance(x, str) or not x for x in effective_labels):
        raise ValueError(f'{where}: CLI labels must be non-empty strings')
    unknown_labels = sorted((set(cfg_labels) | set(effective_labels)) - KNOWN_LABELS)
    if unknown_labels:
        raise ValueError(f'{where}: unknown selection labels {unknown_labels}; '
                         f'allowed: {sorted(KNOWN_LABELS)}')
    overlap = set(exclude_steps) & set(include_steps)
    if overlap:
        raise ValueError(f'{where}: contradictory release-step overrides: {sorted(overlap)}')
    effective_steps = [s for s in cfg_steps if s not in set(include_steps)]
    for step in exclude_steps:
        if step not in effective_steps:
            effective_steps.append(step)
    unknown = sorted((set(cfg_steps) | set(exclude_steps) | set(include_steps)) - known)
    if unknown:
        raise ValueError(f'{where}: unknown release-check steps {unknown}; known: {sorted(known)}')
    try:
        resolved = resolve(cfg_labels, context='gate')
        if labels:
            if len(set(effective_labels)) != len(effective_labels):
                raise ValueError('CLI labels must be unique')
            resolved = resolve(effective_labels, context='gate')
    except ValueError as error:
        raise ValueError(f'{where}: {error}') from None
    return resolved, effective_steps


def task_policy_schemas(root, evaluator):
    """Extend the repository's schema evaluator with the keywords these contracts use."""
    documents = [read(root / 'schemas' / f'{name}.json') for name in (
        'code-task-policy-v1', 'task-catalog-v2', 'task-primitives-v1',
        'task-provider-contracts-v1', 'task-planner-settings-v1',
    )]
    by_id = {doc['$id']: doc for doc in documents}
    extra = ('allOf', 'not', 'if', 'then', 'propertyNames')

    class Schema(evaluator.Schema):
        def target(self, ref):
            identifier, _, pointer = ref.partition('#')
            node = by_id[identifier] if identifier else self.doc
            if pointer:
                for part in pointer.removeprefix('/').split('/'):
                    node = node[part]
            return node

        def _check(self, node, where, depth):
            if isinstance(node, dict):
                for key in extra:
                    if key in node:
                        children = node[key] if key == 'allOf' else [node[key]]
                        for child in children:
                            self._check(child, f'{where}.{key}', depth + 1)
                if '$ref' in node:
                    self._check(self.target(node['$ref']), where, depth + 1)
                node = {key: value for key, value in node.items() if key not in (*extra, '$ref')}
            super()._check(node, where, depth)
            if isinstance(node, dict) and node.get('pattern', '').endswith('$'):
                pattern = node['pattern']
                self.patterns[pattern] = re.compile(pattern[:-1] + r'\Z')

        def _errors(self, value, node, where, depth):
            if depth > evaluator.DEPTH_MAX or not isinstance(node, dict):
                return super()._errors(value, node, where, depth)

            def check(child, item=value):
                return self._errors(item, child, where, depth + 1)

            if '$ref' in node:
                error = check(self.target(node['$ref']))
                if error:
                    return error
            for child in node.get('allOf', ()):
                error = check(child)
                if error:
                    return error
            if 'not' in node and check(node['not']) is None:
                return f'{where}: matches an excluded shape'
            if 'if' in node and 'then' in node and check(node['if']) is None:
                error = check(node['then'])
                if error:
                    return error
            if isinstance(value, dict) and 'propertyNames' in node:
                for key in value:
                    if check(node['propertyNames'], key):
                        return f'{where}: invalid member name {key[:128]!r}'
            if '$ref' in node:
                node = {key: child for key, child in node.items() if key != '$ref'}
            return super()._errors(value, node, where, depth)

    return (Schema(doc, doc['$id']) for doc in documents[:2])


def audit_code_policy(code):
    checks = code['checks']
    if not all(name in checks and checks[name]['required'] for name in ('kernel', 'markdownlint')):
        raise ValueError('kernel and markdownlint must both be required')
    process_wall = code.get('check_process_wall_ms')
    if process_wall is not None and not (
            process_wall <= code['check_wall_ms'] <= max(3_600_000, process_wall * len(checks))):
        raise ValueError('check wall and per-process wall disagree')
    toolchain = code.get('rust_toolchain')
    if toolchain and (code['require_container'] or set(toolchain['checks']) - checks.keys()):
        raise ValueError('rust_toolchain must name local checks')
    warm = code.get('warm', {})
    caches = warm.get('build_cache', [])
    if warm.get('hard_max_bytes', 32 * 1024**3) < warm.get('max_bytes', 8 * 1024**3):
        raise ValueError('warm.hard_max_bytes is below warm.max_bytes')
    for name, check in checks.items():
        if check['name'] != name:
            raise ValueError(f'checks.{name}.name must match its table key')
        if check.get('offline') and 'npm_cache' not in caches:
            raise ValueError(f'checks.{name}: offline check requires npm_cache')
        if any(not job.strip() for job in check.get('remote', {}).get('required', ())):
            raise ValueError(f'checks.{name}.remote.required contains a blank job name')
    measures = code.get('measures', {})
    metrics = {}
    for name, measure in measures.items():
        keys = [metric['key'] for metric in measure.get('metrics', [])]
        if len(keys) != len(set(keys)) or (measure['warm'] and 'cargo_target' not in caches):
            raise ValueError(f'measures.{name}: duplicate metrics or warm measure without cargo_target')
        metrics[name] = {'elapsed_ms', *keys}
    for name, objective in code.get('objectives', {}).items():
        if objective['metric'] not in metrics.get(objective['measure'], ()):
            raise ValueError(f'objectives.{name}: unknown measure or metric')
    for entry in (*checks.values(), *measures.values()):
        command = entry['command']
        if (not command['program'].strip() or '\0' in command['program']
                or any('\0' in arg['value'] or (arg['provenance'] == 'untrusted'
                        and arg['value'].startswith(('-', '@'))) for arg in command['args'])):
            raise ValueError('check or measure command has an invalid program or argument')


def audit_pipeline_dependencies(name, manifest, packages):
    """Check the dependency-bearing fields of a native PipelineDefinition."""
    slots, nodes = manifest.get('slots'), manifest.get('nodes')
    if not isinstance(slots, dict) or not isinstance(nodes, list):
        raise ValueError(f'Pipeline {name}: expected a slots table and a nodes array')
    for slot_name, slot in slots.items():
        worker = slot.get('worker') if isinstance(slot, dict) else None
        if not isinstance(worker, str) or packages.get(worker, (None,))[0] != 'worker':
            raise ValueError(f'Pipeline {name} slot {slot_name}: expected pinned Worker {worker!r}')
    for index, node in enumerate(nodes):
        operator = node.get('operator') if isinstance(node, dict) else None
        if not isinstance(operator, dict) or not isinstance(operator.get('op'), str):
            raise ValueError(f'Pipeline {name} nodes[{index}]: expected an operator with an op')
        if operator['op'] == 'call':
            child = operator.get('pipeline')
            if not isinstance(child, str) or packages.get(child, (None,))[0] != 'pipeline':
                raise ValueError(f'Pipeline {name} nodes[{index}]: expected pinned child Pipeline {child!r}')


def audit_project_catalog(value, packages_root, load_toml):
    # This repository installs self-contained code and report catalogs. Keep their
    # narrower authority layout alongside the public schema's shape checks.
    required = {'schema', 'code_policy', 'report_policy', 'no_match', 'review',
                'packages', 'providers', 'kinds', 'independence', 'provider_admission'}
    if (value.keys() != required or value['code_policy'] != '.af/code-policy.toml'
            or value['report_policy'] != '.af/report-policy.toml' or value['no_match'] != 'refuse'):
        raise ValueError('unexpected catalog fields or policy paths')
    review = value['review']
    if type(review.get('allow_targeted_repairs')) is not bool:
        raise ValueError('review.allow_targeted_repairs must be an explicit boolean')
    if (type(review.get('generation')) is not int or not 1 <= review['clean_rounds'] <= review['max_rounds'] <= 16
            or not 1 <= len(review['reviewers']) <= 64):
        raise ValueError('invalid review settings')
    for name in review['reviewers']:
        if (not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_-]{0,127}', name)
                or name in ('source', 'base', 'subject', 'history', 'checks')):
            raise ValueError('invalid review.reviewers name')

    # Native package names are slash-separated Task names.
    package_name = re.compile(r'[A-Za-z0-9][A-Za-z0-9_-]{0,127}(?:/[A-Za-z0-9][A-Za-z0-9_-]{0,127})*')
    packages, pipelines, model_workers = {}, {}, set()
    prefix = Path('.af/task-packages')
    for name, pin in value['packages'].items():
        if not package_name.fullmatch(name):
            raise ValueError(f'packages.{name}: invalid native package name')
        path = Path(pin['path'])
        if prefix not in path.parents or '.git' in path.parts:
            raise ValueError(f'packages.{name}.path: must be under {prefix}')
        directory = packages_root
        for component in ('task-packages', *path.parts[len(prefix.parts):]):
            directory /= component
            if directory.is_symlink() or not directory.is_dir():
                raise ValueError(f'packages.{name}.path: missing or linked package directory')
        manifests = [directory / name for name in ('kind.toml', 'pipeline.toml', 'worker.toml')]
        manifests = [path for path in manifests if path.is_symlink() or path.exists()]
        if len(manifests) != 1 or manifests[0].is_symlink() or not manifests[0].is_file():
            raise ValueError(f'packages.{name}.path: expected exactly one regular package manifest')
        manifest = load_toml(manifests[0])
        if manifest.get('name') != name or manifest.get('version') != pin['version']:
            raise ValueError(f'packages.{name}: manifest name or version disagrees with its pin')
        kind = manifests[0].stem
        packages[name] = (kind, manifest.get('kind'))
        if kind == 'pipeline':
            pipelines[name] = manifest
        runner = manifest.get('runner')
        if kind == 'worker' and isinstance(runner, dict) and runner.get('kind') == 'model':
            model_workers.add(name)
    # Like native validate_dependency_closure, resolve against all pins, including forward references.
    for name, manifest in pipelines.items():
        audit_pipeline_dependencies(name, manifest, packages)
    for kind, package in value['kinds'].items():
        if not package_name.fullmatch(kind) or packages.get(package) != ('kind', kind):
            raise ValueError(f'kinds.{kind}: expected matching pinned Task kind package')
    if value['providers'].keys() != model_workers:
        raise ValueError('providers: expected bindings for exactly the pinned model Workers')
    for package, alias in value['providers'].items():
        if not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_-]{0,127}', alias):
            raise ValueError(f'providers.{package}: invalid Provider alias')


def audit_task_policy(root=ROOT):
    """Validate the installed authority and the equivalent staged replacement."""
    sys.path.insert(0, str(ROOT / 'scripts/performance'))
    from perflab import json_subset
    from perflab._vendor import tomli

    def load_toml(path):
        try:
            return tomli.loads(path.read_text(encoding='utf-8'))
        except ValueError as error:
            raise ValueError(f'{path.name}: {error}') from None

    code_schema, catalog_schema = task_policy_schemas(root, json_subset)
    fixture = root / 'fixtures/issue-workflows'
    policy = root / '.af/code-policy.toml'
    approved = fixture / 'approved-code-policy.toml'
    if policy.read_bytes() != approved.read_bytes():
        raise ValueError(f'{policy.name} differs from {approved.name}; review both files')
    # Byte parity means one validation covers both copies.
    code = code_schema.validate(load_toml(policy), policy.name)
    try:
        audit_code_policy(code)
    except ValueError as error:
        raise ValueError(f'{policy.name}: {error}') from None

    settings = []
    for path, report_policy in (
        (policy.with_name('task-catalog.toml'), policy.with_name('report-policy.toml')),
        (fixture / 'replacement-catalog.toml', fixture / 'approved-report-policy.toml'),
    ):
        value = catalog_schema.validate(load_toml(path), path.name)
        try:
            if report_policy.is_symlink() or not report_policy.is_file():
                raise ValueError(f'report_policy: expected regular file {report_policy.name}')
            audit_project_catalog(value, path.parent, load_toml)
        except ValueError as error:
            raise ValueError(f'{path.name}: {error}') from None
        settings.append(value['review']['allow_targeted_repairs'])
    if settings[0] != settings[1]:
        raise ValueError('review.allow_targeted_repairs differs between task-catalog.toml '
                         'and replacement-catalog.toml')


def audit_source(cat=None):
    """Catch new integration modules, binaries and script checks even on a fast plan."""
    cat = cat or catalog()
    schema_parity()
    for path in (ROOT / 'crates').glob('*/tests/it/main.rs'):
        binary = path.parts[-4] + '::it'
        # nextest's lib binary is the package name, and test binaries append ::name.
        modules = set(re.findall(r'^mod (\w+);', path.read_text(), re.M))
        declared = set(cat['modules'].get(binary, {}))
        # Fixture-only modules are catalogued too, so adding tests to them cannot hide them.
        if modules != declared:
            raise ValueError(f'{path.relative_to(ROOT)} module catalog drift: '
                             f'new={sorted(modules - declared)}, removed={sorted(declared - modules)}')
    # The live native Task probe must select an admitted, ignored e2e identity and explicitly
    # refuse zero matches. Libtest's stale --exact filters can otherwise exit green with none.
    makefile = (ROOT / 'Makefile').read_text()
    target = makefile.split('review-kernel-container-probes:\n', 1)[1].split('\n\n', 1)[0]
    native = [line for line in target.splitlines() if 'af-runtime::it' in line]
    if len(native) != 1 or '--no-tests fail' not in native[0]:
        raise ValueError('native container probe must refuse an empty exact selection')
    selector = re.search(r'binary_id\(=([^()]+)\) & test\(=([^()]+)\)', native[0])
    if not selector:
        raise ValueError('native container probe needs an exact binary and test selector')
    binary, name = selector.groups()
    if (cat['ignored'].get(binary + ' ' + name) != 'live-container'
            or classify(binary, name, cat, {}) != 'e2e'):
        raise ValueError('native container probe must be a catalogued live-container e2e test')
    actual_scripts = {p.name for p in (ROOT / 'scripts').glob('test-*.py')}
    declared_scripts = set(cat['scripts']) | set(cat['utilities'])
    if actual_scripts != declared_scripts:
        raise ValueError(f'script catalog drift: {actual_scripts ^ declared_scripts}')
    if set(cat['scripts']) & set(cat['utilities']) or not set(cat['always_on_scripts']) <= set(cat['scripts']):
        raise ValueError('script ownership overlaps or always-on script is unclassified')
    workflow = (ROOT / '.github/workflows/validate.yml').read_text()
    jobs = set(re.findall(r'^  ([A-Za-z0-9_-]+):$', workflow.split('\njobs:\n', 1)[1], re.M))
    expected_jobs = {'resolve', 'base', 'classes', 'lint', 'check'} | set(cat['hosted_checks']) | set(ARCHIVE_WORKFLOW_JOBS)
    if jobs != expected_jobs:
        raise ValueError('hosted validation job catalog drift')
    for mapping in [cat['binaries'], cat['scripts'], cat['exact'], cat['hosted_checks'], *cat['modules'].values(),
                    *cat['overrides'].values()]:
        if set(mapping.values()) - set(CLASSES):
            raise ValueError('unknown class in catalog')
    # The file's guards; each held identity must also resolve to a catalogued class.
    for identity in quarantine(cat):
        try:
            classify(*identity.split(' '), cat, {})
        except ValueError as error:
            raise ValueError(f'.config/test-quarantine.json: {identity}: {error}; '
                             'fix: correct the identity or remove the entry') from None
    task_gate(makefile=makefile)


def plan_digest(plan):
    if not isinstance(plan, dict):
        raise ValueError('plan must be an object')
    raw = json.dumps(plan, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode('utf-8')
    return hashlib.sha256(raw).hexdigest()


def _evidence_digest(directory):
    root = Path(directory)
    hasher = hashlib.sha256()
    for path in sorted(root.rglob('*')):
        if path.is_symlink():
            raise ValueError(f'refusing symlink in class evidence: {path}')
        if not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        if rel == 'receipt.json':
            continue
        data = path.read_bytes()
        hasher.update(f'{rel}\0{len(data)}\0'.encode('utf-8'))
        hasher.update(data)
    return 'sha256:' + hasher.hexdigest()


def make_receipt(plan, *, platform, kind, shard_id='0', run_id=None, run_attempt=None,
                 job_id=None, job_name=None, candidate_sha=None, workflow_ref_sha=None,
                 harness_digest=None, artifact_digest=None, status='success'):
    receipt = {
        'schema': RECEIPT,
        'plan': plan,
        'plan_sha256': plan_digest(plan),
        'platform': platform,
        'kind': kind,
        'class': kind if kind in CLASSES else None,
        'shard_id': str(shard_id),
        'run_id': run_id,
        'run_attempt': run_attempt,
        'job_id': job_id,
        'job_name': job_name,
        'candidate_sha': candidate_sha,
        'workflow_ref_sha': workflow_ref_sha,
        'harness_digest': harness_digest,
        'artifact_digest': artifact_digest,
        'status': status,
    }
    return validate_receipt(receipt)


def validate_receipt(value, *, expected_plan=None):
    if not isinstance(value, dict) or set(value) != RECEIPT_FIELDS or value.get('schema') != RECEIPT:
        raise ValueError('unknown receipt shape')
    if value['status'] != 'success':
        raise ValueError('receipt status is not success')
    if not isinstance(value['platform'], str) or not re.fullmatch(r'[A-Za-z0-9._-]+', value['platform']):
        raise ValueError('invalid receipt platform')
    if value['kind'] not in RECEIPT_KINDS:
        raise ValueError('unknown receipt kind')
    expected_class = value['kind'] if value['kind'] in CLASSES else None
    if value['class'] != expected_class:
        raise ValueError('receipt class disagrees with kind')
    if not isinstance(value['shard_id'], str) or not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]{0,63}', value['shard_id']):
        raise ValueError('invalid receipt shard_id')
    if not isinstance(value['plan'], dict):
        raise ValueError('receipt plan must be an object')
    if (not isinstance(value['plan_sha256'], str)
            or not re.fullmatch(r'[a-f0-9]{64}', value['plan_sha256'])
            or value['plan_sha256'] != plan_digest(value['plan'])):
        raise ValueError('receipt plan_sha256 disagrees with embedded plan')
    for field in ('run_id', 'run_attempt', 'job_id'):
        item = value[field]
        if item is not None and (type(item) is not int or item < 1):
            raise ValueError(f'invalid receipt {field}')
    if value['job_name'] is not None and (not isinstance(value['job_name'], str) or not value['job_name'].strip()):
        raise ValueError('invalid receipt job_name')
    for field in ('candidate_sha', 'workflow_ref_sha'):
        item = value[field]
        if item is not None and (not isinstance(item, str) or not re.fullmatch(r'[a-f0-9]{40,64}', item)):
            raise ValueError(f'invalid receipt {field}')
    for field in ('harness_digest', 'artifact_digest'):
        item = value[field]
        if item is not None and (not isinstance(item, str) or not re.fullmatch(r'sha256:[a-f0-9]{64}', item)):
            raise ValueError(f'invalid receipt {field}')
    if expected_plan is not None and (value['plan'] != expected_plan or value['plan_sha256'] != plan_digest(expected_plan)):
        raise ValueError('receipt plan differs from expected plan')
    return value


def _load_attempt_ledger():
    ledger_path = Path(__file__).with_name('attempt-ledger.py')
    if not ledger_path.is_file():
        ledger_path = ROOT / 'scripts/attempt-ledger.py'
    spec = importlib.util.spec_from_file_location('af_attempt_ledger', ledger_path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def aggregate(plan, needs, *, archive_mode=False, release_build=False):
    """Missing/skipped/cancelled selected output is failure, never an empty green gate."""
    validate_plan(plan)
    check_channel_quarantine(plan)
    if archive_mode:
        for job in ('resolve', 'base-lint-policy', 'build-test-archive', 'base-smoke', 'classes-sharded'):
            if needs.get(job, {}).get('result') != 'success':
                raise ValueError(f'{job} did not succeed')
        for legacy in ('base', 'classes'):
            if needs.get(legacy, {}).get('result') != 'skipped':
                raise ValueError(f'{legacy} must be skipped in archive mode')
        expected_release_bin = 'success' if release_build else 'skipped'
        if needs.get('build-release-bin', {}).get('result') != expected_release_bin:
            raise ValueError(f'build-release-bin must be {expected_release_bin} for this selection')
    else:
        for job in ('resolve', 'base', 'classes'):
            if needs.get(job, {}).get('result') != 'success':
                raise ValueError(f'{job} did not succeed')
        for job in ARCHIVE_WORKFLOW_JOBS:
            if job in needs and needs[job].get('result') != 'skipped':
                raise ValueError(f'{job} must be skipped outside archive mode')
    for job, kind in catalog()['hosted_checks'].items():
        expected = 'success' if kind in plan['selected'] else 'skipped'
        if needs.get(job, {}).get('result') != expected:
            raise ValueError(f'{job} must be {expected} for this selection')
    output = needs['resolve'].get('outputs', {}).get('plan')
    if not output or json.loads(output) != plan:
        raise ValueError('resolver output missing or differs')


def artifact_dirs(directory, pattern, run_attempt):
    """Choose the newest retained artifact for each job in this workflow run."""
    dirs = sorted(path for path in Path(directory).glob(pattern) if path.is_dir())
    if run_attempt is None:
        return dirs
    latest = {}
    for path in dirs:
        job, _, suffix = path.name.rpartition('-')
        if re.fullmatch(r'[1-9][0-9]*', suffix):
            attempt = int(suffix)
            if attempt <= run_attempt and (job not in latest or attempt > latest[job][0]):
                latest[job] = (attempt, path)
    return [path for _, path in latest.values()]


def class_receipt_paths(directory, run_attempt):
    if run_attempt is None:
        return list(Path(directory).rglob('receipt.json'))
    return [receipt for artifact in artifact_dirs(directory, 'validation-class-*', run_attempt)
            for receipt in artifact.rglob('receipt.json')]


def receipts(plan, directory, platforms, run_attempt=None, *, ledger_verdict=None):
    expected = {(platform, kind) for platform in platforms for kind in plan['selected']}
    if ledger_verdict is not None:
        if (ledger_verdict.get('schema') != 'af.attempt-ledger-verdict/1'
                or ledger_verdict.get('status') != 'verified'
                or ledger_verdict.get('plan_sha256') != plan_digest(plan)):
            raise ValueError('invalid or unverified attempt ledger verdict')
        cells = ledger_verdict.get('cells') or {}
        for platform, kind in sorted(expected):
            cell_key = f'{platform}:{kind}:0'
            entry = cells.get(cell_key)
            if not entry or entry.get('status') != 'verified' or not entry.get('receipt_path'):
                raise ValueError(f'missing verified ledger cell: {cell_key}')
            value = validate_receipt(read(entry['receipt_path']), expected_plan=plan)
            if (value['platform'], value['kind'], value['run_attempt']) != (
                    platform, kind, entry['latest_attempt']):
                raise ValueError(f'ledger receipt mismatch for {cell_key}')
        return
    observed = set()
    observed_all = set()
    for path in sorted(class_receipt_paths(directory, run_attempt)):
        value = read(path)
        try:
            validate_receipt(value, expected_plan=plan)
        except ValueError as error:
            if str(error) == 'unknown receipt shape':
                raise
            raise ValueError(f'invalid/duplicate class receipt: {path}: {error}') from error
        cell_key = (value['platform'], value['kind'], value['shard_id'])
        if cell_key in observed_all:
            raise ValueError(f'invalid/duplicate class receipt: {path}')
        observed_all.add(cell_key)
        if value['class'] is not None:
            key = value['platform'], value['class']
            if key not in expected or key in observed:
                raise ValueError(f'invalid/duplicate class receipt: {path}')
            observed.add(key)
    if observed != expected:
        raise ValueError(f'missing class receipts: {sorted(expected - observed)}')


def _latest_attempt_paths(paths, root=None):
    """When multiple attempt directories exist on disk, keep only the highest numeric attempt."""
    if len(paths) <= 1:
        return list(paths)
    root_path = Path(root) if root is not None else None
    by_prefix = {}
    for path in paths:
        if root_path is not None:
            try:
                artifact_dir = path.relative_to(root_path).parts[0]
            except (ValueError, IndexError):
                artifact_dir = path.parent.name
        else:
            artifact_dir = path.parent.name
        match = re.fullmatch(r'(.+)-([0-9]+)', artifact_dir)
        if match:
            prefix, attempt = match.group(1), int(match.group(2))
        else:
            prefix, attempt = artifact_dir, 0
        prev = by_prefix.get(prefix)
        if prev is None or attempt > prev[0]:
            by_prefix[prefix] = (attempt, [path])
        elif attempt == prev[0]:
            prev[1].append(path)
    selected = []
    for _, (_, items) in sorted(by_prefix.items()):
        selected.extend(items)
    return selected


def aggregate_metrics(plan, directory, platforms, run_attempt=None, *, metrics_dir=None, ledger_verdict=None):
    """Combine disjoint class jobs; base/container/perf-smoke command intervals remain separate."""
    metrics_root = Path(metrics_dir) if metrics_dir is not None else Path(directory)
    result = {'schema': 'af.test-validation-metrics/1', 'sha': plan['sha'], 'platforms': {},
              'note': 'Observed command envelope excludes resolver, runner setup and final aggregation. '
                      'Runner seconds sum outer class commands only; base/container/perf-smoke costs are separate. '
                      'These are not billed minutes or wall savings.'}
    receipt_paths = class_receipt_paths(directory, run_attempt)
    for platform in platforms:
        classes, class_intervals, separate, inventory_counts = {}, [], {}, {}
        for kind in CLASSES:
            if kind not in plan['selected']:
                classes[kind] = {'state': 'NOT RUN', 'reason': plan['classes'][kind]['reason']}
                continue
            if ledger_verdict is not None:
                entry = (ledger_verdict.get('cells') or {}).get(f'{platform}:{kind}:0')
                if not entry or not entry.get('receipt_path'):
                    raise ValueError(f'metrics require verified ledger receipt for {platform}:{kind}')
                root = Path(entry['receipt_path']).parent
            else:
                roots = [p.parent for p in sorted(receipt_paths)
                         if read(p).get('platform') == platform and read(p).get('class') == kind]
                if len(roots) != 1:
                    raise ValueError('metrics require exactly one selected class receipt')
                root = roots[0]
            report_path = root / 'report.json'
            metrics_path = root.parent / 'class-metrics.jsonl'
            records = [json.loads(line) for line in metrics_path.read_text().splitlines()]
            outer = [r for r in records if r['label'] == 'class-' + kind]
            if len(outer) != 1 or outer[0]['exit_code'] != 0:
                raise ValueError(f'missing/failed outer class metric: {kind}')
            seconds = duration(outer[0]['elapsed_seconds'])
            if seconds is None:
                raise ValueError(f'missing outer class duration: {kind}')
            report_value = read(report_path)
            if report_value['plan'] != plan:
                raise ValueError('metric report belongs to another plan')
            inventory_counts.update({c: r.get('inventory_count') for c, r in report_value['classes'].items()})
            row = report_value['classes'][kind]
            classes[kind] = dict(row, state='RAN', command_seconds=seconds)
            class_intervals.append(dict(outer[0], elapsed_seconds=seconds))
        intervals = list(class_intervals)
        if run_attempt is not None:
            base_dirs = artifact_dirs(metrics_root, f'validation-base-{platform}-*', run_attempt)
            container_dirs = (artifact_dirs(metrics_root, 'validation-container-*', run_attempt)
                              if platform == 'Linux' and 'e2e' in plan['selected'] else [])
            for name, dirs in (('base', base_dirs), ('container', container_dirs)):
                paths = [path for artifact in dirs for path in artifact.glob(f'{name}-metrics.jsonl')]
                records = [json.loads(line) for path in paths for line in path.read_text().splitlines()]
                separate[name + '_command_seconds'] = sum(r['elapsed_seconds'] for r in records) if records else None
                intervals.extend(records)
            smoke_paths = []
            if platform == 'Linux' and 'perf' in plan['selected']:
                for name in ('telemetry-smoke', 'telemetry-runtime-smoke'):
                    smoke_paths.extend(path for artifact in artifact_dirs(metrics_root, f'validation-{name}-*', run_attempt)
                                       for path in artifact.glob(f'{name}-metrics.jsonl'))
            smoke_records = [json.loads(line) for path in smoke_paths for line in path.read_text().splitlines()]
        else:
            for name in ('base', 'container'):
                raw_paths = list(metrics_root.glob(f'validation-{name}-{platform}-*/base-metrics.jsonl')) if name == 'base' else (
                    list(metrics_root.glob('validation-container-*/container-metrics.jsonl'))
                    if platform == 'Linux' and 'e2e' in plan['selected'] else [])
                paths = _latest_attempt_paths(raw_paths, metrics_root)
                records = [json.loads(line) for path in paths for line in path.read_text().splitlines()]
                separate[name + '_command_seconds'] = sum(r['elapsed_seconds'] for r in records) if records else None
                intervals.extend(records)
            smoke_raw = (
                _latest_attempt_paths(list(metrics_root.glob('validation-telemetry-smoke-*/telemetry-smoke-metrics.jsonl')), metrics_root)
                + _latest_attempt_paths(list(metrics_root.glob('validation-telemetry-runtime-smoke-*/telemetry-runtime-smoke-metrics.jsonl')), metrics_root)
                if platform == 'Linux' and 'perf' in plan['selected'] else []
            )
            smoke_records = [json.loads(line) for path in smoke_raw for line in path.read_text().splitlines()]
        separate['perf_smoke'] = {
            'state': ('RAN' if smoke_records else 'NO EVIDENCE') if 'perf' in plan['selected'] and platform == 'Linux'
                     else 'NOT RUN',
            'command_seconds': sum(r['elapsed_seconds'] for r in smoke_records) if smoke_records else None}
        intervals.extend(smoke_records)
        starts = [dt.datetime.fromisoformat(r['started_at']) for r in intervals]
        ends = [start + dt.timedelta(seconds=r['elapsed_seconds']) for start, r in zip(starts, intervals)]
        runner = sum(r['elapsed_seconds'] for r in class_intervals)
        for kind, row in classes.items():
            if row['state'] == 'RAN':
                row['runner_cost_share'] = row['command_seconds'] / runner if runner else None
            else:
                row['not_run'] = inventory_counts.get(kind)
        if run_attempt is not None:
            base_junit = [path for artifact in base_dirs for path in artifact.glob('base-evidence/*.xml')]
        else:
            base_junit = _latest_attempt_paths(
                list(metrics_root.glob(f'validation-base-{platform}-*/base-evidence/*.xml')),
                metrics_root,
            )
        base_counts = (
            report(plan, base_junit, evidence_root=metrics_root)['classes']['functional']
            if base_junit else None
        )
        if base_counts:
            base_counts.update(selected=True, state='ALWAYS ON (functional)')
        result['platforms'][platform] = {
            'classes': classes, **separate, 'always_on_functional_test_counts': base_counts,
            'observed_runner_command_seconds': runner,
            'parallel_class_critical_path_seconds': max(row['command_seconds'] for row in classes.values()
                                                       if row['state'] == 'RAN'),
            'last_finishing_command': intervals[ends.index(max(ends))]['label'],
            'observed_command_envelope_seconds': (max(ends) - min(starts)).total_seconds()}
    return result


def aggregate_summary(value):
    lines = ['### Observed validation costs', '', value['note'], '']
    for platform, data in value['platforms'].items():
        lines += [f'**{platform}**: command envelope {data["observed_command_envelope_seconds"]:.3f}s; '
                  f'parallel class critical path {data["parallel_class_critical_path_seconds"]:.3f}s; '
                  f'class runner command cost {data["observed_runner_command_seconds"]:.3f}s.', '',
                  f'Base commands: {data["base_command_seconds"]}; '
                  f'container commands: {data["container_command_seconds"]}.',
                  f'Perf smoke: {data["perf_smoke"]["state"]}; command seconds: '
                  f'{data["perf_smoke"]["command_seconds"]}.', '',
                  '| Class | State | Executed | Passed | Failed | Skipped | Not run | Test seconds | Command seconds | Class runner share |',
                  '| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |']
        for kind, row in data['classes'].items():
            values = [kind, row['state']] + [str(row[k]) if row.get(k) is not None else 'unknown' for k in
                      ('executed', 'passed', 'failed', 'skipped', 'not_run', 'test_seconds', 'command_seconds', 'runner_cost_share')]
            lines.append('| ' + ' | '.join(values) + ' |')
        lines.append('')
    return '\n'.join(lines) + '\n'


def duration(value):
    if value is None:
        return None
    value = Decimal(str(value))
    if not value.is_finite() or value < 0:
        raise ValueError('invalid duration')
    return float(value)


def canonical_plan_sha256(plan):
    """Stable SHA-256 digest of a validated test plan."""
    validate_plan(plan)
    return hashlib.sha256(json.dumps(plan, sort_keys=True, separators=(',', ':')).encode('utf-8')).hexdigest()


EVIDENCE_ROOT_MARKERS = (JUNIT_SIDECAR_FILENAME, 'plan.json', 'inventory.json', 'receipt.json')


def _has_evidence_root_marker(directory):
    return any(os.path.lexists(directory / marker) for marker in EVIDENCE_ROOT_MARKERS)


def _step_above_isolated_dir(directory):
    """If `directory` sits inside an isolated subdir (`nested-fixtures/` or
    `diagnostics/first-failure/`), return the parent above that isolated directory."""
    current = Path(os.path.abspath(str(directory)))
    parts = current.parts
    if len(parts) >= 2 and parts[-1] == 'first-failure' and parts[-2] == DIAGNOSTICS_DIR:
        return current.parent.parent
    if parts and parts[-1] in ISOLATED_JUNIT_SUBDIRS:
        return current.parent
    for idx in range(len(parts) - 1, -1, -1):
        if parts[idx] == NESTED_FIXTURES_DIR and idx + 1 < len(parts):
            tail = parts[idx + 1:]
            if tail[0].startswith('run-') or 'store' in tail:
                return Path(*parts[:idx])
        if parts[idx] == DIAGNOSTICS_DIR and idx + 1 < len(parts) and parts[idx + 1] == 'first-failure':
            return Path(*parts[:idx])
    return current


def _find_marker_evidence_root(directory):
    """Walk `[directory, *directory.parents]` for `EVIDENCE_ROOT_MARKERS`, stepping above any
    `ISOLATED_JUNIT_SUBDIRS` component that sits beneath a marker-bearing ancestor."""
    base = Path(os.path.abspath(str(directory)))
    candidate = None
    for ancestor in [base, *base.parents]:
        if _has_evidence_root_marker(ancestor):
            if candidate is None:
                candidate = ancestor
            elif _has_isolated_component(base.relative_to(ancestor).parts):
                candidate = ancestor
    if candidate is None:
        return None
    return _step_above_isolated_dir(candidate)


def _normalize_out_evidence_root(out_parent):
    marker_root = _find_marker_evidence_root(out_parent)
    if marker_root is not None and _has_isolated_component(out_parent.relative_to(marker_root).parts):
        return marker_root
    return _step_above_isolated_dir(out_parent)


def _is_isolated_evidence_dir(directory):
    """True when `directory` itself sits inside a non-authoritative isolated JUnit
    directory (`nested-fixtures/` or `diagnostics/`)."""
    target = Path(directory)
    if is_isolated_junit_path(target / JUNIT_SIDECAR_FILENAME):
        return True
    lexical = Path(os.path.abspath(str(target)))
    if _normalize_out_evidence_root(lexical) != lexical:
        return True
    resolved = target.resolve()
    if _normalize_out_evidence_root(resolved) != resolved:
        return True
    return False


def _infer_evidence_root(paths, root=None):
    """Return an explicit evidence root (normalized above any isolated subdir), or infer
    the evidence root from supplied JUnit paths using lexical parents (without resolving
    symlinks first) and without collapsing into an isolated subdirectory
    (`nested-fixtures/` or `diagnostics/`)."""
    if root is not None:
        lexical = Path(os.path.abspath(str(root)))
        normalized = _normalize_out_evidence_root(lexical)
        if normalized != lexical:
            return normalized
        resolved = Path(root).resolve()
        normalized_resolved = _normalize_out_evidence_root(resolved)
        if normalized_resolved != resolved:
            return normalized_resolved
        return Path(root)
    parents = [Path(os.path.abspath(str(p))).parent for p in paths]
    if not parents:
        return None
    if len(parents) >= 2:
        try:
            common = Path(os.path.commonpath([str(p) for p in parents]))
        except ValueError:
            return None
        return _find_marker_evidence_root(common) or _step_above_isolated_dir(common)
    return _find_marker_evidence_root(parents[0])


def _has_isolated_component(parts):
    return any(part in ISOLATED_JUNIT_SUBDIRS for part in parts)


def _is_isolated_absolute_without_root(candidate):
    """Classify an absolute JUnit path when no explicit evidence root is supplied without
    rejecting ordinary paths under unrelated ancestor directories."""
    for variant in (Path(os.path.abspath(str(candidate))), candidate.resolve()):
        parts = variant.parts[:-1]
        if not parts:
            continue
        if parts[-1] in ISOLATED_JUNIT_SUBDIRS:
            return True
        for idx, part in enumerate(parts):
            tail = parts[idx + 1:]
            if part == DIAGNOSTICS_DIR and tail and tail[0] == 'first-failure':
                return True
            if part == NESTED_FIXTURES_DIR and tail and (
                tail[0].startswith('run-') or 'store' in tail
            ):
                return True
            if part in ISOLATED_JUNIT_SUBDIRS:
                anchor = Path(*parts[:idx]) if idx > 0 else Path(variant.anchor)
                if _has_evidence_root_marker(anchor):
                    return True
    return False


def is_isolated_junit_path(path, root=None):
    """True when `path` sits inside a non-authoritative isolated JUnit directory
    (`nested-fixtures/` or `diagnostics/`) relative to the evidence `root`."""
    candidate = Path(path)
    if root is not None:
        lexical_root = _normalize_out_evidence_root(Path(os.path.abspath(str(root))))
        resolved_root = _normalize_out_evidence_root(Path(root).resolve())
        lexical_candidate = Path(os.path.abspath(str(candidate)))
        try:
            if _has_isolated_component(lexical_candidate.relative_to(lexical_root).parts[:-1]):
                return True
        except ValueError:
            pass
        for variant in (
            lexical_candidate.parent.resolve() / lexical_candidate.name,
            candidate.resolve(),
        ):
            try:
                parts = variant.relative_to(resolved_root).parts[:-1]
            except ValueError:
                try:
                    common = Path(os.path.commonpath([str(resolved_root), str(variant)]))
                    parts = variant.relative_to(common).parts[:-1]
                except ValueError:
                    continue
            if _has_isolated_component(parts):
                return True
        return False
    if candidate.is_absolute():
        return _is_isolated_absolute_without_root(candidate)
    return _has_isolated_component(candidate.parts[:-1])


def authoritative_junit_paths(out):
    """Only top-level regular `*.xml` files directly under `out`; excludes
    `out/nested-fixtures/` and `out/diagnostics/first-failure/`."""
    out_dir = Path(out)
    return sorted(
        path for path in out_dir.glob('*.xml')
        if path.is_file() and not path.is_symlink() and not is_isolated_junit_path(path, out_dir)
    )


def _remove_isolated_subdir(out_dir, name):
    """Remove an isolated subdirectory under `out_dir` without following symlinks and
    without silently swallowing cleanup errors."""
    target = out_dir / name
    if target.parent != out_dir:
        raise ValueError(f'isolated subdirectory escapes evidence root: {target}')
    if target.is_symlink():
        target.unlink()
    elif target.is_dir():
        shutil.rmtree(target)
    elif target.exists():
        target.unlink()


def write_junit_sidecar(out, plan, kind, junit_paths, *, run_id=None, run_attempt=None, shard_id=None):
    """Stamp `(run_id, run_attempt, plan_sha256, shard_id)` and authoritative JUnit digests
    into `out/junit-manifest.json`."""
    if kind not in CLASSES:
        raise ValueError(f'unknown test class for JUnit sidecar: {kind!r}')
    if _is_isolated_evidence_dir(out):
        raise ValueError(f'isolated evidence directory refused for authoritative sidecar: {out}')
    out_dir = Path(out).resolve()
    files = []
    seen_names = set()
    for path in sorted(Path(p) for p in junit_paths):
        if is_isolated_junit_path(path, out_dir):
            raise ValueError(f'isolated JUnit path refused in authoritative sidecar: {path}')
        if path.is_symlink() or not path.is_file():
            raise ValueError(f'non-regular or symlink JUnit path refused in sidecar: {path}')
        resolved = path.resolve()
        if resolved.parent != out_dir:
            raise ValueError(f'JUnit path outside evidence root refused in sidecar: {path}')
        if path.name in seen_names:
            raise ValueError(f'duplicate JUnit filename in sidecar: {path.name}')
        seen_names.add(path.name)
        raw = resolved.read_bytes()
        cases = list(ET.parse(resolved).getroot().iter('testcase'))
        files.append({
            'path': path.name,
            'sha256': hashlib.sha256(raw).hexdigest(),
            'cases': len(cases),
        })
    sidecar = {
        'schema': JUNIT_SIDECAR_SCHEMA,
        'run_id': str(run_id if run_id is not None else (os.getenv('GITHUB_RUN_ID') or 'local')),
        'run_attempt': str(run_attempt if run_attempt is not None else (os.getenv('GITHUB_RUN_ATTEMPT') or '1')),
        'plan_sha256': canonical_plan_sha256(plan),
        'shard_id': str(shard_id if shard_id is not None else (os.getenv('AF_TEST_SHARD_ID') or '0')),
        'class': kind,
        'isolated_dirs': [NESTED_FIXTURES_DIR, str(FIRST_FAILURE_DIAGNOSTICS_DIR)],
        'junit_files': files,
    }
    out_dir.mkdir(parents=True, exist_ok=True)
    handle, partial = tempfile.mkstemp(prefix='.junit-manifest-', dir=out_dir)
    os.close(handle)
    try:
        Path(partial).write_text(json.dumps(sidecar, indent=2, sort_keys=True) + '\n', encoding='utf-8')
        os.replace(partial, out_dir / JUNIT_SIDECAR_FILENAME)
    finally:
        Path(partial).unlink(missing_ok=True)
    return sidecar


def verify_junit_sidecar(sidecar, junit_paths, *, out=None, expected_plan=None,
                         expected_class=None, expected_run_id=None,
                         expected_run_attempt=None, expected_shard_id=None):
    """Verify `junit-manifest.json` provenance metadata, authoritative file set, and digests."""
    paths = [Path(p) for p in junit_paths]
    if out is not None and _is_isolated_evidence_dir(out):
        raise ValueError(f'isolated evidence root refused for JUnit sidecar: {out}')
    inferred_out = out
    if isinstance(sidecar, (str, Path)):
        sidecar_path = Path(sidecar)
        if sidecar_path.is_symlink() or not sidecar_path.is_file():
            raise ValueError(f'non-regular or symlink JUnit sidecar refused: {sidecar}')
        if (is_isolated_junit_path(sidecar_path, out)
                or is_isolated_junit_path(sidecar_path)
                or _is_isolated_evidence_dir(sidecar_path.parent)):
            raise ValueError(f'isolated JUnit sidecar path refused: {sidecar}')
        if inferred_out is None:
            inferred_out = _normalize_out_evidence_root(sidecar_path.resolve().parent)
    root_dir = _infer_evidence_root(paths, inferred_out)
    seen_names = set()
    for path in paths:
        if is_isolated_junit_path(path, root_dir):
            raise ValueError(f'isolated JUnit path refused as authoritative evidence: {path}')
        if path.is_symlink() or not path.is_file():
            raise ValueError(f'non-regular or symlink JUnit path refused as authoritative evidence: {path}')
        if root_dir is not None and path.resolve().parent != Path(root_dir).resolve():
            raise ValueError(f'JUnit path outside evidence root refused: {path}')
        if path.name in seen_names:
            raise ValueError(f'duplicate JUnit filename supplied: {path.name}')
        seen_names.add(path.name)
    doc = read(sidecar) if isinstance(sidecar, (str, Path)) else sidecar
    required = {'schema', 'run_id', 'run_attempt', 'plan_sha256', 'shard_id',
                'class', 'isolated_dirs', 'junit_files'}
    if not isinstance(doc, dict) or set(doc) != required or doc['schema'] != JUNIT_SIDECAR_SCHEMA:
        raise ValueError('unsupported or malformed JUnit sidecar manifest')
    for field in ('run_id', 'run_attempt', 'plan_sha256', 'shard_id', 'class'):
        if not isinstance(doc[field], str) or not doc[field]:
            raise ValueError(f'invalid JUnit sidecar field: {field}')
    if doc['class'] not in CLASSES or not re.fullmatch(r'[0-9a-f]{64}', doc['plan_sha256']):
        raise ValueError('invalid JUnit sidecar class or plan_sha256')
    if (not isinstance(doc['isolated_dirs'], list)
            or not all(isinstance(item, str) and item for item in doc['isolated_dirs'])):
        raise ValueError('invalid JUnit sidecar isolated_dirs')
    if not isinstance(doc['junit_files'], list):
        raise ValueError('invalid JUnit sidecar junit_files')
    if expected_class is not None and doc['class'] != expected_class:
        raise ValueError(f'JUnit sidecar class {doc["class"]!r} differs from {expected_class!r}')
    if expected_plan is not None and doc['plan_sha256'] != canonical_plan_sha256(expected_plan):
        raise ValueError('JUnit sidecar plan_sha256 differs from resolved plan')
    if expected_run_id is not None and doc['run_id'] != str(expected_run_id):
        raise ValueError('JUnit sidecar run_id mismatch')
    if expected_run_attempt is not None and doc['run_attempt'] != str(expected_run_attempt):
        raise ValueError('JUnit sidecar run_attempt mismatch')
    if expected_shard_id is not None and doc['shard_id'] != str(expected_shard_id):
        raise ValueError('JUnit sidecar shard_id mismatch')
    listed = {}
    for entry in doc['junit_files']:
        if not isinstance(entry, dict) or set(entry) != {'path', 'sha256', 'cases'}:
            raise ValueError('malformed JUnit sidecar file entry')
        name = entry['path']
        if not isinstance(name, str) or not name or Path(name).name != name:
            raise ValueError(f'invalid JUnit sidecar filename: {name!r}')
        if not isinstance(entry['sha256'], str) or not re.fullmatch(r'[0-9a-f]{64}', entry['sha256']):
            raise ValueError(f'invalid JUnit sidecar sha256 for {name}')
        if type(entry['cases']) is not int or entry['cases'] < 0:
            raise ValueError(f'invalid JUnit sidecar cases count for {name}')
        if name in listed:
            raise ValueError(f'duplicate JUnit sidecar file entry: {name}')
        listed[name] = entry
    if seen_names != set(listed):
        raise ValueError(f'JUnit sidecar file set mismatch: expected={sorted(listed)}, '
                         f'observed={sorted(seen_names)}')
    for path in paths:
        entry = listed[path.name]
        actual_sha = hashlib.sha256(path.read_bytes()).hexdigest()
        if actual_sha != entry['sha256']:
            raise ValueError(f'JUnit sidecar digest mismatch for {path.name}')
        actual_cases = len(list(ET.parse(path).getroot().iter('testcase')))
        if actual_cases != entry['cases']:
            raise ValueError(f'JUnit sidecar case count mismatch for {path.name}')
    return doc


def verify_junit_inventory_parity(junit_paths, inventory, kind, *, out=None, sidecar=None,
                                  expected_plan=None, expected_run_id=None,
                                  expected_run_attempt=None, expected_shard_id=None):
    """Verify authoritative JUnit isolation, sidecar metadata/digests, zero duplicate
    executions, and exact `(binary, test)` parity against `inventory.json`."""
    paths = [Path(p) for p in junit_paths]
    root_dir = _infer_evidence_root(paths, out)
    for path in paths:
        if is_isolated_junit_path(path, root_dir):
            raise ValueError(f'isolated JUnit path refused as authoritative evidence: {path}')
        if path.is_symlink() or not path.is_file():
            raise ValueError(f'non-regular or symlink JUnit path refused as authoritative evidence: {path}')
    if sidecar is not None:
        verify_junit_sidecar(
            sidecar, paths, out=root_dir, expected_plan=expected_plan, expected_class=kind,
            expected_run_id=expected_run_id, expected_run_attempt=expected_run_attempt,
            expected_shard_id=expected_shard_id,
        )
    cat = catalog()
    observed = set()
    duplicates = []
    for path in paths:
        if path.stem.startswith('feature-'):
            continue
        root = ET.parse(path).getroot()
        for suite in root.iter('testsuite'):
            for case in suite.findall('testcase'):
                if case.find('skipped') is not None:
                    continue
                binary = case.get('classname') or suite.get('name')
                if binary in cat['scripts']:
                    continue
                key = (binary, case.get('name'))
                if key in observed:
                    duplicates.append(key)
                observed.add(key)
    expected = {(e['binary'], e['test']) for e in inventory
                if e['class'] == kind and not e['ignored']}
    if duplicates or observed != expected:
        raise ValueError(
            f'{kind}: JUnit inventory parity mismatch; duplicates={sorted(duplicates)}; '
            f'missing={sorted(expected - observed)}; extra={sorted(observed - expected)}'
        )
    return observed


def _parse_source_run(raw_source_run):
    """Parse `--source-run` into `(expected_run_id, expected_run_attempt)`.
    Accepts `<run_id>`, `<run_id>/<attempt>`, or a GitHub Actions run URL, and falls back
    to `GITHUB_RUN_ATTEMPT` when `<attempt>` is omitted for the current `GITHUB_RUN_ID`."""
    value = raw_source_run.strip()
    if not value:
        raise ValueError('missing --source-run for JUnit sidecar verification')
    url_match = re.fullmatch(
        r'https://[^/]+/[^/]+/[^/]+/actions/runs/([^/]+)(?:/attempts/([^/]+))?',
        value,
    )
    if url_match:
        expected_run_id = url_match.group(1)
        expected_run_attempt = url_match.group(2)
    elif '/' in value:
        run_part, attempt_part = value.split('/', 1)
        if not run_part or not attempt_part or '/' in attempt_part:
            raise ValueError(f'invalid --source-run format: {raw_source_run!r}')
        expected_run_id, expected_run_attempt = run_part, attempt_part
    else:
        expected_run_id, expected_run_attempt = value, None
    if expected_run_attempt is None:
        env_run_id = (os.getenv('GITHUB_RUN_ID') or '').strip()
        env_attempt = (os.getenv('GITHUB_RUN_ATTEMPT') or '').strip()
        if env_run_id and expected_run_id == env_run_id and env_attempt:
            expected_run_attempt = env_attempt
    return expected_run_id, expected_run_attempt


def report(plan, junit_paths, step_paths=(), inventory=None, provenance=None, replay=False,
           evidence_root=None, *, evidence_roots=None):
    validate_plan(plan)
    cat = catalog()
    held = quarantine(cat)
    if not replay:
        check_channel_quarantine(plan, held=held, cat=cat)
    rows = {c: {'selected': c in plan['selected'], 'state': 'NO EVIDENCE' if c in plan['selected'] else 'NOT RUN', 'count': 0,
                'executed': 0, 'passed': 0, 'failed': 0, 'skipped': 0, 'not_run': None,
                'test_seconds': None, 'step_seconds': None} for c in CLASSES}
    seen, variants, missing, walls, steps, timings = set(), set(), [], [], [], []
    spec = importlib.util.spec_from_file_location('class_test_times', ROOT / 'scripts/test-time-report.py')
    reader = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(reader)
    patterns = reader.exclusive_patterns(ROOT / '.config/nextest.toml', True)
    root_dir = _infer_evidence_root(junit_paths, evidence_root) if evidence_roots is None else None
    for raw_path in junit_paths:
        path = Path(raw_path)
        path_root = (evidence_roots[os.path.abspath(str(raw_path))]
                     if evidence_roots is not None else root_dir)
        if is_isolated_junit_path(path, path_root):
            raise ValueError(f'{path}: isolated fixture/diagnostic JUnit cannot be reported as authoritative')
        if path.is_symlink() or not path.is_file():
            raise ValueError(f'{path}: non-regular or symlink JUnit path refused as authoritative evidence')
        root = ET.parse(path).getroot()
        if root.tag != 'testsuites':
            raise ValueError(f'{path}: expected testsuites JUnit root')
        cases = list(root.iter('testcase'))
        for attribute, count in [('tests', len(cases)),
                                 ('failures', sum(c.find('failure') is not None for c in cases)),
                                 ('errors', sum(c.find('error') is not None for c in cases)),
                                 ('skipped', sum(c.find('skipped') is not None for c in cases))]:
            if root.get(attribute) is not None and root.get(attribute) != str(count):
                raise ValueError(f'{path}: JUnit {attribute} count mismatch')
        walls.append({'path': str(raw_path), 'wall_seconds': duration(root.get('time'))})
        for suite in root.iter('testsuite'):
            for case in suite.findall('testcase'):
                binary = case.get('classname') or suite.get('name')
                name = case.get('name')
                key = binary, name
                variant = Path(path).stem if Path(path).stem.startswith('feature-') else 'default'
                if (*key, variant) in variants:
                    raise ValueError(f'duplicate JUnit identity {key}; supply one source run')
                variants.add((*key, variant))
                seen.add(key)
                if binary in cat['scripts']:
                    kind = cat['scripts'][binary]
                else:
                    kind = classify(binary, name, cat, held)
                if kind == QUARANTINED:
                    continue  # Excluded from every class row and timing estimate.
                row = rows[kind]
                row['count'] += 1
                skip = case.find('skipped') is not None
                failed = case.find('failure') is not None or case.find('error') is not None
                row['skipped'] += skip
                row['executed'] += not skip
                row['failed'] += failed and not skip
                row['passed'] += not failed and not skip
                seconds = duration(case.get('time'))
                if seconds is None:
                    missing.append(f'{binary}::{name}: missing time')
                else:
                    row['test_seconds'] = (row['test_seconds'] or 0) + seconds
                timings.append((kind, seconds, skip, any(p.search(name) for p in patterns),
                                binary not in cat['scripts'] and variant == 'default'))
                row['state'] = 'OBSERVED' if row['selected'] else 'NOT RUN (historical evidence only)'
    for kind, row in rows.items():
        if any(c == kind and seconds is None and not skip for c, seconds, skip, _, _eligible in timings):
            row['test_seconds'] = None
    for path in step_paths:
        for line in Path(path).read_text().splitlines():
            step = json.loads(line)
            if step['schema'] != 'af.ci-step/1':
                raise ValueError('unknown ci-step schema')
            steps.append(step)
    for step in steps:
        # Class runner emits a single outer interval; inner steps are retained separately.
        if step['label'] in {'class-' + c for c in CLASSES}:
            kind = step['label'][6:]
            rows[kind]['step_seconds'] = duration(step['elapsed_seconds'])
    if inventory is not None:
        for kind, row in rows.items():
            expected = {(e['binary'], e['test']) for e in inventory if e['class'] == kind}
            row['inventory_count'] = len(expected)
            row['not_run'] = len(expected - seen) if row['selected'] else len(expected)
            if row['selected']:
                missing += [f'{b}::{n}: no JUnit record' for b, n in sorted(expected - seen)]
    else:
        missing.append('no inventory supplied; omitted tests and not-run counts unknown')
    measured = [r['step_seconds'] for r in rows.values() if r['selected'] and r['step_seconds'] is not None]
    for row in rows.values():
        if row['test_seconds'] is not None:
            row['test_seconds'] = round(row['test_seconds'], 6)
    selected_count = len(plan['selected'])
    estimates = {}
    for profile, selected in [('functional+e2e', ['functional', 'e2e']), ('fast', FAST),
                              ('full', list(CLASSES)), ('perf-only', ['perf'])]:
        jobs = {}
        for kind in selected:
            cases = [(s, exclusive) for c, s, skip, exclusive, eligible in timings
                     if c == kind and not skip and eligible]
            if not cases or any(s is None for s, _ in cases):
                jobs[kind] = None
            else:
                exclusive = sum(s for s, e in cases if e)
                parallel = [s for s, e in cases if not e]
                jobs[kind] = exclusive + max(sum(parallel) / 4, max(parallel, default=0))
        estimates[profile] = {'classes': selected, 'test_only_job_seconds_lower_bound': jobs,
                              'parallel_test_wall_lower_bound': max(jobs.values()) if all(
                                  x is not None for x in jobs.values()) else None,
                              'assumed_threads': 4,
                              'scope': 'estimate from observed cases only; excludes builds, scripts, '
                                       'features, containers, missing tests and queue time; no savings claim'}
    return {'schema': 'af.test-class-report/1', 'plan': plan, 'provenance': provenance,
            'replay_estimate': replay, 'classes': rows, 'junit_runs': walls,
            'missing_data': missing, 'ci_steps': steps, 'replay_scenarios': estimates if replay else None,
            'parallel_class_critical_path_seconds': max(measured) if len(measured) == selected_count else None,
            'class_runner_seconds': sum(measured) if len(measured) == selected_count else None,
            'note': 'Critical path is max class job time, excludes queue/build/base/container unless included in '
                    'outer evidence; runner cost is sum, never wall savings. Historical replays are estimates. '
                    'JUnit test-seconds are not job wall time. Missing times remain unknown.'}


def summary(value):
    lines = ['### Validation classes', '', '| Class | State | Count | Executed | Passed | Failed | Skipped | Not run | Test seconds | Job seconds |',
             '| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |']
    for kind, row in value['classes'].items():
        vals = [kind, row['state']] + [str(row[k]) if row[k] is not None else 'unknown' for k in
                ('count', 'executed', 'passed', 'failed', 'skipped', 'not_run', 'test_seconds', 'step_seconds')]
        lines.append('| ' + ' | '.join(vals) + ' |')
    lines += ['', value['note'], '', f"Missing evidence entries: {len(value['missing_data'])}."]
    return '\n'.join(lines) + '\n'


@contextmanager
def _scoped_env(updates, unset=()):
    """Temporarily apply environment variables while preserving `call(command, label, stage)`'s
    3-argument signature for downstream callers and test doubles."""
    saved = {}
    for key in (*updates, *unset):
        saved[key] = os.environ.get(key)
    try:
        for key in unset:
            os.environ.pop(key, None)
        for key, value in updates.items():
            os.environ[key] = value
        yield
    finally:
        for key, previous in saved.items():
            if previous is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = previous


def call(command, label, stage='tests', *, env=None):
    subprocess.run([sys.executable, str(ROOT / 'scripts/ci-step.py'), '--stage', stage,
                    label, *command], check=True, cwd=ROOT, env=env)


def canonical_bytes(value):
    return (json.dumps(value, indent=2, sort_keys=True) + '\n').encode('utf-8')


def canonical_sha256(value):
    return hashlib.sha256(canonical_bytes(value)).hexdigest()


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open('rb') as stream:
        for chunk in iter(lambda: stream.read(65536), b''):
            digest.update(chunk)
    return digest.hexdigest()


def normalize_sha256(value):
    if not isinstance(value, str):
        raise ValueError(f'expected SHA-256 string, got {type(value).__name__}')
    trimmed = value.removeprefix('sha256:')
    if not re.fullmatch(r'[0-9a-f]{64}', trimmed):
        raise ValueError(f'invalid lowercase 64-hex SHA-256: {value!r}')
    return trimmed


def verified_test_binary(default_path=None, *, env=None):
    """Resolve and SHA-256 verify AF_TEST_BIN/AF_TEST_BIN_SHA256, failing closed on partial or
    mismatched overrides; fall back to `default_path` only when both env vars are unset."""
    source = os.environ if env is None else env
    bin_env = source.get('AF_TEST_BIN')
    sha_env = source.get('AF_TEST_BIN_SHA256')
    if bin_env is None and sha_env is None:
        if default_path is None:
            return None
        resolved = Path(default_path).resolve(strict=True)
        if not resolved.is_file():
            raise ValueError(f'default test binary is not a regular file: {resolved}')
        return resolved, sha256_file(resolved)
    if not bin_env or not sha_env:
        raise ValueError('AF_TEST_BIN and AF_TEST_BIN_SHA256 must both be set and non-empty')
    path = Path(bin_env)
    if not path.is_absolute():
        raise ValueError(f'AF_TEST_BIN must be an absolute path: {bin_env!r}')
    expected = normalize_sha256(sha_env)
    resolved = path.resolve(strict=True)
    if not resolved.is_file():
        raise ValueError(f'AF_TEST_BIN is not a regular file: {resolved}')
    actual = sha256_file(resolved)
    if actual != expected:
        raise ValueError(f'AF_TEST_BIN digest mismatch for {resolved}: expected {expected}, actual {actual}')
    return resolved, actual


def default_shard_count(context, platform, kind):
    """B2 channel/platform/class shard defaults (all 6 contexts explicitly accounted for)."""
    if kind not in CLASSES:
        raise ValueError(f'unknown test class: {kind!r}')
    if platform == 'macOS':
        if kind == 'e2e' and context in ('release', 'tagged_release'):
            return 2
        return 1
    if kind == 'functional':
        return 3
    if kind == 'e2e':
        return 6 if context in ('release_pr', 'release', 'tagged_release') else 4
    if kind == 'perf':
        return 2 if context in ('release', 'tagged_release') else 1
    return 1


def load_durations(path=None, value=None):
    """Validate and return (durations_doc, canonical_sha256)."""
    if value is None:
        source = DURATIONS if path is None else Path(path)
        value = read(source)
    if (not isinstance(value, dict)
            or set(value) != {'schema', 'default_seconds', 'durations'}
            or value['schema'] != DURATIONS_SCHEMA):
        raise ValueError('unsupported test durations document')
    default_sec = duration(value['default_seconds'])
    if default_sec is None or default_sec <= 0:
        raise ValueError('test durations default_seconds must be positive')
    raw_map = value['durations']
    if not isinstance(raw_map, dict):
        raise ValueError('test durations mapping must be an object')
    cleaned = {}
    for identity, seconds in raw_map.items():
        if not isinstance(identity, str) or not re.fullmatch(r'[A-Za-z0-9_:./-]+ [A-Za-z0-9_:]+', identity):
            raise ValueError(f'invalid test duration identity: {identity!r}')
        parsed = duration(seconds)
        if parsed is None:
            raise ValueError(f'missing duration for {identity!r}')
        cleaned[identity] = parsed
    normalized = {'schema': DURATIONS_SCHEMA, 'default_seconds': default_sec, 'durations': cleaned}
    return normalized, canonical_sha256(normalized)


def refresh_durations(junit_paths, *, output_path=None, existing=None):
    """Update duration table from JUnit XML `<testcase time="...">` observations."""
    if existing is None:
        base = {'schema': DURATIONS_SCHEMA, 'default_seconds': 1.0, 'durations': {}}
    else:
        base, _ = load_durations(value=existing)
    cat = catalog()
    samples = {}
    for path in junit_paths:
        root = ET.parse(path).getroot()
        if root.tag != 'testsuites':
            raise ValueError(f'{path}: expected testsuites JUnit root')
        for suite in root.iter('testsuite'):
            for case in suite.findall('testcase'):
                if case.find('skipped') is not None:
                    continue
                binary = case.get('classname') or suite.get('name') or ''
                name = case.get('name') or ''
                if not binary or not name or binary in cat['scripts']:
                    continue
                seconds = duration(case.get('time'))
                if seconds is None:
                    continue
                samples.setdefault(f'{binary} {name}', []).append(seconds)
    merged = dict(base['durations'])
    for identity, values in sorted(samples.items()):
        merged[identity] = round(sum(values) / len(values), 6)
    updated = {'schema': DURATIONS_SCHEMA, 'default_seconds': base['default_seconds'], 'durations': merged}
    validated, _ = load_durations(value=updated)
    if output_path is not None:
        write(output_path, validated)
    return validated


def lpt_assign(identities, shard_count, durations=None):
    """Deterministic Longest-Processing-Time-First bin packing with lexicographic tie-breaking."""
    if type(shard_count) is not int or shard_count < 1:
        raise ValueError(f'shard_count must be a positive integer, got {shard_count!r}')
    pairs = [(b, t) for b, t in identities]
    if len(set(pairs)) != len(pairs):
        raise ValueError('duplicate test identity in LPT input')
    if durations is None:
        default_sec, dur_map = 1.0, {}
    else:
        dur_doc, _ = load_durations(value=durations)
        default_sec, dur_map = dur_doc['default_seconds'], dur_doc['durations']

    def weight(item):
        return dur_map.get(f'{item[0]} {item[1]}', default_sec)

    ordered = sorted(pairs, key=lambda item: (-weight(item), item[0], item[1]))
    buckets = [[] for _ in range(shard_count)]
    loads = [0.0] * shard_count
    for item in ordered:
        target = min(range(shard_count), key=lambda idx: (loads[idx], len(buckets[idx]), idx))
        buckets[target].append(item)
        loads[target] += weight(item)
    return [(sorted(bucket), round(load, 6)) for bucket, load in zip(buckets, loads)]


def filterset_for_identities(entries, allowed_identities):
    """Generate an exact, strictly disjoint nextest filter for `allowed_identities`."""
    allowed = set(allowed_identities)
    grouped = {}
    for entry in entries:
        pair = (entry['binary'], entry['test'])
        if pair not in allowed:
            continue
        grouped.setdefault(entry['binary'], []).append(entry['test'])
    clauses = []
    for binary, names in sorted(grouped.items()):
        if not re.fullmatch(r'[A-Za-z0-9_:./-]+', binary):
            raise ValueError('unsupported binary identity')
        for name in names:
            if not re.fullmatch(r'[A-Za-z0-9_:]+', name):
                raise ValueError(f'unsupported test identity {name!r}')
        patterns = [re.escape(name) + '$' for name in sorted(names)]
        clauses.append(f'(binary_id(={binary}) & test(/^({"|".join(patterns)})/))')
    return ' | '.join(clauses) or 'none()'


def parse_shard_overrides(items):
    overrides = {}
    for item in items or ():
        kind, sep, raw = item.partition('=')
        if not sep or kind not in CLASSES or not raw.isdigit() or int(raw) < 1:
            raise ValueError(f'invalid --shards override {item!r}; expected CLASS=N with N>=1')
        overrides[kind] = int(raw)
    return overrides


def default_shard_matrix(plan, platforms, *, runner_map=None, shard_overrides=None):
    """Pre-build matrix shape for (platform, class, shard_id); post-archive LPT populates each shard."""
    validate_plan(plan)
    runners = runner_map or {'Linux': 'ubuntu-latest', 'macOS': 'macos-latest'}
    include = []
    for platform in platforms:
        runner = runners.get(platform, 'macos-latest' if platform == 'macOS' else 'ubuntu-latest')
        for kind in plan['selected']:
            count = (shard_overrides or {}).get(kind, default_shard_count(plan['context'], platform, kind))
            for shard_id in range(count):
                include.append({
                    'os': runner,
                    'platform': platform,
                    'class': kind,
                    'shard_id': shard_id,
                    'shard_count': count,
                })
    return {'include': include}


def build_shard_plan(plan, entries, platform, archive_manifest, archive_manifest_sha256,
                     inventory_sha256, *, durations_doc=None, durations_sha256=None,
                     shard_overrides=None, cat=None, runner_os=None, exact_shard_counts=False):
    """Build the versioned post-archive execution plan binding archive, inventory, duration table,
    and deterministic LPT shard assignments (assigning Python scripts & feature variants once)."""
    validate_plan(plan)
    cat = cat or catalog()
    if durations_doc is None:
        durations_doc, durations_sha256 = load_durations()
    else:
        durations_doc, computed_dur_sha = load_durations(value=durations_doc)
        if durations_sha256 is None:
            durations_sha256 = computed_dur_sha
    runner = runner_os or ('macos-latest' if platform == 'macOS' else 'ubuntu-latest')
    classes_out = {}
    matrix_include = []
    for kind in plan['selected']:
        runnable = sorted({(e['binary'], e['test']) for e in entries
                           if e['class'] == kind and not e['ignored']})
        if not runnable:
            raise ValueError(f'{kind}: no runnable Rust tests')
        requested = (shard_overrides or {}).get(kind, default_shard_count(plan['context'], platform, kind))
        effective = requested if exact_shard_counts else max(1, min(requested, len(runnable)))
        assigned = lpt_assign(runnable, effective, durations_doc)
        class_scripts = sorted(s for s, primary in cat['scripts'].items()
                               if primary == kind and s not in cat['always_on_scripts'])
        feature_variants = [label for label, _, _ in PERF_VARIANTS] if kind == 'perf' else []
        shards = []
        for shard_id, (tests, est_seconds) in enumerate(assigned):
            shard_scripts = class_scripts if shard_id == 0 else []
            shard_features = feature_variants if shard_id == 0 else []
            manifest_payload = {
                'class': kind,
                'shard_id': shard_id,
                'shard_count': effective,
                'tests': [[b, t] for b, t in tests],
                'python_scripts': shard_scripts,
                'feature_variants': shard_features,
            }
            shards.append({
                **manifest_payload,
                'estimated_seconds': est_seconds,
                'manifest_sha256': canonical_sha256(manifest_payload),
            })
            matrix_include.append({
                'os': runner,
                'platform': platform,
                'class': kind,
                'shard_id': shard_id,
                'shard_count': effective,
            })
        classes_out[kind] = {
            'shard_count': effective,
            'expected_test_count': len(runnable),
            'shards': shards,
        }
    return {
        'schema': SHARD_PLAN_SCHEMA,
        'platform': platform,
        'plan': plan,
        'plan_sha256': canonical_sha256(plan),
        'archive_manifest_sha256': archive_manifest_sha256,
        'inventory_sha256': inventory_sha256,
        'durations_sha256': durations_sha256,
        'af_binary_sha256': archive_manifest['af_binary']['sha256'],
        'classes': classes_out,
        'matrix': {'include': matrix_include},
    }


def _safe_archive_path(archive_dir, relative_path):
    base = Path(archive_dir).resolve()
    candidate = (base / relative_path)
    if candidate.is_symlink():
        raise ValueError(f'archive entry must not be a symlink: {relative_path}')
    resolved = candidate.resolve(strict=True)
    if not resolved.is_relative_to(base) or not resolved.is_file():
        raise ValueError(f'archive entry escapes archive root or is not a file: {relative_path}')
    return resolved


def verify_archive_manifest(manifest_path, archive_dir, *, expected_plan=None, expected_platform=None):
    """Fail-closed verification of archive-manifest.json and every referenced artifact byte digest."""
    manifest = read(manifest_path)
    required = {'schema', 'platform', 'plan_sha256', 'rustc_version',
                'archive', 'af_binary', 'inventory', 'feature_archives'}
    if not isinstance(manifest, dict) or set(manifest) != required or manifest['schema'] != ARCHIVE_MANIFEST_SCHEMA:
        raise ValueError('unsupported or malformed archive manifest')
    if not isinstance(manifest['platform'], str) or not manifest['platform']:
        raise ValueError('archive manifest platform must be a non-empty string')
    if not isinstance(manifest['rustc_version'], str) or not manifest['rustc_version']:
        raise ValueError('archive manifest rustc_version must be a non-empty string')
    if expected_platform is not None and manifest['platform'] != expected_platform:
        raise ValueError(f'archive manifest platform mismatch: expected {expected_platform}, got {manifest["platform"]}')
    if expected_plan is not None and manifest['plan_sha256'] != canonical_sha256(expected_plan):
        raise ValueError('archive manifest plan_sha256 differs from active plan')

    def check_entry(entry, label):
        if not isinstance(entry, dict) or set(entry) != {'path', 'sha256'}:
            raise ValueError(f'invalid archive manifest entry for {label}')
        path = _safe_archive_path(archive_dir, entry['path'])
        expected = normalize_sha256(entry['sha256'])
        actual = sha256_file(path)
        if actual != expected:
            raise ValueError(f'archive manifest digest mismatch for {label}: expected {expected}, actual {actual}')
        return path, actual

    check_entry(manifest['archive'], 'archive')
    check_entry(manifest['af_binary'], 'af_binary')
    check_entry(manifest['inventory'], 'inventory')
    if not isinstance(manifest['feature_archives'], dict):
        raise ValueError('invalid feature_archives mapping in archive manifest')
    for label, feat in manifest['feature_archives'].items():
        if not isinstance(feat, dict) or set(feat) != {'features', 'archive', 'inventory'}:
            raise ValueError(f'invalid feature archive entry: {label}')
        check_entry(feat['archive'], f'feature-{label}-archive')
        check_entry(feat['inventory'], f'feature-{label}-inventory')
    return manifest


def build_test_archive(plan, out, platform, *, durations_path=None, shard_overrides=None,
                       runner_os=None, exact_shard_counts=True):
    """Compile workspace test archive + af binary once, generate archive-consistent inventory,
    and emit archive-manifest.json and post-archive shard-plan.json."""
    validate_plan(plan)
    audit_source()
    out = Path(out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    archive_file = out / 'af-tests.tar.zst'
    subprocess.run(['cargo', 'nextest', 'archive', '--workspace', '--locked',
                    '--archive-file', str(archive_file)], check=True, cwd=ROOT)
    subprocess.run(['cargo', 'build', '--locked', '--bin', 'af'], check=True, cwd=ROOT)
    target_dir = Path(os.environ.get('CARGO_TARGET_DIR') or ROOT / 'target')
    built_af = target_dir / 'debug' / 'af'
    if not built_af.is_file():
        raise ValueError(f'expected compiled af binary at {built_af}')
    staged_af = out / 'bin' / 'af'
    staged_af.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(built_af, staged_af)
    list_file = out / 'nextest-list.json'
    with list_file.open('w') as stream:
        subprocess.run(['cargo', 'nextest', 'list', '--archive-file', str(archive_file),
                        '--workspace-remap', '.', '--message-format', 'json'],
                       stdout=stream, check=True, cwd=ROOT)
    feature_archives = {}
    if 'perf' in plan['selected']:
        for label, features, _ in PERF_VARIANTS:
            feat_archive = out / f'af-tests-feature-{label}.tar.zst'
            feat_list = out / f'feature-{label}-list.json'
            subprocess.run(['cargo', 'nextest', 'archive', '--workspace', '--locked',
                            '--features', features, '--archive-file', str(feat_archive)],
                           check=True, cwd=ROOT)
            with feat_list.open('w') as stream:
                subprocess.run(['cargo', 'nextest', 'list', '--archive-file', str(feat_archive),
                                '--workspace-remap', '.', '--message-format', 'json'],
                               stdout=stream, check=True, cwd=ROOT)
            feature_archives[label] = {
                'features': features,
                'archive': {'path': feat_archive.name, 'sha256': sha256_file(feat_archive)},
                'inventory': {'path': feat_list.name, 'sha256': sha256_file(feat_list)},
            }
    rustc_v = subprocess.check_output(['rustc', '-vV'], text=True, cwd=ROOT).strip()
    entries = partition(read(list_file))
    write(out / 'inventory.json', entries)
    manifest = {
        'schema': ARCHIVE_MANIFEST_SCHEMA,
        'platform': platform,
        'plan_sha256': canonical_sha256(plan),
        'rustc_version': rustc_v,
        'archive': {'path': archive_file.name, 'sha256': sha256_file(archive_file)},
        'af_binary': {'path': 'bin/af', 'sha256': sha256_file(staged_af)},
        'inventory': {'path': list_file.name, 'sha256': sha256_file(list_file)},
        'feature_archives': feature_archives,
    }
    manifest_path = out / 'archive-manifest.json'
    write(manifest_path, manifest)
    manifest_sha = sha256_file(manifest_path)
    durations_doc, durations_sha = load_durations(durations_path)
    shard_plan = build_shard_plan(
        plan, entries, platform, manifest, manifest_sha, manifest['inventory']['sha256'],
        durations_doc=durations_doc, durations_sha256=durations_sha,
        shard_overrides=shard_overrides, runner_os=runner_os,
        exact_shard_counts=exact_shard_counts,
    )
    write(out / 'shard-plan.json', shard_plan)
    return manifest, shard_plan


def parse_junit_identities(junit_path):
    """Return ordered list (preserving duplicates) of non-skipped (binary, test) identities."""
    root = ET.parse(junit_path).getroot()
    if root.tag != 'testsuites':
        raise ValueError(f'{junit_path}: expected testsuites JUnit root')
    identities = []
    for suite in root.iter('testsuite'):
        for case in suite.findall('testcase'):
            if case.find('skipped') is not None:
                continue
            binary = case.get('classname') or suite.get('name') or ''
            name = case.get('name') or ''
            identities.append((binary, name))
    return identities


def run_shard(plan, kind, shard_id, out, threads, *, archive_dir, manifest_path=None,
              shard_plan_path=None, workspace_remap=None, development_preflight=False,
              executable_override=None, executable_sha256=None, expected_platform=None):
    """Execute exactly one LPT shard from a verified nextest archive with verified AF_TEST_BIN."""
    validate_plan(plan)
    audit_source()
    if kind not in plan['selected']:
        raise ValueError(f'{kind} is NOT RUN in this plan')
    archive_dir = Path(archive_dir).resolve()
    manifest_file = Path(manifest_path).resolve() if manifest_path else archive_dir / 'archive-manifest.json'
    shard_plan_file = Path(shard_plan_path).resolve() if shard_plan_path else archive_dir / 'shard-plan.json'
    manifest = verify_archive_manifest(manifest_file, archive_dir, expected_plan=plan,
                                       expected_platform=expected_platform)
    shard_plan = read(shard_plan_file)
    if (not isinstance(shard_plan, dict) or shard_plan.get('schema') != SHARD_PLAN_SCHEMA
            or shard_plan.get('plan') != plan):
        raise ValueError('shard plan schema or plan mismatch')
    if shard_plan.get('platform') != manifest['platform']:
        raise ValueError('shard plan platform differs from archive-manifest.json')
    if shard_plan.get('archive_manifest_sha256') != sha256_file(manifest_file):
        raise ValueError('shard plan archive_manifest_sha256 differs from archive-manifest.json')
    if shard_plan.get('inventory_sha256') != manifest['inventory']['sha256']:
        raise ValueError('shard plan inventory_sha256 differs from archive-manifest.json')
    if shard_plan.get('af_binary_sha256') != manifest['af_binary']['sha256']:
        raise ValueError('shard plan af_binary_sha256 differs from archive-manifest.json')
    class_spec = shard_plan['classes'].get(kind)
    if not class_spec or not (0 <= shard_id < class_spec['shard_count']):
        raise ValueError(f'invalid shard_id {shard_id} for class {kind}')
    shard = class_spec['shards'][shard_id]
    if shard['shard_id'] != shard_id or shard['shard_count'] != class_spec['shard_count']:
        raise ValueError(f'corrupt shard descriptor for {kind} shard {shard_id}')
    expected_manifest_sha = canonical_sha256({
        'class': kind,
        'shard_id': shard_id,
        'shard_count': class_spec['shard_count'],
        'tests': shard['tests'],
        'python_scripts': shard['python_scripts'],
        'feature_variants': shard['feature_variants'],
    })
    if shard['manifest_sha256'] != expected_manifest_sha:
        raise ValueError(f'shard manifest digest mismatch for {kind} shard {shard_id}')

    if executable_override is not None or executable_sha256 is not None:
        verified_bin, verified_sha = verified_test_binary(env={
            'AF_TEST_BIN': str(executable_override) if executable_override is not None else '',
            'AF_TEST_BIN_SHA256': executable_sha256 or '',
        })
    else:
        staged_bin = _safe_archive_path(archive_dir, manifest['af_binary']['path'])
        verified_bin, verified_sha = verified_test_binary(env={
            'AF_TEST_BIN': str(staged_bin),
            'AF_TEST_BIN_SHA256': manifest['af_binary']['sha256'],
        })

    child_env = dict(os.environ, AF_TEST_BIN=str(verified_bin), AF_TEST_BIN_SHA256=verified_sha)
    out = Path(out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    for path in [*out.glob('*.xml'), out / 'shard-receipt.json', out / 'report.json']:
        path.unlink(missing_ok=True)
    write(out / 'plan.json', plan)
    call([sys.executable, 'scripts/test-class-python.py', 'test-gate-owner.py',
          str(out / 'test-gate-owner.py.xml')], 'gate-owner', 'preflight', env=child_env)

    inventory_path = _safe_archive_path(archive_dir, manifest['inventory']['path'])
    entries = partition(read(inventory_path))
    write(out / 'inventory.json', entries)
    expected_tests = {(b, t) for b, t in shard['tests']}
    expression = filterset_for_identities(entries, expected_tests)
    remap = str(Path(workspace_remap).resolve() if workspace_remap else ROOT)
    archive_path = _safe_archive_path(archive_dir, manifest['archive']['path'])

    def archive_rust_run(archive_file_path, expr, label, destination, expected_set):
        shared = (Path(os.environ['AF_GATE_NEXTEST_RUN']) / 'store/ci/junit.xml'
                  if os.getenv('AF_GATE_NEXTEST_RUN') else ROOT / 'target/nextest/ci/junit.xml')
        shared.unlink(missing_ok=True)
        filter_path = out / (label + '-filterset.txt')
        filter_path.write_text(expr)
        try:
            call([sys.executable, 'scripts/nextest-gate.py',
                  '--archive-file', str(archive_file_path),
                  '--workspace-remap', remap,
                  '--profile', 'ci', '--test-threads', str(threads),
                  '--filterset-file', str(filter_path)], label, env=child_env)
        finally:
            if shared.is_file():
                shutil.copyfile(shared, destination)
        if not destination.is_file():
            raise ValueError(f'{label}: no JUnit execution evidence')
        observed_list = parse_junit_identities(destination)
        if len(observed_list) != len(set(observed_list)):
            raise ValueError(f'{label}: duplicate test execution within shard')
        observed_set = set(observed_list)
        if observed_set != expected_set:
            raise ValueError(f'{label}: execution inventory mismatch; missing={sorted(expected_set - observed_set)}; '
                             f'extra={sorted(observed_set - expected_set)}')
        return sorted(observed_set)

    failure = None
    observed_main = []
    observed_features = {}
    try:
        for script in shard['python_scripts']:
            call([sys.executable, 'scripts/test-class-python.py', script,
                  str(out / (script + '.xml'))], Path(script).stem, env=child_env)
        if kind == 'perf' and shard_id == 0:
            call([sys.executable, 'scripts/performance/schemas.py'], 'performance-schemas', env=child_env)
            mode = '--development-preflight' if development_preflight else '--preflight'
            call([sys.executable, 'scripts/performance/cli.py', 'harness-digest', mode],
                 'performance-kernel-harness', env=child_env)
        if expected_tests:
            observed_main = archive_rust_run(
                archive_path, expression, f'rust-{kind}-shard-{shard_id}', out / 'rust.xml', expected_tests)
        else:
            observed_main = []
        if kind == 'perf' and shard['feature_variants']:
            variant_map = {label: (features, expr) for label, features, expr in PERF_VARIANTS}
            for label in shard['feature_variants']:
                feat_meta = manifest['feature_archives'].get(label)
                if not feat_meta:
                    raise ValueError(f'missing feature archive {label!r} in archive manifest')
                feat_archive = _safe_archive_path(archive_dir, feat_meta['archive']['path'])
                feat_list = _safe_archive_path(archive_dir, feat_meta['inventory']['path'])
                feat_entries = partition(read(feat_list))
                binary, pattern = FEATURE_SELECTORS[label]
                feat_expected = {(e['binary'], e['test']) for e in feat_entries
                                 if e['binary'] == binary and pattern in e['test'] and not e['ignored']}
                if not feat_expected:
                    raise ValueError(f'feature-{label}: no runnable tests')
                if any(e['class'] != 'perf' for e in feat_entries if (e['binary'], e['test']) in feat_expected):
                    raise ValueError(f'feature-{label}: selector crosses the primary class catalog')
                _, feat_expr = variant_map[label]
                observed_features[label] = archive_rust_run(
                    feat_archive, feat_expr, f'feature-{label}',
                    out / f'feature-{label}.xml', feat_expected)
    except subprocess.CalledProcessError as error:
        failure = error
    finally:
        result = report(plan, sorted(out.glob('*.xml')), inventory=entries,
                        provenance={'sha': plan['sha'], 'run_id': os.getenv('GITHUB_RUN_ID'),
                                    'shard_id': shard_id, 'executable_sha256': verified_sha})
        write(out / 'report.json', result)
    if failure:
        raise failure
    receipt = {
        'schema': SHARD_RECEIPT_SCHEMA,
        'plan': plan,
        'platform': shard_plan['platform'],
        'class': kind,
        'shard_id': shard_id,
        'shard_count': class_spec['shard_count'],
        'shard_plan_sha256': sha256_file(shard_plan_file),
        'manifest_sha256': shard['manifest_sha256'],
        'executable_sha256': verified_sha,
        'observed_tests': [[b, t] for b, t in observed_main],
        'feature_variants': {label: [[b, t] for b, t in pairs] for label, pairs in observed_features.items()},
        'status': 'success',
    }
    write(out / 'shard-receipt.json', receipt)
    return receipt


def _safe_metadata_file(directory, relative_path, label):
    if not isinstance(relative_path, str) or not relative_path:
        raise ValueError(f'invalid {label} path: {relative_path!r}')
    try:
        return _safe_archive_path(directory, relative_path)
    except FileNotFoundError:
        raise ValueError(f'missing {label}: {relative_path}') from None


def verify_shards(plan, directory, platforms, *, shard_overrides=None):
    """Verify exact per-shard membership, intra-shard multiplicity, pairwise disjointness,
    cryptographic archive/inventory binding, script & feature-variant coverage, and exact
    union completeness across all shards for every (platform, class)."""
    validate_plan(plan)
    plan_sha = canonical_sha256(plan)
    cat = catalog()
    root = Path(directory)
    plans_by_platform = {}
    for path in sorted(root.rglob('shard-plan.json')):
        sp = read(path)
        if not isinstance(sp, dict) or sp.get('schema') != SHARD_PLAN_SCHEMA:
            raise ValueError(f'unsupported shard plan: {path}')
        if sp.get('plan') != plan or sp.get('plan_sha256') != plan_sha:
            raise ValueError(f'shard plan does not match active plan: {path}')
        plat = sp.get('platform')
        if plat in plans_by_platform:
            if plans_by_platform[plat][0] != sp:
                raise ValueError(f'conflicting shard plans for platform {plat}')
        else:
            plans_by_platform[plat] = (sp, sha256_file(path), path.parent)
    missing_platforms = sorted(set(platforms) - set(plans_by_platform))
    if missing_platforms:
        raise ValueError(f'missing shard-plan.json for platforms: {missing_platforms}')

    receipts_by_key = {}
    for path in sorted(root.rglob('shard-receipt.json')):
        rec = read(path)
        required = {'schema', 'plan', 'platform', 'class', 'shard_id', 'shard_count',
                    'shard_plan_sha256', 'manifest_sha256', 'executable_sha256',
                    'observed_tests', 'feature_variants', 'status'}
        if not isinstance(rec, dict) or set(rec) != required or rec['schema'] != SHARD_RECEIPT_SCHEMA:
            raise ValueError(f'unknown shard receipt shape: {path}')
        if rec['plan'] != plan or rec['status'] != 'success':
            raise ValueError(f'invalid shard receipt: {path}')
        key = (rec['platform'], rec['class'], rec['shard_id'])
        if key in receipts_by_key:
            raise ValueError(f'duplicate shard receipt for {key}: {path}')
        receipts_by_key[key] = (rec, path)

    required_manifest = {'schema', 'platform', 'plan_sha256', 'rustc_version',
                         'archive', 'af_binary', 'inventory', 'feature_archives'}
    expected_keys = set()
    for platform in platforms:
        sp, sp_sha, sp_dir = plans_by_platform[platform]
        manifest_meta = _safe_metadata_file(
            sp_dir, 'archive-manifest.json', f'archive-manifest.json for {platform}')
        manifest = read(manifest_meta)
        if (not isinstance(manifest, dict) or set(manifest) != required_manifest
                or manifest['schema'] != ARCHIVE_MANIFEST_SCHEMA
                or manifest['platform'] != platform
                or manifest['plan_sha256'] != plan_sha):
            raise ValueError(f'archive-manifest.json mismatch for {platform}')
        if sp.get('archive_manifest_sha256') != sha256_file(manifest_meta):
            raise ValueError(f'shard-plan archive_manifest_sha256 mismatch for {platform}')
        arc_meta = manifest['archive']
        if (not isinstance(arc_meta, dict) or set(arc_meta) != {'path', 'sha256'}
                or not isinstance(arc_meta['path'], str) or not arc_meta['path']):
            raise ValueError(f'invalid archive metadata in archive-manifest.json for {platform}')
        normalize_sha256(arc_meta['sha256'])
        af_bin_meta = manifest['af_binary']
        if not isinstance(af_bin_meta, dict) or set(af_bin_meta) != {'path', 'sha256'}:
            raise ValueError(f'invalid af_binary metadata in archive-manifest.json for {platform}')
        af_bin_sha = normalize_sha256(af_bin_meta['sha256'])
        if sp.get('af_binary_sha256') != af_bin_sha:
            raise ValueError(f'shard-plan af_binary_sha256 mismatch for {platform}')

        inv_meta = manifest['inventory']
        if not isinstance(inv_meta, dict) or set(inv_meta) != {'path', 'sha256'}:
            raise ValueError(f'invalid inventory metadata in archive-manifest.json for {platform}')
        inv_sha = normalize_sha256(inv_meta['sha256'])
        if sp.get('inventory_sha256') != inv_sha:
            raise ValueError(f'shard-plan inventory_sha256 mismatch for {platform}')
        inv_path = _safe_metadata_file(
            sp_dir, inv_meta['path'], f'hashed archive inventory for {platform}')
        actual_inv_sha = sha256_file(inv_path)
        if actual_inv_sha != inv_sha:
            raise ValueError(f'archive inventory digest mismatch for {platform}: '
                             f'expected {inv_sha}, actual {actual_inv_sha}')
        inv_entries = partition(read(inv_path))

        feature_archives = manifest['feature_archives']
        if not isinstance(feature_archives, dict):
            raise ValueError(f'invalid feature_archives in archive-manifest.json for {platform}')
        expected_feature_tests = {}
        if 'perf' in plan['selected']:
            expected_feat_labels = {label for label, _, _ in PERF_VARIANTS}
            if set(feature_archives) != expected_feat_labels:
                raise ValueError(f'archive-manifest.json feature_archives mismatch for {platform}: '
                                 f'expected {sorted(expected_feat_labels)}, got {sorted(feature_archives)}')
            for label, expected_features, _ in PERF_VARIANTS:
                feat_meta = feature_archives[label]
                if (not isinstance(feat_meta, dict)
                        or set(feat_meta) != {'features', 'archive', 'inventory'}
                        or feat_meta['features'] != expected_features):
                    raise ValueError(f'invalid feature-{label} metadata in archive-manifest.json for {platform}')
                feat_arc_meta = feat_meta['archive']
                if (not isinstance(feat_arc_meta, dict) or set(feat_arc_meta) != {'path', 'sha256'}
                        or not isinstance(feat_arc_meta['path'], str) or not feat_arc_meta['path']):
                    raise ValueError(f'invalid feature-{label} archive metadata for {platform}')
                normalize_sha256(feat_arc_meta['sha256'])
                feat_inv_meta = feat_meta['inventory']
                if not isinstance(feat_inv_meta, dict) or set(feat_inv_meta) != {'path', 'sha256'}:
                    raise ValueError(f'invalid feature-{label} inventory metadata for {platform}')
                feat_inv_sha = normalize_sha256(feat_inv_meta['sha256'])
                feat_inv_path = _safe_metadata_file(
                    sp_dir, feat_inv_meta['path'], f'feature-{label} inventory for {platform}')
                actual_feat_sha = sha256_file(feat_inv_path)
                if actual_feat_sha != feat_inv_sha:
                    raise ValueError(f'feature-{label} inventory digest mismatch for {platform}: '
                                     f'expected {feat_inv_sha}, actual {actual_feat_sha}')
                feat_entries = partition(read(feat_inv_path))
                binary, pattern = FEATURE_SELECTORS[label]
                feat_expected = {(e['binary'], e['test']) for e in feat_entries
                                 if e['binary'] == binary and pattern in e['test'] and not e['ignored']}
                if not feat_expected:
                    raise ValueError(f'feature-{label}: no runnable tests in archive inventory for {platform}')
                if any(e['class'] != 'perf' for e in feat_entries
                       if (e['binary'], e['test']) in feat_expected):
                    raise ValueError(f'feature-{label}: selector crosses the primary class catalog')
                expected_feature_tests[label] = feat_expected

        if not isinstance(sp.get('classes'), dict) or set(sp['classes']) != set(plan['selected']):
            raise ValueError(f'shard plan classes differ from selected plan on {platform}')
        for kind in plan['selected']:
            class_spec = sp['classes'][kind]
            shard_count = class_spec.get('shard_count')
            expected_shard_count = (shard_overrides or {}).get(
                kind, default_shard_count(plan['context'], platform, kind))
            if (type(shard_count) is not int or shard_count != expected_shard_count
                    or len(class_spec.get('shards', ())) != expected_shard_count):
                raise ValueError(f'shard_count mismatch for ({platform}, {kind}): '
                                 f'expected {expected_shard_count}, got {shard_count}')
            expected_scripts = sorted(s for s, primary in cat['scripts'].items()
                                      if primary == kind and s not in cat['always_on_scripts'])
            expected_variants = [label for label, _, _ in PERF_VARIANTS] if kind == 'perf' else []
            seen_scripts = []
            seen_variants = []
            expected_union = set()
            observed_by_shard = []
            for shard_id, shard in enumerate(class_spec['shards']):
                key = (platform, kind, shard_id)
                expected_keys.add(key)
                if (not isinstance(shard, dict)
                        or shard.get('class') != kind
                        or shard.get('shard_id') != shard_id
                        or shard.get('shard_count') != shard_count):
                    raise ValueError(f'corrupt shard descriptor for {key}')
                shard_scripts = shard.get('python_scripts')
                if (not isinstance(shard_scripts, list)
                        or not all(isinstance(s, str) for s in shard_scripts)
                        or len(shard_scripts) != len(set(shard_scripts))):
                    raise ValueError(f'invalid python_scripts list for shard {key}')
                if set(seen_scripts) & set(shard_scripts):
                    raise ValueError(f'duplicate python_scripts across shards for ({platform}, {kind})')
                seen_scripts.extend(shard_scripts)
                shard_variants = shard.get('feature_variants')
                if (not isinstance(shard_variants, list)
                        or not all(isinstance(v, str) for v in shard_variants)
                        or len(shard_variants) != len(set(shard_variants))):
                    raise ValueError(f'invalid feature_variants list for shard {key}')
                if set(seen_variants) & set(shard_variants):
                    raise ValueError(f'duplicate feature_variants across shards for ({platform}, {kind})')
                seen_variants.extend(shard_variants)
                expected_manifest_sha = canonical_sha256({
                    'class': kind,
                    'shard_id': shard_id,
                    'shard_count': shard_count,
                    'tests': shard['tests'],
                    'python_scripts': shard_scripts,
                    'feature_variants': shard_variants,
                })
                if shard.get('manifest_sha256') != expected_manifest_sha:
                    raise ValueError(f'shard manifest_sha256 mismatch for {key}')
                if key not in receipts_by_key:
                    raise ValueError(f'missing shard receipt for {key}')
                rec, rec_path = receipts_by_key[key]
                if rec['shard_count'] != shard_count:
                    raise ValueError(f'shard_count mismatch for {key}')
                if rec['shard_plan_sha256'] != sp_sha:
                    raise ValueError(f'shard_plan_sha256 mismatch for {key}')
                if rec['manifest_sha256'] != expected_manifest_sha:
                    raise ValueError(f'manifest_sha256 mismatch for {key}')
                if rec['executable_sha256'] != af_bin_sha:
                    raise ValueError(f'executable_sha256 mismatch for {key}')
                rec_list = [(b, t) for b, t in rec['observed_tests']]
                if len(rec_list) != len(set(rec_list)):
                    raise ValueError(f'duplicate test execution within shard {key}')
                shard_test_list = [(b, t) for b, t in shard['tests']]
                if len(shard_test_list) != len(set(shard_test_list)):
                    raise ValueError(f'duplicate test assignment within shard {key}')
                expected_shard_set = set(shard_test_list)
                junit_path = rec_path.parent / 'rust.xml'
                if expected_shard_set:
                    if not junit_path.is_file():
                        raise ValueError(f'missing JUnit rust.xml for non-empty shard {key}')
                    junit_list = parse_junit_identities(junit_path)
                    if len(junit_list) != len(set(junit_list)):
                        raise ValueError(f'duplicate test execution in JUnit for shard {key}')
                    if set(junit_list) != set(rec_list):
                        raise ValueError(f'JUnit observed tests disagree with receipt for shard {key}')
                elif junit_path.is_file() and parse_junit_identities(junit_path):
                    raise ValueError(f'unexpected JUnit executions in empty shard {key}')
                if set(rec_list) != expected_shard_set:
                    raise ValueError(f'shard {key} observed tests differ from assigned shard manifest')
                # Verify feature-variant receipts & JUnit evidence against verified feature inventories.
                rec_features = rec['feature_variants']
                if not isinstance(rec_features, dict) or set(rec_features) != set(shard_variants):
                    raise ValueError(f'feature_variants mismatch for shard {key}')
                for feat_label in shard_variants:
                    if feat_label not in expected_feature_tests:
                        raise ValueError(f'unexpected feature variant {feat_label!r} for shard {key}')
                    feat_rec_list = [(b, t) for b, t in rec_features[feat_label]]
                    if not feat_rec_list or len(feat_rec_list) != len(set(feat_rec_list)):
                        raise ValueError(f'invalid feature-{feat_label} receipt list for shard {key}')
                    feat_xml = rec_path.parent / f'feature-{feat_label}.xml'
                    if not feat_xml.is_file():
                        raise ValueError(f'missing JUnit feature-{feat_label}.xml for shard {key}')
                    feat_xml_list = parse_junit_identities(feat_xml)
                    if len(feat_xml_list) != len(set(feat_xml_list)):
                        raise ValueError(f'duplicate execution in feature-{feat_label}.xml for shard {key}')
                    if set(feat_xml_list) != set(feat_rec_list):
                        raise ValueError(f'feature-{feat_label}.xml disagrees with receipt for shard {key}')
                    if set(feat_rec_list) != expected_feature_tests[feat_label]:
                        raise ValueError(
                            f'feature-{feat_label} observed tests disagree with archive inventory for shard {key}: '
                            f'missing={sorted(expected_feature_tests[feat_label] - set(feat_rec_list))}, '
                            f'extra={sorted(set(feat_rec_list) - expected_feature_tests[feat_label])}')
                expected_union |= expected_shard_set
                observed_by_shard.append((shard_id, set(rec_list)))

            if sorted(seen_scripts) != expected_scripts:
                raise ValueError(
                    f'python_scripts coverage mismatch for ({platform}, {kind}): '
                    f'missing={sorted(set(expected_scripts) - set(seen_scripts))}, '
                    f'extra={sorted(set(seen_scripts) - set(expected_scripts))}')
            if set(seen_variants) != set(expected_variants) or len(seen_variants) != len(expected_variants):
                raise ValueError(
                    f'feature_variants coverage mismatch for ({platform}, {kind}): '
                    f'expected={expected_variants}, got={seen_variants}')

            # Pairwise disjointness across all shards of (platform, kind)
            for i in range(len(observed_by_shard)):
                for j in range(i + 1, len(observed_by_shard)):
                    overlap = observed_by_shard[i][1] & observed_by_shard[j][1]
                    if overlap:
                        raise ValueError(f'duplicate execution across shards ({platform}, {kind}) '
                                         f'{i} and {j}: {sorted(overlap)}')
            # Exact union completeness against shard plan and SHA-256-verified archive inventory
            observed_union = set().union(*(s for _, s in observed_by_shard))
            if observed_union != expected_union or len(observed_union) != class_spec['expected_test_count']:
                raise ValueError(f'shard union mismatch for ({platform}, {kind}): '
                                 f'missing={sorted(expected_union - observed_union)}, '
                                 f'extra={sorted(observed_union - expected_union)}')
            inv_expected = {(e['binary'], e['test']) for e in inv_entries
                            if e['class'] == kind and not e['ignored']}
            if observed_union != inv_expected:
                raise ValueError(f'shard union disagrees with archive inventory for ({platform}, {kind}): '
                                 f'missing={sorted(inv_expected - observed_union)}, '
                                 f'extra={sorted(observed_union - inv_expected)}')

    extra_keys = sorted(set(receipts_by_key) - expected_keys)
    if extra_keys:
        raise ValueError(f'unexpected shard receipts: {extra_keys}')
    return plans_by_platform


def build_inventory(plan, kind, out, build_scope):
    """Compile the explicit execution scope before reporting successful build completion.

    Native execution needs the entire plan before its first build receipt starts the test
    allowance. Independent hosted jobs need only their own class's variants. Keep Cargo's
    JSON stdout separate from ci-step's human output.
    Children inherit the gate's process group and supervisor deadline as before.
    """
    validate_plan(plan)
    if kind not in plan['selected']:
        raise ValueError(f'{kind} is NOT RUN in this plan')
    if build_scope not in ('class', 'plan'):
        raise ValueError('unknown build scope')
    selected = plan['selected'] if build_scope == 'plan' else [kind]
    variants = [('nextest-list.json', [])]
    if 'perf' in selected:
        variants += [(f'feature-{label}-list.json', ['--features', features])
                     for label, features, _ in PERF_VARIANTS]
    for filename, arguments in variants:
        with (out / filename).open('w') as stream:
            subprocess.run(['cargo', 'nextest', 'list', '--workspace', '--locked',
                            *arguments, '--message-format', 'json'],
                           stdout=stream, check=True, cwd=ROOT)


# Strictly Rust-independent documentation, changelog, and lint-config paths (fail-closed).
# All `scripts/` files stay fail-closed because Rust tests invoke scripts with transitive imports.
NON_RUST_DOC_PREFIXES = ('changelog.d/', 'docs/', '.github/ISSUE_TEMPLATE/')
NON_RUST_EXACT_FILES = frozenset({
    '.markdownlint.json', '.markdownlint-cli2.jsonc', '.markdownlintignore',
    '.github/PULL_REQUEST_TEMPLATE.md',
})
RUST_CONSUMED_PREFIXES = ('docs/design/afl-v1/scenarios/',)
RUST_CONSUMED_EXACT_FILES = frozenset({'docs/agents.md'})
# Class-level Python suites that invoke the compiled candidate `target/debug/af` binary or
# `cargo`. Under `--skip-rust` (audited non-Rust-only diffs), they are explicitly recorded as
# NOT RUN rather than failing on a cold target or executing against an unverified warm binary.
RUST_BINARY_DEPENDENT_SCRIPTS = frozenset({
    'test-backlog-check-triage.py',
    'test-devrec-records.py',
    'test-durability-report-collection-quorum.py',
    'test-durability-report-collection.py',
    'test-worker-development.py',
})


def _referenced_by_rust(path, root=ROOT):
    """Fail-closed scan: return True if any `.rs` file under `crates/` mentions `path` or its filename."""
    crates_dir = Path(root) / 'crates'
    if not crates_dir.is_dir():
        return True
    name = Path(path).name
    needles = (path, name) if name else (path,)
    try:
        for rs_file in crates_dir.rglob('*.rs'):
            text = rs_file.read_text(encoding='utf-8', errors='ignore')
            if any(needle in text for needle in needles):
                return True
    except OSError:
        return True
    return False


def _decode_manifest_path(path):
    """Decode percent-encoded manifest path bytes to UTF-8.

    Returns None (fail-closed) if a `%XX` escape decodes to invalid UTF-8 or control characters.
    If `%` is not followed by two hex digits, it is kept as a literal `%` (already-decoded path).
    """
    if '%' not in path:
        return path
    out = bytearray()
    i = 0
    raw = path.encode('utf-8')
    n = len(raw)
    while i < n:
        if raw[i] == 0x25 and i + 2 < n:
            hex_pair = raw[i + 1:i + 3]
            try:
                byte = int(hex_pair, 16)
            except ValueError:
                out.append(raw[i])
                i += 1
                continue
            if byte in (0, 0x0A, 0x0D):
                return None
            out.append(byte)
            i += 3
        else:
            out.append(raw[i])
            i += 1
    try:
        return out.decode('utf-8')
    except UnicodeDecodeError:
        return None


def is_non_rust_path(path, root=ROOT):
    """Return True only when `path` is proven independent of Rust builds and tests (fail-closed)."""
    decoded = _decode_manifest_path(path.strip())
    if decoded is None:
        return False
    normalized = decoded.replace('\\', '/')
    while normalized.startswith('./'):
        normalized = normalized[2:]
    if not normalized or normalized.startswith('/') or '..' in normalized.split('/'):
        return False
    if normalized in RUST_CONSUMED_EXACT_FILES or normalized.startswith(RUST_CONSUMED_PREFIXES):
        return False
    if normalized in NON_RUST_EXACT_FILES:
        return not _referenced_by_rust(normalized, root=root)
    if normalized.startswith(NON_RUST_DOC_PREFIXES) and normalized.endswith('.md'):
        return not _referenced_by_rust(normalized, root=root)
    return False


def non_rust_only_diff_lines(lines, root=ROOT):
    """Fail-closed check: True only when `lines` has >=1 paths, all non-Rust."""
    cleaned = [line.strip() for line in lines if line.strip()]
    return bool(cleaned) and all(is_non_rust_path(p, root=root) for p in cleaned)


def non_rust_only_diff(changed_files_path, root=ROOT):
    """Fail-closed check: True only when `changed_files_path` lists >=1 paths, all non-Rust."""
    if not changed_files_path:
        return False
    try:
        lines = Path(changed_files_path).read_text(encoding='utf-8').splitlines()
    except OSError:
        return False
    return non_rust_only_diff_lines(lines, root=root)


def non_rust_only_diff_env(env_name, root=ROOT):
    """Fail-closed check: True only when env var `env_name` lists >=1 paths, all non-Rust."""
    if not env_name:
        return False
    raw = os.environ.get(env_name, '')
    if not raw or '\0' in raw:
        return False
    return non_rust_only_diff_lines(raw.splitlines(), root=root)


def run_class(plan, kind, out, threads, build_scope='class', *, development_preflight=False,
              skip_rust=False, skip_rust_reason='non-Rust-only diff', strict_flakes=False,
              offline=False):
    validate_plan(plan)
    audit_source()
    held = check_channel_quarantine(plan)
    if kind not in plan['selected']:
        raise ValueError(f'{kind} is NOT RUN in this plan')
    out = Path(out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    for path in [*out.glob('*.xml'), out / 'plan.json', out / 'inventory.json',
                 out / 'receipt.json', out / 'report.json',
                 out / 'rust-skipped.json', out / JUNIT_SIDECAR_FILENAME]:
        path.unlink(missing_ok=True)
    nested_dir = out / NESTED_FIXTURES_DIR
    first_failure_dir = out / FIRST_FAILURE_DIAGNOSTICS_DIR
    _remove_isolated_subdir(out, NESTED_FIXTURES_DIR)
    _remove_isolated_subdir(out, DIAGNOSTICS_DIR)
    nested_dir.mkdir(exist_ok=False)
    if nested_dir.is_symlink() or not nested_dir.is_dir() or nested_dir.resolve().parent != out:
        raise ValueError(f'unsafe nested fixture directory: {nested_dir}')
    python_env_updates = {
        'AF_GATE_OUTER_ACTIVE': '1',
        'AF_NESTED_FIXTURE_JUNIT_DIR': str(nested_dir),
    }
    write(out / 'plan.json', plan)
    # Ownership is mandatory even for a single selected class, before any Cargo process.
    with _scoped_env(python_env_updates, unset=PYTHON_CALL_SCRUB_ENV):
        call([sys.executable, 'scripts/test-class-python.py', 'test-gate-owner.py',
              str(out / 'test-gate-owner.py.xml')], 'gate-owner', 'preflight')
    entries = None
    expression = None
    if not skip_rust:
        # Every class audits the whole inventory, even if its own selection is small.
        call([sys.executable, str(Path(__file__)), 'build-inventory',
              '--plan', str(out / 'plan.json'), '--class', kind, '--build-scope', build_scope,
              '--output', str(out)], 'class-build', 'build')
        entries = partition(read(out / 'nextest-list.json'), held=held, plan=plan)
        write(out / 'inventory.json', entries)
        expression = filterset(entries, [kind])
    use_strict_flakes = strict_flakes_enabled(plan, strict_flakes=strict_flakes)
    failure = None
    def rust_run(arguments, label, destination, expected):
        if not label or Path(label).name != label or label in ('.', '..'):
            raise ValueError(f'invalid nextest invocation label: {label!r}')
        shared = (Path(os.environ['AF_GATE_NEXTEST_RUN']) / 'store/ci/junit.xml'
                  if os.getenv('AF_GATE_NEXTEST_RUN') else ROOT / 'target/nextest/ci/junit.xml')
        shared.unlink(missing_ok=True)
        # Retain the complete selection beside the inventory; report a short reproducible
        # command instead of an unbounded generated -E argument (the receipt caps each at 1024).
        filter_path = out / (label + '-filterset.txt')
        arguments = list(arguments)
        position = arguments.index('-E')
        filter_path.write_text(arguments[position + 1])
        arguments[position:position + 2] = ['--filterset-file', str(filter_path)]
        invocation_diag_dir = first_failure_dir / label
        gate_command = [sys.executable, 'scripts/nextest-gate.py', '--diagnostics-dir',
                        str(invocation_diag_dir)]
        if use_strict_flakes:
            gate_command.append('--strict-flakes')
        if offline:
            gate_command.append('--offline')
        gate_command.extend(['--workspace', '--locked', '--profile', 'ci',
                             '--test-threads', str(threads), *arguments])
        run_env_updates = {
            'AF_NESTED_FIXTURE_JUNIT_DIR': str(nested_dir),
            'AF_GATE_DIAGNOSTICS_DIR': str(invocation_diag_dir),
        }
        try:
            with _scoped_env(run_env_updates, unset=('AF_GATE_OUTER_ACTIVE',)):
                call(gate_command, label)
        finally:
            if shared.is_symlink():
                raise ValueError(f'{label}: symlink shared JUnit refused: {shared}')
            if shared.is_file():
                destination.unlink(missing_ok=True)
                shutil.copyfile(shared, destination)
        if not destination.is_file():
            raise ValueError(f'{label}: no JUnit execution evidence')
        cases = list(ET.parse(destination).getroot().iter('testcase'))
        observed_list = [(c.get('classname'), c.get('name')) for c in cases if c.find('skipped') is None]
        observed = set(observed_list)
        if len(observed) != len(observed_list) or observed != expected:
            duplicates = sorted({item for item in observed_list if observed_list.count(item) > 1})
            raise ValueError(f'{label}: execution inventory mismatch; duplicates={duplicates}; '
                             f'missing={sorted(expected - observed)}; extra={sorted(observed - expected)}')

    skipped_binary_scripts = []
    try:
        for script, primary in catalog()['scripts'].items():
            if primary == kind and script not in catalog()['always_on_scripts']:
                if skip_rust and script in RUST_BINARY_DEPENDENT_SCRIPTS:
                    skipped_binary_scripts.append(script)
                    continue
                with _scoped_env(python_env_updates, unset=PYTHON_CALL_SCRUB_ENV):
                    call([sys.executable, 'scripts/test-class-python.py', script,
                          str(out / (script + '.xml'))], Path(script).stem)
        if kind == 'perf':
            call([sys.executable, 'scripts/performance/schemas.py'], 'performance-schemas')
            mode = '--development-preflight' if development_preflight else '--preflight'
            call([sys.executable, 'scripts/performance/cli.py', 'harness-digest', mode],
                 'performance-kernel-harness')
        if not skip_rust:
            expected = {(e['binary'], e['test']) for e in entries if e['class'] == kind and not e['ignored']}
            if not expected:
                raise ValueError(f'{kind}: no runnable Rust tests')
            rust_run(['-E', expression], f'rust-{kind}', out / 'rust.xml', expected)
            if kind == 'perf':
                for label, features, expression in PERF_VARIANTS:
                    feature_entries = partition(read(out / f'feature-{label}-list.json'))
                    binary, pattern = FEATURE_SELECTORS[label]
                    expected = {(e['binary'], e['test']) for e in feature_entries
                                if e['binary'] == binary and pattern in e['test'] and not e['ignored']}
                    if not expected:
                        raise ValueError(f'feature-{label}: no runnable tests')
                    if any(e['class'] != 'perf' for e in feature_entries if (e['binary'], e['test']) in expected):
                        raise ValueError(f'feature-{label}: selector crosses the primary class catalog')
                    rust_run(['--features', features, '-E', expression], f'feature-{label}',
                             out / f'feature-{label}.xml', expected)
    except subprocess.CalledProcessError as error:
        failure = error
    finally:
        authoritative = authoritative_junit_paths(out)
        expected_run_id = os.getenv('GITHUB_RUN_ID') or 'local'
        expected_run_attempt = os.getenv('GITHUB_RUN_ATTEMPT') or '1'
        expected_shard_id = os.getenv('AF_TEST_SHARD_ID') or '0'
        write_junit_sidecar(
            out, plan, kind, authoritative,
            run_id=expected_run_id, run_attempt=expected_run_attempt, shard_id=expected_shard_id,
        )
        result = report(plan, authoritative, inventory=entries,
                        provenance={'sha': plan['sha'], 'run_id': os.getenv('GITHUB_RUN_ID')},
                        evidence_root=out)
        if skip_rust:
            result['rust'] = {
                'state': 'NOT RUN',
                'reason': skip_rust_reason,
                'skipped_binary_scripts': sorted(skipped_binary_scripts),
            }
        write(out / 'report.json', result)
        if os.getenv('GITHUB_STEP_SUMMARY'):
            with Path(os.environ['GITHUB_STEP_SUMMARY']).open('a') as stream:
                stream.write(summary(result))
    if failure:
        raise failure
    if not skip_rust:
        verify_junit_inventory_parity(
            authoritative, entries, kind, out=out, sidecar=out / JUNIT_SIDECAR_FILENAME,
            expected_plan=plan, expected_run_id=expected_run_id,
            expected_run_attempt=expected_run_attempt, expected_shard_id=expected_shard_id,
        )
    if skip_rust:
        # Do not emit a full `af.test-class-receipt/4` when Rust tests were omitted; record
        # the omission in a dedicated sidecar so receipt consumers never misread it.
        write(out / 'rust-skipped.json', {
            'schema': 'af.test-class-rust-skipped/1',
            'class': kind,
            'state': 'NOT RUN',
            'reason': skip_rust_reason,
            'skipped_binary_scripts': sorted(skipped_binary_scripts),
        })
    else:
        def _env_pos_int(name):
            raw = os.getenv(name)
            return int(raw) if raw and raw.isdigit() and int(raw) >= 1 else None

        candidate_sha = (os.getenv('AF_CANDIDATE_SHA') or os.getenv('GITHUB_SHA')
                         or (plan['sha'] if isinstance(plan.get('sha'), str)
                             and re.fullmatch(r'[a-f0-9]{40,64}', plan['sha']) else None))
        workflow_ref_sha = os.getenv('GITHUB_WORKFLOW_SHA') or os.getenv('GITHUB_SHA')
        if workflow_ref_sha and not re.fullmatch(r'[a-f0-9]{40,64}', workflow_ref_sha):
            workflow_ref_sha = None
        harness_digest = os.getenv('AF_HARNESS_DIGEST')
        if harness_digest and not re.fullmatch(r'sha256:[a-f0-9]{64}', harness_digest):
            harness_digest = None
        write(out / 'receipt.json', make_receipt(
            plan,
            platform=os.getenv('RUNNER_OS', sys.platform),
            kind=kind,
            shard_id=os.getenv('AF_RECEIPT_SHARD_ID', '0'),
            run_id=_env_pos_int('GITHUB_RUN_ID'),
            run_attempt=_env_pos_int('GITHUB_RUN_ATTEMPT'),
            job_id=_env_pos_int('AF_JOB_ID'),
            job_name=os.getenv('AF_JOB_NAME') or None,
            candidate_sha=candidate_sha,
            workflow_ref_sha=workflow_ref_sha,
            harness_digest=harness_digest,
            artifact_digest=_evidence_digest(out),
            status='success',
        ))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    plan = sub.add_parser('plan')
    plan.add_argument('--context', choices=('pr', 'gate', 'release_pr', 'merge_group', 'local', 'release'), default='local')
    plan.add_argument('--label', action='append', default=[])
    plan.add_argument('--event')
    plan.add_argument('--bound')
    plan.add_argument('--sha', default=os.getenv('GITHUB_SHA'))
    plan.add_argument('--version')
    plan.add_argument('--output', required=True)
    plan.add_argument('--github-output')
    tg = sub.add_parser('task-gate')
    tg.add_argument('--config')
    tg.add_argument('--label', action='append', default=[])
    tg.add_argument('--exclude-release-step', action='append', default=[])
    tg.add_argument('--include-release-step', action='append', default=[])
    tg.add_argument('--output', required=True)
    tg.add_argument('--skip-steps-output')
    sub.add_parser('audit')
    sub.add_parser('policy')
    sub.add_parser('catalog', help='print the complete projected class catalog')
    schema = sub.add_parser('schemas')
    schema.add_argument('--write', action='store_true')
    measurement = sub.add_parser('measurement-scope')
    measurement.add_argument('--event', required=True)
    measurement.add_argument('--event-name', required=True)
    measurement.add_argument('--release-claim', default='')
    measurement.add_argument('--github-output', required=True)
    inv = sub.add_parser('inventory')
    inv.add_argument('path')
    inv.add_argument('--output', required=True)
    run = sub.add_parser('run')
    run.add_argument('--plan', required=True)
    run.add_argument('--class', dest='kind', choices=CLASSES, required=True)
    run.add_argument('--output', required=True)
    run.add_argument('--threads', type=int, default=max(4, (os.cpu_count() or 4) // 2))
    run.add_argument('--build-scope', choices=('class', 'plan'), default='class')
    run.add_argument('--development-preflight', action='store_true')
    run.add_argument('--skip-rust', action='store_true')
    run.add_argument('--skip-rust-reason', default='non-Rust-only diff')
    run.add_argument('--strict-flakes', action='store_true')
    run.add_argument('--offline', action='store_true')
    build = sub.add_parser('build-inventory')
    build.add_argument('--plan', required=True)
    build.add_argument('--output', required=True)
    build.add_argument('--class', dest='kind', choices=CLASSES, required=True)
    build.add_argument('--build-scope', choices=('class', 'plan'), required=True)
    archive_cmd = sub.add_parser('build-archive')
    archive_cmd.add_argument('--plan', required=True)
    archive_cmd.add_argument('--output', required=True)
    archive_cmd.add_argument('--platform', default=os.getenv('RUNNER_OS', 'Linux'))
    archive_cmd.add_argument('--runner-os')
    archive_cmd.add_argument('--durations')
    archive_cmd.add_argument('--shards', action='append', default=[])
    archive_cmd.add_argument('--github-output')
    verify_arc = sub.add_parser('verify-archive')
    verify_arc.add_argument('--manifest', required=True)
    verify_arc.add_argument('--archive-dir', required=True)
    verify_arc.add_argument('--plan')
    verify_arc.add_argument('--platform')
    verify_arc.add_argument('--github-output')
    matrix_cmd = sub.add_parser('shard-matrix')
    matrix_cmd.add_argument('--plan', required=True)
    matrix_cmd.add_argument('--platforms', nargs='+', required=True)
    matrix_cmd.add_argument('--shards', action='append', default=[])
    matrix_cmd.add_argument('--github-output')
    shard_cmd = sub.add_parser('run-shard')
    shard_cmd.add_argument('--plan', required=True)
    shard_cmd.add_argument('--platform')
    shard_cmd.add_argument('--class', dest='kind', choices=CLASSES, required=True)
    shard_cmd.add_argument('--shard-id', type=int, required=True)
    shard_cmd.add_argument('--archive-dir', required=True)
    shard_cmd.add_argument('--manifest')
    shard_cmd.add_argument('--shard-plan')
    shard_cmd.add_argument('--workspace-remap')
    shard_cmd.add_argument('--output', required=True)
    shard_cmd.add_argument('--threads', type=int, default=max(4, (os.cpu_count() or 4) // 2))
    shard_cmd.add_argument('--development-preflight', action='store_true')
    durations_cmd = sub.add_parser('refresh-durations')
    durations_cmd.add_argument('--junit', nargs='+', required=True)
    durations_cmd.add_argument('--output', default=str(DURATIONS))
    execute = sub.add_parser('execute')
    execute.add_argument('--plan', required=True)
    execute.add_argument('--threads', type=int, default=4)
    execute.add_argument('--development-preflight', action='store_true')
    execute.add_argument('--skip-rust', action='store_true')
    execute.add_argument('--skip-rust-reason', default='non-Rust-only diff')
    execute.add_argument('--strict-flakes', action='store_true')
    execute.add_argument('--offline', action='store_true')
    non_rust = sub.add_parser('non-rust-only')
    non_rust_source = non_rust.add_mutually_exclusive_group(required=True)
    non_rust_source.add_argument('--changed-files')
    non_rust_source.add_argument('--changed-files-env')
    release = sub.add_parser('release-plan')
    release.add_argument('--annotation', required=True)
    release.add_argument('--sha', required=True)
    release.add_argument('--version', required=True)
    release.add_argument('--output', required=True)
    gate = sub.add_parser('aggregate')
    gate.add_argument('--plan', required=True)
    gate.add_argument('--needs', required=True)
    gate.add_argument('--evidence', required=True)
    gate.add_argument('--metrics-dir')
    gate.add_argument('--run-attempt', type=int)
    gate.add_argument('--platforms', nargs='+', required=True)
    gate.add_argument('--ledger-repo')
    gate.add_argument('--run-id', type=int)
    gate.add_argument('--current-attempt', type=int)
    gate.add_argument('--candidate-sha')
    gate.add_argument('--workflow-ref-sha')
    gate.add_argument('--harness-digest')
    gate.add_argument('--api-fixture')
    gate.add_argument('--ledger-output')
    gate.add_argument('--archive-mode', action='store_true')
    gate.add_argument('--release-build', action='store_true')
    gate_run = sub.add_parser('nextest-gate', help='run scripts/nextest-gate.py without the quarantined tests')
    gate_run.add_argument('--plan')
    gate_run.add_argument('--strict-flakes', action='store_true')
    gate_run.add_argument('--offline', action='store_true')
    gate_run.add_argument('--diagnostics-dir')
    gate_run.add_argument('arguments', nargs=argparse.REMAINDER)
    metrics = sub.add_parser('report')
    metrics.add_argument('--plan', required=True)
    metrics.add_argument('--junit', nargs='*', default=[])
    metrics.add_argument('--steps', nargs='*', default=[])
    metrics.add_argument('--inventory')
    metrics.add_argument('--sidecar')
    metrics.add_argument('--shard-id')
    metrics.add_argument('--source-run', required=True)
    metrics.add_argument('--source-sha', required=True)
    metrics.add_argument('--replay', action='store_true')
    metrics.add_argument('--output', required=True)
    args = parser.parse_args()
    if args.command == 'plan':
        audit_source()
        labels = event_labels(read(args.event)) if args.event else args.label
        context = event_context(read(args.event)) if args.event and args.context == 'pr' else args.context
        version = args.version
        if args.event and context == 'release_pr':
            version = read(args.event)['pull_request']['head']['ref'][len('release/v'):]
        value = validate_plan(json.loads(args.bound)) if args.bound else resolve(
            labels, context, args.sha, version)
        if args.event:
            check_release_pr(read(args.event))
        if args.bound and (value['context'] not in (*TAGGED_CONTEXT, *TAGGED_CONTEXT.values())
                           or value['sha'] != args.sha):
            raise ValueError('bound release plan does not name this commit')
        if args.bound and args.version is not None and value['version'] != args.version:
            raise ValueError('bound release plan does not name this version')
        write(args.output, value)
        print(json.dumps(value, indent=2))
        if args.github_output:
            with Path(args.github_output).open('a') as stream:
                stream.write('plan=' + json.dumps(value, separators=(',', ':')) + '\n')
                stream.write('selected=' + json.dumps(value['selected']) + '\n')
                stream.write('e2e=' + str('e2e' in value['selected']).lower() + '\n')
                stream.write('perf=' + str('perf' in value['selected']).lower() + '\n')
    elif args.command == 'audit':
        audit_source()
    elif args.command == 'policy':
        audit_task_policy()
    elif args.command == 'catalog':
        print(catalog_bytes().decode(), end='')
    elif args.command == 'task-gate':
        audit_source()
        resolved, excluded = task_gate(path=args.config, labels=args.label,
                                       exclude_steps=args.exclude_release_step,
                                       include_steps=args.include_release_step)
        write(args.output, resolved)
        if args.skip_steps_output:
            out_skip = Path(args.skip_steps_output)
            out_skip.parent.mkdir(parents=True, exist_ok=True)
            out_skip.write_text(' '.join(excluded) + ('\n' if excluded else ''))
        print(json.dumps({'plan': resolved, 'exclude_release_steps': excluded}, indent=2))
    elif args.command == 'nextest-gate':
        arguments = args.arguments[1:] if args.arguments[:1] == ['--'] else args.arguments
        strict_flakes = args.strict_flakes
        if args.plan:
            plan = validate_plan(read(args.plan))
            held = check_channel_quarantine(plan)
            strict_flakes = strict_flakes_enabled(plan, strict_flakes=strict_flakes)
        else:
            held = quarantine()
        gate = str(ROOT / 'scripts/nextest-gate.py')
        os.execv(sys.executable, [sys.executable, gate, *gate_arguments(
            arguments, held, strict_flakes=strict_flakes, offline=args.offline,
            diagnostics_dir=args.diagnostics_dir)])
    elif args.command == 'schemas':
        schema_parity(args.write)
    elif args.command == 'measurement-scope':
        exempt = False
        if args.event_name == 'pull_request' and not args.release_claim:
            event = read(args.event)
            exempt = 'perf' not in resolve(event_labels(event), event_context(event))['selected']
        with Path(args.github_output).open('a') as stream:
            stream.write('exempt=' + str(exempt).lower() + '\n')
    elif args.command == 'inventory':
        write(args.output, partition(read(args.path)))
    elif args.command == 'run':
        run_class(read(args.plan), args.kind, Path(args.output).resolve(), args.threads,
                  args.build_scope, development_preflight=args.development_preflight,
                  skip_rust=args.skip_rust, skip_rust_reason=args.skip_rust_reason,
                  strict_flakes=args.strict_flakes, offline=args.offline)
    elif args.command == 'non-rust-only':
        if args.changed_files_env is not None:
            return 0 if non_rust_only_diff_env(args.changed_files_env) else 1
        return 0 if non_rust_only_diff(args.changed_files) else 1
    elif args.command == 'build-inventory':
        build_inventory(read(args.plan), args.kind, Path(args.output), args.build_scope)
    elif args.command == 'build-archive':
        manifest, shard_plan = build_test_archive(
            read(args.plan), Path(args.output), args.platform,
            durations_path=args.durations,
            shard_overrides=parse_shard_overrides(args.shards),
            runner_os=args.runner_os,
        )
        if args.github_output:
            with Path(args.github_output).open('a') as stream:
                stream.write('shard_matrix=' + json.dumps(shard_plan['matrix'], separators=(',', ':')) + '\n')
                stream.write('has_shards=' + str(bool(shard_plan['matrix']['include'])).lower() + '\n')
                stream.write('archive_manifest_sha256=' + shard_plan['archive_manifest_sha256'] + '\n')
                stream.write('af_binary_sha256=' + manifest['af_binary']['sha256'] + '\n')
    elif args.command == 'verify-archive':
        expected = read(args.plan) if args.plan else None
        manifest = verify_archive_manifest(Path(args.manifest), Path(args.archive_dir),
                                           expected_plan=expected, expected_platform=args.platform)
        if args.github_output:
            with Path(args.github_output).open('a') as stream:
                stream.write('af_binary_sha256=' + manifest['af_binary']['sha256'] + '\n')
                stream.write('af_binary_path=' + str((Path(args.archive_dir).resolve() / manifest['af_binary']['path']).resolve()) + '\n')
    elif args.command == 'shard-matrix':
        matrix = default_shard_matrix(
            read(args.plan), args.platforms,
            shard_overrides=parse_shard_overrides(args.shards),
        )
        rendered = json.dumps(matrix, separators=(',', ':'))
        print(rendered)
        if args.github_output:
            with Path(args.github_output).open('a') as stream:
                stream.write('shard_matrix=' + rendered + '\n')
                stream.write('has_shards=' + str(bool(matrix['include'])).lower() + '\n')
    elif args.command == 'run-shard':
        run_shard(
            read(args.plan), args.kind, args.shard_id, Path(args.output).resolve(), args.threads,
            archive_dir=Path(args.archive_dir), manifest_path=args.manifest,
            shard_plan_path=args.shard_plan, workspace_remap=args.workspace_remap,
            development_preflight=args.development_preflight,
            expected_platform=args.platform,
        )
    elif args.command == 'refresh-durations':
        existing = read(args.output) if Path(args.output).is_file() else None
        refresh_durations(args.junit, output_path=Path(args.output), existing=existing)
    elif args.command == 'execute':
        plan = validate_plan(read(args.plan))
        evidence_root = (Path(os.environ['AF_GATE_NEXTEST_RUN']) / 'classes'
                         if os.getenv('AF_GATE_NEXTEST_RUN') else ROOT / 'target/test-classes/local')
        for kind in plan['selected']:
            command = [sys.executable, str(Path(__file__)), 'run', '--plan', args.plan,
                       '--class', kind, '--output', str(evidence_root / kind),
                       '--threads', str(args.threads), '--build-scope', 'plan']
            if args.development_preflight and kind == 'perf':
                command.append('--development-preflight')
            if args.skip_rust:
                command.extend(['--skip-rust', '--skip-rust-reason', args.skip_rust_reason])
            if args.strict_flakes:
                command.append('--strict-flakes')
            if args.offline:
                command.append('--offline')
            call(command, 'class-' + kind)
            print(summary(read(evidence_root / kind / 'report.json')))
        if 'e2e' in plan['selected'] and not args.skip_rust:
            call(['make', 'review-kernel-container-probes'], 'container-probes')
    elif args.command == 'release-plan':
        write(args.output, release_plan(Path(args.annotation).read_text(), args.sha, args.version))
    elif args.command == 'aggregate':
        plan = read(args.plan)
        aggregate(plan, read(args.needs), archive_mode=args.archive_mode, release_build=args.release_build)
        if args.archive_mode:
            verify_shards(plan, args.evidence, args.platforms)
            summary_md = '### Archive-sharded validation\n\nAll shard receipts, disjointness, and exact union checks passed.\n'
            write('target/test-classes/validation-metrics.json', {
                'schema': 'af.test-validation-metrics/1',
                'sha': plan['sha'],
                'archive_mode': True,
                'platforms': {p: {'status': 'verified'} for p in args.platforms},
            })
            print(summary_md)
            if os.getenv('GITHUB_STEP_SUMMARY'):
                with Path(os.environ['GITHUB_STEP_SUMMARY']).open('a') as stream:
                    stream.write(summary_md)
        else:
            ledger_verdict = None
            if args.run_id is not None or args.current_attempt is not None or args.ledger_repo or args.api_fixture:
                if args.run_id is None or args.current_attempt is None or not args.candidate_sha:
                    raise ValueError('attempt ledger verification requires --run-id, --current-attempt and --candidate-sha')
                ledger = _load_attempt_ledger()
                client = (ledger.FixtureApiClient(read(args.api_fixture))
                          if args.api_fixture else ledger.GhApiClient(args.ledger_repo))
                jobs_by_attempt = client.list_all_attempt_jobs(args.run_id, args.current_attempt)
                artifacts = client.list_run_artifacts(args.run_id)
                expected_cells = ledger.expected_cells_for_plan(
                    plan, args.platforms, hosted_checks=catalog()['hosted_checks'],
                    include_base=True, include_hosted=True,
                )
                ledger_verdict = ledger.verify_attempt_ledger(
                    run_id=args.run_id,
                    current_attempt=args.current_attempt,
                    plan=plan,
                    expected_cells=expected_cells,
                    jobs_by_attempt=jobs_by_attempt,
                    receipt_records=ledger.discover_receipts(args.evidence),
                    candidate_sha=args.candidate_sha,
                    workflow_ref_sha=args.workflow_ref_sha,
                    harness_digest=args.harness_digest,
                    artifacts=artifacts,
                )
                if args.ledger_output:
                    write(args.ledger_output, ledger_verdict)
            receipts(plan, args.evidence, args.platforms, args.run_attempt, ledger_verdict=ledger_verdict)
            value = aggregate_metrics(plan, args.evidence, args.platforms, args.run_attempt,
                                      metrics_dir=args.metrics_dir, ledger_verdict=ledger_verdict)
            write('target/test-classes/validation-metrics.json', value)
            print(aggregate_summary(value))
            if os.getenv('GITHUB_STEP_SUMMARY'):
                with Path(os.environ['GITHUB_STEP_SUMMARY']).open('a') as stream:
                    stream.write(aggregate_summary(value))
    elif args.command == 'report':
        plan = read(args.plan)
        sidecar_path = Path(args.sidecar) if args.sidecar else None
        out_parent = Path(os.path.abspath(str(args.output))).parent
        evidence_root = None
        verified_evidence_roots = None
        if sidecar_path is not None:
            if sidecar_path.is_symlink() or not sidecar_path.is_file():
                raise ValueError(f'non-regular or symlink JUnit sidecar refused: {sidecar_path}')
            if is_isolated_junit_path(sidecar_path) or _is_isolated_evidence_dir(sidecar_path.parent):
                raise ValueError(f'isolated JUnit sidecar path refused: {sidecar_path}')
            evidence_root = _normalize_out_evidence_root(sidecar_path.resolve().parent)
            expected_run_id, expected_run_attempt = _parse_source_run(args.source_run)
            expected_shard_id = args.shard_id or os.getenv('AF_TEST_SHARD_ID')
            verify_junit_sidecar(
                sidecar_path, args.junit, out=evidence_root, expected_plan=plan,
                expected_run_id=expected_run_id, expected_run_attempt=expected_run_attempt,
                expected_shard_id=expected_shard_id,
            )
        else:
            junit_parents = [Path(os.path.abspath(str(p))).parent for p in args.junit]
            under_out = bool(junit_parents) and all(
                out_parent == parent or out_parent in parent.parents for parent in junit_parents
            )
            if not junit_parents:
                evidence_root = _normalize_out_evidence_root(out_parent)
            elif under_out and (
                out_parent in junit_parents
                or os.path.lexists(out_parent / JUNIT_SIDECAR_FILENAME)
            ):
                evidence_root = _normalize_out_evidence_root(out_parent)
            else:
                inferred = _infer_evidence_root(args.junit)
                if inferred is not None:
                    evidence_root = inferred
                elif under_out:
                    evidence_root = _normalize_out_evidence_root(out_parent)
                else:
                    evidence_root = _step_above_isolated_dir(junit_parents[0])
            if not args.replay:
                if not args.junit:
                    candidate = evidence_root / JUNIT_SIDECAR_FILENAME if evidence_root is not None else None
                    if candidate is not None and os.path.lexists(candidate):
                        expected_run_id, expected_run_attempt = _parse_source_run(args.source_run)
                        expected_shard_id = args.shard_id or os.getenv('AF_TEST_SHARD_ID')
                        verify_junit_sidecar(
                            candidate, args.junit, out=evidence_root, expected_plan=plan,
                            expected_run_id=expected_run_id,
                            expected_run_attempt=expected_run_attempt,
                            expected_shard_id=expected_shard_id,
                        )
                else:
                    sidecar_groups = {}
                    unverified_paths = []
                    for raw_path, parent in zip(args.junit, junit_parents):
                        marker_root = _find_marker_evidence_root(parent)
                        if (marker_root is not None
                                and os.path.lexists(marker_root / JUNIT_SIDECAR_FILENAME)):
                            sidecar_groups.setdefault(marker_root, []).append(raw_path)
                        else:
                            unverified_paths.append(raw_path)
                    if len(sidecar_groups) == 1:
                        root_dir, group_paths = next(iter(sidecar_groups.items()))
                        expected_run_id, expected_run_attempt = _parse_source_run(args.source_run)
                        expected_shard_id = args.shard_id or os.getenv('AF_TEST_SHARD_ID')
                        evidence_root = root_dir
                        # If any input falls outside the sole discovered sidecar root, pass all
                        # inputs so verification fails closed with an outside-evidence-root refusal.
                        checked_paths = args.junit if unverified_paths else group_paths
                        verify_junit_sidecar(
                            root_dir / JUNIT_SIDECAR_FILENAME, checked_paths, out=root_dir,
                            expected_plan=plan, expected_run_id=expected_run_id,
                            expected_run_attempt=expected_run_attempt,
                            expected_shard_id=expected_shard_id,
                        )
                    elif len(sidecar_groups) > 1:
                        if unverified_paths:
                            raise ValueError(
                                'JUnit path outside evidence root with sidecar manifest '
                                f'(mixed verified/unverified roots refused): {unverified_paths[0]}'
                            )
                        expected_run_id, expected_run_attempt = _parse_source_run(args.source_run)
                        expected_shard_id = args.shard_id or os.getenv('AF_TEST_SHARD_ID')
                        seen_provenance = None
                        seen_slots = set()
                        verified_evidence_roots = {}
                        for root_dir, group_paths in sidecar_groups.items():
                            doc = verify_junit_sidecar(
                                root_dir / JUNIT_SIDECAR_FILENAME, group_paths, out=root_dir,
                                expected_plan=plan, expected_run_id=expected_run_id,
                                expected_run_attempt=expected_run_attempt,
                                expected_shard_id=expected_shard_id,
                            )
                            provenance_key = (doc['plan_sha256'], doc['run_id'], doc['run_attempt'])
                            if seen_provenance is None:
                                seen_provenance = provenance_key
                            elif provenance_key != seen_provenance:
                                raise ValueError(
                                    'JUnit sidecars disagree on (plan_sha256, run_id, run_attempt)'
                                )
                            slot = (doc['class'], doc['shard_id'])
                            if slot in seen_slots:
                                raise ValueError(f'duplicate JUnit sidecar for class/shard {slot}')
                            seen_slots.add(slot)
                            for raw_path in group_paths:
                                verified_evidence_roots[os.path.abspath(str(raw_path))] = root_dir
        value = report(plan, args.junit, args.steps,
                       read(args.inventory) if args.inventory else None,
                       {'source_run': args.source_run, 'source_sha': args.source_sha},
                       args.replay, evidence_root=evidence_root,
                       evidence_roots=verified_evidence_roots)
        write(args.output, value)
        print(summary(value))
        if os.getenv('GITHUB_STEP_SUMMARY'):
            with Path(os.environ['GITHUB_STEP_SUMMARY']).open('a') as stream:
                stream.write(summary(value))
    return 0


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (ValueError, KeyError, OSError, ET.ParseError, subprocess.CalledProcessError) as error:
        print(f'test-classes: {error}', file=sys.stderr)
        sys.exit(1)
