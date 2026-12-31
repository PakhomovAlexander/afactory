use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::atomic::AtomicBool,
};

use afl_engine::{
    approval::{Admission, RunContext, VerifiedTrust},
    reducer::{
        Outcome as RunOutcome, Program, Result,
        execution::{
            Adapter, Allowance, Call, ClockEvidence, ClockSample, DispatchKind, ExecutionPolicy,
            Host, OperationPin, builtin_review,
        },
    },
    storage::{EffectRequest, Store},
};
use serde_json::{Value, json};
use tempfile::tempdir;

use super::fixture::{Fixture, NOW, REPO, digest, run, start};

struct ReportHost<'a> {
    dir: &'a Path,
    pin: &'a ExecutionPolicy,
    trust: VerifiedTrust,
    cancellation: AtomicBool,
    mode: &'a str,
}

impl Host for ReportHost<'_> {
    fn trust(&self) -> &VerifiedTrust {
        &self.trust
    }

    fn clock(&self) -> Result<ClockSample> {
        Ok(ClockSample {
            evidence: self.pin.origin.clone(),
            observed_utc_ms: NOW,
        })
    }

    fn revoked(&self) -> Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }

    fn cancellation(&self) -> &AtomicBool {
        &self.cancellation
    }

    fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
        Ok((self, &self.pin.providers[call.provider.unwrap()]))
    }

    fn authorize(&self, _: &RunContext, _: &Call<'_>) -> Result<()> {
        Ok(())
    }

    fn report_source(&self, _: &str) -> Result<()> {
        Ok(())
    }

    fn report_citations(
        &self,
        _: &Call<'_>,
        _: &str,
        citations: &[af_contracts::task::document::RepositoryCitationV1],
    ) -> Result<(
        String,
        Vec<af_contracts::task::report_domain::ReportCitationFailureV1>,
    )> {
        use af_contracts::task::report_domain::{
            ReportCitationFailureReasonV1, ReportCitationFailureV1,
        };
        let failures = citations
            .iter()
            .filter(|citation| citation.path != "src/lib.rs")
            .map(|citation| ReportCitationFailureV1 {
                citation: citation.clone(),
                reason: ReportCitationFailureReasonV1::Absent,
            })
            .collect();
        Ok((digest('d'), failures))
    }

    fn put_report_artifact(&self, media: &str, bytes: &[u8]) -> Result<String> {
        let hash = afl_ir::source_digest(std::str::from_utf8(bytes).unwrap());
        fs::write(self.dir.join(&hash[7..]), bytes).unwrap();
        Ok(format!("artifact:{hash}@{media}:{}", bytes.len()))
    }

    fn read_report_artifact(&self, media: &str, reference: &str) -> Result<Vec<u8>> {
        let reference = afl_ir::value::ArtifactRef::parse(reference).unwrap();
        assert_eq!(reference.media_type, media);
        let bytes = fs::read(self.dir.join(&reference.digest[7..])).unwrap();
        assert_eq!(bytes.len() as u64, reference.size);
        assert_eq!(
            afl_ir::source_digest(std::str::from_utf8(&bytes).unwrap()),
            reference.digest
        );
        Ok(bytes)
    }
}

impl Adapter for ReportHost<'_> {
    fn dispatch(&self, call: &Call<'_>, _: &EffectRequest) -> Result<Value> {
        let mode = self.mode.strip_prefix("report-").unwrap();
        if call.provider == Some("evaluator") {
            fs::write(self.dir.join("report-verifier-ran"), b"yes").unwrap();
            return Ok(json!({"evaluation": {"accepted": true, "reason": "Fixture verified"}}));
        }
        let citation = match mode {
            "absent" => "src/absent.rs:1",
            "invalid" => "src/lib.rs:0",
            _ => "src/lib.rs:1",
        };
        Ok(json!({"draft": {"body": "Fixture report", "citations": [citation]}}))
    }
}

