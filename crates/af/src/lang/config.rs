use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;

#[derive(Deserialize)]
struct Policy {
    schema: String,
    allowed_repos: Option<Vec<String>>,
    #[serde(default)]
    allowed_metrics: Vec<String>,
    #[serde(default)]
    etl_sources: Vec<String>,
    #[serde(default)]
    trusted_issue_authors: Vec<String>,
    #[serde(default)]
    allowed_recipients: Vec<String>,
    org_ns: Option<String>,
    #[serde(flatten)]
    integers: BTreeMap<String, i64>,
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
<<<<<<< 9be3474640c612d4360adbff5ffb91a86f0d3d1f
struct Provider {
    backend: String,
    endpoint: String,
    model: String,
    reasoning_effort: String,
    max_attempt_cost_usd: toml::Spanned<f64>,
    #[serde(rename = "budget_enforcement")]
    _budget_enforcement: BudgetEnforcement,
    credential_ref: String,
=======
pub(super) struct Provider {
    pub(super) backend: String,
    pub(super) endpoint: String,
    pub(super) model: String,
    pub(super) reasoning_effort: String,
    pub(super) max_attempt_cost_usd: f64,
    pub(super) budget_enforcement: BudgetEnforcement,
    pub(super) credential_ref: String,
>>>>>>> e9cef2789323318c1a7ebda1b389a39cf731a507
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
) -> Result<Option<Vec<String>>, String> {
    let text = read_text(path)?;
    let policy = parse_policy(&text, check_integer)?;
    Ok(policy.allowed_repos)
}

pub(super) fn policy_bytes(
    text: &str,
    check_integer: impl Fn(&str, i64) -> Result<(), String>,
) -> Result<serde_json::Value, String> {
    parse_policy(text, check_integer)?;
    config_values(text)
}

fn parse_policy(
    text: &str,
    check_integer: impl Fn(&str, i64) -> Result<(), String>,
) -> Result<Policy, String> {
    let policy: Policy = parse(text)?;
    if policy.schema != "afl/policy@9" {
        return Err("expected policy schema afl/policy@9".into());
    }
    if policy
        .allowed_repos
        .iter()
        .flatten()
        .chain(&policy.allowed_metrics)
        .chain(&policy.etl_sources)
        .chain(&policy.trusted_issue_authors)
        .chain(&policy.allowed_recipients)
        .chain(policy.org_ns.iter())
        .any(String::is_empty)
    {
        return Err("policy strings must be nonempty".into());
    }
    for (key, value) in &policy.integers {
        check_integer(key, *value)?;
    }
    Ok(policy)
}

pub(super) fn environment(path: &Path) -> Result<(), String> {
<<<<<<< 9be3474640c612d4360adbff5ffb91a86f0d3d1f
    check_environment(&read_text(path)?, false).map(drop)
}

pub(super) fn environment_bytes(text: &str) -> Result<serde_json::Value, String> {
    check_environment(text, false)?;
    config_values(text)
}

pub(super) fn simulation_costs(
    path: &Path,
) -> Result<BTreeMap<String, afl_sim::AttemptCost>, String> {
    check_environment(&read_text(path)?, true)
}

fn check_environment(
    text: &str,
    pin_costs: bool,
) -> Result<BTreeMap<String, afl_sim::AttemptCost>, String> {
    let environment: Environment = parse(text)?;
    let mut costs = BTreeMap::new();
    if environment.schema != "afl-env/1" {
        return Err("expected environment schema afl-env/1".into());
    }
    for (id, provider) in environment.providers {
        if !provider.max_attempt_cost_usd.get_ref().is_finite()
            || *provider.max_attempt_cost_usd.get_ref() <= 0.0
=======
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
>>>>>>> e9cef2789323318c1a7ebda1b389a39cf731a507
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
        if pin_costs {
            let token = &text[provider.max_attempt_cost_usd.span()];
            let cost = afl_sim::AttemptCost::from_decimal(token).ok_or_else(|| {
                format!(
                    "provider `{id}`: max_attempt_cost_usd is outside the exact simulation range"
                )
            })?;
            costs.insert(id, cost);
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
<<<<<<< 9be3474640c612d4360adbff5ffb91a86f0d3d1f
    Ok(costs)
=======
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
>>>>>>> e9cef2789323318c1a7ebda1b389a39cf731a507
}

fn config_values(text: &str) -> Result<serde_json::Value, String> {
    let mut values: serde_json::Map<String, serde_json::Value> = parse(text)?;
    values.remove("schema");
    Ok(serde_json::Value::Object(values))
}

fn read_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, String> {
    toml::from_str(text).map_err(|error| format!("invalid configuration: {error}"))
}
