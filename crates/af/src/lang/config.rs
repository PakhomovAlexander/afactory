use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    schema: String,
    #[serde(default, rename = "allowed_repos")]
    _allowed_repos: Vec<String>,
    #[serde(default, rename = "allowed_metrics")]
    _allowed_metrics: Vec<String>,
    #[serde(default, rename = "etl_sources")]
    _etl_sources: Vec<String>,
    #[serde(default, rename = "trusted_issue_authors")]
    _trusted_issue_authors: Vec<String>,
    #[serde(default, rename = "allowed_recipients")]
    _allowed_recipients: Vec<String>,
    #[serde(rename = "org_ns")]
    _org_ns: Option<String>,
    max_dev_rounds: Option<i64>,
    max_research_experiments: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Environment {
    schema: String,
    runtime: Runtime,
    #[serde(default)]
    providers: BTreeMap<String, Provider>,
    #[serde(default, rename = "pools")]
    _pools: BTreeMap<String, Pool>,
    #[serde(default)]
    extensions: BTreeMap<String, Extension>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Runtime {
    max_slew_ppm: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BudgetEnforcement {
    Hard,
    SoftPerAttempt,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Provider {
    pub(super) backend: String,
    pub(super) endpoint: String,
    pub(super) model: String,
    pub(super) reasoning_effort: String,
    pub(super) max_attempt_cost_usd: f64,
    pub(super) budget_enforcement: BudgetEnforcement,
    pub(super) credential_ref: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Os {
    Linux,
    Macos,
    Windows,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pool {
    #[serde(rename = "os_targets")]
    _os_targets: Vec<Os>,
    #[serde(rename = "worker_fingerprint")]
    _worker_fingerprint: String,
    #[serde(rename = "max_lanes")]
    _max_lanes: u32,
    #[serde(rename = "max_shm_bytes")]
    _max_shm_bytes: u64,
    #[serde(rename = "placement_labels")]
    _placement_labels: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Extension {
    cas_root_rel: String,
    #[serde(rename = "target_override")]
    _target_override: Option<String>,
}

pub(super) fn policy(
    path: &Path,
    check_integer: impl Fn(&str, i64) -> Result<(), String>,
) -> Result<(), String> {
    policy_bytes(&read(path)?, check_integer).map(drop)
}

pub(super) fn policy_bytes(
    bytes: &str,
    check_integer: impl Fn(&str, i64) -> Result<(), String>,
) -> Result<serde_json::Value, String> {
    let policy: Policy = parse(bytes)?;
    if policy.schema != "afl/policy@9" {
        return Err("expected policy schema afl/policy@9".into());
    }
    for (key, value) in [
        ("max_dev_rounds", policy.max_dev_rounds),
        ("max_research_experiments", policy.max_research_experiments),
    ] {
        if let Some(value) = value {
            check_integer(key, value)?;
        }
    }
    let mut value: serde_json::Value = parse(bytes)?;
    value.as_object_mut().expect("TOML table").remove("schema");
    Ok(value)
}

pub(super) fn environment(path: &Path) -> Result<(), String> {
    parse_environment(&read(path)?).map(drop)
}

pub(super) fn parse_environment(bytes: &str) -> Result<Environment, String> {
    let environment: Environment = parse(bytes)?;
    if environment.schema != "afl-env/1" {
        return Err("expected environment schema afl-env/1".into());
    }
    for (id, provider) in &environment.providers {
        if !provider.max_attempt_cost_usd.is_finite()
            || provider.max_attempt_cost_usd <= 0.0
            || [
                &provider.backend,
                &provider.endpoint,
                &provider.model,
                &provider.reasoning_effort,
                &provider.credential_ref,
            ]
            .iter()
            .any(|value| value.is_empty())
        {
            return Err(format!("invalid provider binding `{id}`"));
        }
    }
    for (id, extension) in &environment.extensions {
        if extension
            .cas_root_rel
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
            || extension.cas_root_rel.contains(['\\', ':', '\0'])
        {
            return Err(format!("invalid relative CAS root for `{id}`"));
        }
    }
    Ok(environment)
}

impl Environment {
    pub(super) fn bindings(&self) -> serde_json::Value {
        serde_json::Value::Object(
            self.providers
                .keys()
                .map(|id| (id.clone(), serde_json::Value::String(id.clone())))
                .collect(),
        )
    }

    pub(super) fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.get(id)
    }

    pub(super) fn max_slew_ppm(&self) -> u32 {
        self.runtime.max_slew_ppm
    }
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn parse<T: serde::de::DeserializeOwned>(bytes: &str) -> Result<T, String> {
    toml::from_str(bytes).map_err(|error| format!("invalid configuration: {error}"))
}
