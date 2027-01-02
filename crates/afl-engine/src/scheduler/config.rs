//! Declarative `af/project@1` (`.af/project.toml`) and `af/schedules@1`
//! (`.af/schedules.toml`) configuration parsing and static validation.

use std::collections::BTreeSet;

use chrono::{Datelike, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROJECT_CONFIG_SCHEMA: &str = "af/project@1";
pub const SCHEDULES_CONFIG_SCHEMA: &str = "af/schedules@1";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ScheduleConfigError {
    #[error("failed to parse TOML configuration: {0}")]
    Toml(String),
    #[error("unsupported schema `{actual}`; expected `{expected}`")]
    UnsupportedSchema {
        expected: &'static str,
        actual: String,
    },
    #[error(
        "E_SCHEDULE_TIMEZONE_REQUIRED: trigger `{trigger_id}` requires an explicit valid IANA timezone: {detail}"
    )]
    TimezoneRequired { trigger_id: String, detail: String },
    #[error("invalid schedule configuration: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub schema: String,
    pub project_id: String,
    pub repository: String,
    #[serde(default = "default_branch")]
    pub default_branch: String,
    #[serde(default = "default_trust_file")]
    pub trust_file: String,
    #[serde(default = "default_schedules_file")]
    pub schedules_file: String,
    #[serde(default = "default_workflows_dir")]
    pub workflows_dir: String,
    #[serde(default)]
    pub canary_enabled: bool,
}

fn default_branch() -> String {
    "main".to_string()
}

fn default_trust_file() -> String {
    ".af/trust.toml".to_string()
}

fn default_schedules_file() -> String {
    ".af/schedules.toml".to_string()
}

fn default_workflows_dir() -> String {
    ".af/workflows".to_string()
}

