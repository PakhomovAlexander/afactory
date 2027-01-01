//! The request must fit before the claim even without a confined harness.
use super::*;

fn rejected(source: &str, input: &str, change: impl FnOnce(&mut Value)) {
    let (f, listener) = prepared_with("codex-personal", source, input, |f| {
        let mut host: Value =
            toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
        change(&mut host["execution"]["providers"]["fixture"]);
        f.write("host.toml", &toml::to_string(&host).unwrap());
    });
    assert_eq!(f.checked(RUN, 3)["code"], "E_PROTECTED_ROUTE_UNAVAILABLE");
    f.assert_unclaimed();
    assert_eq!(protected_cases::execution_files(&f), 0);
    assert!(!f.dir.path().join("control/afl/runs.sqlite").exists());
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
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
            if derived {
                let mut host: Value =
                    toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap())
                        .unwrap();
                host["execution"]["providers"]["fixture"]["harness"]
                    .as_object_mut()
                    .unwrap()
                    .remove("result_schema");
                f.write("host.toml", &toml::to_string(&host).unwrap());
            }
        });
        // Force the ordinary locked-claim check to refuse AFTER sizing the
        // request. This positive control needs neither a launch nor bwrap.
        let lock = fs::File::open(f.dir.path().join("control/release.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        assert_eq!(
            f.checked(RUN, 3)["code"],
            "E_EXECUTION_AUTHORITY_UNAVAILABLE"
        );
        f.assert_unclaimed();
        assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    }
}
