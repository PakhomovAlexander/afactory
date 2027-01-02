//! Only the existing Unix fixture responds. A received terminal frame has a
//! different disposition from the lost-reply case in the parent module.
use super::*;
use afl_engine::storage::{Allowance, EffectKey, ProviderStatus};

fn response(status: &str, usage: Option<Value>) -> String {
    let mut event: Value = serde_json::from_str(
        codex_completion()
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap(),
    )
    .unwrap();
    event["type"] = json!(format!("response.{status}"));
    let body = event["response"].as_object_mut().unwrap();
    body.insert("status".into(), json!(status));
    if status != "completed" {
        body.remove("output");
    }
    if let Some(usage) = usage {
        body.insert("usage".into(), usage);
    } else {
        body.remove("usage");
    }
    format!("event: response.{status}\ndata: {event}\n\n")
}

fn meter(input: u64, cached: u64, output: u64) -> Value {
    json!({"input_tokens":input, "input_tokens_details":{"cached_tokens":cached},
            "output_tokens":output, "total_tokens":input + output})
}

#[test]
fn managed_provider_terminal_rejections_survive_restart_without_dispatch() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    for (reply, status, usage, code, crash) in [
        (
            response("completed", None),
            ProviderStatus::Completed,
            None,
            "E_INCOMPLETE_EXECUTION",
            false,
        ),
        (
            response("completed", None),
            ProviderStatus::Completed,
            None,
            "E_INCOMPLETE_EXECUTION",
            true,
        ),
        (
            response("failed", Some(meter(36, 4, 16))),
            ProviderStatus::Failed,
            Some(Allowance {
                cost_microusd: 148,
                tokens: 52,
            }),
            "E_EXECUTION_FAILED",
            false,
        ),
        (
            response("failed", Some(meter(36, 4, 16))),
            ProviderStatus::Failed,
            Some(Allowance {
                cost_microusd: 148,
                tokens: 52,
            }),
            "E_EXECUTION_FAILED",
            true,
        ),
        (
            response("incomplete", Some(meter(0, 0, 0))),
            ProviderStatus::Incomplete,
            Some(Allowance {
                cost_microusd: 0,
                tokens: 0,
            }),
            "E_INCOMPLETE_EXECUTION",
            false,
        ),
    ] {
        let (f, listener) = prepared("codex-personal");
        let socket = listener.try_clone().unwrap();
        let service = std::thread::spawn(move || fixture_reply(socket, |_| Some(reply)));
        if crash {
            let output = f
                .protected(RUN)
                .env("AF_TEST_INTERRUPT_AFTER_PROVIDER_TERMINAL", "1")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(86));
        } else {
            assert_eq!(f.checked(RUN, 1)["code"], code);
        }
        assert!(service.join().unwrap().is_some());
        let root = f.dir.path().join("control");
        let dir = root.join("records/job-1");
        let (_, id, _): (Value, String, Value) =
            serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
        assert_eq!(dir.join("failed").is_file(), !crash);
        let verify = &["execution", "verify", "--job", "job-1"][..];
        for args in [verify, &["status", &id], &["resume", &id], verify] {
            let rejection = f.checked(args, 1);
            assert_eq!(rejection["code"], code);
            assert_eq!(rejection["publish"], false);
        }
        assert!(dir.join("failed").is_file());
        assert!(!root.join("issued/job-1").exists());
        let store = State(root.join("afl")).store_readonly().unwrap();
        let snapshot = store.inspect_run(&id).unwrap().unwrap();
        assert_eq!(snapshot.effects.len(), 1);
        let key = EffectKey {
            authority_instance_id: snapshot.effects[0].authority_id.clone(),
            effect_id: snapshot.effects[0].effect_id.clone(),
        };
        assert_eq!(
            store.provider_terminal(&key).unwrap(),
            Some((status, usage))
        );
        assert_eq!(store.provider_failure_usage(&key).unwrap(), usage);
        assert!(store.execution_evidence(&id).is_err());
        assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    }
}

#[test]
fn managed_provider_explicit_zero_usage_completes_and_seals() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let socket = listener.try_clone().unwrap();
    let reply = response("completed", Some(meter(0, 0, 0)));
    let service = std::thread::spawn(move || fixture_reply(socket, |_| Some(reply)));
    let completed = f.checked(RUN, 0);
    assert!(service.join().unwrap().is_some());
    assert_eq!(completed["execution_verified"], true);
    assert_eq!(completed["outputs"], json!({"value":7}));
    let id = completed["run_id"].as_str().unwrap();
    assert_eq!(
        f.checked(&["execution", "verify", "--job", "job-1"], 0)["run_id"],
        id
    );
    assert_eq!(f.checked(&["resume", id], 0), completed);
    let db = rusqlite::Connection::open_with_flags(
        f.dir.path().join("control/afl/runs.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let bill: (bool, i64, i64) = db
        .query_row(
            "SELECT usage_reported, tokens, cost_microusd FROM operation_attempts WHERE run_id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(bill, (true, 0, 0));
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}
