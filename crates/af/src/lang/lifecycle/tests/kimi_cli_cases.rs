use super::*;
use af_runner_kimi_cli::{Profile, configured_models};
use std::{
    io::{self, Read},
    net::TcpListener,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    time::{Duration, Instant},
};

const ENDPOINT: &str = "https://fixture.invalid/coding/v1";
const PROVIDER: &str = "@std/agent@1.run@1";
const WORKFLOW: &str = r#"afl 1
workflow unavailable {
  limits { max_wall: 5m, max_active_wall: 4m, max_cost_usd: 1 }
  memory review_notes : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  agent worker {
    provider: env.kimi_cli
    timeout: 30s
    read_only: true
    memory: [review_notes]
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: ["fixture prompt"], max_tokens: 16000, on_overflow: fail }
  step response = agent.run(agent: worker, context: ctx)
  outputs { value: response.blockers }
}
"#;
const FIXTURE: &str = r#"
import assert from 'node:assert/strict';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';

const [promptFlag, prompt, formatFlag, format, modelFlag, model] = process.argv.slice(2);
assert.deepEqual([promptFlag, formatFlag, format, modelFlag, model],
                 ['-p', '--output-format', 'stream-json', '-m', 'fixture']);
const config = fs.readFileSync(path.join(process.env.KIMI_CODE_HOME, 'config.toml'), 'utf8');
assert.match(config, /af-broker-placeholder/);
assert.doesNotMatch(config, /fixture-private-key|fixture-sibling-key/);
assert.equal(process.env.AWS_SECRET_ACCESS_KEY, undefined);
assert.throws(() => fs.readFileSync(OUTSIDE_SECRET));
assert.equal(await new Promise(resolve => {
    const socket = net.connect({ host: '127.0.0.1', port: TEST_PORT });
    socket.on('error', () => resolve(false));
    socket.on('connect', () => { socket.destroy(); resolve(true); });
}), false);
await assert.rejects(fetch('https://other.invalid/coding/v1/chat/completions', { method: 'POST' }));
if (prompt.includes('fixture-no-relay')) {
    fs.writeSync(1, '{"role":"usage","prompt_tokens":12,"completion_tokens":8,"prompt_cache_hit_tokens":2}\n');
    process.exit(0);
}
const reply = await fetch(process.env.AF_KIMI_ENDPOINT, {
    method: 'POST',
    body: JSON.stringify({ model: 'fixture-upstream', stream: true, max_completion_tokens: 500,
                          messages: [{ role: 'user', content: prompt }] }),
});
assert.equal(await reply.text(), 'data: [DONE]\n\n');

if (prompt.includes('fixture-malformed')) console.log('invalid stream');
if (prompt.includes('fixture-nonzero')) process.exitCode = 7;
const replacement = prompt.includes('fixture-repair-rejected') ? 'unexpected' : 'fixed';
const result = prompt.includes('fixture-repair')
    ? { patch: 'diff --git a/answer b/answer\n--- a/answer\n+++ b/answer\n@@ -1 +1 @@\n-pass\n+' + replacement + '\n' }
    : { blockers: 0, summary: 'fake Kimi review' };
const marker = '\n\nWorker request:\n';
assert.ok(prompt.includes(marker));
const request = JSON.parse(prompt.slice(prompt.indexOf(marker) + marker.length));
assert.deepEqual(Object.keys(request.output_schemas.result.properties).sort(),
                 Object.keys(result).sort());
const typed = JSON.stringify({ schema: 'af.worker-reply/1', outputs: { result: [result] } });
if (prompt.includes('fixture-crossing')) console.log(' '.repeat(4050));
else console.log(JSON.stringify({ role: 'assistant', content: '\x60\x60\x60json\n' + typed + '\n\x60\x60\x60' }));
console.log(JSON.stringify({ role: 'meta', type: 'turn.usage',
    prompt_tokens: prompt.includes('fixture-overreported') ? 34000 : 12,
    completion_tokens: 8, prompt_cache_hit_tokens: 2 }));
if (prompt.includes('fixture-truncated')) {
    console.log('{"role":"usage","prompt_tokens":12,"unknown":2}');
    process.stdout.write('{"role":');
}
if (prompt.includes('fixture-oversized')) console.log(' '.repeat(4096));
if (prompt.includes('fixture-wrong-model')) {
    const version = JSON.stringify({ role: 'meta', type: 'system.version', model: 'other-model' });
    // With the newline this frame alone fits the aggregate bound.
    console.log(prompt.includes('fixture-wrong-model-crossing') ? version.padEnd(4095) : version);
}
"#;

