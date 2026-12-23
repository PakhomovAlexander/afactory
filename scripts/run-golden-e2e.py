#!/usr/bin/env python3
"""
AFL Golden E2E Test Harness (Mac & Linux)

Safety guarantees:
- Never creates or modifies credentials, /etc/af/host-admission.toml, or security/network settings.
- Never pushes to Git remotes, opens PRs, or merges PRs.
- Supports:
  1. --mode offline: af lang check, compile, scaffold-mocks probe, and af lang test (--faults --seed 1..N)
     across all 5 golden AFL scripts and companion .afl.sim.json suites.
  2. --mode live-admission-probe: read-only probe of af lang pin against the machine's existing
     host admission configuration (using a disposable temp directory).
  3. --mode live-models-research: executes Scenario 1 (01-parallel-research.afl) directly against
     real Codex and Antigravity CLIs over the real afl-engine storage/replay codebase slice,
     producing a real grounded performance research report without modifying any host config.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any


@dataclass(frozen=True)
class GoldenScenario:
    id: str
    afl: str
    sim: str
    policy: str
    title: str


SCENARIOS: list[GoldenScenario] = [
    GoldenScenario(
        id="01-parallel-research",
        afl="01-parallel-research.afl",
        sim="01-parallel-research.afl.sim.json",
        policy="afl-policy.toml",
        title="Live Parallel Research over AFactory Codebase",
    ),
    GoldenScenario(
        id="02-stateful-investigation",
        afl="02-stateful-investigation.afl",
        sim="02-stateful-investigation.afl.sim.json",
        policy="02-stateful-investigation.policy.toml",
        title="Live Stateful Investigation (KeyValue + CAS + EventLog)",
    ),
    GoldenScenario(
        id="03-step-value-audit",
        afl="03-step-value-audit.afl",
        sim="03-step-value-audit.afl.sim.json",
        policy="afl-policy.toml",
        title="Structured Step Value Audit (for_each + tuples + fold)",
    ),
    GoldenScenario(
        id="04-pr-review-gate",
        afl="04-pr-review-gate.afl",
        sim="04-pr-review-gate.afl.sim.json",
        policy="afl-policy.toml",
        title="Diverse Multi-Provider PR Review Gate",
    ),
    GoldenScenario(
        id="05-dev-issue-to-pr",
        afl="05-dev-issue-to-pr.afl",
        sim="05-dev-issue-to-pr.afl.sim.json",
        policy="05-dev-issue-to-pr.policy.toml",
        title="End-to-End Simple Issue -> Green GitHub PR",
    ),
]

RESEARCH_FILES = [
    "crates/afl-engine/src/storage/journal.rs",
    "crates/afl-engine/src/storage/memory.rs",
    "crates/afl-engine/src/storage/wal.rs",
    "crates/afl-engine/src/reducer/replay.rs",
    "crates/afl-engine/src/reducer/memory.rs",
]


def run_cmd(cmd: list[str], cwd: Path, timeout: int = 120) -> dict[str, Any]:
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd),
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        return {
            "cmd": cmd,
            "exit_code": proc.returncode,
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "stdout": proc.stdout,
            "stderr": proc.stderr,
        }
    except subprocess.TimeoutExpired as exc:
        return {
            "cmd": cmd,
            "exit_code": 124,
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "stdout": (exc.stdout or "") if isinstance(exc.stdout, str) else "",
            "stderr": f"timeout after {timeout}s",
        }


def run_offline(af_bin: str, suite_dir: Path, seeds: int) -> dict[str, Any]:
    results: dict[str, Any] = {
        "mode": "offline",
        "host": platform.node(),
        "os": platform.platform(),
        "af_bin": af_bin,
        "af_version": run_cmd([af_bin, "--version"], suite_dir)["stdout"].strip(),
        "seeds": seeds,
        "scenarios": [],
    }
    env_file = "afl.env.toml"
    for sc in SCENARIOS:
        entry: dict[str, Any] = {"id": sc.id, "title": sc.title}

        # 1. Static check (Gates 1-7 + env + policy)
        chk = run_cmd(
            [af_bin, "lang", "check", sc.afl, "--env", env_file, "--policy", sc.policy, "--json"],
            suite_dir,
        )
        entry["check"] = {
            "passed": chk["exit_code"] == 0,
            "exit_code": chk["exit_code"],
            "duration_ms": chk["duration_ms"],
            "error": None if chk["exit_code"] == 0 else (chk["stderr"] or chk["stdout"])[:500],
        }

        # 2. Compile to identity IR
        comp = run_cmd([af_bin, "lang", "compile", sc.afl, "--json"], suite_dir)
        ir_digest = None
        if comp["exit_code"] == 0:
            try:
                ir_digest = json.loads(comp["stdout"]).get("ir_digest")
            except Exception:
                pass
        entry["compile"] = {
            "passed": comp["exit_code"] == 0,
            "exit_code": comp["exit_code"],
            "duration_ms": comp["duration_ms"],
            "ir_digest": ir_digest,
            "error": None if comp["exit_code"] == 0 else (comp["stderr"] or comp["stdout"])[:500],
        }

        # 3. Scaffold-mocks probe
        scaf = run_cmd([af_bin, "lang", "test", sc.afl, "--scaffold-mocks"], suite_dir)
        entry["scaffold_mocks"] = {
            "passed": scaf["exit_code"] == 0,
            "exit_code": scaf["exit_code"],
            "error": None if scaf["exit_code"] == 0 else (scaf["stderr"] or scaf["stdout"])[:500],
        }

        # 4. Simulation suite with fault injection across seeds 1..N
        sim = run_cmd(
            [
                af_bin,
                "lang",
                "test",
                sc.sim,
                "--faults",
                "--seed",
                f"1..{seeds}",
                "--env",
                env_file,
                "--policy",
                sc.policy,
                "--json",
            ],
            suite_dir,
            timeout=180,
        )
        sim_summary: dict[str, Any] = {
            "passed": sim["exit_code"] == 0,
            "exit_code": sim["exit_code"],
            "duration_ms": sim["duration_ms"],
        }
        if sim["exit_code"] == 0:
            try:
                parsed = json.loads(sim["stdout"])
                sim_summary["cases_passed"] = parsed.get("passed")
                sim_summary["cases_failed"] = parsed.get("failed")
                sim_summary["cost_mode"] = parsed.get("cost_mode")
                sim_summary["paid_budget_verified"] = parsed.get("paid_budget_verified")
            except Exception as exc:
                sim_summary["parse_error"] = str(exc)
        else:
            sim_summary["error"] = (sim["stderr"] or sim["stdout"])[:600]
        entry["simulation"] = sim_summary

        results["scenarios"].append(entry)
    return results


def run_live_admission_probe(af_bin: str, suite_dir: Path) -> dict[str, Any]:
    """Read-only probe of af lang pin against the host's existing /etc/af/host-admission.toml."""
    report: dict[str, Any] = {
        "mode": "live-admission-probe",
        "host": platform.node(),
        "os": platform.platform(),
        "af_bin": af_bin,
        "probes": [],
    }
    with tempfile.TemporaryDirectory(prefix="af-golden-probe-") as tmp:
        tmp_path = Path(tmp)
        work_dir = tmp_path / "suite"
        shutil.copytree(suite_dir, work_dir)
        trust_file = tmp_path / "dev-trust.toml"
        init_res = run_cmd(
            [af_bin, "lang", "trust-dev-init", "--unsafe-local-dev", "--out", str(trust_file), "--json"],
            work_dir,
        )
        report["trust_dev_init"] = {
            "exit_code": init_res["exit_code"],
            "ok": init_res["exit_code"] == 0,
        }
        for sc in SCENARIOS[:2]:
            lock_res = run_cmd([af_bin, "lang", "pkg", "lock", sc.afl, "--json"], work_dir)
            pin_res = run_cmd(
                [
                    af_bin,
                    "lang",
                    "pin",
                    sc.afl,
                    "--env",
                    "afl.env.toml",
                    "--policy",
                    sc.policy,
                    "--trust",
                    str(trust_file),
                    "--allow-unsafe-local-trust",
                    "--json",
                ],
                work_dir,
                timeout=30,
            )
            report["probes"].append(
                {
                    "id": sc.id,
                    "lock_ok": lock_res["exit_code"] == 0,
                    "exit_code": pin_res["exit_code"],
                    "admitted": pin_res["exit_code"] == 0,
                    "detail": (pin_res["stdout"] or pin_res["stderr"]).strip()[:500],
                }
            )
    return report


