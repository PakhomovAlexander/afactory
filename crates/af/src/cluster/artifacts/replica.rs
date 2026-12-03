use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use af_store::{Cas, CasError};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

use super::{BUFFER, Failure, MAX_BYTES, Object, Result, Topology, input, label, raw_id};
use crate::cluster::{
    etcd::{Client, ReadPin},
    profile::Profile,
};

const LOCK_WAIT: Duration = Duration::from_secs(15);
const LOCK_POLL: Duration = Duration::from_millis(25);

#[derive(Clone, Copy)]
enum LockMode {
    Shared,
    Exclusive,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Placement {
    pub replica: String,
    pub incarnation: String,
    pub host: String,
    pub domain: String,
    pub provider_disk: String,
    pub backing_uuid: String,
    pub guest_device: PathBuf,
}

impl Placement {
    pub fn valid(&self) -> bool {
        [
            &self.replica,
            &self.incarnation,
            &self.host,
            &self.domain,
            &self.backing_uuid,
        ]
        .into_iter()
        .all(|value| label(value))
            && self.guest_device.parent() == Some(Path::new("/dev/disk/by-path"))
            && self.provider_disk.len() <= 128
            && self
                .provider_disk
                .split_once(':')
                .is_some_and(|(pool, volume)| label(pool) && label(volume))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Volume {
    schema: VolumeVersion,
    root: PathBuf,
    signing_key: PathBuf,
}

#[derive(Deserialize)]
enum VolumeVersion {
    #[serde(rename = "af/cluster-artifact-volume@1")]
    V1,
}

#[derive(Debug, Args)]
pub(crate) struct ServeArgs {
    /// Machine-local cluster context fixed by the SSH grant
    #[arg(long)]
    context: String,
    /// Replica label fixed by the SSH grant
    #[arg(long)]
    replica: String,
    /// Absolute local volume configuration fixed by the SSH grant
    #[arg(long)]
    volume: PathBuf,
    /// Operation class fixed by the SSH grant
    #[arg(long)]
    grant: Grant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Grant {
    Read,
    Write,
    Gc,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Probe,
    ProbeGc,
    Store { object: Object },
    Fetch { object: Object, pin: ReadPin },
    Delete { object: Object },
}

pub(crate) fn serve(args: ServeArgs) -> i32 {
    let result = serve_request(args);
    match result {
        Ok(()) => 0,
        Err(Failure::Unauthorized) => 77,
        Err(Failure::IdentityMismatch) => 78,
        Err(Failure::InvalidResponse) => 65,
        Err(Failure::NotAttached | Failure::Unavailable) => 75,
        Err(_) => 1,
    }
}

fn serve_request(args: ServeArgs) -> Result<()> {
    if !args.volume.is_absolute() || !label(&args.replica) {
        return Err(Failure::InvalidInput);
    }
    let profile = Profile::load(&args.context)?;
    let topology = Topology::load(&args.context, &profile)?.ok_or(Failure::NotAttached)?;
    let endpoint = topology
        .replicas
        .get(&args.replica)
        .ok_or(Failure::IdentityMismatch)?;
    let volume: Volume = input(&args.volume, 8192)?;
    let VolumeVersion::V1 = volume.schema;
    let mut stdin = io::stdin().lock();
    let mut frame = Vec::new();
    if stdin
        .by_ref()
        .take(4097)
        .read_until(b'\n', &mut frame)
        .map_err(|_| Failure::InvalidInput)?
        > 4096
        || frame.last() != Some(&b'\n')
    {
        return Err(Failure::InvalidInput);
    }
    let request: Request = serde_json::from_slice(&frame).map_err(|_| Failure::InvalidInput)?;
    let mut stdout = io::stdout().lock();
    let mount = volume.mount(&profile, &endpoint.placement)?;
    match request {
        Request::Probe => {
            serde_json::to_writer(stdout, &endpoint.placement).map_err(|_| Failure::Unavailable)
        }
        Request::ProbeGc if args.grant == Grant::Gc => {
            serde_json::to_writer(stdout, &endpoint.placement).map_err(|_| Failure::Unavailable)
        }
        Request::Store { object } if args.grant == Grant::Write => {
            // A namespace-scoped lock serializes repair and writes with readers and protects a
            // version from concurrent local replacement. Acquire it before checking the catalog.
            let _lock = mount.lock(LockMode::Exclusive)?;
            admit(&profile, &topology, &object, Admission::Upload)?;
            let root = mount.path().join(&object.version);
            mount.check_tree(&root)?;
            clear_interrupted_upload(&root, &object)?;
            let cas = Cas::open(&root).map_err(|_| Failure::Unavailable)?;
            store(&cas, &object, stdin, &mount.path())?;
            mount.check_tree(&root)?;
            admit(&profile, &topology, &object, Admission::Upload)?;
            let signature = endpoint.sign(&object, &volume.signing_key)?;
            if !mount.same_root(&volume.mount(&profile, &endpoint.placement)?)? {
                return Err(Failure::IdentityMismatch);
            }
            serde_json::to_writer(stdout, &signature).map_err(|_| Failure::Unavailable)
        }
        Request::Fetch { object, pin } if args.grant == Grant::Read => {
            let _lock = mount.lock(LockMode::Shared)?;
            admit(&profile, &topology, &object, Admission::Read(&pin))?;
            let root = mount.path().join(&object.version);
            mount.check_tree(&root)?;
            let cas = Cas::open_existing(root).map_err(|_| Failure::InvalidResponse)?;
            let mut file = tempfile::tempfile_in(mount.path()).map_err(|_| Failure::Unavailable)?;
            let mut limited = LimitedWriter {
                writer: &mut file,
                remaining: object.length,
            };
            cas.copy_to_and_verify(&object.content_id, &mut limited)
                .map_err(|_| Failure::InvalidResponse)?;
            if raw_id(&mut file, object.length).map_err(|_| Failure::InvalidResponse)?
                != (object.content_id.clone(), object.length)
                || !mount.same_root(&volume.mount(&profile, &endpoint.placement)?)?
            {
                return Err(Failure::InvalidResponse);
            }
            admit(&profile, &topology, &object, Admission::Read(&pin))?;
            io::copy(&mut file, &mut stdout).map_err(|_| Failure::Unavailable)?;
            stdout.flush().map_err(|_| Failure::Unavailable)
        }
        Request::Delete { object } if args.grant == Grant::Gc => {
            let _lock = mount.lock(LockMode::Exclusive)?;
            admit(&profile, &topology, &object, Admission::Delete)?;
            let root = mount.path().join(&object.version);
            mount.check_tree(&root)?;
            match fs::remove_dir_all(&root) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(Failure::Unavailable);
                }
                _ => {}
            }
            mount.file.sync_all().map_err(|_| Failure::Unavailable)?;
            if root.try_exists().map_err(|_| Failure::Unavailable)?
                || !mount.same_root(&volume.mount(&profile, &endpoint.placement)?)?
            {
                return Err(Failure::IdentityMismatch);
            }
            serde_json::to_writer(stdout, &()).map_err(|_| Failure::Unavailable)
        }
        _ => Err(Failure::Unauthorized),
    }
}

fn clear_interrupted_upload(root: &Path, object: &Object) -> Result<()> {
    // Only the upload holding the volume lock may leave a CAS temporary file. The CAS
    // gives published files hexadecimal names and uses tempfile's .tmp prefix for scratch.
    let hex = object
        .content_id
        .strip_prefix("sha256:")
        .ok_or(Failure::InvalidInput)?;
    let shard = root.join("objects").join(&hex[..2]);
    let entries = match shard.read_dir() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Failure::Unavailable),
        Ok(entries) => entries,
    };
    for entry in entries {
        let entry = entry.map_err(|_| Failure::Unavailable)?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".tmp"))
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            fs::remove_file(entry.path()).map_err(|_| Failure::Unavailable)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Admission<'a> {
    Upload,
    Read(&'a ReadPin),
    Delete,
}

