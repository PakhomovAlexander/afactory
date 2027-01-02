use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    Control, Error, Journal, Reducer, Result, SharedStore, State, Step, array, execution, string,
};
use crate::approval::{self, Bindable, Consumer, DecisionSpec, Quorum, STRUCTURAL_DECISION_OP};
use crate::storage::{DecisionKey, DecisionStatus, FrameKey, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PreflightDecideOutcome {
    Pending,
    Unsatisfiable,
}

impl Reducer<'_> {
    /// Side-effect-free preflight of an uncheckpointed structural `decide` step
    /// (`consumer_binding.is_null()`), evaluating and validating every operand
    /// matching `structural_decision` without mutating `Store` or querying
    /// `Host::clock`/`Host::decision`.
    pub(super) fn preflight_structural_decision(
        &self,
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        has_unbound_step: bool,
    ) -> Result<PreflightDecideOutcome> {
        let path = step.path;
        let args = step.operands;
        let frame = state.frame(path)?;
        let step_name = path
            .rsplit('/')
            .next()
            .ok_or(Error::Invalid("decision step"))?;
        let duration = args["expires_ms"]
            .as_i64()
            .ok_or(Error::Invalid("decision expiry"))?;
        let mut bindings = Vec::new();
        for binding in array(&args["bind"])? {
            let value = match self.eval(&binding["expression"], state) {
                Ok(value) => value,
                Err(Error::Reference(_)) if has_unbound_step => {
                    return Ok(PreflightDecideOutcome::Pending);
                }
                Err(err) => return Err(err),
            };
            bindings.push(encode(&binding["type"], &value)?);
        }
        let allow_self_approval = if let Some(exec) = journal.execution {
            exec.host
                .trust()
                .workflow(&exec.run.workflow, &exec.run.repository)
                .is_ok_and(|policy| policy.allow_self_approval)
        } else if let Some(admission) = journal.admission {
            let run = journal.store.with(|store| {
                approval::read_run(store, journal.run_id, admission.trust).map_err(Error::from)
            });
            run.ok()
                .and_then(|run| {
                    admission
                        .trust
                        .workflow(&run.workflow, &run.repository)
                        .ok()
                })
                .is_some_and(|policy| policy.allow_self_approval)
        } else {
            false
        };
        let mut exclusions = BTreeSet::new();
        for (idx, excluded) in array(&args["authority"]["exclude"])?.iter().enumerate() {
            if idx == 0
                && allow_self_approval
                && excluded["expression"]["ref"].as_str() == Some("run.started_by")
            {
                continue;
            }
            let values = match self.eval(&excluded["expression"], state) {
                Ok(values) => values,
                Err(Error::Reference(_)) if has_unbound_step => {
                    return Ok(PreflightDecideOutcome::Pending);
                }
                Err(err) => return Err(err),
            };
            if let Some(values) = values.as_array() {
                exclusions.extend(
                    values
                        .iter()
                        .map(|value| string(value).map(str::to_owned))
                        .collect::<Result<Vec<_>>>()?,
                );
            } else {
                exclusions.insert(string(&values)?.into());
            }
        }
        let mut prompt = Vec::with_capacity(2);
        for key in ["prompt", "payload_digest"] {
            if args[key].is_null() {
                prompt.push(Value::Null);
            } else {
                match self.eval(&args[key]["expression"], state) {
                    Ok(value) => prompt.push(value),
                    Err(Error::Reference(_)) if has_unbound_step => {
                        return Ok(PreflightDecideOutcome::Pending);
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        let prompt_digest = format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(serde_json::to_vec(&prompt)?))
        );
        let authority = &args["authority"];
        let choices: BTreeSet<String> = serde_json::from_value(args["choice"].clone())?;
        let authorized_choices: BTreeSet<String> =
            serde_json::from_value(args["authorized_choices"].clone())?;
        let spec = DecisionSpec {
            run_id: journal.run_id.into(),
            frame: frame.clone(),
            step_id: step_name.into(),
            expires_at_ms: 0,
            choices,
            authorized_choices,
            quorum: Quorum {
                group: string(&authority["quorum"]["group"])?.into(),
                k: authority["quorum"]["k"]
                    .as_i64()
                    .ok_or(Error::Invalid("decision quorum"))?,
            },
            require_groups: serde_json::from_value(authority["require_groups"].clone())?,
            all_of_groups: serde_json::from_value(authority["all_of_groups"].clone())?,
            exclude_principals: exclusions,
            prompt_digest,
            consumer: Consumer {
                frame,
                op_id: STRUCTURAL_DECISION_OP.into(),
                args: BTreeMap::from([("bindings".into(), Bindable::List(bindings))]),
                git: None,
                memory_snapshots: Vec::new(),
            },
        };
        if spec.authorized_choices.is_empty() || !spec.authorized_choices.is_subset(&spec.choices) {
            return Err(approval::Error::Invalid("explicit authorized_choices").into());
        }
        if let Some(exec) = journal.execution {
            let trust = exec.host.trust();
            let _ = trust.workflow(&exec.run.workflow, &exec.run.repository)?;
            let _ = spec.consumer.binding(&exec.run)?;
            let existing = journal.store.with(|store| {
                store
                    .current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)
                    .map_err(Error::from)
            })?;
            if let Some(key) = existing {
                let _ = journal
                    .store
                    .with(|store| approval::inspect(store, &key).map_err(Error::from))?;
            } else {
                if duration <= 0 {
                    return Err(approval::Error::Expired.into());
                }
                let revoked = exec.host.revoked()?;
                let admission = approval::Admission {
                    trust,
                    revoked: &revoked,
                    now_ms: 0,
                };
                match approval::check_spec_quorum(&spec, &exec.run, &admission) {
                    Ok(()) => {}
                    Err(approval::Error::Unsatisfiable) => {
                        return Ok(PreflightDecideOutcome::Unsatisfiable);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        } else if let Some(admission) = journal.admission {
            let run = journal.store.with(|store| {
                approval::read_run(store, journal.run_id, admission.trust).map_err(Error::from)
            })?;
            let _ = admission.trust.workflow(&run.workflow, &run.repository)?;
            let _ = spec.consumer.binding(&run)?;
            let existing = journal.store.with(|store| {
                store
                    .current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)
                    .map_err(Error::from)
            })?;
            if let Some(key) = existing {
                let _ = journal
                    .store
                    .with(|store| approval::inspect(store, &key).map_err(Error::from))?;
            } else {
                if duration <= 0 {
                    return Err(approval::Error::Expired.into());
                }
                match approval::check_spec_quorum(&spec, &run, admission) {
                    Ok(()) => {}
                    Err(approval::Error::Unsatisfiable) => {
                        return Ok(PreflightDecideOutcome::Unsatisfiable);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
        Ok(PreflightDecideOutcome::Pending)
    }

    pub(super) fn structural_decision(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let path = step.path;
        let args = step.operands;
        let Some(entry) = journal.as_ref() else {
            return Err(Error::DecisionRequired(path.into()));
        };
        let frame = state.frame(path)?;
        let step = path
            .rsplit('/')
            .next()
            .ok_or(Error::Invalid("decision step"))?;
        let duration = args["expires_ms"]
            .as_i64()
            .ok_or(Error::Invalid("decision expiry"))?;
        let mut bindings = Vec::new();
        for binding in array(&args["bind"])? {
            bindings.push(encode(
                &binding["type"],
                &self.eval(&binding["expression"], state)?,
            )?);
        }
        let allow_self_approval = if let Some(exec) = entry.execution {
            exec.host
                .trust()
                .workflow(&exec.run.workflow, &exec.run.repository)
                .is_ok_and(|policy| policy.allow_self_approval)
        } else if let Some(admission) = entry.admission {
            let run = entry.store.with(|store| {
                approval::read_run(store, entry.run_id, admission.trust).map_err(Error::from)
            });
            run.ok()
                .and_then(|run| {
                    admission
                        .trust
                        .workflow(&run.workflow, &run.repository)
                        .ok()
                })
                .is_some_and(|policy| policy.allow_self_approval)
        } else {
            false
        };
        let mut exclusions = BTreeSet::new();
        for (idx, excluded) in array(&args["authority"]["exclude"])?.iter().enumerate() {
            // The compiler always prepends implicit `run.started_by` at index 0.
            // When signed workflow trust explicitly enables `allow_self_approval`,
            // defer starter/requester exclusion to `approval::decision_authority`
            // (which enforces `sole_operator`) while preserving any explicit author
            // exclusions at index >= 1.
            if idx == 0
                && allow_self_approval
                && excluded["expression"]["ref"].as_str() == Some("run.started_by")
            {
                continue;
            }
            let values = self.eval(&excluded["expression"], state)?;
            if let Some(values) = values.as_array() {
                exclusions.extend(
                    values
                        .iter()
                        .map(|value| string(value).map(str::to_owned))
                        .collect::<Result<Vec<_>>>()?,
                );
            } else {
                exclusions.insert(string(&values)?.into());
            }
        }
        let prompt = ["prompt", "payload_digest"]
            .map(|key| {
                if args[key].is_null() {
                    Ok(Value::Null)
                } else {
                    self.eval(&args[key]["expression"], state)
                }
            })
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        let prompt_digest = format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(serde_json::to_vec(&prompt)?))
        );
        let authority = &args["authority"];
        let spec = DecisionSpec {
            run_id: entry.run_id.into(),
            frame: frame.clone(),
            step_id: step.into(),
            expires_at_ms: 0,
            choices: serde_json::from_value(args["choice"].clone())?,
            authorized_choices: serde_json::from_value(args["authorized_choices"].clone())?,
            quorum: Quorum {
                group: string(&authority["quorum"]["group"])?.into(),
                k: authority["quorum"]["k"]
                    .as_i64()
                    .ok_or(Error::Invalid("decision quorum"))?,
            },
            require_groups: serde_json::from_value(authority["require_groups"].clone())?,
            all_of_groups: serde_json::from_value(authority["all_of_groups"].clone())?,
            exclude_principals: exclusions,
            prompt_digest,
            consumer: Consumer {
                frame,
                op_id: STRUCTURAL_DECISION_OP.into(),
                args: BTreeMap::from([("bindings".into(), Bindable::List(bindings))]),
                git: None,
                memory_snapshots: Vec::new(),
            },
        };
        let Some(prepared) = self.request_decision(ops, &spec, duration, journal, |_, _| None)?
        else {
            return Ok(unsatisfiable());
        };
        let Journal {
            store,
            admission,
            execution,
            ..
        } = journal.as_mut().expect("decision journal");
        if let Some(exec) = execution {
            return settle_with_execution(store, prepared, exec);
        }
        let admission = admission.ok_or_else(|| Error::DecisionRequired(path.into()))?;
        store.with(|store| settle(store, prepared, admission, None))
    }

    pub(super) fn request_decision(
        &self,
        ops: &[Step<'_>],
        spec: &DecisionSpec,
        duration: i64,
        journal: &mut Option<Journal<'_, '_, '_>>,
        prepare_publication: impl Fn(&mut Store, bool) -> Option<Result<approval::PreparedDecision>>,
    ) -> Result<Option<approval::PreparedDecision>> {
        let prepare = |entry: &mut Journal<'_, '_, '_>, record| {
            entry.store.with(|store| {
                if let Some(result) = prepare_publication(store, record) {
                    return result;
                }
                let prepare = |store: &mut Store, admission: &approval::Admission<'_>| {
                    Ok(approval::prepare_relative(
                        store,
                        spec.clone(),
                        admission,
                        admission.now_ms,
                        duration,
                        record,
                    )?)
                };
                if let Some(exec) = &entry.execution {
                    return exec
                        .with_admission(store, |store, admission, _| prepare(store, admission));
                }
                let admission = entry
                    .admission
                    .ok_or_else(|| Error::DecisionRequired(spec.step_id.clone()))?;
                prepare(store, admission)
            })
        };

        let entry = journal.as_mut().expect("decision journal");
        let prepared = if entry.decision_hooks.is_empty() {
            prepare(entry, true)
        } else {
            // Validate the exact subject and quorum before running hooks. Delay
            // writing the pending record so status cannot expose a partial request.
            let stopped = match prepare(entry, false) {
                Ok(_) => None,
                Err(
                    error @ Error::Approval(
                        approval::Error::PendingExpiry(..) | approval::Error::Unsatisfiable,
                    ),
                ) => Some(error),
                Err(error) => return Err(error),
            };
            for (path, captured) in entry.decision_hooks.clone() {
                let hook_frame = captured.frame(&path)?;
                let hook_path = hook_frame
                    .as_str()
                    .strip_prefix("fk1:")
                    .expect("validated frame key");
                let key = FrameKey::new(format!("{}/$hook/{hook_path}", spec.frame.as_str()))?;
                let entry = journal.as_mut().expect("decision journal");
                let run_id = entry.run_id;
                let saved = entry.store.with(|store| store.checkpoint(run_id, &key))?;
                if stopped.is_some() {
                    if let Some(bytes) = saved {
                        entry.restore_registrations(&bytes)?;
                    }
                    continue;
                }
                let start = entry.registration_counts();
                self.decision_hook(ops, &path, captured, &spec.frame, &spec.step_id, journal)?;
                let entry = journal.as_mut().expect("decision journal");
                if saved.is_none()
                    && let Some(bytes) = entry.checkpoint_registrations(start)?
                {
                    let run_id = entry.run_id;
                    entry
                        .store
                        .with(|store| store.record_checkpoint(run_id, &key, &bytes))?;
                }
            }
            if let Some(error) = stopped {
                Err(error)
            } else {
                // The hooks have already registered their teardown work.
                prepare(journal.as_mut().expect("decision journal"), true)
            }
        };
        match prepared {
            Ok(prepared) => Ok(Some(prepared)),
            Err(Error::Approval(approval::Error::Unsatisfiable)) => Ok(None),
            Err(error) => Err(error),
        }
    }
    pub(super) fn decision_hook(
        &self,
        ops: &[Step<'_>],
        path: &str,
        mut captured: State,
        frame: &crate::storage::FrameKey,
        step_id: &str,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<()> {
        if !self.hook_matches(ops, path, &captured, step_id)? {
            return Ok(());
        }
        captured.decision_hook = Some((path.into(), frame.clone()));
        if !matches!(
            self.block(ops, path, &mut captured, journal)?,
            Control::Next
        ) {
            return Err(Error::Invalid("decision hook exit"));
        }
        Ok(())
    }

    pub(super) fn hook_matches(
        &self,
        ops: &[Step<'_>],
        path: &str,
        captured: &State,
        step_id: &str,
    ) -> Result<bool> {
        let hook = ops
            .iter()
            .find(|op| op.path == path)
            .ok_or(Error::Invalid("registered hook"))?;
        let args = hook.operands;
        Ok(args["target"]
            .as_str()
            .is_none_or(|target| target == step_id)
            && (args["filter"].is_null() || self.eval(&args["filter"], captured)? == true))
    }
}

pub(super) fn unsatisfiable() -> Control {
    Control::Escalated("decide_unsatisfiable_escalated".into())
}

pub(super) fn bound_key(
    run_id: &str,
    path: &str,
    state: &State,
    value: &Value,
) -> Result<DecisionKey> {
    Ok(DecisionKey {
        run_id: run_id.into(),
        frame: state.frame(path)?,
        step_id: path
            .rsplit('/')
            .next()
            .ok_or(Error::Invalid("decision step"))?
            .into(),
        nonce: string(&value["$nonce"])?.into(),
    })
}

fn settle_with_execution(
    store: &SharedStore<'_>,
    prepared: approval::PreparedDecision,
    exec: &execution::Execution<'_>,
) -> Result<Control> {
    let key = prepared.key()?;
    let pending = store.with(|store| {
        exec.with_admission(store, |store, _, _| {
            Ok(approval::inspect(store, &key)?.1 == DecisionStatus::Pending)
        })
    })?;
    let response = if pending {
        exec.host.decision(&prepared)?
    } else {
        None
    };
    store.with(|store| {
        exec.with_admission(store, |store, admission, _| {
            settle(store, prepared, admission, response)
        })
    })
}

fn settle(
    store: &mut Store,
    prepared: approval::PreparedDecision,
    admission: &approval::Admission<'_>,
    response: Option<execution::DecisionResponse>,
) -> Result<Control> {
    let key = prepared.key()?;
    match approval::inspect(store, &key)?.1 {
        DecisionStatus::Denied => return Ok(Control::Cancelled(approval::DECLINED.into())),
        DecisionStatus::Pending => {
            prepared
                .check_pending_expiry(&DecisionStatus::Pending, admission.now_ms)
                .map_err(|error| error.at_decision(&key, admission.now_ms))?;
            if let Some(response) = response
                && approval::apply_structural_decision(
                    store,
                    &key,
                    &response.choice,
                    &response.receipt,
                    admission,
                )? == approval::Outcome::Denied
            {
                return Ok(Control::Cancelled(approval::DECLINED.into()));
            }
        }
        DecisionStatus::Consumed { .. } | DecisionStatus::Revoked => {}
    }
    if let Some(choice) = approval::structural_choice(store, &key, admission)? {
        return Ok(Control::Bind(json!({"choice": choice})));
    }
    Err(Error::Waiting(key))
}

pub(super) fn encode(ty: &Value, value: &Value) -> Result<Bindable> {
    let member = &ty["value"];
    match string(&ty["kind"])? {
        "scalar" => Ok(match string(member)? {
            "Int" => Bindable::Int(value.as_i64().ok_or(Error::Invalid("decision integer"))?),
            "Bool" => Bindable::Bool(value.as_bool().ok_or(Error::Invalid("decision boolean"))?),
            "Principal" => Bindable::Principal(string(value)?.into()),
            "Digest" => Bindable::Digest(string(value)?.into()),
            "@af/git@1.Sha" => Bindable::Digest(
                afl_ir::canonical_git_sha(string(value)?)
                    .ok_or(Error::Invalid("decision git SHA"))?,
            ),
            "ArtifactRef" | "@af/git@1.RepoTree" | "@std/fs@1.DirRef" => {
                Bindable::ArtifactRef(string(value)?.into())
            }
            "Uri" => Bindable::Uri(string(value)?.into()),
            "Text" | "@af/git@1.RepoSlug" | "@af/git@1.Branch" => {
                Bindable::Text(string(value)?.into())
            }
            "Bytes"
            | "Size"
            | "Identifier"
            | "Duration"
            | "Timestamp"
            | "@std/types@1.Url"
            | "@std/types@1.Email"
            | "@std/types@1.Slug"
            | "@std/types@1.DateIso" => {
                return super::effects::bindable(ty, value);
            }
            _ => return Err(Error::Invalid("unsupported decision binding type")),
        }),
        "union" => {
            let (arm, inner) = afl_ir::runtime::tagged_member(value, array(member)?)
                .ok_or(Error::Invalid("decision union binding"))?;
            encode(arm, inner)
        }
        "list" => Ok(Bindable::List(
            array(value)?
                .iter()
                .map(|value| encode(member, value))
                .collect::<Result<_>>()?,
        )),
        "optional" => Ok(Bindable::Optional(
            value
                .get("some")
                .map(|value| encode(member, value).map(Box::new))
                .transpose()?,
        )),
        "tuple" => {
            let types = array(member)?;
            let values = array(value)?;
            if types.len() != values.len() {
                return Err(Error::Invalid("decision tuple"));
            }
            Ok(Bindable::List(
                types
                    .iter()
                    .zip(values)
                    .map(|(ty, item)| encode(ty, item))
                    .collect::<Result<_>>()?,
            ))
        }
        kind @ ("record" | "schema") => {
            let fields = if kind == "schema" { &member[1] } else { member };
            let fields = fields
                .as_object()
                .ok_or(Error::Invalid("compiled record"))?;
            let obj = value.as_object().ok_or(Error::Invalid("decision record"))?;
            if obj.len() != fields.len() || !fields.keys().all(|key| obj.contains_key(key)) {
                return Err(Error::Invalid("decision record"));
            }
            Ok(Bindable::Record(
                fields
                    .iter()
                    .map(|(name, ty)| Ok((name.clone(), encode(ty, &obj[name])?)))
                    .collect::<Result<_>>()?,
            ))
        }
        _ => Err(Error::Invalid("unsupported decision binding type")),
    }
}

#[cfg(test)]
#[test]
fn selected_git_sha_and_text_sign_with_disjoint_wrappers() {
    let sha = json!({"kind": "scalar", "value": "@af/git@1.Sha"});
    let text = json!({"kind": "scalar", "value": "Text"});
    let union = json!({"kind": "union", "value": [sha, text]});
    let list_union = json!({
        "kind": "union",
        "value": [
            {"kind": "list", "value": sha},
            {"kind": "list", "value": text},
        ]
    });
    let rec_union = json!({
        "kind": "union",
        "value": [
            {"kind": "record", "value": {"commit": sha}},
            {"kind": "record", "value": {"commit": text}},
        ]
    });
    let prefixed = json!("sha1:0123456789abcdef0123456789abcdef01234567");
    let raw_hex = json!("0123456789abcdef0123456789abcdef01234567");

    for value in [&prefixed, &raw_hex] {
        // Direct union: git.Sha | Text
        let sha_tagged = afl_ir::binding::tagged(&sha, value.clone());
        let text_tagged = afl_ir::binding::tagged(&text, value.clone());
        let engine_sha = encode(&union, &sha_tagged)
            .unwrap()
            .signing_bytes()
            .unwrap();
        let engine_text = encode(&union, &text_tagged)
            .unwrap()
            .signing_bytes()
            .unwrap();
        let shared_sha = afl_ir::binding::encode_v3(&union, &sha_tagged).unwrap();
        let shared_text = afl_ir::binding::encode_v3(&union, &text_tagged).unwrap();
        assert_eq!(
            afl_ir::binding::canonical(&shared_sha).unwrap().as_bytes(),
            engine_sha.as_slice()
        );
        assert_eq!(
            afl_ir::binding::canonical(&shared_text).unwrap().as_bytes(),
            engine_text.as_slice()
        );
        assert_eq!(
            engine_sha,
            br#"{"$digest":"sha1:0123456789abcdef0123456789abcdef01234567"}"#.to_vec()
        );
        assert_eq!(engine_text, serde_json::to_vec(value).unwrap());
        assert_ne!(engine_sha, engine_text);

        // Union of lists & union of records also preserve disjoint wrappers.
        for (ty, sha_arm, text_arm) in [
            (
                &list_union,
                afl_ir::binding::tagged(&json!({"kind": "list", "value": sha}), json!([value])),
                afl_ir::binding::tagged(&json!({"kind": "list", "value": text}), json!([value])),
            ),
            (
                &rec_union,
                afl_ir::binding::tagged(
                    &json!({"kind": "record", "value": {"commit": sha}}),
                    json!({"commit": value}),
                ),
                afl_ir::binding::tagged(
                    &json!({"kind": "record", "value": {"commit": text}}),
                    json!({"commit": value}),
                ),
            ),
        ] {
            let e_sha = encode(ty, &sha_arm).unwrap().signing_bytes().unwrap();
            let e_text = encode(ty, &text_arm).unwrap().signing_bytes().unwrap();
            let s_sha = afl_ir::binding::encode_v3(ty, &sha_arm).unwrap();
            let s_text = afl_ir::binding::encode_v3(ty, &text_arm).unwrap();
            assert_eq!(
                afl_ir::binding::canonical(&s_sha).unwrap().as_bytes(),
                e_sha.as_slice()
            );
            assert_eq!(
                afl_ir::binding::canonical(&s_text).unwrap().as_bytes(),
                e_text.as_slice()
            );
            assert_ne!(e_sha, e_text);
        }
    }
}

#[cfg(test)]
#[test]
fn sole_operator_allow_self_approval_structural_decision_respects_policy_and_explicit_excludes() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer, SigningKey};
    use std::collections::BTreeSet;

    use crate::approval::{KeyQuorum, Proof, RunContext, TrustAnchor, VerifiedTrust};
    use crate::reducer::{Outcome, Program};

    let make_trust = |allow_self_approval: bool, with_sole_operator: bool| -> VerifiedTrust {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let public = format!(
            "ed25519:{}",
            af_contracts::hex::encode(key.verifying_key().as_bytes())
        );
        let principal = "principal:afl-local-dev";
        let sole = if with_sole_operator {
            format!("sole_operator = \"{principal}\"\n")
        } else {
            String::new()
        };
        let body = format!(
            r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"

[principals."{principal}"]
pubkey = "{public}"

[owners]
local_dev = ["{principal}"]

[workflows.self_approval_demo]
repositories = ["local/dev"]
allowed_ops = ["@std/control@1.decide@1"]
allow_self_approval = {allow_self_approval}
{sole}quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []

[packages."@std/control@1"]
allowed_ops = ["decide"]
allowed_effect_classes = ["pure"]
max_output_trust = "VerifiedOp"
"#
        );
        let preimage = VerifiedTrust::signing_bytes(&body).unwrap();
        let proof = Proof {
            signer: "local-dev".into(),
            signature: format!(
                "ed25519:{}",
                URL_SAFE_NO_PAD.encode(key.sign(&preimage).to_bytes())
            ),
        };
        let mut table: toml::Table = toml::from_str(&body).unwrap();
        for field in ["root_signatures", "policy_admin_signatures"] {
            table.insert(field.into(), toml::Value::try_from([&proof]).unwrap());
        }
        let signed = toml::to_string(&table).unwrap();
        let quorum = || KeyQuorum {
            threshold: 1,
            keys: BTreeMap::from([("local-dev".into(), public.clone())]),
        };
        let anchor = TrustAnchor {
            minimum_serial: 1,
            roots: quorum(),
            policy_admins: quorum(),
        };
        VerifiedTrust::verify(&signed, &anchor, 1_700_000_000_000).unwrap()
    };

    let run_case = |source: &str, allow_self_approval: bool, with_sole_operator: bool| -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let wf = dir.path().join("workflow.afl");
        std::fs::write(&wf, source).unwrap();
        let loaded = afl_ir::package::load(&wf, afl_ir::package::LockMode::Generate).unwrap();
        let trust = make_trust(allow_self_approval, with_sole_operator);
        let program = Program::compile_pinned(&loaded, "workflow.afl", trust.owners()).unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let inputs = json!({});
        let policy = json!({"excluded": "principal:afl-local-dev"});
        let ctx = RunContext {
            run_id: "run-self-approval".into(),
            pin_digest: format!("sha256:{}", "a".repeat(64)),
            trust_digest: trust.digest().to_owned(),
            trust_serial: 1,
            workflow: "self_approval_demo".into(),
            repository: "local/dev".into(),
            inputs_digest: format!(
                "sha256:{}",
                af_contracts::hex::encode(&Sha256::digest(b"{}"))
            ),
            started_by: "principal:afl-local-dev".into(),
            on_behalf_of: "principal:afl-local-dev".into(),
        };
        let revoked = BTreeSet::new();
        let now_ms = 1_700_000_000_000;
        crate::approval::admit_local_actor(&mut store, ctx.clone(), &trust, &revoked, now_ms)
            .unwrap();
        let admission = crate::approval::Admission {
            trust: &trust,
            revoked: &revoked,
            now_ms,
        };
        program
            .replay_admitted(
                &mut store,
                &ctx.run_id,
                &inputs,
                &policy,
                &json!({}),
                &admission,
            )
            .unwrap()
    };

    let default_decide = r#"afl 1
workflow self_approval_demo {
  limits { max_wall: 5m, max_active_wall: 30s }
  step gate = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.local_dev,
    expires: 1m
  )
  outputs { ok: true }
}
"#;
    let explicit_exclude_decide = r#"afl 1
workflow self_approval_demo {
  policy { excluded: Principal }
  limits { max_wall: 5m, max_active_wall: 30s }
  step gate = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.local_dev,
    exclude: [policy.excluded],
    expires: 1m
  )
  outputs { ok: true }
}
"#;

    let explicit_exclude_starter_decide = r#"afl 1
workflow self_approval_demo {
  limits { max_wall: 5m, max_active_wall: 30s }
  step gate = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.local_dev,
    exclude: [run.started_by],
    expires: 1m
  )
  outputs { ok: true }
}
"#;

    // 1) Sole operator with allow_self_approval=true enters waiting_decision (not unsatisfiable).
    assert!(matches!(
        run_case(default_decide, true, true),
        Outcome::Waiting(key) if key.step_id == "gate"
    ));
    // 2) Separation of duties (allow_self_approval=false) still escalates unsatisfiable.
    assert_eq!(
        run_case(default_decide, false, false),
        Outcome::Escalated("decide_unsatisfiable_escalated".into())
    );
    // 3) Explicit author `exclude: [policy.excluded]` still excludes principal even when allow_self_approval=true.
    assert_eq!(
        run_case(explicit_exclude_decide, true, true),
        Outcome::Escalated("decide_unsatisfiable_escalated".into())
    );
    // 4) Explicit author `exclude: [run.started_by]` still excludes starter when allow_self_approval=true AND sole_operator=Some(starter).
    assert_eq!(
        run_case(explicit_exclude_starter_decide, true, true),
        Outcome::Escalated("decide_unsatisfiable_escalated".into())
    );
    // 5) Explicit author `exclude: [run.started_by]` still excludes starter when allow_self_approval=true AND sole_operator=None.
    assert_eq!(
        run_case(explicit_exclude_starter_decide, true, false),
        Outcome::Escalated("decide_unsatisfiable_escalated".into())
    );
}
