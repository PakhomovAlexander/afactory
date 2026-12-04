"""Fast hermetic e2e-distributed suite covering real distributed cluster failure classes.

Covers:
1. Model-backed (`runner.kind = "model"`, fake Codex CLI) direct cluster Task end-to-end
   (guards compiled Provider authority in direct bundle unpack/recovery).
2. `ReviewedImplementation` (`onboard/implementation-reviewed` with `review_policy_id`,
   cross-host `review.checks` Gate, independent `bugs`/`correctness` reviewers, and
   `evaluate_goal`) for BOTH `accept` and `reject` Decisions.
3. Concurrent replica `Store` + parallel `Fetch` serialization without lock contention.
4. Large-repo direct bundle transfer above the legacy 45 MiB raw / 64 MiB encoded cap,
   plus fail-closed refusal above the 256 MiB ceiling.
5. Cross-host minor clock skew resilience (<= 30s) and fail-closed refusal above 30s.
"""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import base64
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import artifact_receipts as receipts  # noqa: E402
from cluster_artifacts import copy_task_fixture, refused, success  # noqa: E402
import test_cluster_artifacts as base  # noqa: E402


WORKSPACE = Path(__file__).resolve().parents[2]
PROVIDER_FIXTURES = WORKSPACE / "crates/af/tests/fixtures/provider-models"
CODEX_EXEC_HELP = """\
Run Codex non-interactively

Usage: codex exec [OPTIONS] [PROMPT]

Options:
  -c, --config <key=value>
          Override a configuration value that would otherwise be loaded from config.toml
  -m, --model <MODEL>
          Model the agent should use
  -s, --sandbox <SANDBOX_MODE>
          Select the sandbox policy to use when executing model-generated shell commands
  -C, --cd <DIR>
          Tell the agent to use the specified directory as its working root
      --skip-git-repo-check
          Allow running Codex outside a Git repository
      --ephemeral
          Run without persisting session files to disk
      --json
          Print events to stdout as JSONL
  -o, --output-last-message <FILE>
          Specifies file where the last message from the agent should be written
      --output-schema <FILE>
          Path to a JSON Schema file describing the model's final response shape
  -h, --help
          Print help
"""

FAKE_CODEX_SCRIPT = """#!/usr/bin/python3
import json, os, shutil, sys

HELP = {help_text!r}
args = sys.argv[1:]
if args == ['exec', '--help']:
    sys.stdout.write(HELP)
    sys.exit(0)
home = os.environ.get('CODEX_HOME') or os.path.join(os.environ['HOME'], '.codex')
if args == ['--version']:
    print('codex-cli 0.162.1')
    sys.exit(0)
if args[:2] == ['login', 'status']:
    sys.stderr.write('Logged in using ChatGPT\\n')
    sys.exit(0)
if args == ['app-server']:
    for line in sys.stdin:
        msg = json.loads(line)
        method = msg.get('method')
        if method == 'initialize':
            ans = {{'id': msg['id'], 'result': {{'userAgent': 'codex_cli_rs/0.162.1'}}}}
        elif method == 'model/list':
            shutil.copyfile(os.path.join(home, 'codex-models-cache.json'),
                            os.path.join(home, 'models_cache.json'))
            ans = {{'id': msg['id'], 'result': json.load(open(os.path.join(home, 'codex-model-list.json')))}}
        elif method == 'account/read':
            ans = {{'id': msg['id'], 'result': {{'account': {{'type': 'chatgpt', 'email': 'dist@example.invalid'}}}}}}
        else:
            continue
        sys.stdout.write(json.dumps(ans) + '\\n')
        sys.stdout.flush()
    sys.exit(0)

TURNS_LOG = {turns_log!r}
FAIL_IMPLEMENT_MARKER = {fail_implement_marker!r}
request = sys.stdin.read()
try:
    r = json.loads(request)
except ValueError:
    message = 'OK'
else:
    if 'report' in r.get('output_schemas', {{}}):
        if os.path.exists(FAIL_IMPLEMENT_MARKER):
            sys.stderr.write('simulated pre-gate implement failure\\n')
            sys.exit(1)
        with open('fixture.txt', 'w', encoding='utf-8') as f:
            f.write('done\\n')
        outputs = {{'report': [{{'summary': 'Added fixture.txt'}}]}}
        role = 'implement'
    elif 'assignment' in r.get('inputs', {{}}):
        assignment = r['inputs']['assignment'][0]['payload']
        dispositions = [
            {{'finding_id': f['finding_id'], 'position': 'corroborate', 'reason': 'Checked current subject'}}
            for f in assignment.get('findings', [])
        ]
        outputs = {{'result': [{{'reports': [], 'benchmark_demands': [], 'dispositions': dispositions}}]}}
        role = assignment.get('reviewer', 'review')
    else:
        outputs = {{'result': [{{'outcome': 'passed', 'reason': 'fixture.txt exists and checks passed.'}}]}}
        role = 'evaluate'
    message = json.dumps({{'schema': 'af.worker-reply/1', 'outputs': outputs}})
    with open(TURNS_LOG, 'a', encoding='utf-8') as f:
        f.write(role + '\\n')

if '-o' in sys.argv:
    with open(sys.argv[sys.argv.index('-o') + 1], 'w', encoding='utf-8') as f:
        f.write(message)
print(json.dumps({{'type': 'thread.started', 'thread_id': 'e2e-distributed'}}))
print(json.dumps({{'type': 'item.completed', 'item': {{'type': 'agent_message', 'text': message}}}}))
print(json.dumps({{'type': 'turn.completed', 'usage': {{
    'input_tokens': 10, 'cached_input_tokens': 0, 'output_tokens': 2,
    'reasoning_output_tokens': 0, 'cache_write_input_tokens': 0,
}}}}))
"""


