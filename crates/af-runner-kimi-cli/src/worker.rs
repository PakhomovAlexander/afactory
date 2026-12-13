use crate::{KimiProtocol, Profile, Turn, command, edits::SourceEdits, profile, prompt_command};
use af_runner::cli::{WorkerStderr, ended_without_result, transient_ending};
use af_runner::model::{CliStreamWorker, ModelRunner, RunnerError};
use af_runner::native_failure::{NativeFailureKind, classify_native_failure, native_auth_seen};
use af_runner::task::{
    CallNotes, MAX_WORKER_BYTES, ModelWorkerReturn, Unstarted, WorkerAccess, WorkerModelAdapter,
};
use af_store::Cas;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn refuse(reason: String) -> Unstarted {
    unstarted(RunnerError::Refused(reason))
}

fn unstarted(error: RunnerError) -> Unstarted {
    let mut returned = ModelWorkerReturn::failed(error);
    returned.usage = Some(af_contracts::task::usage::TaskTokenUsageV3::charge_only(0));
    Unstarted(Box::new(returned))
}

/// Request-only worker for Kimi's prompt protocol. A temporary working directory keeps
/// native project settings and hooks outside the Worker authority.
pub struct KimiWorker {
    program: String,
    auth_dir: PathBuf,
    model: String,
}

impl KimiWorker {
    pub fn new(program: String, auth_dir: PathBuf, model: String) -> Self {
        Self {
            program,
            auth_dir,
            model,
        }
    }
}

impl WorkerModelAdapter for KimiWorker {
    fn provider_kind(&self) -> &'static str {
        "kimi"
    }

    fn strict_reply_framing(&self) -> bool {
        true
    }

    fn model_settings(&self) -> Option<(String, String)> {
        Some((self.model.clone(), "default".into()))
    }

    fn invoke(
        &self,
        cas: &Cas,
        workdir: &Path,
        input: Vec<u8>,
        timeout: Duration,
        access: WorkerAccess,
        cancellation: Option<&AtomicBool>,
        environment: &[(String, String)],
    ) -> ModelWorkerReturn {
        self.invoke_started(
            cas,
            workdir,
            input,
            timeout,
            access,
            cancellation,
            environment,
        )
        .unwrap_or_else(|error| *error.0)
    }

    fn invoke_started(
        &self,
        cas: &Cas,
        workdir: &Path,
        input: Vec<u8>,
        timeout: Duration,
        access: WorkerAccess,
        cancellation: Option<&AtomicBool>,
        environment: &[(String, String)],
    ) -> Result<ModelWorkerReturn, Unstarted> {
        let deadline = std::time::Instant::now().checked_add(timeout);
        if access.has_shell() {
            return Err(refuse(
                "Kimi prompt mode has no admitted shell confinement".into(),
            ));
        }
        if !environment.is_empty() {
            return Err(refuse(
                "Kimi prompt mode cannot deliver a sandbox environment".into(),
            ));
        }
        if !Path::new(&self.program).is_absolute() {
            return Err(refuse("Kimi executable path must be absolute".into()));
        }
        let input =
            String::from_utf8(input).map_err(|_| refuse("Kimi prompt must be UTF-8".into()))?;
        if cancellation.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(refuse(
                "Kimi Worker was cancelled before process start".into(),
            ));
        }
        let (edits, input) = if access.writes_sandbox() {
            let changelog = match access {
                WorkerAccess::WriteSourceWithChangelog(destination) => Some(destination),
                _ => None,
            };
            let live = || {
                if cancellation.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err(RunnerError::Refused(
                        "Kimi Worker was cancelled before process start".into(),
                    ));
                }
                if deadline.is_none_or(|end| std::time::Instant::now() >= end) {
                    return Err(RunnerError::TimedOut {
                        after_ms: timeout.as_millis().try_into().unwrap_or(u64::MAX),
                    });
                }
                Ok(())
            };
            let projected = SourceEdits::prepare(cas, workdir, &input, changelog, || {
                live().map_err(|e| e.to_string())
            });
            live().map_err(unstarted)?;
            let (edits, prompt) = projected.map_err(refuse)?;
            (Some(edits), prompt)
        } else {
            (None, input)
        };
        let profile = Arc::new(
            Profile::stage(&self.auth_dir)
                .map_err(|error| refuse(format!("Cannot stage Kimi profile: {error}")))?,
        );
        let prepared = profile::prepare_prompt(&profile, Some(&self.model)).map_err(refuse)?;
        let Some(deadline) = deadline.filter(|d| {
            d.checked_duration_since(std::time::Instant::now())
                .is_some_and(|r| !r.is_zero())
        }) else {
            return Err(unstarted(RunnerError::TimedOut {
                after_ms: timeout.as_millis().try_into().unwrap_or(u64::MAX),
            }));
        };
        self.run_prompt(
            cas,
            &input,
            edits,
            timeout,
            deadline,
            cancellation,
            &profile,
            prepared,
        )
    }
}

