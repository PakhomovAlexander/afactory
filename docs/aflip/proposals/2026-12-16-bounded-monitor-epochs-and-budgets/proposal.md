# AFLIP-2026-12-16-bounded-monitor-epochs-and-budgets — Clean monitor epoch completion, cross-event dispatch budgets, and KeyValue lifecycle ops

Kind: language
Requires: none
Supersedes: none

## Problem

AFL V1 deliberately forbids unbounded `while true` loops and in-language `schedule` blocks so every run has a statically verified wall bound (Gate 6, `E0701`/`E0702`). Continuous monitoring workflows — such as a bounded 24-hour `af_anomaly_guardian` epoch (`system-workflows/af-anomaly-guardian-spec.md`, SHA-256 `39b8fafd6a0ab49ffe7ec97dc400ae6097c01c7932063ae4c121a5bc19f586de`) or a post-rollout performance regression watcher — therefore execute as finite `mode: on_diff` monitor epochs rolled over by a host supervisor while sharing cross-epoch `entity(...)` `Memory`.

On `afactory` `main` (`e15ee7988`, including merged Stages 4A, 4B, 5A, 5B, 5C, 5E, 7B, and 7D), three Layer-0 language gaps break this pattern:

1. **`monitor` cannot exit cleanly after a quiet epoch (`E0301`):** `crates/afl-ir/src/monitor.rs:134-155` and `crates/afl-engine/src/reducer/monitor.rs:443-451` accept only `cancel(...)` or `escalate(...)` for `monitor.on_exhaust` (rejecting `emit_state` with `E0301`). A 24-hour `on_diff` epoch with zero anomalies and no `until:` trigger always terminates as `cancelled` or `escalated`, never reaches post-monitor statements or `outputs`, and never yields `afl/status@1` `"succeeded"`. In addition, monitor completion (`Control::Next`) does not insert the monitor name into `state.settled` (`crates/afl-engine/src/reducer/mod.rs:878-880`), so `<monitor>.settled` remains `false`.
2. **Gate 6 over-multiplies cross-event dispatch caps (`E0701`):** Placing an expensive step such as `@std/control@1.spawn_subrun@1` inside `for_each(max_items: 8)` inside `monitor(max_events: 12)` forces Gate 6 to charge `12 * 8 = 96` worst-case invocations (`crates/afl-ir/src/monitor.rs:481-513`, `crates/afl-ir/src/control.rs:1034`), even when a runtime cap limits total subruns across the epoch to `3`. Static wall accounting blows up by >24x (e.g., ~390h active wall vs 16h actual worst case), forcing authors to distort inner loop bounds (`max_items: 1`, `max_events: 3`).
3. **`KeyValue<K, V>` cannot enumerate or prune rolling watch sets (`E0201`):** `crates/afl-ir/src/memory.rs:409-743` exposes only `get`, `put`, and `cas_put`. A workflow tracking active fixes under `watch:<fingerprint>` keys cannot enumerate live entries (`list_prefix` fails `E0201`) or remove resolved entries (`delete` fails `E0201`), causing manual shadow lists to grow until `for_each(max_items: N)` fails closed.

Two independent minimal failing excerpts on `e15ee7988` (importing `@af/github@2` and supplying finite watch timeouts so compilation reaches the exact advertised diagnostics):

```afl
// Fixture A — monitor cannot exit cleanly on exhaustion (reaches monitor.rs:134-155; fails E0301):
afl 1
import "@af/github@2" as gh

workflow monitor_exhaust_probe {
  policy {
    max_polls: Int<1..144>
    max_events: Int<1..12>
  }
  limits { max_active_wall: 2h, max_wall: 30h }

  monitor watch_loop {
    watch: gh.fetch_issue@2(repo: "afactory/af", issue_number: 1, timeout: 15s)
    mode: on_diff
    every: 10m
    max_polls: policy.max_polls
    max_events: policy.max_events
    on_exhaust: emit_state // E0301: monitor on_exhaust only allows cancel(...) or escalate(...)
    on_event(ev) {
      let seen = ev.title
    }
  }
}
```

```afl
// Fixture B — KeyValue lacks list_prefix and delete (uses valid on_exhaust; reaches memory.rs:409-743; fails E0201):
afl 1
import "@af/github@2" as gh

workflow kv_lifecycle_probe {
  policy { org_ns: Text }
  limits { max_active_wall: 2h, max_wall: 30h }

  memory watches : KeyValue<Text, Text> {
    scope: entity((policy.org_ns, "system", "probe"))
    min_trust: Untrusted
    retention: 90d
  }

  monitor watch_loop {
    watch: gh.fetch_issue@2(repo: "afactory/af", issue_number: 1, timeout: 15s)
    mode: on_diff
    every: 10m
    max_polls: 1
    max_events: 1
    on_exhaust: escalate("epoch_exhausted")
    on_event(ev) {
      step active = call watches.list_prefix(prefix: "watch:", limit: 10, timeout: 30s) // E0201
      step removed = call watches.delete(key: "watch:k1", timeout: 30s)                 // E0201
    }
  }
}
```

## Proposed behavior

