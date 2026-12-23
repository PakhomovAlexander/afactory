use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn bin_exe(env_name: &str, compile_time_fallback: &str) -> OsString {
    std::env::var_os(env_name).unwrap_or_else(|| OsString::from(compile_time_fallback))
}

fn issue_sync_ref_host_bin() -> OsString {
    bin_exe(
        "CARGO_BIN_EXE_issue-sync-ref-host",
        env!("CARGO_BIN_EXE_issue-sync-ref-host"),
    )
}

fn issue_sync_ref_bin() -> OsString {
    bin_exe(
        "CARGO_BIN_EXE_issue-sync-ref",
        env!("CARGO_BIN_EXE_issue-sync-ref"),
    )
}

fn issue_sync_ref_verify_bin() -> OsString {
    bin_exe(
        "CARGO_BIN_EXE_issue-sync-ref-verify",
        env!("CARGO_BIN_EXE_issue-sync-ref-verify"),
    )
}

use af_connector::domain_packs::{
    ISSUE_SYNC_MUTATION, ISSUE_SYNC_RECONCILE, ISSUE_SYNC_STATUS, IssueSyncState, find_operation,
};
use af_extension::protocol::{RPC_VERSION, read_frame, write_frame};
use serde_json::{Value, json};

#[test]
fn reference_schemas_match_domain_pack() {
    let schemas = [
        (
            "sync_issue",
            include_str!(
                "../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/schemas/sync_issue_in.json"
            ),
            include_str!(
                "../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/schemas/sync_issue_out.json"
            ),
        ),
        (
            "fetch_status",
            include_str!(
                "../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/schemas/fetch_status_in.json"
            ),
            include_str!(
                "../../../docs/design/afl-v1/scenarios/ext/issue-sync-ref/schemas/fetch_status_out.json"
            ),
        ),
    ];
    for (name, input, output) in schemas {
        let op = find_operation(&format!("@ext/issue_sync_ref@1.{name}@1")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(input).unwrap(),
            op.input_schema
        );
        assert_eq!(
            serde_json::from_str::<Value>(output).unwrap(),
            op.output_schema
        );
        op.to_operation().unwrap();
    }
}

#[test]
fn host_refuses_unapproved_and_unkeyed_sync_before_confinement() {
    for (args, key) in [(&[][..], Some("effect")), (&["--approve-sync"][..], None)] {
        let scope = private_scope();
        let worker = scope.path().join("absent-issue-sync-worker");
        let mut host = Command::new(issue_sync_ref_host_bin())
            .arg(worker)
            .args(args)
            .arg("--state-dir")
            .arg(scope.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut request = json!({
            "jsonrpc": "2.0", "id": 1, "protocol": RPC_VERSION,
            "method": "@ext/issue_sync_ref@1.sync_issue@1",
            "params": {"issue_key": "AF-23", "state": "open", "title": "Reference"}
        });
        if let Some(key) = key {
            request["idempotency_key"] = json!(key);
        }
        write_frame(&mut host.stdin.take().unwrap(), &request).unwrap();
        let result = host.wait_with_output().unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("PermitDenied"));
    }
}

