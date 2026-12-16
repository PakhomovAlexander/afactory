# Stage 5E focused evidence

Task 5E14 on `67c95d2fb496` remains `changes_requested` under #1390
(`issuecomment-7702679424`). Its kernel, Markdown and independent fix verification passed.
Its acceptance failed. The checks below cover the follow-up candidate in the Worker sandbox.

## Coverage

- The host's serialized result check covers an exact 65,536-byte status result at revision 10
  containing newline escaping and multibyte UTF-8, the same result plus one byte, and 70,000 ASCII state
  bytes. The test checks rollback of both mutations in a rejected batch, preservation of the
  previous revision, durable readback, replay of old and new keys, and retry with corrected input.
- Read-only tests cover a fresh scope, an existing committed snapshot while a separate
  connection has an uncommitted write, invalid existing databases, and refusal of WAL mode
  before SQLite can create sidecars. The native qualification path uses separate host
  invocations to fetch after a real mutation and to check that status leaves a fresh scope empty.
- Offline receipt tests cover native receipt v2 shape, recorded conflict and closed-stdout
  failures, successful restart reads and retries, and rejection of missing or changed exits and
  stdout or stderr evidence. Both test binaries and the Python script keep their existing
  functional catalog classifications.

## Focused run on 14 December 2026

The Linux GNU Worker used Rust 1.88.0 and nextest 0.9.132 with
`CARGO_BUILD_JOBS=2`, `CARGO_NET_OFFLINE=true`, and nextest's four-thread `ci` profile.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace --locked --profile ci --test issue_sync_ref \
  --bin issue-sync-ref-host \
  -E 'binary_id(af-connector::issue_sync_ref) | binary_id(af-connector::bin/issue-sync-ref-host)'
python3 -I scripts/test-issue-sync-ref.py -v
env AF_REFERENCE_REPORT_VERIFIER=target/debug/issue-sync-ref-verify python3 -I scripts/test-issue-sync-ref.py -v
python3 -I scripts/changelog-notes.py --check
npx --yes markdownlint-cli2@0.22.1 \
  changelog.d/afl-stage5e-issue-sync-readback.md \
  docs/design/afl-v1/STAGE-5E-FOCUSED-EVIDENCE.md \
  docs/design/afl-v1/scenarios/ext/issue-sync-ref/README.md
