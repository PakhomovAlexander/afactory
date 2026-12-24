use afl_sim::Suite;
use serde_json::json;

const BENCH_WORKFLOW: &str = r#"afl 1
import "@af/bench@1" as bench
import "@af/git@1" as git

workflow bench_stage4b {
  inputs {
    repo_ref: git.RepoSlug within policy.allowed_repos
    target_branch: git.Branch
    objective_metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
  }
  limits {
    max_active_wall: 2h
    max_wall: 2h
  }
  step baseline = call bench.run_suite@1(
    repo_ref: in.repo_ref
    branch: "main"
    metric: in.objective_metric
    timeout: 20m
  )
  step trial = call bench.run_patch@1(
    repo_ref: baseline.verified_repo
    origin_base_sha: baseline.resolved_commit
    base_ref: baseline.resolved_commit
    patch_ref: in.patch_ref
    metric: baseline.verified_metric
    expected_worker_fingerprint: baseline.worker_fingerprint
    timeout: 25m
  )
  step eval = call bench.evaluate_delta@1(
    baseline_report: baseline.report_digest
    candidate_report: trial.report_digest
    expected_worker_fingerprint: baseline.worker_fingerprint
    actual_worker_fingerprint: trial.worker_fingerprint
    harness_integrity_digest: trial.harness_integrity_digest
    candidate_score: trial.score
    best_score: baseline.score
    timeout: 5m
  )
  outputs {
    is_improvement: eval.is_improvement
    measured_score: eval.measured_score
    report_digest: eval.report_digest
    harness_integrity_digest: trial.harness_integrity_digest
  }
}
"#;

const TRIAGE_WORKFLOW: &str = r#"afl 1
import "@std/types@1" as std
import "@std/agent@1" as std_agent

workflow triage_stage4b {
  inputs {
    episode_slug: std.Slug
    host_owner: Principal
    guest_email: std.Email
    topic: Text
    sponsor_fee_cents: Int<0..500000> = 0
    target_release_at: Timestamp
  }
  limits {
    max_active_wall: 1h
    max_wall: 2d
  }
  step approve = decide(
    choice: ["approve", "reject"]
    authorized_choices: ["approve"]
    quorum: 1 of policy.producers
    exclude: [run.started_by]
    expires: 1d
    bind: [in.episode_slug, in.host_owner, in.guest_email, in.topic, in.sponsor_fee_cents, in.target_release_at]
  )
  require approve is "approve" else cancel("rejected")
  step sanitized = call std_agent.triage_untrusted@1(
    episode_slug: in.episode_slug
    host_owner: in.host_owner
    guest_email: in.guest_email
    topic: in.topic
    sponsor_fee_cents: in.sponsor_fee_cents
    target_release_at: in.target_release_at
    endorse_with: approve
    timeout: 10m
  )
  outputs {
    episode_slug: sanitized.episode_slug
    verified_host: sanitized.verified_host
    guest_email: sanitized.guest_email
    topic: sanitized.topic
    sponsor_fee_cents: sanitized.sponsor_fee_cents
    target_release_at: sanitized.target_release_at
  }
}
"#;

fn run_suite(workflow: &str, suite_json: serde_json::Value) {
    let suite = Suite::parse(&suite_json.to_string()).expect("valid suite");
    let compilation = afl_ir::compile("stage4b.afl", workflow).expect("workflow compiles");
    let reports = suite.run(&compilation.ir, 1, false);
    for report in reports {
        assert!(
            report.passed,
            "simulation case failed: {}",
            report.failure_summary()
        );
    }
}

