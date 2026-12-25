#!/usr/bin/env bash
# Bounded sccache RUSTC_WRAPPER circuit breaker (Blocker B5).
#
# Behavior:
# - When AF_ENABLE_SCCACHE=false (or 0/no/off), bypasses sccache immediately.
# - When the circuit marker ($RUNNER_TEMP/sccache-circuit-open) exists, execs
#   the compiler directly with zero sccache overhead.
# - Does NOT impose a wall-clock kill on compiles by default
#   (AF_SCCACHE_TIMEOUT_SECS defaults to 0 / disabled) so legitimate long crate
#   compiles are never aborted mid-flight or raced against a second compiler.
#   If an operator explicitly opts into AF_SCCACHE_TIMEOUT_SECS > 0 and it
#   fires, the wrapper stops the sccache server before falling back so the
#   server-side rustc cannot race on target/ outputs.
# - On sccache exit 0: replays compiler warnings on stderr and resets the
#   consecutive infrastructure-failure counter to 0.
# - On genuine rustc/clippy errors (including diagnostics whose text mentions
#   HTTP 503 / connection errors): replays stderr verbatim and exits with the
#   exact compiler exit status without incrementing the counter or retrying.
# - On positively classified sccache infrastructure errors (daemon crash,
#   connect/socket/IO failure, HTTP 502/503/504, sccache-reported timeout,
#   missing binary, or opt-in timeout): atomically updates the consecutive
#   failure counter under a kernel fcntl.flock lock; at K=3 (configurable via
#   AF_SCCACHE_CIRCUIT_THRESHOLD), opens the circuit and records
#   sccache_circuit_open=true in cache-metrics.json; and falls back ONCE to
#   direct compilation (`exec "$@"`) on every infra failure so failures #1 and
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

if [ -n "${AF_SCCACHE_STATE_DIR:-}" ]; then
  state_dir="$AF_SCCACHE_STATE_DIR"
  mkdir -p "$state_dir" 2>/dev/null || true
elif [ -n "${RUNNER_TEMP:-}" ]; then
  state_dir="$RUNNER_TEMP"
  mkdir -p "$state_dir" 2>/dev/null || true
else
  # Never store predictable state/lock/metrics files directly in world-writable /tmp.
  base_tmp="${TMPDIR:-/tmp}"
  candidate="${base_tmp%/}/af-sccache-state-$(id -u)"
  if [ ! -e "$candidate" ] && [ ! -L "$candidate" ]; then
    mkdir -m 0700 "$candidate" 2>/dev/null || true
  fi
  if [ -d "$candidate" ] && [ ! -L "$candidate" ] && [ -O "$candidate" ]; then
    chmod 0700 "$candidate" 2>/dev/null || true
    state_dir="$candidate"
  else
    state_dir="$(mktemp -d "${base_tmp%/}/af-sccache-state.XXXXXX")"
    chmod 0700 "$state_dir" 2>/dev/null || true
  fi
fi

circuit_file="$state_dir/sccache-circuit-open"
counter_file="$state_dir/sccache-infra-failures"
lock_file="$state_dir/sccache-infra-failures.lock"
lock_dir="$state_dir/sccache-infra-failures.lockdir"
metrics_file="${AF_SCCACHE_METRICS_FILE:-$state_dir/cache-metrics.json}"
threshold="${AF_SCCACHE_CIRCUIT_THRESHOLD:-3}"
timeout_secs="${AF_SCCACHE_TIMEOUT_SECS:-0}"
sccache_bin="${AF_SCCACHE_BIN:-sccache}"

case "$threshold" in
  ''|*[!0-9]*|0) threshold=3 ;;
esac
case "$timeout_secs" in
  ''|*[!0-9]*) timeout_secs=0 ;;
esac

# Fast path: once the circuit is open, skip sccache completely.
if [ -f "$circuit_file" ]; then
  exec "$@"
fi

# Fallback PID-verified directory lock used only if python3 is unavailable.
# Never steals a lock whose recorded owner PID is still alive.
acquire_fallback_lock() {
  local attempts=0
  while ! mkdir "$lock_dir" 2>/dev/null; do
    attempts=$((attempts + 1))
    if [ "$attempts" -ge 50 ] && [ -f "$lock_dir/pid" ]; then
      local owner_pid
      owner_pid="$(cat "$lock_dir/pid" 2>/dev/null || true)"
      case "$owner_pid" in
        ''|*[!0-9]*) ;;
        *)
          if ! kill -0 "$owner_pid" 2>/dev/null; then
            # Dead owner: atomically move the stale lock aside before removing it.
            local stale="$lock_dir.stale.$$"
            if mv "$lock_dir" "$stale" 2>/dev/null; then
              rm -rf "$stale" 2>/dev/null || true
            fi
          fi
          ;;
      esac
    fi
    if [ "$attempts" -ge 500 ]; then
      return 1
    fi
    sleep 0.01
  done
  printf '%s\n' "$$" > "$lock_dir/pid" 2>/dev/null || true
  return 0
}

