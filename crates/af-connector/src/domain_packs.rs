//! Builtin Stage 5E domain pack descriptors, schemas, and deterministic handlers.
//!
//! Covers `@af/calendar@1`, `@af/media@1`, `@af/ledger@1`, `@af/podcast@1`,
//! `@af/release@1`, and the non-SHM JSON-RPC reference extension `@ext/issue_sync_ref@1`.

use std::borrow::Cow;
use std::collections::BTreeMap;

use af_extension::protocol::{EffectClass, RPC_VERSION, ToolDescriptor};
use af_extension::{Error, Operation, schema_digest};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const ISSUE_SYNC_MUTATION: &str = "@ext/issue_sync_ref@1.sync_issue@1";
pub const ISSUE_SYNC_STATUS: &str = "@ext/issue_sync_ref@1.fetch_status@1";
pub const ISSUE_SYNC_RECONCILE: &str = "@ext/issue_sync_ref@1.$/reconcile";
const ISSUE_KEY_LOCATOR_PREFIX: &str = "issue-key:";

/// Canonical Stage 5E package selectors.
pub const PACKAGES: &[&str] = &[
    "@af/calendar@1",
    "@af/media@1",
    "@af/ledger@1",
    "@af/podcast@1",
    "@af/release@1",
    "@ext/issue_sync_ref@1",
];

/// Execution mode for a domain pack operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    Active,
    SuspendWait,
}

/// Remote reconciliation outcome for `reconcilable_mutation` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconciliationState {
    Committed(Value),
    Absent,
    AmbiguousEffect,
}

/// Static specification of a Stage 5E domain pack operation.
#[derive(Debug, Clone)]
pub struct DomainOperationSpec {
    pub package: &'static str,
    pub name: &'static str,
    pub version: u32,
    pub effect_class: EffectClass,
    pub execution_mode: ExecutionMode,
    pub reconcilable: bool,
    pub max_result_bytes: usize,
    pub input_schema: Value,
    pub output_schema: Value,
}

impl DomainOperationSpec {
    /// Canonical operation identifier `<package>.<name>@<version>`.
    pub fn id(&self) -> String {
        format!("{}.{}@{}", self.package, self.name, self.version)
    }

    /// Build a validated `af_extension::Operation` descriptor for host admission.
    pub fn to_operation(&self) -> Result<Operation, Error> {
        let args_schema_digest = schema_digest(&self.input_schema)?;
        let args_schema = self
            .input_schema
            .as_object()
            .cloned()
            .ok_or(Error::InvalidDeclaration)?;
        Operation::new(
            ToolDescriptor {
                name: self.id(),
                args_schema_digest,
                args_schema,
                effect_class: self.effect_class,
                max_result_bytes: self.max_result_bytes,
            },
            &self.output_schema,
        )
    }
}