def locked_replica_wire(root, args):
    """SSH replica wire that enforces real POSIX LOCK_SH (fetch) / LOCK_EX (store)."""
    assert args[-3] == "--" and args[-1] == "af-artifact-v1"
    node = args[-2].split(".")[0]
    volume = root / node
    placement = json.loads((volume / "placement.json").read_text(encoding="utf-8"))
    request = json.loads(sys.stdin.buffer.readline())
    kind = request["op"]
    if kind == "probe":
        print(json.dumps(placement))
        return 0
    obj = request["object"]
    raw = volume / obj["version"]
    lock_file = volume / ".replica.lock"
    with lock_file.open("a+b") as fh:
        if kind == "store":
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
            try:
                data = sys.stdin.buffer.read()
                assert (receipts.content_id(data), len(data)) == (obj["content_id"], obj["length"])
                tmp = volume / f".{obj['version']}.{os.getpid()}.tmp"
                tmp.write_bytes(data)
                tmp.replace(raw)
                print(json.dumps(base.sign(volume / "signing", receipts.SIGNING_DOMAIN,
                                           receipts.signed_bytes(obj, placement))))
            finally:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
        elif kind == "fetch":
            fcntl.flock(fh.fileno(), fcntl.LOCK_SH)
            try:
                assert request["pin"]["lease"] and 0 <= request["pin"]["slot"] < 8
                if not raw.is_file():
                    return 65
                sys.stdout.buffer.write(raw.read_bytes())
            finally:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
        else:
            raise ValueError(kind)
    return 0


def install_fake_codex(root, config_dir):
    bin_dir = root / "codex-bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    auth_dir = root / "codex-auth"
    auth_dir.mkdir(parents=True, exist_ok=True)
    auth_dir.chmod(0o700)
    for name in ("codex-model-list.json", "codex-models-cache.json"):
        dst = auth_dir / name
        shutil.copyfile(PROVIDER_FIXTURES / name, dst)
        dst.chmod(0o600)
    turns_log = auth_dir / "turns.log"
    fail_marker = auth_dir / "fail-implement"
    codex_bin = bin_dir / "codex"
    codex_bin.write_text(
        FAKE_CODEX_SCRIPT.format(
            help_text=CODEX_EXEC_HELP,
            turns_log=str(turns_log),
            fail_implement_marker=str(fail_marker),
        ),
        encoding="utf-8",
    )
    codex_bin.chmod(0o755)
    providers = config_dir / "af" / "providers.toml"
    providers.parent.mkdir(parents=True, exist_ok=True)
    providers.write_text(
        'version = 6\n\n'
        '[[providers]]\n'
        'id = "codex-main"\n'
        'kind = "codex"\n'
        f'auth_dir = "{auth_dir.resolve()}"\n',
        encoding="utf-8",
    )
    providers.chmod(0o600)
    return bin_dir, auth_dir


def make_onboarded_repo(trial, root, *, with_codex_bin):
    repo = root / "repo"
    repo.mkdir()
    (repo / "Makefile").write_text("check:\n\ttest -f fixture.txt\n", encoding="utf-8")
    (repo / "README.md").write_text("distributed fixture\n", encoding="utf-8")
    for args in (
        ("init", "-q", "-b", "main"),
        ("config", "user.name", "Test"),
        ("config", "user.email", "test@example.invalid"),
        ("add", "."),
        ("commit", "-q", "-m", "initial"),
    ):
        trial.require(trial.invoke(*args, cwd=repo, git=True))
    with patch.dict(os.environ, {"PATH": f"{with_codex_bin}{os.pathsep}{os.environ['PATH']}"}):
        trial.require(trial.invoke("onboard", "--apply", cwd=repo))
    for args in (("add", "."), ("commit", "-q", "-m", "onboard")):
        trial.require(trial.invoke(*args, cwd=repo, git=True))
    return repo


def make_git_pagination_repo(trial, root):
    repo = root / "repo"
    copy_task_fixture(repo)
    for args in (
        ("init", "-q", "-b", "main"),
        ("config", "user.name", "Test"),
        ("config", "user.email", "test@example.invalid"),
        ("add", "."),
        ("commit", "-q", "-m", "initial"),
    ):
        trial.require(trial.invoke(*args, cwd=repo, git=True))
    return repo


def register_workers(trial, compute_epoch=1, build_epoch=1, build_host="builder-host"):
    req_c = trial.request(f"start-compute-{compute_epoch}", "advance_epoch",
                          worker="compute", expected_epoch=compute_epoch - 1)
    success(trial.metadata("apply", "--request", str(req_c)))
    trial.require(trial.invoke(
        "cluster", "worker", "advertise", "--context", "lab",
        "--worker", "compute", "--epoch", str(compute_epoch),
        "--host", "compute-host", "--capability", "compute",
    ))
    req_b = trial.request(f"start-builder-{build_epoch}", "advance_epoch",
                          worker="builder", expected_epoch=build_epoch - 1)
    success(trial.metadata("apply", "--request", str(req_b)))
    trial.require(trial.invoke(
        "cluster", "worker", "advertise", "--context", "lab",
        "--worker", "builder", "--epoch", str(build_epoch),
        "--host", build_host, "--capability", "build",
    ))


def clone_config_without_providers(src_config, dst_config):
    shutil.copytree(src_config, dst_config)
    providers = dst_config / "af" / "providers.toml"
    if providers.exists():
        providers.unlink()


@contextmanager
def cluster_trial(budget=20_000_000, *, locked_wire=False):
    scratch_base = os.environ.get("AF_CHECK_SCRATCH") or os.environ.get("TMPDIR")
    if not scratch_base:
        scratch_base = WORKSPACE / ".scratch"
        scratch_base.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch_base) as scratch:
        root = Path(scratch).resolve()
        with patch.dict(os.environ, {
            "PATH": f"{root}{os.pathsep}{os.environ['PATH']}",
            "AF_TEST_WAKE_ACCOUNT_HOME": str(root),
        }):
            trial = base.offline_trial(root, budget=budget)
            if locked_wire:
                ssh = root / "ssh"
                program = [sys.executable, "-IBS", str(Path(__file__).resolve()),
                           "--locked-replica-wire", str(root)]
                ssh.write_text(f'#!/bin/sh\nexec {shlex.join(program)} "$@"\n', encoding="utf-8")
                ssh.chmod(0o700)
            success(trial.call("init", "--infra", "lab", "--apply", trial.plan["plan_id"]))
            yield trial, root


def run_worker_with_config(trial, config_dir, path_prefix, task, worker, epoch, state_dir):
    original_config = trial.args.config
    trial.args.config = config_dir
    try:
        env_patch = {}
        if path_prefix is not None:
            env_patch["PATH"] = f"{path_prefix}{os.pathsep}{os.environ['PATH']}"
        with patch.dict(os.environ, env_patch):
            return trial.invoke(
                "cluster", "worker", "run", task, "--context", "lab",
                "--worker", worker, "--epoch", str(epoch),
                worker_state=state_dir,
            )
    finally:
        trial.args.config = original_config


