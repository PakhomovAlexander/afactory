# Isolate model Provider additions so a new Provider is small and self-contained

## Context & Evidence (PR #1258)

Adding Antigravity (`agy`) as a fourth model Provider in #1258 touched **280 files (+5,368 / -1,132)**, even though the new provider implementation and its dedicated tests were only **5 files (+2,528)**:

| Bucket | Files | Lines |
|---|---:|---:|
| New Antigravity provider code + dedicated tests (`af-runner-antigravity`, `providers/antigravity.rs`, `provider_antigravity.rs`) | 5 | +2,528 / -0 |
| `schemas/*.json` version cascade | 97 | +1,393 / -520 |
| Existing tests & fixtures (mostly schema version bumps) | 96 | +516 / -347 |
| `crates/af/src/providers/*` dispatch & plumbing | 8 | +460 / -117 |
| Other `crates/af/src/*` & workspace crates (`af-contracts`, `af-runner`, `af-telemetry`, `af-pipeline-config`, `af-runtime`, `af-store`, `af-graph`) | 45 | +247 / -88 |
| Scripts, docs, ADR, manifests | 29 | +224 / -60 |

Of the 280 touched files, **275 (98%)** lay outside the 5 dedicated Antigravity implementation files. Counting only the schema-cascade, test/fixture bump, and cross-crate dispatch/plumbing buckets (97 + 96 + 8 + 45 = **246 of 280 files, ~88%**; excluding the 29 docs, ADR, script, and manifest files), most of the PR's file footprint was cross-cutting churn caused by five architectural coupling points rather than Antigravity-specific logic. This makes every new provider slow to add, high-conflict on rebase, and prone to subtle drift bugs (for example, #1258 hit a redaction miss because Antigravity's NDJSON stream parser had to be implemented twice—once in `af-runner-antigravity` and once in `af-telemetry`—and a real-CLI `--settings` bug that fake-CLI tests missed).

---

## Root Causes

### 1. Closed Provider schemas, provider-specific branches in `task-contracts`, and monolithic URN fanout (~193 files)
- Five Provider-facing JSON Schemas (`provider-registry`, `provider-status`, `provider-models`, `provider-detect`, `provider-setup`) carry closed `provider_kind` enums (and `provider-auth-v1.json` separately restricts auth-handoff kinds to Claude and Codex).
- `schemas/task-contracts-v5.json` already uses an open `$defs/name` rule for `provider_kind`, but embeds provider-name-keyed conditional branches (lines 1506–1608) requiring Pi SDK authority and permitting Antigravity's honestly unavailable principal. `WorkerExecutionV3::validate` (`crates/af-contracts/src/task/plan.rs`) mirrors those branches.
- Adding `"antigravity"` required bumping `task-contracts` v4→v5, persisted `ExecutionPlan@4→@5`, `task-inspection` v22→v23, `task-provider-admission` v4→v5, and all five Provider schemas.
- Because ~80 unrelated Task schemas (`task-diff`, `task-gc`, `task-findings`, `task-cancel-request`, etc.) `$ref` `urn:af:schema:task-contracts:N#/...`, adding a provider forced rewriting ~97 schema files, ~96 test/fixture files, 12 Python files under `scripts/`, and 2 Python files under `fixtures/`—and invalidated existing `~/.config/af/providers.toml` registries (pinned to exact `version = 5`) and Stores under ADR-0145.
- Many tests and harness scripts hardcode schema versions directly (`version = 4`, `urn:af:schema:task-inspection:22`) rather than sourcing a single constant.

### 2. Scattered `match kind` dispatch in `crates/af/src/providers/` (`providers.rs` is ~8.5k lines)
- There is no unified provider driver abstraction. Adding a provider requires adding match arms across ~15–20 switches spread over 8 files in `crates/af/src/providers/` (`providers.rs`, `detect.rs`, `models.rs`, `task.rs`, `compatibility.rs`, `installation.rs`, `auth_handoff/adapter.rs`, `auth_handoff/guard.rs`) plus `cli.rs`, `doctor.rs`, `model_failures.rs`, and `main.rs` (including a closed `clap::ValueEnum` and second conversion at `crates/af/src/main.rs:1433–1439`).
- Declarative metadata (binary/SDK transport, install/docs hints, discovery eligibility, default/sibling auth dirs, env overrides, login marker files, reserved ambient IDs, login vs. handoff capabilities) is interleaved with machine-local orchestration (registry locking, `ProviderSpec` registration records, atomic publication, probe concurrency pool, table rendering).

