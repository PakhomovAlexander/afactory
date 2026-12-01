use crate::load_safe_wall::LOAD_SAFE_WALL;
use af_contracts::{Arg, Command};
use af_runner::task::{WorkerAccess, WorkerModelAdapter};
use af_runner_claude::task::ClaudeTaskAdapter;
use af_store::Cas;
use std::os::unix::fs::PermissionsExt;

#[test]
fn refresh_contention_survives_missing_usage_without_retaining_challenges() {
    for malformed_usage in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let cas = Cas::open(temp.path().join("cas")).unwrap();
        let mut output = serde_json::json!({
            "type": "result", "is_error": true,
            "errors": ["Failed to refresh OAuth token: another Claude Code process is refreshing it or exited mid-refresh. refresh_token=FIXTURE_SECRET https://claude.ai/oauth/authorize?code=FIXTURE_CODE"],
            "result": "FIXTURE_RESULT_SECRET"
        });
        if malformed_usage {
            output["usage"] = serde_json::json!({"input_tokens": null, "output_tokens": 7});
            output["modelUsage"] = serde_json::json!({});
        }
        let script = temp.path().join("provider");
        std::fs::write(&script, format!(
            "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{}'\nprintf '%s' 'FIXTURE_STDERR_SECRET' >&2\nexit 1\n",
            output.to_string().replace('\'', "'\\''")
        )).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let adapter = ClaudeTaskAdapter::new(&Command::new(
            script.to_str().unwrap(),
            vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
        ))
        .unwrap();
        let returned = adapter.invoke(
            &cas,
            temp.path(),
            b"input".to_vec(),
            LOAD_SAFE_WALL,
            WorkerAccess::ReadOnly,
            None,
            &[],
        );
        let error = returned.message.unwrap_err();
        assert!(error.contains("refresh contention"), "{error}");
        assert!(!returned.usage_observation.unwrap().charge_complete);
        if malformed_usage {
            assert_eq!(returned.usage.unwrap().chargeable_tokens.get(), 7);
            assert!(error.contains("usage"), "{error}");
        } else {
            assert!(returned.usage.is_none());
        }
        let mut evidence = error;
        assert_eq!(returned.raw_artifact_ids.len(), 1);
        for id in returned.raw_artifact_ids {
            evidence.push_str(&String::from_utf8(cas.get(&id).unwrap()).unwrap());
        }
        assert!(!evidence.contains("FIXTURE_"), "{evidence}");
        assert!(!evidence.contains("https://"), "{evidence}");
    }
}

#[test]
fn non_auth_native_failures_keep_their_evidence_and_classification() {
    for (native, expected) in [
        (
            "Failed to refresh OAuth token: connection refused",
            "(network)",
        ),
        ("HTTP 429: rate limit exceeded", "(quota)"),
        ("model_not_found", "(model_unavailable)"),
        (
            "Failed to refresh OAuth token: connection refused; invalid_json_schema",
            "(unsupported_invocation)",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let cas = Cas::open(temp.path().join("cas")).unwrap();
        let output = serde_json::json!({"is_error":true,"result":native}).to_string();
        let script = temp.path().join("provider");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{}'\nexit 1\n",
                output.replace('\'', "'\\''")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let adapter = ClaudeTaskAdapter::new(&Command::new(
            script.to_str().unwrap(),
            vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
        ))
        .unwrap();
        let returned = adapter.invoke(
            &cas,
            temp.path(),
            b"input".to_vec(),
            LOAD_SAFE_WALL,
            WorkerAccess::ReadOnly,
            None,
            &[],
        );
        let error = returned.message.unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("(auth_"), "{error}");
        assert_eq!(
            cas.get(&returned.raw_artifact_ids[0]).unwrap(),
            output.as_bytes()
        );
    }
}

#[test]
fn successful_output_about_authentication_is_not_classified_as_failure() {
    let temp = tempfile::tempdir().unwrap();
    let cas = Cas::open(temp.path().join("cas")).unwrap();
    let script = temp.path().join("provider");
    let message = "Documentation: token revoked means authentication failed; https://auth.openai.com/codex/device userCode=FIXTURE_EXAMPLE";
    let output = serde_json::json!({"is_error":false,"result":message, "usage":{"input_tokens":1,"output_tokens":1}}).to_string();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{}'\n",
            output.replace('\'', "'\\''")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let adapter = ClaudeTaskAdapter::new(&Command::new(
        script.to_str().unwrap(),
        vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
    ))
    .unwrap();
    let returned = adapter.invoke(
        &cas,
        temp.path(),
        b"input".to_vec(),
        LOAD_SAFE_WALL,
        WorkerAccess::ReadOnly,
        None,
        &[],
    );
    assert_eq!(returned.message.unwrap(), message.as_bytes());
    assert_eq!(
        cas.get(&returned.raw_artifact_ids[0]).unwrap(),
        output.as_bytes()
    );
}

