#!/usr/bin/env python3
"""Unit and contract tests for scripts/ci-cache-gc.py, cache-gc.yml, and sccache-cache/action.yml (Blocker B5)."""
from __future__ import annotations

import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True


def _strip_yaml_comment(text: str) -> str:
    in_single = False
    in_double = False
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if in_single:
            if ch == "'":
                if i + 1 < n and text[i + 1] == "'":
                    i += 2
                    continue
                in_single = False
        elif in_double:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_double = False
        else:
            if ch == "'":
                in_single = True
            elif ch == '"':
                in_double = True
            elif ch == "#" and (i == 0 or text[i - 1] in (" ", "\t")):
                return text[:i].rstrip()
        i += 1
    return text.rstrip()


def _split_yaml_mapping(text: str) -> tuple[str, str] | None:
    in_single = False
    in_double = False
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if in_single:
            if ch == "'":
                if i + 1 < n and text[i + 1] == "'":
                    i += 2
                    continue
                in_single = False
        elif in_double:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_double = False
        else:
            if ch == "'":
                in_single = True
            elif ch == '"':
                in_double = True
            elif ch == ":" and (i + 1 == n or text[i + 1] in (" ", "\t")):
                return text[:i].strip(), text[i + 1 :].strip()
        i += 1
    return None


def _parse_yaml_scalar(raw: str):
    val = _strip_yaml_comment(raw).strip()
    if not val:
        return None
    if len(val) >= 2 and val[0] == "'" and val[-1] == "'":
        return val[1:-1].replace("''", "'")
    if len(val) >= 2 and val[0] == '"' and val[-1] == '"':
        inner = val[1:-1]
        return (
            inner.replace(r"\n", "\n")
            .replace(r"\t", "\t")
            .replace(r"\"", '"')
            .replace(r"\\", "\\")
        )
    if val.startswith("[") and val.endswith("]"):
        inner = val[1:-1].strip()
        if not inner:
            return []
        items = []
        buf: list[str] = []
        in_single = False
        in_double = False
        i = 0
        while i < len(inner):
            ch = inner[i]
            if in_single:
                buf.append(ch)
                if ch == "'":
                    if i + 1 < len(inner) and inner[i + 1] == "'":
                        buf.append(inner[i + 1])
                        i += 2
                        continue
                    in_single = False
            elif in_double:
                buf.append(ch)
                if ch == "\\" and i + 1 < len(inner):
                    buf.append(inner[i + 1])
                    i += 2
                    continue
                if ch == '"':
                    in_double = False
            else:
                if ch == "'":
                    in_single = True
                    buf.append(ch)
                elif ch == '"':
                    in_double = True
                    buf.append(ch)
                elif ch == ",":
                    items.append(_parse_yaml_scalar("".join(buf)))
                    buf = []
                else:
                    buf.append(ch)
            i += 1
        if buf:
            items.append(_parse_yaml_scalar("".join(buf)))
        return items
    if val in ("true", "True"):
        return True
    if val in ("false", "False"):
        return False
    if val in ("null", "Null", "NULL", "~"):
        return None
    if re.fullmatch(r"-?[0-9]+", val):
        return int(val)
    return val