### 3. Duplicated kind allowlists, hardcoded planning preflight, and duplicate stream parsers across workspace crates
- Provider-kind enums, allowlists, or literal kind checks are spread across multiple crates:
  - `crates/af-runner/src/models.rs` (`models::Kind`, effort arrays, and static vs. native catalog validation policy)
  - `crates/af-contracts/src/task/plan.rs` (`WorkerExecutionV3::validate` provider-specific authority branches)
  - `crates/af-pipeline-config/src/task/catalog.rs` (hardcodes Codex and Antigravity by literal kind at lines 1065–1071 and 1256–1279 to decide `strict_outputs` preflight)
  - `crates/af/src/providers.rs` (`ProviderKind` and reserved ambient IDs)
- Every CLI provider's NDJSON stream format is parsed **twice**: once in `crates/af-runner-<kind>/src/task.rs` and again in `crates/af-telemetry/src/stream.rs`. Keeping two parsers in sync is error-prone (and caused `step_update.conversation_id` to be missed initially in #1258).
- Provider-specific CLI error markers (e.g., Go `flag` diagnostics for `agy`) are appended to a global list in `crates/af-runner/src/cli.rs` instead of supplied by each adapter.

### 4. Duplicated subprocess lifecycle boilerplate in each `af-runner-*` crate
- `crates/af-runner-antigravity/src/task.rs` is ~1,150 lines, much of which duplicates generic CLI-stream supervision already written in `af-runner-claude` and `af-runner-codex` (process-group timeout/cancellation, bounded stderr capture/redaction, stream pumping, and `init.model` substitution verification), interleaved with genuinely provider-specific invocation, staging, confinement, and cleanup rules.

