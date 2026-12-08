use super::path::{Location, SIDECARS, regular};
use super::wal::{self, MAX_DATABASE_BYTES};
use super::{Error, Result, STORE_ID, Store};
use nix::sys::stat::{FileStat, fstat};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, MAIN_DB, OpenFlags, TransactionBehavior};
use std::fs::File;
use std::io;
use std::path::Path;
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
    "CREATE UNIQUE INDEX decision_use ON decision_uses (run_id, frame_key, step_id, nonce)",
    "CREATE UNIQUE INDEX effect_receipt ON decision_uses (authority_id, effect_id)",
];

#[derive(Clone, Copy)]
enum Access {
    Live,
    Checkpointed,
    RecoveryProbe,
}

fn connect(path: &Path, access: Access, identity: &FileStat) -> Result<Connection> {
    use std::fmt::Write as _;

    let mut uri = String::from("file:");
    for byte in path.as_os_str().as_encoded_bytes() {
        write!(&mut uri, "%{byte:02x}").expect("writing to String cannot fail");
    }
    #[cfg(target_os = "macos")]
    let device = identity.st_dev as u64;
    #[cfg(not(target_os = "macos"))]
    let device = identity.st_dev;
    write!(
        &mut uri,
        "?immutable={}&afl_device={}&afl_inode={}",
        u8::from(matches!(access, Access::Checkpointed)),
        device,
        identity.st_ino
    )
    .expect("writing to String cannot fail");

    let flags = match access {
        Access::Live => OpenFlags::SQLITE_OPEN_READ_WRITE,
        Access::Checkpointed | Access::RecoveryProbe => OpenFlags::SQLITE_OPEN_READ_ONLY,
    } | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_URI;
    let vfs = match access {
        Access::RecoveryProbe => "afl-probe",
        Access::Live | Access::Checkpointed => "afl-anchored",
    };
    let conn = Connection::open_with_flags_and_vfs(Path::new(&uri), flags, vfs)?;
    match access {
        Access::Live => conn.busy_timeout(BUSY_TIMEOUT)?,
        Access::Checkpointed | Access::RecoveryProbe => {
            conn.busy_timeout(Duration::ZERO)?;
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            conn.pragma_update(None, "temp_store", "MEMORY")?;
        }
    }
    conn.pragma_update(None, "trusted_schema", false)?;
    Ok(conn)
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
    let identity = fstat(staged.as_file()).map_err(io::Error::from)?;
    let mut conn = connect(staged.path(), Access::Live, &identity)?;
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
    let path = location.anchored_directory()?.join(location.name());

    let layout = validate_admission(location, &path, &identity)?;

    // Another opener can see a newly published file before its creator returns.
    // Sync the parent before any handle can acknowledge a durable operation.
    sync(&location.directory)?;
    check_entries(location, &identity)?;
    let mut conn = connect(&path, Access::Live, &identity)?;
    check_entries(location, &identity)?;
    if conn.is_readonly(MAIN_DB)? {
        return Err(Error::NotPrivate);
    }
    let mode: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if mode != "wal" {
        return Err(Error::Unrecognized);
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    if layout == Layout::Stage0 {
        // Do not spill the intermediate DDL into the WAL. SQLite can write
        // provisional frame headers during a spill, before any commit exists.
        conn.pragma_update(None, "cache_spill", false)?;
        let deadline = Instant::now() + BUSY_TIMEOUT;
        conn.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if validate_layout(&tx)? == Layout::Stage0 {
            validate_integrity(&tx, Layout::Stage0)?;
            extend_stage0(&tx)?;
            validate_integrity(&tx, Layout::Current)?;
        }
        tx.commit()?;
        conn.progress_handler(0, None::<fn() -> bool>)?;
        conn.pragma_update(None, "cache_spill", true)?;
    }
    Ok(Store {
        conn,
        _location: location.clone(),
    })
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

        let validation = validate_files(location, path, identity, wal.as_ref(), deadline)
            .map_err(unrecognized_sqlite);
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
    identity: &FileStat,
    wal_stat: Option<&FileStat>,
    deadline: Instant,
) -> Result<Option<Layout>> {
    // SQLite owns main-file descriptors, since closing one directly
    // would drop any POSIX locks this process already holds on the inode.
    let mut main = connect(path, Access::Checkpointed, identity)?;
    main.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
    if let Some(wal_stat) = wal_stat.filter(|stat| stat.st_size > 0) {
        validate_snapshot(&mut main, false)?;
        let page_size: u32 = main.pragma_query_value(None, "page_size", |row| row.get(0))?;
        let wal = match location.read_wal() {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let stat = fstat(&wal).map_err(io::Error::from)?;
        check_private(&stat)?;
        if !same_contents(wal_stat, &stat) {
            return Ok(None);
        }
        wal::validate(&wal, stat.st_size, page_size, deadline)?;
    } else {
        return validate_snapshot(&mut main, true).map(Some);
    }

    // Let SQLite recover the committed snapshot using a private, bounded
    // WAL index. The VFS opens the source files read-only and never maps SHM.
    let mut probe = connect(path, Access::RecoveryProbe, identity)?;
    probe.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
    validate_snapshot(&mut probe, true).map(Some)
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
    Current,
}

fn validate_snapshot(probe: &mut Connection, integrity_check: bool) -> Result<Layout> {
    let tx = probe.transaction()?;
    let layout = validate_layout(&tx)?;
    if integrity_check {
        validate_integrity(&tx, layout)?;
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
    let layout = match objects {
        n if n == SCHEMA.len() as i64 => Layout::Current,
        n if n == SCHEMA.len() as i64 - 2 => Layout::Stage0,
        _ => return Err(Error::Unrecognized),
    };
    let mut stmt =
        conn.prepare("SELECT 1 FROM main.sqlite_schema WHERE rootpage > 0 AND sql = ?1")?;
    for mut sql in SCHEMA.iter().copied() {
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

fn validate_integrity(conn: &Connection, layout: Layout) -> Result<()> {
    let pages: i64 = conn.pragma_query_value(None, "page_count", |row| row.get(0))?;
    let page_size: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
    if pages <= 0 || page_size <= 0 || pages.saturating_mul(page_size) > MAX_DATABASE_BYTES {
        return Err(Error::Unrecognized);
    }
    let check = match layout {
        Layout::Stage0 => "PRAGMA integrity_check(1)",
        Layout::Current => "PRAGMA quick_check(1)",
    };
    let integrity: String = conn.query_row(check, [], |row| row.get(0))?;
    if integrity != "ok" || conn.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(Error::Unrecognized);
    }
    if layout == Layout::Current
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
    for statement in SCHEMA.iter().rev().take(2) {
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
    fn sqlite_refuses_a_main_file_with_a_different_identity() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.sqlite");
        drop(create(&path).unwrap());
        let location = Location::admit(&path).unwrap();
        let identity = location.stat("").unwrap().unwrap();

        let replacement = temp.path().join("replacement.sqlite");
        drop(create(&replacement).unwrap());
        std::fs::rename(replacement, &path).unwrap();
        let anchored = location.anchored_directory().unwrap().join(location.name());
        assert!(matches!(
            connect(&anchored, Access::Live, &identity),
            Err(Error::Sqlite(_)),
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
        let anchored = location.anchored_directory().unwrap().join(location.name());
        for access in [Access::Live, Access::Checkpointed, Access::RecoveryProbe] {
            assert!(matches!(
                connect(&anchored, access, &identity),
                Err(Error::Sqlite(_)),
            ));
        }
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
