use super::encoding::{canonical, hash, identifier, principal};
use super::{Error, Result};
use afl_ir::trust::{EffectClass, StandingAutonomyGrant, effect_class};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ed25519_dalek::{Signature, VerifyingKey};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const TRUST_V1_SCHEMA: &str = "afl-trust/1";
const TRUST_V2_SCHEMA: &str = "afl-trust/2";
const TRUST_V2_DOMAIN: &[u8] = b"af:trust:v2\0";

/// Root of admission provisioned by the host independently of the Pin and repository.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustAnchor {
    pub minimum_serial: i64,
    pub roots: KeyQuorum,
    pub policy_admins: KeyQuorum,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyQuorum {
    pub threshold: usize,
    pub keys: BTreeMap<String, String>,
}

/// An offline detached signature over the complete canonical preimage.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub signer: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowPolicy {
    pub repositories: BTreeSet<String>,
    pub allowed_ops: BTreeSet<String>,
    pub allow_self_approval: bool,
    /// Where specified, the sole principal permitted to approve this workflow.
    pub sole_operator: Option<String>,
    pub quorum_group: String,
    pub minimum_quorum: i64,
    pub required_groups: BTreeSet<String>,
    #[serde(default)]
    pub all_of_groups: BTreeSet<String>,
    pub protected_group: Option<String>,
    pub protected_paths: BTreeSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    pubkey: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackagePolicy {
    allowed_ops: BTreeSet<String>,
    allowed_effect_classes: BTreeSet<EffectClass>,
    #[serde(default)]
    protected_paths: BTreeSet<String>,
    #[serde(default)]
    max_output_trust: Option<String>,
    #[serde(default)]
    allowed_attestations: BTreeSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    schema: String,
    serial: i64,
    expires_at: String,
    principals: BTreeMap<String, Identity>,
    owners: BTreeMap<String, BTreeSet<String>>,
    workflows: BTreeMap<String, WorkflowPolicy>,
    packages: BTreeMap<String, PackagePolicy>,
    #[serde(default)]
    identity_directory: BTreeMap<String, String>,
    #[serde(default)]
    payee_directory: BTreeMap<String, String>,
    /// Service-key IDs must also resolve to keys in the principal directory.
    #[serde(default)]
    requester_delegates: BTreeMap<String, BTreeSet<String>>,
    // An absent or empty map has no grant authority and keeps the no-grants preimage.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    grants: BTreeMap<String, BTreeMap<String, afl_ir::trust::GrantDelegation>>,
    // Standing Autonomy Grants are permitted strictly on afl-trust/2 (ADR-0145).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    standing_autonomy: BTreeMap<String, StandingAutonomyGrant>,
}

#[derive(Clone)]
pub struct VerifiedTrust {
    body: Body,
    pub(super) digest: String,
    expires_at_ms: i64,
    verified_signers: BTreeSet<String>,
    protected: BTreeMap<String, Vec<GlobMatcher>>,
    package_protected: BTreeMap<String, Vec<GlobMatcher>>,
    ring0_protected: BTreeMap<String, Vec<GlobMatcher>>,
}

fn decode_document(toml: &str) -> Result<(Body, Vec<Proof>, Vec<Proof>)> {
    let mut value: toml::Table = toml::from_str(toml)?;
    let mut proofs = |field| -> Result<Vec<Proof>> {
        Ok(value
            .remove(field)
            .ok_or(Error::Trust("missing trust signatures"))?
            .try_into()?)
    };
    let roots = proofs("root_signatures")?;
    let admins = proofs("policy_admin_signatures")?;
    Ok((toml::Value::Table(value).try_into()?, roots, admins))
}

impl VerifiedTrust {
    pub fn grant_delegation(
        &self,
        workflow: &str,
        name: &str,
    ) -> Option<&afl_ir::trust::GrantDelegation> {
        self.body.grants.get(workflow)?.get(name)
    }

    /// Show the exact signing bytes of a trust document. This does not admit it.
    pub fn signing_bytes(toml: &str) -> Result<Vec<u8>> {
        let mut value: toml::Table = toml::from_str(toml)?;
        value.remove("root_signatures");
        value.remove("policy_admin_signatures");
        let body: Body = toml::Value::Table(value).try_into()?;
        signing_preimage(&body)
    }