#[test]
fn bench_attestation_and_evaluate_delta_simulator_cases() {
    let baseline = json!({
        "verified_repo": "acme/af-engine",
        "verified_metric": "p99_dispatch_us",
        "resolved_commit": "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa",
        "tree_ref": "artifact:sha256:000000000000000000000000000000000000000000000000000000000000aaaa@application/vnd.af.tree:1024",
        "empty_diff_ref": "artifact:sha256:f0e62b10b87c5e355f06728c7240d9282c59dd8b0dbab4474cc837e3a7ae1708@text/x-patch:0",
        "empty_diff_digest": "sha256:4ac13ef0a52d8d990f516158601647e67aff142ac34c9e7fa03acf4363f0f224",
        "score": 840,
        "report_digest": "sha256:263baa9f3fe8c0200d66eb95b8ebfdf2eacb8b00ab3705ced35bfe51ecfd381b",
        "worker_fingerprint": "hw:epyc-9354-linux-x86_64:rev4",
        "harness_integrity_digest": "sha256:e229a589494801a9818b901c49bc6e193b2cc51a00879107258c7214cceb48b5",
        "profile_ref": "artifact:sha256:ad948fc48684bb9a52b3f2e6c95920870a58e9daa24d63ea5b685ead58170a5e@application/octet-stream:65536"
    });
    let inputs = json!({
        "repo_ref": "acme/af-engine",
        "target_branch": "main",
        "objective_metric": "p99_dispatch_us",
        "patch_ref": "artifact:sha256:86bfd403c385f01df54b6d5c4e5d9f907c38d8b3e3d83fdb617ef2977f0bd79e@text/x-patch:2048"
    });
    let good_trial = json!({
        "patch_sha": "sha1:1111111111111111111111111111111111111111",
        "tree_ref": "artifact:sha256:1111111111111111111111111111111111111111111111111111111111111111@application/vnd.af.tree:1200",
        "diff_ref": "artifact:sha256:fd75f3be3cecb8d77280f49cb797213203e4518dac5caf9302550d5cd74b841e@text/x-patch:2048",
        "diff_digest": "sha256:7a8400cdb9a8c1d2295e9fe64855281c865bed5c4b7b01850583dbe420b0ce22",
        "changed_paths": ["crates/afl-engine/src/slot_queue.rs"],
        "report_digest": "sha256:661a4a76b3deb8ecf12b345e523cc390807815ff50a120867083c9da8a10a905",
        "worker_fingerprint": "hw:epyc-9354-linux-x86_64:rev4",
        "harness_integrity_digest": "sha256:e229a589494801a9818b901c49bc6e193b2cc51a00879107258c7214cceb48b5",
        "score": 690,
        "touches_protected_paths": false
    });
    let mut mismatched_fp_trial = good_trial.clone();
    mismatched_fp_trial["worker_fingerprint"] = json!("hw:apple-m4-darwin-arm64:rev1");

    let mut patch_reused_as_harness = good_trial.clone();
    patch_reused_as_harness["harness_integrity_digest"] =
        json!("sha256:86bfd403c385f01df54b6d5c4e5d9f907c38d8b3e3d83fdb617ef2977f0bd79e");

    let mut sha1_harness = good_trial.clone();
    sha1_harness["harness_integrity_digest"] =
        json!("sha1:1111111111111111111111111111111111111111");

    let mut bad_baseline_harness = baseline.clone();
    bad_baseline_harness["harness_integrity_digest"] =
        json!("sha1:1111111111111111111111111111111111111111");

    let suite = json!({
        "schema": "afl/sim-suite@2",
        "scenario": "bench_stage4b.afl",
        "mocks_mode": "strict",
        "policy": {
            "allowed_repos": ["acme/af-engine"],
            "allowed_metrics": ["p99_dispatch_us"]
        },
        "trust": {
            "owners": {
                "research_owners": ["principal:perf-owner@acme.example"]
            }
        },
        "cases": [
            {
                "name": "attested_improvement_succeeds",
                "run_meta": {
                    "started_by": "principal:research-bot@acme.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "baseline": baseline,
                    "trial": good_trial,
                    "eval": {
                        "is_improvement": true,
                        "measured_score": 690,
                        "report_digest": "sha256:e1b53d80e6ff6b3f2c78ce03592652800be90f8288a019c66a4bd362574aed21"
                    }
                },
                "expect": {
                    "status": "succeeded",
                    "outputs": {
                        "is_improvement": true,
                        "measured_score": 690,
                        "harness_integrity_digest": "sha256:e229a589494801a9818b901c49bc6e193b2cc51a00879107258c7214cceb48b5"
                    }
                }
            },
            {
                "name": "incomparable_worker_fingerprint_error_maps_to_e0605",
                "run_meta": {
                    "started_by": "principal:research-bot@acme.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "baseline": baseline,
                    "trial": {
                        "error": "IncomparableWorkerFingerprint",
                        "worker_fingerprint": "hw:apple-m4-darwin-arm64:rev1"
                    }
                },
                "expect": {
                    "status": "failed",
                    "error_code": "E0605"
                }
            },
            {
                "name": "mismatched_worker_fingerprint_output_rejected",
                "run_meta": {
                    "started_by": "principal:research-bot@acme.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "baseline": baseline,
                    "trial": mismatched_fp_trial
                },
                "expect": {
                    "status": "failed",
                    "error_code": "E0605"
                }
            },
            {
                "name": "patch_digest_reused_as_harness_integrity_digest_rejected",
                "run_meta": {
                    "started_by": "principal:research-bot@acme.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "baseline": baseline,
                    "trial": patch_reused_as_harness
                },
                "expect": {
                    "status": "failed",
                    "error_code": "E0605"
                }
            },
            {
                "name": "non_sha256_harness_integrity_digest_rejected",
                "run_meta": {
                    "started_by": "principal:research-bot@acme.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "baseline": baseline,
                    "trial": sha1_harness
                },
                "expect": {
                    "status": "failed",
                    "error_code": "E0605"
                }
            },
            {
                "name": "evaluate_delta_disagreeing_with_scores_rejected",
                "run_meta": {
                    "started_by": "principal:research-bot@acme.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "baseline": baseline,
                    "trial": good_trial,
                    "eval": {
                        "is_improvement": false,
                        "measured_score": 690,
                        "report_digest": "sha256:e1b53d80e6ff6b3f2c78ce03592652800be90f8288a019c66a4bd362574aed21"
                    }
                },
                "expect": {
                    "status": "failed",
                    "error_code": "E0605"
                }
            },
            {
                "name": "run_suite_non_sha256_harness_integrity_digest_rejected",
                "run_meta": {
                    "started_by": "principal:research-bot@acme.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "baseline": bad_baseline_harness
                },
                "expect": {
                    "status": "failed",
                    "error_code": "E0605"
                }
            }
        ]
    });

    run_suite(BENCH_WORKFLOW, suite);
}