def fetch_json_bundle(trial, version, dst):
    fetched = success(trial.artifact("fetch", version, str(dst)))
    return fetched["object"], json.loads(dst.read_bytes())


class ModelDirectTask(unittest.TestCase):
    """P0 regression guard: model-backed direct cluster Task across compute & gate hosts."""

    def test_model_worker_direct_cluster_task_completes_across_hosts(self):
        with cluster_trial() as (trial, root):
            codex_bin, auth_dir = install_fake_codex(root, trial.args.config)
            builder_config = root / "builder-config"
            clone_config_without_providers(trial.args.config, builder_config)
            repo = make_onboarded_repo(trial, root, with_codex_bin=codex_bin)
            # Use an unreviewed Implementation pipeline with model-backed implementer + evaluator.
            pipe_dir = repo / ".af/task-packages/local/impl-model"
            pipe_dir.mkdir(parents=True)
            (pipe_dir / "pipeline.toml").write_text(
                'schema = "af.pipeline/6"\n'
                'name = "local/impl-model"\n'
                'version = "1.0.0"\n'
                'max_attempts = 8\n'
                'max_parallel = 1\n\n'
                '[contract.inputs.source]\n'
                'artifact_type = "af/SourceTree@1"\n'
                'cardinality = "one"\n'
                'optional = false\n'
                'covers = []\n'
                '[contract.inputs.source.affinity]\n'
                'kind = "unbound"\n\n'
                '[contract.inputs.requirements]\n'
                'artifact_type = "af/Requirements@1"\n'
                'cardinality = "one"\n'
                'optional = false\n'
                'covers = []\n'
                '[contract.inputs.requirements.affinity]\n'
                'kind = "unbound"\n\n'
                '[contract.outputs.snapshot]\n'
                'artifact_type = "af/SourceTree@1"\n'
                'cardinality = "one"\n'
                'optional = false\n'
                'covers = []\n'
                '[contract.outputs.snapshot.affinity]\n'
                'kind = "derived_from"\n'
                'input = "source"\n\n'
                '[contract.outputs.verification]\n'
                'artifact_type = "af/VerificationResult@1"\n'
                'cardinality = "one"\n'
                'optional = false\n'
                'covers = ["verified"]\n'
                '[contract.outputs.verification.affinity]\n'
                'kind = "derived_from"\n'
                'input = "source"\n\n'
                '[accepts]\n'
                'kinds = ["implement"]\n\n'
                '[accepts.required_facts]\n\n'
                '[slots.implementer]\n'
                'worker = "onboard/implementer"\n'
                'role = "implement"\n'
                'input_type = "af/ImplementationInput@1"\n'
                'output_type = "af/ImplementationReport@1"\n'
                'min_attempts = 1\n'
                'max_attempts = 1\n'
                'allow_local_replacement = true\n'
                'independent_from = []\n\n'
                '[slots.evaluator]\n'
                'worker = "onboard/evaluator"\n'
                'role = "evaluate"\n'
                'input_type = "af/EvaluationInput@1"\n'
                'output_type = "af/TaskEvaluation@1"\n'
                'min_attempts = 1\n'
                'max_attempts = 1\n'
                'allow_local_replacement = true\n'
                'independent_from = ["implementer"]\n\n'
                '[[nodes]]\n'
                'id = "implement"\n'
                '[nodes.operator]\n'
                'op = "worker"\n'
                'slot = "implementer"\n'
                '[nodes.inputs.source]\n'
                'kind = "input"\n'
                'port = "source"\n'
                '[nodes.inputs.requirements]\n'
                'kind = "input"\n'
                'port = "requirements"\n\n'
                '[[nodes]]\n'
                'id = "seal"\n'
                '[nodes.operator]\n'
                'op = "seal"\n'
                '[nodes.inputs.candidate]\n'
                'kind = "node"\n'
                'node = "implement"\n'
                'port = "candidate"\n\n'
                '[[nodes]]\n'
                'id = "check"\n'
                '[nodes.operator]\n'
                'op = "check"\n'
                'checks = ["check"]\n'
                '[nodes.inputs.source]\n'
                'kind = "node"\n'
                'node = "seal"\n'
                'port = "snapshot"\n\n'
                '[[nodes]]\n'
                'id = "evaluate"\n'
                '[nodes.operator]\n'
                'op = "verify"\n'
                'slot = "evaluator"\n'
                '[nodes.inputs.source]\n'
                'kind = "node"\n'
                'node = "seal"\n'
                'port = "snapshot"\n'
                '[nodes.inputs.checks]\n'
                'kind = "node"\n'
                'node = "check"\n'
                'port = "result"\n'
                '[nodes.inputs.requirements]\n'
                'kind = "input"\n'
                'port = "requirements"\n'
                '[nodes.when]\n'
                'node = "check"\n'
                'outcome = "passed"\n\n'
                '[[nodes]]\n'
                'id = "accept"\n'
                '[nodes.operator]\n'
                'op = "accept"\n'
                '[nodes.inputs.source]\n'
                'kind = "node"\n'
                'node = "seal"\n'
                'port = "snapshot"\n'
                '[nodes.inputs.checks]\n'
                'kind = "node"\n'
                'node = "check"\n'
                'port = "result"\n'
                '[nodes.inputs.evaluation]\n'
                'kind = "node"\n'
                'node = "evaluate"\n'
                'port = "result"\n\n'
                '[outputs.snapshot]\n'
                'kind = "node"\n'
                'node = "seal"\n'
                'port = "snapshot"\n'
                '[outputs.verification]\n'
                'kind = "node"\n'
                'node = "accept"\n'
                'port = "result"\n'
                '[coverage.verified]\n'
                'kind = "node"\n'
                'node = "accept"\n'
                'port = "result"\n',
                encoding="utf-8",
            )
            pipeline_bytes = (pipe_dir / "pipeline.toml").read_bytes()
            pkg_digest = receipts.content_id(
                json.dumps(
                    {
                        "files": {"pipeline.toml": receipts.content_id(pipeline_bytes)},
                        "kind": "reviewer-package@1",
                    },
                    sort_keys=True,
                    separators=(",", ":"),
                ).encode("utf-8")
            )
            catalog_path = repo / ".af/task-catalog.toml"
            catalog_text = catalog_path.read_text(encoding="utf-8")
            catalog_path.write_text(
                catalog_text.rstrip()
                + '\n\n[packages."local/impl-model"]\n'
                + 'version = "1.0.0"\n'
                + f'digest = "{pkg_digest}"\n'
                + 'path = ".af/task-packages/local/impl-model"\n',
                encoding="utf-8",
            )
            for args in (("add", "."), ("commit", "-q", "-m", "add model impl pipeline")):
                trial.require(trial.invoke(*args, cwd=repo, git=True))

            ticket = root / "model-ticket.json"
            ticket.write_text(json.dumps({
                "task_id": "dist-model-impl",
                "kind": "implement",
                "verification": "evaluation",
                "pipeline": {"name": "local/impl-model", "fallback": "refuse"},
                "goal": "Create fixture.txt with done",
            }), encoding="utf-8")
            coord_state = root / "coord-state"
            register_workers(trial)

            with patch.dict(os.environ, {"PATH": f"{codex_bin}{os.pathsep}{os.environ['PATH']}"}):
                plan = json.loads(trial.require(trial.invoke(
                    "task", "plan", "--file", str(ticket), "--context", "lab",
                    "--require-host", "root.nodes.check=builder-host", "--json",
                    cwd=repo, worker_state=coord_state,
                )))
                confirmed = json.loads(trial.require(trial.invoke(
                    "task", "run", "dist-model-impl", "--confirm-plan", plan["plan_id"],
                    "--context", "lab", "--json",
                    cwd=repo, worker_state=coord_state,
                )))
            self.assertEqual(confirmed["status"], "compute_queued")

            # Compute host runs model implementer (must unpack CAS with provider_catalog).
            trial.require(run_worker_with_config(
                trial, trial.args.config, codex_bin, "dist-model-impl", "compute", 1,
                root / "worker-compute",
            ))
            self.assertEqual(
                (auth_dir / "turns.log").read_text(encoding="utf-8").splitlines(),
                ["implement"],
            )

            # Gate host has NO providers.toml and NO codex on PATH.
            trial.require(run_worker_with_config(
                trial, builder_config, None, "dist-model-impl", "builder", 1,
                root / "worker-builder",
            ))
            awaiting = json.loads(trial.require(trial.invoke(
                "task", "show", "dist-model-impl", "--context", "lab", "--json",
            )))
            self.assertEqual(awaiting["status"], "awaiting_decision")
            self.assertTrue(awaiting["execution"]["stage"]["result"]["passed"])

            decision = awaiting["decision"]
            trial.require(trial.invoke(
                "cluster", "decision", "answer", decision["id"], "--context", "lab",
                "--expected-revision", str(decision["revision"]), "--choice", "accept",
            ))

            # Advance compute epoch and finish (runs independent model evaluator).
            req_c2 = trial.request("compute-epoch-2", "advance_epoch", worker="compute", expected_epoch=1)
            success(trial.metadata("apply", "--request", str(req_c2)))
            trial.require(trial.invoke(
                "cluster", "worker", "advertise", "--context", "lab",
                "--worker", "compute", "--epoch", "2", "--host", "compute-host", "--capability", "compute",
            ))
            trial.require(run_worker_with_config(
                trial, trial.args.config, codex_bin, "dist-model-impl", "compute", 2,
                root / "worker-compute",
            ))
            done = json.loads(trial.require(trial.invoke(
                "task", "show", "dist-model-impl", "--context", "lab", "--json",
            )))
            self.assertEqual(done["status"], "completed")
            self.assertTrue(done["execution"]["stage"]["completion"]["accepted"])
            self.assertEqual(
                (auth_dir / "turns.log").read_text(encoding="utf-8").splitlines(),
                ["implement", "evaluate"],
            )


