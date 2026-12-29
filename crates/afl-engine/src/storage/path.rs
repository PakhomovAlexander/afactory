use super::{Error, Result};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, FcntlArg, OFlag, fcntl, open, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];
const DIRECTORY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

#[derive(Clone)]
pub(super) struct Location {
    pub(super) directory: Arc<File>,
    name: OsString,
}

impl Location {
    pub(super) fn admit(path: &Path) -> Result<Self> {
        Self::admit_with_mode(path, true)
    }

    pub(super) fn admit_readonly(path: &Path) -> Result<Self> {
        Self::admit_with_mode(path, false)
    }

    fn admit_with_mode(path: &Path, require_writable_fs: bool) -> Result<Self> {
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
        #[cfg(not(target_os = "linux"))]
        let _ = require_writable_fs;
        #[cfg(target_os = "linux")]
        if require_writable_fs {
            use nix::sys::statvfs::{FsFlags, fstatvfs};

            if fstatvfs(&directory)
                .map_err(io::Error::from)?
                .flags()
                .contains(FsFlags::ST_RDONLY)
            {
                return Err(io::Error::from(Errno::EROFS).into());
            }
        }
        Ok(Self {
            directory: Arc::new(File::from(directory)),
            name: name.into(),
        })
    }

    pub(super) fn database_path(&self) -> Result<PathBuf> {
        let path = self.physical_directory()?.join(&self.name);
        check_length(&path)?;
        Ok(path)
    }

    pub(super) fn physical_directory(&self) -> Result<PathBuf> {
        let path = self.directory_path()?;
        let held = fstat(self.directory.as_ref()).map_err(io::Error::from)?;
        let named = std::fs::symlink_metadata(&path)?;
        #[cfg(target_os = "macos")]
        let device = held.st_dev as u64;
        #[cfg(not(target_os = "macos"))]
        let device = held.st_dev;
        if !named.is_dir() || named.ino() != held.st_ino || named.dev() != device {
            return Err(Error::Invalid("Store directory identity"));
        }
        Ok(path)
    }

    #[cfg(target_os = "linux")]
    fn directory_path(&self) -> Result<PathBuf> {
        Ok(std::fs::read_link(self.anchored_directory()?)?)
    }

    #[cfg(target_os = "macos")]
    fn directory_path(&self) -> Result<PathBuf> {
        use nix::fcntl::{FcntlArg, fcntl};

        let mut path = PathBuf::new();
        fcntl(self.directory.as_ref(), FcntlArg::F_GETPATH(&mut path)).map_err(io::Error::from)?;
        Ok(path)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn directory_path(&self) -> Result<PathBuf> {
        self.anchored_directory()
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn fixture_parent(path: &Path, name: &str) -> Result<Self> {
        let directory = open(path, DIRECTORY, Mode::empty()).map_err(io::Error::from)?;
        check_directory(&fstat(&directory).map_err(io::Error::from)?, true)?;
        Ok(Self {
            directory: Arc::new(File::from(directory)),
            name: name.into(),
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

    pub(super) fn subrun_execution_lease(&self) -> Result<Option<nix::fcntl::Flock<File>>> {
        let flags = OFlag::O_RDWR
            | OFlag::O_CREAT
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_CLOEXEC;
        let name = self.entry_name("-afl-subrun");
        let file = File::from(
            openat(
                self.directory.as_ref(),
                name.as_os_str(),
                flags,
                Mode::S_IRUSR | Mode::S_IWUSR,
            )
            .map_err(io::Error::from)?,
        );
        let stat = fstat(&file).map_err(io::Error::from)?;
        if SFlag::from_bits_truncate(stat.st_mode) != SFlag::S_IFREG
            || stat.st_nlink != 1
            || stat.st_uid != nix::unistd::geteuid().as_raw()
            || stat.st_mode & 0o077 != 0
        {
            return Err(Error::NotPrivate);
        }
        match nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock) {
            Ok(lease) => Ok(Some(lease)),
            Err((_, Errno::EWOULDBLOCK)) => Ok(None),
            Err((_, error)) => Err(io::Error::from(error).into()),
        }
    }

    pub(super) fn read_main(&self) -> io::Result<File> {
        self.open_readonly_entry("")
    }

    pub(super) fn read_wal(&self) -> io::Result<File> {
        self.open_readonly_entry("-wal")
    }

    pub(super) fn read_shm(&self) -> io::Result<File> {
        self.open_readonly_entry("-shm")
    }

    /// Probe whether another process currently holds a POSIX record lock over `[start, start + len)`
    /// on an already-retained descriptor (never opens or closes any file descriptor).
    pub(super) fn has_external_record_lock(
        file: &File,
        start: nix::libc::off_t,
        len: nix::libc::off_t,
    ) -> Result<bool> {
        let mut probe = nix::libc::flock {
            l_start: start,
            l_len: len,
            l_pid: 0,
            l_type: nix::libc::F_WRLCK as nix::libc::c_short,
            l_whence: nix::libc::SEEK_SET as nix::libc::c_short,
        };
        fcntl(file, FcntlArg::F_GETLK(&mut probe)).map_err(io::Error::from)?;
        Ok(probe.l_type != nix::libc::F_UNLCK as nix::libc::c_short)
    }

    fn open_readonly_entry(&self, suffix: &str) -> io::Result<File> {
        let name = self.entry_name(suffix);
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