/// Return all Stage 5E domain pack and reference extension operation specifications.
pub fn catalog() -> Vec<DomainOperationSpec> {
    vec![
        // @af/calendar@1
        spec(
            "@af/calendar@1",
            "propose_slots",
            EffectClass::ReconcilableMutation,
            ExecutionMode::Active,
            true,
            obj(
                &[
                    ("host", str_schema()),
                    ("guest_email", str_schema()),
                    ("duration", int_schema()),
                    ("window_days", int_schema()),
                ],
                &["host", "guest_email", "duration", "window_days"],
            ),
            obj(
                &[("event_id", str_schema()), ("confirmed", bool_schema())],
                &["event_id", "confirmed"],
            ),
        ),
        spec(
            "@af/calendar@1",
            "event_status",
            EffectClass::ReadOnly,
            ExecutionMode::Active,
            false,
            obj(&[("event_id", str_schema())], &["event_id"]),
            obj(&[("state", str_schema())], &["state"]),
        ),
        spec(
            "@af/calendar@1",
            "remind_guest",
            EffectClass::ReconcilableMutation,
            ExecutionMode::Active,
            true,
            obj(&[("event_id", str_schema())], &["event_id"]),
            obj(&[("sent", bool_schema())], &["sent"]),
        ),
        // @af/media@1
        spec(
            "@af/media@1",
            "record",
            EffectClass::ReconcilableMutation,
            ExecutionMode::SuspendWait,
            true,
            obj(
                &[
                    ("event_id", str_schema()),
                    ("episode_slug", str_schema()),
                    ("max_duration", int_schema()),
                ],
                &["event_id", "episode_slug", "max_duration"],
            ),
            obj(
                &[("raw_capture", str_schema()), ("summary", str_schema())],
                &["raw_capture", "summary"],
            ),
        ),
        spec(
            "@af/media@1",
            "mix_and_master",
            EffectClass::CasMutation,
            ExecutionMode::Active,
            false,
            obj(
                &[
                    ("raw_capture", str_schema()),
                    ("notes", str_schema()),
                    ("target_lufs", int_schema()),
                ],
                &["raw_capture", "notes", "target_lufs"],
            ),
            obj(
                &[
                    ("audio_ref", str_schema()),
                    ("audio_digest", str_schema()),
                    ("qc_report", str_schema()),
                ],
                &["audio_ref", "audio_digest", "qc_report"],
            ),
        ),
        spec(
            "@af/media@1",
            "generate_art",
            EffectClass::CasMutation,
            ExecutionMode::Active,
            false,
            obj(
                &[("title", str_schema()), ("episode_slug", str_schema())],
                &["title", "episode_slug"],
            ),
            obj(
                &[("image_ref", str_schema()), ("image_digest", str_schema())],
                &["image_ref", "image_digest"],
            ),
        ),
        // @af/ledger@1
        spec(
            "@af/ledger@1",
            "disburse",
            EffectClass::ReconcilableMutation,
            ExecutionMode::Active,
            true,
            obj(
                &[
                    ("recipient", str_schema()),
                    ("amount_cents", int_schema()),
                    ("memo", str_schema()),
                ],
                &["recipient", "amount_cents", "memo"],
            ),
            obj(&[("tx_id", str_schema())], &["tx_id"]),
        ),
        spec(
            "@af/ledger@1",
            "lookup_tx",
            EffectClass::ReadOnly,
            ExecutionMode::Active,
            false,
            obj(&[("tx_id", str_schema())], &["tx_id"]),
            obj(
                &[("state", str_schema()), ("amount_cents", int_schema())],
                &["state", "amount_cents"],
            ),
        ),
        // @af/podcast@1
        spec(
            "@af/podcast@1",
            "publish",
            EffectClass::ReconcilableMutation,
            ExecutionMode::Active,
            true,
            obj(
                &[
                    ("episode_slug", str_schema()),
                    ("title", str_schema()),
                    ("show_notes", str_schema()),
                    ("audio_ref", str_schema()),
                    ("cover_ref", str_schema()),
                    ("release_at", str_schema()),
                ],
                &[
                    "episode_slug",
                    "title",
                    "show_notes",
                    "audio_ref",
                    "cover_ref",
                    "release_at",
                ],
            ),
            obj(&[("episode_url", str_schema())], &["episode_url"]),
        ),
        spec(
            "@af/podcast@1",
            "script_outline",
            EffectClass::Pure,
            ExecutionMode::Active,
            false,
            obj(
                &[("topic", str_schema()), ("guest_name", str_schema())],
                &["topic", "guest_name"],
            ),
            obj(
                &[
                    ("title", str_schema()),
                    ("show_notes_markdown", str_schema()),
                    ("running_gag", str_schema()),
                    ("cue_sheet", str_schema()),
                ],
                &["title", "show_notes_markdown", "running_gag", "cue_sheet"],
            ),
        ),
        // @af/release@1
        spec(
            "@af/release@1",
            "prepare",
            EffectClass::ReadOnly,
            ExecutionMode::Active,
            false,
            obj(
                &[
                    ("repo", str_schema()),
                    ("version", str_schema()),
                    ("base_sha", str_schema()),
                ],
                &["repo", "version", "base_sha"],
            ),
            obj(
                &[
                    ("release_id", str_schema()),
                    ("tag", str_schema()),
                    ("manifest_digest", str_schema()),
                ],
                &["release_id", "tag", "manifest_digest"],
            ),
        ),
        spec(
            "@af/release@1",
            "verify_artifacts",
            EffectClass::ReadOnly,
            ExecutionMode::Active,
            false,
            obj(
                &[
                    ("release_id", str_schema()),
                    ("manifest_digest", str_schema()),
                ],
                &["release_id", "manifest_digest"],
            ),
            obj(
                &[("verified", bool_schema()), ("checks_digest", str_schema())],
                &["verified", "checks_digest"],
            ),
        ),
        spec(
            "@af/release@1",
            "publish",
            EffectClass::ReconcilableMutation,
            ExecutionMode::Active,
            true,
            obj(
                &[
                    ("repo", str_schema()),
                    ("release_id", str_schema()),
                    ("tag", str_schema()),
                    ("manifest_digest", str_schema()),
                ],
                &["repo", "release_id", "tag", "manifest_digest"],
            ),
            obj(
                &[
                    ("release_url", str_schema()),
                    ("published_at", str_schema()),
                ],
                &["release_url", "published_at"],
            ),
        ),
        spec(
            "@af/release@1",
            "rollback",
            EffectClass::ReconcilableMutation,
            ExecutionMode::Active,
            true,
            obj(
                &[
                    ("repo", str_schema()),
                    ("release_id", str_schema()),
                    ("reason", str_schema()),
                ],
                &["repo", "release_id", "reason"],
            ),
            obj(&[("rolled_back", bool_schema())], &["rolled_back"]),
        ),
        // @ext/issue_sync_ref@1 (non-SHM JSON-RPC reference extension)
        spec(
            "@ext/issue_sync_ref@1",
            "sync_issue",
            EffectClass::ReconcilableMutation,
            ExecutionMode::Active,
            true,
            obj(
                &[
                    ("issue_key", str_schema()),
                    ("title", str_schema()),
                    ("state", str_schema()),
                ],
                &["issue_key", "title", "state"],
            ),
            obj(
                &[
                    ("external_id", str_schema()),
                    ("synced", bool_schema()),
                    ("revision", int_schema()),
                ],
                &["external_id", "synced", "revision"],
            ),
        ),
        spec(
            "@ext/issue_sync_ref@1",
            "fetch_status",
            EffectClass::ReadOnly,
            ExecutionMode::Active,
            false,
            obj(&[("external_id", str_schema())], &["external_id"]),
            obj(
                &[("state", str_schema()), ("revision", int_schema())],
                &["state", "revision"],
            ),
        ),
    ]
}

