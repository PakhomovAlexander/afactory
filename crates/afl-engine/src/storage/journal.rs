//! A clustered write is computed on a private SQLite snapshot. The staged redo
//! is durable in the original database before its identity can be published by
//! quorum. Recovery materializes only that identity, atomically with settlement.
use std::ops::Deref;

use rusqlite::{
    Connection, Transaction, TransactionBehavior,
    backup::{Backup, StepResult},
};

use super::journal_protocol::{Action, Reply, Request, advance, identity, revision};
use super::{Error, Result};
use crate::cluster::OwnerFence;

#[cfg(test)]
fn execute_fixture(
    conn: &mut Connection,
    run_id: &str,
    epoch: i64,
    action: Action<'_>,
    acquired: impl FnOnce(&str),
) -> Result<Option<i64>> {
    super::journal_executor::execute(conn, run_id, epoch, action, acquired, |action| {
        Ok(match action {
            Action::Open { published } => published.map(str::to_owned),
            Action::Project { token } => Some((*token).to_owned()),
            Action::Stage { .. } => None,
        })
    })
}

type Publish = dyn Fn(&str) -> Result<()> + Send;
type WorkerCommand = dyn Fn(&std::path::Path) -> std::process::Command + Send;

pub(super) struct JournalWorker {
    pub command: Box<WorkerCommand>,
    pub location: super::path::Location,
    pub identity: nix::sys::stat::FileStat,
    pub fence: OwnerFence,
}

impl JournalWorker {
    fn execute(&self, run_id: &str, action: Action<'_>) -> Result<Option<i64>> {
        let mut command = (self.command)(&self.location.database_path()?);
        let input = serde_json::to_vec(&Request {
            device: self.identity.st_dev,
            inode: self.identity.st_ino,
            run_id,
            fence: self.fence.clone(),
            action,
        })
        .map_err(std::io::Error::other)?;
        let child = af_process::run_supervised(
            &mut command,
            Some(input),
            std::time::Duration::from_secs(15),
        )
        .map_err(std::io::Error::other)?;
        if !child.status.success() || child.truncation.is_truncated() {
            return Err(std::io::Error::other("AFL journal worker failed").into());
        }
        let reply = child
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .next_back()
            .ok_or(Error::Unrecognized)?;
        match serde_json::from_slice(reply).map_err(std::io::Error::other)? {
            Reply::Committed(revision) => Ok(revision),
            Reply::Fence => Err(Error::JournalFence),
            Reply::Conflict => Err(Error::JournalConflict),
            Reply::Failed(error) => Err(std::io::Error::other(error).into()),
        }
    }
}

pub(super) struct Journal {
    run_id: String,
    epoch: i64,
    publish: Box<Publish>,
    worker: Option<JournalWorker>,
}

impl Journal {
    pub(super) fn open(
        conn: &mut Connection,
        run_id: &str,
        epoch: u64,
        published: Option<&str>,
        publish: impl Fn(&str) -> Result<()> + Send + 'static,
        worker: Option<JournalWorker>,
    ) -> Result<Self> {
        let journal = Self {
            run_id: run_id.into(),
            epoch: i64::try_from(epoch).map_err(|_| Error::JournalFence)?,
            publish: Box::new(publish),
            worker,
        };
        journal.execute(conn, Action::Open { published })?;
        Ok(journal)
    }

    fn execute(&self, _conn: &mut Connection, action: Action<'_>) -> Result<Option<i64>> {
        match &self.worker {
            Some(worker) => worker.execute(&self.run_id, action),
            #[cfg(test)]
            None => execute_fixture(_conn, &self.run_id, self.epoch, action, |_| {}),
            #[cfg(not(test))]
            None => Err(Error::JournalFence),
        }
    }

    fn commit(&self, conn: &mut Connection, base: i64, changes: &str) -> Result<bool> {
        let token = identity(&self.run_id, self.epoch, base, changes);
        self.execute(
            conn,
            Action::Stage {
                token: &token,
                base,
                changes: changes.into(),
            },
        )?;

        // The durable stage survives an unknown publication outcome. No
        // shared SQLite transaction spans the quorum call.
        (self.publish)(&token)?;
        Ok(self.execute(conn, Action::Project { token: &token })? == Some(base))
    }
}

