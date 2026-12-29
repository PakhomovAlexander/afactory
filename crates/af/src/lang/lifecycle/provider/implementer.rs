//! The issue implementer owns one patch, one check and one typed reply.

use std::{path::PathBuf, time::Instant};

use af_connector::Error;
use afl_engine::{
    approval::{RunContext, VerifiedTrust},
    reducer::{
        self,
        execution::{Allowance, Call},
    },
    storage,
};
use afl_ir::value::ArtifactRef;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ProviderAdapter,
    context::{not_dispatched, read_text_artifact},
    refused, with_observed_usage,
};
use crate::lang::{
    config::{BudgetEnforcement, Provider},
    lifecycle::local_git::{APPLY, CHECK, LocalGit, SourceBinding},
};

const ALIAS: &str = "codex_sol";
const MODEL: &str = "gpt-6.2-sol";
const RESULT: &str = "@af/git@1/PatchCandidate";
// Proposal, at most one corrective proposal after a rejected diff, check, and reply.
pub(super) const TURNS: u64 = 4;
const APPLY_REJECTED: &str = "git.apply_patch rejected the previous patch: git apply could not place it on source_tree, even with recounted hunks and reduced context. Return a single complete incremental unified diff against the same source_tree. Every hunk must have exact, unmodified context lines copied from source_tree, correct @@ line counts, and --- a/<path> and +++ b/<path> headers for listed paths only.";
const PROFILE: &str = "task";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::lang::lifecycle) struct Configuration {
    artifact_directory: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input<'a> {
    round: u64,
    base_sha: &'a str,
    base_tree_ref: &'a str,
    prior_sha: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mounts<'a> {
    requirements: &'a str,
    source_tree: &'a str,
    prior_diff: &'a str,
}

impl Configuration {
    pub(super) fn admit(
        &self,
        id: &str,
        settings: &Provider,
        config: &super::Configuration,
    ) -> super::Result<()> {
        if id != ALIAS
            || config.codex.is_none()
            || settings.model != MODEL
            || !matches!(
                settings.budget_enforcement,
                BudgetEnforcement::SoftPerAttempt
            )
        {
            return Err(refused("invalid AFL Codex implementer declaration"));
        }
        self.admit_directory()
    }

    pub(super) fn admit_subscription(&self, id: &str, settings: &Provider) -> super::Result<()> {
        if id.is_empty() || settings.model != MODEL {
            return Err(refused("invalid AFL Codex implementer declaration"));
        }
        self.admit_directory()
    }

    pub(super) fn admit_model(&self, settings: &Provider) -> super::Result<()> {
        if settings.model.is_empty() {
            return Err(refused("invalid AFL implementer declaration"));
        }
        self.admit_directory()
    }

    fn admit_directory(&self) -> super::Result<()> {
        crate::lang::lifecycle::host::require_canonical(
            &self.artifact_directory,
            "AFL implementer artifact directory",
        )?;
        let metadata = std::fs::metadata(&self.artifact_directory)
            .map_err(crate::lang::lifecycle::io_failure)?;
        if !metadata.is_dir() {
            return Err(refused(format!(
                "AFL implementer artifact directory '{}' must be a directory",
                self.artifact_directory.display()
            )));
        }
        #[cfg(not(test))]
        crate::lang::lifecycle::host::check_root_directories(
            &self.artifact_directory.join("artifact"),
        )?;
        Ok(())
    }

    pub(super) fn authorize(
        &self,
        adapter: &ProviderAdapter<'_>,
        trust: &VerifiedTrust,
        run: &RunContext,
        call: &Call<'_>,
    ) -> reducer::Result<()> {
        self.authorize_scope(adapter.local_git, trust, run, call)?;
        self.output_tokens(adapter, call)?;
        Ok(())
    }

    pub(super) fn authorize_scope(
        &self,
        local_git: Option<LocalGit<'_>>,
        trust: &VerifiedTrust,
        run: &RunContext,
        call: &Call<'_>,
    ) -> reducer::Result<()> {
        self.authorize_scope_for_model(local_git, trust, run, call, MODEL)
    }