/// Look up a Stage 5E domain operation specification by full operation ID.
pub fn find_operation(op_id: &str) -> Option<DomainOperationSpec> {
    catalog().into_iter().find(|entry| entry.id() == op_id)
}

/// Deterministic in-memory handler for all Stage 5E domain packs and `@ext/issue_sync_ref@1`.
///
/// Tracks `E_idem` keys for `reconcilable_mutation` operations so repeated or
/// crash-recovered invocations reconcile deterministically without duplicating mutations.
#[derive(Debug, Default)]
pub struct DeterministicDomainPackRuntime {
    committed_effects: BTreeMap<String, CommittedEffect>,
    calendar_events: BTreeMap<String, String>,
    ledger_txs: BTreeMap<String, i64>,
    issue_sync: IssueSyncState,
}

#[derive(Debug)]
struct CommittedEffect {
    result: Value,
}

impl DeterministicDomainPackRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-seed a calendar event status for deterministic monitor polling.
    pub fn set_calendar_event_state(
        &mut self,
        event_id: impl Into<String>,
        state: impl Into<String>,
    ) {
        self.calendar_events.insert(event_id.into(), state.into());
    }

    /// Query the reconciliation state of a previously reserved `E_idem` key.
    pub fn reconcile(&self, op_id: &str, idempotency_key: &str) -> ReconciliationState {
        if op_id == ISSUE_SYNC_MUTATION {
            return self
                .issue_sync
                .effects
                .get(&sha256_hex(idempotency_key))
                .map_or(ReconciliationState::Absent, |effect| {
                    ReconciliationState::Committed(effect.result())
                });
        }
        let key = format!("{op_id}:{idempotency_key}");
        match self.committed_effects.get(&key) {
            Some(effect) => ReconciliationState::Committed(effect.result.clone()),
            None => ReconciliationState::Absent,
        }
    }

    /// Invoke a Stage 5E domain pack operation deterministically.
    pub fn invoke(
        &mut self,
        op_id: &str,
        args: &Value,
        idempotency_key: Option<&str>,
    ) -> Result<Value, Error> {
        let spec = find_operation(op_id).ok_or(Error::OperationUnavailable)?;
        let args_obj = args.as_object().ok_or(Error::InvalidArguments)?;

        if matches!(op_id, ISSUE_SYNC_MUTATION | ISSUE_SYNC_STATUS) {
            return self.issue_sync.invoke(op_id, args, idempotency_key);
        }

        if spec.reconcilable
            && let Some(idem) = idempotency_key
            && let Some(effect) = self.committed_effects.get(&format!("{op_id}:{idem}"))
        {
            return Ok(effect.result.clone());
        }

        let result = match op_id {
            "@af/calendar@1.propose_slots@1" => {
                let host = req_str(args_obj, "host")?;
                let guest_email = req_str(args_obj, "guest_email")?;
                let duration = req_i64(args_obj, "duration")?;
                let window_days = req_i64(args_obj, "window_days")?;
                let event_id = format!(
                    "cal-{}",
                    short_hash(&format!("{host}|{guest_email}|{duration}|{window_days}"))
                );
                self.calendar_events
                    .entry(event_id.clone())
                    .or_insert_with(|| "pending".into());
                json!({ "event_id": event_id, "confirmed": false })
            }
            "@af/calendar@1.event_status@1" => {
                let event_id = req_str(args_obj, "event_id")?;
                let state = self
                    .calendar_events
                    .get(event_id)
                    .cloned()
                    .unwrap_or_else(|| "pending".into());
                json!({ "state": state })
            }
            "@af/calendar@1.remind_guest@1" => {
                let _event_id = req_str(args_obj, "event_id")?;
                json!({ "sent": true })
            }
            "@af/media@1.record@1" => {
                let event_id = req_str(args_obj, "event_id")?;
                let slug = req_str(args_obj, "episode_slug")?;
                let max_duration = req_i64(args_obj, "max_duration")?;
                let digest = sha256_hex(&format!("raw|{event_id}|{slug}|{max_duration}"));
                json!({
                    "raw_capture": format!("artifact:sha256:{digest}@audio/wav:4096"),
                    "summary": format!("Recorded {slug} for {event_id} (max {max_duration}ms)")
                })
            }
            "@af/media@1.mix_and_master@1" => {
                let raw = req_str(args_obj, "raw_capture")?;
                let notes = req_str(args_obj, "notes")?;
                let lufs = req_i64(args_obj, "target_lufs")?;
                let digest = sha256_hex(&format!("master|{raw}|{notes}|{lufs}"));
                json!({
                    "audio_ref": format!("artifact:sha256:{digest}@audio/mpeg:2048"),
                    "audio_digest": format!("sha256:{digest}"),
                    "qc_report": format!("Integrated {lufs}.0 LUFS, true peak -1.1 dBTP")
                })
            }
            "@af/media@1.generate_art@1" => {
                let title = req_str(args_obj, "title")?;
                let slug = req_str(args_obj, "episode_slug")?;
                let digest = sha256_hex(&format!("art|{slug}|{title}"));
                json!({
                    "image_ref": format!("artifact:sha256:{digest}@image/png:1024"),
                    "image_digest": format!("sha256:{digest}")
                })
            }
            "@af/ledger@1.disburse@1" => {
                let recipient = req_str(args_obj, "recipient")?;
                let amount_cents = req_i64(args_obj, "amount_cents")?;
                let memo = req_str(args_obj, "memo")?;
                if amount_cents < 0 {
                    return Err(Error::InvalidArguments);
                }
                let tx_id = format!(
                    "tx-{}",
                    short_hash(&format!("{recipient}|{amount_cents}|{memo}"))
                );
                self.ledger_txs.insert(tx_id.clone(), amount_cents);
                json!({ "tx_id": tx_id })
            }
            "@af/ledger@1.lookup_tx@1" => {
                let tx_id = req_str(args_obj, "tx_id")?;
                match self.ledger_txs.get(tx_id) {
                    Some(&amount_cents) => {
                        json!({ "state": "settled", "amount_cents": amount_cents })
                    }
                    None => json!({ "state": "not_found", "amount_cents": 0 }),
                }
            }
            "@af/podcast@1.publish@1" => {
                let slug = req_str(args_obj, "episode_slug")?;
                let _title = req_str(args_obj, "title")?;
                let _show_notes = req_str(args_obj, "show_notes")?;
                let _audio_ref = req_str(args_obj, "audio_ref")?;
                let _cover_ref = req_str(args_obj, "cover_ref")?;
                let _release_at = req_str(args_obj, "release_at")?;
                json!({ "episode_url": format!("https://podcast.example/episodes/{slug}") })
            }
            "@af/podcast@1.script_outline@1" => {
                let topic = req_str(args_obj, "topic")?;
                let guest_name = req_str(args_obj, "guest_name")?;
                let digest = sha256_hex(&format!("cue|{topic}|{guest_name}"));
                json!({
                    "title": format!("{topic} with {guest_name}"),
                    "show_notes_markdown": format!("# {topic}\nGuest: {guest_name}"),
                    "running_gag": format!("Callback for {guest_name}"),
                    "cue_sheet": format!("artifact:sha256:{digest}@application/json:512")
                })
            }
            "@af/release@1.prepare@1" => {
                let repo = req_str(args_obj, "repo")?;
                let version = req_str(args_obj, "version")?;
                let base_sha = req_str(args_obj, "base_sha")?;
                let digest = sha256_hex(&format!("release|{repo}|{version}|{base_sha}"));
                let release_id = format!("rel-{}", &digest[..12]);
                json!({
                    "release_id": release_id,
                    "tag": format!("v{version}"),
                    "manifest_digest": format!("sha256:{digest}")
                })
            }
            "@af/release@1.verify_artifacts@1" => {
                let release_id = req_str(args_obj, "release_id")?;
                let manifest_digest = req_str(args_obj, "manifest_digest")?;
                let checks = sha256_hex(&format!("checks|{release_id}|{manifest_digest}"));
                json!({
                    "verified": true,
                    "checks_digest": format!("sha256:{checks}")
                })
            }
            "@af/release@1.publish@1" => {
                let repo = req_str(args_obj, "repo")?;
                let _release_id = req_str(args_obj, "release_id")?;
                let tag = req_str(args_obj, "tag")?;
                let _manifest_digest = req_str(args_obj, "manifest_digest")?;
                json!({
                    "release_url": format!("https://github.com/{repo}/releases/tag/{tag}"),
                    "published_at": "2026-12-10T00:00:00Z"
                })
            }
            "@af/release@1.rollback@1" => {
                let _repo = req_str(args_obj, "repo")?;
                let _release_id = req_str(args_obj, "release_id")?;
                let _reason = req_str(args_obj, "reason")?;
                json!({ "rolled_back": true })
            }
            _ => return Err(Error::OperationUnavailable),
        };

        if spec.reconcilable
            && let Some(idem) = idempotency_key
        {
            self.committed_effects.insert(
                format!("{op_id}:{idem}"),
                CommittedEffect {
                    result: result.clone(),
                },
            );
        }
        Ok(result)
    }

    /// Handle a non-SHM JSON-RPC (`afl-ext/rpc@1`) envelope for `@ext/issue_sync_ref@1`.
    pub fn handle_issue_sync_jsonrpc(&mut self, request: &Value) -> Value {
        self.issue_sync.handle_jsonrpc(request)
    }
}