#[test]
fn network_failure_does_not_publish_device_challenges_from_either_stream() {
    for challenge in [
        "https://auth.openai.com/codex/device FIXTURE_CODE",
        r#"{"userCode":"FIXTURE_CODE"}"#,
        r#"{"user_code":"FIXTURE_CODE"}"#,
    ] {
        for challenge_on_stdout in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let cas = Cas::open(temp.path().join("cas")).unwrap();
            let message = if challenge_on_stdout {
                format!("network failed: {challenge}")
            } else {
                "network failed".into()
            };
            let output = serde_json::json!({"is_error":true,"result":message}).to_string();
            let stderr = if challenge_on_stdout {
                "FIXTURE_STDERR"
            } else {
                challenge
            };
            let script = temp.path().join("provider");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{}'\nprintf '%s' '{}' >&2\nexit 1\n",
                    output.replace('\'', "'\\''"),
                    stderr.replace('\'', "'\\''")
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let adapter = ClaudeTaskAdapter::new(&Command::new(
                script.to_str().unwrap(),
                vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
            ))
            .unwrap();
            let returned = adapter.invoke(
                &cas,
                temp.path(),
                b"input".to_vec(),
                LOAD_SAFE_WALL,
                WorkerAccess::ReadOnly,
                None,
                &[],
            );
            let error = returned.message.unwrap_err();
            assert!(error.contains("(network)"), "{error}");
            assert!(!error.contains("FIXTURE_"), "{error}");
            assert_eq!(returned.raw_artifact_ids.len(), 1);
            assert_eq!(
                cas.get(&returned.raw_artifact_ids[0]).unwrap(),
                b"Provider network request failed (network)"
            );
        }
    }
}

