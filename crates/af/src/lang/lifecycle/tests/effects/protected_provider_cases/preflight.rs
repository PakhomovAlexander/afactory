//! The request must fit before the claim even without a confined harness.
use super::*;
use afl_engine::reducer::Error as ReducerError;

pub(super) fn untouched(f: &Fixture, listener: &UnixListener) {
    f.assert_unclaimed();
    assert_eq!(protected_cases::execution_files(f), 0);
    let state = f.dir.path().join("control/afl");
    assert!(!state.join("runs.sqlite").exists());
    assert!(!fs::read_dir(state).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("inputs-")
    }));
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

// Exercise the actual pinned request apart from confinement so a host without
// Bubblewrap cannot mask a regression by refusing for an unrelated reason.
fn check_request(f: &Fixture) -> afl_engine::reducer::Result<()> {
    let config: host::Host =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let active: Value =
        serde_json::from_slice(&fs::read(f.dir.path().join("control/active.json")).unwrap())
            .unwrap();
    let inputs =
        serde_json::from_slice(&fs::read(f.dir.path().join("inputs.json")).unwrap()).unwrap();
    let pin = LoadedPin::reopen(
        &State(f.dir.path().join("control/afl")),
        active["job"]["pin_digest"].as_str().unwrap(),
        &config,
        false,
    )
    .unwrap();
    let route = config
        .execution
        .as_ref()
        .unwrap()
        .provider_config("fixture")
        .unwrap();
    for op in pin.program.ir().opcodes.iter().filter(|op| op.op == "call") {
        let args =
            pin.program
                .fixed_provider_arguments(&op.path, &inputs, &pin.policy, &pin.env)?;
        route.check_fixed_request("fixture", args, &op.operands["result_type"])?;
    }
    Ok(())
}

fn rejected(source: &str, input: &str, change: impl FnOnce(&mut Value)) {
    let (f, listener) = prepared_with("codex-personal", source, input, |f| {
        let mut host: Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        change(&mut host["execution"]["providers"]["fixture"]);
        f.write("host.toml", &toml::to_string(&host).unwrap());
    });
    assert!(check_request(&f).is_err());
    assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
    untouched(&f, &listener);
}

#[test]
fn provider_obligations_are_refused_before_the_first_turn() {
    for when in ["error", "always"] {
        let source = PROVIDER_WORKFLOW.replace(
            "  outputs { value: response.blockers }",
            &format!("  obligation cleanup_issue(on: {when}) {{ step second = agent.run(agent: worker, context: ctx) }}\n  outputs {{ value: response.blockers }}"),
        );
        let (f, listener) = prepared_for("codex-personal", &source, "{}");
        let doc: Value =
            serde_json::from_slice(&fs::read(f.dir.path().join("control/active.json")).unwrap())
                .unwrap();
        assert_eq!(doc["job"]["required_effects"].as_array().unwrap().len(), 2);
        assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
        untouched(&f, &listener);
    }
}

#[test]
fn fixed_request_envelope_and_result_schema_must_fit_before_claim() {
    let tiny = PROVIDER_WORKFLOW
        .replace("max_tokens: 100", "max_tokens: 1")
        .replace("fixture prompt", "x");
    rejected(&tiny, "{}", |_| {});
    rejected(PROVIDER_WORKFLOW, "{}", |route| {
        route["max_request_bytes"] = json!(1);
    });
    rejected(PROVIDER_WORKFLOW, "{}", |route| {
        route["harness"]["result_schema"]["description"] = json!("x".repeat(1024));
    });
    rejected(PROVIDER_WORKFLOW, "{}", |route| {
        route["harness"]
            .as_object_mut()
            .unwrap()
            .remove("result_schema");
        route["max_request_bytes"] = json!(390);
    });
}

#[test]
fn minimum_completed_response_and_harness_result_must_fit_before_claim() {
    // ReviewReport requires both keys. A one-digit integer and an empty
    // string fit the schema, and the broker must quote the result again.
    let result = json!({"blockers":0, "summary":""});
    let result_bytes = result.to_string().len();
    let response_bytes = provider::codex_completion_bytes(&result).len();
    for limit in [1, response_bytes - 1] {
        rejected(PROVIDER_WORKFLOW, "{}", |route| {
            route["max_response_bytes"] = json!(limit);
        });
    }
    rejected(PROVIDER_WORKFLOW, "{}", |route| {
        route["harness"]["operation"]["max_result_bytes"] = json!(result_bytes - 1);
    });
    rejected(PROVIDER_WORKFLOW, "{}", |route| {
        route["harness"]
            .as_object_mut()
            .unwrap()
            .remove("result_schema");
        route["max_response_bytes"] = json!(response_bytes - 1);
    });
}

#[test]
fn rendered_body_must_fit_token_and_price_reservations_before_claim() {
    // The text fits the four-byte context limit and 4096-byte route, but the
    // full request plus 20 output tokens exceeds the 1044-token reservation.
    let source = PROVIDER_WORKFLOW.replace("fixture prompt", &"x".repeat(850));
    rejected(&source, "{}", |_| {});
    // The declared 400-token context costs 200,000 microdollars. The wire
    // request fits the token and byte limits but costs more than 250,000.
    let expensive = PROVIDER_WORKFLOW
        .replace("max_tokens: 100", "max_tokens: 400")
        .replace("fixture prompt", &"x".repeat(200));
    rejected(&expensive, "{}", |route| {
        route["codex"]["pricing"]["input"] = json!(500_000_000);
    });
}

