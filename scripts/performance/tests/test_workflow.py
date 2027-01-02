"""Selected laboratory validation gates stable checks; missing selected work fails closed."""
import os
import re
import shutil
import subprocess
import unittest

from tests.support import ROOT, read

WORKFLOW = os.path.join(ROOT, ".github/workflows/validate.yml")
POLICY = os.path.join(ROOT, ".af/code-policy.toml")
DEPENDENCY_RESULTS = ("success", "failure", "cancelled", "skipped")


def jobs(text):
    """Each top-level job's lines, keyed by job ID."""
    lines = text.splitlines()
    start = lines.index("jobs:")
    out = {}
    current = None
    for line in lines[start + 1:]:
        match = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
        if match:
            current = match.group(1)
            out[current] = []
        elif current is not None:
            out[current].append(line)
    return out


def key(job, name):
    """The scalar value of a job-level key, or None."""
    for line in job:
        match = re.match(r"^    %s:\s*(.*?)\s*$" % re.escape(name), line)
        if match:
            return match.group(1)
    return None


def steps(job):
    """Each step's lines, in order."""
    out = []
    inside = False
    for line in job:
        if re.match(r"^    steps:\s*$", line):
            inside = True
            continue
        if not inside:
            continue
        if re.match(r"^    \S", line):
            break
        if line.startswith("      - "):
            out.append([line])
        elif out:
            out[-1].append(line)
    return out


SMOKE_ARTIFACTS = (
    ('telemetry-build-smoke', 'Retain perf smoke costs', 'validation-telemetry-smoke'),
    ('telemetry-runtime-smoke', 'Retain real AF smoke costs', 'validation-telemetry-runtime-smoke'),
)
SMOKE_ARTIFACT_SUFFIX = '-${{ github.run_id }}-${{ github.run_attempt }}'


def assert_smoke_artifact_names(case, workflow_jobs):
    uploads = {
        job: [step for step in steps(body)
              if any('uses: actions/upload-artifact@' in line for line in step)]
        for job, body in workflow_jobs.items()
    }
    for job, title, prefix in SMOKE_ARTIFACTS:
        with case.subTest(job=job):
            name = '          name: ' + prefix + SMOKE_ARTIFACT_SUFFIX
            matching = [step for step in uploads[job] if step[0] == '      - name: ' + title]
            case.assertEqual(len(matching), 1, title)
            case.assertIn(name, matching[0])
            case.assertEqual(sum(name in step for job_steps in uploads.values() for step in job_steps), 1, name)


def block(step, name):
    """The literal block scalar (`name: |`) of a step, dedented."""
    for index, line in enumerate(step):
        match = re.match(r"^(\s*)(?:- )?%s: \|\s*$" % re.escape(name), line)
        if match:
            indent = None
            body = []
            for item in step[index + 1:]:
                if item.strip() and indent is None:
                    indent = len(item) - len(item.lstrip())
                if item.strip() and len(item) - len(item.lstrip()) < indent:
                    break
                body.append(item[indent:] if item.strip() else "")
            return "\n".join(body) + "\n"
    return None


def env(step):
    out = {}
    inside = False
    for line in step:
        if re.match(r"^        env:\s*$", line):
            inside = True
            continue
        if inside:
            match = re.match(r"^          ([A-Z_][A-Z0-9_]*): (.*?)\s*$", line)
            if not match:
                break
            out[match.group(1)] = match.group(2)
    return out


