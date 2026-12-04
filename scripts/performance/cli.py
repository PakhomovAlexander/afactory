#!/usr/bin/env python3
"""AF continuous performance laboratory (packages p1, p2, p3a, p3b, p4, p5, p6a, p6b, p7).

    python3 scripts/performance/cli.py list --suite fixtures/performance/suite.toml
    python3 scripts/performance/cli.py plan --base REF --head REF --tier quick ... \
        [--build-image IMAGE@sha256:... | --trusted-host-build]
    python3 scripts/performance/cli.py build --plan run.json [--repo .]
    python3 scripts/performance/cli.py run --plan run.json --build DIR --shard I --run-dir DIR \
        (--trusted-local --scratch DIR | --container --image sha256:... --scratch-fs MOUNT)
    python3 scripts/performance/cli.py aggregate --run DIR [--shard-bundle DIR...]
    python3 scripts/performance/cli.py compare --run DIR [--output verdict.json]
    python3 scripts/performance/cli.py golden [--write]
    python3 scripts/performance/cli.py capabilities [--scratch PATH]
    python3 scripts/performance/cli.py probe --trusted-local --build DIR --side SIDE \
        --instance ID --scratch DIR [--trace-output PATH]
    python3 scripts/performance/cli.py judge --request PATH --stdout PATH --exit-code N
    python3 scripts/performance/cli.py report --run DIR --output DIR [--job-summary PATH]
    python3 scripts/performance/cli.py profile --plan run.json (--case ID... | --verdict PATH)
        --recipe ID --output DIR [--build DIR | --no-build] [--parent-build DIR]
        [--perf PATH] [--inferno-bin DIR] [--samply PATH] [--valgrind-bin DIR]
        [--telemetry spans|content]
    python3 scripts/performance/cli.py telemetry-run --profile ID --trigger T --baseline-af PATH \
        --candidate-af PATH --baseline-sha SHA --candidate-sha SHA --authority-sha SHA \
        --output DIR
    python3 scripts/performance/cli.py telemetry-verify --result DIR [--summary]
    python3 scripts/performance/cli.py telemetry-history --root DIR [--import DIR...]
    python3 scripts/performance/cli.py telemetry-schedule --event-name NAME --sha SHA ...
    python3 scripts/performance/cli.py report --run DIR --output DIR [--diagnostic DIR...]
    python3 scripts/performance/cli.py ci-schedule --event-name NAME --event PATH --sha SHA ...
    python3 scripts/performance/cli.py ci-pack|ci-unpack|ci-stage|ci-aggregate|ci-credentials|
        ci-scratch ...
    python3 scripts/performance/cli.py ci-release-handoff --event-name NAME --event PATH ...
    python3 scripts/performance/cli.py ci-release-confirm --handoff DIR ...
    python3 scripts/performance/cli.py cohort-declare --authority SHA --cohort-id ID --tier T \
        --environment ID --recipe ID --group ID 'CPU MODEL' 'IMAGE' --start-date YYYY-MM-DD \
        --repository OWNER/NAME --after-run-number N [--branch main] [--days N] \
        --output cohort.json
    python3 scripts/performance/cli.py plan --scope calibration --authority SHA --cohort PATH \
        --member ID [--calibration PATH] ...
    python3 scripts/performance/cli.py calibration-prepare [--repo DIR] --cohort PATH \
        --evidence DIR --output calibration-parameters.json
    python3 scripts/performance/cli.py readiness [--repo DIR] --cohort PATH --calibration PATH \
        --evidence DIR --output readiness.json [--job-summary PATH]
    python3 scripts/performance/cli.py activate --verify [--manifest PATH] [--repo DIR] \
        [--revision REV] [--output PATH]
    python3 scripts/performance/cli.py activate --verify-proposed --base SHA --revision SHA \
        --repository OWNER/NAME [--token-env VAR] [--output PATH]
    python3 scripts/performance/cli.py equivalence-evidence --calibrated-activation PATH \
        --authority SHA --group ID --adapter-file PATH... --golden DIR=RUN \
        --post-merge-aa DIR=RUN --output equivalence.json
    python3 scripts/performance/cli.py cost-report --run DIR[=cold|warm]... --output cost.json
    python3 scripts/performance/cli.py shipping-report --suite PATH --run DIR... \
        --output shipping.json
    python3 scripts/performance/cli.py measure --case ID --metric KEY   (staged bootstrap only)
    python3 scripts/performance/cli.py harness-digest [--root DIR] [--check | --preflight | --development-preflight | --write] [--json]
    python3 scripts/performance/cli.py history --inputs DIR... --output DIR
    python3 scripts/performance/cli.py archive --root DIR (--init [--capacity-bytes N] |
        --import RUN_DIR | --fetch ACTIONS_RUN_ID --repository OWNER/NAME | --retain |
        --pin RUN_ID --reason REASON | --supersede RUN_ID | --status)

`list` and `plan` never build or execute anything; `compare` recomputes a verdict from
retained evidence and never adds a sample. `plan` also freezes how a Linux recipe without its
own image pin builds: in an image configured with `--build-image`, or as an explicitly trusted
host process with `--trusted-host-build`. `golden` checks (or rewrites) the native oracle's
golden entries from the independent reference generator; it never runs the product. `build`
builds a frozen plan's products and its one authority supervisor below the checkout's
target/performance/<run>, exactly as the plan froze them, and writes builds.json beside the
hashed artifacts, recording the run's execution start and total deadline; it runs no
sample. `run` executes exactly one frozen shard of a plan from a verified build, in the plan's
environment on this host, and writes that shard's bundle below the run directory; it never
rebuilds, retries or reorders. `aggregate` imports shard bundles uploaded from other hosts and
recomputes the verdict over every planned slot. `capabilities` reports what this host can
execute and why anything is unavailable.
`probe` runs one native probe sample, in explicitly trusted local mode, under the authority
supervisor and judges it against the golden entries; `judge` judges a recorded probe
execution. Neither writes evidence or makes a speed claim. `report` recomputes a run's verdict
and writes its self-contained offline report, matching JSON and job-summary table below a new
directory; it exits with the verdict's code. `history` writes compatible history across run
directories and archive roots, each run's report beside it. `archive` is the trusted collector's
content-addressed filesystem archive: it imports a verified run directory, fetches a run's
Actions transport artifacts with a read-only token named by --token-env, applies retention and
pins, and reports its health; it never executes anything it imports. Exit codes: 0 pass or
success, 2 invalid input or impossible plan, 3 fail, 4 incomplete evidence or unavailable
baseline, authority, toolchain, containment or archive health. `profile` creates one separate,
bounded diagnostic child run of a comparison (ADR-0174): it freezes a child plan linked to its
parent, selects explicit cases or the parent verdict's regressed then inconclusive ones, builds
the diagnostic recipe, and records CPU profiles with flamegraphs, phase traces with their
overhead, or counters, of native or CLI cases, each with what it observed or why it is
unavailable and how to reproduce it, in the explicitly selected trusted local or contained Linux
mode (ADR-0176); it never changes the parent's verdict. With `--telemetry spans|content` it
also records each eligible CLI case once per side at that level and reads it back through the
side's own `af telemetry` documents (ADR-0214). It exits 4 when anything requested is
unavailable. `probe --trace-output` writes a perf-trace probe's validated phase trace and its
region breakdown, a diagnostic never judged. `telemetry-run` measures Telemetry's own cost and
read latency on a baseline and a candidate binary with this checkout's bench scripts, advisory
and never a verdict; `telemetry-verify` reads its result bundle back offline and recomputes it;
`telemetry-history` keeps verified results in a durable root and draws their compatible history;
`telemetry-schedule` resolves one event of the Performance telemetry workflow (ADR-0214). The
`ci-*` commands are the continuous workflow's steps (ADR-0177): `ci-schedule`
resolves one Actions event from the trusted control and freezes its comparisons; `ci-pack` and
`ci-unpack` move one verified build to its shards with its modes; `ci-stage` writes a shard's
evidence as its transport artifact; `ci-aggregate` imports every arrived shard and reports;
`ci-credentials` refuses credentials where none may be; `ci-scratch` prepares a hosted runner's
loop-mounted sample scratch. `ci-release-handoff` verifies a completed upstream Release run with
a read-only token and decides, from the claim history, whether this run claims its release;
`ci-release-confirm` measures only when the written claim is the first valid one (ADR-0180).
`activate --verify` checks an activation manifest from its reviewed records alone, as every
active plan does (ADR-0183). `activate --verify-proposed` is the trusted activation workflow's
step (ADR-0184): run from the pull request's base revision, it compares the proposed activation
with that base and, when the manifest or a record it names changed, fetches the cohort's
retained Actions evidence (and a bridge's two runs) with a read-only token and recomputes
readiness and the bridge's evidence from it; an unchanged activation is verified locally. Both
activate nothing and exit 0 only when the activation verifies. `equivalence-evidence` computes a
bridge's execution evidence from its golden-check and post-merge A/A runs and exits 0 only when
both verify. `cost-report` and `shipping-report` compute the cost and shipping-budget
demonstrations from retained runs and exit 0 only when measured evidence demonstrates them.
`measure` is one repetition of a guarded kernel experiment (ADR-0185), reached only through the
literal bootstrap a captured code policy runs after it verified the protected harness: it builds
the probe offline into the kernel's target, runs one judged nonspawning library sample and
prints one `af.measure-report/1` line, or exits nonzero with no report. `harness-digest` prints
the protected harness digest. `--check` requires the staged policy, its inventory and any
installed guarded measure to match it. `--preflight` verifies the carried release artifacts
against the Git baseline or requires an exact staged pair in a sealed checkout.
`--development-preflight` checks feature inputs and the retained binding, including in sealed
Task Snapshots. `--write`
renders the staged pair.
"""
import argparse
import contextlib
import json
import os
import sys
import subprocess
import time

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

# -B prevents writes, but Python still reads matching timestamp/size bytecode caches.
# Refuse them before importing any measurement/verifier code: only source is authority.
def _source_only_library():
    library = os.path.join(os.path.dirname(os.path.abspath(__file__)), "perflab")
    pending, entries = [library], 0
    while pending:
        directory = pending.pop()
        if os.path.islink(directory):
            raise SystemExit("measurement library must not contain directory links")
        with os.scandir(directory) as listing:
            for entry in listing:
                entries += 1
                if entries > 4096:
                    raise SystemExit("measurement library exceeds its 4096-entry bound")
                if entry.is_symlink():
                    raise SystemExit("measurement library must not contain links")
                if entry.name == "__pycache__" or entry.name.endswith((".pyc", ".pyo")):
                    raise SystemExit("measurement library bytecode cache refused; use a clean "
                                     "trusted source installation")
                if entry.is_dir(follow_symlinks=False):
                    pending.append(entry.path)


_source_only_library()

from perflab import activation, archive, builds, bundle, calibration  # noqa: E402
from perflab import capability, contracts, costs  # noqa: E402
from perflab import diagnostics  # noqa: E402
from perflab import budget as deadlines  # noqa: E402
from perflab import build_pack, ci, credentials, git_refs, host_prep  # noqa: E402
from perflab import history, kernel_guard, kernel_measure, oracle, phase_trace, planning  # noqa: E402
from perflab import reference, render, telemetry_collect, telemetry_lab  # noqa: E402
from perflab import release, report, runner  # noqa: E402
from perflab import transport  # noqa: E402
from perflab import suite as suite_module  # noqa: E402
from perflab.evaluate_results import InvalidInput, compare  # noqa: E402
from perflab.values import ContractError, document_bytes, require  # noqa: E402

EXIT_INVALID = 2
EXIT_FAIL = 3
EXIT_UNAVAILABLE = 4


def _emit(data, output):
    if output:
        with open(output, "wb") as stream:
            stream.write(data)
    else:
        sys.stdout.buffer.write(data)
        sys.stdout.flush()


def _refuse(status, reason, detail):
    doc = {"schema": contracts.REFUSAL_SCHEMA, "status": status, "reason": reason,
           "detail": detail[:4096]}
    sys.stdout.buffer.write(contracts.write_bytes(doc, "plan-refusal"))
    sys.stderr.write("refused (%s): %s\n" % (reason, detail))
    return EXIT_INVALID if status == "invalid" else EXIT_UNAVAILABLE


def cmd_list(args):
    try:
        loaded = suite_module.load(args.suite)
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid registry: %s\n" % error)
        return EXIT_INVALID
    doc = loaded.doc
    if doc["probe"]["state"] == "supported":
        try:
            oracle.check_coverage(doc, oracle.load_golden(oracle.golden_path(args.suite, doc)))
        except (ContractError, OSError) as error:
            sys.stderr.write("invalid golden entries: %s\n" % error)
            return EXIT_INVALID
    tiers = {}
    for tier in sorted(doc["tiers"]):
        rows = []
        for item in loaded.instances(tier):
            case = doc["cases"][item["case_id"]]
            rows.append({"instance_id": item["instance_id"], "case_id": item["case_id"],
                         "criticality": item["criticality"], "pairs": case["pairs"][tier],
                         "execution": case["execution"]["state"],
                         "oracle": case["oracle"]["state"]})
        tiers[tier] = rows
    summary = {"schema": "af.perf-list/1", "suite_id": doc["suite_id"],
               "suite_sha256": loaded.raw_sha256, "policy_digest": loaded.policy_digest,
               "capabilities": {
                   "recipes": dict((key, value["state"]) for key, value in
                                   sorted(doc["recipes"].items())),
                   "environments": dict((key, value["state"]) for key, value in
                                        sorted(doc["environments"].items())),
                   "budgets": dict((key, value["state"]) for key, value in
                                   sorted(doc["budgets"].items()))},
               "tiers": tiers}
    if args.json:
        sys.stdout.write(json.dumps(summary, indent=2, sort_keys=True) + "\n")
        return 0
    print("%s  policy %s" % (doc["suite_id"], loaded.policy_digest))
    for tier, rows in tiers.items():
        critical = sum(1 for row in rows if row["criticality"] == "critical")
        print("\n%s: %d instances, K = %d critical" % (tier, len(rows), critical))
        for row in rows:
            print("  %-64s %-8s N=%-3d %s, oracle %s" % (
                row["instance_id"], row["criticality"], row["pairs"], row["execution"],
                row["oracle"]))
    print("\nbudgets:")
    for budget_id, budget in sorted(doc["budgets"].items()):
        cases = sorted(case_id for case_id, case in doc["cases"].items()
                       if budget_id in case["budgets"])
        print("  %s  %s  cases %s" % (budget_id, budget["state"], ", ".join(cases)))
    return 0