    pub fn verify(toml: &str, anchor: &TrustAnchor, now_ms: i64) -> Result<Self> {
        let (body, root_proofs, admin_proofs) = decode_document(toml)?;
        let expiry = chrono::DateTime::parse_from_rfc3339(&body.expires_at)
            .map_err(|_| Error::Trust("invalid trust expiry"))?
            .timestamp_millis();
        let supported_schema = matches!(body.schema.as_str(), TRUST_V1_SCHEMA | TRUST_V2_SCHEMA);
        if !supported_schema
            || body.serial < anchor.minimum_serial
            || body.serial <= 0
            || now_ms < 0
            || now_ms >= expiry
        {
            return Err(Error::Trust("invalid trust version, serial or expiry"));
        }
        if body.schema == TRUST_V1_SCHEMA && !body.standing_autonomy.is_empty() {
            return Err(Error::Trust("standing_autonomy requires afl-trust/2"));
        }
        let bytes = signing_preimage(&body)?;
        let mut verified_signers = BTreeSet::new();
        root_quorum(&anchor.roots, &root_proofs, &bytes, &mut verified_signers)?;
        root_quorum(
            &anchor.policy_admins,
            &admin_proofs,
            &bytes,
            &mut verified_signers,
        )?;
        let mut keys = BTreeSet::new();
        for (name, identity) in &body.principals {
            principal(name)?;
            if !keys.insert(key_material(&identity.pubkey)?) {
                return Err(Error::Trust("public key assigned to multiple principals"));
            }
        }
        for (group, members) in &body.owners {
            identifier(group)?;
            if members.is_empty() {
                return Err(Error::Trust("empty owner group"));
            }
        }
        for members in body
            .owners
            .values()
            .chain(body.requester_delegates.values())
        {
            if members
                .iter()
                .any(|name| !body.principals.contains_key(name))
            {
                return Err(Error::Trust("unresolved group or delegate principal"));
            }
        }
        for name in body
            .identity_directory
            .values()
            .chain(body.payee_directory.values())
            .chain(body.requester_delegates.keys())
        {
            if !body.principals.contains_key(name) {
                return Err(Error::Trust("unresolved identity directory principal"));
            }
        }
        let mut protected = BTreeMap::new();
        for (workflow, policy) in &body.workflows {
            identifier(workflow)?;
            if policy.repositories.is_empty()
                || policy.allowed_ops.is_empty()
                || (!policy.protected_paths.is_empty() && policy.protected_group.is_none())
                || policy.minimum_quorum <= 0
                || policy
                    .required_groups
                    .iter()
                    .chain(&policy.protected_group)
                    .chain(&policy.all_of_groups)
                    .chain(std::iter::once(&policy.quorum_group))
                    .any(|group| !body.owners.contains_key(group))
            {
                return Err(Error::Trust("invalid workflow scope or groups"));
            }
            if let Some(operator) = &policy.sole_operator {
                if !body.principals.contains_key(operator) {
                    return Err(Error::Trust("unresolved sole operator"));
                }
            }
            protected.insert(workflow.clone(), compile_paths(&policy.protected_paths)?);
        }
        let package_protected = body
            .packages
            .iter()
            .map(|(name, policy)| Ok((name.clone(), compile_paths(&policy.protected_paths)?)))
            .collect::<Result<_>>()?;
        let mut ring0_protected = BTreeMap::new();
        for (workflow, grant) in &body.standing_autonomy {
            let Some(policy) = body.workflows.get(workflow) else {
                return Err(Error::Trust(
                    "standing_autonomy workflow outside signed workflows",
                ));
            };
            if grant.repositories.is_empty()
                || !grant.repositories.is_subset(&policy.repositories)
                || grant.allowed_ops.is_empty()
                || !grant.allowed_ops.is_subset(&policy.allowed_ops)
                || grant.ring0_protected_paths.is_empty()
                || grant.rolling_budget.window_secs == 0
                || grant.rolling_budget.max_runs == 0
                || grant.rolling_budget.max_tokens == 0
                || grant.rolling_budget.max_cost_microusd == 0
                || grant.circuit_breaker.consecutive_failures == 0
                || grant.circuit_breaker.pause_secs == 0
                || grant.max_token_ttl_secs == 0
                || grant.max_token_ttl_secs > 3600
            {
                return Err(Error::Trust("invalid standing_autonomy grant policy"));
            }
            ring0_protected.insert(
                workflow.clone(),
                compile_paths(&grant.ring0_protected_paths)?,
            );
        }
        Ok(Self {
            digest: hash(&bytes),
            body,
            expires_at_ms: expiry,
            verified_signers,
            protected,
            package_protected,
            ring0_protected,
        })
    }

