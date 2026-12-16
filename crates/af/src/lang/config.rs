use std::{collections::BTreeMap, path::Path};

use afl_engine::pool::{self, PoolDispatchMode};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
pub(super) struct Policy {
    #[serde(skip_serializing)]
    schema: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) allowed_repos: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_metrics: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    etl_sources: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trusted_issue_authors: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_recipients: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    org_ns: Option<String>,
    #[serde(flatten)]
    integers: BTreeMap<String, i64>,
}

impl Policy {
    pub(super) fn into_values(self) -> BTreeMap<String, serde_json::Value> {
        let serde_json::Value::Object(values) = serde_json::json!(self) else {
            unreachable!("policy serializes as an object");
        };
        values.into_iter().collect()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Environment {
    schema: String,
    runtime: Runtime,
    #[serde(default)]
    providers: BTreeMap<String, Provider>,
    #[serde(default)]
    pools: BTreeMap<String, Pool>,
    #[serde(default)]
    extensions: BTreeMap<String, Extension>,
    #[serde(skip)]
    pool_env: Option<pool::Environment>,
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
    pub(super) max_attempt_cost_usd: toml::Spanned<f64>,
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
    os_targets: Vec<Os>,
    worker_fingerprint: String,
    max_lanes: u32,
    #[serde(rename = "max_shm_bytes")]
    _max_shm_bytes: u64,
    placement_labels: Vec<String>,
    #[serde(default)]
    dispatch_mode: Option<PoolDispatchMode>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    min_free_disk_bytes: Option<u64>,
    #[serde(default)]
    #[serde(rename = "require_launch_lock")]
    _require_launch_lock: Option<bool>,
    #[serde(default)]
    readiness_timeout_ms: Option<u32>,
    #[serde(default)]
    #[serde(rename = "worker_verifying_key")]
    _worker_verifying_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Extension {
    cas_root_rel: String,
    target_override: Option<String>,
}

pub(super) fn policy(
    path: &Path,
    check_integer: impl Fn(&str, i64) -> Result<(), String>,
) -> Result<Policy, String> {
    let text = read_text(path)?;
    parse_policy(&text, check_integer)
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
        .chain(policy.allowed_metrics.iter().flatten())
        .chain(policy.etl_sources.iter().flatten())
        .chain(policy.trusted_issue_authors.iter().flatten())
        .chain(policy.allowed_recipients.iter().flatten())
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
    parse_environment(&read_text(path)?).map(drop)
}

pub(super) fn simulation_costs(
    path: &Path,
) -> Result<BTreeMap<String, afl_sim::AttemptCost>, String> {
    let text = read_text(path)?;
    parse_environment(&text)?
        .providers
        .into_iter()
        .map(|(id, provider)| {
            let token = &text[provider.max_attempt_cost_usd.span()];
            let cost = afl_sim::AttemptCost::from_decimal(token).ok_or_else(|| {
                format!(
                    "provider `{id}`: max_attempt_cost_usd is outside the exact simulation range"
                )
            })?;
            Ok((id, cost))
        })
        .collect()
}

pub(super) fn parse_environment(text: &str) -> Result<Environment, String> {
    // Validate canonical afl-env/1 semantics through afl_engine::pool first.
    let pool_env = pool::Environment::parse(text).map_err(|error| error.to_string())?;
    let mut environment: Environment = parse(text)?;
    if environment.schema != "afl-env/1" {
        return Err("expected environment schema afl-env/1".into());
    }
    for (id, provider) in &environment.providers {
        let cost = *provider.max_attempt_cost_usd.get_ref();
        if !cost.is_finite()
            || cost <= 0.0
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
    for (id, pool) in &environment.pools {
        if pool.worker_fingerprint.is_empty()
            || pool.placement_labels.iter().any(String::is_empty)
            || pool.endpoint.as_ref().is_some_and(String::is_empty)
            || (pool.dispatch_mode == Some(PoolDispatchMode::Remote) && pool.endpoint.is_none())
            || pool._require_launch_lock == Some(false)
            || pool
                .min_free_disk_bytes
                .is_some_and(|bytes| bytes < pool::MANDATORY_MIN_FREE_DISK_BYTES)
            || pool.readiness_timeout_ms == Some(0)
        {
            return Err(format!("invalid pool binding `{id}`"));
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
        if extension
            .target_override
            .as_ref()
            .is_some_and(String::is_empty)
        {
            return Err(format!("invalid target override for `{id}`"));
        }
    }
    environment.pool_env = Some(pool_env);
    Ok(environment)
}

impl Environment {
    pub(super) fn bindings(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for id in self.providers.keys() {
            map.insert(id.clone(), serde_json::Value::String(id.clone()));
        }
        for id in self.pools.keys() {
            map.entry(id.clone())
                .or_insert_with(|| serde_json::Value::String(id.clone()));
        }
        serde_json::Value::Object(map)
    }

    pub(super) fn has_valid_pool(&self, reference: &str) -> Result<(), String> {
        let name = reference.strip_prefix("env.").unwrap_or(reference);
        let pool = self
            .pools
            .get(name)
            .ok_or_else(|| format!("unknown worker pool `{name}`"))?;
        if pool.os_targets.is_empty() || pool.max_lanes == 0 {
            return Err(format!("invalid pool binding `{name}`"));
        }
        Ok(())
    }

    pub(super) fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.get(id)
    }

    pub(super) fn max_slew_ppm(&self) -> u32 {
        self.runtime.max_slew_ppm
    }

    pub(super) fn pool_environment(&self) -> &pool::Environment {
        self.pool_env
            .as_ref()
            .expect("environment parsed via parse_environment carries pool::Environment")
    }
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