def _load_json(path, name):
    with open(path, "rb") as stream:
        return contracts.read_json(stream.read(contracts.limits.MAX_JSON_BYTES + 1), name, path)


def cmd_plan(args):
    try:
        request = planning.Request(
            trigger=args.trigger, tier=args.tier, scope=args.scope, base=args.base,
            head=args.head, control=args.control, authority=args.authority,
            cases=args.case or [], shards=args.shards, pairs=args.pairs, seed=args.seed,
            run_id=args.run_id, parent_run_id=args.parent_run_id,
            environment=args.environment, pr_number=args.pr_number,
            pr_base_sha=args.pr_base_sha, pr_head_sha=args.pr_head_sha,
            remeasure_of=args.remeasure_of, member=args.member,
            cohort=_load_json(args.cohort, "cohort") if args.cohort else None,
            calibration=(_load_json(args.calibration, "calibration-parameters")
                         if args.calibration else None),
            parent_plan=_load_json(args.parent, "run") if args.parent else None,
            build_image=args.build_image, trusted_host_build=args.trusted_host_build)
        if args.scope != "diagnostic":
            if not args.head or not args.tier:
                raise ContractError("plan needs --head and --tier")
        result = planning.plan(git_refs.Git(args.repo), request)
    except git_refs.Unavailable as error:
        return _refuse("unavailable", error.reason, str(error))
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_plan", str(error))
    _emit(document_bytes(result), args.output)
    sys.stderr.write("frozen %s plan %s: %d instances, K = %d, %d shards\n" % (
        result["scope"], result["plan_digest"], len(result["cases"]),
        result["verdict_policy"]["family_size"], len(result["shards"])))
    return 0


def cmd_cohort_declare(args):
    """Declare a complete calibration cohort from the proposed authority's own registry."""
    try:
        git = git_refs.Git(args.repo)
        authority = git.resolve(args.authority, "--authority")
        suite = planning.read_suite(git, authority)
        groups = [calibration.parse_group(text) for text in args.group]
        doc = calibration.declare(suite, authority, args.cohort_id, args.tier, args.environment,
                                  args.recipe, groups, args.start_date, args.repository,
                                  args.after_run_number, args.days, args.preparation_members,
                                  args.preparation_iterations, args.branch)
    except git_refs.Unavailable as error:
        sys.stderr.write("unavailable: %s\n" % error)
        return EXIT_UNAVAILABLE
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid cohort: %s\n" % error)
        return EXIT_INVALID
    _emit(contracts.write_bytes(doc, "cohort"), args.output)
    sys.stderr.write("declared cohort %s %s: %d members over %d days\n" % (
        doc["cohort_id"], contracts.canonical_digest(doc), len(doc["members"]),
        doc["schedule"]["minimum_days"]))
    return 0


def _collected(args, sealed=None):
    import tempfile
    cohort = _load_json(args.cohort, "cohort")
    git = git_refs.Git(args.repo)
    replan = calibration.replanner(git, cohort, sealed)
    scratch = tempfile.mkdtemp(prefix="af-perf-calibration-")
    return cohort, scratch, calibration.collect(cohort, args.evidence, scratch, replan,
                                                calibration.producer_check(git, cohort))


def cmd_calibration_prepare(args):
    """Seal the calibration parameters from the cohort's A/A and preparation evidence."""
    import shutil
    scratch = None
    try:
        cohort, scratch, (runs, refused, _) = _collected(args)
        doc = calibration.prepare(cohort, runs, calibration.tolerances_of(runs, cohort))
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid calibration evidence: %s\n" % error)
        return EXIT_INVALID
    finally:
        if scratch is not None:
            shutil.rmtree(scratch, ignore_errors=True)
    data = contracts.write_bytes(doc, "calibration-parameters")
    _emit(data, args.output)
    unavailable = sum(1 for group in doc["groups"] if group["iterations"] is None)
    sys.stderr.write("sealed calibration parameters %s: %d case/group entries, %d without a "
                     "loop count; %d dispatch(es) and artifact(s) refused\n"
                     % (contracts.canonical_digest(doc), len(doc["groups"]), unavailable,
                        len(refused)))
    return 0


def cmd_readiness(args):
    """Recompute a cohort's readiness from its retained evidence; exit 0 only when ready."""
    import shutil
    scratch = None
    try:
        sealed = _load_json(args.calibration, "calibration-parameters")
        cohort, scratch, (runs, refused, history) = _collected(args, sealed)
        doc = calibration.readiness(cohort, sealed, runs, refused, history)
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid readiness evidence: %s\n" % error)
        return EXIT_INVALID
    finally:
        if scratch is not None:
            shutil.rmtree(scratch, ignore_errors=True)
    _emit(contracts.write_bytes(doc, "readiness"), args.output)
    if args.job_summary:
        with open(args.job_summary, "a", encoding="utf-8") as stream:
            stream.write(calibration.summary_markdown(doc) + "\n")
    sys.stderr.write("readiness of %s: %s (A/A %d/%d, power %d/%d whole trials)\n" % (
        doc["cohort_id"], "ready" if doc["ready"] else "not ready",
        doc["tallies"]["aa_within_tolerance"], doc["tallies"]["aa_members"],
        doc["tallies"]["power_qualifying"], doc["tallies"]["power_members"]))
    return 0 if doc["ready"] else EXIT_UNAVAILABLE


def cmd_activate(args):
    """Verify an activation manifest: `--verify` from its reviewed records alone, as every
    active plan does; `--verify-proposed` as the trusted activation workflow does, fetching and
    recomputing the retained evidence whenever the activation differs from `--base`. Exit 0
    only when it verifies."""
    import shutil
    import tempfile
    if not (args.verify or args.verify_proposed):
        sys.stderr.write("refused: activate only verifies (--verify or --verify-proposed); an "
                         "activation is a reviewed change, never written by this command\n")
        return EXIT_INVALID
    scratch = None
    try:
        git = git_refs.Git(args.repo)
        revision = git.resolve(args.revision, "--revision")
        evidence = None
        if args.verify_proposed:
            if not args.base:
                raise ContractError("--verify-proposed needs --base, the trusted control "
                                    "revision the proposal is compared with")
            base = git.resolve(args.base, "--base")
            changed = activation.proposed_changes(git, base, revision, args.manifest)
            manifest, _ = activation.read_manifest(git, revision, args.manifest)
            if manifest is None:
                sys.stderr.write("no activation at %s; nothing activates, nothing to verify\n"
                                 % revision[:12])
                return 0
            if changed:
                if not args.repository:
                    raise ContractError("--verify-proposed of a changed activation needs "
                                        "--repository OWNER/NAME, where its cohort ran")
                sys.stderr.write("the activation changed (%s): fetching its retained evidence\n"
                                 % ", ".join(changed[:8]))
                cohort = contracts.read_json(
                    git.read_file(revision, manifest["cohort_path"]) or b"", "cohort",
                    manifest["cohort_path"])
                collector = transport.Collector(
                    transport.HttpsTransport(), args.repository,
                    transport.token_from(os.environ, args.token_env), api_url=args.api_url)
                scratch = tempfile.mkdtemp(prefix="af-perf-activation-")
                evidence = activation.fetch_evidence(collector, cohort,
                                                     os.path.join(scratch, "evidence"))
                if manifest["admission"]["kind"] == "equivalent_adapter":
                    record = contracts.read_json(
                        git.read_file(revision, manifest["admission"]["equivalence_path"])
                        or b"", "equivalence", manifest["admission"]["equivalence_path"])
                    activation.fetch_bridge_runs(collector, record, evidence)
                os.makedirs(os.path.join(scratch, "runs"))
            else:
                sys.stderr.write("the activation is unchanged from %s: verified locally, its "
                                 "cohort not fetched again\n" % base[:12])
        verified = activation.verify(git, revision, args.manifest, evidence,
                                     None if scratch is None else os.path.join(scratch, "runs"))
    except git_refs.Unavailable as error:
        sys.stderr.write("unavailable: %s\n" % error)
        return EXIT_UNAVAILABLE
    except (ContractError, OSError) as error:
        sys.stderr.write("activation refused: %s\n" % error)
        return EXIT_INVALID
    finally:
        if scratch is not None:
            shutil.rmtree(scratch, ignore_errors=True)
    _emit(contracts.write_bytes(verified.doc, "activation-verification"), args.output)
    if args.job_summary:
        with open(args.job_summary, "a", encoding="utf-8") as stream:
            stream.write(activation.summary_markdown(verified.doc) + "\n")
    sys.stderr.write("verified %s activation %s of cohort %s (%s): calibrated %s on %s; "
                     "pending %s\n" % (verified.doc["admission"], verified.sha256,
                                       verified.doc["cohort_id"], verified.doc["mode"],
                                       verified.doc["environment_id"],
                                       ", ".join(verified.doc["calibrated_groups"]),
                                       ", ".join(verified.doc["pending"])))
    return 0


def cmd_equivalence_evidence(args):
    """Compute a bridge's execution evidence from its golden-check and post-merge A/A runs;
    exit 0 only when both verify."""
    try:
        git = git_refs.Git(args.repo)
        revision = git.resolve(args.revision, "--revision")
        base, _ = activation.read_manifest(git, revision, args.calibrated_activation)
        if base is None:
            raise ContractError("--calibrated-activation: %s is not in revision %s"
                                % (args.calibrated_activation, revision[:12]))
        cohort = contracts.read_json(git.read_file(revision, base["cohort_path"]) or b"",
                                     "cohort", base["cohort_path"])
        bridged = git.resolve(args.authority, "--authority")
        admission = {"equivalence_group": args.group, "adapter_files": args.adapter_file}
        ctx = activation.equivalence_module.context(
            cohort, base, admission, bridged, activation._adapters(git, bridged))
        runs = {}
        for role, text in (("golden", args.golden), ("post_merge_aa", args.post_merge_aa)):
            path, sep, number = text.rpartition("=")
            if not sep or not path or not number.isdigit():
                raise ContractError("--%s: RUN_DIR=ACTIONS_RUN_ID, not %r"
                                    % (role.replace("_", "-"), text))
            runs[role] = (path, int(number))
        doc = activation.equivalence_module.compute(ctx, runs)
    except git_refs.Unavailable as error:
        sys.stderr.write("unavailable: %s\n" % error)
        return EXIT_UNAVAILABLE
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid equivalence evidence: %s\n" % error)
        return EXIT_INVALID
    _emit(contracts.write_bytes(doc, "equivalence"), args.output)
    for line in activation.equivalence_module.summary(doc):
        sys.stderr.write(line + "\n")
    return 0 if doc["verified"] else EXIT_UNAVAILABLE


def cmd_cost_report(args):
    """The cost demonstration of retained runs; exit 0 only when it is demonstrated."""
    entries = []
    try:
        for item in args.run:
            path, sep, cache = item.rpartition("=")
            if not sep:
                # The cache is read from the run's build manifest (ADR-0184).
                entries.append((item, None))
                continue
            if not path:
                raise ContractError("--run: DIR, DIR=cold or DIR=warm, not %r" % item)
            entries.append((path, cache))
        doc = costs.cost_report(entries)
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid cost evidence: %s\n" % error)
        return EXIT_INVALID
    _emit(contracts.write_bytes(doc, "cost"), args.output)
    if args.job_summary:
        with open(args.job_summary, "a", encoding="utf-8") as stream:
            stream.write(costs.summary_markdown(doc) + "\n")
    sys.stderr.write("cost demonstration: %s over %d runs\n" % (doc["status"], len(doc["runs"])))
    return 0 if doc["status"] == "demonstrated" else EXIT_UNAVAILABLE


def cmd_shipping_report(args):
    """The shipping-budget demonstration of retained runs; exit 0 only when demonstrated, 3
    when a sample missed its limit."""
    try:
        doc = costs.shipping_report(suite_module.load(args.suite), args.run)
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid shipping evidence: %s\n" % error)
        return EXIT_INVALID
    _emit(contracts.write_bytes(doc, "shipping"), args.output)
    if args.job_summary:
        with open(args.job_summary, "a", encoding="utf-8") as stream:
            stream.write(costs.summary_markdown(doc) + "\n")
    sys.stderr.write("shipping budgets: %s over %d budget instances\n"
                     % (doc["status"], len(doc["budgets"])))
    return {"demonstrated": 0, "missed": EXIT_FAIL}.get(doc["status"], EXIT_UNAVAILABLE)


def cmd_compare(args):
    try:
        verdict = compare(args.run)
    except InvalidInput as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    _emit(document_bytes(verdict), args.output)
    aggregate = verdict["aggregate"]
    sys.stderr.write("%s (%s scope, %s evidence)%s\n" % (
        aggregate["result"], verdict["scope"], verdict["provenance"],
        "" if aggregate["satisfies_required_check"] else "; does not satisfy the required check"))
    for reason in aggregate["reasons"]:
        sys.stderr.write("  %s: %s\n" % (reason["code"], reason["detail"]))
    return aggregate["exit_code"]