    pub(super) fn authorize_scope_for_model(
        &self,
        local_git: Option<LocalGit<'_>>,
        trust: &VerifiedTrust,
        run: &RunContext,
        call: &Call<'_>,
        expected_model: &str,
    ) -> reducer::Result<()> {
        let (input, mounts) = bindings(call)?;
        if call.read_only
            || !call.memory_bindings.is_empty()
            || call.tools.len() != 2
            || ![APPLY, CHECK]
                .iter()
                .all(|name| call.tools.iter().any(|tool| tool == *name))
            || call.arguments["role"]
                .as_str()
                .is_none_or(|role| role.trim().is_empty())
            || call.arguments["model"] != expected_model
            || call.result_type["kind"] != "schema"
            || call.result_type["value"][0] != RESULT
            || input.base_tree_ref != mounts.source_tree
            || !local_git.is_some_and(|git| git.admits_task_profile())
        {
            return Err(reducer::Error::Invalid("AFL implementer invocation scope"));
        }
        for operation in [APPLY, CHECK] {
            if !trust.allows_workflow_operation(&run.workflow, &run.repository, operation)? {
                return Err(Error::PermitDenied.into());
            }
            trust.check_execution_operation(operation)?;
        }
        super::messages(call.arguments, false)?;
        Ok(())
    }

    fn output_tokens(
        &self,
        adapter: &ProviderAdapter<'_>,
        call: &Call<'_>,
    ) -> reducer::Result<u32> {
        let input = call.arguments["context"]["max_tokens"]
            .as_u64()
            .filter(|&input| input > 0 && input <= 64_000)
            .ok_or(storage::Error::Budget)?;
        // The attempt reservation must cover every signed request, including the
        // optional corrective proposal, at the declared input ceiling, even if an
        // earlier one uses fewer tokens.
        let output = (call.pin.ceiling.tokens / TURNS)
            .checked_sub(input)
            .filter(|&output| output > 0)
            .ok_or(storage::Error::Budget)?
            .min(u64::from(adapter.config.max_output_tokens));
        let route = adapter
            .config
            .codex
            .as_ref()
            .ok_or(Error::InvalidDeclaration)?;
        let maximum = route
            .pricing
            .maximum(input, output)
            .and_then(|cost| cost.checked_mul(TURNS));
        if maximum.is_none_or(|cost| cost > call.pin.ceiling.cost_microusd) {
            return Err(storage::Error::Budget.into());
        }
        Ok(output as u32)
    }

    pub(super) fn dispatch(
        &self,
        adapter: &ProviderAdapter<'_>,
        call: &Call<'_>,
        mut arguments: Value,
        deadline: Instant,
        preparation: &super::context::Preparation,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let repository = adapter.local_git.ok_or(Error::InvalidDeclaration)?;
        let output = self.output_tokens(adapter, call)?;
        arguments["max_output_tokens"] = json!(output);
        self.dispatch_turns(
            repository,
            call,
            arguments,
            deadline,
            adapter.config.max_request_bytes,
            |arguments, schema| {
                adapter.turn(call, arguments, deadline, output, schema, preparation)
            },
        )
    }