#[test]
fn model_text_about_revoked_credentials_cannot_replace_a_network_failure() {
    let model_text = "Reviewed: the OAuth token has been revoked (auth_revoked) branch.";
    for (output, stderr) in [
        // A failed process whose envelope still carries the model's reply.
        (
            serde_json::json!({"is_error":false,"result":model_text,"usage":{"input_tokens":1,"output_tokens":1}}),
            "connection refused",
        ),
        // Structured native errors outrank the reply text of an error envelope.
        (
            serde_json::json!({"is_error":true,"errors":["connection refused"],"result":model_text}),
            "",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let cas = Cas::open(temp.path().join("cas")).unwrap();
        let output = output.to_string();
        let script = temp.path().join("provider");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{}'\nprintf '%s' '{}' >&2\nexit 1\n",
                output.replace('\'', "'\\''"),
                stderr
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let adapter = ClaudeTaskAdapter::new(&Command::new(
            script.to_str().unwrap(),
            vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
        ))
        .unwrap();
        let returned = adapter.invoke(
            &cas,
            temp.path(),
            b"input".to_vec(),
            LOAD_SAFE_WALL,
            WorkerAccess::ReadOnly,
            None,
            &[],
        );
        let error = returned.message.unwrap_err();
        assert!(error.contains("(network)"), "{error}");
        assert!(!error.contains("(auth_"), "{error}");
        assert_eq!(
            cas.get(&returned.raw_artifact_ids[0]).unwrap(),
            output.as_bytes()
        );
    }
}

/// Issue #259: Claude Code 2.1.101 refuses `--safe-mode` on its argument parser, exits 1, and
/// prints no envelope. The Attempt diagnostic names the exit, the CLI's own line and the
/// `unsupported_invocation` classification with the upgrade, never a debug-printed exit status;
/// a generic envelope-less failure keeps its exit and a bounded, sanitized stderr excerpt.
#[test]
fn a_cli_that_refuses_afs_arguments_is_an_unsupported_invocation_with_its_own_line() {
    use af_runner::native_failure::NativeFailureKind;
    for (stderr, unsupported) in [
        ("error: unknown option '--safe-mode'\n", true),
        (
            "\x1b[31mfatal\x1b[0m: cannot open the bundled runtime\nsecond line\n",
            false,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let cas = Cas::open(temp.path().join("cas")).unwrap();
        let said = temp.path().join("stderr");
        std::fs::write(&said, stderr).unwrap();
        let script = temp.path().join("provider");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\ncat '{}' >&2\nexit 1\n",
                said.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let adapter = ClaudeTaskAdapter::new(&Command::new(
            script.to_str().unwrap(),
            vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
        ))
        .unwrap();
        let returned = adapter.invoke(
            &cas,
            temp.path(),
            b"input".to_vec(),
            LOAD_SAFE_WALL,
            WorkerAccess::ReadOnly,
            None,
            &[],
        );
        let error = returned.message.unwrap_err();
        assert!(!error.contains("ExitStatus"), "{error}");
        assert!(returned.usage.is_none(), "no usage was reported");
        if unsupported {
            assert_eq!(
                returned.native_failure,
                Some(NativeFailureKind::UnsupportedInvocation)
            );
            assert_eq!(
                error,
                "Claude Worker failed: the installed claude CLI does not accept af's invocation (unsupported_invocation); it exited 1: error: unknown option '--safe-mode'; fix: upgrade it with `npm install -g @anthropic-ai/claude-code@latest`, then rerun `af provider status`"
            );
        } else {
            assert_eq!(returned.native_failure, None);
            assert_eq!(
                error,
                "Claude Worker exited 1 without a parsable result; stderr: fatal: cannot open the bundled runtime | second line"
            );
        }
    }
}

/// Issue #259, round 5: a CLI argument error outranks an authentication hint beside it. A Worker
/// that prints no envelope and whose stderr holds both `error: unknown option '--safe-mode'` and
/// `Authentication required` is `unsupported_invocation`, with its exit and the bounded excerpt,
/// never blamed on credentials; its raw streams and saved excerpt are withheld together.
#[test]
fn an_argument_error_outranks_an_authentication_hint() {
    use af_runner::native_failure::NativeFailureKind;
    let temp = tempfile::tempdir().unwrap();
    let cas = Cas::open(temp.path().join("cas")).unwrap();
    let script = temp.path().join("provider");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \"error: unknown option '--safe-mode'\" 'Authentication required' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let adapter = ClaudeTaskAdapter::new(&Command::new(
        script.to_str().unwrap(),
        vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
    ))
    .unwrap();
    let returned = adapter.invoke(
        &cas,
        temp.path(),
        b"input".to_vec(),
        LOAD_SAFE_WALL,
        WorkerAccess::ReadOnly,
        None,
        &[],
    );
    assert_eq!(
        returned.native_failure,
        Some(NativeFailureKind::UnsupportedInvocation)
    );
    let error = returned.message.unwrap_err();
    assert_eq!(
        error,
        "Claude Worker failed: the installed claude CLI does not accept af's invocation (unsupported_invocation); it exited 1: [line withheld: looks like credential material]; fix: upgrade it with `npm install -g @anthropic-ai/claude-code@latest`, then rerun `af provider status`"
    );
    assert!(!error.contains("auth_missing"), "{error}");
    assert!(returned.usage.is_none(), "no usage was reported");
    for id in &returned.raw_artifact_ids {
        let kept = String::from_utf8(cas.get(id).unwrap()).unwrap();
        assert!(!kept.contains("Authentication required"), "{kept}");
    }
}