class ReviewedImplementationDirectTask(unittest.TestCase):
    """P1 regression guard: ReviewedImplementation (onboard/implementation-reviewed) on cluster."""

    def _run_reviewed(self, choice):
        with cluster_trial() as (trial, root):
            codex_bin, auth_dir = install_fake_codex(root, trial.args.config)
            builder_config = root / "builder-config"
            clone_config_without_providers(trial.args.config, builder_config)
            repo = make_onboarded_repo(trial, root, with_codex_bin=codex_bin)
            task_id = f"dist-reviewed-{choice}"
            ticket = root / f"{task_id}.json"
            ticket.write_text(json.dumps({
                "task_id": task_id,
                "kind": "implement",
                "verification": "review",
                "goal": "Create fixture.txt with done",
            }), encoding="utf-8")
            coord_state = root / "coord-state"
            register_workers(trial)

            with patch.dict(os.environ, {"PATH": f"{codex_bin}{os.pathsep}{os.environ['PATH']}"}):
                plan = json.loads(trial.require(trial.invoke(
                    "task", "plan", "--file", str(ticket), "--context", "lab",
                    "--require-host", "root.nodes.review.nodes.checks=builder-host", "--json",
                    cwd=repo, worker_state=coord_state,
                )))
                confirmed = json.loads(trial.require(trial.invoke(
                    "task", "run", task_id, "--confirm-plan", plan["plan_id"],
                    "--context", "lab", "--json",
                    cwd=repo, worker_state=coord_state,
                )))
            self.assertEqual(confirmed["status"], "compute_queued")

            # Compute stage: implement -> seal -> review.bind -> stop before review.checks.
            trial.require(run_worker_with_config(
                trial, trial.args.config, codex_bin, task_id, "compute", 1,
                root / "worker-compute",
            ))
            # Gate stage on provider-less builder host: runs root.nodes.review.nodes.checks only.
            trial.require(run_worker_with_config(
                trial, builder_config, None, task_id, "builder", 1,
                root / "worker-builder",
            ))
            awaiting = json.loads(trial.require(trial.invoke(
                "task", "show", task_id, "--context", "lab", "--json",
            )))
            self.assertEqual(awaiting["status"], "awaiting_decision")
            self.assertTrue(awaiting["execution"]["stage"]["result"]["passed"])

            decision = awaiting["decision"]
            trial.require(trial.invoke(
                "cluster", "decision", "answer", decision["id"], "--context", "lab",
                "--expected-revision", str(decision["revision"]), "--choice", choice,
            ))

            # Advance compute epoch and finish.
            req_c2 = trial.request("compute-epoch-2", "advance_epoch", worker="compute", expected_epoch=1)
            success(trial.metadata("apply", "--request", str(req_c2)))
            trial.require(trial.invoke(
                "cluster", "worker", "advertise", "--context", "lab",
                "--worker", "compute", "--epoch", "2", "--host", "compute-host", "--capability", "compute",
            ))
            trial.require(run_worker_with_config(
                trial, trial.args.config, codex_bin, task_id, "compute", 2,
                root / "worker-compute",
            ))
            done = json.loads(trial.require(trial.invoke(
                "task", "show", task_id, "--context", "lab", "--json",
            )))
            completion = done["execution"]["stage"]["completion"]
            _, final_bundle = fetch_json_bundle(
                trial, completion["package"]["version"], root / f"{task_id}-final.json",
            )
            native_result = json.loads(base64.b64decode(final_bundle["objects"][completion["result_id"]]))
            turns = (auth_dir / "turns.log").read_text(encoding="utf-8").splitlines()
            if choice == "accept":
                report_obj = json.loads(base64.b64decode(final_bundle["objects"][completion["report_id"]]))
                diags = {
                    n["node"]: json.loads(base64.b64decode(final_bundle["objects"][n["outcome"]["diagnostic_id"]]))
                    for n in report_obj["payload"]["nodes"]
                    if n["outcome"].get("diagnostic_id")
                }
                self.assertEqual(
                    done["status"],
                    "completed",
                    f"diags={diags}\nnative_result={native_result}\nturns={turns}",
                )
                self.assertTrue(completion["accepted"])
                self.assertEqual(native_result["payload"]["acceptance"], "satisfied")
                self.assertIn("verification", native_result["payload"]["outputs"])
                self.assertIn("evaluation", native_result["payload"]["outputs"])
                self.assertEqual(sorted(turns), ["bugs", "correctness", "evaluate", "implement"])
            else:
                self.assertEqual(done["status"], "rejected")
                self.assertFalse(completion["accepted"])
                self.assertEqual(native_result["payload"]["acceptance"], "unsatisfied")
                self.assertEqual(native_result["payload"]["domain_conclusion"], "gate_rejected")
                # Gate reject must never invoke post-gate reviewers or evaluator.
                self.assertEqual(turns, ["implement"])

    def test_reviewed_implementation_accept_and_reject_on_cluster(self):
        self._run_reviewed("accept")
        self._run_reviewed("reject")

    def test_repair_allowed_refused_and_suppressed_gate_blocks_optional_downstream(self):
        with cluster_trial() as (trial, root):
            codex_bin, auth_dir = install_fake_codex(root, trial.args.config)
            repo = make_onboarded_repo(trial, root, with_codex_bin=codex_bin)
            coord_state = root / "coord-state"
            register_workers(trial)

            # RepairAllowedImplementation is refused cleanly at direct cluster plan time
            # because repair-allowed pipelines declare a second post-repair Gate.
            repair_ticket = root / "repair-ticket.json"
            repair_ticket.write_text(json.dumps({
                "task_id": "dist-repair-refused",
                "kind": "implement",
                "verification": "review_or_targeted_fixes",
                "goal": "Create fixture.txt with done",
            }), encoding="utf-8")
            with patch.dict(os.environ, {"PATH": f"{codex_bin}{os.pathsep}{os.environ['PATH']}"}):
                refused_plan = trial.invoke(
                    "task", "plan", "--file", str(repair_ticket), "--context", "lab",
                    "--require-host", "root.nodes.review.nodes.checks=builder-host", "--json",
                    cwd=repo, worker_state=coord_state,
                )
            self.assertNotEqual(refused_plan.returncode, 0, refused_plan.stdout)
            self.assertIn("Direct cluster placement requires an implementation Task preview",
                          refused_plan.stderr)

            # When pre-Gate implement fails and suppresses root.nodes.review.nodes.checks,
            # downstream optional-input nodes (root.nodes.review.nodes.reduce) must NOT record
            # an invocation during ComputeBefore.
            suppressed_ticket = root / "suppressed-ticket.json"
            suppressed_ticket.write_text(json.dumps({
                "task_id": "dist-suppressed-gate",
                "kind": "implement",
                "verification": "review",
                "goal": "Create fixture.txt with done",
            }), encoding="utf-8")
            with patch.dict(os.environ, {"PATH": f"{codex_bin}{os.pathsep}{os.environ['PATH']}"}):
                plan = json.loads(trial.require(trial.invoke(
                    "task", "plan", "--file", str(suppressed_ticket), "--context", "lab",
                    "--require-host", "root.nodes.review.nodes.checks=builder-host", "--json",
                    cwd=repo, worker_state=coord_state,
                )))
                trial.require(trial.invoke(
                    "task", "run", "dist-suppressed-gate", "--confirm-plan", plan["plan_id"],
                    "--context", "lab", "--json",
                    cwd=repo, worker_state=coord_state,
                ))
            worker_state = root / "worker-compute-suppressed"
            (auth_dir / "fail-implement").write_text("1\n", encoding="utf-8")
            failed = run_worker_with_config(
                trial, trial.args.config, codex_bin, "dist-suppressed-gate", "compute", 1,
                worker_state,
            )
            self.assertNotEqual(failed.returncode, 0, failed.stdout)
            self.assertIn("did not reach its Gate", failed.stderr)
            # Inspect the worker's local compute Store to prove reduce never recorded an invocation.
            cas_dirs = list(worker_state.rglob("compute-1/cas/objects"))
            self.assertEqual(len(cas_dirs), 1, cas_dirs)
            for obj_file in cas_dirs[0].rglob("*"):
                if not obj_file.is_file():
                    continue
                raw = obj_file.read_bytes()
                if b"af/TaskInvocation@1" in raw:
                    inv = json.loads(raw)
                    self.assertNotEqual(
                        inv.get("payload", {}).get("node"),
                        "root.nodes.review.nodes.reduce",
                        f"downstream reduce recorded an invocation despite suppressed gate: {inv}",
                    )


