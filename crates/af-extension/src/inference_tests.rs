use super::*;
use protocol::{InferenceRequest, InferenceResponse, InferenceUsage};
use serde_json::json;
use std::io::{ErrorKind, Read};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{SystemTime, UNIX_EPOCH};

const OPERATION: &str = "fixture.infer@1";

#[test]
fn managed_call_preflight_matches_the_live_permit_frame_boundary() {
    let mut binding = binding(b"program");
    let envelope = HostMessage::Call(Call {
        operation: OPERATION.into(),
        arguments: json!({"role":""}),
        mounts: vec![],
        permits: vec![nonce().unwrap()],
    });
    let available = MAX_FRAME_BYTES - serde_json::to_vec(&envelope).unwrap().len();
    for (len, expected) in [(available, Ok(())), (available + 1, Err(Error::Frame))] {
        let arguments = json!({"role":"x".repeat(len)});
        binding.arguments_digest = schema_digest(&arguments).unwrap();
        let request = InferenceRequest {
            model: binding.model.clone(),
            effort: binding.effort.clone(),
            max_output_tokens: binding.max_output_tokens,
            messages: vec![protocol::InferenceMessage {
                role: protocol::InferenceRole::User,
                content: "prompt".into(),
            }],
        };
        assert_eq!(binding.check_managed_call(arguments, request), expected);
    }
}

fn signed_parts(challenge: &InferenceChallenge) -> (InferenceGrant, String, String) {
    let signer = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    let grant = challenge.grant().clone();
    let signature = minisign::sign(
        Some(&signer.pk),
        &signer.sk,
        grant.signing_bytes().unwrap().as_slice(),
        None,
        None,
    )
    .unwrap()
    .into_string();
    (grant, signature, signer.pk.to_box().unwrap().into_string())
}

fn issue(binding: InferenceBinding) -> InferencePermit {
    let challenge = InferenceChallenge::new(binding).unwrap();
    let (grant, signature, key) = signed_parts(&challenge);
    challenge.authorize(&grant, &signature, &key).unwrap()
}

fn deadline() -> u64 {
    (SystemTime::now() + Duration::from_secs(60))
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .try_into()
        .unwrap()
}

pub(crate) fn binding(binary: &[u8]) -> InferenceBinding {
    InferenceBinding {
        operation: OPERATION.into(),
        resource: "fixture".into(),
        arguments_digest: schema_digest(&json!({})).unwrap(),
        harness_digest: format!("sha256:{}", hex(&Sha256::digest(binary))),
        provider: "fixture-provider".into(),
        endpoint: InferenceEndpoint {
            hostname: "fixture.invalid".into(),
            address: std::net::Ipv4Addr::LOCALHOST.into(),
            port: 443,
            path: "/inference".into(),
        },
        environment_digest: schema_digest(&json!({"mode": "fixture"})).unwrap(),
        model: "fixture-model".into(),
        effort: "low".into(),
        max_request_bytes: 512,
        max_response_bytes: 64,
        max_output_tokens: 12,
        deadline_unix_ms: deadline(),
        attempts: 1,
    }
}

fn invocation(cancellation: &AtomicBool) -> Invocation<'_> {
    Invocation {
        operation: OPERATION,
        arguments: json!({}),
        mounts: vec![],
        resource: Some("fixture"),
        permit: None,
        timeout: Duration::from_secs(30),
        cancellation,
    }
}

fn connector(path: PathBuf) -> Connector {
    let args = json!({"type":"object","additionalProperties":false});
    let digest = schema_digest(&args).unwrap();
    Connector::new(
        path,
        Protocol::rc1(digest.clone(), digest.clone()).unwrap(),
        [Operation::new(
            ToolDescriptor {
                name: OPERATION.into(),
                args_schema_digest: digest,
                args_schema: args.as_object().unwrap().clone(),
                effect_class: EffectClass::Inference,
                max_result_bytes: 1024,
            },
            &json!({"type":"object"}),
        )
        .unwrap()],
    )
    .unwrap()
}