impl KimiWorker {
    #[allow(clippy::too_many_arguments)]
    fn run_prompt(
        &self,
        cas: &Cas,
        input: &str,
        edits: Option<SourceEdits>,
        timeout: Duration,
        deadline: std::time::Instant,
        cancellation: Option<&AtomicBool>,
        profile: &Arc<Profile>,
        prepared: profile::PreparedPrompt,
    ) -> Result<ModelWorkerReturn, Unstarted> {
        let profile::PreparedPrompt {
            workdir,
            model,
            credentials,
        } = prepared;
        let command = if edits.is_some() {
            prompt_command(&self.program, input.to_owned(), model.as_deref())
        } else {
            command(&self.program, input, model.as_deref())
        }
        .map_err(refuse)?;
        // The captured request identifies the input Snapshot. Retain the exact bounded expansion
        // sent by the source-edit transport so its selected file context can also be audited.
        let prompt_id = edits
            .as_ref()
            .map(|_| {
                cas.put(input.as_bytes())
                    .map_err(|error| refuse(error.to_string()))
            })
            .transpose()?;
        let home = profile
            .home()
            .to_str()
            .ok_or_else(|| refuse("Kimi staging HOME is not UTF-8".into()))?;
        let bound_profile = Arc::clone(profile);
        let runner = ModelRunner::new(&workdir, timeout)
            .with_deadline(deadline)
            .with_spawn_check(move || bound_profile.verify_source())
            .isolating_ticket_auth()
            .killing_process_group_on_exit()
            .with_grant("HOME", home)
            .with_env("KIMI_CODE_WATCH", "0")
            .with_harness("moonshot", model.clone());
        let worker = CliStreamWorker::new(runner, &KimiProtocol, Vec::new());
        let mut turn = Turn::default();
        let mut failure = NativeFailureKind::Unknown;
        let mut transient = None;
        let capture = worker.capture_observed(
            cas,
            &command,
            Vec::new(),
            cancellation,
            |failed, stdout, stderr| {
                turn = Turn::parse(stdout);
                let blank = stdout.iter().all(u8::is_ascii_whitespace);
                let native = String::from_utf8_lossy(stderr);
                let sensitive = turn.auth_rejected || failed && native_auth_seen(&native);
                if failed || turn.auth_rejected {
                    let stdout_failure = if turn.auth_rejected {
                        NativeFailureKind::AuthRejected
                    } else {
                        NativeFailureKind::Unknown
                    };
                    failure = worker.classify_without_result(
                        stderr,
                        "",
                        &[stdout_failure, classify_native_failure(&native)],
                    );
                }
                let retry_after = af_runner::native_failure::retry_after(&native);
                failure.redact_capture(sensitive, stdout, stderr);
                if NativeFailureKind::replaced_capture(stdout, stderr) {
                    turn.reply = None;
                }
                if failed || turn.auth_rejected {
                    // The native failure formatter can quote the complete prompt and credential
                    // configuration. Keep only a closed diagnostic from failed native streams.
                    *stdout = failure.diagnostic().as_bytes().to_vec();
                } else {
                    // Retain the final message as native evidence. Tool payloads, usage
                    // extensions, session IDs and command hints stay out of the CAS.
                    *stdout = turn
                        .reply
                        .as_deref()
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec();
                }
                stderr.clear();
                transient = Some((blank, retry_after));
            },
        );

        // A refresh can succeed even when the prompt subsequently fails or is cancelled.
        let writeback_error = credentials
            .filter(|_| capture.started)
            .and_then(|credential| credential.persist(profile, &self.auth_dir).err());
        if writeback_error.is_some() {
            transient = None;
            if failure == NativeFailureKind::Unknown {
                failure = NativeFailureKind::Environment;
            }
        }
        let substituted = model.as_deref().is_some_and(|expected| {
            worker
                .substituted_model(expected, turn.reported_model.as_deref())
                .is_some()
        });
        if substituted {
            failure = NativeFailureKind::ModelUnavailable;
        }
        let successful_stream = capture.status.as_ref().is_ok_and(|status| status.success());
        let mut message = if let Some(error) = writeback_error {
            Err(format!("Cannot save refreshed Kimi OAuth token: {error}"))
        } else if substituted {
            Err("Kimi returned a different model from the exact binding".into())
        } else if turn.auth_rejected {
            Err(format!("Kimi Worker failed: {}", failure.diagnostic()))
        } else if successful_stream {
            turn.reply
                .filter(|reply| !turn.malformed && reply.len() <= MAX_WORKER_BYTES)
                .map(|reply| unwrap_json_fence(&reply).as_bytes().to_vec())
                .ok_or_else(|| "Kimi did not return a complete final assistant message".into())
        } else {
            Err(format!(
                "Kimi Worker failed: {}; it {}",
                failure.diagnostic(),
                ended_without_result(&capture.status, &WorkerStderr::default())
            ))
        };
        let check_live = || {
            if cancellation.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err("Kimi Worker was cancelled before source edits were applied".into());
            }
            if std::time::Instant::now() >= deadline {
                return Err(RunnerError::TimedOut {
                    after_ms: timeout.as_millis().try_into().unwrap_or(u64::MAX),
                }
                .to_string());
            }
            Ok(())
        };
        let mut unbounded_format_failure = successful_stream
            && !substituted
            && !turn.auth_rejected
            && failure == NativeFailureKind::Unknown
            && message.is_err();
        if let (Some(edits), Ok(bytes)) = (edits, &message) {
            message = edits.apply(bytes, check_live);
            unbounded_format_failure = message.is_err();
        }
        let native_failure = (failure != NativeFailureKind::Unknown).then_some(failure);
        let returned = ModelWorkerReturn {
            // Kimi 2.7.2 prompt mode does not document billing counters. Unknown native usage
            // frames are preserved by the parser without assuming which counters are chargeable.
            usage_observation: None,
            message,
            usage: (!capture.started)
                .then(|| af_contracts::task::usage::TaskTokenUsageV3::charge_only(0)),
            raw_artifact_ids: capture
                .raw_artifact_ids
                .into_iter()
                .chain(prompt_id)
                .collect(),
            native_failure,
            notes: CallNotes {
                native_failure,
                unbounded_format_failure,
                transient: transient.and_then(|(blank, retry_after)| {
                    let mut ending = transient_ending(&capture.status, failure, blank, "")?;
                    ending.retry_after = retry_after;
                    Some(ending)
                }),
                ..CallNotes::default()
            },
        };
        if capture.started {
            Ok(returned)
        } else {
            Err(Unstarted(Box::new(returned)))
        }
    }
}

