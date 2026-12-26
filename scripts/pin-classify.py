#!/usr/bin/env python3
"""Independently controlled trusted Pin diff classifier and changed-Pin verifier (B7).

Designed to run strictly from the trusted base branch checkout (e.g. pull_request_target
at github.event.pull_request.base.sha or merge_group at base_sha), inspecting candidate
commits ONLY as immutable Git objects via `git diff --raw --no-renames --no-ext-diff -z`
and `git cat-file blob` — never checking out or executing candidate code.

Key invariants:
1. Raw Git modes and object OIDs are verified: symlinks (120000), executables (100755),
   submodules (160000), renames, deletions, or any extra file refuse `pin_only`.
2. Any changed release pin undergoes UNCONDITIONAL semantic, minisign, and published
   GitHub Release asset verification via `scripts/af-pin.py` — whether `pin_only`,
   `mixed_pin`, or rollback (`AF_ENABLE_PIN_FAST_PATH=false`).
3. `AF_ENABLE_PIN_FAST_PATH` controls ONLY `skip_extra_build` for proven `pin_only` diffs.
4. `nobuild` is unconditionally refused when the release pin changed.
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys

sys.dont_write_bytecode = True
SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
import release_policy  # noqa: E402

_spec = importlib.util.spec_from_file_location("af_pin", SCRIPTS / "af-pin.py")
af_pin = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(af_pin)

RECEIPT_SCHEMA = "af.pin-gate-receipt/1"


def parse_bool_arg(raw, default=False):
    if raw is None or raw == "":
        return default
    lowered = str(raw).strip().lower()
    if lowered in ("1", "true", "yes", "on"):
        return True
    if lowered in ("0", "false", "no", "off"):
        return False
    raise ValueError(f"invalid boolean value: {raw!r}")


def extract_event_metadata(event_path, event_name=""):
    payload = json.loads(Path(event_path).read_bytes().decode("utf-8"))
    if not isinstance(payload, dict):
        raise ValueError("GitHub event payload must be a JSON object")
    repo_full = (payload.get("repository") or {}).get("full_name", "")
    if "merge_group" in payload and (event_name == "merge_group" or "pull_request" not in payload):
        mg = payload["merge_group"]
        return {
            "event_name": event_name or "merge_group",
            "repository": repo_full,
            "pr_number": None,
            "base_sha": mg["base_sha"],
            "head_sha": mg["head_sha"],
            "head_ref": mg.get("head_ref", ""),
            "labels": [],
        }
    if "pull_request" in payload:
        pr = payload["pull_request"]
        labels = [
            item["name"]
            for item in (pr.get("labels") or [])
            if isinstance(item, dict) and isinstance(item.get("name"), str)
        ]
        return {
            "event_name": event_name or "pull_request_target",
            "repository": repo_full or ((pr.get("base") or {}).get("repo") or {}).get("full_name", ""),
            "pr_number": pr.get("number"),
            "base_sha": pr["base"]["sha"],
            "head_sha": pr["head"]["sha"],
            "head_ref": pr["head"].get("ref", ""),
            "labels": labels,
        }
    raise ValueError("unsupported event payload: expected pull_request or merge_group")


def evaluate(
    repo_root,
    base_sha,
    head_sha,
    *,
    published_repo="",
    event_name="pull_request_target",
    pr_number=None,
    head_ref="",
    labels=(),
    fast_path_enabled=False,
    verify=False,
    require_trusted_base=False,
    run_id=None,
    run_attempt=None,
    gh_runner=None,
):
    repo_root = Path(repo_root)
    if run_id is not None and (type(run_id) is not int or run_id < 1):
        raise ValueError(f"invalid run_id: {run_id!r}")
    if run_attempt is not None and (type(run_attempt) is not int or run_attempt < 1):
        raise ValueError(f"invalid run_attempt: {run_attempt!r}")
    release_policy.require_base_sha(base_sha)
    release_policy.require_base_sha(head_sha)
    trusted_head = release_policy.reviewed_git(repo_root, "rev-parse", "HEAD").decode("ascii").strip()
    if require_trusted_base and trusted_head != base_sha:
        raise ValueError(
            f"trusted classifier checkout HEAD ({trusted_head}) differs from event base ({base_sha})"
        )

    classification = af_pin.classify_pin_diff(
        repo_root,
        base_sha,
        head_sha,
        fast_path_enabled=fast_path_enabled,
        labels=labels,
    )

    verdict = "pass"
    published_reconciled = False
    published_release = None
    verification_errors = []

    if classification["nobuild_disallowed"]:
        verdict = "fail"
        verification_errors.append("nobuild exemption is refused for a changed release pin")
    elif verify and classification["requires_pin_verification"]:
        try:
            checked = af_pin.check_rev(
                repo_root,
                base_sha,
                head_sha,
                published_repo=published_repo,
                reconcile_published=True,
                pin_fast_path=False,
                fast_path_enabled=fast_path_enabled,
                labels=labels,
                gh_runner=gh_runner,
            )
            published_release = checked.get("published_release")
            published_reconciled = published_release is not None
            if not published_reconciled:
                verdict = "fail"
                verification_errors.append("changed release pin lacked published-release asset reconciliation")
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
            verdict = "fail"
            verification_errors.append(str(error))

    # Never allow fast-path build skipping when verification failed or reconciliation did not run.
    skip_extra_build = bool(
        classification["skip_extra_build"]
        and verdict == "pass"
        and (not verify or published_reconciled)
    )

    receipt = {
        "schema": RECEIPT_SCHEMA,
        "repository": published_repo,
        "event_name": event_name,
        "pr_number": pr_number,
        "head_ref": head_ref,
        "base_sha": base_sha,
        "head_sha": head_sha,
        "trusted_base_sha": trusted_head,
        "run_id": run_id,
        "run_attempt": run_attempt,
        "classification": classification["classification"],
        "pin_changed": classification["pin_changed"],
        "is_pin_only": classification["is_pin_only"],
        "base_version": classification["base_version"],
        "head_version": classification["head_version"],
        "fast_path_flag_enabled": bool(fast_path_enabled),
        "skip_extra_build": skip_extra_build,
        "requires_pin_verification": classification["requires_pin_verification"],
        "published_reconciliation_performed": published_reconciled,
        "published_release": published_release,
        "classifier_or_policy_modified": classification["classifier_or_policy_modified"],
        "nobuild_requested": classification["nobuild_requested"],
        "nobuild_disallowed": classification["nobuild_disallowed"],
        "changed_paths": classification["changed_paths"],
        "raw_diff_digest": classification["raw_diff_digest"],
        "verdict": verdict,
        "reasons": [*classification["reasons"], *verification_errors],
    }
    return receipt


def write_github_outputs(path, receipt):
    lines = [
        f"classification={receipt['classification']}",
        f"pin_changed={'true' if receipt['pin_changed'] else 'false'}",
        f"is_pin_only={'true' if receipt['is_pin_only'] else 'false'}",
        f"skip_extra_build={'true' if receipt['skip_extra_build'] else 'false'}",
        f"verdict={receipt['verdict']}",
        f"published_reconciliation_performed={'true' if receipt['published_reconciliation_performed'] else 'false'}",
        f"base_version={receipt['base_version'] or ''}",
        f"head_version={receipt['head_version'] or ''}",
        f"raw_diff_digest={receipt['raw_diff_digest']}",
    ]
    with Path(path).open("a", encoding="utf-8") as stream:
        stream.write("\n".join(lines) + "\n")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default=".", help="path to trusted base checkout")
    parser.add_argument("--event", help="path to GitHub event payload JSON")
    parser.add_argument("--event-name", default="", help="GitHub event name override")
    parser.add_argument("--base", default="", help="base commit SHA")
    parser.add_argument("--head", default="", help="candidate head commit SHA")
    parser.add_argument("--published-repo", default="", help="GitHub OWNER/REPO for published-release reconciliation")
    parser.add_argument("--label", action="append", default=[], help="PR label (repeatable)")
    parser.add_argument(
        "--fast-path-enabled",
        default=None,
        help="true/false override for AF_ENABLE_PIN_FAST_PATH (controls extra build skipping only)",
    )
    parser.add_argument(
        "--verify",
        action="store_true",
        help="unconditionally verify changed pins against minisign + published GitHub Release assets",
    )
    parser.add_argument(
        "--require-trusted-base",
        action="store_true",
        help="refuse execution unless checkout HEAD equals base SHA",
    )
    parser.add_argument("--run-id", type=int, default=None, help="GitHub Actions workflow run_id")
    parser.add_argument("--run-attempt", type=int, default=None, help="GitHub Actions workflow run_attempt")
    parser.add_argument("--output", help="write af.pin-gate-receipt/1 JSON to this path")
    parser.add_argument("--github-output", help="append step outputs to $GITHUB_OUTPUT")
    args = parser.parse_args(argv)

    meta = {
        "event_name": args.event_name or "pull_request_target",
        "repository": "",
        "pr_number": None,
        "base_sha": args.base,
        "head_sha": args.head,
        "head_ref": "",
        "labels": [],
    }
    if args.event:
        meta = extract_event_metadata(args.event, args.event_name)
    base_sha = args.base or meta["base_sha"]
    head_sha = args.head or meta["head_sha"]
    labels = sorted(set(meta["labels"]) | set(args.label))
    published_repo = (
        args.published_repo
        or os.environ.get("AF_PIN_PUBLISHED_REPO", "")
        or meta["repository"]
        or os.environ.get("GITHUB_REPOSITORY", "")
        or os.environ.get("GH_REPO", "")
    )
    if args.fast_path_enabled is not None:
        fast_path_enabled = parse_bool_arg(args.fast_path_enabled, default=False)
    else:
        fast_path_enabled = af_pin.env_flag("AF_ENABLE_PIN_FAST_PATH", default=False)

    run_id = args.run_id
    if run_id is None and os.environ.get("GITHUB_RUN_ID"):
        run_id = int(os.environ["GITHUB_RUN_ID"])
    run_attempt = args.run_attempt
    if run_attempt is None and os.environ.get("GITHUB_RUN_ATTEMPT"):
        run_attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])

    receipt = evaluate(
        args.repo,
        base_sha,
        head_sha,
        published_repo=published_repo,
        event_name=meta["event_name"],
        pr_number=meta["pr_number"],
        head_ref=meta["head_ref"],
        labels=labels,
        fast_path_enabled=fast_path_enabled,
        verify=args.verify,
        require_trusted_base=args.require_trusted_base,
        run_id=run_id,
        run_attempt=run_attempt,
    )
    rendered = json.dumps(receipt, indent=2, sort_keys=True) + "\n"
    if args.output:
        out_path = Path(args.output)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(rendered, encoding="utf-8")
    if args.github_output:
        write_github_outputs(args.github_output, receipt)
    sys.stdout.write(rendered)
    if receipt["verdict"] != "pass":
        for reason in receipt["reasons"]:
            print(f"pin-classify: {reason}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"pin-classify: {error}", file=sys.stderr)
        sys.exit(1)