All new syntax, IR opcodes, and Store records below are **proposed**. Persisted-shape changes follow [ADR-0145](https://github.com/PakhomovAlexander/afactory/blob/e15ee7988/docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md) strictly: `afl/ir@5` and `afl/store@33` fail closed on superseded `afl/ir@4` and `afl/store@32` shapes.

### 1. Clean `monitor` epoch completion (`on_exhaust: complete`)

- **Syntax:** Extend Appendix A `OnExhaustVal` for `monitor` to accept the bare keyword `complete` alongside `cancel(Expr)` and `escalate(Expr)` (`emit_state` remains exclusive to state-producing constructs). Existing `cancel(...)`, `escalate(...)`, and omitted `on_exhaust` (default `escalate("monitor_exhausted")`) keep their terminal actions subject to the unified hook-first precedence rule below.
- **Control flow:** When a monitor completes via `on_exhaust: complete` (or via `until:`), it returns `Control::Next`, enabling subsequent workflow statements and `outputs` to execute and yielding terminal `afl/status@1` `"succeeded"` when the remainder of the workflow succeeds (later statements such as `escalate(...)` or `require ... else cancel(...)` per `crates/afl-lang/src/parser/control.rs:61-73` still govern terminal status).
- **Exhaustion triggers across all monitor modes:** Evaluate `until:` **before** declaring exhaustion (preserving `until` precedence), respecting the existing quiet-poll qualification (`crates/afl-engine/src/reducer/monitor.rs:407-424`, `crates/afl-sim/src/engine.rs:915-922`, `LANGUAGE-SPEC.md:370`): baseline and quiet polls evaluate only **event-independent** `until` predicates, while an event-dependent `until` predicate (referencing `ev`) is skipped and treated as unsatisfied (`false`) for that quiet-poll exhaustion decision. Exhaustion triggers after:
  - `mode: on_diff` quiet final poll (`poll == max_polls` following baseline poll `0`, no diff);
  - `mode: on_diff` nonempty final poll (`poll == max_polls`, diff detected while `events < max_events`): execute Phase 2 for that final diff, re-evaluate `until:`, then enter exhaustion if `until` is `false`;
  - `mode: on_diff` or `mode: on_tick` event limit (`events == max_events`, after Phase 2 completes);
  - `mode: on_tick` optional `max_polls` limit (`polls == max_polls`, after Phase 2 of the `min(max_events, max_polls)`-th event completes, matching `crates/afl-engine/src/reducer/monitor.rs:349-371` and `crates/afl-sim/src/engine.rs:828-832`).
- **Structural hook resolution, separated registration vs capture, concurrent-barrier safety, and Gate 6 bounds:**
  - Resolve targeted `on_exhaust(target: <name>)` by **unique structural declaration ID** within the workflow (`E0102` if two declarations share `<name>` in scope so ancestor hooks are never ambiguous). An `on_exhaust` hook targeting `<m>` may be declared in `<m>`'s own block OR an enclosing ancestor block within the same workflow; untargeted `on_exhaust()` and expression-filtered `on_exhaust(<bool_expr>)` hooks (`afl-lang/src/parser/control.rs:128-157`, `afl-ir/src/control.rs:219-264`, `reducer/grant.rs:506-526`) match every applicable exhaustion trigger in their scope.
  - **Separate descriptor registration from lexical capture (`reducer/mod.rs:741-763`, `afl-sim/src/engine.rs:652-657,960-979`):** Register hook descriptors in lexical declaration order at their declaring block's entry (so sibling hooks declared after `<m>` — matching `crates/afl-lang/tests/fixtures/podcast-episode.afl:73,112,143` — are active when `<m>` runs), and **materialize each hook's lexical capture environment immediately before entering the target's enclosing statement at the hook's declaring block level** (persisted identically for replay in both `afl-sim` and `afl-engine`). Statically require every captured binding to be definitely assigned at that capture point (`E0102` if a hook declared after `<m>` captures a variable bound after `<m>`).
  - **Concurrent-barrier safety for ancestor/untargeted hooks:** Analyze every potentially matching `on_exhaust` hook under the effective concurrency, optional-arm, and deferred-outbox context of every reachable firing site, and **statically reject with `E0407`** any Memory-writing ancestor or untargeted `on_exhaust` hook that can fire from a target inside a concurrent barrier (`parallel`, `for_each(parallel > 1)`, `for_batch`) or `optional` arm (preventing unrestricted immediate writes escaping `control.rs:213-218,1012-1015` and `reducer/memory.rs:117-141`).
  - **Gate 6 dynamic hook firing and drain-hook registration bounds:**
    - Replace both the targeted fixed-`1` rule (`crates/afl-ir/src/compiler.rs:872-885`) and the untargeted `step_count` fallback (`compiler.rs:887-897`) uniformly across **every** admitted exhaustion target (`monitor`, `revise`, and `grant`) and every matching hook (targeted, untargeted, or expression-filtered): sum each distinct matching hook's bound multiplied by **its own** maximum dynamic firing count across enclosing `revise`, `for_each`, sequential `for` (`SeqFor`), enclosing `monitor` events, and applicable subflow call multiplicities (`crates/afl-ir/src/control.rs:766-864,890-1035`, `LANGUAGE-SPEC.md:388`) — without adding any redundant multiplier for distinct hooks already summed individually.
    - Extend `on_drain` registration counting (`crates/afl-ir/src/compiler.rs:900-931`) to multiply enclosing **`monitor` `max_events` multiplicities** alongside `for_each`, sequential `for`, and `revise` bounds.
    - For exhaustion targets or `on_drain` registrations reachable inside a `try_budget b` success arm (e.g., `revise(..., on_exhaust: emit_state)` or a monitor registering `on_drain` hooks inside `try_budget`), fold those hook bounds (multiplied by intra-arm multiplicity) directly into `arm_bound_s` before computing `B_max * N_b` in §2 (removing them from separate unbounded root charging). Use checked `u64` arithmetic across all `Bound` dimensions and reject unprovable or overflowing bounds (`E0701`).
- **Cumulative Phase-2 journal persistence, durable exhaustion decision, and crash recovery (`afl/store@33`):**
  - Extend persisted monitor state (`crates/afl-engine/src/storage/monitor.rs:94-110,345-405,438-458`, `crates/afl-engine/src/reducer/monitor.rs:202-239,294-317,385-401`) so `afl/store@33` persists:
    1. a cumulative unflushed `journal_delta` (registered `on_drain` hooks, outstanding obligations, and enclosing concurrent-barrier deferred Memory outbox entries from `reducer/mod.rs:324-341,750-754,908-918,954-973`) atomically on **every completed Phase-2 transition** — including nonterminal `complete_monitor_phase2(..., Some(next_at), None)` transitions returning to `Phase1Idle` — preserved across intervening quiet polls, ordinary `WaitingMonitor` suspensions, and Phase-1 handoffs into `Phase2Running`;
    2. a durable `PendingExhaustion { cause, trigger_frame, selected_action, journal_delta }` phase committed atomically with the final poll or event transition (with applicable `until` unsatisfied) **before** executing any `on_exhaust` hook — where `selected_action` persists the action discriminator (`complete | cancel | escalate`) and the **unevaluated** reason expression alongside its frozen evaluation environment (never eagerly evaluating the reason before hooks); and
    3. final `journal_delta` on persisted terminal `MonitorOutcome` records (`afl/store@33`, per ADR-0145).
  - **Universal fresh-entry restoration:** Upon **every** fresh reducer entry into a monitor holding an unflushed persisted `journal_delta` — explicitly including `Phase1Idle` (`WaitingMonitor`), active **`Phase2Running`** (after a Phase-1 handoff across crashes, decision waits, or suspended calls per `storage/monitor.rs:345-405`, `reducer/monitor.rs:294-317`, `reducer/mod.rs:324-341`), `PendingExhaustion`, and committed terminal `MonitorOutcome` prior to the parent's next structural checkpoint (`reducer/monitor.rs:145-148`) — restore the persisted prior-event `journal_delta` into the fresh reducer journal **exactly once before** replaying any current-event checkpoints. On `PendingExhaustion`, do **not** re-evaluate `until` or re-run the final poll, and resume pending matching `on_exhaust` hooks in deterministic registration order under their existing structural `FrameKey@1` identities so already-settled hook effects replay without duplication or skipping.
  - **Unified cross-engine hook terminal precedence and deferred reason evaluation (for ALL monitor `on_exhaust` actions including `complete`, `cancel(...)`, `escalate(...)`, and omitted default):** Align `afl-sim` (`crates/afl-sim/src/engine.rs:977-999`) and live `afl-engine` (`reducer/monitor.rs:225-239,371-382,443-450`, `reducer/grant.rs:521-527`) on one deterministic rule: if any matching `on_exhaust` hook terminates abnormally (`escalate(...)`, `require ... else cancel(...)`, or fatal failure), that **first terminating hook supersedes** `selected_action`, **skips all remaining unexecuted hooks**, **never evaluates the superseded action's reason expression**, and commits that hook's terminal outcome durably in both `afl-sim` and live `afl-engine`. Only when every matching `on_exhaust` hook finishes with `Control::Next` does the monitor evaluate the unevaluated reason expression (for `cancel`/`escalate`) against its frozen environment, commit `selected_action` (`MonitorOutcome::Succeeded` for `complete`, `Cancelled` for `cancel(...)`, or `Escalated` for `escalate(...)`/default), and transfer ownership of `journal_delta` atomically to the parent block's structural checkpoint (clearing the monitor's unflushed delta on checkpoint commit so entries execute exactly once and are never lost).
