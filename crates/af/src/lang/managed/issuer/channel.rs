//! One monotonic deadline for connect, wake and acknowledgement. A stalled
//! activation queue must never strand the runner holding its launch lock.
use super::*;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net::{self, AddressFamily, SocketAddrUnix, SocketType},
};
use std::{
    io,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(super) struct Channel {
    pub(super) socket: UnixStream,
    deadline: Instant,
}

impl Channel {
    pub(super) fn new(socket: UnixStream) -> Result<Self> {
        socket.set_nonblocking(true).map_err(|_| UNAVAILABLE)?;
        Ok(Self {
            socket,
            deadline: Instant::now() + Duration::from_secs(5),
        })
    }

    pub(super) fn connect(path: &Path) -> Result<Self> {
        let address = SocketAddrUnix::new(path).map_err(|_| UNAVAILABLE)?;
        #[cfg(target_os = "linux")]
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            net::SocketFlags::CLOEXEC,
            None,
        )
        .map_err(|_| UNAVAILABLE)?;
        #[cfg(not(target_os = "linux"))]
        let fd = {
            let fd = net::socket(AddressFamily::UNIX, SocketType::STREAM, None)
                .map_err(|_| UNAVAILABLE)?;
            rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC).map_err(|_| UNAVAILABLE)?;
            fd
        };
        let channel = Self::new(UnixStream::from(fd))?;
        match net::connect(&channel.socket, &address) {
            Ok(()) => (),
            Err(Errno::INPROGRESS) => {
                channel.wait(PollFlags::OUT)?;
                if channel
                    .socket
                    .take_error()
                    .map_err(|_| UNAVAILABLE)?
                    .is_some()
                {
                    return Err(UNAVAILABLE);
                }
            }
            // Linux returns EAGAIN when the Unix accept queue is full.
            // No connection is in progress. Let recovery try again later.
            Err(_) => return Err(UNAVAILABLE),
        }
        Ok(channel)
    }

    fn wait(&self, flags: PollFlags) -> Result<()> {
        loop {
            let left = self
                .deadline
                .checked_duration_since(Instant::now())
                .ok_or(UNAVAILABLE)?;
            let timeout = Timespec::try_from(left).map_err(|_| UNAVAILABLE)?;
            match poll(&mut [PollFd::new(&self.socket, flags)], Some(&timeout)) {
                Ok(0) | Err(Errno::INTR) => continue,
                Ok(1) if Instant::now() < self.deadline => return Ok(()),
                _ => return Err(UNAVAILABLE),
            }
        }
    }

    fn transfer(
        &self,
        flags: PollFlags,
        length: usize,
        mut perform: impl FnMut(usize) -> io::Result<usize>,
    ) -> Result<()> {
        let mut offset = 0;
        while offset < length {
            self.wait(flags)?;
            match perform(offset) {
                Ok(0) => return Err(UNAVAILABLE),
                Ok(n) => offset += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => return Err(UNAVAILABLE),
            }
        }
        Ok(())
    }

    pub(super) fn send(&self, bytes: &[u8]) -> Result<()> {
        self.transfer(PollFlags::OUT, bytes.len(), |offset| {
            (&self.socket).write(&bytes[offset..])
        })
    }

    pub(super) fn receive(&self, bytes: &mut [u8]) -> Result<()> {
        self.transfer(PollFlags::IN, bytes.len(), |offset| {
            (&self.socket).read(&mut bytes[offset..])
        })
    }
}

#[test]
fn partial_request_and_late_acknowledgement_share_the_same_deadline() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let mut channel = Channel::new(socket).unwrap();
    peer.write_all(b"a").unwrap();
    channel.deadline = Instant::now() + Duration::from_millis(50);
    let mut bytes = [0; 2];
    assert_eq!(channel.receive(&mut bytes), Err(UNAVAILABLE));
    assert_eq!(bytes[0], b'a');
    // Even an immediately writable socket cannot start another timeout.
    assert_eq!(channel.send(b"b"), Err(UNAVAILABLE));
}