class NobuildLabelEvents(unittest.TestCase):
    def test_unrelated_label_events_skip_jobs_and_get_unique_concurrency_groups(self):
        label_event = 'contains(fromJSON(\'["labeled","unlabeled"]\'), github.event.action)'
        nobuild = "contains(github.event.pull_request.labels.*.name, 'nobuild')"
        pr_only = "github.event_name == 'pull_request'"
        for workflow, job in (
            ("workspace-fixture-benchmark", "benchmark"),
            ("performance-activation", "verify"),
            ("release-namespace-proof", "namespace"),
            ("performance-telemetry", "plan"),
        ):
            with self.subTest(workflow=workflow):
                source = read(os.path.join(ROOT, ".github", "workflows", workflow + ".yml")).decode()
                triggers, rest = source.split("\non:\n", 1)[1].split("\npermissions:\n", 1)
                self.assertIn("types: [opened, synchronize, reopened, labeled, unlabeled]", triggers)
                concurrency = rest.split("\nconcurrency:\n", 1)[1].split("\n\n", 1)[0]
                group = workflow + "-${{ github.event.pull_request.number }}"
                cancel = "true"
                ignore = label_event + " && github.event.label.name != 'nobuild'"
                run = "!" + nobuild + " && (!" + label_event + " || github.event.label.name == 'nobuild')"
                if workflow == "performance-telemetry":
                    for event in ("schedule", "release", "workflow_dispatch"):
                        self.assertIn("\n  " + event + ":\n", triggers)
                    group = workflow + "-${{ github.event_name }}-${{ github.event.pull_request.number || github.ref }}"
                    cancel = "${{ " + pr_only + " }}"
                    ignore = pr_only + " && " + ignore
                    run = "github.event_name != 'pull_request' || (" + run + ")"
                # A skipped job alone still enters workflow-level concurrency. Each ignored
                # event needs its own group so it cannot displace any pending or running work.
                self.assertEqual(concurrency.splitlines(), [
                    "  group: " + group + "${{ " + ignore + " && format('-ignored-{0}', github.run_id) || '' }}",
                    "  cancel-in-progress: " + cancel,
                ])
                self.assertEqual(key(jobs(source)[job], "if"), "${{ " + run + " }}")