fn admit(
    profile: &Profile,
    topology: &Topology,
    object: &Object,
    admission: Admission<'_>,
) -> Result<()> {
    if !object.matches(profile, &object.version) {
        return Err(Failure::Unauthorized);
    }
    super::require_metadata_credentials(profile)?;
    Client::with(profile, None, |client| {
        if matches!(admission, Admission::Upload) {
            return client.admit_artifact_upload(topology, object);
        }
        let stored = client
            .artifact_record(topology, &object.version)?
            .ok_or(Failure::NotAttached)?;
        if stored.object != *object {
            return Err(Failure::Unauthorized);
        }
        match (admission, stored.state) {
            (Admission::Read(pin), super::State::Committed { .. } | super::State::Retired) => {
                client.check_artifact_pin(&object.version, pin)
            }
            (Admission::Delete, super::State::Deleting | super::State::Deleted) => Ok(()),
            _ => Err(Failure::NotAttached),
        }
    })
}

fn store(cas: &Cas, object: &Object, stdin: impl Read, scratch: &Path) -> Result<()> {
    let mut file = tempfile::tempfile_in(scratch).map_err(|_| Failure::Unavailable)?;
    let length = io::copy(&mut stdin.take(object.length + 1), &mut file)
        .map_err(|_| Failure::Unavailable)?;
    if length != object.length {
        return Err(Failure::InvalidInput);
    }
    use std::io::Seek;
    if raw_id(&mut file, MAX_BYTES)? != (object.content_id.clone(), object.length) {
        return Err(Failure::InvalidInput);
    }
    let mut buffer = vec![0; BUFFER];
    let published = match cas.put_reader_with_expected(&object.content_id, &mut file, &mut buffer) {
        Err(CasError::Corrupt { .. }) => {
            // Only exact authorized replacement bytes reach this point. A crash between unlink
            // and reinstall leaves this version unavailable here, so a later repair retries it.
            cas.remove_unreachable(&object.content_id)
                .map_err(|_| Failure::Unavailable)?;
            file.rewind().map_err(|_| Failure::Unavailable)?;
            cas.put_reader_with_expected(&object.content_id, &mut file, &mut buffer)
                .map_err(|_| Failure::Unavailable)?
        }
        Err(_) => return Err(Failure::Unavailable),
        Ok(identity) => identity,
    };
    if published != (object.content_id.clone(), object.length) {
        return Err(Failure::InvalidResponse);
    }
    publication_barrier(cas, object)
}