#[test]
fn verifies_exact_signed_grant_and_refuses_reissuance() {
    let binding = binding(b"fixture binary");
    let challenge = InferenceChallenge::new(binding.clone()).unwrap();
    let (grant, signature, key) = signed_parts(&challenge);
    let mut substitution = grant.clone();
    substitution.binding.endpoint.path = "/elsewhere".into();
    assert!(matches!(
        challenge.authorize(&substitution, &signature, &key),
        Err(Error::PermitDenied)
    ));
    assert!(matches!(
        InferenceChallenge::new(binding.clone())
            .unwrap()
            .authorize(&grant, &signature, &key),
        Err(Error::PermitDenied)
    ));

    let challenge = InferenceChallenge::new(binding.clone()).unwrap();
    let (grant, _, key) = signed_parts(&challenge);
    assert!(matches!(
        challenge.authorize(&grant, &signature, &key),
        Err(Error::PermitDenied)
    ));

    let cancellation = AtomicBool::new(false);
    let mut invocation = invocation(&cancellation);
    invocation.resource = Some("other");
    assert_eq!(
        issue(binding.clone()).admit(&invocation),
        Err(Error::PermitDenied)
    );

    let mut numeric_host = binding.clone();
    numeric_host.endpoint.hostname = "0x7f000001".into();
    assert!(matches!(
        InferenceChallenge::new(numeric_host),
        Err(Error::PermitDenied)
    ));

    let mut expired = binding;
    expired.deadline_unix_ms = 0;
    assert!(matches!(
        InferenceChallenge::new(expired),
        Err(Error::PermitDenied)
    ));
}

fn native_harness() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("harness");
    let source = dir.path().join("inference.c");
    std::fs::write(&source, include_bytes!("../fixtures/inference.c")).unwrap();
    assert!(
        Command::new("cc")
            .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-o"])
            .arg(&binary)
            .arg(source)
            .status()
            .unwrap()
            .success()
    );
    (dir, binary)
}

/// A disposable host provider protocol over a separate Unix stream. It adds its own
/// authentication before sending and returns bytes from the service's actual response.
struct FixtureTransport {
    socket: Option<UnixStream>,
    calls: usize,
    credential: String,
}

impl InferenceTransport for FixtureTransport {
    fn infer(
        &mut self,
        context: InferenceContext<'_>,
        request: &InferenceRequest,
    ) -> Result<InferenceResponse, InferenceTransportError> {
        self.calls += 1;
        let mut socket = self
            .socket
            .take()
            .expect("a second dispatch reached the transport");
        let expected = binding(b"fixture binary");
        assert_eq!(context.binding.provider, expected.provider);
        assert!(context.binding.endpoint == expected.endpoint);
        assert_eq!(
            context.binding.environment_digest,
            expected.environment_digest
        );
        write_frame(
            &mut socket,
            &json!({"auth": self.credential, "request": request}),
        )
        .unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(25)))
            .unwrap();
        let mut response = Vec::new();
        let mut buffer = [0; 64];
        while context.is_active() {
            match socket.read(&mut buffer) {
                Ok(0) => {
                    return Ok(InferenceResponse {
                        bytes: response,
                        usage: InferenceUsage::Unknown {},
                    });
                }
                Ok(size) => {
                    if response.len() + size > context.binding.max_response_bytes {
                        break;
                    }
                    response.extend_from_slice(&buffer[..size]);
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => break,
            }
        }
        Err(InferenceTransportError)
    }
}

fn exchange(
    binary: &Path,
    invoke: impl FnOnce(
        &Connector,
        Invocation<'_>,
        InferencePermit,
        &mut FixtureTransport,
    ) -> Result<Value, Error>,
    cancel_after_commit: bool,
) {
    use std::io::Write;
    let (host, mut service) = UnixStream::pair().unwrap();
    service
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let credential = format!("host-only-fixture-{}", nonce().unwrap());
    let mut transport = FixtureTransport {
        socket: Some(host),
        calls: 0,
        credential: credential.clone(),
    };
    let cancellation = AtomicBool::new(false);
    // Generated by the service for each invocation, independently of the harness.
    let mut reply = [0; 24];
    getrandom::fill(&mut reply).unwrap();
    std::thread::scope(|scope| {
        let cancellation = &cancellation;
        let server = scope.spawn(move || {
            assert_eq!(
                read_frame::<Value>(&mut service).unwrap(),
                json!({
                    "auth": credential,
                    "request":{
                        "model":"fixture-model", "effort":"low", "max_output_tokens":12,
                        "messages":[{"role":"user","content":"fixture prompt"}]
                    }
                })
            );
            if cancel_after_commit {
                cancellation.store(true, Ordering::Release);
                // Leave the response pending. The broker must drop its end on cancellation.
                assert_eq!(service.read(&mut [0]).unwrap(), 0);
                assert!(service.write_all(&reply).is_err());
            } else {
                service.write_all(&reply).unwrap();
                service.shutdown(Shutdown::Write).unwrap();
                assert_eq!(service.read(&mut [0]).unwrap(), 0);
            }
        });
        let result = invoke(
            &connector(binary.into()),
            invocation(cancellation),
            issue(binding(&std::fs::read(binary).unwrap())),
            &mut transport,
        );
        drop(transport.socket.take());
        server.join().unwrap();
        assert_eq!(transport.calls, 1);
        if cancel_after_commit {
            assert_eq!(result, Err(Error::Cancelled));
        } else {
            assert_eq!(
                result.unwrap(),
                json!({"bytes":reply, "usage":{"kind":"unknown"}})
            );
        }
    });
}