### 5. Bespoke integration tests and no opt-in live-CLI conformance harness
- Each provider writes bespoke integration tests with explicit reviewed
  [DevRec classification records](../test-classes.md#authoring-classification-records).
- Fake-CLI tests validate our assumptions rather than the real binary's flag/settings validation—live testing against real `agy 1.5.18` caught `Error: --settings: unknown setting "sandbox"`, which all fake-CLI unit and integration tests passed.

---

## Offered Proposal

Goal: make adding a future model Provider a **small, isolated change** (1 adapter crate + minimal explicit linkage/registration + ADR/docs, zero schema cascade across unrelated Task contracts for providers that fit the existing authority shapes) while preserving every AF safety, confinement, honest-accounting, and fail-closed invariant.

### Target Crate Dependency Graph (DAG, no cycles)

To avoid Cargo dependency cycles (`af-runner` already depends on `af-contracts` and `af-telemetry`; `af-runner-*` crates depend on `af-runner` and `af-telemetry`; the `af` binary depends on all `af-runner-*` crates), shared provider interfaces live in a new dependency-neutral leaf crate **`af-provider-api`** sitting below all consumers:

```text
af-provider-api              (leaf; zero workspace deps; zero af-telemetry edges)
  ├── af-provider-custody    (sync shared-custody core & native CLI codecs; unsafe_code = "forbid"; zero af-telemetry edges)
  ├── af-contracts           (uses ProviderKindId, authority shape discriminators)
  ├── af-telemetry           (uses HarnessStreamParser trait & DecodedStreamEvent; parsers injected at runtime)
  ├── af-pipeline-config     (uses ProviderCapabilities for strict-schema preflight & validation policy)
  └── af-runner              (depends on af-provider-api, af-contracts, af-telemetry, af-process;
       │                      retains ADR-0148 shared model validation & diagnostics + CliStreamWorker skeleton)
       └── af-runner-<kind>  (implements CliProtocol/SdkProtocol + HarnessStreamParser + ProviderDescriptor)
             └── af (binary) (owns machine-local ProviderSpec, registry I/O/locks, detect/add orchestration,
                              auth-handoff coordinator/guard, CLI parsing, and ALL_PROVIDERS registration table)
```

Lower-layer crates (`af-contracts`, `af-pipeline-config`, `af-telemetry`) **never** import any concrete `af-runner-*` crate, and neither `af-provider-api` nor `af-provider-custody` has any `af-telemetry` dependency edge. The compiled/registered provider allowlist and capability descriptors are passed downward from `af` via a narrow `ProviderCatalogView` / `&[&ProviderDescriptor]` at load, compile/plan, replay, and dispatch boundaries.

### Phase 1: Split `crates/af/src/providers.rs` behind narrow transport, discovery, and login/handoff capabilities (no schema break)

1. **Ownership and naming boundary**:
   - Keep `ProviderSpec` (`crates/af/src/providers.rs:229–237`) as the machine-local registration record (ID, kind, auth path, optional typed provider config). Do not overload that name for static metadata.
   - Define static **`ProviderDescriptor`** metadata and narrow adapter-facing traits in `af-provider-api` (or `af-runner`), while keeping machine-local orchestration (registry I/O, file locks, atomic publish, status/table rendering, probe pool, and grant issuance) in `crates/af/src/providers/`.
   - Register compiled providers in one central table in `af` (`ALL_PROVIDERS: &[&dyn ProviderDriver]`), and derive `--kind` CLI parsing, help, and shell completion from registered IDs instead of a closed `clap::ValueEnum` + second conversion (`crates/af/src/main.rs:1433–1439`), preserving fail-closed refusal of unknown kinds.
2. **Explicit CLI vs. SDK transport modeling (Pi support)**:
   - Model `TransportSpec::Cli(CliTransport)` and `TransportSpec::Sdk(SdkTransport)` as distinct capabilities rather than assuming every provider has a binary and `CliInvocation`.
   - Carry Pi's typed registry settings (`backend`, `sdk_entrypoint` — `crates/af/src/providers/pi.rs`, `providers.rs:2575–2581`) explicitly through setup, registry round-trips, admission, and invocation.
   - Keep Pi excluded from ambient CLI discovery (`detect.rs:291–305`), CLI compatibility checks (`compatibility.rs:40–45`), and the CLI runner skeleton, while preserving its SDK host prepare/acknowledgement handshake (`af-runner-pi/src/lib.rs`) and kernel-granted sandbox-readable roots (`af-runtime/src/task/host.rs:1003–1013`).
3. **Explicit discovery eligibility and ADR-0206 rules**:
   - Declare per-provider discovery eligibility (`AmbientCli` vs. `ExplicitConfigOnly`), marker and directory validation inputs, and reserved ambient IDs (`providers.rs:4229–4237`) on the driver contract.
   - Keep token-free status probing, canonical context deduplication, unreadable-registry preservation (unknown, never overwritten), and locked `--apply` recheck/publication in shared orchestration so `detect` and `add` share the exact same admission path.
   - The registered driver supplies the token-free CLI authentication probe. Shared orchestration
     keeps the compatibility checks, scheduling and failure handling. Registration binds the
     auth directory before the probe and rechecks that identity under the registry lock.
     Search-only auth directories remain eligible.
4. **Separate terminal login (ADR-0112) and private auth handoff (ADR-0137)**:
   - Model terminal login and private-host auth handoff as two distinct capabilities with explicit `Unsupported` cases (not one hook plus a boolean).
   - Keep action-time human authorization, private delivery, challenge-origin verification, auth-context lock ownership until child reap, deadlines, cancellation, and non-secret status publication in the shared `auth_handoff` coordinator and guard.
   - Preserve terminal-only and unsupported cases in parity fixtures; document that enabling private handoff for a new provider still requires a versioned `provider-auth` schema update if it introduces a new handoff flow.

### Phase 2: `af-provider-api` leaf, injected `HarnessStreamParser`, planning capabilities, and `CliStreamWorker` skeleton (no schema break)

The current release keeps the admitted Provider kinds and persisted contracts closed.
`af-provider-api` owns their pure capabilities, and `af-runner` applies the model
validation policy. Catalog planning checks strict reply projections for Codex and
Antigravity before Provider admission. A valid schema without a strict projection is
enforced by the kernel.

Each CLI adapter injects its native frame decoder into the bounded Telemetry tap.
`CliStreamWorker` runs the adapter's staged command and hands its complete capture
to the adapter's settlement code. The tap independently projects the frames it
received and releases pending content only after the whole-capture redaction decision.
Argv, confinement, native usage and outcome interpretation, and transcript cleanup
stay with each adapter.

The Telemetry source guard checks resolved Cargo package IDs across all features and targets.
It allows `af-telemetry` to depend on `af-provider-api` and enforces that `af-provider-api`
itself has no workspace dependencies, including dependencies resolved through Cargo patches.

The new crate has an explicit functional `tests-binaries` record keyed by its nextest binary
ID. Release validation derives the catalog fingerprint from the combined DevRec projection.
Changes to Cargo manifests or the lockfile also require
[protected harness validation](../../fixtures/performance/kernel-measure/README.md#re-pinning).

1. **Dependency-neutral identity & capability leaf (`af-provider-api`)**:
   - Consolidate validated `ProviderKindId`, pure effort/capability metadata (`requires_strict_schema_preflight`, `model_validation_policy`, `transport_kind`), and decoded stream event types in `af-provider-api`.
   - Keep shared model validation and diagnostics in `af-runner` per ADR-0148 and its 2026-11-06 amendment (preserving the distinction between static spelling checks and native catalog validation, including Pi's exact catalog match at `af-runner/src/models.rs:9–27`).
   - Replace literal Codex/Antigravity checks in `crates/af-pipeline-config/src/task/catalog.rs` (lines 1065–1071, 1256–1279) with the capability flags from `af-provider-api`, so any future schema-capable provider automatically gets `strict_outputs` preflight before admission (and unsupported providers run in explicit kernel-only mode).
2. **Zero-IO `HarnessStreamParser` injected into Telemetry (independent accounting path)**:
   - Define `HarnessStreamParser` and pure decoded event types in `af-provider-api`.
   - Implement `HarnessStreamParser` **once** per CLI provider crate (`af-runner-<kind>`) and inject it into `af-telemetry` from above at runtime (zero dependency from `af-telemetry` onto `af-runner-*`).
   - Share **only** lossless native NDJSON field extraction. Keep the **authoritative outcome, usage-accounting, model-switch refusal, and cleanup reducer** exclusively on the lossless execution stream in `af-runner`, while `af-telemetry` retains its separate, lossy GenAI projection over the bounded observer `Tap` (`af-runner/src/stream.rs`, `af-telemetry/src/stream.rs`).
   - Test that dropped or disabled Telemetry leaves Attempt settlement, token accounting, model refusal, and transcript cleanup identical, and that ADR-0153 redaction and release boundaries remain intact.
3. **Shared `CliStreamWorker<P: CliProtocol>` supervision over `af-process` with provider-owned policy**:
   - Extract only the genuinely shared subprocess lifecycle in `af-runner` over `af-process`: process-group supervision, timeout/cancellation, bounded stderr capture/redaction, stream pumping, and `init.model` substitution enforcement.
   - Define explicit `CliProtocol` hooks for provider-owned behavior: exact argv/flag construction and capability parity (e.g., Claude's `--json-schema` + `WorkerAccess` tool flags, Codex's staged schema/last-message + private `HOME`, Antigravity's staged `--settings`/schema + auth-context resolution), sanitized environment, staging layout, confinement (ADR-0042, ADR-0146), request/reply transport, native refusal classifiers, and ownership-checked cleanup.
   - Preserve the shared refusal precedence in `af-runner/src/cli.rs:232–249` (invocation refusal checked first; native stdout inspected only outside model framing) while delegating provider-specific error patterns to each adapter. Prove identical invocation envelopes, reply handling, retry eligibility, and charge-on-failure before and after extraction.

### Phase 3: Contract/schema architecture ADR to eliminate the 200-file cascade (deliberate, one-time versioned cutover)

[The Phase 3 decision](../adr/2026-11-28-isolate-provider-kinds-and-version-task-authority.md)
defines the Provider kind grammar, the compiled authority catalog, the tagged model binding and
the coordinated Task contract cutover. The five Provider-facing schemas share the kind grammar.
The linked catalog determines which kinds can be registered, planned, replayed and dispatched.
The seven Task contract domains own separate schema resources. The `af` unit-test binary
links a fifth driver that reuses the Codex CLI protocol under its own kind and discovery
metadata. Its fixture drives Provider discovery, registration and model listing, then plans,
confirms, runs and replays a typed Task through the normal CLI. It covers strict projection and
kernel-only validation and refuses malformed output schemas at planning.
Rust and Python derive current cutover schema filenames from the shared version inventory.
`af schema show` embeds the files selected by the same inventory. Where a CAS artifact and its
payload have different versions, the payload version selects the schema file. Schema parity uses
the inventory for the current compiled Task and Provider model schemas and explicitly lists the
retained Provider model observation generations. The split Task contract domains declare their
resource versions directly. Release preflight checks resource IDs, CAS artifact types and payload
tags against the selected schemas.

Use the original pinned release to finish or inspect Tasks in its Store. Start the new release
with a fresh Store and register Providers through its v6 writer. The new release refuses a v5
registry and preserves its bytes.

### Phase 4: Reviewed provider conformance suite & opt-in live smoke harness

The functional driver matrix covers each linked registration, including the fifth fixture
driver. The e2e matrices exercise the shipped CLI and SDK profiles through the same public
commands, inspect the planning and accounting contracts, and force the CLI Telemetry observer
to drop frames while comparing authoritative settlement with Telemetry disabled.

The [validation catalog and live smoke instructions](../test-classes.md#live-provider-smoke)
describe the reviewed test ownership, token-free preflight and separately opted-in paid run.

1. **Reviewed conformance suites (preserving `docs/test-classes.md` ownership)**:
   - Build reusable conformance suites parameterized over compiled providers in reviewed `functional` and `e2e` test modules with stable test identities, covering:
     - CLI & SDK capability parity, exit-4/exit-6 classification, model-switch refusal, token accounting (including dropped/disabled Telemetry invariance), `distinct_principals` enforcement, schema parity, and strict-schema preflight planning (both valid and malformed projection refusal + kernel-only mode).
     - Discovery (`detect` read-only scans, unreadable registries, stale rows, conflicting IDs, `detect` == `add` admission) and login/handoff parity (terminal-only and unsupported cases).
     - Pi-specific invariants: wrong-kind config field refusal, SDK/model authority currentness, prompt withholding on recheck failure, and preservation of kernel-granted readable roots.
   - Keep explicit reviewed DevRec records for new binaries, e2e modules and ignored tests.
     Use the exact binary ID for each new adapter and verify complete, disjoint partitioning
     via `scripts/test-classes.py audit`.
2. **Opt-in live smoke harness (token-free preflight + explicitly opted-in paid smoke)**:
   - Add a `tests-ignored` record keyed by the binary ID and full test name, with the
     `live-provider` reason, for the `#[ignore]` live smoke test
     (`AF_LIVE_PROVIDER_SMOKE=<kind>`).
   - Separate into:
     1. **Token-free preflight**: read-only `detect`, `status`, and `models` against a dedicated, preauthenticated test profile (never invoking interactive terminal login under ADR-0112).
     2. **Explicitly opted-in paid smoke**: binds that preauthenticated test profile to a committed trusted fixture with a bounded Task, runs `af task plan` → `af task run --confirm-plan <PLAN_ID>` → `af task output` in an isolated temp config/Store, and verifies real CLI settings/schema acceptance, terminal outcome/output, exact or explicitly unknown usage, and cleanup under the selected transcript policy.

### Unified Provider & Shared Credential Custody Extension

[ADR-2026-12-25-unified-provider-custody](../adr/2026-12-25-unified-provider-custody.md) extends
this isolated provider architecture for multi-host AFL execution over shared credentials while
preserving host-local single-host workflows ([ADR-2026-12-20](../adr/2026-12-20-admit-afl-codex-subscription-on-one-host.md))
and all workspace isolation boundaries:

- **Credential & Funding Separation (`vault:<context>/<alias>` vs. `local:<alias>`):**
  - `afl-env/2` strictly separates `local:<alias>` (machine-local credentials managed through local
    `af auth`) from `vault:<context>/<alias>` (shared custodied credentials authorized solely via
    signed `afl-trust/1` and canonical `af-controller` Grant Authority).
  - `bounded_distributed_hard_cap` fails closed before credential lookup on subscription CLIs.
- **Custody Crate Boundary (`af-provider-custody`):**
  - Isolates shared credential custody protocol primitives and native stock-CLI credential codecs
    (`CodexFileTree` + `accountId` pin for stock unmodified `codex exec`; `LinuxSecretService`
    backed by the simplest audited synchronous Linux `org.freedesktop.secrets` daemon + mandatory
    `payer_pool` pin for stock unmodified `agy`, with zero custom forks).
  - Enforces `unsafe_code = "forbid"`, a 100% synchronous core, and zero `af-telemetry` dependency
    edges in both `af-provider-api` and `af-provider-custody`.
- **Separated Custody & Execution Capabilities (`Capability::CustodyController` vs. `Capability::ProviderRunner`):**
  - **`Capability::CustodyController`:** Held by the HA `af-custody-controller`, which is the sole
    Etcd writer for `/af/v2/custody/<ctx>/*` on the RBAC-isolated custody Etcd deployment (using
    `HttpEtcdV3Backend` + `MVCC_GUARD_KEY` headroom accounting). It manages 3-replica Cluster
    Artifact CAS envelopes (`<= 1 MiB`, AES-256-GCM) protected by 2-of-3 Shamir + RFC 9180 HPKE
    shares across 4 Custodians, mints one-use `share_accept_ticket`s directly to authenticated
    runners (never to Client B), and coordinates Two-Phase `VETO`, fail-closed renewal recovery,
    and Two-Phase `REWRAP`.
  - **`Capability::ProviderRunner`:** Held by authenticated `ProviderRunner` instances that hold
    zero Etcd write access (as do clients). A runner runs `CALL_ARM` binding
    `(runner_id, runner_ephemeral_hpke_pubkey, lease_id)` before `CALL_ACCEPT`, redeems
    `share_accept_ticket`s directly with share-holding Custodians over mTLS (`peer == ticket.runner_id`),
    and executes unmodified stock CLIs under external network/process-group physical fencing that
    attests physical cutoff before lease release.

---

## Acceptance Criteria / Success Measure

- Adding a hypothetical 5th CLI provider that fits an existing authority shape requires only:
  - Creating `crates/af-runner-<kind>` implementing `CliProtocol` + `HarnessStreamParser` + `ProviderDescriptor`.
  - Explicit workspace/binary linkage (`Cargo.toml`, `crates/af/Cargo.toml`, `Cargo.lock`),
    reviewed DevRec classification records and protected harness validation when build
    manifests change, plus **one** registration entry in `ALL_PROVIDERS`.
  - Adding ADR/docs/changelog.
- Verified by linking and exercising a 5th test driver (including strict-schema preflight planning, CLI `--kind` parsing/refusal, and normal Task execution) through normal CLI and Task entry points.
- **Zero** edits to unrelated Task schemas, existing non-provider tests/fixtures, `detect.rs`, `compatibility.rs`, `models.rs`, `task.rs`, `af-telemetry/src/stream.rs`, or `af-pipeline-config` for subsequent providers after the Phase 3 one-time cutover.
- Current-release replay and retired-shape refusal are both tested after Phase 3, and every existing AF invariant (ADR-0042, ADR-0112, ADR-0113, ADR-0137, ADR-0143, ADR-0145, ADR-0146, ADR-0148, ADR-0153, ADR-0206, worker confinement, fail-closed unknown provider kinds) remains strictly enforced.
