use super::*;
use crate::inference::{ReleaseCheck, ReleaseGuard};
use crate::inference_tests::binding;
use std::{
    os::unix::net::UnixStream,
    sync::{Arc, Barrier, atomic::AtomicBool},
};

#[test]
fn withdrawal_while_connecting_suppresses_the_entire_post() {
    let binding = binding(b"fixture");
    for outcome in ["withdrawn", "cancelled", "expired", "active"] {
        let active = Arc::new(AtomicBool::new(true));
        let grant = Arc::clone(&active);
        let check = ReleaseCheck::new(move |_| {
            grant
                .load(Ordering::Acquire)
                .then_some(Box::new(()) as ReleaseGuard)
        });
        let cancelled = AtomicBool::new(false);
        let context = InferenceContext {
            binding: &binding,
            deadline: Instant::now()
                + Duration::from_secs(if outcome == "expired" { 0 } else { 10 }),
            cancellation: &cancelled,
            release_check: Some(&check),
        };
        let (client, mut provider) = UnixStream::pair().unwrap();
        if outcome == "active" {
            provider
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
        }
        provider.shutdown(std::net::Shutdown::Write).unwrap();
        let barrier = Barrier::new(2);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                match outcome {
                    "withdrawn" => active.store(false, Ordering::Release),
                    "cancelled" => cancelled.store(true, Ordering::Release),
                    _ => (),
                }
                barrier.wait();
            });
            exchange(context, "fixture", "{}", 2, || {
                // Stand in for the TLS handshake. No HTTP data can be
                // provided to this connection until setup returns.
                barrier.wait();
                barrier.wait();
                Ok(client)
            })
        });
        let mut request = String::new();
        provider.read_to_string(&mut request).unwrap();
        if outcome == "active" {
            assert_eq!(result.unwrap(), b"ok");
            assert_eq!(
                request,
                "POST /inference HTTP/1.1\r\nHost: fixture.invalid\r\nAuthorization: Bearer fixture\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
            );
        } else {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
            assert!(request.is_empty());
        }
    }
}

