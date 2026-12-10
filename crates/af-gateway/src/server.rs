//! Isolated non-blocking async HTTP/1.1 reactor built on `mio`.

use crate::error::{GatewayError, Result};
use crate::http::{
    BodyFraming, ChunkedDecoder, HttpRequest, HttpResponse, MAX_CHUNK_TRAILER_BYTES, RequestHead,
    find_header_end, parse_request_head,
};
use crate::service::GatewayService;
use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Token, Waker};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const LISTENER_TOKEN: Token = Token(0);
const WAKE_TOKEN: Token = Token(1);
const FIRST_CONN_TOKEN: usize = 2;
const POLL_TICK_MS: u64 = 50;
const WORKER_THREADS: usize = 8;

/// Non-blocking `mio`-driven HTTP/1.1 daemon for `af-gateway`.
pub struct GatewayServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    service: GatewayService,
}

/// Handle to a running background `GatewayServer` event loop.
pub struct GatewayHandle {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    waker: Arc<Waker>,
    join: Option<JoinHandle<Result<()>>>,
}

impl GatewayHandle {
    /// Bound socket address of the live HTTP daemon.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Signal the async reactor to stop and wait for clean shutdown.
    pub fn shutdown(mut self) -> Result<()> {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.waker.wake();
        if let Some(handle) = self.join.take() {
            handle.join().map_err(|_| {
                GatewayError::Io(io::Error::other("af-gateway reactor thread panicked"))
            })??;
        }
        Ok(())
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.waker.wake();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl GatewayServer {
    /// Bind a non-blocking TCP listener at `addr`.
    pub fn bind(addr: SocketAddr, service: GatewayService) -> Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        Ok(Self {
            listener,
            local_addr,
            service,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Spawn the non-blocking `mio` event loop on a dedicated thread.
    pub fn spawn(self) -> Result<GatewayHandle> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN)?);
        let shutdown = Arc::new(AtomicBool::new(false));
        let local_addr = self.local_addr;

        let thread_shutdown = Arc::clone(&shutdown);
        let thread_waker = Arc::clone(&waker);
        let mut listener = self.listener;
        let service = self.service;

        let join = thread::Builder::new()
            .name("af-gateway-reactor".to_string())
            .spawn(move || {
                run_event_loop(poll, &mut listener, service, thread_shutdown, thread_waker)
            })?;

        Ok(GatewayHandle {
            local_addr,
            shutdown,
            waker,
            join: Some(join),
        })
    }

    /// Run the non-blocking `mio` event loop on the current thread until `shutdown` is set.
    pub fn run_until(mut self, shutdown: Arc<AtomicBool>) -> Result<()> {
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE_TOKEN)?);
        run_event_loop(poll, &mut self.listener, self.service, shutdown, waker)
    }
}

enum BodyState {
    ContentLength {
        expected: usize,
        buf: Vec<u8>,
    },
    Chunked {
        wire: Vec<u8>,
        decoder: ChunkedDecoder,
    },
}

enum ConnPhase {
    ReadHeaders {
        buf: Vec<u8>,
    },
    ReadBody {
        head: RequestHead,
        body_limit: usize,
        body: BodyState,
    },
    InFlight,
    WriteResponse {
        wire: Vec<u8>,
        written: usize,
    },
}

struct Connection {
    stream: TcpStream,
    phase: ConnPhase,
    deadline: Instant,
    registered: bool,
}

struct WorkerJob {
    token: Token,
    req: HttpRequest,
}

struct WorkerResult {
    token: Token,
    response: HttpResponse,
}