    pub(super) fn dispatch_turns<F>(
        &self,
        repository: LocalGit<'_>,
        call: &Call<'_>,
        mut arguments: Value,
        deadline: Instant,
        limit: usize,
        mut run_turn: F,
    ) -> reducer::Result<(Value, Option<Allowance>)>
    where
        F: FnMut(Value, Option<&Value>) -> reducer::Result<(Value, Option<Allowance>)>,
    {
        let (input, mounts) = bindings(call).map_err(not_dispatched)?;
        let role = call.arguments["role"]
            .as_str()
            .filter(|role| !role.trim().is_empty())
            .ok_or_else(|| not_dispatched(Error::InvalidDeclaration))?;
        let include = arguments["context"]["include"]
            .as_array_mut()
            .ok_or_else(|| not_dispatched(Error::InvalidDeclaration))?;
        let requirements = self.requirements(mounts.requirements, limit)?;
        let source = repository.implementer_source(
            SourceBinding {
                tree: mounts.source_tree,
                base: input.base_sha,
                prior: input.prior_sha,
                diff: mounts.prior_diff,
            },
            limit - requirements.len(),
            deadline,
            call,
        )?;
        include.extend([
            json!(format!("Implementer role: {role}")),
            json!(format!("Implementation input for round {}: {}", input.round, call.arguments["input"])),
            json!(format!("Context artifact requirements:\n{requirements}")),
            json!(format!("Context artifacts source_tree and prior_diff:\n{source}")),
            json!("Call git.apply_patch by returning a single incremental unified diff in patch. Use the supplied source_tree as the base and edit only the listed paths."),
        ]);
        let mut observed = None;
        let mut first = true;
        let result = (|| {
            let mut turn = |arguments, schema: Option<&Value>| {
                let result = match run_turn(arguments, schema) {
                    // An earlier turn already reached the provider.
                    Err(reducer::Error::NotDispatched(source)) if !first => Err(*source),
                    result => result,
                };
                first = false;
                collect_turn_usage(&mut observed, result)
            };
            let proposal = turn(arguments.clone(), Some(&action_schema(&["patch"])))?;
            let patch = proposal["patch"].as_str().ok_or(Error::InvalidResult)?;
            let applied =
                repository.implementer_patch(input.base_tree_ref, patch.as_bytes(), deadline, call);
            let (tree_ref, patch_ref) = match applied {
                // A model-authored diff that git cannot place is a recoverable model
                // error. Ask once for a regenerated diff; any other refusal stays final.
                Err(reducer::Error::Connector(Error::AgentFailed)) => {
                    let mut corrective = arguments.clone();
                    corrective["context"]["include"]
                        .as_array_mut()
                        .ok_or(Error::InvalidDeclaration)?
                        .push(json!(APPLY_REJECTED));
                    let proposal = turn(corrective, Some(&action_schema(&["patch"])))?;
                    let patch = proposal["patch"].as_str().ok_or(Error::InvalidResult)?;
                    repository.implementer_patch(
                        input.base_tree_ref,
                        patch.as_bytes(),
                        deadline,
                        call,
                    )?
                }
                other => other?,
            };

            let expected_check = json!({"tree_ref": tree_ref, "profile": PROFILE});
            arguments["context"]["include"] = json!([format!(
                "git.apply_patch returned {}. Call exec.run by returning {expected_check}.",
                json!({"tree_ref": tree_ref, "patch_ref": patch_ref})
            )]);
            let check = turn(arguments.clone(), Some(&check_action_schema(&tree_ref)))?;
            if check != expected_check {
                return Err(Error::PermitDenied.into());
            }
            let result = repository.check(&tree_ref, PROFILE, deadline, call)?;

            let candidate = json!({"patch_ref": patch_ref});
            arguments["context"]["include"] = json!([format!(
                "exec.run returned {result}. Return the PatchCandidate {candidate}."
            )]);
            let reply = turn(arguments, None)?;
            if reply != candidate {
                return Err(Error::InvalidResult.into());
            }
            Ok(reply)
        })();
        with_observed_usage(result, observed)
    }

    fn requirements(&self, value: &str, limit: usize) -> reducer::Result<String> {
        let reference = ArtifactRef::parse(value)
            .filter(|artifact| artifact.size <= limit as u64)
            .ok_or_else(|| not_dispatched(Error::MountUnavailable))?;
        read_text_artifact(Some(&self.artifact_directory), &reference)
    }
}

fn bindings<'a>(call: &Call<'a>) -> reducer::Result<(Input<'a>, Mounts<'a>)> {
    Ok((
        Input::deserialize(&call.arguments["input"]).map_err(|_| Error::InvalidDeclaration)?,
        Mounts::deserialize(&call.arguments["context"]["mounts"])
            .map_err(|_| Error::InvalidDeclaration)?,
    ))
}

fn action_schema(fields: &[&str]) -> Value {
    let properties: serde_json::Map<_, _> = fields
        .iter()
        .map(|&name| (name.to_owned(), json!({"type": "string"})))
        .collect();
    json!({"type": "object", "required": fields, "additionalProperties": false, "properties": properties})
}

fn check_action_schema(tree_ref: &str) -> Value {
    json!({
        "type": "object",
        "required": ["tree_ref", "profile"],
        "additionalProperties": false,
        "properties": {
            "tree_ref": {"type": "string", "enum": [tree_ref]},
            "profile": {"type": "string", "enum": [PROFILE]},
        }
    })
}

