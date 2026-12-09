use super::path::{Location, SIDECARS, regular};
use super::wal::{self, MAX_DATABASE_BYTES};
use super::{Error, Result, STORE_ID, Store};
use nix::sys::stat::{FileStat, fstat};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, MAIN_DB, OpenFlags, TransactionBehavior};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"AFL\0");
const VERSION: i32 = 20;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const DECISIONS: &str = "CREATE TABLE decisions (
        run_id TEXT NOT NULL REFERENCES runs,
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        step_id TEXT NOT NULL CHECK (length(step_id) > 0),
        nonce TEXT NOT NULL CHECK (length(nonce) > 0),
        expires_at_ms INTEGER NOT NULL,
        choice TEXT NOT NULL CHECK (length(choice) > 0),
        op_id TEXT NOT NULL CHECK (length(op_id) > 0),
        args_jcs BLOB NOT NULL CHECK (length(args_jcs) > 0),
        preimage BLOB CHECK (length(preimage) > 0),
        revoked INTEGER NOT NULL CHECK (revoked IN (0, 1, 2)),
        denial_receipt BLOB CHECK ((revoked = 2) = (denial_receipt IS NOT NULL) AND (revoked <> 2 OR preimage IS NOT NULL)),
        PRIMARY KEY (run_id, frame_key, step_id, nonce)
    ) STRICT, WITHOUT ROWID";
const BASE_DECISIONS: &str = "CREATE TABLE decisions (
        run_id TEXT NOT NULL REFERENCES runs,
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        step_id TEXT NOT NULL CHECK (length(step_id) > 0),
        nonce TEXT NOT NULL CHECK (length(nonce) > 0),
        expires_at_ms INTEGER NOT NULL,
        choice TEXT NOT NULL CHECK (length(choice) > 0),
        op_id TEXT NOT NULL CHECK (length(op_id) > 0),
        args_jcs BLOB NOT NULL CHECK (length(args_jcs) > 0),
        revoked INTEGER NOT NULL CHECK (revoked IN (0, 1)),
        PRIMARY KEY (run_id, frame_key, step_id, nonce)
    ) STRICT, WITHOUT ROWID";

const CURRENT_DECISION: &str = "CREATE UNIQUE INDEX current_decision ON decisions (run_id, frame_key, step_id) WHERE revoked <> 1";
const BASE_CURRENT_DECISION: &str = "CREATE UNIQUE INDEX current_decision ON decisions (run_id, frame_key, step_id) WHERE revoked = 0";

const DECISION_USES: &str = "CREATE TABLE decision_uses (
        receipt_id TEXT PRIMARY KEY CHECK (length(receipt_id) > 0),
        signed_receipt BLOB CHECK (length(signed_receipt) > 0),
        run_id TEXT NOT NULL,
        frame_key TEXT NOT NULL,
        step_id TEXT NOT NULL,
        nonce TEXT NOT NULL,
        authority_id TEXT NOT NULL,
        effect_id TEXT NOT NULL,
        FOREIGN KEY (run_id, frame_key, step_id, nonce) REFERENCES decisions,
        FOREIGN KEY (authority_id, effect_id) REFERENCES effects
    ) STRICT, WITHOUT ROWID";
const BASE_DECISION_USES: &str = "CREATE TABLE decision_uses (
        receipt_id TEXT PRIMARY KEY CHECK (length(receipt_id) > 0),
        run_id TEXT NOT NULL,
        frame_key TEXT NOT NULL,
        step_id TEXT NOT NULL,
        nonce TEXT NOT NULL,
        authority_id TEXT NOT NULL,
        effect_id TEXT NOT NULL,
        FOREIGN KEY (run_id, frame_key, step_id, nonce) REFERENCES decisions,
        FOREIGN KEY (authority_id, effect_id) REFERENCES effects
    ) STRICT, WITHOUT ROWID";

const REQUESTER_CHALLENGES: &str = "CREATE TABLE requester_challenges (
        nonce TEXT PRIMARY KEY CHECK (length(nonce) > 0),
        challenge BLOB NOT NULL CHECK (length(challenge) > 0),
        proof BLOB CHECK (proof IS NULL OR length(proof) > 0)
    ) STRICT, WITHOUT ROWID";
const OPERATION_ATTEMPTS: &str = "CREATE TABLE operation_attempts (
        authority_id TEXT NOT NULL,
        effect_id TEXT NOT NULL,
        run_id TEXT NOT NULL REFERENCES runs,
        cost_microusd INTEGER NOT NULL CHECK (cost_microusd >= 0),
        tokens INTEGER NOT NULL CHECK (tokens >= 0),
        launched INTEGER NOT NULL CHECK (launched IN (0, 1)),
        PRIMARY KEY (authority_id, effect_id),
        FOREIGN KEY (authority_id, effect_id) REFERENCES effects
    ) STRICT, WITHOUT ROWID";