fn configure_kimi(
    f: &Fixture,
    node: &Path,
    repo: Option<Value>,
) -> (UnixListener, std::net::TcpListener) {
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    write_kimi_host(f, node, repo, port.local_addr().unwrap().port());
    let listener = UnixListener::bind(f.dir.path().join("provider.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    (listener, port)
}

fn write_kimi_host(f: &Fixture, node: &Path, repo: Option<Value>, denied_network_port: u16) {
    let dir = f.dir.path();
    let profile_path = dir.join("kimi-profile").canonicalize().unwrap_or_else(|_| {
        fs::create_dir(dir.join("kimi-profile")).unwrap();
        dir.join("kimi-profile").canonicalize().unwrap()
    });
    fs::set_permissions(&profile_path, fs::Permissions::from_mode(0o700)).unwrap();
    let config = profile_path.join("config.toml");
    fs::write(
        &config,
        format!(
            r#"
default_model = "fixture"
[models.fixture]
provider = "fixture"
model = "fixture-upstream"
max_context_size = 65536
[providers.fixture]
type = "kimi"
base_url = "{ENDPOINT}"
api_key = "fixture-private-key"
[providers.sibling]
type = "kimi"
base_url = "https://outside.invalid"
api_key = "fixture-sibling-key"
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let profile = Profile::stage(&profile_path).unwrap();
    let model = configured_models(&profile).unwrap().models.remove(0).id;
    f.write(
        "env.toml",
        &format!(
            r#"
schema = "afl-env/1"
[runtime]
max_slew_ppm = 100
[providers.kimi_cli]
backend = "kimi-cli"
endpoint = "{ENDPOINT}"
model = "{model}"
reasoning_effort = "default"
max_attempt_cost_usd = 0.25
budget_enforcement = "soft_per_attempt"
credential_ref = "fixture://kimi-personal"
"#
        ),
    );
    let entry = dir.join("fake-kimi.mjs");
    f.write("outside-secret", "test-only outside secret");
    f.write(
        "fake-kimi.mjs",
        &FIXTURE
            .replace(
                "OUTSIDE_SECRET",
                &json!(dir.join("outside-secret")).to_string(),
            )
            .replace("TEST_PORT", &denied_network_port.to_string()),
    );
    let key = dir.join("kimi-signer.key");
    let keys = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    fs::write(&key, keys.sk.to_box(None).unwrap().into_string()).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();

    let env = fs::read(dir.join("env.toml")).unwrap();
    let args = json!({
        "type":"object", "required":["provider","context","model","effort","max_output_tokens"],
        "properties":{"provider":{"const":"kimi_cli"}, "context":{"type":"object"}, "model":{"const":model},
                      "effort":{"const":"default"}, "max_output_tokens":{"const":80}}
    });
    let result = json!({"oneOf":[
        {"type":"object","additionalProperties":false,"required":["patch_ref"],
         "properties":{"patch_ref":{"type":"string"}}},
        {"type":"object","additionalProperties":false,"required":["blockers","summary"],
         "properties":{"blockers":{"type":"integer"},"summary":{"type":"string"}}}
    ]});
    let mut host: Value =
        toml::from_str(&fs::read_to_string(dir.join("host.toml")).unwrap()).unwrap();
    let admin = SigningKey::from_bytes(&[89; 32]);
    host["anchor"]["policy_admins"]["keys"] = json!({"admin":public(&admin)});
    let mut trust: toml::Table =
        toml::from_str(&fs::read_to_string(dir.join("trust.toml")).unwrap()).unwrap();
    let mut body = serde_json::to_value(&trust).unwrap();
    body["packages"]["@af/git@1"] = json!({
        "allowed_ops":["checkout_worktree","seal_snapshot","release_worktree","apply_patch"],
        "allowed_effect_classes":["read_only","cas_mutation","reconcilable_mutation"],
        "allowed_attestations":["observation"]
    });
    body["packages"]["@std/exec@1"] =
        json!({"allowed_ops":["run"],"allowed_effect_classes":["sandbox_exec"]});
    body["workflows"]["unavailable"]["allowed_ops"] = json!([
        PROVIDER,
        "@af/git@1.checkout_worktree@1",
        "@af/git@1.seal_snapshot@1",
        "@af/git@1.release_worktree@1",
        "@af/git@1.apply_patch@1",
        "@std/exec@1.run@1"
    ]);
    trust = toml::Value::try_from(body)
        .unwrap()
        .as_table()
        .unwrap()
        .clone();
    let signed = VerifiedTrust::signing_bytes(&toml::to_string(&trust).unwrap()).unwrap();
    trust["root_signatures"] =
        toml::Value::try_from(json!([{"signer":"root","signature":sign(&f.root,&signed)}]))
            .unwrap();
    trust["policy_admin_signatures"] =
        toml::Value::try_from(json!([{"signer":"admin","signature":sign(&admin,&signed)}]))
            .unwrap();
    f.write("trust.toml", &toml::to_string(&trust).unwrap());
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
    );
    let attempts = if repo.is_some() { 2 } else { 1 };
    host["execution"] = json!({
        "clock":{"max_slew_ppm":100,"utc_error_ms":20},
        "run_ceiling":{"cost_microusd":250000 * attempts,"tokens":33600 * attempts},
        "providers":{"kimi_cli":{
            "harness":{
                "executable":node,"executable_digest":digest(&fs::read(node).unwrap()),
                "authority_instance_id":"fixture-kimi","repositories":["local/example"],
                "protocol":provider::kimi_cli::protocol().unwrap(),
                "operation":{"name":PROVIDER,"args_schema_digest":af_connector::schema_digest(&args).unwrap(),
                             "args_schema":args,"effect_class":"inference","max_result_bytes":1024},
                "result_schema":result,"ceiling":{"cost_microusd":250000,"tokens":33600}
            },
            "endpoint":{"hostname":"fixture.invalid","address":"127.0.0.1","port":443,"path":"/coding/v1/chat/completions"},
            "credential_ref":"fixture://kimi-personal","environment_digest":digest(&env),
            "minisign_secret_key":key.canonicalize().unwrap(),
            "minisign_public_key":keys.pk.to_box().unwrap().into_string(),
            "max_request_bytes":16384,"max_response_bytes":4096,"max_output_tokens":80,
            "fixture_socket":dir.join("provider.sock"),
            "kimi_cli":{
                "binding":{"backend":"kimi-cli","model":model,"effort":"default",
                           "pricing":{"input":2000000,"cached_input":1000000,"output":5000000}},
                "profile":profile_path,"entrypoint":entry.canonicalize().unwrap(),
                "entrypoint_digest":digest(&fs::read(entry).unwrap())
            }
        }}
    });
    if let Some(repo) = repo {
        host["execution"]["local_repositories"] = repo;
    }
    f.write("host.toml", &toml::to_string(&host).unwrap());
}

fn fixture_reply(listener: &UnixListener, reply: impl FnOnce() -> Option<String>) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((mut socket, _)) => {
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut bytes = Vec::new();
                (&socket).take(16385).read_to_end(&mut bytes).unwrap();
                if let Some(response) = reply() {
                    socket.write_all(response.as_bytes()).unwrap();
                }
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                );
                return Some(serde_json::from_slice(&bytes).unwrap());
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("Kimi fixture: {error}"),
        }
    }
}

