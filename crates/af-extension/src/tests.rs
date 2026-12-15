use super::*;
use protocol::MountTransport;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

fn connector(program: PathBuf, effect: EffectClass) -> Connector {
    let args = json!({
        "type": "object",
        "additionalProperties": false
    });
    let operation = Operation::new(
        ToolDescriptor {
            name: "fixture.read@1".into(),
            args_schema_digest: schema_digest(&args).unwrap(),
            args_schema: args.as_object().unwrap().clone(),
            effect_class: effect,
            max_result_bytes: 100,
        },
        &json!({"type": "string"}),
    )
    .unwrap();
    let protocol = Protocol::rc1(
        schema_digest(&args).unwrap(),
        schema_digest(&json!({})).unwrap(),
    )
    .unwrap();
    Connector::new(program, protocol, [operation]).unwrap()
}

fn invocation(cancellation: &AtomicBool) -> Invocation<'_> {
    Invocation {
        operation: "fixture.read@1",
        arguments: json!({}),
        mounts: Vec::new(),
        resource: Some("fixture"),
        permit: None,
        timeout: Duration::from_secs(10),
        cancellation,
    }
}

fn fixture(mode: &str) -> impl FnOnce(&Path) -> Result<Command, Error> + '_ {
    move |program| {
        let mut process = Command::new(program);
        process
            .env_clear()
            .arg("-I")
            .arg(crate_root().join("fixtures/agent.py"))
            .arg(mode);
        Ok(process)
    }
}

fn crate_root() -> PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .map(|root| root.join("crates/af-extension"))
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

#[test]
fn installed_watch_terminal_reply_validates_value_and_preserves_usage() {
    let agent = connector("/usr/bin/python3".into(), EffectClass::ReadOnly);
    let cancellation = AtomicBool::new(false);
    let invoke = |mode| {
        agent.invoke_outcome(
            invocation(&cancellation),
            Transport::Pipes,
            None,
            None,
            PooledInvocation::default(),
            fixture(mode),
        )
    };
    let completed = invoke("watch_completed").unwrap().unwrap();
    assert!(matches!(
        completed.outcome,
        WatchOutcome::Completed { value } if value == "original value"
    ));
    let failed = invoke("watch_failed").unwrap().unwrap();
    assert!(matches!(failed.outcome, WatchOutcome::ReadFailed {}));
    for usage in [completed.usage, failed.usage] {
        let usage = usage.unwrap();
        assert_eq!((usage.cost_microusd, usage.tokens), (4, 2));
    }
    assert!(matches!(invoke("watch_invalid"), Err(Error::InvalidResult)));
    assert!(matches!(invoke("watch_malformed"), Err(Error::Frame)));
}

#[test]
fn durable_connector_completion_preserves_cost_and_tokens_in_the_terminal_reply() {
    let agent = connector("/usr/bin/python3".into(), EffectClass::ReadOnly);
    let cancellation = AtomicBool::new(false);
    let identity = InvocationIdentity {
        idempotency_key: "recorded-key".into(),
        request_digest: format!("sha256:{}", "9".repeat(64)),
    };
    let reply = agent
        .invoke_outcome(
            invocation(&cancellation),
            Transport::Pipes,
            None,
            None,
            PooledInvocation {
                durable: Some((&identity, InvocationMode::Reconcile)),
                fence: None,
            },
            fixture("durable_completed"),
        )
        .unwrap()
        .unwrap();
    assert!(matches!(
        reply.outcome,
        WatchOutcome::Completed { value } if value == "original value"
    ));
    let usage = reply.usage.unwrap();
    assert_eq!((usage.cost_microusd, usage.tokens), (17, 12));
}

#[test]
fn frame_limit_and_read_only_mount_discriminants_fail_closed() {
    let oversized = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
    assert_eq!(
        read_frame::<Value>(&mut oversized.as_slice()),
        Err(Error::Frame)
    );
    let mut destination = Vec::new();
    assert_eq!(
        write_frame(&mut destination, &"x".repeat(MAX_FRAME_BYTES)),
        Err(Error::Frame)
    );
    assert!(destination.is_empty());

    let mut transport = json!({
        "kind": "unix_scm_rights_fd",
        "ancillary_index": 0,
        "verified_ro": true
    });
    let mount = serde_json::from_value::<MountTransport>(transport.clone()).unwrap();
    assert_eq!(serde_json::to_value(mount).unwrap(), transport);
    transport["verified_ro"] = json!(false);
    assert!(serde_json::from_value::<MountTransport>(transport).is_err());
    assert!(
        serde_json::from_value::<MountTransport>(json!({"kind":"path","path":"/tmp/file"}))
            .is_err()
    );
}