def _load_yaml_subset(text: str):
    """Stdlib-only YAML subset loader sufficient for GitHub Actions workflows/actions."""
    lines = text.splitlines()
    n = len(lines)

    def next_nonempty(idx: int) -> int:
        while idx < n:
            stripped = lines[idx].strip()
            if stripped and not stripped.startswith("#"):
                return idx
            idx += 1
        return n

    def indent_of(line: str) -> int:
        return len(line) - len(line.lstrip(" "))

    def parse_block_scalar(idx: int, parent_indent: int, style: str, chomp: str) -> tuple[str, int]:
        raw_lines: list[str] = []
        block_indent: int | None = None
        while idx < n:
            line = lines[idx]
            if not line.strip():
                raw_lines.append("")
                idx += 1
                continue
            ind = indent_of(line)
            if ind <= parent_indent:
                break
            if block_indent is None:
                block_indent = ind
            raw_lines.append(line[block_indent:] if len(line) >= block_indent else line.lstrip(" "))
            idx += 1
        trailing_blanks = 0
        while raw_lines and raw_lines[-1] == "":
            raw_lines.pop()
            trailing_blanks += 1
        if style == ">":
            folded: list[str] = []
            for part in raw_lines:
                if part == "":
                    folded.append("\n")
                elif folded and folded[-1] != "\n":
                    folded[-1] = folded[-1] + " " + part
                else:
                    folded.append(part)
            body = "".join(folded)
        else:
            body = "\n".join(raw_lines)
        if not body and chomp != "+":
            return "", idx
        if chomp == "-":
            return body, idx
        if chomp == "+":
            return body + "\n" * (1 + trailing_blanks if body else trailing_blanks), idx
        return body + "\n", idx

    def parse_value(val_str: str, idx: int, key_indent: int):
        clean = _strip_yaml_comment(val_str).strip()
        m = re.fullmatch(r"([|>])([-+]?)", clean)
        if m:
            return parse_block_scalar(idx, key_indent, m.group(1), m.group(2))
        if clean:
            return _parse_yaml_scalar(clean), idx
        nxt = next_nonempty(idx)
        if nxt >= n:
            return None, nxt
        nxt_ind = indent_of(lines[nxt])
        if nxt_ind > key_indent:
            return parse_node(nxt, nxt_ind)
        if nxt_ind == key_indent and (lines[nxt][nxt_ind:] == "-" or lines[nxt][nxt_ind:].startswith("- ")):
            return parse_sequence(nxt, nxt_ind)
        return None, idx

    def parse_sequence(idx: int, seq_indent: int):
        result = []
        while True:
            idx = next_nonempty(idx)
            if idx >= n:
                break
            line = lines[idx]
            ind = indent_of(line)
            if ind != seq_indent:
                break
            content = line[ind:]
            if content == "-":
                idx += 1
                nxt = next_nonempty(idx)
                if nxt < n and indent_of(lines[nxt]) > seq_indent:
                    val, idx = parse_node(nxt, indent_of(lines[nxt]))
                    result.append(val)
                else:
                    result.append(None)
                continue
            if not content.startswith("- "):
                break
            rest = content[2:]
            entry_indent = seq_indent + 2
            pair = _split_yaml_mapping(rest)
            if pair is not None:
                k_raw, v_raw = pair
                key = str(_parse_yaml_scalar(k_raw))
                val, idx = parse_value(v_raw, idx + 1, entry_indent)
                item = {key: val}
                nxt = next_nonempty(idx)
                if nxt < n and indent_of(lines[nxt]) == entry_indent:
                    extra, idx = parse_mapping(nxt, entry_indent)
                    item.update(extra)
                result.append(item)
            else:
                val, idx = parse_value(rest, idx + 1, entry_indent)
                result.append(val)
        return result, idx

    def parse_mapping(idx: int, map_indent: int):
        result = {}
        while True:
            idx = next_nonempty(idx)
            if idx >= n:
                break
            line = lines[idx]
            ind = indent_of(line)
            if ind != map_indent:
                break
            content = line[ind:]
            if content == "-" or content.startswith("- "):
                break
            pair = _split_yaml_mapping(content)
            if pair is None:
                raise ValueError(f"Unsupported YAML line {idx + 1}: {line!r}")
            k_raw, v_raw = pair
            key = str(_parse_yaml_scalar(k_raw))
            val, idx = parse_value(v_raw, idx + 1, map_indent)
            result[key] = val
        return result, idx

    def parse_node(idx: int, node_indent: int):
        content = lines[idx][node_indent:]
        if content == "-" or content.startswith("- "):
            return parse_sequence(idx, node_indent)
        return parse_mapping(idx, node_indent)

    start = next_nonempty(0)
    if start >= n:
        return {}
    doc, _ = parse_node(start, indent_of(lines[start]))
    return doc