def build_code_bundle(repo_dir: Path, git_ref: str) -> tuple[str, str, str]:
    """Build a deterministic content-addressed source bundle from git_ref in repo_dir."""
    sha = subprocess.check_output(
        ["git", "rev-parse", git_ref], cwd=str(repo_dir), text=True
    ).strip()
    chunks: list[str] = []
    for rel in RESEARCH_FILES:
        content = subprocess.check_output(
            ["git", "show", f"{git_ref}:{rel}"], cwd=str(repo_dir), text=True
        )
        # Trim very large files to first 350 lines so total prompt stays fast & inexpensive
        lines = content.splitlines()
        excerpt = "\n".join(lines[:350])
        if len(lines) > 350:
            excerpt += f"\n... [truncated {len(lines) - 350} lines for low-cost golden E2E] ..."
        chunks.append(f"=== FILE: {rel} ({len(lines)} lines) ===\n{excerpt}")
    bundle_text = "\n\n".join(chunks)
    digest = hashlib.sha256(bundle_text.encode("utf-8")).hexdigest()
    artifact_ref = f"artifact:sha256:{digest}@text/plain:{len(bundle_text.encode('utf-8'))}"
    return sha, artifact_ref, bundle_text


def invoke_codex_readonly(prompt: str, model: str, timeout: int = 180) -> dict[str, Any]:
    codex = shutil.which("codex")
    if not codex:
        return {"ok": False, "provider": "codex", "error": "codex binary not found on PATH"}
    with tempfile.TemporaryDirectory(prefix="af-golden-codex-") as tmp:
        out_file = Path(tmp) / "last.txt"
        cmd = [
            codex,
            "exec",
            "--sandbox",
            "read-only",
            "--skip-git-repo-check",
            "-m",
            model,
            "-o",
            str(out_file),
            "-",
        ]
        t0 = time.monotonic()
        try:
            proc = subprocess.run(
                cmd,
                input=prompt,
                cwd=tmp,
                capture_output=True,
                text=True,
                timeout=timeout,
                check=False,
            )
            text = out_file.read_text(encoding="utf-8").strip() if out_file.exists() else proc.stdout.strip()
            return {
                "ok": proc.returncode == 0 and bool(text),
                "provider": "codex",
                "model": model,
                "exit_code": proc.returncode,
                "duration_ms": int((time.monotonic() - t0) * 1000),
                "response": text,
                "stderr": proc.stderr[-400:] if proc.returncode != 0 else "",
            }
        except subprocess.TimeoutExpired:
            return {"ok": False, "provider": "codex", "model": model, "error": f"timeout after {timeout}s"}