release_fallback_lock() {
  rm -rf "$lock_dir" 2>/dev/null || true
}

record_infra_failure() {
  local reason="$1"
  if command -v python3 >/dev/null 2>&1; then
    local opened_count=""
    opened_count="$(python3 -I - "$lock_file" "$counter_file" "$circuit_file" "$metrics_file" "$threshold" "$reason" <<'PY'
import fcntl, json, os, pathlib, sys, tempfile

lock_path, counter_path, circuit_path, metrics_path, threshold, reason = (
    pathlib.Path(sys.argv[1]),
    pathlib.Path(sys.argv[2]),
    pathlib.Path(sys.argv[3]),
    pathlib.Path(sys.argv[4]),
    int(sys.argv[5]),
    sys.argv[6],
)

def atomic_write(dst: pathlib.Path, content: str) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp_name = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=str(dst.parent),
            prefix=f".{dst.name}.tmp.",
            delete=False,
        ) as fh:
            tmp_name = fh.name
            fh.write(content)
        os.replace(tmp_name, dst)
        tmp_name = None
    finally:
        if tmp_name is not None:
            try:
                os.unlink(tmp_name)
            except OSError:
                pass

lock_path.parent.mkdir(parents=True, exist_ok=True)
lock_flags = os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0)
lock_fd = os.open(str(lock_path), lock_flags, 0o600)
with os.fdopen(lock_fd, "r+", encoding="utf-8") as lock_fh:
    fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
    try:
        count = 0
        if counter_path.is_file():
            raw = counter_path.read_text(encoding="utf-8").strip()
            if raw.isdigit():
                count = int(raw)
        new_count = count + 1
        atomic_write(counter_path, f"{new_count}\n")
        if new_count >= threshold and not circuit_path.is_file():
            atomic_write(
                circuit_path,
                f"failures={new_count}\nthreshold={threshold}\nreason={reason}\n",
            )
            data = {}
            if metrics_path.is_file():
                try:
                    loaded = json.loads(metrics_path.read_text(encoding="utf-8"))
                    if isinstance(loaded, dict):
                        data = loaded
                except Exception:
                    data = {}
            data.setdefault("schema", "af.ci-cache/1")
            data["sccache_circuit_open"] = True
            data["sccache_consecutive_infra_failures"] = new_count
            data["sccache_circuit_threshold"] = threshold
            data["sccache_circuit_reason"] = reason
            atomic_write(metrics_path, json.dumps(data, sort_keys=True) + "\n")
            print(new_count)
    finally:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_UN)
PY
)" && {
      if [ -n "$opened_count" ]; then
        echo "[ci-rustc-wrapper] sccache circuit breaker opened after $opened_count consecutive infrastructure failures (reason: $reason); falling back to direct compiler" >&2
      fi
      return 0
    }
  fi

  local count=0
  local new_count=1
  local locked=0
  if acquire_fallback_lock; then
    locked=1
  fi
  if [ -f "$counter_file" ]; then
    count="$(cat "$counter_file" 2>/dev/null || echo 0)"
    case "$count" in
      ''|*[!0-9]*) count=0 ;;
    esac
  fi
  new_count=$((count + 1))
  local tmp_file
  tmp_file="$(mktemp "$state_dir/.sccache-counter.XXXXXX")"
  printf '%s\n' "$new_count" > "$tmp_file"
  mv -f "$tmp_file" "$counter_file"
  if [ "$new_count" -ge "$threshold" ] && [ ! -f "$circuit_file" ]; then
    tmp_file="$(mktemp "$state_dir/.sccache-circuit.XXXXXX")"
    printf 'failures=%s\nthreshold=%s\nreason=%s\n' "$new_count" "$threshold" "$reason" > "$tmp_file"
    mv -f "$tmp_file" "$circuit_file"
    tmp_file="$(mktemp "$state_dir/.sccache-metrics.XXXXXX")"
    printf '{"schema":"af.ci-cache/1","sccache_circuit_open":true,"sccache_consecutive_infra_failures":%s,"sccache_circuit_threshold":%s,"sccache_circuit_reason":"%s"}\n' \
      "$new_count" "$threshold" "$reason" > "$tmp_file"
    mv -f "$tmp_file" "$metrics_file"
    echo "[ci-rustc-wrapper] sccache circuit breaker opened after $new_count consecutive infrastructure failures (reason: $reason); falling back to direct compiler" >&2
  fi
  if [ "$locked" -eq 1 ]; then
    release_fallback_lock
  fi
}

