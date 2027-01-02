use super::*;
use std::{cell::Cell, os::unix::fs::symlink, thread};

#[test]
fn only_absent_records_are_pending() {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).unwrap();
    let path = dir.path().join("result");
    let uid = nix::unistd::geteuid().as_raw();
    let read = || artifacts::optional_record(&path, uid, 4);
    assert_eq!(read(), Ok(None));
    publish(dir.path(), "result", b"1234").unwrap();
    assert_eq!(read(), Ok(Some(b"1234".to_vec())));
    assert_eq!(
        artifacts::optional_record(&path, uid.wrapping_add(1), 4),
        Err(BAD_RECORD)
    );
    fs::write(&path, b"12345").unwrap();
    assert_eq!(read(), Err("E_SIZE_LIMIT"));
    fs::write(&path, b"").unwrap();
    assert_eq!(read(), Err(BAD_RECORD));
    fs::write(&path, b"1234").unwrap();
    for mode in [0o600, 0o644, 0o660] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(read(), Err(BAD_RECORD));
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    fs::hard_link(&path, dir.path().join("second")).unwrap();
    assert_eq!(read(), Err(BAD_RECORD));
    fs::remove_file(&path).unwrap();
    symlink("missing", &path).unwrap();
    assert_eq!(read(), Err(BAD_RECORD));
}

fn claims(records: &Path) -> rusqlite::Connection {
    let path = records.join(".claims.sqlite");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(CLAIM_SCHEMA).unwrap();
    db
}

#[test]
fn a_grant_withdrawn_during_reservation_is_rolled_back() {
    let dir = tempfile::tempdir().unwrap();
    // Match the physical service root. SQLite NOFOLLOW also rejects macOS's /var alias.
    let records = dir.path().canonicalize().unwrap();
    let db = claims(&records);
    for refuse_at in [1, 2] {
        let checked = Cell::new(0);
        let result = consume_admission(&records, "job", "challenge", || {
            checked.set(checked.get() + 1);
            if checked.get() == refuse_at {
                Err(DENIED)
            } else {
                Ok(())
            }
        });
        assert_eq!(result, Err(DENIED));
        let spent: i64 = db
            .query_row("SELECT count(*) FROM spent", [], |row| row.get(0))
            .unwrap();
        assert_eq!(spent, 0);
    }
    consume_admission(&records, "job", "challenge", || Ok(())).unwrap();
}

#[test]
fn duplicate_claim_waits_for_the_winner_and_reports_the_spent_grant() {
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().canonicalize().unwrap();
    let records = records.as_path();
    let db = claims(records);
    db.execute_batch("BEGIN IMMEDIATE; INSERT INTO spent VALUES ('job', 'challenge')")
        .unwrap();
    thread::scope(|scope| {
        let (starting, waiting) = std::sync::mpsc::channel();
        let contender = scope.spawn(move || {
            starting.send(()).unwrap();
            consume_admission(records, "job", "challenge", || Ok(()))
        });
        waiting.recv().unwrap();
        thread::sleep(std::time::Duration::from_millis(40));
        db.execute_batch("COMMIT").unwrap();
        assert_eq!(contender.join().unwrap(), Err("E_ADMISSION_USED"));
    });
}
