//! Snapshot report lineage for AFL's deterministic report operations.

use af_contracts::task::{
    document::{MAX_REPOSITORY_CITATIONS, RepositoryCitationV1},
    report_domain::ReportCitationFailureV1,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Error, Result, State, boolean,
    execution::{Call, Host},
    review::Evidence,
    string,
};

const SEAL: &str = "@af/report@1.seal@1";
const CHECK: &str = "@af/report@1.check@1";
const VALIDATE: &str = "@af/report@1.validate@1";
const ACCEPT: &str = "@af/report@1.accept@1";
const AGENT: &str = "@std/agent@1.run@1";

pub const REPORT_MEDIA: &str = "application/vnd.afl.sealed-report-v1+json";
pub const CHECK_MEDIA: &str = "application/vnd.afl.report-check-v1+json";
pub const VERIFICATION_MEDIA: &str = "application/vnd.afl.report-verification-v1+json";

pub(super) fn registered(operation: &str) -> bool {
    matches!(operation, SEAL | CHECK | VALIDATE | ACCEPT)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    body: String,
    citations: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SealedReport {
    source_tree: String,
    sources: String,
    author_receipt: String,
    author_authority: String,
    draft: Draft,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CheckReceipt {
    report: String,
    source_tree: String,
    sources: String,
    manifest_digest: String,
    passed: bool,
    citation_failures: Vec<ReportCitationFailureV1>,
    malformed_citations: Vec<String>,
}

fn parse_citation(value: &str) -> Option<RepositoryCitationV1> {
    let citation = match value.rsplit_once(':') {
        Some((path, line)) if line.bytes().all(|byte| byte.is_ascii_digit()) => {
            RepositoryCitationV1 {
                path: path.into(),
                line: Some(line.parse().ok()?),
            }
        }
        _ => RepositoryCitationV1 {
            path: value.into(),
            line: None,
        },
    };
    citation.validate().ok()?;
    let decoded = af_contracts::decode_path(&citation.path);
    (af_contracts::encode_path(&decoded) == citation.path
        && !decoded.contains(&0)
        && decoded
            .split(|byte| *byte == b'/')
            .all(|part| !matches!(part, b"" | b"." | b"..")))
    .then_some(citation)
}

fn mounted(context: &Value, name: &str, kind: &str, reference: &str) -> bool {
    let entry = &context["filesystem"]["entries"][name];
    entry["kind"] == kind && entry["access"] == "read_only" && entry["source"] == reference
}

pub(super) fn dispatch(
    evidence: &Evidence<'_, '_>,
    state: &State,
    host: &dyn Host,
    call: &Call<'_>,
) -> Result<Value> {
    let args = call.arguments;
    let source_tree = string(&args["source_tree"])?;
    let sources = string(&args["sources"])?;
    host.report_source(source_tree)?;

    if call.operation == SEAL {
        let draft = Draft::deserialize(&args["draft"])?;
        if draft.body.trim().is_empty()
            || draft.body.len() > 256 * 1024
            || draft.citations.len() > MAX_REPOSITORY_CITATIONS
            || draft.citations.iter().any(|citation| citation.len() > 4096)
        {
            return Err(Error::Invalid("bounded report draft"));
        }
        let author = evidence
            .unique(state, AGENT, |receipt| {
                Ok(receipt.value["draft"] == args["draft"]
                    && evidence.context(state, receipt)?.is_some_and(|mounts| {
                        mounted(&mounts, "source_tree", "repo_tree", source_tree)
                            && mounted(&mounts, "sources", "artifact_file", sources)
                    }))
            })?
            .ok_or(Error::Invalid("report author receipt"))?;
        let report = SealedReport {
            source_tree: source_tree.into(),
            sources: sources.into(),
            author_receipt: author.identity,
            author_authority: author.authority,
            draft,
        };
        return Ok(
            json!({"report": host.put_report_artifact(REPORT_MEDIA, &serde_json::to_vec(&report)?)?}),
        );
    }

    let report_ref = string(&args["report"])?;
    let report: SealedReport =
        serde_json::from_slice(&host.read_report_artifact(REPORT_MEDIA, report_ref)?)?;
    if report.source_tree != source_tree || report.sources != sources {
        return Err(Error::Invalid("report Snapshot or sources lineage"));
    }

    if call.operation == CHECK {
        let mut citations = Vec::new();
        let mut malformed_citations = Vec::new();
        for text in &report.draft.citations {
            if let Some(citation) = parse_citation(text) {
                citations.push(citation);
            } else {
                malformed_citations.push(text.clone());
            }
        }
        citations.sort();
        citations.dedup();
        let (manifest_digest, citation_failures) =
            host.report_citations(call, source_tree, &citations)?;
        let passed =
            !citations.is_empty() && citation_failures.is_empty() && malformed_citations.is_empty();
        let receipt = CheckReceipt {
            report: report_ref.into(),
            source_tree: source_tree.into(),
            sources: sources.into(),
            manifest_digest,
            passed,
            citation_failures,
            malformed_citations,
        };
        let receipt = host.put_report_artifact(CHECK_MEDIA, &serde_json::to_vec(&receipt)?)?;
        return Ok(json!({"receipt": receipt, "passed": passed}));
    }

    let receipt_ref = string(&args["receipt"])?;
    let receipt: CheckReceipt =
        serde_json::from_slice(&host.read_report_artifact(CHECK_MEDIA, receipt_ref)?)?;
    let passed = receipt.passed
        && receipt.report == report_ref
        && receipt.source_tree == source_tree
        && receipt.sources == sources;
    if call.operation == VALIDATE {
        return Ok(json!({"report": report_ref, "receipt": receipt_ref, "passed": passed}));
    }
    if !passed {
        return Err(Error::Invalid("passed report check lineage"));
    }
    let verifier = evidence
        .unique(state, AGENT, |candidate| {
            Ok(candidate.authority != report.author_authority
                && candidate.value["evaluation"] == args["evaluation"]
                && evidence.context(state, candidate)?.is_some_and(|mounts| {
                    mounted(&mounts, "source_tree", "repo_tree", source_tree)
                        && mounted(&mounts, "sources", "artifact_file", sources)
                        && mounted(&mounts, "author_report", "artifact_file", report_ref)
                        && mounted(&mounts, "check_receipt", "artifact_file", receipt_ref)
                }))
        })?
        .ok_or(Error::Invalid("independent report evaluation lineage"))?;
    let accepted = boolean(&args["evaluation"]["accepted"])?;
    if string(&args["evaluation"]["reason"])?.trim().is_empty() {
        return Err(Error::Invalid("report evaluation reason"));
    }
    let verification = json!({
        "report": report_ref,
        "check_receipt": receipt_ref,
        "source_tree": source_tree,
        "sources": sources,
        "manifest_digest": receipt.manifest_digest,
        "verifier_receipt": verifier.identity,
        "evaluation": args["evaluation"],
    });
    let verification =
        host.put_report_artifact(VERIFICATION_MEDIA, &serde_json::to_vec(&verification)?)?;
    Ok(json!({"report": report_ref, "verification": verification, "accepted": accepted}))
}
