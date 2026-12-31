#!/usr/bin/env bash
set -euo pipefail

# Enforce safe permissions (`go-w`), preserving stricter inherited masks such as `0077`.
umask go-w
export PYTHONDONTWRITEBYTECODE=1

# Native Rust reuse is prepared by AF before dispatch, not discovered here from host HOME.
# See docs/task-execution/rust-toolchain.md; absent machine mapping keeps cold setup.
# Run as an unprivileged user (also in containers). The focused preflight fixture
# must prove chmod-sealed sources reject writes; root/CAP_DAC_OVERRIDE cannot.

# Compute explicit CARGO_BUILD_JOBS if not already exported by worker-admission.py.
if [[ -z "${CARGO_BUILD_JOBS:-}" ]]; then
  _verify_scripts_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
  if [[ -f "$_verify_scripts_dir/worker-admission.py" ]]; then
    CARGO_BUILD_JOBS="$(python3 -I -c '
import importlib.util, sys
spec = importlib.util.spec_from_file_location("wa", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
print(mod.compute_cargo_build_jobs(mod.detect_vcpus(), mod.detect_usable_ram_gib()))
' "$_verify_scripts_dir/worker-admission.py")"
    export CARGO_BUILD_JOBS
  fi
fi

# Gates run against a read-only source tree, so build products live outside it. An explicit
# AF_GATE_TARGET_DIR wins, for isolation or a cold run. Otherwise a CARGO_TARGET_DIR that is
# already set is honoured: a Task check sets it, to the Warm Check Cache its code policy's
# `[warm]` table grants (ADR-0131) or to a fresh private directory when it runs cold. A manual
# run without either reuses a stable external cache below XDG_CACHE_HOME.
# Tests that read checked-in fixtures must resolve them at runtime: cached test
# binaries may have been compiled in an earlier, already-destroyed gate sandbox.
if [[ -n "${AF_GATE_TARGET_DIR:-}" ]]; then
  target_dir="$AF_GATE_TARGET_DIR"
elif [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  target_dir="$CARGO_TARGET_DIR"
else
  cache_home="${XDG_CACHE_HOME:-${HOME:-/tmp}/.cache}"
  target_dir="$cache_home/af/gate-target"
fi
mkdir -p "$target_dir/nextest-reports"
# nextest store.dir is workspace-relative, independent of CARGO_TARGET_DIR.
# Preserve the CI profile/JUnit and place only gate reports beside build artifacts. Each gate
# owns one private run directory, so concurrent gates sharing a target never collide; it holds
# the nextest store and, unless the caller chose a file, every make check step's timing.
run_dir="$(mktemp -d "$target_dir/nextest-reports/run-XXXXXXXX")"
export AF_CI_METRICS="${AF_CI_METRICS:-$run_dir/ci-metrics.jsonl}"
# Retain the timing location even when an early validation exits before the main Make graph.
show_timings() {
  echo "gate step timings: $AF_CI_METRICS"
  local junit="$run_dir/store/ci/junit.xml"
  if [[ -f "$junit" ]]; then
    python3 scripts/test-time-report.py summary "$junit" ||
      echo "warning: no test-time report for $junit" >&2
  else
    echo "warning: no test-time report: nextest wrote no JUnit at $junit" >&2
  fi
}
trap show_timings EXIT
# Keep the normal Task report to one tests record across all selected classes. Step records
# still stream to AF_CHECK_REPORT, particularly the build receipt the phase monitor needs.
unset AF_GATE_TEST_REPORT
if [[ -n "${AF_CHECK_REPORT:-}" ]]; then
  export AF_GATE_TEST_REPORT="$run_dir/test-runs.jsonl"
fi
if [[ "${AF_CHECK_SOURCE_SNAPSHOT:-}" =~ ^sha256:[0-9a-f]{64}$ ]]; then
  export AF_FOCUSED_TEST_EVIDENCE=1
fi
# Selection is explicit caller data. No arguments keep the complete AF gate.
usage='usage: scripts/verify.sh [--profile task|fast|full | --gate-config CONFIG.json | --test-plan PLAN.json] [--label LABEL]... [--exclude-release-step STEP]... [--include-release-step STEP]...'
check_args=(check)
skip_file=""
skip_rust=0
skip_rust_reason='non-Rust-only diff'
# Clear inherited Make flag/override channels before the first invocation.
unset MAKEFLAGS GNUMAKEFLAGS MFLAGS MAKEOVERRIDES MAKELEVEL MAKEFILES AF_GATE_SKIP_RELEASE_STEPS AF_TASK_GATE_SKIP_RUST
export AF_WORKSPACE_ROOT="$PWD" CARGO_TARGET_DIR="$target_dir" AF_GATE_NEXTEST_TARGET="$target_dir"
export AF_GATE_NEXTEST_RUN="$run_dir"
if [[ "$#" -gt 0 ]]; then
  if [[ "$#" -eq 2 && "$1" == --test-plan && -f "$2" ]]; then
    check_args=(check-classes "TEST_PLAN=$2")
  elif [[ "$#" -eq 2 && "$1" == --profile && "$2" == fast ]]; then
    plan="$run_dir/test-plan.json"
    AF_DEVREC_TARGET_DIR="${AF_DEVREC_TARGET_DIR:-$target_dir}" \
      python3 scripts/test-classes.py plan --context gate --label release:fast --output "$plan"
    check_args=(test-build check-classes "TEST_PLAN=$plan")
  elif [[ "$#" -eq 2 && "$1" == --profile && "$2" == full ]]; then
    check_args=(check)
  elif [[ "$#" -ge 2 && ( ( "$1" == --profile && "$2" == task ) || ( "$1" == --gate-config && -f "$2" ) ) ]]; then
    is_task_profile=0
    gate_args=()
    if [[ "$1" == --gate-config ]]; then
      gate_args+=(--config "$2")
    else
      is_task_profile=1
    fi
    shift 2
    task_overrides="$#"
    while [[ "$#" -gt 0 ]]; do
      case "$1" in
        --config)
          if [[ "$#" -lt 2 || ! -f "$2" ]]; then
            echo "$usage" >&2
            exit 2
          fi
          gate_args+=("$1" "$2")
          shift 2
          ;;
        --label|--exclude-release-step|--include-release-step)
          if [[ "$#" -lt 2 ]]; then
            echo "$usage" >&2
            exit 2
          fi
          gate_args+=("$1" "$2")
          shift 2
          ;;
        *)
          echo "$usage" >&2
          exit 2
          ;;
      esac
    done
    non_rust_check=()
    if [[ -n "${AF_CHECK_CHANGED_FILES_LIST:-}" ]]; then
      non_rust_check=(--changed-files-env AF_CHECK_CHANGED_FILES_LIST)
    elif [[ -n "${AF_CHECK_CHANGED_FILES:-}" ]]; then
      non_rust_check=(--changed-files "$AF_CHECK_CHANGED_FILES")
    fi
    if [[ "$is_task_profile" -eq 1 && "$task_overrides" -eq 0 && \
          "${AF_CHECK_SOURCE_SNAPSHOT:-}" =~ ^sha256:[0-9a-f]{64}$ && \
          "${AF_CHECK_TASK_GATE_WHITESPACE_ONLY:-}" == 1 && \
          "${AF_CHECK_CHANGED_FILES_LIST:-}" == .config/task-gate.json ]]; then
      skip_rust=1
      skip_rust_reason='Task gate configuration outer whitespace only'
    elif [[ "$is_task_profile" -eq 1 && "${#non_rust_check[@]}" -gt 0 ]] && \
      python3 scripts/test-classes.py non-rust-only "${non_rust_check[@]}"; then
      skip_rust=1
    fi
    if [[ "$is_task_profile" -eq 1 && "$skip_rust" -eq 0 ]]; then
      make fmt
    fi
    plan="$run_dir/test-plan.json"
    skip_file="$run_dir/skip-release-steps.txt"
    plan_command=(python3 scripts/test-classes.py task-gate)
    if [[ "$is_task_profile" -eq 1 ]]; then
      # Task plan resolution audits the same source catalog as base-check.
      plan_command=(python3 scripts/ci-step.py --stage preflight test-catalog "${plan_command[@]}")
    fi
    AF_DEVREC_TARGET_DIR="${AF_DEVREC_TARGET_DIR:-$target_dir}" \
      "${plan_command[@]}" ${gate_args[@]+"${gate_args[@]}"} --output "$plan" --skip-steps-output "$skip_file"
    if [[ "$skip_rust" -eq 1 ]]; then
      # Close the warm-check build phase explicitly (ADR-2026-12-10-diff-aware-local-task-gate)
      # so subsequent Python checks receive the tests deadline while recording NOT RUN.
      python3 scripts/ci-step.py --stage build rust-build-not-run true
    fi
    if [[ "$is_task_profile" -eq 1 ]]; then
      export AF_FOCUSED_TEST_EVIDENCE=1
      check_args=(task-local-check "TEST_PLAN=$plan")
    else
      check_args=(test-build task-gate-check "TEST_PLAN=$plan")
    fi
  else
    echo "$usage" >&2
    exit 2
  fi
fi
status=0
AF_TASK_GATE_SKIP_STEPS_FILE="$skip_file" AF_TASK_GATE_SKIP_RUST="$skip_rust" \
  AF_TASK_GATE_SKIP_RUST_REASON="$skip_rust_reason" make "${check_args[@]}" || status=$?
if [[ -n "${AF_CHECK_REPORT:-}" ]]; then
  report_status=0
  python3 scripts/ci-step.py --finish-tests "$AF_GATE_TEST_REPORT" || report_status=$?
  if [[ "$status" -eq 0 ]]; then
    status="$report_status"
  fi
fi
exit "$status"
