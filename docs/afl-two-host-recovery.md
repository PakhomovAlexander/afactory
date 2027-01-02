# AFL Two-Host Recovery Qualification Runbook

> **Internal release qualification runbook (GA 28 and GA 32).** This document governs repeatable
> internal distributed recovery verification using
> [`scripts/durability-e2e/afl_two_host_recovery.py`](../scripts/durability-e2e/afl_two_host_recovery.py)
> and its unit/negative-control suite
> [`scripts/durability-e2e/test_afl_two_host_recovery.py`](../scripts/durability-e2e/test_afl_two_host_recovery.py).
> It is **not** a public recovery demo or end-user tutorial (GA 10 remains excluded).

## Purpose and Scope

Manual two-machine runs cannot provide repeatable, auditable release evidence across successor
releases. The GA 22 automation suite standardizes two-host AFL recovery qualification around the
installed runtime contracts so an independent infrastructure verifier can re-run the exact same
failure matrix on every release candidate (GA 28) and final published download (GA 32) within
approved test capacity.

### Aligned Runtime Contracts

- **Remote pool client and signed receipts**
  ([`crates/afl-engine/src/pool.rs`](../crates/afl-engine/src/pool.rs),
  [`crates/afl-engine/src/pool_worker.rs`](../crates/afl-engine/src/pool_worker.rs)):
  `afl-env/1` remote pool dispatch (`GET /v1/worker/status`, `POST /v1/worker/lease`,
  `POST /v1/worker/lease/release`, `POST /v1/worker/dispatch`,
  `GET /v1/worker/reconcile/<idempotency_key>`), Ed25519-signed lease grants
  (`afl/remote-worker-lease-grant@1`) and dispatch results
  (`afl/remote-worker-dispatch-result@1`), mandatory `launch.lock`, and the 12 GiB minimum free
  disk floor (`MANDATORY_MIN_FREE_DISK_BYTES`).
- **Provider and suspended-call reconciliation**
  ([`crates/af/src/lang/lifecycle/provider.rs`](../crates/af/src/lang/lifecycle/provider.rs)):
  `ProviderAdapter::reconcile_with_usage` resolves interrupted remote dispatches through
  `reconcile_remote_pool_call` without blind resubmission. Unknown outcomes
  (`Observation::Unknown`) stop safely as `unresolved_safe_stop` without replay and are never
  marked recovered.
- **Dedicated fenced Etcd coordinator**
  ([`crates/afl-engine/src/cluster/coordinator.rs`](../crates/afl-engine/src/cluster/coordinator.rs),
  [`crates/afl-engine/src/cluster/mvcc.rs`](../crates/afl-engine/src/cluster/mvcc.rs)):
  monotonic `OwnerFence (owner_id, owner_epoch, gen)` takeover and stale-writer rejection,
  dedicated `/af/v2/` keyspace revision-floor guard (`/af/v2/cluster/mvcc_guard`), post-commit
  revision-drift alarm (`AFL Etcd post-commit revision drift:`), and Merkle/compaction projection
  recovery.

### Authority Boundaries and Qualification Rules

1. **Mock fixture mode never qualifies a release.** `--mode mock` verifies the harness,
   cryptographic Ed25519 verification, failure matrix judge, clean-state reset, owned-fixture-only
   cleanup, and redaction leak scanner locally. It always emits `release_qualifying: false`.
2. **Live mode fails closed (`exit 2`, `BLOCKED`).** Running `--mode live` without two distinct
   authorized hosts, pinned Ed25519 verifying keys, an approved capacity grant, and an executable
   host driver exits `2` (`verdict: "BLOCKED"`, `release_qualifying: false`) before touching any
   remote host or network endpoint.
3. **Never touch historical Stores or production hosts.** Every trial uses an isolated Store,
   fresh run identity, fresh idempotency key, and disposable effect witness tagged under an
   explicit owned prefix.

## Two-Host Topology and Transport Contract

Live qualification requires a topology JSON document (`schema: "af-two-host-recovery-topology/1"`)
supplied via `--topology`. Although `pool.rs` parses both `http://` and `unix://` endpoints for
local testing, two-host release qualification strictly enforces the following boundaries:

| Requirement | Accepted | Refused (Fail Closed) |
| --- | --- | --- |
| Machine identities | Two distinct `host_id`, `hostname`, `machine_id`, and `boot_id` values across coordinator and worker | Identical `machine_id`, `boot_id`, `hostname`, `host_id`, or endpoint aliasing the coordinator address (including IPv4-mapped IPv6 `[::ffff:...]`) |
| Transport endpoint (`worker.endpoint`) | Non-loopback `http://host:port` over an isolated authenticated network (WireGuard / mTLS tunnel / isolated VLAN), matching `crates/afl-engine/src/pool.rs:1463-1550` | `unix://`, `unix:`, `https://` (rejected by `pool.rs`), `ssh://`, `user@host:`, canonical or non-canonical loopback (`127.0.0.0/8`, `127.1`, `2130706433`, `0x7f000001`, `0177.0.0.1`, `localhost`, `::1`, `::ffff:127.0.0.1`), link-local (`169.254.0.0/16`, `fe80::/10`), unspecified (`0.0.0.0`, `::`), `example.com`/`.invalid`, IPv6 zone IDs, missing port, embedded credentials |
| Transport authentication | `isolated_network: true`, `authenticated: true`, `auth_mode` in `wireguard_pinned_ed25519`, `mtls_pinned_ed25519`, `isolated_vlan_pinned_ed25519` | Unauthenticated transport, non-isolated network, or unknown `auth_mode` |
| Worker signing key | Base64-encoded 32-byte Ed25519 verifying key pinned identically in `worker.verifying_key` and `pool.worker_verifying_key` | Missing key, mismatched pin, invalid base64, or invalid curve point |
| Pool safety floors | `dispatch_mode: "remote"`, `require_launch_lock: true`, `min_free_disk_bytes >= 12 GiB`, worker OS in `os_targets`, `max_lanes >= 1` | `"local"` fallback, `require_launch_lock: false`, free disk below 12 GiB, OS mismatch |
| Runtime pin parity | Both coordinator and worker match `runtime.af_version` and pinned per-`os-arch` SHA-256 binary digest | Unpinned binary, version drift, or digest mismatch |
| Disposable effect witness | Independent ledger (`independent_ledger: true`) with explicit `owned_prefix` | Shared volatile state or missing owned resource prefix |
| Etcd coordination | Either `etcd.advertised: false` (explicit boolean; explicitly recorded as `excluded`) or `advertised: true` with `dedicated_cluster: true`, `fenced_keyspace: true`, `keyspace_prefix: "/af/v2/"`, and non-loopback `http://` or `https://` endpoints | Non-object `etcd`, non-boolean `advertised`, advertised Etcd on a shared or unfenced cluster, wrong keyspace prefix, loopback/link-local endpoint, or silent omission |

## Failure Matrix

All five core trials run in deterministic order with a clean-state reset before each trial and
owned-fixture-only cleanup afterward. Trial 6 runs whenever Etcd coordination is advertised and is
explicitly recorded as `excluded` (never passed) when unadvertised.

