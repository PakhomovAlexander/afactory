# ADR-2026-12-25-unified-provider-custody: Unified Provider and Shared Credential Custody for AFL

- **Status:** proposed
- **Date:** 2026-12-25

## Context

[ADR-2026-12-20-admit-afl-codex-subscription-on-one-host](2026-12-20-admit-afl-codex-subscription-on-one-host.md)
admitted bounded, read-only Codex CLI subscription execution on a single host using a host-local
authentication store. Scaling AFL across multiple hosts and providers (`codex`, `agy`, and future
isolated providers under [provider-isolation.md](../design/provider-isolation.md)) requires a
unified provider and shared credential custody architecture that addresses five requirements
without weakening AFL's fail-closed guarantees:

1. **Trusted state and secret isolation:** Clients and execution runners must never hold direct
   write access to custody coordination state, and credential backups must never retain revocable
   decryption material.
2. **Race-free revocation and fencing:** Revoking a shared credential must defeat races where an
   in-flight Custodian share release was authorized just before revocation or key zeroization,
   and runner deadlines and cutoffs must be enforced outside the untrusted execution process.
3. **Crash-safe credential renewal and rewrap:** Refreshing or rotating a credential must not lose
   rotated state, trigger a second upstream issuer exchange, or leave an unverified writer active
   after a lease expiry or controller crash.
4. **Billing safety and funding separation:** Local host credentials (`local:<alias>`) must stay
   strictly separated from shared vault credentials (`vault:<ctx>/<alias>`), distributed hard caps
   must fail closed on subscription CLIs, and post-cutoff billing observations must respect clock
   error bounds.
5. **Unmodified stock CLIs and uniform store recovery:** Execution must drive stock, unmodified
   upstream CLIs (`codex exec` and `agy`) with zero custom forks while maintaining crash-consistent
   store recovery across runs.

This ADR records the approved Unified Provider and Shared Credential Custody Revision 6 baseline
(Issue `#1367`).

## Considered Options

- **Option 1: Host-local credential replication or client/runner-writable Etcd secret storage.**
  Replicating CLI authentication trees across hosts or allowing clients/runners to write custody
  state directly into Etcd would give untrusted hosts persistent secret access, expose revocable
  keys in backups, and leave no enforceable barrier against in-flight share releases or stale
  renewal writers.
- **Option 2: Custom provider CLI forks or credential extraction into an HTTPS proxy.**
  Extracting CLI credentials into a custom transport or maintaining forked provider binaries would
  violate upstream client boundaries (already rejected in ADR-2026-12-20), create continuous
  upstream drift, and bypass native CLI credential and billing invariants.
- **Option 3: Unified threshold-custodied credential plane with authenticated runners, external
  physical fencing, and unmodified stock CLIs (Chosen).**
  Isolates custody state writes to a single HA controller capability, splits decryption keys via
  threshold cryptography across independent Custodians outside backups, enforces Two-Phase `VETO`
  and fail-closed renewal/rewrap recovery with external physical fencing, strictly separates local
  vs. vault funding namespaces, and executes stock unmodified CLIs via narrow native codecs.

## Decision

AFL adopts the Unified Provider and Shared Credential Custody Revision 6 architecture across eight
normative components.

### 1. Trusted Custody Boundary

- High-availability `af-custody-controller` (`Capability::CustodyController`) is the **sole Etcd
  writer** for `/af/v2/custody/<ctx>/*` on an RBAC-isolated custody Etcd deployment.
- The custody controller uses `HttpEtcdV3Backend` with `MVCC_GUARD_KEY` headroom accounting, and
  the custody Etcd deployment is upgradeable to a dedicated 3-voter cluster.
- Clients and runners hold **zero** Etcd write access.

### 2. Threshold Storage

- Encrypted credential revision and recovery envelopes (`<= 1 MiB`, AES-256-GCM) live in
  3-replica Cluster Artifact CAS.
- Envelope decryption material uses 2-of-3 Shamir secret sharing combined with RFC 9180 HPKE shares
  distributed across 4 Custodians.
