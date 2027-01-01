//! Descriptor transfer on the private launch socket.

use crate::{
    Error, MAX_MOUNTS, ReleasePoint, hex,
    inference::ReleaseCheck,
    protocol::{MountHandle, MountTransport, VerifiedReadOnly, valid_digest},
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::unix::{fs::FileExt, net::UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MARKER: u8 = b'M';

/// Write framed RPC on the same connected descriptor used for descriptor transfer.
/// `UnixStream::write` uses `send` on Linux, which can be denied while `sendmsg`
/// on this private socket pair is available.
pub(crate) struct FrameWriter<'a>(pub(crate) &'a UnixStream);

impl Write for FrameWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        send(self.0, bytes, &mut SendAncillaryBuffer::default())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A pinned, already opened regular file. The host is responsible for ensuring the
/// underlying file remains immutable throughout the call. No path is sent to the worker.
pub struct UnixMount {
    name: String,
    digest: String,
    size_bytes: u64,
    artifact_ref: Option<String>,
    file: File,
}

impl UnixMount {
    pub fn bind(
        name: String,
        digest: String,
        size_bytes: u64,
        artifact_ref: Option<String>,
        file: File,
    ) -> Result<Self, Error> {
        if !(1..=128).contains(&name.len())
            || !valid_digest(&digest)
            || artifact_ref
                .as_ref()
                .is_some_and(|reference| !(1..=128).contains(&reference.len()))
        {
            return Err(Error::InvalidDeclaration);
        }
        check_file(&file, size_bytes)?;
        Ok(Self {
            name,
            digest,
            size_bytes,
            artifact_ref,
            file,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Read the exact immutable bytes for a host-local dispatch, without resolving a pathname.
    pub fn read_artifact(
        &self,
        name: &str,
        reference: &str,
        limit: usize,
        check_active: impl Fn() -> Result<(), Error>,
    ) -> Result<Vec<u8>, Error> {
        if self.name != name
            || self.artifact_ref.as_deref() != Some(reference)
            || self.digest != reference
            || self.size_bytes > limit as u64
        {
            return Err(Error::MountUnavailable);
        }
        check_file(&self.file, self.size_bytes)?;
        let mut bytes = vec![0; self.size_bytes as usize];
        let mut sha = Sha256::new();
        for (index, chunk) in bytes.chunks_mut(64 * 1024).enumerate() {
            check_active()?;
            self.file
                .read_exact_at(chunk, (index * 64 * 1024) as u64)
                .map_err(|_| Error::MountUnavailable)?;
            sha.update(chunk);
        }
        if self.digest != format!("sha256:{}", hex(&sha.finalize())) {
            return Err(Error::MountUnavailable);
        }
        Ok(bytes)
    }

    pub(crate) fn handle(
        &self,
        index: usize,
        check_active: impl Fn() -> Result<(), Error>,
    ) -> Result<MountHandle, Error> {
        check_file(&self.file, self.size_bytes)?;
        let mut sha = Sha256::new();
        let mut offset = 0;
        let mut buffer = [0; 64 * 1024];
        while offset < self.size_bytes {
            check_active()?;
            let chunk = (self.size_bytes - offset).min(buffer.len() as u64) as usize;
            self.file
                .read_exact_at(&mut buffer[..chunk], offset)
                .map_err(|_| Error::MountUnavailable)?;
            sha.update(&buffer[..chunk]);
            offset += chunk as u64;
        }
        if self.digest != format!("sha256:{}", hex(&sha.finalize())) {
            return Err(Error::MountUnavailable);
        }
        Ok(MountHandle {
            name: self.name.clone(),
            digest: self.digest.clone(),
            size_bytes: self.size_bytes,
            artifact_ref: self.artifact_ref.clone(),
            transport: MountTransport::UnixScmRightsFd {
                ancillary_index: index.try_into().map_err(|_| Error::InvalidDeclaration)?,
                verified_ro: VerifiedReadOnly,
            },
        })
    }
}

fn check_file(file: &File, size: u64) -> Result<(), Error> {
    let flags = fcntl_getfl(file).map_err(|_| Error::MountUnavailable)?;
    let metadata = file.metadata().map_err(|_| Error::MountUnavailable)?;
    if flags.intersection(OFlags::ACCMODE) != OFlags::RDONLY
        || !metadata.is_file()
        || metadata.len() != size
    {
        return Err(Error::MountUnavailable);
    }
    #[cfg(target_os = "linux")]
    if flags.contains(OFlags::PATH) {
        return Err(Error::MountUnavailable);
    }
    Ok(())
}

pub(crate) fn send_descriptors(socket: &UnixStream, mounts: &[UnixMount]) -> Result<(), Error> {
    if mounts.is_empty() {
        return Ok(());
    }
    let fds: Vec<_> = mounts.iter().map(|mount| mount.file.as_fd()).collect();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_MOUNTS))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    if !ancillary.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(Error::MountUnavailable);
    }
    match send(socket, &[MARKER], &mut ancillary) {
        Ok(1) => Ok(()),
        _ => Err(Error::MountUnavailable),
    }
}

fn send(
    socket: &UnixStream,
    bytes: &[u8],
    ancillary: &mut SendAncillaryBuffer<'_, '_, '_>,
) -> io::Result<usize> {
    Ok(sendmsg(
        socket,
        &[IoSlice::new(bytes)],
        ancillary,
        send_flags(socket)?,
    )?)
}

fn send_flags(_socket: &UnixStream) -> io::Result<SendFlags> {
    #[cfg(target_os = "macos")]
    rustix::net::sockopt::set_socket_nosigpipe(_socket, true)?;
    #[cfg(target_os = "linux")]
    let flags = SendFlags::NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = SendFlags::empty();
    Ok(flags)
}

// The reader and writer share a file description. Managed sockets use
// O_NONBLOCK on both halves, including platforms where MSG_DONTWAIT alone
// still lets a large Unix send wait on the peer.
pub(crate) struct ManagedReader<'a> {
    pub socket: &'a UnixStream,
    pub deadline: Instant,
    pub signals: &'a [&'a AtomicBool],
}