| # | Trial ID | Fault / Scenario | Required Observations & Hard Invariants | Failure Triggers |
| --- | --- | --- | --- | --- |
| 1 | `placement_and_wrong_target_rejection` | Missing pool target, ineligible target (label/OS/fingerprint/disk), and valid two-host run | Missing target fails closed (`UnknownPool`, 0 dispatches, 0 commits, no local fallback); ineligible target fails closed with typed pool refusal and no local fallback; valid run spans two distinct `machine_id`/`boot_id` hosts under one `run_id` with input digest parity, verified Ed25519 lease & dispatch receipts, `witness_commits == 1`, `settlement_count == 1`, `resubmission_count == 0` | Any local fallback, wrong-target execution, missing/invalid signature, duplicate commit, or single-host identity |
| 2 | `connection_loss_mid_run` | Isolated transport connection severed mid-dispatch and restored within bounded deadline | `fault_witnessed == true`, distinct host identities, bounded `0 < recovery_elapsed_s <= max_recovery_s`, reconciliation via `crates/afl-engine/src/pool.rs::reconcile_remote_pool_call`, valid signed receipts, `witness_commits == 1`, `settlement_count == 1`, `resubmission_count == 0` | Unwitnessed fault, recovery timeout, resubmission, duplicate commit, double settlement, or bad signature |
| 3 | `worker_restart_mid_run` | Remote worker process killed and restarted mid-run under pinned runtime & verifying key | `fault_witnessed == true`, `worker_pid_before != worker_pid_after`, lease fencing and `launch.lock` verified, Ed25519 lease grant & dispatch result verified against pinned key, bounded recovery, `witness_commits == 1`, `settlement_count == 1`, `resubmission_count == 0` | Same worker PID, missing/invalid lease or dispatch signature, tampered `result_digest`, duplicate commit, or resubmission |
| 4 | `coordinator_restart_mid_run` | Coordinator process killed mid-run while remote worker retains durable signed receipt | `fault_witnessed == true`, `coordinator_pid_before != coordinator_pid_after`, `run_id_before == run_id_after`, `persisted_remote_target_recovered == true`, `manual_resubmit_used == false`, reconcile without resubmission, valid signed receipts, `witness_commits == 1`, `settlement_count == 1` | Same coordinator PID, run ID drift, manual resubmit, duplicate commit, or invalid signature |
| 5a | `lost_reply_after_commit` (`reconciled_suspended_call`) | Suspended call (`status == "suspended_call"`); external effect witness commits, then reply is dropped | Reconciled through `crates/af/src/lang/lifecycle/provider.rs::reconcile_with_usage`, `reconcile_observation == "Completed"`, `outcome == "recovered"`, `replay_attempted == false`, valid signed receipts, `witness_commits == 1`, `settlement_count == 1`, `resubmission_count == 0` | Duplicate commit (`witness_commits == 2`), double settlement, replay attempt, or missing provider reconcile path |
| 5b | `lost_reply_after_commit` (`ambiguous_unresolved_safe_stop`) | Suspended call reply dropped and witness observation returns `Observation::Unknown` | `outcome == "unresolved_safe_stop"`, `marked_recovered == false`, `replay_attempted == false`, `resubmission_count == 0`, `witness_commits <= 1`, `exposure_preserved == true` | **Any** attempt to mark an ambiguous case `recovered`, any replay/resubmission, duplicate write, or dropped exposure |
| 6 | `etcd_fenced_coordinator` (conditional) | Dedicated fenced Etcd coordinator qualification when `etcd.advertised == true` | (1) `takeover`: strictly monotonic `new_owner_epoch > old_owner_epoch` on distinct owner; (2) `stale_writer_fencing`: stale epoch rejected with `post_takeover_stale_mutations == 0`; (3) `revision_drift_alarm`: `AFL Etcd post-commit revision drift:` emitted while preserving committed write; (4) `projection_recovery`: cold projection, Merkle root, and compaction cursor match authoritative state | Shared/unfenced Etcd cluster, silent exclusion when advertised, stale writer accepted, missing drift alarm, corrupted write, or projection mismatch |

## Clean-State Reset and Owned-Fixture Cleanup

Every trial must confirm both endpoints of resource hygiene:

1. **Pre-trial clean reset (`pre_trial_clean_reset: true`)**: initialize a fresh isolated Store,
   fresh witness ledger namespace, fresh worker receipt store, and fresh idempotency key under
   the topology's `witness.owned_prefix`.
2. **Post-trial owned-only teardown (`cleanup_confirmed: true`)**: destroy **only** resources
   owned by that trial prefix, confirm `leftover_owned_resources` is empty, confirm
   `non_owned_touched` is empty, and verify the non-owned sentinel integrity check passed. Any
   leftover owned fixture or any modification to a non-owned resource fails the trial.

## Redacted Evidence Bundle Format

The suite emits a canonical JSON document with schema `af-two-host-recovery-evidence/1`:

- **Top-level fields**: `schema`, `revision` (`GA-20261229.2`), `mode` (`mock_fixture` or `live`),
  `verdict` (`PASS`, `FAIL`, or `BLOCKED`), `exit_code` (`0`, `1`, or `2`),
  `release_qualifying` (`true` **only** on a passing live run), `generated_utc`, `runtime_pin`,
  `topology_summary`, `topology_violations`, `blockers`, `failure_matrix`, `trials`,
  `claims_scope`, `redaction_audit`, and `human_summary`.
