.PHONY: prereqs release-check preflight-check pr-preflight check fmt lint test-build test test-repeat stress-proof release review-kernel-container-probes

# What this machine needs before `make check`, one line per tool with the command that installs
# a missing one (issue #161): python3, git 2.30+, the rustup toolchain rust-toolchain.toml pins,
# cargo-nextest, cc, Node >=22.19, npx, minisign and 30 GiB free where target/ builds. It changes nothing.
prereqs:
	@python3 -I scripts/prereqs.py

# Freeze these arguments as literal data before Make exports command-line variables.
ifneq ($(filter pr-preflight,$(MAKECMDGOALS)),)
BASE ?= origin/main
HEAD ?= HEAD
override BODY := $(value BODY)
override BASE := $(value BASE)
override HEAD := $(value HEAD)
export BODY BASE HEAD
endif
pr-preflight:
	@python3 -I scripts/check-pr-report.py --preflight --body="$$BODY" --diff "$$BASE" "$$HEAD"

# nextest is the gate (ADR-0124): one process per test, scheduled across every test binary.
# `TEST_RUNNER=cargo` keeps the sequential libtest path for comparison. TEST_THREADS bounds
# concurrent tests, not compiler jobs: four on a four-core runner, half the cores elsewhere,
# because these tests spawn real process trees. After nextest, whatever its status, the gate
# entry prints scripts/test-time-report.py's summary of the JUnit it just wrote into its own
# private store, then publishes it to target/nextest/ci/junit.xml (removed when the run starts,
# and when it ends without a JUnit). Before it fails, it reruns each test that failed in the
# parallel run once, alone (at most 25 tests, 15 minutes): a test that passes alone is printed
# `flaky:` and does not fail the step, one that fails twice does, with nextest's exit status.
# Every step names its stage (`--stage`), which a Task check's report records (CONTRIBUTING.md).
# scripts/test-classes.py starts that run without the tests .config/test-quarantine.json lists
# (ADR-0268); with the file empty the selection is unchanged.
TEST_RUNNER ?= nextest
TEST_THREADS ?= $(shell python3 -c 'import os; print(max(4, (os.cpu_count() or 4) // 2))')
CI_STEP = python3 scripts/ci-step.py
BASE_EVIDENCE = $(if $(AF_GATE_NEXTEST_RUN),$(AF_GATE_NEXTEST_RUN)/base-evidence,target/base-evidence)

# Run unprivileged: preflight proves a chmod-sealed source rejects writes.
# Root/CAP_DAC_OVERRIDE bypass that seal and intentionally fail the precondition.
check: preflight-check fmt lint test scenario-python-tests perf-python-tests perf-feature-tests release-check
	$(MAKE) review-kernel-container-probes

fmt:
	$(CI_STEP) --stage lint fmt cargo fmt --all -- --check

# The default-off diagnostic features (ADR-0174) and the calibration loop (ADR-0181) are compiled
# and linted as the laboratory's diagnostic and calibration builds use them, and the trace
# recorder's and the loop's feature-on tests run through perf-feature-tests (full gate) or the
# selected perf class; no ordinary product build enables them.
# The calibration builds of the probe and of `af` are built and executed too (ADR-0182).
lint:
	$(CI_STEP) --stage lint lint cargo clippy --all-targets --locked -- -D warnings
	$(CI_STEP) --stage lint lint-diagnostic-features cargo clippy --locked -p af-runtime -p af --example perf-probe --bin af --features af-runtime/perf-trace,af-runtime/perf-control,af-runtime/perf-calibration,af/perf-trace,af/perf-control,af/perf-calibration -- -D warnings

test-build:
	$(CI_STEP) --stage build test-build cargo test --locked --no-run

test: test-build
ifeq ($(TEST_RUNNER),nextest)
	$(CI_STEP) --stage tests test python3 scripts/test-classes.py nextest-gate -- --locked --profile ci --test-threads $(TEST_THREADS)
else ifeq ($(TEST_RUNNER),cargo)
	$(CI_STEP) --stage tests test cargo test --locked -- --test-threads=$(TEST_THREADS)
else
	$(error TEST_RUNNER must be nextest or cargo)
endif

# Select the next RC or an explicit stable version and run the release controller. The
# workflow tags, checks, builds, signs, and publishes; reviewed metadata states compatibility.
release:
	./dev release rc --repo PakhomovAlexander/afactory --profile "$(or $(PROFILE),fast)" $(if $(VERSION),--version "$(VERSION)") $(if $(filter 1,$(NEW)),--new)

