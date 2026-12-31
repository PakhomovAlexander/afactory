use super::journal_protocol::Request;
use super::path::{Location, OsLockState, SIDECARS, regular};
use super::wal::{self, MAX_DATABASE_BYTES};
use super::{Error, Result, STORE_ID, Store};
use nix::sys::stat::{FileStat, fstat};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, MAIN_DB, OpenFlags, TransactionBehavior};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"AFL\0");
const VERSION: i32 = 38;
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

const CURRENT_DECISION: &str = "CREATE UNIQUE INDEX current_decision ON decisions (run_id, frame_key, step_id) WHERE revoked <> 1";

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
        reserved_cost_microusd INTEGER NOT NULL CHECK (reserved_cost_microusd >= 0 AND
            (reserved_cost_microusd >= cost_microusd OR provider_failure_usage IS NOT NULL)),
        reserved_tokens INTEGER NOT NULL CHECK (reserved_tokens >= 0 AND
            (reserved_tokens >= tokens OR provider_failure_usage IS NOT NULL)),
        launched INTEGER NOT NULL CHECK (launched IN (0, 1)),
        usage_reported INTEGER NOT NULL CHECK (usage_reported IN (0, 1) AND (usage_reported = 0 OR launched = 1)),
        provider_failure_usage TEXT CHECK (provider_failure_usage IS NULL OR
            (launched = 1 AND watch_dispatched IS NULL AND json_valid(provider_failure_usage))),
        watch_started_utc_ms INTEGER CHECK (
            watch_started_utc_ms IS NULL OR (watch_started_utc_ms >= 0 AND launched = 1)
        ),
        watch_dispatched INTEGER CHECK (
            (watch_dispatched IS NULL) = (watch_started_utc_ms IS NULL)
            AND (watch_dispatched IS NULL OR watch_dispatched IN (0, 1))
        ),
        watch_retry_at BLOB CHECK (
            watch_retry_at IS NULL OR (watch_dispatched IS 1 AND watch_result IS NULL)
        ),
        watch_result BLOB CHECK (watch_result IS NULL OR watch_dispatched IS 1),
        watch_cost_microusd INTEGER CHECK (
            watch_cost_microusd IS NULL OR (watch_result IS NOT NULL AND watch_cost_microusd >= 0)
        ),
        watch_tokens INTEGER CHECK (
            (watch_tokens IS NULL) = (watch_cost_microusd IS NULL) AND (watch_tokens IS NULL OR watch_tokens >= 0)
        ),
        remote_target BLOB CHECK (remote_target IS NULL OR length(remote_target) > 0),
        PRIMARY KEY (authority_id, effect_id),
        FOREIGN KEY (authority_id, effect_id) REFERENCES effects
    ) STRICT, WITHOUT ROWID";

const MEMORY_STORE: &str = "CREATE TABLE memory_store (
        kind TEXT NOT NULL CHECK (kind IN ('kv', 'event_log', 'idem_cas', 'idem_log', 'idem_put', 'barrier_epoch', 'contract')),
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

const MONITOR_EPOCHS: &str = "CREATE TABLE monitor_epochs (
        run_id TEXT NOT NULL REFERENCES runs,
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        mode TEXT NOT NULL CHECK (mode IN ('on_diff', 'on_tick')),
        phase TEXT NOT NULL CHECK (phase IN ('phase1_idle', 'phase2_running', 'completed')),
        poll_count INTEGER NOT NULL CHECK (poll_count >= 0),
        diff_epoch INTEGER NOT NULL CHECK (diff_epoch >= 0),
        has_baseline INTEGER NOT NULL CHECK (has_baseline IN (0, 1)),
        last_poll_digest TEXT,
        ev_payload_ref TEXT,
        ev_payload BLOB CHECK (ev_payload IS NULL OR length(ev_payload) > 0),
        anchor_boot_id TEXT,
        anchor_boot_ns INTEGER CHECK (anchor_boot_ns IS NULL OR anchor_boot_ns >= 0),
        anchor_utc_ms INTEGER,
        cursor_utc_ms INTEGER,
        next_poll_boot_id TEXT,
        next_poll_boot_ns INTEGER CHECK (next_poll_boot_ns IS NULL OR next_poll_boot_ns >= 0),
        next_poll_utc_ms INTEGER,
        outcome TEXT CHECK (outcome IS NULL OR outcome IN ('succeeded', 'cancelled', 'escalated')),
        outcome_reason TEXT,
        PRIMARY KEY (run_id, frame_key)
    ) STRICT, WITHOUT ROWID";

const MIGRATIONS: &str = "CREATE TABLE migrations (
        migration_id TEXT PRIMARY KEY CHECK (length(migration_id) > 0),
        source_run_id TEXT NOT NULL REFERENCES runs,
        target_run_id TEXT NOT NULL CHECK (length(target_run_id) > 0 AND target_run_id <> source_run_id),
        old_pin_digest TEXT NOT NULL CHECK (length(old_pin_digest) > 0),
        new_pin_digest TEXT NOT NULL CHECK (length(new_pin_digest) > 0),
        from_step TEXT NOT NULL CHECK (length(from_step) > 0),
        fence_owner_id TEXT NOT NULL CHECK (length(fence_owner_id) > 0),
        fence_epoch INTEGER NOT NULL CHECK (fence_epoch >= 1),
        state TEXT NOT NULL CHECK (state IN ('cutover_pending', 'reconciling', 'committed', 'aborted_unfenced')),
        abort_reason TEXT CHECK ((state = 'aborted_unfenced') = (abort_reason IS NOT NULL)),
        created_at_ms INTEGER NOT NULL,
        updated_at_ms INTEGER NOT NULL,
        committed_at_ms INTEGER CHECK ((state = 'committed') = (committed_at_ms IS NOT NULL))
    ) STRICT, WITHOUT ROWID";

const ACTIVE_MIGRATION_SOURCE: &str = "CREATE UNIQUE INDEX active_migration_source ON migrations (source_run_id) WHERE state IN ('cutover_pending', 'reconciling')";
const COMMITTED_MIGRATION_SOURCE: &str = "CREATE UNIQUE INDEX committed_migration_source ON migrations (source_run_id) WHERE state = 'committed'";
const MIGRATION_TARGET: &str = "CREATE UNIQUE INDEX migration_target ON migrations (target_run_id)";

const PAID_KEY_COW_LINEAGE: &str = "CREATE TABLE paid_key_cow_lineage (
        run_id TEXT PRIMARY KEY REFERENCES runs,
        parent_run_id TEXT NOT NULL REFERENCES runs,
        migration_id TEXT NOT NULL REFERENCES migrations,
        generation INTEGER NOT NULL CHECK (generation >= 1),
        created_at_ms INTEGER NOT NULL
    ) STRICT, WITHOUT ROWID";

const PAID_KEY_COW_OVERLAY: &str = "CREATE TABLE paid_key_cow_overlay (
        run_id TEXT NOT NULL REFERENCES runs,
        authority_id TEXT NOT NULL CHECK (length(authority_id) > 0),
        idem TEXT NOT NULL CHECK (length(idem) > 0),
        effect_id TEXT NOT NULL CHECK (length(effect_id) > 0),
        op_id TEXT NOT NULL CHECK (length(op_id) > 0),
        args_digest TEXT NOT NULL CHECK (length(args_digest) > 0),
        result_digest TEXT NOT NULL CHECK (length(result_digest) > 0),
        cost_microusd INTEGER NOT NULL CHECK (cost_microusd >= 0),
        recorded_at_ms INTEGER NOT NULL,
        PRIMARY KEY (run_id, authority_id, idem)
    ) STRICT, WITHOUT ROWID";