struct WorkerPool {
    job_tx: Option<SyncSender<WorkerJob>>,
    done_rx: mpsc::Receiver<WorkerResult>,
    workers: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    fn spawn(
        worker_count: usize,
        queue_capacity: usize,
        service: GatewayService,
        waker: Arc<Waker>,
    ) -> Result<Self> {
        let (job_tx, job_rx) = mpsc::sync_channel::<WorkerJob>(queue_capacity.max(1));
        let (done_tx, done_rx) = mpsc::channel::<WorkerResult>();
        let shared_rx = Arc::new(Mutex::new(job_rx));
        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let rx = Arc::clone(&shared_rx);
            let tx = done_tx.clone();
            let svc = service.clone();
            let wake = Arc::clone(&waker);
            let handle = thread::Builder::new()
                .name(format!("af-gateway-worker-{idx}"))
                .spawn(move || {
                    loop {
                        let next_job = {
                            let Ok(guard) = rx.lock() else {
                                break;
                            };
                            guard.recv()
                        };
                        let Ok(WorkerJob { token, req }) = next_job else {
                            break;
                        };
                        let response = svc.handle_request(&req);
                        if tx.send(WorkerResult { token, response }).is_err() {
                            break;
                        }
                        let _ = wake.wake();
                    }
                })?;
            workers.push(handle);
        }
        Ok(Self {
            job_tx: Some(job_tx),
            done_rx,
            workers,
        })
    }

    fn try_submit(&self, job: WorkerJob) -> bool {
        match &self.job_tx {
            Some(tx) => tx.try_send(job).is_ok(),
            None => false,
        }
    }

    fn shutdown(mut self) {
        self.job_tx.take();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn run_event_loop(
    mut poll: Poll,
    listener: &mut TcpListener,
    service: GatewayService,
    shutdown: Arc<AtomicBool>,
    waker: Arc<Waker>,
) -> Result<()> {
    poll.registry()
        .register(listener, LISTENER_TOKEN, Interest::READABLE)?;

    let max_connections = service.config().max_connections;
    let conn_timeout = Duration::from_millis(service.config().connection_timeout_ms);
    let pool = WorkerPool::spawn(
        WORKER_THREADS,
        max_connections.max(16),
        service.clone(),
        waker,
    )?;

    let mut events = Events::with_capacity(256);
    let mut connections: HashMap<Token, Connection> = HashMap::new();
    let mut next_token = FIRST_CONN_TOKEN;

    while !shutdown.load(Ordering::SeqCst) {
        if let Err(err) = poll.poll(&mut events, Some(Duration::from_millis(POLL_TICK_MS))) {
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            pool.shutdown();
            return Err(GatewayError::Io(err));
        }

        for event in events.iter() {
            match event.token() {
                WAKE_TOKEN => {
                    if shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                }
                LISTENER_TOKEN => loop {
                    match listener.accept() {
                        Ok((mut stream, _peer)) => {
                            if connections.len() >= max_connections {
                                let _ = stream.write_all(
                                    &HttpResponse::json(
                                        503,
                                        "Service Unavailable",
                                        b"{\"schema\":\"af-gateway/error@1\",\"code\":\"overloaded\",\"message\":\"connection limit reached\"}".to_vec(),
                                    )
                                    .to_wire_bytes(),
                                );
                                drop(stream);
                                continue;
                            }
                            while connections.contains_key(&Token(next_token)) {
                                next_token = next_token.wrapping_add(1).max(FIRST_CONN_TOKEN);
                            }
                            let token = Token(next_token);
                            next_token = next_token.wrapping_add(1).max(FIRST_CONN_TOKEN);
                            if poll
                                .registry()
                                .register(&mut stream, token, Interest::READABLE)
                                .is_ok()
                            {
                                connections.insert(
                                    token,
                                    Connection {
                                        stream,
                                        phase: ConnPhase::ReadHeaders { buf: Vec::new() },
                                        deadline: Instant::now() + conn_timeout,
                                        registered: true,
                                    },
                                );
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                },
                token => {
                    let close = if let Some(conn) = connections.get_mut(&token) {
                        drive_connection(conn, &service, &pool, poll.registry(), token)
                    } else {
                        false
                    };
                    if close
                        && let Some(mut conn) = connections.remove(&token)
                        && conn.registered
                    {
                        let _ = poll.registry().deregister(&mut conn.stream);
                    }
                }
            }
        }

        // Drain completed worker responses without blocking the reactor.
        while let Ok(WorkerResult { token, response }) = pool.done_rx.try_recv() {
            let close = if let Some(conn) = connections.get_mut(&token)
                && matches!(conn.phase, ConnPhase::InFlight)
            {
                switch_to_write(conn, response, poll.registry(), token)
            } else {
                false
            };
            if close
                && let Some(mut conn) = connections.remove(&token)
                && conn.registered
            {
                let _ = poll.registry().deregister(&mut conn.stream);
            }
        }

        let now = Instant::now();
        let expired: Vec<Token> = connections
            .iter()
            .filter_map(|(&token, conn)| (now >= conn.deadline).then_some(token))
            .collect();
        for token in expired {
            if let Some(mut conn) = connections.remove(&token)
                && conn.registered
            {
                let _ = poll.registry().deregister(&mut conn.stream);
            }
        }
    }

    for (_, mut conn) in connections {
        if conn.registered {
            let _ = poll.registry().deregister(&mut conn.stream);
        }
    }
    let _ = poll.registry().deregister(listener);
    pool.shutdown();
    Ok(())
}

/// Drive one connection forward. Returns `true` when the connection should be closed.
fn drive_connection(
    conn: &mut Connection,
    service: &GatewayService,
    pool: &WorkerPool,
    registry: &mio::Registry,
    token: Token,
) -> bool {
    let max_header_bytes = service.config().max_header_bytes;
    let mut chunk = [0u8; 8192];

    loop {
        match &mut conn.phase {
            ConnPhase::ReadHeaders { buf } => {
                let read_result = read_nonblocking(&mut conn.stream, &mut chunk);
                match read_result {
                    ReadOutcome::Bytes(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        match find_header_end(buf, max_header_bytes) {
                            Ok(Some(header_end)) => {
                                let head = match parse_request_head(&buf[..header_end]) {
                                    Ok(head) => head,
                                    Err(err) => {
                                        service.record_transport_error("UNKNOWN", "/", &[], &err);
                                        return switch_to_write(
                                            conn,
                                            HttpResponse::from_error(&err),
                                            registry,
                                            token,
                                        );
                                    }
                                };
                                let body_limit =
                                    service.body_limit_for_route(&head.method, &head.path);
                                if let BodyFraming::ContentLength(declared) = head.framing
                                    && declared > body_limit
                                {
                                    let err = GatewayError::PayloadTooLarge {
                                        limit_bytes: body_limit,
                                        actual_bytes: declared,
                                    };
                                    service.record_transport_error(
                                        &head.method,
                                        &head.path,
                                        &head.headers,
                                        &err,
                                    );
                                    return switch_to_write(
                                        conn,
                                        HttpResponse::from_error(&err),
                                        registry,
                                        token,
                                    );
                                }
                                let leftover = buf[header_end..].to_vec();
                                let body = match head.framing {
                                    BodyFraming::ContentLength(expected) => {
                                        BodyState::ContentLength {
                                            expected,
                                            buf: leftover,
                                        }
                                    }
                                    BodyFraming::Chunked => BodyState::Chunked {
                                        wire: leftover,
                                        decoder: ChunkedDecoder::new(
                                            body_limit,
                                            max_header_bytes.min(MAX_CHUNK_TRAILER_BYTES),
                                        ),
                                    },
                                };
                                conn.phase = ConnPhase::ReadBody {
                                    head,
                                    body_limit,
                                    body,
                                };
                                // Immediately check if the body is already complete in `leftover`.
                                if let Some(done) =
                                    try_finish_body(conn, service, pool, registry, token)
                                {
                                    return done;
                                }
                            }
                            Ok(None) => continue,
                            Err(err) => {
                                service.record_transport_error("UNKNOWN", "/", &[], &err);
                                return switch_to_write(
                                    conn,
                                    HttpResponse::from_error(&err),
                                    registry,
                                    token,
                                );
                            }
                        }
                    }
                    ReadOutcome::WouldBlock => return false,
                    ReadOutcome::Eof | ReadOutcome::Error => return true,
                }
            }
            ConnPhase::ReadBody { .. } => {
                if let Some(done) = try_finish_body(conn, service, pool, registry, token) {
                    return done;
                }
                let read_result = read_nonblocking(&mut conn.stream, &mut chunk);
                match read_result {
                    ReadOutcome::Bytes(n) => {
                        if let ConnPhase::ReadBody { body, .. } = &mut conn.phase {
                            match body {
                                BodyState::ContentLength { buf, .. } => {
                                    buf.extend_from_slice(&chunk[..n]);
                                }
                                BodyState::Chunked { wire, .. } => {
                                    wire.extend_from_slice(&chunk[..n]);
                                }
                            }
                        }
                        if let Some(done) = try_finish_body(conn, service, pool, registry, token) {
                            return done;
                        }
                    }
                    ReadOutcome::WouldBlock => return false,
                    ReadOutcome::Eof | ReadOutcome::Error => return true,
                }
            }
            ConnPhase::InFlight => return false,
            ConnPhase::WriteResponse { wire, written } => loop {
                if *written >= wire.len() {
                    return true;
                }
                match conn.stream.write(&wire[*written..]) {
                    Ok(0) => return true,
                    Ok(n) => *written += n,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => return false,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return true,
                }
            },
        }
    }
}

fn try_finish_body(
    conn: &mut Connection,
    service: &GatewayService,
    pool: &WorkerPool,
    registry: &mio::Registry,
    token: Token,
) -> Option<bool> {
    let ConnPhase::ReadBody {
        head,
        body_limit,
        body,
    } = &mut conn.phase
    else {
        return None;
    };

    let decoded_body = match body {
        BodyState::ContentLength { expected, buf } => {
            if buf.len() > *body_limit {
                let err = GatewayError::PayloadTooLarge {
                    limit_bytes: *body_limit,
                    actual_bytes: buf.len(),
                };
                let method = head.method.clone();
                let path = head.path.clone();
                let headers = head.headers.clone();
                service.record_transport_error(&method, &path, &headers, &err);
                return Some(switch_to_write(
                    conn,
                    HttpResponse::from_error(&err),
                    registry,
                    token,
                ));
            }
            if buf.len() < *expected {
                return None;
            }
            buf[..*expected].to_vec()
        }
        BodyState::Chunked { wire, decoder } => match decoder.decode(wire) {
            Ok(true) => decoder.take_body(),
            Ok(false) => return None,
            Err(err) => {
                let method = head.method.clone();
                let path = head.path.clone();
                let headers = head.headers.clone();
                service.record_transport_error(&method, &path, &headers, &err);
                return Some(switch_to_write(
                    conn,
                    HttpResponse::from_error(&err),
                    registry,
                    token,
                ));
            }
        },
    };

    let req = HttpRequest {
        method: head.method.clone(),
        path: head.path.clone(),
        query: head.query.clone(),
        headers: head.headers.clone(),
        body: decoded_body,
    };
    if pool.try_submit(WorkerJob { token, req }) {
        if conn.registered {
            let _ = registry.deregister(&mut conn.stream);
            conn.registered = false;
        }
        conn.phase = ConnPhase::InFlight;
        Some(false)
    } else {
        Some(switch_to_write(
            conn,
            HttpResponse::json(
                503,
                "Service Unavailable",
                b"{\"schema\":\"af-gateway/error@1\",\"code\":\"overloaded\",\"message\":\"worker queue saturated\"}".to_vec(),
            ),
            registry,
            token,
        ))
    }
}

fn switch_to_write(
    conn: &mut Connection,
    response: HttpResponse,
    registry: &mio::Registry,
    token: Token,
) -> bool {
    let wire = response.to_wire_bytes();
    let mut written = 0usize;
    while written < wire.len() {
        match conn.stream.write(&wire[written..]) {
            Ok(0) => return true,
            Ok(n) => written += n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                conn.phase = ConnPhase::WriteResponse { wire, written };
                if conn.registered {
                    return registry
                        .reregister(&mut conn.stream, token, Interest::WRITABLE)
                        .is_err();
                }
                let failed = registry
                    .register(&mut conn.stream, token, Interest::WRITABLE)
                    .is_err();
                if !failed {
                    conn.registered = true;
                }
                return failed;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return true,
        }
    }
    true
}

enum ReadOutcome {
    Bytes(usize),
    WouldBlock,
    Eof,
    Error,
}

fn read_nonblocking(stream: &mut TcpStream, buf: &mut [u8]) -> ReadOutcome {
    loop {
        match stream.read(buf) {
            Ok(0) => return ReadOutcome::Eof,
            Ok(n) => return ReadOutcome::Bytes(n),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return ReadOutcome::WouldBlock,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return ReadOutcome::Error,
        }
    }
}
