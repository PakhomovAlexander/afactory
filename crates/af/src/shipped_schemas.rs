//! `af schema show`: the JSON Schemas this binary ships, by the document ids `af help json`
//! lists (ADR-0247).
//!
//! Each schema is the file under `schemas/` compiled into the binary, so `af schema show ID`
//! prints exactly the bytes the repository publishes for the documents this release prints, and
//! for those of the repository's issue-triage check (`scripts/backlog-check-triage.py`) and
//! CI health services. A unit test holds this table to the ids the `json` topic names, both
//! ways, and every schema to the `schema` constant of its id.

use af_contracts::include_current_schema;
use clap_complete::engine::CompletionCandidate;

/// `af/<kind>@<version>`, `<kind>-v<version>.json` and that file's bytes.
macro_rules! schema {
    ($kind:literal, $version:literal) => {
        (
            concat!("af/", $kind, "@", $version),
            concat!($kind, "-v", $version, ".json"),
            include_str!(concat!("../../../schemas/", $kind, "-v", $version, ".json")),
        )
    };
}

/// Service/artifact JSON contracts use their own established `af.NAME/N` wire identities.
macro_rules! service_schema {
    ($kind:literal, $version:literal) => {
        (
            concat!("af.", $kind, "/", $version),
            concat!($kind, "-v", $version, ".json"),
            include_str!(concat!("../../../schemas/", $kind, "-v", $version, ".json")),
        )
    };
}

/// Every shipped schema: its document id (the `schema` field the document carries), its file
/// under `schemas/`, and its bytes.
pub(crate) const SCHEMAS: &[(&str, &str, &str)] = &[
    service_schema!("ci-diagnosis-selection", 1),
    service_schema!("ci-diagnosis", 1),
    service_schema!("ci-health-notification", 5),
    service_schema!("ci-health-snapshot", 1),
    service_schema!("ci-health-state", 2),
    service_schema!("ci-observe-occurrence", 1),
    service_schema!("ci-observe-service", 1),
    service_schema!("ci-signature-state", 5),
    service_schema!("maintenance-watchdog-alert", 1),
    service_schema!("maintenance-watchdog-config", 1),
    service_schema!("placed-task-run-authority", 2),
    service_schema!("task-file", 1),
    schema!("ant-inspection", 9),
    schema!("ant-list", 14),
    schema!("ant-pin", 13),
    schema!("ant-scheduler", 1),
    schema!("ant-state", 14),
    schema!("ant-tick", 13),
    schema!("ant", 12),
    schema!("backlog-assessment", 2),
    schema!("backlog-batch-reference", 1),
    schema!("backlog-collected-batch", 3),
    schema!("backlog-scenario-artifact", 1),
    schema!("backlog-signed-receipt", 1),
    schema!("backlog-signed-submission", 1),
    schema!("backlog", 2),
    schema!("cluster-ant-occurrence", 1),
    schema!("cluster-ant-registration", 2),
    schema!("cluster-artifacts", 5),
    schema!("cluster-direct-bundle", 4),
    schema!("cluster-direct-decision", 1),
    schema!("cluster-direct-inbox", 2),
    schema!("cluster-identity", 2),
    schema!("cluster-mac-assignment", 1),
    schema!("cluster-mac-registration", 2),
    schema!("cluster-metadata", 4),
    schema!("cluster-operation", 1),
    schema!("cluster-profile", 2),
    schema!("cluster-scenario-child", 1),
    schema!("cluster-scenario-run", 1),
    schema!("cluster-task-inputs", 1),
    schema!("cluster-task-placement", 1),
    schema!("cluster-task-status", 7),
    schema!("cluster-worker-presence", 1),
    schema!("command-catalog", 1),
    schema!("error", 2),
    schema!("findings-sarif", 1),
    schema!("fleet-briefing", 3),
    schema!("git-candidate-source-request", 2),
    schema!("git-candidate-source", 2),
    schema!("git-workspace-config", 3),
    schema!("git-workspace-content", 1),
    schema!("git-workspace-prepared", 1),
    schema!("git-workspace-state", 6),
    schema!("github-performance-pr", 1),
    schema!("help-topic", 1),
    schema!("implementation-pr-live", 1),
    schema!("implementation-pr-proof", 1),
    schema!("implementation-startup-scope", 2),
    schema!("infra-host-offer", 2),
    schema!("infra-lifecycle", 3),
    schema!("infra-mac-lifecycle", 1),
    schema!("infra-observation", 2),
    schema!("issue-triage-hold", 1),
    schema!("issue-triage-merged", 1),
    schema!("issue-triage", 1),
    schema!("mac-workers", 1),
    schema!("nightly-completion", 1),
    schema!("nightly-job", 1),
    schema!("nightly-service", 1),
    schema!("performance-pr-content", 1),
    schema!("performance-pr-proof-request", 1),
    schema!("performance-pr-proof", 1),
    schema!("performance-publication-activation", 1),
    include_current_schema!(document "pi-provider-setup"),
    include_current_schema!(document "provider-detect"),
    include_current_schema!(document "provider-models"),
    include_current_schema!(document "provider-setup"),
    include_current_schema!(document "provider-status"),
    schema!("report-collection-export", 1),
    schema!("report-collection-grant", 1),
    schema!("report-collection-receipt", 1),
    schema!("report-collection-result", 2),
    schema!("report-collection-store", 3),
    schema!("report-knowledge-item", 1),
    schema!("result-document", 1),
    schema!("result-snapshot", 1),
    schema!("review-decision-context", 1),
    schema!("review-ledger", 3),
    schema!("scenario-adapter-request", 8),
    schema!("scenario-adapter-response", 3),
    schema!("scenario-artifact", 1),
    schema!("scenario-bundle", 12),
    schema!("scenario-ci-diagnosis", 2),
    schema!("scenario-ci-notification-evidence", 2),
    schema!("scenario-decision", 1),
    schema!("scenario-driver", 2),
    schema!("scenario-evidence-source", 1),
    schema!("scenario-experiment-source-request", 1),
    schema!("scenario-experiment-source", 1),
    schema!("scenario-list", 12),
    schema!("scenario-owned-file", 1),
    schema!("scenario-pin", 12),
    schema!("scenario-policy", 8),
    schema!("scenario-roadmap-list", 3),
    schema!("scenario-roadmap-proposal", 2),
    schema!("scenario-roadmap-revision", 2),
    schema!("scenario-roadmap", 3),
    schema!("scenario-run", 12),
    schema!("scenario-signed-decision", 1),
    schema!("scenario-store", 18),
    schema!("scenario-task-output-field", 1),
    schema!("scenario-task-template", 2),
    schema!("scenario-template-pin", 2),
    schema!("scenario", 12),
    schema!("task-attention", 2),
    schema!("task-cancelled", 3),
    schema!("task-checks", 4),
    schema!("task-collected-inspection", 4),
    schema!("task-detached", 4),
    schema!("task-diff", 1),
    schema!("task-eligibility", 1),
    schema!("task-event", 5),
    schema!("task-findings", 3),
    include_current_schema!(document "task-inspection"),
    schema!("task-list-entry", 5),
    schema!("task-list", 5),
    schema!("task-materialized", 1),
    include_current_schema!(document "task-plan-inspection"),
    schema!("task-report", 4),
    schema!("task-selection", 3),
    schema!("task-status", 3),
];

