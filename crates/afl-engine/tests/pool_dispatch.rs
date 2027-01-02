//! Integration tests for Stage 4C `afl-env/1` parsing, schema parity, and
//! homelab worker pool placement admission (`launch.lock`, worker readiness,
//! and minimum disk-floor checks).

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

use afl_engine::pool::{
    DEFAULT_MIN_FREE_DISK_BYTES, Environment, LAUNCH_LOCK_FILE, LaunchLock, LocalHostProbe, Os,
    PlacementRequest, PoolDispatchMode, PoolError, ResolvedPool, WorkerProbe, WorkerStatus,
    admit_pool_placement,
};
use serde_json::Value;

fn workspace_root() -> PathBuf {
    if let Some(root) = std::env::var_os("AF_WORKSPACE_ROOT") {
        return PathBuf::from(root);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate sits under workspace/crates")
        .to_path_buf()
}

fn env_schema() -> jsonschema::Validator {
    let path = workspace_root().join("schemas/afl-env-v1.json");
    let schema: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

struct StubProbe(WorkerStatus);

impl WorkerProbe for StubProbe {
    fn inspect(&self, _pool: &ResolvedPool<'_>) -> Result<WorkerStatus, PoolError> {
        Ok(self.0.clone())
    }
}

fn bench_status() -> WorkerStatus {
    WorkerStatus {
        ready: true,
        reason: None,
        os: Os::Linux,
        worker_fingerprint: "hw:epyc-9354-linux-x86_64:rev4".into(),
        placement_labels: ["af-homelab-pool", "isolated-bench"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        active_lanes: 2,
        available_shm_bytes: 16 * 1024 * 1024 * 1024,
        free_disk_bytes: 50 * 1024 * 1024 * 1024,
    }
}

#[test]
fn example_and_stage4_remote_pool_configs_match_afl_env_v1_schema() {
    let schema = env_schema();
    let example_path = workspace_root().join("docs/design/afl-v1/scenarios/afl.env.example.toml");
    let example_text = fs::read_to_string(example_path).unwrap();
    let example_toml: toml::Value = toml::from_str(&example_text).unwrap();
    assert!(schema.is_valid(&serde_json::to_value(&example_toml).unwrap()));

    let env = Environment::parse(&example_text).unwrap();
    let bench = env.resolve_pool("env.bench_pool").unwrap();
    assert_eq!(bench.id, "bench_pool");
    assert_eq!(
        bench.pool.effective_dispatch_mode(),
        PoolDispatchMode::Local
    );
    assert_eq!(
        bench.pool.effective_min_free_disk_bytes(),
        DEFAULT_MIN_FREE_DISK_BYTES
    );
    assert!(bench.pool.effective_require_launch_lock());

    let remote_text = format!(
        "{example_text}\n[pools.homelab_remote]\nos_targets = [\"linux\"]\nworker_fingerprint = \"hw:epyc-9354-linux-x86_64:rev4\"\nmax_lanes = 16\nmax_shm_bytes = 17179869184\nplacement_labels = [\"af-homelab-pool\", \"isolated-bench\"]\ndispatch_mode = \"remote\"\nendpoint = \"ssh://bench-02.homelab.lan\"\nmin_free_disk_bytes = 21474836480\nrequire_launch_lock = true\nreadiness_timeout_ms = 10000\n"
    );
    let remote_toml: toml::Value = toml::from_str(&remote_text).unwrap();
    assert!(schema.is_valid(&serde_json::to_value(&remote_toml).unwrap()));
    let remote_env = Environment::parse(&remote_text).unwrap();
    let remote = remote_env.resolve_pool("env.homelab_remote").unwrap();
    assert_eq!(
        remote.pool.effective_dispatch_mode(),
        PoolDispatchMode::Remote
    );
    assert_eq!(
        remote.pool.endpoint.as_deref(),
        Some("ssh://bench-02.homelab.lan")
    );
    assert_eq!(remote.pool.effective_min_free_disk_bytes(), 21_474_836_480);
}

#[test]
fn bench_pool_refuses_held_launch_lock_and_symlink_lock_file() {
    let example_path = workspace_root().join("docs/design/afl-v1/scenarios/afl.env.example.toml");
    let env = Environment::parse(&fs::read_to_string(example_path).unwrap()).unwrap();
    let probe = StubProbe(bench_status());

    let lock_dir = tempfile::tempdir().unwrap();
    let held = LaunchLock::try_acquire(lock_dir.path(), "bench_pool").unwrap();
    let busy = admit_pool_placement(
        &env,
        &PlacementRequest::for_pool("env.bench_pool"),
        lock_dir.path(),
        &probe,
    )
    .unwrap_err();
    assert!(matches!(busy, PoolError::LaunchLockBusy { .. }));
    drop(held);

    let admitted = admit_pool_placement(
        &env,
        &PlacementRequest::for_pool("env.bench_pool"),
        lock_dir.path(),
        &probe,
    )
    .unwrap();
    assert_eq!(admitted.pool_id, "bench_pool");
    drop(admitted);

    let symlink_dir = tempfile::tempdir().unwrap();
    let target = symlink_dir.path().join("other");
    fs::write(&target, b"").unwrap();
    symlink(&target, symlink_dir.path().join(LAUNCH_LOCK_FILE)).unwrap();
    let err = admit_pool_placement(
        &env,
        &PlacementRequest::for_pool("env.bench_pool"),
        symlink_dir.path(),
        &probe,
    )
    .unwrap_err();
    assert!(matches!(err, PoolError::LaunchLockIo { .. }));
}

#[test]
fn local_host_probe_enforces_real_statvfs_disk_floor() {
    let dir = tempfile::tempdir().unwrap();
    let current_os = match Os::current() {
        Os::Linux => "linux",
        Os::Macos => "macos",
        Os::Windows => "windows",
    };
    let make_env = |floor: u64| {
        Environment::parse(&format!(
            r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[pools.bench_pool]
os_targets = ["{current_os}"]
worker_fingerprint = "hw:local-test:rev1"
max_lanes = 4
max_shm_bytes = 1073741824
placement_labels = ["isolated-bench"]
min_free_disk_bytes = {floor}
require_launch_lock = true
"#
        ))
    };

    let probe = LocalHostProbe {
        volume_path: dir.path().to_path_buf(),
        ready: true,
        not_ready_reason: None,
        worker_fingerprint: "hw:local-test:rev1".into(),
        placement_labels: BTreeSet::from(["isolated-bench".to_owned()]),
        active_lanes: 0,
        available_shm_bytes: 1_073_741_824,
    };

    // Bypassing the mandatory 12 GiB floor must be refused at parse time.
    let low_floor_err = make_env(1).unwrap_err();
    assert!(matches!(
        low_floor_err,
        PoolError::InvalidPool(ref id, _) if id == "bench_pool"
    ));

    let valid_floor = make_env(DEFAULT_MIN_FREE_DISK_BYTES).unwrap();
    let result = admit_pool_placement(
        &valid_floor,
        &PlacementRequest::for_pool("env.bench_pool"),
        dir.path(),
        &probe,
    );
    match result {
        Ok(lease) => {
            assert!(lease.free_disk_bytes >= DEFAULT_MIN_FREE_DISK_BYTES);
            assert_eq!(lease.floor_bytes, DEFAULT_MIN_FREE_DISK_BYTES);
            drop(lease);
        }
        Err(PoolError::DiskFloorRefused {
            free_bytes,
            floor_bytes,
            ..
        }) => {
            assert_eq!(floor_bytes, DEFAULT_MIN_FREE_DISK_BYTES);
            assert!(free_bytes < DEFAULT_MIN_FREE_DISK_BYTES);
        }
        Err(other) => panic!("unexpected pool error: {other}"),
    }

    let impossible_floor = make_env(u64::MAX).unwrap();
    let refused = admit_pool_placement(
        &impossible_floor,
        &PlacementRequest::for_pool("env.bench_pool"),
        dir.path(),
        &probe,
    )
    .unwrap_err();
    assert!(matches!(
        refused,
        PoolError::DiskFloorRefused {
            floor_bytes: u64::MAX,
            ..
        }
    ));
}

#[test]
fn active_dispatch_cancellation_holds_worker_lock_until_handler_exits_and_reconciles() {
    use std::{
        os::unix::net::UnixListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    use afl_engine::{
        pool::{
            PoolWorkerConfig, PoolWorkerServer, RemoteAllowance, RemoteDispatchRequest,
            WorkerCallError, WorkerCallHandler, WorkerOutcome, admit_remote_pool_placement,
            dispatch_remote_pool_call_with_usage, generate_worker_signing_key,
            reconcile_remote_pool_call,
        },
        reducer::execution::{Allowance, Call, DispatchKind, OperationPin},
        storage::{
            ConsumerBinding, EffectKey, EffectRequest, FrameKey, Reservation, RunHeader, Store,
        },
    };
    use serde_json::json;

    struct InterruptedHandler {
        started: mpsc::Sender<()>,
        cancelled: mpsc::Sender<()>,
        exit: Mutex<mpsc::Receiver<()>>,
        underlying_result: PathBuf,
    }

    impl WorkerCallHandler for InterruptedHandler {
        fn execute(
            &self,
            request: &RemoteDispatchRequest,
            cancellation: &AtomicBool,
        ) -> Result<WorkerOutcome, WorkerCallError> {
            fs::write(&self.underlying_result, &request.idempotency_key).unwrap();
            self.started.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancellation.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "cancellation never reached handler"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            self.cancelled.send(()).unwrap();
            self.exit
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            // The operation committed before cancellation, but its response was interrupted.
            Err("response lost after commit".into())
        }

        fn reconcile(
            &self,
            request: &RemoteDispatchRequest,
            _: &AtomicBool,
        ) -> Result<Option<WorkerOutcome>, WorkerCallError> {
            assert_eq!(
                fs::read_to_string(&self.underlying_result).unwrap(),
                request.idempotency_key
            );
            Ok(Some((
                json!("committed"),
                Some(RemoteAllowance {
                    tokens: 2,
                    cost_microusd: 3,
                }),
            )))
        }
    }

    let client_a = tempfile::tempdir().unwrap();
    let client_b = tempfile::tempdir().unwrap();
    let mut store_a = Store::create(client_a.path().join("runs.sqlite")).unwrap();
    let mut store_b = Store::create(client_b.path().join("runs.sqlite")).unwrap();
    let args = json!({});
    let frame = FrameKey::new("fk1:bench").unwrap();
    let effect = |run: &str| EffectRequest {
        key: EffectKey {
            authority_instance_id: "test".into(),
            effect_id: run.into(),
        },
        run_id: run.into(),
        frame: frame.clone(),
        idempotency_key: format!("bench-{run}"),
        consumer: ConsumerBinding {
            op_id: "bench".into(),
            args_jcs: b"{}".to_vec(),
        },
    };
    let first = effect("client-a");
    let second = effect("client-b");
    let header = RunHeader {
        pin_digest: "fixture-pin".into(),
        bytes: br#"{"fixture":"pool-cancellation"}"#.to_vec(),
    };
    for (store, effect) in [(&mut store_a, &first), (&mut store_b, &second)] {
        store.record_run(&effect.run_id, &header).unwrap();
        assert!(matches!(
            store.reserve_effect(effect).unwrap(),
            Reservation::Send
        ));
    }

    let work = tempfile::tempdir().unwrap();
    let socket = work.path().join("worker.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let key = generate_worker_signing_key().unwrap();
    let configuration = || PoolWorkerConfig {
        work_dir: work.path().to_path_buf(),
        worker_fingerprint: Some("fixture".into()),
        placement_labels: BTreeSet::new(),
        max_lanes: 2,
        available_shm_bytes: Some(0),
        free_disk_bytes_override: Some(2 * DEFAULT_MIN_FREE_DISK_BYTES),
        signing_key: key.clone(),
    };
    let server = PoolWorkerServer::new(configuration()).unwrap();
    let contender = PoolWorkerServer::new(configuration()).unwrap();
    let other_socket = work.path().join("other.sock");
    let other_listener = UnixListener::bind(&other_socket).unwrap();
    let environment = |socket: &Path| {
        Environment::parse(&format!(
            r#"
schema = "afl-env/1"
[runtime]
max_slew_ppm = 100500
[pools.bench_pool]
os_targets = ["linux", "macos"]
worker_fingerprint = "fixture"
max_lanes = 2
max_shm_bytes = 0
placement_labels = []
endpoint = "unix://{}"
worker_verifying_key = "{}"
"#,
            socket.display(),
            server.verifying_key_base64()
        ))
        .unwrap()
    };
    let env = environment(&socket);
    let other_env = environment(&other_socket);
    let placement = PlacementRequest::for_pool("env.bench_pool");
    let digest = format!("sha256:{}", "a".repeat(64));
    let (started_tx, started_rx) = mpsc::channel();
    let (cancelled_tx, cancelled_rx) = mpsc::channel();
    let (exit_tx, exit_rx) = mpsc::channel();
    let handler = Arc::new(InterruptedHandler {
        started: started_tx,
        cancelled: cancelled_tx,
        exit: Mutex::new(exit_rx),
        underlying_result: work.path().join("underlying-result"),
    });
    server.register_connector("bench", &digest, handler.clone());
    contender.register_connector("bench", &digest, handler);
    let first_shutdown = AtomicBool::new(false);
    let shutdown = AtomicBool::new(false);
    let cancel = AtomicBool::new(false);
    let reconcile_cancel = AtomicBool::new(false);
    let pin = OperationPin {
        adapter_digest: digest,
        authority_instance_id: "test".into(),
        kind: DispatchKind::Local,
        ceiling: Allowance {
            tokens: 2,
            cost_microusd: 3,
        },
    };
    let call = |cancellation| Call {
        frame: &frame,
        operation: "bench",
        arguments: &args,
        provider: None,
        pin: &pin,
        timeout: Duration::from_secs(10),
        tools: &[],
        memory_bindings: vec![],
        memory_snapshots: vec![],
        read_only: true,
        result_type: &args,
        cancellation,
        placement: Some("env.bench_pool"),
        pool_target: None,
        local_launch_lock: None,
        workspace_access: None,
    };
    let result = std::thread::scope(|scope| {
        struct Shutdown<'a>(&'a AtomicBool);
        impl Drop for Shutdown<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _shutdown = Shutdown(&shutdown);
        let stop_first = Shutdown(&first_shutdown);
        let serving_first = scope.spawn(|| server.serve_unix(listener, &first_shutdown).unwrap());
        scope.spawn(|| contender.serve_unix(other_listener, &shutdown).unwrap());
        assert!(matches!(
            admit_remote_pool_placement(&env, &placement, None),
            Err(PoolError::WorkerNotReady { .. })
        ));
        server.set_ready(true, None);
        contender.set_ready(true, None);
        let lease = admit_remote_pool_placement(&env, &placement, None).unwrap();
        let local_probe = LocalHostProbe {
            volume_path: work.path().to_path_buf(),
            ready: true,
            not_ready_reason: None,
            worker_fingerprint: "fixture".into(),
            placement_labels: BTreeSet::new(),
            active_lanes: 0,
            available_shm_bytes: 0,
        };
        let mut local_env = env.clone();
        let local_pool = local_env.pools.get_mut("bench_pool").unwrap();
        local_pool.endpoint = None;
        local_pool.dispatch_mode = Some(PoolDispatchMode::Local);
        assert!(matches!(
            local_probe.admit(&local_env, &placement),
            Err(PoolError::LaunchLockBusy { path, .. }) if path == work.path().join(LAUNCH_LOCK_FILE)
        ));
        let target = lease.target();
        let dispatch = scope.spawn({
            let cancel = &cancel;
            let first = &first;
            let call = &call;
            move || dispatch_remote_pool_call_with_usage(&target, &call(cancel), first, None)
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let path = fs::read_dir(work.path().join("idempotency"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let check_record = || {
            let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let schema: Value = serde_json::from_str(include_str!(
                "../../../schemas/afl-worker-invocation-v1.json"
            ))
            .unwrap();
            assert!(
                jsonschema::validator_for(&schema)
                    .unwrap()
                    .is_valid(&record)
            );
            record
        };
        let pending = check_record();
        assert_eq!(pending["request"]["run_id"], first.run_id);
        assert_eq!(pending["request"]["idempotency_key"], first.idempotency_key);
        assert!(pending["response"].is_null());
        assert!(matches!(
            admit_remote_pool_placement(&other_env, &placement, None),
            Err(PoolError::LaunchLockBusy { .. })
        ));
        cancel.store(true, Ordering::Release);
        cancelled_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The handler has observed cancellation and is still supervising termination.
        assert!(matches!(
            admit_remote_pool_placement(&other_env, &placement, None),
            Err(PoolError::LaunchLockBusy { .. })
        ));
        exit_tx.send(()).unwrap();
        assert!(matches!(
            dispatch.join().unwrap(),
            Err(PoolError::Cancelled { .. })
        ));
        drop(lease);

        // A release acknowledgement can precede the worker's lease cleanup.
        let release_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let active_lanes = server.status_payload().unwrap().active_lanes;
            if active_lanes == 0 {
                break;
            }
            let remaining = release_deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "first worker still has {active_lanes} active lanes after cancellation"
            );
            std::thread::sleep(Duration::from_millis(5).min(remaining));
        }
        // The dispatch thread can still hold its own launch lock reference after
        // removing the lease. Joining the server drains its connection threads.
        drop(stop_first);
        serving_first.join().unwrap();

        let second_lease = admit_remote_pool_placement(&other_env, &placement, None).unwrap();
        let other_target = second_lease.target();
        drop(second_lease);
        // The second server has the same durable directory but never executed the first call.
        let result = reconcile_remote_pool_call(&other_target, &call(&reconcile_cancel), &first)
            .unwrap()
            .unwrap();
        assert_eq!(check_record()["response"]["usage"]["tokens"], 2);
        result
    });
    assert_eq!(result.0, json!("committed"));
    assert_eq!(result.1.unwrap().cost_microusd, 3);
}

#[test]
fn codex_subscription_uses_zero_metered_cost_without_relaxing_api_ceilings() {
    let schema = env_schema();
    for (backend, endpoint, cost, enforcement, accepted) in [
        (
            "codex-subscription",
            "codex-cli",
            "0.0",
            "soft_per_attempt",
            true,
        ),
        ("codex-subscription", "codex-cli", "0.0", "hard", false),
        (
            "codex-subscription",
            "codex-cli",
            "0.1",
            "soft_per_attempt",
            false,
        ),
        (
            "codex-subscription",
            "https://example.invalid",
            "0.0",
            "soft_per_attempt",
            false,
        ),
        (
            "codex-personal",
            "https://example.invalid",
            "0.0",
            "soft_per_attempt",
            false,
        ),
        (
            "afl-https-inference",
            "https://example.invalid",
            "0.1",
            "hard",
            true,
        ),
    ] {
        let text = format!(
            r#"schema = "afl-env/1"
[runtime]
max_slew_ppm = 100
[providers.fixture]
backend = "{backend}"
endpoint = "{endpoint}"
model = "fixture"
reasoning_effort = "low"
max_attempt_cost_usd = {cost}
budget_enforcement = "{enforcement}"
credential_ref = "fixture:profile"
"#
        );
        let value: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(
            schema.is_valid(&serde_json::to_value(value).unwrap()),
            accepted,
            "{text}"
        );
        assert_eq!(Environment::parse(&text).is_ok(), accepted, "{text}");
    }
}

#[test]
fn claude_subscription_uses_zero_metered_cost_without_relaxing_api_ceilings() {
    let schema = env_schema();
    for (endpoint, cost, enforcement, accepted) in [
        ("claude-cli", "0.0", "soft_per_attempt", true),
        ("claude-cli", "0.0", "hard", false),
        ("claude-cli", "0.1", "soft_per_attempt", false),
        ("codex-cli", "0.0", "soft_per_attempt", false),
        ("https://example.invalid", "0.0", "soft_per_attempt", false),
    ] {
        let text = format!(
            r#"schema = "afl-env/1"
[runtime]
max_slew_ppm = 100
[providers.fixture]
backend = "claude-subscription"
endpoint = "{endpoint}"
model = "claude-opus-5-6"
reasoning_effort = "high"
max_attempt_cost_usd = {cost}
budget_enforcement = "{enforcement}"
credential_ref = "claude-profile:fixture"
"#
        );
        let value: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(
            schema.is_valid(&serde_json::to_value(value).unwrap()),
            accepted,
            "{text}"
        );
        assert_eq!(Environment::parse(&text).is_ok(), accepted, "{text}");
    }
}

#[test]
fn antigravity_uses_zero_metered_cost_without_relaxing_api_ceilings() {
    let schema = env_schema();
    for (backend, endpoint, cost, enforcement, accepted) in [
        ("antigravity", "agy-cli", "0.0", "soft_per_attempt", true),
        ("antigravity", "agy-cli", "0.0", "hard", false),
        ("antigravity", "agy-cli", "0.1", "soft_per_attempt", false),
        (
            "antigravity",
            "https://example.invalid",
            "0.0",
            "soft_per_attempt",
            false,
        ),
        ("antigravity", "codex-cli", "0.0", "soft_per_attempt", false),
        (
            "afl-https-inference",
            "https://example.invalid",
            "0.1",
            "hard",
            true,
        ),
    ] {
        let text = format!(
            r#"schema = "afl-env/1"
[runtime]
max_slew_ppm = 100
[providers.fixture]
backend = "{backend}"
endpoint = "{endpoint}"
model = "gemini-4-neon-high"
reasoning_effort = "high"
max_attempt_cost_usd = {cost}
budget_enforcement = "{enforcement}"
credential_ref = "antigravity-profile:fixture"
"#
        );
        let value: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(
            schema.is_valid(&serde_json::to_value(value).unwrap()),
            accepted,
            "{text}"
        );
        assert_eq!(Environment::parse(&text).is_ok(), accepted, "{text}");
    }
}