const MEMORY_STORE: &str = "CREATE TABLE memory_store (
        kind TEXT NOT NULL CHECK (kind IN ('kv', 'event_log', 'idem_cas', 'idem_log')),
        scope_key TEXT NOT NULL CHECK (substr(scope_key, 1, 7) = 'sha256:' AND length(scope_key) = 71),
        memory_name TEXT NOT NULL CHECK (length(memory_name) > 0),
        run_key TEXT NOT NULL,
        seq INTEGER NOT NULL CHECK (seq >= 0),
        entry_key BLOB NOT NULL,
        value BLOB NOT NULL,
        version INTEGER NOT NULL CHECK (version >= 0),
        join_barrier_epoch INTEGER NOT NULL CHECK (join_barrier_epoch >= 0),
        canonical_frame_key TEXT,
        local_seq INTEGER NOT NULL CHECK (local_seq >= 0),
        run_id TEXT REFERENCES runs,
        meta TEXT NOT NULL,
        PRIMARY KEY (kind, scope_key, memory_name, run_key, seq, entry_key)
    ) STRICT, WITHOUT ROWID";

const MEMORY_SCHEMA: &[&str] = &[MEMORY_STORE];

const DECISION_USE_INDEX: &str =
    "CREATE UNIQUE INDEX decision_use ON decision_uses (run_id, frame_key, step_id, nonce)";
const EFFECT_RECEIPT_INDEX: &str =
    "CREATE UNIQUE INDEX effect_receipt ON decision_uses (authority_id, effect_id)";

const SCHEMA: &[&str] = &[
    "CREATE TABLE store_identity (
        format TEXT PRIMARY KEY CHECK (format = 'afl/store@20')
    ) STRICT, WITHOUT ROWID",
    "CREATE TABLE runs (
        run_id TEXT PRIMARY KEY CHECK (length(run_id) > 0),
        pin_digest TEXT NOT NULL CHECK (length(pin_digest) > 0),
        header BLOB NOT NULL
    ) STRICT, WITHOUT ROWID",
    REQUESTER_CHALLENGES,
    "CREATE TABLE checkpoints (
        run_id TEXT NOT NULL REFERENCES runs,
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        checkpoint BLOB NOT NULL,
        PRIMARY KEY (run_id, frame_key)
    ) STRICT, WITHOUT ROWID",
    "CREATE TABLE effects (
        authority_id TEXT NOT NULL CHECK (length(authority_id) > 0),
        effect_id TEXT NOT NULL CHECK (length(effect_id) > 0),
        idem TEXT NOT NULL CHECK (length(idem) > 0),
        run_id TEXT NOT NULL REFERENCES runs,
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        op_id TEXT NOT NULL CHECK (length(op_id) > 0),
        args_jcs BLOB NOT NULL CHECK (length(args_jcs) > 0),
        state TEXT NOT NULL CHECK (state IN ('reserved', 'absent', 'ambiguous', 'completed')),
        result BLOB CHECK ((state = 'completed') = (result IS NOT NULL)),
        PRIMARY KEY (authority_id, effect_id)
    ) STRICT, WITHOUT ROWID",
    "CREATE UNIQUE INDEX effect_idempotency ON effects (authority_id, idem)",
    OPERATION_ATTEMPTS,
    DECISIONS,
    CURRENT_DECISION,
    DECISION_USES,
    DECISION_USE_INDEX,
    EFFECT_RECEIPT_INDEX,
    MEMORY_STORE,
];

fn connect(path: &Path, flags: OpenFlags) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    conn.pragma_update(None, "trusted_schema", false)?;
    Ok(conn)
}

