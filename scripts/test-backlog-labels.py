#!/usr/bin/env python3
"""Exercise `backlog-labels.py` with `gh` replaced by a fake `subprocess.run`, and check the issue
templates that apply `triage/pending` (docs/design/issue-triage.md §3, §4): no network, no GitHub."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import re
import shlex
import subprocess
import sys
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
TEMPLATES = ROOT / '.github' / 'ISSUE_TEMPLATE'


def load():
    spec = importlib.util.spec_from_file_location('backlog_labels', ROOT / 'scripts' / 'backlog-labels.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


labels = load()


class FakeGh:
    """Records every command; answers `gh api repos/O/R/issues` (page by page, like GitHub) and
    `gh repo view` from a fixture of open issues."""

    def __init__(self, issues=(), repo='o/r'):
        self.issues = issues
        self.repo = repo
        self.calls = []

    def __call__(self, command, **kwargs):
        self.calls.append(command)
        stdout = ''
        if command[:2] == ['gh', 'api']:
            params = dict(arg.split('=', 1) for arg in command[command.index('-f') + 1::2] if '=' in arg)
            wanted, per_page, page = params['labels'], int(params['per_page']), int(params['page'])
            rows = [{'number': n, 'labels': [{'name': name} for name in names]}
                    for n, names in self.issues if wanted in names]
            stdout = json.dumps(rows[(page - 1) * per_page:page * per_page])
        elif command[:3] == ['gh', 'repo', 'view']:
            stdout = self.repo + '\n'
        return subprocess.CompletedProcess(command, 0, stdout, '')

    def reads(self):
        return [c for c in self.calls if c[:2] == ['gh', 'api']]

    def writes(self):
        return [c for c in self.calls if c[:2] != ['gh', 'api'] and c[:3] != ['gh', 'repo', 'view']]


def run(fake, *argv):
    out = io.StringIO()
    with mock.patch.object(labels.subprocess, 'run', fake), \
            mock.patch.object(sys, 'argv', ['backlog-labels.py', *argv]), contextlib.redirect_stdout(out):
        labels.main()
    return out.getvalue().splitlines()


ISSUES = [(1, ['Agent UX Improvement', 'bug']), (2, ['test-perf']), (3, ['enhancement', 'class/uix']),
          (4, ['Agent UX Improvement', 'test-perf', 'triage/held'])]


class Definitions(unittest.TestCase):
    def test_default_pipeline_label_advertises_both_terra_high_review_roles(self):
        descriptions = {name: description for name, _, description in labels.definitions()}
        self.assertEqual(descriptions['pipeline/default'],
                         'bugfix/default-codex: Sol medium; Terra high bugs/correctness; Astra medium evaluation')

    def test_the_24_labels_are_the_namespaces_and_values_of_the_design(self):
        design = (ROOT / 'docs' / 'design' / 'issue-triage.md').read_text(encoding='utf-8')
        expected = set()
        for namespace, values in re.findall(r'^\| `(\w+/)` \| (.+?) \|', design, re.M):
            expected |= {namespace + v for v in re.findall(r'`([^`]+)`', values)}
        names = [name for name, _, _ in labels.definitions()]
        self.assertEqual(len(names), 24)
        self.assertEqual(len(set(names)), 24)
        self.assertEqual(set(names), expected)
        counts = {ns: sum(n.startswith(ns) for n in names) for ns in ('class/', 'size/', 'pipeline/', 'triage/')}
        self.assertEqual(counts, {'class/': 10, 'size/': 4, 'pipeline/': 4, 'triage/': 6})
        for name, color, description in labels.definitions():
            self.assertRegex(color, '^[0-9A-F]{6}$', name)
            # GitHub refuses a label description over 100 characters.
            self.assertTrue(0 < len(description) <= 100, name)


class Commands(unittest.TestCase):
    def test_dry_run_prints_the_24_create_commands_and_runs_nothing(self):
        fake = FakeGh(ISSUES)
        printed = run(fake, '--repo', 'PakhomovAlexander/afactory')
        self.assertEqual(fake.calls, [])
        self.assertEqual([shlex.split(line) for line in printed],
                         labels.commands('PakhomovAlexander/afactory'))
        self.assertEqual(len(printed), 24)
        self.assertTrue(all(line.startswith('gh label create ') and ' --force ' in line for line in printed))

    def test_apply_runs_the_create_commands_and_deletes_nothing(self):
        fake = FakeGh(ISSUES)
        self.assertEqual(run(fake, '--apply', '--repo', 'o/r'), [])
        self.assertEqual(fake.calls, labels.commands('o/r'))
        self.assertTrue(all(c[:3] == ['gh', 'label', 'create'] for c in fake.calls))

    def test_without_repo_the_commands_name_no_repository(self):
        self.assertTrue(all('--repo' not in c for c in labels.commands()))


class Migrate(unittest.TestCase):
    EDITS = [['gh', 'issue', 'edit', '1', '--add-label', 'class/aix', '--remove-label', 'Agent UX Improvement',
              '--repo', 'o/r'],
             ['gh', 'issue', 'edit', '4', '--add-label', 'class/aix', '--remove-label', 'Agent UX Improvement',
              '--repo', 'o/r'],
             ['gh', 'issue', 'edit', '2', '--add-label', 'class/sdlc', '--remove-label', 'test-perf',
              '--repo', 'o/r'],
             ['gh', 'issue', 'edit', '4', '--add-label', 'class/sdlc', '--remove-label', 'test-perf',
              '--repo', 'o/r']]

    def test_migrate_without_apply_reads_open_issues_and_writes_nothing(self):
        fake = FakeGh(ISSUES)
        printed = run(fake, '--migrate', '--repo', 'o/r')
        self.assertEqual(fake.writes(), [])
        self.assertEqual(len(fake.reads()), 2)
        for call in fake.reads():
            self.assertIn('state=open', call)
            self.assertEqual(call[2], 'repos/o/r/issues')
        self.assertEqual([shlex.split(line) for line in printed], self.EDITS)

    def test_migrate_reads_every_page_so_no_issue_past_a_listing_limit_is_left_behind(self):
        numbers = list(range(1, 2 * labels.PAGE + 42))  # three pages, the last one short
        fake = FakeGh([(n, ['Agent UX Improvement']) for n in numbers] + [(9999, ['test-perf'])])
        run(fake, '--migrate', '--apply', '--repo', 'o/r')
        pages = [int(dict(a.split('=', 1) for a in c[c.index('-f') + 1::2])['page']) for c in fake.reads()]
        self.assertEqual(pages, [1, 2, 3, 1])
        edited = [int(c[3]) for c in fake.writes() if c[c.index('--remove-label') + 1] == 'Agent UX Improvement']
        self.assertEqual(edited, numbers)
        self.assertEqual([int(c[3]) for c in fake.writes() if c[c.index('--remove-label') + 1] == 'test-perf'], [9999])

    def test_migrate_skips_pull_requests_the_issues_endpoint_also_lists(self):
        class WithPr(FakeGh):
            def __call__(self, command, **kwargs):
                done = super().__call__(command, **kwargs)
                if command[:2] == ['gh', 'api'] and done.stdout:
                    rows = json.loads(done.stdout)
                    rows.append({'number': 77, 'labels': [{'name': 'Agent UX Improvement'}], 'pull_request': {}})
                    return subprocess.CompletedProcess(command, 0, json.dumps(rows), '')
                return done
        fake = WithPr([(1, ['Agent UX Improvement'])])
        run(fake, '--migrate', '--apply', '--repo', 'o/r')
        self.assertEqual([c[3] for c in fake.writes()], ['1'])

    def test_migrate_apply_maps_exactly_the_two_legacy_labels_and_removes_no_other(self):
        fake = FakeGh(ISSUES)
        run(fake, '--migrate', '--apply', '--repo', 'o/r')
        self.assertEqual(fake.writes(), self.EDITS)
        for call in fake.writes():
            removed = [call[i + 1] for i, arg in enumerate(call) if arg == '--remove-label']
            added = [call[i + 1] for i, arg in enumerate(call) if arg == '--add-label']
            self.assertEqual(len(removed), 1)
            self.assertEqual(added, [labels.MIGRATIONS[removed[0]]])
            self.assertNotIn('label', call[1:2], 'no gh label create/edit/delete in a migration')
        self.assertEqual(labels.MIGRATIONS, {'Agent UX Improvement': 'class/aix', 'test-perf': 'class/sdlc'})

    def test_migrate_with_no_legacy_issues_writes_nothing(self):
        fake = FakeGh([(3, ['enhancement'])])
        self.assertEqual(run(fake, '--migrate', '--apply'), [])
        self.assertEqual(fake.writes(), [])
        self.assertEqual(fake.calls[0][:3], ['gh', 'repo', 'view'], 'without --repo the current repository is read')

    def test_a_failed_issue_read_stops_before_any_write(self):
        def failing(command, **kwargs):
            calls.append(command)
            return subprocess.CompletedProcess(command, 1, '', 'HTTP 401')
        calls = []
        with self.assertRaises(SystemExit) as stop:
            run(failing, '--migrate', '--apply')
        self.assertIn('HTTP 401', str(stop.exception.code))
        self.assertEqual([c[:3] for c in calls], [['gh', 'repo', 'view']])


def fields(text):
    """Split an issue form's `body` into its items by the `  - type:` lines (no YAML parser)."""
    return [chunk for chunk in re.split(r'^  - (?=type: )', text.split('\nbody:\n', 1)[1], flags=re.M)
            if chunk.strip()]