def cmd_run(args):
    if args.trusted_local == args.container:
        sys.stderr.write("refused: choose exactly one of --trusted-local (macOS, a process "
                         "group, cases declared without Linux containment) and --container (a "
                         "pinned Linux sample container per sample)\n")
        return EXIT_INVALID
    try:
        options = runner.Options(
            plan=args.plan, build=args.build, shard=args.shard, run_dir=args.run_dir,
            repo=args.repo, mode=runner.TRUSTED_LOCAL if args.trusted_local
            else runner.LINUX_CONTAINER, scratch=args.scratch, docker=args.docker,
            image=args.image, scratch_fs=args.scratch_fs, deadline_unix_ms=args.deadline_unix_ms)
        doc = runner.run_shard(options)
    except runner.Unavailable as error:
        return _refuse("unavailable", error.reason, str(error))
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_run", str(error))
    print(os.path.join(args.run_dir, runner.SHARD_DIR, str(args.shard), runner.SHARD_FILE))
    sys.stderr.write("shard %d %s: %d of %d records, %d failed samples, %d unstarted%s\n" % (
        doc["shard"], doc["status"], doc["record_count"], doc["expected_records"],
        doc["slots"]["failed"], doc["slots"]["unstarted"],
        "; %s: %s" % (doc["failure"]["reason"], doc["failure"]["detail"])
        if doc["failure"] else ""))
    return 0 if doc["status"] == "complete" else EXIT_UNAVAILABLE


def _import_shard(run_dir, source, plan):
    """Copy one verified shard bundle into the run directory, never over a different one."""
    _, hashes = bundle.verify(source, plan["limits"]["shard_bundle_bytes"],
                              allowed=lambda path: path in (runner.SAMPLES, runner.SHARD_FILE)
                              or path.startswith(runner.LOGS + "/"), label=source)
    doc = contracts.read_json(bundle.read_member(source, runner.SHARD_FILE, hashes,
                                                 contracts.limits.MAX_JSON_BYTES, source),
                              "shard", os.path.join(source, runner.SHARD_FILE))
    if (doc["run_id"], doc["plan_digest"]) != (plan["run_id"], plan["plan_digest"]):
        raise ContractError("%s is a shard of another run or plan" % source)
    target = os.path.join(run_dir, runner.SHARD_DIR, str(doc["shard"]))
    if os.path.lexists(target):
        _, present = bundle.verify(target, plan["limits"]["shard_bundle_bytes"], label=target)
        if present != hashes:
            raise ContractError("%s already holds a different bundle of shard %d"
                                % (target, doc["shard"]))
        return doc["shard"], "already present"
    os.makedirs(os.path.join(run_dir, runner.SHARD_DIR), exist_ok=True)
    for relative in sorted(list(hashes) + [bundle.MANIFEST]):
        destination = os.path.join(target, relative)
        os.makedirs(os.path.dirname(destination), exist_ok=True)
        with open(os.path.join(source, relative), "rb") as stream:
            data = stream.read()
        with open(destination, "wb") as stream:
            stream.write(data)
    bundle.verify(target, plan["limits"]["shard_bundle_bytes"], label=target)
    return doc["shard"], "imported"


def cmd_aggregate(args):
    try:
        plan = _load_json(os.path.join(args.run, "run.json"), "run")
        for source in args.shard_bundle or []:
            index, what = _import_shard(args.run, source, plan)
            sys.stderr.write("shard %d %s from %s\n" % (index, what, source))
        verdict = compare(args.run)
    except InvalidInput as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    _emit(document_bytes(verdict), args.output)
    for entry in verdict["shards"]:
        sys.stderr.write("shard %d: %s, %d of %d planned records matched\n" % (
            entry["shard"], entry["status"] or "no evidence", entry["matched_records"],
            entry["expected_records"]))
    aggregate = verdict["aggregate"]
    sys.stderr.write("%s (%s scope, %s evidence)%s\n" % (
        aggregate["result"], verdict["scope"], verdict["provenance"],
        "" if aggregate["satisfies_required_check"] else "; does not satisfy the required check"))
    for reason in aggregate["reasons"]:
        sys.stderr.write("  %s: %s\n" % (reason["code"], reason["detail"]))
    return aggregate["exit_code"]


def cmd_golden(args):
    try:
        loaded = suite_module.load(args.suite)
        path = oracle.golden_path(args.suite, loaded.doc)
        generated = contracts.write_bytes(reference.golden_document(loaded.doc), "golden")
        if args.write:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "wb") as stream:
                stream.write(generated)
            return 0
        with open(path, "rb") as stream:
            current = stream.read()
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid golden input: %s\n" % error)
        return EXIT_INVALID
    if current != generated:
        sys.stderr.write("%s is not what perflab.reference derives; run python3 scripts/"
                         "performance/cli.py golden --write and review the change\n" % path)
        return 1
    return 0


def _report(result, stderr):
    sys.stdout.buffer.write(contracts.canonical_bytes(result) + b"\n")
    if stderr:
        sys.stderr.buffer.write(stderr[-4096:])
    sys.stderr.write("%s %s%s\n" % (result["instance_id"], result["status"], (
        ": %s: %s" % (result["failure"]["kind"], result["failure"]["detail"])
        if result["failure"] else "")))
    return 0 if result["status"] == "passed" else EXIT_FAIL


def _probe_binaries(args):
    """(supervisor, probe): from a verified build, rehashed now, or given explicitly."""
    if args.build:
        doc, paths = builds.verify_artifacts(args.build)
        side = args.side
        if side not in paths and side + "/probe" not in paths:
            raise ContractError("--side: one of " + ", ".join(contracts.SIDES))
        record = doc["sides"][side]["artifacts"]["probe"]
        if record is None:
            raise oracle.Unsupported("the %s build has no probe: %s" % (
                side, doc["sides"][side]["coverage_reason"]))
        supervisor = builds.verified_binary(paths["supervisor"],
                                            doc["supervisor"]["binary_sha256"])
        return supervisor, builds.verified_binary(paths[side + "/probe"], record["sha256"])
    if not (args.supervisor and args.binary):
        raise ContractError("probe needs --build and --side, or --supervisor and --binary")
    return os.path.abspath(args.supervisor), os.path.abspath(args.binary)


def cmd_probe(args):
    if not args.trusted_local:
        sys.stderr.write("refused: probe runs only in explicitly trusted local mode "
                         "(--trusted-local), whose process group is not Linux namespace "
                         "containment; Linux samples run in containers\n")
        return EXIT_INVALID
    try:
        doc, golden = oracle.load(args.suite)
        # An explicit timeout is checked before anything launches; only an omitted one takes
        # the case's declared value.
        timeout = (oracle.timeout_for(doc, args.instance) if args.timeout is None
                   else oracle.check_timeout(args.timeout))
        supervisor, binary = _probe_binaries(args)
        if args.trace_output and os.path.lexists(args.trace_output):
            raise ContractError("--trace-output: %s already exists" % args.trace_output)
        traces = [] if args.trace_output else None
        result, stderr = oracle.sample(doc, golden, supervisor, binary, args.instance,
                                       args.scratch, timeout, trace=traces)
        if traces is not None:
            _write_probe_trace(args.trace_output, traces[0] if traces else None)
    except oracle.Unsupported as error:
        sys.stderr.write("unavailable: %s\n" % error)
        return EXIT_UNAVAILABLE
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid probe input: %s\n" % error)
        return EXIT_INVALID
    return _report(result, stderr)


def _write_probe_trace(path, data):
    """Validate the phase trace one probe sample exported and write it, with its phase summary
    on stderr: diagnostic evidence for an investigation, never a verdict sample (ADR-0214)."""
    if data is None:
        sys.stderr.write("no phase trace was exported: the probe is not a perf-trace build\n")
        return
    doc = phase_trace.load(data, path)
    with open(path, "xb") as stream:
        stream.write(data)
    sys.stderr.write("phase trace %s: %d spans, %d dropped, %d open\n"
                     % (path, len(doc["spans"]), doc["dropped"], doc["open"]))
    for row in phase_trace.phase_summary(doc):
        sys.stderr.write("  %-22s %6d spans  covered %12d ns  longest %12d ns\n"
                         % (row["phase"], row["spans"], row["covered_ns"], row["longest_ns"]))
    for line in phase_trace.region_breakdown(doc):
        sys.stderr.write(line + "\n")


def cmd_telemetry_run(args):
    # The lock spans preflight, every probe/reader, and final result publication. Workflow
    # cancellation cannot make the final cleanup race a still-running controller.
    started = time.monotonic()
    try:
        with contextlib.ExitStack() as stack:
            owner = None
            if args.mode == "linux_container":
                if not args.scratch_owner:
                    raise ContractError("--scratch-owner: trusted ci-scratch ownership is required")
                owner = host_prep.TelemetryOwner(args.scratch_owner, args.scratch_fs)
                stack.callback(owner.__exit__, None, None, None)
                with telemetry_lab.deadlines.Budget(started + 60, time.monotonic, 0).enforce(
                        "opening telemetry ownership"):
                    owner.__enter__()
                    owner.available()
            return _telemetry_run(args, owner, started)
    except (telemetry_lab.deadlines.Expired, telemetry_lab.deadlines.Interrupted) as error:
        return _refuse("unavailable", "telemetry_deadline", str(error) + (
            "; recovery ownership=%s mount=%s" % (args.scratch_owner, args.scratch_fs)
            if args.scratch_owner else ""))
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_telemetry_owner", _telemetry_error(error, owner))


def _telemetry_error(error, owner):
    return str(error) + ("; recovery ownership=%s mount=%s" % (owner.path, owner.mount)
                         if owner else "")


def _telemetry_run(args, owner, started=None):
    try:
        root = telemetry_lab.ROOT
        started = time.monotonic() if started is None else started
        build_paths = dict((side, getattr(args, side + "_build")) for side in contracts.SIDES)
        result = telemetry_lab.run(telemetry_lab.Settings(
            profile=args.profile, trigger=args.trigger, baseline_af=args.baseline_af,
            candidate_af=args.candidate_af, baseline_sha=args.baseline_sha,
            candidate_sha=args.candidate_sha, authority_sha=args.authority_sha,
            experiments=args.experiment, rounds=args.rounds, pairs=args.pairs, scale=args.scale,
            corpus_runs=args.corpus_runs, output=args.output, work=args.work,
            result_id=args.result_id, root=root, mode=args.mode, docker=args.docker,
            image=args.image, scratch_fs=args.scratch_fs, build_paths=build_paths, started=started,
            scratch_owner=owner))
    except (telemetry_lab.deadlines.Expired, telemetry_lab.deadlines.Interrupted) as error:
        return _refuse("unavailable", "telemetry_deadline", _telemetry_error(error, owner))
    except telemetry_lab.Unavailable as error:
        return _refuse("unavailable", error.reason, _telemetry_error(error, owner))
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_telemetry_run", _telemetry_error(error, owner))
    sys.stderr.write(telemetry_lab.headline(result) + "\n")
    print(os.path.join(os.path.abspath(args.output), telemetry_lab.RESULT_JSON))
    # Advisory: a measured result exits 0 whatever it measured; 4 when nothing succeeded, a
    # cleanup was not confirmed or protected state changed.
    unsafe = (result["execution"]["cleanup"] != "confirmed" or result["execution"]["problems"])
    return EXIT_UNAVAILABLE if result["status"] == "failed" or unsafe else 0


def cmd_telemetry_bind_attempt(args):
    try:
        binding = contracts.read_json(os.environ["PLAN_BINDING"].encode(), "telemetry-binding")
        # On rerun-failed-jobs the plan job's outputs come from its original attempt. Keep
        # its frozen sources, while binding this measurement to the current attempt and the
        # immutable original event GitHub supplies again. Never resolve manual refs again.
        with open(os.environ["GITHUB_EVENT_PATH"], "rb") as stream:
            event = json.loads(stream.read(contracts.limits.MAX_JSON_BYTES + 1))
        event_name = os.environ["EVENT_NAME"]
        head = (event["pull_request"]["head"]["sha"] if event_name == "pull_request"
                else os.environ["GITHUB_SHA"])
        attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
        require = telemetry_lab.require
        require((binding["repository"], binding["run_id"], binding["event"],
                 binding["event_sha"], binding["run_head_sha"]) ==
                (os.environ["GITHUB_REPOSITORY"], int(os.environ["GITHUB_RUN_ID"]), event_name,
                 os.environ["GITHUB_SHA"], head) and binding["attempt"] <= attempt,
                "original plan does not belong to this immutable event/run/attempt")
        binding["attempt"] = attempt
        _emit(contracts.write_bytes(binding, "telemetry-binding"), args.output)
    except (ContractError, KeyError, ValueError, OSError) as error:
        return _refuse("invalid", "invalid_original_plan", str(error))
    return 0


def cmd_telemetry_contained_build(args):
    from perflab import telemetry_build, host_lock
    try:
        with host_lock.MachineLock() as lease:
            lease.guard()
            telemetry_build.run(args.source, args.output, args.image, args.scratch_fs,
                               args.source_sha, args.seconds)
            lease.confirm_clean()
    except host_lock.Refused as error:
        return _refuse("unavailable", error.reason, str(error))
    except (ContractError, OSError, subprocess.SubprocessError) as error:
        return _refuse("invalid", "telemetry_build_failed", str(error))
    return 0


