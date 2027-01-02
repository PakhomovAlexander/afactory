//! Single-active host exclusivity lock (`LeaderElector` and `SingleNodeElector`).
//!
//! V1 ships exclusively with [`SingleNodeElector`], enforcing cooperative single-host mutual
//! exclusion over a pre-provisioned `0700` `<state_dir>` directory inode using fd-anchored
//! non-blocking `flock(LOCK_EX | LOCK_NB)` on both `<state_dir>` and an ephemeral 0-byte `0600`
//! `<state_dir>/controller.lock`.
//!
//! **Explicit scope and separation of concerns:**
//! - `SingleNodeElector` enforces live single-host process exclusivity only. All descriptors are
//!   opened with `O_CLOEXEC`, so once the controller process (and any un-exec'd child inheriting
//!   the open file descriptions) exits, the kernel releases the `flock` locks and failover
//!   proceeds without manual cleanup or reboot.
//! - `<state_dir>` must be pre-provisioned by the operator/service manager (e.g., systemd
//!   `StateDirectoryMode=0700`) with exact mode `0700` and `euid` ownership. `SingleNodeElector`
//!   never creates or mutates parent directories and never alters permissions on pre-existing
//!   inodes.
//! - Durable `controller_epoch` and crash-durable controller state live in SQLite WAL
//!   (`af-controller/store@1`, `synchronous=FULL`, Phase 1). Live external directory swapping
//!   while running is unsupported and cross-directory/restore authority is fenced by §3.2 Boot
//!   Fence-First + `restore_hold_active` (Phase 3). Multi-node Etcd HA election is deferred.

use crate::error::{ControllerError, Result};
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
use rustix::fs::{
    AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags, fchmod, flock, fstat, open,
    openat, renameat_with, statat, unlinkat,
};
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
use rustix::process::geteuid;
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
use std::fs::File;
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
use std::path::Component;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
use std::sync::Mutex;
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
use std::sync::atomic::{AtomicU64, Ordering};

/// Ephemeral 0-byte `0600` lock filename inside the controller state directory.
pub const CONTROLLER_LOCK_FILENAME: &str = "controller.lock";

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
const STAGING_LOCK_FILENAME: &str = ".af-controller-lock-init";

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
static NEXT_LOCAL_HANDLE: AtomicU64 = AtomicU64::new(1);

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
type InodeId = (u64, u64);

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn ancestor_traversal_flags() -> OFlags {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC
    }
    #[cfg(target_os = "macos")]
    {
        // macOS `<sys/fcntl.h>`: `O_EXEC = 0x4000_0000`, `O_SEARCH = O_EXEC | O_DIRECTORY`.
        OFlags::from_bits_retain(0x4000_0000) | OFlags::DIRECTORY | OFlags::CLOEXEC
    }
}

/// Process-local handle returned when an elector holds active host exclusivity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeadershipLease {
    /// Non-zero process-local monotonic handle for this lock acquisition.
    pub lock_handle: u64,
}

/// Trait abstracting controller single-active exclusivity acquisition and validation.
///
/// Keeping host exclusivity behind a narrow trait preserves the option to introduce a
/// distributed elector in a future phase without leaking consensus dependencies into V1.
pub trait LeaderElector: Send + Sync {
    /// Acquire active exclusivity or fail if another controller holds the lock.
    fn acquire(&self) -> Result<LeadershipLease>;

    /// Verify that this elector still holds active exclusivity for `expected_handle`.
    fn assert_active(&self, expected_handle: u64) -> Result<()>;

    /// Current active local lock handle, if held and not revoked.
    fn current_handle(&self) -> Option<u64>;

    /// Explicitly release active (or revoked-but-draining) exclusivity for `expected_handle`.
    ///
    /// If a different handle is currently held on this elector, returns
    /// [`ControllerError::LeadershipLost`] without releasing the active lock.
    fn release(&self, expected_handle: u64) -> Result<()>;
}

/// Held lock descriptors for an active (or revoked-but-draining) single-node lease.
///
/// Fields are declared with `lock_file` before `dir_fd` so Rust's default drop order closes
/// `controller.lock` before `<state_dir>`. Deliberately does **not** issue `flock(..., Unlock)` on
/// drop: `LOCK_UN` operates on the open file description shared across `fork`/`dup`, so an
/// un-exec'd child dropping an inherited elector would otherwise release the parent's locks while
/// the parent still holds its descriptors. Closing owned descriptors without `LOCK_UN` lets the
/// kernel release each `flock` only when the last descriptor for that open file description closes.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
#[derive(Debug)]
struct HeldLock {
    lock_file: File,
    dir_fd: File,
    ancestor_ids: Vec<InodeId>,
    lock_id: InodeId,
    owner_pid: u32,
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
#[derive(Debug)]
struct SingleNodeLockState {
    handle: u64,
    revoked: bool,
    held: Option<HeldLock>,
}

/// Single-host exclusive file-lock elector backed by a pre-provisioned `0700` `<state_dir>` and
/// ephemeral 0-byte `0600` `<state_dir>/controller.lock`.
///
/// Enforces per-directory-inode `flock(LOCK_EX | LOCK_NB)` on both `<state_dir>` and
/// `controller.lock`, validates every path component from `/` without following symlinks, rejects
/// unsafe ancestors, FIFOs, hard links, wrong ownership, widened modes, and macOS extended ACLs,
/// and retains `dir_fd`'s lock across irreversible handle revocation until
/// [`LeaderElector::release`] or drop.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
#[derive(Debug)]
pub struct SingleNodeElector {
    state_dir: PathBuf,
    lock_path: PathBuf,
    state: Mutex<SingleNodeLockState>,
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
impl SingleNodeElector {
    /// Prepare a single-node elector for a pre-provisioned `0700` `state_dir`. Does not acquire
    /// the lock until [`LeaderElector::acquire`] is called.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        let state_dir = state_dir.into();
        let lock_path = state_dir.join(CONTROLLER_LOCK_FILENAME);
        Self {
            state_dir,
            lock_path,
            state: Mutex::new(SingleNodeLockState {
                handle: 0,
                revoked: false,
                held: None,
            }),
        }
    }

