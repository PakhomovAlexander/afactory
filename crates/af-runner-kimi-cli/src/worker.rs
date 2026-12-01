use crate::{KimiProtocol, Profile, Turn, acp, command, profile, wrap_prompt};
use af_runner::cli::{WorkerStderr, ended_without_result, transient_ending};
use af_runner::model::{CliStreamWorker, ModelRunner, RunnerError};
use af_runner::native_failure::{NativeFailureKind, classify_native_failure, native_auth_seen};
use af_runner::task::{
    CallNotes, MAX_WORKER_BYTES, ModelWorkerReturn, Unstarted, WorkerAccess, WorkerModelAdapter,
    WorkerReply, WorkerRequest, schema_validator,
};
use af_store::Cas;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

fn refuse(reason: String) -> Unstarted {
    Unstarted(Box::new(ModelWorkerReturn::failed(RunnerError::Refused(
        reason,
    ))))
}

/// Kimi Task Worker with isolated prompt mode and permission-gated ACP transport.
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
        if access == WorkerAccess::ReadOnly && !environment.is_empty() {
            return Err(refuse(
                "Kimi prompt mode cannot deliver a sandbox environment".into(),
            ));
        }
        if !Path::new(&self.program).is_absolute() {
            return Err(refuse("Kimi executable path must be absolute".into()));
        }
        let input =
            String::from_utf8(input).map_err(|_| refuse("Kimi prompt must be UTF-8".into()))?;
        let stage = if access == WorkerAccess::ReadOnly {
            Profile::stage
        } else {
            Profile::stage_acp
        };
        let profile = Arc::new(
            stage(&self.auth_dir)
                .map_err(|error| refuse(format!("Cannot stage Kimi profile: {error}")))?,
        );
        let mut returned = if access == WorkerAccess::ReadOnly {
            let prepared = profile::prepare_prompt(&profile, Some(&self.model)).map_err(refuse)?;
            self.run_prompt(cas, &input, timeout, cancellation, &profile, prepared)?
        } else {
            let prompt = wrap_prompt(&input).map_err(refuse)?;
            let model = profile::prepare_acp(&profile, &self.model, access).map_err(refuse)?;
            acp::invoke(acp::Invocation {
                program: &self.program,
                profile: &profile,
                model: &model,
                workdir,
                prompt: &prompt,
                timeout,
                access,
                cancellation,
                environment,
                cas,
            })?
        };
        if let Ok(reply) = &mut returned.message
            && let Some(extracted) = extract_typed_reply(&input, reply)
        {
            *reply = extracted.to_vec();
        }
        Ok(returned)
    }
}

impl KimiWorker {
    fn run_prompt(
        &self,
        cas: &Cas,
        input: &str,
        timeout: Duration,
        cancellation: Option<&AtomicBool>,
        profile: &Arc<Profile>,
        prepared: profile::PreparedPrompt,
    ) -> Result<ModelWorkerReturn, Unstarted> {
        let profile::PreparedPrompt {
            workdir,
            model,
            credentials,
        } = prepared;
        let command = command(&self.program, input, model.as_deref()).map_err(refuse)?;
        let home = profile
            .home()
            .to_str()
            .ok_or_else(|| refuse("Kimi staging HOME is not UTF-8".into()))?;
        let bound_profile = Arc::clone(profile);
        let runner = ModelRunner::new(&workdir, timeout)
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
        let message = if let Some(error) = writeback_error {
            Err(format!("Cannot save refreshed Kimi OAuth token: {error}"))
        } else if substituted {
            Err("Kimi returned a different model from the exact binding".into())
        } else if turn.auth_rejected {
            Err(format!("Kimi Worker failed: {}", failure.diagnostic()))
        } else if capture.status.as_ref().is_ok_and(|status| status.success()) {
            turn.reply
                .filter(|reply| !turn.malformed && reply.len() <= MAX_WORKER_BYTES)
                .map(String::into_bytes)
                .ok_or_else(|| "Kimi did not return a complete final assistant message".into())
        } else {
            Err(format!(
                "Kimi Worker failed: {}; it {}",
                failure.diagnostic(),
                ended_without_result(&capture.status, &WorkerStderr::default())
            ))
        };
        let native_failure = (failure != NativeFailureKind::Unknown).then_some(failure);
        let returned = ModelWorkerReturn {
            // Kimi 2.7.2 prompt mode does not document billing counters. Unknown native usage
            // frames are preserved by the parser without assuming which counters are chargeable.
            usage_observation: None,
            message,
            usage: None,
            raw_artifact_ids: capture.raw_artifact_ids,
            native_failure,
            notes: CallNotes {
                native_failure,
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

/// Unwrap only a single complete reply, and leave its original JSON bytes for kernel admission.
fn extract_typed_reply<'a>(input: &str, reply: &'a [u8]) -> Option<&'a [u8]> {
    let text = std::str::from_utf8(reply).ok()?.trim();
    if text.starts_with('{') {
        return None;
    }
    let candidate = if let Some(fenced) = text.strip_prefix("```") {
        let (language, rest) = fenced.split_once('\n')?;
        if !matches!(language.trim_end(), "" | "json") {
            return None;
        }
        let (body, closing) = rest.rsplit_once('\n')?;
        if closing.trim() != "```" {
            return None;
        }
        body.trim()
    } else {
        let (prefix, _) = text.split_once('{')?;
        if prefix.len() > 512 || prefix.contains(['`', '}', '[', ']']) {
            return None;
        }
        &text[prefix.len()..]
    };
    let request: WorkerRequest = serde_json::from_str(input).ok()?;
    if request.schema != "af.worker-request/1" {
        return None;
    }
    let reply: WorkerReply = serde_json::from_str(candidate).ok()?;
    if reply.schema != "af.worker-reply/1" {
        return None;
    }
    for (port, items) in reply.outputs {
        if items.len() > 1024 {
            return None;
        }
        let validator = schema_validator(request.output_schemas.get(&port)?).ok()?;
        if items.iter().any(|item| !validator.is_valid(item)) {
            return None;
        }
    }
    Some(candidate.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn typed_reply_unwraps_one_valid_envelope() {
        let request = WorkerRequest::new(
            "Report.",
            Default::default(),
            Vec::new(),
            [("report".into(), serde_json::json!({"type": "string"}))].into(),
        );
        let request = String::from_utf8(request.rendered().unwrap()).unwrap();
        let reply = r#"{"schema":"af.worker-reply/1","outputs":{"report":["value"]}}"#;
        for wrapped in [
            format!("```json\n{reply}\n```"),
            format!(" ```\r\n{reply}\r\n``` \n"),
            format!("Here is the report.\n{reply}"),
        ] {
            assert_eq!(
                extract_typed_reply(&request, wrapped.as_bytes()),
                Some(reply.as_bytes())
            );
            assert!(extract_typed_reply("legacy", wrapped.as_bytes()).is_none());
        }
        for invalid in [
            reply.to_owned(),
            format!("```json\n{reply}\n```\nExtra text"),
            format!("Here are two objects.\n{reply}\n{reply}"),
            format!("Here is the report.\n{}", reply.replace("report", "other")),
            format!("```json\n{}\n```", reply.replace("\"value\"", "42")),
            format!("```json\n{reply}"),
        ] {
            assert!(
                extract_typed_reply(&request, invalid.as_bytes()).is_none(),
                "{invalid}"
            );
        }
    }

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
                Duration::from_secs(10),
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
}