# Run the tests NEXTEST_FILTER selects NEXTEST_REPEAT times in a row under the gate's scheduling,
# stopping at the first run that fails and never rerunning anything: the proof that a flake is
# fixed (CONTRIBUTING.md), e.g. make test-repeat NEXTEST_FILTER='test(/::task_heavy::/)'.
NEXTEST_REPEAT ?= 20
NEXTEST_FILTER ?= all()
test-repeat:
	python3 scripts/nextest-gate.py --repeat $(NEXTEST_REPEAT) --locked --profile ci --test-threads $(TEST_THREADS) -E "$(NEXTEST_FILTER)"

# The concurrent-load stress proof of the recurring flakes (issue #331, CONTRIBUTING.md): every
# test scripts/stress-proof.py names runs STRESS_RUNS times through the gate's profile beside
# STRESS_LOAD CPU-bound and STRESS_SPAWN process-spawning workers it starts and kills by pid,
# never rerun or stopped early, and it prints each test's passes, load range and wall.
STRESS_RUNS ?= 20
STRESS_LOAD ?= $(shell python3 -c 'import os; print(os.cpu_count() or 4)')
STRESS_SPAWN ?= 2
stress-proof:
	python3 -I scripts/stress-proof.py --runs $(STRESS_RUNS) --load-workers $(STRESS_LOAD) --spawn-workers $(STRESS_SPAWN) --test-threads $(TEST_THREADS)

# Live containment and native Task check/Review dispatch. Full `check` invokes this target
# after its prerequisites (including the Rust build/test); the selective executor invokes it
# when e2e is selected, such as `check-fast` and `--profile fast`. Standalone `test` stays Rust-only.
# A missing daemon fails.
# The existing --repeat 1 mode preserves the live proof's single run, without isolation reruns.
review-kernel-container-probes:
	cargo test --locked -p af-sandbox --test container_probes -- --ignored
	cargo test --locked -p af-sandbox container::tests::a_timed_out_container_is_removed_before_execution_returns -- --ignored --exact
	python3 scripts/nextest-gate.py --repeat 1 --workspace --locked --profile ci --run-ignored only --no-tests fail -E 'binary_id(=af-runtime::it) & test(=task_review_execute_checks::a_container_check_executes_on_the_native_task_host)'

# Telemetry's overhead gate (design §12, docs/telemetry.md "Performance"): `off` against `spans`
# on the three pinned bench fixtures with a release build, 20 randomized pairs each; the script
# exits 3, failing the target, when a median overhead passes 2%, an interval's upper bound 3% or
# the drain latency's median difference 10 ms. `make check` runs only its one-pair smoke, the nextest test
# `telemetry_overhead_smoke`, so the full gate stays outside the check's wall.
.PHONY: telemetry-gate
telemetry-gate:
	cargo build --release --locked --bin af
	mkdir -p target/telemetry-gate
	python3 scripts/telemetry-overhead.py --af target/release/af \
		--report target/telemetry-gate/overhead.json

# Always check explicit telemetry release contracts and lab schema ownership, in every profile.
# Exercise release selection and tag races against disposable local Git remotes, check that
# CHANGELOG.md's [Unreleased] holds only its pointer and every changelog.d/ note only bullets,
# exercise the test quarantine scan on test-local task lists (ADR-0268),
# and keep this repository's own .af/af.lock on the newest release (ADR-0138).
# Only `task-gate-check` (invoked by `scripts/verify.sh --profile task` and `--gate-config`)
# may skip `release-check` steps, reading the resolved list from `AF_TASK_GATE_SKIP_STEPS_FILE`.
# Direct `make check`, `make base-check`, `make release-check`, `make check-fast`,
# `make check-full` and `make check-classes` force `_ACTIVE_SKIP_RELEASE_STEPS :=` so ambient
# environment variables or MAKEFLAGS can never weaken full, fast or CI validation.
override _ACTIVE_SKIP_RELEASE_STEPS :=
# Git preflight projects feature inputs and checks the exact staged pair at
# release boundaries. The Task gate explicitly selects sealed development.
override _HARNESS_CHECK := --preflight