    /// Path to `<state_dir>/controller.lock`.
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    fn validate_and_split_components(&self) -> Result<Vec<String>> {
        if self.state_dir.as_os_str().is_empty() {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: "state directory path must not be empty".into(),
            });
        }
        let raw = self.state_dir.to_string_lossy();
        if raw.bytes().any(|b| b == b'\n' || b == b'\r' || b == b'\0') {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: "state directory path must not contain newline, CR, or NUL bytes".into(),
            });
        }
        if raw.len() > 1 && raw.ends_with('/') {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: "state directory path must not have a trailing slash".into(),
            });
        }
        if raw.split('/').any(|seg| seg == "." || seg == "..") {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: "state directory path must not contain '.' or '..' segments".into(),
            });
        }
        if !self.state_dir.is_absolute() {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: "state directory path must be absolute".into(),
            });
        }

        let mut parts: Vec<String> = Vec::new();
        for comp in self.state_dir.components() {
            match comp {
                Component::RootDir => {}
                Component::Normal(seg) => {
                    let s = seg
                        .to_str()
                        .ok_or_else(|| ControllerError::UnsafeStatePath {
                            path: self.state_dir.clone(),
                            reason: "state directory path must be valid UTF-8".into(),
                        })?;
                    parts.push(s.to_owned());
                }
                Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                    return Err(ControllerError::UnsafeStatePath {
                        path: self.state_dir.clone(),
                        reason: "state directory path contains unsupported component".into(),
                    });
                }
            }
        }
        if parts.is_empty() {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: "state directory must not be filesystem root".into(),
            });
        }
        Ok(parts)
    }

    const fn is_live_dir_nlink(nlink: u64) -> bool {
        nlink >= 1
    }

    const fn is_ancestor_safe_against_substitution(
        ancestor_uid: u32,
        ancestor_mode: u32,
        euid: u32,
    ) -> bool {
        let mode = ancestor_mode & 0o7777;
        let trusted_owner = ancestor_uid == euid || ancestor_uid == 0;
        let group_or_other_writable = (mode & 0o022) != 0;
        let sticky = (mode & 0o1000) != 0;
        trusted_owner && (!group_or_other_writable || sticky)
    }

    fn validate_ancestor_safe_against_substitution(
        &self,
        ancestor_stat: &rustix::fs::Stat,
        ancestor_label: &str,
    ) -> Result<()> {
        let euid = geteuid().as_raw();
        #[allow(clippy::unnecessary_cast)]
        let mode = (ancestor_stat.st_mode as u32) & 0o7777;
        if !Self::is_ancestor_safe_against_substitution(ancestor_stat.st_uid, mode, euid) {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: format!(
                    "ancestor directory {ancestor_label:?} permits entry substitution (uid={}, mode={mode:04o}, euid={euid})",
                    ancestor_stat.st_uid
                ),
            });
        }
        Ok(())
    }

    fn validate_state_dir_stat(&self, st: &rustix::fs::Stat) -> Result<()> {
        if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: "state path is not a directory".into(),
            });
        }
        let euid = geteuid().as_raw();
        if st.st_uid != euid {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: format!(
                    "state directory must be owned by effective uid {euid} (found {})",
                    st.st_uid
                ),
            });
        }
        #[allow(clippy::unnecessary_cast)]
        let mode = (st.st_mode as u32) & 0o7777;
        if mode != 0o700 {
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: format!("state directory must have exact mode 0700 (found {mode:04o})"),
            });
        }
        Ok(())
    }

    fn validate_lock_stat(&self, st: &rustix::fs::Stat) -> Result<()> {
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(ControllerError::UnsafeStatePath {
                path: self.lock_path.clone(),
                reason: "controller lock path must be a regular file".into(),
            });
        }
        let euid = geteuid().as_raw();
        if st.st_uid != euid {
            return Err(ControllerError::UnsafeStatePath {
                path: self.lock_path.clone(),
                reason: format!(
                    "controller lock file must be owned by effective uid {euid} (found {})",
                    st.st_uid
                ),
            });
        }
        #[allow(clippy::unnecessary_cast)]
        if st.st_nlink as u64 != 1 {
            return Err(ControllerError::UnsafeStatePath {
                path: self.lock_path.clone(),
                reason: format!(
                    "controller lock file must not be hard-linked (st_nlink={})",
                    st.st_nlink
                ),
            });
        }
        #[allow(clippy::unnecessary_cast)]
        let mode = (st.st_mode as u32) & 0o7777;
        if mode != 0o600 {
            return Err(ControllerError::UnsafeStatePath {
                path: self.lock_path.clone(),
                reason: format!(
                    "controller lock file must have exact mode 0600 (found {mode:04o})"
                ),
            });
        }
        #[allow(clippy::unnecessary_cast)]
        if st.st_size as u64 != 0 {
            return Err(ControllerError::UnsafeStatePath {
                path: self.lock_path.clone(),
                reason: format!(
                    "controller lock file must be 0 bytes (found {} bytes)",
                    st.st_size
                ),
            });
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn verify_no_extended_acl_id(
        &self,
        path: &Path,
        expected_id: InodeId,
        label: &str,
    ) -> Result<()> {
        let check_same_object = || -> Result<()> {
            let path_stat = rustix::fs::lstat(path).map_err(|err| {
                ControllerError::io(
                    format!("lstat {label} {}", path.display()),
                    std::io::Error::from_raw_os_error(err.raw_os_error()),
                )
            })?;
            #[allow(clippy::unnecessary_cast)]
            let path_id = (path_stat.st_dev as u64, path_stat.st_ino as u64);
            if path_id != expected_id {
                return Err(ControllerError::UnsafeStatePath {
                    path: self.state_dir.clone(),
                    reason: format!("{label} changed inode during extended ACL verification"),
                });
            }
            Ok(())
        };
        check_same_object()?;
        match exacl::getfacl(path, exacl::AclOption::SYMLINK_ACL) {
            Ok(entries) if !entries.is_empty() => {
                return Err(ControllerError::UnsafeStatePath {
                    path: self.state_dir.clone(),
                    reason: format!(
                        "{label} {} has Darwin extended ACL entries that may grant access beyond POSIX mode bits",
                        path.display()
                    ),
                });
            }
            Ok(_) => {}
            Err(err)
                if err.raw_os_error() == Some(rustix::io::Errno::NOTSUP.raw_os_error())
                    || err.raw_os_error() == Some(rustix::io::Errno::OPNOTSUPP.raw_os_error()) => {}
            Err(err) => {
                return Err(ControllerError::io(
                    format!("getfacl {label} {}", path.display()),
                    err,
                ));
            }
        }
        check_same_object()
    }

    #[cfg(not(target_os = "macos"))]
    fn verify_no_extended_acl_id(
        &self,
        _path: &Path,
        _expected_id: InodeId,
        _label: &str,
    ) -> Result<()> {
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn verify_no_extended_acl(&self, path: &Path, expected_fd: &File, label: &str) -> Result<()> {
        let fd_stat = fstat(expected_fd).map_err(|err| {
            ControllerError::io(
                format!("fstat {label} {}", path.display()),
                std::io::Error::from_raw_os_error(err.raw_os_error()),
            )
        })?;
        #[allow(clippy::unnecessary_cast)]
        let expected_id = (fd_stat.st_dev as u64, fd_stat.st_ino as u64);
        self.verify_no_extended_acl_id(path, expected_id, label)
    }

    #[cfg(not(target_os = "macos"))]
    fn verify_no_extended_acl(
        &self,
        _path: &Path,
        _expected_fd: &File,
        _label: &str,
    ) -> Result<()> {
        Ok(())
    }

    fn walk_state_dir(&self) -> Result<(File, Vec<InodeId>)> {
        let parts = self.validate_and_split_components()?;
        let mut cur_path = PathBuf::from("/");
        let mut cur_fd: File = open("/", ancestor_traversal_flags(), Mode::empty())
            .map(File::from)
            .map_err(|err| {
                ControllerError::io(
                    "open root directory /",
                    std::io::Error::from_raw_os_error(err.raw_os_error()),
                )
            })?;
        let root_stat = fstat(&cur_fd).map_err(|err| {
            ControllerError::io(
                "fstat root directory /",
                std::io::Error::from_raw_os_error(err.raw_os_error()),
            )
        })?;
        self.validate_ancestor_safe_against_substitution(&root_stat, "/")?;
        self.verify_no_extended_acl(&cur_path, &cur_fd, "root directory")?;

        let mut chain_ids = Vec::with_capacity(parts.len());
        let last_idx = parts.len() - 1;
        for (idx, seg) in parts.iter().enumerate() {
            let is_leaf = idx == last_idx;
            let next_flags = if is_leaf {
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY
            } else {
                ancestor_traversal_flags() | OFlags::NOFOLLOW
            };
            let next_fd: File = openat(&cur_fd, seg, next_flags, Mode::empty())
                .map(File::from)
                .map_err(|err| {
                    if err == rustix::io::Errno::LOOP || err == rustix::io::Errno::NOTDIR {
                        ControllerError::UnsafeStatePath {
                            path: self.state_dir.clone(),
                            reason: format!(
                                "path component {seg:?} must be a non-symlink directory"
                            ),
                        }
                    } else {
                        ControllerError::io(
                            format!("openat component {seg:?} of {}", self.state_dir.display()),
                            std::io::Error::from_raw_os_error(err.raw_os_error()),
                        )
                    }
                })?;

            let st = fstat(&next_fd).map_err(|err| {
                ControllerError::io(
                    format!("fstat component {seg:?} of {}", self.state_dir.display()),
                    std::io::Error::from_raw_os_error(err.raw_os_error()),
                )
            })?;
            cur_path.push(seg);
            if is_leaf {
                self.validate_state_dir_stat(&st)?;
                self.verify_no_extended_acl(&cur_path, &next_fd, "state directory")?;
            } else {
                if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                    return Err(ControllerError::UnsafeStatePath {
                        path: self.state_dir.clone(),
                        reason: format!("path component {seg:?} is not a directory"),
                    });
                }
                self.validate_ancestor_safe_against_substitution(&st, seg)?;
                self.verify_no_extended_acl(&cur_path, &next_fd, "ancestor directory")?;
            }
            #[allow(clippy::unnecessary_cast)]
            chain_ids.push((st.st_dev as u64, st.st_ino as u64));
            cur_fd = next_fd;
        }
        Ok((cur_fd, chain_ids))
    }

    fn open_or_create_lock_file(&self, dir_fd: &File) -> Result<(File, InodeId)> {
        match statat(dir_fd, CONTROLLER_LOCK_FILENAME, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(pre_stat) => {
                self.validate_lock_stat(&pre_stat)?;
                let lock_file: File = openat(
                    dir_fd,
                    CONTROLLER_LOCK_FILENAME,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map(File::from)
                .map_err(|err| {
                    if err == rustix::io::Errno::LOOP || err == rustix::io::Errno::NXIO {
                        ControllerError::UnsafeStatePath {
                            path: self.lock_path.clone(),
                            reason: "controller lock file must be a regular non-symlink file"
                                .into(),
                        }
                    } else {
                        ControllerError::io(
                            format!("openat existing lock file {}", self.lock_path.display()),
                            std::io::Error::from_raw_os_error(err.raw_os_error()),
                        )
                    }
                })?;
                let post_stat = fstat(&lock_file).map_err(|err| {
                    ControllerError::io(
                        format!("fstat existing lock file {}", self.lock_path.display()),
                        std::io::Error::from_raw_os_error(err.raw_os_error()),
                    )
                })?;
                self.validate_lock_stat(&post_stat)?;
                #[allow(clippy::unnecessary_cast)]
                let pre_id = (pre_stat.st_dev as u64, pre_stat.st_ino as u64);
                #[allow(clippy::unnecessary_cast)]
                let post_id = (post_stat.st_dev as u64, post_stat.st_ino as u64);
                if pre_id != post_id {
                    return Err(ControllerError::UnsafeStatePath {
                        path: self.lock_path.clone(),
                        reason: "controller lock inode changed during open".into(),
                    });
                }
                self.verify_no_extended_acl(&self.lock_path, &lock_file, "lock file")?;
                Ok((lock_file, post_id))
            }
            Err(rustix::io::Errno::NOENT) => {
                // Under the already-held exclusive `flock(&dir_fd)`, reclaim any orphaned 0-byte
                // owner-only regular staging file from an interrupted prior startup so repeated
                // startup kills can never leak inodes.
                match statat(dir_fd, STAGING_LOCK_FILENAME, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stale_st) => {
                        #[allow(clippy::unnecessary_cast)]
                        let stale_mode = (stale_st.st_mode as u32) & 0o7777;
                        #[allow(clippy::unnecessary_cast)]
                        let safe_stale = FileType::from_raw_mode(stale_st.st_mode)
                            == FileType::RegularFile
                            && stale_st.st_uid == geteuid().as_raw()
                            && (stale_st.st_nlink as u64) == 1
                            && (stale_st.st_size as u64) == 0
                            && (stale_mode & !0o600) == 0;
                        if !safe_stale {
                            return Err(ControllerError::UnsafeStatePath {
                                path: self.state_dir.join(STAGING_LOCK_FILENAME),
                                reason: "unexpected non-empty, widened-mode, linked, or foreign staging lock path in state directory".into(),
                            });
                        }
                        #[allow(clippy::unnecessary_cast)]
                        let stale_id = (stale_st.st_dev as u64, stale_st.st_ino as u64);
                        self.verify_no_extended_acl_id(
                            &self.state_dir.join(STAGING_LOCK_FILENAME),
                            stale_id,
                            "staging lock file",
                        )?;
                        unlinkat(dir_fd, STAGING_LOCK_FILENAME, AtFlags::empty()).map_err(
                            |err| {
                                ControllerError::io(
                                    format!("remove orphaned staging lock {STAGING_LOCK_FILENAME}"),
                                    std::io::Error::from_raw_os_error(err.raw_os_error()),
                                )
                            },
                        )?;
                    }
                    Err(rustix::io::Errno::NOENT) => {}
                    Err(err) => {
                        return Err(ControllerError::io(
                            format!("statat staging lock {STAGING_LOCK_FILENAME}"),
                            std::io::Error::from_raw_os_error(err.raw_os_error()),
                        ));
                    }
                }
                let lock_file: File = openat(
                    dir_fd,
                    STAGING_LOCK_FILENAME,
                    OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::RDWR
                        | OFlags::NOFOLLOW
                        | OFlags::NONBLOCK
                        | OFlags::CLOEXEC,
                    Mode::from_raw_mode(0o600),
                )
                .map(File::from)
                .map_err(|err| {
                    ControllerError::io(
                        format!("create staging lock file {STAGING_LOCK_FILENAME}"),
                        std::io::Error::from_raw_os_error(err.raw_os_error()),
                    )
                })?;
                // Normalize mode to exact `0600` on our brand-new unpublished staging descriptor
                // so restrictive service umasks (e.g. `0277`) do not break first startup.
                if let Err(err) = fchmod(&lock_file, Mode::from_raw_mode(0o600)) {
                    drop(lock_file);
                    let _ = unlinkat(dir_fd, STAGING_LOCK_FILENAME, AtFlags::empty());
                    return Err(ControllerError::io(
                        format!("fchmod staging lock file {STAGING_LOCK_FILENAME} to 0600"),
                        std::io::Error::from_raw_os_error(err.raw_os_error()),
                    ));
                }
                let st = match fstat(&lock_file) {
                    Ok(st) => st,
                    Err(err) => {
                        drop(lock_file);
                        let _ = unlinkat(dir_fd, STAGING_LOCK_FILENAME, AtFlags::empty());
                        return Err(ControllerError::io(
                            format!("fstat staging lock file {STAGING_LOCK_FILENAME}"),
                            std::io::Error::from_raw_os_error(err.raw_os_error()),
                        ));
                    }
                };
                if let Err(err) = self.validate_lock_stat(&st) {
                    drop(lock_file);
                    let _ = unlinkat(dir_fd, STAGING_LOCK_FILENAME, AtFlags::empty());
                    return Err(err);
                }
                let stage_path = self.state_dir.join(STAGING_LOCK_FILENAME);
                if let Err(err) =
                    self.verify_no_extended_acl(&stage_path, &lock_file, "staging lock file")
                {
                    drop(lock_file);
                    let _ = unlinkat(dir_fd, STAGING_LOCK_FILENAME, AtFlags::empty());
                    return Err(err);
                }
                // rustix 1.x exposes RenameFlags::NOREPLACE on both Linux (RENAME_NOREPLACE)
                // and macOS (RENAME_EXCL) for atomic non-replacing publication.
                if let Err(err) = renameat_with(
                    dir_fd,
                    STAGING_LOCK_FILENAME,
                    dir_fd,
                    CONTROLLER_LOCK_FILENAME,
                    RenameFlags::NOREPLACE,
                ) {
                    drop(lock_file);
                    let _ = unlinkat(dir_fd, STAGING_LOCK_FILENAME, AtFlags::empty());
                    return Err(ControllerError::io(
                        format!("publish {STAGING_LOCK_FILENAME} -> {CONTROLLER_LOCK_FILENAME}"),
                        std::io::Error::from_raw_os_error(err.raw_os_error()),
                    ));
                }
                #[allow(clippy::unnecessary_cast)]
                Ok((lock_file, (st.st_dev as u64, st.st_ino as u64)))
            }
            Err(err) => Err(ControllerError::io(
                format!("statat lock file {}", self.lock_path.display()),
                std::io::Error::from_raw_os_error(err.raw_os_error()),
            )),
        }
    }

    fn verify_anchored_identity(&self, held: &HeldLock) -> bool {
        if held.owner_pid != std::process::id() {
            return false;
        }
        let Ok(held_dir_stat) = fstat(&held.dir_fd) else {
            return false;
        };
        if self.validate_state_dir_stat(&held_dir_stat).is_err() {
            return false;
        }
        #[allow(clippy::unnecessary_cast)]
        if !Self::is_live_dir_nlink(held_dir_stat.st_nlink as u64) {
            return false;
        }
        #[allow(clippy::unnecessary_cast)]
        let held_dir_id = (held_dir_stat.st_dev as u64, held_dir_stat.st_ino as u64);
        if held.ancestor_ids.last().copied() != Some(held_dir_id) {
            return false;
        }

        let Ok(held_lock_stat) = fstat(&held.lock_file) else {
            return false;
        };
        if self.validate_lock_stat(&held_lock_stat).is_err() {
            return false;
        }
        #[allow(clippy::unnecessary_cast)]
        let held_lock_id = (held_lock_stat.st_dev as u64, held_lock_stat.st_ino as u64);
        if held_lock_id != held.lock_id {
            return false;
        }

        let Ok((cur_dir_fd, cur_chain)) = self.walk_state_dir() else {
            return false;
        };
        if cur_chain != held.ancestor_ids {
            return false;
        }
        let Ok(cur_lock_stat) = statat(
            &cur_dir_fd,
            CONTROLLER_LOCK_FILENAME,
            AtFlags::SYMLINK_NOFOLLOW,
        ) else {
            return false;
        };
        if self.validate_lock_stat(&cur_lock_stat).is_err() {
            return false;
        }
        #[allow(clippy::unnecessary_cast)]
        let cur_lock_id = (cur_lock_stat.st_dev as u64, cur_lock_stat.st_ino as u64);
        if cur_lock_id != held.lock_id {
            return false;
        }
        self.verify_no_extended_acl(&self.lock_path, &held.lock_file, "lock file")
            .is_ok()
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
impl LeaderElector for SingleNodeElector {
    fn acquire(&self) -> Result<LeadershipLease> {
        let mut guard = self.state.lock().expect("elector mutex poisoned");
        if let Some(ref held) = guard.held {
            if !guard.revoked && self.verify_anchored_identity(held) {
                return Ok(LeadershipLease {
                    lock_handle: guard.handle,
                });
            }
            guard.revoked = true;
            return Err(ControllerError::LeadershipLost {
                expected_handle: guard.handle,
                active: false,
            });
        }
        let (dir_fd, ancestor_ids) = self.walk_state_dir()?;
        flock(&dir_fd, FlockOperation::NonBlockingLockExclusive).map_err(|err| {
            if err == rustix::io::Errno::WOULDBLOCK || err == rustix::io::Errno::AGAIN {
                ControllerError::LockContention {
                    path: self.state_dir.clone(),
                }
            } else {
                ControllerError::io(
                    format!("flock state dir {}", self.state_dir.display()),
                    std::io::Error::from_raw_os_error(err.raw_os_error()),
                )
            }
        })?;
        let (lock_file, lock_id) = self.open_or_create_lock_file(&dir_fd)?;
        flock(&lock_file, FlockOperation::NonBlockingLockExclusive).map_err(|err| {
            if err == rustix::io::Errno::WOULDBLOCK || err == rustix::io::Errno::AGAIN {
                ControllerError::LockContention {
                    path: self.lock_path.clone(),
                }
            } else {
                ControllerError::io(
                    format!("flock {}", self.lock_path.display()),
                    std::io::Error::from_raw_os_error(err.raw_os_error()),
                )
            }
        })?;

        let held = HeldLock {
            dir_fd,
            lock_file,
            ancestor_ids,
            lock_id,
            owner_pid: std::process::id(),
        };
        if !self.verify_anchored_identity(&held) {
            drop(held);
            return Err(ControllerError::UnsafeStatePath {
                path: self.state_dir.clone(),
                reason: "state directory or lock file changed during lock acquisition".into(),
            });
        }

        let handle = NEXT_LOCAL_HANDLE.fetch_add(1, Ordering::Relaxed);
        guard.handle = handle;
        guard.revoked = false;
        guard.held = Some(held);
        Ok(LeadershipLease {
            lock_handle: handle,
        })
    }

    fn assert_active(&self, expected_handle: u64) -> Result<()> {
        let mut guard = self.state.lock().expect("elector mutex poisoned");
        let Some(ref held) = guard.held else {
            return Err(ControllerError::LeadershipLost {
                expected_handle,
                active: false,
            });
        };
        if guard.revoked || !self.verify_anchored_identity(held) {
            guard.revoked = true;
            return Err(ControllerError::LeadershipLost {
                expected_handle,
                active: false,
            });
        }
        if guard.handle == expected_handle {
            Ok(())
        } else {
            Err(ControllerError::LeadershipLost {
                expected_handle,
                active: true,
            })
        }
    }

    fn current_handle(&self) -> Option<u64> {
        let mut guard = self.state.lock().expect("elector mutex poisoned");
        let held = guard.held.as_ref()?;
        if guard.revoked || !self.verify_anchored_identity(held) {
            guard.revoked = true;
            return None;
        }
        Some(guard.handle)
    }

    fn release(&self, expected_handle: u64) -> Result<()> {
        let mut guard = self.state.lock().expect("elector mutex poisoned");
        let Some(ref held) = guard.held else {
            return Ok(());
        };
        if held.owner_pid != std::process::id() {
            guard.revoked = true;
            guard.held = None;
            return Err(ControllerError::LeadershipLost {
                expected_handle,
                active: false,
            });
        }
        if guard.handle != expected_handle {
            if !guard.revoked && !self.verify_anchored_identity(held) {
                guard.revoked = true;
            }
            return Err(ControllerError::LeadershipLost {
                expected_handle,
                active: !guard.revoked,
            });
        }
        guard.held = None;
        guard.revoked = false;
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
/// Unsupported-platform fail-closed stub for [`SingleNodeElector`].
#[derive(Debug)]
pub struct SingleNodeElector {
    lock_path: PathBuf,
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
impl SingleNodeElector {
    /// Prepare a fail-closed elector stub for `state_dir`.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        let state_dir = state_dir.into();
        let lock_path = state_dir.join(CONTROLLER_LOCK_FILENAME);
        Self { lock_path }
    }

    /// Path to `<state_dir>/controller.lock`.
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
impl LeaderElector for SingleNodeElector {
    fn acquire(&self) -> Result<LeadershipLease> {
        Err(ControllerError::InvalidState(
            "SingleNodeElector requires Linux/Android or Apple POSIX support".into(),
        ))
    }

    fn assert_active(&self, expected_handle: u64) -> Result<()> {
        Err(ControllerError::LeadershipLost {
            expected_handle,
            active: false,
        })
    }

    fn current_handle(&self) -> Option<u64> {
        None
    }

    fn release(&self, _expected_handle: u64) -> Result<()> {
        Ok(())
    }
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android", target_os = "macos")
))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;
    use std::sync::{OnceLock, RwLock};

    fn umask_lock() -> &'static RwLock<()> {
        static LOCK: OnceLock<RwLock<()>> = OnceLock::new();
        LOCK.get_or_init(|| RwLock::new(()))
    }

    fn create_private_dir(path: &Path) {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        (dir, root)
    }

    #[test]
    fn single_node_elector_enforces_inode_exclusion_handle_release_and_drain_lock_on_revocation() {
        let _umask_read = umask_lock().read().unwrap();
        let (_dir, root) = canonical_tempdir();
        let state_dir = root.join("controller-state");
        assert!(matches!(
            SingleNodeElector::new(&state_dir).acquire().unwrap_err(),
            ControllerError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound
        ));
        create_private_dir(&state_dir);

        let elector_a = SingleNodeElector::new(&state_dir);
        let elector_b = SingleNodeElector::new(&state_dir);

        let lease_a = elector_a.acquire().unwrap();
        assert!(lease_a.lock_handle >= 1);
        assert_eq!(elector_a.current_handle(), Some(lease_a.lock_handle));
        elector_a.assert_active(lease_a.lock_handle).unwrap();
        assert_eq!(elector_a.acquire().unwrap(), lease_a);

        assert!(matches!(
            elector_b.acquire().unwrap_err(),
            ControllerError::LockContention { .. }
        ));

        let dir_mode = fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777;
        let lock_mode = fs::metadata(elector_a.lock_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(lock_mode, 0o600);
        assert_eq!(fs::metadata(elector_a.lock_path()).unwrap().len(), 0);

        assert!(matches!(
            elector_a.release(lease_a.lock_handle + 999),
            Err(ControllerError::LeadershipLost { active: true, .. })
        ));
        elector_a.assert_active(lease_a.lock_handle).unwrap();
        elector_a.release(lease_a.lock_handle).unwrap();

        let lease_b = elector_b.acquire().unwrap();
        assert_ne!(lease_b.lock_handle, lease_a.lock_handle);

        // Unlinking controller.lock revokes elector_b while retaining dir_fd flock until release.
        fs::remove_file(elector_b.lock_path()).unwrap();
        assert!(matches!(
            elector_b.assert_active(lease_b.lock_handle),
            Err(ControllerError::LeadershipLost { active: false, .. })
        ));
        assert_eq!(elector_b.current_handle(), None);
        assert!(matches!(
            elector_a.acquire().unwrap_err(),
            ControllerError::LockContention { .. }
        ));

        elector_b.release(lease_b.lock_handle).unwrap();
        let lease_a2 = elector_a.acquire().unwrap();
        elector_a.assert_active(lease_a2.lock_handle).unwrap();
        elector_a.release(lease_a2.lock_handle).unwrap();
    }

    #[test]
    fn single_node_elector_rejects_bad_paths_modes_fifos_hardlinks_symlinks_and_unsafe_ancestors() {
        // Serialize subprocess spawn (`mkfifo`) against sibling elector tests so a child in the
        // `fork -> exec` window cannot briefly hold another test's `O_CLOEXEC` lock descriptors.
        let _spawn_guard = umask_lock().write().unwrap();
        let (_dir, root) = canonical_tempdir();

        assert!(matches!(
            SingleNodeElector::new("").acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        assert!(matches!(
            SingleNodeElector::new("relative/state")
                .acquire()
                .unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        assert!(matches!(
            SingleNodeElector::new("/").acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        assert!(matches!(
            SingleNodeElector::new(format!("{}/", root.display()))
                .acquire()
                .unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        assert!(matches!(
            SingleNodeElector::new(root.join("bad\nnewline"))
                .acquire()
                .unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        assert!(matches!(
            SingleNodeElector::new(root.join(".").join("sub"))
                .acquire()
                .unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));

        let loose_dir = root.join("loose-dir");
        fs::create_dir(&loose_dir).unwrap();
        fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            SingleNodeElector::new(&loose_dir).acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        assert_eq!(
            fs::metadata(&loose_dir).unwrap().permissions().mode() & 0o777,
            0o755,
            "elector must never mutate pre-existing directory permissions"
        );

        let priv_dir = root.join("priv-dir");
        create_private_dir(&priv_dir);
        let loose_lock = priv_dir.join(CONTROLLER_LOCK_FILENAME);
        fs::write(&loose_lock, b"").unwrap();
        fs::set_permissions(&loose_lock, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            SingleNodeElector::new(&priv_dir).acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        assert_eq!(
            fs::metadata(&loose_lock).unwrap().permissions().mode() & 0o777,
            0o644,
            "elector must never mutate pre-existing lock permissions"
        );

        fs::set_permissions(&loose_lock, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&loose_lock, b"nonempty").unwrap();
        assert!(matches!(
            SingleNodeElector::new(&priv_dir).acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        fs::write(&loose_lock, b"").unwrap();
        let alias = priv_dir.join("lock-hardlink");
        fs::hard_link(&loose_lock, &alias).unwrap();
        assert!(matches!(
            SingleNodeElector::new(&priv_dir).acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        fs::remove_file(&alias).unwrap();
        fs::remove_file(&loose_lock).unwrap();

        let fifo_path = priv_dir.join(CONTROLLER_LOCK_FILENAME);
        let mkfifo_status =
            af_process::reap::status(Command::new("mkfifo").args(["-m", "0600"]).arg(&fifo_path))
                .unwrap();
        assert!(mkfifo_status.success());
        assert!(matches!(
            SingleNodeElector::new(&priv_dir).acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        fs::remove_file(&fifo_path).unwrap();

        let sym_target = root.join("sym-target");
        create_private_dir(&sym_target);
        let sym_dir = root.join("sym-dir");
        symlink(&sym_target, &sym_dir).unwrap();
        assert!(matches!(
            SingleNodeElector::new(&sym_dir).acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));

        let unsafe_gp = root.join("unsafe-grandparent");
        let safe_mid = unsafe_gp.join("mid");
        let leaf = safe_mid.join("state");
        fs::create_dir_all(&leaf).unwrap();
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&safe_mid, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&unsafe_gp, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            SingleNodeElector::new(&leaf).acquire().unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        fs::set_permissions(&unsafe_gp, fs::Permissions::from_mode(0o700)).unwrap();
        let elector = SingleNodeElector::new(&leaf);
        let lease = elector.acquire().unwrap();
        elector.release(lease.lock_handle).unwrap();

        assert!(SingleNodeElector::is_ancestor_safe_against_substitution(
            0, 0o1777, 1000
        ));
        assert!(!SingleNodeElector::is_ancestor_safe_against_substitution(
            2000, 0o1777, 1000
        ));
        assert!(!SingleNodeElector::is_ancestor_safe_against_substitution(
            1000, 0o770, 1000
        ));
    }

    #[test]
    fn single_node_elector_revokes_permanently_on_ancestor_swap_and_allows_immediate_failover_after_drop()
     {
        let _umask_read = umask_lock().read().unwrap();
        let (_dir, root) = canonical_tempdir();
        let ancestor = root.join("ancestor");
        let state_dir = ancestor.join("state");
        create_private_dir(&ancestor);
        create_private_dir(&state_dir);

        // Dropping an active elector (equivalent to process death) immediately allows failover.
        {
            let crashed = SingleNodeElector::new(&state_dir);
            let lease = crashed.acquire().unwrap();
            crashed.assert_active(lease.lock_handle).unwrap();
        }
        let failover = SingleNodeElector::new(&state_dir);
        let lease = failover.acquire().unwrap();
        failover.assert_active(lease.lock_handle).unwrap();

        // Writing bytes to an active zero-byte lock revokes leadership immediately.
        let non_empty_dir = root.join("non-empty-revoke");
        create_private_dir(&non_empty_dir);
        let e_ne = SingleNodeElector::new(&non_empty_dir);
        let lease_ne = e_ne.acquire().unwrap();
        fs::write(e_ne.lock_path(), b"x").unwrap();
        assert!(matches!(
            e_ne.assert_active(lease_ne.lock_handle),
            Err(ControllerError::LeadershipLost { active: false, .. })
        ));
        assert_eq!(e_ne.current_handle(), None);
        e_ne.release(lease_ne.lock_handle).unwrap();

        // Swapping an ancestor revokes the handle permanently even if swapped back.
        let moved = root.join("ancestor-moved");
        fs::rename(&ancestor, &moved).unwrap();
        create_private_dir(&ancestor);
        create_private_dir(&state_dir);
        assert!(matches!(
            failover.assert_active(lease.lock_handle),
            Err(ControllerError::LeadershipLost { active: false, .. })
        ));
        assert_eq!(failover.current_handle(), None);

        fs::remove_dir_all(&ancestor).unwrap();
        fs::rename(&moved, &ancestor).unwrap();
        assert!(matches!(
            failover.assert_active(lease.lock_handle),
            Err(ControllerError::LeadershipLost { active: false, .. })
        ));
        failover.release(lease.lock_handle).unwrap();
    }

    #[test]
    fn single_node_elector_supports_search_only_0111_ancestor_and_cleans_up_restrictive_umask() {
        let (_dir, root) = canonical_tempdir();
        {
            let _umask_read = umask_lock().read().unwrap();
            if geteuid().as_raw() != 0 {
                struct RestoreMode(PathBuf);
                impl Drop for RestoreMode {
                    fn drop(&mut self) {
                        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
                    }
                }
                let parent = root.join("search-only-parent");
                let state_dir = parent.join("state");
                create_private_dir(&parent);
                create_private_dir(&state_dir);
                let _restore = RestoreMode(parent.clone());
                fs::set_permissions(&parent, fs::Permissions::from_mode(0o111)).unwrap();

                let elector = SingleNodeElector::new(&state_dir);
                let lease = elector.acquire().unwrap();
                elector.assert_active(lease.lock_handle).unwrap();
                elector.release(lease.lock_handle).unwrap();
            }
        }

        // Under a restrictive service umask (0o277 -> openat would create 0o400), fchmod on the
        // brand-new unpublished staging descriptor normalizes mode to exact 0o600 so first startup
        // succeeds without failing or mutating any pre-existing file.
        let _umask_write = umask_lock().write().unwrap();
        let umask_dir = root.join("restrictive-umask-state");
        create_private_dir(&umask_dir);
        struct RestoreUmask(Mode);
        impl Drop for RestoreUmask {
            fn drop(&mut self) {
                let _ = rustix::process::umask(self.0);
            }
        }
        let prev = rustix::process::umask(Mode::from_raw_mode(0o277));
        let restore_umask = RestoreUmask(prev);
        let elector_umask = SingleNodeElector::new(&umask_dir);
        let lease_umask = elector_umask.acquire().unwrap();
        assert_eq!(
            fs::metadata(elector_umask.lock_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        elector_umask
            .assert_active(lease_umask.lock_handle)
            .unwrap();
        elector_umask.release(lease_umask.lock_handle).unwrap();
        drop(restore_umask);

        // Orphaned deterministic staging files (including mode 0000 from a kill under umask 0777
        // before fchmod) are reclaimed cleanly with zero inode leak; non-empty/widened decoys fail closed.
        for orphan_mode in [0o400u32, 0o000u32] {
            let orphan_dir = root.join(format!("orphaned-staging-lock-{orphan_mode:o}"));
            create_private_dir(&orphan_dir);
            let orphan_stage = orphan_dir.join(STAGING_LOCK_FILENAME);
            fs::write(&orphan_stage, b"").unwrap();
            fs::set_permissions(&orphan_stage, fs::Permissions::from_mode(orphan_mode)).unwrap();
            let e_orphan = SingleNodeElector::new(&orphan_dir);
            let lease_orphan = e_orphan.acquire().unwrap();
            assert!(!orphan_stage.exists());
            assert!(e_orphan.lock_path().exists());
            e_orphan.release(lease_orphan.lock_handle).unwrap();
        }

        let bad_stage_dir = root.join("bad-staging-decoy");
        create_private_dir(&bad_stage_dir);
        fs::write(bad_stage_dir.join(STAGING_LOCK_FILENAME), b"decoy").unwrap();
        assert!(matches!(
            SingleNodeElector::new(&bad_stage_dir)
                .acquire()
                .unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));

        let wide_stage_dir = root.join("wide-mode-staging-decoy");
        create_private_dir(&wide_stage_dir);
        let wide_stage_path = wide_stage_dir.join(STAGING_LOCK_FILENAME);
        fs::write(&wide_stage_path, b"").unwrap();
        fs::set_permissions(&wide_stage_path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(matches!(
            SingleNodeElector::new(&wide_stage_dir)
                .acquire()
                .unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        assert!(
            wide_stage_path.exists(),
            "widened-mode staging file must fail closed without deletion"
        );
    }

    #[test]
    fn single_node_elector_child_lock_holder_helper() {
        let Ok(dir) = std::env::var("AF_ELECTOR_CHILD_LOCK_DIR") else {
            return;
        };
        use std::io::Write;
        let elector = SingleNodeElector::new(dir);
        let _lease = elector.acquire().expect("child acquire");
        let mut out = std::io::stdout().lock();
        writeln!(out, "READY").unwrap();
        out.flush().unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    #[test]
    fn single_node_elector_fails_over_immediately_after_sigkill_process_death() {
        // Serialize process spawn against sibling elector tests so a child in the
        // `fork -> exec` window cannot briefly hold another test's `O_CLOEXEC` lock
        // descriptor across an immediate `release() -> acquire()` handoff.
        let _spawn_guard = umask_lock().write().unwrap();
        let (_dir, root) = canonical_tempdir();
        let state_dir = root.join("sigkill-failover-state");
        create_private_dir(&state_dir);

        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = af_process::reap::wait(&mut child);
                }
            }
        }

        let exe = std::env::current_exe().unwrap();
        let child = Command::new(exe)
            .args([
                "--exact",
                "elector::tests::single_node_elector_child_lock_holder_helper",
                "--nocapture",
            ])
            .env("AF_ELECTOR_CHILD_LOCK_DIR", &state_dir)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn child lock holder");
        let mut child_guard = ChildGuard(Some(child));
        let stdout = child_guard.0.as_mut().unwrap().stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Err("child exited before acquiring lock"));
                        break;
                    }
                    Ok(_) => {
                        if line.trim() == "READY" {
                            let _ = tx.send(Ok(()));
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(Err("failed reading child stdout"));
                        break;
                    }
                }
            }
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("timed out waiting for child lock holder to print READY")
            .expect("child failed before signaling READY");
        assert!(matches!(
            SingleNodeElector::new(&state_dir).acquire().unwrap_err(),
            ControllerError::LockContention { .. }
        ));

        let mut child = child_guard.0.take().unwrap();
        child.kill().unwrap();
        let status = af_process::reap::wait(&mut child).unwrap();
        let _ = reader_thread.join();
        assert!(!status.success());

        let failover = SingleNodeElector::new(&state_dir);
        let lease = failover
            .acquire()
            .expect("failover must succeed immediately after SIGKILL without Drop");
        failover.assert_active(lease.lock_handle).unwrap();
        failover.release(lease.lock_handle).unwrap();
    }

    #[test]
    fn single_node_elector_retains_exclusivity_when_inherited_ofd_copy_drops() {
        let _umask_read = umask_lock().read().unwrap();
        let (_dir, root) = canonical_tempdir();
        let state_dir = root.join("fork-drop-state");
        create_private_dir(&state_dir);

        let parent = SingleNodeElector::new(&state_dir);
        let lease = parent.acquire().unwrap();

        // Simulate an un-exec'd `fork()` child inheriting the parent's open file descriptions,
        // cached handle, and `owner_pid` (distinct from the child's current PID).
        let inherited_child_elector = {
            let guard = parent.state.lock().unwrap();
            let held = guard.held.as_ref().expect("parent holds active lock");
            SingleNodeElector {
                state_dir: state_dir.clone(),
                lock_path: parent.lock_path.clone(),
                state: Mutex::new(SingleNodeLockState {
                    handle: guard.handle,
                    revoked: false,
                    held: Some(HeldLock {
                        lock_file: held.lock_file.try_clone().unwrap(),
                        dir_fd: held.dir_fd.try_clone().unwrap(),
                        ancestor_ids: held.ancestor_ids.clone(),
                        lock_id: held.lock_id,
                        owner_pid: held.owner_pid.wrapping_add(1),
                    }),
                }),
            }
        };

        // The forked child must NOT pass `assert_active`, `current_handle`, or `acquire` using
        // the parent's inherited handle and open file descriptions.
        assert!(matches!(
            inherited_child_elector.assert_active(lease.lock_handle),
            Err(ControllerError::LeadershipLost { active: false, .. })
        ));
        assert_eq!(inherited_child_elector.current_handle(), None);
        assert!(matches!(
            inherited_child_elector.acquire(),
            Err(ControllerError::LeadershipLost { active: false, .. })
        ));
        assert!(matches!(
            inherited_child_elector.release(lease.lock_handle),
            Err(ControllerError::LeadershipLost { active: false, .. })
        ));
        drop(inherited_child_elector);

        // Dropping the inherited child elector and its OFD copies must NOT unlock the parent's flocks.
        parent.assert_active(lease.lock_handle).unwrap();
        assert!(matches!(
            SingleNodeElector::new(&state_dir).acquire().unwrap_err(),
            ControllerError::LockContention { .. }
        ));

        // Once the parent closes its descriptors (the last references to the OFDs), failover works.
        parent.release(lease.lock_handle).unwrap();
        let successor = SingleNodeElector::new(&state_dir);
        let next_lease = successor
            .acquire()
            .expect("successor acquires cleanly once parent closes final lock descriptors");
        successor.assert_active(next_lease.lock_handle).unwrap();
        successor.release(next_lease.lock_handle).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn single_node_elector_rejects_and_revokes_on_darwin_extended_acl() {
        let _umask_read = umask_lock().read().unwrap();
        let (_dir, root) = canonical_tempdir();
        let acl_entry = exacl::AclEntry::allow_group(
            "everyone",
            exacl::Perm::READ | exacl::Perm::WRITE,
            Some(exacl::Flag::empty()),
        );

        let acl_state_dir = root.join("acl-state");
        create_private_dir(&acl_state_dir);
        exacl::setfacl(
            &[&acl_state_dir],
            std::slice::from_ref(&acl_entry),
            exacl::AclOption::SYMLINK_ACL,
        )
        .unwrap();
        assert!(matches!(
            SingleNodeElector::new(&acl_state_dir)
                .acquire()
                .unwrap_err(),
            ControllerError::UnsafeStatePath { .. }
        ));
        exacl::setfacl(&[&acl_state_dir], &[], exacl::AclOption::SYMLINK_ACL).unwrap();

        let elector = SingleNodeElector::new(&acl_state_dir);
        let lease = elector.acquire().unwrap();
        exacl::setfacl(
            &[elector.lock_path()],
            std::slice::from_ref(&acl_entry),
            exacl::AclOption::SYMLINK_ACL,
        )
        .unwrap();
        assert!(matches!(
            elector.assert_active(lease.lock_handle),
            Err(ControllerError::LeadershipLost { .. })
        ));
        elector.release(lease.lock_handle).unwrap();
    }

    #[test]
    fn single_node_elector_release_with_stale_handle_revalidates_unlinked_lock() {
        let _umask_read = umask_lock().read().unwrap();
        let (_dir, root) = canonical_tempdir();
        let state_dir = root.join("stale-release-state");
        create_private_dir(&state_dir);

        let elector = SingleNodeElector::new(&state_dir);
        let lease = elector.acquire().unwrap();
        std::fs::remove_file(elector.lock_path()).unwrap();

        let stale_handle = lease.lock_handle.wrapping_add(1);
        let err = elector.release(stale_handle).unwrap_err();
        assert!(matches!(
            err,
            ControllerError::LeadershipLost {
                expected_handle,
                active: false,
            } if expected_handle == stale_handle
        ));
        // Directory lock remains held until the matching handle releases it.
        assert!(matches!(
            SingleNodeElector::new(&state_dir).acquire().unwrap_err(),
            ControllerError::LockContention { .. }
        ));
        elector.release(lease.lock_handle).unwrap();
    }
}
