use crate::Profile;
use af_contracts::task::usage::TaskTokenUsageV3;
use af_process::{ExitPolicy, SpawnAdmission, SupervisedError, run_supervised_duplex_checked};
use af_runner::native_failure::NativeFailureKind;
use af_runner::task::{CallNotes, MAX_WORKER_BYTES, ModelWorkerReturn, Unstarted, WorkerAccess};
use af_store::Cas;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(10);
const CANCEL_GRACE: Duration = Duration::from_millis(100);

pub(crate) struct Invocation<'a> {
    pub program: &'a str,
    pub profile: &'a Profile,
    pub model: &'a str,
    pub workdir: &'a Path,
    pub prompt: &'a str,
    pub timeout: Duration,
    pub access: WorkerAccess,
    pub cancellation: Option<&'a AtomicBool>,
    pub environment: &'a [(String, String)],
    pub cas: &'a Cas,
}

pub(crate) fn invoke(call: Invocation<'_>) -> Result<ModelWorkerReturn, Unstarted> {
    let workdir = call
        .workdir
        .canonicalize()
        .ok()
        .filter(|path| path.is_dir() && path.to_str().is_some())
        .ok_or_else(|| unstarted("Kimi ACP workspace is not a canonical UTF-8 directory"))?;
    let home = call
        .profile
        .home()
        .canonicalize()
        .map_err(|_| unstarted("Cannot resolve the staged Kimi HOME"))?;
    let mut command = Command::new(call.program);
    command
        .arg("acp")
        .current_dir(&workdir)
        .env_clear()
        .env("PATH", af_process::sanitized_path())
        .envs(call.environment.iter().map(|(key, value)| (key, value)))
        .env("HOME", &home)
        .env("KIMI_CODE_HOME", home.join(crate::AUTH_DIR))
        .env("KIMI_CODE_WATCH", "0")
        .env_remove("KIMI_CODE_TRUST_WORKSPACE");

    let deadline = Instant::now() + call.timeout;
    if stopped(deadline, call.cancellation).is_some() {
        return Err(unstarted("Kimi ACP stopped before launch"));
    }
    let terminate = AtomicBool::new(false);
    let started = AtomicBool::new(false);
    let interrupted = AtomicBool::new(false);
    let (send, receive) = mpsc::sync_channel(32);
    let output = std::thread::scope(|scope| {
        let (done, finished) = mpsc::channel::<()>();
        let interrupted_flag = &interrupted;
        let terminate_flag = &terminate;
        let cancellation = call.cancellation;
        scope.spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = finished.recv_timeout(POLL) {
                if stopped(deadline, cancellation).is_some() {
                    interrupted_flag.store(true, Ordering::Release);
                    // The writer sends session/cancel when the pipe is writable. The hard
                    // stop also covers an agent that is no longer reading stdin.
                    if finished.recv_timeout(CANCEL_GRACE) == Err(RecvTimeoutError::Timeout) {
                        terminate_flag.store(true, Ordering::Release);
                    }
                    break;
                }
            }
        });
        let output = run_supervised_duplex_checked(
            &mut command,
            SpawnAdmission {
                deadline: deadline + CANCEL_GRACE,
                cancellation: Some(&terminate),
                check: Some(&|| {
                    if stopped(deadline, call.cancellation).is_some() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "Kimi ACP stopped before launch",
                        ));
                    }
                    call.profile.verify_source()
                }),
            },
            ExitPolicy::KillDescendants,
            |stdin| {
                started.store(true, Ordering::Release);
                send_messages(stdin, receive, deadline, call.cancellation, &interrupted)
            },
            |stdout| {
                Session::new(send, stdout, &workdir, &home, call.access)
                    .run(call.model, call.prompt)
            },
        );
        drop(done);
        output
    });
    let turn = match output {
        _ if interrupted.load(Ordering::Acquire) => {
            Err(stopped(deadline, call.cancellation).unwrap_or(FAILED))
        }
        Ok(output) => match output.output {
            Ok(turn) if output.status.success() && output.input.is_ok() => Ok(turn),
            Err(failure) => Err(failure),
            _ => Err(FAILED),
        },
        Err(SupervisedError::Spawn(error)) => {
            return Err(unstarted(&format!("Cannot launch Kimi ACP: {error}")));
        }
        Err(SupervisedError::TimedOut { .. }) => Err(TIMED_OUT),
        Err(_) => Err(stopped(deadline, call.cancellation).unwrap_or(FAILED)),
    };
    let returned = match turn {
        Ok((reply, usage)) => {
            let message = reply.into_bytes();
            let raw_artifact_ids = call.cas.put(&message).into_iter().collect();
            ModelWorkerReturn {
                usage_observation: None,
                message: Ok(message),
                usage,
                raw_artifact_ids,
                native_failure: None,
                notes: CallNotes::default(),
            }
        }
        Err(failure) => {
            let mut returned = failure.returned();
            if started.load(Ordering::Acquire) {
                returned.raw_artifact_ids = call
                    .cas
                    .put(failure.message.as_bytes())
                    .into_iter()
                    .collect();
            }
            returned
        }
    };
    if started.load(Ordering::Acquire) {
        Ok(returned)
    } else {
        Err(Unstarted(Box::new(returned)))
    }
}

