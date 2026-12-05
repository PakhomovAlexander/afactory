use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read},
    path::Path,
};

use rustix::fs::{Mode, OFlags, openat};

use super::{Result, package_error};

#[derive(Clone, Ord, PartialOrd, Eq, PartialEq)]
pub(super) struct Relative(Vec<OsString>);

impl Relative {
    pub(super) fn name(name: impl Into<OsString>) -> Self {
        Self(vec![name.into()])
    }

    pub(super) fn import(specifier: &str) -> Result<Self> {
        Self::parse(specifier.strip_prefix("./").expect("relative import"))
    }

    pub(super) fn parse(path: &str) -> Result<Self> {
        if path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
            || path.contains(['\\', '\0', ':'])
        {
            return Err(package_error(format!("invalid relative path `{path}`")));
        }
        Ok(Self(path.split('/').map(OsString::from).collect()))
    }

    pub(super) fn sibling(&self, path: &Self) -> Self {
        let mut parts = self.0[..self.0.len() - 1].to_vec();
        parts.extend_from_slice(&path.0);
        Self(parts)
    }
}

impl std::fmt::Display for Relative {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, part) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("/")?;
            }
            write!(f, "{}", part.to_string_lossy())?;
        }
        Ok(())
    }
}

pub(super) struct Directory(File);

pub(super) fn entry(path: &Path) -> io::Result<(Directory, Relative)> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a source filename"))?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok((Directory(dir.into()), Relative::name(name)))
}

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
pub(super) const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;

>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
impl Directory {
    pub(super) fn file(&self, path: &Relative) -> io::Result<File> {
        let (leaf, parents) = path.0.split_last().expect("non-empty path");
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = self.0.try_clone()?;
        for parent in parents {
            dir = openat(&dir, parent, flags | OFlags::DIRECTORY, Mode::empty())?.into();
        }
        let file: File = openat(&dir, leaf, flags | OFlags::NONBLOCK, Mode::empty())?.into();
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a regular file",
            ));
        }
        Ok(file)
    }

    pub(super) fn text(&self, path: &Relative) -> io::Result<String> {
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        const MAX_BYTES: u64 = 8 * 1024 * 1024;
        let mut text = String::new();
        let size = self
            .file(path)?
            .take(MAX_BYTES + 1)
            .read_to_string(&mut text)?;
        if size as u64 > MAX_BYTES {
=======
        let mut text = String::new();
        let size = self
            .file(path)?
            .take(MAX_TEXT_BYTES as u64 + 1)
            .read_to_string(&mut text)?;
        if size > MAX_TEXT_BYTES {
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "AFL text exceeds 8 MiB",
            ));
        }
        Ok(text)
    }
}