fn publication_barrier(cas: &Cas, object: &Object) -> Result<()> {
    if cas
        .stored_len(&object.content_id)
        .map_err(|_| Failure::InvalidResponse)?
        != object.length
    {
        return Err(Failure::InvalidResponse);
    }
    cas.prepare_for_publication(&object.content_id)
        .map_err(|_| Failure::InvalidResponse)?;
    cas.flush().map_err(|_| Failure::Unavailable)
}

pub(super) struct LimitedWriter<'a> {
    pub writer: &'a mut File,
    pub remaining: u64,
}

impl Write for LimitedWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(io::Error::other("artifact exceeded its declared length"));
        }
        let count = self.writer.write(buf)?;
        self.remaining -= count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

struct Mount {
    file: File,
    id: String,
}

impl Mount {
    fn path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }

    fn lock(&self, mode: LockMode) -> Result<File> {
        acquire_lock(&self.path(), mode, LOCK_WAIT)
    }

    #[cfg(target_os = "linux")]
    fn same_root(&self, other: &Self) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let meta = self
            .file
            .metadata()
            .map_err(|_| Failure::IdentityMismatch)?;
        let other_meta = other
            .file
            .metadata()
            .map_err(|_| Failure::IdentityMismatch)?;
        Ok(self.id == other.id && meta.dev() == other_meta.dev() && meta.ino() == other_meta.ino())
    }

    #[cfg(not(target_os = "linux"))]
    fn same_root(&self, other: &Self) -> Result<bool> {
        let _ = (&self.id, &other.id);
        Err(Failure::UnsupportedBuild)
    }

    #[cfg(target_os = "linux")]
    fn check_tree(&self, root: &Path) -> Result<()> {
        let mut budget = 64;
        self.check_entry(root, 0, &mut budget)
    }

    #[cfg(not(target_os = "linux"))]
    fn check_tree(&self, _: &Path) -> Result<()> {
        Err(Failure::UnsupportedBuild)
    }

    #[cfg(target_os = "linux")]
    fn check_entry(&self, path: &Path, depth: u8, budget: &mut usize) -> Result<()> {
        let metadata = match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound && depth == 0 => return Ok(()),
            Err(_) => return Err(Failure::IdentityMismatch),
            Ok(metadata) => metadata,
        };
        *budget = budget.checked_sub(1).ok_or(Failure::BoundsExceeded)?;
        if depth > 3 || !(metadata.is_file() || metadata.is_dir()) {
            return Err(Failure::IdentityMismatch);
        }
        let file = super::open_path(path, true).map_err(|_| Failure::IdentityMismatch)?;
        if mount_id(&file)? != self.id {
            return Err(Failure::IdentityMismatch);
        }
        if metadata.is_dir() {
            for entry in path.read_dir().map_err(|_| Failure::IdentityMismatch)? {
                self.check_entry(
                    &entry.map_err(|_| Failure::IdentityMismatch)?.path(),
                    depth + 1,
                    budget,
                )?;
            }
        }
        Ok(())
    }
}

