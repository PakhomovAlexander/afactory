# AFLIP-2026-12-30-cron-schedules-and-dedup — Continuous cron and event schedules with per-mutation deduplication

Kind: language
Requires: AFLIP-2026-12-09-aflip-process, AFLIP-2026-12-30-standing-autonomy-grants
Supersedes: none

## Problem

Today (`v0.16.0-rc.13`), AFL workflows have no native continuous cron or event schedule declaration: bounded `monitor` proposals pause for human re-approval every `max_epochs` ticks, forcing operators to maintain bespoke Python systemd timers (`repair_queue.py`, `ci_slo_controller.py`, `controller_patch.py`) outside AFL authority. Without shared pre-dispatch mutation deduplication, overlapping scheduled ticks can also double-open PRs or race merges.

## Proposed behavior

Introduce declarative project schedule configuration (`af/schedules@1` in `.af/schedules.toml`) paired with cross-adapter `BusinessMutationReservation@1` deduplication:

1. **Schedule longevity separated from run finiteness:** Each `[[triggers]]` entry binds a `workflow`, `cron` expression, explicit IANA `timezone` (e.g., `"UTC"`), optional Git/CI `events`, `max_concurrent`, `cooldown`, `rolling_budget`, and `circuit_breaker` (or explicit top-level `[defaults]` inherited by triggers that omit optional fields, while `timezone` is always explicit). The synchronous platform scheduler dispatches finite-bounded AFL runs (`max_wall`, `max_cost_usd`) continuously without pausing after `N` ticks.
2. **Project-namespaced trigger admission keys vs. host-derived cross-trigger business mutation claims:**
   - **Cron occurrence admission key & crash-safe admission lifecycle:** `(project_id, trigger_id, scheduled_occurrence_utc)` is persisted as a durable admission record with an explicit two-phase lifecycle (`Admitting(run_id, binding_preimage_digest) -> Admitted(run_id, captured_binding_digest) | Rejected | Completed`). Before any dispatch begins, the coordinator deterministically pre-allocates `run_id` and persists `Admitting(run_id, binding_preimage_digest)` durably (recording the exact immutable `CapturedDispatchBinding@1` preimage inputs). It then atomically publishes `CapturedDispatchBinding@1` + the single-use start obligation and transitions the occurrence to `Admitted(run_id, captured_binding_digest)` (`FORMAL-SPEC.md` §3.5.2, §4.4). Normal redelivery of an already-admitted tick is idempotent while subsequent scheduled occurrences still fire even when the repository `HEAD` is unchanged, and `project_id` isolates onboarded repositories sharing template trigger IDs such as `green-ci`. If the scheduler crashes after `Admitting` is durable, redelivery or crash recovery reads the persisted `(run_id, binding_preimage_digest)` directly from the `Admitting` record and deterministically completes publishing `CapturedDispatchBinding@1` + the start obligation (or attaches to an already-published `run_id`)—never stranding an interrupted admission and never spawning a duplicate run.
   - **Webhook event admission key:** `(project_id, trigger_id, delivery_id)` for redelivery dedup and `(project_id, trigger_id, event_type, subject_digest)` for in-flight coalescing within `cooldown`.
   - **Consequential write claim (`BusinessMutationReservation@1`):** Every consequential external write normalizes `(mutation_domain, canonical_action_kind, canonical_resource_id, business_obligation_key)` where `business_obligation_key` is host-derived from the **underlying business target** (`project_id`, failing commit SHA / issue ID / publication target, canonical slot) and **excludes** trigger occurrence/delivery digests (which are recorded strictly as provenance). A second overlapping run — including a cron tick racing a failure webhook for the same failing `main` commit — derives the identical `BusinessMutationReservation@1` key and fails closed (`E_BUSINESS_MUTATION_IN_FLIGHT_OR_UNCERTAIN` / `E_DUPLICATE_BUSINESS_MUTATION_FORBIDDEN`) rather than creating duplicate external effects.
3. **Circuit-breaker pauses:** Reaching `consecutive_failures` or `consecutive_rollbacks` pauses only the affected `(project_id, trigger_id)` and emits an owner alert with trace references.

## Examples and conformance

- **Passing case 1 (cron + webhook cross-trigger dedup):** `.af/schedules.toml` declares `green-ci` with `cron = "*/20 * * * *"`, `timezone = "UTC"`, `events = ["check_suite.completed:failure"]`, `max_concurrent = 1`, `cooldown = "10m"`, `rolling_budget = { window = "24h", max_runs = 24, max_cost_usd = 25 }`, and `circuit_breaker = { consecutive_failures = 3, pause_for = "2h", notify_owner = true }`. Redelivering the same cron tick deduplicates on `(project_id, trigger_id, scheduled_occurrence_utc)` while the next scheduled tick still runs on an unchanged `HEAD`; if a cron run and a CI-failure webhook both observe the same failing `main` commit, both derive the identical host `BusinessMutationReservation@1` key and open exactly one fix PR.
- **Passing case 2 (multi-tenant isolation):** Two distinct projects (`project_id = "org/repo-a"` and `"org/repo-b"`) both declare `trigger_id = "green-ci"` at the same `scheduled_occurrence_utc`; both ticks are admitted independently while redelivery of either tenant's tick deduplicates cleanly within its own `project_id` namespace.
- **Refusal / boundary case 1 (pre-write timeout):** A triggered run exceeds `max_wall` before claiming any `BusinessMutationReservation@1`; the run terminates cleanly (`SettledTimedOutNoEffect`) with zero lingering reservations, and the occurrence record settles so subsequent scheduled ticks proceed normally under `cooldown` and `circuit_breaker`.
- **Refusal / boundary case 2 (post-claim timeout / ambiguous external reply & missing timezone):** A triggered run exceeds `max_wall` *after* claiming a `BusinessMutationReservation@1(PendingInFlight)` or receives an ambiguous GitHub reply; that reservation transitions to `UncertainNeedsReconcile` and blocks replacement dispatches for the same canonical business mutation key until authenticated inspection resolves it to `CommittedFinal` (sealed, no replacement) or `ReleasedVerifiedNoOp` (archived as historical attempt, releasing the exclusivity lock so a fresh authorized claim may proceed). A cron trigger missing `timezone` fails static config validation (`E_SCHEDULE_TIMEZONE_REQUIRED`).

## Compatibility and delivery

- Affected shapes: `af/schedules@1`, `BusinessMutationReservation@1`, `af/lineage-ledger@1`.
- Preserves finite static bounds on every individual AFL run (`afl/ir@6+`).
- Target delivery: Self-Improving SDLC Phase 1 (scheduler core) and Phase 2 (retiring legacy `control-01` Python timers onto `@af/pool@1` + Etcd `v2`).

## Alternatives, objections and open decisions

- **Alternative considered:** Keep external systemd timers invoking `af lang start`. Rejected because it leaves scheduling, cooldowns, deduplication, and circuit breaking outside verified project configuration and prevents portable multi-repo onboarding.
- **Open decisions:** Exact initial Tenant #1 rolling budget ceilings must be confirmed and signed by the owner **before Phase 1 autonomous activation** (matching `AFLIP-2026-12-30-standing-autonomy-grants` and `docs/design/README.md`); final per-trigger cron cadences and legacy fleet-timer retirement timing are confirmed at Phase 2 cutover.
