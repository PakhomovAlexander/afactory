use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nix::fcntl::{Flock, FlockArg};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::context::Binding;
use super::transport::MAX_REPLY_BYTES;

pub(crate) const STAGING: &str = ".staging";
const ROOTS: &str = ".af-fleet-cache-roots.v1";
const SCHEMA: &str = "af/fleet-cache@2";
pub(crate) const MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cached<T> {
    schema: String,
    visibility: Visibility,
    binding_id: String,
    pub source: String,
    pub subject: String,
    pub observed_unix_ms: u64,
    pub data: T,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Visibility {
    Infrastructure,
}

#[derive(Clone)]
pub(super) struct Cache {
    root: PathBuf,
    binding_id: String,
    scope: String,
    writes: Arc<Mutex<()>>,
}

impl Cache {
    pub(super) fn new(alias: &str, binding: &Binding) -> Option<Self> {
        let bytes = serde_json::to_vec(&(alias, binding)).ok()?;
        Some(Self {
            root: crate::config::state_home()
                .ok()?
                .join("af/fleet-cache")
                .join(alias),
            binding_id: af_telemetry::trace::sha256_digest(&bytes),
            scope: binding.descriptor.scope.clone(),
            writes: Arc::default(),
        })
    }

    pub(super) fn remember<T: Serialize>(
        &self,
        subject: &'static str,
        now: u64,
        data: &T,
        deadline: Instant,
    ) {
        if Instant::now() >= deadline {
            return;
        }
        let cached = Cached {
            schema: SCHEMA.into(),
            visibility: Visibility::Infrastructure,
            binding_id: self.binding_id.clone(),
            source: self.scope.clone(),
            subject: subject.into(),
            observed_unix_ms: now,
            data,
        };
        let Ok(mut encoded) = serde_json::to_vec(&cached) else {
            return;
        };
        encoded.push(b'\n');
        if encoded.len() > MAX_REPLY_BYTES * 2 {
            return;
        }
        let cache = self.clone();
        before_deadline(deadline, move || {
            // Serialize this command's writes so they do not contend for the account
            // admission lock. Recall does not use this mutex.
            if let Ok(_write) = cache.writes.lock()
                && Instant::now() < deadline
            {
                cache.save(subject, now, &encoded, deadline);
            }
        });
    }

    fn save(&self, subject: &str, now: u64, encoded: &[u8], deadline: Instant) {
        let save = || -> Result<(), String> {
            let roots = crate::storage::Roots::current()?;
            let policy = crate::storage::policy()?;
            // Keep both exclusions through publication or cleanup. The producer lock
            // is separate so a Task cannot block a diskless origin reader.
            let admission =
                crate::storage::lock_account_admission(FlockArg::LockExclusiveNonblock)?;
            let producers = lock_storage_producers(&admission, FlockArg::LockExclusiveNonblock)
                .map_err(|e| e.to_string())?;
            let cache_root = &roots.fleet_cache;
            register_root(&admission, &producers, cache_root).map_err(|e| e.to_string())?;
            for root in registered_roots(Some(&admission), cache_root).map_err(|e| e.to_string())? {
                recover_stage(&root).map_err(|e| e.to_string())?;
            }
            af_store::local_fs::create_private_dir_all(cache_root).map_err(|e| e.to_string())?;
            let held = lock_root(cache_root).map_err(|e| e.to_string())?;
            let staging = cache_root.join(STAGING);
            match self.open_directory(&held) {
                Ok(directory) => {
                    if let Ok(_exclusive) = Flock::lock(directory, FlockArg::LockExclusiveNonblock)
                    {
                        for subject in ["pools", "allocations"] {
                            let path = self.root.join(format!("{subject}.json"));
                            if read_record::<serde::de::IgnoredAny>(&path)
                                .is_some_and(|record| expired(record.observed_unix_ms, now))
                            {
                                let _ = fs::remove_file(path);
                            }
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            let state_home = cache_root
                .parent()
                .and_then(Path::parent)
                .expect("state home");
            #[cfg(debug_assertions)]
            pause_at("AF_TEST_FLEET_CACHE_PAUSE_BEFORE_INVENTORY");
            let used = crate::storage::observation_storage_used(state_home)?;
            let available = policy.max_bytes.saturating_sub(used);
            if available == 0 || Instant::now() >= deadline {
                return Ok(());
            }
            let len = encoded.len() as u64;
            af_store::local_fs::create_private_dir_all(&staging).map_err(|e| e.to_string())?;
            let publish = || -> Result<(), String> {
                let directory = af_sandbox::open_beneath(&*held, Path::new(STAGING))
                    .map_err(|e| e.to_string())?;
                let reserved = allocation_bound(&directory, len).map_err(|e| e.to_string())?;
                if reserved > available {
                    return Ok(());
                }
                #[cfg(debug_assertions)]
                pause_at("AF_TEST_FLEET_CACHE_PAUSE_BEFORE_ALLOCATE");
                if Instant::now() >= deadline {
                    return Ok(());
                }
                let staged =
                    tempfile::NamedTempFile::new_in(&staging).map_err(|e| e.to_string())?;
                // The old record remains named throughout, and the staged file itself is
                // inventoried if the writer dies.
                write_stage(staged.as_file(), encoded, reserved).map_err(|e| e.to_string())?;
                #[cfg(debug_assertions)]
                pause_at("AF_TEST_FLEET_CACHE_PAUSE");

                af_store::local_fs::create_private_dir_all(&self.root)
                    .map_err(|e| e.to_string())?;
                let directory = self.open_directory(&held).map_err(|e| e.to_string())?;
                // A reader may open the old record during staging. Publish only after
                // its descriptor has closed, so unlinked bytes remain accounted for.
                let _exclusive = Flock::lock(directory, FlockArg::LockExclusiveNonblock)
                    .map_err(|(_, error)| error.to_string())?;
                if Instant::now() >= deadline {
                    return Ok(());
                }
                staged
                    .persist(self.root.join(format!("{subject}.json")))
                    .map_err(|e| e.error.to_string())?;
                Ok(())
            };
            let result = publish();
            let _ = fs::remove_dir(staging);
            result
        };
        // A failed local cache write does not erase a live observation.
        let _ = save();
    }

    pub(super) fn last<T: DeserializeOwned + Send + 'static>(
        &self,
        subject: &'static str,
        now: u64,
        deadline: Instant,
    ) -> Option<Cached<T>> {
        let cache = self.clone();
        before_deadline(deadline, move || cache.recall(subject, now)).flatten()
    }

    fn recall<T: DeserializeOwned>(&self, subject: &str, now: u64) -> Option<Cached<T>> {
        let cache_root = self.root.parent()?;
        let directory = open_root(cache_root).ok()?;
        let path = self.root.join(format!("{subject}.json"));
        let record: Cached<T> = {
            let alias = self.open_directory(&directory).ok()?;
            let _reading = Flock::lock(alias, FlockArg::LockShared).ok()?;
            read_record(&path)?
        };
        if now.checked_sub(record.observed_unix_ms)? > MAX_AGE_MS {
            // An atomic refresh may have replaced the first read. Recheck under the
            // same lock as writers and the storage sweep before removing the file.
            if let Ok(held) = lock_root(cache_root)
                && let Ok(alias) = self.open_directory(&held)
                && let Ok(_exclusive) = Flock::lock(alias, FlockArg::LockExclusiveNonblock)
                && read_record::<serde::de::IgnoredAny>(&path)
                    .is_some_and(|current| expired(current.observed_unix_ms, now))
            {
                let _ = fs::remove_file(path);
            }
            return None;
        }
        (record.schema == SCHEMA
            && record.binding_id == self.binding_id
            && record.source == self.scope
            && record.subject == subject)
            .then_some(record)
    }
    fn open_directory(&self, root: &OwnedFd) -> io::Result<OwnedFd> {
        let name = self
            .root
            .file_name()
            .ok_or_else(|| io::Error::other("missing cache alias"))?;
        af_sandbox::open_beneath(root, Path::new(name))
    }
}

fn before_deadline<T: Send + 'static>(
    deadline: Instant,
    operation: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if Instant::now() >= deadline {
        return None;
    }
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    // Filesystem calls may block past the deadline. The CLI can exit without joining
    // this thread, leaving any accounted stage to the existing recovery path.
    std::thread::Builder::new()
        .spawn(move || {
            if Instant::now() < deadline {
                let _ = send.send(operation());
            }
        })
        .ok()?;
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
}

fn read_record<T: DeserializeOwned>(path: &Path) -> Option<Cached<T>> {
    let bytes = af_store::local_fs::read_bounded(path, (MAX_REPLY_BYTES * 2) as u64).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn expired(at: u64, now: u64) -> bool {
    now.saturating_sub(at) > MAX_AGE_MS
}

pub(crate) fn open_root(root: &Path) -> io::Result<OwnedFd> {
    let state_home = root
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("missing cache state home"))?;
    let anchor = af_sandbox::open_anchor(state_home)?;
    af_sandbox::open_beneath(&anchor, Path::new("af/fleet-cache"))
}

pub(crate) fn lock_root(root: &Path) -> io::Result<Flock<OwnedFd>> {
    Flock::lock(open_root(root)?, FlockArg::LockExclusiveNonblock)
        .map_err(|(_, error)| error.into())
}

fn open_registry(account: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    let directory = af_sandbox::open_beneath(account, Path::new(name))?;
    let stat = nix::sys::stat::fstat(&directory)?;
    if stat.st_uid != nix::unistd::geteuid().as_raw() || stat.st_mode & 0o077 != 0 {
        return Err(io::Error::other("fleet cache registry is not private"));
    }
    Ok(directory)
}

fn root_key(root: &Path) -> String {
    af_telemetry::trace::sha256_digest(root.as_os_str().as_bytes()).replace(':', "-")
}

fn ensure_registry(account: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::{FchmodatFlags, Mode, SFlag, fchmodat, fstat, fstatat, mkdirat};

    match mkdirat(account, name, Mode::S_IRWXU) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(error) => return Err(error.into()),
    }
    // A restrictive umask can remove even the read bit needed to open the directory.
    let entry = fstatat(account, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    let mode = Mode::from_bits_truncate(entry.st_mode);
    if mode.contains(Mode::S_IRWXU) {
        return open_registry(account, name);
    }
    let home = fstat(account)?;
    let uid = nix::unistd::geteuid().as_raw();
    if SFlag::from_bits_truncate(entry.st_mode) != SFlag::S_IFDIR
        || entry.st_uid != uid
        || entry.st_mode & 0o077 != 0
        || home.st_uid != uid
        || home.st_mode & 0o022 != 0
    {
        return Err(io::Error::other("fleet cache registry is not private"));
    }
    // The owned parent excludes other users from replacing this name during repair.
    // Concurrent producers repair in place, keeping the inode used for flock.
    fchmodat(account, name, Mode::S_IRWXU, FchmodatFlags::NoFollowSymlink)?;
    let directory = open_registry(account, name)?;
    let opened = fstat(&directory)?;
    if (opened.st_dev, opened.st_ino) != (entry.st_dev, entry.st_ino) {
        return Err(io::Error::other(
            "fleet cache registry changed during repair",
        ));
    }
    Ok(directory)
}

/// Separate from origin admission, since a Task can invoke a diskless origin read.
pub(crate) fn lock_storage_producers(
    account: &OwnedFd,
    mode: FlockArg,
) -> io::Result<Flock<OwnedFd>> {
    Flock::lock(ensure_registry(account, ROOTS)?, mode).map_err(|(_, error)| error.into())
}

pub(crate) fn register_producer_root(
    account: &OwnedFd,
    registry: &str,
    root: &Path,
) -> io::Result<()> {
    let root = crate::config::canonical_root(root);
    if !root.is_absolute()
        || root == Path::new("/")
        || root
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(io::Error::other("invalid storage producer root"));
    }
    let directory = ensure_registry(account, registry)?;
    register_root(account, &directory, &root)
}

/// Register before creating the first cache file, under both admission locks.
fn register_root(account: &OwnedFd, directory: &OwnedFd, root: &Path) -> io::Result<()> {
    let key = root_key(root);
    match nix::unistd::symlinkat(root, directory, key.as_str()) {
        Ok(()) if !cfg!(target_os = "macos") => {}
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {
            #[cfg(target_os = "macos")]
            let target = read_or_repair_registration(account, directory, &key)?;
            #[cfg(not(target_os = "macos"))]
            let target = nix::fcntl::readlinkat(directory, key.as_str())?;
            if target != root.as_os_str() {
                return Err(nix::errno::Errno::EEXIST.into());
            }
        }
        Err(error) => return Err(error.into()),
    }
    // Persist both registry entries before any stage can reach disk.
    nix::unistd::fsync(directory)?;
    nix::unistd::fsync(account)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn read_or_repair_registration(
    account: &OwnedFd,
    directory: &OwnedFd,
    name: &str,
) -> io::Result<std::ffi::OsString> {
    let target = nix::fcntl::readlinkat(directory, name);
    if target == Err(nix::errno::Errno::EACCES) {
        use nix::fcntl::AtFlags;
        use nix::sys::stat::{FchmodatFlags, Mode, SFlag, fchmodat, fstat, fstatat};

        // Darwin applies umask to symlink permissions and requires read access for readlink.
        // Repair only an owned link inside the private registry and an owner-controlled home.
        let home = fstat(account)?;
        let before = fstatat(directory, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        let uid = nix::unistd::geteuid().as_raw();
        if home.st_uid != uid
            || home.st_mode & 0o022 != 0
            || before.st_uid != uid
            || SFlag::from_bits_truncate(before.st_mode) != SFlag::S_IFLNK
        {
            return Err(nix::errno::Errno::EACCES.into());
        }
        let mode = Mode::from_bits_truncate(before.st_mode);
        // Another producer may already have repaired this inode. AF never replaces a link.
        if !mode.contains(Mode::S_IRUSR) {
            fchmodat(
                directory,
                name,
                mode | Mode::S_IRUSR,
                FchmodatFlags::NoFollowSymlink,
            )?;
        }
        let target = nix::fcntl::readlinkat(directory, name)?;
        let after = fstatat(directory, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        if (after.st_dev, after.st_ino) != (before.st_dev, before.st_ino) {
            return Err(io::Error::other(
                "storage root registration changed during repair",
            ));
        }
        return Ok(target);
    }
    target.map_err(Into::into)
}

pub(crate) fn registered_roots(
    account: Option<&OwnedFd>,
    current: &Path,
) -> io::Result<BTreeSet<PathBuf>> {
    let roots = read_roots(account, ROOTS, Some("af/fleet-cache"))?;
    Ok(roots.into_iter().chain([current.to_path_buf()]).collect())
}

pub(crate) fn registered_producer_roots(
    account: Option<&OwnedFd>,
    registry: &str,
) -> io::Result<BTreeSet<PathBuf>> {
    read_roots(account, registry, None)
}

fn read_roots(
    account: Option<&OwnedFd>,
    registry: &str,
    suffix: Option<&str>,
) -> io::Result<BTreeSet<PathBuf>> {
    let mut roots = BTreeSet::new();
    let Some(account) = account else {
        return Ok(roots);
    };
    let directory = match open_registry(account, registry) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(roots),
        Err(error) => return Err(error),
    };
    for entry in rustix::fs::Dir::read_from(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let root = PathBuf::from(nix::fcntl::readlinkat(&directory, name)?);
        if !root.is_absolute()
            || root == Path::new("/")
            || suffix.is_some_and(|suffix| !root.ends_with(suffix))
            || root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            || name.to_bytes() != root_key(&root).as_bytes()
        {
            return Err(io::Error::other("invalid storage root registration"));
        }
        roots.insert(root);
    }
    Ok(roots)
}

fn recover_stage(root: &Path) -> io::Result<()> {
    let held = match lock_root(root) {
        Ok(held) => held,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    match af_sandbox::Identity::of(&root.join(STAGING)) {
        Ok(identity) => {
            af_sandbox::remove_tree_at(&*held, std::ffi::OsStr::new(STAGING), Some(identity))
                .map(|_| ())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn allocation_bound(directory: &OwnedFd, len: u64) -> io::Result<u64> {
    use nix::sys::statfs::{EXT4_SUPER_MAGIC, TMPFS_MAGIC, fstatfs};
    let volume = rustix::fs::fstatvfs(directory)?;

    match fstatfs(directory)?.filesystem_type() {
        TMPFS_MAGIC => {
            // A tmpfs mount or the global shmem policy can allow huge folios.
            let huge_page =
                fs::read_to_string("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size")?
                    .trim()
                    .parse::<u64>()
                    .map_err(io::Error::other)?;
            if volume.f_frsize == 0 || !huge_page.is_power_of_two() || huge_page < volume.f_frsize {
                return Err(io::Error::other("unknown tmpfs maximum allocation unit"));
            }
            Ok(len.div_ceil(huge_page) * huge_page)
        }
        EXT4_SUPER_MAGIC => {
            let stat = rustix::fs::fstat(directory)?;
            #[cfg(debug_assertions)]
            let (volume, stat) = match std::env::var("AF_TEST_FLEET_EXT4_INLINE_FREE_BLOCKS") {
                Ok(free) => {
                    let mut volume = volume;
                    volume.f_bfree = free.parse().map_err(io::Error::other)?;
                    let mut stat = stat;
                    stat.st_size = 60;
                    stat.st_blocks = 0;
                    (volume, stat)
                }
                Err(_) => (volume, stat),
            };
            let selinux = !matches!(
                rustix::fs::fgetxattr(directory, c"security.selinux", &mut [0_u8; 0]),
                Err(rustix::io::Errno::NODATA | rustix::io::Errno::OPNOTSUPP)
            );
            ext4_allocation_bound(volume, &stat, len, selinux, |unit| {
                expand_ext4_directory(directory, unit)
            })
        }
        _ => Err(io::Error::other("unknown fleet cache allocation bound")),
    }
}

#[cfg(target_os = "linux")]
fn ext4_directory_cluster(stat: &rustix::fs::Stat, unit: u64) -> Option<u64> {
    // The directory must have a data block. Inline bytes or xattrs alone cannot
    // establish the cluster size. An extent-backed directory is charged at least
    // one full cluster, so the next power of two bounds the power-of-two cluster.
    if stat.st_size < unit as i64 || stat.st_blocks <= 0 {
        return None;
    }
    (stat.st_blocks as u64)
        .checked_mul(512)?
        .checked_next_power_of_two()
        .map(|bytes| bytes.max(unit))
}

#[cfg(target_os = "linux")]
fn expand_ext4_directory(directory: &OwnedFd, unit: u64) -> io::Result<u64> {
    use rustix::fs::{AtFlags, fstat, symlinkat, unlinkat};

    // Fill the inline directory until ext4 moves its entries to a directory
    // block. Inline storage is smaller than a block. The disposable symlinks
    // require no regular-file allocation, which is what the budget measures.
    let prefix = "x".repeat(240);
    let mut entries = Vec::new();
    let measure = (|| -> io::Result<u64> {
        for index in 0..=unit / prefix.len() as u64 {
            let name = format!("{prefix}{index}");
            symlinkat(".", directory, name.as_str())?;
            entries.push(name);
            if let Some(cluster) = ext4_directory_cluster(&fstat(directory)?, unit) {
                return Ok(cluster);
            }
        }
        Err(io::Error::other("unknown ext4 allocation unit"))
    })();
    for entry in entries {
        unlinkat(directory, entry.as_str(), AtFlags::empty())?;
    }
    measure
}

#[cfg(target_os = "linux")]
fn ext4_allocation_bound(
    volume: rustix::fs::StatVfs,
    directory: &rustix::fs::Stat,
    len: u64,
    selinux: bool,
    expand_directory: impl FnOnce(u64) -> io::Result<u64>,
) -> io::Result<u64> {
    // statvfs reports ext4's fragment size, including on bigalloc volumes.
    // Free space says nothing about which of its divisors is the cluster size.
    let unit = volume.f_frsize;
    if !unit.is_power_of_two() || !(512..=65536).contains(&unit) {
        return Err(io::Error::other("unknown ext4 block size"));
    }
    let cluster = match ext4_directory_cluster(directory, unit) {
        Some(cluster) => cluster,
        None => expand_directory(unit)?,
    };
    // Four extents fit in the inode. A single external node can then
    // hold (block_size - header) / entry_size entries. Beyond that,
    // allow a node per logical block at each external tree level.
    let blocks = len.div_ceil(unit);
    let mapping = if blocks <= 4 {
        0
    } else if blocks <= (unit - 12) / 12 {
        1
    } else {
        5 * blocks
    };
    // Allow an xattr block and separately charged short attributes
    // (Smack, EVM and fscrypt), plus the access ACL. SELinux may create
    // a label inside the kernel, where the userspace xattr limit does
    // not apply. Reserve the ext4 format limit if the label may exist.
    let acl = (64_u64 * 1024).div_ceil(cluster);
    let selinux = if selinux {
        (16_u64 * 1024 * 1024).div_ceil(cluster)
    } else {
        0
    };
    Ok((len.div_ceil(cluster) + mapping + 4 + acl + selinux).saturating_mul(cluster))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn inline_ext4_staging_uses_measured_clusters_even_with_power_of_two_free_blocks() {
        let directory = tempfile::tempdir().unwrap();
        let directory = fs::File::open(directory.path()).unwrap();
        let mut inline = rustix::fs::fstat(&directory).unwrap();
        inline.st_size = 60;
        inline.st_blocks = 0;
        let mut volume = rustix::fs::fstatvfs(&directory).unwrap();
        volume.f_bsize = 4096;
        volume.f_frsize = 4096;
        volume.f_bfree = 262_144;
        assert_eq!(
            ext4_allocation_bound(volume, &inline, 2000, false, |unit| {
                assert_eq!(unit, 4096);
                let mut expanded = inline;
                expanded.st_size = 4096;
                expanded.st_blocks = 8;
                Ok(ext4_directory_cluster(&expanded, unit).unwrap())
            })
            .unwrap(),
            5 * 4096 + 64 * 1024
        );
    }
}

#[cfg(target_os = "macos")]
fn allocation_bound(directory: &OwnedFd, len: u64) -> io::Result<u64> {
    let volume = nix::sys::statfs::fstatfs(directory)?;
    let unit = u64::from(volume.block_size());
    if volume.filesystem_type_name() != "apfs" || !unit.is_power_of_two() || unit < 512 {
        return Err(io::Error::other("unknown fleet cache allocation bound"));
    }
    // APFS maps the fresh data stream in volume blocks. There are no file-owned mapping
    // blocks: extent records and other filesystem metadata live in shared volume trees.
    // This bounds the regular-file allocation AF inventories, not volume metadata.
    Ok(len.div_ceil(unit) * unit)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn allocation_bound(_: &OwnedFd, _: u64) -> io::Result<u64> {
    Err(io::Error::other("unknown fleet cache allocation bound"))
}

fn write_stage(mut file: &fs::File, encoded: &[u8], reserved: u64) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use nix::fcntl::{FallocateFlags, fallocate};

        fallocate(file, FallocateFlags::empty(), 0, encoded.len() as i64)?;
        #[cfg(debug_assertions)]
        pause_at("AF_TEST_FLEET_CACHE_PAUSE_ALLOCATED");
        check_allocation(file, reserved)?;
    }
    #[cfg(target_os = "macos")]
    {
        // Give the new file a sparse logical range and fill it once from offset zero.
        // Darwin's F_PREALLOCATE can allocate beyond the requested range.
        file.set_len(encoded.len() as u64)?;
        check_allocation(file, 0)?;
    }
    file.write_all(encoded)?;
    #[cfg(all(debug_assertions, target_os = "macos"))]
    pause_at("AF_TEST_FLEET_CACHE_PAUSE_ALLOCATED");
    file.sync_all()?;
    check_allocation(file, reserved)
}

fn check_allocation(file: &fs::File, reserved: u64) -> io::Result<()> {
    if file.metadata()?.blocks().saturating_mul(512) > reserved {
        return Err(io::Error::other(
            "fleet cache exceeded its allocation bound",
        ));
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn pause_at(variable: &str) {
    let Some(marker) = std::env::var_os(variable) else {
        return;
    };
    let marker = PathBuf::from(marker);
    if fs::write(&marker, []).is_ok() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