const GRANTS: &str = "CREATE TABLE grants (
        run_id TEXT NOT NULL REFERENCES runs,
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        grant_name TEXT NOT NULL CHECK (length(grant_name) > 0),
        authority_json BLOB NOT NULL CHECK (length(authority_json) > 0),
        scope_jcs BLOB NOT NULL CHECK (length(scope_jcs) > 0),
        targets_json BLOB NOT NULL CHECK (length(targets_json) > 0),
        max_sends INTEGER NOT NULL CHECK (max_sends > 0),
        expires_at_ms INTEGER NOT NULL,
        PRIMARY KEY (run_id, frame_key)
    ) STRICT, WITHOUT ROWID";

const GRANT_LEDGER: &str = "CREATE TABLE grant_ledger (
        authority_instance_id TEXT NOT NULL CHECK (length(authority_instance_id) > 0),
        effect_id TEXT NOT NULL CHECK (length(effect_id) > 0),
        run_id TEXT NOT NULL REFERENCES runs,
        grant_frame_key TEXT NOT NULL CHECK (substr(grant_frame_key, 1, 4) = 'fk1:' AND length(grant_frame_key) > 4),
        call_frame_key TEXT NOT NULL CHECK (substr(call_frame_key, 1, 4) = 'fk1:' AND length(call_frame_key) > 4),
        op_id TEXT NOT NULL CHECK (length(op_id) > 0),
        PRIMARY KEY (authority_instance_id, effect_id),
        FOREIGN KEY (run_id, grant_frame_key) REFERENCES grants
    ) STRICT, WITHOUT ROWID";

const OBLIGATIONS: &str = "CREATE TABLE obligations (
        run_id TEXT NOT NULL REFERENCES runs,
        obligation_name TEXT NOT NULL CHECK (length(obligation_name) > 0),
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        on_mode TEXT NOT NULL CHECK (on_mode IN ('always', 'cancel', 'escalate', 'error')),
        settled INTEGER NOT NULL CHECK (settled IN (0, 1)),
        PRIMARY KEY (run_id, frame_key)
    ) STRICT, WITHOUT ROWID";

const SUSPEND_WAITS: &str = "CREATE TABLE suspend_waits (
        authority_instance_id TEXT NOT NULL CHECK (length(authority_instance_id) > 0),
        effect_id TEXT NOT NULL CHECK (length(effect_id) > 0),
        run_id TEXT NOT NULL REFERENCES runs,
        frame_key TEXT NOT NULL CHECK (substr(frame_key, 1, 4) = 'fk1:' AND length(frame_key) > 4),
        op_id TEXT NOT NULL CHECK (length(op_id) > 0),
        host_wait_token TEXT NOT NULL CHECK (length(host_wait_token) > 0),
        phase TEXT NOT NULL CHECK (phase IN ('initiating', 'suspended', 'completed', 'timed_out')),
        boot_id TEXT NOT NULL CHECK (length(boot_id) > 0),
        deadline_anchor_boot_ms INTEGER NOT NULL CHECK (deadline_anchor_boot_ms >= 0),
        deadline_anchor_utc_hi_ms INTEGER NOT NULL,
        suspend_deadline_boot_ms INTEGER CHECK (suspend_deadline_boot_ms IS NULL OR suspend_deadline_boot_ms >= 0),
        suspend_deadline_utc_hi_ms INTEGER,
        reconcile_active_bound_ms INTEGER NOT NULL CHECK (reconcile_active_bound_ms >= 0),
        reconcile_timeout_ms INTEGER NOT NULL CHECK (reconcile_timeout_ms >= 0),
        reconcile_cancel_grace_ms INTEGER NOT NULL CHECK (reconcile_cancel_grace_ms >= 0),
        initiate_probes INTEGER NOT NULL,
        initiate_reserved_ms INTEGER NOT NULL,
        timeout_probes INTEGER NOT NULL,
        timeout_reserved_ms INTEGER NOT NULL,
        result BLOB CHECK ((phase = 'completed') = (result IS NOT NULL)),
        CHECK ((reconcile_timeout_ms = 0 AND reconcile_active_bound_ms = 0 AND reconcile_cancel_grace_ms = 0)
            OR (reconcile_timeout_ms > 0
                AND reconcile_timeout_ms + reconcile_cancel_grace_ms <= reconcile_active_bound_ms
                AND reconcile_active_bound_ms % (reconcile_timeout_ms + reconcile_cancel_grace_ms) = 0)),
        CHECK (initiate_probes >= 0
            AND initiate_reserved_ms BETWEEN initiate_probes * (1 + reconcile_cancel_grace_ms)
                AND initiate_probes * (reconcile_timeout_ms + reconcile_cancel_grace_ms)),
        CHECK (timeout_probes >= 0
            AND timeout_reserved_ms BETWEEN timeout_probes * (1 + reconcile_cancel_grace_ms)
                AND timeout_probes * (reconcile_timeout_ms + reconcile_cancel_grace_ms)),
        CHECK (CASE WHEN reconcile_timeout_ms = 0 THEN initiate_probes = 0 AND timeout_probes = 0
            ELSE initiate_probes <= reconcile_active_bound_ms / (reconcile_timeout_ms + reconcile_cancel_grace_ms)
                - max(1, timeout_probes) END),
        CHECK (initiate_reserved_ms <= reconcile_active_bound_ms - timeout_reserved_ms),
        PRIMARY KEY (authority_instance_id, effect_id),
        FOREIGN KEY (authority_instance_id, effect_id) REFERENCES effects
    ) STRICT, WITHOUT ROWID";

const DECISION_USE_INDEX: &str =
    "CREATE UNIQUE INDEX decision_use ON decision_uses (run_id, frame_key, step_id, nonce)";
const EFFECT_RECEIPT_INDEX: &str =
    "CREATE UNIQUE INDEX effect_receipt ON decision_uses (authority_id, effect_id)";

pub(super) const SCHEMA: &[&str] = &[
    "CREATE TABLE store_identity (
        format TEXT PRIMARY KEY CHECK (format = 'afl/store@38'),
        revision INTEGER NOT NULL CHECK (revision >= 0)
    ) STRICT, WITHOUT ROWID",
    "CREATE TABLE runs (
        run_id TEXT PRIMARY KEY CHECK (length(run_id) > 0),
        pin_digest TEXT NOT NULL CHECK (length(pin_digest) > 0),
        header BLOB NOT NULL,
        admitted_at_ms INTEGER CHECK (admitted_at_ms >= 0)
    ) STRICT, WITHOUT ROWID",
    "CREATE TABLE run_clocks (
        run_id TEXT PRIMARY KEY REFERENCES runs,
        boot_id TEXT NOT NULL CHECK (length(boot_id) > 0),
        anchor_boot_ms INTEGER NOT NULL CHECK (anchor_boot_ms >= 0),
        anchor_utc_ms INTEGER NOT NULL CHECK (anchor_utc_ms >= 0),
        boot_ms INTEGER NOT NULL CHECK (boot_ms >= anchor_boot_ms),
        utc_upper_ms INTEGER NOT NULL CHECK (utc_upper_ms >= anchor_utc_ms),
        last_raw_utc_ms INTEGER NOT NULL CHECK (last_raw_utc_ms BETWEEN anchor_utc_ms AND utc_upper_ms),
        elapsed_ms INTEGER NOT NULL CHECK (elapsed_ms >= 0)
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
    "CREATE TABLE cluster_journal (
        run_id TEXT PRIMARY KEY REFERENCES runs,
        epoch INTEGER NOT NULL CHECK (epoch > 0),
        settled TEXT,
        applied INTEGER CHECK (applied IN (0, 1)),
        pending TEXT,
        base INTEGER,
        changes TEXT,
        CHECK ((settled IS NULL) = (applied IS NULL)),
        CHECK ((pending IS NULL) = (base IS NULL) AND (pending IS NULL) = (changes IS NULL))
    ) STRICT, WITHOUT ROWID",
    OPERATION_ATTEMPTS,
    DECISIONS,
    CURRENT_DECISION,
    DECISION_USES,
    DECISION_USE_INDEX,
    EFFECT_RECEIPT_INDEX,
    MEMORY_STORE,
    MONITOR_EPOCHS,
    MIGRATIONS,
    ACTIVE_MIGRATION_SOURCE,
    COMMITTED_MIGRATION_SOURCE,
    MIGRATION_TARGET,
    PAID_KEY_COW_LINEAGE,
    PAID_KEY_COW_OVERLAY,
    GRANTS,
    GRANT_LEDGER,
    OBLIGATIONS,
    SUSPEND_WAITS,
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

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) fn create_fixture(parent: &tempfile::TempDir, name: &str) -> Result<Store> {
    create_admitted(&Location::fixture_parent(parent.path(), name)?)
}