#[test]
fn host_refuses_conflicting_keys_before_confinement() {
    let scope = private_scope();
    let worker = scope.path().join("absent-issue-sync-worker");
    let mut host = Command::new(issue_sync_ref_host_bin())
        .arg(worker)
        .arg("--approve-sync")
        .arg("--state-dir")
        .arg(scope.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = host.stdin.take().unwrap();
    for (id, key) in [(1, "AF-23"), (2, "AF-24")] {
        write_frame(
            &mut input,
            &json!({
                "jsonrpc": "2.0", "id": id, "protocol": RPC_VERSION,
                "method": "@ext/issue_sync_ref@1.sync_issue@1", "idempotency_key": "effect",
                "params": {"issue_key": key, "state": "open", "title": "Reference"}
            }),
        )
        .unwrap();
    }
    drop(input);
    let result = host.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("InvalidArguments"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn host_rejects_oversized_probe_input_before_launch() {
    use af_extension::protocol::MAX_FRAME_BYTES;

    for args in [&["--probe", "1"][..], &["--native-probe"][..]] {
        let mut host = Command::new(issue_sync_ref_host_bin())
            .arg(issue_sync_ref_bin())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        host.stdin
            .take()
            .unwrap()
            .write_all(&vec![0; MAX_FRAME_BYTES + 1])
            .unwrap();
        let result = host.wait_with_output().unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("request batch too large"));
    }
}

#[test]
fn host_refuses_approved_state_that_cannot_be_fetched() {
    let scope = private_scope();
    let result = host_exchange(
        scope.path(),
        issue_sync_ref_bin().as_os_str(),
        &sync_request("effect", &"x".repeat(70_000)),
        true,
    );
    assert_host_refusal(&result, "InvalidResult");
    assert_eq!(scope.path().read_dir().unwrap().count(), 0);
}

#[test]
fn host_leaves_first_scope_empty_when_worker_cannot_launch() {
    let scope = private_scope();
    let worker = scope.path().join("absent-issue-sync-worker");
    let result = host_exchange(
        scope.path(),
        worker.as_os_str(),
        &sync_request("effect", "open"),
        true,
    );
    assert_host_refusal(&result, "ConfinementUnavailable");
    assert_eq!(scope.path().read_dir().unwrap().count(), 0);
}

fn sync_request(key: &str, state: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "protocol": RPC_VERSION,
        "method": ISSUE_SYNC_MUTATION, "idempotency_key": key,
        "params": {"issue_key": "AF-23", "state": state, "title": "Reference"}
    })
}

fn host_exchange(scope: &Path, worker: &OsStr, request: &Value, approved: bool) -> Output {
    host_exchange_batch(scope, worker, std::slice::from_ref(request), approved)
}

fn host_exchange_batch(scope: &Path, worker: &OsStr, requests: &[Value], approved: bool) -> Output {
    let mut host = Command::new(issue_sync_ref_host_bin())
        .arg(worker)
        .args(approved.then_some("--approve-sync"))
        .arg("--state-dir")
        .arg(scope)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = host.stdin.take().unwrap();
    for request in requests {
        write_frame(&mut stdin, request).unwrap();
    }
    drop(stdin);
    host.wait_with_output().unwrap()
}

fn assert_host_refusal(result: &Output, diagnostic: &str) {
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains(diagnostic), "{stderr}");
}

fn set_journal_mode(database: &Path, mode: &str) {
    let connection = rusqlite::Connection::open(database).unwrap();
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
    let actual: String = connection
        .pragma_update_and_check(None, "journal_mode", mode, |row| row.get(0))
        .unwrap();
    assert_eq!(actual, mode);
}

fn assert_approved_sync_refuses_wal(scope: &Path, request: &Value) {
    let database = scope.join("issue-sync.sqlite3");
    set_journal_mode(&database, "wal");
    let before = std::fs::read(&database).unwrap();
    assert_eq!(scope.read_dir().unwrap().count(), 1);
    let output = host_exchange(scope, issue_sync_ref_bin().as_os_str(), request, true);
    assert_eq!(scope.read_dir().unwrap().count(), 1);
    assert!(
        std::fs::read(&database).unwrap() == before,
        "database changed"
    );
    assert_host_refusal(&output, "expected an issue-sync rollback-journal database");
    set_journal_mode(&database, "delete");
}

#[test]
fn host_refuses_approved_sync_to_wal_before_confinement() {
    let scope = private_scope();
    let database = scope.path().join("issue-sync.sqlite3");
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch(include_str!(
            "../src/bin/issue_sync_ref_host/issue-sync-v1.sql"
        ))
        .unwrap();
    drop(connection);
    assert_approved_sync_refuses_wal(scope.path(), &sync_request("effect", "open"));
}

