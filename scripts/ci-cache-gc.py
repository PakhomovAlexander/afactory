#!/usr/bin/env python3
"""Repository-wide GitHub Actions cache LRU lifecycle enforcer (Blocker B5).

Enforces per-namespace byte budgets and an 8.5 GB global repository ceiling
(preserving >=1.5 GB headroom below GitHub Actions' 10 GB repo limit):
  - trusted-release : 4.5 GB (4_500_000_000 bytes)
  - cargo-mirror    : 2.0 GB (2_000_000_000 bytes)
  - pr-shared       : 2.0 GB (2_000_000_000 bytes)
  - global ceiling  : 8.5 GB (8_500_000_000 bytes)

Evicts oldest `last_accessed_at` entries first (strict LRU).
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True

SCHEMA = "af.ci-cache-gc/1"

GB = 1_000_000_000
NAMESPACE_BUDGETS: dict[str, int] = {
    "trusted-release": int(4.5 * GB),
    "cargo-mirror": int(2.0 * GB),
    "pr-shared": int(2.0 * GB),
}
GLOBAL_CEILING_BYTES: int = int(8.5 * GB)

# Eviction priority order when trimming global overflow after per-namespace caps:
# unclassified/legacy first, then pr-shared, then cargo-mirror, then trusted-release.
GLOBAL_EVICTION_ORDER: tuple[str, ...] = (
    "other",
    "pr-shared",
    "cargo-mirror",
    "trusted-release",
)

_TRUSTED_RELEASE_RE = re.compile(r"^sccache-v3-[^-]+-[^-]+-trusted-release-")
_PR_SHARED_RE = re.compile(r"^sccache-v3-[^-]+-[^-]+-(?:pr-shared|untrusted-pr)-")
_LEGACY_SCCACHE_RE = re.compile(r"^sccache-v[12]-")
_CARGO_MIRROR_RE = re.compile(r"^cargo-mirror-")
_CARGO_REGISTRY_FALLBACK_RE = re.compile(r"^cargo-registry-")


def classify_cache_key(key: str) -> str:
    """Classify a GitHub Actions cache key into its B5 lifecycle namespace.

    Signed offline mirrors (`cargo-mirror-*`) own the dedicated 2.0 GB
    `cargo-mirror` budget; fallback `cargo-registry-*` caches are accounted
    under `pr-shared` so fallback churn can never evict signed offline mirrors.
    """
    if _TRUSTED_RELEASE_RE.match(key):
        return "trusted-release"
    if _CARGO_MIRROR_RE.match(key):
        return "cargo-mirror"
    if _PR_SHARED_RE.match(key) or _LEGACY_SCCACHE_RE.match(key) or _CARGO_REGISTRY_FALLBACK_RE.match(key):
        return "pr-shared"
    return "other"


def _lru_sort_key(entry: dict[str, Any]) -> tuple[str, str, int]:
    """Deterministic LRU sort key: oldest last_accessed_at, then created_at, then id."""
    return (
        str(entry.get("last_accessed_at") or ""),
        str(entry.get("created_at") or ""),
        int(entry.get("id") or 0),
    )


def plan_evictions(
    caches: list[dict[str, Any]],
    *,
    namespace_budgets: dict[str, int] | None = None,
    global_ceiling: int = GLOBAL_CEILING_BYTES,
) -> dict[str, Any]:
    """Compute the exact ordered list of cache entries to evict under LRU budgets."""
    budgets = dict(NAMESPACE_BUDGETS if namespace_budgets is None else namespace_budgets)
    grouped: dict[str, list[dict[str, Any]]] = {
        ns: [] for ns in (*budgets.keys(), "other")
    }
    for raw in caches:
        entry = {
            "id": int(raw["id"]),
            "key": str(raw["key"]),
            "size_in_bytes": max(0, int(raw.get("size_in_bytes") or 0)),
            "last_accessed_at": str(raw.get("last_accessed_at") or ""),
            "created_at": str(raw.get("created_at") or ""),
            "ref": str(raw.get("ref") or ""),
        }
        entry["namespace"] = classify_cache_key(entry["key"])
        grouped.setdefault(entry["namespace"], []).append(entry)

    before_by_ns = {
        ns: sum(item["size_in_bytes"] for item in items)
        for ns, items in grouped.items()
    }
    total_before = sum(before_by_ns.values())

    evictions: list[dict[str, Any]] = []
    evicted_ids: set[int] = set()

    # Phase 1: Enforce per-namespace byte budgets via strict LRU.
    for ns, budget in budgets.items():
        entries = sorted(grouped.get(ns, []), key=_lru_sort_key)
        used = sum(item["size_in_bytes"] for item in entries)
        for item in entries:
            if used <= budget:
                break
            evictions.append({**item, "reason": f"namespace_budget:{ns}"})
            evicted_ids.add(item["id"])
            used -= item["size_in_bytes"]

    # Phase 2: Enforce global repository ceiling (8.5 GB) via priority + LRU.
    remaining_total = sum(
        item["size_in_bytes"]
        for items in grouped.values()
        for item in items
        if item["id"] not in evicted_ids
    )
    if remaining_total > global_ceiling:
        for ns in GLOBAL_EVICTION_ORDER:
            if remaining_total <= global_ceiling:
                break
            candidates = sorted(
                (item for item in grouped.get(ns, []) if item["id"] not in evicted_ids),
                key=_lru_sort_key,
            )
            for item in candidates:
                if remaining_total <= global_ceiling:
                    break
                evictions.append({**item, "reason": f"global_ceiling:{ns}"})
                evicted_ids.add(item["id"])
                remaining_total -= item["size_in_bytes"]

    after_by_ns = {
        ns: sum(
            item["size_in_bytes"]
            for item in items
            if item["id"] not in evicted_ids
        )
        for ns, items in grouped.items()
    }
    total_after = sum(after_by_ns.values())

    return {
        "schema": SCHEMA,
        "global_ceiling_bytes": global_ceiling,
        "namespace_budgets": budgets,
        "total_entries_before": len(caches),
        "total_bytes_before": total_before,
        "total_entries_after": len(caches) - len(evictions),
        "total_bytes_after": total_after,
        "evicted_bytes": total_before - total_after,
        "bytes_before_by_namespace": before_by_ns,
        "bytes_after_by_namespace": after_by_ns,
        "evictions": evictions,
    }


def list_repo_caches(repo: str) -> list[dict[str, Any]]:
    """Fetch all GitHub Actions caches for `repo` across all pages via `gh api`."""
    caches: list[dict[str, Any]] = []
    page = 1
    while True:
        proc = subprocess.run(
            [
                "gh",
                "api",
                f"repos/{repo}/actions/caches?per_page=100&page={page}",
            ],
            capture_output=True,
            text=True,
            check=True,
            timeout=60,
        )
        payload = json.loads(proc.stdout)
        batch = payload.get("actions_caches", [])
        if not batch:
            break
        caches.extend(batch)
        if len(batch) < 100:
            break
        page += 1
    return caches


def delete_repo_cache(repo: str, cache_id: int) -> str:
    """Delete one cache entry by ID; treat 404 (concurrent eviction) as already_gone."""
    proc = subprocess.run(
        [
            "gh",
            "api",
            "--method",
            "DELETE",
            f"repos/{repo}/actions/caches/{cache_id}",
        ],
        capture_output=True,
        text=True,
        timeout=60,
    )
    if proc.returncode == 0:
        return "deleted"
    combined = (proc.stdout + "\n" + proc.stderr).lower()
    if "404" in combined or "not found" in combined:
        return "already_gone"
    raise RuntimeError(
        f"failed to delete cache {cache_id} in {repo} (exit {proc.returncode}): {proc.stderr.strip()}"
    )


def format_summary(plan: dict[str, Any], *, dry_run: bool, results: list[dict[str, Any]]) -> str:
    """Render a Markdown summary table suitable for GITHUB_STEP_SUMMARY."""
    def fmt_mb(n: int) -> str:
        return f"{n / 1_000_000:.1f} MB"

    lines = [
        "### Repository Cache LRU GC",
        "",
        f"- Mode: `{'dry-run' if dry_run else 'apply'}`",
        f"- Global ceiling: `{fmt_mb(plan['global_ceiling_bytes'])}`",
        f"- Total before: `{fmt_mb(plan['total_bytes_before'])}` ({plan['total_entries_before']} entries)",
        f"- Total after: `{fmt_mb(plan['total_bytes_after'])}` ({plan['total_entries_after']} entries)",
        f"- Planned evictions: `{len(plan['evictions'])}` (`{fmt_mb(plan['evicted_bytes'])}`)",
        "",
        "| Namespace | Budget | Before | After |",
        "| --- | ---: | ---: | ---: |",
    ]
    for ns in ("trusted-release", "cargo-mirror", "pr-shared", "other"):
        budget = plan["namespace_budgets"].get(ns)
        budget_str = fmt_mb(budget) if budget is not None else "0.0 MB (overflow)"
        before_str = fmt_mb(plan["bytes_before_by_namespace"].get(ns, 0))
        after_str = fmt_mb(plan["bytes_after_by_namespace"].get(ns, 0))
        lines.append(f"| `{ns}` | {budget_str} | {before_str} | {after_str} |")
    if results:
        deleted = sum(1 for r in results if r["status"] == "deleted")
        gone = sum(1 for r in results if r["status"] == "already_gone")
        lines.extend(["", f"- Applied deletions: `{deleted}` deleted, `{gone}` already gone."])
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Enforce 8.5 GB repo-wide Actions cache LRU budgets.")
    parser.add_argument("--repo", default=os.environ.get("GH_REPO") or os.environ.get("GITHUB_REPOSITORY", ""),
                        help="GitHub owner/repo (defaults to GH_REPO or GITHUB_REPOSITORY)")
    parser.add_argument("--input-json", help="Offline cache list JSON fixture instead of calling gh api")
    parser.add_argument("--dry-run", action="store_true", help="Plan evictions without deleting caches")
    parser.add_argument("--output", help="Write JSON report to this path")
    parser.add_argument("--summary", default=os.environ.get("GITHUB_STEP_SUMMARY", ""),
                        help="Append Markdown summary to this file")
    args = parser.parse_args(argv)

    if args.input_json:
        raw = json.loads(Path(args.input_json).read_text(encoding="utf-8"))
        caches = raw["actions_caches"] if isinstance(raw, dict) else raw
    else:
        if not args.repo:
            parser.error("--repo (or GH_REPO / GITHUB_REPOSITORY) is required")
        caches = list_repo_caches(args.repo)

    plan = plan_evictions(caches)
    results: list[dict[str, Any]] = []
    if not args.dry_run and not args.input_json:
        for item in plan["evictions"]:
            status = delete_repo_cache(args.repo, item["id"])
            results.append({"id": item["id"], "key": item["key"], "status": status})

    report = {**plan, "dry_run": bool(args.dry_run or args.input_json), "results": results}
    encoded = json.dumps(report, indent=2, sort_keys=True) + "\n"
    if args.output:
        Path(args.output).parent.mkdir(parents=True, exist_ok=True)
        Path(args.output).write_text(encoded, encoding="utf-8")
    else:
        sys.stdout.write(encoded)

    if args.summary:
        with open(args.summary, "a", encoding="utf-8") as handle:
            handle.write(format_summary(plan, dry_run=report["dry_run"], results=results))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
