#!/usr/bin/env bash
# Bounded sccache RUSTC_WRAPPER circuit breaker (Blocker B5).
#
# Behavior:
# - When AF_ENABLE_SCCACHE=false (or 0/no/off), bypasses sccache immediately.
# - When the circuit marker ($RUNNER_TEMP/sccache-circuit-open) exists, execs
#   the compiler directly with zero sccache overhead.
# - Bounds every sccache invocation with AF_SCCACHE_TIMEOUT_SECS (default 120s).
# - On sccache exit 0: replays compiler warnings on stderr and resets the
#   consecutive infrastructure-failure counter to 0.
# - On genuine rustc/clippy errors (including diagnostics whose text mentions
#   HTTP 503 / connection errors): replays stderr verbatim and exits with the
#   exact compiler exit status without incrementing the counter or retrying.
# - On positively classified sccache infrastructure errors (daemon crash,
#   connect/socket/IO failure, HTTP 502/503/504, timeout, missing binary):
#   atomically increments the consecutive failure counter; at K=3 (configurable
#   via AF_SCCACHE_CIRCUIT_THRESHOLD), opens the circuit and records
#   sccache_circuit_open=true in cache-metrics.json; and falls back ONCE to
#   direct compilation (`exec "$@"`) on EVERY infra failure so failures #1 and
#   #2 do not abort Cargo and real compiler exit statuses are preserved.
set -uo pipefail

if [ "$#" -lt 1 ]; then
  echo "usage: ci-rustc-wrapper.sh <rustc> [args...]" >&2
  exit 2
fi

enable_sccache="$(printf '%s' "${AF_ENABLE_SCCACHE:-true}" | tr '[:upper:]' '[:lower:]')"
case "$enable_sccache" in
  false|0|no|off)
    exec "$@"
    ;;
esac

state_dir="${AF_SCCACHE_STATE_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}"
mkdir -p "$state_dir" 2>/dev/null || true

circuit_file="$state_dir/sccache-circuit-open"
counter_file="$state_dir/sccache-infra-failures"
lock_dir="$state_dir/sccache-infra-failures.lock"
metrics_file="${AF_SCCACHE_METRICS_FILE:-$state_dir/cache-metrics.json}"
threshold="${AF_SCCACHE_CIRCUIT_THRESHOLD:-3}"
timeout_secs="${AF_SCCACHE_TIMEOUT_SECS:-120}"
sccache_bin="${AF_SCCACHE_BIN:-sccache}"

case "$threshold" in
  ''|*[!0-9]*|0) threshold=3 ;;
esac
case "$timeout_secs" in
  ''|*[!0-9]*) timeout_secs=120 ;;
esac

# Fast path: once the circuit is open, skip sccache completely.
if [ -f "$circuit_file" ]; then
  exec "$@"
fi

acquire_lock() {
  local attempts=0
  while ! mkdir "$lock_dir" 2>/dev/null; do
    attempts=$((attempts + 1))
    if [ "$attempts" -ge 200 ]; then
      # Recover from a potentially orphaned lock after ~2s of contention.
      rmdir "$lock_dir" 2>/dev/null || true
      mkdir "$lock_dir" 2>/dev/null && return 0
      return 1
    fi
    sleep 0.01
  done
  return 0
}

release_lock() {
  rmdir "$lock_dir" 2>/dev/null || true
}

write_circuit_metrics() {
  local count="$1"
  local reason="$2"
  local tmp_metrics="$metrics_file.tmp.$$"
  if command -v python3 >/dev/null 2>&1; then
    python3 -I - "$metrics_file" "$tmp_metrics" "$count" "$threshold" "$reason" <<'PY' 2>/dev/null && mv -f "$tmp_metrics" "$metrics_file" && return 0
import json, pathlib, sys
src, dst, count, threshold, reason = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
data = {}
p = pathlib.Path(src)
if p.is_file():
    try:
        loaded = json.loads(p.read_text(encoding="utf-8"))
        if isinstance(loaded, dict):
            data = loaded
    except Exception:
        data = {}
data.setdefault("schema", "af.ci-cache/1")
data["sccache_circuit_open"] = True
data["sccache_consecutive_infra_failures"] = count
data["sccache_circuit_threshold"] = threshold
data["sccache_circuit_reason"] = reason
pathlib.Path(dst).write_text(json.dumps(data, sort_keys=True) + "\n", encoding="utf-8")
PY
    rm -f "$tmp_metrics" 2>/dev/null || true
  fi
  printf '{"schema":"af.ci-cache/1","sccache_circuit_open":true,"sccache_consecutive_infra_failures":%s,"sccache_circuit_threshold":%s,"sccache_circuit_reason":"%s"}\n' \
    "$count" "$threshold" "$reason" > "$tmp_metrics"
  mv -f "$tmp_metrics" "$metrics_file"
}

record_infra_failure() {
  local reason="$1"
  local count=0
  local new_count=1
  local locked=0
  if acquire_lock; then
    locked=1
  fi
  if [ -f "$counter_file" ]; then
    count="$(cat "$counter_file" 2>/dev/null || echo 0)"
    case "$count" in
      ''|*[!0-9]*) count=0 ;;
    esac
  fi
  new_count=$((count + 1))
  printf '%s\n' "$new_count" > "$counter_file.tmp.$$"
  mv -f "$counter_file.tmp.$$" "$counter_file"
  if [ "$new_count" -ge "$threshold" ] && [ ! -f "$circuit_file" ]; then
    printf 'failures=%s\nthreshold=%s\nreason=%s\n' "$new_count" "$threshold" "$reason" > "$circuit_file.tmp.$$"
    mv -f "$circuit_file.tmp.$$" "$circuit_file"
    write_circuit_metrics "$new_count" "$reason"
    echo "[ci-rustc-wrapper] sccache circuit breaker opened after $new_count consecutive infrastructure failures (reason: $reason); falling back to direct compiler" >&2
  fi
  if [ "$locked" -eq 1 ]; then
    release_lock
  fi
}