/// Host-provided context for a single confined issue-sync batch.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct IssueSyncState {
    pub records: BTreeMap<String, IssueSyncRecord>,
    pub effects: BTreeMap<String, IssueSyncEffect>,
}

#[doc(hidden)]
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct IssueSyncRecord {
    pub issue_key: String,
    pub state: String,
    pub revision: i64,
}

#[doc(hidden)]
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct IssueSyncEffect {
    pub arguments_digest: String,
    pub external_id: String,
    pub revision: i64,
}

/// A host-only prefix frame carrying records or effects for the admitted batch.
#[doc(hidden)]
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct IssueSyncContext<T> {
    pub issue_sync_context: T,
}

impl IssueSyncEffect {
    fn result(&self) -> Value {
        json!({"external_id": self.external_id, "synced": true, "revision": self.revision})
    }
}

impl IssueSyncState {
    pub fn effect_key(key: &str) -> String {
        sha256_hex(key)
    }

    pub fn external_id(issue_key: &str) -> String {
        format!("ext-{}", short_hash(issue_key))
    }

    pub fn status_result(&self, locator: &str) -> Value {
        let issue_key = locator.strip_prefix(ISSUE_KEY_LOCATOR_PREFIX);
        let external_id = Self::status_external_id(locator);
        match self.records.get(external_id.as_ref()) {
            Some(record) if issue_key.is_none_or(|key| key == record.issue_key) => {
                json!({"state": record.state, "revision": record.revision})
            }
            _ => json!({"state": "unknown", "revision": 0}),
        }
    }