fn attempt(f: &Fixture, run: &str) -> (i64, i64, i64, Option<Vec<u8>>) {
    rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite"))
        .unwrap()
        .query_row(
            "SELECT count(*), sum(cost_microusd), sum(tokens), min(result) FROM operation_attempts
             JOIN effects USING (run_id, authority_id, effect_id) WHERE run_id = ?1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
}

fn node() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter_map(|dir| dir.join("node").canonicalize().ok())
        .find(|path| path.is_file())
}

fn stage_node(source: &Path, directory: &Path) -> PathBuf {
    // The CI tool cache can expose a group-writable Node binary even through a canonical path.
    // Pin a private fixture copy with explicit permissions instead of changing that installation.
    let staged = directory.join("node");
    fs::copy(source, &staged).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
    staged.canonicalize().unwrap()
}

#[test]
fn signed_kimi_cli_stages_node_without_inheriting_tool_cache_permissions() {
    let cache = tempfile::tempdir().unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let source = cache.path().join("node");
    let link = cache.path().join("path-node");
    fs::write(&source, b"fixture runtime").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o775)).unwrap();
    std::os::unix::fs::symlink(&source, &link).unwrap();

    let staged = stage_node(&link, fixture.path());
    assert_eq!(staged, fixture.path().canonicalize().unwrap().join("node"));
    let metadata = fs::symlink_metadata(&staged).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::read(staged).unwrap(), fs::read(&source).unwrap());
    assert_eq!(
        fs::metadata(source).unwrap().permissions().mode() & 0o777,
        0o775
    );
}

