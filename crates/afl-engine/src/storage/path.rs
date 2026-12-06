use super::{Error, Result};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(target_os = "linux")]
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, Weak},
};

pub(super) const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];
const DIRECTORY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

#[derive(Clone)]
pub(super) struct Location {
    pub(super) directory: Arc<File>,
    name: OsString,
    #[cfg(target_os = "linux")]
    _anchors: Arc<MountAnchors>,
}

impl Location {
    pub(super) fn admit(path: &Path) -> Result<Self> {
        let absolute = std::path::absolute(path)?;
        check_length(&absolute)?;
        let name = absolute
            .file_name()
            .ok_or(Error::Invalid("Store filename"))?;
        // A final slash or dot requests a directory, even if file_name skips it.
        if absolute
            .as_os_str()
            .as_encoded_bytes()
            .rsplit(|byte| *byte == b'/')
            .next()
            != Some(name.as_encoded_bytes())
        {
            return Err(Error::Invalid("Store filename"));
        }
        let parent = absolute.parent().ok_or(Error::Invalid("Store path"))?;
        let mut directory = open("/", DIRECTORY, Mode::empty()).map_err(io::Error::from)?;
        #[cfg(target_os = "macos")]
        let mut at_root = true;
        for component in parent.components().skip(1) {
            check_directory(&fstat(&directory).map_err(io::Error::from)?, false)?;
            #[cfg(target_os = "macos")]
            {
                if at_root && macos_system_alias(&directory, component.as_os_str())? {
                    directory = openat(&directory, "private", DIRECTORY, Mode::empty())
                        .map_err(io::Error::from)?;
                    check_directory(&fstat(&directory).map_err(io::Error::from)?, false)?;
                }
                at_root = false;
            }
            directory = openat(&directory, component.as_os_str(), DIRECTORY, Mode::empty())
                .map_err(io::Error::from)?;
        }
        let stat = fstat(&directory).map_err(io::Error::from)?;
        check_directory(&stat, true)?;
        let directory = File::from(directory);
        #[cfg(target_os = "linux")]
        let (directory, _anchors) = share_directory(directory, &stat)?;
        #[cfg(not(target_os = "linux"))]
        let directory = Arc::new(directory);
        Ok(Self {
            directory,
            name: name.into(),
            #[cfg(target_os = "linux")]
            _anchors,
        })
    }