    #[doc(hidden)]
    pub fn status_external_id(locator: &str) -> Cow<'_, str> {
        match locator.strip_prefix(ISSUE_KEY_LOCATOR_PREFIX) {
            Some(issue_key) => Self::external_id(issue_key).into(),
            None => locator.into(),
        }
    }

    fn invoke(
        &mut self,
        method: &str,
        arguments: &Value,
        key: Option<&str>,
    ) -> Result<Value, Error> {
        let args = arguments.as_object().ok_or(Error::InvalidArguments)?;
        if method == ISSUE_SYNC_STATUS {
            let external_id = req_str(args, "external_id")?;
            return Ok(self.status_result(external_id));
        }
        if method != ISSUE_SYNC_MUTATION {
            return Err(Error::OperationUnavailable);
        }

        let key = Self::effect_key(
            key.filter(|key| !key.is_empty())
                .ok_or(Error::InvalidArguments)?,
        );
        let arguments_digest = schema_digest(arguments)?;
        if let Some(effect) = self.effects.get(&key) {
            return if effect.arguments_digest == arguments_digest {
                Ok(effect.result())
            } else {
                Err(Error::InvalidArguments)
            };
        }

        let issue_key = req_str(args, "issue_key")?;
        let external_id = Self::external_id(issue_key);
        let _title = req_str(args, "title")?;
        let state = req_str(args, "state")?;
        let previous = self.records.get(&external_id);
        if previous.is_some_and(|record| record.issue_key != issue_key) {
            return Err(Error::InvalidArguments);
        }
        let previous_revision = previous.map_or(0, |record| record.revision);
        let revision = previous_revision
            .checked_add(1)
            .ok_or(Error::InvalidResult)?;
        self.records.insert(
            external_id.clone(),
            IssueSyncRecord {
                issue_key: issue_key.to_owned(),
                state: state.to_owned(),
                revision,
            },
        );
        let effect = IssueSyncEffect {
            arguments_digest,
            external_id,
            revision,
        };
        let result = effect.result();
        self.effects.insert(key, effect);
        Ok(result)
    }

    /// Handle a non-SHM JSON-RPC (`afl-ext/rpc@1`) envelope for `@ext/issue_sync_ref@1`.
    pub fn handle_jsonrpc(&mut self, request: &Value) -> Value {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let rpc = request.get("jsonrpc").and_then(Value::as_str);
        let protocol = request.get("protocol").and_then(Value::as_str);
        if rpc != Some("2.0") || protocol != Some(RPC_VERSION) {
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32600, "message": "invalid afl-ext/rpc@1 JSON-RPC envelope" }
            });
        }
        let Some(method) = request.get("method").and_then(Value::as_str) else {
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "missing method" }
            });
        };
        if !method.starts_with("@ext/issue_sync_ref@1.") {
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "method outside @ext/issue_sync_ref@1" }
            });
        }
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        if method == ISSUE_SYNC_RECONCILE {
            let result = match (params["idempotency_key"].as_str(), params.get("arguments")) {
                (Some(key), Some(arguments)) if !key.is_empty() && arguments.is_object() => {
                    match self.effects.get(&Self::effect_key(key)) {
                        Some(effect)
                            if schema_digest(arguments).as_ref()
                                == Ok(&effect.arguments_digest) =>
                        {
                            json!({"committed": effect.result()})
                        }
                        Some(_) => json!({"ambiguous": true}),
                        None => json!({"absent": true}),
                    }
                }
                _ => json!({"ambiguous": true}),
            };
            return issue_sync_result(id, result);
        }
        let idem = request.get("idempotency_key").and_then(Value::as_str);
        match self.invoke(method, &params, idem) {
            Ok(result) => issue_sync_result(id, result),
            Err(err) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32602, "message": err.to_string() }
            }),
        }
    }
}