- **Settlement identity, checkpoint replay, and `until` precedence:**
  - Insert `<monitor>` into `state.settled` in the **parent block's completion handler** for `Control::Next` (including the checkpoint-replay fast path at `crates/afl-engine/src/reducer/mod.rs:899-918`), preserving `<monitor>.settled`, journal state, and downstream outputs across checkpoints.
  - Resolve monitor settlement references (`<monitor>.settled`) to **unique structural declaration identities** and reject **every** visible settlement-name collision — including an enclosing non-monitor binding such as `let m = ...` or `step m = ...` in scope (`reducer/mod.rs:878-880,1146-1154`, `expression.rs:354-369`, `control.rs:106-109`) as well as nested monitors — with `E0102`. A declared monitor's own settlement is `false` until its own successful completion, visible in its declaring block and descendant blocks after completion without leaking outside.
  - Precedence with external observations (`crates/afl-engine/src/reducer/expression.rs:112-125`): for a workflow-declared monitor name `<m>`, local `state.settled` takes precedence once `<m>` completes (external host observations apply only to non-monitor settlement identifiers). Existing workflows using `until: <m>.settled` for a declared monitor now observe local completion deterministically.

### 2. Verifier-enforced monotonic dispatch budgets (`budget` + `try_budget`)

- **Core Inclusion Rule justification (`LANGUAGE-SPEC.md` §3.1, L119-127):** A package-implemented durable counter returning `Bool` cannot inform Gate 6 because the verifier treats arbitrary package outputs as opaque booleans, preserving `M_s`-multiplied wall blowup (`12 * 8 = 96`). Conversely, a general mutable counter would violate functional determinism and optimizer invariants. `budget` + `try_budget` adds **one minimal, verifier-visible, opaque, monotonic acquisition primitive** — with no read, no arbitrary assignment, no refund, and no reset — lowering to one dedicated IR opcode (`budget_acquire`) combined with total two-arm statement dispatch in `afl/ir@5`. Remediation policy, notifications, and subrun selection remain in packages.
- **Workflow-scoped declaration (proposed syntax):**

  ```afl
  budget remediations: Int<0..3> = policy.max_remediations
  ```

  - Permitted strictly at **workflow scope** in this revision (monitor-instance budgets are deferred until reset and multiplicity rules are specified).
  - References to workflow budgets from separately declared `subflow` bodies (`crates/afl-ir/src/steps.rs:1504-1547`) are statically forbidden in this revision (`E0102`), keeping subflow local wall bounds self-contained and sound.
  - Type must be `Int<lo..hi>` with `0 <= lo <= hi`; initializer must be a compile-time integer literal or bounded `policy.<key>` statically proven within `lo..=hi` (`E0701` otherwise). The runtime limit is evaluated once at workflow start and is immutable for the run.
  - Budget names share the workflow lexical namespace and cannot duplicate or shadow variables, memories, or monitors (`E0102`).