def cmd_telemetry_schedule(args):
    try:
        event = {}
        if args.event:
            with open(args.event, "rb") as stream:
                event = json.loads(stream.read(contracts.limits.MAX_JSON_BYTES + 1))
        inputs = json.loads(args.inputs) if args.inputs else {}
        doc = telemetry_lab.schedule(git_refs.Git(args.repo), args.event_name, event, inputs,
                                    args.sha)
    except (ContractError, OSError, ValueError, KeyError, TypeError) as error:
        return _refuse("invalid", "invalid_telemetry_event", str(error))
    binding = None
    if args.binding and doc["state"] == "planned":
        try:
            binding = telemetry_lab.schedule_binding(
                doc, args.event_name, event, args.sha, os.environ["GITHUB_REPOSITORY"],
                int(os.environ["GITHUB_RUN_ID"]), int(os.environ["GITHUB_RUN_ATTEMPT"]))
            _emit(contracts.write_bytes(binding, "telemetry-binding"), args.binding)
        except (ContractError, KeyError, ValueError) as error:
            return _refuse("invalid", "invalid_telemetry_binding", str(error))
    text = telemetry_lab.schedule_outputs(doc)
    if binding is not None:
        text += "binding=" + json.dumps(binding, separators=(",", ":")) + "\n"
    if args.github_output:
        with open(args.github_output, "a") as stream:
            stream.write(text)
    else:
        sys.stdout.write(text)
    if args.job_summary:
        with open(args.job_summary, "a") as stream:
            stream.write("### AF telemetry experiment (advisory): %s\n\n%s\n" % (
                doc["state"], doc["reason"] or "baseline %s, candidate %s, control %s, profile "
                "%s" % (doc["baseline_sha"], doc["candidate_sha"], doc["control_sha"],
                        doc["profile"])))
    return 0


def cmd_telemetry_verify(args):
    try:
        result, identity, _ = telemetry_lab.verify(args.result, args.authority_root)
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_telemetry_result", str(error))
    sys.stderr.write("verified %s (bundle %s)\n" % (telemetry_lab.headline(result), identity))
    if args.summary:
        sys.stdout.write(telemetry_lab.summary_markdown(result))
    return 0


def cmd_telemetry_build_record(args):
    """Write one side's build record (`af.perf-telemetry-build/2`) beside its binary."""
    try:
        doc = {"schema": contracts.TELEMETRY_BUILD_SCHEMA, "side": args.side,
               "source_sha": args.source_sha,
               "binary_sha256": telemetry_lab._binary(args.binary, "--binary")[1],
               "image": args.image, "rustc": args.rustc.strip()[:512],
               "cargo": args.cargo.strip()[:512], "command": args.command_text}
        data = contracts.write_bytes(doc, "telemetry-build")
        with open(args.output, "xb") as stream:
            stream.write(data)
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_telemetry_build", str(error))
    return 0


def cmd_telemetry_admit(args):
    """Admit a workflow's result bundle for upload: present, verified under this checkout's
    measurement authority and free of credentials, or not admitted. Writes `admitted=` and
    `outcome=` step outputs; exits 0 only when admitted."""
    outcome, detail, result = telemetry_lab.admit_for_upload(args.result)
    lines = "admitted=%s\noutcome=%s\n" % ("true" if outcome == "admitted" else "false",
                                             outcome)
    if args.github_output:
        with open(args.github_output, "a") as stream:
            stream.write(lines)
    else:
        sys.stdout.write(lines)
    if args.job_summary:
        with open(args.job_summary, "a") as stream:
            if result is not None:
                stream.write(telemetry_lab.summary_markdown(result))
            else:
                stream.write("### AF telemetry experiment (advisory): not uploaded\n\n%s\n"
                             % render.markdown_cell(detail))
    sys.stderr.write("%s: %s\n" % (outcome, detail))
    return 0 if outcome == "admitted" else EXIT_UNAVAILABLE


def cmd_telemetry_history(args):
    try:
        doc = telemetry_lab.history(os.path.abspath(args.root), args.import_ or (),
                                   args.authority_root, args.bytes_max, args.results_max,
                                   args.retention_days)
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_telemetry_history", str(error))
    sys.stderr.write("%d results in %d groups, %d pruned, %d refused\n" % (
        len(doc["results"]), len(doc["groups"]), len(doc["pruned"]), len(doc["refused"])))
    print(os.path.join(os.path.abspath(args.root), telemetry_lab.HISTORY_HTML))
    return 4 if doc["refused"] else 0


def cmd_telemetry_collect(args):
    """One bounded telemetry collection cycle (ADR-0215); the credential is read here, from the
    environment variable the configuration names, and given only to the collector."""
    try:
        config = telemetry_collect.load_config(args.config)
        token = transport.token_from(os.environ, config["token_env"])
        api = transport.Collector(transport.HttpsTransport(), config["repository"], token,
                                  api_url=config["api_url"],
                                  seconds=config["collection_seconds"])
        budget = deadlines.Budget(api.deadline, api.clock, telemetry_collect.TERMINAL_SECONDS)
        doc = telemetry_collect.Cycle(config, api, git_refs.Git(
            config["authority_repository"], budget), time.time, budget=budget).run()
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_telemetry_collection", str(error))
    counts = {}
    for item in doc["runs"]:
        counts[item["outcome"]] = counts.get(item["outcome"], 0) + 1
    sys.stderr.write("telemetry collection %s: %s; %s results kept in %s bytes%s\n" % (
        doc["status"], ", ".join("%d %s" % (count, name) for name, count in sorted(
            counts.items())) or "no runs", doc["results"], doc["used_bytes"],
        ("; " + doc["detail"]) if doc["detail"] else ""))
    print(os.path.join(config["root"], telemetry_lab.HISTORY_HTML))
    return 0 if doc["status"] == "ok" else EXIT_UNAVAILABLE


def cmd_build(args):
    from perflab import host_lock
    try:
        with open(args.plan, "rb") as stream:
            plan = contracts.read_json(stream.read(contracts.limits.MAX_JSON_BYTES + 1), "run",
                                       args.plan)
        recipe = plan["profile"]["recipe"]
        contained = plan["profile"]["build"]["isolation"] == "container"
        # A container build verifies the image's own toolchain; only a host build needs one here.
        toolchain = None if contained else builds.Toolchain.discover(recipe["toolchain"],
                                                                     args.toolchain_bin)
        builder = builds.Builder(args.repo, plan, toolchain, cargo_home=args.cargo_home,
                                 keep_worktrees=args.keep_worktrees,
                                 zigbuild_bin=args.zigbuild_bin, build_image=args.build_image,
                                 docker=args.docker, deadline_unix_ms=args.deadline_unix_ms,
                                 build_cache=args.build_cache)
        with host_lock.MachineLock() as lease:
            lease.guard()
            doc = builder.build()
            if doc["cleanup"]["status"] == "removed":
                lease.confirm_clean()
    except host_lock.Refused as error:
        return _refuse("unavailable", error.reason, str(error))
    except builds.Unavailable as error:
        return _refuse("unavailable", error.reason, str(error))
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_build", str(error))
    sys.stderr.write("built %s: supervisor %s, baseline %s (%s), candidate %s (%s); %s\n" % (
        builder.layout.build, doc["supervisor"]["status"], doc["sides"]["baseline"]["status"],
        doc["sides"]["baseline"]["probe_coverage"], doc["sides"]["candidate"]["status"],
        doc["sides"]["candidate"]["probe_coverage"], doc["cleanup"]["status"]))
    print(os.path.join(builder.layout.build, builds.BUILDS_FILE))
    failed = [doc["supervisor"]["status"]] + [doc["sides"][side]["status"]
                                                for side in contracts.SIDES]
    return 0 if all(status == "succeeded" for status in failed) else EXIT_UNAVAILABLE


def cmd_capabilities(args):
    lock = None
    try:
        loaded = suite_module.load(args.suite)
        if args.verify_scratch_enforcement:
            # The fill shares the scratch filesystem with every shard of this machine.
            lock = runner.machine_lock()
            lock.guard()
        doc = capability.report(loaded.doc, args.docker, args.scratch,
                                args.verify_scratch_enforcement)
        if lock is not None:
            fill = doc["linux_container"]["scratch"]["fill"]
            if fill is None or fill["cleanup"] is None:
                lock.confirm_clean()
    except runner.Unavailable as error:
        return _refuse("unavailable", error.reason, str(error))
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid capability input: %s\n" % error)
        return EXIT_INVALID
    finally:
        if lock is not None:
            lock.release()
    sys.stdout.write(json.dumps(doc, indent=2, sort_keys=True) + "\n")
    return 0


def cmd_profile(args):
    if bool(args.case) == bool(args.verdict):
        sys.stderr.write("refused: choose explicit --case selections or automatic selection "
                         "from the parent's --verdict\n")
        return EXIT_INVALID

    def builder(plan, deadline_unix_ms):
        recipe = plan["profile"]["recipe"]
        contained = plan["profile"]["build"]["isolation"] == "container"
        toolchain = None if contained else builds.Toolchain.discover(recipe["toolchain"],
                                                                     args.toolchain_bin)
        built = builds.Builder(args.repo, plan, toolchain, cargo_home=args.cargo_home,
                               zigbuild_bin=args.zigbuild_bin, build_image=args.build_image,
                               docker=args.docker, deadline_unix_ms=deadline_unix_ms)
        built.build()
        return built.layout.build

    try:
        options = diagnostics.Options(
            plan=args.plan, verdict=args.verdict, cases=args.case or [],
            max_cases=args.max_cases, recipe=args.recipe, output=args.output, repo=args.repo,
            build=args.build, parent_build=args.parent_build, perf=args.perf,
            inferno_bin=args.inferno_bin, samply=args.samply, valgrind_bin=args.valgrind_bin,
            duration_seconds=args.duration_seconds, frequency_hz=args.frequency_hz,
            total_minutes=args.total_minutes, run_id=args.run_id, mode=args.mode,
            docker=args.docker, image=args.image, scratch_fs=args.scratch_fs,
            builder=None if args.no_build else builder, toolchain_bin=args.toolchain_bin,
            cargo_home=args.cargo_home, zigbuild_bin=args.zigbuild_bin,
            build_image=args.build_image, telemetry=args.telemetry)
        code, path, message = diagnostics.run_profile(git_refs.Git(args.repo), options)
    except (git_refs.Unavailable, diagnostics.Unavailable) as error:
        return _refuse("unavailable", error.reason, str(error))
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_profile", str(error))
    sys.stderr.write(message + "\n")
    if path is not None:
        print(path)
    return code


def cmd_judge(args):
    try:
        doc, golden = oracle.load(args.suite)
        request = oracle.read_request(args.request)
        with open(args.stdout, "rb") as stream:
            stdout = stream.read(contracts.limits.RECORD_BYTES_MAX + 1)
        result = oracle.judge(doc, golden, request, args.exit_code, stdout)
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid probe input: %s\n" % error)
        return EXIT_INVALID
    return _report(result, b"")


def cmd_report(args):
    try:
        doc = report.write(args.run, args.output, job_summary=args.job_summary,
                           diagnostics=args.diagnostic or ())
    except InvalidInput as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    print(os.path.join(os.path.abspath(args.output), report.REPORT_HTML))
    sys.stderr.write(report.headline(doc) + "\n")
    return doc["verdict"]["aggregate"]["exit_code"]


def cmd_history(args):
    try:
        doc = history.write(args.inputs, args.output)
    except InvalidInput as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    print(os.path.join(os.path.abspath(args.output), history.HISTORY_HTML))
    sys.stderr.write("%d runs in %d compatible groups; %d not shown\n" % (
        len(doc["runs"]), len(doc["groups"]), len(doc["unavailable"])))
    return 0


def cmd_archive(args):
    actions = [name for name in ("init", "import_dir", "fetch", "retain", "pin", "supersede",
                                 "status") if getattr(args, name) not in (None, False)]
    if len(actions) != 1:
        sys.stderr.write("refused: choose exactly one of --init, --import, --fetch, --retain, "
                         "--pin, --supersede and --status\n")
        return EXIT_INVALID
    action = actions[0]
    try:
        if action == "init":
            archive.Archive.create(args.root, args.capacity_bytes)
            sys.stderr.write("created the archive %s\n" % os.path.abspath(args.root))
            return 0
        with archive.Archive(args.root) as store:
            if action == "status":
                doc = store.status(args.now_unix_ms)
                sys.stdout.buffer.write(contracts.write_bytes(doc, "archive-status"))
                return 0 if doc["health"]["status"] == "ok" else EXIT_UNAVAILABLE
            if action == "import_dir":
                status, run_id = store.import_run(args.import_dir)
            elif action == "fetch":
                require_repository(args)
                collector = transport.Collector(
                    transport.HttpsTransport(), args.repository,
                    transport.token_from(os.environ, args.token_env), api_url=args.api_url)
                status, run_id = transport.fetch(store, collector, args.fetch, args.lab_run)
            elif action == "retain":
                written = store.retain(args.now_unix_ms)
                sys.stderr.write("%d retention and garbage collection entries written\n"
                                 % len(written))
                return 0
            elif action == "pin":
                if not args.reason:
                    raise ContractError("--pin needs --reason active_cohort or release_budget")
                store.pin(args.pin, args.reason, args.note or "")
                sys.stderr.write("pinned %s (%s)\n" % (args.pin, args.reason))
                return 0
            else:
                store.supersede(args.supersede, args.superseded_by)
                sys.stderr.write("superseded %s\n" % args.supersede)
                return 0
    except archive.Refused as refused:
        sys.stderr.write("refused (%s): %s\n" % (refused.status, refused))
        return EXIT_UNAVAILABLE
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid archive input: %s\n" % error)
        return EXIT_INVALID
    sys.stderr.write("%s: %s\n" % (status.replace("_", " "), run_id))
    return 0


def require_repository(args):
    if not args.repository:
        raise ContractError("--fetch needs --repository OWNER/NAME, the configured repository")


# Continuous scheduling (ADR-0177) ------------------------------------------------------------

def _read_bytes(path, limit=None):
    with open(path, "rb") as stream:
        data = stream.read((limit or contracts.limits.MAX_JSON_BYTES) + 1)
    if len(data) > (limit or contracts.limits.MAX_JSON_BYTES):
        raise ContractError("%s is larger than its bound" % path)
    return data