fn issue_sync_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "protocol": RPC_VERSION, "shm": false, "result": result})
}

fn spec(
    package: &'static str,
    name: &'static str,
    effect_class: EffectClass,
    execution_mode: ExecutionMode,
    reconcilable: bool,
    input_schema: Value,
    output_schema: Value,
) -> DomainOperationSpec {
    DomainOperationSpec {
        package,
        name,
        version: 1,
        effect_class,
        execution_mode,
        reconcilable,
        max_result_bytes: 65_536,
        input_schema,
        output_schema,
    }
}

fn obj(props: &[(&str, Value)], required: &[&str]) -> Value {
    let mut map = Map::new();
    for (k, v) in props {
        map.insert((*k).into(), v.clone());
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": map
    })
}

fn str_schema() -> Value {
    json!({ "type": "string" })
}

fn int_schema() -> Value {
    json!({ "type": "integer" })
}

fn bool_schema() -> Value {
    json!({ "type": "boolean" })
}

fn req_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str, Error> {
    map.get(key)
        .and_then(Value::as_str)
        .ok_or(Error::InvalidArguments)
}

fn req_i64(map: &Map<String, Value>, key: &str) -> Result<i64, Error> {
    map.get(key)
        .and_then(Value::as_i64)
        .ok_or(Error::InvalidArguments)
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn short_hash(input: &str) -> String {
    sha256_hex(input)[..12].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_domain_pack_specs_compile_to_valid_extension_operations() {
        let specs = catalog();
        assert_eq!(specs.len(), 16);
        for spec in &specs {
            let op = spec.to_operation().expect("valid operation schema");
            assert_eq!(op.descriptor().name, spec.id());
        }
    }

    #[test]
    fn deterministic_handlers_cover_all_domain_packs_and_reconcile_idempotently() {
        let mut rt = DeterministicDomainPackRuntime::new();

        let cal = rt
            .invoke(
                "@af/calendar@1.propose_slots@1",
                &json!({
                    "host": "principal:alice@podcast.example",
                    "guest_email": "ada@example.org",
                    "duration": 5_400_000,
                    "window_days": 21
                }),
                Some("idem-cal-1"),
            )
            .unwrap();
        let event_id = cal["event_id"].as_str().unwrap().to_owned();
        assert_eq!(
            rt.reconcile("@af/calendar@1.propose_slots@1", "idem-cal-1"),
            ReconciliationState::Committed(cal.clone())
        );

        rt.set_calendar_event_state(&event_id, "confirmed");
        let status = rt
            .invoke(
                "@af/calendar@1.event_status@1",
                &json!({ "event_id": event_id }),
                None,
            )
            .unwrap();
        assert_eq!(status["state"], "confirmed");

        let rec = rt
            .invoke(
                "@af/media@1.record@1",
                &json!({
                    "event_id": event_id,
                    "episode_slug": "ep-042",
                    "max_duration": 10_800_000
                }),
                Some("idem-rec-1"),
            )
            .unwrap();
        let outline = rt
            .invoke(
                "@af/podcast@1.script_outline@1",
                &json!({ "topic": "Durable Agents", "guest_name": "Ada" }),
                None,
            )
            .unwrap();
        let master = rt
            .invoke(
                "@af/media@1.mix_and_master@1",
                &json!({
                    "raw_capture": rec["raw_capture"],
                    "notes": outline["cue_sheet"],
                    "target_lufs": -16
                }),
                None,
            )
            .unwrap();
        let art = rt
            .invoke(
                "@af/media@1.generate_art@1",
                &json!({ "title": outline["title"], "episode_slug": "ep-042" }),
                None,
            )
            .unwrap();

        let tx = rt
            .invoke(
                "@af/ledger@1.disburse@1",
                &json!({
                    "recipient": "ada@example.org",
                    "amount_cents": 25000,
                    "memo": "Episode ep-042"
                }),
                Some("idem-pay-1"),
            )
            .unwrap();
        let lookup = rt
            .invoke(
                "@af/ledger@1.lookup_tx@1",
                &json!({ "tx_id": tx["tx_id"] }),
                None,
            )
            .unwrap();
        assert_eq!(lookup["state"], "settled");
        assert_eq!(lookup["amount_cents"], 25000);

        let pub_ep = rt
            .invoke(
                "@af/podcast@1.publish@1",
                &json!({
                    "episode_slug": "ep-042",
                    "title": outline["title"],
                    "show_notes": outline["show_notes_markdown"],
                    "audio_ref": master["audio_ref"],
                    "cover_ref": art["image_ref"],
                    "release_at": "2026-12-20T12:00:00Z"
                }),
                Some("idem-pub-1"),
            )
            .unwrap();
        assert_eq!(
            pub_ep["episode_url"],
            "https://podcast.example/episodes/ep-042"
        );

        let rel = rt
            .invoke(
                "@af/release@1.prepare@1",
                &json!({
                    "repo": "org/afactory",
                    "version": "0.16.0",
                    "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                }),
                None,
            )
            .unwrap();
        let ver = rt
            .invoke(
                "@af/release@1.verify_artifacts@1",
                &json!({
                    "release_id": rel["release_id"],
                    "manifest_digest": rel["manifest_digest"]
                }),
                None,
            )
            .unwrap();
        assert_eq!(ver["verified"], true);
        let rel_pub = rt
            .invoke(
                "@af/release@1.publish@1",
                &json!({
                    "repo": "org/afactory",
                    "release_id": rel["release_id"],
                    "tag": rel["tag"],
                    "manifest_digest": rel["manifest_digest"]
                }),
                Some("idem-rel-1"),
            )
            .unwrap();
        assert_eq!(
            rel_pub["release_url"],
            "https://github.com/org/afactory/releases/tag/v0.16.0"
        );
    }

    #[test]
    fn issue_sync_ref_jsonrpc_is_non_shm_and_idempotent() {
        let mut rt = DeterministicDomainPackRuntime::new();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "protocol": RPC_VERSION,
            "method": "@ext/issue_sync_ref@1.sync_issue@1",
            "idempotency_key": "sync-1350",
            "params": {
                "issue_key": "AF-1350",
                "title": "Stage 5E domain packs",
                "state": "open"
            }
        });
        let first = rt.handle_issue_sync_jsonrpc(&req);
        assert_eq!(first["shm"], false);
        assert_eq!(first["result"]["synced"], true);
        assert_eq!(first["result"]["revision"], 1);

        // Replay with identical idempotency key reconciles without bumping revision.
        let replay = rt.handle_issue_sync_jsonrpc(&req);
        assert_eq!(replay["result"], first["result"]);

        let fetch = rt.handle_issue_sync_jsonrpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "protocol": RPC_VERSION,
            "method": "@ext/issue_sync_ref@1.fetch_status@1",
            "params": { "external_id": first["result"]["external_id"] }
        }));
        assert_eq!(fetch["result"]["state"], "open");
        assert_eq!(fetch["result"]["revision"], 1);
    }
}
