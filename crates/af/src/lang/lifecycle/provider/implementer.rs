//! The issue implementer owns one patch, one check and one typed reply.

use std::{ffi::OsStr, io::Read, path::PathBuf, time::Instant};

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
    lifecycle::local_git::{APPLY, CHECK, ImplementerPatchError, LocalGit, SourceBinding},
};

const RESULT: &str = "@af/git@1/PatchCandidate";
// Proposal, at most one corrective proposal after a rejected diff, check, and reply.
pub(super) const TURNS: u64 = 4;
const APPLY_REJECTED: &str = "git.apply_patch rejected the previous patch: git apply could not place it on source_tree, even with recounted hunks and reduced context. Return a single complete incremental unified diff against the same source_tree. Every hunk must have exact, unmodified context lines copied from source_tree, correct @@ line counts, and --- a/<path> and +++ b/<path> headers for listed paths only.";
const PROFILE: &str = "task";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::lang::lifecycle) struct Configuration {
    artifact_directory: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check_profile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input<N, S> {
    round: N,
    base_sha: S,
    base_tree_ref: S,
    prior_sha: S,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mounts<S> {
    requirements: S,
    source_tree: S,
    prior_diff: S,
}

type Bindings<'a> = (Input<u64, &'a str>, Mounts<&'a str>);

pub(in crate::lang) fn selects_tools(tools: &[Value]) -> bool {
    tools.len() == 2
        && [APPLY, CHECK]
            .iter()
            .all(|name| tools.iter().any(|tool| tool == *name))
}

pub(in crate::lang) fn patch_result(result: &Value) -> bool {
    result["kind"] == "schema" && result["value"][0] == RESULT
}

pub(in crate::lang) enum BindingReadiness {
    Compatible,
    Incompatible,
    Unresolved,
}

/// Inspect the verified lowering without evaluating workflow expressions or reading artifacts.
pub(in crate::lang) fn offline_bindings(
    args: &Value,
    context: Option<&Value>,
    expected_model: &str,
) -> BindingReadiness {
    use BindingReadiness::{Compatible, Incompatible, Unresolved};

    let (Some(_), Some(input), Some(role), Some(model)) = (
        args.get("context"),
        args.get("input"),
        args.get("role"),
        args.get("model"),
    ) else {
        return Incompatible;
    };
    let role = role["expression"]["literal"].as_str();
    let model = model["expression"]["literal"].as_str();
    if role.is_some_and(|role| role.trim().is_empty())
        || model.is_some_and(|model| model != expected_model)
    {
        return Incompatible;
    }
    let Some(context) = context else {
        return Unresolved;
    };
    let Ok(mounts) = Mounts::<Value>::deserialize(&context["mounts"]["expression"]["record"])
    else {
        return Incompatible;
    };
    let include = context["include"]
        .as_array()
        .expect("compiled context include");
    if include.is_empty() {
        return Incompatible;
    }

    let fields = match input["ty"]["kind"].as_str() {
        Some("record") => &input["ty"]["value"],
        Some("schema") => &input["ty"]["value"][1],
        Some("union" | "empty") => return Unresolved,
        _ => return Incompatible,
    };
    let Ok(types) = Input::<Value, Value>::deserialize(fields) else {
        return Incompatible;
    };
    let round_type_unresolved = match (types.round["kind"].as_str(), types.round["value"].as_str())
    {
        (Some("scalar"), Some("Int" | "Duration" | "Timestamp")) => false,
        (Some("union" | "empty"), _) => true,
        _ => return Incompatible,
    };
    let string_fields = [&types.base_sha, &types.base_tree_ref, &types.prior_sha]
        .into_iter()
        .chain(include.iter().map(|item| &item["ty"]));
    let mut unresolved = round_type_unresolved || role.is_none() || model.is_none();
    for ty in string_fields {
        match (ty["kind"].as_str(), ty["value"].as_str()) {
            (
                Some("scalar"),
                Some(
                    "Text" | "Identifier" | "ArtifactRef" | "@af/git@1.Sha" | "@af/git@1.RepoTree",
                ),
            ) => {}
            (Some("scalar"), Some("Int" | "Bool" | "Duration" | "Timestamp"))
            | (Some("record" | "schema" | "list" | "tuple" | "optional"), _) => {
                return Incompatible;
            }
            _ => unresolved = true,
        }
    }
    let Ok(input) = Input::<Value, Value>::deserialize(&input["expression"]["record"]) else {
        return Unresolved;
    };
    if input.round.get("literal").is_some_and(|v| !v.is_u64()) {
        return Incompatible;
    }
    match (
        input.base_tree_ref.get("literal"),
        mounts.source_tree.get("literal"),
    ) {
        (Some(base), Some(tree)) if base != tree => return Incompatible,
        (Some(_), Some(_)) => {}
        _ if input.base_tree_ref.get("ref").is_some()
            && input.base_tree_ref == mounts.source_tree => {}
        _ => unresolved = true,
    }
    if unresolved || input.round.get("literal").is_none() {
        Unresolved
    } else {
        Compatible
    }
}

impl Configuration {
    fn profile(&self) -> &str {
        self.check_profile.as_deref().unwrap_or(PROFILE)
    }

    pub(super) fn admit(
        &self,
        id: &str,
        settings: &Provider,
        config: &super::Configuration,
    ) -> super::Result<()> {
        if id.is_empty()
            || config.codex.is_none()
            || settings.model.is_empty()
            || !matches!(
                settings.budget_enforcement,
                BudgetEnforcement::SoftPerAttempt
            )
            || self.profile().trim().is_empty()
        {
            return Err(refused("invalid AFL Codex implementer declaration"));
        }
        self.admit_directory()
    }

    pub(super) fn admit_subscription(&self, id: &str, settings: &Provider) -> super::Result<()> {
        if id.is_empty() || settings.model.is_empty() || self.profile().trim().is_empty() {
            return Err(refused("invalid AFL Codex implementer declaration"));
        }
        self.admit_directory()
    }

    pub(super) fn admit_model(&self, settings: &Provider) -> super::Result<()> {
        if settings.model.is_empty() || self.profile().trim().is_empty() {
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
        self.authorize_scope_for_model(
            adapter.local_git,
            trust,
            run,
            call,
            &adapter.settings.model,
        )?;
        self.output_tokens(adapter, call)?;
        Ok(())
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
        let profile = self.profile();
        if call.read_only
            || !call.memory_bindings.is_empty()
            || !selects_tools(call.tools)
            || call.arguments["role"]
                .as_str()
                .is_none_or(|role| role.trim().is_empty())
            || call.arguments["model"] != expected_model
            || !patch_result(call.result_type)
            || input.base_tree_ref != mounts.source_tree
            || !local_git.is_some_and(|git| git.admits_profile(profile))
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
            let applied = repository.implementer_patch_diagnosed(
                input.base_tree_ref,
                patch.as_bytes(),
                deadline,
                call,
            );
            let (tree_ref, patch_ref) = match applied {
                // Only a genuine git-apply rejection of the submitted patch is a recoverable
                // model error. Ask once for a regenerated diff, including any safe redacted
                // git apply diagnostic; setup, parent restore, supervision, scope-check, and
                // seal failures propagate immediately without burning another model turn.
                Err(ImplementerPatchError::Rejected { diagnostic, .. }) => {
                    let mut corrective = arguments.clone();
                    let feedback = format_apply_rejected_feedback(
                        diagnostic.as_deref(),
                        std::env::var_os("HOME").as_deref(),
                    );
                    corrective["context"]["include"]
                        .as_array_mut()
                        .ok_or(Error::InvalidDeclaration)?
                        .push(json!(feedback));
                    let proposal = turn(corrective, Some(&action_schema(&["patch"])))?;
                    let patch = proposal["patch"].as_str().ok_or(Error::InvalidResult)?;
                    repository.implementer_patch(
                        input.base_tree_ref,
                        patch.as_bytes(),
                        deadline,
                        call,
                    )?
                }
                Err(ImplementerPatchError::Other(other)) => return Err(other),
                Ok(applied) => applied,
            };

            let profile = self.profile();
            let expected_check = json!({"tree_ref": tree_ref, "profile": profile});
            arguments["context"]["include"] = json!([format!(
                "git.apply_patch returned {}. Call exec.run by returning {expected_check}.",
                json!({"tree_ref": tree_ref, "patch_ref": patch_ref})
            )]);
            let check = turn(
                arguments.clone(),
                Some(&check_action_schema(&tree_ref, profile)),
            )?;
            if check != expected_check {
                return Err(Error::PermitDenied.into());
            }
            let result = repository.check(&tree_ref, profile, deadline, call)?;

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

fn bindings<'a>(call: &Call<'a>) -> reducer::Result<Bindings<'a>> {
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

fn check_action_schema(tree_ref: &str, profile: &str) -> Value {
    json!({
        "type": "object",
        "required": ["tree_ref", "profile"],
        "additionalProperties": false,
        "properties": {
            "tree_ref": {"type": "string", "enum": [tree_ref]},
            "profile": {"type": "string", "enum": [profile]},
        }
    })
}

fn format_apply_rejected_feedback(diagnostic: Option<&str>, home: Option<&OsStr>) -> String {
    let Some(raw) = diagnostic.map(str::trim).filter(|s| !s.is_empty()) else {
        return APPLY_REJECTED.to_owned();
    };
    if af_connector::diagnostic_has_credential_material(raw) {
        return format!(
            "{APPLY_REJECTED}\n\n(git apply stderr omitted by auth-material redaction filter)"
        );
    }
    let sanitized = af_connector::sanitize_diagnostic_text(raw);
    let scrubbed = af_telemetry::redact::Redactor::with_home_variable(home).replace(&sanitized);
    let Some(bounded) =
        af_connector::bound_diagnostic_utf8(&scrubbed, af_connector::MAX_APPLY_DIAGNOSTIC_BYTES)
    else {
        return APPLY_REJECTED.to_owned();
    };
    format!("{APPLY_REJECTED}\n\ngit apply diagnostic:\n{bounded}")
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
    let schema = check_action_schema(tree_ref, "custom-check");
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!(["tree_ref", "profile"]));
    assert_eq!(
        schema["properties"]["tree_ref"],
        json!({"type": "string", "enum": [tree_ref]})
    );
    assert_eq!(
        schema["properties"]["profile"],
        json!({"type": "string", "enum": ["custom-check"]})
    );
}

#[cfg(test)]
#[test]
fn implementer_admits_non_sol_models_custom_aliases_and_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Configuration {
        artifact_directory: dir.path().canonicalize().unwrap(),
        check_profile: Some("design-lint".into()),
    };
    let settings = Provider {
        backend: "codex-subscription".into(),
        endpoint: String::new(),
        credential_ref: "local:personal".into(),
        model: "gpt-6.3-astra".into(),
        reasoning_effort: "high".into(),
        max_attempt_cost_usd: toml::Spanned::new(0..0, 0.0),
        budget_enforcement: BudgetEnforcement::SoftPerAttempt,
    };
    cfg.admit_subscription("design_editor", &settings)
        .expect("non-sol model and custom alias must be admitted");
    assert_eq!(cfg.profile(), "design-lint");

    let empty_profile = Configuration {
        artifact_directory: dir.path().canonicalize().unwrap(),
        check_profile: Some("   ".into()),
    };
    assert!(
        empty_profile
            .admit_subscription("design_editor", &settings)
            .is_err()
    );
}

#[cfg(test)]
#[test]
fn format_apply_rejected_feedback_includes_hunk_error_and_redacts_auth_markers() {
    let diag = "error: patch failed: DESIGN.md:412\nerror: DESIGN.md: patch does not apply";
    let rendered = format_apply_rejected_feedback(Some(diag), None);
    assert!(rendered.contains("git apply diagnostic:"));
    assert!(rendered.contains("DESIGN.md:412"));

    let secret = format!("error: patch failed near {}", "refresh_token=secret");
    let redacted = format_apply_rejected_feedback(Some(&secret), None);
    assert!(!redacted.contains("refresh_token"));
    assert!(redacted.contains("omitted by auth-material redaction filter"));

    // ANSI CSI and backspace control bytes splitting markers must still be caught, as must
    // credentials crossing the 2048-byte truncation boundary (whose 2048-byte prefix is benign).
    let cross_run = format!("{}{}", "x ".repeat(1016), "Zx7Q".repeat(8));
    let cross_url = format!("{}https://alice:s3cr3tpass@host/repo", "x ".repeat(1012));
    assert!(!af_connector::diagnostic_has_credential_material(
        &cross_run[..af_connector::MAX_APPLY_DIAGNOSTIC_BYTES]
    ));
    assert!(!af_connector::diagnostic_has_credential_material(
        &cross_url[..af_connector::MAX_APPLY_DIAGNOSTIC_BYTES]
    ));
    for obfuscated in [
        "error: patch failed near refresh\x1b[0m_token=secret",
        "error: patch failed near to\x08ken=secret",
        cross_run.as_str(),
        cross_url.as_str(),
    ] {
        let out = format_apply_rejected_feedback(Some(obfuscated), None);
        assert!(
            out.contains("omitted by auth-material redaction filter"),
            "expected credential redaction for {obfuscated:?}, got {out}"
        );
    }

    // Benign ANSI escapes and control bytes are stripped before surfacing.
    let ansi = "\x1b[31merror:\x1b[0m patch failed: DESIGN.md:412\x07";
    let cleaned = format_apply_rejected_feedback(Some(ansi), None);
    assert!(cleaned.contains("error: patch failed: DESIGN.md:412"));
    assert!(!cleaned.contains('\x1b'));
    assert!(!cleaned.contains('\x07'));

    // Both ASCII (>2048 bytes) and multibyte (>2048 bytes, <2048 chars) are strictly bounded to <= 2048 UTF-8 bytes.
    for long in ["x".repeat(2049), "é".repeat(1025)] {
        let rendered = format_apply_rejected_feedback(Some(&long), None);
        let (_, payload) = rendered
            .split_once("\n\ngit apply diagnostic:\n")
            .expect("diagnostic header");
        assert!(
            payload.len() <= af_connector::MAX_APPLY_DIAGNOSTIC_BYTES,
            "diagnostic payload {} bytes exceeded {}",
            payload.len(),
            af_connector::MAX_APPLY_DIAGNOSTIC_BYTES
        );
        assert!(payload.ends_with("\n<truncated>"));
    }

    assert_eq!(format_apply_rejected_feedback(None, None), APPLY_REJECTED);
}

#[cfg(test)]
#[test]
fn format_apply_rejected_feedback_screens_full_paths_before_scrubbing_home() {
    let home = "/fixture/worker";
    let diagnostic = format!("error: failed in {home}/work/repo");
    let scrubbed = format_apply_rejected_feedback(Some(&diagnostic), Some(OsStr::new(home)));
    assert!(!scrubbed.contains(home), "{scrubbed}");
    assert!(scrubbed.contains("~/work/repo"), "{scrubbed}");

    // The suffix extends a mixed-case, digit-bearing path past the secret-run threshold.
    let suffix_sensitive_home = "/fixture/Worker123456789";
    assert!(!af_connector::diagnostic_has_credential_material(
        suffix_sensitive_home
    ));
    let credential_shaped_home = "/fixture/Worker123456789/Worker987654321";
    assert!(af_connector::diagnostic_has_credential_material(
        credential_shaped_home
    ));
    for home in [suffix_sensitive_home, credential_shaped_home] {
        let diagnostic = format!("error: failed in {home}/work/repo");
        let withheld = format_apply_rejected_feedback(Some(&diagnostic), Some(OsStr::new(home)));
        assert!(!withheld.contains(home), "{withheld}");
        assert!(!withheld.contains("~/work/repo"), "{withheld}");
        assert!(
            withheld.contains("omitted by auth-material redaction filter"),
            "{withheld}"
        );
    }
}

#[cfg(test)]
#[test]
fn dispatch_turns_does_not_retry_non_apply_failures_and_retries_only_patch_rejections() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use afl_engine::{
        reducer::execution::{DispatchKind, OperationPin},
        storage::FrameKey,
    };

    #[cfg(target_os = "macos")]
    let git: PathBuf = [
        "/Library/Developer/CommandLineTools/usr/bin/git",
        "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
    .expect("native git");
    #[cfg(not(target_os = "macos"))]
    let git = PathBuf::from("/usr/bin/git");

    let root = tempfile::tempdir().unwrap();
    let repo_dir = root.path().join("repo");
    let state_dir = root.path().join("state");
    let artifacts_dir = root.path().join("artifacts");
    for dir in [&repo_dir, &state_dir, &artifacts_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let run_git = |args: &[&str]| -> Vec<u8> {
        let out = af_process::reap::output(
            std::process::Command::new(&git)
                .current_dir(&repo_dir)
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Fixture")
                .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
                .env("GIT_COMMITTER_NAME", "Fixture")
                .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
                .args(args),
        )
        .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    run_git(&["init", "--quiet", "--template="]);
    std::fs::write(repo_dir.join("answer"), b"before\n").unwrap();
    std::fs::write(repo_dir.join("other"), b"keep\n").unwrap();
    run_git(&["add", "answer", "other"]);
    run_git(&["commit", "--quiet", "-m", "base"]);
    let base_sha = String::from_utf8(run_git(&["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    let git_tree_sha = String::from_utf8(run_git(&["rev-parse", "HEAD^{tree}"]))
        .unwrap()
        .trim()
        .to_owned();
    let pack = {
        use std::io::Write;
        let mut child = std::process::Command::new(&git)
            .current_dir(&repo_dir)
            .args(["pack-objects", "--stdout", "--revs"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "{base_sha}").unwrap();
        af_process::reap::wait_with_output(child).unwrap().stdout
    };

    use super::digest;

    let req_bytes = b"Update answer to after.";
    let req_digest = digest(req_bytes);
    std::fs::write(
        artifacts_dir.join(req_digest.strip_prefix("sha256:").unwrap()),
        req_bytes,
    )
    .unwrap();
    let req_ref = format!("artifact:{req_digest}@text/plain:{}", req_bytes.len());

    let check_program = std::fs::canonicalize(if cfg!(target_os = "macos") {
        "/bin/bash"
    } else {
        "/bin/sh"
    })
    .unwrap();
    let local_cfg: crate::lang::lifecycle::local_git::Configuration =
        serde_json::from_value(json!({
            "repository": repo_dir.canonicalize().unwrap(),
            "git": git,
            "branches": ["main"],
            "changed_paths": ["answer"],
            "patch_directory": null,
            "profiles": {
                "task": {
                    "program": check_program,
                    "arguments": ["-c", "true"],
                    "vendor_cargo_home": null
                }
            }
        }))
        .unwrap();
    let state = crate::lang::lifecycle::State(state_dir.canonicalize().unwrap());
    let local_git = LocalGit {
        config: &local_cfg,
        repository: "owner/repo",
        state: &state,
        run: "run-dispatch-turns",
    };

    // Seed base tree and empty diff in run-owned local git artifacts.
    let run_hash = digest("run-dispatch-turns".as_bytes());
    let run_hex = run_hash.strip_prefix("sha256:").unwrap();
    let write_obj = |kind: &str, bytes: &[u8]| -> String {
        let id = digest(bytes);
        let obj_path = state
            .object(&format!("local-{kind}-{run_hex}"), &id)
            .unwrap();
        std::fs::create_dir_all(obj_path.parent().unwrap()).unwrap();
        std::fs::write(&obj_path, bytes).unwrap();
        id
    };
    let pack_id = write_obj("pack", &pack);
    let empty_diff_id = write_obj("diff", b"");
    let tree = af_connector::OverlayTree {
        schema: "afl/repo-tree@2".into(),
        base_tree_ref: pack_id,
        base_sha: base_sha.clone(),
        commit_sha: base_sha.clone(),
        git_tree_sha,
        diff_ref: empty_diff_id.clone(),
        changed_paths: Vec::new(),
        history_mode: "full".into(),
        shallow_roots: Vec::new(),
        repo_slug: Some("owner/repo".into()),
        origin_issuer: Some("local-git:owner/repo".into()),
    };
    let tree_bytes = serde_json::to_vec(&tree).unwrap();
    let tree_id = write_obj("tree", &tree_bytes);
    let tree_ref = format!(
        "artifact:{tree_id}@application/vnd.afl.local-tree+json:{}",
        tree_bytes.len()
    );
    let diff_ref = format!("artifact:{empty_diff_id}@text/x-patch:0");

    let cfg = Configuration {
        artifact_directory: artifacts_dir.canonicalize().unwrap(),
        check_profile: None,
    };
    let args = json!({
        "role": "implementer",
        "model": "gpt-6.3-astra",
        "input": {
            "round": 0,
            "base_sha": base_sha,
            "base_tree_ref": tree_ref,
            "prior_sha": base_sha,
        },
        "context": {
            "include": [],
            "mounts": {
                "requirements": req_ref,
                "source_tree": tree_ref,
                "prior_diff": diff_ref,
            }
        }
    });
    let frame = FrameKey::new("fk1:impl").unwrap();
    let pin = OperationPin {
        adapter_digest: digest(b"pin"),
        authority_instance_id: "fixture".into(),
        kind: DispatchKind::Local,
        ceiling: Allowance {
            cost_microusd: 10_000,
            tokens: 10_000,
        },
    };
    let cancel = AtomicBool::new(false);
    let tools = vec![json!(APPLY), json!(CHECK)];
    let result_type = json!({"kind": "schema", "value": [RESULT]});
    let call = Call {
        frame: &frame,
        operation: "@std/agent@1.run@1",
        provider: Some("codex_personal"),
        arguments: &args,
        result_type: &result_type,
        pin: &pin,
        read_only: false,
        tools: &tools,
        workspace_access: None,
        memory_bindings: Vec::new(),
        memory_snapshots: Vec::new(),
        placement: None,
        pool_target: None,
        local_launch_lock: None,
        timeout: Duration::from_secs(30),
        cancellation: &cancel,
    };
    let valid_patch =
        "diff --git a/answer b/answer\n--- a/answer\n+++ b/answer\n@@ -1 +1 @@\n-before\n+after\n";
    let deadline = Instant::now() + Duration::from_secs(30);

    // Case 1: Non-apply failure (scratch dir becomes unwritable right before unpack ->
    // Error::AgentFailed with PatchApplyErrorKind::Other) MUST NOT trigger a corrective turn.
    let turns = AtomicUsize::new(0);
    let state_path = state.0.clone();
    let res = cfg.dispatch_turns(local_git, &call, args.clone(), deadline, 65_536, |_, _| {
        let n = turns.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        Ok((
            json!({"patch": valid_patch}),
            Some(Allowance {
                cost_microusd: 1,
                tokens: 10,
            }),
        ))
    });
    std::fs::set_permissions(&state_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = match res {
        Err(reducer::Error::ObservedProviderUsage { source, .. }) => *source,
        Err(other) => other,
        Ok(val) => panic!("expected unpack failure, got Ok({val:?})"),
    };
    if matches!(
        err,
        reducer::Error::Connector(Error::ConfinementUnavailable)
    ) {
        eprintln!(
            "nested overlay confinement unavailable on this host; skipping live dispatch_turns cases"
        );
    } else {
        eprintln!(
            "verified dispatch_turns non-apply and patch-rejection cases with real overlay confinement"
        );
        assert_eq!(
            turns.load(Ordering::SeqCst),
            1,
            "non-apply unpack failure must NOT trigger a corrective provider turn"
        );
        assert!(
            matches!(err, reducer::Error::Connector(Error::AgentFailed)),
            "original infrastructure failure must propagate directly, got {err:?}"
        );

        // Case 2: Genuine git-apply rejection with NO safe diagnostic (out-of-scope failing hunk)
        // MUST trigger exactly one corrective turn using generic feedback (no path leak).
        let turns_2 = AtomicUsize::new(0);
        let saw_generic_retry = std::sync::Mutex::new(false);
        let res_2 = cfg.dispatch_turns(
            local_git,
            &call,
            args.clone(),
            deadline,
            65_536,
            |turn_args, _| {
                let n = turns_2.fetch_add(1, Ordering::SeqCst);
                let usage = Some(Allowance {
                    cost_microusd: 1,
                    tokens: 10,
                });
                match n {
                    0 => Ok((
                        json!({
                            "patch": "diff --git a/other b/other\n--- a/other\n+++ b/other\n@@ -1 +1 @@\n-missing\n+changed\n"
                        }),
                        usage,
                    )),
                    1 => {
                        let includes = turn_args["context"]["include"].to_string();
                        assert!(includes.contains("git.apply_patch rejected the previous patch"));
                        assert!(
                            !includes.contains("other"),
                            "out-of-scope path must not leak into corrective feedback: {includes}"
                        );
                        assert!(
                            !includes.contains("git apply diagnostic:"),
                            "out-of-scope rejection should use generic feedback: {includes}"
                        );
                        *saw_generic_retry.lock().unwrap() = true;
                        Ok((json!({"patch": valid_patch}), usage))
                    }
                    2 => {
                        let content = turn_args["context"]["include"][0].as_str().unwrap();
                        let (handles, _) = content
                            .strip_prefix("git.apply_patch returned ")
                            .unwrap()
                            .split_once(". Call exec.run")
                            .unwrap();
                        let handles: Value = serde_json::from_str(handles).unwrap();
                        Ok((
                            json!({"tree_ref": handles["tree_ref"], "profile": "task"}),
                            usage,
                        ))
                    }
                    3 => {
                        let content = turn_args["context"]["include"][0].as_str().unwrap();
                        let (_, rest) = content.split_once("Return the PatchCandidate ").unwrap();
                        let candidate: Value =
                            serde_json::from_str(rest.trim_end_matches('.')).unwrap();
                        Ok((candidate, usage))
                    }
                    _ => panic!("unexpected extra turn {n}"),
                }
            },
        );
        assert!(res_2.is_ok(), "corrective retry should recover: {res_2:?}");
        assert!(*saw_generic_retry.lock().unwrap());
        assert_eq!(turns_2.load(Ordering::SeqCst), 4);

        // Case 3: Genuine git-apply rejection on an admitted path with wrong hunk count + bad
        // context surfaces the recounted hunk location diagnostic on the corrective turn.
        let turns_3 = AtomicUsize::new(0);
        let saw_hunk_diag = std::sync::Mutex::new(false);
        let res_3 = cfg.dispatch_turns(
            local_git,
            &call,
            args.clone(),
            deadline,
            65_536,
            |turn_args, _| {
                let n = turns_3.fetch_add(1, Ordering::SeqCst);
                let usage = Some(Allowance {
                    cost_microusd: 1,
                    tokens: 10,
                });
                match n {
                    0 => Ok((
                        json!({
                            "patch": "diff --git a/answer b/answer\n--- a/answer\n+++ b/answer\n@@ -1,99 +1,99 @@\n-nope\n+after\n"
                        }),
                        usage,
                    )),
                    1 => {
                        let includes = turn_args["context"]["include"].to_string();
                        assert!(
                            includes.contains("error: patch failed: answer:1"),
                            "expected recounted hunk diagnostic on corrective turn: {includes}"
                        );
                        assert!(
                            !includes.contains("corrupt patch"),
                            "parser error must not hide hunk location: {includes}"
                        );
                        *saw_hunk_diag.lock().unwrap() = true;
                        Ok((json!({"patch": valid_patch}), usage))
                    }
                    2 => {
                        let content = turn_args["context"]["include"][0].as_str().unwrap();
                        let (handles, _) = content
                            .strip_prefix("git.apply_patch returned ")
                            .unwrap()
                            .split_once(". Call exec.run")
                            .unwrap();
                        let handles: Value = serde_json::from_str(handles).unwrap();
                        Ok((
                            json!({"tree_ref": handles["tree_ref"], "profile": "task"}),
                            usage,
                        ))
                    }
                    3 => {
                        let content = turn_args["context"]["include"][0].as_str().unwrap();
                        let (_, rest) = content.split_once("Return the PatchCandidate ").unwrap();
                        let candidate: Value =
                            serde_json::from_str(rest.trim_end_matches('.')).unwrap();
                        Ok((candidate, usage))
                    }
                    _ => panic!("unexpected extra turn {n}"),
                }
            },
        );
        assert!(
            res_3.is_ok(),
            "corrective retry with hunk diag should recover: {res_3:?}"
        );
        assert!(*saw_hunk_diag.lock().unwrap());
        assert_eq!(turns_3.load(Ordering::SeqCst), 4);
    }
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
        check_profile: None,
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