    pub(super) fn stat(&self, suffix: &str) -> Result<Option<FileStat>> {
        let name = self.entry_name(suffix);
        match fstatat(
            self.directory.as_ref(),
            name.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::ENOENT) => Ok(None),
            Err(err) => Err(io::Error::from(err).into()),
        }
    }

    pub(super) fn read_wal(&self) -> io::Result<File> {
        let name = self.entry_name("-wal");
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        openat(
            self.directory.as_ref(),
            name.as_os_str(),
            flags,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(io::Error::from)
    }

    fn entry_name(&self, suffix: &str) -> OsString {
        let mut name = self.name.clone();
        name.push(suffix);
        name
    }

    pub(super) fn name(&self) -> &std::ffi::OsStr {
        &self.name
    }

    #[cfg(target_os = "linux")]
    pub(super) fn require_writable_main(&self) -> Result<()> {
        use rustix::fs::{Access, AtFlags, accessat};

        // SQLite can reuse an already opened writable descriptor by inode.
        // Check the named file's authority, including a file-level bind mount.
        // Both flags require faccessat2 on the Linux raw backend. If the
        // kernel cannot check them together, refuse admission.
        accessat(
            self.directory.as_ref(),
            self.name.as_os_str(),
            Access::READ_OK | Access::WRITE_OK,
            AtFlags::EACCESS | AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(io::Error::from)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn anchored_directory(&self) -> Result<PathBuf> {
        use std::os::unix::fs::MetadataExt;

        let stat = fstat(self.directory.as_ref()).map_err(io::Error::from)?;
        let path = PathBuf::from(format!("/.vol/{}/{}", stat.st_dev, stat.st_ino));
        let metadata = std::fs::symlink_metadata(&path)?;
        if !metadata.is_dir()
            || metadata.ino() != stat.st_ino
            || metadata.dev() != stat.st_dev as u64
        {
            return Err(Error::Invalid("Store directory identity"));
        }
        Ok(path)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn anchored_directory(&self) -> Result<PathBuf> {
        use std::os::fd::AsRawFd;

        Ok(PathBuf::from(format!(
            "/proc/self/fd/{}",
            self.directory.as_raw_fd()
        )))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(super) fn anchored_directory(&self) -> Result<PathBuf> {
        Err(Error::Invalid(
            "directory-relative Store access on this platform",
        ))
    }
}

#[cfg(target_os = "linux")]
type MountAnchors = Mutex<HashMap<u64, Arc<File>>>;

#[cfg(target_os = "linux")]
fn share_directory(directory: File, stat: &FileStat) -> Result<(Arc<File>, Arc<MountAnchors>)> {
    use nix::sys::statvfs::{FsFlags, fstatvfs};
    use std::os::fd::AsRawFd;

    if fstatvfs(&directory)
        .map_err(io::Error::from)?
        .flags()
        .contains(FsFlags::ST_RDONLY)
    {
        return Err(io::Error::from(Errno::EROFS).into());
    }
    // fdinfo identifies the mount of the held descriptor, even if the
    // pathname used to open it has since moved.
    let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", directory.as_raw_fd()))?;
    let mount = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|value| value.trim().parse().ok())
        .ok_or(Error::Invalid("Store directory mount ID"))?;
    type DirectoryKey = (nix::libc::dev_t, nix::libc::ino_t);
    static DIRECTORIES: OnceLock<Mutex<HashMap<DirectoryKey, Weak<MountAnchors>>>> =
        OnceLock::new();
    let mut directories = DIRECTORIES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    directories.retain(|_, anchors| anchors.strong_count() != 0);
    let key = (stat.st_dev, stat.st_ino);
    let entry = directories.entry(key).or_default();
    let anchors = entry.upgrade().unwrap_or_else(|| {
        let anchors = Arc::new(MountAnchors::default());
        *entry = Arc::downgrade(&anchors);
        anchors
    });
    drop(directories);
    // SQLite's inode-shared WAL index can keep the first handle's SHM
    // pathname until the last handle closes, even across writable mounts.
    let directory = anchors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(mount)
        .or_insert_with(|| Arc::new(directory))
        .clone();
    Ok((directory, anchors))
}

fn check_length(path: &Path) -> Result<()> {
    if path.as_os_str().len() + "-journal".len() >= nix::libc::PATH_MAX as usize {
        return Err(Error::Invalid("Store path length"));
    }
    Ok(())
}

fn check_directory(stat: &FileStat, store_parent: bool) -> Result<()> {
    let trusted_owner = stat.st_uid == 0 || stat.st_uid == nix::unistd::geteuid().as_raw();
    let shared_writes = stat.st_mode & 0o022 != 0;
    let sticky = stat.st_mode & Mode::S_ISVTX.bits() != 0;
    if !trusted_owner || (shared_writes && (store_parent || !sticky)) {
        return Err(Error::NotPrivate);
    }
    Ok(())
}

pub(super) fn regular(stat: &FileStat) -> bool {
    (stat.st_mode & SFlag::S_IFMT.bits()) == SFlag::S_IFREG.bits()
}

#[cfg(target_os = "macos")]
fn macos_system_alias(root: &impl std::os::fd::AsFd, name: &std::ffi::OsStr) -> Result<bool> {
    use nix::fcntl::readlinkat;
    use std::ffi::OsStr;

    let target = match name.as_encoded_bytes() {
        b"tmp" => "/private/tmp",
        b"var" => "/private/var",
        _ => return Ok(false),
    };
    let stat = fstatat(root, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    if (stat.st_mode & SFlag::S_IFMT.bits()) != SFlag::S_IFLNK.bits() {
        return Ok(false);
    }
    let spelling = readlinkat(root, name).map_err(io::Error::from)?;
    if stat.st_uid != 0 || (spelling != OsStr::new(target) && spelling != OsStr::new(&target[1..]))
    {
        return Err(Error::Invalid("macOS Store path alias"));
    }
    // Never traverse the checked link. Walk the fixed physical spelling instead.
    Ok(true)
}