#[test]
fn pinned_socket_rechecks_each_send_and_never_flushes_after_denial() {
    struct Probe(Arc<AtomicBool>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut binding = binding(b"fixture");
    binding.endpoint.port = listener.local_addr().unwrap().port();
    let active = Arc::new(AtomicBool::new(true));
    let grant = Arc::clone(&active);
    let held = Arc::new(AtomicBool::new(false));
    let probe = Arc::clone(&held);
    let check = ReleaseCheck::new(move |_| {
        grant.load(Ordering::Acquire).then(|| {
            assert!(!probe.swap(true, Ordering::AcqRel));
            Box::new(Probe(Arc::clone(&probe))) as ReleaseGuard
        })
    });
    let cancelled = AtomicBool::new(false);
    let mut socket = Socket::connect(InferenceContext {
        binding: &binding,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation: &cancelled,
        release_check: Some(&check),
    })
    .unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    assert!(!held.load(Ordering::Acquire));
    let sent = socket
        .transfer(PollFlags::OUT, |stream| {
            assert!(held.load(Ordering::Acquire));
            assert!(matches!(
                check.closed.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            stream.write(b"setup")
        })
        .unwrap();
    assert_eq!(sent, 5);
    assert!(!held.load(Ordering::Acquire));
    active.store(false, Ordering::Release);
    assert_eq!(
        socket.write_all(b"POST").unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    active.store(true, Ordering::Release);
    assert!(socket.write_all(b"POST").is_err());
    assert!(socket.flush().is_err());
    drop(socket);
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"setup");
}

#[test]
fn concurrent_harness_refusal_or_connector_abort_suppresses_in_flight_provider_write() {
    use std::sync::{Mutex, mpsc};

    for refused in [true, false] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut binding = binding(b"fixture");
        binding.endpoint.port = listener.local_addr().unwrap().port();
        let (entered, pending) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let resumed = Mutex::new(resumed);
        let available = Arc::new(AtomicBool::new(true));
        let grant = Arc::clone(&available);
        let limit = Duration::from_secs(5);
        let check = ReleaseCheck::new(move |point| {
            if point == ReleasePoint::Provider {
                entered.send(()).unwrap();
                resumed.lock().unwrap().recv_timeout(limit).unwrap();
                // The host guard succeeds after the transient refusal.
                assert!(grant.load(Ordering::Acquire));
            }
            grant.load(Ordering::Acquire).then_some(Box::new(()))
        });
        let cancelled = AtomicBool::new(false);
        let mut sent = false;
        let mut socket = Socket::connect(InferenceContext {
            binding: &binding,
            deadline: Instant::now() + limit,
            cancellation: &cancelled,
            release_check: Some(&check),
        })
        .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        socket.request_sent = Some(&mut sent);
        std::thread::scope(|scope| {
            let sending = scope.spawn(|| socket.write_all(b"POST"));
            pending.recv_timeout(limit).unwrap();
            if refused {
                // The idle harness writer observes a busy controller lock
                // before the provider can finish its own authority read.
                available.store(false, Ordering::Release);
                assert!(check.acquire(ReleasePoint::Check).is_none());
                available.store(true, Ordering::Release);
            } else {
                // An independent connector error closes the same boundary,
                // even when the caller did not cancel the attempt.
                let abort = AtomicBool::new(false);
                crate::abort_exchange(Some(&check), &abort);
                assert!(abort.load(Ordering::Acquire));
                assert!(!cancelled.load(Ordering::Acquire));
            }
            resume.send(()).unwrap();
            assert_eq!(
                sending.join().unwrap().unwrap_err().kind(),
                ErrorKind::PermissionDenied
            );
        });
        drop(socket);
        assert!(!sent);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

#[test]
fn only_a_positive_post_write_makes_a_failed_exchange_uncertain() {
    for allow_prefix in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut binding = binding(b"fixture");
        binding.endpoint.port = listener.local_addr().unwrap().port();
        let cancelled = AtomicBool::new(false);
        let allowed = AtomicBool::new(allow_prefix);
        let release = ReleaseCheck::new(move |point| {
            (point != ReleasePoint::Provider || allowed.swap(false, Ordering::AcqRel))
                .then_some(Box::new(()) as ReleaseGuard)
        });
        let mut sent = false;
        let mut socket = Socket::connect(InferenceContext {
            binding: &binding,
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: &cancelled,
            release_check: Some(&release),
        })
        .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        socket.write_all(b"setup").unwrap();
        socket.request_sent = Some(&mut sent);
        if allow_prefix {
            socket.write_all(b"P").unwrap();
        }
        assert_eq!(
            socket.write(b"OST").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        drop(socket);
        assert_eq!(sent, allow_prefix);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert_eq!(
            received.as_slice(),
            if allow_prefix {
                b"setupP".as_slice()
            } else {
                b"setup".as_slice()
            }
        );
    }
}

#[test]
fn managed_response_is_bounded_and_unambiguous() {
    let parse = |headers: &str, body: &str| {
        let response_bytes = format!("HTTP/1.1 200 OK\r\n{headers}\r\n\r\n{body}");
        response(response_bytes.as_bytes(), 4)
    };
    let chunked = "Transfer-Encoding: chunked";
    assert_eq!(
        parse(chunked, "2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n").unwrap(),
        b"abcd"
    );
    assert_eq!(parse("Content-Length: 4", "abcd").unwrap(), b"abcd");
    for (header, body) in [
        ("Content-Length: 5", "abcde"),
        ("Content-Length: 4", "abc"),
        ("Content-Length: 1\r\nContent-Length: 1", "x"),
        (
            "Content-Length: 0\r\nTransfer-Encoding: chunked",
            "0\r\n\r\n",
        ),
        ("Content-Length: 1\r\nContent-Encoding: gzip", "x"),
        ("Transfer-Encoding: gzip, chunked", "0\r\n\r\n"),
        ("Connection: close", "abc"),
        (chunked, "4\r\nabcd\r\n1\r\nx\r\n0\r\n\r\n"),
        (chunked, "2\r\nab\r\n"),
        (chunked, "0\r\n"),
        (chunked, "0\r\nTrailer: 1\r\n\r\n"),
        (chunked, "ffffffffffffffff\r\n"),
        (chunked, "+0\r\n\r\n"),
    ] {
        assert!(parse(header, body).is_err());
    }
    assert!(
        parse(
            &format!("test: {}\r\nContent-Length: 0", "x".repeat(32 * 1024)),
            ""
        )
        .is_err()
    );
    assert!(response(&b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\r\n"[..], 4).is_err());
}