fn confined_node(node: &Path) -> bool {
    let home = tempfile::tempdir().unwrap();
    let entry = home.path().join("probe.mjs");
    fs::write(&entry, "console.log('ready')").unwrap();
    fs::write(home.path().join("bridge.cjs"), "").unwrap();
    fs::create_dir(home.path().join("work")).unwrap();
    #[cfg(target_os = "macos")]
    let available = Command::new("/usr/bin/sandbox-exec")
        .args([
            "-p",
            "(version 1)(allow default)(deny network*)",
            "/usr/bin/true",
        ])
        .output()
        .is_ok_and(|output| output.status.success());
    #[cfg(target_os = "linux")]
    let available = Command::new("/usr/bin/bwrap")
        .args([
            "--unshare-all",
            "--unshare-user",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/usr/bin/true",
        ])
        .output()
        .is_ok_and(|output| output.status.success());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let available = false;
    if !available {
        return false;
    }
    let output = af_connector::node_prompt(node, &entry, None, home.path(), &[])
        .unwrap()
        .output()
        .unwrap();
    // On macOS, `platform_node_prompt` intentionally restricts executable mappings to `/usr/lib`
    // and `/System/Library`; a Homebrew Node linked against external `@rpath/libnode.*.dylib`
    // cannot execute inside that strict Seatbelt profile, so report confined Node unavailable.
    #[cfg(target_os = "macos")]
    if !output.status.success()
        && String::from_utf8_lossy(&output.stderr).contains("Library not loaded: @rpath/libnode")
    {
        return false;
    }
    assert!(output.status.success(), "confined Node probe: {output:?}");
    assert_eq!(output.stdout, b"ready\n");
    true
}

#[test]
fn signed_kimi_cli_reports_the_mismatched_provider_field() {
    let f = Fixture::new();
    // Challenge admission must refuse before launching the configured executable.
    let executable = Path::new("/usr/bin/true").canonicalize().unwrap();
    write_kimi_host(&f, &executable, None, 0);
    f.write("inputs.json", "{}");
    let pin = f.pin(WORKFLOW, true);
    let host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    for (path, value, field) in [
        ("/endpoint/path", json!("/fixture-other"), "endpoint route"),
        ("/kimi_cli/binding/model", json!("fixture-other"), "model"),
        ("/kimi_cli/binding/effort", json!("fixture-other"), "effort"),
        (
            "/credential_ref",
            json!("fixture://other"),
            "credential_ref",
        ),
        (
            "/environment_digest",
            json!(digest(b"other")),
            "environment_digest",
        ),
        (
            "/harness/ceiling/cost_microusd",
            json!(249999),
            "harness.ceiling.cost_microusd",
        ),
        (
            "/harness/ceiling/tokens",
            json!(0),
            "harness.ceiling.tokens",
        ),
        (
            "/harness/operation/effect_class",
            json!("read_only"),
            "harness.operation.effect_class",
        ),
        ("/max_request_bytes", json!(0), "max_request_bytes"),
        ("/max_response_bytes", json!(0), "max_response_bytes"),
    ] {
        let mut changed = host.clone();
        *changed["execution"]["providers"]["kimi_cli"]
            .pointer_mut(path)
            .unwrap() = value;
        f.write("host.toml", &toml::to_string(&changed).unwrap());
        let failure = f.json(
            &[
                "auth-challenge",
                &pin,
                "--inputs",
                "inputs.json",
                "--on-behalf-of",
                STARTER,
            ],
            3,
            None,
        );
        assert_eq!(
            failure["error"],
            format!(
                "{pin}: AFL provider route or ceiling differs from the pinned environment: {field}"
            )
        );
    }
}