#[test]
fn managed_frame_withholds_the_remainder_after_harness_backpressure() {
    use std::sync::Arc;
    let (writer, mut harness) = UnixStream::pair().unwrap();
    rustix::net::sockopt::set_socket_send_buffer_size(&writer, 8192).unwrap();
    harness
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut frame = vec![b'x'; MAX_FRAME_BYTES];
    frame.extend_from_slice(b"tail");
    let admitted = Arc::new(AtomicBool::new(true));
    let grant = Arc::clone(&admitted);
    let acquire = move |_| {
        grant
            .load(Ordering::Acquire)
            .then_some(Box::new(()) as inference::ReleaseGuard)
    };
    std::thread::scope(|scope| {
        let sending = scope.spawn(|| {
            let result = rpc_fd::write_managed_frame(
                &writer,
                &frame,
                &acquire,
                ReleasePoint::Harness,
                Instant::now() + Duration::from_secs(5),
                &[],
            );
            writer.shutdown(Shutdown::Write).unwrap();
            result
        });
        let mut prefix = [0; 1024];
        harness.read_exact(&mut prefix).unwrap();
        assert_eq!(prefix, [b'x'; 1024]);
        // Pause the reader until the writer observes withdrawal. No ability
        // to resume the frame remains when the harness starts draining again.
        admitted.store(false, Ordering::Release);
        let stop = Instant::now() + Duration::from_secs(3);
        while !sending.is_finished() && Instant::now() < stop {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !sending.is_finished() {
            let _ = harness.shutdown(Shutdown::Both);
            panic!("withdrawal failed to interrupt the blocked harness send");
        }
        assert_eq!(sending.join().unwrap(), Err(Error::PermitDenied));
        admitted.store(true, Ordering::Release);
        let mut rest = Vec::new();
        harness.read_to_end(&mut rest).unwrap();
        assert!(rest.len() + prefix.len() < frame.len());
        assert!(rest.iter().all(|b| *b == b'x'));
    });
}

#[test]
fn managed_reader_handles_partial_frames_on_the_shared_nonblocking_socket() {
    use std::io::Write;
    let (writer, mut harness) = UnixStream::pair().unwrap();
    let reader = writer.try_clone().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    rpc_fd::write_managed_frame(
        &writer,
        b"call",
        &|_| Some(Box::new(())),
        ReleasePoint::Harness,
        deadline,
        &[],
    )
    .unwrap();
    let cancelled = AtomicBool::new(false);
    let mut stream = rpc_fd::ManagedReader {
        socket: &reader,
        deadline,
        signals: &[&cancelled],
    };
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut call = [0; 4];
            harness.read_exact(&mut call).unwrap();
            assert_eq!(&call, b"call");
            harness.write_all(b"rep").unwrap();
            std::thread::sleep(Duration::from_millis(70));
            harness.write_all(b"ly").unwrap();
        });
        let mut response = [0; 5];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"reply");
        cancelled.store(true, Ordering::Release);
        assert_eq!(
            stream.read(&mut response).unwrap_err().kind(),
            ErrorKind::ConnectionAborted
        );
    });
}

