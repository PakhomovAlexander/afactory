//! Signed offline trust admission shared by the verifier and future pin consumers.

use std::collections::{BTreeMap, BTreeSet};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Ir, Opcode, OwnerGroups, Trust, catalog, is_remote_mutation};

type Result<T> = std::result::Result<T, String>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TrustAnchor {
    pub minimum_serial: i64,
    pub roots: KeyQuorum,
    pub policy_admins: KeyQuorum,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KeyQuorum {
    pub threshold: usize,
    pub keys: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    signer: String,
    signature: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    pubkey: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkflowPolicy {
    repositories: BTreeSet<String>,
    allowed_ops: BTreeSet<String>,
    allow_self_approval: bool,
    sole_operator: Option<String>,
    quorum_group: String,
    minimum_quorum: i64,
    required_groups: BTreeSet<String>,
    #[serde(default)]
    all_of_groups: BTreeSet<String>,
    protected_group: Option<String>,
    protected_paths: BTreeSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    Pure,
    ReadOnly,
    SandboxExec,
    IdempotentNotify,
    CasMutation,
    ReconcilableMutation,
}

/// The effect class of a bundled operation at signed admission and dispatch.
pub fn effect_class(id: &str) -> Option<EffectClass> {
    Some(match id {
        "@std/control@1.decide@1"
        | "@std/control@1.spawn_subrun@1"
        | "@af/podcast@1.script_outline@1" => EffectClass::Pure,
        op if is_remote_mutation(op) => EffectClass::ReconcilableMutation,
        "@af/git@1.fetch_pr@1"
        | crate::INSPECT_CANDIDATE
        | "@af/github@2.fetch_issue@2"
        | "@af/github@2.list_issues@1"
        | "@af/github@2.list_workflow_runs@1"
        | "@af/git@1.read_files@1"
        | "@af/git@1.snapshot_repo@1"
        | "@af/git@1.checkout_worktree@1"
        | "@af/git@1.release_worktree@1"
        | "@af/report@1.seal@1"
        | "@af/report@1.check@1"
        | "@af/report@1.validate@1"
        | "@af/report@1.accept@1"
        | "@af/review@1.summarize_reviews@1"
        | "@af/review@1.evaluate_gate@1"
        | "@af/review@1.verify_goal@1"
        | "@af/calendar@1.event_status@1"
        | "@af/ledger@1.lookup_tx@1"
        | "@af/release@1.prepare@1"
        | "@af/release@1.verify_artifacts@1"
        | "@ext/af_anomaly_obs@1.scan@1"
        | "@ext/issue_sync_ref@1.fetch_status@1" => EffectClass::ReadOnly,
        "@af/git@1.apply_patch@1"
        | "@af/git@1.seal_snapshot@1"
        | "@af/media@1.mix_and_master@1"
        | "@af/media@1.generate_art@1" => EffectClass::CasMutation,
        "@std/exec@1.run@1"
        | "@std/agent@1.run@1"
        | "@std/agent@1.triage_untrusted@1"
        | "@af/bench@1.run_suite@1"
        | "@af/bench@1.run_patch@1"
        | "@af/bench@1.evaluate_delta@1" => EffectClass::SandboxExec,
        "@std/notify@1.send@1" => EffectClass::IdempotentNotify,
        _ => return None,
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PackagePolicy {
    allowed_ops: BTreeSet<String>,
    allowed_effect_classes: BTreeSet<EffectClass>,
    #[serde(default)]
    protected_paths: BTreeSet<String>,
    #[serde(default)]
    max_output_trust: Option<Trust>,
    #[serde(default)]
    allowed_attestations: BTreeSet<String>,
}

const TRUST_V1_SCHEMA: &str = "afl-trust/1";
const TRUST_V2_SCHEMA: &str = "afl-trust/2";
const TRUST_V2_DOMAIN: &[u8] = b"af:trust:v2\0";

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RollingBudgetPolicy {
    pub window_secs: u64,
    pub max_runs: u64,
    pub max_tokens: u64,
    pub max_cost_microusd: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CircuitBreakerPolicy {
    pub consecutive_failures: u32,
    #[serde(default)]
    pub consecutive_rollbacks: u32,
    pub pause_secs: u64,
    #[serde(default = "default_true")]
    pub notify_owner: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StandingAutonomyGrant {
    pub repositories: BTreeSet<String>,
    pub allowed_ops: BTreeSet<String>,
    pub ring0_protected_paths: BTreeSet<String>,
    pub allow_auto_merge: bool,
    #[serde(default)]
    pub allow_ring1_self_edit: bool,
    pub rolling_budget: RollingBudgetPolicy,
    pub circuit_breaker: CircuitBreakerPolicy,
    pub max_token_ttl_secs: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrantDelegation {
    pub authority_group: String,
    pub allowed_ops: BTreeSet<String>,
    pub max_sends: u64,
    #[serde(default)]
    pub scope_keys: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Body {
    schema: String,
    serial: i64,
    expires_at: String,
    principals: BTreeMap<String, Identity>,
    owners: OwnerGroups,
    workflows: BTreeMap<String, WorkflowPolicy>,
    packages: BTreeMap<String, PackagePolicy>,
    #[serde(default)]
    identity_directory: BTreeMap<String, String>,
    #[serde(default)]
    payee_directory: BTreeMap<String, String>,
    #[serde(default)]
    requester_delegates: BTreeMap<String, BTreeSet<String>>,
    // An absent or empty map has no grant authority and keeps the no-grants preimage.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    grants: BTreeMap<String, BTreeMap<String, GrantDelegation>>,
    // Standing Autonomy Grants are permitted strictly on afl-trust/2 (ADR-0145).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    standing_autonomy: BTreeMap<String, StandingAutonomyGrant>,
}

pub struct VerifiedTrust {
    body: Body,
    document_digest: String,
    owners: OwnerGroups,
    simulation_repositories: Vec<RepositoryCapture>,
}

/// A repository observation supplied by authenticated host admission.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryCapture {
    schema: RepositoryCaptureSchema,
    repo: String,
    base_ref: String,
    base_sha: String,
    head_sha: String,
}

#[derive(Deserialize)]
enum RepositoryCaptureSchema {
    #[serde(rename = "afl/sim-repository-capture@1")]
    V1,
}

impl VerifiedTrust {
    /// Return the canonical signing preimage used by both signature roles.
    /// `afl-trust/1` uses raw JCS bytes; `afl-trust/2` domain-separates with `af:trust:v2\0`.
    pub fn signing_bytes(text: &str) -> Result<Vec<u8>> {
        let mut table: toml::Table = toml::from_str(text).map_err(|err| err.to_string())?;
        table.remove("root_signatures");
        table.remove("policy_admin_signatures");
        let body: Body = table
            .try_into()
            .map_err(|err: toml::de::Error| err.to_string())?;
        signing_preimage(&body)
    }

    pub fn verify(
        text: &str,
        anchor: &TrustAnchor,
        revoked: &BTreeSet<String>,
        now_ms: i64,
    ) -> Result<Self> {
        let mut table: toml::Table = toml::from_str(text).map_err(|err| err.to_string())?;
        let mut proofs = |field| -> Result<Vec<Proof>> {
            table
                .remove(field)
                .ok_or_else(|| format!("missing trust signatures in {field}"))?
                .try_into()
                .map_err(|err: toml::de::Error| err.to_string())
        };
        let roots = proofs("root_signatures")?;
        let admins = proofs("policy_admin_signatures")?;
        let body: Body = table
            .try_into()
            .map_err(|err: toml::de::Error| err.to_string())?;
        let expiry = chrono::DateTime::parse_from_rfc3339(&body.expires_at)
            .map_err(|_| "invalid trust expiry")?
            .timestamp_millis();
        let supported_schema = matches!(body.schema.as_str(), TRUST_V1_SCHEMA | TRUST_V2_SCHEMA);
        if !supported_schema || body.serial <= 0 || body.serial < anchor.minimum_serial {
            return Err("invalid trust version or serial".into());
        }
        if body.schema == TRUST_V1_SCHEMA && !body.standing_autonomy.is_empty() {
            return Err("standing_autonomy requires afl-trust/2".into());
        }
        if now_ms < 0 || now_ms >= expiry {
            return Err("trust document expired".into());
        }
        let bytes = signing_preimage(&body)?;
        if anchor
            .roots
            .keys
            .keys()
            .any(|name| anchor.policy_admins.keys.contains_key(name))
        {
            return Err("trust signing roles must use distinct signers".into());
        }
        let mut anchor_keys = BTreeSet::new();
        verify_quorum(&anchor.roots, &roots, &bytes, revoked, &mut anchor_keys)?;
        verify_quorum(
            &anchor.policy_admins,
            &admins,
            &bytes,
            revoked,
            &mut anchor_keys,
        )?;

        let owners = verify_directory(&body, anchor, revoked)?;
        Ok(Self {
            body,
            document_digest: crate::digest(text.as_bytes()),
            owners,
            simulation_repositories: Vec::new(),
        })
    }

    /// Attach observations only after the caller has authenticated their containing
    /// host admission document. Suite data and connector replies cannot supply these.
    pub fn with_host_repository_captures(mut self, captures: Vec<RepositoryCapture>) -> Self {
        self.simulation_repositories = captures;
        self
    }

    pub fn schema(&self) -> &str {
        &self.body.schema
    }

    pub fn serial(&self) -> i64 {
        self.body.serial
    }

    pub fn document_digest(&self) -> &str {
        &self.document_digest
    }

    pub fn standing_autonomy(&self, workflow: &str) -> Option<&StandingAutonomyGrant> {
        self.body.standing_autonomy.get(workflow)
    }

    pub fn grant_delegation(&self, workflow: &str, name: &str) -> Option<&GrantDelegation> {
        self.body.grants.get(workflow)?.get(name)
    }

    pub fn has_repository_capture(
        &self,
        repo: &str,
        base_ref: &str,
        base_sha: &str,
        head_sha: &str,
    ) -> bool {
        self.simulation_repositories.iter().any(|capture| {
            let RepositoryCaptureSchema::V1 = capture.schema;
            capture.repo == repo
                && capture.base_ref == base_ref
                && capture.base_sha == base_sha
                && capture.head_sha == head_sha
        })
    }

    pub(crate) fn check_archive_identity(&self, digest: &str, serial: i64) -> Result<()> {
        if self.body.serial != serial || self.archive_body_digest()? != digest {
            return Err("archive trust differs from original Pin".into());
        }
        Ok(())
    }

    pub(crate) fn check_public_archive_identity(&self, body: &str, document: &str) -> Result<()> {
        if self.document_digest != document || self.archive_body_digest()? != body {
            return Err("archive trust differs from original Pin".into());
        }
        Ok(())
    }

    fn archive_body_digest(&self) -> Result<String> {
        Ok(crate::digest(&canonical(&self.body)?))
    }

    pub fn owners(&self) -> &OwnerGroups {
        &self.owners
    }

    /// Authenticate a proof from a principal admitted by this directory.
    pub fn verify_simulated_decision_signature(
        &self,
        signer: &str,
        signature: &str,
        bytes: &[u8],
    ) -> Result<()> {
        self.verify_decision_signature(signer, signature, bytes)
    }

    pub(crate) fn verify_decision_signature(
        &self,
        signer: &str,
        signature: &str,
        bytes: &[u8],
    ) -> Result<()> {
        if !self.owners.values().any(|members| members.contains(signer)) {
            return Err("decision signer is outside the authenticated owner directory".into());
        }
        verify_signature(&self.body.principals[signer].pubkey, signature, bytes)
    }

    pub(crate) fn allows_observation(&self, operation: &str) -> bool {
        self.allows_attestation(operation, "observation")
    }

    pub(crate) fn allows_attestation(&self, operation: &str, kind: &str) -> bool {
        self.operation_ceiling(operation)
            .is_ok_and(|ceiling| ceiling.allowed_attestations.contains(kind))
    }

    pub(crate) fn max_output_trust(&self, operation: &str) -> Option<Trust> {
        self.operation_ceiling(operation)
            .ok()
            .and_then(|ceiling| ceiling.max_output_trust)
    }

    pub(crate) fn allows_candidate_attribution(&self) -> bool {
        self.operation_ceiling(crate::INSPECT_CANDIDATE)
            .is_ok_and(|ceiling| {
                ceiling.allowed_attestations.contains("observation")
                    && ceiling
                        .max_output_trust
                        .is_none_or(|max| max.satisfies(Trust::VerifiedOp))
            })
    }

    /// Lower the authenticated path policy into each affected call. The ordinary
    /// decision remains valid only if the sink proves its exact diff is ordinary.
    pub(crate) fn bind_mutation_policies(&self, ir: &mut Ir) -> Result<()> {
        let Some(workflow) = self.body.workflows.get(&ir.workflow_id) else {
            // Workflow scope is checked by check_program with the rest of admission.
            return Ok(());
        };
        for opcode in ir.opcodes.iter_mut().filter(|op| op.op == "call") {
            let operation = opcode.operands["operation"]
                .as_str()
                .expect("verified operation");
            let Some(policy) = self.path_policy(workflow, operation)? else {
                continue;
            };
            opcode.operands["protected_path_policy"] = policy;
        }
        let decisions = decisions(ir);
        for call in ir.opcodes.iter().filter(|op| op.op == "call") {
            let operation = call.operands["operation"]
                .as_str()
                .expect("verified operation");
            if is_remote_mutation(operation) {
                self.check_mutation(workflow, call, deciding_call(call, &decisions), operation)
                    .map_err(|error| format!("{}: {error}", call.path))?;
            }
        }
        Ok(())
    }

    fn path_policy(&self, workflow: &WorkflowPolicy, operation: &str) -> Result<Option<Value>> {
        if !is_remote_mutation(operation) {
            return Ok(None);
        }
        let package_paths = self
            .package_policy(operation)
            .map(|policy| &policy.protected_paths);
        let paths: BTreeSet<_> = workflow
            .protected_paths
            .iter()
            .chain(package_paths.into_iter().flatten())
            .collect();
        if paths.is_empty() {
            return Ok(None);
        }
        if !matches!(operation, "@af/git@1.merge@1" | "@af/git@1.open_pr@1") {
            return Err(format!(
                "{operation} cannot prove a cumulative diff for signed path policy"
            ));
        }
        let group = workflow.protected_group.as_deref().unwrap_or("ci_owners");
        if self.owners.get(group).is_none_or(BTreeSet::is_empty) {
            return Err(format!(
                "signed protected group `{group}` has no eligible principals"
            ));
        }
        Ok(Some(json!({"patterns": paths, "require_group": group})))
    }

    fn check_mutation(
        &self,
        workflow: &WorkflowPolicy,
        call: &Opcode,
        decision: Option<&Opcode>,
        operation: &str,
    ) -> Result<()> {
        let path_policy = self
            .path_policy(workflow, operation)?
            .unwrap_or(Value::Null);
        if call.operands["protected_path_policy"] != path_policy {
            return Err("mutation lacks its signed protected path obligation".into());
        }
        if let Some(decision) = decision {
            let binding = &decision.operands["consumer_binding"];
            let args = call.operands["args"]
                .as_object()
                .expect("verified call arguments");
            if binding["op_id"] != operation
                || binding["args"]
                    .as_object()
                    .is_none_or(|bound| bound.len() != args.len())
                || args.iter().any(|(name, value)| {
                    binding["args"][name]["type"] != value["ty"]
                        || binding["args"][name]["expression"] != value["expression"]
                })
            {
                return Err("mutation lacks its exact signed decision binding".into());
            }
            self.check_decision(workflow, &decision.operands["authority"])?;
        } else {
            return Err("mutation requires a decision satisfying signed workflow policy".into());
        }
        Ok(())
    }

    /// Check signed ceilings on freshly verified instructions.
    pub fn check_program(&self, ir: &Ir, allowed_repos: Option<&[String]>) -> Result<()> {
        let workflow = self
            .body
            .workflows
            .get(&ir.workflow_id)
            .ok_or("workflow outside signed scope")?;
        if let Some(allowed_repos) = allowed_repos {
            for repo in allowed_repos {
                if !workflow.repositories.contains(repo) {
                    return Err(format!(
                        "policy.allowed_repos contains `{repo}` outside signed workflow repository scope"
                    ));
                }
            }
        }
        let bindings: BTreeMap<_, _> = ir
            .opcodes
            .iter()
            .filter(|opcode| opcode.op == "let")
            .map(|opcode| (opcode.path.as_str(), &opcode.operands["expression"]))
            .collect();
        let decisions = decisions(ir);
        for opcode in &ir.opcodes {
            let operation = match opcode.op.as_str() {
                "decide" => "@std/control@1.decide@1",
                "call" => opcode.operands["operation"]
                    .as_str()
                    .ok_or("missing verified operation")?,
                _ => continue,
            };
            if !workflow.allowed_ops.contains(operation) {
                return Err(format!(
                    "{operation} outside signed workflow scope at {}",
                    opcode.path
                ));
            }
            if let Some(repo) = opcode.operands["args"]
                .get("repo")
                .or_else(|| opcode.operands["args"].get("repo_ref"))
            {
                let mut expression = &repo["expression"];
                for _ in 0..bindings.len() {
                    let Some(next) = expression["ref"]
                        .as_str()
                        .and_then(|name| bindings.get(name))
                    else {
                        break;
                    };
                    expression = next;
                }
                if let Some(step) = expression["ref"]
                    .as_str()
                    .and_then(|name| name.strip_suffix(".verified_repo"))
                    && let Some(origin) = ir.opcodes.iter().find(|op| {
                        op.op == "call"
                            && op.path == step
                            && op.operands["operation"] == "@af/bench@1.run_suite@1"
                    })
                    && let Some(origin_repo) = origin.operands["args"].get("repo_ref")
                {
                    expression = &origin_repo["expression"];
                }
                let contained = if let Some(repo) = expression["literal"].as_str() {
                    workflow.repositories.contains(repo)
                } else {
                    allowed_repos.is_some()
                        && expression["ref"]
                            .as_str()
                            .and_then(|name| name.strip_prefix("in."))
                            .is_some_and(|name| {
                                ir.inputs.iter().any(|input| {
                                    input["name"] == name
                                        && input["within"] == "policy.allowed_repos"
                                })
                            })
                };
                if !contained {
                    return Err(format!(
                        "{operation} repository at {} is not provably within signed workflow scope",
                        opcode.path
                    ));
                }
            }
            if is_remote_mutation(operation) {
                self.check_mutation(
                    workflow,
                    opcode,
                    deciding_call(opcode, &decisions),
                    operation,
                )
                .map_err(|error| format!("{}: {error}", opcode.path))?;
            }
            let ceiling = self.operation_ceiling(operation)?;
            let completion = if opcode.op == "decide" {
                Trust::HumanSigned
            } else {
                serde_json::from_value(opcode.operands["completion"].clone())
                    .map_err(|_| "invalid verified operation completion trust")?
            };
            let (output_trust, promoted_trust) = if opcode.op == "decide" {
                (completion, None)
            } else {
                let pc: Trust = serde_json::from_value(opcode.operands["pc_entry"].clone())
                    .map_err(|_| "invalid verified operation control trust")?;
                let signature = operation.rsplit_once('.').and_then(|(package, local)| {
                    let (name, version) = local.rsplit_once('@')?;
                    catalog::operation(package, name, version)
                });
                let promoted = if let Some(signature) = signature {
                    if signature.observation
                        && !signature.verified_fields.is_empty()
                        && ceiling.allowed_attestations.contains("observation")
                    {
                        if operation == "@af/bench@1.run_suite@1" {
                            Some(Trust::VerifiedOp.meet(pc).meet(completion))
                        } else {
                            Some(Trust::VerifiedOp.meet(pc))
                        }
                    } else if !signature.attested_independent_of.is_empty()
                        && !signature.verified_fields.is_empty()
                        && ceiling
                            .allowed_attestations
                            .contains(catalog::attestation_kind(operation))
                    {
                        let non_candidate_args_trust = if !opcode.operands["endorse_with"].is_null()
                        {
                            Trust::HumanSigned
                        } else {
                            let args = opcode.operands["args"]
                                .as_object()
                                .ok_or("invalid verified operation arguments")?;
                            let mut trust = Trust::Top;
                            for (key, value) in args {
                                if signature.attested_independent_of.contains(&key.as_str()) {
                                    continue;
                                }
                                let arg_trust: Trust =
                                    serde_json::from_value(value["trust"].clone())
                                        .map_err(|_| "invalid verified argument trust")?;
                                trust = trust.meet(arg_trust);
                            }
                            trust
                        };
                        let package_ceiling = ceiling.max_output_trust.unwrap_or(Trust::Top);
                        Some(
                            Trust::VerifiedOp
                                .meet(pc)
                                .meet(package_ceiling)
                                .meet(non_candidate_args_trust),
                        )
                    } else {
                        None
                    }
                } else if operation == "@std/agent@1.triage_untrusted@1"
                    && opcode.operands["promoted_fields"]
                        .as_object()
                        .is_some_and(|fields| !fields.is_empty())
                {
                    Some(Trust::VerifiedOp.meet(pc))
                } else {
                    None
                };
                (completion.meet(pc), promoted)
            };
            if ceiling.max_output_trust.is_some_and(|max| {
                !max.satisfies(output_trust)
                    || promoted_trust.is_some_and(|promoted| !max.satisfies(promoted))
            }) {
                return Err(format!(
                    "{operation} exceeds signed output trust ceiling at {}",
                    opcode.path
                ));
            }
            if opcode.op == "decide" {
                self.check_decision(workflow, &opcode.operands["authority"])
                    .map_err(|error| format!("{}: {error}", opcode.path))?;
            }
        }
        Ok(())
    }

    fn package_policy(&self, id: &str) -> Option<&PackagePolicy> {
        let (package, _) = id.rsplit_once('.')?;
        let (namespace, _) = package.split_once('/')?;
        self.body
            .packages
            .get(package)
            .or_else(|| self.body.packages.get(&format!("{namespace}/*")))
    }

    fn operation_ceiling(&self, id: &str) -> Result<&PackagePolicy> {
        let (_, operation) = id.rsplit_once('.').ok_or("operation lacks package")?;
        let (name, _) = operation
            .rsplit_once('@')
            .ok_or("operation lacks version")?;
        let ceiling = self
            .package_policy(id)
            .ok_or_else(|| format!("{id} has no signed package ceiling"))?;
        let effect =
            effect_class(id).ok_or_else(|| format!("no signed effect classification for {id}"))?;
        if !ceiling.allowed_ops.contains(name) || !ceiling.allowed_effect_classes.contains(&effect)
        {
            return Err(format!("{id} outside signed package ceiling"));
        }
        Ok(ceiling)
    }

    fn check_decision(&self, policy: &WorkflowPolicy, authority: &Value) -> Result<()> {
        let quorum = &authority["quorum"];
        let k = quorum["k"]
            .as_u64()
            .ok_or("invalid verified decision quorum")?;
        let groups = authority["require_groups"]
            .as_array()
            .ok_or("invalid verified required groups")?;
        let all = authority["all_of_groups"]
            .as_array()
            .ok_or("invalid verified all-of groups")?;
        if quorum["group"] != policy.quorum_group
            || k < policy.minimum_quorum as u64
            || policy
                .required_groups
                .iter()
                .any(|group| !groups.contains(&Value::from(group.as_str())))
            || policy
                .all_of_groups
                .iter()
                .any(|group| !all.contains(&Value::from(group.as_str())))
            || (!policy.allow_self_approval && authority["allow_self_approval"] != false)
        {
            return Err("decision falls outside signed workflow quorum policy".into());
        }
        for group in all {
            if let Some(group) = group.as_str()
                && self.owners.get(group) != self.body.owners.get(group)
            {
                return Err(format!(
                    "all-of group `{group}` includes a revoked principal"
                ));
            }
        }
        if let Some(sole) = &policy.sole_operator {
            let members = |group: &Value| group.as_str().and_then(|name| self.owners.get(name));
            let slots = k.saturating_add(groups.len() as u64);
            let all_members = all.iter().filter_map(members).flatten().collect::<Vec<_>>();
            if slots != 1
                || !all_members.is_empty()
                || members(&quorum["group"]).is_none_or(|group| !group.contains(sole))
            {
                return Err("decision cannot be satisfied by the sole signed operator".into());
            }
        }
        Ok(())
    }
}

fn decisions(ir: &Ir) -> BTreeMap<&str, &Opcode> {
    ir.opcodes
        .iter()
        .filter(|op| op.op == "decide")
        .map(|op| (op.path.as_str(), op))
        .collect()
}

fn deciding_call<'a>(call: &Opcode, decisions: &BTreeMap<&str, &'a Opcode>) -> Option<&'a Opcode> {
    decisions
        .get(call.operands["endorse_with"]["ref"].as_str()?)
        .copied()
}

/// Enforce the compiled sink obligation before consuming the bound receipt.
/// The sink must supply independently recomputed cumulative paths for the
/// exact repository, base, head and diff digest in the consumer binding.
pub fn check_protected_paths(
    call: &Opcode,
    receipt_authority: &Value,
    verified_paths: Option<&[String]>,
) -> Result<()> {
    let policy = &call.operands["protected_path_policy"];
    if policy.is_null() {
        return Ok(());
    }
    let paths = verified_paths.ok_or("signed path policy requires a verified cumulative diff")?;
    let patterns = policy["patterns"]
        .as_array()
        .ok_or("invalid protected path patterns")?;
    let group = policy["require_group"]
        .as_str()
        .ok_or("invalid protected group")?;
    for pattern in patterns {
        let glob = path_glob(pattern.as_str().ok_or("invalid protected path pattern")?)?;
        if paths.iter().any(|path| glob.is_match(path))
            && !["require_groups", "all_of_groups"].into_iter().any(|key| {
                receipt_authority[key]
                    .as_array()
                    .is_some_and(|groups| groups.iter().any(|required| required == group))
            })
        {
            return Err(format!("protected paths require signed group `{group}`"));
        }
    }
    Ok(())
}

fn verify_directory(
    body: &Body,
    anchor: &TrustAnchor,
    revoked: &BTreeSet<String>,
) -> Result<OwnerGroups> {
    let revoked_keys = anchor
        .roots
        .keys
        .iter()
        .chain(&anchor.policy_admins.keys)
        .filter(|(name, _)| revoked.contains(*name))
        .map(|(_, key)| Ok(verifying_key(key)?.to_bytes()))
        .collect::<Result<BTreeSet<_>>>()?;
    let mut public_keys = BTreeSet::new();
    let mut principals = BTreeSet::new();
    for (name, identity) in &body.principals {
        let key = verifying_key(&identity.pubkey)?.to_bytes();
        if !name.strip_prefix("principal:").is_some_and(|name| {
            !name.is_empty()
                && name.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_.@:+-".contains(&byte)
                })
        }) {
            return Err(format!("invalid trust principal `{name}`"));
        }
        if !public_keys.insert(key) {
            return Err("public key assigned to multiple principals".into());
        }
        if !revoked.contains(name) && !revoked_keys.contains(&key) {
            principals.insert(name);
        }
    }
    for members in body
        .owners
        .values()
        .chain(body.requester_delegates.values())
    {
        if members.is_empty()
            || members
                .iter()
                .any(|name| !body.principals.contains_key(name))
        {
            return Err("empty or unresolved group or delegate principal".into());
        }
    }
    for name in body
        .identity_directory
        .values()
        .chain(body.payee_directory.values())
        .chain(body.requester_delegates.keys())
    {
        if !body.principals.contains_key(name) {
            return Err("unresolved identity directory principal".into());
        }
    }
    for policy in body.workflows.values() {
        if policy.repositories.is_empty()
            || policy.allowed_ops.is_empty()
            || policy.minimum_quorum <= 0
            || (!policy.protected_paths.is_empty() && policy.protected_group.is_none())
            || policy
                .sole_operator
                .as_ref()
                .is_some_and(|name| !principals.contains(name))
            || policy
                .required_groups
                .iter()
                .chain(&policy.all_of_groups)
                .chain(&policy.protected_group)
                .chain([&policy.quorum_group])
                .any(|name| !body.owners.contains_key(name))
        {
            return Err("invalid signed workflow scope, operator or groups".into());
        }
        check_paths(&policy.protected_paths)?;
    }
    for ceiling in body.packages.values() {
        check_paths(&ceiling.protected_paths)?;
    }
    for (workflow_id, grant) in &body.standing_autonomy {
        let Some(policy) = body.workflows.get(workflow_id) else {
            return Err(format!(
                "standing_autonomy workflow `{workflow_id}` is outside signed workflows"
            ));
        };
        if grant.repositories.is_empty()
            || !grant.repositories.is_subset(&policy.repositories)
            || grant.allowed_ops.is_empty()
            || !grant.allowed_ops.is_subset(&policy.allowed_ops)
            || grant.ring0_protected_paths.is_empty()
        {
            return Err(format!(
                "invalid standing_autonomy scope or ring0_protected_paths for `{workflow_id}`"
            ));
        }
        check_paths(&grant.ring0_protected_paths)?;
        let budget = &grant.rolling_budget;
        if budget.window_secs == 0
            || budget.max_runs == 0
            || budget.max_tokens == 0
            || budget.max_cost_microusd == 0
        {
            return Err(format!(
                "standing_autonomy rolling_budget must be strictly positive for `{workflow_id}`"
            ));
        }
        if grant.circuit_breaker.consecutive_failures == 0 || grant.circuit_breaker.pause_secs == 0
        {
            return Err(format!(
                "standing_autonomy circuit_breaker must be strictly positive for `{workflow_id}`"
            ));
        }
        if grant.max_token_ttl_secs == 0 || grant.max_token_ttl_secs > 3600 {
            return Err(format!(
                "standing_autonomy max_token_ttl_secs must be within 1..=3600 for `{workflow_id}`"
            ));
        }
    }
    Ok(body
        .owners
        .iter()
        .map(|(name, members)| {
            (
                name.clone(),
                members
                    .iter()
                    .filter(|name| principals.contains(name))
                    .cloned()
                    .collect(),
            )
        })
        .collect())
}

fn path_glob(pattern: &str) -> Result<globset::GlobMatcher> {
    globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|_| format!("invalid protected path glob `{pattern}`"))
}

fn check_paths(patterns: &BTreeSet<String>) -> Result<()> {
    for pattern in patterns {
        path_glob(pattern)?;
    }
    Ok(())
}

fn signing_preimage(body: &Body) -> Result<Vec<u8>> {
    let jcs = canonical(body)?;
    if body.schema == TRUST_V2_SCHEMA {
        let mut out = Vec::with_capacity(TRUST_V2_DOMAIN.len() + jcs.len());
        out.extend_from_slice(TRUST_V2_DOMAIN);
        out.extend_from_slice(&jcs);
        Ok(out)
    } else {
        Ok(jcs)
    }
}

/// The trust wire body contains only integral JSON numbers. JCS uses
/// UTF-16 member order and the interoperable integer range.
fn canonical(body: &Body) -> Result<Vec<u8>> {
    fn write(value: &Value, out: &mut Vec<u8>) -> Result<()> {
        match value {
            Value::Object(fields) => {
                let mut keys: Vec<_> = fields.keys().collect();
                keys.sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                out.push(b'{');
                for (index, key) in keys.into_iter().enumerate() {
                    if index != 0 {
                        out.push(b',');
                    }
                    literal(key, out)?;
                    out.push(b':');
                    write(&fields[key], out)?;
                }
                out.push(b'}');
            }
            Value::Array(items) => {
                out.push(b'[');
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        out.push(b',');
                    }
                    write(item, out)?;
                }
                out.push(b']');
            }
            Value::Number(num) if num.as_i64().is_none_or(|n| n.unsigned_abs() >= (1 << 53)) => {
                return Err("trust integer exceeds the interoperable range".into());
            }
            _ => literal(value, out)?,
        }
        Ok(())
    }

    fn literal(value: &impl Serialize, out: &mut Vec<u8>) -> Result<()> {
        serde_json::to_writer(out, value).map_err(|err| err.to_string())
    }

    let value = serde_json::to_value(body).map_err(|err| err.to_string())?;
    let mut out = Vec::new();
    write(&value, &mut out)?;
    Ok(out)
}

fn verify_quorum(
    quorum: &KeyQuorum,
    proofs: &[Proof],
    bytes: &[u8],
    revoked: &BTreeSet<String>,
    anchor_keys: &mut BTreeSet<[u8; 32]>,
) -> Result<()> {
    if quorum.threshold == 0 || quorum.threshold > quorum.keys.len() {
        return Err("invalid host trust quorum".into());
    }
    for key in quorum.keys.values() {
        if !anchor_keys.insert(verifying_key(key)?.to_bytes()) {
            return Err("trust signing roles must use distinct keys".into());
        }
    }
    let mut seen = BTreeSet::new();
    for proof in proofs {
        let key = quorum
            .keys
            .get(&proof.signer)
            .ok_or_else(|| format!("unknown trust signer `{}`", proof.signer))?;
        if revoked.contains(&proof.signer) {
            return Err(format!("revoked trust signer `{}`", proof.signer));
        }
        if !seen.insert(&proof.signer) {
            return Err("duplicate trust signer".into());
        }
        verify_signature(key, &proof.signature, bytes)?;
    }
    if seen.len() < quorum.threshold {
        return Err("trust signature threshold not met".into());
    }
    Ok(())
}

fn verifying_key(encoded: &str) -> Result<VerifyingKey> {
    let material: [u8; 32] = if let Some(hex) = encoded.strip_prefix("ed25519:") {
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err("invalid Ed25519 key".into());
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| "invalid Ed25519 key")?;
        }
        bytes
    } else if let Some(key) = encoded.strip_prefix("minisign:") {
        minisign_verify::PublicKey::from_base64(key).map_err(|_| "invalid minisign key")?;
        let bytes = STANDARD.decode(key).map_err(|_| "invalid minisign key")?;
        bytes
            .get(10..)
            .and_then(|key| key.try_into().ok())
            .ok_or("invalid minisign key")?
    } else {
        return Err("unsupported trust public key".into());
    };
    let key = VerifyingKey::from_bytes(&material).map_err(|_| "invalid trust public key")?;
    if key.is_weak()
        || key
            .to_montgomery()
            .to_edwards(material[31] >> 7)
            .is_none_or(|point| point.compress().to_bytes() != material)
    {
        return Err("weak or noncanonical trust public key".into());
    }
    Ok(key)
}