def cmd_ci_schedule(args):
    try:
        payload = json.loads(_read_bytes(args.event).decode("utf-8")) if args.event else {}
        inputs = json.loads(args.inputs) if args.inputs else None
        images = {}
        for item in args.build_image or []:
            recipe, _, reference = item.partition("=")
            if not recipe or not reference:
                raise ContractError("--build-image RECIPE=NAME@sha256:...")
            images[recipe] = reference
        settings = ci.Settings(images, args.dedicated_label, args.executor)
        event = ci.Event(args.event_name, payload, args.sha, args.ref, args.repository,
                         args.run_id, args.run_attempt, inputs)
        claim = None
        if args.release_claim:
            claim = contracts.read_json(_read_bytes(args.release_claim), "release-claim",
                                        args.release_claim)
        doc, plans = ci.schedule(git_refs.Git(args.repo), event, settings, release=claim)
        ci.write(args.output, doc, plans)
    except (ContractError, OSError, ValueError) as error:
        return _refuse("invalid", "invalid_event", str(error))
    values = ci.outputs(doc)
    if args.job_summary:
        with open(args.job_summary, "a", encoding="utf-8") as stream:
            stream.write(ci.summary_markdown(doc) + "\n")
    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as stream:
            stream.write(ci.github_output_lines(values))
    sys.stderr.write("%s: %s%s\n" % (doc["status"], doc["detail"] or doc["reason"],
                                      "" if doc["reason"] is None else " (%s)" % doc["reason"]))
    for item in doc["comparisons"]:
        sys.stderr.write("  %s %s: %s%s\n" % (item["role"], item["run_id"], item["status"],
                                              "" if item["reason"] is None
                                              else " (%s: %s)" % (item["reason"],
                                                                  item["detail"])))
    return 0


def _release_api(args):
    return release.Api(transport.HttpsTransport(), args.repository,
                       transport.token_from(os.environ, args.token_env), api_url=args.api_url)


def _release_report(doc, args, path):
    """Write the handoff document at `path`, beside its claim, the job summary and outputs; the
    exit code of its decision."""
    with open(path, "xb") as stream:
        stream.write(contracts.write_bytes(doc, "release-handoff"))
    if args.job_summary:
        with open(args.job_summary, "a", encoding="utf-8") as stream:
            stream.write(release.summary_markdown(doc) + "\n")
    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as stream:
            stream.write(ci.github_output_lines(release.outputs(doc)))
    sys.stderr.write("%s%s: %s\n" % (doc["status"], "" if doc["reason"] is None
                                      else " (%s)" % doc["reason"], doc["detail"]))
    return release.EXIT_CODES[doc["status"]]


def cmd_ci_release_handoff(args):
    try:
        payload = json.loads(_read_bytes(args.event).decode("utf-8")) if args.event else {}
        inputs = json.loads(args.inputs) if args.inputs else {}
        actions = release.Actions(args.repository, args.run_id, args.run_attempt,
                                  args.event_name, args.sha)
        remeasure = None
        if args.event_name == "workflow_dispatch":
            inputs = inputs if isinstance(inputs, dict) else {}
            run = str(inputs.get("release_run") or "")
            remeasure = (int(run) if run.isdigit() and len(run) <= 16 else None,
                         inputs.get("remeasure_of"))
        api = _release_api(args)
        os.makedirs(args.output)
        doc, claim = release.handoff(api, git_refs.Git(args.repo), actions, payload=payload,
                                     remeasure=remeasure)
        if claim is not None:
            os.makedirs(os.path.join(args.output, "claim"))
            with open(os.path.join(args.output, "claim", release.CLAIM_FILE), "xb") as stream:
                stream.write(contracts.write_bytes(claim, "release-claim"))
    except (ContractError, OSError, ValueError) as error:
        sys.stderr.write("refused: %s\n" % error)
        return EXIT_INVALID
    return _release_report(doc, args, os.path.join(args.output, release.HANDOFF_FILE))


def cmd_ci_release_confirm(args):
    try:
        handoff = contracts.read_file(os.path.join(args.handoff, release.HANDOFF_FILE),
                                      "release-handoff")
        claim = contracts.read_file(os.path.join(args.handoff, "claim", release.CLAIM_FILE),
                                    "release-claim")
        if handoff["actions"]["repository"] != args.repository:
            raise ContractError("the handoff is of another repository")
        doc = release.confirm(_release_api(args), handoff, claim)
    except (ContractError, OSError, ValueError) as error:
        sys.stderr.write("refused: %s\n" % error)
        return EXIT_INVALID
    return _release_report(doc, args, os.path.join(args.handoff, release.CONFIRM_FILE))


def cmd_ci_pack(args):
    try:
        plan = _load_json(args.plan, "run")
        doc = build_pack.pack(args.build, plan, args.output)
    except (ContractError, OSError) as error:
        sys.stderr.write("refused: %s\n" % error)
        return EXIT_INVALID
    sys.stderr.write("packed %d files, %d bytes, archive %s\n" % (
        len(doc["entries"]), doc["bytes"], doc["archive"]["sha256"]))
    return 0


def cmd_ci_unpack(args):
    try:
        plan = _load_json(args.plan, "run")
        doc = build_pack.unpack(args.pack, plan, args.output)
    except (ContractError, OSError) as error:
        sys.stderr.write("refused: %s\n" % error)
        return EXIT_INVALID
    sys.stderr.write("unpacked %d verified files of run %s\n" % (len(doc["entries"]),
                                                               doc["run_id"]))
    return 0


def cmd_ci_stage(args):
    try:
        doc = transport.stage(args.output, args.run_dir, "shard_bundle", shard=args.shard)
    except (ContractError, OSError) as error:
        sys.stderr.write("nothing to stage: %s\n" % error)
        return EXIT_UNAVAILABLE
    sys.stderr.write("staged shard %d of run %s\n" % (doc["shard"], doc["run_id"]))
    return 0


def cmd_ci_aggregate(args):
    try:
        plan_bytes = _read_bytes(args.plan)
        plan = contracts.read_json(plan_bytes, "run", args.plan)
        builds_bytes = build_pack.read_member(args.build_pack, plan, "builds.json")
        doc, completeness = ci.aggregate(plan_bytes, builds_bytes, args.shards, args.run_dir,
                                         args.report, args.job_summary, args.transport)
    except (ContractError, OSError) as error:
        sys.stderr.write("invalid input: %s\n" % error)
        return EXIT_INVALID
    sys.stderr.write("%s; shards received %s of %d, missing %s\n" % (
        report.headline(doc), completeness["received"], completeness["planned"],
        completeness["missing"] or "none"))
    if args.enforcement == "required":
        return doc["verdict"]["aggregate"]["exit_code"]
    return 0


def cmd_ci_credentials(args):
    findings = []
    try:
        for git_dir in args.git_dir or []:
            findings += credentials.git_config(git_dir)
        if args.environment:
            findings += credentials.environment(dict(os.environ))
        for root in args.scan or []:
            findings += credentials.tree(root)
    except (ContractError, OSError) as error:
        sys.stderr.write("refused: %s\n" % error)
        return EXIT_INVALID
    for finding in findings:
        sys.stderr.write("credential: %s\n" % finding)
    if findings:
        sys.stderr.write("refused: %d credential findings where none may be\n" % len(findings))
        return EXIT_UNAVAILABLE
    sys.stderr.write("no credential found\n")
    return 0


def cmd_ci_scratch(args, *, lock_directory=None):
    from perflab import host_lock
    try:
        with host_lock.MachineLock(lock_directory) as lease:
            lease.guard()
            code = _ci_scratch_locked(args)
            if code == 0:
                lease.confirm_clean()
            return code
    except host_lock.Refused as error:
        return _refuse("unavailable", error.reason, "%s; retained recovery paths: image=%s "
                       "mount=%s ownership=%s" % (error, args.image, args.mount, args.telemetry_owner))


def _ci_scratch_locked(args):
    try:
        if args.cleanup:
            if args.telemetry_owner:
                with host_prep.TelemetryOwner(args.telemetry_owner, args.mount) as owner:
                    problems = owner.cleanup(args.image)
            else:
                problems = host_prep.cleanup(args.image, args.mount)
            for problem in problems:
                sys.stderr.write("cleanup: %s\n" % problem)
            return EXIT_UNAVAILABLE if problems else 0
        record = host_prep.prepare(args.image, args.mount, args.bytes)
        if args.telemetry_owner:
            try:
                with host_prep.TelemetryOwner(args.telemetry_owner, args.mount, create=True,
                                            image=args.image):
                    pass
            except BaseException:
                # Preparation has returned but no measurement can have launched yet.
                host_prep.cleanup(args.image, args.mount)
                raise
    except host_prep.Refused as error:
        return _refuse("unavailable", error.reason, str(error))
    except (ContractError, OSError) as error:
        return _refuse("invalid", "invalid_scratch", "%s; retained recovery paths: image=%s "
                       "mount=%s ownership=%s" % (error, args.image, args.mount,
                                                 args.telemetry_owner))
    sys.stderr.write("mounted %d bytes at %s (%d bytes were free)\n" % (
        record["size_bytes"], record["mount"], record["free_bytes"]))
    return 0


def cmd_measure(args):
    """One guarded kernel measure repetition (ADR-0185): reached through the literal bootstrap
    after the protected harness verified; one judged sample, one report line, or nonzero."""
    return kernel_measure.measure(os.getcwd(), args.case, args.metric, os.environ, sys.stdout,
                                 sys.stderr)


def cmd_harness_digest(args):
    """The protected harness digest of a checkout, and the deterministic staged-policy check
    (`--check`) or re-pin (`--write`)."""
    root = os.path.abspath(args.root)
    release_authority = (os.environ.get("AF_HARNESS_RELEASE_GIT_DIR"),
                         os.environ.get("AF_HARNESS_RELEASE_COMMIT"))
    release_validation = os.environ.get("AF_HARNESS_EXACT_RELEASE") == "true"
    try:
        if args.prepare_release:
            print(kernel_guard.prepare_release(root, args.prepare_release))
            return 0
        if args.preflight or args.development_preflight:
            found, problems = kernel_guard.check_preflight(
                root, pr_base=os.environ.get("AF_HARNESS_PR_BASE") or None,
                development=args.development_preflight,
                release_validation=release_validation,
                release_authority=release_authority)
            for problem in problems:
                sys.stderr.write("stale: %s\n" % problem)
            if problems:
                return 1
            print(found)
            return 0
        if args.write:
            found = kernel_guard.write_staged(root, args.output)
            sys.stderr.write("re-pinned %s and %s to %s; review the change, then re-install "
                             "it into .af/ by hand\n" % (kernel_guard.STAGED_POLICY,
                                                          kernel_guard.STAGED_INVENTORY, found))
            print(found)
            return 0
        if args.check:
            found, problems = kernel_guard.check_staged(
                root, pr_base=os.environ.get("AF_HARNESS_PR_BASE") or None,
                release_validation=release_validation,
                release_authority=release_authority)
            for problem in problems:
                sys.stderr.write("stale: %s\n" % problem)
            if problems:
                sys.stderr.write("see %s/README.md for preview and release re-pin commands\n"
                                 % kernel_guard.STAGED_DIR)
                return 1
            print(found)
            return 0
        found, entries = kernel_guard.checkout_digest(root)
    except (ValueError, ContractError, OSError, KeyError, subprocess.SubprocessError) as error:
        sys.stderr.write("invalid harness: %s\n" % error)
        return EXIT_INVALID
    if args.json:
        _emit(document_bytes(kernel_guard.inventory_document(found, entries)), None)
    else:
        print("%s %d" % (found, len(entries)))
    return 0



def _trusted_pair(git, args):
    """PR/release metadata is an explicit trusted operator submission. Never read candidate
    workflows or run hooks on this controller."""
    base, head = args.base, args.head
    if args.kind == "pr":
        parents = git.parents(git.resolve(head, "PR merge"))
        require(len(parents) == 2 and parents[0] == git.resolve(base, "PR base")
                and args.pr_head and parents[1] == git.resolve(args.pr_head, "PR head"),
                "PR submission must bind the exact merge and its ordered parents")
    elif args.kind == "release":
        require(args.tag, "release submission needs --tag")
        tagged, _, _, predecessor = git_refs.release_baseline(git, args.tag)
        require(git.resolve(head, "release") == tagged and git.resolve(base, "predecessor") == predecessor,
                "release submission disagrees with the tag/predecessor rule")