    pub fn schema(&self) -> &str {
        &self.body.schema
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn serial(&self) -> i64 {
        self.body.serial
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.expires_at_ms
    }

    pub fn verified_signers(&self) -> &BTreeSet<String> {
        &self.verified_signers
    }

    pub fn standing_autonomy(&self, workflow: &str) -> Option<&StandingAutonomyGrant> {
        self.body.standing_autonomy.get(workflow)
    }

    pub fn standing_grant_digest(&self, workflow: &str) -> Result<Option<String>> {
        let Some(grant) = self.body.standing_autonomy.get(workflow) else {
            return Ok(None);
        };
        let payload = serde_json::json!({
            "schema": "afl/standing-grant-subject@1",
            "trust_digest": self.digest,
            "trust_serial": self.body.serial,
            "workflow": workflow,
            "grant": grant,
        });
        Ok(Some(hash(&canonical(&payload)?)))
    }

    pub fn touches_ring0_paths(
        &self,
        workflow: &str,
        paths: &[String],
    ) -> Result<BTreeSet<String>> {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let ring0_globs = self
            .ring0_protected
            .get(workflow)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let workflow_globs = self
            .protected
            .get(workflow)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        Ok(paths
            .iter()
            .filter(|path| {
                let decoded = af_contracts::decode_path(path);
                ring0_globs
                    .iter()
                    .chain(workflow_globs.iter())
                    .any(|glob| glob.is_match(OsStr::from_bytes(&decoded)))
            })
            .cloned()
            .collect())
    }

    pub fn owners(&self) -> &afl_ir::OwnerGroups {
        &self.body.owners
    }

    pub fn check_workflow(&self, workflow: &str) -> Result<()> {
        if !self.body.workflows.contains_key(workflow) {
            return Err(Error::Trust("workflow outside signed scope"));
        }
        Ok(())
    }

    pub fn repository(&self, workflow: &str, requested: Option<&str>) -> Result<String> {
        let policy = self
            .body
            .workflows
            .get(workflow)
            .ok_or(Error::Trust("workflow outside signed scope"))?;
        if let Some(requested) = requested {
            self.workflow(workflow, requested)?;
            return Ok(requested.into());
        }
        if policy.repositories.len() != 1 {
            return Err(Error::Trust("run requires an exact repository input"));
        }
        Ok(policy.repositories.first().expect("one repository").clone())
    }

    pub(super) fn live(&self, now_ms: i64) -> Result<()> {
        if now_ms < 0 || now_ms >= self.expires_at_ms {
            return Err(Error::Trust("trust expired"));
        }
        Ok(())
    }

    pub(crate) fn workflow(&self, workflow: &str, repository: &str) -> Result<&WorkflowPolicy> {
        self.body
            .workflows
            .get(workflow)
            .filter(|policy| policy.repositories.contains(repository))
            .ok_or(Error::Trust("workflow or repository outside signed scope"))
    }

    /// Check the workflow allowlist for an operation the host is about to run.
    pub fn allows_workflow_operation(
        &self,
        workflow: &str,
        repository: &str,
        operation: &str,
    ) -> Result<bool> {
        Ok(self
            .workflow(workflow, repository)?
            .allowed_ops
            .contains(operation))
    }

    pub(crate) fn groups(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.body.owners
    }

    pub(super) fn group(&self, group: &str) -> Result<&BTreeSet<String>> {
        self.body
            .owners
            .get(group)
            .ok_or(Error::Trust("unresolved authority group"))
    }

    pub fn known(&self, name: &str) -> bool {
        self.body.principals.contains_key(name)
    }

    pub(crate) fn principal_key_matches(&self, name: &str, key: &str) -> Result<bool> {
        let principal = self
            .body
            .principals
            .get(name)
            .ok_or(Error::Trust("unresolved signing principal"))?;
        Ok(key_material(&principal.pubkey)? == key_material(key)?)
    }

    pub fn verify_principal(&self, proof: &Proof, bytes: &[u8]) -> Result<()> {
        let key = &self
            .body
            .principals
            .get(&proof.signer)
            .ok_or(Error::Trust("unresolved signing principal"))?
            .pubkey;
        verify_signature(key, &proof.signature, bytes)
    }

    pub(super) fn can_request(&self, principal: &str, signer: &str) -> bool {
        principal == signer
            || self
                .body
                .requester_delegates
                .get(principal)
                .is_some_and(|delegates| delegates.contains(signer))
    }

    fn package<'a>(&self, op_id: &'a str) -> Result<(&str, &PackagePolicy, &'a str)> {
        let (package, operation) = op_id
            .rsplit_once('.')
            .ok_or(Error::Trust("operation lacks package"))?;
        let (namespace, _) = package
            .split_once('/')
            .ok_or(Error::Trust("operation lacks package namespace"))?;
        let (operation, _) = operation
            .split_once('@')
            .ok_or(Error::Trust("operation lacks version"))?;
        let wildcard = format!("{namespace}/*");
        let (name, policy) = self
            .body
            .packages
            .get_key_value(package)
            .or_else(|| self.body.packages.get_key_value(&wildcard))
            .ok_or(Error::Trust("operation has no signed package ceiling"))?;
        Ok((name, policy, operation))
    }