#[test]
fn triage_untrusted_jcs_promotion_and_tamper_rejection_simulator_cases() {
    let inputs = json!({
        "episode_slug": "ep-042-durable-agents",
        "host_owner": "principal:alice@podcast.example",
        "guest_email": "ada@example.org",
        "topic": "Raw untrusted topic",
        "sponsor_fee_cents": 25000,
        "target_release_at": 1_797_768_000_000_i64
    });
    let suite = json!({
        "schema": "afl/sim-suite@2",
        "scenario": "triage_stage4b.afl",
        "mocks_mode": "strict",
        "policy": {},
        "trust": {
            "owners": {
                "producers": ["principal:alice@podcast.example"]
            }
        },
        "cases": [
            {
                "name": "identical_promoted_fields_and_rewritten_text_succeeds",
                "run_meta": {
                    "started_by": "principal:ops-bot@podcast.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "approve": {
                        "decision": "approve",
                        "signers": ["principal:alice@podcast.example"]
                    },
                    "sanitized": {
                        "episode_slug": "ep-042-durable-agents",
                        "verified_host": "principal:alice@podcast.example",
                        "guest_email": "ada@example.org",
                        "topic": "Sanitized concise topic summary",
                        "sponsor_fee_cents": 25000,
                        "target_release_at": 1_797_768_000_000_i64
                    }
                },
                "expect": {
                    "status": "succeeded",
                    "outputs": {
                        "episode_slug": "ep-042-durable-agents",
                        "verified_host": "principal:alice@podcast.example",
                        "topic": "Sanitized concise topic summary",
                        "sponsor_fee_cents": 25000
                    }
                }
            },
            {
                "name": "tampered_promoted_host_rejected_with_e0506",
                "run_meta": {
                    "started_by": "principal:ops-bot@podcast.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "approve": {
                        "decision": "approve",
                        "signers": ["principal:alice@podcast.example"]
                    },
                    "sanitized": {
                        "episode_slug": "ep-042-durable-agents",
                        "verified_host": "principal:mallory@evil.example",
                        "guest_email": "ada@example.org",
                        "topic": "Sanitized concise topic summary",
                        "sponsor_fee_cents": 25000,
                        "target_release_at": 1_797_768_000_000_i64
                    }
                },
                "expect": {
                    "status": "failed",
                    "error_code": "E0506"
                }
            },
            {
                "name": "tampered_promoted_fee_rejected_with_e0506",
                "run_meta": {
                    "started_by": "principal:ops-bot@podcast.example",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {
                    "approve": {
                        "decision": "approve",
                        "signers": ["principal:alice@podcast.example"]
                    },
                    "sanitized": {
                        "episode_slug": "ep-042-durable-agents",
                        "verified_host": "principal:alice@podcast.example",
                        "guest_email": "ada@example.org",
                        "topic": "Sanitized concise topic summary",
                        "sponsor_fee_cents": 99999,
                        "target_release_at": 1_797_768_000_000_i64
                    }
                },
                "expect": {
                    "status": "failed",
                    "error_code": "E0506"
                }
            }
        ]
    });

    run_suite(TRIAGE_WORKFLOW, suite);
}