fn acquire_lock(path: &Path, mode: LockMode, timeout: Duration) -> Result<File> {
    let file = File::open(path).map_err(|_| Failure::Unavailable)?;
    let deadline = Instant::now() + timeout;
    loop {
        let attempt = match mode {
            LockMode::Shared => fs2::FileExt::try_lock_shared(&file),
            LockMode::Exclusive => fs2::FileExt::try_lock_exclusive(&file),
        };
        match attempt {
            Ok(()) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(Failure::Unavailable);
                };
                if remaining.is_zero() {
                    return Err(Failure::Unavailable);
                }
                thread::sleep(remaining.min(LOCK_POLL));
            }
            Err(_) => return Err(Failure::Unavailable),
        }
    }
}

impl Volume {
    #[cfg(not(target_os = "linux"))]
    fn mount(&self, _: &Profile, _: &Placement) -> Result<Mount> {
        let _ = &self.root;
        Err(Failure::UnsupportedBuild)
    }

    #[cfg(target_os = "linux")]
    fn mount(&self, profile: &Profile, placement: &Placement) -> Result<Mount> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        if !self.root.is_absolute() || self.root.canonicalize().ok().as_ref() != Some(&self.root) {
            return Err(Failure::IdentityMismatch);
        }
        let device = placement
            .guest_device
            .metadata()
            .map_err(|_| Failure::IdentityMismatch)?;
        let file = File::open(&self.root).map_err(|_| Failure::IdentityMismatch)?;
        let meta = file.metadata().map_err(|_| Failure::IdentityMismatch)?;
        if !meta.is_dir()
            || !device.file_type().is_block_device()
            || meta.dev() != device.rdev()
            || meta.mode() & 0o077 != 0
        {
            return Err(Failure::IdentityMismatch);
        }
        let id = mount_id(&file)?;
        let mounts =
            fs::read_to_string("/proc/self/mountinfo").map_err(|_| Failure::IdentityMismatch)?;
        if !mounts.lines().any(|line| {
            let (Some(mount), Some(_parent), Some(_device), Some(root), Some(_path), Some(options)) =
                ({
                    let mut parts = line.split_ascii_whitespace();
                    (parts.next(), parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
                })
            else { return false };
            mount == id && root == "/" && options.split(',').any(|option| option == "rw")
        }) {
            return Err(Failure::IdentityMismatch);
        }
        let mount = Mount { file, id };
        let marker_path = mount.path().join("placement.json");
        let file = super::open_path(&marker_path, true).map_err(|_| Failure::IdentityMismatch)?;
        if mount_id(&file)? != mount.id || !file.metadata().is_ok_and(|m| m.is_file()) {
            return Err(Failure::IdentityMismatch);
        }
        let marker: Marker = input(&marker_path, 8192).map_err(|_| Failure::IdentityMismatch)?;
        let MarkerVersion::V1 = marker.schema;
        if marker.cluster != profile.cluster_id
            || marker.generation != profile.generation
            || marker.namespace != profile.namespace
            || marker.placement != *placement
        {
            return Err(Failure::IdentityMismatch);
        }
        Ok(mount)
    }
}

#[cfg(target_os = "linux")]
fn mount_id(file: &File) -> Result<String> {
    use std::os::fd::AsRawFd;
    let fdinfo = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
        .map_err(|_| Failure::IdentityMismatch)?;
    fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:").map(str::trim))
        .map(str::to_owned)
        .ok_or(Failure::IdentityMismatch)
}

#[cfg(target_os = "linux")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    schema: MarkerVersion,
    cluster: String,
    generation: String,
    namespace: String,
    placement: Placement,
}

#[cfg(target_os = "linux")]
#[derive(Deserialize)]
enum MarkerVersion {
    #[serde(rename = "af/cluster-artifact-placement@1")]
    V1,
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_store::canonical::blob_content_id;

    fn object(bytes: &[u8]) -> Object {
        Object {
            cluster: "42".into(),
            generation: "fixture".into(),
            namespace: "project".into(),
            version: "original-version".into(),
            content_id: blob_content_id(bytes),
            length: bytes.len() as u64,
        }
    }

    #[test]
    fn barrier_reopens_cold_refuses_warmed_corruption_and_retries_after_a_lost_reply() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("version");
        let bytes = b"durable bytes";
        let object = object(bytes);

        // Persist the directory entry then lose the process-local pending list before flush.
        let writer = Cas::open(&root).unwrap();
        assert_eq!(writer.put(bytes).unwrap(), object.content_id);
        drop(writer);
        let reopened = Cas::open_existing(&root).unwrap();
        publication_barrier(&reopened, &object).unwrap();

