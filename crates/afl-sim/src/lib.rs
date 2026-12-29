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
    #[serde(rename = "schema")]
    _schema: SuiteSchema,
    pub scenario: String,
    mocks_mode: Mode,
    policy: Object,
    trust: Trust,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
enum SuiteSchema {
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
    authority_group: String,
    allowed_ops: Vec<String>,
    max_sends: u64,
    scope_keys: Vec<String>,
}

impl Delegation {
    fn allows(&self, operation: &str) -> bool {
        self.allowed_ops.iter().any(|allowed| {
            allowed == operation
                || operation
                    .strip_suffix("@1")
                    .is_some_and(|base| allowed == base)
        })
    }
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
    expect_filesystem: Option<Object>,
    latency_ms: Option<u64>,
    present: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_present_value")]
    value: Option<Value>,
    decision: Option<String>,
    signers: Option<Vec<String>>,
    bound_payload_digest: Option<String>,
    decision_proof: Option<DecisionProof>,
    error: Option<String>,
    settled_observations: Option<BTreeMap<String, bool>>,
    #[serde(flatten)]
    fields: Object,
}

fn deserialize_present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Succeeded,
    Cancelled,
    Escalated,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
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
#[serde(untagged)]
enum ExpectedEventsObserved {
    Count(u64),
    Names(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ExpectedGrantLimit {
    Flag(bool),
    Limit(u64),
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
    events_observed: Option<ExpectedEventsObserved>,
    derived_for_batch: Option<Object>,
    within_grant_limit: Option<ExpectedGrantLimit>,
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
    #[serde(skip)]
    monitor_events_observed: u64,
    #[serde(skip)]
    grant_sends: u64,
    #[serde(skip)]
    grant_limit_exceeded: bool,
}

impl Suite {
    pub fn parse(source: &str) -> Result<Self> {
        let suite: Self = serde_json::from_str(source).map_err(|e| fail("E0801", e.to_string()))?;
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
        for (name, delegation) in &suite.trust.grant_delegations {
            if name.is_empty()
                || delegation.authority_group.is_empty()
                || delegation.allowed_ops.is_empty()
                || delegation.max_sends == 0
            {
                return Err(fail("E0801", format!("invalid grant delegation `{name}`")));
            }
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
                match &expect.events_observed {
                    None => true,
                    Some(ExpectedEventsObserved::Count(expected)) => {
                        self.monitor_events_observed == *expected
                    }
                    Some(ExpectedEventsObserved::Names(names)) => {
                        names.iter().all(|event| events.contains(&event.as_str()))
                    }
                },
            ),
            (
                "derived_for_batch (beyond RC1)",
                expect.derived_for_batch.is_none(),
            ),
            (
                "within_grant_limit",
                match &expect.within_grant_limit {
                    None => true,
                    Some(ExpectedGrantLimit::Flag(expected)) => {
                        self.grant_limit_exceeded != *expected
                    }
                    Some(ExpectedGrantLimit::Limit(limit)) => {
                        !self.grant_limit_exceeded && self.grant_sends <= *limit
                    }
                },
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

#[cfg(test)]
mod stage_5e_tests {
    use super::*;
    use std::path::PathBuf;

    fn workspace_root() -> PathBuf {
        if let Some(root) = std::env::var_os("AF_WORKSPACE_ROOT") {
            return PathBuf::from(root);
        }
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root")
            .to_path_buf()
    }

    const DIFF_MONITOR: &str = r#"afl 1
import "@af/calendar@1" as cal
workflow watch_event {
  limits { max_active_wall: 1m, max_wall: 2m }
  monitor watch_event {
    watch: cal.event_status@1(event_id: "observed", timeout: 5ms)
    retries: 1
    retry_backoff: 2ms
    mode: on_diff
    every: 10ms
    max_polls: 3
    max_events: 2
    until: ev.state == "complete"
    on_exhaust: cancel("watch exhausted")
    on_event(ev) {
      step observe = call cal.event_status@1(event_id: ev.state, timeout: 5ms)
    }
  }
  outputs { complete: true }
}
"#;

    fn simulate_monitor(source: &str, mocks: Value, expect: Value) -> CaseReport {
        let suite = Suite::parse(
            &serde_json::json!({
                "schema": "afl/sim-suite@2", "scenario": "watch_event", "mocks_mode": "strict",
                "policy": {}, "trust": {"owners": {}},
                "cases": [{
                    "name": "monitor", "inputs": {}, "mocks": mocks, "expect": expect,
                    "run_meta": {
                        "started_by": "principal:tester",
                        "start_time": "2026-01-01T00:00:00Z"
                    }
                }]
            })
            .to_string(),
        )
        .unwrap();
        let ir = afl_ir::compile("watch_event.afl", source).unwrap().ir;
        let report = suite.run(&ir, 1, false).pop().unwrap();
        assert!(report.passed, "{}", report.failure_summary());
        report
    }

    #[test]
    fn tick_monitor_skips_elapsed_slots_on_the_original_cadence() {
        let source = r#"afl 1
import "@af/calendar@1" as cal
workflow watch_event {
  limits { max_active_wall: 2m, max_wall: 3m }
  monitor watch_event {
    watch: cal.event_status@1(event_id: "observed", timeout: 5s)
    mode: on_tick
    every: 10s
    max_events: 2
    until: ev.state == "complete"
    on_event(ev) {
      step observe = call cal.event_status@1(event_id: ev.state, timeout: 30s)
    }
  }
  outputs { complete: true }
}
"#;
        for (handler_ms, second_tick_ms) in [
            (0, 20_000),
            (3_000, 20_000),
            (8_000, 30_000),
            (23_000, 40_000),
        ] {
            let watch_ms = 2_000;
            let report = simulate_monitor(
                source,
                serde_json::json!({
                    "watch_event@0": {"state": "pending", "latency_ms": watch_ms},
                    "watch_event@1": {"state": "complete", "latency_ms": watch_ms},
                    "watch_event@0/observe": {"state": "pending", "latency_ms": handler_ms},
                    "watch_event@1/observe": {"state": "complete"}
                }),
                serde_json::json!({"status": "succeeded", "events_observed": 2}),
            );
            let launched: Vec<_> = report
                .events
                .iter()
                .filter(|event| event.kind == "monitor_event")
                .map(|event| event.boot_ms - watch_ms)
                .collect();
            assert_eq!(
                launched,
                [10_000, second_tick_ms],
                "handler latency {handler_ms}"
            );
            assert_eq!(report.active_ms, 2 * watch_ms + handler_ms);
        }
    }

    #[test]
    fn podcast_grant_requires_verified_scope_before_simulation() {
        let file = "podcast-episode.afl";
        let source = include_str!("../../afl-lang/tests/fixtures/podcast-episode.afl");
        let suite = Suite::parse(include_str!(
            "../../afl-lang/tests/fixtures/podcast-episode.afl.sim.json"
        ))
        .unwrap();
        let ir = afl_ir::compile(file, source).unwrap().ir;
        let reports = suite.run(&ir, 1, false);
        assert!(reports.iter().all(|report| report.passed));
        assert_eq!(reports[0].grant_sends, 1);

        let untrusted = source.replace(
            "scope: { event_id: booking.event_id }",
            "scope: { event_id: in.guest_name }",
        );
        let diagnostics = afl_ir::compile(file, &untrusted).unwrap_err();
        assert_eq!(diagnostics.diagnostics[0].code, "E0401");
        assert_eq!(
            diagnostics.diagnostics[0].message,
            "grant scope field requires VerifiedOp data and control"
        );
    }

    #[test]
    fn diff_monitor_runs_only_changed_values_at_event_epochs() {
        let report = simulate_monitor(
            &DIFF_MONITOR.replace("max_polls: 3", "max_polls: 4"),
            serde_json::json!({
                "watch_event#poll@0": {"state": "pending"},
                "watch_event#poll@1": {"state": "pending"},
                "watch_event#poll@2": {"state": "ready"},
                "watch_event#poll@3": {"state": "ready"},
                "watch_event#poll@4": {"state": "complete"},
                "watch_event@0/observe": {"expect_input": {"event_id": "ready"}, "state": "ready"},
                "watch_event@1/observe": {"expect_input": {"event_id": "complete"}, "state": "complete"}
            }),
            serde_json::json!({"status": "succeeded", "events_observed": 2}),
        );
        assert_eq!(report.counts.effect_calls, 2);
        let observed: Vec<_> = report
            .events
            .iter()
            .filter(|event| event.kind == "monitor_event")
            .map(|event| (event.step.as_str(), event.boot_ms))
            .collect();
        assert_eq!(observed, [("watch_event@0", 20), ("watch_event@1", 40)]);
    }

    #[test]
    fn diff_monitor_exhausts_exact_poll_or_event_bound() {
        let exhausted = serde_json::json!({"status": "cancelled", "reason": "monitor_exhausted",
            "events_observed": 0});
        let report = simulate_monitor(
            DIFF_MONITOR,
            serde_json::json!({
                "watch_event#poll@*": {"state": "complete"}
            }),
            exhausted,
        );
        assert_eq!(report.boot_ms, 30);
        assert_eq!(report.counts.effect_calls, 0);
        assert!(report.events.is_empty());

        let report = simulate_monitor(
            DIFF_MONITOR,
            serde_json::json!({
                "watch_event#poll@0": {"state": "pending"},
                "watch_event#poll@1": {"state": "ready"},
                "watch_event#poll@2": {"state": "active"},
                "watch_event@*/observe": {"state": "observed"}
            }),
            serde_json::json!({"status": "cancelled", "reason": "monitor_exhausted",
            "events_observed": 2}),
        );
        assert_eq!(report.boot_ms, 20);
        assert_eq!(report.counts.effect_calls, 2);
    }

    #[test]
    fn diff_monitor_evaluates_settlement_on_quiet_polls() {
        let source = DIFF_MONITOR.replace(r#"ev.state == "complete""#, r#"settled("released")"#);
        let report = simulate_monitor(
            &source,
            serde_json::json!({
                "watch_event#poll@0": {"state": "pending", "settled_observations": {"released": false}},
                "watch_event#poll@1": {"state": "pending", "settled_observations": {"released": true}}
            }),
            serde_json::json!({"status": "succeeded", "events_observed": 0}),
        );
        assert_eq!(report.boot_ms, 10);
        assert_eq!(report.counts.effect_calls, 0);
        assert!(report.events.is_empty());
    }

    #[test]
    fn diff_monitor_caps_timeout_and_retries_only_confirmed_failure() {
        let report = simulate_monitor(
            DIFF_MONITOR,
            serde_json::json!({
                "watch_event#poll@0": {"state": "pending"},
                "watch_event#poll@1": {"state": "complete", "latency_ms": 100}
            }),
            serde_json::json!({"status": "failed", "error_code": "E0702", "events_observed": 0}),
        );
        assert_eq!((report.boot_ms, report.active_ms), (15, 5));
        assert_eq!(report.counts.effect_calls, 0);
        assert!(report.events.is_empty());

        let report = simulate_monitor(
            DIFF_MONITOR,
            serde_json::json!({
                "watch_event#poll@0": {"state": "pending"},
                "watch_event#poll@1": {"error": "read_failed", "latency_ms": 4},
                "watch_event#poll@1/attempt@1": {"state": "pending", "latency_ms": 5},
                "watch_event#poll@2": {"state": "complete"},
                "watch_event@0/observe": {"state": "complete"}
            }),
            serde_json::json!({"status": "succeeded", "events_observed": 1}),
        );
        assert_eq!((report.boot_ms, report.active_ms), (30, 11));
        assert_eq!(report.counts.effect_calls, 1);

        let report = simulate_monitor(
            DIFF_MONITOR,
            serde_json::json!({
                "watch_event#poll@0": {"error": "read_failed", "latency_ms": 4}
            }),
            serde_json::json!({"status": "failed", "error_code": "read_failed",
            "events_observed": 0}),
        );
        assert_eq!((report.boot_ms, report.active_ms), (10, 10));
        assert_eq!(report.counts.effect_calls, 0);
        assert!(report.events.is_empty());
    }

    #[test]
    fn golden_e2e_suites_compile_and_simulate() {
        let directory = workspace_root().join("examples/golden-e2e");
        for (scenario, case_count) in [
            ("01-parallel-research.afl", 3),
            ("02-stateful-investigation.afl", 1),
            ("03-step-value-audit.afl", 2),
            ("04-pr-review-gate.afl", 2),
            ("05-dev-issue-to-pr.afl", 3),
        ] {
            let suite_source =
                std::fs::read_to_string(directory.join(format!("{scenario}.sim.json")))
                    .unwrap_or_else(|error| panic!("{scenario} suite: {error}"));
            let suite = Suite::parse(&suite_source)
                .unwrap_or_else(|error| panic!("{scenario} suite: {error}"));
            assert_eq!(suite.scenario, scenario);

            let source = std::fs::read_to_string(directory.join(scenario))
                .unwrap_or_else(|error| panic!("{scenario}: {error}"));
            let compilation = afl_ir::compile(scenario, &source)
                .unwrap_or_else(|error| panic!("{scenario}: {error:?}"));

            let reports = suite.run(&compilation.ir, 1, false);
            assert_eq!(reports.len(), case_count, "{scenario}");
            for report in reports {
                assert!(report.passed, "{scenario}: {}", report.failure_summary());
            }
        }
    }

    #[test]
    fn podcast_episode_passes_100_seed_fault_injected_simulation() {
        let root = workspace_root();
        let scenario_path = root.join("docs/design/afl-v1/scenarios/podcast-episode.afl");
        let suite_path = root.join("docs/design/afl-v1/scenarios/podcast-episode.afl.sim.json");
        let source = std::fs::read_to_string(&scenario_path).expect("read podcast-episode.afl");
        let suite_text =
            std::fs::read_to_string(&suite_path).expect("read podcast-episode.afl.sim.json");

        let suite = Suite::parse(&suite_text).expect("parse podcast-episode sim suite");
        let compilation =
            afl_ir::compile("podcast-episode.afl", &source).expect("compile podcast-episode.afl");

        for seed in 1..=100 {
            let reports = suite.run(&compilation.ir, seed, true);
            assert_eq!(reports.len(), 3, "seed {seed}: expected 3 cases");
            for report in &reports {
                assert!(
                    report.passed,
                    "podcast-episode failed on seed {seed}: {} (status={:?}, reason={:?}, detail={:?})",
                    report.failure_summary(),
                    report.status,
                    report.reason,
                    report.detail,
                );
            }
        }
    }

    #[test]
    fn podcast_triage_refuses_a_changed_endorsed_timestamp() {
        let source = include_str!("../../afl-lang/tests/fixtures/podcast-episode.afl");
        let mut document: Value = serde_json::from_str(include_str!(
            "../../afl-lang/tests/fixtures/podcast-episode.afl.sim.json"
        ))
        .unwrap();
        document["cases"][0]["mocks"]["sanitized_brief"]["target_release_at"] =
            serde_json::json!("2026-12-20T12:00:01Z");

        let ir = afl_ir::compile("podcast-episode.afl", source).unwrap().ir;
        let suite = Suite::parse(&document.to_string()).unwrap();
        let report = &suite.run(&ir, 1, false)[0];
        assert_eq!(report.error_code.as_deref(), Some("E0506"));
        assert_eq!(
            report.detail.as_deref(),
            Some(
                "sanitized_brief: triage_untrusted promoted field differs from endorsed canonical JCS"
            )
        );
    }

    #[test]
    fn podcast_monitor_refuses_missing_or_mismatched_delegation_before_observation() {
        let source = include_str!("../../afl-lang/tests/fixtures/podcast-episode.afl");
        let suite = include_str!("../../afl-lang/tests/fixtures/podcast-episode.afl.sim.json");
        let ir = afl_ir::compile("podcast-episode.afl", source).unwrap().ir;
        for mismatch in [
            None,
            Some(("authority_group", serde_json::json!("policy.other"))),
            Some((
                "allowed_ops",
                serde_json::json!(["@af/calendar@1.event_status@1"]),
            )),
            Some(("scope_keys", serde_json::json!(["other_id"]))),
            Some(("max_sends", serde_json::json!(7))),
        ] {
            let mut document: Value = serde_json::from_str(suite).unwrap();
            let delegations = document["trust"]["grant_delegations"]
                .as_object_mut()
                .unwrap();
            if let Some((field, value)) = mismatch {
                delegations.get_mut("reminder_grant").unwrap()[field] = value;
            } else {
                delegations.remove("reminder_grant").unwrap();
            }
            let suite = Suite::parse(&document.to_string()).unwrap();
            let report = &suite.run(&ir, 1, false)[0];
            assert_eq!(report.error_code.as_deref(), Some("E0406"));
            assert_eq!(report.monitor_events_observed, 0);
            assert_eq!(report.grant_sends, 0);
            assert!(report.detail.as_deref().unwrap().starts_with("cal_watch:"));
        }
    }

    #[test]
    fn podcast_granted_call_refuses_missing_delegation_before_dispatch() {
        let source = include_str!("../../afl-lang/tests/fixtures/podcast-episode.afl");
        let mut ir = afl_ir::compile("podcast-episode.afl", source).unwrap().ir;
        // Isolate call admission from the earlier monitor admission.
        let monitor = ir.opcodes.iter_mut().find(|op| op.op == "monitor").unwrap();
        monitor.operands.as_object_mut().unwrap().remove("grant");
        let mut suite = Suite::parse(include_str!(
            "../../afl-lang/tests/fixtures/podcast-episode.afl.sim.json"
        ))
        .unwrap();
        suite
            .trust
            .grant_delegations
            .remove("reminder_grant")
            .unwrap();
        let report = &suite.run(&ir, 1, false)[0];
        assert_eq!(report.error_code.as_deref(), Some("E0406"));
        assert_eq!(report.monitor_events_observed, 1);
        assert_eq!(report.grant_sends, 0);
        assert!(
            report
                .detail
                .as_deref()
                .unwrap()
                .starts_with("cal_watch@0/nudge:")
        );
        assert!(
            report
                .events
                .iter()
                .all(|event| event.step != "cal_watch@0/nudge")
        );
    }

    #[test]
    fn podcast_calls_enforce_the_issued_send_limit_and_bound_event() {
        let source = include_str!("../../afl-lang/tests/fixtures/podcast-episode.afl");
        let suite = Suite::parse(include_str!(
            "../../afl-lang/tests/fixtures/podcast-episode.afl.sim.json"
        ))
        .unwrap();
        let ir = afl_ir::compile("podcast-episode.afl", source).unwrap().ir;
        let control = suite.run(&ir, 1, false);
        assert!(control.iter().all(|report| report.passed));
        assert_eq!(control[1].grant_sends, 4);

        let restricted = source.replace("max_sends: 8", "max_sends: 1");
        let ir = afl_ir::compile("podcast-episode.afl", &restricted)
            .unwrap()
            .ir;
        let reports = suite.run(&ir, 1, false);
        assert!(reports[0].passed);
        assert_eq!(reports[0].grant_sends, 1);
        let exhausted = &reports[1];
        assert_eq!(exhausted.error_code.as_deref(), Some("E0701"));
        assert_eq!(exhausted.grant_sends, 1);
        assert_eq!(exhausted.monitor_events_observed, 2);
        assert!(
            !exhausted
                .events
                .iter()
                .any(|event| { event.step == "cal_watch@1/nudge" && event.kind == "call_started" })
        );

        let wrong_subject = source.replace(
            "event_id: booking.event_id\n            grant: reminder_grant",
            "event_id: \"other-event\"\n            grant: reminder_grant",
        );
        let ir = afl_ir::compile("podcast-episode.afl", &wrong_subject)
            .unwrap()
            .ir;
        let reports = suite.run(&ir, 1, false);
        let rejected = &reports[0];
        assert_eq!(rejected.error_code.as_deref(), Some("E0406"));
        assert_eq!(rejected.grant_sends, 0);
        assert_eq!(rejected.monitor_events_observed, 1);
        assert!(
            !rejected
                .events
                .iter()
                .any(|event| { event.step == "cal_watch@0/nudge" && event.kind == "call_started" })
        );
    }
}
