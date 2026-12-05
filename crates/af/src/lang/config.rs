use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;

#[derive(Deserialize)]
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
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
=======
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
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Environment {
    schema: String,
    #[serde(rename = "runtime")]
    _runtime: Runtime,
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
    #[serde(rename = "max_slew_ppm")]
    _max_slew_ppm: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum BudgetEnforcement {
    Hard,
    SoftPerAttempt,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    backend: String,
    endpoint: String,
    model: String,
    reasoning_effort: String,
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    max_attempt_cost_usd: f64,
=======
    max_attempt_cost_usd: toml::Spanned<f64>,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    #[serde(rename = "budget_enforcement")]
    _budget_enforcement: BudgetEnforcement,
    credential_ref: String,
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
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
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
    environment_bytes(&read(path)?).map(drop)
}

pub(super) fn environment_bytes(bytes: &str) -> Result<serde_json::Value, String> {
    let environment: Environment = parse(bytes)?;
=======
) -> Result<Option<Vec<String>>, String> {
    let policy: Policy = read(path)?;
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
    for (key, value) in policy.integers {
        check_integer(&key, value)?;
    }
    Ok(policy.allowed_repos)
}

pub(super) fn environment(path: &Path) -> Result<(), String> {
    load_environment(path, false).map(|_| ())
}

pub(super) fn simulation_costs(
    path: &Path,
) -> Result<BTreeMap<String, afl_sim::AttemptCost>, String> {
    load_environment(path, true)
}

fn load_environment(
    path: &Path,
    pin_costs: bool,
) -> Result<BTreeMap<String, afl_sim::AttemptCost>, String> {
    let text = read_text(path)?;
    let environment: Environment = parse(path, &text)?;
    let mut costs = BTreeMap::new();
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    if environment.schema != "afl-env/1" {
        return Err("expected environment schema afl-env/1".into());
    }
    for (id, provider) in environment.providers {
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        if !provider.max_attempt_cost_usd.is_finite()
            || provider.max_attempt_cost_usd <= 0.0
=======
        if !provider.max_attempt_cost_usd.get_ref().is_finite()
            || *provider.max_attempt_cost_usd.get_ref() <= 0.0
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
            || [
                provider.backend,
                provider.endpoint,
                provider.model,
                provider.reasoning_effort,
                provider.credential_ref,
            ]
            .iter()
            .any(String::is_empty)
        {
            return Err(format!("invalid provider binding `{id}`"));
        }
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
        if pin_costs {
            let token = &text[provider.max_attempt_cost_usd.span()];
            let cost = afl_sim::AttemptCost::from_decimal(token).ok_or_else(|| {
                format!(
                    "provider `{id}`: max_attempt_cost_usd is outside the exact simulation range"
                )
            })?;
            costs.insert(id, cost);
        }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    }
    for (id, extension) in environment.extensions {
        if extension
            .cas_root_rel
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
            || extension.cas_root_rel.contains(['\\', ':', '\0'])
        {
            return Err(format!("invalid relative CAS root for `{id}`"));
        }
    }
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    let mut value: serde_json::Value = parse(bytes)?;
    value.as_object_mut().expect("TOML table").remove("schema");
    Ok(value)
}

fn read(path: &Path) -> Result<String, String> {
=======
    Ok(costs)
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    parse(path, &read_text(path)?)
}

fn read_text(path: &Path) -> Result<String, String> {
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))
}

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
fn parse<T: serde::de::DeserializeOwned>(bytes: &str) -> Result<T, String> {
    toml::from_str(bytes).map_err(|error| format!("invalid configuration: {error}"))
=======
fn parse<T: serde::de::DeserializeOwned>(path: &Path, text: &str) -> Result<T, String> {
    toml::from_str(text)
        .map_err(|error| format!("invalid configuration {}: {error}", path.display()))
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}