class ReplicaConcurrency(unittest.TestCase):
    """Client concurrency guard: parallel `af cluster artifacts fetch` + concurrent `publish`.

    Exercises end-to-end client read-pin slot handling and concurrent transfers over a
    POSIX-locked wire; production server-side `Mount::lock` (`LockMode::Shared`/`Exclusive` and
    bounded `LOCK_WAIT`) is directly tested in
    `crates/af/src/cluster/artifacts/replica.rs::tests::replica_lock_allows_concurrent_reads_serializes_writes_and_bounds_wait`.
    """

    def test_concurrent_replica_store_and_fetch_without_contention(self):
        with cluster_trial(locked_wire=True) as (trial, root):
            payloads = []
            published = []
            for idx in range(6):
                data = os.urandom(256 * 1024)
                src = root / f"blob-{idx}.bin"
                src.write_bytes(data)
                obj = success(trial.artifact("publish", f"conc-{idx}", str(src)))["record"]["object"]
                payloads.append(data)
                published.append(obj)

            payload_w = os.urandom(512 * 1024)
            src_w = root / "blob-writer.bin"
            src_w.write_bytes(payload_w)

            def fetch_one(index):
                dst = root / f"fetched-{index}.bin"
                res = success(trial.artifact("fetch", f"conc-{index}", str(dst)))["object"]
                self.assertEqual(res, published[index])
                self.assertEqual(dst.read_bytes(), payloads[index])
                return index

            def publish_writer():
                return success(trial.artifact("publish", "conc-writer", str(src_w)))["record"]["object"]

            # 6 parallel readers contending with a concurrent writer on the same replica volumes.
            with ThreadPoolExecutor(max_workers=7) as pool:
                writer = pool.submit(publish_writer)
                readers = [pool.submit(fetch_one, idx) for idx in range(6)]
                published_w = writer.result()
                self.assertEqual(sorted(r.result() for r in readers), list(range(6)))

            dst_w = root / "fetched-writer.bin"
            self.assertEqual(
                success(trial.artifact("fetch", "conc-writer", str(dst_w)))["object"],
                published_w,
            )
            self.assertEqual(dst_w.read_bytes(), payload_w)