ROOT = Path(__file__).resolve().parents[1]
GC_SCRIPT = ROOT / "scripts" / "ci-cache-gc.py"
GC_WORKFLOW = ROOT / ".github" / "workflows" / "cache-gc.yml"
SCCACHE_ACTION = ROOT / ".github" / "actions" / "sccache-cache" / "action.yml"
PIN_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$")


def _load_gc_module():
    spec = importlib.util.spec_from_file_location("ci_cache_gc", GC_SCRIPT)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class CacheGcPlanTest(unittest.TestCase):
    def setUp(self) -> None:
        self.gc = _load_gc_module()

    def test_classify_cache_key_namespaces(self) -> None:
        self.assertEqual(
            self.gc.classify_cache_key("sccache-v3-Linux-X64-trusted-release-dev-1.88.0-default-base-abc-2026-w52"),
            "trusted-release",
        )
        self.assertEqual(
            self.gc.classify_cache_key("sccache-v3-Linux-X64-pr-shared-dev-1.88.0-default-base-abc-2026-w52"),
            "pr-shared",
        )
        self.assertEqual(
            self.gc.classify_cache_key("sccache-v3-macOS-ARM64-untrusted-pr-dev-1.88.0-default-base-abc-2026-w52"),
            "pr-shared",
        )
        self.assertEqual(
            self.gc.classify_cache_key("sccache-v2-Linux-X64-base-old"),
            "pr-shared",
        )
        self.assertEqual(
            self.gc.classify_cache_key("cargo-mirror-v1-Linux-X64-abc-def-ghi"),
            "cargo-mirror",
        )
        self.assertEqual(
            self.gc.classify_cache_key("cargo-registry-v3-Linux-X64-default-abc"),
            "pr-shared",
        )
        self.assertEqual(
            self.gc.classify_cache_key("unknown-misc-cache-key"),
            "other",
        )

    def test_cargo_registry_fallback_churn_never_evicts_signed_cargo_mirror(self) -> None:
        gb = self.gc.GB
        caches = [
            {
                "id": 20,
                "key": "cargo-mirror-v1-Linux-X64-signed",
                "size_in_bytes": int(1.8 * gb),
                "last_accessed_at": "2026-12-01T00:00:00Z",
            },
            {
                "id": 21,
                "key": "cargo-registry-v3-Linux-X64-default-old",
                "size_in_bytes": int(1.5 * gb),
                "last_accessed_at": "2026-12-10T00:00:00Z",
            },
            {
                "id": 22,
                "key": "cargo-registry-v3-Linux-X64-default-new",
                "size_in_bytes": int(1.0 * gb),
                "last_accessed_at": "2026-12-20T00:00:00Z",
            },
        ]
        plan = self.gc.plan_evictions(caches)
        self.assertEqual([e["id"] for e in plan["evictions"]], [21])
        self.assertEqual(plan["evictions"][0]["reason"], "namespace_budget:pr-shared")
        self.assertEqual(plan["bytes_after_by_namespace"]["cargo-mirror"], int(1.8 * gb))

    def test_per_namespace_lru_evicts_oldest_accessed_first(self) -> None:
        gb = self.gc.GB
        caches = [
            # trusted-release: 3 * 2.0 GB = 6.0 GB > 4.5 GB -> must evict oldest (id=1)
            {
                "id": 1,
                "key": "sccache-v3-Linux-X64-trusted-release-dev-1.88.0-default-base-h1-2026-w50",
                "size_in_bytes": int(2.0 * gb),
                "last_accessed_at": "2026-12-01T00:00:00Z",
                "created_at": "2026-12-01T00:00:00Z",
            },
            {
                "id": 2,
                "key": "sccache-v3-Linux-X64-trusted-release-dev-1.88.0-default-base-h2-2026-w51",
                "size_in_bytes": int(2.0 * gb),
                "last_accessed_at": "2026-12-15T00:00:00Z",
                "created_at": "2026-12-10T00:00:00Z",
            },
            {
                "id": 3,
                "key": "sccache-v3-Linux-X64-trusted-release-dev-1.88.0-default-base-h3-2026-w52",
                "size_in_bytes": int(2.0 * gb),
                "last_accessed_at": "2026-12-20T00:00:00Z",
                "created_at": "2026-12-19T00:00:00Z",
            },
            # cargo-mirror: 1.5 + 1.0 = 2.5 GB > 2.0 GB -> evict oldest (id=4)
            {
                "id": 4,
                "key": "cargo-mirror-v1-Linux-X64-old",
                "size_in_bytes": int(1.5 * gb),
                "last_accessed_at": "2026-12-02T00:00:00Z",
                "created_at": "2026-12-02T00:00:00Z",
            },
            {
                "id": 5,
                "key": "cargo-mirror-v1-Linux-X64-new",
                "size_in_bytes": int(1.0 * gb),
                "last_accessed_at": "2026-12-21T00:00:00Z",
                "created_at": "2026-12-21T00:00:00Z",
            },
            # pr-shared: 1.5 + 1.0 = 2.5 GB > 2.0 GB -> evict oldest (id=6)
            {
                "id": 6,
                "key": "sccache-v3-Linux-X64-pr-shared-dev-1.88.0-default-base-old-2026-w50",
                "size_in_bytes": int(1.5 * gb),
                "last_accessed_at": "2026-12-03T00:00:00Z",
                "created_at": "2026-12-03T00:00:00Z",
            },
            {
                "id": 7,
                "key": "sccache-v3-Linux-X64-pr-shared-dev-1.88.0-default-base-new-2026-w52",
                "size_in_bytes": int(1.0 * gb),
                "last_accessed_at": "2026-12-22T00:00:00Z",
                "created_at": "2026-12-22T00:00:00Z",
            },
        ]
        plan = self.gc.plan_evictions(caches)
        self.assertEqual([e["id"] for e in plan["evictions"]], [1, 4, 6])
        self.assertEqual(plan["bytes_after_by_namespace"]["trusted-release"], int(4.0 * gb))
        self.assertEqual(plan["bytes_after_by_namespace"]["cargo-mirror"], int(1.0 * gb))
        self.assertEqual(plan["bytes_after_by_namespace"]["pr-shared"], int(1.0 * gb))
        self.assertLessEqual(plan["total_bytes_after"], self.gc.GLOBAL_CEILING_BYTES)

    def test_global_ceiling_evicts_other_before_active_namespaces(self) -> None:
        gb = self.gc.GB
        caches = [
            # Active namespaces at exact budgets (4.5 + 2.0 + 2.0 = 8.5 GB)
            {
                "id": 10,
                "key": "sccache-v3-Linux-X64-trusted-release-dev-1.88.0-default-base-h1-2026-w52",
                "size_in_bytes": int(4.5 * gb),
                "last_accessed_at": "2026-12-20T00:00:00Z",
            },
            {
                "id": 11,
                "key": "cargo-mirror-v1-Linux-X64-h1",
                "size_in_bytes": int(2.0 * gb),
                "last_accessed_at": "2026-12-20T00:00:00Z",
            },
            {
                "id": 12,
                "key": "sccache-v3-Linux-X64-pr-shared-dev-1.88.0-default-base-h1-2026-w52",
                "size_in_bytes": int(2.0 * gb),
                "last_accessed_at": "2026-12-20T00:00:00Z",
            },
            # Unclassified entry pushes total to 9.5 GB > 8.5 GB ceiling
            {
                "id": 13,
                "key": "stray-node-cache",
                "size_in_bytes": int(1.0 * gb),
                "last_accessed_at": "2026-12-23T00:00:00Z",
            },
        ]
        plan = self.gc.plan_evictions(caches)
        self.assertEqual([e["id"] for e in plan["evictions"]], [13])
        self.assertEqual(plan["evictions"][0]["reason"], "global_ceiling:other")
        self.assertEqual(plan["total_bytes_after"], int(8.5 * gb))

    def test_cli_offline_fixture_writes_report_and_summary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp)
            inp = p / "caches.json"
            out = p / "report.json"
            summary = p / "summary.md"
            inp.write_text(
                json.dumps(
                    {
                        "actions_caches": [
                            {
                                "id": 100,
                                "key": "sccache-v2-Linux-X64-legacy-1",
                                "size_in_bytes": 1_500_000_000,
                                "last_accessed_at": "2026-12-01T00:00:00Z",
                            },
                            {
                                "id": 101,
                                "key": "sccache-v3-Linux-X64-pr-shared-dev-1.88.0-default-base-h-2026-w52",
                                "size_in_bytes": 1_000_000_000,
                                "last_accessed_at": "2026-12-22T00:00:00Z",
                            },
                        ]
                    }
                ),
                encoding="utf-8",
            )
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    str(GC_SCRIPT),
                    "--input-json",
                    str(inp),
                    "--output",
                    str(out),
                    "--summary",
                    str(summary),
                ],
                capture_output=True,
                text=True,
                check=True,
                timeout=30,
            )
            self.assertEqual(proc.returncode, 0)
            report = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(report["schema"], "af.ci-cache-gc/1")
            self.assertEqual([e["id"] for e in report["evictions"]], [100])
            self.assertIn("Repository Cache LRU GC", summary.read_text(encoding="utf-8"))