reset_infra_failures() {
  # Avoid lock contention on the hot path when no failures are recorded.
  if [ ! -f "$counter_file" ]; then
    return 0
  fi
  local current
  current="$(cat "$counter_file" 2>/dev/null || echo 0)"
  if [ "$current" = "0" ]; then
    return 0
  fi
  local locked=0
  if acquire_lock; then
    locked=1
  fi
  printf '0\n' > "$counter_file.tmp.$$"
  mv -f "$counter_file.tmp.$$" "$counter_file"
  if [ "$locked" -eq 1 ]; then
    release_lock
  fi
}

is_compiler_diagnostic() {
  local file="$1"
  # Recognize structured rustc / clippy diagnostic markers (both human and
  # Cargo --error-format=json lines) so source-level compile errors containing
  # infra-like strings (e.g., "HTTP 503" or "Connection refused") are never
  # misclassified as sccache infra failures.
  if grep -Eq '(^error\[E[0-9]+\]:|^[[:space:]]+--> [^:]+:[0-9]+:[0-9]+|^error: aborting due to |^error: could not compile |^For more information about this error, try `rustc --explain|^\{"\$message_type":"diagnostic")' "$file" 2>/dev/null; then
    return 0
  fi
  return 1
}

classify_infra_failure() {
  local rc="$1"
  local file="$2"
  local timed_out="$3"

  if [ "$timed_out" -eq 1 ] || [ "$rc" -eq 124 ]; then
    printf '%s' "timeout"
    return 0
  fi
  if [ "$rc" -eq 126 ] || [ "$rc" -eq 127 ]; then
    printf '%s' "exec_error"
    return 0
  fi
  if is_compiler_diagnostic "$file"; then
    return 1
  fi
  if grep -Eqi '^sccache: error:.*(failed to execute compile|connect|connection|server|daemon|socket|timed out|timeout|502|503|504|bad gateway|service unavailable|gateway timeout|http status|broken pipe|i/o error|io error|storage|cache|eof|send data|receive data)' "$file" 2>/dev/null; then
    printf '%s' "sccache_infra_error"
    return 0
  fi
  if [ "$rc" -eq 2 ] && grep -Eq '^sccache: error:' "$file" 2>/dev/null; then
    printf '%s' "sccache_error"
    return 0
  fi
  if [ "$rc" -gt 128 ]; then
    printf '%s' "signal_${rc}"
    return 0
  fi
  return 1
}

# If sccache binary is unavailable, treat as infra failure and fall back once.
if ! command -v "$sccache_bin" >/dev/null 2>&1; then
  record_infra_failure "missing_sccache"
  exec "$@"
fi

stderr_file="$(mktemp "$state_dir/sccache-stderr.XXXXXX")"
timeout_marker=""
cleanup_tmp() {
  rm -f "$stderr_file" ${timeout_marker:+"$timeout_marker"} 2>/dev/null || true
}
trap cleanup_tmp EXIT

rc=0
timed_out=0
if [ "$timeout_secs" -gt 0 ]; then
  if command -v timeout >/dev/null 2>&1; then
    timeout -k 2 "$timeout_secs" "$sccache_bin" "$@" 2>"$stderr_file"
    rc=$?
    if [ "$rc" -eq 124 ] || [ "$rc" -eq 137 ]; then
      # Distinguish GNU timeout's 124 (or 137 if -k escalated) from normal exit.
      if [ "$rc" -eq 124 ]; then
        timed_out=1
      fi
    fi
  elif command -v gtimeout >/dev/null 2>&1; then
    gtimeout -k 2 "$timeout_secs" "$sccache_bin" "$@" 2>"$stderr_file"
    rc=$?
    if [ "$rc" -eq 124 ]; then
      timed_out=1
    fi
  else
    timeout_marker="$(mktemp "$state_dir/sccache-timeout.XXXXXX")"
    rm -f "$timeout_marker"
    "$sccache_bin" "$@" 2>"$stderr_file" &
    child_pid=$!
    (
      sleep "$timeout_secs" &
      sleep_pid=$!
      trap 'kill "$sleep_pid" 2>/dev/null || true; exit 0' TERM INT
      wait "$sleep_pid" 2>/dev/null || exit 0
      : > "$timeout_marker"
      kill -TERM "$child_pid" 2>/dev/null || true
      sleep 2
      kill -KILL "$child_pid" 2>/dev/null || true
    ) &
    watchdog_pid=$!
    wait "$child_pid"
    rc=$?
    kill -TERM "$watchdog_pid" 2>/dev/null || true
    wait "$watchdog_pid" 2>/dev/null || true
    if [ -f "$timeout_marker" ]; then
      timed_out=1
      rc=124
    fi
  fi
else
  "$sccache_bin" "$@" 2>"$stderr_file"
  rc=$?
fi

if [ "$rc" -eq 0 ]; then
  if [ -s "$stderr_file" ]; then
    cat "$stderr_file" >&2
  fi
  reset_infra_failures
  exit 0
fi

if reason="$(classify_infra_failure "$rc" "$stderr_file" "$timed_out")"; then
  record_infra_failure "$reason"
  cleanup_tmp
  trap - EXIT
  exec "$@"
fi

# Genuine compiler error: preserve stderr and exit status verbatim.
if [ -s "$stderr_file" ]; then
  cat "$stderr_file" >&2
fi
exit "$rc"