#[test]
fn admission_rejects_undeclared_effects_inputs_and_permits_before_launch() {
    let cancellation = AtomicBool::new(false);
    let agent = connector("/fixture".into(), EffectClass::Pure);
    let no_launch = |_: &Path| panic!("rejected invocation must not launch");
    let mut request = invocation(&cancellation);
    request.operation = "undeclared";
    assert_eq!(
        agent.invoke_using(request, no_launch),
        Err(Error::OperationUnavailable)
    );
    let mut request = invocation(&cancellation);
    request.arguments = json!({"unrelated": true});
    assert_eq!(
        agent.invoke_using(request, no_launch),
        Err(Error::InvalidArguments)
    );
    let mut request = invocation(&cancellation);
    request.permit = Some(ReadPermit::loopback(1));
    assert_eq!(
        agent.invoke_using(request, no_launch),
        Err(Error::PermitDenied)
    );
    let gate = connector("/fixture".into(), EffectClass::CasMutation);
    assert_eq!(
        gate.invoke_using(invocation(&cancellation), no_launch),
        Err(Error::OperationUnavailable)
    );
    let reader = connector("/fixture".into(), EffectClass::ReadOnly);
    let mut request = invocation(&cancellation);
    request.resource = Some("changed");
    request.permit = Some(ReadPermit::loopback(1));
    assert_eq!(
        reader.invoke_using(request, no_launch),
        Err(Error::PermitDenied)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn worker_fence_refuses_a_bare_launcher_before_spawn() {
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("launch.active");
    fs::write(&marker, []).unwrap();
    let fence = WorkerFence::new(marker);
    let agent = connector("/bin/true".into(), EffectClass::ReadOnly);
    let cancellation = AtomicBool::new(true);
    let invoke = || {
        agent.invoke_outcome(
            invocation(&cancellation),
            Transport::RpcFd(vec![]),
            None,
            None,
            PooledInvocation {
                durable: None,
                fence: Some(&fence),
            },
            |program| Ok(Command::new(program)),
        )
    };
    assert!(matches!(invoke(), Err(Error::Cancelled)));
    assert!(!fence.spawned.load(Ordering::Acquire));
    assert!(fence.can_clear());

    cancellation.store(false, Ordering::Release);
    assert!(matches!(invoke(), Err(Error::ConfinementUnavailable)));
    assert!(!fence.spawned.load(Ordering::Acquire));
    assert!(fence.can_clear());
}

#[test]
#[cfg(unix)]
fn agent_negotiates_then_consumes_exactly_one_host_read() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    std::thread::scope(|scope| {
        let server = scope.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, address)) => {
                        assert!(address.ip().is_loopback());
                        break stream;
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("loopback accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            let timeout = Some(Duration::from_secs(2));
            stream.set_read_timeout(timeout).unwrap();
            stream.set_write_timeout(timeout).unwrap();
            let mut input = BufReader::new(&mut stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(input.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                request.push_str(&line);
                assert!(request.len() < 4096);
            }
            assert!(request.starts_with("GET /fixture HTTP/1.1\r\n"));
            assert!(request.contains(&format!("Host: fixture.invalid:{port}\r\n")));
            assert!(!request.to_ascii_lowercase().contains("authorization"));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nscoped",
                )
                .unwrap();
        });

        let cancellation = AtomicBool::new(false);
        let agent = connector(python(), EffectClass::ReadOnly);
        let mut request = invocation(&cancellation);
        request.permit = Some(ReadPermit::loopback(port));
        assert_eq!(
            agent
                .invoke_inner(
                    request,
                    Transport::RpcFd(Vec::new()),
                    None,
                    None,
                    fixture("allow")
                )
                .unwrap(),
            Some(json!("scoped"))
        );
        server.join().unwrap();
    });
}