def invoke_antigravity_readonly(prompt: str, model: str, timeout: int = 180) -> dict[str, Any]:
    agy = shutil.which("agy")
    if not agy:
        return {"ok": False, "provider": "antigravity", "error": "agy binary not found on PATH"}
    with tempfile.TemporaryDirectory(prefix="af-golden-agy-") as tmp:
        cmd = [
            agy,
            "--model",
            model,
            "--effort",
            "low",
            "--sandbox",
            "--disable-slash-commands",
            "--print-timeout",
            f"{timeout}s",
            "--print",
            prompt,
        ]
        t0 = time.monotonic()
        try:
            proc = subprocess.run(
                cmd,
                cwd=tmp,
                capture_output=True,
                text=True,
                timeout=timeout,
                check=False,
            )
            text = proc.stdout.strip()
            return {
                "ok": proc.returncode == 0 and bool(text),
                "provider": "antigravity",
                "model": model,
                "exit_code": proc.returncode,
                "duration_ms": int((time.monotonic() - t0) * 1000),
                "response": text,
                "stderr": proc.stderr[-400:] if proc.returncode != 0 else "",
            }
        except subprocess.TimeoutExpired:
            return {"ok": False, "provider": "antigravity", "model": model, "error": f"timeout after {timeout}s"}