class RequiredPythonCompatibility(unittest.TestCase):
    def setUp(self):
        self.text = read(WORKFLOW).decode("utf-8")
        self.jobs = jobs(self.text)

    def test_latest_stable_class_job_requires_tomllib_parity_once(self):
        job = "\n".join(self.jobs["classes"])
        self.assertIn("AF_PERF_REQUIRE_TOMLLIB: '1'", job)
        self.assertIn("fromJSON(needs.resolve.outputs.selected", job)
        self.assertIn("|| '[\"functional\"]'", job)
        runner = read(os.path.join(ROOT, "scripts/test-classes.py")).decode()
        self.assertIn("scripts/performance/schemas.py", runner)
        self.assertIn("kind == 'perf'", runner)
        self.assertNotIn("performance-lab", "\n".join(self.jobs["base"]))

    def test_every_validation_job_selects_latest_stable_python_before_using_it(self):
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                actions = steps(job)
                setup = [i for i, step in enumerate(actions)
                         if "uses: actions/setup-python@" in step[0]]
                self.assertEqual(len(setup), 1)
                text = "\n".join(actions[setup[0]])
                self.assertIn("uses: actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0 # v7.1.0", text)
                self.assertIn("python-version: '3.x'", text)
                self.assertIn("check-latest: true", text)
                self.assertNotIn("allow-prereleases:", text)
                uses_python = [i for i, step in enumerate(actions)
                               if any(re.search(r"^\s*(?:run: )?(?:python3?|make)\s", line)
                                      for line in step if "run:" in line or line.startswith("          "))
                               and "        if: env.NOBUILD == 'true'" not in step
                               and i != setup[0]]
                self.assertTrue(uses_python)
                self.assertLess(setup[0], min(uses_python))

    def test_required_checks_always_require_every_selected_class_and_receipt(self):
        policy = read(POLICY).decode("utf-8")
        self.assertIn('"validation / lint"', policy)
        self.assertIn('"validation / check (ubuntu-latest)"', policy)
        for name in ("lint", "check"):
            gate = self.jobs[name]
            self.assertEqual(key(gate, "needs"),
                             "[resolve, base, classes, container-probes, "
                             "telemetry-build-smoke, telemetry-runtime-smoke, "
                             "base-lint-policy, build-test-archive, base-smoke, "
                             "classes-sharded, build-release-bin]")
            self.assertEqual(key(gate, "if"), "always() && !cancelled()")
            text = "\n".join(gate)
            self.assertIn("scripts/test-classes.py aggregate", text)
            self.assertIn("--evidence target/class-receipts", text)
            self.assertNotIn("continue-on-error", text)
        self.assertEqual(key(self.jobs["container-probes"], "if"), "needs.resolve.outputs.e2e == 'true'")
        self.assertEqual(key(self.jobs["lint"], "name"), "lint")
        self.assertEqual(key(self.jobs["check"], "name"), "check (${{ matrix.os }})")

    def test_resolver_data_is_passed_as_data_and_cannot_make_an_empty_green_gate(self):
        job = "\n".join(self.jobs["resolve"])
        self.assertIn('--bound "$BOUND_PLAN"', job)
        self.assertIn('--event "$GITHUB_EVENT_PATH"', job)
        self.assertNotIn("github.event.pull_request.labels", "\n".join(
            line for step in steps(self.jobs["resolve"]) for line in step))
        self.assertNotIn("continue-on-error", job)

    def test_telemetry_smoke_is_selected_perf_validation_with_original_containment(self):
        job = self.jobs['telemetry-build-smoke']
        self.assertEqual(key(job, 'needs'), 'resolve')
        self.assertEqual(key(job, 'if'), "needs.resolve.outputs.perf == 'true'")
        self.assertEqual(key(job, 'timeout-minutes'), '20')
        self.assertIn('      perf: ${{ steps.plan.outputs.perf }}', self.jobs['resolve'])
        joined = '\n'.join(job)
        self.assertNotIn('continue-on-error', joined)
        self.assertIn('ghcr.io/pakhomovalexander/afactory-perf-gnu@sha256:'
                      '26b0c708b9cdffdeb4731da33161f148b419af3c9e656ae9dc51d318215ae8b2', joined)
        smoke_steps = steps(job)
        expected = [('Pull the pinned telemetry build image', '4'),
                    ('Exercise offline builds', '15'),
                    ('Exercise contained measurements', '4')]
        for prefix, timeout in expected:
            step = next(item for item in smoke_steps if prefix in item[0])
            self.assertIn('        timeout-minutes: ' + timeout, step)
        for script in ('telemetry_build_smoke.py', 'telemetry_measurement_smoke.py'):
            self.assertIn('python -I -B scripts/performance/tests/' + script, joined)
        self.assertIn("PYTHONDONTWRITEBYTECODE: '1'", joined)
        assert_smoke_artifact_names(self, self.jobs)

    def test_missing_run_id_in_either_smoke_artifact_is_refused(self):
        # Use a plain TestCase so a failing subtest propagates to assertRaises.
        assertion_case = unittest.TestCase()
        for job, _, prefix in SMOKE_ARTIFACTS:
            expected = prefix + SMOKE_ARTIFACT_SUFFIX
            with self.subTest(job=job):
                self.assertIn(expected, self.text)
                malformed = self.text.replace(expected, prefix + '-${{ github.run_attempt }}')
                with self.assertRaisesRegex(AssertionError, re.escape(expected)):
                    assert_smoke_artifact_names(assertion_case, jobs(malformed))

    def test_cheap_perf_policy_runs_independently_of_test_archive_and_selection(self):
        command = '        run: make -k telemetry-artifact-policy child-reap-policy'
        for name in ('base', 'base-lint-policy'):
            with self.subTest(job=name):
                job = self.jobs[name]
                self.assertEqual(key(job, 'needs'), 'resolve')
                step = next(step for step in steps(job) if command in step)
                self.assertEqual(step, [
                    '      - name: Check telemetry artifacts and child reaping policy',
                    *(["        if: runner.os == 'Linux'"] if name == 'base' else []),
                    command,
                ])
                self.assertLess(job.index(command), next(
                    i for i, line in enumerate(job) if 'make fmt lint base-check' in line
                ))

    def test_measurement_smoke_host_build_has_pinned_rust_and_inherited_wrapper(self):
        # The first smoke builds in Docker; the measurement smoke additionally builds
        # the authority supervisor on the host, inheriting the workflow's wrapper.
        from perflab import toml_file
        toolchain = toml_file.loads(read(os.path.join(ROOT, 'rust-toolchain.toml')),
                                    'rust-toolchain.toml')['toolchain']['channel']
        self.assertIn('  RUSTC_WRAPPER: sccache', self.text.split('jobs:')[0])
        actions = steps(self.jobs['telemetry-build-smoke'])
        measurement = next(i for i, step in enumerate(actions)
                           if 'telemetry_measurement_smoke.py' in '\n'.join(step))
        install = '        run: rustup toolchain install ' + toolchain + \
                  ' --profile minimal --component clippy,rustfmt'
        rust = next(i for i, step in enumerate(actions) if install in step)
        wrapper_action = ('      - uses: mozilla-actions/sccache-action@'
                          'fc920bf0ec8de6ee65d409111f7ec508035751ba # v0.0.11')
        wrapper = next(i for i, step in enumerate(actions) if wrapper_action in step)
        self.assertLess(rust, measurement)
        self.assertLess(wrapper, measurement)
        # Reuse the approved host prerequisites, without suppressing the real build.
        self.assertIn(install, '\n'.join(self.jobs['base']))
        self.assertIn(wrapper_action, self.jobs['base'])
        smoke = read(os.path.join(ROOT, 'scripts/performance/tests/'
                                  'telemetry_measurement_smoke.py')).decode()
        self.assertIn('subprocess.run(["cargo", "build", "--locked", "--example", '
                      '"perf-supervisor"],\n                   cwd=ROOT, check=True)', smoke)

    def test_every_job_either_installs_sccache_or_clears_inherited_rustc_wrapper(self):
        self.assertIn('  RUSTC_WRAPPER: sccache', self.text.split('jobs:')[0])
        for name, job in self.jobs.items():
            if name == 'telemetry-runtime-smoke':
                continue
            with self.subTest(job=name):
                joined = '\n'.join(job)
                clears_wrapper = '      RUSTC_WRAPPER: ""' in job
                installs_sccache = 'mozilla-actions/sccache-action@' in joined
                self.assertTrue(
                    clears_wrapper or installs_sccache,
                    f'job {name!r} inherits RUSTC_WRAPPER: sccache without installing sccache or clearing it',
                )

    def test_every_upload_artifact_scopes_by_run_attempt_and_payload_avoids_lca_nesting(self):
        for name, job in self.jobs.items():
            for step in steps(job):
                joined = '\n'.join(step)
                if 'actions/upload-artifact@' not in joined:
                    continue
                with self.subTest(job=name, step=step[0].strip()):
                    match = re.search(r'^\s+name:\s*(.+?)\s*$', joined, re.M)
                    self.assertIsNotNone(match, joined)
                    self.assertTrue(
                        match.group(1).endswith('-${{ github.run_attempt }}'),
                        f'{name}: artifact {match.group(1)!r} omits run_attempt (409 Conflict on re-run)',
                    )
                    if 'test-archive-payload-' in match.group(1):
                        self.assertIn('          path: target/test-archive/', step)
                        self.assertNotIn('target/archive-build-metrics.jsonl', joined)

    def test_archive_sharding_gates_keep_macos_check_symmetry_nobuild_and_nonempty_matrices(self):
        resolve_text = "\n".join(self.jobs["resolve"])
        self.assertIn("has_shards: ${{ steps.shard-matrix.outputs.has_shards }}", resolve_text)
        self.assertIn(
            "release_build: ${{ vars.AF_ENABLE_NEXTEST_ARCHIVE == 'true' && inputs.release "
            "&& inputs.test_plan == '' && !inputs.exact_release && github.event_name == 'pull_request' "
            "&& !contains(github.event.pull_request.labels.*.name, 'nobuild') }}",
            resolve_text,
        )
        self.assertIn(
            "if: vars.AF_ENABLE_NEXTEST_ARCHIVE == 'true' && inputs.release "
            "&& inputs.test_plan == '' && !inputs.exact_release && github.event_name == 'pull_request' "
            "&& env.NOBUILD != 'true'",
            resolve_text,
        )
        self.assertIn('separators=(",", ":")', resolve_text)
        check_text = "\n".join(self.jobs["check"])
        self.assertIn("needs.resolve.outputs.release_build != 'true'", check_text)
        self.assertNotIn("vars.AF_ENABLE_NEXTEST_ARCHIVE != 'true'", check_text)
        self.assertEqual(
            key(self.jobs["classes-sharded"], "if"),
            "vars.AF_ENABLE_NEXTEST_ARCHIVE == 'true' && needs.resolve.outputs.has_shards == 'true' "
            "&& needs.resolve.outputs.shard_matrix != '' && needs.resolve.outputs.shard_matrix != '{\"include\":[]}'",
        )
        self.assertEqual(
            key(self.jobs["build-release-bin"], "if"),
            "needs.resolve.outputs.release_build == 'true' "
            "&& needs.resolve.outputs.release_build_matrix != '' "
            "&& needs.resolve.outputs.release_build_matrix != '{\"include\":[]}'",
        )

    def test_every_action_stays_pinned_to_a_commit(self):
        for line in self.text.splitlines():
            match = re.match(r"^\s*(?:- )?uses: (\S+)", line)
            if match and not match.group(1).startswith("./"):
                self.assertRegex(match.group(1), r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$")


if __name__ == '__main__':
    unittest.main()