```

| Check | Finished UTC | Exit | Wall time | Selected | Passed | Failed | Ignored | Skipped |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Format | 14:57:20 | 0 | 9.055 s | — | — | — | — | — |
| Workspace Clippy | 14:57:21 | 0 | 0.404 s | — | — | — | — | — |
| Nextest | 14:57:06 | 0 | 98.977 s | 15 | 15 | 0 | 0 | 0 |
| Python with fixture verifier | 14:54:51 | 0 | 5.510 s | 16 | 16 | 0 | 0 | 0 |
| Python with Rust verifier | 14:57:22 | 0 | 1.835 s | 16 | 16 | 0 | 0 | 0 |
| Change note check | 14:55:33 | 0 | 0.114 s | — | — | — | — | — |
| Markdown lint | 14:55:46 | 0 | 2.254 s | — | — | — | — | — |

Nextest reported 0.198 s of test execution across the two selected binaries. The Python harness
reported 5.242 s with its fixture verifier and 1.660 s with the built Rust verifier. Markdown lint
reported zero errors across three files.

### Rust test selection

```text
af-connector::bin/issue-sync-ref-host state::tests::commits_issue_and_key_together_and_reconciles_on_restart
af-connector::bin/issue-sync-ref-host state::tests::concurrent_host_cannot_allocate_a_second_revision_before_commit
af-connector::bin/issue-sync-ref-host state::tests::failed_launch_or_invalid_response_rolls_back_all_staged_rows
af-connector::bin/issue-sync-ref-host state::tests::large_store_context_stays_within_the_batch_budget
af-connector::bin/issue-sync-ref-host state::tests::refuses_unreadable_state_and_commits_exact_status_limit
af-connector::bin/issue-sync-ref-host state::tests::status_reads_fresh_and_committed_state_without_writing
af-connector::bin/issue-sync-ref-host state::tests::status_refuses_invalid_existing_state
af-connector::bin/issue-sync-ref-host state::tests::status_refuses_wal_without_creating_sidecars
af-connector::issue_sync_ref executable_preserves_rpc_state_for_multiple_requests
af-connector::issue_sync_ref host_refuses_approved_state_that_cannot_be_fetched
af-connector::issue_sync_ref host_refuses_conflicting_keys_before_confinement
af-connector::issue_sync_ref host_refuses_unapproved_and_unkeyed_sync_before_confinement
af-connector::issue_sync_ref host_rejects_oversized_probe_input_before_launch
af-connector::issue_sync_ref public_verifier_requires_a_nonempty_confinement_mode_and_socket_denial
af-connector::issue_sync_ref reference_schemas_match_domain_pack
```

### Python test selection

```text
test_aggregate_invalidates_prior_success_on_bad_darwin_proof
test_aggregate_invalidates_prior_success_on_every_target
test_aggregate_rejects_missing_and_unexpected_target_directories
test_aggregate_requires_exact_approved_package_manifest_and_targets
test_aggregate_requires_restart_exits_and_transcripts
test_aggregator_requires_matching_receipts_and_artifacts
test_aggregator_requires_the_exact_package_bytes
test_authoritative_verifier_rejection_never_publishes_report
test_bundle_bytes_are_independent_of_the_export_host
test_extra_archive_member_is_refused_even_with_new_digest
test_import_requires_matching_bytes_and_target
test_missing_approved_inputs_remove_prior_cli_output
test_musl_cannot_use_gnu_receipt
test_numeric_booleans_cannot_qualify_or_survive_aggregation
test_qualifier_records_restart_exits_and_replays_its_receipt
test_self_consistent_replacement_cannot_change_locked_worker
```

## Host coverage

Native qualification stays on the Linux GNU, Linux musl, Apple Silicon macOS, and Windows MSVC
matrix hosts. Those jobs and live readiness are unverified by this focused run. The Linux Worker
sandbox refused this local probe with exit 1 in 0.017 s and reported
`bwrap: loopback: Failed to create NETLINK_ROUTE socket: Operation not permitted`.

```sh
bwrap --unshare-user --unshare-net --ro-bind / / -- /bin/true
```

Stage 6 remains deferred. The Task's mandatory checks, bugs and correctness reviews,
independent fix verification, and evaluation remain assigned to the supervising pipeline.

## Bounded repair follow-up on 14 December 2026

The first approved mutation now stages schema and rows in memory. The host publishes the
complete database only after the worker and connector validate the exchange. Concurrent
first writes cannot replace the winner's state. The losing exchange can retry against the
published database.

The new native integration test starts separate host processes with the actual reference
worker. It checks fresh status, a rejected first write with 70,000 ASCII bytes, a corrected
retry that commits an escaped and multibyte status result of exactly 65,536 bytes, and
readback without changing the database. It then rejects 65,537 bytes, checks that status
and the original key still replay, and exercises a corrected retry and readback.

### Follow-up commands and outcomes

The Worker used Rust 1.88.0. Cargo used `CARGO_BUILD_JOBS=2` and offline dependency
resolution. Libtest used two threads and the Python harness ran serially.

```sh
export PATH=/home/lab/.rustup/toolchains/1.88.0-x86_64-unknown-linux-gnu/bin:$PATH
export CARGO_HOME=/home/lab/.cargo CARGO_BUILD_JOBS=2
cargo test --offline --locked -p af-connector --bin issue-sync-ref-host \
  --test issue_sync_ref -- --test-threads=2
env RUSTUP_HOME=/home/lab/.rustup RUSTUP_TOOLCHAIN=1.88.0 \
  cargo clippy --offline --locked -p af-connector --all-targets -- -D warnings
rustfmt --edition 2024 --check crates/af-connector/src/bin/issue-sync-ref-host.rs \
  crates/af-connector/tests/issue_sync_ref.rs
python3 -I scripts/test-issue-sync-ref.py -v
env AF_REFERENCE_REPORT_VERIFIER=target/debug/issue-sync-ref-verify \
  python3 -I scripts/test-issue-sync-ref.py -v
