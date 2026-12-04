use super::path::{Location, SIDECARS, regular};
use super::{Error, Result, STORE_ID};
use nix::sys::stat::{FileStat, fstat};
use rusqlite::{Connection, MAIN_DB, OpenFlags, TransactionBehavior};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read, Write as _};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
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

fn connect(path: &Path, access: OpenFlags, option: Option<&str>) -> Result<Connection> {
    // Linux's Unix VFS expands the kernel's /proc/self/fd link in xFullPathname.
    // Compare the resolved path with the held directory before asking SQLite to
    // read pages or open any companion files.
    let flags = if cfg!(target_os = "linux") {
        access
    } else {
        access | OpenFlags::SQLITE_OPEN_NOFOLLOW
    };
    let conn = match option {
        Some(option) => {
            use std::fmt::Write as _;

            let mut uri = String::from("file:");
            for byte in path.as_os_str().as_encoded_bytes() {
                write!(&mut uri, "%{byte:02x}").expect("writing to String cannot fail");
            }
            uri.push('?');
            uri.push_str(option);
            Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)?
        }
        None => Connection::open_with_flags(path, flags)?,
    };
    #[cfg(target_os = "linux")]
    {
        let parent = path.parent().ok_or(Error::Invalid("Store path"))?;
        let expected = std::fs::read_link(parent)?
            .join(path.file_name().ok_or(Error::Invalid("Store filename"))?);
        let expected_path = expected.as_os_str().as_encoded_bytes();
        let matching_path = conn.query_row("PRAGMA database_list", [], |row| {
            Ok(matches!(
                row.get_ref(2)?,
                rusqlite::types::ValueRef::Text(path) if path == expected_path
            ))
        })?;
        if !matching_path {
            return Err(Error::Invalid("changed Store directory"));
        }
    }
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "trusted_schema", false)?;
    Ok(conn)
}

fn sync(file: &File) -> io::Result<()> {
    nix::unistd::fsync(file).map_err(io::Error::from)
}

pub(super) fn create(path: &Path) -> Result<Connection> {
    create_admitted(&Location::admit(path)?)
}

fn create_admitted(location: &Location) -> Result<Connection> {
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
    let mut conn = connect(staged.path(), OpenFlags::SQLITE_OPEN_READ_WRITE, None)?;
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

pub(super) fn open(path: &Path) -> Result<Connection> {
    open_admitted(&Location::admit(path)?)
}

fn open_admitted(location: &Location) -> Result<Connection> {
    let identity = location
        .stat("")?
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    check_entries(location, &identity)?;
    let path = location.anchored_directory()?.join(location.name());

    validate_admission(location, &path, &identity)?;

    // Another opener can see a newly published file before its creator returns.
    // Sync the parent before any handle can acknowledge a durable operation.
    sync(&location.directory)?;
    check_entries(location, &identity)?;
    let conn = connect(&path, OpenFlags::SQLITE_OPEN_READ_WRITE, None)?;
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
    Ok(conn)
}

fn validate_admission(location: &Location, path: &Path, identity: &FileStat) -> Result<()> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        check_entries(location, identity)?;
        let database = location
            .stat("")?
            .ok_or(Error::Invalid("missing Store file"))?;
        let wal = location.stat("-wal")?;
        if database.st_size < 100 {
            return Err(Error::Unrecognized);
        }

        // SQLite owns the main descriptor and defers closing it while the
        // process has live SQLite locks on the inode. The immutable connection
        // reads the checkpointed file without attaching to its WAL or SHM.
        let mut main = connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY, Some("immutable=1"))?;
        let validation = match wal.as_ref() {
            Some(wal) => validate_with_wal(location, &mut main, wal),
            None => validate(&mut main, true).map(Some),
        };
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
        if stable && validation?.is_some() {
            return Ok(());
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

fn validate_with_wal(
    location: &Location,
    main: &mut Connection,
    wal_stat: &FileStat,
) -> Result<Option<()>> {
    // Refuse a foreign main database before copying any of its WAL.
    validate(main, false)?;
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

    // SQLite can update the SHM read marks even on a read-only connection.
    // Give it a disposable copy with its own WAL and index. SQLite locks on
    // the source are on the database and SHM, not the WAL descriptor.
    let scratch = tempfile::Builder::new()
        .prefix("afl-store-probe-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let path = scratch.path().join("store.sqlite");
    let image = main.serialize(MAIN_DB)?;
    if image.get(18..20) != Some(&[2, 2]) {
        return Err(Error::Unrecognized);
    }
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    copy.write_all(&image)?;
    drop(copy);
    drop(image);
    let mut copy_wal = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(scratch.path().join("store.sqlite-wal"))?;
    let len = u64::try_from(stat.st_size).map_err(io::Error::other)?;
    if io::copy(&mut wal.take(len), &mut copy_wal)? != len {
        return Ok(None);
    }
    drop(copy_wal);
    let mut probe = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    probe.pragma_update(None, "trusted_schema", false)?;
    validate(&mut probe, true).map(Some)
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

fn validate(probe: &mut Connection, integrity_check: bool) -> Result<()> {
    match validate_snapshot(probe, integrity_check) {
        Err(Error::Sqlite(err))
            if matches!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)
            ) =>
        {
            Err(Error::Unrecognized)
        }
        result => result,
    }
}

fn validate_snapshot(probe: &mut Connection, integrity_check: bool) -> Result<()> {
    let tx = probe.transaction()?;
    let app_id: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if app_id != APPLICATION_ID || version != VERSION {
        return Err(Error::Unrecognized);
    }
    let mut stmt = tx.prepare("SELECT sql FROM main.sqlite_schema WHERE rootpage > 0")?;
    let definitions = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let objects: i64 = tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| r.get(0))?;
    if objects != SCHEMA.len() as i64
        || definitions.len() != SCHEMA.len()
        || SCHEMA
            .iter()
            .any(|sql| !definitions.iter().any(|actual| sql == actual))
    {
        return Err(Error::Unrecognized);
    }
    let format: String = tx.query_row("SELECT format FROM store_identity", [], |row| row.get(0))?;
    if format != STORE_ID {
        return Err(Error::Unrecognized);
    }
    if integrity_check {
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
