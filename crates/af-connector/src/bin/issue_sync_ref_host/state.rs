use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use af_connector::domain_packs::{
    ISSUE_SYNC_MUTATION, ISSUE_SYNC_STATUS, IssueSyncContext, IssueSyncEffect, IssueSyncRecord,
    IssueSyncState,
};
use af_extension::Operation;
use af_extension::protocol::{MAX_FRAME_BYTES, read_frame, write_frame};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;

const ROLLBACK_REQUIRED: &str = "expected an issue-sync rollback-journal database";

pub(super) struct Store {
    connection: Connection,
    unpublished: Option<PathBuf>,
}

impl Store {
    pub(super) fn publish(&self) -> Result<(), Box<dyn Error>> {
        if let Some(path) = &self.unpublished {
            let has_effects =
                self.connection
                    .query_row("SELECT EXISTS (SELECT 1 FROM effects)", [], |row| {
                        row.get::<_, bool>(0)
                    })?;
            if !has_effects {
                return Ok(());
            }
            let parent = path.parent().expect("issue-sync database has a parent");
            let file = tempfile::NamedTempFile::new_in(parent)?;
            self.connection
                .backup(rusqlite::MAIN_DB, file.path(), None)?;
            file.as_file().sync_all()?;
            // A competing first write may have published since open. Preserve its
            // revisions and keys. This exchange can be retried against that store.
            file.persist_noclobber(path).map_err(|error| error.error)?;
            #[cfg(unix)]
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

pub(super) fn open(scope: &Path, writes: bool) -> Result<Option<Store>, Box<dyn Error>> {
    open_with(scope, writes, open_existing)
}

fn open_with(
    scope: &Path,
    writes: bool,
    connect: impl FnOnce(&Path, bool) -> Result<Connection, Box<dyn Error>>,
) -> Result<Option<Store>, Box<dyn Error>> {
    if !scope.is_absolute() {
        return Err("expected absolute issue-sync state directory".into());
    }
    let scope = scope.canonicalize()?;
    let metadata = scope.metadata()?;
    if !metadata.is_dir() {
        return Err("expected issue-sync state directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if metadata.mode() & 0o077 != 0 || metadata.uid() != rustix::process::geteuid().as_raw() {
            return Err("issue-sync state directory must be private and owned by the host".into());
        }
    }
    let database = scope.join("issue-sync.sqlite3");
    match database.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err("expected an issue-sync database file".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // Keep first-write state private until the complete exchange is admitted.
            return if writes {
                Ok(Some(Store {
                    connection: Connection::open_in_memory()?,
                    unpublished: Some(database),
                }))
            } else {
                Ok(None)
            };
        }
        Err(error) => return Err(error.into()),
    }
    // Refuse a known WAL database before opening it. The SQLite VFS also
    // refuses WAL opens if the header changes before SQLite reads it.
    let mut header = [0; 20];
    File::open(&database)?.read_exact(&mut header)?;
    if &header[..16] != b"SQLite format 3\0" || header[18..20] != [1, 1] {
        return Err(ROLLBACK_REQUIRED.into());
    }
    Ok(Some(Store {
        connection: connect(&database, writes)?,
        unpublished: None,
    }))
}

fn open_existing(database: &Path, writes: bool) -> Result<Connection, Box<dyn Error>> {
    let access = if writes {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let connection = Connection::open_with_flags_and_vfs(
        database,
        access | OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        "af-issue-sync-rollback",
    )
    .map_err(store_error)?;
    if writes {
        connection
            .pragma_update(None, "synchronous", "EXTRA")
            .map_err(store_error)?;
    }
    Ok(connection)
}

fn store_error(error: rusqlite::Error) -> Box<dyn Error> {
    match error.sqlite_error() {
        Some(error) if error.extended_code == rusqlite::ffi::SQLITE_CANTOPEN_DIRTYWAL => {
            ROLLBACK_REQUIRED.into()
        }
        _ => error.into(),
    }
}

fn begin(store: &Store, writes: bool) -> Result<Transaction<'_>, Box<dyn Error>> {
    let behavior = if writes {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    // The immediate transaction holds the rollback lock from admission to
    // commit. A read batch takes its snapshot when it reads the schema version.
    let transaction =
        Transaction::new_unchecked(&store.connection, behavior).map_err(store_error)?;
    if store.unpublished.is_some() {
        transaction.execute_batch(include_str!("issue-sync-v2.sql"))?;
    } else if transaction
        .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
        .map_err(store_error)?
        != 2
    {
        return Err("unsupported issue-sync state version".into());
    }
    Ok(transaction)
}

pub(super) fn requests(mut frames: &[u8]) -> Result<Vec<Value>, Box<dyn Error>> {
    let mut requests = Vec::new();
    while !frames.is_empty() {
        requests.push(read_frame::<Value>(&mut frames)?);
    }
    Ok(requests)
}

pub(super) fn has_mutation(requests: &[Value]) -> bool {
    requests
        .iter()
        .any(|request| request["method"] == ISSUE_SYNC_MUTATION)
}

fn load_context(
    transaction: &Transaction<'_>,
    requests: &[Value],
) -> Result<IssueSyncState, Box<dyn Error>> {
    let mut context = IssueSyncState::default();
    let mut effects = BTreeSet::new();
    for request in requests {
        if let Some(key) = request["idempotency_key"].as_str() {
            effects.insert(IssueSyncState::effect_key(key));
        }
    }

    let mut effect = transaction.prepare(
        "SELECT arguments_digest, external_id, revision FROM effects WHERE key_digest = ?1",
    )?;
    for key in effects {
        if let Some(effect) = effect
            .query_row([&key], |row| {
                Ok(IssueSyncEffect {
                    arguments_digest: row.get(0)?,
                    external_id: row.get(1)?,
                    revision: row.get(2)?,
                })
            })
            .optional()?
        {
            context.effects.insert(key, effect);
        }
    }
    // A new write needs the issue key and last revision. Any fetch may need the
    // previous state text if a preceding mutation is refused.
    let mut issues = BTreeMap::new();
    for request in requests {
        let args = &request["params"];
        match request["method"].as_str() {
            Some(ISSUE_SYNC_MUTATION) => {
                let key = request["idempotency_key"]
                    .as_str()
                    .ok_or("missing admitted key")?;
                if !context
                    .effects
                    .contains_key(&IssueSyncState::effect_key(key))
                {
                    let issue_key = args["issue_key"]
                        .as_str()
                        .ok_or("missing admitted issue key")?;
                    issues
                        .entry(IssueSyncState::external_id(issue_key))
                        .or_insert(false);
                }
            }
            Some(ISSUE_SYNC_STATUS) => {
                let id = args["external_id"]
                    .as_str()
                    .ok_or("missing admitted external ID")?;
                issues.insert(IssueSyncState::status_external_id(id).into_owned(), true);
            }
            _ => {}
        }
    }

    let mut status = transaction.prepare(
        "SELECT issue_key, CASE WHEN ?2 THEN state ELSE '' END, revision
         FROM effects WHERE external_id = ?1 ORDER BY revision DESC LIMIT 1",
    )?;
    let mut context_bytes = 0;
    for (id, need_state) in issues {
        if let Some(record) = status
            .query_row((&id, need_state), |row| {
                Ok(IssueSyncRecord {
                    issue_key: row.get(0)?,
                    state: row.get(1)?,
                    revision: row.get(2)?,
                })
            })
            .optional()?
        {
            // Bound the text included in the context frame, even from a
            // large store.
            context_bytes += record.issue_key.len() + record.state.len();
            if context_bytes > MAX_FRAME_BYTES {
                return Err("response batch too large".into());
            }
            context.records.insert(id, record);
        }
    }
    Ok(context)
}

/// Stage the successful new effects in one host-owned transaction. The connector
/// must validate the complete exchange before the caller commits.
pub(super) fn stage<'a>(
    store: Option<&'a Store>,
    writes: bool,
    status_operation: &Operation,
    requests: &[Value],
    launch: impl FnOnce(&[u8]) -> Result<Vec<u8>, Box<dyn Error>>,
) -> Result<(Option<Transaction<'a>>, Vec<u8>), Box<dyn Error>> {
    let transaction = store.map(|store| begin(store, writes)).transpose()?;
    let mut runtime = transaction
        .as_ref()
        .map(|tx| load_context(tx, requests))
        .transpose()?
        .unwrap_or_default();
    let mut prefix = Vec::new();
    write_frame(
        &mut prefix,
        &IssueSyncContext {
            issue_sync_context: &runtime.records,
        },
    )?;
    write_frame(
        &mut prefix,
        &IssueSyncContext {
            issue_sync_context: &runtime.effects,
        },
    )?;

    preflight(&runtime, status_operation, requests)?;
    let replies = launch(&prefix)?;
    if replies.len() > MAX_FRAME_BYTES {
        return Err("response batch too large".into());
    }
    let mut actual = replies.as_slice();
    for request in requests {
        let reply = read_frame::<Value>(&mut actual)?;
        let key = request["idempotency_key"]
            .as_str()
            .map(IssueSyncState::effect_key);
        let new_key = key.filter(|key| !runtime.effects.contains_key(key));
        if new_key.is_some() && reply.get("error").is_some() {
            // Leave the host model unchanged. The next generated lookup must
            // match that model, and the connector checks the error and absence
            // envelopes together before releasing the original reply.
            continue;
        }
        if reply != runtime.handle_jsonrpc(request) {
            return Err(af_extension::Error::InvalidResult.into());
        }
        if let Some(key) = new_key {
            let effect = &runtime.effects[&key];
            let record = &runtime.records[&effect.external_id];
            transaction.as_ref().ok_or("mutation requires issue-sync state")?.execute(
                "INSERT INTO effects (key_digest, arguments_digest, external_id, revision, issue_key, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (&key, &effect.arguments_digest, &effect.external_id, effect.revision, &record.issue_key, &record.state),
            )?;
        }
    }
    if !actual.is_empty() {
        return Err(af_extension::Error::Frame.into());
    }
    Ok((transaction, replies))
}

fn preflight(
    runtime: &IssueSyncState,
    status_operation: &Operation,
    requests: &[Value],
) -> Result<(), Box<dyn Error>> {
    // Check conflicts and size limits before launch using the all-success path.
    // Any new revision in the actual exchange can only be lower.
    let mut projected = IssueSyncState {
        records: runtime.records.clone(),
        effects: runtime.effects.clone(),
    };
    let mut expected = Vec::new();
    for request in requests {
        let key = request["idempotency_key"]
            .as_str()
            .map(IssueSyncState::effect_key);
        let new_key = key
            .as_ref()
            .filter(|key| !projected.effects.contains_key(*key));
        let reply = projected.handle_jsonrpc(request);
        if key.is_some() && reply.get("error").is_some() {
            return Err(af_extension::Error::InvalidArguments.into());
        }
        if let Some(key) = new_key {
            let effect = &projected.effects[key];
            // A committed revision must remain readable in a later exchange.
            status_operation.validate_result(&projected.status_result(&effect.external_id))?;
        }
        write_frame(&mut expected, &reply)?;
        if expected.len() > MAX_FRAME_BYTES {
            return Err("response batch too large".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_connector::domain_packs::{ISSUE_SYNC_RECONCILE, find_operation};
    use af_extension::protocol::RPC_VERSION;
    use serde_json::json;

    fn status_operation() -> Operation {
        find_operation(ISSUE_SYNC_STATUS)
            .unwrap()
            .to_operation()
            .unwrap()
    }

    fn scope() -> tempfile::TempDir {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        builder.prefix("issue-sync-ref-").tempdir().unwrap()
    }

    fn sync(title: &str, key: &str, state: &str) -> Value {
        json!({
            "jsonrpc": "2.0", "protocol": RPC_VERSION, "id": 1, "method": ISSUE_SYNC_MUTATION,
            "idempotency_key": key, "params": {"issue_key": "AF-23", "title": title, "state": state}
        })
    }

    fn status() -> Value {
        json!({
            "jsonrpc": "2.0", "protocol": RPC_VERSION, "id": 2, "method": ISSUE_SYNC_STATUS,
            "params": {"external_id": IssueSyncState::external_id("AF-23")},
        })
    }

    fn batch(requests: &[Value]) -> Vec<u8> {
        let mut frames = Vec::new();
        for request in requests {
            write_frame(&mut frames, request).unwrap();
        }
        frames
    }

    fn worker(mut prefix: &[u8], requests: &[Value]) -> Vec<u8> {
        let mut runtime = IssueSyncState {
            records: read_frame::<IssueSyncContext<_>>(&mut prefix)
                .unwrap()
                .issue_sync_context,
            effects: read_frame::<IssueSyncContext<_>>(&mut prefix)
                .unwrap()
                .issue_sync_context,
        };
        assert!(prefix.is_empty());
        let replies = requests
            .iter()
            .map(|request| runtime.handle_jsonrpc(request))
            .collect::<Vec<_>>();
        batch(&replies)
    }

    fn host(
        directory: &Path,
        input: &[Value],
        launch: impl FnOnce(&[u8], Vec<Value>) -> Vec<u8>,
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        crate::exchange_batch(
            &std::env::current_exe()?,
            directory,
            true,
            &mut batch(input).as_slice(),
            |prefix, frames| Ok(launch(prefix, requests(frames)?)),
        )
    }

    fn rejection(request: &Value) -> Value {
        json!({
            "jsonrpc": "2.0", "id": request["id"],
            "error": {"code": -32602, "message": "worker refused the mutation"},
        })
    }

    fn assert_lookup(lookup: &Value, mutation: &Value) {
        assert_eq!(
            lookup,
            &json!({
                "jsonrpc": "2.0", "protocol": RPC_VERSION, "id": mutation["id"],
                "method": ISSUE_SYNC_RECONCILE,
                "params": {
                    "idempotency_key": mutation["idempotency_key"],
                    "arguments": mutation["params"],
                },
            })
        );
    }

    #[test]
    fn forwards_confirmed_rejection_without_publishing_a_fresh_store() {
        let scope = scope();
        let mutation = sync("Reference", "retry", "open");
        let error = batch(&[rejection(&mutation)]);
        let output = host(
            scope.path(),
            std::slice::from_ref(&mutation),
            |prefix, frames| {
                assert_eq!(frames.len(), 2);
                assert_eq!(frames[0], mutation);
                assert_lookup(&frames[1], &mutation);
                let mut replies = error.clone();
                replies.extend(worker(prefix, &frames[1..]));
                replies
            },
        )
        .unwrap();
        assert_eq!(output, error);
        assert_eq!(scope.path().read_dir().unwrap().count(), 0);
        let status = host(scope.path(), &[status()], |prefix, frames| {
            worker(prefix, &frames)
        })
        .unwrap();
        assert_eq!(
            requests(&status).unwrap()[0]["result"],
            json!({"state": "unknown", "revision": 0})
        );
        let retry = host(scope.path(), &[mutation], |prefix, frames| {
            worker(prefix, &frames)
        })
        .unwrap();
        assert_eq!(requests(&retry).unwrap()[0]["result"]["revision"], 1);
    }

    #[test]
    fn confirmed_rejection_preserves_prior_state_and_allows_same_key_retry() {
        let scope = scope();
        let initial = sync("Reference", "initial", "open");
        let accepted = |prefix: &[u8], frames: Vec<Value>| worker(prefix, &frames);
        let original = host(scope.path(), std::slice::from_ref(&initial), accepted).unwrap();
        let database = scope.path().join("issue-sync.sqlite3");
        let before = std::fs::read(&database).unwrap();
        let close = sync("Reference", "retry", "closed");
        let status = status();
        let input = [close.clone(), status.clone(), initial.clone()];
        let output = host(scope.path(), &input, |prefix, frames| {
            assert_lookup(&frames[1], &close);
            let mut replies = batch(&[rejection(&close)]);
            replies.extend(worker(prefix, &frames[1..]));
            replies
        })
        .unwrap();
        let replies = requests(&output).unwrap();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0], rejection(&close));
        assert_eq!(replies[1]["id"], status["id"]);
        assert_eq!(
            replies[1]["result"],
            json!({"state": "open", "revision": 1})
        );
        assert_eq!(batch(&replies[2..]), original);
        assert_eq!(std::fs::read(&database).unwrap(), before);

        let retry = host(scope.path(), std::slice::from_ref(&close), accepted).unwrap();
        assert_eq!(requests(&retry).unwrap()[0]["result"]["revision"], 2);
        assert_eq!(host(scope.path(), &[close], accepted).unwrap(), retry);
        assert_eq!(host(scope.path(), &[initial], accepted).unwrap(), original);
        let output = host(scope.path(), &[status], accepted).unwrap();
        assert_eq!(
            requests(&output).unwrap()[0]["result"],
            json!({"state": "closed", "revision": 2})
        );
    }

    #[test]
    fn invalid_rejection_or_lookup_rolls_back_a_successful_sibling() {
        let scope = scope();
        let mut seed = sync("Existing issue", "seed", "open");
        seed["params"]["issue_key"] = json!("AF-24");
        exchange(scope.path(), &[seed]);
        let database = scope.path().join("issue-sync.sqlite3");
        let before = std::fs::read(&database).unwrap();
        let sibling = sync("Reference", "sibling", "open");
        let mut refused = sync("Reference", "refused", "closed");
        refused["id"] = json!(3);
        let input = [sibling.clone(), refused.clone(), status()];
        let committed = json!({
            "committed": {
                "external_id": IssueSyncState::external_id("AF-23"),
                "revision": 2,
                "synced": true,
            },
        });
        for (field, value) in [
            ("result", json!({"ambiguous": true})),
            ("result", committed),
            ("id", json!(4)),
            ("protocol", json!("wrong")),
            ("shm", json!(true)),
        ] {
            let result = host(scope.path(), &input, |prefix, mut frames| {
                assert_lookup(&frames[3], &refused);
                frames.remove(2);
                let mut replies = requests(&worker(prefix, &frames)).unwrap();
                replies[2][field] = value;
                replies.insert(2, rejection(&refused));
                batch(&replies)
            });
            assert!(result.is_err(), "accepted invalid lookup field {field}");
            assert_eq!(std::fs::read(&database).unwrap(), before);
        }
        for lookup in [None, Some(rejection(&refused))] {
            let result = host(scope.path(), &input, |prefix, mut frames| {
                frames.remove(2);
                let mut replies = requests(&worker(prefix, &frames)).unwrap();
                replies.splice(2..3, [rejection(&refused)].into_iter().chain(lookup));
                batch(&replies)
            });
            assert!(result.is_err());
            assert_eq!(std::fs::read(&database).unwrap(), before);
        }

        let result = host(scope.path(), &input, |prefix, mut frames| {
            frames.remove(2);
            let mut replies = requests(&worker(prefix, &frames)).unwrap();
            let mut malformed = rejection(&refused);
            malformed["error"]["code"] = json!("-32602");
            replies.insert(2, malformed);
            batch(&replies)
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&database).unwrap(), before);

        let output = host(scope.path(), &input, |prefix, mut frames| {
            frames.remove(2);
            let mut replies = requests(&worker(prefix, &frames)).unwrap();
            replies.insert(2, rejection(&refused));
            batch(&replies)
        })
        .unwrap();
        let replies = requests(&output).unwrap();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["result"]["revision"], 1);
        assert_eq!(replies[1], rejection(&refused));
        assert_eq!(
            replies[2]["result"],
            json!({"state": "open", "revision": 1})
        );
        let replay = host(scope.path(), &[sibling], |prefix, frames| {
            worker(prefix, &frames)
        })
        .unwrap();
        assert_eq!(replay, batch(&replies[..1]));
    }

    fn exchange(directory: &Path, requests: &[Value]) -> Vec<Value> {
        let writes = has_mutation(requests);
        let connection = open(directory, writes).unwrap();
        let (transaction, bytes) = stage(
            connection.as_ref(),
            writes,
            &status_operation(),
            requests,
            |prefix| Ok(worker(prefix, requests)),
        )
        .unwrap();
        if let Some(transaction) = transaction {
            transaction.commit().unwrap();
        }
        if let Some(store) = &connection {
            store.publish().unwrap();
        }
        let mut bytes = bytes.as_slice();
        let mut replies = Vec::new();
        while !bytes.is_empty() {
            replies.push(read_frame::<Value>(&mut bytes).unwrap()["result"].clone());
        }
        replies
    }

    fn assert_fresh_host_status(directory: &Path) {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "state::tests::fresh_host_status",
                "--format",
                "pretty",
                "--color",
                "never",
            ])
            .env("AF_ISSUE_SYNC_TEST_SCOPE", directory)
            .output()
            .unwrap();
        assert!(
            child.status.success()
                && String::from_utf8_lossy(&child.stdout)
                    .contains("test state::tests::fresh_host_status ... ok"),
            "fresh host exited with {}\n{}\n{}",
            child.status,
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
    }

    // The binary test harness starts a separate host process, including the
    // production VFS registration. Only the worker launch is replaced.
    #[test]
    #[ignore = "spawned by the transition regression with its private database"]
    fn fresh_host_status() {
        let scope = std::env::var_os("AF_ISSUE_SYNC_TEST_SCOPE").unwrap();
        let request = status();
        let frames = batch(std::slice::from_ref(&request));
        let worker_path = std::env::current_exe().unwrap();
        let output = crate::exchange_batch(
            &worker_path,
            Path::new(&scope),
            false,
            &mut frames.as_slice(),
            |prefix, frames| Ok(worker(prefix, &requests(frames)?)),
        )
        .unwrap();
        let mut output = output.as_slice();
        let reply: Value = read_frame(&mut output).unwrap();
        assert!(output.is_empty());
        assert_eq!(reply["id"], request["id"]);
        assert_eq!(reply["result"], json!({"state": "closed", "revision": 2}));
    }

    #[test]
    fn commits_issue_and_key_together_and_reconciles_on_restart() {
        let scope = scope();
        let first = sync("Reference", "key", "open");
        let requests = [first.clone(), first.clone(), status()];
        let replies = exchange(scope.path(), &requests);
        assert_eq!(replies[0], replies[1]);
        assert_eq!(replies[2], json!({"state": "open", "revision": 1}));

        let changed = sync("Different title", "key", "open");
        let connection = open(scope.path(), true).unwrap().unwrap();
        assert!(
            stage(
                Some(&connection),
                true,
                &status_operation(),
                &[changed],
                |_| { panic!("conflicting batch launched") }
            )
            .is_err()
        );
        drop(connection);

        let second = sync("Reference", "new-key", "closed");
        // Discard the first reply after committing, as when stdout has closed.
        drop(exchange(scope.path(), std::slice::from_ref(&second)));
        let lookup = json!({
            "jsonrpc": "2.0", "protocol": RPC_VERSION, "id": 3,
            "method": af_connector::domain_packs::ISSUE_SYNC_RECONCILE,
            "params": {"idempotency_key": "new-key", "arguments": second["params"]},
        });
        let after = exchange(scope.path(), &[status(), second, lookup, first, status()]);
        assert_eq!(after[0], json!({"state": "closed", "revision": 2}));
        assert_eq!(after[1]["revision"], 2);
        assert_eq!(after[2], json!({"committed": after[1]}));
        assert_eq!(after[3], replies[0]);
        assert_eq!(after[4], after[0]);

        let other = self::scope();
        assert_eq!(
            exchange(other.path(), &[status()]),
            [json!({"state": "unknown", "revision": 0})]
        );
        assert_eq!(
            exchange(other.path(), &[sync("Different title", "key", "open")])[0]["revision"],
            1
        );
    }

    #[test]
    fn failed_launch_or_invalid_response_rolls_back_all_staged_rows() {
        let scope = scope();
        let requests = [
            sync("Reference", "key", "open"),
            sync("Reference", "key2", "closed"),
        ];
        let connection = open(scope.path(), true).unwrap().unwrap();
        assert!(
            stage(
                Some(&connection),
                true,
                &status_operation(),
                &requests,
                |_| Err("launch failed".into())
            )
            .is_err()
        );
        let incorrect = batch(&[json!({"result": "incorrect"})]);
        assert!(
            stage(
                Some(&connection),
                true,
                &status_operation(),
                &requests,
                |_| Ok(incorrect)
            )
            .is_err()
        );
        drop(connection);
        assert_eq!(scope.path().read_dir().unwrap().count(), 0);
        assert_eq!(
            exchange(scope.path(), &[status()]),
            [json!({"state": "unknown", "revision": 0})]
        );
        // Both keys must be available after the failed exchanges.
        let replies = exchange(
            scope.path(),
            &[
                sync("Changed", "key", "closed"),
                sync("Changed", "key2", "open"),
            ],
        );
        assert_eq!(replies[0]["revision"], 1);
        assert_eq!(replies[1]["revision"], 2);
    }

    #[test]
    fn concurrent_host_cannot_allocate_a_second_revision_before_commit() {
        let scope = scope();
        let mut seed = sync("Reference", "seed", "open");
        seed["params"]["issue_key"] = json!("AF-24");
        exchange(scope.path(), &[seed]);
        let first = [sync("Reference", "key", "open")];
        let connection = open(scope.path(), true).unwrap().unwrap();
        let operation = status_operation();
        let (staged, _) = stage(Some(&connection), true, &operation, &first, |prefix| {
            Ok(worker(prefix, &first))
        })
        .unwrap();
        let mode_change = Connection::open(scope.path().join("issue-sync.sqlite3")).unwrap();
        mode_change.busy_timeout(std::time::Duration::ZERO).unwrap();
        let error = mode_change
            .pragma_update_and_check(None, "journal_mode", "wal", |row| row.get::<_, String>(0))
            .unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        let other = open(scope.path(), true).unwrap().unwrap();
        other
            .connection
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let second = [sync("Reference", "other-key", "closed")];
        assert!(
            stage(Some(&other), true, &operation, &second, |_| panic!(
                "locked store launched"
            ))
            .is_err()
        );
        staged.unwrap().commit().unwrap();

        let replies = exchange(scope.path(), &second);
        assert_eq!(replies[0]["revision"], 2);
    }

    #[test]
    fn concurrent_first_batches_cannot_replace_the_published_store() {
        let scope = scope();
        let first = [sync("First", "key", "open")];
        let second = [sync("Second", "other-key", "closed")];
        let first_store = open(scope.path(), true).unwrap().unwrap();
        let second_store = open(scope.path(), true).unwrap().unwrap();
        let operation = status_operation();
        for (store, requests) in [(&first_store, &first), (&second_store, &second)] {
            let (transaction, _) = stage(Some(store), true, &operation, requests, |prefix| {
                Ok(worker(prefix, requests))
            })
            .unwrap();
            transaction.unwrap().commit().unwrap();
        }
        assert_eq!(scope.path().read_dir().unwrap().count(), 0);
        first_store.publish().unwrap();
        assert!(second_store.publish().is_err());
        assert_eq!(scope.path().read_dir().unwrap().count(), 1);
        assert_eq!(
            exchange(scope.path(), &[status()]),
            [json!({"state": "open", "revision": 1})]
        );
        assert_eq!(exchange(scope.path(), &second)[0]["revision"], 2);
    }

    #[test]
    fn refuses_unreadable_state_and_commits_exact_status_limit() {
        let scope = scope();
        let operation = status_operation();
        let limit = operation.descriptor().max_result_bytes;
        assert_eq!(limit, 65_536);
        let prior: Vec<_> = (1..=8)
            .map(|revision| sync("Reference", &format!("old-key-{revision}"), "open"))
            .collect();
        let original = exchange(scope.path(), &prior);
        let overhead = serde_json::to_vec(&json!({"state": "", "revision": 10}))
            .unwrap()
            .len();
        // Both the escaped newline and the UTF-8 character occupy two result bytes.
        let boundary = format!("\né{}", "x".repeat(limit - overhead - 4));
        let past_boundary = format!("{boundary}x");
        for oversized in ["x".repeat(70_000), past_boundary] {
            let connection = open(scope.path(), true).unwrap().unwrap();
            let requests = [
                sync("Reference", "earlier-key", "staged"),
                sync("Reference", "key", &oversized),
            ];
            let error = stage(Some(&connection), true, &operation, &requests, |_| {
                panic!("oversized state launched")
            })
            .unwrap_err();
            assert!(matches!(
                error.downcast_ref(),
                Some(af_extension::Error::InvalidResult)
            ));
            drop(connection);
            assert_eq!(
                exchange(scope.path(), &[status()]),
                [json!({"state": "open", "revision": 8})]
            );
        }

        let mutation = sync("Reference", "key", &boundary);
        let result = exchange(
            scope.path(),
            &[sync("Changed", "earlier-key", "open"), mutation.clone()],
        );
        assert_eq!(result[0]["revision"], 9);
        assert_eq!(result[1]["revision"], 10);
        let fetched = exchange(scope.path(), &[status()]);
        assert_eq!(fetched[0], json!({"state": boundary, "revision": 10}));
        assert_eq!(serde_json::to_vec(&fetched[0]).unwrap().len(), limit);
        operation.validate_result(&fetched[0]).unwrap();
        assert_eq!(exchange(scope.path(), &[mutation]), result[1..]);
        assert_eq!(exchange(scope.path(), &prior[..1]), original[..1]);
        assert_eq!(exchange(scope.path(), &[status()]), fetched);
    }

    #[test]
    fn canonical_status_reads_the_exact_issue_at_a_shared_revision() {
        let scope = scope();
        let mut other = sync("Other issue", "other", "open");
        other["params"]["issue_key"] = json!("AF-24");
        exchange(scope.path(), &[sync("Reference", "first", "closed"), other]);

        let mut captured_issue = status();
        captured_issue["params"]["external_id"] = json!("issue-key:AF-23");
        let mut other_issue = status();
        other_issue["id"] = json!(3);
        other_issue["params"]["external_id"] = json!("issue-key:AF-24");
        let mut unknown = status();
        unknown["id"] = json!(4);
        unknown["params"]["external_id"] = json!("issue-key:AF-25");
        assert_eq!(
            exchange(scope.path(), &[captured_issue, other_issue, unknown]),
            [
                json!({"state": "closed", "revision": 1}),
                json!({"state": "open", "revision": 1}),
                json!({"state": "unknown", "revision": 0}),
            ]
        );
    }

    #[test]
    fn status_reads_fresh_and_committed_state_without_writing() {
        let scope = scope();
        let requests = [status(), status()];
        assert_eq!(
            exchange(scope.path(), &requests),
            vec![json!({"state": "unknown", "revision": 0}); 2]
        );
        assert_eq!(scope.path().read_dir().unwrap().count(), 0);

        exchange(scope.path(), &[sync("Reference", "key", "open")]);
        let reader = open(scope.path(), false).unwrap().unwrap();
        let mut writer = open(scope.path(), true).unwrap().unwrap();
        let transaction = writer
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        transaction
            .execute("UPDATE effects SET state = 'uncommitted'", [])
            .unwrap();
        assert!(reader.connection.is_readonly(rusqlite::MAIN_DB).unwrap());
        reader
            .connection
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let (snapshot, bytes) = stage(
            Some(&reader),
            false,
            &status_operation(),
            &requests,
            |prefix| Ok(worker(prefix, &requests)),
        )
        .unwrap();
        let mut bytes = bytes.as_slice();
        for _ in requests {
            let reply: Value = read_frame(&mut bytes).unwrap();
            assert_eq!(reply["result"], json!({"state": "open", "revision": 1}));
        }
        assert!(bytes.is_empty());
        snapshot.unwrap().commit().unwrap();
        transaction.rollback().unwrap();
        assert_eq!(scope.path().read_dir().unwrap().count(), 1);
        assert_eq!(
            exchange(scope.path(), &[status()]),
            [json!({"state": "open", "revision": 1})]
        );
    }

    #[test]
    fn large_store_context_stays_within_the_batch_budget() {
        let scope = scope();
        let operation = status_operation();
        let limit = operation.descriptor().max_result_bytes;
        let state = "x".repeat(limit - 128);
        let mut fetches = Vec::new();
        for index in 0..=(MAX_FRAME_BYTES / state.len()) {
            let key = format!("AF-{index}");
            let mut request = sync("Reference", &key, &state);
            request["params"]["issue_key"] = json!(key);
            let replies = exchange(scope.path(), &[request]);
            let mut fetch = status();
            fetch["params"]["external_id"] = replies[0]["external_id"].clone();
            fetches.push(fetch);
        }

        let connection = open(scope.path(), false).unwrap().unwrap();
        let error = stage(Some(&connection), false, &operation, &fetches, |_| {
            panic!("oversized response batch launched")
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "response batch too large");
    }

    #[test]
    fn status_refuses_invalid_existing_state() {
        for invalid in [Some(0), Some(1), Some(3), None] {
            let scope = scope();
            let path = scope.path().join("issue-sync.sqlite3");
            if let Some(version) = invalid {
                let connection = Connection::open(&path).unwrap();
                connection
                    .pragma_update(None, "user_version", version)
                    .unwrap();
            } else {
                std::fs::write(&path, b"invalid SQLite contents").unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let result = open(scope.path(), false).and_then(|connection| {
                stage(
                    connection.as_ref(),
                    false,
                    &status_operation(),
                    &[status()],
                    |_| panic!("invalid store launched"),
                )
                .map(|_| ())
            });
            assert!(result.is_err());
            assert_eq!(std::fs::read(path).unwrap(), before);
            assert_eq!(scope.path().read_dir().unwrap().count(), 1);
        }
    }

    #[test]
    fn status_refuses_wal_without_creating_sidecars() {
        let scope = scope();
        exchange(scope.path(), &[sync("Reference", "key", "open")]);
        set_journal_mode(&scope.path().join("issue-sync.sqlite3"), "wal");
        assert_eq!(scope.path().read_dir().unwrap().count(), 1);
        assert!(open(scope.path(), false).is_err());
        assert_eq!(scope.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn journal_transition_between_header_check_and_open_refuses_exchange() {
        let scope = scope();
        exchange(scope.path(), &[sync("Reference", "initial", "open")]);
        let requests = [sync("Reference", "retry", "closed")];
        let mut wal_snapshot = Vec::new();
        let mut launched = false;
        let result = open_with(scope.path(), true, |path, writes| {
            set_journal_mode(path, "wal");
            wal_snapshot = std::fs::read(path)?;
            assert_eq!(scope.path().read_dir()?.count(), 1);
            open_existing(path, writes)
        })
        .and_then(|store| {
            let (transaction, _) = stage(
                store.as_ref(),
                true,
                &status_operation(),
                &requests,
                |prefix| {
                    launched = true;
                    Ok(worker(prefix, &requests))
                },
            )?;
            transaction.unwrap().commit()?;
            Ok(())
        });
        let database = scope.path().join("issue-sync.sqlite3");
        assert!(
            result.is_err() && !launched,
            "exchange in WAL returned {result:?}, launched worker: {launched}; fresh status open refused: {}",
            open(scope.path(), false).is_err()
        );
        assert_eq!(result.unwrap_err().to_string(), ROLLBACK_REQUIRED);
        assert_eq!(scope.path().read_dir().unwrap().count(), 1);
        assert!(std::fs::read(&database).unwrap() == wal_snapshot);
        set_journal_mode(&database, "delete");
        assert_eq!(
            exchange(scope.path(), &[status()]),
            [json!({"state": "open", "revision": 1})]
        );
        let reader = open(scope.path(), false).unwrap().unwrap();
        let key_exists: bool = reader
            .connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM effects WHERE key_digest = ?1)",
                [IssueSyncState::effect_key("retry")],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!key_exists);
        drop(reader);
        let retry = exchange(scope.path(), &requests);
        assert_eq!(retry[0]["revision"], 2);
        let committed = std::fs::read(&database).unwrap();
        assert_fresh_host_status(scope.path());
        assert_eq!(exchange(scope.path(), &requests), retry);
        assert_fresh_host_status(scope.path());
        assert_eq!(std::fs::read(&database).unwrap(), committed);
        assert_eq!(scope.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn journal_transition_on_idle_connection_refuses_without_sidecars() {
        let scope = scope();
        exchange(scope.path(), &[sync("Reference", "initial", "open")]);
        let database = scope.path().join("issue-sync.sqlite3");
        let writer = open(scope.path(), true).unwrap().unwrap();
        let reader = open(scope.path(), false).unwrap().unwrap();
        set_journal_mode(&database, "wal");
        let wal_snapshot = std::fs::read(&database).unwrap();
        for (store, writes, request) in [
            (&writer, true, sync("Reference", "retry", "closed")),
            (&reader, false, status()),
        ] {
            let refusal = stage(Some(store), writes, &status_operation(), &[request], |_| {
                panic!("WAL store launched")
            })
            .unwrap_err();
            assert_eq!(refusal.to_string(), ROLLBACK_REQUIRED);
            assert_eq!(scope.path().read_dir().unwrap().count(), 1);
            assert!(std::fs::read(&database).unwrap() == wal_snapshot);
        }
    }

    fn set_journal_mode(path: &Path, mode: &str) {
        let other = Connection::open(path).unwrap();
        let actual: String = other
            .pragma_update_and_check(None, "journal_mode", mode, |row| row.get(0))
            .unwrap();
        assert_eq!(actual, mode);
    }
}