/// Issue #259, round 2: a Worker that exits without a parsable result keeps its exit and its own
/// bounded stderr excerpt whatever its failure is classified as, and a line that looks like
/// credential material is withheld whole while the exit and the classification stay.
#[test]
fn a_classified_failure_without_events_keeps_its_exit_and_stderr_excerpt() {
    use af_runner::cli::WITHHELD_LINE;
    use af_runner::native_failure::NativeFailureKind;
    for (stderr, kind, quoted) in [
        (
            "error: connection refused while loading the native runtime",
            NativeFailureKind::Network,
            "error: connection refused while loading the native runtime",
        ),
        (
            "network failed: proxy refused connection",
            NativeFailureKind::Network,
            "network failed: proxy refused connection",
        ),
        (
            "error: unknown option '--safe-mode'; API_KEY=sk-secret",
            NativeFailureKind::UnsupportedInvocation,
            WITHHELD_LINE,
        ),
        (
            "network failed; OPENAI_API_KEY=\"sk-proj-FIXTURE\"",
            NativeFailureKind::Network,
            WITHHELD_LINE,
        ),
        (
            "network failed: 3f9a1c0b7e6d5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d9c8b",
            NativeFailureKind::Network,
            WITHHELD_LINE,
        ),
        (
            "Authorization: Bearer FIXTUREabcdef",
            NativeFailureKind::Unknown,
            WITHHELD_LINE,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let cas = Cas::open(temp.path().join("cas")).unwrap();
        let said = temp.path().join("stderr");
        std::fs::write(&said, format!("{stderr}\n")).unwrap();
        let script = temp.path().join("provider");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\ncat '{}' >&2\nexit 1\n",
                said.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let adapter = ClaudeTaskAdapter::new(&Command::new(
            script.to_str().unwrap(),
            vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
        ))
        .unwrap();
        let returned = adapter.invoke(
            &cas,
            temp.path(),
            b"input".to_vec(),
            LOAD_SAFE_WALL,
            WorkerAccess::ReadOnly,
            None,
            &[],
        );
        let error = returned.message.unwrap_err();
        assert_eq!(
            returned.native_failure,
            (kind != NativeFailureKind::Unknown).then_some(kind),
            "{error}"
        );
        assert!(error.contains("exited 1"), "{error}");
        assert!(error.contains(quoted), "{error}");
        if kind != NativeFailureKind::Unknown {
            let closed = kind.diagnostic();
            assert!(
                error.contains(&closed[closed.rfind('(').unwrap()..]),
                "{error}"
            );
        }
        for secret in ["sk-", "FIXTURE", "3f9a1c0b"] {
            assert!(!error.contains(secret), "{error}");
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let cas = Cas::open(temp.path().join("cas")).unwrap();
    let script = temp.path().join("provider");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat >/dev/null\necho 'network failed: proxy refused connection' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let adapter = ClaudeTaskAdapter::new(&Command::new(
        script.to_str().unwrap(),
        vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
    ))
    .unwrap();
    let returned = adapter.invoke(
        &cas,
        temp.path(),
        b"input".to_vec(),
        LOAD_SAFE_WALL,
        WorkerAccess::ReadOnly,
        None,
        &[],
    );
    assert_eq!(
        returned.message.unwrap_err(),
        "Claude Worker failed: Provider network request failed (network); it exited 1 without a parsable result; stderr: network failed: proxy refused connection"
    );
}

/// Issue #259, round 3: an envelope is only a JSON object carrying a boolean `is_error` and the
/// `result`. Any other JSON on stdout, `{}` among it, is no parsable result, so the Worker keeps
/// its exit, its stderr excerpt and its classification.
#[test]
fn json_that_is_not_an_envelope_is_no_parsable_result() {
    use af_runner::native_failure::NativeFailureKind;
    for stdout in [
        "{}",
        "[]",
        "\"done\"",
        r#"{"is_error":"false","result":"OK"}"#,
        r#"{"is_error":false}"#,
        r#"{"result":"OK"}"#,
        r#"{"type":"result","is_error":"false","result":"unknown option: invalid_json_schema"}"#,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let cas = Cas::open(temp.path().join("cas")).unwrap();
        let said = temp.path().join("stdout");
        std::fs::write(&said, stdout).unwrap();
        let script = temp.path().join("provider");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\ncat '{}'\necho 'network failed: proxy refused connection' >&2\nexit 1\n",
                said.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let adapter = ClaudeTaskAdapter::new(&Command::new(
            script.to_str().unwrap(),
            vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
        ))
        .unwrap();
        let returned = adapter.invoke(
            &cas,
            temp.path(),
            b"input".to_vec(),
            LOAD_SAFE_WALL,
            WorkerAccess::ReadOnly,
            None,
            &[],
        );
        assert_eq!(
            returned.native_failure,
            Some(NativeFailureKind::Network),
            "{stdout}"
        );
        assert_eq!(
            returned.message.unwrap_err(),
            "Claude Worker failed: Provider network request failed (network); it exited 1 without a parsable result; stderr: network failed: proxy refused connection",
            "{stdout}"
        );
    }
}

/// Issue #259, round 6: without a parsable result a CLI argument error on stderr decides the
/// classification whatever the exit status: exit 0 with no envelope, exit 2 after JSON that is no
/// envelope, and exit 1 beside an authentication hint are each `unsupported_invocation` with the
/// exit and the bounded excerpt. A parsable result is a success whatever stderr warns about,
/// even a warning that names an unknown option.
#[test]
fn an_argument_error_without_a_result_is_an_unsupported_invocation_whatever_the_exit() {
    use af_runner::native_failure::NativeFailureKind;
    let envelope =
        r#"{"is_error":false,"result":"done","usage":{"input_tokens":1,"output_tokens":1}}"#;
    for (stdout, stderr, exit, refused) in [
        (
            "",
            "error: unknown option '--safe-mode'\n",
            0,
            Some("error: unknown option '--safe-mode'"),
        ),
        (
            "{}",
            "error: unknown option '--safe-mode'\n",
            2,
            Some("error: unknown option '--safe-mode'"),
        ),
        (
            "",
            "Authentication required\nerror: unknown option '--safe-mode'\n",
            1,
            Some(af_runner::cli::WITHHELD_LINE),
        ),
        (envelope, "warning: the update check was skipped\n", 0, None),
        (
            envelope,
            "warning: unknown option 'theme' in settings.json was ignored\n",
            0,
            None,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let cas = Cas::open(temp.path().join("cas")).unwrap();
        std::fs::write(temp.path().join("stdout"), stdout).unwrap();
        std::fs::write(temp.path().join("stderr"), stderr).unwrap();
        let script = temp.path().join("provider");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\ncat '{0}/stdout'\ncat '{0}/stderr' >&2\nexit {exit}\n",
                temp.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let adapter = ClaudeTaskAdapter::new(&Command::new(
            script.to_str().unwrap(),
            vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")],
        ))
        .unwrap();
        let returned = adapter.invoke(
            &cas,
            temp.path(),
            b"input".to_vec(),
            LOAD_SAFE_WALL,
            WorkerAccess::ReadOnly,
            None,
            &[],
        );
        let Some(excerpt) = refused else {
            assert_eq!(returned.native_failure, None, "{stderr}");
            assert_eq!(returned.message.unwrap(), b"done", "{stderr}");
            continue;
        };
        assert_eq!(
            returned.native_failure,
            Some(NativeFailureKind::UnsupportedInvocation),
            "{stdout}{stderr}"
        );
        assert_eq!(
            returned.message.unwrap_err(),
            format!(
                "Claude Worker failed: the installed claude CLI does not accept af's invocation (unsupported_invocation); it exited {exit}: {excerpt}; fix: upgrade it with `npm install -g @anthropic-ai/claude-code@latest`, then rerun `af provider status`"
            )
        );
        assert!(returned.usage.is_none(), "no usage was reported");
        for id in &returned.raw_artifact_ids {
            let kept = String::from_utf8(cas.get(id).unwrap()).unwrap();
            assert!(!kept.contains("Authentication required"), "{kept}");
        }
    }
}

#[test]
fn schema_rejections_preserve_independent_auth_sensitivity_in_every_native_channel() {
    use crate::telemetry_levels::at_level;
    use af_runner::native_failure::NativeFailureKind;
    use af_telemetry::level::Level;
    use serde_json::json;

    let auth = "HTTP 401 authentication_error for alice@example.com";
    let rejection = "invalid_json_schema: schema must specify a type";
    let mixed = format!("{auth}; {rejection}");
    for level in [Level::Off, Level::Content] {
        for channel in [
            "result",
            "error",
            "message",
            "errors",
            "errors-reversed",
            "unframed",
            "stderr",
            "split",
            "split-reversed",
            "no-result-stderr",
            "no-result-split",
            "no-result-split-reversed",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let cas = Cas::open(temp.path().join("cas")).unwrap();
            let mut envelope = json!({"type":"result","is_error":true,"result":"failed",
                "usage":{"input_tokens":1,"output_tokens":2}});
            let mut stderr = String::new();
            match channel {
                "result" => envelope["result"] = json!(mixed),
                "error" => envelope["error"] = json!({"message":mixed}),
                "message" => envelope["message"] = json!(mixed),
                // Independent sensitivity must survive deterministic precedence across errors
                // as well as within a single string, in either order.
                "errors" => envelope["errors"] = json!([rejection, auth]),
                "errors-reversed" => envelope["errors"] = json!([auth, rejection]),
                "stderr" => stderr = mixed.clone(),
                "split" => {
                    envelope["errors"] = json!([auth, "connection refused"]);
                    stderr = rejection.into();
                }
                "split-reversed" => {
                    envelope["errors"] = json!([rejection]);
                    stderr = auth.into();
                }
                "no-result-stderr" => stderr = mixed.clone(),
                "no-result-split" => stderr = rejection.into(),
                "no-result-split-reversed" => stderr = auth.into(),
                "unframed" => {}
                _ => unreachable!(),
            }
            let no_result = channel == "unframed" || channel.starts_with("no-result-");
            let stdout = match channel {
                "unframed" => mixed.clone(),
                "no-result-stderr" => String::new(),
                "no-result-split" => auth.into(),
                "no-result-split-reversed" => rejection.into(),
                _ => envelope.to_string(),
            };
            std::fs::write(temp.path().join("stdout"), &stdout).unwrap();
            std::fs::write(temp.path().join("stderr"), &stderr).unwrap();
            let script = temp.path().join("provider");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\ncat >/dev/null\ncat '{0}/stdout'\ncat '{0}/stderr' >&2\nexit 1\n",
                    temp.path().display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let args = vec![Arg::literal("--model"), Arg::literal("claude-fixture-1")];
            let adapter =
                ClaudeTaskAdapter::new(&Command::new(script.to_str().unwrap(), args)).unwrap();
            let (returned, recorded) = at_level(level, &temp.path().join("telemetry"), || {
                adapter.invoke(
                    &cas,
                    temp.path(),
                    b"input".to_vec(),
                    LOAD_SAFE_WALL,
                    WorkerAccess::ReadOnly,
                    None,
                    &[],
                )
            });
            assert_eq!(
                returned.native_failure,
                Some(NativeFailureKind::UnsupportedInvocation),
                "{channel}"
            );
            let error = returned.message.as_ref().unwrap_err();
            assert!(!error.contains("alice@example.com"), "{channel}: {error}");
            assert!(!error.contains(auth), "{channel}: {error}");
            assert!(
                returned.notes.transient.is_none(),
                "same schema must not retry: {channel}"
            );
            if !no_result {
                assert_eq!(
                    returned.usage.unwrap().chargeable_tokens.get(),
                    3,
                    "{channel}"
                );
            } else {
                assert!(returned.usage.is_none());
            }
            assert_eq!(returned.raw_artifact_ids.len(), 1, "{channel}");
            assert_eq!(
                cas.get(&returned.raw_artifact_ids[0]).unwrap(),
                NativeFailureKind::UnsupportedInvocation
                    .diagnostic()
                    .as_bytes(),
                "{channel}"
            );
            let Some(recorded) = recorded else { continue };
            assert_eq!(
                recorded.ends("af.harness")[0]["af.stream.withheld"],
                true,
                "{channel}"
            );
            assert!(!recorded.text.contains("alice@example.com"), "{channel}");
        }
    }
}

#[test]
fn shared_capture_withholds_mixed_auth_stderr_before_adapter_filtering() {
    use crate::telemetry_levels::at_level;
    use af_runner::ModelRunner;
    use af_runner::model::CliStreamWorker;
    use af_runner_claude::task::ClaudeProtocol;
    use af_telemetry::level::Level;

    // This path deliberately keeps the adapter filter empty: the shared capture must make
    // its own telemetry release decision, regardless of a caller's retry classification.
    for (stderr, withheld) in [
        (
            "HTTP 401 authentication_error for alice@example.com; invalid_json_schema",
            true,
        ),
        (
            "Failed to refresh OAuth token: connection refused; invalid_json_schema",
            false,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let cas = Cas::open(temp.path().join("cas")).unwrap();
        let command = Command::new(
            "/bin/sh",
            vec![
                Arg::literal("-c"),
                Arg::literal(format!("printf '%s' '{stderr}' >&2; exit 1")),
            ],
        );
        let runner = ModelRunner::new(temp.path(), LOAD_SAFE_WALL);
        let (capture, recorded) = at_level(Level::Content, &temp.path().join("telemetry"), || {
            CliStreamWorker::new(runner, &ClaudeProtocol, vec![]).capture_observed(
                &cas,
                &command,
                vec![],
                None,
                |_, _, _| {},
            )
        });
        assert_eq!(capture.stderr, stderr.as_bytes());
        let recorded = recorded.unwrap();
        assert_eq!(
            recorded.ends("af.harness")[0]["af.stream.withheld"],
            withheld
        );
    }
}