        let hex = object.content_id.strip_prefix("sha256:").unwrap();
        let (shard, filename) = hex.split_at(2);
        let path = root.join("objects").join(shard).join(filename);
        fs::write(&path, b"damaged bytes").unwrap();
        assert_eq!(
            publication_barrier(&reopened, &object),
            Err(Failure::InvalidResponse)
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(
            publication_barrier(&reopened, &object),
            Err(Failure::InvalidResponse)
        );

        // Simulate a lost successful reply followed by an exact retry from a fresh process.
        store(&reopened, &object, bytes.as_slice(), scratch.path()).unwrap();
        drop(reopened);
        let replica = Cas::open_existing(&root).unwrap();
        store(&replica, &object, bytes.as_slice(), scratch.path()).unwrap();
        let downloaded = fs::read(path).unwrap();
        assert_eq!(downloaded, bytes);
        assert_eq!(blob_content_id(&downloaded), object.content_id);
    }

    #[test]
    fn wrong_bytes_and_a_long_upload_never_enter_the_version_cas() {
        let scratch = tempfile::tempdir().unwrap();
        let cas = Cas::open(scratch.path().join("version")).unwrap();
        let object = object(b"expected");
        for bad in [b"corrupted".as_slice(), b"wrong id", b"short"] {
            assert_eq!(
                store(&cas, &object, bad, scratch.path()),
                Err(Failure::InvalidInput)
            );
            assert!(cas.filed_objects().unwrap().is_empty());
        }
    }

    #[test]
    fn replica_refuses_a_foreign_namespace_before_reading_its_catalog() {
        let mut profile: Profile =
            serde_json::from_value(crate::cluster::tests::profile()).unwrap();
        let topology: Topology =
            serde_json::from_value(crate::cluster::artifacts::tests::topology()).unwrap();
        let credential = tempfile::NamedTempFile::new().unwrap();
        profile.tls.ca = credential.path().to_path_buf();
        profile.tls.certificate = credential.path().to_path_buf();
        profile.tls.private_key = credential.path().to_path_buf();
        profile.voters.clear();

        let mut object = object(b"exact bytes with a valid content ID");
        object.cluster = profile.cluster_id.clone();
        object.generation = profile.generation.clone();
        let pin: ReadPin =
            serde_json::from_value(serde_json::json!({"slot": 0, "lease": "1"})).unwrap();

        object.namespace = profile.namespace.clone();
        assert_eq!(
            admit(&profile, &topology, &object, Admission::Read(&pin)),
            Err(Failure::Unavailable)
        );

        object.namespace = "foreign-project".into();
        assert_eq!(
            admit(&profile, &topology, &object, Admission::Read(&pin)),
            Err(Failure::Unauthorized)
        );
    }

    #[test]
    fn replica_lock_allows_concurrent_reads_serializes_writes_and_bounds_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();

        // Concurrent readers acquire shared locks without blocking each other.
        let reader_a = acquire_lock(&path, LockMode::Shared, Duration::from_millis(50)).unwrap();
        let reader_b = acquire_lock(&path, LockMode::Shared, Duration::from_millis(50)).unwrap();

        // A writer blocks while readers hold shared locks and proceeds once they release.
        let writer_path = path.clone();
        let writer = thread::spawn(move || {
            let started = Instant::now();
            let guard = acquire_lock(&writer_path, LockMode::Exclusive, Duration::from_secs(2))
                .expect("writer should acquire after readers release");
            let waited = started.elapsed();
            drop(guard);
            waited
        });
        thread::sleep(Duration::from_millis(60));
        drop(reader_a);
        drop(reader_b);
        let writer_waited = writer.join().unwrap();
        assert!(writer_waited >= Duration::from_millis(40));

        // Multiple concurrent writers and readers serialize cleanly without Failure::Unavailable.
        let mut handles = Vec::new();
        for idx in 0..6 {
            let p = path.clone();
            let mode = if idx % 2 == 0 {
                LockMode::Exclusive
            } else {
                LockMode::Shared
            };
            handles.push(thread::spawn(move || {
                let guard = acquire_lock(&p, mode, Duration::from_secs(5))
                    .expect("concurrent replica operation should not fail with Unavailable");
                thread::sleep(Duration::from_millis(20));
                drop(guard);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        // A lock held past the bounded wait still fails closed with Failure::Unavailable.
        let _held = acquire_lock(&path, LockMode::Exclusive, Duration::from_millis(50)).unwrap();
        assert_eq!(
            acquire_lock(&path, LockMode::Exclusive, Duration::from_millis(60)).err(),
            Some(Failure::Unavailable)
        );
        assert_eq!(
            acquire_lock(&path, LockMode::Shared, Duration::from_millis(60)).err(),
            Some(Failure::Unavailable)
        );
    }
}