#[test]
fn snapshot_report_gates_verification_and_rejects_unrelated_receipt() {
    use afl_engine::reducer::report::{CHECK_MEDIA, VERIFICATION_MEDIA};
    const SOURCE: &str = r#"afl 1
import "@af/git@1" as git
import "@af/report@1" as reports
import "@std/agent@1" as agents
defaults @af/report@1 { timeout: 1s }
schema AuthorResult { draft: reports.Draft }
schema VerifierResult { evaluation: agents.EvalVerdict }
workflow report_fixture {
  inputs { source_tree: git.RepoTree, sources: ArtifactRef, external_check: ArtifactRef, use_external: Bool }
  limits { max_active_wall: 3m, max_wall: 3m, max_cost_usd: 1 }
  agent author { provider: env.fixture, timeout: 1s, read_only: true, filesystem_access: read_only, result_schema: AuthorResult }
  agent verifier { provider: env.evaluator, timeout: 1s, read_only: true, filesystem_access: read_only, result_schema: VerifierResult }
  context author_ctx {
    filesystem: { entries: {
      "source_tree": { source: in.source_tree, access: read_only }
      "sources": { source: in.sources, access: read_only }
    } }
    max_tokens: 1000
    on_overflow: fail
  }
  step authored = agent.run(agent: author, context: author_ctx)
  step sealed = call reports.seal@1(source_tree: in.source_tree, sources: in.sources, draft: authored.draft)
  step check = call reports.check@1(source_tree: in.source_tree, sources: in.sources, report: sealed.report)
  require check.passed else cancel("Citation check failed")
  let receipt = branch in.use_external {
    true => { emit in.external_check }
    else => { emit check.receipt }
  }
  step validated = call reports.validate@1(source_tree: in.source_tree, sources: in.sources, report: sealed.report, receipt: receipt)
  require validated.passed else cancel("Check lineage failed")
  context verifier_ctx {
    filesystem: { entries: {
      "source_tree": { source: in.source_tree, access: read_only }
      "sources": { source: in.sources, access: read_only }
      "author_report": { source: validated.report, access: read_only }
      "check_receipt": { source: validated.receipt, access: read_only }
    } }
    max_tokens: 1000
    on_overflow: fail
  }
  step evaluation = agent.run(agent: verifier, context: verifier_ctx)
  step accepted = call reports.accept@1(source_tree: in.source_tree, sources: in.sources, report: validated.report, receipt: validated.receipt, evaluation: evaluation.evaluation)
  outputs { accepted: accepted }
}
"#;
    for (mode, cancellation) in [
        ("report-good", None),
        ("report-absent", Some("Citation check failed")),
        ("report-invalid", Some("Citation check failed")),
        ("report-mismatched", Some("Check lineage failed")),
    ] {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let fixture = Fixture::new();
        let trust = format!(
            r#"{}
[workflows.report_fixture]
repositories = ["{REPO}"]
allowed_ops = ["@std/agent@1.run@1", "@af/report@1.seal@1", "@af/report@1.check@1", "@af/report@1.validate@1", "@af/report@1.accept@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[packages."@af/report@1"]
allowed_ops = ["seal", "check", "validate", "accept"]
allowed_effect_classes = ["read_only"]
"#,
            fixture.trust_body_with_pr_read(false),
        );
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&trust), &fixture.anchor(), NOW).unwrap();
        let mut pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "fixture-boot".into(),
                boot_ms: 0,
                utc_upper_ms: NOW,
                utc_lower_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 50,
                tokens: 2000,
            },
            operations: BTreeMap::new(),
            providers: BTreeMap::new(),
        };
        let mut provider = OperationPin {
            adapter_digest: digest('a'),
            authority_instance_id: "fixture-author".into(),
            kind: DispatchKind::Provider,
            ceiling: Allowance {
                cost_microusd: 10,
                tokens: 1000,
            },
        };
        pin.providers.insert("fixture".into(), provider.clone());
        provider.authority_instance_id = "fixture-independent".into();
        pin.providers.insert("evaluator".into(), provider);
        for op in ["seal", "check", "validate", "accept"] {
            let id = format!("@af/report@1.{op}@1");
            pin.operations
                .insert(id.clone(), builtin_review(&id).unwrap());
        }
        let host = ReportHost {
            dir: path,
            pin: &pin,
            trust,
            cancellation: AtomicBool::new(false),
            mode,
        };
        let source = path.join("workflow.afl");
        fs::write(&source, SOURCE).unwrap();
        let loaded = afl_ir::package::load(&source, afl_ir::package::LockMode::Generate).unwrap();
        let program = Program::compile(&loaded, "workflow.afl").unwrap();
        let tree = format!(
            "artifact:{}@application/vnd.afl.local-tree+json:45",
            digest('a')
        );
        let sources = format!("artifact:{}@application/json:45", digest('b'));
        let mismatched = json!({
            "report": format!("artifact:{}@application/vnd.afl.sealed-report-v1+json:5", digest('c')),
            "source_tree": tree, "sources": sources, "passed": true,
            "manifest_digest": digest('d'), "citation_failures": [], "malformed_citations": [],
        });
        let external_check = host
            .put_report_artifact(CHECK_MEDIA, &serde_json::to_vec(&mismatched).unwrap())
            .unwrap();
        let inputs = json!({
            "source_tree": tree, "sources": sources, "external_check": external_check,
            "use_external": mode == "report-mismatched",
        });
        let policy = json!({});
        let run = program
            .execution_context(run(&host.trust, false), &inputs, &policy, &pin)
            .unwrap();
        let mut store = Store::create(path.join("store.sqlite")).unwrap();
        start(
            &mut store,
            &fixture,
            &run,
            &Admission {
                trust: &host.trust,
                revoked: &BTreeSet::new(),
                now_ms: NOW,
            },
        );
        let outcome = program
            .execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host)
            .unwrap_or_else(|error| panic!("{mode}: {error}"));
        assert_eq!(
            path.join("report-verifier-ran").exists(),
            cancellation.is_none(),
            "{mode}"
        );
        if let Some(reason) = cancellation {
            assert!(matches!(outcome, RunOutcome::Cancelled(text) if text.contains(reason)));
        } else {
            let RunOutcome::Succeeded(output) = outcome else {
                panic!("{outcome:?}")
            };
            let result = &output["accepted"];
            assert_eq!(result["accepted"], true);
            let verified: Value = serde_json::from_slice(
                &host
                    .read_report_artifact(
                        VERIFICATION_MEDIA,
                        result["verification"].as_str().unwrap(),
                    )
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(verified["report"], result["report"]);
            assert_eq!(verified["source_tree"], tree);
            assert_eq!(verified["manifest_digest"], digest('d'));
        }
    }
}
