//! Resuming a Task whose run was lost or interrupted (ADR-0209). `af task run` waits out a
//! dead run's lease instead of refusing it, says on its first line what it does with the
//! interrupted node or why it cannot continue, and the Task's state (`af help task-states`)
//! reads `abandoned` with its cause and the command that continues it.

use af_graph::task::CompiledOperator;
use af_runtime::task::lease::{LeaseTiming, TASK_LEASE_MS, WRITER_LOST};
use af_store::store::task::execution::TaskNodeRecovery;
use af_store::store::task::{TaskLease, TaskProjection};
use af_store::{Cas, EventStore};
use std::collections::BTreeSet;
use std::time::Duration;

use super::preview;

/// The lease `af task run` and `af task start` take for a Task's execution. Debug builds read
/// `AF_TEST_TASK_LEASE_MS` (6,000 ms at least), so a fixture that kills a run need not wait out
/// the production lease; production release binaries never read it.
pub(crate) fn lease_ms() -> u64 {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("AF_TEST_TASK_LEASE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| *ms >= 6_000)
    {
        return ms;
    }
    TASK_LEASE_MS
}

/// The heartbeat cadence of [`lease_ms`].
pub(crate) fn timing() -> LeaseTiming {
    LeaseTiming::for_lease(lease_ms())
}

/// A Unix time in milliseconds as its UTC time of day, `17:41:03Z`.
fn clock_of(unix_ms: u64) -> String {
    let seconds = unix_ms / 1_000 % 86_400;
    format!(
        "{:02}:{:02}:{:02}Z",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn times(count: u32) -> String {
    if count == 1 {
        "1 time".into()
    } else {
        format!("{count} times")
    }
}

/// Take the Task's lease for `writer`. A lease its previous run still holds is waited out, at
/// most one lease length, with one line saying so: a run killed without releasing it (a closed
/// lid, SIGKILL, a reboot) holds it until it expires. A lease renewed while waiting belongs to a
/// run that is still working, which is refused with what to do.
pub(crate) fn take_lease(
    cas: &Cas,
    store: &mut EventStore,
    id: &str,
    writer: &str,
) -> Result<TaskLease, String> {
    take_lease_checked(cas, store, id, writer, |_, _| Ok(()))
}

/// Maximum wall-clock lag tolerated on a remote cluster worker taking a cleanly-released Task
/// lease across hosts (NTP drift resilience without weakening active-lease takeover fencing).
pub(super) const MAX_CLUSTER_CLOCK_SKEW_MS: u64 = 30_000;

pub(super) fn take_lease_checked(
    cas: &Cas,
    store: &mut EventStore,
    id: &str,
    writer: &str,
    check: impl Fn(&EventStore, &TaskProjection) -> Result<(), String>,
) -> Result<TaskLease, String> {
    take_lease_checked_with(
        cas,
        store,
        id,
        writer,
        |_| false,
        check,
        |error| error.to_string(),
    )?
    .ok_or_else(|| "Task lease was not acquired".into())
}

pub(super) fn take_cluster_lease_checked(
    cas: &Cas,
    store: &mut EventStore,
    id: &str,
    writer: &str,
    check: impl Fn(&EventStore, &TaskProjection) -> Result<(), String>,
) -> Result<TaskLease, String> {
    take_lease_checked_inner(
        cas,
        store,
        id,
        writer,
        |_| false,
        check,
        |error| error.to_string(),
        Some(MAX_CLUSTER_CLOCK_SKEW_MS),
    )?
    .ok_or_else(|| "Task lease was not acquired".into())
}

/// Acknowledge exact durable work even while another writer holds the lease. Otherwise,
/// wait for the lease to become free and check whether acquiring it is still authorized.
pub(super) fn take_lease_checked_with<E: From<String> + From<&'static str>>(
    cas: &Cas,
    store: &mut EventStore,
    id: &str,
    writer: &str,
    already_done: impl Fn(&TaskProjection) -> bool,
    check: impl Fn(&EventStore, &TaskProjection) -> Result<(), E>,
    store_error: impl Fn(af_store::StoreError) -> E,
) -> Result<Option<TaskLease>, E> {
    take_lease_checked_inner(
        cas,
        store,
        id,
        writer,
        already_done,
        check,
        store_error,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn take_lease_checked_inner<E: From<String> + From<&'static str>>(
    cas: &Cas,
    store: &mut EventStore,
    id: &str,
    writer: &str,
    already_done: impl Fn(&TaskProjection) -> bool,
    check: impl Fn(&EventStore, &TaskProjection) -> Result<(), E>,
    store_error: impl Fn(af_store::StoreError) -> E,
    cluster_clock_skew_ms: Option<u64>,
) -> Result<Option<TaskLease>, E> {
    let lease_ms = lease_ms();
    let mut seen: Option<(String, u64, u64)> = None;
    loop {
        let state = store
            .task_projection(cas, id)
            .map_err(&store_error)?
            .ok_or("Unknown Task")?;
        let now = super::clock()?;
        if already_done(&state) {
            return Ok(None);
        }
        if !state.lease_held_at(now) {
            check(store, &state)?;
            let acquired = match cluster_clock_skew_ms {
                Some(limit) => store.take_cluster_task_lease(cas, id, writer, lease_ms, limit),
                None => store.take_task_lease(cas, id, writer, lease_ms),
            };
            return acquired.map(Some).map_err(&store_error);
        }
        let (holder, epoch) = (state.lease_writer(), state.lease_epoch());
        let until = state.lease_until_unix_ms();
        match &seen {
            None => {
                eprintln!(
                    "resuming Task {}: its previous run's lease (writer {}) is held until {}; \
                     waiting {} s for it to expire",
                    preview::text(id),
                    preview::text(holder),
                    clock_of(until),
                    until.saturating_sub(now).div_ceil(1_000)
                );
                seen = Some((holder.to_owned(), epoch, until));
                #[cfg(debug_assertions)]
                super::runs::observation_barrier("task-waiting-for-lease")?;
            }
            Some((seen_holder, seen_epoch, seen_until))
                if seen_holder != holder || *seen_epoch != epoch || until > *seen_until =>
            {
                return Err(format!(
                    "cannot continue Task {id}: another run is working on it (writer {holder} \
                     renewed its lease until {}); let that run finish or stop it, then run \
                     `af task run {id}`",
                    clock_of(until),
                    id = preview::text(id),
                    holder = preview::text(holder),
                )
                .into());
            }
            Some(_) => {}
        }
        if crate::interrupt::received().is_some() {
            return Err(crate::interrupt::INTERRUPTED.into());
        }
        std::thread::sleep(Duration::from_millis(
            until.saturating_sub(now).clamp(1, 250),
        ));
    }
}

/// The phrase for a node's abandoned Attempts: `lost its writer 2 times`, `was interrupted 1
/// time`, or both.
fn losses(recovery: &TaskNodeRecovery) -> String {
    match (recovery.writer_lost, recovery.host_cancelled) {
        (lost, 0) => format!("lost its writer {}", times(lost)),
        (0, cancelled) => format!("was interrupted {}", times(cancelled)),
        (lost, cancelled) => format!(
            "lost its writer {} and was interrupted {}",
            times(lost),
            times(cancelled)
        ),
    }
}

/// The local name of the slot `node` runs, for the `[slots.<name>]` a fix names.
fn slot_of(state: &TaskProjection, node: &str) -> Option<String> {
    let execution = state.execution.as_ref()?;
    let CompiledOperator::Primitive { operator, .. } = &execution.graph.nodes.get(node)?.operator
    else {
        return None;
    };
    use af_contracts::task::pipeline::TaskOperatorV1::{FixVerify, Verify, Worker};
    let (Worker { slot } | Verify { slot } | FixVerify { slot }) = operator else {
        return None;
    };
    Some(slot.rsplit(".slots.").next().unwrap_or(slot).to_owned())
}

/// What a Task whose node used up its recovery allowance needs: a new Task, or a pipeline that
/// allows more recoveries.
fn exhausted_fix(state: &TaskProjection, recovery: &TaskNodeRecovery) -> String {
    let slot = slot_of(state, &recovery.node).unwrap_or_else(|| "<slot>".into());
    format!(
        "start it again with `{}` (the Task file it was started from), or allow more with \
         `[slots.{}] recovery_attempts` in its pipeline (af.pipeline/6)",
        super::with_selectors("af task start --file TASK_FILE"),
        preview::text(&slot)
    )
}

/// Whether a node of `state` used up its recovery allowance: `af task run` refuses to continue
/// such a Task, so its state names `af task start --file TASK_FILE` instead.
pub(crate) fn exhausted_any(state: &TaskProjection) -> bool {
    !exhausted(state).is_empty()
}

/// The next command of an interrupted Task when it is not `af task run ID`: the one its
/// abandoned state names (`af task show --json`'s `next_action`) once a node used up its
/// recovery allowance, which `af task run` refuses.
pub(crate) fn interrupted_next(state: &TaskProjection) -> Option<String> {
    exhausted_any(state).then(|| format!("af task start --file {}", super::state::TASK_FILE))
}

/// Every node without an output whose abandoned Attempts used up its recovery allowance.
fn exhausted(state: &TaskProjection) -> Vec<TaskNodeRecovery> {
    let Some(execution) = state.execution.as_ref() else {
        return Vec::new();
    };
    execution
        .recoveries()
        .into_iter()
        .filter(|recovery| recovery.exhausted() && !execution.outputs.contains_key(&recovery.node))
        .collect()
}

/// The nodes of `state` whose latest Attempt was abandoned and which have no output yet: the
/// ones a resumed run dispatches again.
fn interrupted(state: &TaskProjection) -> Vec<TaskNodeRecovery> {
    let Some(execution) = state.execution.as_ref() else {
        return Vec::new();
    };
    let accounting = execution.attempt_accounting();
    execution
        .recoveries()
        .into_iter()
        .filter(|recovery| {
            !execution.outputs.contains_key(&recovery.node)
                && accounting
                    .iter()
                    .filter(|row| row.started && row.reservation.node == recovery.node)
                    .max_by_key(|row| row.started_unix_ms)
                    .is_some_and(|row| row.abandoned.is_some())
        })
        .collect()
}

/// Refuse to continue a Task one of whose nodes used up its recovery allowance, or print the
/// line saying which interrupted node a resumed run dispatches again. `before` is the Task
/// before its new writer settled the lost writer's Attempts, `after` the Task after.
/// The command that starts an exhausted Task's work again, from its Task file.
const EXHAUSTED_NEXT: &str = "af task start --file TASK_FILE";

/// An exhausted recovery always carries its fix (`schemas/error-v2.json`): `with_selectors`,
/// the command with the selectors it was given, unless no pasted line can carry them (a control
/// character, past 4096 characters), and then the command without them, which the sentence's
/// own `fix:` completes.
fn exhausted_next(with_selectors: String) -> String {
    if crate::error_document::pasteable(&with_selectors) {
        with_selectors
    } else {
        EXHAUSTED_NEXT.to_owned()
    }
}

pub(super) fn announce(
    id: &str,
    before: &TaskProjection,
    after: &TaskProjection,
) -> Result<(), String> {
    if let Some(recovery) = exhausted(after).first() {
        // The sentence a person reads, and under --json the same refusal as typed fields: the
        // node, how often it was abandoned, its allowance and the command that starts it again.
        use crate::error_document::{Cause, Detail};
        let detail = Detail::new(Cause::RecoveryExhausted)
            .next(exhausted_next(super::with_selectors(EXHAUSTED_NEXT)))
            .with("node", recovery.node.clone())
            .with("count", recovery.abandoned())
            .with("writer_lost", recovery.writer_lost)
            .with("host_cancelled", recovery.host_cancelled)
            .with("allowance", recovery.allowance);
        return Err(crate::error_document::typed(
            format!(
                "cannot continue Task {}: node {} {} (recovery allowance {}); fix: {}",
                preview::text(id),
                preview::text(&recovery.node),
                losses(recovery),
                recovery.allowance,
                exhausted_fix(after, recovery)
            ),
            detail,
        ));
    }
    let orphaned: BTreeSet<String> = before
        .execution
        .iter()
        .flat_map(|execution| execution.orphaned_attempts())
        .map(|(node, _)| node)
        .collect();
    for recovery in interrupted(after) {
        let at = recovery
            .last_abandoned_unix_ms
            .map_or_else(|| "an unknown time".into(), clock_of);
        let count = format!(
            "{} recovery of {}",
            recovery.abandoned(),
            recovery.allowance
        );
        let line = if orphaned.contains(&recovery.node) {
            format!(
                "resuming Task {}: node {} was interrupted at {at} (its writer was lost); \
                 settling the lost Attempt and dispatching a new one ({count})",
                preview::text(id),
                preview::text(&recovery.node),
            )
        } else {
            format!(
                "resuming Task {}: node {} was interrupted at {at}; dispatching a new Attempt \
                 ({count})",
                preview::text(id),
                preview::text(&recovery.node),
            )
        };
        eprintln!("{}", crate::power::wrapped(&line));
    }
    // What `--verbose` says about the power assertion comes after the resume's line.
    crate::power::say();
    Ok(())
}

/// The node of a Task whose last run ended without finishing it, with nothing working on it
/// now, and when it stopped: what `af task show` adds to a Task whose state is `abandoned`.
pub(crate) struct Abandoned {
    pub node: String,
    pub at_unix_ms: Option<u64>,
}

/// The interrupted node of `state` at `now_unix_ms`, when it is unfinished, its lease neither
/// held nor renewed, and either a started Attempt nobody settled (its writer was lost) or a node
/// whose latest Attempt was abandoned and that has no output.
pub(crate) fn abandoned(state: &TaskProjection, now_unix_ms: u64) -> Option<Abandoned> {
    if matches!(
        state.phase,
        af_contracts::task::TaskPhaseV1::Finished { .. }
    ) || state.lease_held_at(now_unix_ms)
    {
        return None;
    }
    let execution = state.execution.as_ref()?;
    if let Some((node, _)) = execution.orphaned_attempts().into_iter().next() {
        return Some(Abandoned {
            node,
            at_unix_ms: Some(state.last_recorded_unix_ms()),
        });
    }
    let recovery = interrupted(state)
        .into_iter()
        .max_by_key(|recovery| recovery.last_abandoned_unix_ms)?;
    Some(Abandoned {
        node: recovery.node,
        at_unix_ms: recovery.last_abandoned_unix_ms,
    })
}

impl Abandoned {
    /// `af task show`'s `why:` for it: `node root.nodes.implement stopped at 17:41:03Z`.
    pub(crate) fn why(&self) -> String {
        format!(
            "node {} stopped at {}",
            preview::text(&self.node),
            self.at_unix_ms
                .map_or_else(|| "an unknown time".into(), clock_of)
        )
    }
}

/// The message of a run whose heartbeat lost the writer lease, or None for any other error. Its
/// `af task run` carries the Store selectors this command was given.
pub(super) fn writer_lost(id: &str, error: &str) -> Option<String> {
    let detail = error.strip_prefix(WRITER_LOST)?;
    let detail = detail.trim_start_matches(':').trim();
    let id = preview::text(id);
    Some(format!(
        "Task {id} lost its writer lease (writer_lost: {detail}); its Worker processes were \
         stopped and nothing more was recorded. To continue, run `{}`: it waits for the lease \
         to expire (at most {} s), settles the lost Attempt without charging its reservation, \
         and dispatches it again",
        super::with_selectors(&format!("af task run {id}")),
        lease_ms().div_ceil(1_000),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #331 UX close-out: the recovery_exhausted document carries a string fix whatever
    /// selectors the command was given, so it validates against `error-v2.json`, which requires
    /// one: a `--state` with a tab, or one past 4096 characters, falls back to the command
    /// without selectors; a pasteable one is kept.
    #[test]
    fn an_exhausted_recovery_always_carries_a_fix_that_validates() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../schemas/error-v2.json")).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let document = |next: String| {
            let detail =
                crate::error_document::Detail::new(crate::error_document::Cause::RecoveryExhausted)
                    .next(next)
                    .with("node", "root.nodes.implement")
                    .with("count", 2)
                    .with("writer_lost", 2)
                    .with("host_cancelled", 0)
                    .with("allowance", 1);
            crate::error_document::document("af task", "recovery exhausted", 1, Some(&detail))
        };
        let long = format!("{EXHAUSTED_NEXT} --state {}s", "./".repeat(2100));
        for unsafe_next in [format!("{EXHAUSTED_NEXT} --state '../a\tb'"), long] {
            let next = exhausted_next(unsafe_next.clone());
            assert_eq!(next, EXHAUSTED_NEXT, "{unsafe_next:?}");
            let document = document(next);
            assert_eq!(document["next_action"], EXHAUSTED_NEXT);
            assert!(validator.is_valid(&document), "{document}");
            // Unfiltered, the writer would print null, which the schema refuses.
            assert!(!validator.is_valid(&document_with(&document, unsafe_next.as_str())));
        }
        let kept = format!("{EXHAUSTED_NEXT} --state ../state");
        assert_eq!(exhausted_next(kept.clone()), kept);
        assert!(validator.is_valid(&document(kept)));
    }

    /// `document` as the shared writer prints it with `next` as its fix.
    fn document_with(document: &serde_json::Value, next: &str) -> serde_json::Value {
        let mut document = document.clone();
        document["next_action"] =
            serde_json::json!(Some(next).filter(|next| crate::error_document::pasteable(next)));
        document
    }

    #[test]
    fn clock_of_is_the_utc_time_of_day() {
        assert_eq!(clock_of(0), "00:00:00Z");
        assert_eq!(clock_of(63_663_000), "17:41:03Z");
        assert_eq!(clock_of(86_400_000 + 1_000), "00:00:01Z");
    }

    fn recovery(writer_lost: u32, host_cancelled: u32) -> TaskNodeRecovery {
        TaskNodeRecovery {
            node: "root.nodes.review.bugs".into(),
            chargeable: 0,
            writer_lost,
            host_cancelled,
            allowance: 1,
            last_abandoned_unix_ms: None,
        }
    }

    #[test]
    fn losses_name_each_cause_and_count() {
        assert_eq!(losses(&recovery(2, 0)), "lost its writer 2 times");
        assert_eq!(losses(&recovery(0, 1)), "was interrupted 1 time");
        assert_eq!(
            losses(&recovery(1, 1)),
            "lost its writer 1 time and was interrupted 1 time"
        );
    }

    #[test]
    fn a_lost_writer_error_says_what_happened_and_what_to_run() {
        let message = writer_lost(
            "pagination-cli",
            &format!(
                "{WRITER_LOST}: Task writer lease is expired or fenced: observed at 2, expiry 1, \
                 last recorded 1"
            ),
        )
        .unwrap();
        assert!(
            message.starts_with(
                "Task pagination-cli lost its writer lease (writer_lost: Task writer lease is \
                 expired or fenced: observed at 2, expiry 1, last recorded 1)"
            ),
            "{message}"
        );
        assert!(
            message.contains("run `af task run pagination-cli`"),
            "{message}"
        );
        assert!(writer_lost("x", "Task execution was interrupted").is_none());
    }

    #[test]
    fn the_production_lease_is_the_heartbeats() {
        if std::env::var_os("AF_TEST_TASK_LEASE_MS").is_none() {
            assert_eq!(lease_ms(), TASK_LEASE_MS);
            assert_eq!(timing(), LeaseTiming::PRODUCTION);
        }
    }
}