- **Host redaction and offline signature verification**: raw machine IDs, boot IDs, and
  transport endpoint hosts are replaced with SHA-256 digests (`coordinator_machine_id_sha256`,
  `worker_machine_id_sha256`, `coordinator_boot_id_sha256`, `worker_boot_id_sha256`,
  `transport_host_sha256`) so the bundle proves two-host separation without exposing private
  addresses. `topology_summary` retains the **public** base64 Ed25519 `worker_verifying_key`
  (cross-checked against `pinned_worker_key_sha256`) and `worker_fingerprint`, and each core trial
  retains redacted verifiable `worker_evidence` (`input_sha256`, `adapter_digest`,
  `idempotency_key`, `usage`, signed `lease_grant`, and signed `dispatch_receipt`) so
  `--verify-bundle` cryptographically re-verifies every worker signature, cross-checks `trials`
  1:1 against `failure_matrix`, and enforces `claims_scope` and `topology_summary` invariants
  offline.
- **Leak scanner (`redaction_audit`)**: recursively strips sensitive keys (`secret`,
  `private_key`, `signing_key`, `bearer`, `password`, `authorization`, `api_key`, `credential`,
  `cookie`, `email`, `personal_address`) and patterns (PEM private keys, Bearer/API tokens,
  `/Users/...`, `/home/...`, `/private/var/...`, `C:\Users\...`, `file:///...`, `ssh://...`,
  email addresses), then independently rescans the entire serialized bundle. Any detected leak
  forces `verdict: "FAIL"` and `release_qualifying: false`.

## Running the Suite

### 1. Local Unit Tests and Adversarial Negative Controls

```sh
python3 -I -B scripts/durability-e2e/test_afl_two_host_recovery.py -v
python3 -I -B scripts/test-classes.py audit
```

### 2. Local Mock Fixture Run (Non-Qualifying Harness Verification)

```sh
python3 -I -B scripts/durability-e2e/afl_two_host_recovery.py \
  --mode mock \
  --etcd-advertised \
  --output /tmp/ga22-mock-bundle.json \
  --summary-md /tmp/ga22-mock-matrix.md

python3 -I -B scripts/durability-e2e/afl_two_host_recovery.py \
  --verify-bundle /tmp/ga22-mock-bundle.json
```

### 3. Fail-Closed Live Mode Preflight Check

Without an authorized two-host topology, pinned keys, approved capacity grant, and live driver,
`--mode live` exits `2` (`BLOCKED`, `release_qualifying: false`):

```sh
python3 -I -B scripts/durability-e2e/afl_two_host_recovery.py --mode live
# Expected exit code: 2
```

### 4. Live Release Qualification (GA 28 and GA 32 Only)

Execute only inside an owner-approved GA 28 or GA 32 test window on two clean, distinct,
authorized hosts running the exact pinned release manifest from GA 24 (or final signed downloads
in GA 32):

```sh
python3 -I -B scripts/durability-e2e/afl_two_host_recovery.py \
  --mode live \
  --topology /private/ga28/two-host-topology.json \
  --driver /private/ga28/live-two-host-driver \
  --output /private/ga28/evidence/two-host-recovery-bundle.json \
  --summary-md /private/ga28/evidence/failure-matrix.md

python3 -I -B scripts/durability-e2e/afl_two_host_recovery.py \
  --verify-bundle /private/ga28/evidence/two-host-recovery-bundle.json
```

#### Live Driver Protocol Contract

The executable supplied via `--driver` receives one trial ID as `argv[1]` and a JSON request on
`stdin` (`schema: "af-two-host-recovery-driver-request/1"`, `trial_id`, `topology`). It executes
that single trial on the two authorized hosts against the pinned `af` binary, resets clean state
beforehand, destroys only trial-owned fixtures afterward, and writes one JSON observation object
to `stdout`. Non-zero exits, timeouts, or malformed JSON fail the trial closed.

## Handoff Checklist for GA 28 and GA 32

- [ ] Confirm approved test-capacity grant (`capacity_grant.status == "approved"`) and two clean,
  distinct authorized VMs with `free_disk_bytes >= 12 GiB` and isolated authenticated HTTP
  transport.
- [ ] Pin the exact GA 24 candidate manifest (GA 28) or anonymously downloaded, signature-verified
  release assets (GA 32) on both coordinator and worker hosts.
- [ ] Run `--mode live` and confirm exit code `0`, `verdict: "PASS"`, `release_qualifying: true`,
  and `redaction_audit.clean: true`.
- [ ] Run `--verify-bundle` independently from a clean host and attach the redacted JSON bundle
  and Markdown failure matrix to the GA 28 / GA 32 qualification receipt.
- [ ] Explicitly record `etcd_coordination_qualified: false` (excluded) whenever Etcd
  coordination is not advertised in the release support matrix.