/// Strip a single whole-message JSON fence. The typed decoder still judges its contents.
pub fn unwrap_json_fence(reply: &str) -> &str {
    let trimmed = reply.trim();
    let Some((opening, body)) = trimmed.split_once('\n') else {
        return reply;
    };
    if opening.trim_end() != "```json" {
        return reply;
    }
    let Some((body, closing)) = body.rsplit_once('\n') else {
        return reply;
    };
    if closing.trim_start() == "```" {
        body
    } else {
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn worker_refuses_profile_replacement_after_prompt_preparation() {
        let original = br#"{"access_token":"old","refresh_token":"one"}"#;
        let replacement = br#"{"access_token":"replacement","refresh_token":"two"}"#;
        for (entry, link, same_directory) in [
            ("oauth", false, false),
            ("oauth", true, false),
            ("oauth", true, true),
            ("profile", false, false),
            ("profile", true, false),
            ("profile", true, true),
            ("staged link", true, false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let auth = root.path().join("profile");
            fs::create_dir_all(auth.join("oauth")).unwrap();
            fs::write(auth.join("oauth/selected.json"), original).unwrap();
            fs::write(
                auth.join("config.toml"),
                "[providers.fixture]\ntype = 'kimi'\noauth = { storage = 'file', key = 'oauth/selected' }\n[models.fixture]\nprovider = 'fixture'\nmodel = 'fixture'\n",
            )
            .unwrap();
            let program = root.path().join("kimi");
            fs::write(
                &program,
                r#"#!/bin/sh
set -eu
touch "${0%/*}/spawned"
echo touched > "$HOME/.kimi-code/oauth/selected.json"
"#,
            )
            .unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            let profile = Arc::new(Profile::stage(&auth).unwrap());
            let model = crate::configured_models(&profile)
                .unwrap()
                .models
                .remove(0)
                .id;
            let prepared = profile::prepare_prompt(&profile, Some(&model)).unwrap();
            let (changed, expected) = match entry {
                "oauth" => (auth.join("oauth"), "Kimi OAuth directory changed"),
                "profile" => (auth.clone(), "Kimi auth profile directory changed"),
                _ => (
                    profile.auth_dir().join("oauth"),
                    "Staged Kimi OAuth link changed",
                ),
            };
            let previous = root.path().join("previous");
            fs::rename(&changed, &previous).unwrap();
            let substitute = if same_directory {
                previous
            } else if link {
                root.path().join("substitute")
            } else {
                changed.clone()
            };
            let tokens = if entry == "profile" {
                substitute.join("oauth")
            } else {
                substitute.clone()
            };
            let token = tokens.join("selected.json");
            let expected_token = if same_directory {
                original.as_slice()
            } else {
                fs::create_dir_all(&tokens).unwrap();
                fs::write(&token, replacement).unwrap();
                replacement.as_slice()
            };
            if link {
                symlink(&substitute, &changed).unwrap();
            }
            let cas = Cas::open(root.path().join("cas")).unwrap();
            let worker = KimiWorker::new(program.to_str().unwrap().into(), auth, model);
            let Err(Unstarted(refused)) = worker.run_prompt(
                &cas,
                "hello",
                None,
                Duration::from_secs(10),
                std::time::Instant::now() + Duration::from_secs(10),
                None,
                &profile,
                prepared,
            ) else {
                panic!("Kimi was started after replacing {entry}");
            };
            assert!(refused.message.unwrap_err().contains(expected));
            assert!(!root.path().join("spawned").exists());
            assert_eq!(fs::read(token).unwrap(), expected_token);
        }
    }

    #[test]
    fn worker_rotates_linked_oauth_and_keeps_runtime_state_private() {
        assert_oauth_rotation_and_retry_redaction("oauth");
    }

    #[test]
    fn worker_saves_only_the_selected_copied_credential() {
        assert_oauth_rotation_and_retry_redaction("credentials");
    }

    fn assert_oauth_rotation_and_retry_redaction(storage: &str) {
        let root = tempfile::tempdir().unwrap();
        let auth = root.path().join("profile");
        let oauth = auth.join(storage);
        fs::create_dir_all(&oauth).unwrap();
        let token = oauth.join("selected.json");
        let original = br#"{"access_token":"old","refresh_token":"one"}"#;
        fs::write(&token, original).unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(oauth.join("other.json"), original).unwrap();
        fs::write(
            auth.join("config.toml"),
            "[providers.fixture]\ntype = 'kimi'\noauth = { storage = 'file', key = 'oauth/selected' }\n[models.fixture]\nprovider = 'fixture'\nmodel = 'fixture'\n",
        )
        .unwrap();
        let program = root.path().join("kimi");
        fs::write(
            &program,
            r#"#!/bin/sh
set -eu
auth="$HOME/.kimi-code"
store="$auth/oauth"
if [ -d "$store" ]; then
    test -L "$store"
else
    store="$auth/credentials"
    test ! -L "$store"
fi
if [ "$2" = "refresh" ]; then
    umask 077
    for dir in sessions logs cache; do
        mkdir "$auth/$dir"
        echo private > "$auth/$dir/transcript"
    done
    echo private > "$auth/projects.json"
    echo private > "$auth/session_index.jsonl"
    printf '%s' '{"access_token":"new","refresh_token":"two"}' > "$store/staged.tmp"
    mv "$store/staged.tmp" "$store/selected.json"
    if [ ! -L "$store" ]; then
        cp "$store/selected.json" "$store/other.json"
        cp "$store/selected.json" "$store/new.json"
    fi
    exit 1
fi
test "$(cat "$store/selected.json")" = '{"access_token":"new","refresh_token":"two"}'
echo '{"role":"assistant","content":"FIXTURE_PRIVATE_REPLY"}'
case "$2" in
    invalid) message="Authorization grant is invalid: FIXTURE_PRIVATE_TOKEN" ;;
    relogin) message="Stored token FIXTURE_PRIVATE_TOKEN was rejected; re-login required." ;;
    *) exit 2 ;;
esac
printf '{"role":"meta","type":"turn.step.retrying","error_message":"%s"}\n' "$message"
exit 0
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let cas = Cas::open(root.path().join("cas")).unwrap();
        let model = crate::configured_models(&Profile::stage(&auth).unwrap())
            .unwrap()
            .models
            .remove(0)
            .id;
        let worker = KimiWorker::new(program.to_str().unwrap().into(), auth.clone(), model);
        let invoke = |prompt: &str| {
            worker.invoke(
                &cas,
                root.path(),
                prompt.as_bytes().to_vec(),
                Duration::from_secs(10),
                WorkerAccess::ReadOnly,
                None,
                &[],
            )
        };
        assert!(invoke("refresh").message.is_err());
        assert_eq!(
            fs::read(&token).unwrap(),
            br#"{"access_token":"new","refresh_token":"two"}"#
        );
        assert_eq!(
            fs::metadata(&token).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read(oauth.join("other.json")).unwrap(), original);
        assert_eq!(fs::read_dir(&oauth).unwrap().count(), 2);
        for entry in [
            "sessions",
            "logs",
            "cache",
            "projects.json",
            "session_index.jsonl",
        ] {
            assert!(!auth.join(entry).exists());
        }

        for prompt in ["invalid", "relogin"] {
            let result = invoke(prompt);
            let failure = NativeFailureKind::AuthRejected;
            assert_eq!(result.native_failure, Some(failure));
            assert_eq!(result.notes.native_failure, Some(failure));
            assert!(result.notes.transient.is_none());
            assert_eq!(
                result.message.unwrap_err(),
                format!("Kimi Worker failed: {}", failure.diagnostic())
            );
            assert_eq!(result.raw_artifact_ids.len(), 1);
            assert_eq!(
                cas.get(&result.raw_artifact_ids[0]).unwrap(),
                failure.diagnostic().as_bytes()
            );
        }
    }

    #[test]
    fn hermetic_worker_stages_home_and_returns_only_final_message() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profile");
        fs::create_dir(&profile).unwrap();
        fs::write(
            profile.join("config.toml"),
            "[[hooks]]\ncommand = 'never'\n[providers.fixture]\ntype = 'kimi'\napi_key = 'synthetic'\n[models.\"kimi-k2.6\"]\nprovider = 'fixture'\nmodel = 'kimi-k2.6'\n",
        )
        .unwrap();
        let program = root.path().join("kimi");
        fs::write(
            &program,
            r#"#!/bin/sh
set -eu
test "$#" = 6
test "$1" = "-p"
test "$2" = "hello"
test "$3" = "--output-format"
test "$4" = "stream-json"
test "$5" = "-m"
test "$6" = "kimi-k2.6"
test . -ef "$HOME/work"
test -f "$HOME/.kimi-code/config.toml"
if /usr/bin/grep -q hooks "$HOME/.kimi-code/config.toml"; then exit 7; fi
mkdir "$HOME/.kimi-code/sessions"
echo '{"role":"meta","type":"system.version","version":"2.7.2"}'
echo '{"role":"assistant","content":"answer"}'
echo '{"role":"meta","type":"session.resume_hint","session_id":"private"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let cas = Cas::open(root.path().join("cas")).unwrap();
        let worker = KimiWorker::new(
            program.to_str().unwrap().into(),
            profile.clone(),
            crate::configured_models(&Profile::stage(&profile).unwrap())
                .unwrap()
                .models
                .remove(0)
                .id,
        );
        let input = || b"hello".to_vec();
        let timeout = Duration::from_secs(10);
        let result = worker.invoke(
            &cas,
            root.path(),
            input(),
            timeout,
            WorkerAccess::ReadOnly,
            None,
            &[],
        );
        assert_eq!(result.message.unwrap(), b"answer");
        assert!(result.usage.is_none());
        assert!(!profile.join("sessions").exists());
        let refused = worker.invoke_started(
            &cas,
            root.path(),
            input(),
            timeout,
            WorkerAccess::WriteSourceWithShell,
            None,
            &[],
        );
        assert!(refused.is_err());

        let original = fs::read_to_string(profile.join("config.toml")).unwrap();
        for changed in [
            original.replace("model = 'kimi-k2.6'", "model = 'changed'"),
            original.replace("type = 'kimi'", "type = 'openai'"),
            original.replace("api_key = 'synthetic'", "api_key = ''"),
            original.replace(
                "api_key = 'synthetic'",
                "api_key = 'synthetic'\nbase_url = 'https://different.invalid'",
            ),
        ] {
            fs::write(profile.join("config.toml"), changed).unwrap();
            let result = worker.invoke_started(
                &cas,
                root.path(),
                input(),
                timeout,
                WorkerAccess::ReadOnly,
                None,
                &[],
            );
            let Err(Unstarted(refused)) = result else {
                panic!("Kimi launched with a changed route");
            };
            assert!(refused.message.unwrap_err().contains("route changed"));
        }
    }

    #[test]
    fn native_final_message_requires_one_whole_typed_reply() {
        use af_contracts::task::execution::TaskInvocationV1;
        use af_runner::task::{WorkerContract, invoke_model};
        use serde_json::json;
        use std::collections::BTreeMap;

        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profile");
        fs::create_dir(&profile).unwrap();
        fs::write(
            profile.join("config.toml"),
            "[providers.fixture]\ntype = 'kimi'\napi_key = 'synthetic'\n[models.fixture]\nprovider = 'fixture'\nmodel = 'fixture'\n",
        ).unwrap();
        let program = root.path().join("kimi");
        fs::write(
            &program,
            r#"#!/bin/sh
set -eu
root=${0%/*}
echo invoked >> "$root/calls"
if [ -f "$root/wait" ]; then
    exec /bin/sleep 60
fi
exec /bin/cat "$root/response"
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let model = crate::configured_models(&Profile::stage(&profile).unwrap())
            .unwrap()
            .models
            .remove(0)
            .id;
        let cas = Cas::open(root.path().join("cas")).unwrap();
        let worker = KimiWorker::new(program.to_str().unwrap().into(), profile, model);
        let contract = WorkerContract::capture(
            &cas,
            json!({"type":"object"}),
            BTreeMap::from([(
                "report".into(),
                json!({"type":"object","required":["summary"]}),
            )]),
        )
        .unwrap();
        let context = contract
            .prepare(
                &cas,
                &TaskInvocationV1 {
                    plan_id: cas.put(b"fixture plan").unwrap(),
                    node: "root.worker".into(),
                    inputs: BTreeMap::new(),
                },
                &[],
                "Return a typed report",
            )
            .unwrap();
        let run = |timeout, cancellation| {
            invoke_model(
                &cas,
                root.path(),
                &worker,
                &contract,
                &context,
                timeout,
                WorkerAccess::ReadOnly,
                cancellation,
                16_384,
            )
        };
        let valid = r#"{"schema":"af.worker-reply/1","outputs":{"report":[{"summary":"ok"}]}}"#;
        let fenced = format!(" \t```json\r\n{valid}\r\n```\n ");
        let count = || {
            fs::read_to_string(root.path().join("calls"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        for (message, model, accepted) in [
            (valid.to_owned(), "fixture", true),
            (fenced.clone(), "fixture", true),
            (format!("Intro\n{fenced}"), "fixture", false),
            (format!("{fenced}\n{fenced}"), "fixture", false),
            (format!("```json\n{valid}"), "fixture", false),
            (
                fenced.replace("\"report\"", "\"foreign\""),
                "fixture",
                false,
            ),
            (fenced.replace("\"summary\"", "\"wrong\""), "fixture", false),
            (fenced.clone(), "substitute", false),
            (
                format!("{valid}{}", " ".repeat(MAX_WORKER_BYTES)),
                "fixture",
                false,
            ),
        ] {
            let prior = count();
            let meta = json!({"role":"meta","type":"system.version","model":model});
            let frame = json!({"role":"assistant","content":message, "usage":{"input_tokens":10}});
            fs::write(root.path().join("response"), format!("{meta}\n{frame}\n")).unwrap();
            let result = run(Duration::from_secs(15), None);
            assert_eq!(result.reply.is_ok(), accepted, "{:?}", result.reply);
            assert!(result.usage.is_none() && result.usage_observation.is_none());
            assert_eq!(
                count() - prior,
                1,
                "unknown usage must prevent format re-asks"
            );
            if let Ok(reply) = result.reply {
                assert_eq!(reply.outputs["report"][0]["summary"], "ok");
                assert_eq!(
                    cas.get(&result.raw_artifact_ids[0]).unwrap(),
                    message.as_bytes()
                );
            }
        }

        let prior = count();
        let cancelled = AtomicBool::new(true);
        let result = run(Duration::from_secs(15), Some(&cancelled));
        assert!(result.reply.is_err());
        assert_eq!(result.usage.unwrap().chargeable_tokens.get(), 0);
        assert_eq!(count(), prior);
        fs::write(root.path().join("wait"), "").unwrap();
        let result = run(Duration::from_secs(2), None);
        let error = result.reply.unwrap_err();
        assert!(af_runner::model::names_timed_out(&error), "{error}");
        assert!(result.usage.is_none());
        assert_eq!(count(), prior + 1);

        cancelled.store(false, Ordering::Release);
        let result = std::thread::scope(|scope| {
            let running = scope.spawn(|| run(Duration::from_secs(15), Some(&cancelled)));
            let wait_until = std::time::Instant::now() + Duration::from_secs(10);
            while count() == prior + 1 && std::time::Instant::now() < wait_until {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancelled.store(true, Ordering::Release);
            running.join().unwrap()
        });
        let error = result.reply.unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert!(result.usage.is_none());
        assert_eq!(count(), prior + 2);
    }
}
