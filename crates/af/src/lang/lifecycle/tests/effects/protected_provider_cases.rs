//! Real protected lifecycle and broker, confined harness and Unix fixture only.
use super::*;
use crate::lang::managed::canonical_digest;

const RUN: &[&str] = &["run", "pipeline.afl", "--inputs", "inputs.json"];

fn prepared(backend: &str) -> (Fixture, UnixListener) {
    let f = Fixture::new();
    let listener = configure(&f, backend);
    let mut source = PROVIDER_WORKFLOW
        .lines()
        .filter(|line| !line.contains("step allow = decide"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let tokens = if backend == "codex-personal" {
        source = model_workflow(&source);
        let env = fs::read_to_string(f.dir.path().join("env.toml"))
            .unwrap()
            .replace("soft_per_attempt", "hard");
        f.write("env.toml", &env);
        let route = &mut host["execution"]["providers"]["fixture"];
        route["hard_cost_cap_microusd"] = json!(250000);
        route["environment_digest"] = json!(digest(env.as_bytes()));
        f.write("host.toml", &toml::to_string(&host).unwrap());
        MODEL_CONTEXT_TOKENS
    } else {
        100
    };
    let mut doc = protected_cases::enroll(&f, &source, "unavailable", "{}");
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
    let context =
        json!({"include":["fixture prompt"],"mounts":{},"max_tokens":tokens,"on_overflow":"fail"});
    let consumer = json!({
        "business_args":{"provider":{"$ident":"fixture"},"context":{"$digest":canonical_digest(&context).unwrap()}},
        "consumer_frame":"fk1:response","git":null,"repository":"local/example","workflow":"unavailable",
    });
    doc["job"]["required_effects"] = json!([{
        "frame":"fk1:response","operation":PROVIDER,"request_digest":canonical_digest(&consumer).unwrap(),
    }]);
    f.activate(&doc);
    (f, listener)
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
