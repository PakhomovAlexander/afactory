//! SQLite persistence for the single-host AFL reducer.
//!
//! Callers supply reducer-produced identities, canonical signed argument bytes and
//! a conservative host time for expiry checks. The approval module authenticates
//! decisions before they can reach the atomic reservation transaction.

mod clock;
mod grant;
mod inspect;
mod journal;
#[cfg(test)]
#[path = "../../../af/src/lang/lifecycle/cluster_slot/journal_executor.rs"]
mod journal_executor;
#[doc(hidden)]
pub mod journal_protocol;
mod memory;
mod migration;
mod monitor;
mod path;
mod schema;
mod wal;

use crate::cluster::OwnerFence;
#[cfg(test)]
use crate::{cluster, storage};
pub use clock::ClockEvidence;
pub use grant::{
    GrantChargeOutcome, GrantChargeRequest, GrantRecord, InitiateSuspendWait, SuspendProbeUsage,
    SuspendWaitKey, SuspendWaitPhase, SuspendWaitRecord,
};
pub(crate) use grant::{SuspendProbePhase, SuspendWaitIdentity};
pub use inspect::{
    BarrierRecord, CheckpointRecord, DecisionDisposition, DecisionRecord, EffectRecord,
    EffectStateKind, MAX_SUBRUN_INSPECT_DEPTH, MemoryRecord, ResourceKind, ResourceRecord,
    RunSnapshot, SubrunNode,
};
pub use memory::{
    BarrierEventAppend, BarrierKvPut, BarrierOutbox, CasPutRequest, CasPutResult, EventLogAppend,
    EventLogAppendResult, EventLogEntry, KvEntry, MemoryScopeKey,
};
pub(crate) use migration::CommitMigrationParams;
pub use migration::{
    CowLineageEntry, CutoverState, MigrationRecord, NewMigrationRow, PaidKeyEntry,
    PaidKeyOverlayRecord, PaidKeyWrite, RunEffectRecord, RunFenceStatus,
};
pub use monitor::{
    MonitorEpochState, MonitorMode, MonitorOutcome, MonitorPhase, MonitorPollSchedule,
};
#[doc(hidden)]
pub use schema::JournalTarget;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) use schema::create_fixture;

#[cfg(test)]
mod tests;

use nix::sys::stat::FileStat;
use rusqlite::{Connection, OptionalExtension, params};
use std::{io, path::Path};

