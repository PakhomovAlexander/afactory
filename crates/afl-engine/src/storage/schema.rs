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
const VERSION: i32 = 22;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: &[&str] = &[
    "CREATE TABLE store_identity (
        format TEXT PRIMARY KEY CHECK (format = 'afl/store@22')
    ) STRICT, WITHOUT ROWID",
    "CREATE TABLE runs (
        run_id TEXT PRIMARY KEY CHECK (length(run_id) > 0),
        pin_digest TEXT NOT NULL CHECK (length(pin_digest) > 0),
        header BLOB NOT NULL
    ) STRICT, WITHOUT ROWID",
    "CREATE TABLE requester_challenges (
        nonce TEXT PRIMARY KEY CHECK (length(nonce) > 0),
        challenge BLOB NOT NULL CHECK (length(challenge) > 0),
        proof BLOB CHECK (proof IS NULL OR length(proof) > 0)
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
    "CREATE TABLE operation_attempts (
        authority_id TEXT NOT NULL,
        effect_id TEXT NOT NULL,
        run_id TEXT NOT NULL REFERENCES runs,
        cost_microusd INTEGER NOT NULL CHECK (cost_microusd >= 0),
        tokens INTEGER NOT NULL CHECK (tokens >= 0),
        launched INTEGER NOT NULL CHECK (launched IN (0, 1)),
        PRIMARY KEY (authority_id, effect_id),
        FOREIGN KEY (authority_id, effect_id) REFERENCES effects
    ) STRICT, WITHOUT ROWID",
    "CREATE TABLE decisions (
        run_id TEXT NOT NULL REFERENCES runs,
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        step_id TEXT NOT NULL CHECK (length(step_id) > 0),
        nonce TEXT NOT NULL CHECK (length(nonce) > 0),
        expires_at_ms INTEGER NOT NULL,
        choice TEXT NOT NULL CHECK (length(choice) > 0),
        op_id TEXT NOT NULL CHECK (length(op_id) > 0),
        args_jcs BLOB NOT NULL CHECK (length(args_jcs) > 0),
        preimage BLOB NOT NULL CHECK (length(preimage) > 0),
        revoked INTEGER NOT NULL CHECK (revoked IN (0, 1, 2)),
        denial_receipt BLOB CHECK ((revoked = 2) = (denial_receipt IS NOT NULL)),
        PRIMARY KEY (run_id, frame_key, step_id, nonce)
    ) STRICT, WITHOUT ROWID",
    "CREATE UNIQUE INDEX current_decision ON decisions (run_id, frame_key, step_id) WHERE revoked <> 1",
    "CREATE TABLE decision_uses (
        receipt_id TEXT PRIMARY KEY CHECK (length(receipt_id) > 0),
        signed_receipt BLOB NOT NULL CHECK (length(signed_receipt) > 0),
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

    validate_admission(location, &path, &identity)?;

    // Another opener can see a newly published file before its creator returns.
    // Sync the parent before any handle can acknowledge a durable operation.
    sync(&location.directory)?;
    check_entries(location, &identity)?;
    let conn = connect(&path, Access::Live, &identity)?;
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
    Ok(Store {
        conn,
        _location: location.clone(),
    })
}

fn validate_admission(location: &Location, path: &Path, identity: &FileStat) -> Result<()> {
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
                Ok(Some(())) => return Ok(()),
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
) -> Result<Option<()>> {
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
        wal::validate(wal, stat.st_size, page_size, deadline)?;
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

fn validate_snapshot(probe: &mut Connection, integrity_check: bool) -> Result<()> {
    let tx = probe.transaction()?;
    let app_id: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if app_id != APPLICATION_ID || version != VERSION {
        return Err(Error::Unrecognized);
    }
    let objects: i64 = tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| r.get(0))?;
    if objects != SCHEMA.len() as i64 {
        return Err(Error::Unrecognized);
    }
    let mut stmt =
        tx.prepare("SELECT 1 FROM main.sqlite_schema WHERE rootpage > 0 AND sql = ?1")?;
    for sql in SCHEMA {
        if !stmt.exists([sql])? {
            return Err(Error::Unrecognized);
        }
    }
    drop(stmt);
    let identity: bool = tx.query_row(
        "SELECT count(*) = 1 AND min(format) = ?1 FROM store_identity",
        [STORE_ID],
        |row| row.get(0),
    )?;
    if !identity {
        return Err(Error::Unrecognized);
    }
    if integrity_check {
        let pages: i64 = tx.pragma_query_value(None, "page_count", |row| row.get(0))?;
        let page_size: i64 = tx.pragma_query_value(None, "page_size", |row| row.get(0))?;
        if pages <= 0 || page_size <= 0 || pages.saturating_mul(page_size) > MAX_DATABASE_BYTES {
            return Err(Error::Unrecognized);
        }
        let integrity: String = tx.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        if integrity != "ok" || tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
            return Err(Error::Unrecognized);
        }
    }
    tx.commit()?;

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