python3 -I scripts/changelog-notes.py --check
export CARGO_NET_OFFLINE=true
devrec="$(python3 -I scripts/devrec_records.py)"
"$devrec" --root .config/devrec check
python3 -I scripts/test-classes.py audit
/home/lab/af-agent-bench/node-v24.22.2-linux-x64/bin/node \
  /home/lab/.npm/_npx/38d773fe1452947e/node_modules/.bin/markdownlint-cli2 \
  changelog.d/afl-stage5e-issue-sync-readback.md \
  docs/design/afl-v1/STAGE-5E-FOCUSED-EVIDENCE.md \
  docs/design/afl-v1/scenarios/ext/issue-sync-ref/README.md
bwrap --unshare-user --unshare-net --ro-bind / / -- /bin/true
```

| Check | Exit | Wall time | Selected | Passed | Failed | Ignored | Skipped |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Cargo test | 0 | 3.170 s | 18 | 17 | 0 | 1 | 0 |
| Connector Clippy | 0 | 15.942 s | — | — | — | — | — |
| Rustfmt | 0 | 0.017 s | — | — | — | — | — |
| Python with fixture verifier | 0 | 4.419 s | 16 | 16 | 0 | 0 | 0 |
| Python with Rust verifier | 0 | 2.474 s | 16 | 16 | 0 | 0 | 0 |
| Change note check | 0 | 0.054 s | — | — | — | — | — |
| DevRec check | 0 | 0.056 s | — | — | — | — | — |
| Test catalog audit | 0 | 0.219 s | — | — | — | — | — |
| Markdown lint | 0 | 0.623 s | — | — | — | — | — |
| Sandbox availability probe | 1 | 0.002 s | — | — | — | — | — |

Libtest reported 0.07 s for the host unit tests and 0.03 s for the integration
binary. The Python runs selected the 16 tests listed above. They reported 4.245 s and
2.334 s with the fixture and Rust verifiers respectively. The first host-only Cargo build
with `cargo test --offline --locked -p af-connector --bin issue-sync-ref-host -- --test-threads=2`
exited 101 after 141.839 s on a borrow-checker error before running tests. The recorded run
above includes the correction. An initial Clippy invocation without the two Rustup environment
variables exited 1 after 0.024 s when it attempted to create a directory under the isolated home.

### Follow-up Rust test selection

```text
af-connector::bin/issue-sync-ref-host state::tests::commits_issue_and_key_together_and_reconciles_on_restart
af-connector::bin/issue-sync-ref-host state::tests::concurrent_first_batches_cannot_replace_the_published_store
af-connector::bin/issue-sync-ref-host state::tests::concurrent_host_cannot_allocate_a_second_revision_before_commit
af-connector::bin/issue-sync-ref-host state::tests::failed_launch_or_invalid_response_rolls_back_all_staged_rows
af-connector::bin/issue-sync-ref-host state::tests::large_store_context_stays_within_the_batch_budget
af-connector::bin/issue-sync-ref-host state::tests::refuses_unreadable_state_and_commits_exact_status_limit
af-connector::bin/issue-sync-ref-host state::tests::status_reads_fresh_and_committed_state_without_writing
af-connector::bin/issue-sync-ref-host state::tests::status_refuses_invalid_existing_state
af-connector::bin/issue-sync-ref-host state::tests::status_refuses_wal_without_creating_sidecars
af-connector::issue_sync_ref executable_preserves_rpc_state_for_multiple_requests
af-connector::issue_sync_ref host_leaves_first_scope_empty_when_worker_cannot_launch
af-connector::issue_sync_ref host_refuses_approved_state_that_cannot_be_fetched
af-connector::issue_sync_ref host_refuses_conflicting_keys_before_confinement
af-connector::issue_sync_ref host_refuses_unapproved_and_unkeyed_sync_before_confinement
af-connector::issue_sync_ref host_rejects_oversized_probe_input_before_launch
af-connector::issue_sync_ref native_host_preserves_the_status_boundary_across_restarts (ignored locally)
af-connector::issue_sync_ref public_verifier_requires_a_nonempty_confinement_mode_and_socket_denial
af-connector::issue_sync_ref reference_schemas_match_domain_pack
```

The sandbox probe reported `bwrap: loopback: Failed to create NETLINK_ROUTE socket: Operation not permitted`.
The native boundary test remains pending on the assigned Linux GNU, Linux musl, Apple Silicon
macOS, and Windows MSVC matrix hosts. The matrix runs the exact test in each job, records its
stdout and requires the named test to pass. This focused run establishes no live readiness.

## 5E17 journal transition and #1409 integration

The [5E17 verdict][5e17-verdict] at `ff454e1f7a3b3deb59bf64bd630abff615428130` remains
`changes_requested`. The kernel and Markdown gates passed. Independent targeted fix verification
failed, and goal evaluation found the journal comparison missing from this record. The earlier
native matrix limitations and separate Mac startup evidence still apply. Stage 6 remains deferred.

### Controller journal observations

Verified control-01 ran issue sync on Linux x86_64 with Rust 1.88.0 in `task-609`, execution
`20261214T205231-5559b0`. The baseline `a028517f4ab71a79f4877cdc90cd89da1384df36` used a test
overlay that switched the journal after the real header check and before opening the database.
It retained the original connection flags and transaction behavior. The sealed
`ff454e1f7a3b3deb59bf64bd630abff615428130` ran without the overlay. Both used a real host
database and a substitute worker. These are the commands recorded in the [controller comparison][5e17-comparison].

```sh
cargo test --offline --locked --jobs 2 -p af-connector --bin issue-sync-ref-host \
  -- --test-threads=1 --exact \
  state::tests::journal_transition_between_header_check_and_open_refuses_exchange