def field(chunk, key):
    found = re.search(rf'^\s*{key}: (.+)$', chunk, re.M)
    return found and found.group(1).strip()


class Templates(unittest.TestCase):
    FORBIDDEN_JARGON = (
        r'\bStore\b',
        r'(?i)\bdevrec\b',
        r'(?i)\btaskcheckreceipt\b',
        r'(?i)\btaskcheckreport\b',
        r'(?i)\baflip\b',
        r'\bADR-\d+\b',
        r'\bSnapshot\b',
        r'\bLedger\b',
        r'(?i)\bfindingset\b',
        r'\bCampaign\b',
        r'(?i)\bworkstream\b',
        r'(?i)\bsandbox\b',
        r'(?i)\bgate log\b',
        r'(?i)af backlog record',
        r'(?i)issue-triage\.md',
    )
    SENSITIVE_LABEL_ASK = (
        r'(?i)\b(prompts?|tokens?|api keys?|secrets?|passwords?|cookies?|credentials?)\b',
        r'(?i)\b(raw logs?|full logs?|log files?|gate logs?|private repo|private paths?|home paths?|login urls?)\b',
    )
    EMAIL_RE = re.compile(r'[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}')

    def read(self, name):
        text = (TEMPLATES / name).read_text(encoding='utf-8')
        self.assertNotIn('\t', text)
        for key in ('name', 'description', 'labels'):
            self.assertRegex(text, rf'(?m)^{key}: \S', (name, key))
        return text

    def assert_visitor_safe_form(self, name, text):
        items = fields(text)
        self.assertGreaterEqual(len(items), 2, name)
        self.assertEqual(field(items[0], 'type'), 'markdown', (name, 'first body item must be pre-submission notice'))
        intro = items[0].lower()
        for needle in ('public', 'signing in to github', 'maintainer',
                       'https://github.com/pakhomovalexander/afactory/security/advisories/new',
                       'security.md#reporting-a-vulnerability',
                       'what to omit', '<redacted_token>', '/path/to/repo'):
            self.assertIn(needle, intro, (name, needle))
        self.assertNotRegex(text, r'(?i)github\.com/PakhomovAlexander/afactory/discussions', name)
        prose = re.sub(r'(?m)^labels:.*$', '', text)
        for pattern in self.FORBIDDEN_JARGON:
            self.assertNotRegex(prose, pattern, (name, pattern))
        self.assertEqual(self.EMAIL_RE.findall(text), [], (name, 'no email address in GitHub-Issues-only form'))
        for chunk in items[1:]:
            label = field(chunk, 'label') or ''
            for pattern in self.SENSITIVE_LABEL_ASK:
                self.assertNotRegex(label, pattern, (name, label, pattern))
        return items

    def test_active_template_inventory_matches_ga03_forms_only(self):
        actual = sorted(p.name for p in TEMPLATES.iterdir() if p.is_file())
        self.assertEqual(actual, ['ask_a_question.yml', 'bug_report.yml', 'config.yml', 'first_run_feedback.yml'])

    def test_first_run_feedback_template_has_one_required_field_and_enters_triage_queue(self):
        text = self.read('first_run_feedback.yml')
        self.assertRegex(text, r'(?m)^name: First-run feedback$')
        self.assertRegex(text, r'(?m)^labels: \[triage/pending\]$')
        items = self.assert_visitor_safe_form('first_run_feedback.yml', text)
        spec = {field(c, 'id'): (field(c, 'label'), field(c, 'required'))
                for c in items if field(c, 'type') != 'markdown'}
        self.assertEqual(spec, {
            'description': ('How did your first run go?', 'true'),
            'stage': ('Which step were you on? (optional)', 'false'),
            'af_version': ('AFactory version (optional)', 'false'),
            'os_arch': ('Operating system and architecture (optional)', 'false'),
            'expected_result': ('What you expected to happen (optional)', 'false'),
            'redacted_error': ('Short redacted error message (optional)', 'false'),
        })

    def test_ask_a_question_template_has_one_required_field_and_enters_triage_queue(self):
        text = self.read('ask_a_question.yml')
        self.assertRegex(text, r'(?m)^name: Ask a question$')
        self.assertRegex(text, r'(?m)^labels: \[triage/pending\]$')
        items = self.assert_visitor_safe_form('ask_a_question.yml', text)
        spec = {field(c, 'id'): (field(c, 'label'), field(c, 'required'))
                for c in items if field(c, 'type') != 'markdown'}
        self.assertEqual(spec, {
            'question': ('What is your question?', 'true'),
            'af_version': ('AFactory version (optional)', 'false'),
            'os_arch': ('Operating system and architecture (optional)', 'false'),
            'expected_result': ('What you expected or want to achieve (optional)', 'false'),
            'redacted_error': ('Short redacted command or error snippet (optional)', 'false'),
        })

    def test_the_bug_template_requires_only_description_with_optional_details(self):
        text = self.read('bug_report.yml')
        self.assertRegex(text, r'(?m)^name: Report a reproducible bug$')
        self.assertRegex(text, r'(?m)^labels: \[bug, triage/pending\]$')
        items = self.assert_visitor_safe_form('bug_report.yml', text)
        spec = {field(c, 'id'): (field(c, 'label'), field(c, 'required'))
                for c in items if field(c, 'type') != 'markdown'}
        self.assertEqual(spec, {
            'description': ('What happened?', 'true'),
            'af_version': ('AFactory version (optional)', 'false'),
            'os_arch': ('Operating system and architecture (optional)', 'false'),
            'expected_result': ('Expected result (optional)', 'false'),
            'redacted_error': ('Short redacted error message (optional)', 'false'),
        })

    def test_issue_chooser_config_removes_disabled_discussions_and_routes_security_privately(self):
        text = (TEMPLATES / 'config.yml').read_text(encoding='utf-8')
        self.assertNotIn('\t', text)
        self.assertRegex(text, r'(?m)^blank_issues_enabled: false$')
        self.assertNotRegex(text, r'(?i)/discussions\b')
        self.assertEqual(self.EMAIL_RE.findall(text), [])
        urls = re.findall(r'(?m)^\s*url:\s*(\S+)\s*$', text)
        self.assertTrue(urls, 'config.yml must define at least one contact link')
        for url in urls:
            self.assertTrue(url.startswith('https://'), url)
        self.assertIn(
            'https://github.com/PakhomovAlexander/afactory/security/advisories/new',
            urls,
        )

    def test_security_policy_documents_live_private_vulnerability_reporting(self):
        text = (ROOT / 'SECURITY.md').read_text(encoding='utf-8')
        self.assertNotIn('\t', text)
        self.assertNotRegex(text, r'(?i)/discussions\b')
        self.assertEqual(self.EMAIL_RE.findall(text), [])
        section = text.split('## Reporting a vulnerability', 1)[1].split('\n## Security model', 1)[0]
        section_norm = re.sub(r'\s+', ' ', section.lower())
        self.assertIn('https://github.com/pakhomovalexander/afactory/security/advisories/new', section_norm)
        self.assertIn('within 7 days', section_norm)
        self.assertIn('coordinated disclosure', section_norm)
        self.assertNotIn('not yet enabled', section_norm)


if __name__ == '__main__':
    unittest.main()