#[test]
fn fixed_request_sizes_the_authenticated_input_and_the_whole_panel() {
    let from_input = PROVIDER_WORKFLOW
        .replace("  limits", "  inputs { prompt: Text }\n  limits")
        .replace("\"fixture prompt\"", "in.prompt");
    rejected(
        &from_input,
        &json!({"prompt":"λ".repeat(430)}).to_string(),
        |_| {},
    );
    let panel = PROVIDER_WORKFLOW.replace(
        "  outputs { value: response.blockers }",
        "  context small { include: [\"x\"], max_tokens: 1, on_overflow: fail }\n  step second = agent.run(agent: worker, context: small)\n  outputs { value: response.blockers, other: second.blockers }",
    );
    rejected(&panel, "{}", |_| {});
}

#[test]
fn fixed_request_accepts_the_same_valid_prompt_with_explicit_or_derived_schema() {
    for derived in [false, true] {
        let (f, listener) = prepared_with("codex-personal", PROVIDER_WORKFLOW, "{}", |f| {
            let mut host: Value =
                toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap())
                    .unwrap();
            let route = &mut host["execution"]["providers"]["fixture"];
            let result = json!({"blockers":0, "summary":""});
            route["max_response_bytes"] = json!(provider::codex_completion_bytes(&result).len());
            route["harness"]["operation"]["max_result_bytes"] = json!(result.to_string().len());
            if derived {
                route["harness"]
                    .as_object_mut()
                    .unwrap()
                    .remove("result_schema");
            }
            f.write("host.toml", &toml::to_string(&host).unwrap());
        });
        check_request(&f).unwrap();
        // Avoid launching even where all static prerequisites are present.
        let expected =
            if af_connector::check_inference_confinement(&f.dir.path().join("af")).is_ok() {
                "E_EXECUTION_AUTHORITY_UNAVAILABLE"
            } else {
                "E_PROTECTED_ROUTE_UNAVAILABLE"
            };
        let lock = fs::File::open(f.dir.path().join("control/release.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        assert_eq!(f.checked(RUN, 3)["code"], expected);
        untouched(&f, &listener);
    }
}

#[test]
fn large_authenticated_role_fits_the_post_but_not_the_harness_frame() {
    let source = PROVIDER_WORKFLOW
        .replace("  limits", "  inputs { prompt: Text }\n  limits")
        .replace("max_tokens: 100", "max_tokens: 700000")
        .replace("context: ctx)", "context: ctx, role: in.prompt)");
    let input = json!({"prompt":"x".repeat(530_000)}).to_string();
    let (f, listener) = prepared_with("codex-personal", &source, &input, |f| {
        let mut host: Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        host["execution"]["run_ceiling"]["tokens"] = json!(700_020);
        let route = &mut host["execution"]["providers"]["fixture"];
        route["harness"]["ceiling"]["tokens"] = json!(700_020);
        route["max_request_bytes"] = json!(800_000);
        route["codex"]["pricing"]["input"] = json!(100_000);
        route["codex"]["pricing"]["cached_input"] = json!(50_000);
        let operation = &mut route["harness"]["operation"];
        operation["args_schema"]["properties"]["role"] = json!({"type":"string"});
        operation["args_schema_digest"] =
            json!(af_connector::schema_digest(&operation["args_schema"]).unwrap());
        f.write("host.toml", &toml::to_string(&host).unwrap());
    });
    assert!(matches!(
        check_request(&f),
        Err(ReducerError::Connector(af_connector::Error::Frame))
    ));
    assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
    untouched(&f, &listener);
}

#[test]
fn static_model_permit_boundary_is_checked_before_claim() {
    for size in [128, 129] {
        let (f, listener) = prepared_with("codex-personal", PROVIDER_WORKFLOW, "{}", |f| {
            let model = "x".repeat(size);
            let env = fs::read_to_string(f.dir.path().join("env.toml")).unwrap();
            f.write("env.toml", &env.replace("fixture-model", &model));
            let mut host: Value =
                toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap())
                    .unwrap();
            let route = &mut host["execution"]["providers"]["fixture"];
            route["codex"]["model"] = json!(model);
            let operation = &mut route["harness"]["operation"];
            operation["args_schema"]["properties"]["model"] = json!({"type":"string"});
            operation["args_schema_digest"] =
                json!(af_connector::schema_digest(&operation["args_schema"]).unwrap());
            f.write("host.toml", &toml::to_string(&host).unwrap());
        });
        if size == 128 {
            check_request(&f).unwrap();
        } else {
            assert!(matches!(
                check_request(&f),
                Err(ReducerError::Connector(af_connector::Error::PermitDenied))
            ));
            assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
        }
        untouched(&f, &listener);
    }
}

#[test]
fn missing_confinement_launcher_leaves_both_identifiers_available() {
    let (f, listener) = prepared("codex-personal");
    check_request(&f).unwrap();
    let result = f
        .protected(RUN)
        .env("AF_TEST_MISSING_CONFINEMENT_LAUNCHER", "1")
        .output()
        .unwrap();
    assert_eq!(
        Fixture::json_output(RUN, 3, result)["code"],
        "E_PROTECTED_ROUTE_UNAVAILABLE"
    );
    untouched(&f, &listener);
}
