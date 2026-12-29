//! Production `af lang worker` remote pool worker daemon CLI.

use std::{
    collections::BTreeSet,
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

use afl_engine::pool::{PoolWorkerConfig, PoolWorkerServer, load_or_init_worker_signing_key};
use clap::Args;
use nix::fcntl::OFlag;
use serde_json::json;
use sha2::{Digest, Sha256};

const LISTENER_LOCK_PREFIX: &str = ".af-listener-";

#[derive(Debug, Args)]
pub(crate) struct WorkerArgs {
    /// Private Unix socket directly under the admitted work directory
    #[arg(long)]
    listen: Option<String>,
    /// Absolute work volume directory holding the worker's `launch.lock` and idempotency store
    #[arg(long)]
    pub(super) work_dir: PathBuf,
    /// Path to the worker's base64 Ed25519 signing key file
    #[arg(long)]
    signing_key: PathBuf,
    /// Create the signing key file with 0600 permissions if it does not yet exist
    #[arg(long)]
    init_key: bool,
    /// Placement labels advertised by this worker (repeatable)
    #[arg(long = "label")]
    labels: Vec<String>,
    /// Maximum concurrent execution lanes admitted by this worker
    #[arg(long, default_value_t = 1)]
    max_lanes: u32,
    /// Repository whose host-admitted handlers the worker serves
    #[arg(long, required_unless_present = "print_identity")]
    pub(super) repository: Option<String>,
    /// Installed AFL pin for provider declarations
    #[arg(long)]
    pub(super) pin: Option<String>,
    /// Print worker_fingerprint and verifying_key as JSON and exit without binding
    #[arg(long)]
    print_identity: bool,
}

pub(crate) fn run(args: &WorkerArgs) -> i32 {
    match run_inner(args) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("error: {message}");
            1
        }
    }
}

fn run_inner(args: &WorkerArgs) -> Result<(), String> {
    if !args.print_identity {
        return super::lifecycle::serve_worker(args);
    }
    let server = make_server(args)?;
    let info = json!({
        "worker_fingerprint": server.worker_fingerprint(),
        "verifying_key": server.verifying_key_base64(),
        "work_dir": server.work_dir(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&info).map_err(|error| error.to_string())?
    );
    Ok(())
}

pub(super) fn make_server<'a>(args: &WorkerArgs) -> Result<PoolWorkerServer<'a>, String> {
    let signing_key = load_or_init_worker_signing_key(&args.signing_key, args.init_key)
        .map_err(|error| error.to_string())?;
    PoolWorkerServer::new(PoolWorkerConfig {
        work_dir: args.work_dir.clone(),
        worker_fingerprint: None,
        placement_labels: args.labels(),
        max_lanes: args.max_lanes,
        available_shm_bytes: None,
        free_disk_bytes_override: None,
        signing_key,
    })
    .map_err(|error| error.to_string())
}

pub(super) fn listen(args: &WorkerArgs, server: &PoolWorkerServer<'_>) -> Result<(), String> {
    let socket = args
        .listen
        .as_deref()
        .and_then(|listen| {
            listen
                .strip_prefix("unix://")
                .or_else(|| listen.strip_prefix("unix:"))
        })
        .map(PathBuf::from)
        .ok_or_else(|| "worker serving requires --listen unix:///path/to/worker.sock".to_owned())?;
    let Some(name) = socket
        .file_name()
        .filter(|_| socket.parent() == Some(server.work_dir()))
    else {
        return Err("worker socket must be directly under the admitted work directory".into());
    };
    let record = listener_record_name(name);
    let directory = server.work_dir();
    let _ownership = lock_listener(&directory.join(format!("{record}.lock"))).map_err(|error| {
        format!(
            "cannot acquire worker listener {}: {error}",
            socket.display()
        )
    })?;
    recover_socket(&socket, directory, &record)
        .map_err(|error| format!("cannot recover worker socket {}: {error}", socket.display()))?;
    let listener = bind_owned_socket(&socket, directory, &record)
        .map_err(|error| format!("cannot bind worker socket {}: {error}", socket.display()))?;
    server.set_ready(true, None);
    server
        .serve_unix(listener, &AtomicBool::new(false))
        .map_err(|error| error.to_string())
}

pub(super) fn listener_record_name(name: &std::ffi::OsStr) -> String {
    format!(
        "{LISTENER_LOCK_PREFIX}{}",
        af_contracts::hex::encode(&Sha256::digest(name.as_encoded_bytes()))
    )
}

fn witness_path(directory: &Path, record: &str, socket: &Metadata) -> PathBuf {
    directory.join(format!("{record}-{:x}.socket", socket.ino()))
}

#[cfg(target_os = "linux")]
fn bind_owned_socket(socket: &Path, directory: &Path, record: &str) -> io::Result<UnixListener> {
    // Validate the public address even though bind uses the private staging path.
    std::os::unix::net::SocketAddr::from_pathname(socket)?;
    let (staging, listener) = stage_socket(directory)?;
    let staged = staging.path().join("socket");
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
    let witness = witness_path(directory, record, &fs::symlink_metadata(&staged)?);
    fs::hard_link(&staged, &witness)?;
    staging.close()?;
    let directory = File::open(directory)?;
    directory.sync_all()?;
    // The witness pins this inode before publication. An interrupted startup may leave an
    // unpaired witness, but it cannot block a fresh inode or justify removing any pathname.
    fs::hard_link(&witness, socket)?;
    directory.sync_all()?;
    Ok(listener)
}

#[cfg(target_os = "linux")]
pub(super) fn stage_socket(directory: &Path) -> io::Result<(tempfile::TempDir, UnixListener)> {
    use std::os::fd::AsRawFd;

    let staging = tempfile::Builder::new()
        .prefix(LISTENER_LOCK_PREFIX)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(directory)?;
    let directory = File::open(staging.path())?;
    // The private staging path need not fit into sun_path.
    let address = format!("/proc/self/fd/{}/socket", directory.as_raw_fd());
    let listener = UnixListener::bind(address)?;
    Ok((staging, listener))
}

#[cfg(not(target_os = "linux"))]
fn bind_owned_socket(socket: &Path, directory: &Path, record: &str) -> io::Result<UnixListener> {
    let listener = UnixListener::bind(socket)?;
    let witness = witness_path(directory, record, &fs::symlink_metadata(socket)?);
    fs::hard_link(socket, witness)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn lock_listener(path: &Path) -> io::Result<File> {
    // Keep this inode across restarts so all starters contend on the same lock.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other(
            "listener lock must be a private regular file",
        ));
    }
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