/// Add one turn to what the attempt is known to have used. A later turn without counters leaves
/// the earlier sum in place. That releases nothing: a failed attempt is charged the larger of its
/// reservation and this sum, and an attempt completes only if every turn reported its usage.
fn collect_turn_usage(
    total: &mut Option<Allowance>,
    outcome: reducer::Result<(Value, Option<Allowance>)>,
) -> reducer::Result<Value> {
    let (result, usage) = match outcome {
        Ok((value, Some(usage))) => (Ok(value), usage),
        Ok((_, None)) => return Err(storage::Error::Budget.into()),
        Err(reducer::Error::ObservedProviderUsage { source, usage }) => (Err(*source), usage),
        Err(error) => return Err(error),
    };
    let usage = if let Some(prior) = total {
        Allowance {
            cost_microusd: prior
                .cost_microusd
                .checked_add(usage.cost_microusd)
                .ok_or(storage::Error::Budget)?,
            tokens: prior
                .tokens
                .checked_add(usage.tokens)
                .ok_or(storage::Error::Budget)?,
        }
    } else {
        usage
    };
    *total = Some(usage);
    result
}

#[cfg(test)]
#[test]
fn collects_observed_usage_through_a_rejected_later_turn() {
    let first = Allowance {
        cost_microusd: 148,
        tokens: 52,
    };
    let second = Allowance {
        cost_microusd: 72,
        tokens: 24,
    };
    let mut total = None;
    collect_turn_usage(&mut total, Ok((json!({}), Some(first)))).unwrap();
    let error = collect_turn_usage(
        &mut total,
        Err(reducer::Error::ObservedProviderUsage {
            source: Box::new(Error::InvalidResult.into()),
            usage: second,
        }),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        reducer::Error::Connector(Error::InvalidResult)
    ));
    assert_eq!(
        total,
        Some(Allowance {
            cost_microusd: 220,
            tokens: 76
        })
    );
}

#[cfg(test)]
#[test]
fn check_action_schema_pins_exact_tree_ref_and_profile() {
    let tree_ref = "artifact:sha256:0123456789abcdef@application/vnd.afl.local-tree+json:617";
    let schema = check_action_schema(tree_ref);
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!(["tree_ref", "profile"]));
    assert_eq!(
        schema["properties"]["tree_ref"],
        json!({"type": "string", "enum": [tree_ref]})
    );
    assert_eq!(
        schema["properties"]["profile"],
        json!({"type": "string", "enum": [PROFILE]})
    );
}

#[cfg(test)]
#[test]
fn implementer_preflight_classifies_declarations_and_requirements() {
    use crate::lang::lifecycle::{State, local_git};

    let dir = tempfile::tempdir().unwrap();
    let state = State(dir.path().into());
    let repository = LocalGit {
        config: local_git::Configuration::read_only_git(),
        repository: "local/example",
        state: &state,
        run: "fixture",
    };
    let config = Configuration {
        artifact_directory: dir.path().into(),
    };
    let pin = repository
        .config
        .declaration(repository.repository, CHECK)
        .unwrap();
    let id = super::digest(b"text");
    let valid = json!({
        "role": "Implementer",
        "input": {"round": 0, "base_sha": "", "base_tree_ref": "", "prior_sha": ""},
        "context": {
            "include": [],
            "mounts": {
                "requirements": format!("artifact:{id}@text/plain:4"),
                "source_tree": "",
                "prior_diff": "",
            },
        },
    });
    let dispatch = |arguments: &Value| {
        let call = Call {
            workspace_access: None,
            frame: &storage::FrameKey::new("fk1:implementer").unwrap(),
            operation: CHECK,
            arguments,
            provider: None,
            pin: &pin,
            timeout: std::time::Duration::from_secs(1),
            tools: &[],
            read_only: false,
            result_type: &Value::Null,
            cancellation: &std::sync::atomic::AtomicBool::new(false),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        config.dispatch_turns(
            repository,
            &call,
            arguments.clone(),
            Instant::now(),
            4,
            |_, _| panic!("preflight failures must occur before any turn"),
        )
    };
    for pointer in ["/input", "/role", "/context/include"] {
        let mut invalid = valid.clone();
        *invalid.pointer_mut(pointer).unwrap() = Value::Null;
        assert!(matches!(
            dispatch(&invalid),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::InvalidDeclaration))
        ));
    }
    assert!(matches!(
        dispatch(&valid),
        Err(reducer::Error::NotDispatched(error))
            if matches!(&*error, reducer::Error::HostUnavailable(message)
                if message.contains("MountUnavailable"))
    ));
    std::fs::write(dir.path().join(&id[7..]), b"Text").unwrap();
    assert!(matches!(
        dispatch(&valid),
        Err(reducer::Error::NotDispatched(error))
            if matches!(*error, reducer::Error::Connector(Error::MountUnavailable))
    ));
}
