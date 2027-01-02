//! Real protected lifecycle and broker, confined harness and Unix fixture only.
use super::*;
use crate::lang::managed::canonical_digest;

const RUN: &[&str] = &["run", "pipeline.afl", "--inputs", "inputs.json"];

fn prepared(backend: &str) -> (Fixture, UnixListener) {
    prepared_for(backend, PROVIDER_WORKFLOW, "{}")
}

fn prepared_for(backend: &str, workflow: &str, input: &str) -> (Fixture, UnixListener) {
    prepared_with(backend, workflow, input, |_| {})
}

fn prepared_with(
    backend: &str,
    workflow: &str,
    input: &str,
    setup: impl FnOnce(&Fixture),
) -> (Fixture, UnixListener) {
    let f = Fixture::new();
    let listener = configure(&f, backend);
    setup(&f);
    let mut source = workflow
        .lines()
        .filter(|line| !line.contains("step allow = decide"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    if backend == "codex-personal" {
        source = model_workflow(&source);
        let env = fs::read_to_string(f.dir.path().join("env.toml"))
            .unwrap()
            .replace("soft_per_attempt", "hard");
        f.write("env.toml", &env);
        let route = &mut host["execution"]["providers"]["fixture"];
        route["hard_cost_cap_microusd"] = json!(250000);
        route["environment_digest"] = json!(digest(env.as_bytes()));
        f.write("host.toml", &toml::to_string(&host).unwrap());
    }
    let mut doc = protected_cases::enroll(&f, &source, "unavailable", input);
    let state = State(f.dir.path().join("control/afl"));
    let configured: host::Host =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let pin = LoadedPin::reopen(
        &state,
        doc["job"]["pin_digest"].as_str().unwrap(),
        &configured,
        false,
    )
    .unwrap();
    let route = configured
        .execution
        .as_ref()
        .unwrap()
        .provider_config("fixture")
        .unwrap();
    let declaration = route.declaration("fixture", &pin, None).unwrap();
    doc["policy"]["providers"]["fixture"] = json!(declaration);
    doc["policy"]["run_ceiling"] = host["execution"]["run_ceiling"].clone();
    doc["job"]["policy_digest"] = json!(canonical_digest(&doc["policy"]).unwrap());
    // Build expected bytes independently of the reducer's consumer encoder.
    // Unsupported contexts have no admissible request in the negative fixtures.
    let inputs = serde_json::from_str(input).unwrap();
    for op in pin.program.ir().opcodes.iter().filter(|op| op.op == "call") {
        let Ok(mut args) =
            pin.program
                .fixed_provider_arguments(&op.path, &inputs, &pin.policy, &pin.env)
        else {
            continue;
        };
        args["provider"] = json!({"$ident":"fixture"});
        args["context"] = json!({"$digest":canonical_digest(&args["context"]).unwrap()});
        let frame = format!("fk1:{}", op.path);
        let consumer = json!({
            "business_args":args,
            "consumer_frame":frame,"git":null,"repository":"local/example","workflow":"unavailable",
        });
        doc["job"]["required_effects"].as_array_mut().unwrap().push(json!({
            "frame":frame,"operation":PROVIDER,"request_digest":canonical_digest(&consumer).unwrap(),
        }));
    }
    f.activate(&doc);
    (f, listener)
}

#[test]
fn managed_context_is_required_and_cannot_mount_artifact_inputs() {
    let mounted = PROVIDER_WORKFLOW
        .replace("  limits", "  inputs { report: ArtifactRef }\n  limits")
        .replace(
            "context ctx {",
            "context ctx { mounts: { report: in.report },",
        );
    let missing = PROVIDER_WORKFLOW.replace(", context: ctx", "");
    let filesystem = PROVIDER_WORKFLOW
        .replace("  limits", "  inputs { report: ArtifactRef }\n  limits")
        .replace("read_only: true", "read_only: true\n    filesystem_access: read_only")
        .replace("context ctx {", r#"context ctx { filesystem: { entries: { "report.md": { source: in.report, access: read_only } } },"#);
    let empty = PROVIDER_WORKFLOW.replace("[\"fixture prompt\"]", "[]");
    let boolean = PROVIDER_WORKFLOW.replace("[\"fixture prompt\"]", "[true]");
    let too_large = PROVIDER_WORKFLOW.replace("max_tokens: 100", "max_tokens: 99999999");
    for (source, input) in [
        (&mounted, r#"{"report":"absent"}"#),
        (&filesystem, r#"{"report":"absent"}"#),
        (&missing, "{}"),
        (&empty, "{}"),
        (&boolean, "{}"),
        (&too_large, "{}"),
    ] {
        let (f, listener) = prepared_for("codex-personal", source, input);
        assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
        f.assert_unclaimed();
        assert_eq!(protected_cases::execution_files(&f), 0);
        assert!(!f.dir.path().join("control/afl/runs.sqlite").exists());
        assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    }
}

#[test]
fn signed_operation_permission_is_required_before_claim() {
    let (f, listener) = prepared_with("codex-personal", PROVIDER_WORKFLOW, "{}", |f| {
        let mut trust: toml::Table =
            toml::from_str(&fs::read_to_string(f.dir.path().join("trust.toml")).unwrap()).unwrap();
        trust.remove("root_signatures");
        trust.remove("policy_admin_signatures");
        trust["workflows"]["unavailable"]["allowed_ops"] =
            toml::Value::try_from(json!(["@std/control@1.decide@1"])).unwrap();
        f.sign_trust(&toml::to_string(&trust).unwrap());
    });
    assert_eq!(f.checked(RUN, 3)["code"], "E_OWNER_DENIED");
    f.assert_unclaimed();
    assert!(!f.dir.path().join("control/afl/runs.sqlite").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

#[test]
fn single_attempt_must_fit_each_dimension_of_the_run_ceiling_before_claim() {
    for (dimension, ceiling) in [
        ("tokens", MODEL_ATTEMPT_TOKENS - 1),
        ("cost_microusd", 249999),
    ] {
        let (f, listener) = prepared_with("codex-personal", PROVIDER_WORKFLOW, "{}", |f| {
            let mut host: Value =
                toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap())
                    .unwrap();
            host["execution"]["run_ceiling"][dimension] = json!(ceiling);
            f.write("host.toml", &toml::to_string(&host).unwrap());
        });
        assert_eq!(
            f.checked(RUN, 3)["code"],
            "E_PROTECTED_ROUTE_UNAVAILABLE",
            "{dimension}"
        );
        f.assert_unclaimed();
        assert!(!f.dir.path().join("control/afl/runs.sqlite").exists());
        assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    }
}

#[test]
fn protected_launch_uses_the_prerequisites_opened_in_preflight() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let service = std::thread::spawn(move || fixture_reply(listener, |_| Some(codex_completion())));
    let output = f
        .protected(RUN)
        .env("AF_TEST_HIDE_BEARER_AFTER_PREFLIGHT", "1")
        .output()
        .unwrap();
    assert_eq!(
        Fixture::json_output(RUN, 0, output)["execution_verified"],
        true
    );
    assert!(f.dir.path().join("saved-bearer").is_file());
    assert!(service.join().unwrap().is_some());
}

#[test]
fn missing_provider_file_leaves_the_same_job_available() {
    let (f, listener) = prepared("codex-personal");
    let file = f.dir.path().join("bearer");
    let saved = f.dir.path().join("saved-bearer");
    fs::rename(&file, &saved).unwrap();
    assert_eq!(f.checked(RUN, 3)["publish"], false);
    f.assert_unclaimed();
    assert!(!f.dir.path().join("control/afl/runs.sqlite").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    fs::rename(&saved, &file).unwrap();
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let service = std::thread::spawn(move || fixture_reply(listener, |_| Some(codex_completion())));
    assert_eq!(f.checked(RUN, 0)["execution_verified"], true);
    assert!(service.join().unwrap().is_some());
}

#[test]
fn principal_revoked_during_setup_prevents_provider_release() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let root = f.dir.path().join("control");
    let active = fs::read(root.join("active.json")).unwrap();
    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    host["revoked_principals"] = json!([STARTER]);
    f.write("control/replacement.toml", &toml::to_string(&host).unwrap());
    let output = f
        .protected(RUN)
        .env("AF_TEST_REPLACE_ADMISSION_AT", "fixture-provider-send")
        .output()
        .unwrap();
    assert_eq!(
        Fixture::json_output(RUN, 1, output)["code"],
        "E_EXECUTION_FAILED"
    );
    assert!(!root.join("replacement.toml").exists());
    assert_eq!(fs::read(root.join("active.json")).unwrap(), active);
    assert_not_sent(&f);
    assert!(!root.join("issued/job-1").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

#[test]
fn temporary_authority_loss_before_provider_send_stays_blocked_after_restore() {
    use afl_engine::storage::{EffectKey, ProviderStatus};
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let root = f.dir.path().join("control");
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    f.write("control/replacement.toml", "not valid [");
    let output = f
        .protected(RUN)
        .env("AF_TEST_REPLACE_ADMISSION_AT", "fixture-provider-send")
        .output()
        .unwrap();
    assert_eq!(
        Fixture::json_output(RUN, 3, output)["code"],
        "E_ADMISSION_REQUIRED"
    );
    assert!(!root.join("replacement.toml").exists());
    f.write("host.toml", &host);
    let dir = root.join("records/job-1");
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
    let verify = &["execution", "verify", "--job", "job-1"][..];
    for args in [verify, &["status", &id], &["resume", &id], verify] {
        let response = f.checked(args, 3);
        assert_eq!(response["code"], "E_ADMISSION_REQUIRED");
        assert_eq!(response["publish"], false);
    }
    let store = State(root.join("afl")).store_readonly().unwrap();
    let snapshot = store.inspect_run(&id).unwrap().unwrap();
    assert_eq!(snapshot.effects.len(), 1);
    let key = EffectKey {
        authority_instance_id: snapshot.effects[0].authority_id.clone(),
        effect_id: snapshot.effects[0].effect_id.clone(),
    };
    assert_eq!(
        store.provider_terminal(&key).unwrap(),
        Some((ProviderStatus::Blocked, None))
    );
    assert!(store.checkpoint(&id, &terminal_frame()).unwrap().is_none());
    assert!(!dir.join("failed").exists());
    assert!(!root.join("issued/job-1").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

#[test]
fn withdrawal_during_the_last_harness_or_provider_read_withholds_the_request() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    for point in ["harness", "provider"] {
        for principal in [false, true] {
            let (f, listener) = prepared("codex-personal");
            let root = f.dir.path().join("control");
            let replacement = if principal {
                let mut host: Value =
                    toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap())
                        .unwrap();
                host["revoked_principals"] = json!([STARTER]);
                f.write("control/replacement.toml", &toml::to_string(&host).unwrap());
                "replacement.toml"
            } else {
                let mut job: Value =
                    serde_json::from_slice(&fs::read(root.join("active.json")).unwrap()).unwrap();
                job["admitted"] = json!(false);
                f.write("control/replacement.json", &job.to_string());
                "replacement.json"
            };
            // Replace the file *inside* the final guarded read, after parsing
            // but before the path generations are compared. No earlier check
            // (including connection setup) can consume the replacement.
            let output = f
                .protected(RUN)
                .env("AF_TEST_REPLACE_ADMISSION_AT", point)
                .output()
                .unwrap();
            assert!(!root.join(replacement).exists(), "{point} {replacement}");
            if principal {
                assert_eq!(
                    Fixture::json_output(RUN, 1, output)["code"],
                    "E_EXECUTION_FAILED"
                );
                assert_not_sent(&f);
            } else {
                assert_eq!(Fixture::json_output(RUN, 3, output)["publish"], false);
                assert_eq!(
                    f.checked(&["execution", "verify", "--job", "job-1"], 3)["code"],
                    "E_OWNER_DENIED"
                );
            }
            if point == "provider" {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut bytes = Vec::new();
                assert_eq!(
                    std::io::Read::read_to_end(&mut stream, &mut bytes).unwrap(),
                    0
                );
            }
            assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
            assert!(!root.join("issued/job-1").exists());
        }
    }
}

fn assert_not_sent(f: &Fixture) {
    use afl_engine::storage::{EffectKey, ProviderStatus};
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
    let marker = fs::read(dir.join("failed")).unwrap();
    let verify = &["execution", "verify", "--job", "job-1"][..];
    for args in [verify, &["status", &id], &["resume", &id], verify] {
        let rejection = f.checked(args, 1);
        assert_eq!(rejection["code"], "E_EXECUTION_FAILED");
        assert_eq!(rejection["publish"], false);
    }
    let store = State(root.join("afl")).store_readonly().unwrap();
    let snapshot = store.inspect_run(&id).unwrap().unwrap();
    assert_eq!(snapshot.effects.len(), 1);
    let key = EffectKey {
        authority_instance_id: snapshot.effects[0].authority_id.clone(),
        effect_id: snapshot.effects[0].effect_id.clone(),
    };
    assert_eq!(
        store.provider_terminal(&key).unwrap(),
        Some((ProviderStatus::NotSent, None))
    );
    assert_eq!(store.provider_failure_usage(&key).unwrap(), None);
    assert_eq!(fs::read(dir.join("failed")).unwrap(), marker);
    assert!(!root.join("issued/job-1").exists());
}

#[test]
fn unmetered_https_is_refused_before_claim_even_with_a_hard_cap() {
    let (f, listener) = prepared("afl-https-inference");
    assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
    f.assert_unclaimed();
    assert!(!f.dir.path().join("control/afl/runs.sqlite").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

#[test]
fn withdrawn_after_harness_setup_never_sends_or_issues() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let root = f.dir.path().join("control");
    let mut withdrawn: Value =
        serde_json::from_slice(&fs::read(root.join("active.json")).unwrap()).unwrap();
    withdrawn["admitted"] = json!(false);
    f.write("control/replacement.json", &withdrawn.to_string());
    let output = f
        .protected(RUN)
        .env("AF_TEST_REPLACE_ADMISSION_AT", "fixture-provider-send")
        .output()
        .unwrap();
    assert_eq!(Fixture::json_output(RUN, 3, output)["publish"], false);
    assert!(!root.join("replacement.json").exists());
    assert!(!root.join("issued/job-1").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

#[test]
fn metered_hard_codex_turn_is_issued_and_verified_once() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let socket = listener.try_clone().unwrap();
    let service = std::thread::spawn(move || fixture_reply(socket, |_| Some(codex_completion())));
    let completed = f.checked(RUN, 0);
    let request = service.join().unwrap().unwrap();
    assert_eq!(request["input"][0]["content"], "fixture prompt");
    assert_eq!(completed["execution_verified"], true);
    assert_eq!(completed["outputs"], json!({"value":7}));
    let verified = f.checked(&["execution", "verify", "--job", "job-1"], 0);
    assert_eq!(verified["run_id"], completed["run_id"]);
    let resumed = f.checked(&["resume", completed["run_id"].as_str().unwrap()], 0);
    assert_eq!(resumed, completed);
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

#[test]
fn lost_protected_provider_reply_stays_uncertain_without_a_retry() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let socket = listener.try_clone().unwrap();
    let service = std::thread::spawn(move || fixture_reply(socket, |_| None));
    assert_eq!(f.checked(RUN, 1)["code"], "E_UNCERTAIN_DISPATCH");
    assert!(service.join().unwrap().is_some());
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
    let marker = fs::read(dir.join("failed")).unwrap();
    assert!(marker.len() <= 128);
    let verify = &["execution", "verify", "--job", "job-1"][..];
    for args in [verify, &["status", &id], &["resume", &id], verify] {
        let rejection = f.checked(args, 1);
        assert_eq!(rejection["code"], "E_UNCERTAIN_DISPATCH");
        assert_eq!(rejection["publish"], false);
    }
    let store = State(root.join("afl")).store_readonly().unwrap();
    let snapshot = store.inspect_run(&id).unwrap().unwrap();
    assert_eq!(snapshot.effects.len(), 1);
    assert_eq!(
        snapshot.effects[0].state,
        afl_engine::storage::EffectStateKind::Ambiguous
    );
    let key = afl_engine::storage::EffectKey {
        authority_instance_id: snapshot.effects[0].authority_id.clone(),
        effect_id: snapshot.effects[0].effect_id.clone(),
    };
    assert!(store.provider_failure_usage(&key).unwrap().is_none());
    assert!(store.checkpoint(&id, &terminal_frame()).unwrap().is_none());
    assert!(!root.join("issued/job-1").exists());
    assert_eq!(fs::read(dir.join("failed")).unwrap(), marker);
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

mod preflight;
mod provider_terminal;
mod recovery;

#[test]
fn owner_death_after_send_is_uncertain_but_a_live_owner_remains_pending() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    let (f, listener) = prepared("codex-personal");
    let root = f.dir.path().join("control");
    let dir = root.join("records/job-1");
    let verify = &["execution", "verify", "--job", "job-1"][..];
    let mut runner = f.protected(RUN).spawn().unwrap();
    let mut run = String::new();
    let observed = fixture_receive(&listener, |_, request| {
        assert_eq!(request["input"][0]["content"], "fixture prompt");
        let (_, id, _): (Value, String, Value) =
            serde_json::from_slice(&fs::read(dir.join("claim")).unwrap()).unwrap();
        run = id;
        for args in [verify, &["resume", &run]] {
            assert_eq!(f.checked(args, 3)["code"], "E_PROOF_PENDING");
        }
        assert!(!dir.join("failed").exists());
        // No reply has been delivered and no adapter error can yet have
        // been recorded. The kernel releases the exclusive claim lock.
        runner.kill().unwrap();
        assert!(!runner.wait().unwrap().success());
    });
    assert!(observed.is_some());
    for args in [verify, &["status", &run], &["resume", &run], verify] {
        let response = f.checked(args, 1);
        assert_eq!(response["code"], "E_UNCERTAIN_DISPATCH");
        assert_eq!(response["publish"], false);
    }
    let store = State(root.join("afl")).store_readonly().unwrap();
    let snapshot = store.inspect_run(&run).unwrap().unwrap();
    assert_eq!(snapshot.effects.len(), 1);
    let effect = &snapshot.effects[0];
    assert_eq!(effect.state, afl_engine::storage::EffectStateKind::Reserved);
    let key = afl_engine::storage::EffectKey {
        authority_instance_id: effect.authority_id.clone(),
        effect_id: effect.effect_id.clone(),
    };
    assert!(store.launch_recorded(&key).unwrap());
    assert!(store.provider_failure_usage(&key).unwrap().is_none());
    assert!(dir.join("failed").is_file());
    assert!(!root.join("issued/job-1").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

fn two_turns() -> (Fixture, UnixListener) {
    let source = PROVIDER_WORKFLOW.replace(
        "  outputs { value: response.blockers }",
        "  step second = agent.run(agent: worker, context: ctx)\n  outputs { value: response.blockers, other: second.blockers }",
    );
    prepared_for("codex-personal", &source, "{}")
}

#[test]
fn every_fixed_request_must_match_before_the_first_claim_or_send() {
    let (f, listener) = two_turns();
    let root = f.dir.path().join("control");
    let doc: Value = serde_json::from_slice(&fs::read(root.join("active.json")).unwrap()).unwrap();
    let first = &doc["job"]["required_effects"][0];
    let second = &doc["job"]["required_effects"][1];
    assert_eq!(first["frame"], "fk1:response");
    assert_eq!(second["frame"], "fk1:second");
    assert_ne!(first["request_digest"], second["request_digest"]);
    let mut stale = second.clone();
    stale["request_digest"] = first["request_digest"].clone();
    let mut other = second.clone();
    other["operation"] = json!("@std/exec@1.run@1");
    let mut extra = second.clone();
    extra["frame"] = json!("fk1:third");
    for effects in [
        json!([first, stale]),
        json!([first]),
        json!([first, other]),
        json!([first, second, extra]),
    ] {
        let mut wrong = doc.clone();
        wrong["job"]["required_effects"] = effects;
        f.activate(&wrong);
        for args in [
            RUN,
            &[
                "start",
                doc["job"]["pin_digest"].as_str().unwrap(),
                "--inputs",
                "inputs.json",
            ],
        ] {
            assert_eq!(f.checked(args, 1)["code"], "E_SUBJECT_MISMATCH");
            preflight::untouched(&f, &listener);
        }
    }
}

#[test]
fn second_attempt_exhausting_the_remaining_budget_is_terminal() {
    if !can_confine() {
        assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
        return;
    }
    // Each call fits by itself. The first response consumes part of the
    // ceiling, so the next full reservation cannot be made.
    let (f, listener) = two_turns();
    let root = f.dir.path().join("control");
    let mut doc: Value =
        serde_json::from_slice(&fs::read(root.join("active.json")).unwrap()).unwrap();
    // The exact set is independent of the order in the grant.
    doc["job"]["required_effects"]
        .as_array_mut()
        .unwrap()
        .reverse();
    f.activate(&doc);
    let socket = listener.try_clone().unwrap();
    let service = std::thread::spawn(move || fixture_reply(socket, |_| Some(codex_completion())));
    assert_eq!(f.checked(RUN, 1)["code"], "E_EXECUTION_FAILED");
    assert!(service.join().unwrap().is_some());
    let (_, id, _): (Value, String, Value) =
        serde_json::from_slice(&fs::read(root.join("records/job-1/claim")).unwrap()).unwrap();
    let verify = &["execution", "verify", "--job", "job-1"][..];
    for args in [verify, &["status", &id], &["resume", &id]] {
        assert_eq!(f.checked(args, 1)["code"], "E_EXECUTION_FAILED");
    }
    let store = State(root.join("afl")).store_readonly().unwrap();
    let checkpoint = store.checkpoint(&id, &terminal_frame()).unwrap().unwrap();
    let terminal: Value = serde_json::from_slice(&checkpoint).unwrap();
    assert!(
        terminal["reason"]
            .as_str()
            .unwrap()
            .contains("pinned run reservation")
    );
    assert!(!root.join("issued/job-1").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}