fn send_messages(
    stdin: &mut dyn Write,
    receive: Receiver<Value>,
    deadline: Instant,
    cancellation: Option<&AtomicBool>,
    interrupted: &AtomicBool,
) -> io::Result<()> {
    let mut session = None;
    loop {
        if stopped(deadline, cancellation).is_some() {
            interrupted.store(true, Ordering::Release);
            if let Some(session_id) = session {
                return write_message(
                    stdin,
                    &json!({
                        "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session_id}
                    }),
                );
            }
            return Ok(());
        }
        match receive.recv_timeout(POLL) {
            Ok(message) => {
                if message["method"] == "session/set_model" {
                    session = message["params"]["sessionId"].as_str().map(str::to_owned);
                }
                write_message(stdin, &message)?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn write_message(stdin: &mut dyn Write, message: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *stdin, message)?;
    stdin.write_all(b"\n")?;
    stdin.flush()
}

fn stopped(deadline: Instant, cancellation: Option<&AtomicBool>) -> Option<Failure> {
    if cancellation.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        Some(CANCELLED)
    } else if Instant::now() >= deadline {
        Some(TIMED_OUT)
    } else {
        None
    }
}

fn unstarted(message: &str) -> Unstarted {
    Unstarted(Box::new(ModelWorkerReturn::failed(
        af_runner::model::RunnerError::Refused(message.into()),
    )))
}

#[derive(Clone, Copy)]
struct Failure {
    message: &'static str,
    kind: Option<NativeFailureKind>,
}

impl Failure {
    fn returned(self) -> ModelWorkerReturn {
        ModelWorkerReturn {
            usage_observation: None,
            message: Err(self.message.into()),
            usage: None,
            raw_artifact_ids: Vec::new(),
            native_failure: self.kind,
            notes: CallNotes {
                native_failure: self.kind,
                ..CallNotes::default()
            },
        }
    }
}

const FAILED: Failure = Failure {
    message: "Kimi ACP did not complete the Worker turn",
    kind: None,
};
const TIMED_OUT: Failure = Failure {
    message: "Kimi ACP exceeded its deadline",
    kind: None,
};
const CANCELLED: Failure = Failure {
    message: "Kimi ACP was cancelled",
    kind: None,
};
const AUTH_REJECTED: Failure = Failure {
    message: "Kimi ACP authentication required",
    kind: Some(NativeFailureKind::AuthRejected),
};

struct Session<'a> {
    send: SyncSender<Value>,
    stdout: BufReader<&'a mut dyn Read>,
    workdir: &'a Path,
    home: &'a Path,
    access: WorkerAccess,
    id: String,
    reply: String,
    tools: HashMap<String, ToolCall>,
    remaining: usize,
}

impl<'a> Session<'a> {
    fn new(
        send: SyncSender<Value>,
        stdout: &'a mut dyn Read,
        workdir: &'a Path,
        home: &'a Path,
        access: WorkerAccess,
    ) -> Self {
        Self {
            send,
            stdout: BufReader::new(stdout),
            workdir,
            home,
            access,
            id: String::new(),
            reply: String::new(),
            tools: HashMap::new(),
            remaining: af_process::MAX_CAPTURED_STREAM_BYTES,
        }
    }

    fn run(
        mut self,
        model: &str,
        prompt: &str,
    ) -> Result<(String, Option<TaskTokenUsageV3>), Failure> {
        let init = self.request(
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false
                },
                "clientInfo": {"name": "af", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        if init["protocolVersion"] != 1 {
            return Err(FAILED);
        }
        let session = self.request(
            2,
            "session/new",
            json!({"cwd": self.workdir, "mcpServers": []}),
        )?;
        self.id = session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(FAILED)?
            .into();
        self.request(
            3,
            "session/set_model",
            json!({"sessionId": self.id, "modelId": model}),
        )?;
        let result = self.request(
            4,
            "session/prompt",
            json!({
                "sessionId": self.id, "prompt": [{"type": "text", "text": prompt}]
            }),
        )?;
        if result["stopReason"] != "end_turn" || self.reply.trim().is_empty() {
            return Err(FAILED);
        }
        Ok((self.reply, token_usage(&result)))
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value, Failure> {
        self.send
            .try_send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .map_err(|_| FAILED)?;
        let mut line = Vec::new();
        loop {
            line.clear();
            let bound = self.remaining.min(2 * MAX_WORKER_BYTES);
            let read = self
                .stdout
                .by_ref()
                .take((bound + 1) as u64)
                .read_until(b'\n', &mut line)
                .map_err(|_| FAILED)?;
            if read == 0 || read > bound || line.last() != Some(&b'\n') {
                return Err(FAILED);
            }
            self.remaining -= read;
            let frame: Value = serde_json::from_slice(&line).map_err(|_| FAILED)?;
            if frame["jsonrpc"] != "2.0" {
                return Err(FAILED);
            }
            if let Some(method) = frame["method"].as_str() {
                self.reverse_request(method, &frame, id == 4)?;
            } else if frame["id"] == id {
                if let Some(error) = frame.get("error") {
                    let auth_required = error["message"].as_str().is_some_and(|message| {
                        message.eq_ignore_ascii_case("Authentication required")
                    });
                    return Err(if error["code"] == -32000 || auth_required {
                        AUTH_REJECTED
                    } else {
                        FAILED
                    });
                }
                return frame
                    .get("result")
                    .filter(|result| result.is_object())
                    .cloned()
                    .ok_or(FAILED);
            } else {
                return Err(FAILED);
            }
        }
    }

    fn reverse_request(
        &mut self,
        method: &str,
        frame: &Value,
        prompting: bool,
    ) -> Result<(), Failure> {
        let params = &frame["params"];
        let current_session = prompting && params["sessionId"] == self.id;
        let Some(id) = frame.get("id") else {
            if method == "session/update" && current_session {
                self.update(&params["update"])?;
            }
            return Ok(());
        };
        let mut response = json!({"jsonrpc": "2.0", "id": id});
        if method == "session/request_permission" {
            let call = &params["toolCall"];
            let tracked = call["toolCallId"]
                .as_str()
                .and_then(|id| self.tools.get(id));
            let permitted = current_session && self.permits(call, tracked);
            let option = permitted
                .then(|| option_id(&params["options"], "allow_once"))
                .flatten()
                .or_else(|| option_id(&params["options"], "reject_once"));
            response["result"] = json!({"outcome": match option {
                Some(option) => json!({"outcome": "selected", "optionId": option}),
                None => json!({"outcome": "cancelled"}),
            }});
        } else {
            response["error"] = json!({"code": -32601, "message": "Method not found"});
        }
        self.send.try_send(response).map_err(|_| FAILED)
    }

    fn update(&mut self, update: &Value) -> Result<(), Failure> {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                let text = update["content"]["text"].as_str().ok_or(FAILED)?;
                if self.reply.len() + text.len() > MAX_WORKER_BYTES {
                    return Err(FAILED);
                }
                self.reply.push_str(text);
            }
            Some("tool_call" | "tool_call_update") => {
                let id = update["toolCallId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or(FAILED)?;
                if self.tools.len() >= 1024 && !self.tools.contains_key(id) {
                    return Err(FAILED);
                }
                let call = self.tools.entry(id.into()).or_default();
                for (key, value) in [
                    ("kind", &mut call.kind),
                    ("title", &mut call.title),
                    ("locations", &mut call.locations),
                    ("rawInput", &mut call.raw_input),
                ] {
                    if let Some(updated) = update.get(key) {
                        *value = updated.clone();
                    }
                }
                if let Some(text) = update
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|items| items.first())
                    .and_then(|item| item.get("content"))
                    .and_then(|content| content.get("text"))
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    call.content_text = Some(text.to_owned());
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn permits(&self, call: &Value, tracked: Option<&ToolCall>) -> bool {
        let Some(id) = call["toolCallId"].as_str() else {
            return false;
        };
        let kind = call.get("kind").or_else(|| tracked.map(|call| &call.kind));
        let Some(kind) = kind.and_then(Value::as_str) else {
            return false;
        };
        if id.is_empty()
            || tracked
                .and_then(|call| call.kind.as_str())
                .is_some_and(|prior| prior != kind)
        {
            return false;
        }
        let execute = match kind {
            "read" | "search" => false,
            "edit" | "write" | "delete" | "move" if self.access != WorkerAccess::ExecuteChecks => {
                false
            }
            "execute" if self.access.has_shell() => true,
            _ => return false,
        };
        let mut path_count = 0;
        let mut saw_input_object = false;
        for value in call
            .get("locations")
            .into_iter()
            .chain(tracked.map(|call| &call.locations))
        {
            if value.is_null() {
                continue;
            }
            let Some(locations) = value.as_array() else {
                return false;
            };
            for location in locations {
                if !location["path"]
                    .as_str()
                    .is_some_and(|path| self.safe_path(path, false))
                {
                    return false;
                }
                path_count += 1;
            }
        }
        for raw in call
            .get("rawInput")
            .into_iter()
            .chain(tracked.map(|call| &call.raw_input))
        {
            if raw.is_null() {
                continue;
            }
            saw_input_object = true;
            let Some(paths) = self.input_paths(raw, execute) else {
                return false;
            };
            path_count += paths;
        }
        // Kimi 2.7.2 streams tool arguments in `tool_call_update.content[0].content.text`
        // before `session/request_permission` and emits `rawInput`/`locations` only after
        // approval. Parse that streamed JSON object through the same strict path checks.
        if !saw_input_object
            && path_count == 0
            && let Some(text) = tracked.and_then(|call| call.content_text.as_deref())
            && let Ok(parsed) = serde_json::from_str::<Value>(text)
            && parsed.is_object()
        {
            saw_input_object = true;
            let Some(paths) = self.input_paths(&parsed, execute) else {
                return false;
            };
            path_count += paths;
        }
        execute || path_count > 0 || (kind == "search" && saw_input_object)
    }

    fn input_paths(&self, raw: &Value, execute: bool) -> Option<usize> {
        let mut count = 0;
        for (key, value) in raw.as_object()? {
            match key.as_str() {
                "path" | "paths" | "filePath" | "filePaths" | "file_path" | "file_paths"
                | "source" | "destination" | "from" | "to" | "oldPath" | "newPath"
                | "sourcePath" | "destinationPath" | "old_path" | "new_path" | "source_path"
                | "destination_path" | "directory" | "target" | "targets" => {
                    if let Some(paths) = value.as_array() {
                        for path in paths {
                            if !self.safe_path(path.as_str()?, false) {
                                return None;
                            }
                            count += 1;
                        }
                    } else {
                        if !self.safe_path(value.as_str()?, false) {
                            return None;
                        }
                        count += 1;
                    }
                }
                "cwd" | "workdir" | "workingDirectory" | "working_directory" => {
                    if !self.safe_path(value.as_str()?, execute) {
                        return None;
                    }
                    count += 1;
                }
                // Native content, search patterns, execution settings and edit payloads.
                "command" | "description" | "timeout" | "run_in_background" | "content"
                | "old_string" | "new_string" | "replace_all" | "offset" | "limit" | "pattern"
                | "glob" | "type" | "output_mode" | "head_limit" | "multiline" | "-A" | "-B"
                | "-C" | "-i" | "-n" | "include_ignored" | "line_offset" | "column_offset"
                | "n_lines" | "max_chars" | "mode" => {}
                _ => return None,
            }
        }
        Some(count)
    }

    fn safe_path(&self, path: &str, allow_root: bool) -> bool {
        if path.is_empty() || path.starts_with('~') || path.contains(':') {
            return false;
        }
        let path = self.workdir.join(path);
        let forbidden = |path: &Path| {
            path.starts_with(self.home)
                || path.components().any(|part| {
                    matches!(part, Component::ParentDir)
                        || part.as_os_str().eq_ignore_ascii_case(crate::AUTH_DIR)
                })
        };
        if forbidden(&path)
            || !path.starts_with(self.workdir)
            || (!allow_root && path == self.workdir)
        {
            return false;
        }
        // Check each existing component so an indirection cannot leave the workspace
        // and then reenter it. A nonexistent suffix is allowed for new files.
        let Ok(relative) = path.strip_prefix(self.workdir) else {
            return false;
        };
        let mut resolved = self.workdir.to_owned();
        for component in relative.components() {
            resolved.push(component);
            match fs::symlink_metadata(&resolved) {
                Ok(entry) if entry.is_symlink() => {
                    let Ok(target) = resolved.canonicalize() else {
                        return false;
                    };
                    if forbidden(&target) || !target.starts_with(self.workdir) {
                        return false;
                    }
                    resolved = target;
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
                Err(_) => return false,
            }
        }
        allow_root || resolved != self.workdir
    }
}

#[derive(Default)]
struct ToolCall {
    kind: Value,
    title: Value,
    locations: Value,
    raw_input: Value,
    content_text: Option<String>,
}

fn option_id<'a>(options: &'a Value, kind: &str) -> Option<&'a str> {
    let options = options.as_array()?;
    let mut matches = options.iter().filter(|option| option["kind"] == kind);
    let id = matches.next()?["optionId"]
        .as_str()
        .filter(|id| !id.is_empty())?;
    if matches.next().is_some()
        || options
            .iter()
            .filter(|option| option["optionId"] == id)
            .count()
            != 1
    {
        return None;
    }
    Some(id)
}

fn token_usage(result: &Value) -> Option<TaskTokenUsageV3> {
    let usage = &result["usage"];
    let input = usage["inputTokens"].as_u64()?;
    let output = usage["outputTokens"].as_u64()?;
    let total = usage["totalTokens"].as_u64()?;
    if input.checked_add(output)? != total {
        return None;
    }
    Some(TaskTokenUsageV3 {
        input_tokens: Some(u128::from(input).into()),
        output_tokens: Some(u128::from(output).into()),
        chargeable_tokens: u128::from(total).into(),
        ..TaskTokenUsageV3::default()
    })
}

#[cfg(test)]
mod tests;
