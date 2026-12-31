#!/usr/bin/env python3
"""Unit and contract tests for scripts/ci-rustc-wrapper.sh (Blocker B5)."""
from __future__ import annotations

import concurrent.futures
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
WRAPPER = ROOT / "scripts" / "ci-rustc-wrapper.sh"


def _write_exe(path: Path, body: str) -> Path:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


class CiRustcWrapperTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="af-rustc-wrapper-test-")
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)
        self.state_dir = self.tmp / "state"
        self.state_dir.mkdir()
        self.bin_dir = self.tmp / "bin"
        self.bin_dir.mkdir()
        self.sccache_log = self.tmp / "sccache.log"
        self.rustc_log = self.tmp / "rustc.log"
        self.event_log = self.tmp / "events.log"
        self.metrics_file = self.state_dir / "cache-metrics.json"

        self.fake_rustc = _write_exe(
            self.bin_dir / "fake-rustc",
            f"""#!/usr/bin/env bash
printf 'rustc %s\\n' "$*" >> "{self.rustc_log}"
printf 'rustc\\n' >> "{self.event_log}"
if [ -n "${{FAKE_RUSTC_STDERR:-}}" ]; then
  printf '%s\\n' "$FAKE_RUSTC_STDERR" >&2
fi
if [ -n "${{FAKE_RUSTC_STDOUT:-}}" ]; then
  printf '%s\\n' "$FAKE_RUSTC_STDOUT"
fi
exit "${{FAKE_RUSTC_EXIT:-0}}"
""",
        )

        self.fake_sccache = _write_exe(
            self.bin_dir / "fake-sccache",
            f"""#!/usr/bin/env bash
if [ "${{1:-}}" = "--stop-server" ]; then
  printf 'stop-server\\n' >> "{self.event_log}"
  exit 0
fi
printf 'sccache %s\\n' "$*" >> "{self.sccache_log}"
printf 'sccache\\n' >> "{self.event_log}"
mode="${{FAKE_SCCACHE_MODE:-ok}}"
case "$mode" in
  ok)
    exec "$@"
    ;;
  warn_ok)
    echo "warning: unused variable: x" >&2
    exec "$@"
    ;;
  slow_ok)
    sleep "${{FAKE_SLOW_SECS:-2}}"
    exec "$@"
    ;;
  infra_503)
    echo "sccache: error: HTTP status server error (503 Service Unavailable)" >&2
    exit 2
    ;;
  infra_timeout)
    echo "sccache: error: Failed to execute compile: request timed out" >&2
    exit 2
    ;;
  infra_connect)
    echo "sccache: error: Couldn't connect to server (Connection refused)" >&2
    exit 2
    ;;
  infra_daemon_crash)
    echo "sccache: error: Failed to send data to or receive data from server" >&2
    exit 2
    ;;
  infra_signal)
    kill -9 $$
    ;;
  hang)
    sleep 10
    exit 0
    ;;
  hang_ignore_term)
    trap '' TERM
    sleep 10
    exit 0
    ;;
  warning_then_infra_503)
    cat >&2 <<'EOF'
warning: unused variable: `x`
 --> src/lib.rs:4:9
  |
4 |     let x = 1;
  |         ^ help: if this is intentional, prefix it with an underscore: `_x`
sccache: error: HTTP status server error (503 Service Unavailable)
EOF
    exit 2
    ;;
  json_warning_then_infra_503)
    printf '%s\\n' '{{"$message_type":"diagnostic","message":"unused variable: `x`","code":{{"code":"unused_variables","explanation":null}},"level":"warning","spans":[]}}' >&2
    echo "sccache: error: HTTP status server error (503 Service Unavailable)" >&2
    exit 2
    ;;
  rustc_type_error)
    cat >&2 <<'EOF'
error[E0308]: mismatched types
 --> src/lib.rs:4:12
  |
4 |     let x: i32 = "HTTP 503 Service Unavailable; Connection refused; sccache: error: daemon";
  |            ---   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ expected `i32`, found `&str`
  |            |
  |            expected due to this

For more information about this error, try `rustc --explain E0308`.
error: could not compile `af` (lib) due to 1 previous error
EOF
    exit 1
    ;;
  rustc_compile_error_infra_text)
    cat >&2 <<'EOF'
error: sccache: error: HTTP 503 Connection refused
 --> src/main.rs:1:1
  |
1 | compile_error!("sccache: error: HTTP 503 Connection refused");
  | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

error: aborting due to 1 previous error
EOF
    exit 101
    ;;
  rustc_plain_error)
    echo "error: expected `;`, found `}}`" >&2
    exit 1
    ;;
  rustc_json_error_infra_text)
    printf '%s\\n' '{{"$message_type":"diagnostic","message":"sccache: error: HTTP 503 Service Unavailable","code":null,"level":"error","rendered":"error: sccache: error: HTTP 503 Service Unavailable"}}' >&2
    exit 1
    ;;
  *)
    echo "unknown mode $mode" >&2
    exit 99
    ;;
esac
""",
        )

    def _run_wrapper(
        self,
        *extra_args: str,
        env_overrides: dict[str, str | None] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = {
            **os.environ,
            "AF_SCCACHE_STATE_DIR": str(self.state_dir),
            "AF_SCCACHE_METRICS_FILE": str(self.metrics_file),
            "AF_SCCACHE_BIN": str(self.fake_sccache),
            "AF_SCCACHE_CIRCUIT_THRESHOLD": "3",
            "AF_ENABLE_SCCACHE": "true",
        }
        env.pop("AF_SCCACHE_TIMEOUT_SECS", None)
        if env_overrides:
            for k, v in env_overrides.items():
                if v is None:
                    env.pop(k, None)
                else:
                    env[k] = v
        return subprocess.run(
            [str(WRAPPER), str(self.fake_rustc), "--crate-name", "demo", *extra_args],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )

    def _count_lines(self, path: Path) -> int:
        if not path.exists():
            return 0
        return len(path.read_text(encoding="utf-8").splitlines())

    def test_genuine_rustc_errors_fail_immediately_without_incrementing_counter(self) -> None:
        for mode, expected_rc in (
            ("rustc_type_error", 1),
            ("rustc_compile_error_infra_text", 101),
            ("rustc_plain_error", 1),
            ("rustc_json_error_infra_text", 1),
        ):
            with self.subTest(mode=mode):
                proc = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": mode})
                self.assertEqual(proc.returncode, expected_rc)
                self.assertIn("error", proc.stderr)
                self.assertEqual(self._count_lines(self.rustc_log), 0, "must NOT fall back to direct rustc")
                self.assertFalse((self.state_dir / "sccache-infra-failures").exists())
                self.assertFalse((self.state_dir / "sccache-circuit-open").exists())

    def test_first_two_infra_failures_fall_back_once_and_third_opens_circuit(self) -> None:
        # Failure 1: falls back once to direct rustc (succeeds), circuit stays closed.
        r1 = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "infra_503"})
        self.assertEqual(r1.returncode, 0, r1.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "1")
        self.assertFalse((self.state_dir / "sccache-circuit-open").exists())
        self.assertEqual(self._count_lines(self.sccache_log), 1)
        self.assertEqual(self._count_lines(self.rustc_log), 1)

        # Failure 2: falls back once to direct rustc (succeeds), circuit still closed.
        r2 = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "infra_connect"})
        self.assertEqual(r2.returncode, 0, r2.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "2")
        self.assertFalse((self.state_dir / "sccache-circuit-open").exists())
        self.assertEqual(self._count_lines(self.sccache_log), 2)
        self.assertEqual(self._count_lines(self.rustc_log), 2)

        # Pre-seed cache-metrics.json to prove merging preserves existing keys.
        self.metrics_file.write_text('{"schema":"af.ci-cache/1","outcome":"exact"}\n', encoding="utf-8")

        # Failure 3 (K=3): opens circuit, records metrics, falls back once.
        r3 = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "infra_daemon_crash"})
        self.assertEqual(r3.returncode, 0, r3.stderr)
        self.assertTrue((self.state_dir / "sccache-circuit-open").exists())
        metrics = json.loads(self.metrics_file.read_text(encoding="utf-8"))
        self.assertTrue(metrics["sccache_circuit_open"])
        self.assertEqual(metrics["outcome"], "exact")
        self.assertEqual(metrics["sccache_consecutive_infra_failures"], 3)
        self.assertEqual(self._count_lines(self.sccache_log), 3)
        self.assertEqual(self._count_lines(self.rustc_log), 3)

        # Failure 4 (circuit already open): zero sccache calls, direct rustc only.
        r4 = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "infra_503"})
        self.assertEqual(r4.returncode, 0, r4.stderr)
        self.assertEqual(self._count_lines(self.sccache_log), 3, "sccache must not be invoked after circuit opens")
        self.assertEqual(self._count_lines(self.rustc_log), 4)

    def test_fallback_preserves_direct_compiler_failure_exit_status(self) -> None:
        proc = self._run_wrapper(
            env_overrides={
                "FAKE_SCCACHE_MODE": "infra_503",
                "FAKE_RUSTC_EXIT": "101",
                "FAKE_RUSTC_STDERR": "error[E0425]: cannot find value `missing` in this scope",
            }
        )
        self.assertEqual(proc.returncode, 101)
        self.assertIn("E0425", proc.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "1")

    def test_success_resets_consecutive_infra_failure_counter_and_preserves_warnings(self) -> None:
        # Two consecutive infra failures -> counter == 2.
        self.assertEqual(self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "infra_503"}).returncode, 0)
        self.assertEqual(self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "infra_connect"}).returncode, 0)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "2")

        # Next invocation succeeds with compiler warnings -> counter resets to 0!
        ok = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "warn_ok"})
        self.assertEqual(ok.returncode, 0)
        self.assertIn("warning: unused variable: x", ok.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "0")
        self.assertFalse((self.state_dir / "sccache-circuit-open").exists())

        # Another infra failure starts from 1 again (does NOT open circuit at K=3).
        self.assertEqual(self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "infra_503"}).returncode, 0)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "1")
        self.assertFalse((self.state_dir / "sccache-circuit-open").exists())

    def test_slow_legitimate_compile_completes_under_default_no_wall_clock_timeout(self) -> None:
        # By default AF_SCCACHE_TIMEOUT_SECS is 0 (disabled): legitimate slow crate compiles
        # must finish through sccache without being killed or double-compiled.
        proc = self._run_wrapper(
            env_overrides={
                "FAKE_SCCACHE_MODE": "slow_ok",
                "FAKE_SLOW_SECS": "2",
                "AF_SCCACHE_TIMEOUT_SECS": None,
            }
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(self._count_lines(self.sccache_log), 1)
        # fake-sccache exec'd fake-rustc once; wrapper must NOT have fallen back a second time.
        self.assertEqual(self._count_lines(self.rustc_log), 1)
        self.assertEqual(self.event_log.read_text(encoding="utf-8").splitlines(), ["sccache", "rustc"])
        self.assertFalse((self.state_dir / "sccache-infra-failures").exists())
        self.assertFalse((self.state_dir / "sccache-circuit-open").exists())

    def test_sccache_reported_timeout_classifies_as_infra_failure_without_wall_clock_limit(self) -> None:
        proc = self._run_wrapper(
            env_overrides={
                "FAKE_SCCACHE_MODE": "infra_timeout",
                "AF_SCCACHE_TIMEOUT_SECS": "0",
            }
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "1")
        self.assertEqual(self._count_lines(self.sccache_log), 1)
        self.assertEqual(self._count_lines(self.rustc_log), 1)

    def test_opt_in_wall_clock_timeout_stops_server_before_fallback(self) -> None:
        # When an operator explicitly opts into AF_SCCACHE_TIMEOUT_SECS > 0, the wrapper
        # must stop the sccache server before running the direct compiler fallback so two
        # rustc processes never race on the same target/ outputs.
        proc = self._run_wrapper(
            env_overrides={
                "FAKE_SCCACHE_MODE": "hang",
                "AF_SCCACHE_TIMEOUT_SECS": "1",
            }
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "1")
        self.assertEqual(self._count_lines(self.rustc_log), 1)
        self.assertEqual(
            self.event_log.read_text(encoding="utf-8").splitlines(),
            ["sccache", "stop-server", "rustc"],
        )

    def test_signal_death_and_missing_binary_fall_back(self) -> None:
        r1 = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "infra_signal"})
        self.assertEqual(r1.returncode, 0, r1.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "1")

        r2 = self._run_wrapper(env_overrides={"AF_SCCACHE_BIN": str(self.tmp / "nonexistent-sccache")})
        self.assertEqual(r2.returncode, 0, r2.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "2")

    def test_rollback_switch_bypasses_sccache_completely(self) -> None:
        proc = self._run_wrapper(
            env_overrides={
                "AF_ENABLE_SCCACHE": "false",
                "FAKE_SCCACHE_MODE": "infra_503",
            }
        )
        self.assertEqual(proc.returncode, 0)
        self.assertEqual(self._count_lines(self.sccache_log), 0)
        self.assertEqual(self._count_lines(self.rustc_log), 1)
        self.assertFalse((self.state_dir / "sccache-infra-failures").exists())

    def test_concurrent_infra_failures_update_counter_atomically(self) -> None:
        workers = 6
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            futures = [
                pool.submit(self._run_wrapper, env_overrides={"FAKE_SCCACHE_MODE": "infra_503"})
                for _ in range(workers)
            ]
            results = [f.result() for f in futures]
        for res in results:
            self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue((self.state_dir / "sccache-circuit-open").exists())
        metrics = json.loads(self.metrics_file.read_text(encoding="utf-8"))
        self.assertTrue(metrics["sccache_circuit_open"])
        self.assertEqual(self._count_lines(self.rustc_log), workers)

    def test_warnings_preceding_sccache_error_still_trigger_fallback_and_breaker(self) -> None:
        # Both human-formatted warnings (` --> file:line:col`) and Cargo JSON warnings
        # (`"$message_type":"diagnostic"` with `"level":"warning"`) followed by an sccache
        # infra error must NOT be misclassified as fatal compiler errors.
        r1 = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "warning_then_infra_503"})
        self.assertEqual(r1.returncode, 0, r1.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "1")
        self.assertEqual(self._count_lines(self.rustc_log), 1)

        r2 = self._run_wrapper(env_overrides={"FAKE_SCCACHE_MODE": "json_warning_then_infra_503"})
        self.assertEqual(r2.returncode, 0, r2.stderr)
        self.assertEqual((self.state_dir / "sccache-infra-failures").read_text().strip(), "2")
        self.assertEqual(self._count_lines(self.rustc_log), 2)

    def test_opt_in_timeout_sigkill_escalation_still_stops_server_before_fallback(self) -> None:
        # When sccache ignores SIGTERM and `timeout -k 2` escalates to SIGKILL (rc=137),
        # the wrapper must still treat it as timed out and stop the sccache server before
        # running direct rustc.
        proc = self._run_wrapper(
            env_overrides={
                "FAKE_SCCACHE_MODE": "hang_ignore_term",
                "AF_SCCACHE_TIMEOUT_SECS": "1",
                "AF_SCCACHE_CIRCUIT_THRESHOLD": "1",
            }
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(
            self.event_log.read_text(encoding="utf-8").splitlines(),
            ["sccache", "stop-server", "rustc"],
        )
        metrics = json.loads(self.metrics_file.read_text(encoding="utf-8"))
        self.assertEqual(metrics["sccache_circuit_reason"], "timeout")

    def test_fallback_tmp_state_dir_is_private_and_refuses_planted_symlink(self) -> None:
        fake_tmp = self.tmp / "world-tmp"
        fake_tmp.mkdir()
        proc = self._run_wrapper(
            env_overrides={
                "AF_SCCACHE_STATE_DIR": None,
                "AF_SCCACHE_METRICS_FILE": None,
                "RUNNER_TEMP": None,
                "TMPDIR": str(fake_tmp),
                "FAKE_SCCACHE_MODE": "infra_503",
            }
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        # Predictable files must NOT be created directly in TMPDIR.
        self.assertFalse((fake_tmp / "sccache-infra-failures").exists())
        private_dir = fake_tmp / f"af-sccache-state-{os.geteuid()}"
        self.assertTrue(private_dir.is_dir())
        self.assertFalse(private_dir.is_symlink())
        self.assertEqual(stat.S_IMODE(private_dir.stat().st_mode), 0o700)
        self.assertEqual((private_dir / "sccache-infra-failures").read_text().strip(), "1")

        # If the expected user-scoped path is a planted symlink, refuse to follow it.
        fake_tmp2 = self.tmp / "world-tmp-sym"
        fake_tmp2.mkdir()
        victim = self.tmp / "victim-dir"
        victim.mkdir()
        (fake_tmp2 / f"af-sccache-state-{os.geteuid()}").symlink_to(victim)
        proc2 = self._run_wrapper(
            env_overrides={
                "AF_SCCACHE_STATE_DIR": None,
                "AF_SCCACHE_METRICS_FILE": None,
                "RUNNER_TEMP": None,
                "TMPDIR": str(fake_tmp2),
                "FAKE_SCCACHE_MODE": "infra_503",
            }
        )
        self.assertEqual(proc2.returncode, 0, proc2.stderr)
        self.assertEqual(list(victim.iterdir()), [], "wrapper must never write through a planted state_dir symlink")


if __name__ == "__main__":
    unittest.main()
