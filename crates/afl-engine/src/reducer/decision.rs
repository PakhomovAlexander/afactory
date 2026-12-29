use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    Control, Error, Journal, Reducer, Result, SharedStore, State, Step, array, execution, string,
};
use crate::approval::{self, Bindable, Consumer, DecisionSpec, Quorum, STRUCTURAL_DECISION_OP};
use crate::storage::{DecisionKey, DecisionStatus, FrameKey, Store};

impl Reducer<'_> {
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
        let mut exclusions = BTreeSet::new();
        for excluded in array(&args["authority"]["exclude"])? {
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
            "ArtifactRef" | "@af/git@1.RepoTree" | "@std/fs@1.DirRef" => {
                Bindable::ArtifactRef(string(value)?.into())
            }
            "Uri" => Bindable::Uri(string(value)?.into()),
            "Text" | "@af/git@1.RepoSlug" | "@af/git@1.Sha" | "@af/git@1.Branch" => {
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
fn selected_git_sha_and_text_sign_as_text() {
    let sha = json!({"kind": "scalar", "value": "@af/git@1.Sha"});
    let text = json!({"kind": "scalar", "value": "Text"});
    let union = json!({"kind": "union", "value": [sha, text]});
    let value = json!("sha1:0123456789abcdef0123456789abcdef01234567");
    let expected = serde_json::to_vec(&value).unwrap();
    for arm in [sha, text] {
        let tagged = afl_ir::binding::tagged(&arm, value.clone());
        let engine = encode(&union, &tagged).unwrap().signing_bytes().unwrap();
        let shared = afl_ir::binding::encode_v3(&union, &tagged).unwrap();
        assert_eq!(
            afl_ir::binding::canonical(&shared).unwrap().as_bytes(),
            engine.as_slice()
        );
        assert_eq!(engine, expected);
    }
}