#[cfg(unix)]
#[test]
fn mounted_rpc_enforces_shared_mount_names_and_cancellation() {
    let connector = connector(python(), EffectClass::ReadOnly);
    let cancellation = AtomicBool::new(false);
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let ro = ReadOnlyMount::directory("input", root.clone()).unwrap();
    let rw = ReadWriteMount::directory("input", root.clone()).unwrap();
    assert_eq!(
        connector.invoke_rpc_fd_with_mounts(
            invocation(&cancellation),
            Vec::new(),
            vec![ro.clone()],
            vec![rw],
        ),
        Err(Error::InvalidDeclaration)
    );

    cancellation.store(true, Ordering::Release);
    let rw = ReadWriteMount::directory("output", root).unwrap();
    assert_eq!(
        connector.invoke_rpc_fd_with_mounts(
            invocation(&cancellation),
            Vec::new(),
            vec![ro],
            vec![rw],
        ),
        Err(Error::Cancelled)
    );
}

#[cfg(unix)]
#[test]
fn suspend_initiation_uses_closed_private_socket_exchange() {
    let connector = connector(python(), EffectClass::ReadOnly);
    let cancellation = AtomicBool::new(false);
    let identity = WaitIdentity {
        host_wait_token: "wt1-fixture",
        idempotency_key: "fixture-effect",
        deadline_anchor_utc_hi_ms: 1234,
    };
    for (mode, wait, expected) in [
        (
            "suspend_complete",
            Some(identity),
            Ok(Some(json!("completed"))),
        ),
        ("suspend_pending", Some(identity), Ok(None)),
        ("suspend_invalid", Some(identity), Err(Error::InvalidResult)),
        ("suspend_sync", None, Err(Error::InvalidResult)),
    ] {
        let result = connector.invoke_inner(
            invocation(&cancellation),
            Transport::RpcFd(Vec::new()),
            None,
            wait,
            fixture(mode),
        );
        assert_eq!(result, expected, "{mode}");
    }
}

#[cfg(unix)]
#[test]
fn unix_mount_checks_digest_and_transfers_read_only_descriptor() {
    use std::fs::File;
    use std::io::{Seek, SeekFrom};

    let path = crate_root().join("Cargo.toml");
    let bytes = std::fs::read(&path).unwrap();
    let expected_digest = format!("sha256:{}", hex(&Sha256::digest(&bytes)));
    let mount =
        |file, digest| UnixMount::bind("manifest".into(), digest, bytes.len() as u64, None, file);
    // A directory opened read-only is still not a regular-file mount.
    assert!(matches!(
        mount(
            File::open(path.parent().unwrap()).unwrap(),
            expected_digest.clone()
        ),
        Err(Error::MountUnavailable)
    ));

    let bad_digest = format!("sha256:{}", "0".repeat(64));
    let cancellation = AtomicBool::new(false);
    let mut agent = connector(python(), EffectClass::Pure);
    // The file exceeds the smaller result cap used by the other tests.
    agent
        .operations
        .get_mut("fixture.read@1")
        .unwrap()
        .descriptor
        .max_result_bytes = 4096;
    let source = File::open(&path).unwrap();
    assert_eq!(
        agent.invoke_inner(
            invocation(&cancellation),
            Transport::RpcFd(vec![mount(source, bad_digest).unwrap()]),
            None,
            None,
            fixture("descriptor"),
        ),
        Err(Error::MountUnavailable)
    );
    let mut source = File::open(path).unwrap();
    source.seek(SeekFrom::End(0)).unwrap();
    assert_eq!(
        agent
            .invoke_inner(
                invocation(&cancellation),
                Transport::RpcFd(vec![mount(source, expected_digest).unwrap()]),
                None,
                None,
                fixture("descriptor"),
            )
            .unwrap(),
        Some(json!(String::from_utf8(bytes).unwrap()))
    );
}

#[cfg(unix)]
#[test]
fn benchmark_rpc_returns_result_and_transfers_read_only_descriptor() {
    let bytes = b"benchmark input\n";
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), bytes).unwrap();
    let mount = UnixMount::bind(
        "patch".into(),
        format!("sha256:{}", hex(&Sha256::digest(bytes))),
        bytes.len() as u64,
        None,
        std::fs::File::open(file.path()).unwrap(),
    )
    .unwrap();
    let cancellation = AtomicBool::new(false);
    let agent = connector(python(), EffectClass::Pure);
    let result = agent
        .invoke_inner(
            invocation(&cancellation),
            Transport::RpcFd(vec![mount]),
            None,
            None,
            fixture("benchmark"),
        )
        .unwrap();
    assert_eq!(result, Some(json!("benchmark input\n")));
}