cargo test --offline --locked --jobs 2 -p af-connector --bin issue-sync-ref-host \
  -- --test-threads=1 --exact \
  state::tests::journal_transition_on_idle_connection_refuses_without_sidecars \
  state::tests::status_refuses_wal_without_creating_sidecars \
  state::tests::refuses_unreadable_state_and_commits_exact_status_limit \
  state::tests::status_reads_fresh_and_committed_state_without_writing \
  state::tests::commits_issue_and_key_together_and_reconciles_on_restart
```

| Run | Exit | Wall time | Selected | Passed | Failed | Ignored | Filtered |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Baseline transition with overlay | 101 | 143.823 s | 1 | 0 | 1 | 0 | 9 |
| Sealed transition | 0 | 3.771 s | 1 | 1 | 0 | 0 | 11 |
| Sealed controls | 0 | 0.504 s | 5 | 5 | 0 | 0 | 7 |

- The baseline committed the WAL write and invoked the worker. A later status open was refused.
  Log SHA-256 `6d38323ac6f2518235cfb78695b7832fbc5e150c8d70593f7acd575ad25f3dab`.
  Overlay diff SHA-256 `9381c16583a1956c6561571d989b9b11b453b7a575b5a6d837cce6cbf34ac57a`.
- The sealed transition refused the write before worker invocation, preserved the database bytes
  without sidecars, and left the retry key unused and the revision at one. After restoring rollback
  mode, the test verifies revision two and replay using two fresh status subprocesses with the
  production VFS and a substitute worker. The subprocess helper retains its `subprocess-helper`
  inventory classification. Log SHA-256 `60c0ed04a7c3ab77952229220c2015a1af99a14dba5ca4bee4849c2bfec2c1bf`.
- The controls cover an idle-connection transition, WAL status refusal, the exact 65,536-byte
  serialized status limit, fresh and committed read-only status, and atomic issue and key commit
  with replay across restart. Log SHA-256 `a4defcec067464a529c9421591cb3376d7c04830f4f5d6dea9ce1ea0eb5d4635`.

### Controller podcast observations

Verified control-01 ran the podcast selection on Linux x86_64 with Rust 1.88.0 in `task-606`,
execution `20261214T204708-fbd3a3`. The integrated tree `d535dac0eba15fce8364848ce98b68996a99276f`
based on [#1409][trust-pr] failed all four checks with `E0401` at `@af/media@1.record@1`.
The private three-file diagnostic changed the escalation to use the promoted episode slug and
normalized the typed triage result. All four checks passed in that tree. The controller
comparison provides the four-test selection, results, and log hashes. It supplies no diagnostic
tree revision, elapsed times, exits, or ignored and filtered counts for these two runs.
[Controller comparison][5e17-comparison]

```sh
cargo test --offline --locked --jobs 1 -p afl-sim --lib \
  -- --test-threads=1 --exact \
  stage_5e_tests::podcast_episode_passes_100_seed_fault_injected_simulation \
  stage_5e_tests::podcast_monitor_refuses_missing_or_mismatched_delegation_before_observation \
  stage_5e_tests::podcast_granted_call_refuses_missing_delegation_before_dispatch \
  stage_5e_tests::podcast_calls_enforce_the_issued_send_limit_and_bound_event