- Custodian share decryption uses one-use keys stored strictly **outside backups** so that key
  zeroization cannot be undone by backup restoration.

### 3. Runner-Authenticated Execution and Physical Fencing

- An authenticated `ProviderRunner` (`Capability::ProviderRunner`) runs `CALL_ARM` binding
  `(runner_id, runner_ephemeral_hpke_pubkey, lease_id)` before `CALL_ACCEPT`.
- `af-custody-controller` mints one-use `share_accept_ticket`s for all active verified
  share-holding Custodians directly to the authenticated `ProviderRunner` (never to requesting
  Client B).
- Before releasing a share, each Custodian verifies:
  1. mTLS `peer == ticket.runner_id`,
  2. linearizable `live_veto_gen` and non-`veto_draining` / non-`revoked` state, and
  3. rollback-resistant `local_veto_floor`.
- Deadlines and cutoffs are enforced by an external network and process-group fencer using the
  conservative monotonic budget `floor(R*(1-e)/(1+e)) - E - Q`.
- The external fencer MUST attest physical cutoff before lease release.

### 4. RW Leases and Two-Phase `VETO` Completion Barrier

- Custody access supports `strict_serial` and opt-in `bounded_shared_read(N)` RW family leases.
- `rw_writer_pending` (gating new admissions only) is strictly separated from `veto_draining`
  (entered solely on `VETO_BEGIN` alongside `veto_gen++`).
- Because an in-flight Custodian share release can race after a Custodian's live-state read before
  key zeroization, revocation uses a synchronous **Two-Phase `VETO` completion barrier**:
  1. `VETO_BEGIN` atomically advances `veto_gen` and transitions state to `veto_draining` in
     Custody Etcd, immediately blocking all new `CALL_ARM`/`CALL_ACCEPT` and subsequent Custodian
     share redemptions.
  2. `af-custody-controller` then invokes authenticated controller-to-Custodian revocation RPCs
     requiring `>= 2-of-3` share-holding Custodians for **every non-erased wrap generation `W_m`**
     of every non-erased revision to durably advance `local_veto_floor`, drain/fence any in-flight
     share release against the revocation boundary, and zeroize `W_m`'s one-use key slots outside
     backups, **and** waits for external physical cutoff attestations from **all active runner
     leases** (covering any runner that could have received an in-flight share release before
     zeroization).
  3. Only after both the per-wrap `>= 2-of-3` Custodian durable floor+zeroization receipts and all
     active runner physical-cutoff attestations commit does `af-custody-controller` commit terminal
     `revoked` (and publish `last_effective_cutoff_rev`).

### 5. Crash-Safe Renewal and Two-Phase `REWRAP`

- Maintenance renewal runs under exclusive `MAINTENANCE_ARM -> EXCHANGE_ACCEPT`, stages encrypted
  successor `R_{k+1}` in CAS before acknowledging the native write, physically fences the writer,
  and verifies via cold-open on another runner.
- Recovery from interrupted renewals is fail-closed:
  1. If the maintenance lease expires or the controller crashes *after* `R_{k+1}` is durably staged
     in CAS, `COMMIT_RECOVERY_ACTIVATE` **MUST first establish and attest physical cutoff of the
     original renewal writer** (remaining blocked if physical cutoff cannot be proven) before
     issuing cold-check + wrap-verification-only permits (with no second issuer exchange) to
     activate `R_{k+1}` (or clean up only if `veto_gen` advanced).
  2. An unproven crash after `EXCHANGE_ACCEPT` enters `reconciliation_required` until resolved by
     qualified recovery or signed owner cleanup.
- Exclusive `REWRAP` uses two-phase commit: `REWRAP_ACTIVATE` persists verified `W_{m+1}` +
  `pending_rewrap_cleanup` before `REWRAP_RETIRE_OLD` idempotently zeroizes `>= 2` of `W_m`'s
  slots.

### 6. Billing Safety and Funding Separation