/// `af schema show [ID]`: the schema `id` names, byte for byte, or without an id every id with
/// its schema's title. An id this release does not ship is refused (exit 1), naming the
/// versions of the same document it does ship.
pub(crate) fn show(id: Option<&str>) -> Result<i32, String> {
    let Some(id) = id else {
        print!("{}", listing());
        return Ok(0);
    };
    let (_, _, text) = SCHEMAS
        .iter()
        .find(|(shipped, _, _)| *shipped == id)
        .ok_or_else(|| refusal(id))?;
    print!("{text}");
    Ok(0)
}

/// One line per shipped schema: its id, then its title.
fn listing() -> String {
    let width = SCHEMAS.iter().map(|(id, _, _)| id.len()).max().unwrap_or(0);
    SCHEMAS
        .iter()
        .map(|(id, _, text)| format!("{id:<width$}  {}\n", title(text)))
        .collect()
}

/// The `title` of a shipped schema.
fn title(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|schema| schema["title"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn refusal(id: &str) -> String {
    fn kind(id: &str) -> &str {
        if id.starts_with("af.") {
            id.rsplit_once('/').map_or(id, |(kind, _)| kind)
        } else {
            id.split_once('@').map_or(id, |(kind, _)| kind)
        }
    }
    let requested_kind = kind(id);
    let same: Vec<&str> = SCHEMAS
        .iter()
        .map(|(shipped, _, _)| *shipped)
        .filter(|shipped| kind(shipped) == requested_kind)
        .collect();
    let id = crate::terminal_text(id);
    if same.is_empty() {
        format!("this af ships no schema {id}; `af schema show` lists the ids it ships")
    } else {
        format!(
            "this af ships no schema {id}, only {}; run af schema show {}",
            same.join(", "),
            same[0]
        )
    }
}

/// Completion candidates for `af schema show ID`: the shipped ids.
pub(crate) fn complete_id(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let prefix = current.to_string_lossy();
    SCHEMAS
        .iter()
        .map(|(id, _, _)| *id)
        .filter(|id| id.starts_with(prefix.as_ref()))
        .map(CompletionCandidate::new)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_contracts::schema_versions::{PROVIDER_STATUS, TASK_INSPECTION};

    /// Every `af/NAME@N` and `af.NAME/N` the `json` topic names.
    fn listed_in_the_json_topic() -> Vec<String> {
        let (_, _, text) = crate::topics::find("json").expect("json topic");
        let mut ids = Vec::new();
        for (prefix, separator) in [("af/", '@'), ("af.", '/')] {
            for (start, _) in text.match_indices(prefix) {
                let rest = &text[start + 3..];
                let kind: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
                    .collect();
                let Some(version) = rest[kind.len()..].strip_prefix(separator) else {
                    continue;
                };
                let version: String = version.chars().take_while(char::is_ascii_digit).collect();
                let id = format!("{prefix}{kind}{separator}{version}");
                if !kind.is_empty() && !version.is_empty() && !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    #[test]
    fn the_shipped_schemas_are_exactly_the_documents_af_help_json_lists() {
        let mut listed = listed_in_the_json_topic();
        listed.sort();
        let mut shipped: Vec<String> = SCHEMAS.iter().map(|(id, _, _)| id.to_string()).collect();
        let sorted = {
            let mut sorted = shipped.clone();
            sorted.sort();
            sorted
        };
        assert_eq!(shipped, sorted, "keep the table sorted by id");
        shipped.dedup();
        assert_eq!(shipped.len(), SCHEMAS.len(), "an id is shipped twice");
        assert_eq!(listed, shipped, "af help json and af schema show differ");
    }

    #[test]
    fn every_shipped_schema_describes_the_document_of_its_id() {
        for (id, file, text) in SCHEMAS {
            let schema: serde_json::Value =
                serde_json::from_str(text).unwrap_or_else(|error| panic!("{file}: {error}"));
            // A SARIF log names its af profile in its run's properties (ADR-0248).
            let constant = match schema["properties"]["schema"]["const"].as_str() {
                Some(_) => &schema["properties"]["schema"]["const"],
                None => {
                    &schema["$defs"]["run"]["properties"]["properties"]["properties"]["schema"]["const"]
                }
            };
            assert_eq!(constant, *id, "{file}");
            assert!(!title(text).is_empty(), "{file} has no title");
        }
    }

    #[test]
    fn schema_listing_names_current_provider_status_and_its_sdk_host_scope() {
        let listing = listing();
        let line = listing
            .lines()
            .find(|line| line.split_whitespace().next() == Some(PROVIDER_STATUS))
            .unwrap();
        assert_eq!(
            line.split_whitespace().collect::<Vec<_>>(),
            [
                PROVIDER_STATUS,
                "Provider",
                PROVIDER_STATUS.strip_prefix("af/provider-").unwrap()
            ]
        );
        let (_, _, text) = SCHEMAS
            .iter()
            .find(|(id, _, _)| *id == PROVIDER_STATUS)
            .unwrap();
        let schema: serde_json::Value = serde_json::from_str(text).unwrap();
        assert!(schema["$comment"].as_str().unwrap().contains("Pi SDK host"));
    }

    #[test]
    fn an_unshipped_id_names_the_versions_that_are_shipped() {
        assert_eq!(
            refusal("af/scenario@11"),
            "this af ships no schema af/scenario@11, only af/scenario@12; run af schema \
             show af/scenario@12"
        );
        assert_eq!(
            refusal("af/task-status@1"),
            "this af ships no schema af/task-status@1, only af/task-status@3; run af schema \
             show af/task-status@3"
        );
        assert_eq!(
            refusal("task-status-v3.json"),
            "this af ships no schema task-status-v3.json; `af schema show` lists the ids it ships"
        );
        assert!(refusal("af/task-inspection@18").contains(&format!("only {TASK_INSPECTION}")));
        assert_eq!(
            refusal("af.ci-diagnosis/0"),
            "this af ships no schema af.ci-diagnosis/0, only af.ci-diagnosis/1; run af schema \
             show af.ci-diagnosis/1"
        );
        for version in [1, 2, 3, 4] {
            assert_eq!(
                refusal(&format!("af.ci-health-notification/{version}")),
                format!(
                    "this af ships no schema af.ci-health-notification/{version}, only af.ci-health-notification/5; run af schema show af.ci-health-notification/5"
                )
            );
        }
        let listing = listing();
        assert_eq!(listing.lines().count(), SCHEMAS.len());
        assert!(
            listing
                .lines()
                .any(|line| line.starts_with("af/ant-inspection@9  "))
        );
        assert!(
            listing
                .lines()
                .any(|line| line.starts_with("af/ant-list@14  "))
        );
        assert!(
            listing.starts_with("af.ci-diagnosis-selection/1  "),
            "{listing}"
        );
    }
}