pub(super) struct Writer<'a> {
    tx: Transaction<'a>,
    publication: Option<(&'a mut Connection, &'a Journal)>,
    starting_changes: u64,
}

impl<'a> Deref for Writer<'a> {
    type Target = Transaction<'a>;

    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

impl<'a> Writer<'a> {
    pub(super) fn open(
        conn: &'a mut Connection,
        staging: &'a mut Option<Connection>,
        journal: Option<&'a Journal>,
    ) -> Result<Self> {
        let (tx, publication) = if let Some(journal) = journal {
            let live_revision = revision(conn)?;
            let current = staging.as_ref().map(revision).transpose()?;
            if current != Some(live_revision) {
                // An empty filename opens a private disk-backed temporary SQLite
                // database. The shared connection holds no locks during reduction.
                let mut copy = Connection::open("")?;
                if Backup::new(conn, &mut copy)?.step(-1)? != StepResult::Done {
                    return Err(Error::JournalConflict);
                }
                copy.pragma_update(None, "foreign_keys", true)?;
                copy.pragma_update(None, "trusted_schema", false)?;
                install_redo(&copy)?;
                *staging = Some(copy);
            }
            let tx = staging
                .as_mut()
                .expect("journal staging connection")
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM temp.journal_redo", [])?;
            (tx, Some((conn, journal)))
        } else {
            (
                conn.transaction_with_behavior(TransactionBehavior::Immediate)?,
                None,
            )
        };
        let starting_changes = tx.total_changes();
        Ok(Self {
            tx,
            publication,
            starting_changes,
        })
    }

    pub(super) fn commit(self) -> Result<()> {
        let Self {
            tx,
            publication,
            starting_changes,
        } = self;
        if let Some((conn, journal)) = publication {
            let base = revision(&tx)?;
            let mut query = tx.prepare("SELECT statement FROM temp.journal_redo ORDER BY rowid")?;
            let mut rows = query.query([])?;
            let mut redo = String::new();
            while let Some(row) = rows.next()? {
                redo.push_str(row.get_ref(0)?.as_str().map_err(|_| Error::Unrecognized)?);
                redo.push_str(";\n");
            }
            drop(rows);
            drop(query);
            if redo.is_empty() {
                tx.rollback()?;
            } else if journal.commit(conn, base, &redo)? {
                advance(&tx)?;
                tx.commit()?;
            } else {
                // A peer can change the shared EventLog sequence during publication.
                // Refresh the private snapshot before using it for another write.
                tx.rollback()?;
            }
        } else {
            if tx.total_changes() != starting_changes {
                advance(&tx)?;
            }
            tx.commit()?;
        }
        Ok(())
    }
}

// The current Store uses STRICT tables with explicit primary keys. Capture
// ordered row mutations, including updates issued through RETURNING, without
// re-running reducer logic. Hex literals preserve NULs and arbitrary blobs.
fn install_redo(conn: &Connection) -> Result<()> {
    conn.execute_batch("CREATE TEMP TABLE journal_redo (statement TEXT NOT NULL)")?;
    let mut tables = conn.prepare(
        "SELECT name FROM main.sqlite_schema WHERE type = 'table'
         AND name NOT IN ('store_identity', 'cluster_journal') ORDER BY name",
    )?;
    let names = tables.query_map([], |row| row.get::<_, String>(0))?;
    for (index, name) in names.enumerate() {
        let name = name?;
        let mut columns =
            conn.prepare("SELECT name, pk FROM pragma_table_info(?1) ORDER BY cid")?;
        let columns = columns
            .query_map([&name], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let values = columns
            .iter()
            .map(|(column, _)| value("new", column))
            .collect::<Vec<_>>()
            .join(" || ',' || ");
        let assignments = columns
            .iter()
            .map(|(column, _)| format!("'\"{column}\"=' || {}", value("new", column)))
            .collect::<Vec<_>>()
            .join(" || ',' || ");
        let preimage = columns
            .iter()
            .map(|(column, _)| format!("'\"{column}\" IS ' || {}", value("old", column)))
            .collect::<Vec<_>>()
            .join(" || ' AND ' || ");
        if !columns.iter().any(|(_, pk)| *pk > 0) {
            return Err(Error::Unrecognized);
        }
        for (event, statement) in [
            ("INSERT", insert_redo(&name, &columns, &values)),
            (
                "UPDATE",
                format!("'UPDATE \"{name}\" SET ' || {assignments} || ' WHERE ' || {preimage}"),
            ),
            (
                "DELETE",
                format!("'DELETE FROM \"{name}\" WHERE ' || {preimage}"),
            ),
        ] {
            conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER redo_{index}_{event} AFTER {event} ON main.\"{name}\"
                 BEGIN INSERT INTO journal_redo VALUES ({statement}); END;"
            ))?;
        }
    }
    Ok(())
}