reset_infra_failures() {
  # Avoid lock contention and Python startup on the hot path when no failures are recorded.
  if [ ! -f "$counter_file" ]; then
    return 0
  fi
  local current
  current="$(cat "$counter_file" 2>/dev/null || echo 0)"
  if [ "$current" = "0" ]; then
    return 0
  fi
  if command -v python3 >/dev/null 2>&1; then
    python3 -I - "$lock_file" "$counter_file" <<'PY' 2>/dev/null && return 0
import fcntl, os, pathlib, sys, tempfile

lock_path, counter_path = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
lock_path.parent.mkdir(parents=True, exist_ok=True)
lock_flags = os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0)
lock_fd = os.open(str(lock_path), lock_flags, 0o600)
with os.fdopen(lock_fd, "r+", encoding="utf-8") as lock_fh:
    fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
    try:
        tmp_name = None
        try:
            with tempfile.NamedTemporaryFile(
                mode="w",
                encoding="utf-8",
                dir=str(counter_path.parent),
                prefix=f".{counter_path.name}.tmp.",
                delete=False,
            ) as fh:
                tmp_name = fh.name
                fh.write("0\n")
            os.replace(tmp_name, counter_path)
            tmp_name = None
        finally:
            if tmp_name is not None:
                try:
                    os.unlink(tmp_name)
                except OSError:
                    pass
    finally:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_UN)
PY
  fi
  local locked=0
  if acquire_fallback_lock; then
    locked=1
  fi
  local tmp_file
  tmp_file="$(mktemp "$state_dir/.sccache-counter.XXXXXX")"
  printf '0\n' > "$tmp_file"
  mv -f "$tmp_file" "$counter_file"
  if [ "$locked" -eq 1 ]; then
    release_fallback_lock
  fi
}

is_compiler_diagnostic() {
  local file="$1"
  # Recognize structured rustc / clippy ERROR diagnostics (both human and
  # Cargo --error-format=json lines) so source-level compile errors containing
  # infra-like strings (e.g., "HTTP 503" or "Connection refused") are never
  # misclassified as sccache infra failures, while warning-only diagnostics
  # preceding an sccache error do NOT suppress fallback or circuit-breaker accounting.
  if grep -Eq '(^error\[E[0-9]+\]:|^error: aborting due to |^error: could not compile |^For more information about this error, try `rustc --explain)' "$file" 2>/dev/null; then
    return 0
  fi
  if grep -E '^\{"' "$file" 2>/dev/null \
    | grep -E '"\$message_type"[[:space:]]*:[[:space:]]*"diagnostic"' \
    | grep -Eq '"level"[[:space:]]*:[[:space:]]*"error([":[:space:]]|$)'; then
    return 0
  fi
  return 1
}

classify_infra_failure() {
  local rc="$1"
  local file="$2"
  local timed_out="$3"

  if [ "$timed_out" -eq 1 ]; then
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
      timed_out=1
    fi
  elif command -v gtimeout >/dev/null 2>&1; then
    gtimeout -k 2 "$timeout_secs" "$sccache_bin" "$@" 2>"$stderr_file"
    rc=$?
    if [ "$rc" -eq 124 ] || [ "$rc" -eq 137 ]; then
      timed_out=1
    fi
  else
    timeout_marker="$(mktemp "$state_dir/sccache-timeout.XXXXXX")"
    "$sccache_bin" "$@" 2>"$stderr_file" &
    child_pid=$!
    (
      sleep "$timeout_secs" &
      sleep_pid=$!
      trap 'kill "$sleep_pid" 2>/dev/null || true; exit 0' TERM INT
      wait "$sleep_pid" 2>/dev/null || exit 0
      printf '1\n' > "$timeout_marker"
      kill -TERM "$child_pid" 2>/dev/null || true
      sleep 2
      kill -KILL "$child_pid" 2>/dev/null || true
    ) &
    watchdog_pid=$!
    wait "$child_pid"
    rc=$?
    kill -TERM "$watchdog_pid" 2>/dev/null || true
    wait "$watchdog_pid" 2>/dev/null || true
    if [ -s "$timeout_marker" ]; then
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
  if [ "$timed_out" -eq 1 ]; then
    # Stop the sccache server before direct fallback so a server-side rustc
    # cannot continue writing to the same target/ outputs in parallel.
    "$sccache_bin" --stop-server >/dev/null 2>&1 || true
  fi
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
