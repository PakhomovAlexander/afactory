use super::{Error, Result, STORE_ID};
use nix::fcntl::OFlag;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"AFL\0");
const VERSION: i32 = 20;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: &[&str] = &[
    "CREATE TABLE store_identity (
        format TEXT PRIMARY KEY CHECK (format = 'afl/store@20')
    ) STRICT, WITHOUT ROWID",
    "CREATE TABLE runs (
        run_id TEXT PRIMARY KEY CHECK (length(run_id) > 0),
        pin_digest TEXT NOT NULL CHECK (length(pin_digest) > 0),
        header BLOB NOT NULL
    ) STRICT, WITHOUT ROWID",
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
    "CREATE TABLE decisions (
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
    ) STRICT, WITHOUT ROWID",
    "CREATE UNIQUE INDEX current_decision ON decisions (run_id, frame_key, step_id) WHERE revoked = 0",
    "CREATE TABLE decision_uses (
        receipt_id TEXT PRIMARY KEY CHECK (length(receipt_id) > 0),
        run_id TEXT NOT NULL,
        frame_key TEXT NOT NULL,
        step_id TEXT NOT NULL,
        nonce TEXT NOT NULL,
        authority_id TEXT NOT NULL,
        effect_id TEXT NOT NULL,
        FOREIGN KEY (run_id, frame_key, step_id, nonce) REFERENCES decisions,
        FOREIGN KEY (authority_id, effect_id) REFERENCES effects
    ) STRICT, WITHOUT ROWID",
    "CREATE UNIQUE INDEX decision_use ON decision_uses (run_id, frame_key, step_id, nonce)",
    "CREATE UNIQUE INDEX effect_receipt ON decision_uses (authority_id, effect_id)",
];

fn connect(path: &Path, access: OpenFlags) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "trusted_schema", false)?;
    Ok(conn)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sync(file: &File) -> io::Result<()> {
    nix::unistd::fsync(file).map_err(io::Error::from)
}

pub(super) fn create(path: &Path) -> Result<Connection> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut sibling = path.as_os_str().to_os_string();
        sibling.push(suffix);
        match PathBuf::from(sibling).symlink_metadata() {
            Ok(_) => return Err(Error::AlreadyExists),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    // Publish only a closed, fully initialized database. A crash at any earlier
    // point leaves the requested path absent so creation can be retried.
    let staged = tempfile::Builder::new()
        .prefix(".afl-store-")
        .tempfile_in(parent(path))?;
    let mut conn = connect(staged.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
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
    staged.persist_noclobber(path).map_err(|err| {
        if err.error.kind() == io::ErrorKind::AlreadyExists {
            Error::AlreadyExists
        } else {
            Error::Io(err.error)
        }
    })?;
    open(path)
}

pub(super) fn open(path: &Path) -> Result<Connection> {
    check_header(path)?;
    // Validate one SQLite snapshot including any WAL, using only read access.
    // No journal-mode changes or write-capable handles before admission.
    let mut probe = connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = probe.transaction()?;
    let app_id: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let mut stmt = tx.prepare("SELECT sql FROM main.sqlite_schema WHERE rootpage > 0")?;
    let definitions = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let objects: i64 = tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| r.get(0))?;
    if app_id != APPLICATION_ID
        || version != VERSION
        || objects != SCHEMA.len() as i64
        || definitions.len() != SCHEMA.len()
        || SCHEMA
            .iter()
            .any(|sql| !definitions.iter().any(|actual| sql == actual))
    {
        return Err(Error::Unrecognized);
    }
    let identity: String =
        tx.query_row("SELECT format FROM store_identity", [], |row| row.get(0))?;
    if identity != STORE_ID {
        return Err(Error::Unrecognized);
    }
    let integrity: String = tx.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if integrity != "ok" || tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(Error::Unrecognized);
    }
    tx.commit()?;

    // Another opener can see a newly published file before its creator returns.
    // Sync the parent before any handle can acknowledge a durable operation.
    sync(&File::open(parent(path))?)?;
    let conn = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

fn check_header(path: &Path) -> Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error::Unrecognized);
    }
    let mut header = [0_u8; 100];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Err(Error::Unrecognized),
        Err(err) => return Err(err.into()),
    }
    // The markers are committed to the main file before it is published.
    // Historical files never reach SQLite, even if a historical WAL is live.
    if &header[..16] != b"SQLite format 3\0"
        || header[18..20] != [2, 2]
        || header[60..64] != VERSION.to_be_bytes()
        || header[68..72] != APPLICATION_ID.to_be_bytes()
    {
        return Err(Error::Unrecognized);
    }
    if metadata.mode() & 0o077 != 0 || metadata.uid() != nix::unistd::geteuid().as_raw() {
        return Err(Error::NotPrivate);
    }
    Ok(())
}
