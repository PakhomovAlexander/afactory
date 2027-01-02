//! One direct HTTP/1.1 POST on a fresh, authenticated connection. A subprocess
//! accepting a request before it connects cannot enforce withdrawal during TLS.
use super::{InferenceContext, ReleasePoint};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{self, AddressFamily, SocketType};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, pki_types::ServerName};
use std::{
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

pub(super) fn post(
    context: InferenceContext<'_>,
    bearer: &str,
    body: &str,
    limit: usize,
    sent: &mut bool,
) -> io::Result<Vec<u8>> {
    exchange(context, bearer, body, limit, || connect(context, sent))
}

fn exchange<S: Read + Write>(
    context: InferenceContext<'_>,
    bearer: &str,
    body: &str,
    limit: usize,
    setup: impl FnOnce() -> io::Result<S>,
) -> io::Result<Vec<u8>> {
    let endpoint = &context.binding.endpoint;
    let host = match endpoint.port {
        443 => endpoint.hostname.clone(),
        port => format!("{}:{port}", endpoint.hostname),
    };
    // The registered route and bearer are validated in HttpsInference::new.
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {bearer}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        endpoint.path,
        body.len()
    );
    let mut stream = setup()?;
    if !context.is_active() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    stream.write_all(request.as_bytes())?;
    stream.flush()?;
    response(BufReader::new(stream), limit)
}

fn connect<'a>(
    context: InferenceContext<'a>,
    sent: &'a mut bool,
) -> io::Result<StreamOwned<ClientConnection, Socket<'a>>> {
    let endpoint = &context.binding.endpoint;
    let name =
        ServerName::try_from(endpoint.hostname.clone()).map_err(|_| ErrorKind::InvalidInput)?;
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config =
        ClientConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.enable_early_data = false;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let mut tls = ClientConnection::new(config.into(), name).map_err(io::Error::other)?;
    let mut socket = Socket::connect(context)?;
    while tls.is_handshaking() || tls.wants_write() {
        if tls.complete_io(&mut socket)? == (0, 0) {
            return Err(ErrorKind::UnexpectedEof.into());
        }
    }
    // Early data is disabled. Finish all TLS setup traffic before recording
    // possible delivery of a POST. A failed setup alone sends no request.
    socket.request_sent = Some(sent);
    Ok(StreamOwned::new(tls, socket))
}

struct Socket<'a> {
    stream: TcpStream,
    context: InferenceContext<'a>,
    failed: bool,
    request_sent: Option<&'a mut bool>,
}

impl<'a> Socket<'a> {
    fn connect(context: InferenceContext<'a>) -> io::Result<Self> {
        let endpoint = &context.binding.endpoint;
        let address = SocketAddr::new(endpoint.address, endpoint.port);
        let family = if address.is_ipv4() {
            AddressFamily::INET
        } else {
            AddressFamily::INET6
        };
        #[cfg(target_os = "linux")]
        let fd = net::socket_with(family, SocketType::STREAM, net::SocketFlags::CLOEXEC, None)?;
        #[cfg(not(target_os = "linux"))]
        let fd = {
            let fd = net::socket(family, SocketType::STREAM, None)?;
            rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
            fd
        };
        let stream = TcpStream::from(fd);
        stream.set_nonblocking(true)?;
        let socket = Self {
            stream,
            context,
            failed: false,
            request_sent: None,
        };
        if !context.is_active() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        // The signed IP is the only destination. The name is used for TLS
        // authentication and Host, never for DNS or a proxy.
        match net::connect(&socket.stream, &address) {
            Ok(()) => (),
            Err(rustix::io::Errno::INPROGRESS) => {
                socket.wait(PollFlags::OUT)?;
                if let Some(error) = socket.stream.take_error()? {
                    return Err(error);
                }
            }
            Err(error) => return Err(error.into()),
        }
        Ok(socket)
    }