- **Total two-arm acquisition statement (proposed syntax):**

  ```afl
  try_budget remediations {
    // Runs at most `hi` times across the run (0 times if runtime limit == 0)
    step rem = call ctrl.spawn_subrun@1( ... )
  } else {
    // Runs whenever the budget is exhausted
    step deferred = call notify.send@1( ... )
  }
  ```

- **Durability and crash recovery (`afl/store@33`):** Key budget counter state by `(run_id, budget_decl_id)` and atomically persist each acquisition decision keyed by `(run_id, budget_decl_id, FrameKey@1)` with `{ acquired: Bool, count_after: u64 }` in one Store transaction. On replay, return the recorded decision for `(run_id, budget_decl_id, FrameKey@1)` before examining or incrementing the counter (never double-charging and never flipping arms). Counters are strictly monotonic.
- **Concurrency, nesting, and context restrictions:**
  - `try_budget` is statically forbidden inside concurrent barriers (`parallel`, `for_each(parallel > 1)`, `for_batch`), `optional` arms, `cleanup`, `hook`, `obligation`, and pure blocks (`E0407` / `E0701`).
  - **All nested `try_budget` statements** (any `try_budget` inside either arm of another `try_budget`, whether referencing the same or a different budget) are statically forbidden in this revision (`E0701`) to keep static accounting closed-form and cycle-free.
- **Joint loop, monitor, exhaustion-hook, and budget information-flow fixed point:**
  - **Proposed explicit watch completion trust and attestation-respecting watch result trust:** Baseline `LoweredWatch` (`crates/afl-ir/src/monitor.rs:16-22,307-336,449-468`) lacks a watch completion-trust field and promotes catalogued verified fields without consulting signed package observation authorization. This proposal adds explicit `watch_completion_trust` per `LANGUAGE-SPEC.md:171-173` **and** requires both `watch_result_trust` and `watch_completion_trust` to respect signed package attestation authorization — downgrading unauthorized observations identically to ordinary calls (`crates/afl-ir/src/steps.rs:586-596,634-646,674-683`) and meeting non-discharged argument trust (e.g., an untrusted `event_id` passed to `cal.event_status@1`, or a trusted `event_id` under a signed package omitting `"observation"` attestation, both downgrade watch trust below `VerifiedOp`).
  - **Unconditional exhaustion-hook and filter continuation propagation:** For **every** successfully continuing exhaustion target `t` (`monitor(..., on_exhaust: complete)` **and** `revise(..., on_exhaust: emit_state)` per `reducer/mod.rs:1236-1252`), include **every** potentially matching `on_exhaust` hook (targeted, untargeted `on_exhaust()`, and expression-filtered `on_exhaust(<bool_expr>)`) in `t`'s post-exhaustion continuation `pc`: unconditionally meet every matching expression filter's trust — including its evaluation-trap continuation (`crates/afl-ir/src/expression.rs:343-348,436-437`) — together with the hook body's non-terminating exit continuation (reflecting any data-dependent `require ... else cancel(...)` / `escalate(...)` inside the hook body, closing `control.rs:213-218`) into `t`'s continuation `pc`.
  - **Joint fixed point across monitors, sequential loops (including `for_each` without `yield`), and budgets:** Initialize each budget label `T(b) = Trust(limit_expr)` (`PolicyLiteral` or `Top`) and iterate monotonically over the finite 6-element `Trust` lattice before validating `try_budget` arms:
    - For every normally continuing sequential loop — explicitly including **`for_each` bodies without `yield`** (closing `crates/afl-ir/src/control.rs:982-989,1074-1076`), sequential `for` (`SeqFor`), and `revise` — propagate the body's normal exit continuation `pc` as a back edge into the next iteration's entry `pc`.
    - For every monitor `m` (`monitor.rs:164-175,307-337`), meet into `m`'s handler entry, iteration back-edge `pc`, and post-monitor continuation `pc`: `watch_completion_trust`, attestation-checked aggregate `watch_result_trust`, `Trust(until_expr)` (closing `monitor.rs:164-175`), handler exit continuation `pc_exit(on_event)`, and the exhaustion-hook continuation above.
    - For every budget `b`, update `T(b) = Trust(limit_expr) ⊓ ⊓_{s ∈ S(b)} pc_entry(s)` across all `try_budget b` sites `S(b)`.
  - At every site `s ∈ S(b)`, set `decision_trust(s) = T(b) ⊓ pc_entry(s)` and lower both arms under entry control trust `decision_trust(s)`.
  - `try_budget` inherits the **full total statement-dispatch rules** from `crates/afl-ir/src/control.rs:469-502` using `decision_trust(s)` as its selector: continuation trust meets `decision_trust(s)` and the exit `pc` of every non-terminating arm (e.g., a success arm ending at `TaskOutput` via `spawn_subrun@1` lowers post-`try_budget` `pc` to `TaskOutput`, rejecting a subsequent `VerifiedOp` write with `E0401`), affine receipts consumed in either arm remain consumed after join (`E0501` per `crates/afl-ir/src/authority.rs:249-254` and `tests/compiler.rs:169-170`), terminating arms (`escalate(...)`, `require ... else cancel(...)`), traps, Memory access tracking (`try_budget` acts as a linearizable sequential barrier under `E0407`), and hook accesses follow exact total-dispatch rules.