fn verify_signature(key: &str, signature: &str, bytes: &[u8]) -> Result<()> {
    const INVALID: &str = "invalid trust signature";
    if signature.len() > 4096 {
        return Err(INVALID.into());
    }
    if let Some(key) = key.strip_prefix("minisign:") {
        let signature = minisign_verify::Signature::decode(signature).map_err(|_| INVALID)?;
        return minisign_verify::PublicKey::from_base64(key)
            .map_err(|_| INVALID)?
            .verify(bytes, &signature, false)
            .map_err(|_| INVALID.into());
    }
    let signature = signature.strip_prefix("ed25519:").ok_or(INVALID)?;
    let signature = URL_SAFE_NO_PAD.decode(signature).map_err(|_| INVALID)?;
    let signature = Signature::from_slice(&signature).map_err(|_| INVALID)?;
    verifying_key(key)?
        .verify_strict(bytes, &signature)
        .map_err(|_| INVALID.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bench_trust(
        max_output_trust: Option<Trust>,
        allowed_attestations: &[&str],
    ) -> VerifiedTrust {
        let mut packages = BTreeMap::new();
        packages.insert(
            "@af/bench@1".into(),
            PackagePolicy {
                allowed_ops: ["run_suite", "run_patch", "evaluate_delta"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                allowed_effect_classes: [EffectClass::SandboxExec].into_iter().collect(),
                allowed_attestations: allowed_attestations
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                max_output_trust,
                protected_paths: BTreeSet::new(),
            },
        );
        packages.insert(
            "@std/agent@1".into(),
            PackagePolicy {
                allowed_ops: ["triage_untrusted"].into_iter().map(String::from).collect(),
                allowed_effect_classes: [EffectClass::SandboxExec].into_iter().collect(),
                allowed_attestations: BTreeSet::new(),
                max_output_trust: None,
                protected_paths: BTreeSet::new(),
            },
        );
        packages.insert(
            "@std/control@1".into(),
            PackagePolicy {
                allowed_ops: ["decide"].into_iter().map(String::from).collect(),
                allowed_effect_classes: [EffectClass::Pure].into_iter().collect(),
                allowed_attestations: BTreeSet::new(),
                max_output_trust: None,
                protected_paths: BTreeSet::new(),
            },
        );
        let mut owners = BTreeMap::new();
        owners.insert(
            "team".into(),
            ["principal:alice@acme.example".into()]
                .into_iter()
                .collect(),
        );
        let mut workflows = BTreeMap::new();
        workflows.insert(
            "bench_ceiling_test".into(),
            WorkflowPolicy {
                allowed_ops: [
                    "@af/bench@1.run_suite@1",
                    "@af/bench@1.run_patch@1",
                    "@af/bench@1.evaluate_delta@1",
                    "@std/agent@1.triage_untrusted@1",
                    "@std/control@1.decide@1",
                ]
                .into_iter()
                .map(String::from)
                .collect(),
                repositories: ["acme/af-engine"].into_iter().map(String::from).collect(),
                quorum_group: "team".into(),
                minimum_quorum: 1,
                required_groups: BTreeSet::new(),
                all_of_groups: BTreeSet::new(),
                allow_self_approval: true,
                sole_operator: None,
                protected_paths: BTreeSet::new(),
                protected_group: None,
            },
        );
        VerifiedTrust {
            body: Body {
                schema: "afl-trust/1".into(),
                serial: 1,
                expires_at: "2030-01-01T00:00:00Z".into(),
                principals: BTreeMap::new(),
                owners: owners.clone(),
                identity_directory: BTreeMap::new(),
                payee_directory: BTreeMap::new(),
                requester_delegates: BTreeMap::new(),
                packages,
                workflows,
                grants: BTreeMap::new(),
                standing_autonomy: BTreeMap::new(),
            },
            document_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            owners,
            simulation_repositories: Vec::new(),
        }
    }

    #[test]
    fn measurement_attestation_enforces_max_output_trust_ceiling() {
        let task_output_source = r#"afl 1
import "@af/bench@1" as bench
import "@af/git@1" as git
import "@std/agent@1" as ag

workflow bench_ceiling_test {
  inputs {
    objective_metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
  }
  limits {
    max_active_wall: 2h
    max_wall: 3h
  }
  step sanitized = call ag.triage_untrusted@1(
    objective_metric: in.objective_metric
    timeout: 5m
  ) with approval(policy.team, quorum: 1, expires: 10m)
  step trial = call bench.run_patch@1(
    repo_ref: "acme/af-engine"
    origin_base_sha: "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa"
    base_ref: "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa"
    patch_ref: in.patch_ref
    metric: sanitized.objective_metric
    expected_worker_fingerprint: "hw:epyc-9354-linux-x86_64:rev4"
    timeout: 25m
  )
  outputs {
    score: trial.score
    harness_integrity_digest: trial.harness_integrity_digest
  }
}"#;
        let verified_sink_source = r#"afl 1
import "@af/bench@1" as bench
import "@af/git@1" as git
import "@std/agent@1" as ag

workflow bench_ceiling_test {
  inputs {
    objective_metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
  }
  limits {
    max_active_wall: 2h
    max_wall: 3h
  }
  step sanitized = call ag.triage_untrusted@1(
    objective_metric: in.objective_metric
    timeout: 5m
  ) with approval(policy.team, quorum: 1, expires: 10m)
  step trial = call bench.run_patch@1(
    repo_ref: "acme/af-engine"
    origin_base_sha: "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa"
    base_ref: "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa"
    patch_ref: in.patch_ref
    metric: sanitized.objective_metric
    expected_worker_fingerprint: "hw:epyc-9354-linux-x86_64:rev4"
    timeout: 25m
  )
  branch trial.score < 100 {
    true => {
      step tagged = call git.tag@1(
        repo: "acme/af-engine"
        sha: "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa"
        timeout: 5m
      )
    }
    false => {}
  }
  outputs {
    score: trial.score
  }
}"#;
        let allowed_repos = vec!["acme/af-engine".to_string()];

        // When allowed_attestations includes "measurement" and max_output_trust is TaskOutput,
        // promoted measurement fields are capped at TaskOutput: consuming them at TaskOutput trust
        // compiles cleanly and passes trust admission.
        let strict_trust = bench_trust(Some(Trust::TaskOutput), &["observation", "measurement"]);
        let compiled_task_output = crate::compile_resolved(
            "ceiling.afl",
            task_output_source,
            Some(strict_trust.owners()),
            &BTreeMap::new(),
            Some(&strict_trust),
        )
        .expect("workflow consuming measurement fields at TaskOutput trust compiles cleanly");
        let outputs_op = compiled_task_output
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "outputs")
            .expect("outputs opcode");
        for output in outputs_op.operands.as_array().expect("outputs array") {
            assert_eq!(
                output["value"]["trust"], "TaskOutput",
                "promoted measurement field must be capped at TaskOutput: {output}"
            );
        }
        strict_trust
            .check_program(&compiled_task_output.ir, Some(&allowed_repos))
            .expect("capped measurement outputs pass TaskOutput trust ceiling");

        // Attempting to pass those capped measurement fields into a VerifiedOp sink is rejected.
        let diag = crate::compile_resolved(
            "ceiling_sink.afl",
            verified_sink_source,
            Some(strict_trust.owners()),
            &BTreeMap::new(),
            Some(&strict_trust),
        )
        .expect_err("TaskOutput-capped measurement fields must be rejected by VerifiedOp sink");
        assert!(
            diag.diagnostics.iter().any(|d| d.code == "E0401"),
            "expected E0401 trust error, got: {diag:?}"
        );

        // When max_output_trust is VerifiedOp, measurement fields remain VerifiedOp and pass
        // both compilation and trust admission.
        let ok_trust = bench_trust(Some(Trust::VerifiedOp), &["observation", "measurement"]);
        let compiled_task_output_ok = crate::compile_resolved(
            "ceiling.afl",
            task_output_source,
            Some(ok_trust.owners()),
            &BTreeMap::new(),
            Some(&ok_trust),
        )
        .expect("VerifiedOp ceiling compiles workflow consuming measurement fields");
        let ok_outputs = compiled_task_output_ok
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "outputs")
            .expect("outputs opcode");
        for output in ok_outputs.operands.as_array().expect("outputs array") {
            assert_eq!(
                output["value"]["trust"], "VerifiedOp",
                "VerifiedOp ceiling preserves VerifiedOp trust on measurement fields: {output}"
            );
        }
        ok_trust
            .check_program(&compiled_task_output_ok.ir, Some(&allowed_repos))
            .expect("VerifiedOp ceiling allows measurement attestation");
    }

    #[test]
    fn run_suite_observation_caps_completion_at_max_output_trust() {
        let source = r#"afl 1
import "@af/bench@1" as bench
import "@std/agent@1" as ag

workflow bench_ceiling_test {
  inputs {
    objective_metric: Identifier within policy.allowed_metrics
  }
  limits {
    max_active_wall: 2h
    max_wall: 3h
  }
  step sanitized = call ag.triage_untrusted@1(
    objective_metric: in.objective_metric
    timeout: 5m
  ) with approval(policy.team, quorum: 1, expires: 10m)
  step baseline = call bench.run_suite@1(
    repo_ref: "acme/af-engine"
    branch: "main"
    metric: sanitized.objective_metric
    timeout: 10m
  )
  outputs {
    score: baseline.score
    resolved_commit: baseline.resolved_commit
  }
}"#;
        let allowed_repos = vec!["acme/af-engine".to_string()];

        // Under max_output_trust = TaskOutput, run_suite with trusted args compiles cleanly,
        // caps both completion and promoted outputs at TaskOutput, and passes check_program.
        let strict_trust = bench_trust(Some(Trust::TaskOutput), &["observation"]);
        let compiled = crate::compile_resolved(
            "run_suite_ceiling.afl",
            source,
            Some(strict_trust.owners()),
            &BTreeMap::new(),
            Some(&strict_trust),
        )
        .expect("run_suite with trusted args compiles cleanly under TaskOutput ceiling");
        let run_suite_call = compiled
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "call" && op.operands["operation"] == "@af/bench@1.run_suite@1")
            .expect("run_suite call opcode");
        assert_eq!(
            run_suite_call.operands["completion"], "TaskOutput",
            "run_suite completion must be capped at package max_output_trust"
        );
        let outputs_op = compiled
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "outputs")
            .expect("outputs opcode");
        for output in outputs_op.operands.as_array().expect("outputs array") {
            assert_eq!(
                output["value"]["trust"], "TaskOutput",
                "run_suite promoted field must be capped at TaskOutput: {output}"
            );
        }
        strict_trust
            .check_program(&compiled.ir, Some(&allowed_repos))
            .expect("TaskOutput-capped run_suite passes VerifiedTrust::check_program");

        // Under max_output_trust = VerifiedOp, run_suite completion and promoted outputs stay VerifiedOp.
        let ok_trust = bench_trust(Some(Trust::VerifiedOp), &["observation"]);
        let compiled_ok = crate::compile_resolved(
            "run_suite_ceiling.afl",
            source,
            Some(ok_trust.owners()),
            &BTreeMap::new(),
            Some(&ok_trust),
        )
        .expect("run_suite compiles cleanly under VerifiedOp ceiling");
        let run_suite_call_ok = compiled_ok
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "call" && op.operands["operation"] == "@af/bench@1.run_suite@1")
            .expect("run_suite call opcode");
        assert_eq!(
            run_suite_call_ok.operands["completion"], "VerifiedOp",
            "VerifiedOp ceiling preserves VerifiedOp completion on run_suite"
        );
        ok_trust
            .check_program(&compiled_ok.ir, Some(&allowed_repos))
            .expect("VerifiedOp ceiling allows run_suite observation");
    }
}