class LargeBundleCeiling(unittest.TestCase):
    """P1 regression guard: direct bundle admits afactory-scale repos above legacy 64 MiB cap."""

    def test_large_repo_above_legacy_64mib_transfers_and_oversized_refused(self):
        with cluster_trial(budget=200_000) as (trial, root):
            repo = make_git_pagination_repo(trial, root)
            # Add 50 MiB of raw source blobs (10 x 5 MiB) -> > 45 MiB legacy MAX_RAW and
            # ~67 MiB base64 JSON bundle (> 64 MiB legacy MAX_BYTES).
            assets = repo / "large_assets"
            assets.mkdir()
            chunk = (b"afactory-distributed-large-repo-fixture-" * 128)[:5120] * 1024  # 5 MiB
            for idx in range(10):
                (assets / f"part-{idx:02d}.dat").write_bytes(chunk[:-4] + f"{idx:04d}".encode())
            for args in (("add", "large_assets"), ("commit", "-q", "-m", "add 50 MiB assets")):
                trial.require(trial.invoke(*args, cwd=repo, git=True))

            coord_state = root / "coord-state"
            register_workers(trial)
            plan = json.loads(trial.require(trial.invoke(
                "task", "plan", "--file", "ticket.json", "--context", "lab",
                "--require-host", "root.nodes.check=builder-host", "--json",
                cwd=repo, worker_state=coord_state,
            )))
            confirmed = json.loads(trial.require(trial.invoke(
                "task", "run", "pagination-cli", "--confirm-plan", plan["plan_id"],
                "--context", "lab", "--json",
                cwd=repo, worker_state=coord_state,
            )))
            input_pkg = confirmed["execution"]["input"]
            self.assertGreater(input_pkg["length"], 64 * 1024 * 1024)
            fetched_path = root / "large-input.json"
            fetch_reply = trial.artifact("fetch", input_pkg["version"], str(fetched_path))
            fetched = success(fetch_reply)
            self.assertEqual(fetched["object"], input_pkg)
            self.assertEqual(fetched_path.stat().st_size, input_pkg["length"])

            # Run the compute worker on the >64 MiB input so a real candidate bundle referencing
            # the >64 MiB input is published and validated against the published wire schemas.
            trial.require(trial.invoke(
                "cluster", "worker", "run", "pagination-cli", "--context", "lab",
                "--worker", "compute", "--epoch", "1",
                worker_state=root / "worker-compute",
            ))
            after_compute = json.loads(trial.require(trial.invoke(
                "task", "show", "pagination-cli", "--context", "lab", "--json",
            )))
            candidate_pkg = after_compute["execution"]["stage"]["candidate"]["package"]
            self.assertGreater(candidate_pkg["length"], 64 * 1024 * 1024)
            candidate_path = root / "large-candidate.json"
            success(trial.artifact("fetch", candidate_pkg["version"], str(candidate_path)))
            evidence_dir = os.environ.get("AF_E2E_DISTRIBUTED_EVIDENCE")
            if evidence_dir:
                ev = Path(evidence_dir)
                (ev / "status.json").write_text(json.dumps(after_compute), encoding="utf-8")
                (ev / "fetch.json").write_text(json.dumps(fetch_reply), encoding="utf-8")
                shutil.copyfile(candidate_path, ev / "candidate-bundle.json")

            # Artifacts exceeding the 256 MiB ceiling are still refused fail-closed.
            oversized = root / "oversized.bin"
            with oversized.open("wb") as fh:
                fh.truncate(256 * 1024 * 1024 + 1)
            refused(trial.artifact("publish", "too-big", str(oversized)), "bounds_exceeded")