#[test]
fn an_oversized_kimi_prompt_fails_the_run_before_dispatch() {
    let f = Fixture::new();
    // The prompt is refused before the configured executable is launched.
    let executable = Path::new("/usr/bin/true").canonicalize().unwrap();
    write_kimi_host(&f, &executable, None, 0);
    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["execution"]["providers"]["kimi_cli"]["max_request_bytes"] = json!(256);
    f.write("host.toml", &toml::to_string(&host).unwrap());
    f.write("inputs.json", "{}");
    let pin = f.pin(WORKFLOW, true);
    let challenge = f.requester_challenge(&pin);
    let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let preimage: Value = serde_json::from_str(canonical).unwrap();
    let run = preimage["run"]["run_id"].as_str().unwrap();
    let proof = sign(&f.starter, canonical.as_bytes());
    let started = f.json(&Fixture::signed_args(&pin, &challenge, &proof), 1, None);
    assert!(
        started["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("InvalidArguments")),
        "{started}"
    );
    let status = f.json(&["status", run], 0, None);
    assert_eq!(status["status"], "failed", "{status}");
}

#[test]
fn a_kimi_call_is_refused_on_a_remote_pool_before_dispatch() {
    use afl_engine::{
        pool::{Os, PoolDispatchMode, PoolTarget},
        reducer::{
            Error,
            execution::{Call, Host},
        },
        storage::{ConsumerBinding, EffectKey, EffectRequest, FrameKey},
    };

    let f = Fixture::new();
    let executable = Path::new("/usr/bin/true").canonicalize().unwrap();
    write_kimi_host(&f, &executable, None, 0);
    let mut env = fs::read_to_string(f.dir.path().join("env.toml")).unwrap();
    for (pool, mode) in [
        ("near", "dispatch_mode = \"local\""),
        (
            "far",
            "dispatch_mode = \"remote\"\nendpoint = \"ssh://worker.invalid\"",
        ),
    ] {
        env.push_str(&format!(
            r#"
[pools.{pool}]
os_targets = ["linux"]
worker_fingerprint = "fixture"
max_lanes = 1
max_shm_bytes = 0
placement_labels = []
{mode}
"#
        ));
    }
    f.write("env.toml", &env);
    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["execution"]["providers"]["kimi_cli"]["environment_digest"] =
        json!(digest(env.as_bytes()));
    f.write("host.toml", &toml::to_string(&host).unwrap());
    f.write("inputs.json", "{}");
    let id = f.pin(WORKFLOW, true);

    let host: host::Host = serde_json::from_value(host).unwrap();
    let state = State(f.dir.path().join("state/afl"));
    let pin = LoadedPin::reopen(&state, &id, &host, true).unwrap();
    let inputs = Inputs::parse("{}".into()).unwrap();
    let mut run = pin.context(&id, &inputs, &host, None).unwrap();
    execution::BoundExecution::bind(&state, &mut run, &pin, &host).unwrap();
    let bound = execution::BoundExecution::open(&state, &run)
        .unwrap()
        .unwrap();
    let runtime = bound.runtime(&state, &host, &pin, &run, None).unwrap();
    let frame = FrameKey::new("fk1:/response").unwrap();
    let provider_pin = &bound.policy().providers["kimi_cli"];
    let arguments = json!({
        "provider": "kimi_cli",
        "context": {"include": ["fixture prompt"], "mounts": {}, "max_tokens": 16000}
    });
    let result_type = json!({"kind": "schema", "value": ["@std/agent@1/ReviewReport"]});
    let call = |placement| Call {
        frame: &frame,
        operation: PROVIDER,
        arguments: &arguments,
        provider: Some("kimi_cli"),
        pin: provider_pin,
        timeout: Duration::from_secs(5),
        tools: &[],
        memory_bindings: vec![],
        memory_snapshots: vec![],
        read_only: true,
        result_type: &result_type,
        cancellation: runtime.cancellation(),
        placement,
        pool_target: None,
        local_launch_lock: None,
        workspace_access: None,
    };
    for allowed in [None, Some("env.near")] {
        runtime.authorize(&run, &call(allowed)).unwrap();
    }
    let refused = runtime.authorize(&run, &call(Some("env.far"))).unwrap_err();
    assert!(
        matches!(refused, Error::Invalid(provider::LOCAL_ONLY)),
        "{refused:?}"
    );
    assert!(!refused.stops_teardown());

    let mut remote = call(Some("env.far"));
    remote.pool_target = Some(PoolTarget {
        pool_id: "far".into(),
        dispatch_mode: PoolDispatchMode::Remote,
        endpoint: Some("http://127.0.0.1:9".into()),
        worker_fingerprint: "fixture".into(),
        worker_verifying_key: None,
        lease_id: None,
        os: Os::Linux,
        free_disk_bytes: 0,
        floor_bytes: 0,
        readiness_timeout_ms: 1,
    });
    let effect = EffectRequest {
        key: EffectKey {
            authority_instance_id: provider_pin.authority_instance_id.clone(),
            effect_id: "remote".into(),
        },
        run_id: run.run_id.clone(),
        frame: frame.clone(),
        idempotency_key: "remote".into(),
        consumer: ConsumerBinding {
            op_id: PROVIDER.into(),
            args_jcs: vec![],
        },
    };
    let (adapter, _) = runtime.adapter(&remote).unwrap();
    let refused = adapter.dispatch_with_usage(&remote, &effect).unwrap_err();
    assert!(
        matches!(&refused, Error::NotDispatched(source)
            if matches!(**source, Error::Invalid(provider::LOCAL_ONLY))),
        "{refused:?}"
    );
}

#[test]
fn signed_kimi_cli_dispatches_native_review_and_preserves_attempts() {
    let Some(node) = node() else {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        eprintln!("Kimi CLI coverage unavailable: Node was not found");
        return;
    };
    let runtime = tempfile::tempdir().unwrap();
    let node = stage_node(&node, runtime.path());
    let confined = confined_node(&node);
    for mode in [
        "success",
        "malformed",
        "truncated",
        "oversized",
        "crossing",
        "wrong-model",
        "wrong-model-crossing",
        "no-relay",
        "nonzero",
        "cancel",
        "overreported",
    ] {
        let f = Fixture::new();
        let (listener, _denied_network_target) = configure_kimi(&f, &node, None);
        f.write("inputs.json", "{}");
        let source = if mode == "success" {
            WORKFLOW.replace("include: [\"fixture prompt\"]", "include: []")
        } else {
            WORKFLOW.replace("fixture prompt", &format!("fixture-{mode}"))
        };
        let pin = f.pin(&source, true);
        if !confined {
            assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
            eprintln!("Kimi CLI coverage unavailable: host confinement refused the probe");
            return;
        }
        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap();
        let proof = sign(&f.starter, canonical.as_bytes());
        let args = Fixture::signed_args(&pin, &challenge, &proof);
        let child = f.spawn(&args, false, false);
        let pid = nix::unistd::Pid::from_raw(child.id().try_into().unwrap());
        let (finish, finished) = std::sync::mpsc::channel();
        let service = std::thread::spawn(move || {
            if mode == "no-relay" {
                finished.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                );
                return None;
            }
            fixture_reply(&listener, || {
                if mode == "cancel" {
                    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
                    finished.recv_timeout(Duration::from_secs(5)).unwrap();
                    None
                } else {
                    Some("data: [DONE]\n\n".into())
                }
            })
        });
        let output = child.wait_with_output().unwrap();
        let _ = finish.send(());
        let request = service.join().unwrap();
        if mode != "no-relay" {
            let request = request.unwrap_or_else(|| panic!("{output:?}"));
            assert_eq!(request["model"], "fixture-upstream");
            assert_eq!(request["max_completion_tokens"], 80);
            assert!(!request.to_string().contains("fixture-private-key"));
            let prompt = request["messages"][0]["content"].as_str().unwrap();
            assert!(
                prompt.contains("Read-only memory review_notes (key_value, min_trust=TaskOutput)")
            );
        }
        let saved = attempt(&f, run);
        assert_eq!(saved.0, 1);
        if mode == "success" {
            assert!(output.status.success(), "{output:?}");
            assert_eq!((saved.1, saved.2), (62, 20));
            assert!(saved.3.is_some());
        } else {
            assert!(!output.status.success(), "{output:?}");
            assert!(saved.3.is_none());
            let _ = f.run(&["resume", run], None);
            assert_eq!(attempt(&f, run), saved);
            let db =
                rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
            let observed: Option<String> = db
                .query_row(
                    "SELECT provider_failure_usage FROM operation_attempts WHERE run_id = ?1",
                    [run],
                    |row| row.get(0),
                )
                .unwrap();
            let observed = observed.map(|value| serde_json::from_str::<Value>(&value).unwrap());
            let expected = match mode {
                "cancel" | "no-relay" => None,
                "overreported" => {
                    assert_eq!(saved.2, 34008);
                    Some(json!({"cost_microusd": 68038, "tokens": 34008}))
                }
                _ => Some(json!({"cost_microusd": 62, "tokens": 20})),
            };
            assert_eq!(observed, expected);
        }
    }
}

