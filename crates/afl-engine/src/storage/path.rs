use super::{Error, Result};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

pub(super) const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];
const DIRECTORY: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

pub(super) struct Location {
    pub(super) path: PathBuf,
    pub(super) directory: File,
    name: OsString,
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
        let mut physical = PathBuf::from("/");
        let root = open(physical.as_path(), DIRECTORY, Mode::empty()).map_err(io::Error::from)?;
        let mut directory = root;
        for component in parent.components().skip(1) {
            check_directory(&fstat(&directory).map_err(io::Error::from)?, false)?;
            #[cfg(target_os = "macos")]
            if physical == Path::new("/") && macos_system_alias(&directory, component.as_os_str())?
            {
                directory = openat(&directory, "private", DIRECTORY, Mode::empty())
                    .map_err(io::Error::from)?;
                check_directory(&fstat(&directory).map_err(io::Error::from)?, false)?;
                physical.push("private");
            }
            directory = openat(&directory, component.as_os_str(), DIRECTORY, Mode::empty())
                .map_err(io::Error::from)?;
            match component {
                Component::ParentDir => {
                    physical.pop();
                }
                _ => physical.push(component.as_os_str()),
            }
        }
        // SQLite opens by name for the lifetime of the connection. Exclude
        // directories other users can rename in, and mutable shared Store parents.
        check_directory(&fstat(&directory).map_err(io::Error::from)?, true)?;
        physical.push(name);
        check_length(&physical)?;
        Ok(Self {
            path: physical,
            directory: File::from(directory),
            name: name.into(),
        })
    }

    pub(super) fn stat(&self, suffix: &str) -> Result<Option<FileStat>> {
        let mut name = self.name.clone();
        name.push(suffix);
        match fstatat(
            &self.directory,
            name.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::ENOENT) => Ok(None),
            Err(err) => Err(io::Error::from(err).into()),
        }
    }

    pub(super) fn read_main(&self) -> Result<File> {
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        Ok(
            openat(&self.directory, self.name.as_os_str(), flags, Mode::empty())
                .map_err(io::Error::from)?
                .into(),
        )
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
