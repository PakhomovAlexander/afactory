use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use afl_engine::{
    approval::RunContext,
    cluster::{
        self, ClusterCoordinator, DepthQuotaConfig, EtcdBackend, HttpEtcdV3Backend, OwnerFence,
        RunRootHeader, SlotLifecycle,
    },
    storage::{
        self, Error as JournalError, JournalTarget, Result as JournalResult, Store,
        journal_protocol,
    },
};
use serde::Deserialize;

use super::{Result, State, digest, host, open_regular, refused};

mod journal_executor;

const SLOT: &str = "root";
const LEASE_SECS: u64 = 30;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configuration {
    profile: PathBuf,
    #[cfg(test)]
    test_endpoint: Option<String>,
}

impl Configuration {
    fn profile(&self) -> Result<crate::cluster::AflEtcdProfile> {
        host::root_file(&self.profile)?;
        let profile = crate::cluster::AflEtcdProfile::load(&self.profile).map_err(refused)?;
        host::root_file(profile.ca())?;
        Ok(profile)
    }

    fn identity(&self) -> Result<String> {
        #[cfg(test)]
        if let Some(endpoint) = &self.test_endpoint {
            return Ok(digest(endpoint.as_bytes()));
        }
        Ok(self.profile()?.identity())
    }

    fn connect(&self, identity: &str) -> Result<HttpEtcdV3Backend> {
        #[cfg(test)]
        if let Some(endpoint) = &self.test_endpoint {
            return HttpEtcdV3Backend::connect(vec![endpoint.clone()], Default::default())
                .map_err(refused);
        }
        let profile = self.profile()?;
        if profile.identity() != identity {
            return Err(refused("AFL etcd profile changed during admission"));
        }
        profile.connect().map_err(refused)
    }
}

fn binding_path(state: &State, run_id: &str) -> Result<PathBuf> {
    state.object("cluster-binding-v1", &digest(run_id.as_bytes()))
}

fn connect_bound(binding: File, host: &host::Host) -> Result<Coordinator> {
    let mut identity = String::new();
    binding
        .take(128)
        .read_to_string(&mut identity)
        .map_err(refused)?;
    let config = host
        .cluster
        .as_ref()
        .ok_or_else(|| refused("AFL run requires its admitted etcd cluster"))?;
    if identity != config.identity()? {
        return Err(refused(
            "AFL run etcd profile differs from its recorded admission",
        ));
    }
    let backend = config.connect(&identity)?;
    let budget = backend.config().mvcc_budget;
    Ok(ClusterCoordinator::new(backend, budget))
}

pub(super) fn bound(state: &State, run_id: &str) -> Result<bool> {
    Ok(open_regular_if_present(binding_path(state, run_id)?)?.is_some())
}