- **Compositional Gate 6 static accounting:**
  - Retain all `Bound` dimensions from `crates/afl-ir/src/model.rs:247-280` (`active_ms`, `wait_ms`, `child_admission_wait_ms`, `child_suspended_ms`, `parent_slot_reacquire_wait_ms`, `agent_attempts`, `steps`, and non-additive peak `max_subrun_depth`).
  - Define `Bound::max_componentwise(a, b)` taking the element-wise maximum across every dimension independently.
  - Recursive accounting algorithm (unambiguous because nested `try_budget` and subflow budget references are forbidden):
    1. During normal recursive traversal, at each `try_budget b` site `s` with enclosing multiplicity `M_s`: charge the `else` arm plus acquisition step overhead (`steps += 1`) inline under `M_s`; compute `arm_bound_s = bound(success_arm_s)` **including** the dynamically folded cost of any matching `on_exhaust` hooks whose target (`monitor`, `revise`, or `grant`) lies inside `success_arm_s` AND any `on_drain` registrations originating inside `success_arm_s` (multiplied by intra-arm multiplicity including enclosing monitor events and loops); record `(M_s, arm_bound_s)` for budget `b`; and propagate `max_subrun_depth = max(depth, arm_bound_s.max_subrun_depth)` whenever `U > 0` and `M_s > 0`.
    2. At workflow root, for each budget `b` with static ceiling `U = hi` and collected sites `S(b)`: compute `N_b = min(checked_sum_{s ∈ S(b)} M_s, U)` and `B_max = fold(Bound::zero(), Bound::max_componentwise, { arm_bound_s | s ∈ S(b), M_s > 0 })`, then add `B_max.multiply(N_b)` (checked `u64` arithmetic; `max_subrun_depth` stays non-additive `max`) to the workflow total `Bound`.

### 3. Bounded `KeyValue<K, V>` lifecycle operations (`delete` and `list_prefix`)

- **`kv.delete(key: K) -> { deleted: Bool, version: Int }`:**
  - **Concurrency and context restrictions:** Shares the immediate-result restriction (`optional` arms and deferred concurrent outboxes in `parallel` and `for_each(parallel > 1)`) with `cas_put` (`crates/afl-ir/src/memory.rs:546-559`), obeys the independent blanket `for_batch` Memory write prohibition (`LANGUAGE-SPEC.md:304`, currently parser-deferred at `crates/afl-lang/src/parser/control.rs:292-296` and `crates/afl-ir/src/compiler.rs:157-168`), and independently forbids `cleanup`, `hook`, `obligation`, and pure blocks (`E0407`).
  - **Trust:** Write admission enforces `binding.scope_trust ⊓ key.trust ⊓ scope.pc >= binding.min_trust` (`E0401`). Result trust for **both** `deleted` and `version` is `binding.min_trust ⊓ binding.scope_trust ⊓ key.trust ⊓ scope.pc` (matching `crates/afl-ir/src/memory.rs:408-455`), with standard continuation rules on data-dependent failure.
  - **Normative 3-state generation machine (closing ABA while preserving CAS replay precedence):**

    | Key state | `get.found` | `get.version` | On fresh `put` | On fresh `delete` |
    | --- | --- | --- | --- | --- |
    | Never written | `false` | `0` | Live (`1`) | Never written; returns `{ deleted: false, version: 0 }` |
    | Live (`V >= 1`) | `true` | `V` | Live (`V + 1`) | Deleted (`G = V + 1`); returns `{ deleted: true, version: G }` |
    | Deleted (`G >= 2`) | `false` | `G` | Live (`G + 1`) | Deleted (`G`); returns `{ deleted: false, version: G }` |

    - **Fresh `cas_put(expected_version)` vs request replay:** Preserve request-bound replay precedence (`crates/afl-engine/src/storage/memory.rs:369-424`, `LANGUAGE-SPEC.md:303`): any replayed `cas_put` (success or failure) returns its recorded result **before** checking current key state, even after subsequent deletion or recreation by another run. For **fresh, non-deduplicated** `cas_put(expected_version)` requests, the mutation succeeds iff current `get.version == expected_version` (advancing Never written `0 -> 1`, Live `V -> V + 1`, or Deleted `G -> G + 1`; any stale pre-delete `expected_version < G` fails cleanly with `committed: false`). `i64::MAX` increment overflow fails closed (`Error::VersionOverflow`).
    - **Payload reclamation vs generation retention:** Deleting a Live key reclaims its value payload immediately (no longer charged to live payload quota), while lightweight `(key, retained_generation)` tombstone metadata is retained for the lifetime of the Memory scope (never expiring back to `version = 0` while the scope exists), permanently preventing ABA version reuse.
  - **Atomic request-bound crash replay (`afl/store@33`):** Atomically persist the tombstone transition, allocated version, exact `{ deleted, version }` result, and request-bound deduplication record keyed by `(run_id, memory_binding, frame_key, op="delete")` (matching `crates/afl-engine/src/reducer/memory.rs:132-141` and `storage/memory.rs:738-801`). Execution and replay inspect the deduplication record **before** reading live key state so a crashed Run A replaying its delete (`7 -> 8`) returns its recorded result and never deletes a key subsequently recreated by Run B at version `9`. Retain deduplication records until run archival or purge.