impl io::Read for ManagedReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.socket.set_nonblocking(true)?;
        loop {
            if self
                .signals
                .iter()
                .any(|signal| signal.load(Ordering::Acquire))
            {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            let left = self
                .deadline
                .checked_duration_since(Instant::now())
                .ok_or(io::ErrorKind::TimedOut)?;
            match self.socket.read(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                other => return other,
            }
            let timeout = Timespec::try_from(left.min(Duration::from_millis(50)))
                .map_err(|_| io::ErrorKind::InvalidInput)?;
            match poll(
                &mut [PollFd::new(self.socket, PollFlags::IN)],
                Some(&timeout),
            ) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

pub(crate) fn write_managed_frame(
    socket: &UnixStream,
    mut bytes: &[u8],
    acquire: &ReleaseCheck,
    point: ReleasePoint,
    deadline: Instant,
    signals: &[&AtomicBool],
) -> Result<(), Error> {
    socket.set_nonblocking(true).map_err(|_| Error::Frame)?;
    let flags = send_flags(socket).map_err(|_| Error::Frame)? | SendFlags::DONTWAIT;
    let remaining = || {
        if signals.iter().any(|signal| signal.load(Ordering::Acquire)) {
            return Err(Error::Cancelled);
        }
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or(Error::TimedOut)
    };
    while !bytes.is_empty() {
        let timeout = Timespec::try_from(remaining()?.min(Duration::from_millis(50)))
            .map_err(|_| Error::TimedOut)?;
        let writable = match poll(&mut [PollFd::new(socket, PollFlags::OUT)], Some(&timeout)) {
            Ok(count) => count != 0,
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return Err(Error::Frame),
        };
        // Never hold the authority lock while waiting for a stalled harness.
        // On a poll timeout, also notice withdrawal without requiring a drain.
        let _guard = acquire(if writable { point } else { ReleasePoint::Check })
            .ok_or(Error::PermitDenied)?;
        remaining()?;
        if !writable {
            continue;
        }
        let part = &bytes[..bytes.len().min(16 * 1024)];
        match sendmsg(
            socket,
            &[IoSlice::new(part)],
            &mut SendAncillaryBuffer::default(),
            flags,
        ) {
            Ok(0) => return Err(Error::Frame),
            Ok(n) => bytes = &bytes[n..],
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => continue,
            Err(_) => return Err(Error::Frame),
        }
    }
    Ok(())
}

/// Receive the descriptor list immediately after reading the call frame, in
/// `ancillary_index` order. Call before starting other threads or children.
pub fn receive_descriptors(
    socket: &UnixStream,
    mounts: &[MountHandle],
) -> Result<Vec<File>, Error> {
    if mounts.len() > MAX_MOUNTS {
        return Err(Error::MountUnavailable);
    }
    let mut sizes = Vec::new();
    for mount in mounts {
        match mount.transport {
            MountTransport::UnixScmRightsFd {
                ancillary_index, ..
            } if ancillary_index as usize == sizes.len() => sizes.push(mount.size_bytes),
            MountTransport::BrokerArtifactStream { .. } => {}
            _ => return Err(Error::MountUnavailable),
        }
    }
    if sizes.is_empty() {
        return Ok(Vec::new());
    }
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_MOUNTS))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let mut marker = [0];
    #[cfg(target_os = "linux")]
    let flags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = RecvFlags::empty();
    let received = recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut marker)],
        &mut ancillary,
        flags,
    )
    .map_err(|_| Error::MountUnavailable)?;
    let Some(RecvAncillaryMessage::ScmRights(rights)) = ancillary.drain().next() else {
        return Err(Error::MountUnavailable);
    };
    let files: Vec<_> = rights.map(File::from).collect();
    if received.bytes != 1
        || marker != [MARKER]
        || received.flags.contains(ReturnFlags::CTRUNC)
        || sizes.len() != files.len()
        || ancillary.drain().next().is_some()
    {
        return Err(Error::MountUnavailable);
    }
    for (file, size) in files.iter().zip(sizes) {
        fcntl_setfd(file, FdFlags::CLOEXEC).map_err(|_| Error::MountUnavailable)?;
        check_file(file, size)?;
    }
    Ok(files)
}