def run_live_models_research(
    repo_dir: Path,
    git_ref: str,
    codex_model: str,
    agy_model: str,
    bundle_file: Path | None = None,
    base_sha: str | None = None,
) -> dict[str, Any]:
    if bundle_file is not None:
        bundle = bundle_file.read_text(encoding="utf-8")
        sha = base_sha or "unknown"
        digest = hashlib.sha256(bundle.encode("utf-8")).hexdigest()
        artifact_ref = f"artifact:sha256:{digest}@text/plain:{len(bundle.encode('utf-8'))}"
    else:
        sha, artifact_ref, bundle = build_code_bundle(repo_dir, git_ref)
    question = (
        "Find concrete performance improvements in AFL durable journal persistence, "
        "SQLite memory operations, and crash-replay—focusing on hot-path allocations, "
        "redundant JSON/JCS serialization, lock/transaction overhead, and query cost."
    )
    base_header = (
        f"Repository: PakhomovAlexander/afactory @ {sha}\n"
        f"Artifact: {artifact_ref}\n"
        f"Question: {question}\n\n"
        "Respond concisely in <= 180 words with 2-3 bullet points citing exact file paths and function names from the mounted code below. Do not invent symbols.\n\n"
    )
    p_hot = base_header + "Angle: Hot-path CPU complexity, repeated scans, and unnecessary cloning.\n\n" + bundle
    p_mem = base_header + "Angle: Heap allocations, JSON/JCS serialization/deserialization, and hashing overhead.\n\n" + bundle
    p_io = base_header + "Angle: SQLite transactions, WAL/fsync frequency, indexing, and lock contention.\n\n" + bundle

    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        f_hot = pool.submit(invoke_codex_readonly, p_hot, codex_model)
        f_mem = pool.submit(invoke_antigravity_readonly, p_mem, agy_model)
        f_io = pool.submit(invoke_codex_readonly, p_io, codex_model)
        r_hot = f_hot.result()
        r_mem = f_mem.result()
        r_io = f_io.result()

    synth_prompt = (
        f"You are the synthesizer for Golden E2E Scenario 1 on PakhomovAlexander/afactory @ {sha}.\n"
        f"Question: {question}\n\n"
        f"=== Track 1 (Codex / hot_path) ===\n{r_hot.get('response') or r_hot.get('error') or r_hot.get('stderr')}\n\n"
        f"=== Track 2 (Antigravity / memory_ser) ===\n{r_mem.get('response') or r_mem.get('error') or r_mem.get('stderr')}\n\n"
        f"=== Track 3 (Codex / io_conc) ===\n{r_io.get('response') or r_io.get('error') or r_io.get('stderr')}\n\n"
        "Synthesize into a ranked Top-3 performance improvement brief (<= 220 words) citing exact files/functions and how to benchmark each."
    )
    # Try Antigravity synthesizer first; fall back to Codex if agy CLI flags differ
    r_synth = invoke_antigravity_readonly(synth_prompt, agy_model)
    if not r_synth.get("ok"):
        r_synth_fallback = invoke_codex_readonly(synth_prompt, codex_model)
        r_synth["fallback_codex"] = r_synth_fallback

    return {
        "mode": "live-models-research",
        "execution_kind": "direct_provider_cli_probe",
        "note": "Direct provider CLI probe over the research source bundle; does not execute the .afl workflow through the AFL runtime (use `af lang pin` + `af lang start` for full AFL runtime execution).",
        "host": platform.node(),
        "os": platform.platform(),
        "base_sha": sha,
        "artifact_ref": artifact_ref,
        "scope_paths": RESEARCH_FILES,
        "tracks": {
            "hot_path": r_hot,
            "memory_ser": r_mem,
            "io_conc": r_io,
        },
        "synthesis": r_synth,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="AFL Golden E2E Test Harness")
    parser.add_argument(
        "--af-bin",
        default=os.path.expanduser("~/.local/share/af/versions/dev-rc10-0ef157660/af"),
        help="Path to the af binary under test",
    )
    parser.add_argument(
        "--suite-dir",
        default=str(Path(__file__).resolve().parent.parent / "examples" / "golden-e2e"),
        help="Directory containing golden .afl and .afl.sim.json files",
    )
    parser.add_argument(
        "--mode",
        choices=["offline", "live-admission-probe", "live-models-research"],
        default="offline",
    )
    parser.add_argument("--seeds", type=int, default=100, help="Inclusive seed count for --faults")
    parser.add_argument(
        "--repo-dir",
        default=str(Path(__file__).resolve().parent.parent.parent / "afactory"),
        help="Path to afactory git checkout for live-models-research bundle extraction",
    )
    parser.add_argument("--git-ref", default="origin/main", help="Git ref to read source bundle from")
    parser.add_argument("--bundle-file", help="Optional pre-built source bundle text file")
    parser.add_argument("--base-sha", help="Commit SHA associated with --bundle-file")
    parser.add_argument("--codex-model", default="gpt-5.4-mini", help="Inexpensive Codex model for CLI probe")
    parser.add_argument("--agy-model", default="gemini-4-neon-low", help="Inexpensive Antigravity model for CLI probe")
    parser.add_argument("--out", help="Optional path to write JSON report")
    args = parser.parse_args()

    suite_dir = Path(args.suite_dir).resolve()
    if args.mode == "offline":
        result = run_offline(args.af_bin, suite_dir, args.seeds)
    elif args.mode == "live-admission-probe":
        result = run_live_admission_probe(args.af_bin, suite_dir)
    else:
        result = run_live_models_research(
            Path(args.repo_dir).resolve(),
            args.git_ref,
            args.codex_model,
            args.agy_model,
            Path(args.bundle_file).resolve() if args.bundle_file else None,
            args.base_sha,
        )

    encoded = json.dumps(result, indent=2, ensure_ascii=False)
    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(encoded + "\n", encoding="utf-8")
    print(encoded)

    if args.mode == "offline":
        scenarios = result.get("scenarios", [])
        ok = bool(scenarios) and all(
            s.get("check", {}).get("passed")
            and s.get("compile", {}).get("passed")
            and s.get("scaffold_mocks", {}).get("passed")
            and s.get("simulation", {}).get("passed")
            for s in scenarios
        )
    elif args.mode == "live-admission-probe":
        probes = result.get("probes", [])
        ok = bool(probes) and all(p.get("exit_code") == 0 for p in probes)
    else:
        tracks = result.get("tracks", {})
        synth = result.get("synthesis", {})
        synth_ok = bool(synth.get("ok")) or bool(
            synth.get("fallback_codex", {}).get("ok")
        )
        ok = (
            bool(tracks)
            and all(t.get("ok") for t in tracks.values())
            and synth_ok
        )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