/// On-disk format identity.
pub const STORE_ID: &str = "afl/store@38";

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("AFL attempt exceeds the pinned run reservation")]
    Budget,
    #[error("memory snapshot exceeds byte budget")]
    BudgetExceeded,
    #[error("Store path or SQLite sidecar already exists")]
    AlreadyExists,
    #[error("expected a private Store owned by the current user: {0}")]
    NotPrivate(String),
    #[error("unrecognized or malformed afl/store@38 database")]
    Unrecognized,
    #[error("run is fenced by an active or committed live migration")]
    RunFenced,
    #[error("source remains fenced while a potentially launched effect is unresolved")]
    UnresolvedMigrationEffect,
    #[error("paid idempotency key was already settled in this run or an inherited COW ancestor")]
    PaidKeyDoubleSpend,
    #[error("invalid or rolled back run clock")]
    InvalidClock,
    #[error("bounded grant send limit exhausted")]
    GrantExhausted,
    #[error("bounded grant expired")]
    GrantExpired,
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("missing {0}")]
    Missing(&'static str),
    #[error("conflicting {0}")]
    Conflict(&'static str),
    #[error("receipt does not bind the decision and consumer arguments")]
    BindingMismatch,
    #[error("decision is expired or revoked")]
    StaleDecision,
    #[error("decision or receipt has already been consumed")]
    ReceiptUsed,
    #[error("AFL journal publication lost its ownership fence")]
    JournalFence,
    #[error("AFL journal changed before publication could be materialized")]
    JournalConflict,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// Run-independent spelling produced by the reducer for a structural frame.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct FrameKey(String);

impl FrameKey {
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value
            .strip_prefix("fk1:")
            .is_some_and(|path| !path.is_empty())
        {
            Ok(Self(value))
        } else {
            Err(Error::Invalid("FrameKey@1"))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for FrameKey {
    type Error = Error;

    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHeader {
    pub pin_digest: String,
    /// Reducer-owned header bytes.
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectKey {
    pub authority_instance_id: String,
    pub effect_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerBinding {
    pub op_id: String,
    /// Exact canonical JCS bytes. Storage compares bytes and never re-encodes them.
    pub args_jcs: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectRequest {
    pub key: EffectKey,
    pub run_id: String,
    pub frame: FrameKey,
    pub idempotency_key: String,
    pub consumer: ConsumerBinding,
}

/// Integer ceiling units used in the pre-dispatch ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Allowance {
    pub cost_microusd: u64,
    pub tokens: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct AttemptBudget {
    pub attempt: Allowance,
    pub run: Allowance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectState {
    /// Dispatch may already have happened.
    Reserved,
    /// A lookup found no result. A late commit remains possible.
    Absent,
    Ambiguous,
    Completed(Vec<u8>),
}

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum Reservation {
    /// Issued only by the transaction that first recorded this effect.
    Send,
    Replay(EffectState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionKey {
    pub run_id: String,
    pub frame: FrameKey,
    pub step_id: String,
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDecision {
    pub key: DecisionKey,
    pub expires_at_ms: i64,
    /// The reducer-selected choice that can endorse this consumer.
    pub consuming_choice: String,
    pub consumer: ConsumerBinding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecisionReceipt {
    /// Identity of the exact signed receipt, supplied after signature verification.
    pub receipt_id: String,
    pub signed_bytes: Vec<u8>,
    pub decision: DecisionKey,
    pub pin_digest: String,
    pub expires_at_ms: i64,
    pub prepared_choice: String,
    pub consumer: ConsumerBinding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionStatus {
    Pending,
    Revoked,
    Denied,
    Consumed {
        receipt_id: String,
        effect: EffectKey,
    },
}

struct StoredEffect {
    request: EffectRequest,
    state: EffectState,
    receipt_id: Option<String>,
}

#[derive(Clone, Copy)]
pub enum DecisionChange {
    Pending,
    Revoked,
    Denied,
    Consumed,
}

/// A structural transition observed after its transaction commits on this handle.
pub enum RunCommit<'a> {
    Admission,
    Checkpoint(&'a FrameKey),
    Barrier(&'a FrameKey),
    Decision(&'a DecisionKey, DecisionChange),
}

type RunObserver = Box<dyn FnMut(&str, RunCommit<'_>) + Send>;

pub struct Store {
    conn: Option<Connection>,
    location: path::Location,
    identity: FileStat,
    lease: Option<schema::LiveLease>,
    journal: Option<journal::Journal>,
    staging: Option<Connection>,
    observer: Option<RunObserver>,
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if let Some(mut lease) = self.lease.take() {
                lease.close(conn, &self.location, &self.identity);
            } else {
                drop(conn);
            }
        }
    }
}

pub(crate) struct WatchAttempt {
    pub started: Option<i64>,
    pub retry_at: Option<MonitorPollSchedule>,
    pub result: Option<WatchResult>,
}

pub(crate) struct WatchResult {
    pub bytes: Vec<u8>,
    pub usage: Option<Allowance>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RunClock {
    pub boot_id: String,
    pub anchor_boot_ms: i64,
    pub anchor_utc_ms: i64,
    pub last_raw_utc_ms: i64,
    pub boot_ms: i64,
    pub elapsed_ms: i64,
    pub utc_upper_ms: i64,
}

impl Store {
    /// Creates a fresh private file in a caller-controlled directory on a local
    /// filesystem. An existing path is refused, including an existing AFL Store.
    /// Path admission is the same as for [Self::open].
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        schema::create(path.as_ref())
    }

    /// Opens an existing private Store. Use separate handles for concurrent work.
    /// Keep the database filename and companion entries stable while handles
    /// are active, except for changes SQLite makes itself. On Linux and
    /// macOS, the admitted directory can move while a handle is active.
    ///
    /// The path must traverse directories controlled by the current user or
    /// root. Shared sticky ancestors such as the system temp directory are
    /// permitted above the Store directory. The standard macOS `/var` and
    /// `/tmp` aliases are supported. The database and any companions must
    /// be singly linked regular files owned by the current user with no
    /// group or other permissions. A rollback journal is refused.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        schema::open(path.as_ref())
    }

    /// Opens an existing private Store strictly read-only without requiring
    /// writable database/directory permissions, creating companion files, or
    /// checkpointing any uncheckpointed WAL frames on close.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self> {
        schema::open_readonly(path.as_ref())
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn subrun_fixture(directory: &Path, create: bool) -> Result<Self> {
        // Exercise durable transitions from the same admitted-parent fixture as
        // the SQLite lifecycle tests, independently of sandbox UID translation.
        let location = path::Location::fixture_parent(directory, "run.sqlite")?;
        if create {
            schema::create_admitted(&location)
        } else {
            schema::open_admitted(&location)
        }
    }

    pub(crate) fn subrun_execution_lease(
        &self,
    ) -> Result<Option<nix::fcntl::Flock<std::fs::File>>> {
        self.location.subrun_execution_lease()
    }

    /// Recover the last quorum-published transaction before enabling fenced writes.
    #[cfg(test)]
    pub(super) fn fence_journal(
        &mut self,
        run_id: &str,
        epoch: u64,
        published: Option<&str>,
        publish: impl Fn(&str) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        if self.lease.is_none() {
            return Err(Error::Invalid("read-only Store"));
        }
        let conn = self.conn.as_mut().expect("Store connection");
        self.journal = Some(journal::Journal::open(
            conn, run_id, epoch, published, publish, None,
        )?);
        Ok(())
    }

    /// Fence an installed process whose local writes must finish even if that
    /// process stops. The command runs one local SQLite operation and exits.
    pub fn fence_journal_with_worker(
        &mut self,
        run_id: &str,
        fence: OwnerFence,
        published: Option<&str>,
        publish: impl Fn(&str) -> Result<()> + Send + 'static,
        command: impl Fn(&Path) -> std::process::Command + Send + 'static,
    ) -> Result<()> {
        if self.lease.is_none() {
            return Err(Error::Invalid("read-only Store"));
        }
        let epoch = fence.owner_epoch;
        let worker = journal::JournalWorker {
            command: Box::new(command),
            location: self.location.clone(),
            identity: self.identity,
            fence,
        };
        self.journal = Some(journal::Journal::open(
            self.conn.as_mut().expect("Store connection"),
            run_id,
            epoch,
            published,
            publish,
            Some(worker),
        )?);
        Ok(())
    }

    /// Observes new commits on this handle. Replaying an existing record emits no notification.
    /// The observer cannot participate in the transaction or supply execution authority.
    pub fn observe_commits(&mut self, observer: impl FnMut(&str, RunCommit<'_>) + Send + 'static) {
        self.observer = Some(Box::new(observer));
    }

    fn observe(&mut self, run: &str, commit: RunCommit<'_>) {
        if let Some(observer) = &mut self.observer {
            observer(run, commit);
        }
    }
    pub fn record_run(&mut self, run_id: &str, header: &RunHeader) -> Result<()> {
        let tx = self.writer()?;
        let inserted = tx.execute(
            "INSERT INTO runs (run_id, pin_digest, header) VALUES (?1, ?2, ?3) ON CONFLICT (run_id) DO NOTHING",
            params![run_id, header.pin_digest, header.bytes],
        )? != 0;
        if !inserted && read_run(&tx, run_id)?.as_ref() != Some(header) {
            return Err(Error::Conflict("run header"));
        }
        tx.commit()?;
        if inserted {
            self.observe(run_id, RunCommit::Admission);
        }
        Ok(())
    }

    pub fn run(&self, run_id: &str) -> Result<Option<RunHeader>> {
        read_run(self.connection(), run_id)
    }

    /// Retain the host's UTC observation before rechecking trust on an executing run.
    pub fn record_run_utc_upper(&mut self, run_id: &str, observed_ms: i64) -> Result<i64> {
        if observed_ms < 0 {
            return Err(Error::Invalid("run UTC sample"));
        }
        let tx = self.writer()?;
        let retained = tx
            .query_row(
                "UPDATE run_clocks SET utc_upper_ms = max(utc_upper_ms, ?2)
                 WHERE run_id = ?1 RETURNING utc_upper_ms",
                params![run_id, observed_ms],
                |row| row.get(0),
            )
            .optional()?;
        tx.commit()?;
        Ok(retained.unwrap_or(observed_ms))
    }

    /// Read the last admitted UTC bound without writing before slot acquisition.
    pub fn run_utc_upper(&self, run_id: &str, observed_ms: i64) -> Result<i64> {
        let retained = self
            .connection()
            .query_row(
                "SELECT max(utc_upper_ms, ?2) FROM run_clocks WHERE run_id = ?1",
                params![run_id, observed_ms],
                |row| row.get(0),
            )
            .optional()?;
        Ok(retained.unwrap_or(observed_ms))
    }

    pub(crate) fn update_run_clock<T, E: From<Error>>(
        &mut self,
        run_id: &str,
        advance: impl FnOnce(Option<&RunClock>, bool, bool) -> std::result::Result<(RunClock, T), E>,
    ) -> std::result::Result<(RunClock, T), E> {
        let tx = self.writer()?;
        let saved = tx
            .query_row(
                "SELECT boot_id, boot_ms, elapsed_ms, utc_upper_ms, anchor_boot_ms, anchor_utc_ms, last_raw_utc_ms
                 FROM run_clocks WHERE run_id = ?1",
                [run_id],
                |row| {
                    Ok(RunClock {
                        anchor_boot_ms: row.get(4)?,
                        anchor_utc_ms: row.get(5)?,
                        last_raw_utc_ms: row.get(6)?,
                        boot_id: row.get(0)?,
                        boot_ms: row.get(1)?,
                        elapsed_ms: row.get(2)?,
                        utc_upper_ms: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Error::from)?;
        let (has_wait, has_monitor) = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM suspend_waits WHERE run_id = ?1),
                        EXISTS(SELECT 1 FROM monitor_epochs WHERE run_id = ?1 AND phase != 'completed')",
                [run_id],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            )
            .map_err(Error::from)?;
        let (clock, observation) = advance(saved.as_ref(), has_wait, has_monitor)?;
        if saved.as_ref() != Some(&clock) {
            tx.execute(
                "INSERT INTO run_clocks
                    (run_id, boot_id, boot_ms, elapsed_ms, utc_upper_ms, anchor_boot_ms, anchor_utc_ms, last_raw_utc_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (run_id) DO UPDATE SET boot_id = excluded.boot_id,
                    boot_ms = excluded.boot_ms, elapsed_ms = excluded.elapsed_ms,
                    utc_upper_ms = excluded.utc_upper_ms,
                    anchor_boot_ms = excluded.anchor_boot_ms, anchor_utc_ms = excluded.anchor_utc_ms,
                    last_raw_utc_ms = excluded.last_raw_utc_ms",
                params![
                    run_id,
                    clock.boot_id,
                    clock.boot_ms,
                    clock.elapsed_ms,
                    clock.utc_upper_ms,
                    clock.anchor_boot_ms,
                    clock.anchor_utc_ms,
                    clock.last_raw_utc_ms,
                ],
            )
            .map_err(Error::from)?;
        }
        tx.commit()?;
        Ok((clock, observation))
    }

    /// Time supplied to the successful requester admission. Structural runs can lack it.
    pub fn run_admitted_at_ms(&self, run_id: &str) -> Result<Option<i64>> {
        Ok(self
            .connection()
            .query_row(
                "SELECT admitted_at_ms FROM runs WHERE run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn record_checkpoint(
        &mut self,
        run_id: &str,
        frame: &FrameKey,
        bytes: &[u8],
    ) -> Result<()> {
        let tx = self.writer()?;
        if !matches!(
            migration::run_fence_status_tx(&tx, run_id)?,
            RunFenceStatus::Unfenced
        ) {
            return Err(Error::RunFenced);
        }
        let inserted = insert_checkpoint(&tx, run_id, frame, bytes)?;
        tx.commit()?;
        if inserted {
            self.observe(run_id, RunCommit::Checkpoint(frame));
        }
        Ok(())
    }

    /// Settle an expired nonce and its cancelling frame in one commit.
    pub(crate) fn expire_decision_with_checkpoint(
        &mut self,
        key: &DecisionKey,
        now_ms: i64,
        frame: &FrameKey,
        bytes: &[u8],
    ) -> Result<bool> {
        let tx = self.writer()?;
        if migration::run_fence_status_tx(&tx, &key.run_id)? != RunFenceStatus::Unfenced {
            return Err(Error::RunFenced);
        }
        if read_checkpoint(&tx, &key.run_id, frame)?.is_some()
            || tx.execute(
                "UPDATE decisions AS d SET revoked = 1
                 WHERE run_id = ?1 AND frame_key = ?2 AND step_id = ?3 AND nonce = ?4
                   AND revoked = 0 AND expires_at_ms <= ?5
                   AND NOT EXISTS (SELECT 1 FROM decision_uses AS u
                       WHERE u.run_id = d.run_id AND u.frame_key = d.frame_key
                         AND u.step_id = d.step_id AND u.nonce = d.nonce)",
                params![
                    key.run_id,
                    key.frame.as_str(),
                    key.step_id,
                    key.nonce,
                    now_ms
                ],
            )? != 1
        {
            return Ok(false);
        }
        insert_checkpoint(&tx, &key.run_id, frame, bytes)?;
        tx.commit()?;
        self.observe(
            &key.run_id,
            RunCommit::Decision(key, DecisionChange::Revoked),
        );
        self.observe(&key.run_id, RunCommit::Checkpoint(frame));
        Ok(true)
    }

    pub fn checkpoint(&self, run_id: &str, frame: &FrameKey) -> Result<Option<Vec<u8>>> {
        read_checkpoint(self.connection(), run_id, frame)
    }

    pub(crate) fn record_pending_decision(
        &mut self,
        decision: &PendingDecision,
        preimage: &[u8],
    ) -> Result<()> {
        let tx = self.writer()?;
        let key = &decision.key;
        let existing = read_decision(&tx, key)?;
        if let Some((saved, _)) = &existing {
            if saved != decision || read_preimage(&tx, key)?.as_deref() != Some(preimage) {
                return Err(Error::Conflict("decision instance"));
            }
        } else if read_checkpoint(&tx, &key.run_id, &key.frame)?.is_some() {
            // An expiry may have removed the current nonce since the frame was read.
            return Err(Error::Conflict("decision checkpoint"));
        } else if tx.execute(
            "INSERT INTO decisions VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL)
             ON CONFLICT (run_id, frame_key, step_id) WHERE revoked <> 1 DO NOTHING",
            params![
                key.run_id,
                key.frame.as_str(),
                key.step_id,
                key.nonce,
                decision.expires_at_ms,
                decision.consuming_choice,
                decision.consumer.op_id,
                decision.consumer.args_jcs,
                preimage
            ],
        )? == 0
        {
            return Err(Error::Conflict("current decision"));
        }
        tx.commit()?;
        if existing.is_none() {
            self.observe(
                &key.run_id,
                RunCommit::Decision(key, DecisionChange::Pending),
            );
        }
        Ok(())
    }

    /// Read a decision and its disposition, including retained Stage 0 rows.
    pub fn decision(&self, key: &DecisionKey) -> Result<Option<(PendingDecision, DecisionStatus)>> {
        read_decision(self.connection(), key)
    }

    pub(crate) fn decision_preimage(&self, key: &DecisionKey) -> Result<Option<Vec<u8>>> {
        read_preimage(self.connection(), key)
    }

    pub fn current_decision_key(
        &self,
        run_id: &str,
        frame: &FrameKey,
        step: &str,
    ) -> Result<Option<DecisionKey>> {
        Ok(self.connection().query_row(
            "SELECT nonce FROM decisions WHERE run_id = ?1 AND frame_key = ?2 AND step_id = ?3 AND revoked <> 1",
            params![run_id, frame.as_str(), step],
            |row| Ok(DecisionKey {
                run_id: run_id.into(), frame: frame.clone(), step_id: step.into(), nonce: row.get(0)?,
            }),
        ).optional()?)
    }

    pub(crate) fn waiting_decision(&self, run_id: &str) -> Result<Option<DecisionKey>> {
        let mut query = self.connection().prepare(
            "SELECT frame_key, step_id, nonce FROM decisions AS d
             WHERE run_id = ?1 AND revoked <> 1 AND NOT EXISTS (
               SELECT 1 FROM checkpoints AS c WHERE c.run_id = d.run_id
                 AND c.frame_key = d.frame_key
             ) LIMIT 2",
        )?;
        let mut rows = query.query([run_id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let key = DecisionKey {
            run_id: run_id.into(),
            frame: FrameKey::new(row.get::<_, String>(0)?)?,
            step_id: row.get(1)?,
            nonce: row.get(2)?,
        };
        if rows.next()?.is_some() {
            return Err(Error::Conflict("multiple active decisions"));
        }
        Ok(Some(key))
    }

    pub(crate) fn record_challenge(&mut self, nonce: &str, bytes: &[u8]) -> Result<()> {
        let tx = self.writer()?;
        tx.execute(
            "INSERT INTO requester_challenges VALUES (?1, ?2, NULL)",
            params![nonce, bytes],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn has_requester_challenge(&self, nonce: &str) -> Result<bool> {
        Ok(self.connection().query_row(
            "SELECT EXISTS (SELECT 1 FROM requester_challenges WHERE nonce = ?1)",
            [nonce],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn challenge(&self, nonce: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .connection()
            .query_row(
                "SELECT challenge FROM requester_challenges WHERE nonce = ?1 AND proof IS NULL",
                [nonce],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn requester_proof(&self, nonce: &str, challenge: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.connection().query_row(
            "SELECT proof FROM requester_challenges WHERE nonce = ?1 AND challenge = ?2 AND proof IS NOT NULL",
            params![nonce, challenge],
            |row| row.get::<_, Vec<u8>>(0),
        ).optional()?)
    }

    pub(crate) fn start_with_challenge(
        &mut self,
        nonce: &str,
        challenge: &[u8],
        run_id: &str,
        header: &RunHeader,
        proof: &[u8],
        admitted_at_ms: i64,
    ) -> Result<()> {
        let tx = self.writer()?;
        if tx.execute(
            "UPDATE requester_challenges SET proof = ?3 WHERE nonce = ?1 AND challenge = ?2 AND proof IS NULL",
            params![nonce, challenge, proof],
        )? != 1 {
            return Err(Error::ReceiptUsed);
        }
        if tx.execute(
            "INSERT INTO runs VALUES (?1, ?2, ?3, ?4) ON CONFLICT (run_id) DO NOTHING",
            params![run_id, header.pin_digest, header.bytes, admitted_at_ms],
        )? != 1
        {
            return Err(Error::Conflict("run header"));
        }
        tx.commit()?;
        self.observe(run_id, RunCommit::Admission);
        Ok(())
    }

    /// Retires an unused decision and retains its nonce as a tombstone.
    pub fn revoke_decision(&mut self, key: &DecisionKey) -> Result<()> {
        let tx = self.writer()?;
        let status = read_decision(&tx, key)?
            .ok_or(Error::Missing("decision"))?
            .1;
        match status {
            DecisionStatus::Consumed { .. } => return Err(Error::ReceiptUsed),
            DecisionStatus::Revoked | DecisionStatus::Denied => {}
            DecisionStatus::Pending => {
                tx.execute(
                    "UPDATE decisions SET revoked = 1
                     WHERE run_id = ?1 AND frame_key = ?2 AND step_id = ?3 AND nonce = ?4",
                    decision_params(key),
                )?;
            }
        }
        tx.commit()?;
        if status == DecisionStatus::Pending {
            self.observe(
                &key.run_id,
                RunCommit::Decision(key, DecisionChange::Revoked),
            );
        }
        Ok(())
    }

    pub(crate) fn deny_decision(
        &mut self,
        key: &DecisionKey,
        now_ms: i64,
        receipt: &[u8],
    ) -> Result<()> {
        let tx = self.writer()?;
        let (pending, status) = read_decision(&tx, key)?.ok_or(Error::Missing("decision"))?;
        match status {
            DecisionStatus::Denied => return Ok(()),
            DecisionStatus::Consumed { .. } => return Err(Error::ReceiptUsed),
            DecisionStatus::Revoked => return Err(Error::StaleDecision),
            DecisionStatus::Pending if now_ms >= pending.expires_at_ms => {
                return Err(Error::StaleDecision);
            }
            DecisionStatus::Pending => {}
        }
        tx.execute(
            "UPDATE decisions SET revoked = 2, denial_receipt = ?5
             WHERE run_id = ?1 AND frame_key = ?2 AND step_id = ?3 AND nonce = ?4",
            params![
                key.run_id,
                key.frame.as_str(),
                key.step_id,
                key.nonce,
                receipt
            ],
        )?;
        tx.commit()?;
        self.observe(
            &key.run_id,
            RunCommit::Decision(key, DecisionChange::Denied),
        );
        Ok(())
    }

    pub(crate) fn signed_decision(&self, key: &DecisionKey) -> Result<Option<Vec<u8>>> {
        Ok(self
            .connection()
            .query_row(
                "SELECT coalesce(u.signed_receipt, d.denial_receipt)
             FROM decisions d LEFT JOIN decision_uses u USING (run_id, frame_key, step_id, nonce)
             WHERE d.run_id = ?1 AND d.frame_key = ?2 AND d.step_id = ?3 AND d.nonce = ?4",
                decision_params(key),
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()?
            .flatten())
    }

    pub(crate) fn effect_decision(&self, effect: &EffectKey) -> Result<Option<DecisionKey>> {
        Ok(self
            .connection()
            .query_row(
                "SELECT run_id, frame_key, step_id, nonce FROM decision_uses
             WHERE authority_id = ?1 AND effect_id = ?2",
                params![effect.authority_instance_id, effect.effect_id],
                |row| {
                    Ok(DecisionKey {
                        run_id: row.get(0)?,
                        frame: FrameKey(row.get(1)?),
                        step_id: row.get(2)?,
                        nonce: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Reserves an effect that requires no decision receipt according to the reducer.
    pub fn reserve_effect(&mut self, effect: &EffectRequest) -> Result<Reservation> {
        self.reserve(effect, None, None, None, false)
    }

    /// Consumes the exact receipt and reserves its effect in one durable transaction.
    /// The reducer must verify the signature and live policy before calling this method.
    /// `now_ms` is the conservative UTC upper bound used to check freshness.
    pub(crate) fn consume_and_reserve(
        &mut self,
        receipt: &DecisionReceipt,
        effect: &EffectRequest,
        now_ms: i64,
        budget: Option<AttemptBudget>,
        checkpoint: Option<(&FrameKey, &[u8])>,
    ) -> Result<Reservation> {
        self.reserve(effect, Some((receipt, now_ms)), budget, checkpoint, false)
    }

    fn reserve(
        &mut self,
        effect: &EffectRequest,
        endorsement: Option<(&DecisionReceipt, i64)>,
        budget: Option<AttemptBudget>,
        checkpoint: Option<(&FrameKey, &[u8])>,
        granted: bool,
    ) -> Result<Reservation> {
        let tx = self.writer()?;
        if !matches!(
            migration::run_fence_status_tx(&tx, &effect.run_id)?,
            RunFenceStatus::Unfenced
        ) {
            return Err(Error::RunFenced);
        }
        let recorded = read_effect(&tx, &effect.key)?;
        if let Some(saved) = &recorded {
            if &saved.request != effect
                || saved.receipt_id.as_ref() != endorsement.map(|(receipt, _)| &receipt.receipt_id)
            {
                return Err(Error::Conflict("effect reservation"));
            }
        } else {
            if endorsement.is_none() && afl_ir::is_remote_mutation(&effect.consumer.op_id) {
                let grant_authorized = granted
                    && tx
                        .prepare(
                            "SELECT 1 FROM grant_ledger
                             WHERE authority_instance_id = ?1
                               AND effect_id = ?2
                               AND run_id = ?3
                               AND call_frame_key = ?4
                               AND op_id = ?5",
                        )?
                        .exists(params![
                            effect.key.authority_instance_id,
                            effect.key.effect_id,
                            effect.run_id,
                            effect.frame.as_str(),
                            effect.consumer.op_id,
                        ])?;
                if !grant_authorized {
                    return Err(Error::Invalid("remote mutation requires signed approval"));
                }
            }
            if migration::lookup_paid_key_tx(
                &tx,
                &effect.run_id,
                &effect.key.authority_instance_id,
                &effect.idempotency_key,
            )?
            .is_some()
            {
                return Err(Error::PaidKeyDoubleSpend);
            }
        }

        let key = &effect.key;
        let attempt = if let Some(budget) = budget {
            let cost = i64::try_from(budget.attempt.cost_microusd).map_err(|_| Error::Budget)?;
            let tokens = i64::try_from(budget.attempt.tokens).map_err(|_| Error::Budget)?;
            if let Some(saved) = &recorded {
                let existing: Option<(i64, i64)> = tx
                    .query_row(
                        "SELECT reserved_cost_microusd, reserved_tokens FROM operation_attempts
                         WHERE authority_id = ?1 AND effect_id = ?2",
                        params![key.authority_instance_id, key.effect_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                // Check the reservation even when an earlier watch charge was settled.
                if existing.is_none()
                    || (!matches!(saved.state, EffectState::Completed(_))
                        && existing != Some((cost, tokens)))
                {
                    return Err(Error::Conflict("operation attempt"));
                }
                None
            } else {
                let used = migration::lineage_usage(&tx, &effect.run_id)?;
                if !fits(used.0, cost, budget.run.cost_microusd)
                    || !fits(used.1, tokens, budget.run.tokens)
                {
                    return Err(Error::Budget);
                }
                Some((cost, tokens))
            }
        } else {
            None
        };

        if recorded.is_none() {
            if tx.execute(
                "INSERT INTO effects VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'reserved', NULL)
                 ON CONFLICT (authority_id, idem) DO NOTHING",
                params![
                    key.authority_instance_id,
                    key.effect_id,
                    effect.idempotency_key,
                    effect.run_id,
                    effect.frame.as_str(),
                    effect.consumer.op_id,
                    effect.consumer.args_jcs
                ],
            )? == 0
            {
                return Err(Error::Conflict("effect idempotency key"));
            }
            if let Some((cost, tokens)) = attempt {
                tx.execute(
                    "INSERT INTO operation_attempts
                         (authority_id, effect_id, run_id, cost_microusd, tokens,
                          reserved_cost_microusd, reserved_tokens, launched, usage_reported)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?4, ?5, 0, 0)",
                    params![
                        key.authority_instance_id,
                        key.effect_id,
                        effect.run_id,
                        cost,
                        tokens
                    ],
                )?;
            }
        }

        if let Some((receipt, now_ms)) = endorsement {
            bind_receipt(&tx, receipt, effect, now_ms, recorded.is_some())?;
        }
        if let Some((frame, bytes)) = checkpoint {
            insert_checkpoint(&tx, &effect.run_id, frame, bytes)?;
        }

        tx.commit()?;
        if recorded.is_none()
            && let Some((receipt, _)) = endorsement
        {
            let key = &receipt.decision;
            self.observe(
                &key.run_id,
                RunCommit::Decision(key, DecisionChange::Consumed),
            );
        }
        Ok(match recorded {
            Some(saved) => Reservation::Replay(saved.state),
            None => Reservation::Send,
        })
    }

    pub(crate) fn reserve_operation(
        &mut self,
        effect: &EffectRequest,
        budget: AttemptBudget,
    ) -> Result<Reservation> {
        self.reserve(effect, None, Some(budget), None, false)
    }

    pub(crate) fn reserve_granted_operation(
        &mut self,
        effect: &EffectRequest,
        budget: AttemptBudget,
    ) -> Result<Reservation> {
        self.reserve(effect, None, Some(budget), None, true)
    }

    /// A committed entitlement may be claimed after restart. Once claimed it
    /// can only be reconciled, since the sender might already have gone out.
    pub(crate) fn claim_operation_launch(
        &mut self,
        key: &EffectKey,
        grant_time: Option<i64>,
    ) -> Result<bool> {
        self.claim_timed(key, grant_time, None, None)
    }

    /// Atomically claim a launch and persist optional remote worker target metadata
    /// so interrupted remote dispatches can reconcile after a client crash.
    #[cfg(test)]
    pub(crate) fn claim_launch_with_remote_target(
        &mut self,
        key: &EffectKey,
        remote_target: Option<&[u8]>,
    ) -> Result<bool> {
        self.claim_with_placement(key, None, remote_target)
    }

    pub(crate) fn claim_with_placement(
        &mut self,
        key: &EffectKey,
        grant_time: Option<i64>,
        remote_target: Option<&[u8]>,
    ) -> Result<bool> {
        self.claim_timed(key, grant_time, None, remote_target)
    }

    pub(crate) fn claim_watch_launch(&mut self, key: &EffectKey, started: i64) -> Result<bool> {
        self.claim_timed(key, None, Some(started), None)
    }

    fn claim_timed(
        &mut self,
        key: &EffectKey,
        grant_time: Option<i64>,
        watch_started_utc_ms: Option<i64>,
        remote_target: Option<&[u8]>,
    ) -> Result<bool> {
        let tx = self.writer()?;
        if let Some(now_ms) = grant_time
            && !launch_recorded(&tx, key)?
            && now_ms >= grant::paid_grant_expiry(&tx, key)?
        {
            return Err(Error::GrantExpired);
        }
        let claimed = tx.execute(
            "UPDATE operation_attempts SET launched = 1, remote_target = ?4, watch_started_utc_ms = ?3,
                watch_dispatched = CASE WHEN ?3 IS NOT NULL THEN 0 END
             WHERE authority_id = ?1 AND effect_id = ?2 AND launched = 0
               AND EXISTS (SELECT 1 FROM effects JOIN operation_attempts USING (authority_id, effect_id)
                           WHERE authority_id = ?1 AND effect_id = ?2 AND state = 'reserved'
                             AND NOT EXISTS (
                                 SELECT 1 FROM migrations
                                 WHERE source_run_id = effects.run_id AND state <> 'aborted_unfenced'
                             ))",
            params![key.authority_instance_id, key.effect_id, watch_started_utc_ms, remote_target],
        )? == 1;
        tx.commit()?;
        Ok(claimed)
    }

    /// Only the process that moves a durably unsent watch to dispatched can send.
    pub(crate) fn claim_watch_dispatch(&mut self, key: &EffectKey) -> Result<bool> {
        let tx = self.writer()?;
        let claimed = tx.execute(
            "UPDATE operation_attempts SET watch_dispatched = 1
             WHERE authority_id = ?1 AND effect_id = ?2 AND watch_dispatched = 0
               AND EXISTS (SELECT 1 FROM effects
                           WHERE authority_id = ?1 AND effect_id = ?2 AND state = 'reserved'
                             AND NOT EXISTS (
                                 SELECT 1 FROM migrations
                                 WHERE source_run_id = effects.run_id AND state <> 'aborted_unfenced'
                             ))",
            params![key.authority_instance_id, key.effect_id],
        )? == 1;
        tx.commit()?;
        Ok(claimed)
    }

    pub(crate) fn watch_attempt(&self, key: &EffectKey) -> Result<WatchAttempt> {
        let (started, retry, bytes, cost, tokens) = self.connection().query_row(
            "SELECT watch_started_utc_ms, watch_retry_at, watch_result, watch_cost_microusd, watch_tokens
             FROM operation_attempts WHERE authority_id = ?1 AND effect_id = ?2",
            params![key.authority_instance_id, key.effect_id],
            |row| Ok((
                row.get::<_, Option<i64>>(0)?,
                row.get::<_, Option<Vec<u8>>>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            )),
        )?;
        let usage = match (cost, tokens) {
            (Some(cost), Some(tokens)) => Some(Allowance {
                cost_microusd: cost.try_into().map_err(|_| Error::Unrecognized)?,
                tokens: tokens.try_into().map_err(|_| Error::Unrecognized)?,
            }),
            (None, None) => None,
            _ => return Err(Error::Unrecognized),
        };
        Ok(WatchAttempt {
            started,
            retry_at: retry
                .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| Error::Unrecognized))
                .transpose()?,
            result: bytes.map(|bytes| WatchResult { bytes, usage }),
        })
    }

    /// Journal the original result before settling the operation. A restart
    /// can finish settlement without consulting the executable again.
    pub(crate) fn record_watch_result(
        &mut self,
        key: &EffectKey,
        result: &[u8],
        usage: Option<Allowance>,
    ) -> Result<()> {
        let (cost, tokens) = if let Some(usage) = usage {
            (
                Some(i64::try_from(usage.cost_microusd).map_err(|_| Error::Budget)?),
                Some(i64::try_from(usage.tokens).map_err(|_| Error::Budget)?),
            )
        } else {
            (None, None)
        };
        let tx = self.writer()?;
        if tx.execute(
            "UPDATE operation_attempts SET watch_result = ?3, watch_cost_microusd = ?4, watch_tokens = ?5
             WHERE authority_id = ?1 AND effect_id = ?2 AND watch_dispatched = 1
               AND watch_result IS NULL AND watch_retry_at IS NULL
               AND (cost_microusd >= ?4 AND tokens >= ?5 OR ?4 IS NULL)
               AND EXISTS (SELECT 1 FROM effects
                           WHERE authority_id = ?1 AND effect_id = ?2
                             AND state IN ('reserved', 'ambiguous'))",
            params![key.authority_instance_id, key.effect_id, result, cost, tokens],
        )? != 1
        {
            return Err(Error::Conflict("watch result receipt"));
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn record_watch_failure(
        &mut self,
        key: &EffectKey,
        retry_at: &MonitorPollSchedule,
        usage: Option<Allowance>,
    ) -> Result<()> {
        let retry_at = serde_json::to_vec(retry_at).map_err(|_| Error::Unrecognized)?;
        let (cost, tokens) = match usage {
            Some(usage) => (
                Some(i64::try_from(usage.cost_microusd).map_err(|_| Error::Budget)?),
                Some(i64::try_from(usage.tokens).map_err(|_| Error::Budget)?),
            ),
            None => (None, None),
        };
        let tx = self.writer()?;
        if tx.execute(
            "UPDATE operation_attempts SET watch_retry_at = ?3,
                 cost_microusd = coalesce(?4, cost_microusd), tokens = coalesce(?5, tokens),
                 usage_reported = CASE WHEN ?4 IS NOT NULL THEN 1 ELSE usage_reported END
             WHERE authority_id = ?1 AND effect_id = ?2 AND watch_dispatched = 1
               AND watch_retry_at IS NULL AND watch_result IS NULL
               AND (cost_microusd >= ?4 AND tokens >= ?5 OR ?4 IS NULL)
               AND EXISTS (SELECT 1 FROM effects
                           WHERE authority_id = ?1 AND effect_id = ?2
                             AND state IN ('reserved', 'ambiguous'))",
            params![
                key.authority_instance_id,
                key.effect_id,
                retry_at,
                cost,
                tokens
            ],
        )? != 1
        {
            return Err(Error::Conflict("watch attempt failure"));
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn remote_target(&self, key: &EffectKey) -> Result<Option<Vec<u8>>> {
        Ok(self.connection().query_row(
            "SELECT remote_target FROM operation_attempts WHERE authority_id = ?1 AND effect_id = ?2",
            params![key.authority_instance_id, key.effect_id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn launch_recorded(&self, key: &EffectKey) -> Result<bool> {
        launch_recorded(self.connection(), key)
    }

    pub(crate) fn note_unknown(&mut self, key: &EffectKey) -> Result<()> {
        let tx = self.writer()?;
        note_unknown(&tx, key)?;
        tx.commit()?;
        Ok(())
    }

    pub fn effect(&self, key: &EffectKey) -> Result<Option<(EffectRequest, EffectState)>> {
        Ok(read_effect(self.connection(), key)?.map(|saved| (saved.request, saved.state)))
    }

    pub(crate) fn completed_run_effects(
        &self,
        run_id: &str,
    ) -> Result<Vec<(EffectRequest, Vec<u8>)>> {
        let mut stmt = self.connection().prepare(
            "SELECT e.authority_id, e.effect_id, e.run_id, e.frame_key, e.idem, e.op_id, e.args_jcs, e.result
             FROM effects e
             JOIN operation_attempts a USING (authority_id, effect_id)
             WHERE e.run_id = ?1 AND e.state = 'completed' AND a.launched = 1 AND e.result IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![run_id], |row| {
            Ok((
                EffectRequest {
                    key: EffectKey {
                        authority_instance_id: row.get(0)?,
                        effect_id: row.get(1)?,
                    },
                    run_id: row.get(2)?,
                    frame: FrameKey(row.get(3)?),
                    idempotency_key: row.get(4)?,
                    consumer: ConsumerBinding {
                        op_id: row.get(5)?,
                        args_jcs: row.get(6)?,
                    },
                },
                row.get::<_, Vec<u8>>(7)?,
            ))
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// An ambiguous observation can be recorded without an operation attempt.
    /// A claimed attempt can also survive a crash while its effect is reserved.
    pub(crate) fn unresolved_effect(&self, run_id: &str) -> Result<Option<EffectKey>> {
        Ok(self
            .connection()
            .query_row(
                "SELECT effects.authority_id, effects.effect_id
                 FROM effects LEFT JOIN operation_attempts USING (authority_id, effect_id)
                 WHERE effects.run_id = ?1 AND state != 'completed'
                   AND (state = 'ambiguous' OR launched = 1)
                 ORDER BY effects.authority_id, effects.effect_id LIMIT 1",
                [run_id],
                |row| {
                    Ok(EffectKey {
                        authority_instance_id: row.get(0)?,
                        effect_id: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn effect_requests(
        &self,
        run_id: &str,
        authority: &str,
        pending_only: bool,
    ) -> Result<Vec<EffectRequest>> {
        let conn = self.connection();
        let mut statement = conn.prepare(
            "SELECT effect_id, frame_key, idem, op_id, args_jcs FROM effects
             WHERE run_id = ?1 AND authority_id = ?2 AND (NOT ?3 OR state != 'completed')
             ORDER BY effect_id",
        )?;
        statement
            .query_map(params![run_id, authority, pending_only], |row| {
                Ok(EffectRequest {
                    key: EffectKey {
                        authority_instance_id: authority.to_owned(),
                        effect_id: row.get(0)?,
                    },
                    run_id: run_id.to_owned(),
                    frame: FrameKey(row.get(1)?),
                    idempotency_key: row.get(2)?,
                    consumer: ConsumerBinding {
                        op_id: row.get(3)?,
                        args_jcs: row.get(4)?,
                    },
                })
            })?
            .collect::<std::result::Result<_, _>>()
            .map_err(Into::into)
    }

    pub(crate) fn record_provider_failure(
        &mut self,
        key: &EffectKey,
        usage: Allowance,
    ) -> Result<()> {
        let observed = serde_json::to_string(&usage).map_err(|_| Error::Unrecognized)?;
        // Retain the reservation as an accounting floor for an unresolved result.
        // The exact receipt is stored separately even if it exceeds SQLite's integer range.
        let cost = i64::try_from(usage.cost_microusd).unwrap_or(i64::MAX);
        let tokens = i64::try_from(usage.tokens).unwrap_or(i64::MAX);
        let tx = self.writer()?;
        if tx.execute(
            "UPDATE effects SET state = 'ambiguous'
             WHERE authority_id = ?1 AND effect_id = ?2 AND state IN ('reserved', 'ambiguous')",
            params![key.authority_instance_id, key.effect_id],
        )? != 1
            || tx.execute(
                "UPDATE operation_attempts SET provider_failure_usage = ?3,
                 cost_microusd = max(cost_microusd, ?4), tokens = max(tokens, ?5)
             WHERE authority_id = ?1 AND effect_id = ?2 AND launched = 1
               AND watch_dispatched IS NULL
               AND (provider_failure_usage IS NULL OR provider_failure_usage = ?3)",
                params![
                    key.authority_instance_id,
                    key.effect_id,
                    observed,
                    cost,
                    tokens
                ],
            )? != 1
        {
            return Err(Error::Conflict("provider attempt failure"));
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns provider usage observed even though the attempt yielded no confirmed result.
    pub fn provider_failure_usage(&self, key: &EffectKey) -> Result<Option<Allowance>> {
        let observed: Option<String> = self
            .connection()
            .query_row(
                "SELECT provider_failure_usage FROM operation_attempts
             WHERE authority_id = ?1 AND effect_id = ?2",
                params![key.authority_instance_id, key.effect_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        observed
            .map(|bytes| serde_json::from_str(&bytes).map_err(|_| Error::Unrecognized))
            .transpose()
    }

    /// Records a remote observation without granting permission to send. Competing
    /// inconclusive observations cannot replace each other, and a definitive result
    /// can settle any unresolved state. A settled result is immutable.
    pub fn record_reconciliation(
        &mut self,
        effect: &EffectRequest,
        state: &EffectState,
    ) -> Result<()> {
        self.reconcile(effect, state, None)
    }

    pub(crate) fn complete_operation(
        &mut self,
        effect: &EffectRequest,
        result: Vec<u8>,
        usage: Option<Allowance>,
    ) -> Result<()> {
        self.reconcile(effect, &EffectState::Completed(result), usage)
    }

    fn reconcile(
        &mut self,
        effect: &EffectRequest,
        state: &EffectState,
        usage: Option<Allowance>,
    ) -> Result<()> {
        let tx = self.writer()?;
        Self::reconcile_tx(&tx, effect, state, usage)?;
        tx.commit()?;
        Ok(())
    }

    fn reconcile_tx(
        tx: &rusqlite::Transaction<'_>,
        effect: &EffectRequest,
        state: &EffectState,
        usage: Option<Allowance>,
    ) -> Result<()> {
        let key = &effect.key;
        let saved = read_effect(tx, key)?.ok_or(Error::Missing("effect reservation"))?;
        if &saved.request != effect {
            return Err(Error::Conflict("effect reservation"));
        }
        let watch_failed = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM operation_attempts
                            WHERE authority_id = ?1 AND effect_id = ?2
                              AND watch_retry_at IS NOT NULL)",
            params![key.authority_instance_id, key.effect_id],
            |row| row.get::<_, bool>(0),
        )?;
        if watch_failed {
            return Err(Error::Conflict("watch attempt already failed"));
        }
        if usage.is_some() && matches!(saved.state, EffectState::Completed(_)) {
            return Err(Error::Conflict("operation attempt already settled"));
        }
        if &saved.state != state {
            let (tag, result) = match (saved.state, state) {
                (EffectState::Completed(_), _) | (_, EffectState::Reserved) => {
                    return Err(Error::Conflict("effect reconciliation"));
                }
                (_, EffectState::Completed(result)) => ("completed", Some(result)),
                (EffectState::Reserved, EffectState::Absent) => ("absent", None),
                (EffectState::Reserved, EffectState::Ambiguous) => ("ambiguous", None),
                _ => return Err(Error::Conflict("effect reconciliation")),
            };
            tx.execute(
                "UPDATE effects SET state = ?3, result = ?4 WHERE authority_id = ?1 AND effect_id = ?2",
                params![key.authority_instance_id, key.effect_id, tag, result],
            )?;
        }
        if let Some(usage) = usage {
            let amount = (
                i64::try_from(usage.cost_microusd).map_err(|_| Error::Budget)?,
                i64::try_from(usage.tokens).map_err(|_| Error::Budget)?,
            );
            if tx.execute(
                "UPDATE operation_attempts SET cost_microusd = ?3, tokens = ?4, usage_reported = 1
                 WHERE authority_id = ?1 AND effect_id = ?2 AND launched = 1
                   AND cost_microusd >= ?3 AND tokens >= ?4",
                params![key.authority_instance_id, key.effect_id, amount.0, amount.1],
            )? != 1
            {
                return Err(Error::Budget);
            }
        }
        Ok(())
    }

    fn connection(&self) -> &Connection {
        self.conn.as_ref().expect("Store connection")
    }

    fn writer(&mut self) -> Result<journal::Writer<'_>> {
        if self.lease.is_none() {
            return Err(Error::Invalid("read-only Store"));
        }
        journal::Writer::open(
            self.conn.as_mut().expect("Store connection"),
            &mut self.staging,
            self.journal.as_ref(),
        )
    }
}

fn fits(used: i64, attempt: i64, ceiling: u64) -> bool {
    used.checked_add(attempt)
        .is_some_and(|total| u64::try_from(total).is_ok_and(|total| total <= ceiling))
}

fn read_run(conn: &Connection, run_id: &str) -> Result<Option<RunHeader>> {
    Ok(conn
        .query_row(
            "SELECT pin_digest, header FROM runs WHERE run_id = ?1",
            [run_id],
            |row| {
                Ok(RunHeader {
                    pin_digest: row.get(0)?,
                    bytes: row.get(1)?,
                })
            },
        )
        .optional()?)
}

fn read_checkpoint(conn: &Connection, run_id: &str, frame: &FrameKey) -> Result<Option<Vec<u8>>> {
    Ok(conn
        .query_row(
            "SELECT checkpoint FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
            params![run_id, frame.as_str()],
            |row| row.get(0),
        )
        .optional()?)
}

fn decision_params(key: &DecisionKey) -> [&str; 4] {
    [&key.run_id, key.frame.as_str(), &key.step_id, &key.nonce]
}

fn read_decision(
    conn: &Connection,
    key: &DecisionKey,
) -> Result<Option<(PendingDecision, DecisionStatus)>> {
    Ok(conn
        .query_row(
            "SELECT d.expires_at_ms, d.choice, d.op_id, d.args_jcs, d.revoked,
                u.receipt_id, u.authority_id, u.effect_id
         FROM decisions d LEFT JOIN decision_uses u USING (run_id, frame_key, step_id, nonce)
         WHERE d.run_id = ?1 AND d.frame_key = ?2 AND d.step_id = ?3 AND d.nonce = ?4",
            decision_params(key),
            |row| {
                let pending = PendingDecision {
                    key: key.clone(),
                    expires_at_ms: row.get(0)?,
                    consuming_choice: row.get(1)?,
                    consumer: ConsumerBinding {
                        op_id: row.get(2)?,
                        args_jcs: row.get(3)?,
                    },
                };
                let status = if let Some(receipt_id) = row.get(5)? {
                    DecisionStatus::Consumed {
                        receipt_id,
                        effect: EffectKey {
                            authority_instance_id: row.get(6)?,
                            effect_id: row.get(7)?,
                        },
                    }
                } else {
                    match row.get::<_, i64>(4)? {
                        1 => DecisionStatus::Revoked,
                        2 => DecisionStatus::Denied,
                        _ => DecisionStatus::Pending,
                    }
                };
                Ok((pending, status))
            },
        )
        .optional()?)
}

fn read_preimage(conn: &Connection, key: &DecisionKey) -> Result<Option<Vec<u8>>> {
    Ok(conn.query_row(
        "SELECT preimage FROM decisions WHERE run_id = ?1 AND frame_key = ?2 AND step_id = ?3 AND nonce = ?4",
        decision_params(key),
        |row| row.get::<_, Option<Vec<u8>>>(0),
    ).optional()?.flatten())
}

fn read_effect(conn: &Connection, key: &EffectKey) -> Result<Option<StoredEffect>> {
    let row = conn.query_row(
        "SELECT e.run_id, e.frame_key, e.idem, e.op_id, e.args_jcs, e.state, e.result, u.receipt_id
         FROM effects e LEFT JOIN decision_uses u USING (authority_id, effect_id)
         WHERE e.authority_id = ?1 AND e.effect_id = ?2",
        params![key.authority_instance_id, key.effect_id],
        |row| Ok((
            EffectRequest {
                key: key.clone(), run_id: row.get(0)?, frame: FrameKey(row.get(1)?),
                idempotency_key: row.get(2)?,
                consumer: ConsumerBinding { op_id: row.get(3)?, args_jcs: row.get(4)? },
            },
            row.get::<_, String>(5)?,
            row.get::<_, Option<Vec<u8>>>(6)?,
            row.get(7)?,
        )),
    ).optional()?;
    row.map(|(effect, state, result, receipt_id)| {
        let state = match (state.as_str(), result) {
            ("reserved", None) => EffectState::Reserved,
            ("absent", None) => EffectState::Absent,
            ("ambiguous", None) => EffectState::Ambiguous,
            ("completed", Some(result)) => EffectState::Completed(result),
            _ => return Err(Error::Unrecognized),
        };
        Ok(StoredEffect {
            request: effect,
            state,
            receipt_id,
        })
    })
    .transpose()
}

fn launch_recorded(conn: &Connection, key: &EffectKey) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT launched FROM operation_attempts WHERE authority_id = ?1 AND effect_id = ?2",
        params![key.authority_instance_id, key.effect_id],
        |row| row.get(0),
    )?)
}

fn note_unknown(conn: &Connection, key: &EffectKey) -> Result<()> {
    conn.execute(
        "UPDATE effects SET state = 'ambiguous'
         WHERE authority_id = ?1 AND effect_id = ?2 AND state = 'reserved'
           AND EXISTS (SELECT 1 FROM operation_attempts
                       WHERE authority_id = ?1 AND effect_id = ?2 AND launched = 1 AND watch_dispatched IS NOT 0)",
        params![key.authority_instance_id, key.effect_id],
    )?;
    Ok(())
}

fn insert_checkpoint(
    conn: &Connection,
    run_id: &str,
    frame: &FrameKey,
    bytes: &[u8],
) -> Result<bool> {
    let inserted = conn.execute(
        "INSERT INTO checkpoints VALUES (?1, ?2, ?3) ON CONFLICT (run_id, frame_key) DO NOTHING",
        params![run_id, frame.as_str(), bytes],
    )? != 0;
    if !inserted && read_checkpoint(conn, run_id, frame)?.as_deref() != Some(bytes) {
        return Err(Error::Conflict("checkpoint"));
    }
    Ok(inserted)
}

fn bind_receipt(
    conn: &Connection,
    receipt: &DecisionReceipt,
    effect: &EffectRequest,
    now_ms: i64,
    replay: bool,
) -> Result<()> {
    let key = &receipt.decision;
    let (pending, status) = read_decision(conn, key)?.ok_or(Error::Missing("decision"))?;
    let run = read_run(conn, &key.run_id)?.ok_or(Error::Missing("run"))?;
    if effect.run_id != key.run_id
        || run.pin_digest != receipt.pin_digest
        || pending.expires_at_ms != receipt.expires_at_ms
        || pending.consuming_choice != receipt.prepared_choice
        || read_preimage(conn, key)?.is_none()
        || pending.consumer != receipt.consumer
        || effect.consumer != receipt.consumer
    {
        return Err(Error::BindingMismatch);
    }

    match status {
        DecisionStatus::Consumed {
            receipt_id,
            effect: used,
        } if replay && receipt_id == receipt.receipt_id && used == effect.key => return Ok(()),
        DecisionStatus::Consumed { .. } => return Err(Error::ReceiptUsed),
        DecisionStatus::Revoked | DecisionStatus::Denied => return Err(Error::StaleDecision),
        DecisionStatus::Pending if now_ms >= pending.expires_at_ms => {
            return Err(Error::StaleDecision);
        }
        DecisionStatus::Pending => {}
    }
    if replay
        || conn.execute(
            "INSERT INTO decision_uses VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (receipt_id) DO NOTHING",
            params![
                receipt.receipt_id,
                receipt.signed_bytes,
                key.run_id,
                key.frame.as_str(),
                key.step_id,
                key.nonce,
                effect.key.authority_instance_id,
                effect.key.effect_id
            ],
        )? == 0
    {
        return Err(Error::ReceiptUsed);
    }
    Ok(())
}

#[cfg(test)]
mod expiry_tests {
    use super::*;

    #[test]
    fn expiry_competes_with_consumption_and_denial_across_store_handles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let mut expirer = Store::create(&path).unwrap();
        let mut voter = Store::open(&path).unwrap();
        let header = RunHeader {
            pin_digest: format!("sha256:{}", "a".repeat(64)),
            bytes: b"{}".to_vec(),
        };
        let checkpoint = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"cancelled","value":"decide_expired"}}"#;
        for winner in ["expiry", "consume", "deny"] {
            expirer.record_run(winner, &header).unwrap();
            let key = DecisionKey {
                run_id: winner.into(),
                frame: FrameKey::new("fk1:vote").unwrap(),
                step_id: "vote".into(),
                nonce: "a".repeat(64),
            };
            let consumer = ConsumerBinding {
                op_id: crate::approval::STRUCTURAL_DECISION_OP.into(),
                args_jcs: b"{}".to_vec(),
            };
            let pending = PendingDecision {
                key: key.clone(),
                expires_at_ms: 10,
                consuming_choice: "approve".into(),
                consumer: consumer.clone(),
            };
            expirer.record_pending_decision(&pending, b"{}").unwrap();
            let effect = EffectRequest {
                key: EffectKey {
                    authority_instance_id: "test".into(),
                    effect_id: winner.into(),
                },
                run_id: winner.into(),
                frame: key.frame.clone(),
                idempotency_key: winner.into(),
                consumer: consumer.clone(),
            };
            let receipt = DecisionReceipt {
                receipt_id: format!("sha256:{}", "b".repeat(64)),
                signed_bytes: b"{}".to_vec(),
                decision: key.clone(),
                pin_digest: header.pin_digest.clone(),
                expires_at_ms: pending.expires_at_ms,
                prepared_choice: pending.consuming_choice,
                consumer,
            };
            let expire = |store: &mut Store, now| {
                store
                    .expire_decision_with_checkpoint(&key, now, &key.frame, checkpoint)
                    .unwrap()
            };
            assert!(!expire(&mut expirer, 9));
            if winner == "expiry" {
                assert!(expire(&mut expirer, 10));
                let bytes = voter.checkpoint(winner, &key.frame).unwrap().unwrap();
                assert_eq!(
                    crate::reducer::checkpoint_cancellation(&bytes)
                        .unwrap()
                        .as_deref(),
                    Some("decide_expired")
                );
                assert!(matches!(
                    voter.consume_and_reserve(&receipt, &effect, 9, None, None),
                    Err(Error::StaleDecision)
                ));
                assert!(matches!(
                    voter.deny_decision(&key, 9, b"{}"),
                    Err(Error::StaleDecision)
                ));
                assert_eq!(
                    voter.decision(&key).unwrap().unwrap().1,
                    DecisionStatus::Revoked
                );
                assert!(voter.effect(&effect.key).unwrap().is_none());
            } else {
                if winner == "consume" {
                    assert_eq!(
                        voter
                            .consume_and_reserve(&receipt, &effect, 9, None, None)
                            .unwrap(),
                        Reservation::Send
                    );
                } else {
                    voter.deny_decision(&key, 9, b"{}").unwrap();
                }
                let settled = voter.decision(&key).unwrap().unwrap().1;
                assert!(!expire(&mut expirer, 10));
                assert_eq!(expirer.decision(&key).unwrap().unwrap().1, settled);
                assert!(expirer.checkpoint(winner, &key.frame).unwrap().is_none());
            }
            // A settled decision does not hide that the run has moved elsewhere.
            voter
                .connection()
                .execute(
                    "INSERT INTO migrations VALUES (?1, ?1, ?1 || '-target', 'old', 'new', 'step',
                        'owner', 1, 'cutover_pending', NULL, 1, 1, NULL)",
                    [winner],
                )
                .unwrap();
            assert!(matches!(
                expirer.expire_decision_with_checkpoint(&key, 10, &key.frame, checkpoint),
                Err(Error::RunFenced)
            ));
        }
    }
}