    fn wait(&self, flags: PollFlags) -> io::Result<()> {
        loop {
            if self.failed
                || self.context.cancellation.load(Ordering::Acquire)
                || self
                    .context
                    .release_check
                    .is_some_and(|check| check.is_closed())
            {
                return Err(ErrorKind::PermissionDenied.into());
            }
            let left = self
                .context
                .deadline
                .checked_duration_since(Instant::now())
                .ok_or(ErrorKind::TimedOut)?;
            let timeout = Timespec::try_from(left.min(Duration::from_millis(50)))
                .map_err(|_| ErrorKind::InvalidInput)?;
            match poll(&mut [PollFd::new(&self.stream, flags)], Some(&timeout)) {
                Ok(0) if !self.context.is_active() => {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                Ok(_) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn transfer(
        &mut self,
        flags: PollFlags,
        mut perform: impl FnMut(&mut TcpStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            self.wait(flags)?;
            // Recheck at each nonblocking wire write, including after a
            // blocked or partial send. A failed write permanently closes
            // admission even if the TLS stream tries to flush buffered data.
            let _guard = if flags == PollFlags::OUT {
                self.context
                    .acquire_at(if self.request_sent.is_some() {
                        ReleasePoint::Provider
                    } else {
                        ReleasePoint::Check
                    })
                    .map_err(|_| ErrorKind::PermissionDenied)?
            } else {
                None
            };
            match perform(&mut self.stream) {
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    continue;
                }
                Ok(n) if n > 0 && flags == PollFlags::OUT => {
                    if let Some(sent) = &mut self.request_sent {
                        **sent = true;
                    }
                    return Ok(n);
                }
                result => return result,
            }
        }
    }
}

impl Read for Socket<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.transfer(PollFlags::IN, |socket| socket.read(bytes))
    }
}

impl Write for Socket<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let result = self.transfer(PollFlags::OUT, |socket| socket.write(bytes));
        self.failed = result.is_err();
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.failed {
            Err(ErrorKind::PermissionDenied.into())
        } else {
            Ok(())
        }
    }
}

/// A response must have one unambiguous bounded framing. No redirects,
/// connection reuse, compression or close-delimited fallback.
fn response(mut reader: impl BufRead, limit: usize) -> io::Result<Vec<u8>> {
    const MAX_HEADER: usize = 32 * 1024;
    let mut head = Vec::new();
    loop {
        let n = reader
            .by_ref()
            .take((MAX_HEADER - head.len()) as u64)
            .read_until(b'\n', &mut head)?;
        if n < 2 || !head.ends_with(b"\r\n") {
            return Err(ErrorKind::InvalidData.into());
        }
        if n == 2 {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 96];
    let mut parsed = httparse::Response::new(&mut headers);
    if parsed.parse(&head) != Ok(httparse::Status::Complete(head.len()))
        || parsed.version != Some(1)
        || !matches!(parsed.code, Some(200..=299))
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut length = None;
    let mut chunked = false;
    for header in parsed.headers.iter() {
        if header.name.eq_ignore_ascii_case("content-length") {
            if length.is_some() || !header.value.iter().all(u8::is_ascii_digit) {
                return Err(ErrorKind::InvalidData.into());
            }
            length = Some(
                std::str::from_utf8(header.value)
                    .ok()
                    .and_then(|n| n.parse::<usize>().ok())
                    .ok_or(ErrorKind::InvalidData)?,
            );
        } else if header.name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !header.value.eq_ignore_ascii_case(b"chunked") {
                return Err(ErrorKind::InvalidData.into());
            }
            chunked = true;
        } else if header.name.eq_ignore_ascii_case("content-encoding")
            && !header.value.eq_ignore_ascii_case(b"identity")
        {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    match (length, chunked) {
        (Some(n), false) if n <= limit => {
            let mut bytes = vec![0; n];
            reader.read_exact(&mut bytes)?;
            Ok(bytes)
        }
        (None, true) => chunks(reader, limit),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

fn chunks(mut reader: impl BufRead, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        reader.by_ref().take(18).read_until(b'\n', &mut line)?;
        let digits = line.strip_suffix(b"\r\n").ok_or(ErrorKind::InvalidData)?;
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_hexdigit) {
            return Err(ErrorKind::InvalidData.into());
        }
        let n = std::str::from_utf8(digits)
            .ok()
            .and_then(|n| usize::from_str_radix(n, 16).ok())
            .filter(|n| *n <= limit - bytes.len())
            .ok_or(ErrorKind::InvalidData)?;
        let start = bytes.len();
        bytes.resize(start + n, 0);
        reader.read_exact(&mut bytes[start..])?;
        let mut end = [0; 2];
        reader.read_exact(&mut end)?;
        if end != *b"\r\n" {
            return Err(ErrorKind::InvalidData.into());
        }
        if n == 0 {
            return Ok(bytes);
        }
    }
}