    pub(crate) fn check_operation(&self, op_id: &str) -> Result<()> {
        let (_, ceiling, operation) = self.package(op_id)?;
        if !ceiling.allowed_ops.contains(operation)
            || (matches!(
                op_id,
                super::STRUCTURAL_DECISION_OP | afl_ir::ISSUE_GRANT_OP
            ) && !ceiling.allowed_effect_classes.contains(&EffectClass::Pure))
            || (afl_ir::is_remote_mutation(op_id)
                && !ceiling
                    .allowed_effect_classes
                    .contains(&EffectClass::ReconcilableMutation))
        {
            return Err(Error::Trust("operation outside signed package ceiling"));
        }
        Ok(())
    }

    /// Require the signed package to admit the operation name and its execution effect class.
    pub fn check_execution_operation(&self, op_id: &str) -> Result<()> {
        let (_, ceiling, _) = self.package(op_id)?;
        self.check_operation(op_id)?;
        let effect = effect_class(op_id).ok_or(Error::Trust(
            "operation has no admitted execution effect class",
        ))?;
        if !ceiling.allowed_effect_classes.contains(&effect) {
            return Err(Error::Trust("effect class outside signed package ceiling"));
        }
        Ok(())
    }

    pub(crate) fn protected_paths(
        &self,
        workflow: &str,
        op_id: &str,
        paths: &[String],
    ) -> Result<BTreeSet<String>> {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let (package, _, _) = self.package(op_id)?;
        let workflow_globs = self
            .protected
            .get(workflow)
            .ok_or(Error::Trust("unknown workflow for protected paths"))?;
        Ok(paths
            .iter()
            .filter(|path| {
                let decoded = af_contracts::decode_path(path);
                workflow_globs
                    .iter()
                    .chain(&self.package_protected[package])
                    .any(|glob| glob.is_match(OsStr::from_bytes(&decoded)))
            })
            .cloned()
            .collect())
    }

    /// Resolve a platform login through the signed identity directory.
    pub fn resolve_github(&self, login: &str) -> Result<&str> {
        self.body
            .identity_directory
            .get(&format!("github:{}", login.to_ascii_lowercase()))
            .map(String::as_str)
            .ok_or(Error::Trust("unmapped GitHub identity"))
    }

    /// Check whether any of the given repository-relative paths match the signed
    /// workflow or package protected-path patterns for `op_id`.
    pub fn touches_protected_paths(
        &self,
        workflow: &str,
        op_id: &str,
        paths: &[String],
    ) -> Result<bool> {
        self.protected(workflow, op_id, paths)
    }