class CacheWorkflowAndSccacheActionContractTest(unittest.TestCase):
    def test_cache_gc_workflow_is_pinned_and_scoped(self) -> None:
        text = GC_WORKFLOW.read_text(encoding="utf-8")
        doc = _load_yaml_subset(text)
        on_block = doc.get(True) or doc.get("on")
        self.assertIn("schedule", on_block)
        self.assertIn("workflow_run", on_block)
        self.assertIn("workflow_dispatch", on_block)
        wf_runs = on_block["workflow_run"]["workflows"]
        self.assertIn("Release", wf_runs)
        self.assertIn("Cargo offline mirror warm", wf_runs)
        self.assertNotIn("CI", wf_runs, "CI runs only on PRs and never has head_branch == main")
        self.assertEqual(doc["jobs"]["gc"]["permissions"]["actions"], "write")
        self.assertIn("head_repository.full_name == github.repository", doc["jobs"]["gc"]["if"])
        for line in text.splitlines():
            m = re.match(r"^\s*(?:- )?uses:\s*(\S+)", line)
            if m and not m.group(1).startswith("./"):
                self.assertRegex(m.group(1), PIN_RE)
        self.assertIn("persist-credentials: false", text)

    def test_validate_and_release_workflows_wire_independent_rollback_switches(self) -> None:
        validate_text = (ROOT / ".github" / "workflows" / "validate.yml").read_text(encoding="utf-8")
        release_text = (ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        for name, text in (("validate.yml", validate_text), ("release.yml", release_text)):
            with self.subTest(workflow=name):
                self.assertIn("AF_ENABLE_SCCACHE: ${{ vars.AF_ENABLE_SCCACHE || 'true' }}", text)
                self.assertIn("AF_ENABLE_OFFLINE_MIRROR: ${{ vars.AF_ENABLE_OFFLINE_MIRROR || 'true' }}", text)
                self.assertIn("./.github/actions/sccache-cache", text)
                self.assertIn("./.github/actions/cargo-cache", text)
                self.assertIn("if: env.AF_ENABLE_SCCACHE != 'false'", text)
        self.assertIn('if [ "${AF_ENABLE_SCCACHE:-true}" = "false" ]; then', validate_text)

    def test_sccache_action_has_trust_scoped_rolling_keys_and_save_on_failure(self) -> None:
        text = SCCACHE_ACTION.read_text(encoding="utf-8")
        doc = _load_yaml_subset(text)
        steps = doc["runs"]["steps"]
        scope_step = next(s for s in steps if s.get("id") == "scope")
        restore = next(s for s in steps if s.get("id") == "restore")

        # Scope resolution must also run when mode == save after a failed test step.
        self.assertIn("always() && !cancelled() && inputs.mode == 'save'", scope_step.get("if", ""))

        # Restore step consumes the validated rolling keys computed by scope (no per-SHA/run_id churn).
        self.assertEqual(restore["with"]["key"], "${{ steps.scope.outputs.primary_key }}")
        self.assertEqual(restore["with"]["restore-keys"], "${{ steps.scope.outputs.restore_keys }}")
        for forbidden in ("github.sha", "github.run_id", "github.run_attempt"):
            self.assertNotIn(forbidden, text)

        # All external actions remain SHA-pinned.
        for line in text.splitlines():
            m = re.match(r"^\s*(?:- )?uses:\s*(\S+)", line)
            if m and not m.group(1).startswith("./"):
                self.assertRegex(m.group(1), PIN_RE)

    def test_sccache_action_scope_and_save_guard_shell_logic(self) -> None:
        doc = _load_yaml_subset(SCCACHE_ACTION.read_text(encoding="utf-8"))
        steps = doc["runs"]["steps"]
        scope_script = next(s for s in steps if s.get("id") == "scope")["run"]
        save_script = next(s for s in steps if s.get("id") == "prepare-save")["run"]

        def parse_github_output(raw: str) -> dict[str, str]:
            parsed: dict[str, str] = {}
            lines = raw.splitlines()
            i = 0
            while i < len(lines):
                line = lines[i]
                if "<<" in line:
                    key, delim = line.split("<<", 1)
                    buf = []
                    i += 1
                    while i < len(lines) and lines[i] != delim:
                        buf.append(lines[i])
                        i += 1
                    parsed[key] = "\n".join(buf)
                elif "=" in line:
                    k, v = line.split("=", 1)
                    parsed[k] = v
                i += 1
            return parsed

        def run_scope(extra_env: dict[str, str]) -> tuple[subprocess.CompletedProcess[str], dict[str, str]]:
            with tempfile.TemporaryDirectory() as tmp:
                gh_out = Path(tmp) / "gh_output"
                gh_out.write_text("", encoding="utf-8")
                env = {
                    **os.environ,
                    "GITHUB_OUTPUT": str(gh_out),
                    "INPUT_TRUST_SCOPE": "",
                    "INPUT_ENABLE_SCCACHE": "",
                    "INPUT_PROFILE": "dev",
                    "INPUT_SCOPE": "base",
                    "INPUT_RUSTC_VERSION": "1.88.0",
                    "INPUT_FLAGS_HASH": "default",
                    "INPUT_EPOCH": "2026-w52",
                    "INPUT_ALLOW_SAVE": "",
                    "EVENT_NAME": "pull_request",
                    "GITHUB_REF_NAME_VAL": "refs/pull/123/merge",
                    "RUNNER_OS_VAL": "Linux",
                    "RUNNER_ARCH_VAL": "X64",
                    "LOCK_HASH": "lockhash123",
                    "AF_ENABLE_SCCACHE_VAL": "true",
                    **extra_env,
                }
                proc = subprocess.run(["bash", "-c", scope_script], cwd=ROOT, env=env, capture_output=True, text=True, timeout=15)
                return proc, parse_github_output(gh_out.read_text(encoding="utf-8"))

        # 1. Trusted main push defaults to trusted-release with can_save=true and
        # strictly isolates restore_keys to trusted-release (never reads PR caches).
        proc, main_out = run_scope({"EVENT_NAME": "push", "GITHUB_REF_NAME_VAL": "refs/heads/main"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(main_out["trust_scope"], "trusted-release")
        self.assertEqual(main_out["can_save"], "true")
        self.assertEqual(
            main_out["primary_key"],
            "sccache-v3-Linux-X64-trusted-release-dev-1.88.0-default-base-lockhash123-2026-w52",
        )
        main_restore_keys = main_out["restore_keys"].splitlines()
        self.assertTrue(main_restore_keys)
        for prefix in main_restore_keys:
            self.assertTrue(prefix.startswith("sccache-v3-Linux-X64-trusted-release-"))
            self.assertNotIn("untrusted-pr", prefix)
            self.assertNotIn("pr-shared", prefix)

        # 2. PR defaults to untrusted-pr, read-only (can_save=false), and restores
        # main's warm trusted-release cache read-only via restore_keys!
        proc, pr_out = run_scope({})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(pr_out["trust_scope"], "untrusted-pr")
        self.assertEqual(pr_out["can_save"], "false")
        self.assertTrue(pr_out["primary_key"].startswith("sccache-v3-Linux-X64-untrusted-pr-"))
        pr_restore_keys = pr_out["restore_keys"].splitlines()
        self.assertIn(
            main_out["primary_key"],
            pr_restore_keys,
            "PR restore_keys must include main's exact warm trusted-release key for read-only cache hits",
        )

        # 3. PR requesting trusted-release MUST fail closed.
        proc, _ = run_scope({"INPUT_TRUST_SCOPE": "trusted-release"})
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Refusing trusted-release", proc.stderr)

        # 4. PR opting into branch-local save writes only to untrusted-pr, never trusted-release.
        proc, pr_save_out = run_scope({"INPUT_ALLOW_SAVE": "true"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(pr_save_out["trust_scope"], "untrusted-pr")
        self.assertEqual(pr_save_out["can_save"], "true")
        self.assertTrue(pr_save_out["primary_key"].startswith("sccache-v3-Linux-X64-untrusted-pr-"))

        # 5. Rollback switch AF_ENABLE_SCCACHE=false disables cache & saving.
        proc, out = run_scope({
            "EVENT_NAME": "push",
            "GITHUB_REF_NAME_VAL": "refs/heads/main",
            "AF_ENABLE_SCCACHE_VAL": "false",
        })
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(out["enabled"], "false")
        self.assertEqual(out["can_save"], "false")

        # 6. Save step rejects cross-scope key mismatch and skips when circuit is open.
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp)
            gh_out = p / "gh_output"
            gh_out.write_text("", encoding="utf-8")
            base_env = {
                **os.environ,
                "GITHUB_OUTPUT": str(gh_out),
                "RUNNER_TEMP": str(p),
                "PRIMARY_KEY": "sccache-v3-Linux-X64-trusted-release-dev-1.88.0-default-base-h-2026-w52",
                "MATCHED_KEY": "",
                "SCCACHE_ENABLED": "true",
                "CAN_SAVE": "true",
                "TRUST_SCOPE": "untrusted-pr",
                "RUNNER_OS_VAL": "Linux",
                "RUNNER_ARCH_VAL": "X64",
            }
            cross = subprocess.run(["bash", "-c", save_script], env=base_env, capture_output=True, text=True, timeout=15)
            self.assertNotEqual(cross.returncode, 0)
            self.assertIn("Refusing cross-scope sccache save", cross.stderr)

            # Open circuit marker suppresses save cleanly.
            (p / "sccache-circuit-open").write_text("open\n", encoding="utf-8")
            gh_out.write_text("", encoding="utf-8")
            open_env = {**base_env, "TRUST_SCOPE": "trusted-release"}
            opened = subprocess.run(["bash", "-c", save_script], env=open_env, capture_output=True, text=True, timeout=15)
            self.assertEqual(opened.returncode, 0, opened.stderr)
            self.assertIn("has_cache=false", gh_out.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