#[cfg(unix)]
#[test]
fn receive_descriptors_checks_the_count_and_marks_files_close_on_exec() {
    use rustix::io::{FdFlags, fcntl_getfd};
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    let path = crate_root().join("Cargo.toml");
    let bytes = std::fs::read(&path).unwrap();
    let digest = format!("sha256:{}", hex(&Sha256::digest(&bytes)));
    let mount = UnixMount::bind(
        "manifest".into(),
        digest,
        bytes.len() as u64,
        None,
        File::open(path).unwrap(),
    )
    .unwrap();
    let handle = mount.handle(0, || Ok(())).unwrap();
    let (host, worker) = UnixStream::pair().unwrap();
    rpc_fd::send_descriptors(&host, &[mount]).unwrap();
    let mut files = receive_descriptors(&worker, std::slice::from_ref(&handle)).unwrap();
    let mut sole_file = files.pop().unwrap();
    assert!(files.is_empty());
    assert!(fcntl_getfd(&sole_file).unwrap().contains(FdFlags::CLOEXEC));
    let mut received = Vec::new();
    sole_file.read_to_end(&mut received).unwrap();
    assert_eq!(received, bytes);

    let (host, worker) = UnixStream::pair().unwrap();
    rpc_fd::FrameWriter(&host).write_all(b"M").unwrap();
    assert!(matches!(
        receive_descriptors(&worker, &[handle]),
        Err(Error::MountUnavailable)
    ));
}

fn python() -> PathBuf {
    // The repository's gate requires Python 3. Resolve it once on the host, then the fixture
    // subprocess gets a cleared environment just like the production launcher.
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("python3"))
        .find(|candidate| candidate.is_absolute() && candidate.is_file())
        .expect("the gate's Python 3")
}

#[test]
fn agent_wrong_nonce_bad_result_and_remote_error_are_refused() {
    let cancellation = AtomicBool::new(false);
    let agent = connector(python(), EffectClass::Pure);
    for (mode, error) in [
        ("wrong_nonce", Error::ProtocolMismatch),
        ("invalid", Error::InvalidResult),
        ("error", Error::Remote(af_redact::WITHHELD_LINE.to_owned())),
    ] {
        assert_eq!(
            agent.invoke_using(invocation(&cancellation), fixture(mode)),
            Err(error)
        );
    }
}

#[test]
fn timed_out_agent_is_terminated() {
    let cancellation = AtomicBool::new(false);
    let agent = connector(python(), EffectClass::Pure);
    let mut request = invocation(&cancellation);
    request.timeout = Duration::from_millis(600);
    assert_eq!(
        agent.invoke_using(request, fixture("timeout")),
        Err(Error::TimedOut)
    );
}

#[test]
fn platform_launch_has_no_unconfined_fallback() {
    let cancellation = AtomicBool::new(false);
    // This native program exits successfully without speaking the protocol. Only a successful
    // sandbox launch may yield a frame error. Sandboxing denied by the enclosing Worker is
    // reported as unavailable before any call is sent.
    let agent = connector("/usr/bin/true".into(), EffectClass::Pure);
    assert!(matches!(
        agent.invoke(invocation(&cancellation)),
        Err(Error::ConfinementUnavailable | Error::Frame)
    ));
    #[cfg(unix)]
    assert!(matches!(
        agent.invoke_rpc_fd(invocation(&cancellation), Vec::new()),
        Err(Error::ConfinementUnavailable | Error::Frame)
    ));
}