fn insert_redo(name: &str, columns: &[(String, i64)], values: &str) -> String {
    let insert = |values: &str| format!("'INSERT INTO \"{name}\" VALUES (' || {values} || ')'");
    let ordinary = insert(values);
    if name != "memory_store" {
        return ordinary;
    }
    let sequence = |column, offset| {
        let vals = columns
            .iter()
            .map(|(name, _)| match name.as_str() {
                name if name == column => format!(
                    "'(SELECT coalesce(max(seq), 0){offset} FROM memory_store WHERE kind = ''event_log'' AND run_key = '''' AND scope_key = ' || {} || ' AND memory_name = ' || {} || ')'",
                    value("new", "scope_key"),
                    value("new", "memory_name")
                ),
                name => value("new", name),
            })
            .collect::<Vec<_>>()
            .join(" || ',' || ");
        insert(&vals)
    };
    // The event and its receipt are adjacent in redo order. Allocate in the
    // shared transaction and give the receipt the sequence of that same event.
    let event = sequence("seq", " + 1");
    let receipt = sequence("version", "");
    format!(
        "CASE new.kind WHEN 'event_log' THEN {event} WHEN 'idem_log' THEN {receipt} ELSE {ordinary} END"
    )
}

fn value(row: &str, column: &str) -> String {
    let value = format!("{row}.\"{column}\"");
    format!(
        "(CASE typeof({value}) WHEN 'text' THEN 'CAST(X''' || hex({value}) || ''' AS TEXT)'
          ELSE quote({value}) END)"
    )
}

#[cfg(test)]
mod tests {
    use super::super::journal_executor::execute_authorized;
    use super::*;
    use crate::cluster::{ClusterCoordinator, EtcdBackend, InMemoryEtcd, RunRootHeader};
    use rusqlite::{OptionalExtension, params};
    use std::sync::{Arc, Mutex};

    fn open(
        conn: &mut Connection,
        run_id: &str,
        epoch: u64,
        published: Option<&str>,
        publish: impl Fn(&str) -> Result<()> + Send + 'static,
    ) -> Result<Journal> {
        Journal::open(conn, run_id, epoch, published, publish, None)
    }