def cmd_executor(args):
    """Operator controller; all executable authority comes from this installed checkout."""
    from perflab import release_comparison, executor, local_calibration
    try:
        if args.operation == "comparison-verify":
            # A copied bundle verifies on its own: no journal or configuration is read.
            require(args.bundle, "comparison-verify needs --bundle DIRECTORY")
            manifest, doc = release_comparison.verify_export(args.bundle)
            print(json.dumps({"status": "verified", "comparison_id": doc["comparison_id"],
                              "comparison": doc["status"], "files": len(manifest["files"])},
                             sort_keys=True))
            return 0
        require(args.config, "executor %s needs --config" % args.operation)
        config = executor.load_config(args.config)
        if args.operation == "cohort-declare":
            require(args.cohort_id and args.start_date and args.output and args.group,
                    "cohort-declare needs --cohort-id, --start-date, --group and --output")
            doc = local_calibration.declare(config, args.cohort_id,
                [calibration.parse_group(group) for group in args.group], args.start_date,
                args.days, args.preparation_members)
            _emit(contracts.write_bytes(doc, "local-cohort-declaration"), args.output)
            return 0
        # Readers take no journal lock: status, verify and an overview are usable while the
        # controller holding it executes an original.
        readonly = args.operation in ("status", "verify", "overview", "comparison-status",
                                      "comparison-report", "comparison-export")
        if args.operation == "comparison-run":
            require(args.comparison, "comparison-run needs --comparison CMP_ID")
            with executor.cancellation():
                doc, outcomes = release_comparison.run(
                    lambda readonly: executor.Journal(config, readonly=readonly),
                    args.comparison, lambda journal: journal.cycle())
            print(json.dumps({"cycles": outcomes, "status": doc}, sort_keys=True))
            # The loop's end is not the comparison's: `comparison-report` judges it.
            return 0 if doc["status"] != "running" else 4
        with executor.cancellation(), executor.Journal(config, readonly=readonly) as journal:
            if args.operation in ("comparison-preflight", "comparison-launch"):
                require(args.kind != "nightly", "a release comparison is a manual, pr or release "
                        "key; a nightly is submitted alone by submit --kind nightly (ADR-0266)")
                require(args.base and args.head and args.key,
                        args.operation + " needs exact --base, --head and --key")
                _trusted_pair(executor.source_repository(config), args)
                doc = release_comparison.preflight(journal, args.base, args.head, args.key, args.kind,
                                           launch=args.operation == "comparison-launch")
                _emit(contracts.write_bytes(doc, "comparison-preflight"), None)
                return 0 if doc["status"] != "refused" else 4
            elif args.operation.startswith("comparison-"):
                require(args.comparison, args.operation + " needs --comparison CMP_ID")
                if args.operation == "comparison-advance":
                    doc = release_comparison.advance(journal, args.comparison)
                elif args.operation == "comparison-status":
                    doc = release_comparison.status(journal, args.comparison)
                elif args.operation == "comparison-report":
                    require(args.output, "comparison-report needs --output DIRECTORY")
                    doc = release_comparison.status(journal, args.comparison,
                                            verify=executor.verify_original)
                    release_comparison.write(doc, args.output, os.path.relpath(
                        config["root"], os.path.abspath(args.output)))
                else:
                    require(args.output, "comparison-export needs --output DIRECTORY")
                    _, doc = release_comparison.export(journal, args.comparison, args.output)
                _emit(contracts.write_bytes(doc, "comparison-report"), None)
                return 0 if doc["status"] == "complete" else 4
            if args.operation == "submit" and args.kind == "nightly":
                # The key is the tag and work; the baseline defaults to the highest stable
                # release reachable from the frozen main commit (ADR-0266).
                require(args.head and args.tag and not args.key,
                        "a nightly submit needs --tag and --head, an optional --base and no --key")
                doc = journal.submit_nightly(args.work, args.tag, args.head, args.base)
                print(json.dumps(doc, sort_keys=True))
            elif args.operation in ("submit", "preflight"):
                require(args.kind != "nightly", "a nightly is checked and frozen by submit "
                        "--kind nightly --tag TAG; preflight takes a manual, pr or release key")
                require(args.base and args.head and args.key,
                        args.operation + " needs exact --base, --head and --key")
                base, head = args.base, args.head
                _trusted_pair(executor.source_repository(config), args)
                if args.operation == "preflight":
                    # Every submission check as this account, nothing reserved: a refusal
                    # emits its exact reason and exits 4 before any claim or build.
                    doc = journal.preflight(args.work, base, head, args.key, args.kind,
                                            parent=args.parent)
                    _emit(contracts.write_bytes(doc, "executor-preflight"), args.output)
                    return 0 if doc["status"] == "ready" else 4
                doc = journal.submit(args.work, base, head, args.key, args.kind,
                                     parent=args.parent)
                print(json.dumps(doc, sort_keys=True))
            elif args.operation in ("cycle", "service"):
                outcome = journal.cycle()
                if args.operation == "service" and config["poll_main"]:
                    # Drain admitted work first. A busy machine may leave the finite queue
                    # full; skip discovery until capacity exists, without hiding any refusal.
                    if sum(journal.state(i)["state"] == "queued" for i in journal.names()) < config["max_queue"]:
                        journal.poll(args.work)
                        if outcome == "idle":
                            outcome = journal.cycle()
                print(outcome)
            elif args.operation == "overview":
                # One combined report of retained native originals: never inferred from a
                # process exit or a file's existence; incomplete exits 4.
                from perflab import overview
                require(args.member and args.output, "overview needs --member REQUEST_ID... and --output")
                require(args.scope, "overview needs --scope full|partial")
                doc = overview.overview(journal, args.member, executor.verify_original,
                                        args.scope)
                overview.write(doc, args.output, config["root"])
                _emit(contracts.write_bytes(doc, "comparison-overview"), None)
                return 0 if doc["status"] == "complete" else 4
            elif args.operation == "status":
                print(json.dumps([journal.state(i) for i in journal.names()], sort_keys=True))
            elif args.operation == "verify":
                require(args.request_id, "verify needs --request-id")
                print(json.dumps(executor.verify_original(journal, args.request_id)[2], sort_keys=True))
            else:
                require(args.cohort, "local calibration operation needs --cohort")
                cohort = contracts.read_json(executor.read(args.cohort), "local-cohort-declaration")
                sealed = (contracts.read_json(executor.read(args.parameters), "calibration-parameters")
                          if args.parameters else None)
                if args.operation == "calibration-dispatch":
                    print(json.dumps(local_calibration.dispatch_due(journal, cohort, sealed)))
                else:
                    require(args.output, "calibration output needs --output")
                    runs, refused, hist = local_calibration.collect(journal, cohort, sealed)
                    if args.operation == "calibration-prepare":
                        doc = calibration.prepare(cohort, runs, calibration.tolerances_of(runs, cohort))
                        contract = "calibration-parameters"
                    else:
                        require(sealed is not None, "readiness needs --parameters")
                        doc = calibration.readiness(cohort, sealed, runs, refused, hist)
                        contract = "local-readiness-assessment"
                    _emit(contracts.write_bytes(doc, contract), args.output)
        return 0
    except executor.JournalBusy as error:
        return _refuse("unavailable", "executor_busy", str(error))
    except (ContractError, OSError, subprocess.SubprocessError, executor.host_lock.Refused) as error:
        return _refuse("unavailable", "executor_refused", str(error))


