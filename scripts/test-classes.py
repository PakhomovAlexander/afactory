#!/usr/bin/env python3
"""Resolve, audit, run and report reviewable validation classes (stdlib only)."""
import argparse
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
import xml.etree.ElementTree as ET

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent.parent
CATALOG_ROOT = ROOT
sys.path.insert(0, str(Path(__file__).resolve().parent))
import devrec_records  # noqa: E402
QUARANTINE = ROOT / '.config/test-quarantine.json'
TASK_GATE = ROOT / '.config/task-gate.json'
TASK_GATE_SCHEMA = 'af.task-gate/1'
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


def gate_arguments(arguments, held):
    """nextest-gate.py's arguments for the full gate's unplanned run (`make test`): the caller's,
    plus the quarantine exclusion when an entry is held, so an empty file changes nothing."""
    if any(a in FILTER_OPTIONS or a.startswith(tuple(o + '=' for o in FILTER_OPTIONS)) for a in arguments):
        raise ValueError('nextest-gate: the quarantine exclusion is this run\'s only filter; fix: run '
                         'scripts/nextest-gate.py with an explicit filter instead (make test-repeat)')
    exclusion = quarantine_exclusion(held)
    return [*arguments, '-E', exclusion] if exclusion else list(arguments)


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
    binding = obj({'schema': {'const': BINDING}, 'sha': text, 'version': text,
                   'source_pr': {'anyOf': [{'type': 'null'}, obj({'repository': text,
                       'number': {'type': 'integer', 'minimum': 1}, 'merge_commit_sha': text,
                       'base': text, 'head': text, 'merged_at': text})]}, 'plan': plan})
    receipt = obj({'schema': {'const': RECEIPT}, 'plan': plan,
                   'platform': text, 'class': kind, 'status': {'const': 'success'}})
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
    positive = {'type': 'integer', 'minimum': 1}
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
    return {f'{name}-v{version}.json': {'$schema': 'https://json-schema.org/draft/2020-12/schema',
                                      '$id': f'urn:af:schema:{name}:{version}', **document}
            for name, version, document in [('task-gate', 1, gate_cfg),
                                            ('test-class-catalog', 1, cat), ('test-class-plan', 4, plan),
                                            ('release-test-binding', 4, binding),
                                            ('test-class-receipt', 4, receipt),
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


def partition(inventory, cat=None, held=None):
    cat = cat or catalog()
    held = quarantine(cat) if held is None else held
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
    if jobs != {'resolve', 'base', 'classes', 'lint', 'check'} | set(cat['hosted_checks']):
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


def aggregate(plan, needs):
    """Missing/skipped/cancelled selected output is failure, never an empty green gate."""
    validate_plan(plan)
    for job in ('resolve', 'base', 'classes'):
        if needs.get(job, {}).get('result') != 'success':
            raise ValueError(f'{job} did not succeed')
    for job, kind in catalog()['hosted_checks'].items():
        expected = 'success' if kind in plan['selected'] else 'skipped'
        if needs.get(job, {}).get('result') != expected:
            raise ValueError(f'{job} must be {expected} for this selection')
    output = needs['resolve'].get('outputs', {}).get('plan')
    if not output or json.loads(output) != plan:
        raise ValueError('resolver output missing or differs')


def receipts(plan, directory, platforms):
    expected = {(platform, kind) for platform in platforms for kind in plan['selected']}
    observed = set()
    for path in Path(directory).rglob('receipt.json'):
        value = read(path)
        key = value['platform'], value['class']
        if set(value) != {'schema', 'plan', 'platform', 'class', 'status'} or value['schema'] != RECEIPT:
            raise ValueError('unknown receipt shape')
        if key not in expected or key in observed or value['plan'] != plan or value['status'] != 'success':
            raise ValueError(f'invalid/duplicate class receipt: {path}')
        observed.add(key)
    if observed != expected:
        raise ValueError(f'missing class receipts: {sorted(expected - observed)}')


def aggregate_metrics(plan, directory, platforms):
    """Combine disjoint class jobs; base/container/perf-smoke command intervals remain separate."""
    result = {'schema': 'af.test-validation-metrics/1', 'sha': plan['sha'], 'platforms': {},
              'note': 'Observed command envelope excludes resolver, runner setup and final aggregation. '
                      'Runner seconds sum outer class commands only; base/container/perf-smoke costs are separate. '
                      'These are not billed minutes or wall savings.'}
    for platform in platforms:
        classes, class_intervals, separate, inventory_counts = {}, [], {}, {}
        for kind in CLASSES:
            if kind not in plan['selected']:
                classes[kind] = {'state': 'NOT RUN', 'reason': plan['classes'][kind]['reason']}
                continue
            roots = [p.parent for p in Path(directory).rglob('receipt.json')
                     if read(p)['platform'] == platform and read(p)['class'] == kind]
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
        for name in ('base', 'container'):
            paths = list(Path(directory).glob(f'validation-{name}-{platform}-*/base-metrics.jsonl')) if name == 'base' else (
                list(Path(directory).glob('validation-container-*/container-metrics.jsonl'))
                if platform == 'Linux' and 'e2e' in plan['selected'] else [])
            records = [json.loads(line) for path in paths for line in path.read_text().splitlines()]
            separate[name + '_command_seconds'] = sum(r['elapsed_seconds'] for r in records) if records else None
            intervals.extend(records)
        smoke_paths = (list(Path(directory).glob('validation-telemetry-smoke-*/telemetry-smoke-metrics.jsonl'))
                       + list(Path(directory).glob('validation-telemetry-runtime-smoke-*/telemetry-runtime-smoke-metrics.jsonl'))
                       if platform == 'Linux' and 'perf' in plan['selected'] else [])
        smoke_records = [json.loads(line) for path in smoke_paths for line in path.read_text().splitlines()]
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
        base_junit = list(Path(directory).glob(f'validation-base-{platform}-*/base-evidence/*.xml'))
        base_counts = report(plan, base_junit)['classes']['functional'] if base_junit else None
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


def report(plan, junit_paths, step_paths=(), inventory=None, provenance=None, replay=False):
    validate_plan(plan)
    cat = catalog()
    held = quarantine(cat)
    rows = {c: {'selected': c in plan['selected'], 'state': 'NO EVIDENCE' if c in plan['selected'] else 'NOT RUN', 'count': 0,
                'executed': 0, 'passed': 0, 'failed': 0, 'skipped': 0, 'not_run': None,
                'test_seconds': None, 'step_seconds': None} for c in CLASSES}
    seen, variants, missing, walls, steps, timings = set(), set(), [], [], [], []
    spec = importlib.util.spec_from_file_location('class_test_times', ROOT / 'scripts/test-time-report.py')
    reader = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(reader)
    patterns = reader.exclusive_patterns(ROOT / '.config/nextest.toml', True)
    for path in junit_paths:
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
        walls.append({'path': str(path), 'wall_seconds': duration(root.get('time'))})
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


def call(command, label, stage='tests'):
    subprocess.run([sys.executable, str(ROOT / 'scripts/ci-step.py'), '--stage', stage,
                    label, *command], check=True, cwd=ROOT)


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
              skip_rust=False, skip_rust_reason='non-Rust-only diff'):
    validate_plan(plan)
    audit_source()
    if kind not in plan['selected']:
        raise ValueError(f'{kind} is NOT RUN in this plan')
    out.mkdir(parents=True, exist_ok=True)
    for path in [*out.glob('*.xml'), out / 'receipt.json', out / 'report.json', out / 'rust-skipped.json']:
        path.unlink(missing_ok=True)
    write(out / 'plan.json', plan)
    # Ownership is mandatory even for a single selected class, before any Cargo process.
    call([sys.executable, 'scripts/test-class-python.py', 'test-gate-owner.py',
          str(out / 'test-gate-owner.py.xml')], 'gate-owner', 'preflight')
    entries = None
    expression = None
    if not skip_rust:
        # Every class audits the whole inventory, even if its own selection is small.
        call([sys.executable, str(Path(__file__)), 'build-inventory',
              '--plan', str(out / 'plan.json'), '--class', kind, '--build-scope', build_scope,
              '--output', str(out)], 'class-build', 'build')
        entries = partition(read(out / 'nextest-list.json'))
        write(out / 'inventory.json', entries)
        expression = filterset(entries, [kind])
    failure = None
    def rust_run(arguments, label, destination, expected):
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
        try:
            call([sys.executable, 'scripts/nextest-gate.py', '--workspace', '--locked',
                  '--profile', 'ci', '--test-threads', str(threads), *arguments], label)
        finally:
            if shared.is_file():
                shutil.copyfile(shared, destination)
        if not destination.is_file():
            raise ValueError(f'{label}: no JUnit execution evidence')
        cases = list(ET.parse(destination).getroot().iter('testcase'))
        observed = {(c.get('classname'), c.get('name')) for c in cases if c.find('skipped') is None}
        if observed != expected:
            raise ValueError(f'{label}: execution inventory mismatch; missing={sorted(expected - observed)}; '
                             f'extra={sorted(observed - expected)}')

    skipped_binary_scripts = []
    try:
        for script, primary in catalog()['scripts'].items():
            if primary == kind and script not in catalog()['always_on_scripts']:
                if skip_rust and script in RUST_BINARY_DEPENDENT_SCRIPTS:
                    skipped_binary_scripts.append(script)
                    continue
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
        result = report(plan, sorted(out.glob('*.xml')), inventory=entries,
                        provenance={'sha': plan['sha'], 'run_id': os.getenv('GITHUB_RUN_ID')})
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
        write(out / 'receipt.json', {'schema': RECEIPT, 'plan': plan,
                                     'platform': os.getenv('RUNNER_OS', sys.platform),
                                     'class': kind, 'status': 'success'})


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
    build = sub.add_parser('build-inventory')
    build.add_argument('--plan', required=True)
    build.add_argument('--output', required=True)
    build.add_argument('--class', dest='kind', choices=CLASSES, required=True)
    build.add_argument('--build-scope', choices=('class', 'plan'), required=True)
    execute = sub.add_parser('execute')
    execute.add_argument('--plan', required=True)
    execute.add_argument('--threads', type=int, default=4)
    execute.add_argument('--development-preflight', action='store_true')
    execute.add_argument('--skip-rust', action='store_true')
    execute.add_argument('--skip-rust-reason', default='non-Rust-only diff')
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
    gate.add_argument('--platforms', nargs='+', required=True)
    gate_run = sub.add_parser('nextest-gate', help='run scripts/nextest-gate.py without the quarantined tests')
    gate_run.add_argument('arguments', nargs=argparse.REMAINDER)
    metrics = sub.add_parser('report')
    metrics.add_argument('--plan', required=True)
    metrics.add_argument('--junit', nargs='*', default=[])
    metrics.add_argument('--steps', nargs='*', default=[])
    metrics.add_argument('--inventory')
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
        gate = str(ROOT / 'scripts/nextest-gate.py')
        os.execv(sys.executable, [sys.executable, gate, *gate_arguments(arguments, quarantine())])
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
                  skip_rust=args.skip_rust, skip_rust_reason=args.skip_rust_reason)
    elif args.command == 'non-rust-only':
        if args.changed_files_env is not None:
            return 0 if non_rust_only_diff_env(args.changed_files_env) else 1
        return 0 if non_rust_only_diff(args.changed_files) else 1
    elif args.command == 'build-inventory':
        build_inventory(read(args.plan), args.kind, Path(args.output), args.build_scope)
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
            call(command, 'class-' + kind)
            print(summary(read(evidence_root / kind / 'report.json')))
        if 'e2e' in plan['selected'] and not args.skip_rust:
            call(['make', 'review-kernel-container-probes'], 'container-probes')
    elif args.command == 'release-plan':
        write(args.output, release_plan(Path(args.annotation).read_text(), args.sha, args.version))
    elif args.command == 'aggregate':
        plan = read(args.plan)
        aggregate(plan, read(args.needs))
        receipts(plan, args.evidence, args.platforms)
        value = aggregate_metrics(plan, args.evidence, args.platforms)
        write('target/test-classes/validation-metrics.json', value)
        print(aggregate_summary(value))
        if os.getenv('GITHUB_STEP_SUMMARY'):
            with Path(os.environ['GITHUB_STEP_SUMMARY']).open('a') as stream:
                stream.write(aggregate_summary(value))
    elif args.command == 'report':
        value = report(read(args.plan), args.junit, args.steps,
                       read(args.inventory) if args.inventory else None,
                       {'source_run': args.source_run, 'source_sha': args.source_sha}, args.replay)
        write(args.output, value)
        print(summary(value))
        if os.getenv('GITHUB_STEP_SUMMARY'):
            with Path(os.environ['GITHUB_STEP_SUMMARY']).open('a') as stream:
                stream.write(summary(value))
    return 0


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (ValueError, KeyError, OSError, subprocess.CalledProcessError) as error:
        print(f'test-classes: {error}', file=sys.stderr)
        sys.exit(1)