#[test]
fn signed_kimi_cli_applies_the_declared_patch_in_an_isolated_overlay() {
    let Some(node) = node() else {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        eprintln!("Kimi patch coverage unavailable: Node was not found");
        return;
    };
    let f = Fixture::new();
    let dir = f.dir.path();
    let node = stage_node(&node, dir);
    let repo = dir.join("original");
    let patches = dir.join("patches");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&patches).unwrap();
    #[cfg(target_os = "macos")]
    let git_program = {
        let path = Command::new("/usr/bin/xcrun")
            .args(["--find", "git"])
            .output()
            .unwrap();
        assert!(path.status.success());
        PathBuf::from(String::from_utf8(path.stdout).unwrap().trim())
    };
    #[cfg(not(target_os = "macos"))]
    let git_program = PathBuf::from("/usr/bin/git");
    let git_program = git_program.canonicalize().unwrap();
    let git = |arguments: &[&str]| {
        let output = Command::new(&git_program)
            .args(arguments)
            .current_dir(&repo)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Kimi fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Kimi fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    git(&["init", "-q", "-b", "main", "--template="]);
    fs::write(repo.join("answer"), "before\n").unwrap();
    git(&["add", "answer"]);
    git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    let patch =
        b"diff --git a/answer b/answer\n--- a/answer\n+++ b/answer\n@@ -1 +1 @@\n-before\n+pass\n";
    let patch_digest = digest(patch);
    fs::write(
        patches.join(digest_name(&patch_digest).ok().unwrap()),
        patch,
    )
    .unwrap();
    // macOS /bin/sh dispatches to another executable, which the overlay denies.
    #[cfg(target_os = "macos")]
    let check_program = "/bin/bash";
    #[cfg(not(target_os = "macos"))]
    let check_program = "/bin/sh";
    let check_program = Path::new(check_program).canonicalize().unwrap();
    let mapping = json!({"local/example": {
        "repository":repo.canonicalize().unwrap(), "git":git_program,
        "branches":["main"],"changed_paths":["answer"],"patch_directory":patches.canonicalize().unwrap(),
        "profiles":{"task":{"program":check_program,
            "arguments":["-c", "IFS= read -r line < answer && [ \"$line\" = fixed ] || printf '%016385d' 0"]}}
    }});
    let (listener, _denied_network_target) = configure_kimi(&f, &node, Some(mapping));
    f.write(
        "inputs.json",
        &json!({"repo":"local/example","base_branch":"main",
        "first":format!("artifact:{patch_digest}@text/x-patch:{}", patch.len())})
        .to_string(),
    );
    let workflow = r#"afl 1
tool_contract "afl.tools/1"
import "@af/git@1" as git
import "@std/exec@1" as exec
workflow unavailable {
    inputs { repo: git.RepoSlug within policy.allowed_repos, base_branch: git.Branch, first: ArtifactRef }
    limits { max_wall: 5m, max_active_wall: 4m, max_cost_usd: 1 }
    agent reviewer {
        provider: env.kimi_cli
        timeout: 30s
        read_only: true
        role: "fixture-review"
        result_schema: "@std/agent@1/ReviewReport"
    }
    agent repairer {
        provider: env.kimi_cli
        timeout: 30s
        retries: 0
        role: "fixture-repair"
        result_schema: "@af/git@1/PatchCandidate"
        accepts: [exec.run@1, git.apply_patch@1]
    }
    step wt = call git.checkout_worktree@1(repo: in.repo, branch: in.base_branch, issue_number: 1, timeout: 30s, retries: 0)
    cleanup(on: always) {
        step release = call git.release_worktree@1(worktree_ref: wt.worktree_ref, timeout: 30s, retries: 0)
    }
    step initial = call git.seal_snapshot@1(
        base_tree_ref: wt.tree_ref, base_sha: wt.base_sha, patch_ref: in.first, timeout: 30s, retries: 0
    )
    context review_context { include: ["fixture-review"], max_tokens: 16000, on_overflow: fail }
    step review = agent.run(agent: reviewer, context: review_context)
    context fix {
        include: ["fixture-repair"]
        mounts: { source_tree: initial.tree_ref, prior_diff: initial.diff_ref }
        max_tokens: 16000
        on_overflow: fail
    }
    step patch = agent.run(agent: repairer, context: fix, tools: [exec.run@1, git.apply_patch@1],
        input: { base_sha: wt.base_sha, base_tree_ref: initial.tree_ref, prior_sha: initial.commit_sha })
    step sealed = call git.seal_snapshot@1(
        base_tree_ref: initial.tree_ref, base_sha: wt.base_sha, patch_ref: patch.patch_ref, timeout: 30s, retries: 0
    )
    step checked = call exec.run@1(tree_ref: sealed.tree_ref, profile: "task", timeout: 30s, retries: 0)
    outputs { diff: sealed.diff_ref, blockers: review.blockers, passed: checked.passed }
}
"#;
    let pin = f.pin(workflow, true);
    if !confined_node(&node) {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        eprintln!("Kimi patch execution unavailable: host confinement refused the probe");
        return;
    }
    let service = std::thread::spawn(move || {
        for _ in 0..5 {
            fixture_reply(&listener, || Some("data: [DONE]\n\n".into()))
                .expect("expected a Kimi relay request");
        }
    });
    let challenge = f.requester_challenge(&pin);
    let proof = sign(
        &f.starter,
        challenge["canonical_preimage_jcs"]
            .as_str()
            .unwrap()
            .as_bytes(),
    );
    let result = f.json(&Fixture::signed_args(&pin, &challenge, &proof), 0, None);
    assert!(result["outputs"]["diff"].as_str().is_some());
    assert_eq!(result["outputs"]["blockers"], 0);
    assert_eq!(result["outputs"]["passed"], true);
    assert_eq!(git(&["rev-parse", "HEAD"]), base);
    assert!(git(&["status", "--porcelain"]).is_empty());
    assert_eq!(fs::read(repo.join("answer")).unwrap(), b"before\n");

    // The wrong content produces incomplete check evidence. Only the broker runs this check.
    let rejected_pin = f.pin(
        &workflow.replace("fixture-repair", "fixture-repair-rejected"),
        true,
    );
    let challenge = f.requester_challenge(&rejected_pin);
    let proof = sign(
        &f.starter,
        challenge["canonical_preimage_jcs"]
            .as_str()
            .unwrap()
            .as_bytes(),
    );
    let rejected = f.json(
        &Fixture::signed_args(&rejected_pin, &challenge, &proof),
        3,
        None,
    );
    assert!(
        rejected["error"]
            .as_str()
            .unwrap()
            .contains("incomplete AFL local check evidence"),
        "{rejected}"
    );
    assert!(rejected.get("outputs").is_none());
    assert_eq!(git(&["rev-parse", "HEAD"]), base);
    assert!(git(&["status", "--porcelain"]).is_empty());
    assert_eq!(fs::read(repo.join("answer")).unwrap(), b"before\n");

    // A review-only Pin has no top-level local Git operations but still binds this repository.
    f.write("inputs.json", "{}");
    let review_pin = f.pin(WORKFLOW, true);
    let challenge = f.requester_challenge(&review_pin);
    let proof = sign(
        &f.starter,
        challenge["canonical_preimage_jcs"]
            .as_str()
            .unwrap()
            .as_bytes(),
    );
    let review = f.json(
        &Fixture::signed_args(&review_pin, &challenge, &proof),
        0,
        None,
    );
    assert_eq!(review["outputs"]["value"], 0);
    service.join().unwrap();
}