#[test]
fn confinement_never_connects_to_the_hosts_loopback_listener() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let mut command = confinement::command(Path::new("/usr/bin/curl")).unwrap();
    command.args([
        "--disable",
        "--silent",
        "--noproxy",
        "*",
        "--max-time",
        "2",
        "--",
        &url,
    ]);
    let output = af_process::run_supervised_captured_bounded(
        &mut command,
        None,
        Duration::from_secs(10),
        ExitPolicy::KillProcessGroup,
        None,
        4096,
    );
    match output.status {
        // The platform launcher can fail before entering confinement on restricted hosts.
        Err(SupervisedError::Spawn(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(status) => assert!(!status.success(), "agent reached the loopback server"),
        result => panic!("unexpected confinement probe result: {result:?}"),
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn agents_accept_only_matching_protocols_and_nonce_shapes() {
    let agent = connector("/fixture".into(), EffectClass::Pure);
    let hello = Hello {
        protocol: agent.protocol.clone(),
        launch_nonce: "a".repeat(64),
    };
    assert_eq!(hello.clone().accept(&agent.protocol), Ok(hello.clone()));
    let mut wrong = hello.clone();
    wrong.protocol.wit_world_digest = format!("sha256:{}", "f".repeat(64));
    assert_eq!(wrong.accept(&agent.protocol), Err(Error::ProtocolMismatch));
    let mut wrong = hello;
    wrong.launch_nonce = "A".repeat(64);
    assert_eq!(wrong.accept(&agent.protocol), Err(Error::ProtocolMismatch));
}

#[test]
fn broker_mount_delivers_only_the_admitted_bytes() {
    let bytes = b"synthetic mount".to_vec();
    let handle = MountHandle {
        name: "fixture".into(),
        digest: format!("sha256:{}", hex(&Sha256::digest(&bytes))),
        size_bytes: bytes.len() as u64,
        artifact_ref: Some("captured".into()),
        transport: MountTransport::BrokerArtifactStream {
            artifact_ref: "captured".into(),
        },
    };
    assert!(matches!(
        ArtifactMount::bind(handle.clone(), b"changed bytes!!".to_vec()),
        Err(Error::InvalidDeclaration)
    ));
    let cancellation = AtomicBool::new(false);
    let agent = connector(python(), EffectClass::Pure);
    let mut request = invocation(&cancellation);
    request
        .mounts
        .push(ArtifactMount::bind(handle, bytes).unwrap());
    assert_eq!(
        agent.invoke_using(request, fixture("mount")).unwrap(),
        json!("synthetic mount")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_worker_launches_a_real_signed_child() {
    let mut command = confinement::command(Path::new("/usr/bin/true")).unwrap();
    let output = af_process::run_supervised_captured_bounded(
        &mut command,
        None,
        std::time::Duration::from_secs(5),
        af_process::ExitPolicy::KillProcessGroup,
        None,
        4096,
    )
    .into_result()
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success()
        && stderr.contains("sandbox_apply: Operation not permitted")
        && std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none()
    {
        eprintln!("{stderr}");
        return;
    }
    assert!(
        output.status.success(),
        "/usr/bin/true: {} {stderr}",
        output.status
    );
}

pub(crate) fn pool_worker_evidence_schema() -> jsonschema::Validator {
    let schema = serde_json::from_str(include_str!(
        "../../../schemas/afl-pool-worker-evidence-v1.json"
    ))
    .unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

#[test]
fn versioned_pool_connector_calls_and_completions_match_evidence_schema() {
    let identity = InvocationIdentity {
        idempotency_key: "recorded-key".into(),
        request_digest: format!("sha256:{}", "9".repeat(64)),
    };
    let call = || DurableCall {
        identity: identity.clone(),
        operation: "fetch".into(),
        arguments: json!({}),
    };
    let schema = pool_worker_evidence_schema();
    for call in [
        HostMessage::Dispatch(call()),
        HostMessage::Reconcile(call()),
    ] {
        let mut value = serde_json::to_value(call).unwrap();
        assert!(schema.is_valid(&value));
        assert!(serde_json::from_value::<HostMessage>(value.clone()).is_ok());
        value["params"]["unexpected"] = json!(true);
        assert!(!schema.is_valid(&value));
        assert!(serde_json::from_value::<HostMessage>(value).is_err());
    }
    let receipt = AgentMessage::Completed(protocol::DurableResult {
        identity,
        result: json!({"title":"fixture"}),
        usage: Some(ObservedUsage {
            cost_microusd: 17,
            tokens: 12,
        }),
    });
    let value = serde_json::to_value(receipt).unwrap();
    assert!(schema.is_valid(&value));
    assert!(matches!(
        serde_json::from_value(value),
        Ok(AgentMessage::Completed(_))
    ));
}