release-check:
	@if [ "$(_ACTIVE_SKIP_RELEASE_STEPS)" = "__MISSING_SKIP_STEPS_FILE__" ]; then echo "missing AF_TASK_GATE_SKIP_STEPS_FILE: $(AF_TASK_GATE_SKIP_STEPS_FILE)" >&2; exit 2; fi
ifeq ($(filter task-local-check,$(MAKECMDGOALS)),)
	$(if $(filter contract-inventory,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/contract-inventory: NOT RUN ===",$(CI_STEP) --stage release contract-inventory python3 -I scripts/contract-inventory.py)
endif
	$(if $(filter contract-inventory-tests,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/contract-inventory-tests: NOT RUN ===",$(CI_STEP) --stage release contract-inventory-tests python3 scripts/test-class-python.py test-contract-inventory.py "$(BASE_EVIDENCE)/test-contract-inventory.py.xml")
	$(if $(filter release-harness,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/release-harness: NOT RUN ===",$(CI_STEP) --stage release release-harness python3 scripts/performance/cli.py harness-digest $(_HARNESS_CHECK))
	$(if $(filter release-contract,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/release-contract: NOT RUN ===",$(CI_STEP) --stage release release-contract python3 scripts/release-contract.py)
	$(if $(filter release-contract-tests,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/release-contract-tests: NOT RUN ===",$(CI_STEP) --stage release release-contract-tests python3 scripts/test-class-python.py test-release-contract.py "$(BASE_EVIDENCE)/test-release-contract.py.xml")
	$(if $(filter dev-release-tests,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/dev-release-tests: NOT RUN ===",$(CI_STEP) --stage release dev-release-tests python3 scripts/test-class-python.py test-dev-release.py "$(BASE_EVIDENCE)/test-dev-release.py.xml")
	$(if $(filter release-resolution,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/release-resolution: NOT RUN ===",$(CI_STEP) --stage release release-resolution python3 scripts/test-class-python.py test-release-resolve.py "$(BASE_EVIDENCE)/test-release-resolve.py.xml")
	$(if $(filter changelog-notes-tests,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/changelog-notes-tests: NOT RUN ===",$(CI_STEP) --stage release changelog-notes-tests python3 scripts/test-class-python.py test-changelog-notes.py "$(BASE_EVIDENCE)/test-changelog-notes.py.xml")
	$(if $(filter changelog-notes,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/changelog-notes: NOT RUN ===",$(CI_STEP) --stage release changelog-notes python3 scripts/changelog-notes.py --check)
	$(if $(filter quarantine-scan-tests,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/quarantine-scan-tests: NOT RUN ===",$(CI_STEP) --stage release quarantine-scan-tests python3 scripts/test-class-python.py test-test-quarantine.py "$(BASE_EVIDENCE)/test-test-quarantine.py.xml")
	$(if $(filter af-pin-tests,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/af-pin-tests: NOT RUN ===",$(CI_STEP) --stage release af-pin-tests python3 scripts/test-class-python.py test-af-pin.py "$(BASE_EVIDENCE)/test-af-pin.py.xml")
	$(if $(filter af-pin,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/af-pin: NOT RUN ===",$(CI_STEP) --stage release af-pin env AF_PIN_TARGET_BASE="$${AF_HARNESS_PR_BASE-}" AF_PIN_PUBLISHED_REPO="$${AF_PIN_PUBLISHED_REPO-}" python3 scripts/af-pin.py --check)
	$(if $(filter telemetry-contract,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/telemetry-contract: NOT RUN ===",$(CI_STEP) --stage release telemetry-contract python3 -I scripts/test-performance.py --module test_telemetry_bench_contracts)

# Offline advisory orchestration checks against the native inspection fixture, the pull
# request description check against the `af task report` renderer's fixture (ADR-0142),
# performance schema parity (ADR-0162), and the guarded kernel experiments' protected-harness
# digest against the staged policy and any installed guarded measure (ADR-0185).
preflight-check: aflip-check
	$(CI_STEP) --stage preflight ci-disk python3 scripts/test-ci-disk.py
	$(CI_STEP) --stage preflight ci-rustc-wrapper python3 scripts/test-ci-rustc-wrapper.py
	$(CI_STEP) --stage preflight cargo-mirror python3 scripts/test-cargo-mirror.py
	$(CI_STEP) --stage preflight ci-cache-gc python3 scripts/test-ci-cache-gc.py
	$(CI_STEP) --stage preflight adr-catalog python3 scripts/test-adr.py
	$(CI_STEP) --stage preflight task-preflight python3 scripts/test-task-preflight.py
	$(CI_STEP) --stage preflight prereqs python3 scripts/test-prereqs.py
	$(CI_STEP) --stage preflight gate-owner python3 scripts/test-gate-owner.py
	$(CI_STEP) --stage preflight worker-admission python3 scripts/test-worker-admission.py
	$(CI_STEP) --stage preflight nextest-gate python3 scripts/test-nextest-gate.py
	$(CI_STEP) --stage preflight stress-proof python3 scripts/test-stress-proof.py
	$(CI_STEP) --stage preflight test-time-report python3 scripts/test-test-time-report.py
	$(CI_STEP) --stage preflight provider-auth-host python3 scripts/test-provider-auth-host.py
	$(CI_STEP) --stage preflight pi-host python3 scripts/test-pi-host.py
	$(CI_STEP) --stage preflight task-wake-probes python3 scripts/test-task-wake-probe.py
	$(CI_STEP) --stage preflight pr-report python3 scripts/test-check-pr-report.py
	$(CI_STEP) --stage preflight pr-lines python3 scripts/test-pr-lines.py
	$(CI_STEP) --stage preflight test-classes python3 scripts/test-class-python.py test-test-classes.py "$(BASE_EVIDENCE)/test-test-classes.py.xml"
	$(CI_STEP) --stage preflight release-attestation python3 scripts/test-release-attestation.py
	$(CI_STEP) --stage preflight bench-build-linker python3 scripts/test-class-python.py test-bench-build-linker.py "$(BASE_EVIDENCE)/test-bench-build-linker.py.xml"
	$(CI_STEP) --stage preflight ci-negative-drills python3 scripts/test-class-python.py test-ci-negative-drills.py "$(BASE_EVIDENCE)/test-ci-negative-drills.py.xml"
	$(CI_STEP) --stage preflight test-catalog python3 scripts/test-classes.py audit
	$(CI_STEP) --stage preflight workspace-fixtures python3 scripts/test-workspace-fixtures.py
	$(CI_STEP) --stage preflight performance-schemas python3 scripts/performance/schemas.py
	$(CI_STEP) --stage preflight performance-kernel-harness python3 scripts/performance/cli.py harness-digest $(_HARNESS_CHECK)

.PHONY: aflip-check
aflip-check:
	$(CI_STEP) --stage preflight aflip-registry python3 -I -B docs/aflip/aflip.py check --json
	$(CI_STEP) --stage preflight aflip-registry-tests python3 -I -B docs/aflip/test_aflip.py -v

# Credential-free GitHub adapter and manual merge watcher integration belong after the Rust build/test
# receipt. Selective gates run the same script in its audited e2e class.
.PHONY: scenario-python-tests
scenario-python-tests: test
	$(CI_STEP) --stage tests scenario-github-adapter python3 scripts/test-scenario-github-adapter.py
	$(CI_STEP) --stage tests scenario-git-workspace python3 scripts/test-scenario-git-workspace.py
	$(CI_STEP) --stage tests scenario-merge-watch python3 scripts/test-scenario-merge-watch.py

# The laboratory suite executes tests, so it belongs after the real Rust build receipt,
# under the test deadline (ADR-0231). Depending on test also enforces this with parallel make;
# standalone make test retains its Rust-only behavior and both runner modes.
.PHONY: perf-python-tests
perf-python-tests: test
	$(CI_STEP) --stage tests performance-lab python3 scripts/test-performance.py
	$(CI_STEP) --stage tests workspace-fixture-benchmark python3 scripts/test-workspace-fixture-benchmark.py

# Linux validation runs both targets with -k so a failure still leaves both diagnostics.
# The std-only source guard is also included in the full af-process rusage suite.
.PHONY: telemetry-artifact-policy child-reap-policy
telemetry-artifact-policy:
	python3 -I scripts/test-performance.py --module test_workflow

child-reap-policy:
	@set -eu; scratch=$$(mktemp -d "$${TMPDIR:-/tmp}/af-reap-policy.XXXXXX"); trap 'rm -rf "$$scratch"' EXIT; \
	  CARGO_MANIFEST_DIR="$(CURDIR)/crates/af-process" rustc --edition=2024 --test \
	    crates/af-process/tests/support/rusage_source_policy.rs -o "$$scratch/source-policy"; \
	  AF_WORKSPACE_ROOT="$(CURDIR)" "$$scratch/source-policy" --exact every_child_reap_outside_af_process_is_locked

# Shared selective entry points. Full `check` above is what main validation, unbound releases
# and `make check` run; the Task gate runs `scripts/verify.sh --profile task` (configured in
# `.config/task-gate.json`) and every pull request defaults to the fast selection (ADR-0239). Labels are
# JSON data in a file; no Make/shell expansion of label strings is permitted.
.PHONY: base-check check-fast check-full check-classes task-gate-check test-plan perf-feature-tests perf-kernel-measure
TEST_PLAN ?= target/test-classes/plan.json
TEST_LABEL_FILE ?=
base-check: release-check aflip-check
	$(CI_STEP) --stage preflight gate-owner python3 scripts/test-class-python.py test-gate-owner.py "$(BASE_EVIDENCE)/test-gate-owner.py.xml"
	$(CI_STEP) --stage preflight test-classes python3 scripts/test-class-python.py test-test-classes.py "$(BASE_EVIDENCE)/test-test-classes.py.xml"
ifeq ($(filter task-local-check,$(MAKECMDGOALS)),)
	$(CI_STEP) --stage preflight test-catalog python3 scripts/test-classes.py audit
endif

# Run before a PR changing scripts/performance/, crates/af-runtime/examples/perf-probe/,
# crates/af-runtime/build.rs, the experiment runtime, or kernel receipts (ADR-0252).
perf-kernel-measure:
	$(CI_STEP) --stage tests perf-kernel-measure cargo nextest run --workspace --locked --profile ci --run-ignored only -E 'test(=perf_kernel_measure::guarded_kernel_experiments_measure_one_judged_sample)'

perf-feature-tests:
	$(CI_STEP) --stage tests test-perf-trace cargo test --locked -p af-contracts --features perf-trace,perf-calibration --lib perf_
	$(CI_STEP) --stage tests test-perf-calibration cargo test --locked -p af-runtime --features perf-calibration --test perf_probe calibration_build


test-plan:
	python3 scripts/test-classes.py plan --context local $(if $(TEST_LABEL_FILE),--event "$(TEST_LABEL_FILE)",) --output "$(TEST_PLAN)"

check-fast:
	python3 scripts/test-classes.py plan --context local --label release:fast --output "$(TEST_PLAN)"
	$(MAKE) check-classes

check-full:
	python3 scripts/test-classes.py plan --context local --label release:full --output "$(TEST_PLAN)"
	$(MAKE) check-classes

check-classes: base-check fmt lint
	python3 scripts/test-classes.py execute --plan "$(TEST_PLAN)" --threads $(TEST_THREADS)

ifneq ($(filter task-gate-check,$(MAKECMDGOALS)),)
ifneq ($(filter-out task-gate-check test-build,$(MAKECMDGOALS)),)
$(error task-gate-check may only be combined with test-build, got: $(MAKECMDGOALS))
endif
endif

task-gate-check: override _ACTIVE_SKIP_RELEASE_STEPS = $(if $(AF_TASK_GATE_SKIP_STEPS_FILE),$(shell test -f "$(AF_TASK_GATE_SKIP_STEPS_FILE)" && tr '\n' ' ' < "$(AF_TASK_GATE_SKIP_STEPS_FILE)" || echo __MISSING_SKIP_STEPS_FILE__),)
task-gate-check: override _HARNESS_CHECK := --development-preflight
ifeq ($(AF_TASK_GATE_SKIP_RUST),1)
task-gate-check: base-check
	python3 scripts/test-classes.py execute --plan "$(TEST_PLAN)" --threads $(TEST_THREADS) $(_HARNESS_CHECK) --skip-rust
else
task-gate-check: base-check fmt lint
	python3 scripts/test-classes.py execute --plan "$(TEST_PLAN)" --threads $(TEST_THREADS) $(_HARNESS_CHECK)
endif

# The wrapper checked formatting (where applicable) before resolving TEST_PLAN.
# Only this ordered invocation shares the successful early inventory check with
# release-check. A fresh invocation starts at preflight, regardless of target contents.
.PHONY: task-local-check task-policy-check task-contract-inventory check-config
ifneq ($(filter task-local-check,$(MAKECMDGOALS)),)
ifneq ($(MAKECMDGOALS),task-local-check)
$(error task-local-check must be the only goal)
endif
.NOTPARALLEL:
endif
task-local-check: override _ACTIVE_SKIP_RELEASE_STEPS := $(if $(AF_TASK_GATE_SKIP_STEPS_FILE),$(shell test -f "$(AF_TASK_GATE_SKIP_STEPS_FILE)" && tr '\n' ' ' < "$(AF_TASK_GATE_SKIP_STEPS_FILE)" || echo __MISSING_SKIP_STEPS_FILE__),)
task-local-check: override _HARNESS_CHECK := --development-preflight
ifeq ($(AF_TASK_GATE_SKIP_RUST),1)
task-local-check: task-policy-check task-contract-inventory base-check
	python3 scripts/test-classes.py execute --plan "$(TEST_PLAN)" --threads $(TEST_THREADS) $(_HARNESS_CHECK) --skip-rust --skip-rust-reason "$(AF_TASK_GATE_SKIP_RUST_REASON)"
else
task-local-check: task-policy-check task-contract-inventory test-build base-check lint
	python3 scripts/test-classes.py execute --plan "$(TEST_PLAN)" --threads $(TEST_THREADS) $(_HARNESS_CHECK)
endif

task-policy-check:
	$(CI_STEP) --stage preflight task-policy python3 scripts/test-classes.py policy

task-contract-inventory:
	@if [ "$(_ACTIVE_SKIP_RELEASE_STEPS)" = "__MISSING_SKIP_STEPS_FILE__" ]; then echo "missing AF_TASK_GATE_SKIP_STEPS_FILE: $(AF_TASK_GATE_SKIP_STEPS_FILE)" >&2; exit 2; fi
	$(if $(filter contract-inventory,$(_ACTIVE_SKIP_RELEASE_STEPS)),@echo "=== release/contract-inventory: NOT RUN ===",$(CI_STEP) --stage release contract-inventory python3 -I scripts/contract-inventory.py)

check-config: export AF_FOCUSED_TEST_EVIDENCE := 1
check-config: task-policy-check task-contract-inventory
	$(CI_STEP) --stage preflight test-catalog python3 scripts/test-classes.py audit
	$(CI_STEP) --stage tests contract-inventory-tests python3 scripts/test-class-python.py test-contract-inventory.py "$(BASE_EVIDENCE)/test-contract-inventory.py.xml"
	$(CI_STEP) --stage tests test-classes python3 scripts/test-class-python.py --test TaskGateConfig.test_task_gate_presets_and_checked_in_config_invariants --test TaskGateConfig.test_task_gate_schema_and_reader_reject_empty_and_unknown_labels test-test-classes.py "$(BASE_EVIDENCE)/test-test-classes.py.xml"

.PHONY: test-labels
test-labels:
	python3 scripts/test-labels.py $(if $(filter 1,$(APPLY)),--apply,)

# Fixture-only namespace probe; the production sample container keeps all capabilities dropped.
perf-dev-flow-probe:
	cargo build --locked --example perf-supervisor
	python3 -I scripts/performance/tests/contained_flow_probe.py --supervisor target/debug/examples/perf-supervisor

# Fast hermetic distributed cluster E2E suite (model workers, reviewed pipelines, replica
# lock contention, large-repo bundle bounds, and cross-host clock skew resilience).
.PHONY: e2e-distributed
e2e-distributed:
	$(CI_STEP) --stage tests e2e-distributed cargo test --locked -p af --test it e2e_distributed::

# Cheap hermetic contracts only; normal fast/full validation also runs this coverage through
# the audited functional test catalog. Build time and the warm nextest receipt stay separate.
.PHONY: contract-check
contract-check:
	python3 -I scripts/contract-inventory.py
	python3 -I scripts/test-contract-inventory.py
	cargo nextest run --workspace --locked --profile ci -E 'binary_id(=af-runner::contract_inventory) | binary_id(=af-contracts::schema_parity) | binary_id(=af-check::schema_parity) | (binary_id(=af-runner) & (test(task::reply_schema::) | test(native_failure::))) | (binary_id(=af-runner-codex::it) & test(task_worker::)) | (binary_id(=af-store) & test(contract_gate_)) | (binary_id(=af-pipeline-config) & test(provider_schema_preflight_))'