#[test]
fn signed_kimi_cli_omitted_result_schema_derives_and_normalizes_optionals() {
    let Some(node_bin) = node() else {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    };
    let f = Fixture::new();
    let node = stage_node(&node_bin, f.dir.path());
    if !confined_node(&node) {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (listener, _denied_network_target) = configure_kimi(&f, &node, None);

    // Replace the fake Kimi entrypoint so it returns populated, null, single-`some`-field,
    // and nested Optional<T> values matching the IR-derived schema.
    let custom_fixture = FIXTURE.replace(
        "{ blockers: 0, summary: 'fake Kimi review' }",
        "{ confidence: 42, notes: null, wrapper: { some: 'nested-val' }, nested: { label: 'inner' } }",
    );
    let port = _denied_network_target.local_addr().unwrap().port();
    let entry = f.dir.path().join("fake-kimi.mjs");
    f.write(
        "fake-kimi.mjs",
        &custom_fixture
            .replace(
                "OUTSIDE_SECRET",
                &json!(f.dir.path().join("outside-secret")).to_string(),
            )
            .replace("TEST_PORT", &port.to_string()),
    );
    let new_entry_digest = digest(&fs::read(&entry).unwrap());

    // Omit harness.result_schema completely from host.toml and update entrypoint_digest.
    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let kimi_provider = &mut host["execution"]["providers"]["kimi_cli"];
    kimi_provider["harness"]
        .as_object_mut()
        .unwrap()
        .remove("result_schema");
    kimi_provider["kimi_cli"]["entrypoint_digest"] = json!(new_entry_digest);
    f.write("host.toml", &toml::to_string(&host).unwrap());

    let custom_workflow = r#"afl 1
schema SomeFieldRecord {
  some: Text
}
schema NestedOpt {
  label: Optional<Text>
}
schema KimiOptionalResult {
  confidence: Optional<Int>
  notes: Optional<Text>
  wrapper: Optional<SomeFieldRecord>
  nested: Optional<NestedOpt>
}
workflow unavailable {
  limits { max_wall: 5m, max_active_wall: 4m, max_cost_usd: 1 }
  agent worker {
    provider: env.kimi_cli
    timeout: 30s
    read_only: true
    result_schema: KimiOptionalResult
  }
  context ctx { include: ["fixture prompt"], max_tokens: 16000, on_overflow: fail }
  step response = agent.run(agent: worker, context: ctx)
  outputs { result: response }
}
"#;
    f.write("inputs.json", "{}");
    let pin = f.pin(custom_workflow, true);
    let service = std::thread::spawn(move || {
        fixture_reply(&listener, || Some("data: [DONE]\n\n".into()))
            .expect("expected a Kimi relay request");
    });
    let challenge = f.requester_challenge(&pin);
    let proof = sign(
        &f.starter,
        challenge["canonical_preimage_jcs"]
            .as_str()
            .unwrap()
            .as_bytes(),
    );
    let run_id =
        serde_json::from_str::<Value>(challenge["canonical_preimage_jcs"].as_str().unwrap())
            .unwrap()["run"]["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let result = f.json(&Fixture::signed_args(&pin, &challenge, &proof), 0, None);
    service.join().unwrap();

    assert_eq!(
        result["outputs"]["result"],
        json!({
            "confidence": {"some": 42},
            "notes": null,
            "wrapper": {"some": {"some": "nested-val"}},
            "nested": {"some": {"label": {"some": "inner"}}}
        })
    );
    let (count, cost, tokens, _) = attempt(&f, &run_id);
    assert_eq!((count, cost, tokens), (1, 62, 20));
}