- `afl-env/2` strictly separates `local:<alias>` (local `af auth`) from `vault:<ctx>/<alias>`
  (signed `afl-trust/1` + canonical `af-controller` Grant Authority only).
- `bounded_distributed_hard_cap` fails closed before lookup on subscription CLIs.
- Same-account `ACTIVATE` preserves rotated `R_{k+1}` under `billing_hold`, adoptable via signed
  `APPROVE_BILLING` without re-login.
- Owner billing observations require post-cutoff `OBSERVE_BEGIN` and causal or skew-bounded
  `provider_ts_utc > cutoff_utc + cutoff_clock_err_ms + provider_clock_err_ms`.

### 7. Native Codecs, Linux Secret Service, and Workspace Invariants

- AFL drives stock, unmodified upstream provider CLIs with **zero custom forks**:
  - Stock unmodified `codex exec` (`CodexFileTree` + `accountId` pin).
  - Stock unmodified `agy` (`LinuxSecretService`, the simplest audited synchronous Linux
    `org.freedesktop.secrets` daemon + mandatory `payer_pool` pin).
- Workspace invariants apply across the custody and provider-interface boundary:
  - `unsafe_code = "forbid"`,
  - 100% synchronous core, and
  - zero `af-telemetry` dependency edges in `af-provider-api` and `af-provider-custody`.

### 8. Uniform Store Recovery

- Store recovery uses fenced `store-epochs/<store_id>/<run_id>`, custodian-backed
  `(run_id, store_id)` recovery keys, a `CHECKPOINT_CONFIRMED` spool release gate, and
  `REHYDRATE_RESULT`.

## Consequences

### Positive

- **Zero Etcd write surface on clients and runners:** Restricting `/af/v2/custody/<ctx>/*` writes
  to `Capability::CustodyController` and delivering `share_accept_ticket`s exclusively to
  mTLS-verified `Capability::ProviderRunner` instances prevents Client B from obtaining share
  tickets or mutating custody state.
- **Provable revocation and crash-safe rotation:** The Two-Phase `VETO` completion barrier closes
  the in-flight share-release race before terminal `revoked` is committed, while the physical-cutoff
  prerequisite on `COMMIT_RECOVERY_ACTIVATE` and two-phase `REWRAP` prevent stale writers, double
  issuer exchanges, and orphaned wrap generations.
- **Clean funding and crate boundaries:** `local:<alias>` stays isolated from `vault:<ctx>/<alias>`
  (preserving single-host ADR-2026-12-20 workflows), subscription CLIs fail closed on
  `bounded_distributed_hard_cap`, stock CLIs avoid custom forks, and `af-provider-api` /
  `af-provider-custody` remain synchronous, `unsafe_code = "forbid"`, and decoupled from
  `af-telemetry`.

### Trade-offs and Operational Requirements

- **Fail-closed liveness dependencies:** Terminal `VETO` completion blocks until both per-wrap
  `>= 2-of-3` Custodian durable floor+zeroization receipts and external physical cutoff
  attestations from all active runner leases commit, whereas `COMMIT_RECOVERY_ACTIVATE` blocks
  until physical cutoff of the original renewal writer is established and attested before issuing
  cold-check and wrap-verification-only permits. Consequently, a partitioned fencer stalls
  revocation completion and renewal recovery, an unavailable Custodian quorum stalls revocation
  completion and threshold share operations, and unproven crashes after `EXCHANGE_ACCEPT` enter
  `reconciliation_required`, rather than weakening safety.
- **Additional cluster components:** Shared custody requires operating HA `af-custody-controller`,
  an RBAC-isolated custody Etcd deployment (upgradeable to a 3-voter cluster), 3-replica Cluster
  Artifact CAS, 4 Custodians storing one-use keys outside backups, and an external network and
  process-group fencer.
- **Explicit operator resolution for holds:** Preserving `R_{k+1}` under `billing_hold` avoids
  re-login but requires signed `APPROVE_BILLING` to adopt, and `reconciliation_required` states
  require qualified recovery or signed owner cleanup.
