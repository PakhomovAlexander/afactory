//! Offline RC1 simulation over the verified AFL identity IR.
use std::collections::{BTreeMap, BTreeSet};

use afl_ir::trust::VerifiedTrust;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod engine;
mod values;

pub use engine::cost::{AttemptCost, ProviderCosts};

type Object = BTreeMap<String, Value>;
type Result<T> = std::result::Result<T, Failure>;

#[derive(Debug, Serialize)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

fn fail(code: &'static str, message: impl Into<String>) -> Failure {
    Failure {
        code,
        message: message.into(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    schema: SuiteSchema,
    pub scenario: String,
    mocks_mode: Mode,
    policy: Object,
    trust: Trust,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
enum SuiteSchema {
    #[serde(rename = "afl/sim-suite@1")]
    V1,
    #[serde(rename = "afl/sim-suite@2")]
    V2,
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Strict,
    Permissive,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trust {
    owners: afl_ir::OwnerGroups,
    #[serde(default)]
    identity_directory: BTreeMap<String, String>,
    #[serde(default)]
    payee_directory: BTreeMap<String, String>,
    #[serde(default)]
    grant_delegations: BTreeMap<String, Delegation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delegation {
    #[serde(rename = "authority_group")]
    _authority_group: String,
    #[serde(rename = "allowed_ops")]
    _allowed_ops: Vec<String>,
    #[serde(rename = "max_sends")]
    _max_sends: u64,
    #[serde(rename = "scope_keys")]
    _scope_keys: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    run_meta: RunMeta,
    inputs: Object,
    #[serde(deserialize_with = "unique_mocks")]
    mocks: BTreeMap<String, Mock>,
    expect: Expect,
    #[serde(
        default,
        rename = "bytestore_fixtures",
        deserialize_with = "present_fixture_map"
    )]
    _bytestore_fixtures: Option<Object>,
    #[serde(default, deserialize_with = "present_fixture_map")]
    cumulative_diff_proofs: Option<Object>,
}

fn present_fixture_map<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Object>, D::Error> {
    Object::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunMeta {
    started_by: String,
    requested_by: Option<String>,
    requester_attestation: Option<Attestation>,
    start_time: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attestation {
    nonce: String,
    verified: bool,
    status: Option<AttestationStatus>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum AttestationStatus {
    Ok,
    Missing,
    Stale,
    Replayed,
}

#[derive(Deserialize)]
struct Mock {
    expect_input: Option<Object>,
    expect_mounts: Option<Object>,
    latency_ms: Option<u64>,
    present: Option<bool>,
    value: Option<Value>,
    decision: Option<String>,
    signers: Option<Vec<String>>,
    bound_payload_digest: Option<String>,
    decision_proof: Option<DecisionProof>,
    error: Option<String>,
    #[serde(flatten)]
    fields: Object,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionProof {
    schema: DecisionProofSchema,
    signatures: BTreeMap<String, String>,
}

#[derive(Deserialize)]
enum DecisionProofSchema {
    #[serde(rename = "afl/sim-decision-proof@2")]
    V2,
}

fn unique_mocks<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, Mock>, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = BTreeMap<String, Mock>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of unique StepPath selectors")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> std::result::Result<Self::Value, M::Error> {
            let mut entries = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, Mock>()? {
                if entries.insert(key.clone(), value).is_some() {
                    return Err(serde::de::Error::custom(format!("duplicate mock {key}")));
                }
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(Visitor)
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Succeeded,
    Cancelled,
    Escalated,
    Failed,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Reason {
    DecideExpired,
    DecideExpiredShortQuorum,
    DecideExcludedAndExpired,
    DecideUnsatisfiableEscalated,
    MaxQuarantineExceeded,
    MonitorExhausted,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expect {
    status: Status,
    reason: Option<Reason>,
    error_code: Option<String>,
    outputs: Option<Object>,
    audited_dropped_signers: Option<BTreeMap<String, Vec<String>>>,
    valid_quorum_count: Option<u64>,
    events_observed: Option<Vec<String>>,
    derived_for_batch: Option<Object>,
    within_grant_limit: Option<bool>,
}

#[derive(Default, Serialize)]
struct Counts {
    effect_calls: u64,
    remote_mutations: u64,
    receipts_consumed: u64,
    agent_attempts: u64,
    fault_reconciliations: u64,
}

#[derive(Serialize)]
struct Event {
    sequence: usize,
    boot_ms: u64,
    step: String,
    kind: &'static str,
}

#[derive(Serialize)]
pub struct CaseReport {
    name: String,
    seed: u64,
    pub passed: bool,
    status: Status,
    reason: Option<Reason>,
    error_code: Option<String>,
    detail: Option<String>,
    outputs: Object,
    counts: Counts,
    cost: engine::cost::CostReport,
    boot_ms: u64,
    utc_ms: i64,
    active_ms: u64,
    audited_dropped_signers: BTreeMap<String, Vec<String>>,
    valid_quorum_count: u64,
    events: Vec<Event>,
    failures: Vec<Failure>,
}

impl Suite {
    pub fn parse(source: &str) -> Result<Self> {
        let suite: Self = serde_json::from_str(source).map_err(|e| fail("E0801", e.to_string()))?;
        if matches!(suite.schema, SuiteSchema::V1)
            && suite
                .cases
                .iter()
                .any(|case| case.cumulative_diff_proofs.is_some())
        {
            return Err(fail(
                "E0801",
                "cumulative_diff_proofs requires afl/sim-suite@2",
            ));
        }
        for case in &suite.cases {
            if let Some(fixtures) = &case.cumulative_diff_proofs {
                engine::cumulative_diff::validate_fixtures(fixtures)?;
            }
        }
        for (key, value) in &suite.policy {
            let is_path_or_allowlist = value.is_string()
                || value
                    .as_array()
                    .is_some_and(|items| items.iter().all(serde_json::Value::is_string));
            let valid = match key.as_str() {
                "max_dev_rounds" | "max_research_experiments" => value.is_i64(),
                _ => value.is_i64() || is_path_or_allowlist,
            };
            if !valid {
                return Err(fail(
                    "E0801",
                    format!("invalid simulated policy bound {key}"),
                ));
            }
        }
        let mut names = BTreeSet::new();
        if suite.cases.is_empty()
            || suite
                .cases
                .iter()
                .any(|case| case.name.is_empty() || !names.insert(&case.name))
        {
            return Err(fail("E0801", "cases must have unique, nonempty names"));
        }
        if !suite.trust.grant_delegations.is_empty() {
            return Err(fail("E0801", "grant simulation is beyond RC1"));
        }
        for principal in suite
            .trust
            .owners
            .values()
            .flatten()
            .chain(suite.trust.identity_directory.values())
            .chain(suite.trust.payee_directory.values())
        {
            if !values::principal(principal) {
                return Err(fail("E0801", format!("invalid principal {principal}")));
            }
        }
        Ok(suite)
    }

    /// Check concrete simulation bounds using the ordinary source package loader.
    pub fn check_policy(&self, source: &afl_ir::package::LoadedSource) -> Result<()> {
        for (key, value) in &self.policy {
            if let Some(value) = value.as_i64() {
                source
                    .check_policy_integer(key, value)
                    .map_err(|error| fail("E0801", error))?;
            }
        }
        Ok(())
    }

    pub fn allowed_repositories(&self) -> Result<Option<Vec<String>>> {
        self.policy
            .get("allowed_repos")
            .map(|repos| {
                repos
                    .as_array()
                    .ok_or_else(|| fail("E0801", "invalid allowed_repos"))?
                    .iter()
                    .map(|repo| {
                        repo.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| fail("E0801", "invalid allowed_repos entry"))
                    })
                    .collect()
            })
            .transpose()
    }

    /// Supply values from an admitted offline policy. The caller checks repository
    /// scope separately, since a suite may narrow the file's repository allowlist.
    pub fn apply_offline_policy(&mut self, policy: BTreeMap<String, Value>) -> Result<()> {
        for (key, value) in &policy {
            if key != "allowed_repos"
                && self
                    .policy
                    .get(key)
                    .is_some_and(|simulated| simulated != value)
            {
                return Err(fail(
                    "E0801",
                    format!("suite policy.{key} conflicts with --policy"),
                ));
            }
        }
        for (key, value) in policy {
            self.policy.entry(key).or_insert(value);
        }
        Ok(())
    }

    pub fn run_with_trust(
        &self,
        ir: &afl_ir::Ir,
        seed: u64,
        faults: bool,
        costs: ProviderCosts<'_>,
        trust: &VerifiedTrust,
    ) -> Result<Vec<CaseReport>> {
        trust
            .check_program(ir, self.allowed_repositories()?.as_deref())
            .map_err(|error| fail("E0401", error))?;
        Ok(self.run_cases(ir, seed, faults, costs, Some(trust)))
    }

    pub fn run(&self, ir: &afl_ir::Ir, seed: u64, faults: bool) -> Vec<CaseReport> {
        self.run_with_costs(ir, seed, faults, ProviderCosts::LocalMocks)
    }

    pub fn run_with_costs(
        &self,
        ir: &afl_ir::Ir,
        seed: u64,
        faults: bool,
        costs: ProviderCosts<'_>,
    ) -> Vec<CaseReport> {
        self.run_cases(ir, seed, faults, costs, None)
    }

    fn run_cases(
        &self,
        ir: &afl_ir::Ir,
        seed: u64,
        faults: bool,
        costs: ProviderCosts<'_>,
        trust: Option<&VerifiedTrust>,
    ) -> Vec<CaseReport> {
        let plan = engine::Plan::new(ir);
        self.cases
            .iter()
            .map(|case| plan.run(self, case, seed, faults, costs, trust))
            .collect()
    }
}

impl CaseReport {
    fn assert(&mut self, expect: &Expect) {
        let events: Vec<_> = self.events.iter().map(|ev| ev.kind).collect();
        let matches = [
            ("status", expect.status == self.status),
            (
                "reason",
                expect.reason.is_none() || expect.reason == self.reason,
            ),
            (
                "error_code",
                expect.error_code.is_none() || expect.error_code == self.error_code,
            ),
            (
                "outputs",
                expect
                    .outputs
                    .as_ref()
                    .is_none_or(|v| values::subset(v, &self.outputs)),
            ),
            (
                "audited_dropped_signers",
                expect
                    .audited_dropped_signers
                    .as_ref()
                    .is_none_or(|v| v == &self.audited_dropped_signers),
            ),
            (
                "valid_quorum_count",
                expect
                    .valid_quorum_count
                    .is_none_or(|v| v == self.valid_quorum_count),
            ),
            (
                "events_observed",
                expect
                    .events_observed
                    .as_ref()
                    .is_none_or(|v| v.iter().all(|event| events.contains(&event.as_str()))),
            ),
            (
                "derived_for_batch (beyond RC1)",
                expect.derived_for_batch.is_none(),
            ),
            (
                "within_grant_limit (beyond RC1)",
                expect.within_grant_limit.is_none(),
            ),
        ];
        for (field, ok) in matches {
            if !ok {
                self.failures
                    .push(fail("E0804", format!("expect.{field} did not match")));
            }
        }
        self.passed = self.failures.is_empty();
    }
}

impl CaseReport {
    pub fn paid_budget_verified(&self) -> bool {
        self.cost.paid_budget_verified
    }

    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    pub fn failure_summary(&self) -> String {
        format!(
            "{} (seed {}): {}",
            self.name,
            self.seed,
            self.failures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )
    }
}

/// Describe the mock slots in verified IR, including loop wildcard selectors.
pub fn scaffold(ir: &afl_ir::Ir) -> Object {
    engine::scaffold(ir)
}