def parser():
    top = argparse.ArgumentParser(prog="cli.py", description=__doc__.split("\n\n")[0])
    commands = top.add_subparsers(dest="command")
    commands.required = True

    execution = commands.add_parser("executor", help="independent local or GitHub performance backend")
    execution.add_argument("--config", help="the operator configuration; every operation but "
                           "comparison-verify, which reads only the copied bundle, needs it")
    execution.add_argument("operation", choices=("submit", "preflight", "cycle", "service",
        "status", "verify", "overview", "comparison-preflight", "comparison-launch",
        "comparison-advance", "comparison-run", "comparison-status", "comparison-report",
        "comparison-export", "comparison-verify",
        "cohort-declare", "calibration-dispatch", "calibration-prepare", "readiness"))
    execution.add_argument("--work", choices=("core", "telemetry", "profile"), default="core")
    execution.add_argument("--kind", choices=("manual", "pr", "release", "nightly"), default="manual")
    for option in ("base", "head", "key", "pr-head", "tag", "request-id", "cohort", "parameters",
                   "cohort-id", "start-date", "output", "parent", "comparison", "bundle"):
        execution.add_argument("--" + option)
    execution.add_argument("--group", nargs=3, action="append")
    execution.add_argument("--member", action="append", help="an original of the overview")
    execution.add_argument("--scope", choices=("full", "partial"),
                           help="the overview's declared scope: `full` requires a core, a "
                           "telemetry, a trace and a CPU profile original; `partial` is never "
                           "a complete release comparison")
    execution.add_argument("--days", type=int, default=7)
    execution.add_argument("--preparation-members", type=int, default=2)
    execution.set_defaults(handler=cmd_executor)

    listing = commands.add_parser("list", help="validate and expand a registry")
    listing.add_argument("--suite", default="fixtures/performance/suite.toml")
    listing.add_argument("--json", action="store_true")
    listing.set_defaults(handler=cmd_list)

    plan = commands.add_parser("plan", help="resolve and freeze a comparison plan")
    plan.add_argument("--repo", default=".")
    plan.add_argument("--trigger", default="manual", choices=planning.TRIGGERS)
    plan.add_argument("--scope", default="full", choices=contracts.SCOPES)
    plan.add_argument("--tier", choices=suite_module.TIERS)
    plan.add_argument("--base")
    plan.add_argument("--head")
    plan.add_argument("--control")
    plan.add_argument("--authority")
    plan.add_argument("--case", action="append", help="instance or case ID; repeatable")
    plan.add_argument("--environment")
    plan.add_argument("--shards", type=int)
    plan.add_argument("--pairs", type=int)
    plan.add_argument("--seed", type=int)
    plan.add_argument("--run-id")
    plan.add_argument("--parent-run-id", help="the run this plan reruns")
    plan.add_argument("--remeasure-of", help="the run a manual remeasurement repeats")
    plan.add_argument("--pr-number", type=int)
    plan.add_argument("--pr-base-sha")
    plan.add_argument("--pr-head-sha")
    plan.add_argument("--cohort", help="calibration cohort JSON")
    plan.add_argument("--member", help="calibration cohort member ID")
    plan.add_argument("--calibration", help="a slowdown member's sealed calibration "
                      "parameters JSON")
    plan.add_argument("--parent", help="the parent run.json of a diagnostic plan")
    plan.add_argument("--build-image", help="freeze a Linux recipe without its own image pin "
                      "to build in this image, pinned by digest in canonical form "
                      "(NAME@sha256:<manifest digest> or sha256:<image ID>); a recipe's own "
                      "pin may only be restated")
    plan.add_argument("--trusted-host-build", action="store_true",
                      help="freeze a Linux recipe without an image pin to build as an "
                      "explicitly trusted host process that claims no filesystem isolation")
    plan.add_argument("--output")
    plan.set_defaults(handler=cmd_plan)

    release_comparison = commands.add_parser("compare", help="recompute a verdict from evidence")
    release_comparison.add_argument("--run", required=True)
    release_comparison.add_argument("--output")
    release_comparison.set_defaults(handler=cmd_compare)

    run = commands.add_parser("run", help="execute exactly one frozen shard of a plan")
    run.add_argument("--plan", required=True, help="the frozen run.json")
    run.add_argument("--build", required=True, help="the verified build directory of the plan")
    run.add_argument("--shard", required=True, type=int, help="the planned shard index")
    run.add_argument("--run-dir", required=True, help="the run directory; created with the run "
                     "bundle when absent, the shard's bundle goes below shards/<index>")
    run.add_argument("--repo", default=".", help="the checkout holding the plan's commits; the "
                     "authority registry, CLI fixtures and each side's Cargo.lock are read from "
                     "its Git objects")
    run.add_argument("--trusted-local", action="store_true",
                     help="explicitly trusted local mode: a process group on macOS, discovery "
                     "and nonspawning library cases only")
    run.add_argument("--scratch", help="trusted local mode: a private parent directory owned "
                     "by you and writable by no one else")
    run.add_argument("--container", action="store_true",
                     help="one pinned Linux sample container per sample, the supervisor its "
                     "PID 1")
    run.add_argument("--image", help="--container: the sample image, pinned by digest")
    run.add_argument("--scratch-fs", help="--container: the dedicated disk-bounded scratch "
                     "filesystem's mount point; its enforcement is verified first")
    run.add_argument("--docker", default="docker")
    run.add_argument("--deadline-unix-ms", type=int, help="a caller's deadline; it only "
                     "tightens the run's total deadline that the build recorded and the shard's "
                     "sampling deadline")
    run.set_defaults(handler=cmd_run)

    aggregate = commands.add_parser("aggregate", help="import shard bundles and recompute "
                                    "the verdict")
    aggregate.add_argument("--run", required=True)
    aggregate.add_argument("--shard-bundle", action="append",
                           help="a shard bundle directory uploaded from another host; "
                           "repeatable")
    aggregate.add_argument("--output")
    aggregate.set_defaults(handler=cmd_aggregate)

    golden = commands.add_parser("golden", help="check or rewrite the native golden entries")
    golden.add_argument("--suite", default="fixtures/performance/suite.toml")
    golden.add_argument("--write", action="store_true")
    golden.set_defaults(handler=cmd_golden)

    build = commands.add_parser("build", help="build a frozen plan's products and supervisor")
    build.add_argument("--plan", required=True, help="the frozen run.json")
    build.add_argument("--repo", default=".", help="the owning checkout holding the plan's "
                       "commits; builds go below its target/performance/<run>")
    build.add_argument("--toolchain-bin", help="the recipe toolchain's bin directory; "
                       "default: the sysroot rustup selects for the recipe's exact version")
    build.add_argument("--cargo-home", help="a pre-fetched Cargo home holding every locked "
                       "dependency; default: a run-private one filled by cargo fetch --locked")
    build.add_argument("--zigbuild-bin", help="a directory holding the shipping recipe's "
                       "cargo-zigbuild and zig executables (inside the build image for a "
                       "container build, where python3 -m ziglang may stand for zig); each must "
                       "report the recipe's exact version")
    build.add_argument("--build-image", help="restate the build image the plan froze; any "
                       "other reference refuses, and a build never chooses an image")
    build.add_argument("--deadline-unix-ms", type=int, help="a caller's deadline; it only "
                       "tightens the run's total deadline this build establishes")
    build.add_argument("--build-cache", choices=("cold", "warm"), default="cold",
                       help="cold: the measured pass starts from observed empty targets; warm: "
                       "a bounded priming build of the same sources fills the run's own targets "
                       "first, recorded apart (ADR-0185)")
    build.add_argument("--docker", default="docker")
    build.add_argument("--keep-worktrees", action="store_true",
                       help="keep the worktrees and targets instead of removing them")
    build.set_defaults(handler=cmd_build)

    profile = commands.add_parser("profile", help="create a bounded diagnostic child run")
    profile.add_argument("--plan", required=True, help="the parent comparison's run.json")
    profile.add_argument("--case", action="append", help="an instance to diagnose; repeatable, "
                         "at most 8")
    profile.add_argument("--verdict", help="the parent's verdict.json: select its regressed, "
                         "then inconclusive cases by instance ID")
    profile.add_argument("--max-cases", type=int, help="automatic selection: at most this many "
                         "cases (default 3, at most 8)")
    profile.add_argument("--recipe", required=True, help="a diagnostic recipe of the "
                         "authority's fixtures/performance/diagnostics.toml")
    profile.add_argument("--output", required=True, help="the child run's new directory")
    profile.add_argument("--repo", default=".")
    profile.add_argument("--run-id", help="the child run's ID; default: a new opaque one")
    profile.add_argument("--build", help="an existing build of the child plan; default: build "
                         "it below the checkout's target/performance/<run>")
    profile.add_argument("--no-build", action="store_true", help="build nothing; without "
                         "--build every capture is recorded unavailable")
    profile.add_argument("--parent-build", help="the parent's verified build, whose "
                         "uninstrumented probe a trace's overhead is measured against")
    profile.add_argument("--perf", help="the configured Linux perf executable")
    profile.add_argument("--inferno-bin", help="the directory of the pinned inferno 0.12.8 "
                         "executables")
    profile.add_argument("--samply", help="the configured samply executable (macOS)")
    profile.add_argument("--valgrind-bin", help="the directory of valgrind and "
                         "callgrind_control")
    profile.add_argument("--duration-seconds", type=int, help="recorded region per side "
                         "(default 10, at most 30)")
    profile.add_argument("--frequency-hz", type=int, help="sampling frequency (default 997, at "
                         "most 1999)")
    profile.add_argument("--total-minutes", type=int, help="the child run's total wall bound, "
                         "builds included (default 15, at most 30)")
    profile.add_argument("--mode", required=True, choices=("trusted_local", "linux_container"),
                         help="the execution mode, selected explicitly and recorded; "
                         "linux_container runs every execution in its own sample container and "
                         "only for an environment that declares it")
    profile.add_argument("--image", help="linux_container: the sample image, pinned by digest")
    profile.add_argument("--scratch-fs", help="linux_container: the dedicated disk-bounded "
                         "scratch filesystem's mount point, verified before anything runs")
    profile.add_argument("--toolchain-bin")
    profile.add_argument("--cargo-home")
    profile.add_argument("--zigbuild-bin")
    profile.add_argument("--build-image")
    profile.add_argument("--docker", default="docker")
    profile.add_argument("--telemetry", choices=("spans", "content"),
                         help="also record each eligible selected CLI case once per side at "
                         "this telemetry level and read it back through that side's own af "
                         "telemetry documents (ADR-0214); content is perturbing; never a "
                         "verdict sample")
    profile.set_defaults(handler=cmd_profile)

    capabilities = commands.add_parser("capabilities", help="report what this host can run")
    capabilities.add_argument("--suite", default="fixtures/performance/suite.toml")
    capabilities.add_argument("--docker", default="docker")
    capabilities.add_argument("--scratch", help="the dedicated disk-bounded scratch "
                              "filesystem's mount point")
    capabilities.add_argument("--verify-scratch-enforcement", action="store_true",
                              help="fill the scratch filesystem to verify its bound")
    capabilities.set_defaults(handler=cmd_capabilities)

    probe = commands.add_parser("probe", help="run and judge one trusted local probe sample")
    probe.add_argument("--suite", default="fixtures/performance/suite.toml")
    probe.add_argument("--trusted-local", action="store_true",
                       help="acknowledge explicitly trusted local mode: a process group, not "
                       "Linux namespace containment; only nonspawning cases run")
    probe.add_argument("--build", help="a build directory whose hashed artifacts to use")
    probe.add_argument("--side", default="baseline", help="the build side whose probe runs")
    probe.add_argument("--supervisor", help="a built perf-supervisor example, without --build")
    probe.add_argument("--binary", help="a built perf-probe example, without --build")
    probe.add_argument("--instance", required=True, help="native instance or sentinel ID")
    probe.add_argument("--scratch", required=True,
                       help="a private parent directory, owned by you and writable by no one "
                       "else, below which a private namespace is created and removed; nothing "
                       "else in it is touched")
    probe.add_argument("--timeout", type=int,
                       help="seconds, 1 to 120; default: the case's declared timeout")
    probe.add_argument("--trace-output",
                       help="with a perf-trace probe build: write the measured request's "
                       "validated phase trace to this new file and print its phase summary; "
                       "diagnostic only, never a verdict sample")
    probe.set_defaults(handler=cmd_probe)

    telemetry_run = commands.add_parser(
        "telemetry-run", help="measure Telemetry itself on a baseline and a candidate binary "
        "with this checkout's bench scripts (advisory, ADR-0214)")
    telemetry_run.add_argument("--profile", required=True,
                               choices=("pr", "nightly", "release", "manual"))
    telemetry_run.add_argument("--trigger", required=True,
                               choices=("pr", "main_push", "nightly", "release", "manual"))
    telemetry_run.add_argument("--baseline-af", required=True)
    telemetry_run.add_argument("--candidate-af", required=True)
    telemetry_run.add_argument("--baseline-sha", required=True)
    telemetry_run.add_argument("--candidate-sha", required=True)
    telemetry_run.add_argument("--authority-sha", required=True,
                               help="the commit of this checkout, whose scripts and fixtures "
                               "measure both sides")
    telemetry_run.add_argument("--experiment", action="append",
                               choices=("overhead", "invocation_cost", "read_latency"),
                               help="measure only this experiment (repeatable)")
    telemetry_run.add_argument("--rounds", type=int)
    telemetry_run.add_argument("--pairs", type=int, help="pairs per script run, 1 to 40")
    telemetry_run.add_argument("--scale", choices=("full", "smoke"))
    telemetry_run.add_argument("--corpus-runs", type=int)
    telemetry_run.add_argument("--output", required=True, help="the result's new directory")
    telemetry_run.add_argument("--work", help="a new private work directory (default: "
                               "OUTPUT.work, removed afterwards)")
    telemetry_run.add_argument("--result-id")
    telemetry_run.add_argument("--mode", required=True, choices=("trusted_local",
                                                                "linux_container"),
                               help="where every execution runs: linux_container, each in its "
                               "own container of the pinned image (required for pull "
                               "requests), or trusted_local, on this host for trusted source")
    telemetry_run.add_argument("--docker", default="docker")
    telemetry_run.add_argument("--image", help="linux_container: the sample image, pinned by "
                               "digest")
    telemetry_run.add_argument("--scratch-fs", help="linux_container: the dedicated "
                               "disk-bounded scratch filesystem's mount point")
    telemetry_run.add_argument("--scratch-owner", help="linux_container: trusted ownership "
                               "directory created by ci-scratch --telemetry-owner")
    telemetry_run.add_argument("--baseline-build", help="the baseline's build record "
                               "(af.perf-telemetry-build/2)")
    telemetry_run.add_argument("--candidate-build", help="the candidate's build record")
    telemetry_run.set_defaults(handler=cmd_telemetry_run)

    bind_attempt = commands.add_parser("telemetry-bind-attempt")
    bind_attempt.add_argument("--output", required=True)
    bind_attempt.set_defaults(handler=cmd_telemetry_bind_attempt)

    contained_build = commands.add_parser("telemetry-contained-build")
    contained_build.add_argument("--source", required=True)
    contained_build.add_argument("--output", required=True)
    contained_build.add_argument("--image", required=True)
    contained_build.add_argument("--scratch-fs", required=True,
                                 help="new mount path (prepares an owned 8 GiB image), or fresh dedicated block filesystem at most 8 GiB")
    contained_build.add_argument("--source-sha", required=True)
    contained_build.add_argument("--seconds", type=int, default=4800)
    contained_build.set_defaults(handler=cmd_telemetry_contained_build)

    telemetry_schedule = commands.add_parser(
        "telemetry-schedule", help="resolve one Actions event of the Performance telemetry "
        "workflow from the trusted control")
    telemetry_schedule.add_argument("--repo", default=".")
    telemetry_schedule.add_argument("--event-name", required=True)
    telemetry_schedule.add_argument("--event", help="the event's JSON payload")
    telemetry_schedule.add_argument("--inputs", help="a dispatch's inputs as JSON")
    telemetry_schedule.add_argument("--sha", required=True)
    telemetry_schedule.add_argument("--binding", help="retain the original Actions plan receipt")
    telemetry_schedule.add_argument("--github-output")
    telemetry_schedule.add_argument("--job-summary")
    telemetry_schedule.set_defaults(handler=cmd_telemetry_schedule)

    telemetry_verify = commands.add_parser(
        "telemetry-verify", help="verify a telemetry result bundle offline and recompute it")
    telemetry_verify.add_argument("--result", required=True)
    telemetry_verify.add_argument("--summary", action="store_true",
                                  help="print its job-summary Markdown")
    telemetry_verify.add_argument("--authority-root", help="a checkout of exactly the "
                                  "measurement authority the result names (default: this one)")
    telemetry_verify.set_defaults(handler=cmd_telemetry_verify)

    telemetry_build = commands.add_parser(
        "telemetry-build-record", help="write one side's telemetry build record")
    telemetry_build.add_argument("--side", required=True, choices=("baseline", "candidate"))
    telemetry_build.add_argument("--source-sha", required=True)
    telemetry_build.add_argument("--binary", required=True)
    telemetry_build.add_argument("--image", required=True,
                                 help="the build image pinned by digest: sha256:<image ID> "
                                 "or name@sha256:<manifest digest>, without a tag")
    telemetry_build.add_argument("--rustc", required=True)
    telemetry_build.add_argument("--cargo", required=True)
    telemetry_build.add_argument("--command", dest="command_text", required=True)
    telemetry_build.add_argument("--output", required=True)
    telemetry_build.set_defaults(handler=cmd_telemetry_build_record)

    telemetry_admit = commands.add_parser(
        "telemetry-admit", help="admit a workflow's telemetry result for upload: verified and "
        "free of credentials, or not uploaded")
    telemetry_admit.add_argument("--result", required=True)
    telemetry_admit.add_argument("--github-output")
    telemetry_admit.add_argument("--job-summary")
    telemetry_admit.set_defaults(handler=cmd_telemetry_admit)

    telemetry_collect = commands.add_parser(
        "telemetry-collect", help="one bounded collection cycle of the Performance telemetry "
        "workflow's results into a durable history root (trusted collector)")
    telemetry_collect.add_argument("--config", required=True,
                                   help="the collector's af.perf-telemetry-collector/1 TOML")
    telemetry_collect.set_defaults(handler=cmd_telemetry_collect)

    telemetry_history = commands.add_parser(
        "telemetry-history", help="keep verified telemetry results in a durable root and draw "
        "its compatible history")
    telemetry_history.add_argument("--root", required=True)
    telemetry_history.add_argument("--import", dest="import_", action="append",
                                   help="a result bundle to verify and keep (repeatable)")
    telemetry_history.add_argument("--authority-root", help="a checkout of exactly the "
                                   "measurement authority the imports name (default: this one)")
    telemetry_history.add_argument("--bytes-max", type=int,
                                   default=telemetry_lab.HISTORY_BYTES_DEFAULT)
    telemetry_history.add_argument("--results-max", type=int,
                                   default=telemetry_lab.HISTORY_RESULTS_DEFAULT)
    telemetry_history.add_argument("--retention-days", type=int)
    telemetry_history.set_defaults(handler=cmd_telemetry_history)

    judging = commands.add_parser("judge", help="judge one recorded probe execution")
    judging.add_argument("--suite", default="fixtures/performance/suite.toml")
    judging.add_argument("--request", required=True)
    judging.add_argument("--stdout", required=True)
    judging.add_argument("--exit-code", type=int, required=True)
    judging.set_defaults(handler=cmd_judge)

    reporting = commands.add_parser("report", help="write a run's offline report")
    reporting.add_argument("--run", required=True, help="the run directory")
    reporting.add_argument("--output", required=True, help="a new directory for the report")
    reporting.add_argument("--job-summary", help="a file the compact summary table is "
                           "appended to, such as $GITHUB_STEP_SUMMARY")
    reporting.add_argument("--diagnostic", action="append",
                           help="a diagnostic child run directory of this run to verify and "
                                "link; repeatable (ADR-0177)")
    reporting.set_defaults(handler=cmd_report)

    trend = commands.add_parser("history", help="write compatible history across runs")
    trend.add_argument("--inputs", required=True, nargs="+",
                       help="run directories and archive roots")
    trend.add_argument("--output", required=True, help="a new directory for the history")
    trend.set_defaults(handler=cmd_history)

    store = commands.add_parser("archive", help="the trusted collector's evidence archive")
    store.add_argument("--root", required=True, help="the archive root on a persistent "
                       "filesystem")
    store.add_argument("--init", action="store_true", help="create an archive at --root")
    store.add_argument("--capacity-bytes", type=int, default=contracts.limits.ARCHIVE_BYTES_DEFAULT,
                       help="--init: the archive's capacity, default 100 GiB, at most 1 TiB")
    store.add_argument("--import", dest="import_dir", help="admit a verified run directory")
    store.add_argument("--fetch", type=int, help="collect an Actions run's af-perf-* transport "
                       "artifacts from --repository")
    store.add_argument("--repository", help="--fetch: the configured OWNER/NAME")
    store.add_argument("--lab-run", help="--fetch: collect only this laboratory run's "
                       "af-perf-<run>-* artifacts, when one Actions run holds several")
    store.add_argument("--api-url", default=transport.API_URL,
                       help="--fetch: the API origin the token is sent to")
    store.add_argument("--token-env", default=transport.TOKEN_ENV,
                       help="--fetch: the environment variable holding a token with read "
                       "access to the repository's contents and Actions artifacts")
    store.add_argument("--retain", action="store_true", help="apply retention and collect "
                       "unreferenced objects")
    store.add_argument("--pin", help="pin an archived run")
    store.add_argument("--reason", choices=("active_cohort", "release_budget"))
    store.add_argument("--note")
    store.add_argument("--supersede", help="supersede a pinned run")
    store.add_argument("--superseded-by", help="--supersede: the run that supersedes it")
    store.add_argument("--status", action="store_true", help="print the archive's health")
    store.add_argument("--now-unix-ms", type=int, help="--retain, --status: evaluate at this "
                       "instant instead of now")
    store.set_defaults(handler=cmd_archive)

    scheduling = commands.add_parser("ci-schedule", help="resolve one Actions event and freeze "
                                     "its comparisons from the trusted control (ADR-0177)")
    scheduling.add_argument("--repo", default=".")
    scheduling.add_argument("--event-name", required=True)
    scheduling.add_argument("--event", help="the event payload, GITHUB_EVENT_PATH")
    scheduling.add_argument("--inputs", help="a dispatch's inputs as JSON")
    scheduling.add_argument("--sha", required=True, help="GITHUB_SHA")
    scheduling.add_argument("--ref", default="", help="GITHUB_REF")
    scheduling.add_argument("--repository", required=True, help="GITHUB_REPOSITORY")
    scheduling.add_argument("--run-id", required=True, type=int, help="GITHUB_RUN_ID")
    scheduling.add_argument("--run-attempt", required=True, type=int, help="GITHUB_RUN_ATTEMPT")
    scheduling.add_argument("--build-image", action="append",
                            help="RECIPE=NAME@sha256:... a Linux recipe's registry build image")
    scheduling.add_argument("--executor", default="ephemeral_hosted",
                            choices=contracts.EXECUTORS)
    scheduling.add_argument("--dedicated-label", help="the dedicated runner label a trusted "
                            "event may use")
    scheduling.add_argument("--output", required=True, help="a new directory for schedule.json "
                            "and the frozen plans")
    scheduling.add_argument("--release-claim", help="the confirmed af.perf-release-claim/1 "
                            "this run wrote, when it measures a release (ADR-0180)")
    scheduling.add_argument("--github-output", help="the job's GITHUB_OUTPUT file")
    scheduling.add_argument("--job-summary", help="a file the schedule's summary is appended "
                            "to, such as $GITHUB_STEP_SUMMARY")
    scheduling.set_defaults(handler=cmd_ci_schedule)

    handing = commands.add_parser("ci-release-handoff", help="verify a completed upstream "
                                  "Release run and decide whether this run claims its release "
                                  "(ADR-0180)")
    handing.add_argument("--repo", default=".", help="the trusted checkout, with its tags")
    handing.add_argument("--event-name", required=True,
                         choices=("workflow_run", "workflow_dispatch"))
    handing.add_argument("--event", help="the event payload, GITHUB_EVENT_PATH")
    handing.add_argument("--inputs", help="a remeasurement dispatch's inputs as JSON: "
                         "release_run and remeasure_of")
    handing.add_argument("--sha", required=True, help="GITHUB_SHA")
    handing.add_argument("--repository", required=True, help="GITHUB_REPOSITORY")
    handing.add_argument("--run-id", required=True, type=int, help="GITHUB_RUN_ID")
    handing.add_argument("--run-attempt", required=True, type=int, help="GITHUB_RUN_ATTEMPT")
    handing.add_argument("--output", required=True, help="a new directory for handoff.json and "
                         "the claim to upload")
    confirming = commands.add_parser("ci-release-confirm", help="confirm that this run's "
                                     "written claim is the first valid one")
    confirming.add_argument("--handoff", required=True, help="the handoff's output directory")
    confirming.add_argument("--repository", required=True, help="GITHUB_REPOSITORY")
    for command in (handing, confirming):
        command.add_argument("--api-url", default=transport.API_URL)
        command.add_argument("--token-env", default=release.TOKEN_ENV,
                             help="the environment variable holding the run's read-only token")
        command.add_argument("--github-output", help="the job's GITHUB_OUTPUT file")
        command.add_argument("--job-summary", help="a file the decision is appended to")
    handing.set_defaults(handler=cmd_ci_release_handoff)
    confirming.set_defaults(handler=cmd_ci_release_confirm)

    packing = commands.add_parser("ci-pack", help="pack a verified build for its shards")
    packing.add_argument("--plan", required=True)
    packing.add_argument("--build", required=True, help="the build directory")
    packing.add_argument("--output", required=True, help="a new directory for the pack")
    packing.set_defaults(handler=cmd_ci_pack)

    unpacking = commands.add_parser("ci-unpack", help="verify and unpack a packed build")
    unpacking.add_argument("--plan", required=True)
    unpacking.add_argument("--pack", required=True, help="the downloaded pack directory")
    unpacking.add_argument("--output", required=True, help="a new build directory")
    unpacking.set_defaults(handler=cmd_ci_unpack)

    staging = commands.add_parser("ci-stage", help="stage a shard bundle as its transport "
                                  "artifact directory")
    staging.add_argument("--run-dir", required=True)
    staging.add_argument("--shard", required=True, type=int)
    staging.add_argument("--output", required=True, help="a new directory to upload")
    staging.set_defaults(handler=cmd_ci_stage)

    aggregating = commands.add_parser("ci-aggregate", help="import every shard artifact, "
                                      "recompute the verdict and write the report")
    aggregating.add_argument("--plan", required=True)
    aggregating.add_argument("--build-pack", required=True)
    aggregating.add_argument("--shards", required=True, help="the directory of downloaded "
                             "shard artifacts, one subdirectory each")
    aggregating.add_argument("--run-dir", required=True, help="a new run directory")
    aggregating.add_argument("--report", required=True, help="a new report directory")
    aggregating.add_argument("--transport", help="a new directory for the run bundle's "
                             "transport artifact")
    aggregating.add_argument("--job-summary")
    aggregating.add_argument("--enforcement", default="advisory",
                             choices=("advisory", "required"))
    aggregating.set_defaults(handler=cmd_ci_aggregate)

    checking = commands.add_parser("ci-credentials", help="refuse credentials where a "
                                   "credential-free job must have none")
    checking.add_argument("--git-dir", action="append")
    checking.add_argument("--environment", action="store_true")
    checking.add_argument("--scan", action="append", help="a directory whose files to scan")
    checking.set_defaults(handler=cmd_ci_credentials)

    scratch = commands.add_parser("ci-scratch", help="prepare or remove a hosted runner's "
                                  "loop-mounted sample scratch")
    scratch.add_argument("--image", required=True)
    scratch.add_argument("--mount", required=True)
    scratch.add_argument("--bytes", type=int, default=2 * 1024 * 1024 * 1024)
    scratch.add_argument("--cleanup", action="store_true")
    scratch.add_argument("--telemetry-owner", help="private control directory outside scratch; "
                         "required for telemetry preparation and its guarded final cleanup")
    scratch.set_defaults(handler=cmd_ci_scratch)

    declaring = commands.add_parser("cohort-declare", help="declare a fixed calibration cohort "
                                    "before any member runs")
    declaring.add_argument("--repo", default=".")
    declaring.add_argument("--authority", required=True)
    declaring.add_argument("--cohort-id", required=True)
    declaring.add_argument("--tier", required=True, choices=suite_module.TIERS)
    declaring.add_argument("--environment", required=True)
    declaring.add_argument("--recipe", required=True)
    declaring.add_argument("--group", action="append", nargs=3, required=True,
                           metavar=("ID", "CPU_MODEL", "IMAGE"),
                           help="an allowed group: ID 'CPU MODEL' 'NAME@sha256:DIGEST'")
    declaring.add_argument("--start-date", required=True, help="the first day, YYYY-MM-DD UTC")
    declaring.add_argument("--days", type=int, default=5)
    declaring.add_argument("--preparation-members", type=int, default=2)
    declaring.add_argument("--preparation-iterations", type=int, default=1000000)
    declaring.add_argument("--repository", required=True, help="OWNER/NAME whose performance "
                           "workflow dispatches every member")
    declaring.add_argument("--branch", default="main", help="the branch members are "
                           "dispatched from")
    declaring.add_argument("--after-run-number", type=int, required=True,
                           help="the performance workflow's latest run number now, before any "
                           "member is dispatched (0 before its first run); every later run must "
                           "be listed when readiness is judged")
    declaring.add_argument("--output")
    declaring.set_defaults(handler=cmd_cohort_declare)
    preparing = commands.add_parser("calibration-prepare", help="seal A0 and loop counts from "
                                    "the A/A and preparation evidence")
    preparing.add_argument("--repo", default=".", help="the repository whose authority each "
                           "member's plan is frozen again from")
    preparing.add_argument("--cohort", required=True)
    preparing.add_argument("--evidence", required=True, help="runs.json, attempts/RUN.json, "
                           "jobs/RUN.json, actions.json and one directory per downloaded "
                           "af-perf-* artifact")
    preparing.add_argument("--output")
    preparing.set_defaults(handler=cmd_calibration_prepare)
    ready = commands.add_parser("readiness", help="recompute a cohort's readiness from its "
                                "retained evidence")
    ready.add_argument("--repo", default=".")
    ready.add_argument("--cohort", required=True)
    ready.add_argument("--calibration", required=True)
    ready.add_argument("--evidence", required=True)
    ready.add_argument("--output")
    ready.add_argument("--job-summary")
    ready.set_defaults(handler=cmd_readiness)
    activating = commands.add_parser("activate", help="verify an activation manifest from its "
                                     "reviewed records or the cohort's retained evidence")
    verifying = activating.add_mutually_exclusive_group()
    verifying.add_argument("--verify", action="store_true", help="verify the manifest from its "
                           "reviewed records, as every active plan does")
    verifying.add_argument("--verify-proposed", action="store_true", help="verify a proposed "
                           "activation as the trusted activation workflow does: fetch and "
                           "recompute its retained evidence when it differs from --base")
    activating.add_argument("--base", help="the trusted control revision a proposal is "
                            "compared with (--verify-proposed)")
    activating.add_argument("--manifest", default=planning.ACTIVATION_PATH)
    activating.add_argument("--repo", default=".")
    activating.add_argument("--revision", default="HEAD", help="the revision whose manifest and "
                            "records are verified")
    activating.add_argument("--repository", help="OWNER/NAME the cohort ran in")
    activating.add_argument("--token-env", default=transport.TOKEN_ENV)
    activating.add_argument("--api-url", default=transport.API_URL)
    activating.add_argument("--output")
    activating.add_argument("--job-summary")
    activating.set_defaults(handler=cmd_activate)
    bridging = commands.add_parser("equivalence-evidence", help="a bridge's execution evidence "
                                   "from its golden-check and post-merge A/A runs")
    bridging.add_argument("--repo", default=".")
    bridging.add_argument("--revision", default="HEAD", help="the revision holding the "
                          "calibrated activation and its records")
    bridging.add_argument("--calibrated-activation", required=True, help="the retained "
                          "calibrated activation manifest the bridge extends")
    bridging.add_argument("--authority", required=True, help="the bridged authority SHA")
    bridging.add_argument("--group", required=True, help="the adapters' equivalence group")
    bridging.add_argument("--adapter-file", action="append", required=True)
    bridging.add_argument("--golden", required=True, help="RUN_DIR=ACTIONS_RUN_ID of the run "
                          "comparing the calibrated with the bridged product source")
    bridging.add_argument("--post-merge-aa", required=True, help="RUN_DIR=ACTIONS_RUN_ID of the "
                          "post-merge A/A through the bridge")
    bridging.add_argument("--output")
    bridging.set_defaults(handler=cmd_equivalence_evidence)
    costing = commands.add_parser("cost-report", help="the cost demonstration of retained runs")
    costing.add_argument("--run", action="append", required=True,
                         help="a retained run directory, DIR; its build cache is read from "
                         "its build manifest, and DIR=cold or DIR=warm must agree with it")
    costing.add_argument("--output")
    costing.add_argument("--job-summary")
    costing.set_defaults(handler=cmd_cost_report)
    shipping = commands.add_parser("shipping-report", help="the shipping-budget demonstration "
                                   "of retained runs")
    shipping.add_argument("--suite", default=planning.SUITE_PATH, help="the authority's "
                          "registry, which names every budget, environment and instance")
    shipping.add_argument("--run", action="append", required=True)
    shipping.add_argument("--output")
    shipping.add_argument("--job-summary")
    shipping.set_defaults(handler=cmd_shipping_report)
    measuring = commands.add_parser("measure", help="one guarded kernel measure repetition; "
                                    "run only through the staged bootstrap")
    measuring.add_argument("--case", required=True, help="a native instance ID, or a case ID "
                           "with one instance")
    measuring.add_argument("--metric", required=True, help="a metric the case declares")
    measuring.set_defaults(handler=cmd_measure)
    pinning = commands.add_parser("harness-digest", help="the guarded kernel experiments' "
                                  "protected harness digest and staged policy")
    pinning.add_argument("--output", help="render the staged files under this directory")
    pinning.add_argument("--root", default=".")
    action = pinning.add_mutually_exclusive_group()
    action.add_argument("--check", action="store_true", help="the staged policy, inventory and "
                        "any installed guarded measure must match the harness")
    action.add_argument("--write", action="store_true", help="re-pin the staged policy and "
                        "inventory")
    action.add_argument("--preflight", action="store_true", help="verify the tracked release "
                        "binding and check the current projection in external scratch")
    action.add_argument("--development-preflight", action="store_true", help="verify the retained "
                        "release binding and check the feature projection, including in sealed Task Snapshots")
    action.add_argument("--prepare-release", metavar="SOURCE_SHA", help="re-pin the tracked "
                        "release artifacts after authorized version and contract preparation")
    pinning.add_argument("--json", action="store_true")
    pinning.set_defaults(handler=cmd_harness_digest)
    return top


def main(argv=None):
    args = parser().parse_args(argv)
    return args.handler(args)


if __name__ == "__main__":
    sys.exit(main())
