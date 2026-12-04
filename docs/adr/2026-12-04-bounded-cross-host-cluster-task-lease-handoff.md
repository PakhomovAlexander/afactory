# ADR-2026-12-04-bounded-cross-host-cluster-task-lease-handoff: Bounded monotonic handoff for cleanly released cross-host cluster Task leases

**Status:** accepted (2026-12-04). Partially supersedes
[ADR-0128](0128-renew-a-live-task-writer-lease-through-its-own-connection.md) for cleanly
released cross-host cluster Task leases and monotonic same-writer lease/attempt operations.

## Context

Direct cluster Task execution hands a single Task journal between distinct physical or virtual
hosts across stages (coordinator -> compute worker -> build/Gate worker -> coordinator). Each
host writes to the unpacked journal using its own wall clock. Even on NTP-synchronized homelab
nodes, minor cross-host clock skew (typically tens of milliseconds to a few seconds) can leave a
receiving worker's wall clock behind the previous host's last recorded journal timestamp.

Under [ADR-0128](0128-renew-a-live-task-writer-lease-through-its-own-connection.md), every
`LeaseTaken` takeover used the caller's raw host clock and refused any timestamp earlier than
`state.last_time`. In addition, `renew_task_lease`, `reserve_task_attempt`, and
`check_started_attempt` still read raw `now()` instead of clamping to the live writer's
`state.lease_time(...)`. On a lagging cluster worker, clean stage handoff immediately failed
with `Task is finished or its policy clock moved backwards` or
`Task lease renewal must advance expiry`, even though the previous host had already explicitly
released its lease.

## Considered options

- **Require zero wall-clock skew across cluster hosts.** Even well-configured NTP pools drift
  by milliseconds to seconds between machines, causing spurious direct cluster Task failures on
  routine coordinator-to-worker handoffs.
- **Let callers pass an arbitrary skew tolerance into `EventStore`.** A caller-controlled bound
  would let buggy or misconfigured clients bypass clock-skew fencing arbitrarily instead of
  enforcing one Store-level safety bound.
- **Apply the clock floor to every lease takeover, including active or expired leases.** Clamping
  the clock on an active or finished Task would weaken takeover fencing and could allow a lagging
  host to disturb an active writer or finished Task journal.
- **Stamp only cleanly released, unfinished cross-host handoffs within a Store-enforced 30 s
  ceiling.** Restricts the exception strictly to explicit clean handoffs while preserving strict
  host-clock fencing everywhere else.

## Decision

1. **Store-enforced 30 s clean-release handoff bound.** `EventStore::take_cluster_task_lease`
   acquires a cross-host cluster Task lease using a hard Store-side ceiling
   `EventStore::MAX_CLUSTER_CLOCK_SKEW_MS` (30,000 ms) that callers cannot override.
2. **Strict preconditions.** When—and only when—the Task is not finished
   (`!matches!(state.phase, TaskPhaseV1::Finished { .. })`), the previous writer explicitly
   released its lease (`state.lease_until <= state.last_time`), and the receiving host's wall
   clock lags `state.last_time` by at most `EventStore::MAX_CLUSTER_CLOCK_SKEW_MS`, the Store
   stamps `LeaseTaken` at `state.last_time`. If lag exceeds 30,000 ms, the Store refuses the
   acquisition fail-closed with an explicit skew diagnostic.
3. **Monotonic same-writer operations and exact host Attempt walls.** Once a live writer holds
   its lease, `renew_task_lease`, `reserve_task_attempt`, and `check_started_attempt`
   consistently apply the writer's monotonic `state.lease_time(...)` (advancing `lease_until`
   past both `state.lease_until` and the monotonic time on renewal, and passing monotonic `time`
   to budget preparation and attempt liveness checks). Because `reserve_task_attempt` computes
   the journal reservation deadline at the floored policy time, `ReservedTaskAttempt` and
   `PreparedTaskAttempt` also carry `host_deadline_unix_ms` (subtracting the applied
   `time - local_now` floor offset from `reservation.deadline_unix_ms`). Runtime execution
   timeouts (`af-runtime`) and `check_task_attempt_current` enforce `host_deadline_unix_ms`
   against the executing host's wall clock so admitted cluster lag can never extend a Worker's
   physical execution time beyond its declared Attempt wall.
4. **Unchanged strict boundaries.** Local `EventStore::take_task_lease`, active-lease takeover
   fencing (`state.lease_until > state.last_time`), expired leases, Task collection, and finished
   Tasks retain ADR-0128's strict host-clock rules unchanged.

## Consequences

- Healthy cluster hosts with minor NTP lag (<= 30 s) hand off direct Tasks cleanly across
  coordinator, compute, and Gate stages without spurious backward-clock or renewal failures.
- Hosts with severe clock skew (> 30 s), concurrent active-lease takeover attempts, local
  takeovers, and post-finish lease acquisitions remain refused fail-closed.
- Policy timestamps in the Task journal remain strictly monotonic and replay deterministically.