```

The fault-injected test covers 100 seeds. The selection also includes both delegation denials
and the issued send-limit and bound-event check. The before log SHA-256 is
`c7f43bd8f4ced1e5b4f48da13971d5cbe0da289c28f8ec1e12702c62780e8e21` and the diagnostic log SHA-256 is
`2747e80c06f75ea00a285406fb5d9903d003b4c34a218c92dd9255ae727716d9`. The private comparison is
diagnostic evidence. This candidate still requires independent AF verification and the mandatory
pipeline checks, bugs and correctness reviews, and evaluation. These focused checks carry no
release qualification credit.

### Worker check on the integrated candidate

The Task identifies the provided 5E17 integration base as protected main `5aacab6e472f`.
The Worker used Linux x86_64 GNU, Rust 1.88.0, and nextest 0.9.132 with the four-thread `ci`
profile. The exact filter selects the controller's four podcast tests and six journal tests,
plus a new podcast test that changes the triage output timestamp by one second and requires
the existing `E0506` endorsement refusal. The new test inherits `afl-sim`'s functional
classification. The journal transition test invokes its helper in two fresh subprocesses.

```sh
export CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=2
cargo nextest run --workspace --locked --profile ci \
  --exclude af-provider-api --exclude af-contracts --exclude af-parallel --exclude af-process \
  --exclude af-extension --exclude af-store --exclude af-source-git --exclude af-source-issue \
  --exclude af-check --exclude af-redact --exclude af-runner --exclude af-sandbox \
  --exclude af-graph --exclude af-runtime --exclude af-pipeline-config --exclude af-attempt \
  --exclude af-runner-pi --exclude af-runner-codex --exclude af-runner-claude \
  --exclude af-runner-antigravity --exclude af-runner-kimi-cli --exclude af-telemetry \
  --exclude af-scenario --exclude af-project --exclude afl-lang --exclude afl-ir \
  --exclude af --exclude afl-engine --exclude af-gateway --lib --bin issue-sync-ref-host \
  -E '(binary_id(=afl-sim) & test(/^stage_5e_tests::podcast_(episode_passes_100_seed_fault_injected_simulation|monitor_refuses_missing_or_mismatched_delegation_before_observation|granted_call_refuses_missing_delegation_before_dispatch|calls_enforce_the_issued_send_limit_and_bound_event|triage_refuses_a_changed_endorsed_timestamp)$/)) | (binary_id(af-connector::bin/issue-sync-ref-host) & test(/^state::tests::(journal_transition_between_header_check_and_open_refuses_exchange|journal_transition_on_idle_connection_refuses_without_sidecars|status_refuses_wal_without_creating_sidecars|refuses_unreadable_state_and_commits_exact_status_limit|status_reads_fresh_and_committed_state_without_writing|commits_issue_and_key_together_and_reconciles_on_restart)$/))'
```

The Worker run finished at `2026-12-14T21:31:38Z`, exited 0, and took 340.240 s including the
build. Nextest reported 0.815 s of test execution across two binaries. All 11 selected tests
passed, with zero failures or selected ignored tests. The filter skipped 25 tests and one binary.
The Worker also checked the mirrored `.afl` files byte for byte.

[5e17-verdict]: https://github.com/PakhomovAlexander/afactory/issues/1390#issuecomment-7713412409
[5e17-comparison]: https://github.com/PakhomovAlexander/afactory/issues/1390#issuecomment-7713994493
[trust-pr]: https://github.com/PakhomovAlexander/afactory/pull/1409