fn checkpointed(path: &Path) -> Result<Connection> {
    use std::fmt::Write as _;

    let mut uri = String::from("file:");
    for byte in path.as_os_str().as_encoded_bytes() {
        write!(&mut uri, "%{byte:02x}").expect("writing to String cannot fail");
    }
    uri.push_str("?immutable=1");
    connect(
        Path::new(&uri),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
}

fn sync(file: &File) -> io::Result<()> {
    nix::unistd::fsync(file).map_err(io::Error::from)
}

pub(super) fn create(path: &Path) -> Result<Store> {
    create_admitted(&Location::admit(path)?)
}

fn create_admitted(location: &Location) -> Result<Store> {
    for suffix in std::iter::once("").chain(SIDECARS) {
        if location.stat(suffix)?.is_some() {
            return Err(Error::AlreadyExists);
        }
    }

    // Publish only a closed, fully initialized database. A crash at any earlier
    // point leaves the requested path absent so creation can be retried.
    let directory = location.anchored_directory()?;
    let destination = directory.join(location.name());
    let staged = tempfile::Builder::new()
        .prefix(".afl-store-")
        .tempfile_in(&directory)?;
    let staged_path = location.physical_directory()?.join(
        staged
            .path()
            .file_name()
            .ok_or(Error::Invalid("staged Store filename"))?,
    );
    let mut conn = connect(&staged_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for statement in SCHEMA {
        tx.execute(statement, [])?;
    }
    tx.execute("INSERT INTO store_identity VALUES (?1)", [STORE_ID])?;
    tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    tx.pragma_update(None, "user_version", VERSION)?;
    tx.commit()?;
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if mode != "wal" {
        return Err(Error::Unrecognized);
    }
    conn.close().map_err(|(_, err)| err)?;
    sync(staged.as_file())?;
    staged
        .into_temp_path()
        .persist_noclobber(&destination)
        .map_err(|err| {
            if err.error.kind() == io::ErrorKind::AlreadyExists {
                Error::AlreadyExists
            } else {
                Error::Io(err.error)
            }
        })?;
    open_admitted(location)
}

pub(super) fn open(path: &Path) -> Result<Store> {
    open_admitted(&Location::admit(path)?)
}

fn open_admitted(location: &Location) -> Result<Store> {
    let identity = location
        .stat("")?
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    check_entries(location, &identity)?;
    #[cfg(target_os = "linux")]
    location.require_writable_main()?;
    let path = location.database_path()?;

    let layout = validate_admission(location, &path, &identity)?;

    let lease = LiveLease::acquire(&identity);
    let mut conn = live_connection(location, &path, &identity)?;
    // Persist publication and SQLite's companion entries before returning.
    sync(&location.directory)?;
    if layout != Layout::Current {
        // Do not spill the intermediate DDL into the WAL. SQLite can write
        // provisional frame headers during a spill, before any commit exists.
        conn.pragma_update(None, "cache_spill", false)?;
        let deadline = Instant::now() + BUSY_TIMEOUT;
        conn.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match validate_layout(&tx)? {
            Layout::Stage0 => {
                validate_integrity(&tx, Layout::Stage0)?;
                extend_stage0(&tx)?;
                validate_integrity(&tx, Layout::Current)?;
            }
            Layout::Stage2 => {
                validate_integrity(&tx, Layout::Stage2)?;
                extend_stage2(&tx)?;
                validate_integrity(&tx, Layout::Current)?;
            }
            Layout::Current => {}
        }
        tx.commit()?;
        conn.progress_handler(0, None::<fn() -> bool>)?;
        conn.pragma_update(None, "cache_spill", true)?;
    }
    Ok(Store {
        conn: Some(conn),
        location: location.clone(),
        identity,
        lease,
    })
}

fn live_connection(location: &Location, path: &Path, identity: &FileStat) -> Result<Connection> {
    check_path(location, path, identity)?;
    let conn = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    check_path(location, path, identity)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    if conn.is_readonly(MAIN_DB)? {
        return Err(Error::NotPrivate);
    }
    let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if mode != "wal" {
        return Err(Error::Unrecognized);
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    // Open the WAL and SHM while this pathname still names the Store. SQLite
    // keeps those handles with the connection across an ordinary directory move.
    conn.query_row("SELECT format FROM store_identity", [], |row| {
        row.get::<_, String>(0)
    })?;
    check_path(location, path, identity)?;
    Ok(conn)
}

fn check_path(location: &Location, path: &Path, identity: &FileStat) -> Result<()> {
    if location.database_path()? != path {
        return Err(Error::Invalid("changed Store directory"));
    }
    check_entries(location, identity)
}

type DatabaseKey = (nix::libc::dev_t, nix::libc::ino_t);
type LocalOpeners = Mutex<usize>;

pub(super) struct LiveLease {
    openers: Arc<LocalOpeners>,
    released: bool,
}

impl LiveLease {
    fn acquire(identity: &FileStat) -> Self {
        static DATABASES: OnceLock<Mutex<HashMap<DatabaseKey, Weak<LocalOpeners>>>> =
            OnceLock::new();
        let mut databases = DATABASES
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        databases.retain(|_, openers| openers.strong_count() != 0);
        let entry = databases
            .entry((identity.st_dev, identity.st_ino))
            .or_default();
        let openers = entry.upgrade().unwrap_or_else(|| {
            let openers = Arc::new(Mutex::new(0));
            *entry = Arc::downgrade(&openers);
            openers
        });
        drop(databases);
        *openers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        Self {
            openers,
            released: false,
        }
    }

    pub(super) fn close(&mut self, conn: Connection, location: &Location, identity: &FileStat) {
        // A local peer can inherit the first connection's SHM pathname from
        // SQLite. Close every old connection before reopening for cleanup.
        // SQLite still arbitrates the final checkpoint across processes.
        drop(conn);
        let mut count = self
            .openers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count -= 1;
        self.released = true;
        if *count == 0
            && let Ok(path) = location.database_path()
            && check_path(location, &path, identity).is_ok()
            && let Ok(current) = connect(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            && current.busy_timeout(Duration::ZERO).is_ok()
            && current.pragma_update(None, "synchronous", "FULL").is_ok()
            && check_path(location, &path, identity).is_ok()
        {
            let _ = current.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0));
        }
    }
}

impl Drop for LiveLease {
    fn drop(&mut self) {
        if !self.released {
            *self
                .openers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) -= 1;
        }
    }
}

fn validate_admission(location: &Location, path: &Path, identity: &FileStat) -> Result<Layout> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        check_entries(location, identity)?;
        let database = location
            .stat("")?
            .ok_or(Error::Invalid("missing Store file"))?;
        let wal = location.stat("-wal")?;
        if !(100..=MAX_DATABASE_BYTES).contains(&database.st_size) {
            return Err(Error::Unrecognized);
        }

        let validation =
            validate_files(location, path, wal.as_ref(), deadline).map_err(unrecognized_sqlite);
        check_entries(location, identity)?;
        let stable = location
            .stat("")?
            .as_ref()
            .is_some_and(|now| same_contents(&database, now))
            && match (wal.as_ref(), location.stat("-wal")?.as_ref()) {
                (Some(before), Some(now)) => same_contents(before, now),
                (None, None) => true,
                _ => false,
            };
        if stable {
            match validation {
                Ok(Some(layout)) => return Ok(layout),
                Ok(None) => {}
                Err(Error::Sqlite(ref err))
                    if matches!(
                        err.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        )
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Store changed during admission",
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn validate_files(
    location: &Location,
    path: &Path,
    wal_stat: Option<&FileStat>,
    deadline: Instant,
) -> Result<Option<Layout>> {
    // Keeping main-file access inside SQLite preserves process-owned POSIX locks.
    let mut main = checkpointed(path)?;
    main.pragma_update(None, "temp_store", "MEMORY")?;
    main.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
    let Some(wal_stat) = wal_stat.filter(|stat| stat.st_size > 0) else {
        return validate_snapshot(&mut main, true).map(Some);
    };

    validate_snapshot(&mut main, false)?;
    let page_size: u32 = main.pragma_query_value(None, "page_size", |row| row.get(0))?;
    let mut source_wal = match location.read_wal() {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let stat = fstat(&source_wal).map_err(io::Error::from)?;
    check_private(&stat)?;
    if !same_contents(wal_stat, &stat) {
        return Ok(None);
    }
    wal::validate(&source_wal, stat.st_size, page_size, deadline)?;

    // Standard WAL recovery may create or update SHM even on a read-only
    // connection. Recover a private copy so refused Stores stay untouched.
    let scratch = tempfile::Builder::new()
        .prefix(".afl-probe-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(location.physical_directory()?)?;
    let snapshot = scratch.path().join("store.sqlite");
    let mut copy = connect(
        &snapshot,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    copy.pragma_update(None, "synchronous", "OFF")?;
    copy_checkpointed(&main, &mut copy, deadline)?;
    let mode: String = copy.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if mode != "wal" {
        return Err(Error::Unrecognized);
    }
    copy.close().map_err(|(_, err)| err)?;

    source_wal.rewind()?;
    let mut copied_wal = File::create(scratch.path().join("store.sqlite-wal"))?;
    let mut source_wal = source_wal.take(stat.st_size as u64);
    while source_wal.limit() != 0 {
        check_deadline(deadline)?;
        let count = io::copy(&mut (&mut source_wal).take(64 * 1024), &mut copied_wal)?;
        if count == 0 {
            return Ok(None);
        }
    }
    let mut probe = connect(&snapshot, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    probe.pragma_update(None, "temp_store", "MEMORY")?;
    probe.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
    probe.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
    validate_snapshot(&mut probe, true).map(Some)
}

fn copy_checkpointed(main: &Connection, copy: &mut Connection, deadline: Instant) -> Result<()> {
    let backup = Backup::new(main, copy)?;
    loop {
        check_deadline(deadline)?;
        if backup.step(64)? == StepResult::Done {
            return Ok(());
        }
    }
}

fn check_deadline(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "Store WAL admission").into());
    }
    Ok(())
}

fn same_contents(before: &FileStat, after: &FileStat) -> bool {
    before.st_dev == after.st_dev
        && before.st_ino == after.st_ino
        && before.st_size == after.st_size
        && before.st_mtime == after.st_mtime
        && before.st_mtime_nsec == after.st_mtime_nsec
        && before.st_ctime == after.st_ctime
        && before.st_ctime_nsec == after.st_ctime_nsec
}

fn unrecognized_sqlite(error: Error) -> Error {
    match error {
        Error::Sqlite(ref err)
            if matches!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)
            ) =>
        {
            Error::Unrecognized
        }
        error => error,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Stage0,
    Stage2,
    Current,
}

fn validate_snapshot(probe: &mut Connection, integrity_check: bool) -> Result<Layout> {
    let tx = probe.transaction()?;
    let layout = validate_layout(&tx)?;
    if integrity_check {
        validate_integrity(&tx, layout)?;
    } else {
        validate_size(&tx)?;
    }
    tx.commit()?;
    Ok(layout)
}

fn validate_layout(conn: &Connection) -> Result<Layout> {
    let app_id: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    // 21 and 22 were private candidate layouts. Refuse them as well as every
    // unknown identity before opening a live handle.
    if app_id != APPLICATION_ID || version != VERSION {
        return Err(Error::Unrecognized);
    }
    let objects: i64 =
        conn.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| r.get(0))?;
    let memory_count = MEMORY_SCHEMA.len() as i64;
    let layout = match objects {
        n if n == SCHEMA.len() as i64 => Layout::Current,
        n if n == SCHEMA.len() as i64 - memory_count => Layout::Stage2,
        n if n == SCHEMA.len() as i64 - memory_count - 2 => Layout::Stage0,
        _ => return Err(Error::Unrecognized),
    };
    let mut stmt =
        conn.prepare("SELECT 1 FROM main.sqlite_schema WHERE rootpage > 0 AND sql = ?1")?;
    for mut sql in SCHEMA.iter().copied() {
        if layout != Layout::Current && MEMORY_SCHEMA.contains(&sql) {
            continue;
        }
        if layout == Layout::Stage0 {
            sql = match sql {
                REQUESTER_CHALLENGES | OPERATION_ATTEMPTS => continue,
                DECISIONS => BASE_DECISIONS,
                CURRENT_DECISION => BASE_CURRENT_DECISION,
                DECISION_USES => BASE_DECISION_USES,
                _ => sql,
            };
        }
        if !stmt.exists([sql])? {
            return Err(Error::Unrecognized);
        }
    }
    let identity: bool = conn.query_row(
        "SELECT count(*) = 1 AND min(format) = ?1 FROM store_identity",
        [STORE_ID],
        |row| row.get(0),
    )?;
    if !identity {
        return Err(Error::Unrecognized);
    }
    Ok(layout)
}

fn validate_size(conn: &Connection) -> Result<()> {
    let pages: i64 = conn.pragma_query_value(None, "page_count", |row| row.get(0))?;
    let page_size: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
    if pages <= 0 || page_size <= 0 || pages.saturating_mul(page_size) > MAX_DATABASE_BYTES {
        return Err(Error::Unrecognized);
    }
    Ok(())
}

fn validate_integrity(conn: &Connection, layout: Layout) -> Result<()> {
    validate_size(conn)?;
    let check = match layout {
        Layout::Stage0 => "PRAGMA integrity_check(1)",
        Layout::Stage2 | Layout::Current => "PRAGMA quick_check(1)",
    };
    let integrity: String = conn.query_row(check, [], |row| row.get(0))?;
    if integrity != "ok" || conn.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(Error::Unrecognized);
    }
    if matches!(layout, Layout::Stage2 | Layout::Current)
        && conn.prepare(
            "SELECT 1 FROM decision_uses JOIN decisions USING (run_id, frame_key, step_id, nonce)
             WHERE (preimage IS NULL) <> (signed_receipt IS NULL) LIMIT 1",
        )?.exists([])?
    {
        return Err(Error::Unrecognized);
    }
    Ok(())
}

fn extend_stage0(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    // Rebuild the two dependent tables in place. NULL marks signing evidence
    // that Stage 0 did not write. Preserve every original key and ledger row.
    tx.execute_batch(
        "ALTER TABLE decision_uses RENAME TO base_decision_uses;
         ALTER TABLE decisions RENAME TO base_decisions;
         DROP INDEX current_decision;
         DROP INDEX decision_use;
         DROP INDEX effect_receipt;",
    )?;
    for statement in [
        REQUESTER_CHALLENGES,
        OPERATION_ATTEMPTS,
        DECISIONS,
        CURRENT_DECISION,
        DECISION_USES,
    ] {
        tx.execute(statement, [])?;
    }
    tx.execute_batch(
        "INSERT INTO decisions
         SELECT run_id, frame_key, step_id, nonce, expires_at_ms, choice, op_id, args_jcs, NULL, revoked, NULL
         FROM base_decisions;
         INSERT INTO decision_uses
         SELECT receipt_id, NULL, run_id, frame_key, step_id, nonce, authority_id, effect_id
         FROM base_decision_uses;
         DROP TABLE base_decision_uses;
         DROP TABLE base_decisions;",
    )?;
    for statement in [DECISION_USE_INDEX, EFFECT_RECEIPT_INDEX] {
        tx.execute(statement, [])?;
    }
    extend_stage2(tx)?;
    Ok(())
}

fn extend_stage2(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    for statement in MEMORY_SCHEMA {
        tx.execute(statement, [])?;
    }
    Ok(())
}

fn check_entries(location: &Location, identity: &FileStat) -> Result<()> {
    let stat = location
        .stat("")?
        .ok_or(Error::Invalid("missing Store file"))?;
    check_private(&stat)?;
    if stat.st_dev != identity.st_dev || stat.st_ino != identity.st_ino {
        return Err(Error::Invalid("changed Store file"));
    }
    for suffix in SIDECARS {
        if let Some(stat) = location.stat(suffix)? {
            check_private(&stat)?;
            if suffix == "-journal" {
                return Err(Error::Unrecognized);
            }
        }
    }
    Ok(())
}

fn check_private(stat: &FileStat) -> Result<()> {
    if !regular(stat) || stat.st_nlink != 1 {
        return Err(Error::Invalid("SQLite file identity"));
    }
    if stat.st_uid != nix::unistd::geteuid().as_raw() || stat.st_mode & 0o7077 != 0 {
        return Err(Error::NotPrivate);
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn admitted_store_retains_wal_and_cleans_up_after_rename() {
        use super::super::RunHeader;
        use std::fs;

        // Start at the admitted parent so this test covers the connection
        // lifecycle independently of how the test runner maps ancestor UIDs.
        let fixture = tempfile::tempdir().unwrap();
        let original = fixture.path().join("original");
        let moved = fixture.path().join("moved");
        fs::create_dir(&original).unwrap();
        let location = Location::fixture_parent(&original, "store.sqlite").unwrap();
        let mut store = create_admitted(&location).unwrap();
        let header = RunHeader {
            pin_digest: "fixture-pin".into(),
            bytes: b"header".to_vec(),
        };

        store.record_run("before", &header).unwrap();
        fs::rename(&original, &moved).unwrap();
        store.record_run("after", &header).unwrap();
        let mut peer = open_admitted(&location).unwrap();
        assert_eq!(peer.run("before").unwrap(), Some(header.clone()));
        assert_eq!(peer.run("after").unwrap(), Some(header.clone()));
        drop(store);
        peer.record_run("peer", &header).unwrap();
        drop(peer);

        assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
        let reopened = open_admitted(&location).unwrap();
        for run in ["before", "after", "peer"] {
            assert_eq!(reopened.run(run).unwrap().as_ref(), Some(&header));
        }
        drop(reopened);
        // SQLite's no-follow open rejects even the macOS system temp alias.
        let path = location.database_path().unwrap();
        assert_eq!(path, moved.canonicalize().unwrap().join("store.sqlite"));
        let raw = connect(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let integrity: String = raw
            .pragma_query_value(None, "integrity_check", |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
    }

    #[test]
    fn admitted_cold_wal_refusal_preserves_store_files() {
        use std::fs;

        let fixture = tempfile::tempdir().unwrap();
        let location = Location::fixture_parent(fixture.path(), "store.sqlite").unwrap();
        drop(create_admitted(&location).unwrap());

        let path = location.database_path().unwrap();
        let conn = connect(&path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        conn.execute("CREATE TABLE unexpected (value TEXT)", [])
            .unwrap();
        drop(conn);

        let wal = fixture.path().join("store.sqlite-wal");
        let shm = fixture.path().join("store.sqlite-shm");
        fs::remove_file(&shm).unwrap();
        let main_before = fs::read(&path).unwrap();
        let wal_before = fs::read(&wal).unwrap();

        assert!(matches!(open_admitted(&location), Err(Error::Unrecognized)));
        assert_eq!(fs::read(&path).unwrap(), main_before);
        assert_eq!(fs::read(wal).unwrap(), wal_before);
        assert!(!shm.exists());
        assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 2);
    }

    #[test]
    fn sqlite_refuses_a_main_file_with_a_different_identity() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.sqlite");
        drop(create(&path).unwrap());
        let location = Location::admit(&path).unwrap();
        let identity = location.stat("").unwrap().unwrap();

        let replacement = temp.path().join("replacement.sqlite");
        drop(create(&replacement).unwrap());
        std::fs::rename(replacement, &path).unwrap();
        let path = location.database_path().unwrap();
        assert!(matches!(
            live_connection(&location, &path, &identity),
            Err(Error::Invalid("changed Store file")),
        ));
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn sqlite_refuses_an_admitted_inode_reached_through_a_replacement_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.sqlite");
        drop(create(&path).unwrap());
        let location = Location::admit(&path).unwrap();
        let identity = location.stat("").unwrap().unwrap();

        let moved = temp.path().join("moved.sqlite");
        std::fs::rename(&path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        let path = location.database_path().unwrap();
        assert!(matches!(
            live_connection(&location, &path, &identity),
            Err(Error::Invalid("SQLite file identity")),
        ));
        assert!(checkpointed(&path).is_err());
        assert_eq!(std::fs::read_link(path).unwrap(), moved);
    }

    #[test]
    fn admission_survives_parent_rename_before_staging_and_opening() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let moved = temp.path().join("moved");
        std::fs::create_dir(&original).unwrap();
        let location = Location::admit(&original.join("store.sqlite")).unwrap();
        std::fs::rename(&original, &moved).unwrap();
        std::fs::create_dir(&original).unwrap();
        let unrelated = original.join("store.sqlite");
        std::fs::write(&unrelated, b"replacement").unwrap();

        drop(create_admitted(&location).unwrap());
        drop(open_admitted(&location).unwrap());
        assert!(moved.join("store.sqlite").is_file());
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"replacement");
        assert_eq!(std::fs::read_dir(&original).unwrap().count(), 1);
    }
}

#[cfg(test)]
mod compatibility {
    use super::*;
    use crate::storage::{
        DecisionKey, DecisionStatus, EffectKey, EffectState, FrameKey, RunHeader,
    };
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
        process::Command,
        sync::Barrier,
    };

    fn stage0(path: &Path, populated: bool) -> Connection {
        let conn = Connection::open(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        conn.execute_batch(include_str!("../../../../fixtures/afl-store/stage0.sql"))
            .unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        if populated {
            conn.execute_batch(include_str!(
                "../../../../fixtures/afl-store/stage0-data.sql"
            ))
            .unwrap();
        }
        conn
    }

    fn assert_current(path: &Path) {
        let conn = Connection::open(path).unwrap();
        assert_eq!(validate_layout(&conn).unwrap(), Layout::Current);
        validate_integrity(&conn, Layout::Current).unwrap();
    }

    #[test]
    fn fresh_and_empty_stage0_stores_initialize_as_current_at_20() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.sqlite");
        let old = dir.path().join("old.sqlite");
        drop(Store::create(&fresh).unwrap());
        drop(stage0(&old, false));
        for path in [fresh, old] {
            let header = RunHeader {
                pin_digest: "write".into(),
                bytes: vec![1, 9],
            };
            for _ in 0..3 {
                let mut store = Store::open(&path).unwrap();
                store.record_run("new", &header).unwrap();
                assert_eq!(store.run("new").unwrap(), Some(header.clone()));
            }
            assert_current(&path);
        }
    }

    #[test]
    fn concurrent_stage0_upgrade_preserves_inode_and_all_durable_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.sqlite");
        drop(stage0(&path, true));
        let inode = fs::metadata(&path).unwrap().ino();
        let ready = Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    ready.wait();
                    let store = Store::open(&path).unwrap();
                    assert_eq!(store.run("closed").unwrap().unwrap().bytes, [1, 2]);
                    assert_eq!(store.run("current").unwrap().unwrap().bytes, [3, 4]);
                    assert_eq!(
                        store
                            .checkpoint("closed", &FrameKey::new("fk1:done").unwrap())
                            .unwrap(),
                        Some(vec![0x12, 0x13]),
                    );
                    assert_eq!(
                        store
                            .checkpoint("current", &FrameKey::new("fk1:begin").unwrap())
                            .unwrap(),
                        Some(vec![0x14, 0x21]),
                    );
                });
            }
        });
        let mut store = Store::open(&path).unwrap();
        let frame = FrameKey::new("fk1:approve").unwrap();
        let key = |run: &str, nonce: &str| DecisionKey {
            run_id: run.into(),
            frame: frame.clone(),
            step_id: "approve".into(),
            nonce: nonce.into(),
        };
        let effect = |id: &str| EffectKey {
            authority_instance_id: "authority".into(),
            effect_id: id.into(),
        };
        let used = key("closed", "used");
        assert_eq!(
            store.decision(&used).unwrap().unwrap().1,
            DecisionStatus::Consumed {
                receipt_id: "used-receipt".into(),
                effect: effect("completed")
            },
        );
        assert_eq!(
            store.effect(&effect("completed")).unwrap().unwrap().1,
            EffectState::Completed(b"true".to_vec())
        );
        let (pending_effect, state) = store.effect(&effect("pending")).unwrap().unwrap();
        assert_eq!(state, EffectState::Ambiguous);
        let unused = key("current", "unused");
        assert_eq!(
            store
                .current_decision_key("current", &frame, "approve")
                .unwrap(),
            Some(unused.clone())
        );
        assert_eq!(
            store.decision(&unused).unwrap().unwrap().1,
            DecisionStatus::Pending
        );
        assert_eq!(
            store
                .decision(&key("current", "revoked"))
                .unwrap()
                .unwrap()
                .1,
            DecisionStatus::Revoked
        );
        assert!(crate::approval::inspect(&store, &used).is_err());
        assert!(crate::approval::inspect(&store, &unused).is_err());
        store.revoke_decision(&unused).unwrap();
        store
            .record_reconciliation(&pending_effect, &EffectState::Completed(b"null".to_vec()))
            .unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.decision(&unused).unwrap().unwrap().1,
            DecisionStatus::Revoked
        );
        assert_eq!(
            store.effect(&effect("pending")).unwrap().unwrap().1,
            EffectState::Completed(b"null".to_vec())
        );
        drop(store);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_current(&path);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn peer_reads_the_stage0_extension_from_the_live_wal() {
        let dir = tempfile::tempdir().unwrap();
        let location = Location::fixture_parent(dir.path(), "store.sqlite").unwrap();
        let path = location.database_path().unwrap();
        drop(stage0(&path, true));

        let mut store = open_admitted(&location).unwrap();
        store.record_challenge("nonce", b"challenge").unwrap();
        let main = checkpointed(&path).unwrap();
        assert_eq!(validate_layout(&main).unwrap(), Layout::Stage0);
        drop(main);

        let peer = open_admitted(&location).unwrap();
        assert_eq!(peer.run("closed").unwrap().unwrap().bytes, [1, 2]);
        assert_eq!(peer.challenge("nonce").unwrap().unwrap(), b"challenge");
        drop(store);
        assert_eq!(peer.challenge("nonce").unwrap().unwrap(), b"challenge");
        drop(peer);

        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_current(&path);
    }

    #[test]
    fn refuses_non_stage0_and_invalid_stage0_without_changes() {
        let dir = tempfile::tempdir().unwrap();
        for (label, damage) in [
            ("legacy", "PRAGMA user_version = 18"),
            ("approval-candidate", "PRAGMA user_version = 21"),
            ("effect-candidate", "PRAGMA user_version = 22"),
            ("unknown", "PRAGMA user_version = 900"),
            ("identity", "PRAGMA application_id = 0"),
            (
                "ddl",
                "DROP INDEX current_decision; CREATE INDEX current_decision ON decisions (nonce)",
            ),
            (
                "integrity",
                "PRAGMA foreign_keys = OFF; DELETE FROM runs WHERE run_id = 'closed'",
            ),
        ] {
            let path = dir.path().join(format!("{label}.sqlite"));
            let conn = stage0(&path, true);
            conn.execute_batch(damage).unwrap();
            drop(conn);
            let original = fs::read(&path).unwrap();
            assert!(
                matches!(Store::open(&path), Err(Error::Unrecognized)),
                "{label}"
            );
            assert_eq!(fs::read(&path).unwrap(), original, "{label}");
            assert!(!path.with_extension("sqlite-wal").exists(), "{label}");
            assert!(!path.with_extension("sqlite-shm").exists(), "{label}");
        }
    }

    #[test]
    fn interrupted_extension_worker() {
        let Some(path) = std::env::var_os("AF_TEST_AFL_INTERRUPTED_EXTENSION") else {
            return;
        };
        let mut conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        conn.pragma_update(None, "cache_size", 1).unwrap();
        conn.pragma_update(None, "cache_spill", false).unwrap();
        conn.execute(
            "INSERT INTO runs VALUES ('before-upgrade', 'pin', X'08')",
            [],
        )
        .unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        extend_stage0(&tx).unwrap();
        assert_eq!(validate_layout(&tx).unwrap(), Layout::Current);
        std::process::exit(73);
    }

    #[test]
    fn interrupted_extension_rolls_back_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.sqlite");
        drop(stage0(&path, true));
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::schema::compatibility::interrupted_extension_worker",
            ])
            .env("AF_TEST_AFL_INTERRUPTED_EXTENSION", &path)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        assert!(
            fs::metadata(path.with_extension("sqlite-wal"))
                .unwrap()
                .len()
                > 32
        );
        let store = Store::open(&path).unwrap();
        assert_eq!(store.run("closed").unwrap().unwrap().bytes, [1, 2]);
        assert_eq!(store.run("current").unwrap().unwrap().bytes, [3, 4]);
        assert_eq!(store.run("before-upgrade").unwrap().unwrap().bytes, [8]);
        drop(store);
        assert_current(&path);
    }
}