#[test]
#[ignore = "requires native issue-sync worker confinement"]
fn native_host_preserves_the_status_boundary_across_restarts() {
    let scope = private_scope();
    let worker = issue_sync_ref_bin();
    let exchange = |request: &Value, approved| {
        host_exchange(scope.path(), worker.as_os_str(), request, approved)
    };
    let result = |request: &Value, approved| {
        let output = exchange(request, approved);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut frames = output.stdout.as_slice();
        let reply: Value = read_frame(&mut frames).unwrap();
        assert!(frames.is_empty());
        assert_eq!(reply["id"], request["id"]);
        reply.get("result").expect("successful RPC result").clone()
    };
    let external_id = IssueSyncState::external_id("AF-23");
    let status = json!({
        "jsonrpc": "2.0", "id": 2, "protocol": RPC_VERSION,
        "method": ISSUE_SYNC_STATUS, "params": {"external_id": external_id},
    });
    assert_eq!(
        result(&status, false),
        json!({"state": "unknown", "revision": 0})
    );
    assert_eq!(scope.path().read_dir().unwrap().count(), 0);
    assert_host_refusal(
        &exchange(&sync_request("first", &"x".repeat(70_000)), true),
        "InvalidResult",
    );
    assert_eq!(scope.path().read_dir().unwrap().count(), 0);

    let overhead = serde_json::to_vec(&json!({"state": "", "revision": 1}))
        .unwrap()
        .len();
    let boundary = format!("\né{}", "x".repeat(65_536 - overhead - 4));
    let first = sync_request("first", &boundary);
    let first_receipt = json!({"external_id": external_id, "synced": true, "revision": 1});
    assert_eq!(result(&first, true), first_receipt);
    let database = scope.path().join("issue-sync.sqlite3");
    let committed = std::fs::read(&database).unwrap();
    let fetched = result(&status, false);
    assert_eq!(fetched, json!({"state": boundary, "revision": 1}));
    assert_eq!(serde_json::to_vec(&fetched).unwrap().len(), 65_536);
    assert_eq!(std::fs::read(&database).unwrap(), committed);
    assert_eq!(scope.path().read_dir().unwrap().count(), 1);

    // Exercise the installed launcher with a multi-frame reply larger than a pipe buffer.
    let mut second_status = status.clone();
    second_status["id"] = json!(3);
    let batch = host_exchange_batch(
        scope.path(),
        worker.as_os_str(),
        &[status.clone(), second_status],
        false,
    );
    assert!(
        batch.status.success(),
        "{}",
        String::from_utf8_lossy(&batch.stderr)
    );
    let mut replies = batch.stdout.as_slice();
    for id in [2, 3] {
        let reply: Value = read_frame(&mut replies).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"], fetched);
    }
    assert!(replies.is_empty());
    assert_eq!(std::fs::read(&database).unwrap(), committed);

    let past_boundary = format!("{boundary}x");
    assert_eq!(
        serde_json::to_vec(&json!({"state": past_boundary, "revision": 2}))
            .unwrap()
            .len(),
        65_537
    );
    assert_host_refusal(
        &exchange(&sync_request("second", &past_boundary), true),
        "InvalidResult",
    );
    assert_eq!(result(&status, false), fetched);
    assert_eq!(result(&first, true), first_receipt);
    let second = sync_request("second", "closed");
    assert_approved_sync_refuses_wal(scope.path(), &second);
    assert_eq!(result(&status, false), fetched);
    let second_receipt = json!({"external_id": external_id, "synced": true, "revision": 2});
    assert_eq!(result(&second, true), second_receipt);
    let fetched = json!({"state": "closed", "revision": 2});
    assert_eq!(result(&status, false), fetched);
    assert_eq!(result(&second, true), second_receipt);
    assert_eq!(result(&status, false), fetched);
}