impl ProjectConfig {
    pub fn parse_toml(raw: &str) -> Result<Self, ScheduleConfigError> {
        let cfg: Self =
            toml::from_str(raw).map_err(|err| ScheduleConfigError::Toml(err.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ScheduleConfigError> {
        if self.schema != PROJECT_CONFIG_SCHEMA {
            return Err(ScheduleConfigError::UnsupportedSchema {
                expected: PROJECT_CONFIG_SCHEMA,
                actual: self.schema.clone(),
            });
        }
        validate_identifier("project_id", &self.project_id)?;
        validate_repo_slug(&self.repository)?;
        validate_non_empty_no_ctrl("default_branch", &self.default_branch)?;
        validate_safe_rel_path("trust_file", &self.trust_file)?;
        validate_safe_rel_path("schedules_file", &self.schedules_file)?;
        validate_safe_rel_path("workflows_dir", &self.workflows_dir)?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerRollingBudget {
    pub window: String,
    pub max_runs: u64,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub max_cost_usd: Option<u64>,
    #[serde(default)]
    pub max_cost_microusd: Option<u64>,
}

impl TriggerRollingBudget {
    pub fn window_secs(&self) -> Result<u64, ScheduleConfigError> {
        let secs = parse_duration_secs(&self.window)?;
        if secs == 0 {
            return Err(ScheduleConfigError::Invalid(
                "rolling_budget.window must be > 0".into(),
            ));
        }
        Ok(secs)
    }

    pub fn effective_max_cost_microusd(&self) -> Result<Option<u64>, ScheduleConfigError> {
        match (self.max_cost_usd, self.max_cost_microusd) {
            (Some(_), Some(_)) => Err(ScheduleConfigError::Invalid(
                "rolling_budget cannot set both max_cost_usd and max_cost_microusd".into(),
            )),
            (Some(usd), None) => usd.checked_mul(1_000_000).map(Some).ok_or_else(|| {
                ScheduleConfigError::Invalid("rolling_budget.max_cost_usd overflow".into())
            }),
            (None, Some(micro)) => Ok(Some(micro)),
            (None, None) => Ok(None),
        }
    }

    pub fn validate(&self, trigger_id: &str) -> Result<(), ScheduleConfigError> {
        let _ = self.window_secs()?;
        if self.max_runs == 0 {
            return Err(ScheduleConfigError::Invalid(format!(
                "trigger `{trigger_id}` rolling_budget.max_runs must be >= 1"
            )));
        }
        if let Some(tokens) = self.max_tokens
            && tokens == 0
        {
            return Err(ScheduleConfigError::Invalid(format!(
                "trigger `{trigger_id}` rolling_budget.max_tokens must be >= 1"
            )));
        }
        if let Some(cost) = self.effective_max_cost_microusd()?
            && cost == 0
        {
            return Err(ScheduleConfigError::Invalid(format!(
                "trigger `{trigger_id}` rolling_budget max cost must be >= 1"
            )));
        }
        Ok(())
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerCircuitBreaker {
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub consecutive_rollbacks: u32,
    pub pause_for: String,
    #[serde(default = "default_true")]
    pub notify_owner: bool,
}

impl TriggerCircuitBreaker {
    pub fn pause_secs(&self) -> Result<u64, ScheduleConfigError> {
        let secs = parse_duration_secs(&self.pause_for)?;
        if secs == 0 {
            return Err(ScheduleConfigError::Invalid(
                "circuit_breaker.pause_for must be > 0".into(),
            ));
        }
        Ok(secs)
    }

    pub fn validate(&self, trigger_id: &str) -> Result<(), ScheduleConfigError> {
        if self.consecutive_failures == 0 && self.consecutive_rollbacks == 0 {
            return Err(ScheduleConfigError::Invalid(format!(
                "trigger `{trigger_id}` circuit_breaker must set consecutive_failures or consecutive_rollbacks >= 1"
            )));
        }
        let _ = self.pause_secs()?;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerDefaults {
    #[serde(default)]
    pub max_concurrent: Option<u32>,
    #[serde(default)]
    pub cooldown: Option<String>,
    #[serde(default)]
    pub rolling_budget: Option<TriggerRollingBudget>,
    #[serde(default)]
    pub circuit_breaker: Option<TriggerCircuitBreaker>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerConfig {
    pub id: String,
    pub workflow: String,
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub events: BTreeSet<String>,
    #[serde(default)]
    pub max_concurrent: Option<u32>,
    #[serde(default)]
    pub cooldown: Option<String>,
    #[serde(default)]
    pub rolling_budget: Option<TriggerRollingBudget>,
    #[serde(default)]
    pub circuit_breaker: Option<TriggerCircuitBreaker>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulesConfig {
    pub schema: String,
    #[serde(default)]
    pub defaults: TriggerDefaults,
    #[serde(default)]
    pub triggers: Vec<TriggerConfig>,
}

impl SchedulesConfig {
    pub fn parse_toml(raw: &str) -> Result<Self, ScheduleConfigError> {
        let cfg: Self =
            toml::from_str(raw).map_err(|err| ScheduleConfigError::Toml(err.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ScheduleConfigError> {
        if self.schema != SCHEDULES_CONFIG_SCHEMA {
            return Err(ScheduleConfigError::UnsupportedSchema {
                expected: SCHEDULES_CONFIG_SCHEMA,
                actual: self.schema.clone(),
            });
        }
        if let Some(max_c) = self.defaults.max_concurrent
            && max_c == 0
        {
            return Err(ScheduleConfigError::Invalid(
                "defaults.max_concurrent must be >= 1".into(),
            ));
        }
        if let Some(cd) = &self.defaults.cooldown {
            let _ = parse_duration_secs(cd)?;
        }
        if let Some(budget) = &self.defaults.rolling_budget {
            budget.validate("<defaults>")?;
        }
        if let Some(cb) = &self.defaults.circuit_breaker {
            cb.validate("<defaults>")?;
        }
        if self.triggers.is_empty() {
            return Err(ScheduleConfigError::Invalid(
                "af/schedules@1 must declare at least one [[triggers]] entry".into(),
            ));
        }

        let mut seen_ids = BTreeSet::new();
        for trigger in &self.triggers {
            validate_trigger_id(&trigger.id)?;
            if !seen_ids.insert(trigger.id.clone()) {
                return Err(ScheduleConfigError::Invalid(format!(
                    "duplicate trigger id `{}`",
                    trigger.id
                )));
            }
            validate_safe_rel_path("workflow", &trigger.workflow)?;
            if !trigger.workflow.ends_with(".afl") {
                return Err(ScheduleConfigError::Invalid(format!(
                    "trigger `{}` workflow `{}` must end with `.afl`",
                    trigger.id, trigger.workflow
                )));
            }
            if trigger.cron.is_none() && trigger.events.is_empty() {
                return Err(ScheduleConfigError::Invalid(format!(
                    "trigger `{}` must declare `cron`, `events`, or both",
                    trigger.id
                )));
            }
            if let Some(cron_expr) = &trigger.cron {
                let _ = CronSchedule::parse(cron_expr).map_err(|err| {
                    ScheduleConfigError::Invalid(format!(
                        "trigger `{}` invalid cron `{cron_expr}`: {err}",
                        trigger.id
                    ))
                })?;
                let tz = trigger.timezone.as_deref().ok_or_else(|| {
                    ScheduleConfigError::TimezoneRequired {
                        trigger_id: trigger.id.clone(),
                        detail: "missing `timezone` field on cron trigger".into(),
                    }
                })?;
                validate_iana_timezone(tz).map_err(|detail| {
                    ScheduleConfigError::TimezoneRequired {
                        trigger_id: trigger.id.clone(),
                        detail,
                    }
                })?;
            } else if let Some(tz) = &trigger.timezone {
                validate_iana_timezone(tz).map_err(|detail| {
                    ScheduleConfigError::TimezoneRequired {
                        trigger_id: trigger.id.clone(),
                        detail,
                    }
                })?;
            }
            for ev in &trigger.events {
                validate_non_empty_no_ctrl("events[]", ev)?;
            }
            let effective_max_c = trigger
                .max_concurrent
                .or(self.defaults.max_concurrent)
                .unwrap_or(1);
            if effective_max_c == 0 {
                return Err(ScheduleConfigError::Invalid(format!(
                    "trigger `{}` max_concurrent must be >= 1",
                    trigger.id
                )));
            }
            if let Some(cd) = &trigger.cooldown {
                let _ = parse_duration_secs(cd)?;
            }
            if let Some(budget) = &trigger.rolling_budget {
                budget.validate(&trigger.id)?;
            }
            if let Some(cb) = &trigger.circuit_breaker {
                cb.validate(&trigger.id)?;
            }
        }
        Ok(())
    }

    pub fn effective_max_concurrent(&self, trigger: &TriggerConfig) -> u32 {
        trigger
            .max_concurrent
            .or(self.defaults.max_concurrent)
            .unwrap_or(1)
    }

    pub fn effective_cooldown_secs(
        &self,
        trigger: &TriggerConfig,
    ) -> Result<u64, ScheduleConfigError> {
        match trigger
            .cooldown
            .as_deref()
            .or(self.defaults.cooldown.as_deref())
        {
            Some(raw) => parse_duration_secs(raw),
            None => Ok(0),
        }
    }

    pub fn effective_circuit_breaker<'a>(
        &'a self,
        trigger: &'a TriggerConfig,
    ) -> Option<&'a TriggerCircuitBreaker> {
        trigger
            .circuit_breaker
            .as_ref()
            .or(self.defaults.circuit_breaker.as_ref())
    }
}

/// Parse a compact positive duration string (`30s`, `15m`, `24h`, `7d`).
pub fn parse_duration_secs(raw: &str) -> Result<u64, ScheduleConfigError> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err(ScheduleConfigError::Invalid(format!(
            "invalid duration `{raw}` (expected e.g. `10m`, `24h`, `7d`)"
        )));
    }
    let (digits, unit) = trimmed.split_at(trimmed.len() - 1);
    let value: u64 = digits
        .parse()
        .map_err(|_| ScheduleConfigError::Invalid(format!("invalid numeric duration `{raw}`")))?;
    let mult: u64 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => {
            return Err(ScheduleConfigError::Invalid(format!(
                "unsupported duration unit `{unit}` in `{raw}` (allowed: s, m, h, d)"
            )));
        }
    };
    value
        .checked_mul(mult)
        .ok_or_else(|| ScheduleConfigError::Invalid(format!("duration `{raw}` overflow")))
}

/// Validate an explicit IANA timezone name (strictly rejecting empty values,
/// whitespace, raw UTC offsets like `+03:00`, or unknown area prefixes).
pub fn validate_iana_timezone(tz: &str) -> Result<(), String> {
    if tz.is_empty() || tz.trim() != tz {
        return Err("timezone must be a non-empty trimmed IANA identifier".into());
    }
    if tz == "UTC" || tz == "Etc/UTC" || tz == "Etc/GMT" {
        return Ok(());
    }
    if tz.starts_with('+') || tz.starts_with('-') || tz.contains("..") {
        return Err(format!(
            "raw numeric offset or traversal `{tz}` is not a valid IANA timezone"
        ));
    }
    let segments: Vec<&str> = tz.split('/').collect();
    if !(2..=3).contains(&segments.len()) {
        return Err(format!(
            "unrecognized IANA timezone `{tz}`; use `UTC` or `Area/Location` (e.g. `America/New_York`)"
        ));
    }
    const ALLOWED_AREAS: &[&str] = &[
        "Africa",
        "America",
        "Antarctica",
        "Arctic",
        "Asia",
        "Atlantic",
        "Australia",
        "Etc",
        "Europe",
        "Indian",
        "Pacific",
    ];
    if !ALLOWED_AREAS.contains(&segments[0]) {
        return Err(format!(
            "unrecognized IANA timezone area `{}` in `{tz}`",
            segments[0]
        ));
    }
    for seg in &segments[1..] {
        if seg.is_empty()
            || !seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+'))
        {
            return Err(format!("invalid IANA timezone segment `{seg}` in `{tz}`"));
        }
    }
    Ok(())
}

/// Standard 5-field cron schedule (`minute hour day-of-month month day-of-week`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronSchedule {
    minutes: BTreeSet<u32>,
    hours: BTreeSet<u32>,
    days_of_month: BTreeSet<u32>,
    months: BTreeSet<u32>,
    days_of_week: BTreeSet<u32>,
}

impl CronSchedule {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "expected 5 whitespace-separated cron fields, got {}",
                fields.len()
            ));
        }
        let minutes = parse_cron_field(fields[0], 0, 59, false)?;
        let hours = parse_cron_field(fields[1], 0, 23, false)?;
        let days_of_month = parse_cron_field(fields[2], 1, 31, false)?;
        let months = parse_cron_field(fields[3], 1, 12, false)?;
        let days_of_week = parse_cron_field(fields[4], 0, 7, true)?;
        Ok(Self {
            minutes,
            hours,
            days_of_month,
            months,
            days_of_week,
        })
    }

    pub fn matches_utc_secs(&self, epoch_secs: i64) -> bool {
        let Some(dt) = Utc.timestamp_opt(epoch_secs, 0).single() else {
            return false;
        };
        let dow = dt.weekday().num_days_from_sunday();
        self.minutes.contains(&dt.minute())
            && self.hours.contains(&dt.hour())
            && self.days_of_month.contains(&dt.day())
            && self.months.contains(&dt.month())
            && self.days_of_week.contains(&dow)
    }

    /// Return the next matching UTC timestamp strictly after `after_epoch_secs`,
    /// aligned to minute boundaries (`second == 0`), searching up to 366 days.
    pub fn next_occurrence_utc(&self, after_epoch_secs: i64) -> Option<i64> {
        let start = after_epoch_secs - after_epoch_secs.rem_euclid(60) + 60;
        let max_minutes = 366_i64 * 24 * 60;
        for step in 0..max_minutes {
            let candidate = start.checked_add(step * 60)?;
            if self.matches_utc_secs(candidate) {
                return Some(candidate);
            }
        }
        None
    }
}

fn parse_cron_field(
    field: &str,
    min: u32,
    max: u32,
    normalize_sunday_7: bool,
) -> Result<BTreeSet<u32>, String> {
    let mut out = BTreeSet::new();
    for part in field.split(',') {
        if part.is_empty() {
            return Err(format!("empty segment in cron field `{field}`"));
        }
        let (range_part, step) = match part.split_once('/') {
            Some((lhs, rhs)) => {
                let step: u32 = rhs
                    .parse()
                    .map_err(|_| format!("invalid cron step `{rhs}` in `{field}`"))?;
                if step == 0 {
                    return Err(format!("cron step must be >= 1 in `{field}`"));
                }
                (lhs, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let lo: u32 = a
                .parse()
                .map_err(|_| format!("invalid cron range start `{a}` in `{field}`"))?;
            let hi: u32 = b
                .parse()
                .map_err(|_| format!("invalid cron range end `{b}` in `{field}`"))?;
            if lo < min || hi > max || lo > hi {
                return Err(format!(
                    "cron range `{range_part}` out of bounds {min}..={max}"
                ));
            }
            (lo, hi)
        } else {
            let single: u32 = range_part
                .parse()
                .map_err(|_| format!("invalid cron number `{range_part}` in `{field}`"))?;
            if single < min || single > max {
                return Err(format!("cron value `{single}` out of bounds {min}..={max}"));
            }
            if part.contains('/') {
                (single, max)
            } else {
                (single, single)
            }
        };

        let mut v = lo;
        while v <= hi {
            out.insert(if normalize_sunday_7 && v == 7 { 0 } else { v });
            match v.checked_add(step) {
                Some(next) => v = next,
                None => break,
            }
        }
    }
    if out.is_empty() {
        return Err(format!("cron field `{field}` matched no values"));
    }
    Ok(out)
}

fn validate_identifier(field: &str, value: &str) -> Result<(), ScheduleConfigError> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
    {
        return Err(ScheduleConfigError::Invalid(format!(
            "{field} `{value}` must be 1..=128 ASCII slug/path characters"
        )));
    }
    Ok(())
}

fn validate_trigger_id(value: &str) -> Result<(), ScheduleConfigError> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(ScheduleConfigError::Invalid(format!(
            "trigger id `{value}` must be 1..=64 ASCII alphanumeric/`-`/`_` characters"
        )));
    }
    Ok(())
}

fn validate_repo_slug(value: &str) -> Result<(), ScheduleConfigError> {
    let parts: Vec<&str> = value.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|p| {
            p.is_empty()
                || !p
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
    {
        return Err(ScheduleConfigError::Invalid(format!(
            "repository `{value}` must be `<owner>/<repo>`"
        )));
    }
    Ok(())
}

fn validate_safe_rel_path(field: &str, path: &str) -> Result<(), ScheduleConfigError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.split('/').any(|seg| seg.is_empty() || seg == "..")
    {
        return Err(ScheduleConfigError::Invalid(format!(
            "{field} `{path}` must be a safe repository-relative path"
        )));
    }
    Ok(())
}

fn validate_non_empty_no_ctrl(field: &str, value: &str) -> Result<(), ScheduleConfigError> {
    if value.trim().is_empty() || value.chars().any(|c| c.is_control()) {
        return Err(ScheduleConfigError::Invalid(format!(
            "{field} must be non-empty without control characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_schedules_with_defaults_and_matches_cron() {
        let raw = r#"
schema = "af/schedules@1"

[defaults]
max_concurrent = 2
cooldown = "10m"

[[triggers]]
id = "green-ci"
workflow = ".af/workflows/green_ci.afl"
cron = "*/20 * * * *"
timezone = "UTC"
events = ["check_suite.completed:failure"]
max_concurrent = 1
rolling_budget = { window = "24h", max_runs = 24, max_cost_usd = 25 }
circuit_breaker = { consecutive_failures = 3, pause_for = "2h", notify_owner = true }
"#;
        let cfg = SchedulesConfig::parse_toml(raw).unwrap();
        assert_eq!(cfg.triggers.len(), 1);
        assert_eq!(cfg.effective_max_concurrent(&cfg.triggers[0]), 1);
        assert_eq!(cfg.effective_cooldown_secs(&cfg.triggers[0]).unwrap(), 600);

        let cron = CronSchedule::parse("*/20 * * * *").unwrap();
        assert!(cron.matches_utc_secs(0));
        assert!(cron.matches_utc_secs(1200));
        assert!(!cron.matches_utc_secs(600));
        assert_eq!(cron.next_occurrence_utc(600), Some(1200));
    }

    #[test]
    fn missing_or_invalid_timezone_fails_with_e_schedule_timezone_required() {
        let missing_tz = r#"
schema = "af/schedules@1"

[[triggers]]
id = "green-ci"
workflow = ".af/workflows/green_ci.afl"
cron = "*/20 * * * *"
"#;
        let err = SchedulesConfig::parse_toml(missing_tz).unwrap_err();
        assert!(
            matches!(err, ScheduleConfigError::TimezoneRequired { ref trigger_id, .. } if trigger_id == "green-ci"),
            "unexpected error: {err:?}"
        );
        assert!(err.to_string().contains("E_SCHEDULE_TIMEZONE_REQUIRED"));

        let numeric_tz = r#"
schema = "af/schedules@1"

[[triggers]]
id = "green-ci"
workflow = ".af/workflows/green_ci.afl"
cron = "*/20 * * * *"
timezone = "+03:00"
"#;
        let err = SchedulesConfig::parse_toml(numeric_tz).unwrap_err();
        assert!(matches!(err, ScheduleConfigError::TimezoneRequired { .. }));
    }

    #[test]
    fn validates_project_config_and_rejects_traversal() {
        let raw = r#"
schema = "af/project@1"
project_id = "PakhomovAlexander/afactory"
repository = "PakhomovAlexander/afactory"
default_branch = "main"
"#;
        let cfg = ProjectConfig::parse_toml(raw).unwrap();
        assert_eq!(cfg.trust_file, ".af/trust.toml");
        assert_eq!(cfg.schedules_file, ".af/schedules.toml");

        let bad = format!("{raw}trust_file = \"../escape.toml\"\n");
        assert!(ProjectConfig::parse_toml(&bad).is_err());
    }
}