pub(super) fn create_admitted(location: &Location) -> Result<Store> {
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
    tx.execute("INSERT INTO store_identity VALUES (?1, 0)", [STORE_ID])?;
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

pub(super) fn open_admitted(location: &Location) -> Result<Store> {
    let identity = location
        .stat("")?
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    check_entries(location, &identity)?;
    #[cfg(target_os = "linux")]
    location.require_writable_main()?;
    let path = location.database_path()?;

    let _layout = validate_admission(location, &path, &identity)?;

    let mut lease = LiveLease::acquire(&identity);
    let conn = live_connection(location, &path, &identity)?;
    lease.mark_ready();
    // Persist publication and SQLite's companion entries before returning.
    sync(&location.directory)?;
    Ok(Store {
        conn: Some(conn),
        location: location.clone(),
        identity,
        lease: Some(lease),
        journal: None,
        staging: None,
        observer: None,
    })
}

pub(super) fn open_readonly(path: &Path) -> Result<Store> {
    open_readonly_admitted(&Location::admit_readonly(path)?)
}

pub(super) fn open_readonly_admitted(location: &Location) -> Result<Store> {
    let identity = location
        .stat("")?
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    check_entries(location, &identity)?;

    let conn = open_validated_readonly_admission(location, &identity)?;
    Ok(Store {
        conn: Some(conn),
        location: location.clone(),
        identity,
        lease: None,
        journal: None,
        staging: None,
        observer: None,
    })
}

/// File identity checks for the journal worker's own SQLite connection.
/// The worker admits journal authority and opens the connection.
pub struct JournalTarget<'a> {
    location: Location,
    identity: FileStat,
    path: &'a Path,
}

impl<'a> JournalTarget<'a> {
    pub fn admit(path: &'a Path, request: &Request<'_>) -> Result<Self> {
        Self::check(Location::admit(path)?, path, request)
    }

    pub(super) fn check(location: Location, path: &'a Path, request: &Request<'_>) -> Result<Self> {
        let identity = location
            .stat("")?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        if (identity.st_dev, identity.st_ino) != (request.device, request.inode) {
            return Err(Error::Invalid("AFL journal Store identity"));
        }
        check_path(&location, path, &identity)?;
        Ok(Self {
            location,
            identity,
            path,
        })
    }

    /// Verify and configure a connection the caller already opened.
    pub fn prepare(&self, conn: &Connection) -> Result<()> {
        conn.pragma_update(None, "trusted_schema", false)?;
        configure_live_connection(conn, &self.location, self.path, &self.identity)?;
        let format: String =
            conn.query_row("SELECT format FROM store_identity", [], |row| row.get(0))?;
        if format != STORE_ID {
            return Err(Error::Unrecognized);
        }
        Ok(())
    }
}

fn live_connection(location: &Location, path: &Path, identity: &FileStat) -> Result<Connection> {
    check_path(location, path, identity)?;
    let conn = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    configure_live_connection(&conn, location, path, identity)?;
    Ok(conn)
}

