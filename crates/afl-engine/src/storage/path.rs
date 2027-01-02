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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OsLockState {
    /// Zero SQLite record locks observed on `store.sqlite` or `-shm` across all processes.
    Unlocked,
    /// A live SQLite connection holds a steady-state shared lock on `UNIX_SHM_DMS` (128).
    ShmOwned,
    /// A live SQLite connection is mid-startup, mid-recovery, mid-cleanup, or lock state
    /// could not be safely confirmed as unlocked.
    Transitioning,
}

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
        let mut current = PathBuf::from("/");
        #[cfg(target_os = "macos")]
        let mut at_root = true;
        for component in parent.components().skip(1) {
            check_directory(
                &current,
                &fstat(&directory).map_err(io::Error::from)?,
                false,
            )?;
            #[cfg(target_os = "macos")]
            {
                if at_root && macos_system_alias(&directory, component.as_os_str())? {
                    directory = openat(&directory, "private", DIRECTORY, Mode::empty())
                        .map_err(io::Error::from)?;
                    current.push("private");
                    check_directory(
                        &current,
                        &fstat(&directory).map_err(io::Error::from)?,
                        false,
                    )?;
                }
                at_root = false;
            }
            directory = openat(&directory, component.as_os_str(), DIRECTORY, Mode::empty())
                .map_err(io::Error::from)?;
            current.push(component.as_os_str());
        }
        let stat = fstat(&directory).map_err(io::Error::from)?;
        check_directory(&current, &stat, true)?;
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
        check_directory(path, &fstat(&directory).map_err(io::Error::from)?, true)?;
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
        let euid = nix::unistd::geteuid().as_raw();
        if SFlag::from_bits_truncate(stat.st_mode) != SFlag::S_IFREG
            || stat.st_nlink != 1
            || stat.st_uid != euid
            || stat.st_mode & 0o077 != 0
        {
            let lease_path = self.entry_path("-afl-subrun");
            return Err(Error::NotPrivate(format!(
                "subrun lease '{}' is owned by uid {} (expected {euid}) with mode {:04o} (expected 0600 regular file)",
                lease_path.display(),
                stat.st_uid,
                stat.st_mode & 0o7777
            )));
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

    /// Inspect SQLite POSIX/OFD record locks on `store.sqlite` and (when present) `-shm`
    /// across ALL processes — including unregistered same-process connections — without
    /// ever closing a live `store.sqlite` or `-shm` file descriptor in this process.
    #[cfg(target_os = "linux")]
    pub(super) fn probe_os_locks(
        &self,
        _identity: &FileStat,
        main_file: &File,
        shm: Option<(&FileStat, &File)>,
    ) -> Result<OsLockState> {
        let f_rdlck = nix::libc::F_RDLCK as nix::libc::c_short;
        let f_wrlck = nix::libc::F_WRLCK as nix::libc::c_short;
        if let Some((_, shm_file)) = shm {
            // Exclusive lock on UNIX_SHM_DMS (128) or WAL_RECOVER_LOCK (122) means
            // SQLite is actively running WAL recovery or last-writer cleanup.
            if Self::has_ofd_record_lock(shm_file, 128, 1, f_rdlck)?
                || Self::has_ofd_record_lock(shm_file, 122, 1, f_rdlck)?
            {
                return Ok(OsLockState::Transitioning);
            }
            // Shared lock on UNIX_SHM_DMS (128) proves a live SQLite connection owns
            // the `-shm` WAL-index header.
            if Self::has_ofd_record_lock(shm_file, 128, 1, f_wrlck)? {
                return Ok(OsLockState::ShmOwned);
            }
            if Self::has_ofd_record_lock(shm_file, 120, 8, f_wrlck)?
                || Self::has_ofd_record_lock(main_file, 0x4000_0000, 512, f_wrlck)?
            {
                return Ok(OsLockState::Transitioning);
            }
            return Ok(OsLockState::Unlocked);
        }
        if Self::has_ofd_record_lock(main_file, 0x4000_0000, 512, f_wrlck)? {
            return Ok(OsLockState::Transitioning);
        }
        Ok(OsLockState::Unlocked)
    }

    #[cfg(target_os = "linux")]
    fn has_ofd_record_lock(
        file: &File,
        start: nix::libc::off_t,
        len: nix::libc::off_t,
        probe_type: nix::libc::c_short,
    ) -> Result<bool> {
        // Linux `F_OFD_GETLK` operates directly on the kernel inode via the retained fd
        // (immune to overlayfs `/proc/locks` device/inode mismatches) and detects BOTH
        // external-process locks AND same-process traditional POSIX `F_SETLK` locks
        // (including unregistered `rusqlite::Connection` / `JournalTarget` handles).
        let mut probe = nix::libc::flock {
            l_start: start,
            l_len: len,
            l_pid: 0,
            l_type: probe_type,
            l_whence: nix::libc::SEEK_SET as nix::libc::c_short,
        };
        match fcntl(file, FcntlArg::F_OFD_GETLK(&mut probe)) {
            Ok(_) => Ok(probe.l_type != nix::libc::F_UNLCK as nix::libc::c_short),
            // Fail closed if the underlying filesystem or kernel rejects OFD lock
            // inspection rather than falsely treating a live Store as abandoned.
            Err(Errno::EINVAL | Errno::ENOSYS | Errno::EOPNOTSUPP) => Ok(true),
            Err(err) => Err(io::Error::from(err).into()),
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn probe_os_locks(
        &self,
        identity: &FileStat,
        main_file: &File,
        shm: Option<(&FileStat, &File)>,
    ) -> Result<OsLockState> {
        let f_rdlck = nix::libc::F_RDLCK as nix::libc::c_short;
        let f_wrlck = nix::libc::F_WRLCK as nix::libc::c_short;
        // Fast path: in-process `F_GETLK` catches external-process locks in microseconds
        // without spawning a helper process.
        if let Some((_, shm_file)) = shm {
            if Self::has_external_record_lock(shm_file, 128, 1, f_rdlck)?
                || Self::has_external_record_lock(shm_file, 122, 1, f_rdlck)?
            {
                return Ok(OsLockState::Transitioning);
            }
            if Self::has_external_record_lock(shm_file, 128, 1, f_wrlck)? {
                return Ok(OsLockState::ShmOwned);
            }
            if Self::has_external_record_lock(shm_file, 120, 8, f_wrlck)?
                || Self::has_external_record_lock(main_file, 0x4000_0000, 512, f_wrlck)?
            {
                return Ok(OsLockState::Transitioning);
            }
        } else if Self::has_external_record_lock(main_file, 0x4000_0000, 512, f_wrlck)? {
            return Ok(OsLockState::Transitioning);
        }

        // POSIX `F_GETLK` ignores locks held by the calling process, and `nix` does not
        // yet expose macOS `F_OFD_GETLK`. Probe from an isolated child process pinned to
        // `self.directory` via `fchdir(0)` (cloning only the directory fd never drops any
        // SQLite locks in this process) so unregistered same-process connections are
        // observed reliably and genuinely cold Stores still recover durable WAL commits.
        Ok(self.probe_record_locks_in_child(identity, shm.map(|(s, _)| s)))
    }

    #[cfg(target_os = "macos")]
    fn probe_record_locks_in_child(
        &self,
        identity: &FileStat,
        shm_stat: Option<&FileStat>,
    ) -> OsLockState {
        const _: () = {
            assert!(cfg!(target_endian = "little"));
            assert!(std::mem::size_of::<nix::libc::flock>() == 24);
            assert!(std::mem::offset_of!(nix::libc::flock, l_start) == 0);
            assert!(std::mem::offset_of!(nix::libc::flock, l_len) == 8);
            assert!(std::mem::offset_of!(nix::libc::flock, l_pid) == 16);
            assert!(std::mem::offset_of!(nix::libc::flock, l_type) == 20);
            assert!(std::mem::offset_of!(nix::libc::flock, l_whence) == 22);
        };
        const SCRIPT: &str = concat!(
            "my ($of, $gl, $ul, $rl, $wl, $ss) = splice(@ARGV, 0, 6);",
            "chdir(\\*STDIN) or exit 20;",
            "my ($mn, $md, $mi) = splice(@ARGV, 0, 3);",
            "sysopen(my $mfh, $mn, $of) or exit 21;",
            "my ($d, $i, $m, $n) = stat($mfh) or exit 22;",
            "exit 23 if ($m & 0170000) != 0100000 || $n == 0;",
            "exit 24 if ($d & 0xffffffff) != ($md & 0xffffffff) || sprintf(\"%u\", $i) ne $mi;",
            "my $lk = sub {",
            "  my ($fh, $st, $ln, $ty) = @_;",
            "  my $fl = pack(\"q<q<l<s<s<\", $st, $ln, 0, $ty, $ss);",
            "  fcntl($fh, $gl, $fl) or exit 25;",
            "  my (undef, undef, undef, $rt) = unpack(\"q<q<l<s<s<\", $fl);",
            "  return $rt != $ul;",
            "};",
            "if (@ARGV >= 3) {",
            "  my ($sn, $sd, $si) = splice(@ARGV, 0, 3);",
            "  sysopen(my $sfh, $sn, $of) or exit 21;",
            "  my ($d2, $i2, $m2, $n2) = stat($sfh) or exit 22;",
            "  exit 23 if ($m2 & 0170000) != 0100000 || $n2 == 0;",
            "  exit 24 if ($d2 & 0xffffffff) != ($sd & 0xffffffff) || sprintf(\"%u\", $i2) ne $si;",
            "  exit 12 if $lk->($sfh, 128, 1, $rl) || $lk->($sfh, 122, 1, $rl);",
            "  exit 11 if $lk->($sfh, 128, 1, $wl);",
            "  exit 12 if $lk->($sfh, 120, 8, $wl);",
            "}",
            "exit 12 if $lk->($mfh, 0x40000000, 512, $wl);",
            "exit 0;"
        );

        let Ok(dir_clone) = self.directory.try_clone() else {
            return OsLockState::Transitioning;
        };
        let open_flags = nix::libc::O_RDONLY | nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK;
        let mut cmd = std::process::Command::new("/usr/bin/perl");
        cmd.env_clear()
            .stdin(std::process::Stdio::from(dir_clone))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .args(["-e", SCRIPT, "--"])
            .arg(open_flags.to_string())
            .arg(nix::libc::F_GETLK.to_string())
            .arg(nix::libc::F_UNLCK.to_string())
            .arg(nix::libc::F_RDLCK.to_string())
            .arg(nix::libc::F_WRLCK.to_string())
            .arg(nix::libc::SEEK_SET.to_string())
            .arg(self.entry_name(""))
            .arg((identity.st_dev as u32).to_string())
            .arg(identity.st_ino.to_string());
        if let Some(shm) = shm_stat {
            cmd.arg(self.entry_name("-shm"))
                .arg((shm.st_dev as u32).to_string())
                .arg(shm.st_ino.to_string());
        }
        match af_process::reap::status(&mut cmd) {
            Ok(status) => match status.code() {
                Some(0) => OsLockState::Unlocked,
                Some(11) => OsLockState::ShmOwned,
                // Exit 12 (transitioning/locked), 20..25 (race/inode change/error), or
                // signal: fail closed so we retry rather than assuming abandonment.
                _ => OsLockState::Transitioning,
            },
            Err(_) => OsLockState::Transitioning,
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn probe_os_locks(
        &self,
        _identity: &FileStat,
        main_file: &File,
        shm: Option<(&FileStat, &File)>,
    ) -> Result<OsLockState> {
        let f_rdlck = nix::libc::F_RDLCK as nix::libc::c_short;
        let f_wrlck = nix::libc::F_WRLCK as nix::libc::c_short;
        if let Some((_, shm_file)) = shm {
            if Self::has_external_record_lock(shm_file, 128, 1, f_rdlck)?
                || Self::has_external_record_lock(shm_file, 122, 1, f_rdlck)?
            {
                return Ok(OsLockState::Transitioning);
            }
            if Self::has_external_record_lock(shm_file, 128, 1, f_wrlck)? {
                return Ok(OsLockState::ShmOwned);
            }
        }
        let _ = main_file;
        // Without a platform mechanism to observe unregistered same-process POSIX locks,
        // fail closed rather than classifying a Store as cold/abandoned.
        Ok(OsLockState::Transitioning)
    }

    #[cfg(not(target_os = "linux"))]
    fn has_external_record_lock(
        file: &File,
        start: nix::libc::off_t,
        len: nix::libc::off_t,
        probe_type: nix::libc::c_short,
    ) -> Result<bool> {
        let mut probe = nix::libc::flock {
            l_start: start,
            l_len: len,
            l_pid: 0,
            l_type: probe_type,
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

    pub(super) fn entry_path(&self, suffix: &str) -> PathBuf {
        let name = self.entry_name(suffix);
        match self.physical_directory().or_else(|_| self.directory_path()) {
            Ok(dir) => dir.join(&name),
            Err(_) => PathBuf::from(name),
        }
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

fn check_directory(path: &Path, stat: &FileStat, store_parent: bool) -> Result<()> {
    let euid = nix::unistd::geteuid().as_raw();
    let trusted_owner = stat.st_uid == 0 || stat.st_uid == euid;
    let shared_writes = stat.st_mode & 0o022 != 0;
    let sticky = stat.st_mode & Mode::S_ISVTX.bits() != 0;
    let kind = if store_parent {
        "Store parent directory"
    } else {
        "ancestor directory"
    };
    let mode = stat.st_mode & 0o7777;
    if !trusted_owner {
        return Err(Error::NotPrivate(format!(
            "{kind} '{}' is owned by uid {} (expected uid 0 or {euid}) with mode {mode:04o}",
            path.display(),
            stat.st_uid
        )));
    }
    if shared_writes && (store_parent || !sticky) {
        return Err(Error::NotPrivate(format!(
            "{kind} '{}' is owned by uid {} with mode {mode:04o} (group/world writable; tighten with `chmod 0700 '{}'` or place the Store under a private 0700 directory)",
            path.display(),
            stat.st_uid,
            path.display()
        )));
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