fn recover_socket(socket: &Path, directory: &Path, record: &str) -> io::Result<()> {
    let current = match fs::symlink_metadata(socket) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let unowned = || io::Error::other("existing path is not the owned worker socket");
    if !current.file_type().is_socket() || current.uid() != nix::unistd::geteuid().as_raw() {
        return Err(unowned());
    }
    let witness = witness_path(directory, record, &current);
    let owned = fs::symlink_metadata(&witness).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            unowned()
        } else {
            error
        }
    })?;
    if !owned.file_type().is_socket()
        || (current.dev(), current.ino()) != (owned.dev(), owned.ino())
    {
        return Err(unowned());
    }
    fs::remove_file(socket)?;
    fs::remove_file(witness)
}

impl WorkerArgs {
    pub(super) fn labels(&self) -> BTreeSet<String> {
        self.labels
            .iter()
            .filter(|label| !label.is_empty())
            .cloned()
            .collect()
    }
}

pub(super) fn check_serving_directory(work_dir: &std::path::Path) -> Result<(), String> {
    if !work_dir.is_absolute() {
        return Err(format!(
            "worker serving work directory '{}' must be an absolute path",
            work_dir.display()
        ));
    }
    let canonical = std::fs::canonicalize(work_dir).map_err(|error| {
        format!(
            "worker serving work directory '{}' cannot be canonicalized: {error}",
            work_dir.display()
        )
    })?;
    if canonical != work_dir {
        return Err(format!(
            "worker serving work directory '{}' is not canonical; use '{}'",
            work_dir.display(),
            canonical.display()
        ));
    }
    let metadata = std::fs::symlink_metadata(work_dir).map_err(|error| {
        format!(
            "worker serving work directory '{}' cannot be inspected: {error}",
            work_dir.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "worker serving work directory '{}' must be a real directory",
            work_dir.display()
        ));
    }
    let euid = nix::unistd::geteuid().as_raw();
    if metadata.uid() != euid {
        return Err(format!(
            "worker serving work directory '{}' is owned by uid {}, expected uid {euid}",
            work_dir.display(),
            metadata.uid()
        ));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(format!(
            "worker serving work directory '{}' has mode {:04o} (group/world accessible); run: chmod 700 '{}'",
            work_dir.display(),
            metadata.mode() & 0o7777,
            work_dir.display()
        ));
    }
    Ok(())
}