pub(super) fn bind(state: &State, context: &RunContext, host: &host::Host) -> Result<()> {
    if let Some(config) = &host.cluster {
        let identity = config.identity()?;
        let path = binding_path(state, &context.run_id)?;
        match host::write_new(&path, identity.as_bytes()) {
            Ok(()) => {}
            Err(_) if super::read_text(&path).is_ok_and(|recorded| recorded == identity) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

type Coordinator = ClusterCoordinator<HttpEtcdV3Backend>;

struct Ownership {
    coordinator: Mutex<Coordinator>,
    run_id: String,
    fence: OwnerFence,
    revoked: AtomicBool,
}

impl Ownership {
    fn check(&self) -> afl_engine::cluster::Result<()> {
        if self.revoked.load(Ordering::Acquire) {
            return Err(afl_engine::cluster::Error::Invalid(
                "AFL root slot lease is lost",
            ));
        }
        self.coordinator
            .lock()
            .expect("AFL cluster coordinator")
            .check_slot_fence(&self.run_id, SLOT, &self.fence)
    }
}

pub(super) struct Slot {
    ownership: Arc<Ownership>,
    heartbeat: Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>,
    lease: u64,
}

impl Slot {
    pub(super) fn open(
        state: &State,
        store: &mut Store,
        context: &RunContext,
        host: &host::Host,
    ) -> Result<Option<Self>> {
        let binding = match open_regular_if_present(binding_path(state, &context.run_id)?)? {
            Some(file) => file,
            None => return Ok(None),
        };
        let mut coordinator = connect_bound(binding, host)?;
        coordinator.maybe_compact_mvcc().map_err(refused)?;
        coordinator
            .init_depth_quotas(&DepthQuotaConfig::default())
            .map_err(refused)?;
        let header = RunRootHeader::new(&context.run_id, 0, None, &context.pin_digest, 1)
            .map_err(refused)?;
        coordinator.register_run(&header).map_err(refused)?;
        if super::terminal(store, context)?.is_some()
            && coordinator
                .read_slot(&context.run_id, SLOT)
                .is_ok_and(|(slot, _)| slot.state == SlotLifecycle::Completed)
        {
            return Ok(None);
        }

        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(refused)?;
        let owner = format!("afl-{}", af_contracts::hex::encode(&nonce));
        let lease = coordinator
            .backend_mut()
            .grant_lease(LEASE_SECS)
            .map_err(refused)?;
        let fence = match coordinator.acquire_slot(&context.run_id, SLOT, owner, 0, Some(lease)) {
            Ok(fence) => fence,
            Err(error) => {
                let _ = coordinator.backend_mut().revoke_lease(lease);
                return Err(refused(error));
            }
        };
        let ownership = Arc::new(Ownership {
            coordinator: Mutex::new(coordinator),
            run_id: context.run_id.clone(),
            fence,
            revoked: AtomicBool::new(false),
        });
        let mut slot = Self {
            ownership,
            heartbeat: None,
            lease,
        };
        let (stop, wait) = mpsc::channel();
        let owner = Arc::clone(&slot.ownership);
        let heartbeat = thread::Builder::new()
            .name("afl-cluster-lease".into())
            .spawn(move || {
                while wait.recv_timeout(Duration::from_secs(LEASE_SECS / 3))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let result = owner
                        .coordinator
                        .lock()
                        .expect("AFL cluster coordinator")
                        .backend_mut()
                        .keepalive_lease(lease);
                    if result.is_err() {
                        owner.revoked.store(true, Ordering::Release);
                        break;
                    }
                }
            })
            .map_err(refused)?;
        slot.heartbeat = Some((stop, heartbeat));
        let owner = Arc::clone(&slot.ownership);
        let head = owner
            .coordinator
            .lock()
            .expect("AFL cluster coordinator")
            .root_journal_head(&context.run_id)
            .map_err(refused)?;
        let executable = std::env::current_exe().map_err(refused)?;
        store
            .fence_journal_with_worker(
                &context.run_id,
                owner.fence.clone(),
                head.as_deref(),
                move |token| {
                    if owner.revoked.load(Ordering::Acquire) {
                        return Err(afl_engine::storage::Error::JournalFence);
                    }
                    let publication = owner
                        .coordinator
                        .lock()
                        .expect("AFL cluster coordinator")
                        .prepare_root_journal(&owner.run_id, &owner.fence, token)
                        .map_err(|_| afl_engine::storage::Error::JournalFence)?;
                    #[cfg(test)]
                    pause_fixture("journal-authorized");
                    owner
                        .coordinator
                        .lock()
                        .expect("AFL cluster coordinator")
                        .publish_root_journal(publication)
                        .map_err(|_| afl_engine::storage::Error::JournalFence)?;
                    #[cfg(test)]
                    pause_fixture("journal-published");
                    Ok(())
                },
                move |path| journal_worker_command(&executable, path),
            )
            .map_err(refused)?;
        Ok(Some(slot))
    }

    pub(super) fn run_id(&self) -> &str {
        &self.ownership.run_id
    }

    pub(super) fn check(&self) -> afl_engine::reducer::Result<()> {
        self.ownership
            .check()
            .map_err(|_| afl_engine::reducer::Error::Deadline)
    }

    pub(super) fn complete(&self) -> Result<()> {
        let run = &self.ownership.run_id;
        self.ownership
            .coordinator
            .lock()
            .expect("AFL cluster coordinator")
            .release_owned_root_slot(run, SLOT, &self.ownership.fence, &format!("{run}-complete"))
            .map_err(refused)
    }
}

#[cfg(test)]
pub(super) fn pause_fixture(point: &str) {
    if std::env::var("AF_TEST_AFL_PAUSE_CLUSTER").as_deref() == Ok(point) {
        nix::sys::signal::raise(nix::sys::signal::Signal::SIGSTOP).expect("pause AFL fixture");
    }
}

fn journal_worker_command(executable: &Path, path: &Path) -> Command {
    let mut command = Command::new(executable);
    #[cfg(not(test))]
    command.env_clear().arg("--afl-journal-worker").arg(path);
    #[cfg(test)]
    command
        .args([
            "--nocapture",
            "--format",
            "terse",
            "--exact",
            "lang::lifecycle::tests::journal_worker_process",
        ])
        .env("AF_TEST_AFL_JOURNAL_PATH", path)
        .env(
            "AF_TEST_AFL_JOURNAL_OWNER_PID",
            std::process::id().to_string(),
        );
    command
}

pub(crate) fn journal_worker_main(path: &Path) -> io::Result<()> {
    use std::io::Write as _;

    let mut input = Vec::new();
    io::stdin().read_to_end(&mut input)?;
    let state = State(
        path.parent()
            .filter(|_| path.file_name().is_some_and(|name| name == "runs.sqlite"))
            .ok_or_else(|| io::Error::other("AFL journal worker requires the run Store"))?
            .to_path_buf(),
    );
    let request: journal_protocol::Request<'_> =
        serde_json::from_slice(&input).map_err(io::Error::other)?;
    let result = host::Host::load()
        .map_err(|error| JournalError::from(io::Error::other(error.message)))
        .and_then(|host| execute_journal_request(path, &state, request, &host));
    use journal_protocol::Reply;
    let reply = match result {
        Ok(revision) => Reply::Committed(revision),
        Err(JournalError::JournalFence) => Reply::Fence,
        Err(JournalError::JournalConflict) => Reply::Conflict,
        Err(error) => Reply::Failed(error.to_string()),
    };
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &reply)?;
    stdout.write_all(b"\n")
}

fn execute_journal_request(
    path: &Path,
    state: &State,
    request: journal_protocol::Request<'_>,
    host: &host::Host,
) -> JournalResult<Option<i64>> {
    let coordinator = (|| {
        let binding = open_regular(&binding_path(state, request.run_id)?)?;
        connect_bound(binding, host)
    })()
    .map_err(|error: super::Failure| io::Error::other(error.message))?;
    let target = JournalTarget::admit(path, &request)?;
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut connection = rusqlite::Connection::open_with_flags(path, flags)?;
    target.prepare(&connection)?;
    journal_executor::execute_authorized(&mut connection, request, &coordinator, pause_writer)
}

fn pause_writer(_point: &str) {
    #[cfg(test)]
    if std::env::var("AF_TEST_AFL_PAUSE_CLUSTER").as_deref() == Ok(_point) {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::getppid;
        let parent = getppid();
        let expected: i32 = std::env::var("AF_TEST_AFL_JOURNAL_OWNER_PID")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(parent.as_raw(), expected, "journal fixture owner exited");
        kill(parent, Signal::SIGSTOP).expect("pause owner after SQLite writer acquisition");
        if let Some(hold) = std::env::var_os("AF_TEST_AFL_JOURNAL_HOLD") {
            let hold = PathBuf::from(hold);
            std::fs::write(&hold, b"writer acquired").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while hold.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "journal fixture release"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some((stop, heartbeat)) = self.heartbeat.take() {
            let _ = stop.send(());
            let _ = heartbeat.join();
        }
        self.ownership.revoked.store(true, Ordering::Release);
        let _ = self
            .ownership
            .coordinator
            .lock()
            .expect("AFL cluster coordinator")
            .backend_mut()
            .revoke_lease(self.lease);
    }
}

fn open_regular_if_present(path: PathBuf) -> Result<Option<File>> {
    match path.symlink_metadata() {
        Ok(_) => open_regular(&path).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(refused(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afl_engine::cluster::InMemoryEtcd;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn journal_worker_refuses_a_matching_publication_from_another_cluster() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let state = State(dir.path().canonicalize().unwrap());
        let path = state.0.join("runs.sqlite");
        let run_id = "run";
        let pin = digest(b"pin");
        let conn = rusqlite::Connection::open(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE store_identity (format TEXT, revision INTEGER);
             CREATE TABLE cluster_journal (run_id TEXT PRIMARY KEY, epoch INTEGER,
                pending TEXT, base INTEGER, changes TEXT, settled TEXT, applied INTEGER);
             CREATE TABLE checkpoints (run_id TEXT, frame_key TEXT, checkpoint BLOB);",
        )
        .unwrap();
        let base = 1;
        conn.execute(
            "INSERT INTO store_identity VALUES (?1, ?2)",
            rusqlite::params![storage::STORE_ID, base],
        )
        .unwrap();
        let changes = "INSERT INTO checkpoints VALUES ('run', 'fk1:committed', X'01');\n";
        let token = journal_protocol::identity(run_id, 1, base, changes);
        conn.execute(
            "INSERT INTO cluster_journal (run_id, epoch, pending, base, changes)
             VALUES (?1, 1, ?2, ?3, ?4)",
            rusqlite::params![run_id, token, base, changes],
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        let metadata = nix::sys::stat::stat(path.as_path()).unwrap();

        let mut other = ClusterCoordinator::new(InMemoryEtcd::default(), Default::default());
        other.init_depth_quotas(&Default::default()).unwrap();
        other
            .register_run(&RunRootHeader::new(run_id, 0, None, pin, 1).unwrap())
            .unwrap();
        let lease = other.backend_mut().grant_lease(30).unwrap();
        other
            .acquire_slot(run_id, SLOT, "owner", 0, Some(lease))
            .unwrap();
        other.backend_mut().revoke_lease(lease).unwrap();
        let lease = other.backend_mut().grant_lease(30).unwrap();
        let fence = other
            .acquire_slot(run_id, SLOT, "successor", 0, Some(lease))
            .unwrap();
        assert_eq!(fence.owner_epoch, 2);
        assert_eq!(
            other.root_journal_for_owner(run_id, &fence, false).unwrap(),
            None
        );

        let admitted = "http://127.0.0.1:12345";
        let other_host: host::Host = toml::from_str(
            "[cluster]\nprofile = '/unused'\ntest_endpoint = 'http://127.0.0.1:12346'\n",
        )
        .unwrap();
        host::write_new(
            &binding_path(&state, run_id).unwrap(),
            digest(admitted.as_bytes()).as_bytes(),
        )
        .unwrap();
        let refuse = |action| {
            let error = execute_journal_request(
                &path,
                &state,
                journal_protocol::Request {
                    device: metadata.st_dev,
                    inode: metadata.st_ino,
                    run_id,
                    fence: fence.clone(),
                    action,
                },
                &other_host,
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("profile differs from its recorded admission")
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
            let conn = rusqlite::Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let unchanged: bool = conn
                .query_row(
                    "SELECT epoch = 1 AND pending = ?2 AND base = ?3 AND changes = ?4
                     AND settled IS NULL AND applied IS NULL
                     FROM cluster_journal WHERE run_id = ?1",
                    rusqlite::params![run_id, token, base, changes],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(unchanged);
            assert_eq!(journal_protocol::revision(&conn).unwrap(), base);
            let checkpoints: i64 = conn
                .query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0))
                .unwrap();
            assert_eq!(checkpoints, 0);
        };
        use journal_protocol::Action;
        refuse(Action::Open { published: None });

        let staged = journal_protocol::identity(run_id, 2, base, changes);
        refuse(Action::Stage {
            token: &staged,
            base,
            changes: changes.into(),
        });

        let publication = other.prepare_root_journal(run_id, &fence, &token).unwrap();
        other.publish_root_journal(publication).unwrap();
        assert_eq!(
            other
                .root_journal_for_owner(run_id, &fence, true)
                .unwrap()
                .as_deref(),
            Some(token.as_str())
        );
        refuse(Action::Project { token: &token });
    }
}
