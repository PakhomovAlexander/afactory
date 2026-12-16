//! The CLI journal worker compiles this module privately and admits the run's
//! recorded cluster before executing a transaction. Engine tests share the
//! implementation to exercise SQLite replay and fence checks.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::cluster::{ClusterCoordinator, EtcdBackend, OwnerFence};
use super::storage::journal_protocol::{Action, Request, identity, revision};
use super::storage::{Error, Result};

pub(super) fn execute_authorized<B: EtcdBackend>(
    conn: &mut Connection,
    request: Request<'_>,
    coordinator: &ClusterCoordinator<B>,
    acquired: impl FnOnce(&str),
) -> Result<Option<i64>> {
    let run_id = request.run_id;
    let epoch = i64::try_from(request.fence.owner_epoch).map_err(|_| Error::JournalFence)?;
    execute(conn, run_id, epoch, request.action, acquired, |action| {
        authorize(coordinator, run_id, &request.fence, action)
    })
}

pub(super) fn authorize<B: EtcdBackend>(
    coordinator: &ClusterCoordinator<B>,
    run_id: &str,
    fence: &OwnerFence,
    action: &Action<'_>,
) -> Result<Option<String>> {
    match action {
        Action::Stage { .. } => coordinator
            .check_slot_fence(run_id, "root", fence)
            .map(|()| None),
        Action::Open { .. } | Action::Project { .. } => coordinator.root_journal_for_owner(
            run_id,
            fence,
            matches!(action, Action::Project { .. }),
        ),
    }
    .map_err(|_| Error::JournalFence)
}

pub(super) fn execute(
    conn: &mut Connection,
    run_id: &str,
    epoch: i64,
    action: Action<'_>,
    acquired: impl FnOnce(&str),
    authorize: impl Fn(&Action<'_>) -> Result<Option<String>>,
) -> Result<Option<i64>> {
    let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let committed = authorize(&action)?;
    let recheck = || {
        if authorize(&action)? != committed {
            return Err(Error::JournalFence);
        }
        Ok(())
    };
    let projected = match &action {
        Action::Open { published } => {
            if *published != committed.as_deref() {
                return Err(Error::JournalFence);
            }
            acquired("journal-open-writer");
            let current = tx
                .query_row(
                    "SELECT epoch, settled IS NOT NULL FROM cluster_journal WHERE run_id = ?1",
                    [run_id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()?;
            if let Some((current_epoch, settled)) = current {
                if current_epoch >= epoch {
                    return Err(Error::JournalFence);
                }
                if settled && committed.is_none() {
                    return Err(Error::Missing("quorum-published AFL journal identity"));
                }
            }
            if let Some(token) = committed.as_deref() {
                settle(&mut tx, run_id, token)?;
            }
            tx.execute(
                "INSERT INTO cluster_journal (run_id, epoch) VALUES (?1, ?2)
             ON CONFLICT (run_id) DO UPDATE SET epoch = excluded.epoch,
                pending = NULL, base = NULL, changes = NULL",
                params![run_id, epoch],
            )?;
            None
        }
        Action::Stage {
            token,
            base,
            changes,
        } => {
            acquired("journal-stage-writer");
            if *token != identity(run_id, epoch, *base, changes.as_ref()) {
                return Err(Error::Unrecognized);
            }
            if tx.execute(
                "UPDATE cluster_journal SET pending = ?3, base = ?4, changes = ?5
             WHERE run_id = ?1 AND epoch = ?2 AND pending IS NULL",
                params![run_id, epoch, token, base, changes.as_ref()],
            )? != 1
            {
                return Err(Error::JournalFence);
            }
            None
        }
        Action::Project { token } => {
            let committed = committed
                .as_deref()
                .filter(|head| *head == *token)
                .ok_or(Error::JournalFence)?;
            acquired("journal-project-writer");
            if !tx.query_row(
                "SELECT epoch = ?2 FROM cluster_journal WHERE run_id = ?1",
                params![run_id, epoch],
                |row| row.get::<_, bool>(0),
            )? {
                return Err(Error::JournalFence);
            }
            let before = revision(&tx)?;
            Some((before, settle(&mut tx, run_id, committed)?))
        }
    };
    let materializing = !matches!(action, Action::Stage { .. });
    if materializing {
        recheck()?;
    }
    tx.commit()?;
    // A lease can be lost during SQLite commit. The published redo remains
    // recoverable, but a stale owner must not report success.
    if materializing {
        recheck()?;
    }
    match projected {
        Some((before, true)) => Ok(Some(before)),
        Some((_, false)) => Err(Error::JournalConflict),
        None => Ok(None),
    }
}

fn settle(tx: &mut Transaction<'_>, run_id: &str, token: &str) -> Result<bool> {
    if let Some(applied) = tx
        .query_row(
            "SELECT applied FROM cluster_journal WHERE run_id = ?1 AND settled = ?2",
            params![run_id, token],
            |row| row.get(0),
        )
        .optional()?
    {
        return Ok(applied);
    }
    let (epoch, base, changes): (i64, i64, String) = tx
        .query_row(
            "SELECT epoch, base, changes FROM cluster_journal WHERE run_id = ?1 AND pending = ?2",
            params![run_id, token],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or(Error::Missing("quorum-published AFL journal transaction"))?;
    if token != identity(run_id, epoch, base, &changes) {
        return Err(Error::Unrecognized);
    }
    let applied = apply(tx, &changes)?;
    if applied {
        tx.execute("UPDATE store_identity SET revision = revision + 1", [])?;
    }
    tx.execute(
        "UPDATE cluster_journal SET settled = ?2, applied = ?3,
            pending = NULL, base = NULL, changes = NULL WHERE run_id = ?1",
        params![run_id, token, applied],
    )?;
    Ok(applied)
}

fn apply(tx: &mut Transaction<'_>, changes: &str) -> Result<bool> {
    let savepoint = tx.savepoint()?;
    for statement in changes.split_terminator(";\n") {
        match savepoint.execute(statement, []) {
            Ok(1) => {}
            // Other runs can change shared entity memory during publication.
            // A changed preimage invalidates the entire conditional transaction.
            Ok(_) => return Ok(false),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        }
    }
    savepoint.commit()?;
    Ok(true)
}