    fn fixture(path: &std::path::Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        for sql in crate::storage::schema::SCHEMA {
            conn.execute(sql, []).unwrap();
        }
        conn.execute(
            "INSERT INTO store_identity VALUES (?1, 0)",
            [crate::storage::STORE_ID],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO runs (run_id, pin_digest, header) VALUES ('run', 'pin', X'00')",
            [],
        )
        .unwrap();

        conn
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn inconsistent_http_head_cannot_discard_the_first_pending_journal() {
        use crate::cluster::{
            COMPACTION_WATERMARK_KEY, HttpEtcdV3Backend, slot_key, slot_lock_key,
        };
        use crate::storage::{JournalTarget, RunHeader, create_fixture};
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
        use rusqlite::OpenFlags;
        use serde_json::{Value, json};

        let dir = tempfile::tempdir().unwrap();
        let mut store = create_fixture(&dir, "runs.sqlite").unwrap();
        let path = store.location.database_path().unwrap();
        let run = "run";
        let pin = format!("sha256:{}", "a".repeat(64));
        store
            .record_run(
                run,
                &RunHeader {
                    pin_digest: pin.clone(),
                    bytes: vec![0],
                },
            )
            .unwrap();
        let conn = store.connection();
        let base = revision(conn).unwrap();
        let changes = "INSERT INTO checkpoints VALUES ('run', 'fk1:committed', X'01');\n";
        let token = identity(run, 1, base, changes);

        let mut quorum = ClusterCoordinator::new(InMemoryEtcd::default(), Default::default());
        quorum.init_depth_quotas(&Default::default()).unwrap();
        quorum
            .register_run(&RunRootHeader::new(run, 0, None, pin, 1).unwrap())
            .unwrap();
        let lease = quorum.backend_mut().grant_lease(30).unwrap();
        let owner = quorum
            .acquire_slot(run, "root", "owner", 0, Some(lease))
            .unwrap();
        let epoch = i64::try_from(owner.owner_epoch).unwrap();
        assert_eq!(epoch, 1);
        conn.execute(
            "INSERT INTO cluster_journal (run_id, epoch, pending, base, changes)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![run, epoch, token, base, changes],
        )
        .unwrap();
        let publication = quorum.prepare_root_journal(run, &owner, &token).unwrap();
        quorum.publish_root_journal(publication).unwrap();
        quorum.backend_mut().revoke_lease(lease).unwrap();
        let lease = quorum.backend_mut().grant_lease(30).unwrap();
        let successor = quorum
            .acquire_slot(run, "root", "successor", 0, Some(lease))
            .unwrap();

        let kv_json = |key: &str| {
            let entry = quorum.backend().get(key).unwrap().unwrap();
            json!({
                "key": BASE64.encode(entry.key),
                "value": BASE64.encode(entry.value),
                "create_revision": entry.create_revision.to_string(),
                "mod_revision": entry.mod_revision.to_string(),
                "version": entry.version.to_string(),
                "lease": (entry.lease_id.unwrap_or_default() as i64).to_string(),
            })
        };
        let journal_key = format!("/af/v2/runs/{run}/root_journal@1");
        let row = kv_json(&journal_key);
        let slot_key = slot_key(run, "root").unwrap();
        let lock_key = slot_lock_key(run, "root").unwrap();
        let slot = kv_json(&slot_key);
        let lock = kv_json(&lock_key);
        let response = Arc::new(Mutex::new(json!({})));
        let head_response = Arc::clone(&response);
        let backend = HttpEtcdV3Backend::connect_with_transport(
            Default::default(),
            move |url, body, read| {
                assert!(read);
                let body: Value = serde_json::from_slice(body).unwrap();
                Ok(match url {
                    "/v3/maintenance/status" => {
                        json!({"header": {"revision": "100"}, "dbSize": "4096"})
                    }
                    "/v3/kv/range" if body["count_only"] == true => {
                        json!({"header": {"revision": "100"}})
                    }
                    "/v3/kv/range" => {
                        let key = BASE64.decode(body["key"].as_str().unwrap()).unwrap();
                        if key == journal_key.as_bytes() {
                            head_response.lock().unwrap().clone()
                        } else if key == slot_key.as_bytes() {
                            json!({"count": "1", "kvs": [slot]})
                        } else if key == lock_key.as_bytes() {
                            json!({"count": "1", "kvs": [lock]})
                        } else {
                            assert_eq!(key, COMPACTION_WATERMARK_KEY.as_bytes());
                            json!({})
                        }
                    }
                    _ => panic!("unexpected Etcd request {url}"),
                })
            },
        )
        .unwrap();
        let coordinator = ClusterCoordinator::new(backend, Default::default());

        for empty in [
            json!({"header": {"revision": "100"}}),
            json!({"kvs": []}),
            json!({"count": "0"}),
            json!({"count": 0, "kvs": []}),
        ] {
            *response.lock().unwrap() = empty;
            assert_eq!(coordinator.root_journal_head(run).unwrap(), None);
        }
        for matching in [json!({"kvs": [row]}), json!({"count": 1, "kvs": [row]})] {
            *response.lock().unwrap() = matching;
            assert_eq!(
                coordinator.root_journal_head(run).unwrap().as_deref(),
                Some(token.as_str())
            );
        }

        let recover = |published, acquired: fn(&str)| {
            let request = Request {
                device: store.identity.st_dev,
                inode: store.identity.st_ino,
                run_id: run,
                fence: successor.clone(),
                action: Action::Open { published },
            };
            let target = JournalTarget::check(store.location.clone(), &path, &request)?;
            let mut writer = Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            target.prepare(&writer)?;
            execute_authorized(&mut writer, request, &coordinator, acquired)
        };
        let journal_state = || {
            conn.query_row(
                "SELECT epoch, pending, base, changes, settled, applied FROM cluster_journal",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<bool>>(5)?,
                    ))
                },
            )
            .unwrap()
        };
        let checkpoint = crate::storage::FrameKey::new("fk1:committed").unwrap();
        let before = journal_state();
        assert_eq!(
            before,
            (
                1,
                Some(token.clone()),
                Some(base),
                Some(changes.into()),
                None,
                None
            )
        );
        let mut wrong_key = row.clone();
        wrong_key["key"] = json!(BASE64.encode("wrong-key"));
        for inconsistent in [
            json!({"count": "1"}),
            json!({"count": 1, "kvs": {}}),
            json!({"count": "1", "kvs": []}),
            json!({"count": "1", "kvs": [wrong_key]}),
            json!({"kvs": [row, row]}),
            json!({"count": 0, "kvs": [row]}),
            json!({"count": "2", "kvs": [row]}),
            json!({"count": "1", "kvs": [row], "more": true}),
            json!({"count": "bad"}),
            json!({"count": "bad", "kvs": [row]}),
            json!({"count": -1, "kvs": [row]}),
            json!({"count": null}),
            json!({"count": "18446744073709551616", "kvs": [row]}),
        ] {
            *response.lock().unwrap() = inconsistent.clone();
            assert!(
                matches!(
                    coordinator.root_journal_head(run),
                    Err(crate::cluster::Error::InvalidBackendResponse {
                        endpoint: "/v3/kv/range",
                        ..
                    })
                ),
                "{inconsistent}"
            );
            for _ in 0..2 {
                assert!(
                    matches!(
                        recover(None, |_| panic!("inconsistent read authorized a writer")),
                        Err(Error::JournalFence)
                    ),
                    "{inconsistent}"
                );
                assert_eq!(journal_state(), before);
                assert_eq!(revision(conn).unwrap(), base);
                assert_eq!(store.checkpoint(run, &checkpoint).unwrap(), None);
            }
        }

        *response.lock().unwrap() = json!({"count": "1", "kvs": [row]});
        recover(Some(&token), |_| {}).unwrap();
        assert!(matches!(
            recover(Some(&token), |_| {}),
            Err(Error::JournalFence)
        ));
        assert_eq!(
            journal_state(),
            (
                successor.owner_epoch as i64,
                None,
                None,
                None,
                Some(token.clone()),
                Some(true)
            )
        );
        assert_eq!(revision(conn).unwrap(), base + 1);
        assert_eq!(store.checkpoint(run, &checkpoint).unwrap(), Some(vec![1]));
    }

    #[test]
    fn journal_worker_requires_committed_publication_for_projection_and_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("publication");
        let mut conn = fixture(&path);
        let mut coordinator = ClusterCoordinator::new(InMemoryEtcd::default(), Default::default());
        coordinator.init_depth_quotas(&Default::default()).unwrap();
        coordinator
            .register_run(
                &RunRootHeader::new("run", 0, None, format!("sha256:{}", "a".repeat(64)), 1)
                    .unwrap(),
            )
            .unwrap();
        let lease = coordinator.backend_mut().grant_lease(30).unwrap();
        let owner = coordinator
            .acquire_slot("run", "root", "owner", 0, Some(lease))
            .unwrap();
        let worker = |conn: &mut Connection,
                      coordinator: &ClusterCoordinator<_>,
                      fence: &OwnerFence,
                      action| {
            execute_authorized(
                conn,
                Request {
                    device: 0,
                    inode: 0,
                    run_id: "run",
                    fence: fence.clone(),
                    action,
                },
                coordinator,
                |_| {},
            )
        };
        worker(
            &mut conn,
            &coordinator,
            &owner,
            Action::Open { published: None },
        )
        .unwrap();
        let changes = "INSERT INTO checkpoints VALUES ('run', 'fk1:committed', X'01');\n";
        let token = identity("run", 1, 0, changes);
        worker(
            &mut conn,
            &coordinator,
            &owner,
            Action::Stage {
                token: &token,
                base: 0,
                changes: changes.into(),
            },
        )
        .unwrap();

        let prepared = coordinator
            .prepare_root_journal("run", &owner, &token)
            .unwrap();
        let staged = std::fs::read(&path).unwrap();
        let project = || Action::Project { token: &token };
        let recover = || Action::Open {
            published: Some(&token),
        };
        assert!(matches!(
            worker(&mut conn, &coordinator, &owner, project()),
            Err(Error::JournalFence)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), staged);

        let mut unpublished =
            ClusterCoordinator::new(coordinator.backend().clone(), Default::default());
        unpublished.backend_mut().revoke_lease(lease).unwrap();
        let takeover_lease = unpublished.backend_mut().grant_lease(30).unwrap();
        let takeover = unpublished
            .acquire_slot("run", "root", "takeover", 0, Some(takeover_lease))
            .unwrap();
        assert!(matches!(
            worker(&mut conn, &unpublished, &takeover, recover()),
            Err(Error::JournalFence)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), staged);

        coordinator.publish_root_journal(prepared).unwrap();
        assert!(matches!(
            worker(
                &mut conn,
                &coordinator,
                &owner,
                Action::Project {
                    token: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                }
            ),
            Err(Error::JournalFence)
        ));
        conn.execute(
            "UPDATE cluster_journal SET changes = 'altered' WHERE run_id = 'run'",
            [],
        )
        .unwrap();
        let altered = std::fs::read(&path).unwrap();
        assert!(matches!(
            worker(&mut conn, &coordinator, &owner, project()),
            Err(Error::Unrecognized)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), altered);
        conn.execute(
            "UPDATE cluster_journal SET changes = ?1 WHERE run_id = 'run'",
            [changes],
        )
        .unwrap();

        // Project twice on a private copy, leaving the original pending for recovery.
        let projected_path = directory.path().join("projection-control");
        std::fs::copy(&path, &projected_path).unwrap();
        let mut projected = Connection::open(projected_path).unwrap();
        for before in [0, 1] {
            assert_eq!(
                worker(&mut projected, &coordinator, &owner, project()).unwrap(),
                Some(before)
            );
            assert_eq!(revision(&projected).unwrap(), 1);
        }

        // Pause after the writer has acquired the SQLite lock and verified
        // the live publication. Revoke the lease and acquire a successor
        // while that same SQLite transaction is still open.
        let coordinator = std::cell::RefCell::new(coordinator);
        let successor = std::cell::OnceCell::new();
        let staged = std::fs::read(&path).unwrap();
        assert!(matches!(
            super::super::journal_executor::execute(
                &mut conn,
                "run",
                1,
                project(),
                |point| {
                    assert_eq!(point, "journal-project-writer");
                    let mut coordinator = coordinator.borrow_mut();
                    coordinator.backend_mut().revoke_lease(lease).unwrap();
                    let lease = coordinator.backend_mut().grant_lease(30).unwrap();
                    let fence = coordinator
                        .acquire_slot("run", "root", "successor", 0, Some(lease))
                        .unwrap();
                    assert_eq!(fence.owner_epoch, owner.owner_epoch + 1);
                    assert!(successor.set(fence).is_ok());
                },
                |action| super::super::journal_executor::authorize(
                    &coordinator.borrow(),
                    "run",
                    &owner,
                    action,
                ),
            ),
            Err(Error::JournalFence)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), staged);
        let coordinator = coordinator.into_inner();
        let successor = successor.into_inner().unwrap();
        for (fence, action) in [
            (&owner, project()),
            (&successor, project()),
            (&successor, Action::Open { published: None }),
        ] {
            assert!(matches!(
                worker(&mut conn, &coordinator, fence, action),
                Err(Error::JournalFence)
            ));
            assert_eq!(std::fs::read(&path).unwrap(), staged);
        }
        worker(&mut conn, &coordinator, &successor, recover()).unwrap();
        let checkpoint: Vec<u8> = conn
            .query_row(
                "SELECT checkpoint FROM checkpoints WHERE frame_key = 'fk1:committed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(checkpoint, [1]);
        assert_eq!(revision(&conn).unwrap(), 1);
    }

    #[test]
    fn clustered_writer_windows_recover_on_one_sqlite_lineage() {
        use std::sync::mpsc;
        use std::time::Duration;

        for phase in [
            "journal-open-writer",
            "journal-stage-writer",
            "journal-project-writer",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("paused-journal");
            let mut successor = fixture(&path);
            let changes = "INSERT INTO checkpoints VALUES ('run', 'fk1:owned', X'01');\n";
            let token = identity("run", 1, 0, changes);
            let published = phase == "journal-project-writer";
            if phase != "journal-open-writer" {
                open(&mut successor, "run", 1, None, |_| Ok(())).unwrap();
            }
            if published {
                execute_fixture(
                    &mut successor,
                    "run",
                    1,
                    Action::Stage {
                        token: &token,
                        base: 0,
                        changes: changes.into(),
                    },
                    |_| {},
                )
                .unwrap();
            }

            let (acquired, observe) = mpsc::channel();
            let (release, settle) = mpsc::channel();
            let worker_path = path.clone();
            let worker_token = token.clone();
            let worker = std::thread::spawn(move || {
                let mut conn = Connection::open(worker_path).unwrap();
                let action = match phase {
                    "journal-open-writer" => Action::Open { published: None },
                    "journal-stage-writer" => Action::Stage {
                        token: &worker_token,
                        base: 0,
                        changes: changes.into(),
                    },
                    _ => Action::Project {
                        token: &worker_token,
                    },
                };
                execute_fixture(&mut conn, "run", 1, action, |point| {
                    acquired.send(point.to_owned()).unwrap();
                    settle.recv_timeout(Duration::from_secs(5)).unwrap();
                })
                .unwrap()
            });
            assert_eq!(observe.recv_timeout(Duration::from_secs(5)).unwrap(), phase);
            successor.busy_timeout(Duration::ZERO).unwrap();
            let blocked = successor.execute_batch("BEGIN IMMEDIATE").unwrap_err();
            assert_eq!(
                blocked.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            assert_eq!(revision(&successor).unwrap(), 0);
            release.send(()).unwrap();
            worker.join().unwrap();

            let head = published.then_some(token.as_str());
            for epoch in [2, 3] {
                open(&mut successor, "run", epoch, head, |_| {
                    panic!("recovery must not publish");
                })
                .unwrap();
                let (settled, pending): (Option<String>, Option<String>) = successor
                    .query_row(
                        "SELECT settled, pending FROM cluster_journal WHERE run_id = 'run'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(settled.as_deref(), head);
                assert!(pending.is_none());
                let checkpoint: Option<Vec<u8>> = successor
                    .query_row(
                        "SELECT checkpoint FROM checkpoints WHERE frame_key = 'fk1:owned'",
                        [],
                        |row| row.get(0),
                    )
                    .optional()
                    .unwrap();
                assert_eq!(checkpoint, published.then(|| vec![1]));
                assert_eq!(revision(&successor).unwrap(), i64::from(published));
                assert!(matches!(
                    execute_fixture(
                        &mut successor,
                        "run",
                        1,
                        Action::Project { token: &token },
                        |_| {}
                    ),
                    Err(Error::JournalFence)
                ));
            }
            println!("confined SQLite writer acquisition and recovery: {phase}");
        }
    }

    #[test]
    fn clustered_event_log_rebases_two_private_appends_in_projection_order() {
        use crate::storage::{EventLogAppend, FrameKey, MemoryScopeKey, memory};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("concurrent-event-log");
        let mut first = fixture(&path);
        first
            .execute(
                "INSERT INTO runs (run_id, pin_digest, header) VALUES ('peer', 'pin', X'01')",
                [],
            )
            .unwrap();
        let mut second = Connection::open(&path).unwrap();
        second.pragma_update(None, "foreign_keys", true).unwrap();
        let first_journal = open(&mut first, "run", 1, None, |_| Ok(())).unwrap();
        let second_journal = open(&mut second, "peer", 1, None, |_| Ok(())).unwrap();
        let mut first_shadow = None;
        let mut second_shadow = None;
        let first_write =
            Writer::open(&mut first, &mut first_shadow, Some(&first_journal)).unwrap();
        let second_write =
            Writer::open(&mut second, &mut second_shadow, Some(&second_journal)).unwrap();
        let scope = MemoryScopeKey::for_entity("tenant", br#""entity""#).unwrap();
        let frame = FrameKey::new("fk1:append").unwrap();
        let entry = |run_id, payload| EventLogAppend {
            run_id,
            scope: &scope,
            memory_name: "shared",
            idempotency_key: "one",
            join_barrier_epoch: 0,
            canonical_frame_key: &frame,
            local_seq: 0,
            payload,
        };
        let left = entry("run", b"left");
        let right = entry("peer", b"right");
        assert_eq!(
            memory::apply_event_append(&first_write, &left).unwrap().seq,
            1
        );
        assert_eq!(
            memory::apply_event_append(&second_write, &right)
                .unwrap()
                .seq,
            1
        );
        second_write.commit().unwrap();
        first_write.commit().unwrap();
        drop((first, second));

        let mut reopened = Connection::open(&path).unwrap();
        let rows = reopened
            .prepare("SELECT seq, value FROM memory_store WHERE kind = 'event_log' ORDER BY seq")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, [(1, b"right".to_vec()), (2, b"left".to_vec())]);
        assert_eq!(revision(&reopened).unwrap(), 2);
        let tx = reopened.transaction().unwrap();
        for (entry, seq) in [(left, 2), (right, 1)] {
            let replay = memory::apply_event_append(&tx, &entry).unwrap();
            assert!(replay.replayed);
            assert_eq!(replay.seq, seq);
        }
    }

    #[test]
    fn staged_redo_replays_only_the_published_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sqlite-protocol-fixture");
        let mut conn = fixture(&path);
        let head = Arc::new(Mutex::new(None));
        let mut shadow = None;
        for (iteration, published) in [false, true].into_iter().enumerate() {
            let record = Arc::clone(&head);
            let epoch = 2 * iteration as u64 + 1;
            let journal = open(&mut conn, "run", epoch, None, move |token| {
                if published {
                    *record.lock().unwrap() = Some(token.to_owned());
                }
                Err(Error::JournalFence)
            })
            .unwrap();
            let tx = Writer::open(&mut conn, &mut shadow, Some(&journal)).unwrap();
            tx.execute(
                "INSERT INTO checkpoints VALUES ('run', ?1, ?2)",
                params!["fk1:frame\0suffix", b"\0\xff".as_slice()],
            )
            .unwrap();
            assert!(matches!(tx.commit(), Err(Error::JournalFence)));

            let token = head.lock().unwrap();
            let mut successor = Connection::open(&path).unwrap();
            successor.pragma_update(None, "foreign_keys", true).unwrap();
            open(&mut successor, "run", epoch + 1, token.as_deref(), |_| {
                Ok(())
            })
            .unwrap();
            let saved = successor
                .query_row("SELECT frame_key, checkpoint FROM checkpoints", [], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .optional()
                .unwrap();
            let expected = published.then(|| ("fk1:frame\0suffix".to_owned(), vec![0, 255]));
            assert_eq!(saved, expected);
        }
        let published = head.lock().unwrap();
        open(&mut conn, "run", 5, published.as_deref(), |_| Ok(())).unwrap();
        let checkpoint_count: i64 = conn
            .query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0))
            .unwrap();
        assert_eq!(checkpoint_count, 1);
        assert_eq!(revision(&conn).unwrap(), 1);
        assert_eq!(
            conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
    }

    #[test]
    fn conflicting_redo_rolls_back_the_whole_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sqlite-conflict-fixture");
        let mut conn = fixture(&path);
        conn.execute(
            "INSERT INTO checkpoints VALUES ('run', 'fk1:existing', X'00')",
            [],
        )
        .unwrap();
        let path_for_peer = path.clone();
        let head = Arc::new(Mutex::new(None));
        let recorded = Arc::clone(&head);
        let journal = open(&mut conn, "run", 1, None, move |token| {
            *recorded.lock().unwrap() = Some(token.to_owned());
            let mut peer = Connection::open(&path_for_peer)?;
            let mut staging = None;
            let tx = Writer::open(&mut peer, &mut staging, None)?;
            tx.execute(
                "UPDATE checkpoints SET checkpoint = X'01' WHERE frame_key = 'fk1:existing'",
                [],
            )?;
            tx.commit()
        })
        .unwrap();

        let mut shadow = None;
        let tx = Writer::open(&mut conn, &mut shadow, Some(&journal)).unwrap();
        tx.execute(
            "INSERT INTO checkpoints VALUES ('run', 'fk1:side-effect', X'02')",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE checkpoints SET checkpoint = X'03' WHERE frame_key = 'fk1:existing'",
            [],
        )
        .unwrap();
        assert!(matches!(tx.commit(), Err(Error::JournalConflict)));
        let published = head.lock().unwrap();
        open(&mut conn, "run", 2, published.as_deref(), |_| Ok(())).unwrap();
        let (count, retained): (i64, String) = conn
            .query_row(
                "SELECT count(*), hex(min(checkpoint)) FROM checkpoints",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, retained), (1, "01".into()));
    }
}