- **`kv.list_prefix(prefix: Text, limit: Int<1..100>) -> { items: List<{ key: Text, value: V, version: Int }>, truncated: Bool }`:**
  - Available strictly on `KeyValue<Text, V>` (`E0201` on non-`Text` keys). `limit` must be a compile-time integer literal or bounded `policy.<key>` statically proven in `1..=100` (`E0701`). Classified as `MemoryAccessKind::Read` under `E0407`.
  - Executes against **one linearizable Store snapshot** using an indexed prefix range scan over **logical decoded UTF-8 key bytes** (not serialized JSON key bytes) on a live-only partial index (`WHERE deleted = 0`, skipping tombstones without scanning dead rows or unrelated keys), ordered by ascending unnormalized UTF-8 bytes, returning at most `limit` items and `truncated: true` iff at least one additional matching live key exists.
  - **Deterministic response-byte bound (`MAX_LIST_PREFIX_BYTES = 1_048_576` bytes, inclusive):** Enforces mandatory finite step `timeout` and caps the exact UTF-8 byte length of the canonical JCS JSON encoding of the returned `items` array `[{"key":<k>,"value":<v>,"version":<i64>}, ...]` at `<= 1_048_576` bytes identically in `afl-sim` and live Store (measuring all field names, values, escaping, versions, and delimiters, and **excluding** the `(limit + 1)`-th probe row used solely to set `truncated`). Any response `>= 1_048_577` bytes fails deterministically with `Error::MemoryResponseTooLarge`.
  - **Result and completion trust (closing data-dependent failure channels, including concurrent barrier joins):** Both result trust **and** completion trust equal `binding.min_trust ⊓ binding.scope_trust ⊓ scope.pc ⊓ prefix.trust ⊓ limit.trust`. Because `Error::MemoryResponseTooLarge` is data-dependent on the contents of the Memory table, `list_prefix` propagates its completion trust into subsequent control flow (`pc_next = scope.pc ⊓ completion`, per `LANGUAGE-SPEC.md:168-173`) even when its return value is discarded.
  - **Deferred-write revalidation against enclosing barrier completion trust (closing concurrent-join bypasses in `control.rs:691-699,735-758`, `memory.rs:477-500,915-935`, `reducer/mod.rs:1059-1114`):** Because a deferred Memory write inside a concurrent barrier (`parallel`, `for_each(parallel > 1)`, or nested barriers) commits atomically **only** if every enclosing barrier succeeds, statically require every deferred Memory write to satisfy its destination's `binding.min_trust` **after** meeting its write-admission trust with the combined completion trust of every enclosing barrier that controls its commit — including sibling-arm data-dependent failures (such as `list_prefix` on a separate `Untrusted` Memory), sibling-arm terminating exhaustion hooks, nested barrier promotion, and concurrent `for_each` iteration completions (`E0401` on violation).

## Examples and conformance

Verify static rules with `af lang check|validate --json`, offline fault simulation with `af lang test <suite.afl.sim.json> --faults --seed 1..500 --json`, and deterministic live SQLite Store reopen tests:

| Case | Required observation & first agent repair |
| --- | --- |
| `monitor` (`on_diff`, `max_polls: 144`, `on_exhaust: complete`, poll `0` + `144` unchanged diff checks = `145` watch attempts before retries per `monitor.rs:491-505`, `0` Phase-2 events), plus `on_diff` quiet poll with event-dependent `until: ev.title == "done"`, `on_diff` nonempty final poll, `on_tick` with `max_polls: 2, max_events: 10`, and `on_exhaust: cancel(in.reasons[0])` (with `in.reasons = []`) paired with a matching hook calling `escalate("operator_required")` (including recovery from `PendingExhaustion`) | Quiet `on_diff` (including skipped event-dependent `until`) finishes with `Control::Next`, `status: "succeeded"`, `<monitor>.settled == true`, and `outputs`; subsequent `escalate(...)` overrides terminal status; nonempty final `on_diff` poll and `on_tick` (`max_polls: 2`) run Phase 2, check `until`, then enter durable exhaustion; terminating hook supersedes `cancel(in.reasons[0])` with `escalate("operator_required")` without evaluating the trapping empty-list reason and skips later hooks identically in sim and live. |
| `monitor` with `on_exhaust: emit_state` | Fails `E0301`; diagnostic suggests `complete`, `cancel(...)`, or `escalate(...)`. |
| Gate 6 hook bounds: (a) `for_each(max_items: 10)` enclosing `monitor(on_exhaust: complete)` targeted by two distinct hooks (`10s` and `20s`); (b) `for_each(max_items: 2)` enclosing `try_budget(hi=2) { revise(..., on_exhaust: emit_state) }` targeted by a `60s` hook; (c) `try_budget(hi=1)` enclosing a 2-event `on_tick` monitor × sequential 10-item `for_each` registering a `60s` `on_drain` hook | Charges (a) `10 * 10s + 10 * 20s = 300s` (no double-counting); (b) `2 * 60s = 120s`; (c) `20 * 60s = 1_200s` (failing `E0701` below `1_200s`). |
| Podcast-style capture (`let x = ...` before `m`, `on_exhaust(target: m)` after `m` capturing `x`), ancestor hook, duplicate target name `m`, enclosing non-monitor binding `let m = 1` colliding with nested `monitor m { ... until: m.settled }`, post-`m` hook capturing a late binding, and Memory-writing ancestor `on_exhaust(target: m)` where `m` is inside `for_each(parallel: 2)` | Podcast-style and ancestor hooks capture `x` identically in `afl-sim` and live `afl-engine`; duplicate target name, non-monitor settlement-name collision, and late capture fail `E0102`; Memory-writing ancestor hook targeting concurrent barrier fails `E0407`. |
| `budget rem: Int<0..3> = policy.max_remediations` with `try_budget rem { spawn_subrun@1(...) } else { notify.send@1(...) }` inside `monitor(max_events: 12)` × `for_each(max_items: 8)` | Gate 6 charges `3` subruns + `96` notifications instead of `96` subruns. Under `policy.max_remediations = 0`, `0` subruns spawn and `else` runs every time. |
| Shared `budget rem: Int<0..3>` with Site A (`4h active, 0 wait`, `M_A = 2`) and Site B (`1m active, 8h wait`, `M_B = 2`), plus single-execution variant (`M_A = 1, M_B = 1`) | For `M_A = M_B = 2`, Gate 6 charges `3 * (4h active, 8h wait) = 12h active, 24h wait`; for `M_A = M_B = 1`, Gate 6 charges `min(2, 3) * (4h active, 8h wait) = 8h active, 16h wait`. |
| Joint loop/monitor/hook/budget info-flow: (a) `branch in.untrusted_flag { true => try_budget b ... }` then `try_budget b { verified_memory.put(...) }`; (b) the multiline no-`yield` `for_each` fixture below (`b = 1`, `in.ok: Untrusted`); (c) `@af/calendar@1.event_status@1` with untrusted `in.event_id`, AND trusted literal `event_id` under signed package omitting `"observation"` attestation, each followed by `verified_memory.put(...)`; (d) trusted calendar monitor with `until: in.stop` (`Untrusted`), `max_events: 2`, budget-exhausted `VerifiedOp` write; (e) completing calendar monitor in workflow `probe` + `hook stop on_exhaust(in.stop) for probe { escalate("stop") }` (`Untrusted`) before `verified_memory.put(...)`; (f) `revise(..., on_exhaust: emit_state)` inside `try_budget` targeted by hook running `require in.ok else cancel("stop")` (`Untrusted`) before `verified_memory.put(...)` | All seven cases statically rejected with `E0401`. |
| `try_budget b { call ctrl.spawn_subrun@1(...) } else { ... }` followed by `verified_memory.put(...)`; affine receipt consumed in one `try_budget` arm then reused after join; `try_budget` in `subflow`, concurrent barrier, or nested | Continuation `pc` drops to `TaskOutput` (`E0401`); receipt reuse fails `E0501`; subflow reference fails `E0102`; concurrent barrier fails `E0407`; nested `try_budget` fails `E0701`. |
| Discarded `list_prefix` on `Untrusted` Memory followed by `verified_memory.put(...)`; `parallel(max_concurrency: 2, fail_fast: true)` with Arm A performing a disjoint blind `put` into `min_trust: VerifiedOp` run-scoped `KeyValue<Identifier, Text>` (using `frame_key()` + literal) and Arm B running `list_prefix` on a separate `Untrusted` Memory; and `kv.delete` on `Untrusted` Memory branching on `deleted` into `verified_memory.put(...)` | All three statically rejected with `E0401` (closing sequential and concurrent-join completion-trust channels). |
| `kv.delete` in `parallel`, `kv.list_prefix` across non-ASCII (`"watch:α"`, `"watch:β"`), JSON-escaped (`"watch:\"q\""`, `"watch:\\s"`), empty prefix `""`, tombstone-heavy live-only index (`limit: 1`), exact `1_048_576`-byte vs `1_048_577`-byte canonical JCS `items` payload, stale fresh `cas_put` vs replayed `cas_put` after delete (`7 -> 8`, Run B deletes `8 -> 9`, Run A replays CAS) | `delete` in `parallel` fails `E0407`; exact `1_048_576` bytes succeeds and `1_048_577` fails `Error::MemoryResponseTooLarge` identically in sim and Store; fresh stale `cas_put` returns `committed: false` while replayed `cas_put` returns its original committed result; `limit > 100` fails `E0701`; non-`Text` key fails `E0201`. |
| Superseded `afl/ir@4` or `afl/store@32` opened by the new release | Fails closed per ADR-0145. |

Multiline no-`yield` `for_each` fixture referenced in case (b) above (using newline-separated statements per `crates/afl-lang/src/parser/control.rs:346-352,538-546` and `parser/mod.rs:343-350`; with `b = 1` and `in.ok: Untrusted`, must fail statically with `E0401`):

```afl
let items = [1, 2]
step iterations = for_each item in items with (max_items: 2) {
  try_budget b {
    require in.ok else cancel("stop")
  } else {
    step written = call verified_memory.put(
      key: "k", value: "v", timeout: 1s
    )
  }
}
```

**Required live SQLite Store crash-reopen boundaries (deterministic interruption tests alongside `afl-sim`):**