#[test]
fn executable_preserves_rpc_state_for_multiple_requests() {
    // This test exercises framing and state. Native CI exercises the host launcher.
    let mut child = Command::new(issue_sync_ref_bin())
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();

    let sync = json!({
        "jsonrpc": "2.0", "id": 1, "protocol": RPC_VERSION,
        "method": "@ext/issue_sync_ref@1.sync_issue@1",
        "params": {"issue_key": "AF-23", "state": "open", "title": "Reference"},
        "idempotency_key": "AF-23-sync",
    });
    let mut unkeyed = sync.clone();
    unkeyed.as_object_mut().unwrap().remove("idempotency_key");
    write_frame(&mut input, &unkeyed).unwrap();
    let rejected: Value = read_frame(&mut output).unwrap();
    assert_eq!(rejected["error"]["code"], -32602);

    write_frame(&mut input, &sync).unwrap();
    let synced: Value = read_frame(&mut output).unwrap();
    assert_eq!(synced["result"]["revision"], 1);
    assert_eq!(synced["shm"], false);
    let mut replay = sync.clone();
    replay["id"] = json!(4);
    write_frame(&mut input, &replay).unwrap();
    let replayed: Value = read_frame(&mut output).unwrap();
    assert_eq!(replayed["id"], 4);
    assert_eq!(replayed["result"], synced["result"]);
    let mut conflicting = sync.clone();
    conflicting["params"]["state"] = json!("closed");
    write_frame(&mut input, &conflicting).unwrap();
    let rejected: Value = read_frame(&mut output).unwrap();
    assert_eq!(rejected["error"]["code"], -32602);
    assert!(rejected.get("result").is_none());
    for (key, arguments, expected) in [
        (
            "AF-23-sync",
            &sync["params"],
            json!({"committed": synced["result"]}),
        ),
        (
            "AF-23-sync",
            &conflicting["params"],
            json!({"ambiguous": true}),
        ),
        ("unknown-key", &sync["params"], json!({"absent": true})),
    ] {
        write_frame(
            &mut input,
            &json!({
                "jsonrpc": "2.0", "id": 3, "protocol": RPC_VERSION,
                "method": ISSUE_SYNC_RECONCILE,
                "params": {"idempotency_key": key, "arguments": arguments},
            }),
        )
        .unwrap();
        let observation: Value = read_frame(&mut output).unwrap();
        assert_eq!(observation["result"], expected);
    }
    let fetch = json!({
        "jsonrpc": "2.0", "id": 2, "protocol": RPC_VERSION,
        "method": "@ext/issue_sync_ref@1.fetch_status@1",
        "params": {"external_id": synced["result"]["external_id"]},
    });
    write_frame(&mut input, &fetch).unwrap();
    input.flush().unwrap();
    let fetched: Value = read_frame(&mut output).unwrap();
    assert_eq!(fetched["result"], json!({"state": "open", "revision": 1}));
    drop(input);
    assert!(child.wait().unwrap().success());
}

fn private_scope() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.prefix("issue-sync-ref-").tempdir().unwrap()
}

#[test]
fn public_verifier_requires_a_nonempty_confinement_mode_and_socket_denial() {
    let manifest_digest = format!("sha256:{}", "1".repeat(64));
    let artifact_digest = format!("sha256:{}", "2".repeat(64));
    let target = json!({"kind": "rust", "os": "linux", "arch": "x86_64", "libc": "gnu"});
    let original = json!({
        "package": "@ext/issue_sync_ref@1", "manifest_digest": manifest_digest,
        "os_support": ["linux"], "locked_targets": [[target, artifact_digest]],
        "report": {
            "schema": "afl/ext-test-report@1", "package": "@ext/issue_sync_ref@1",
            "manifest_digest": manifest_digest, "os_support": ["linux"],
            "platform_results": {"linux": {
                "status": "passed", "raw_socket_denied": true, "confinement_mode": "bubblewrap"
            }},
            "locked_targets": [{"target": target, "artifact_digest": artifact_digest, "status": "passed"}],
            "cross_os_claim_eligible": true
        }
    });
    let verify = |case: &Value| {
        let mut verifier = Command::new(issue_sync_ref_verify_bin())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(verifier.stdin.take().unwrap(), case).unwrap();
        verifier.wait().unwrap().success()
    };
    assert!(verify(&original));

    let mut empty = original.clone();
    empty["report"]["platform_results"]["linux"]["confinement_mode"] = json!("");
    assert!(!verify(&empty));

    let mut missing_denial = original;
    missing_denial["report"]["platform_results"]["linux"]
        .as_object_mut()
        .unwrap()
        .remove("raw_socket_denied");
    assert!(!verify(&missing_denial));
}