    pub(super) fn protected(&self, workflow: &str, op_id: &str, paths: &[String]) -> Result<bool> {
        Ok(!self.protected_paths(workflow, op_id, paths)?.is_empty())
    }
}

fn compile_paths(patterns: &BTreeSet<String>) -> Result<Vec<GlobMatcher>> {
    patterns
        .iter()
        .map(|path| {
            GlobBuilder::new(path)
                .literal_separator(true)
                .backslash_escape(false)
                .build()
                .map(|glob| glob.compile_matcher())
                .map_err(|_| Error::Trust("invalid protected path glob"))
        })
        .collect()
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

fn root_quorum(
    quorum: &KeyQuorum,
    proofs: &[Proof],
    bytes: &[u8],
    verified_signers: &mut BTreeSet<String>,
) -> Result<()> {
    let distinct = quorum
        .keys
        .values()
        .map(|key| key_material(key))
        .collect::<Result<BTreeSet<_>>>()?;
    if quorum.threshold == 0
        || quorum.threshold > distinct.len()
        || distinct.len() != quorum.keys.len()
    {
        return Err(Error::Trust("invalid host quorum"));
    }
    let mut seen = BTreeSet::new();
    for proof in proofs {
        let key = quorum
            .keys
            .get(&proof.signer)
            .ok_or(Error::Trust("unknown trust signer"))?;
        if !seen.insert(&proof.signer) {
            return Err(Error::Trust("duplicate trust signer"));
        }
        verify_signature(key, &proof.signature, bytes)?;
        verified_signers.insert(proof.signer.clone());
    }
    if seen.len() < quorum.threshold {
        return Err(Error::Trust("trust signature threshold not met"));
    }
    Ok(())
}

fn key_material(encoded: &str) -> Result<[u8; 32]> {
    let material = if let Some(key) = encoded.strip_prefix("ed25519:") {
        if key.len() != 64
            || !key
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(Error::Trust("invalid Ed25519 key"));
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&key[index * 2..index * 2 + 2], 16)
                .map_err(|_| Error::Trust("invalid Ed25519 key"))?;
        }
        bytes
    } else if let Some(key) = encoded.strip_prefix("minisign:") {
        minisign_verify::PublicKey::from_base64(key)
            .map_err(|_| Error::Trust("invalid minisign key"))?;
        let bytes = STANDARD
            .decode(key)
            .map_err(|_| Error::Trust("invalid minisign key"))?;
        bytes
            .get(10..)
            .and_then(|key| key.try_into().ok())
            .ok_or(Error::Trust("invalid minisign key"))?
    } else {
        return Err(Error::Trust("unsupported public key"));
    };
    let key =
        VerifyingKey::from_bytes(&material).map_err(|_| Error::Trust("invalid public key"))?;
    if key.is_weak() {
        return Err(Error::Trust("weak public key"));
    }
    // Compare compressed point encodings across minisign and raw Ed25519.
    // Reject encodings which do not round-trip to a canonical point.
    if key
        .to_montgomery()
        .to_edwards(material[31] >> 7)
        .is_none_or(|point| point.compress().to_bytes() != material)
    {
        return Err(Error::Trust("noncanonical public key"));
    }
    Ok(material)
}

pub(crate) fn verify_signature(key: &str, signature: &str, bytes: &[u8]) -> Result<()> {
    if signature.len() > 4096 {
        return Err(Error::Signature);
    }
    if let Some(key) = key.strip_prefix("minisign:") {
        let proof = minisign_verify::Signature::decode(signature).map_err(|_| Error::Signature)?;
        return minisign_verify::PublicKey::from_base64(key)
            .map_err(|_| Error::Signature)?
            .verify(bytes, &proof, false)
            .map_err(|_| Error::Signature);
    }
    let signature = signature.strip_prefix("ed25519:").ok_or(Error::Signature)?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| Error::Signature)?;
    let key = VerifyingKey::from_bytes(&key_material(key)?).map_err(|_| Error::Signature)?;
    let signature = Signature::from_slice(&signature).map_err(|_| Error::Signature)?;
    key.verify_strict(bytes, &signature)
        .map_err(|_| Error::Signature)
}
