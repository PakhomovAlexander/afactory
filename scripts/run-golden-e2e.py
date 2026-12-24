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
"""

from __future__ import annotations

import argparse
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
        "af_version": run_cmd([af_bin, "--version"], suite_dir)["stdout"].strip(),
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


def resolve_af_bin(explicit: str | None) -> str:
    """Resolve the af binary under test portably without machine-specific paths."""
    if explicit:
        candidate = Path(explicit).expanduser()
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate.resolve())
        found = shutil.which(explicit)
        if found:
            return str(Path(found).resolve())
        raise SystemExit(f"error: --af-bin not found or not executable: {explicit}")

    repo_root = Path(__file__).resolve().parent.parent
    for rel in ("target/debug/af", "target/release/af"):
        candidate = repo_root / rel
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate.resolve())
    found = shutil.which("af")
    if found:
        return str(Path(found).resolve())
    raise SystemExit(
        "error: no af binary found (checked target/debug/af, target/release/af, and PATH); "
        "build af or pass --af-bin <path>"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="AFL Golden E2E Test Harness")
    parser.add_argument(
        "--af-bin",
        default=None,
        help="Path to the af binary under test (defaults to target/debug/af, target/release/af, or af on PATH)",
    )
    parser.add_argument(
        "--suite-dir",
        default=str(Path(__file__).resolve().parent.parent / "examples" / "golden-e2e"),
        help="Directory containing golden .afl and .afl.sim.json files",
    )
    parser.add_argument(
        "--mode",
        choices=["offline", "live-admission-probe"],
        default="offline",
    )
    parser.add_argument("--seeds", type=int, default=100, help="Inclusive seed count for --faults")
    parser.add_argument("--out", help="Optional path to write JSON report")
    args = parser.parse_args()

    af_bin = resolve_af_bin(args.af_bin)
    suite_dir = Path(args.suite_dir).resolve()
    if args.mode == "offline":
        result = run_offline(af_bin, suite_dir, args.seeds)
    else:
        result = run_live_admission_probe(af_bin, suite_dir)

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
    else:
        probes = result.get("probes", [])
        ok = bool(probes) and all(p.get("exit_code") == 0 for p in probes)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