class CrossHostClockSkew(unittest.TestCase):
    """Clock skew guard: minor cross-host lag completes; excessive lag fails closed."""

    def _shift_input_bundle_forward(self, root, confirmed, skew_ms):
        """Shift post-opening events in the confirmed input bundle forward by `skew_ms`."""
        input_pkg = confirmed["execution"]["input"]
        version = input_pkg["version"]
        bundle = json.loads((root / "a" / version).read_bytes())
        # Shift post-opening events (sequence >= 1) forward so the Task's immutable
        # opening owner digest stays identical while `last_time` / `lease_until` run ahead
        # of the remote worker by skew_ms.
        for event in bundle["events"]:
            if event["sequence"] == 0:
                continue
            payload = event["payload"]
            if "now_unix_ms" in payload:
                payload["now_unix_ms"] += skew_ms
            change = payload.get("change")
            if isinstance(change, dict) and "lease_until_unix_ms" in change:
                change["lease_until_unix_ms"] += skew_ms
        shifted = json.dumps(bundle, separators=(",", ":")).encode("utf-8")
        new_cid = receipts.content_id(shifted)
        new_len = len(shifted)
        for node in ("a", "d", "c"):
            (root / node / version).write_bytes(shifted)
        state_path = root / "curl.json"
        data = json.loads(state_path.read_bytes())
        for key, row in data["rows"].items():
            val = json.loads(base64.b64decode(row["value"]))
            changed = False
            if key.endswith("/direct-dispatch/pagination-cli"):
                val["input"]["content_id"] = new_cid
                val["input"]["length"] = new_len
                changed = True
            elif key.endswith("/artifact-index") and version in val.get("versions", {}):
                entry = val["versions"][version]
                entry["object"]["content_id"] = new_cid
                entry["object"]["length"] = new_len
                for node in list(entry["state"]["receipts"]):
                    placement = json.loads((root / node / "placement.json").read_text(encoding="utf-8"))
                    entry["state"]["receipts"][node] = base.sign(
                        root / node / "signing", receipts.SIGNING_DOMAIN,
                        receipts.signed_bytes(entry["object"], placement),
                    )
                changed = True
            if changed:
                row["value"] = base64.b64encode(json.dumps(val).encode("utf-8")).decode("ascii")
        state_path.write_text(json.dumps(data), encoding="utf-8")

    def _run_skew_case(self, skew_ms, *, expect_success):
        with cluster_trial(budget=200_000) as (trial, root):
            repo = make_git_pagination_repo(trial, root)
            coord_state = root / "coord-state"
            register_workers(trial)

            plan = json.loads(trial.require(trial.invoke(
                "task", "plan", "--file", "ticket.json", "--context", "lab",
                "--require-host", "root.nodes.check=builder-host", "--json",
                cwd=repo, worker_state=coord_state,
            )))
            confirmed = json.loads(trial.require(trial.invoke(
                "task", "run", "pagination-cli", "--confirm-plan", plan["plan_id"],
                "--context", "lab", "--json",
                cwd=repo, worker_state=coord_state,
            )))
            self._shift_input_bundle_forward(root, confirmed, skew_ms)

            compute_res = trial.invoke(
                "cluster", "worker", "run", "pagination-cli", "--context", "lab",
                "--worker", "compute", "--epoch", "1",
                worker_state=root / "worker-compute",
            )
            if not expect_success:
                self.assertNotEqual(compute_res.returncode, 0, compute_res.stdout)
                self.assertIn("Cluster host clock lags the Task journal", compute_res.stderr)
                return

            trial.require(compute_res)
            trial.require(trial.invoke(
                "cluster", "worker", "run", "pagination-cli", "--context", "lab",
                "--worker", "builder", "--epoch", "1",
                worker_state=root / "worker-builder",
            ))
            awaiting = json.loads(trial.require(trial.invoke(
                "task", "show", "pagination-cli", "--context", "lab", "--json",
            )))
            self.assertEqual(awaiting["status"], "awaiting_decision")
            decision = awaiting["decision"]
            trial.require(trial.invoke(
                "cluster", "decision", "answer", decision["id"], "--context", "lab",
                "--expected-revision", str(decision["revision"]), "--choice", "accept",
            ))
            req_c2 = trial.request("compute-epoch-2", "advance_epoch", worker="compute", expected_epoch=1)
            success(trial.metadata("apply", "--request", str(req_c2)))
            trial.require(trial.invoke(
                "cluster", "worker", "advertise", "--context", "lab",
                "--worker", "compute", "--epoch", "2", "--host", "compute-host", "--capability", "compute",
            ))
            trial.require(trial.invoke(
                "cluster", "worker", "run", "pagination-cli", "--context", "lab",
                "--worker", "compute", "--epoch", "2",
                worker_state=root / "worker-compute",
            ))
            done = json.loads(trial.require(trial.invoke(
                "task", "show", "pagination-cli", "--context", "lab", "--json",
            )))
            self.assertEqual(done["status"], "completed")
            completion = done["execution"]["stage"]["completion"]
            self.assertTrue(completion["accepted"])
            _, final_bundle = fetch_json_bundle(
                trial, completion["package"]["version"], root / "skew-final.json",
            )
            times = [
                e["payload"]["now_unix_ms"]
                for e in final_bundle["events"]
                if "now_unix_ms" in e["payload"]
            ]
            self.assertEqual(times, sorted(times), "event journal must remain monotonic")

    def test_minor_clock_skew_completes_and_excessive_skew_refused(self):
        self._run_skew_case(5_000, expect_success=True)
        # 45s exceeds the 30s cross-host skew limit while staying inside the 60s opening lease.
        self._run_skew_case(45_000, expect_success=False)

    def test_lagging_host_respects_declared_attempt_wall(self):
        """A lagging host (10 s behind) must NOT extend a 1.5 s Attempt wall to 11.5 s."""
        with cluster_trial(budget=200_000) as (trial, root):
            repo = make_git_pagination_repo(trial, root)
            impl_dir = repo / ".af/task-packages/fixture/implementer"
            manifest_path = impl_dir / "worker.toml"
            manifest_path.write_text(
                manifest_path.read_text(encoding="utf-8").replace("wall_ms = 5000", "wall_ms = 1500"),
                encoding="utf-8",
            )
            # Emit a deterministic marker and write pagination.py BEFORE sleeping 4.5 s so the
            # test proves the slow Worker actually launched and was killed by its 1.5 s Attempt
            # wall rather than failing before startup (or running for 11.5 s under 10 s lag).
            (impl_dir / "worker.py").write_text(
                "import json, sys, time\n"
                "json.load(sys.stdin)\n"
                "open('pagination.py', 'w').write('# SLOW_WORKER_STARTED\\n')\n"
                "sys.stderr.write('SLOW_WORKER_STARTED\\n')\n"
                "sys.stderr.flush()\n"
                "time.sleep(4.5)\n"
                "open('pagination.py', 'w').write('def paginate(items, offset=0, limit=2):\\n    return items[offset:offset+limit]\\n')\n"
                "print(json.dumps({'schema': 'af.worker-reply/1', 'outputs': {'report': [{'summary': 'too slow'}]}}))\n",
                encoding="utf-8",
            )
            # Recompute fixture/implementer package digest matching af_pipeline_config::lock.
            domain_content = b"review.kernel/content-id/v1\x00"
            listed = {}
            for path in sorted(impl_dir.rglob("*")):
                if path.is_file():
                    rel = path.relative_to(impl_dir).as_posix()
                    listed[rel] = f"sha256:{hashlib.sha256(domain_content + path.read_bytes()).hexdigest()}"
            payload = json.dumps(
                {"files": listed, "kind": "reviewer-package@1"},
                sort_keys=True,
                separators=(",", ":"),
            ).encode("utf-8")
            new_digest = f"sha256:{hashlib.sha256(domain_content + payload).hexdigest()}"
            catalog_path = repo / ".af/task-catalog.toml"
            catalog_text = catalog_path.read_text(encoding="utf-8")
            old_marker = '[packages."fixture/implementer"]\nversion = "1.0.0"\ndigest = "'
            start = catalog_text.index(old_marker) + len(old_marker)
            end = catalog_text.index('"', start)
            catalog_path.write_text(
                catalog_text[:start] + new_digest + catalog_text[end:],
                encoding="utf-8",
            )
            for args in (("add", "."), ("commit", "-q", "-m", "slow implementer 1.5s wall")):
                trial.require(trial.invoke(*args, cwd=repo, git=True))

            coord_state = root / "coord-state"
            register_workers(trial)
            plan = json.loads(trial.require(trial.invoke(
                "task", "plan", "--file", "ticket.json", "--context", "lab",
                "--require-host", "root.nodes.check=builder-host", "--json",
                cwd=repo, worker_state=coord_state,
            )))
            confirmed = json.loads(trial.require(trial.invoke(
                "task", "run", "pagination-cli", "--confirm-plan", plan["plan_id"],
                "--context", "lab", "--json",
                cwd=repo, worker_state=coord_state,
            )))
            self._shift_input_bundle_forward(root, confirmed, 10_000)

            worker_state = root / "worker-compute"
            started = time.monotonic()
            compute_res = trial.invoke(
                "cluster", "worker", "run", "pagination-cli", "--context", "lab",
                "--worker", "compute", "--epoch", "1",
                worker_state=worker_state,
            )
            elapsed = time.monotonic() - started
            after = json.loads(trial.require(trial.invoke(
                "task", "show", "pagination-cli", "--context", "lab", "--json",
            )))
            # The 1.5 s Attempt wall must kill the 4.5 s worker well before it could finish;
            # it must NEVER produce a candidate stage.
            self.assertNotEqual(compute_res.returncode, 0, compute_res.stdout)
            self.assertNotIn(
                "candidate",
                after.get("execution", {}).get("stage", {}),
                (
                    f"lagging host extended Attempt wall and allowed 4.5s worker to succeed "
                    f"(elapsed={elapsed:.2f}s, status={after}, stderr={compute_res.stderr})"
                ),
            )
            self.assertLess(
                elapsed, 8.0,
                f"expected 1.5s Attempt wall enforcement, but worker took {elapsed:.2f}s",
            )
            # Prove the slow Worker actually launched and settled specifically with
            # `cause == "attempt_wall"` rather than failing during unpack, lease, or startup.
            sqlite_files = list(worker_state.rglob("events.sqlite"))
            self.assertTrue(sqlite_files, f"missing worker task journal under {worker_state}")
            db_path = sqlite_files[0]
            cas_root = db_path.parent / "cas"

            def read_cas(digest):
                hex_part = digest.split(":", 1)[1]
                path = cas_root / "objects" / hex_part[:2] / hex_part[2:]
                self.assertTrue(path.is_file(), f"missing CAS object {digest} at {path}")
                return path.read_bytes()

            with sqlite3.connect(db_path) as conn:
                rows = conn.execute(
                    "SELECT type, payload FROM events ORDER BY sequence"
                ).fetchall()
            started_attempt = False
            wall_diag = None
            raw_ids = []
            for event_type, payload_text in rows:
                payload = json.loads(payload_text)
                change = payload.get("change")
                if not isinstance(change, dict) or change.get("kind") != "execution_recorded":
                    continue
                record = json.loads(read_cas(change["record_id"])).get("payload", {})
                if record.get("kind") == "started":
                    started_attempt = True
                elif record.get("kind") == "settled":
                    result = record.get("result", {})
                    if result.get("kind") == "failed" and result.get("diagnostic_id"):
                        wall_diag = json.loads(read_cas(result["diagnostic_id"]))
                    raw_ids.extend(record.get("raw_artifact_ids", []))
            self.assertTrue(started_attempt, "Attempt never started before compute worker exited")
            self.assertIsNotNone(wall_diag, "settled Attempt lacked a failure diagnostic")
            self.assertEqual(
                wall_diag.get("cause"),
                "attempt_wall",
                f"expected attempt_wall diagnostic, got {wall_diag}",
            )
            # Confirm the slow Worker process genuinely ran (captured stderr or partial tree).
            worker_evidence = b"".join(read_cas(aid) for aid in raw_ids)
            saw_marker = b"SLOW_WORKER_STARTED" in worker_evidence
            if not saw_marker:
                for aid in raw_ids:
                    try:
                        env = json.loads(read_cas(aid))
                    except ValueError:
                        continue
                    partial_id = env.get("payload", {}).get("partial_candidate_id")
                    if partial_id:
                        partial_env = json.loads(read_cas(partial_id))
                        for entry in partial_env.get("payload", {}).get("files", []):
                            if entry.get("path") == "pagination.py" and entry.get("content_id"):
                                if b"SLOW_WORKER_STARTED" in read_cas(entry["content_id"]):
                                    saw_marker = True
                                    break
            self.assertTrue(
                saw_marker,
                f"no evidence that slow Worker launched before Attempt wall (raw_ids={raw_ids}, diag={wall_diag})",
            )


if __name__ == "__main__":
    if len(sys.argv) >= 3 and sys.argv[1] == "--locked-replica-wire":
        raise SystemExit(locked_replica_wire(Path(sys.argv[2]), sys.argv[3:]))
    unittest.main()
