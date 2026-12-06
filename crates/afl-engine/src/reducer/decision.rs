use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Control, Error, Journal, Reducer, Result, State, array, execution, string};
use crate::approval::{self, Bindable, Consumer, DecisionSpec, Quorum, STRUCTURAL_DECISION_OP};
use crate::storage::Store;

impl Reducer {
    pub(super) fn structural_decision(
        &self,
        path: &str,
        args: &Value,
        state: &State,
        journal: &mut Option<Journal<'_, '_>>,
    ) -> Result<Control> {
        let Some(journal) = journal else {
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
            run_id: journal.run_id.into(),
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
            },
        };
        let Journal {
            store,
            admission,
            execution,
            ..
        } = journal;
        if let Some(exec) = execution {
            return exec.with_admission(|admission, _| {
                settle(store, spec, duration, admission, Some(exec.host))
            });
        }
        let admission = admission.ok_or_else(|| Error::DecisionRequired(path.into()))?;
        settle(store, spec, duration, admission, None)
    }
}

fn settle(
    store: &mut Store,
    spec: DecisionSpec,
    duration: i64,
    admission: &approval::Admission<'_>,
    host: Option<&dyn execution::Host>,
) -> Result<Control> {
    let prepared = approval::prepare_relative(store, spec, admission, duration)?;
    let key = prepared.key()?;
    if let Some(host) = host
        && approval::inspect(store, &key)?.1 == crate::storage::DecisionStatus::Pending
        && let Some(response) = host.decision(&prepared)?
    {
        let outcome = approval::apply_structural_decision(
            store,
            &key,
            &response.choice,
            &response.receipt,
            admission,
        )?;
        if outcome == approval::Outcome::Denied {
            return Ok(Control::Cancelled(approval::DECLINED.into()));
        }
    }
    if approval::inspect(store, &key)?.1 == crate::storage::DecisionStatus::Denied {
        return Ok(Control::Cancelled(approval::DECLINED.into()));
    }
    if let Some(choice) = approval::structural_choice(store, &key, admission)? {
        return Ok(Control::Bind(json!({"choice": choice})));
    }
    Err(Error::Waiting(key))
}

fn encode(ty: &Value, value: &Value) -> Result<Bindable> {
    let member = &ty["value"];
    match string(&ty["kind"])? {
        "scalar" => Ok(match string(member)? {
            "Int" => Bindable::Int(value.as_i64().ok_or(Error::Invalid("decision integer"))?),
            "Bool" => Bindable::Bool(value.as_bool().ok_or(Error::Invalid("decision boolean"))?),
            "Principal" => Bindable::Principal(string(value)?.into()),
            "Digest" => Bindable::Digest(string(value)?.into()),
            "ArtifactRef" => Bindable::ArtifactRef(string(value)?.into()),
            "Uri" => Bindable::Uri(string(value)?.into()),
            "Text" | "@af/git@1.RepoSlug" | "@af/git@1.Sha" | "@af/git@1.Branch" => {
                Bindable::Text(string(value)?.into())
            }
            _ => return Err(Error::Invalid("unsupported decision binding type")),
        }),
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
        _ => Err(Error::Invalid("unsupported decision binding type")),
    }
}