#[test]
fn managed_frame_guard_lives_through_send_and_cancellation_wins_after_acquisition() {
    use std::sync::Arc;
    struct Probe(Arc<UnixStream>);
    impl Drop for Probe {
        fn drop(&mut self) {
            let mut buf = [0; 4];
            (&*self.0).read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"call");
        }
    }
    let (writer, harness) = UnixStream::pair().unwrap();
    harness.set_nonblocking(true).unwrap();
    let harness = Arc::new(harness);
    let probe = Arc::clone(&harness);
    let deadline = Instant::now() + Duration::from_secs(5);
    rpc_fd::write_managed_frame(
        &writer,
        b"call",
        &move |point| {
            assert_eq!(point, ReleasePoint::Harness);
            Some(Box::new(Probe(Arc::clone(&probe))))
        },
        ReleasePoint::Harness,
        deadline,
        &[],
    )
    .unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&cancelled);
    let result = rpc_fd::write_managed_frame(
        &writer,
        b"more",
        &move |_| {
            signal.store(true, Ordering::Release);
            Some(Box::new(()))
        },
        ReleasePoint::Harness,
        deadline,
        &[&cancelled],
    );
    assert_eq!(result, Err(Error::Cancelled));
    assert_eq!(
        rpc_fd::write_managed_frame(
            &writer,
            b"late",
            &|_| Some(Box::new(())),
            ReleasePoint::Harness,
            Instant::now(),
            &[]
        ),
        Err(Error::TimedOut)
    );
    assert_eq!(
        (&*harness).read(&mut [0]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
}

#[test]
fn a_refused_release_cannot_be_reopened_in_the_same_invocation() {
    use std::sync::Arc;
    let active = Arc::new(AtomicBool::new(true));
    let grant = Arc::clone(&active);
    let permit = issue(binding(b"fixture"))
        .with_release_guard(move || grant.load(Ordering::Acquire).then_some(Box::new(())))
        .unwrap();
    let check = permit.release_check().unwrap();
    assert!(check.acquire(ReleasePoint::Check).is_some());
    active.store(false, Ordering::Release);
    assert!(check.acquire(ReleasePoint::Harness).is_none());
    active.store(true, Ordering::Release);
    assert!(
        permit
            .release_check()
            .unwrap()
            .acquire(ReleasePoint::Provider)
            .is_none()
    );
}

#[test]
fn live_grant_is_checked_at_launch_and_again_before_releasing_arguments() {
    use std::sync::atomic::AtomicUsize;
    let (_dir, binary) = native_harness();
    for allowed_checks in [0, 1, 2] {
        let checks = AtomicUsize::new(0);
        let permit = issue(binding(&std::fs::read(&binary).unwrap()))
            .with_release_guard(move || {
                (checks.fetch_add(1, Ordering::Relaxed) < allowed_checks).then_some(Box::new(()))
            })
            .unwrap();
        let mut transport = FixtureTransport {
            socket: None,
            calls: 0,
            credential: String::new(),
        };
        let result = connector(binary.clone()).invoke_inner(
            invocation(&AtomicBool::new(false)),
            Transport::RpcFd(vec![]),
            Some((permit, &mut transport)),
            None,
            |path| {
                let mut command = Command::new(path);
                command.env_clear();
                Ok(command)
            },
        );
        assert_eq!(result, Err(Error::PermitDenied));
        assert_eq!(transport.calls, 0);
    }
}

#[test]
fn harness_release_point_denies_the_call_after_hello() {
    use std::sync::Arc;
    let (_dir, binary) = native_harness();
    let reached = Arc::new(AtomicBool::new(false));
    let observer = Arc::clone(&reached);
    let permit = issue(binding(&std::fs::read(&binary).unwrap()))
        .with_release_guard_at(move |point| {
            if point == ReleasePoint::Harness {
                observer.store(true, Ordering::Release);
                return None;
            }
            Some(Box::new(()))
        })
        .unwrap();
    let mut transport = FixtureTransport {
        socket: None,
        calls: 0,
        credential: String::new(),
    };
    let result = connector(binary).invoke_inner(
        invocation(&AtomicBool::new(false)),
        Transport::RpcFd(vec![]),
        Some((permit, &mut transport)),
        None,
        |path| {
            let mut command = Command::new(path);
            command.env_clear();
            Ok(command)
        },
    );
    assert!(reached.load(Ordering::Acquire));
    assert_eq!(result, Err(Error::PermitDenied));
    assert_eq!(transport.calls, 0);
}

#[test]
fn private_socket_delivers_service_bytes_and_stops_on_cancellation() {
    let (_dir, binary) = native_harness();
    for cancel in [false, true] {
        // Tests the RPC and transport even inside Workers that prohibit nested confinement.
        // The native fixture below separately checks the unchanged real launcher.
        exchange(
            &binary,
            |connector, invocation, permit, transport| {
                connector
                    .invoke_inner(
                        invocation,
                        Transport::RpcFd(vec![]),
                        Some((permit, transport)),
                        None,
                        |path| {
                            let mut command = Command::new(path);
                            command.env_clear();
                            Ok(command)
                        },
                    )?
                    .ok_or(Error::InvalidResult)
            },
            cancel,
        );
    }
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn native_confined_harness_receives_inference() {
    let (_dir, binary) = native_harness();
    let required = std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_some();
    let probe = confinement::command(&binary)
        .unwrap()
        .arg("--probe")
        .output();
    match probe {
        Err(error)
            if !required && cfg!(target_os = "linux") && error.kind() == ErrorKind::NotFound =>
        {
            eprintln!("native inference fixture unavailable: Bubblewrap is absent");
            return;
        }
        Ok(ref output) if !required && !output.status.success() => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("sandbox_apply: Operation not permitted")
                || (stderr.contains("bwrap:")
                    && (stderr.contains("Operation not permitted")
                        || stderr.contains("No permissions to create")))
            {
                eprintln!("native inference fixture unavailable: {stderr}");
                return;
            }
        }
        _ => {}
    }
    let probe = probe.expect("start native launcher probe");
    assert!(
        probe.status.success(),
        "native launcher probe failed: {} {}",
        probe.status,
        String::from_utf8_lossy(&probe.stderr)
    );
    for cancel in [false, true] {
        exchange(
            &binary,
            |connector, invocation, permit, transport| {
                connector.invoke_inference(invocation, vec![], permit, transport)
            },
            cancel,
        );
    }
    eprintln!("native inference exchanged service bytes and cancelled a pending response");
}

#[test]
fn inference_contract_matches_wire_and_rejects_endpoint_overrides() {
    let schema: Value =
        serde_json::from_str(include_str!("../protocol/inference-v1.schema.json")).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let binding = binding(b"fixture binary");
    let challenge = InferenceChallenge::new(binding.clone()).unwrap();
    assert!(validator.is_valid(&serde_json::to_value(challenge.grant()).unwrap()));
    let mut call = json!({
        "method": "req.inference",
        "params": {
            "permit": "opaque",
            "request": {
                "model":"fixture-model", "effort":"low", "max_output_tokens":12,
                "messages":[{"role":"user","content":"fixture prompt"}]
            }
        }
    });
    assert!(validator.is_valid(&call));
    let AgentMessage::Inference(parsed) = serde_json::from_value(call.clone()).unwrap() else {
        panic!("wrong method");
    };
    assert!(issue(binding.clone()).allows(&parsed.request));
    let mut small = binding;
    small.max_request_bytes = 1;
    assert!(!issue(small).allows(&parsed.request));
    for (field, value) in [
        ("url", json!("https://untrusted.invalid")),
        ("headers", json!({"Authorization":"present"})),
    ] {
        call["params"]["request"][field] = value;
        assert!(!validator.is_valid(&call));
        assert!(serde_json::from_value::<AgentMessage>(call.clone()).is_err());
        call["params"]["request"]
            .as_object_mut()
            .unwrap()
            .remove(field);
    }
    for result in [
        InferenceResult::Denied {},
        InferenceResult::Failed {},
        InferenceResult::Ok {
            response: InferenceResponse {
                bytes: vec![0, 255],
                usage: InferenceUsage::Unknown {},
            },
        },
        InferenceResult::Ok {
            response: InferenceResponse {
                bytes: vec![0, 255],
                usage: InferenceUsage::Observed {
                    input_tokens: 2,
                    output_tokens: 1,
                },
            },
        },
    ] {
        let wire = serde_json::to_value(HostMessage::InferenceResult(result)).unwrap();
        assert!(validator.is_valid(&wire));
        assert!(serde_json::from_value::<HostMessage>(wire).is_ok());
    }
    for wire in [
        json!({"method":"inference/result","params":{"status":"denied","response":null}}),
        json!({"method":"inference/result","params":{
            "status":"ok","response":{"bytes":[],"usage":{"kind":"unknown","tokens":0}}
        }}),
    ] {
        assert!(!validator.is_valid(&wire));
        assert!(serde_json::from_value::<HostMessage>(wire).is_err());
    }
}

#[test]
fn native_permit_requires_exact_invocation_and_program_and_observes_cancellation() {
    let temp = tempfile::tempdir().unwrap();
    let program = temp.path().join("runtime");
    std::fs::write(&program, b"pinned runtime").unwrap();
    let binding = binding(b"pinned runtime");
    let cancelled = AtomicBool::new(false);
    let mut changed = invocation(&cancelled);
    changed.arguments = json!({"extra":true});
    fn fail(_: InferenceContext<'_>) -> Result<(), Error> {
        panic!("unadmitted native request reached transport")
    }
    assert_eq!(
        issue(binding.clone()).native(&changed, &program, fail),
        Err(Error::PermitDenied)
    );

    std::fs::write(&program, b"changed runtime").unwrap();
    assert_eq!(
        issue(binding.clone()).native(&invocation(&cancelled), &program, fail),
        Err(Error::PermitDenied)
    );
    std::fs::write(&program, b"pinned runtime").unwrap();
    assert_eq!(
        issue(binding.clone()).native(&invocation(&cancelled), &program, |scope| {
            assert!(scope.is_active());
            assert_eq!(scope.binding.provider, "fixture-provider");
            cancelled.store(true, Ordering::Release);
            Ok(())
        }),
        Err(Error::Cancelled)
    );
    assert_eq!(
        issue(binding).native(&invocation(&cancelled), &program, fail),
        Err(Error::Cancelled)
    );
}

#[test]
fn inference_recovery_requires_the_original_identity_and_version() {
    use crate::protocol::InvocationIdentity;
    let identity = InvocationIdentity {
        idempotency_key: "provider-recovery".into(),
        request_digest: format!("sha256:{}", "1".repeat(64)),
    };
    let mut receipt = json!({
        "schema": "afl/inference-completed@1", "identity":identity,
        "response": "event: response.completed\ndata: {}\n\n",
    });
    let decode = |value: &Value| recovered_response(&serde_json::to_vec(value).unwrap(), &identity);
    let schema = crate::tests::pool_worker_evidence_schema();
    assert!(schema.is_valid(&receipt));
    assert_eq!(
        decode(&receipt).unwrap(),
        b"event: response.completed\ndata: {}\n\n"
    );
    receipt["identity"]["request_digest"] = json!(format!("sha256:{}", "2".repeat(64)));
    assert!(decode(&receipt).is_err());
    receipt["identity"] = json!(identity);
    receipt["schema"] = json!("afl/inference-completed@0");
    assert!(!schema.is_valid(&receipt));
    assert!(decode(&receipt).is_err());
    assert!(decode(&json!({"status":"unknown"})).is_err());
}

#[test]
fn inference_response_screening_allows_code_identifiers_and_rejects_credentials() {
    struct StaticTransport(Vec<u8>);

    impl InferenceTransport for StaticTransport {
        fn infer(
            &mut self,
            _context: InferenceContext<'_>,
            _request: &InferenceRequest,
        ) -> Result<InferenceResponse, InferenceTransportError> {
            Ok(InferenceResponse {
                bytes: self.0.clone(),
                usage: InferenceUsage::Unknown {},
            })
        }
    }

    let request = InferenceRequest {
        model: "fixture-model".into(),
        effort: "low".into(),
        max_output_tokens: 12,
        messages: vec![crate::protocol::InferenceMessage {
            role: crate::protocol::InferenceRole::User,
            content: "fixture prompt".into(),
        }],
    };
    let cancelled = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);

    let allowed = b"+    tokens: round.tokens,\n+    key: &str,\n".to_vec();
    let mut ok_transport = StaticTransport(allowed.clone());
    assert_eq!(
        issue(binding(b"fixture binary")).consume(
            &request,
            &mut ok_transport,
            deadline,
            &cancelled
        ),
        crate::protocol::InferenceResult::Ok {
            response: InferenceResponse {
                bytes: allowed,
                usage: InferenceUsage::Unknown {},
            },
        }
    );

    for secret in [
        b"sk- ant-api03-Xy7kL9mN2pQ4".as_slice(),
        b"password: hunter2".as_slice(),
        b"login alice password hunter2".as_slice(),
    ] {
        let mut secret_transport = StaticTransport(secret.to_vec());
        assert_eq!(
            issue(binding(b"fixture binary")).consume(
                &request,
                &mut secret_transport,
                deadline,
                &cancelled
            ),
            crate::protocol::InferenceResult::Failed {}
        );
    }
}