| Interruption boundary | Required observation after Store reopen |
| --- | --- |
| Before `try_budget` acquisition commit | Zero consumed units; re-entry evaluates cleanly. |
| After `try_budget` acquisition commit, before child step checkpoint | Replays recorded `acquired: true` and `count_after` (no double charge, no arm flip). |
| After denied `try_budget` commit | Replays recorded `acquired: false`. |
| After `spawn_subrun` child creation inside `try_budget` | Replays the exact same child identity with count unchanged. |
| Between two monitor events (`on_tick`, `max_events: 2`): event `0` registers `on_drain` + obligation + barrier outbox and commits nonterminal `Phase1Idle` (`WaitingMonitor`), then Store reopens before event `1` | Restores cumulative `journal_delta` across suspension and quiet polls; delivers event-0 `on_drain`, obligations, and deferred writes exactly once after monitor completion. |
| Immediately after event `1`'s durable Phase-1 handoff into active `Phase2Running` (following event `0`'s `on_drain`, obligation, and deferred barrier write), across a crash, decision wait, or suspended call before event `1` completes | Restores event-0's unflushed `journal_delta` once upon fresh entry into `Phase2Running` before replaying event-1 checkpoints; delivers event-0's three effects exactly once. |
| After final Phase-2 handler registers `on_drain` / obligation / barrier outbox and `PendingExhaustion` commits, before structural checkpoint (with external `until` flipping `true`) | Restores persisted `journal_delta`, resumes pending `on_exhaust` hooks under existing `FrameKey@1` identities, preserves the committed exhaustion cause, and delivers exactly-once `on_drain` / deferred effects. |
| After `MonitorOutcome::Succeeded` commits, before enclosing structural checkpoint | Restores persisted `journal_delta` on recovery before returning `Control::Next`; zero lost `on_drain` hooks, obligations, or deferred writes. |
| After `kv.delete` commit (`7 -> 8`), before reducer checkpoint, while Run B recreates the key at `9` | Replay returns Run A's recorded `{ deleted: true, version: 8 }` from the deduplication record; Run B's live version `9` value remains intact. |
| After monitor `Control::Next` checkpoint, before next statement | Replay fast path preserves `<monitor>.settled == true` and reaches subsequent statements and outputs. |

## Compatibility and delivery

- **Baseline & versioning (ADR-0145):** Keeps `afl 1` header and existing `KeyValue` ops (`get`/`put`/`cas_put`) intact, while unifying exhaustion-hook terminal precedence across `afl-sim` and live `afl-engine` for all `monitor` exhaustion actions (`complete`, `cancel`, `escalate`, and default). Versions persisted IR to `afl/ir@5` (`budget`, `try_budget`, `monitor.on_exhaust = "complete"`, explicit watch completion trust, hook capture metadata) and Store to `afl/store@33` (budget counters/decisions, cumulative per-Phase-2 `journal_delta` + `PendingExhaustion` monitor persistence, `kv.delete` tombstones and deduplication records, live-key prefix index). Updates writers, readers, schemas, and parity fixtures together; `afl/ir@5` and `afl/store@33` readers fail closed on superseded `afl/ir@4` and `afl/store@32`. Historical runs execute and replay on their original pinned release.
- **Affected surfaces:** `crates/afl-lang` (parser for `complete`, `budget`, `try_budget`), `crates/afl-ir` (`monitor.rs`, `control.rs`, `memory.rs`, `compiler.rs`, `model.rs`, `steps.rs`), `crates/afl-engine` (`reducer/monitor.rs`, `reducer/memory.rs`, `reducer/mod.rs`, `reducer/expression.rs`, `reducer/grant.rs`, `storage/`), `crates/afl-sim` (`engine.rs`, `engine/connector.rs`), `LANGUAGE-SPEC.md` (§3.1, §4.3, §7.2–§7.3, Appendix A), and `afl/help@1`.
- **Dependency on existing Stage 7B subrun execution:** Builds directly on the existing CLI subrun host execution, reducer `SubrunCoordinator`, and replay support already present on `e15ee7988` (`crates/af/src/lang/lifecycle/execution.rs:2535-2549`, `crates/afl-engine/src/reducer/subruns.rs:29-51`, `crates/af/src/lang/lifecycle/tests.rs:544-578`).
- **Availability criteria:** Record availability separately for `afl-ir`, `afl-sim` (500-seed fault matrix), and live `af lang start|resume` (including all 10 SQLite Store reopen boundaries above) once conformance passes.

## Alternatives, objections and open decisions

- **Host `.settled` files + flattened `monitor(max_events: 3)` + single-key JSON list (status quo):** Pushes epoch termination, rate limiting, and watch-list pruning into brittle host scripts and loses workflow `outputs` when a quiet epoch finishes.
- **Strongest objection — optimizer (`~_obs`) interaction with `try_budget`:** A stateful counter constrains loop reordering (`auto_par`, `cse_hoist`, `LANGUAGE-SPEC.md` §7.1). Mitigation: classify `try_budget` as a linearizable sequential barrier (`E0407`), forbidding pure-only hoisting and parallelization across it. Counterexample that would narrow the design: if workflow-level `budget`/`try_budget` proves unnecessarily general, narrow it to a single monitor-scoped `max_total_subruns: Int<0..hi>` property.
- **Open decision (`spawn_subrun@1` continuation trust — preserved unchanged here):** On `e15ee7988` (`crates/afl-ir/src/steps.rs:1058-1083`), `spawn_subrun@1` assigns `Trust(child_run_id) = Trust(status) = VerifiedOp ⊓ entry_pc` and `completion = TaskOutput ⊓ entry_pc ⊓ inputs.trust`. Furthermore, inside a monitor whose watch returns untrusted prose fields (such as `gh.fetch_issue@2`), handler `pc` meets aggregate watch-result trust (`Untrusted`), so even a `TaskOutput` tracking table is not universally writable without an observation-only watch or `Untrusted` table. This proposal preserves the existing `spawn_subrun@1` continuation contract; any stronger settlement guarantee requires an independent soundness proof and conformance evidence in a separate proposal.