fn configure_live_connection(
    conn: &Connection,
    location: &Location,
    path: &Path,
    identity: &FileStat,
) -> Result<()> {
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    check_path(location, path, identity)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    if conn.is_readonly(MAIN_DB)? {
        let entry_path = location.entry_path("");
        return Err(Error::NotPrivate(format!(
            "SQLite Store '{}' opened read-only (uid {}, mode {:04o})",
            entry_path.display(),
            identity.st_uid,
            identity.st_mode & 0o7777
        )));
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
    Ok(())
}

fn check_path(location: &Location, path: &Path, identity: &FileStat) -> Result<()> {
    if location.database_path()? != path {
        return Err(Error::Invalid("changed Store directory"));
    }
    check_entries(location, identity)
}

type DatabaseKey = (nix::libc::dev_t, nix::libc::ino_t);

#[derive(Default)]
struct LocalOpenerCounts {
    /// Handles in `[acquire .. close/drop]` (including startup and teardown).
    active: usize,
    /// Handles that have completed `live_connection()` and not yet entered `close()`.
    ready: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalOpenerState {
    None,
    Transitioning,
    Ready,
}

type LocalOpeners = Mutex<LocalOpenerCounts>;

static LIVE_DATABASES: OnceLock<Mutex<HashMap<DatabaseKey, Weak<LocalOpeners>>>> = OnceLock::new();

#[derive(Default)]
struct RetainedFds {
    /// Read-only descriptors for `store.sqlite`, `-shm`, and `-wal` keyed by
    /// `(st_dev, st_ino)`. Retaining every opened descriptor until its inode is unlinked
    /// (`st_nlink == 0`) guarantees that POSIX `close()` never strips SQLite record locks
    /// held by ANY connection in this process — whether created through `Store::open`,
    /// `JournalTarget::prepare`, or an unregistered `rusqlite::Connection` — including
    /// across `fstat`/`check_private`, inode-swap, and malformed-WAL failure paths.
    by_inode: HashMap<DatabaseKey, Vec<Arc<File>>>,
    unidentified: Vec<Arc<File>>,
}

static RETAINED_FDS: OnceLock<Mutex<RetainedFds>> = OnceLock::new();

fn prune_unlinked_fds_locked(retained: &mut RetainedFds, keep: &[DatabaseKey]) {
    retained.by_inode.retain(|&key, files| {
        if keep.contains(&key) {
            return true;
        }
        // Only drop descriptors once the inode has been unlinked (`st_nlink == 0`).
        !files
            .iter()
            .all(|file| fstat(file.as_ref()).is_ok_and(|stat| stat.st_nlink == 0))
    });
}

fn prune_unlinked_shm_readers() {
    let mut retained = RETAINED_FDS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prune_unlinked_fds_locked(&mut retained, &[]);
}

/// Obtain a retained `Arc<File>` for `expected_key`, releasing `RETAINED_FDS` BEFORE
/// returning so callers never nest `RETAINED_FDS` with `LIVE_DATABASES` or `LocalOpeners`.
fn retain_fd(
    location: &Location,
    suffix: &str,
    expected_key: DatabaseKey,
    open_fn: impl FnOnce() -> io::Result<File>,
    allow_unlinked_retry: bool,
    keep_keys: &[DatabaseKey],
) -> Result<Option<(Arc<File>, FileStat)>> {
    let mut retained = RETAINED_FDS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prune_unlinked_fds_locked(&mut retained, keep_keys);

    if !retained.by_inode.contains_key(&expected_key) {
        let file = match open_fn() {
            Ok(file) => Arc::new(file),
            Err(err) if allow_unlinked_retry && err.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let stat = match fstat(file.as_ref()) {
            Ok(stat) => stat,
            Err(err) => {
                // Retain before returning so POSIX close cannot strip in-process locks.
                retained.unidentified.push(file);
                return Err(io::Error::from(err).into());
            }
        };
        let actual_key = (stat.st_dev, stat.st_ino);
        // Retain BEFORE check_private so rejected probes never close a live fd.
        retained
            .by_inode
            .entry(actual_key)
            .or_default()
            .push(Arc::clone(&file));
        if allow_unlinked_retry && stat.st_nlink == 0 {
            return Ok(None);
        }
        check_private(location, suffix, &stat)?;
        if actual_key != expected_key {
            return if allow_unlinked_retry {
                Ok(None)
            } else {
                Err(Error::Invalid("changed Store file"))
            };
        }
        return Ok(Some((file, stat)));
    }

    let file = Arc::clone(&retained.by_inode[&expected_key][0]);
    drop(retained);
    let stat = fstat(file.as_ref()).map_err(io::Error::from)?;
    if allow_unlinked_retry && stat.st_nlink == 0 {
        return Ok(None);
    }
    check_private(location, suffix, &stat)?;
    Ok(Some((file, stat)))
}

/// Read up to the 96-byte WAL-index header from `-shm` strictly `O_RDONLY` without ever
/// dropping a descriptor for a live `-shm` inode.
#[cfg(test)]
pub(super) fn read_shm_header_retained(
    location: &Location,
    expected_shm: &FileStat,
) -> Result<Option<[u8; wal::SHM_HEADER_BYTES]>> {
    let expected_key = (expected_shm.st_dev, expected_shm.st_ino);
    let Some((file, _)) = retain_fd(
        location,
        "-shm",
        expected_key,
        || location.read_shm(),
        true,
        &[expected_key],
    )?
    else {
        return Ok(None);
    };
    read_shm_header_bytes(&file).map_err(Into::into)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadonlyProbe {
    NoShm,
    Shm([u8; wal::SHM_HEADER_BYTES]),
    AbandonedShm,
    Retry,
}

#[cfg(test)]
std::thread_local! {
    static AFTER_LAST_WRITER_CLEANUP_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(super) fn with_after_last_writer_cleanup_hook<T>(
    hook: impl FnMut() + 'static,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            AFTER_LAST_WRITER_CLEANUP_HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }
    AFTER_LAST_WRITER_CLEANUP_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    let _reset = Reset;
    f()
}

#[cfg(test)]
fn run_after_last_writer_cleanup_hook() {
    AFTER_LAST_WRITER_CLEANUP_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
}

pub(super) struct LiveLease {
    openers: Arc<LocalOpeners>,
    ready: bool,
    released: bool,
}

impl LiveLease {
    fn openers_for(identity: &FileStat) -> Arc<LocalOpeners> {
        let mut databases = LIVE_DATABASES
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        databases.retain(|_, openers| openers.strong_count() != 0);
        let entry = databases
            .entry((identity.st_dev, identity.st_ino))
            .or_default();
        entry.upgrade().unwrap_or_else(|| {
            let openers = Arc::new(Mutex::new(LocalOpenerCounts::default()));
            *entry = Arc::downgrade(&openers);
            openers
        })
    }

    fn acquire(identity: &FileStat) -> Self {
        let openers = Self::openers_for(identity);
        openers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active += 1;
        Self {
            openers,
            ready: false,
            released: false,
        }
    }

    fn mark_ready(&mut self) {
        if !self.ready && !self.released {
            self.openers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ready += 1;
            self.ready = true;
        }
    }

    fn local_opener_state(identity: &FileStat) -> LocalOpenerState {
        let databases = LIVE_DATABASES
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(openers) = databases
            .get(&(identity.st_dev, identity.st_ino))
            .and_then(Weak::upgrade)
        else {
            return LocalOpenerState::None;
        };
        drop(databases);
        let counts = openers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if counts.ready > 0 {
            LocalOpenerState::Ready
        } else if counts.active > 0 {
            LocalOpenerState::Transitioning
        } else {
            LocalOpenerState::None
        }
    }

    fn probe_readonly_state(
        location: &Location,
        identity: &FileStat,
        shm_stat: Option<&FileStat>,
    ) -> Result<ReadonlyProbe> {
        let db_key = (identity.st_dev, identity.st_ino);
        let shm_key = shm_stat.map(|s| (s.st_dev, s.st_ino));
        let keep_two = shm_key.map(|sk| [db_key, sk]);
        let keep_one = [db_key];
        let keep: &[DatabaseKey] = match &keep_two {
            Some(keys) => keys,
            None => &keep_one,
        };

        // Retain `store.sqlite` via `openat` on the admitted directory descriptor (zero
        // pathname traversal) and drop `RETAINED_FDS` BEFORE consulting `LocalOpeners` or
        // OS locks so lock-order deadlocks with `LiveLease::close`/`drop` are impossible.
        let Some((main_file, _)) =
            retain_fd(location, "", db_key, || location.read_main(), false, keep)?
        else {
            return Ok(ReadonlyProbe::Retry);
        };

        let Some(expected_shm) = shm_stat else {
            if Self::local_opener_state(identity) != LocalOpenerState::None {
                return Ok(ReadonlyProbe::Retry);
            }
            return match location.probe_os_locks(identity, &main_file, None)? {
                OsLockState::Unlocked => Ok(ReadonlyProbe::NoShm),
                OsLockState::ShmOwned | OsLockState::Transitioning => Ok(ReadonlyProbe::Retry),
            };
        };

        let sk = (expected_shm.st_dev, expected_shm.st_ino);
        let Some((shm_file, _)) =
            retain_fd(location, "-shm", sk, || location.read_shm(), true, keep)?
        else {
            return Ok(ReadonlyProbe::Retry);
        };

        let lock_state = match Self::local_opener_state(identity) {
            LocalOpenerState::Ready => OsLockState::ShmOwned,
            LocalOpenerState::Transitioning => OsLockState::Transitioning,
            LocalOpenerState::None => {
                location.probe_os_locks(identity, &main_file, Some((expected_shm, &shm_file)))?
            }
        };

        match lock_state {
            // Per SQLite's WAL specification, `-shm` is volatile un-fsynced shared memory:
            // when zero live connections hold locks on the Store, any leftover `-shm`
            // (including a valid-but-stale header, truncated file, zeroed header, or torn
            // header left after a crash) is abandoned and SQLite recovers durable `-wal`.
            OsLockState::Unlocked => Ok(ReadonlyProbe::AbandonedShm),
            OsLockState::Transitioning => Ok(ReadonlyProbe::Retry),
            OsLockState::ShmOwned => match read_shm_header_bytes(&shm_file)? {
                None => Ok(ReadonlyProbe::Retry),
                Some(header) => match wal::parse_wal_index_header(&header)? {
                    wal::WalIndexHeader::Published(_) => Ok(ReadonlyProbe::Shm(header)),
                    wal::WalIndexHeader::Incomplete => Ok(ReadonlyProbe::Retry),
                },
            },
        }
    }

    pub(super) fn close(&mut self, conn: Connection, location: &Location, identity: &FileStat) {
        // Transition out of `Ready` before dropping the connection so concurrent read-only
        // opens retry instead of trusting `-shm` during teardown.
        if self.ready {
            let mut counts = self
                .openers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            counts.ready -= 1;
            self.ready = false;
        }
        // A local peer can inherit the first connection's SHM pathname from
        // SQLite. Close every old connection before reopening for cleanup.
        // SQLite still arbitrates the final checkpoint across processes.
        drop(conn);
        let was_last = {
            let mut counts = self
                .openers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            counts.active -= 1;
            self.released = true;
            if counts.active == 0 {
                if let Ok(path) = location.database_path()
                    && check_path(location, &path, identity).is_ok()
                    && let Ok(current) = connect(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                    && current.busy_timeout(Duration::ZERO).is_ok()
                    && current.pragma_update(None, "synchronous", "FULL").is_ok()
                    && check_path(location, &path, identity).is_ok()
                {
                    let _ =
                        current.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0));
                }
                #[cfg(test)]
                run_after_last_writer_cleanup_hook();
                true
            } else {
                false
            }
        };
        // Release `self.openers` BEFORE taking `RETAINED_FDS` to prevent lock-order
        // deadlocks with concurrent `Store::open_readonly`.
        if was_last {
            prune_unlinked_shm_readers();
        }
    }
}

impl Drop for LiveLease {
    fn drop(&mut self) {
        if !self.released {
            let was_last = {
                let mut counts = self
                    .openers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.ready {
                    counts.ready -= 1;
                    self.ready = false;
                }
                counts.active -= 1;
                self.released = true;
                counts.active == 0
            };
            if was_last {
                prune_unlinked_shm_readers();
            }
        }
    }
}

fn read_shm_header_bytes(file: &File) -> io::Result<Option<[u8; wal::SHM_HEADER_BYTES]>> {
    let mut buf = [0u8; wal::SHM_HEADER_BYTES];
    let mut offset = 0usize;
    while offset < buf.len() {
        let read = file.read_at(&mut buf[offset..], offset as u64)?;
        if read == 0 {
            return Ok(None);
        }
        offset += read;
    }
    Ok(Some(buf))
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

fn same_optional_contents(before: Option<&FileStat>, after: Option<&FileStat>) -> bool {
    match (before, after) {
        (Some(before), Some(now)) => same_contents(before, now),
        (None, None) => true,
        _ => false,
    }
}

fn same_optional_inode(before: Option<&FileStat>, after: Option<&FileStat>) -> bool {
    match (before, after) {
        (Some(before), Some(now)) => before.st_dev == now.st_dev && before.st_ino == now.st_ino,
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
std::thread_local! {
    static BEFORE_READONLY_CHECKPOINTED_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(super) fn with_before_readonly_checkpointed_hook<T>(
    hook: impl FnMut() + 'static,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BEFORE_READONLY_CHECKPOINTED_HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }
    BEFORE_READONLY_CHECKPOINTED_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    let _reset = Reset;
    f()
}

#[cfg(test)]
fn run_before_readonly_checkpointed_hook() {
    BEFORE_READONLY_CHECKPOINTED_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
}

fn read_exact_at_file(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<bool> {
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Ok(false);
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(true)
}

fn read_validated_main_bytes_retained(
    location: &Location,
    identity: &FileStat,
    expected_db: &FileStat,
) -> Result<Option<(u32, Vec<u8>)>> {
    #[cfg(test)]
    run_before_readonly_checkpointed_hook();

    let db_key = (identity.st_dev, identity.st_ino);
    let Some((file, stat)) = retain_fd(
        location,
        "",
        db_key,
        || location.read_main(),
        false,
        &[db_key],
    )?
    else {
        return Ok(None);
    };
    if !same_contents(expected_db, &stat) {
        return Ok(None);
    }
    if !(100..=MAX_DATABASE_BYTES).contains(&stat.st_size) {
        return Err(Error::Unrecognized);
    }

    // Validate the 100-byte SQLite header on the exact verified fd BEFORE reading the
    // full database image into memory.
    let mut header = [0u8; 100];
    if !read_exact_at_file(&file, &mut header, 0)? {
        return Ok(None);
    }
    if &header[0..16] != b"SQLite format 3\0" || &header[18..20] != b"\x02\x02" {
        return Err(Error::Unrecognized);
    }
    let raw_page_size = u16::from_be_bytes([header[16], header[17]]);
    let page_size = if raw_page_size == 1 {
        65_536u32
    } else {
        u32::from(raw_page_size)
    };
    if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
        return Err(Error::Unrecognized);
    }
    let user_version = i32::from_be_bytes([header[60], header[61], header[62], header[63]]);
    let app_id = i32::from_be_bytes([header[68], header[69], header[70], header[71]]);
    if app_id != APPLICATION_ID || user_version != VERSION {
        return Err(Error::Unrecognized);
    }
    let db_len = usize::try_from(stat.st_size).map_err(|_| Error::Unrecognized)?;
    if db_len % (page_size as usize) != 0 {
        return Err(Error::Unrecognized);
    }

    let mut db_bytes = vec![0u8; db_len];
    if !read_exact_at_file(&file, &mut db_bytes, 0)? {
        return Ok(None);
    }
    let stat_after = fstat(file.as_ref()).map_err(io::Error::from)?;
    if !same_contents(expected_db, &stat_after) {
        return Ok(None);
    }
    Ok(Some((page_size, db_bytes)))
}

fn open_validated_readonly_admission(
    location: &Location,
    identity: &FileStat,
) -> Result<Connection> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        check_entries(location, identity)?;
        let database = location
            .stat("")?
            .ok_or(Error::Invalid("missing Store file"))?;
        let wal = location.stat("-wal")?;
        let shm = location.stat("-shm")?;
        if !(100..=MAX_DATABASE_BYTES).contains(&database.st_size) {
            return Err(Error::Unrecognized);
        }

        let probe_before = LiveLease::probe_readonly_state(location, identity, shm.as_ref())?;
        let opened = match probe_before {
            ReadonlyProbe::Retry => Ok(None),
            probe => open_validated_readonly_files(
                location,
                identity,
                &database,
                wal.as_ref(),
                probe,
                deadline,
            )
            .map_err(unrecognized_sqlite),
        };
        check_entries(location, identity)?;
        let database_after = location.stat("")?;
        let wal_after = location.stat("-wal")?;
        let shm_after = location.stat("-shm")?;
        let db_stable = database_after
            .as_ref()
            .is_some_and(|now| same_contents(&database, now));
        let wal_stable = same_optional_contents(wal.as_ref(), wal_after.as_ref());
        let shm_stable = same_optional_contents(shm.as_ref(), shm_after.as_ref());
        let probe_after = if db_stable && same_optional_inode(shm.as_ref(), shm_after.as_ref()) {
            LiveLease::probe_readonly_state(location, identity, shm_after.as_ref())?
        } else {
            ReadonlyProbe::Retry
        };

        match (probe_before, opened) {
            (ReadonlyProbe::Shm(hdr_before), Ok(Some(snapshot)))
                if db_stable
                    && probe_after == ReadonlyProbe::Shm(hdr_before)
                    && match (wal.as_ref(), wal_after.as_ref()) {
                        (Some(before), Some(now)) => {
                            before.st_dev == now.st_dev
                                && before.st_ino == now.st_ino
                                && now.st_size >= before.st_size
                        }
                        (None, _) => true,
                        (Some(_), None) => false,
                    } =>
            {
                return Ok(snapshot);
            }
            (ReadonlyProbe::NoShm, Ok(Some(snapshot)))
                if db_stable && wal_stable && shm_stable && probe_after == ReadonlyProbe::NoShm =>
            {
                return Ok(snapshot);
            }
            (ReadonlyProbe::AbandonedShm, Ok(Some(snapshot)))
                if db_stable
                    && wal_stable
                    && shm_stable
                    && probe_after == ReadonlyProbe::AbandonedShm =>
            {
                return Ok(snapshot);
            }
            (_, Ok(_)) => {}
            (_, Err(Error::Sqlite(ref err)))
                if matches!(
                    err.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) => {}
            (probe, Err(err)) if db_stable && wal_stable && shm_stable && probe_after == probe => {
                return Err(err);
            }
            (_, Err(_)) => {}
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Store changed during read-only admission",
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn open_validated_readonly_files(
    location: &Location,
    identity: &FileStat,
    database_stat: &FileStat,
    wal_stat: Option<&FileStat>,
    probe: ReadonlyProbe,
    deadline: Instant,
) -> Result<Option<Connection>> {
    // Read `store.sqlite` directly through an `openat`-pinned, inode-verified, retained
    // `O_RDONLY | O_NOFOLLOW` descriptor: zero pathname traversal (immune to directory
    // swap-and-restore), zero SQLite Unix-VFS sidecar creation/mutation, and zero POSIX
    // lock drops for any same-process SQLite connection.
    let Some((page_size, mut db_bytes)) =
        read_validated_main_bytes_retained(location, identity, database_stat)?
    else {
        return Ok(None);
    };

    let db_key = (identity.st_dev, identity.st_ino);
    match probe {
        ReadonlyProbe::Retry => return Ok(None),
        ReadonlyProbe::Shm(shm_header) => {
            let wal::WalIndexHeader::Published(published) =
                wal::parse_wal_index_header(&shm_header)?
            else {
                return Ok(None);
            };
            if published.mx_frame == 0 {
                wal::validate_published_empty(page_size, &published, db_bytes.len())?;
            } else {
                let Some(wal_stat) = wal_stat.filter(|stat| stat.st_size > 0) else {
                    return Err(Error::Unrecognized);
                };
                let wal_key = (wal_stat.st_dev, wal_stat.st_ino);
                let Some((source_wal, stat)) = retain_fd(
                    location,
                    "-wal",
                    wal_key,
                    || location.read_wal(),
                    true,
                    &[db_key, wal_key],
                )?
                else {
                    return Ok(None);
                };
                if stat.st_size < wal_stat.st_size {
                    return Ok(None);
                }
                wal::validate_and_apply_published(
                    &source_wal,
                    stat.st_size,
                    page_size,
                    &published,
                    deadline,
                    &mut db_bytes,
                )?;
            }
        }
        ReadonlyProbe::NoShm | ReadonlyProbe::AbandonedShm => {
            if let Some(wal_stat) = wal_stat.filter(|stat| stat.st_size > 0) {
                let wal_key = (wal_stat.st_dev, wal_stat.st_ino);
                let Some((source_wal, stat)) = retain_fd(
                    location,
                    "-wal",
                    wal_key,
                    || location.read_wal(),
                    true,
                    &[db_key, wal_key],
                )?
                else {
                    return Ok(None);
                };
                if !same_contents(wal_stat, &stat) {
                    return Ok(None);
                }
                wal::validate_and_apply(
                    &source_wal,
                    stat.st_size,
                    page_size,
                    deadline,
                    &mut db_bytes,
                )?;
            }
        }
    }

    let snapshot = deserialize_validated_readonly_snapshot(db_bytes, deadline)?;
    Ok(Some(snapshot))
}

fn deserialize_validated_readonly_snapshot(
    mut db_bytes: Vec<u8>,
    deadline: Instant,
) -> Result<Connection> {
    if db_bytes.len() < 100
        || db_bytes.len() as i64 > MAX_DATABASE_BYTES
        || &db_bytes[18..20] != b"\x02\x02"
    {
        return Err(Error::Unrecognized);
    }
    // Clear WAL format markers only on the detached in-memory snapshot buffer so SQLite's
    // memdb VFS opens the fully recovered, self-contained image strictly read-only
    // (`SQLITE_DESERIALIZE_READONLY`) with zero write transactions and zero disk scratch.
    db_bytes[18] = 1;
    db_bytes[19] = 1;

    let mut snapshot = Connection::open_in_memory_with_flags(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    snapshot.pragma_update(None, "trusted_schema", false)?;
    snapshot.deserialize_read_exact(MAIN_DB, &db_bytes[..], db_bytes.len(), true)?;
    snapshot.pragma_update(None, "temp_store", "MEMORY")?;
    snapshot.pragma_update(None, "foreign_keys", true)?;
    snapshot.pragma_update(None, "query_only", true)?;
    snapshot.progress_handler(1000, Some(move || Instant::now() >= deadline))?;
    validate_snapshot(&mut snapshot, true)?;
    snapshot.progress_handler(0, None::<fn() -> bool>)?;
    snapshot.busy_timeout(BUSY_TIMEOUT)?;
    Ok(snapshot)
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
    check_private(location, "-wal", &stat)?;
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
    // Earlier store versions are refused fail-closed per ADR-0145.
    if app_id != APPLICATION_ID || version != VERSION {
        return Err(Error::Unrecognized);
    }
    let objects: i64 =
        conn.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| r.get(0))?;
    if objects != SCHEMA.len() as i64 {
        return Err(Error::Unrecognized);
    }
    let mut stmt =
        conn.prepare("SELECT 1 FROM main.sqlite_schema WHERE rootpage > 0 AND sql = ?1")?;
    for sql in SCHEMA.iter().copied() {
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
    Ok(Layout::Current)
}

fn validate_size(conn: &Connection) -> Result<()> {
    let pages: i64 = conn.pragma_query_value(None, "page_count", |row| row.get(0))?;
    let page_size: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
    if pages <= 0 || page_size <= 0 || pages.saturating_mul(page_size) > MAX_DATABASE_BYTES {
        return Err(Error::Unrecognized);
    }
    Ok(())
}

fn validate_integrity(conn: &Connection, _layout: Layout) -> Result<()> {
    validate_size(conn)?;
    let integrity: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if integrity != "ok" || conn.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(Error::Unrecognized);
    }
    if conn
        .prepare(
            "SELECT 1 FROM decision_uses JOIN decisions USING (run_id, frame_key, step_id, nonce)
             WHERE (preimage IS NULL) <> (signed_receipt IS NULL) LIMIT 1",
        )?
        .exists([])?
    {
        return Err(Error::Unrecognized);
    }
    Ok(())
}

fn check_entries(location: &Location, identity: &FileStat) -> Result<()> {
    let stat = location
        .stat("")?
        .ok_or(Error::Invalid("missing Store file"))?;
    check_private(location, "", &stat)?;
    if stat.st_dev != identity.st_dev || stat.st_ino != identity.st_ino {
        return Err(Error::Invalid("changed Store file"));
    }
    for suffix in SIDECARS {
        if let Some(stat) = location.stat(suffix)? {
            check_private(location, suffix, &stat)?;
            if suffix == "-journal" {
                return Err(Error::Unrecognized);
            }
        }
    }
    Ok(())
}

fn check_private(location: &Location, suffix: &str, stat: &FileStat) -> Result<()> {
    if !regular(stat) || stat.st_nlink != 1 {
        return Err(Error::Invalid("SQLite file identity"));
    }
    let euid = nix::unistd::geteuid().as_raw();
    if stat.st_uid != euid || stat.st_mode & 0o7077 != 0 {
        let path = location.entry_path(suffix);
        return Err(Error::NotPrivate(format!(
            "SQLite file '{}' is owned by uid {} (expected {euid}) with mode {:04o} (expected 0600)",
            path.display(),
            stat.st_uid,
            stat.st_mode & 0o7777
        )));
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
    fn admitted_watch_attempts_replay_observation_time_and_definitive_failure() {
        use crate::storage::{
            Allowance, AttemptBudget, ConsumerBinding, EffectKey, EffectRequest, EffectState,
            FrameKey, MonitorPollSchedule, Reservation, RunHeader,
        };

        let fixture = tempfile::tempdir().unwrap();
        let location = Location::fixture_parent(fixture.path(), "store.sqlite").unwrap();
        let mut store = create_admitted(&location).unwrap();
        store
            .record_run(
                "run",
                &RunHeader {
                    pin_digest: "pin".into(),
                    bytes: b"header".to_vec(),
                },
            )
            .unwrap();
        let watch = |id: &str| EffectRequest {
            key: EffectKey {
                authority_instance_id: "fixture".into(),
                effect_id: id.into(),
            },
            run_id: "run".into(),
            frame: FrameKey::new("fk1:issue#poll@0").unwrap(),
            idempotency_key: id.into(),
            consumer: ConsumerBinding {
                op_id: "@af/github@2.fetch_issue@2".into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let ceiling = Allowance {
            cost_microusd: 7,
            tokens: 5,
        };
        let budget = AttemptBudget {
            attempt: ceiling,
            run: Allowance {
                cost_microusd: 14,
                tokens: 10,
            },
        };
        let failed = watch("failed");
        let complete = watch("complete");
        let retry_at = MonitorPollSchedule {
            boot_id: "fixture".into(),
            next_poll_boot_ns: 50_000_000,
            next_poll_utc_ms: 1_050,
        };

        assert_eq!(
            store.reserve_operation(&failed, budget).unwrap(),
            Reservation::Send
        );
        assert!(store.claim_watch_launch(&failed.key, 1_000).unwrap());
        store.note_unknown(&failed.key).unwrap();
        assert!(store.claim_watch_dispatch(&failed.key).unwrap());
        assert!(!store.claim_watch_dispatch(&failed.key).unwrap());
        store.note_unknown(&failed.key).unwrap();
        let failed_usage = Allowance {
            cost_microusd: 4,
            tokens: 2,
        };
        store
            .record_watch_failure(&failed.key, &retry_at, Some(failed_usage))
            .unwrap();
        assert!(matches!(
            store.record_watch_failure(
                &failed.key,
                &retry_at,
                Some(Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                })
            ),
            Err(Error::Conflict("watch attempt failure"))
        ));
        assert!(matches!(
            store.complete_operation(&failed, b"{}".to_vec(), None),
            Err(Error::Conflict("watch attempt already failed"))
        ));

        assert_eq!(
            store.reserve_operation(&complete, budget).unwrap(),
            Reservation::Send
        );
        assert!(store.claim_watch_launch(&complete.key, 1_051).unwrap());
        drop(store);

        let mut reopened = open_admitted(&location).unwrap();
        let failure = reopened.watch_attempt(&failed.key).unwrap();
        assert_eq!(
            (failure.started, failure.retry_at),
            (Some(1_000), Some(retry_at))
        );
        assert!(failure.result.is_none());
        let failed_charge = reopened
            .connection()
            .query_row(
                "SELECT cost_microusd, tokens FROM operation_attempts WHERE effect_id = 'failed'",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap();
        assert_eq!(failed_charge, (4, 2));
        assert!(!reopened.claim_watch_dispatch(&failed.key).unwrap());
        assert!(reopened.claim_watch_dispatch(&complete.key).unwrap());
        let usage = Allowance {
            cost_microusd: 2,
            tokens: 3,
        };
        reopened
            .record_watch_result(&complete.key, b"{}", Some(usage))
            .unwrap();
        drop(reopened);

        let mut reopened = open_admitted(&location).unwrap();
        assert!(!reopened.claim_watch_dispatch(&complete.key).unwrap());
        let saved = reopened.watch_attempt(&complete.key).unwrap();
        assert_eq!((saved.started, saved.retry_at), (Some(1_051), None));
        let receipt = saved.result.unwrap();
        assert_eq!(receipt.bytes, b"{}");
        assert_eq!(receipt.usage, Some(usage));
        reopened
            .complete_operation(&complete, receipt.bytes, receipt.usage)
            .unwrap();
        assert_eq!(
            reopened.reserve_operation(&complete, budget).unwrap(),
            Reservation::Replay(EffectState::Completed(b"{}".to_vec()))
        );
        let charge = reopened
            .connection()
            .query_row(
                "SELECT cost_microusd, tokens FROM operation_attempts WHERE effect_id = 'complete'",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap();
        assert_eq!(charge, (2, 3));
        assert!(!reopened.claim_watch_launch(&complete.key, 2_000).unwrap());
        assert_eq!(
            reopened.watch_attempt(&complete.key).unwrap().started,
            Some(1_051)
        );
    }

    #[test]
    fn failed_watch_replays_original_reservation_and_settles_usage_once() {
        use crate::storage::{
            Allowance, AttemptBudget, ConsumerBinding, EffectKey, EffectRequest, EffectState,
            FrameKey, MonitorPollSchedule, Reservation, RunHeader,
        };

        let allowance = |cost_microusd, tokens| Allowance {
            cost_microusd,
            tokens,
        };
        let budget = AttemptBudget {
            attempt: allowance(7, 5),
            run: allowance(14, 10),
        };
        let retry = MonitorPollSchedule {
            boot_id: "fixture".into(),
            next_poll_boot_ns: 50_000_000,
            next_poll_utc_ms: 1_050,
        };
        let effect = |id: &str| EffectRequest {
            key: EffectKey {
                authority_instance_id: "fixture".into(),
                effect_id: id.into(),
            },
            run_id: "run".into(),
            frame: FrameKey::new("fk1:issue#poll@0").unwrap(),
            idempotency_key: id.into(),
            consumer: ConsumerBinding {
                op_id: "@af/github@2.fetch_issue@2".into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let failed = effect("failed");
        let totals = |store: &Store| -> (i64, i64, i64, i64) {
            store
                .connection()
                .query_row(
                    "SELECT count(*), sum(launched), sum(cost_microusd), sum(tokens)
                     FROM operation_attempts WHERE run_id = 'run'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap()
        };

        for state in [EffectState::Reserved, EffectState::Ambiguous] {
            for usage in [
                None,
                Some(budget.attempt),
                Some(allowance(4, 2)),
                Some(allowance(0, 0)),
                Some(allowance(7, 0)),
                Some(allowance(0, 5)),
            ] {
                let fixture = tempfile::tempdir().unwrap();
                let location = Location::fixture_parent(fixture.path(), "store.sqlite").unwrap();
                let mut store = create_admitted(&location).unwrap();
                store
                    .record_run(
                        "run",
                        &RunHeader {
                            pin_digest: "pin".into(),
                            bytes: b"header".to_vec(),
                        },
                    )
                    .unwrap();
                assert_eq!(
                    store.reserve_operation(&failed, budget).unwrap(),
                    Reservation::Send
                );
                assert!(store.claim_watch_launch(&failed.key, 1_000).unwrap());
                assert!(store.claim_watch_dispatch(&failed.key).unwrap());
                if state == EffectState::Ambiguous {
                    store.note_unknown(&failed.key).unwrap();
                }
                for over_cap in [allowance(8, 0), allowance(0, 6)] {
                    assert!(matches!(
                        store.record_watch_failure(&failed.key, &retry, Some(over_cap)),
                        Err(Error::Conflict("watch attempt failure"))
                    ));
                    assert_eq!(totals(&store), (1, 1, 7, 5));
                    assert!(store.watch_attempt(&failed.key).unwrap().retry_at.is_none());
                    assert_eq!(store.effect(&failed.key).unwrap().unwrap().1, state);
                }
                store
                    .record_watch_failure(&failed.key, &retry, usage)
                    .unwrap();
                let charged = usage.unwrap_or(budget.attempt);
                let expected = (
                    1,
                    1,
                    i64::try_from(charged.cost_microusd).unwrap(),
                    i64::try_from(charged.tokens).unwrap(),
                );
                assert_eq!(totals(&store), expected);
                drop(store);

                for _ in 0..2 {
                    let mut reopened = open_admitted(&location).unwrap();
                    assert_eq!(
                        reopened.reserve_operation(&failed, budget).unwrap(),
                        Reservation::Replay(state.clone())
                    );
                    let saved = reopened.watch_attempt(&failed.key).unwrap();
                    assert_eq!(
                        (saved.started, saved.retry_at.as_ref()),
                        (Some(1_000), Some(&retry))
                    );
                    assert!(saved.result.is_none());
                    assert!(!reopened.claim_watch_launch(&failed.key, 2_000).unwrap());
                    assert!(!reopened.claim_watch_dispatch(&failed.key).unwrap());
                    for attempt in [allowance(6, 5), allowance(7, 4), charged] {
                        if attempt != budget.attempt {
                            assert!(matches!(
                                reopened.reserve_operation(
                                    &failed,
                                    AttemptBudget { attempt, ..budget }
                                ),
                                Err(Error::Conflict("operation attempt"))
                            ));
                        }
                    }
                    assert!(matches!(
                        reopened.record_watch_failure(&failed.key, &retry, usage),
                        Err(Error::Conflict("watch attempt failure"))
                    ));
                    assert_eq!(totals(&reopened), expected);
                }

                let mut reopened = open_admitted(&location).unwrap();
                let next = effect("next");
                let remaining = allowance(14 - charged.cost_microusd, 10 - charged.tokens);
                for attempt in [
                    allowance(remaining.cost_microusd + 1, remaining.tokens),
                    allowance(remaining.cost_microusd, remaining.tokens + 1),
                ] {
                    assert!(matches!(
                        reopened.reserve_operation(&next, AttemptBudget { attempt, ..budget }),
                        Err(Error::Budget)
                    ));
                    assert_eq!(totals(&reopened), expected);
                    assert!(reopened.effect(&next.key).unwrap().is_none());
                }
                assert_eq!(
                    reopened
                        .reserve_operation(
                            &next,
                            AttemptBudget {
                                attempt: remaining,
                                ..budget
                            }
                        )
                        .unwrap(),
                    Reservation::Send
                );
                assert_eq!(totals(&reopened), (2, 1, 14, 10));
                assert!(
                    reopened
                        .claim_watch_launch(&next.key, retry.next_poll_utc_ms)
                        .unwrap()
                );
                assert_eq!(
                    reopened.watch_attempt(&next.key).unwrap().started,
                    Some(retry.next_poll_utc_ms)
                );
                assert_eq!(totals(&reopened), (2, 2, 14, 10));
            }
        }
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
    use crate::storage::{FrameKey, RunHeader};
    use std::{fs, os::unix::fs::PermissionsExt};

    fn stage0_v20(path: &Path, populated: bool) -> Connection {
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

    #[test]
    fn fresh_store_initializes_as_current_and_replays_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current.sqlite");
        let mut store = Store::create(&path).unwrap();
        store
            .record_run(
                "run-1",
                &RunHeader {
                    pin_digest: "pin-1".into(),
                    bytes: b"header".to_vec(),
                },
            )
            .unwrap();
        let fk = FrameKey::new("fk1:step-1").unwrap();
        store.record_checkpoint("run-1", &fk, b"ckpt").unwrap();
        store
            .update_run_clock("run-1", |_, _, _| {
                Ok::<_, Error>((
                    super::super::RunClock {
                        boot_id: "boot-1".into(),
                        anchor_boot_ms: 500,
                        anchor_utc_ms: 9_700,
                        last_raw_utc_ms: 9_999,
                        boot_ms: 800,
                        elapsed_ms: 300,
                        utc_upper_ms: 10_000,
                    },
                    (),
                ))
            })
            .unwrap();
        assert_eq!(store.record_run_utc_upper("run-1", 10_001).unwrap(), 10_001);
        drop(store);

        let mut reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.run("run-1").unwrap().unwrap().bytes, b"header");
        assert_eq!(reopened.checkpoint("run-1", &fk).unwrap().unwrap(), b"ckpt");
        assert_eq!(
            reopened.record_run_utc_upper("run-1", 9_999).unwrap(),
            10_001
        );
        reopened
            .update_run_clock("run-1", |saved, _, _| {
                let saved = saved.unwrap();
                assert_eq!(saved.boot_id, "boot-1");
                assert_eq!(saved.boot_ms, 800);
                assert_eq!(saved.anchor_boot_ms, 500);
                assert_eq!(saved.anchor_utc_ms, 9_700);
                assert_eq!(saved.last_raw_utc_ms, 9_999);
                assert_eq!(saved.elapsed_ms, 300);
                assert_eq!(saved.utc_upper_ms, 10_001);
                Ok::<_, Error>((saved.clone(), ()))
            })
            .unwrap();
        let conn = Connection::open(&path).unwrap();
        let ver: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(ver, VERSION);
        assert_eq!(validate_layout(&conn).unwrap(), Layout::Current);
    }

    #[test]
    fn cluster_journal_schema_validates_current_layout() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in SCHEMA {
            conn.execute(sql, []).unwrap();
        }
        conn.execute("INSERT INTO store_identity VALUES (?1, 0)", [STORE_ID])
            .unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        conn.pragma_update(None, "user_version", VERSION).unwrap();
        assert_eq!(validate_layout(&conn).unwrap(), Layout::Current);
        conn.pragma_update(None, "user_version", 28).unwrap();
        assert!(matches!(validate_layout(&conn), Err(Error::Unrecognized)));
    }

    #[test]
    fn refuses_previous_store_version_without_reopening_it_for_writes() {
        for previous in [27, 28, 29, 30, 31, 32, 33] {
            let fixture = tempfile::tempdir().unwrap();
            let path = fixture.path().join("store.sqlite");
            drop(Store::create(&path).unwrap());
            let connection = Connection::open(&path).unwrap();
            connection
                .pragma_update(None, "user_version", previous)
                .unwrap();
            drop(connection);
            let before = std::fs::read(&path).unwrap();
            assert!(matches!(Store::open(&path), Err(Error::Unrecognized)));
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn refuses_name_keyed_v25_store_without_modifying_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("previous.sqlite");
        let conn = Connection::open(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .unwrap();
        conn.pragma_update(None, "user_version", 25).unwrap();
        conn.execute_batch(
            "CREATE TABLE store_identity (format TEXT PRIMARY KEY CHECK (format = 'afl/store@25'))
                 STRICT, WITHOUT ROWID;
             INSERT INTO store_identity VALUES ('afl/store@25');",
        )
        .unwrap();
        drop(conn);
        let before = fs::read(&path).unwrap();
        assert!(matches!(Store::open(&path), Err(Error::Unrecognized)));
        assert_eq!(before, fs::read(&path).unwrap());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn refuses_earlier_v20_store_without_modifying_bytes() {
        let dir = tempfile::tempdir().unwrap();
        for (label, populated) in [("empty_v20", false), ("populated_v20", true)] {
            let path = dir.path().join(format!("{label}.sqlite"));
            drop(stage0_v20(&path, populated));
            let original = fs::read(&path).unwrap();
            assert!(
                matches!(Store::open(&path), Err(Error::Unrecognized)),
                "{label} must fail closed per ADR-0145"
            );
            assert_eq!(fs::read(&path).unwrap(), original, "{label}");
            assert!(!path.with_extension("sqlite-wal").exists(), "{label}");
            assert!(!path.with_extension("sqlite-shm").exists(), "{label}");
        }
    }
}
