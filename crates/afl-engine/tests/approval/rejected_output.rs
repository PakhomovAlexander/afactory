use super::*;
use afl_engine::{
    reducer::execution::{BenchHarnessAnchor, MetricDirection, sign_bench_attestation},
    storage::EffectKey,
};

const SUITE: &str = "@af/bench@1.run_suite@1";
const PATCH: &str = "@af/bench@1.run_patch@1";
const TRIAGE: &str = "@std/agent@1.triage_untrusted@1";
const HARNESS_KEY: [u8; 32] = [7; 32];
const METRIC: &str = "p99_dispatch_us";
const MEASURED: Allowance = Allowance {
    cost_microusd: 142,
    tokens: 12,
};
const RESERVED: Allowance = Allowance {
    cost_microusd: 200,
    tokens: 20,
};

const SOURCE: &str = r#"afl 1
import "@af/bench@1" as bench
import "@std/agent@1" as std_agent
import "@std/types@1" as std

workflow rejected_output {
  inputs {
    metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
    episode_slug: std.Slug
    host_owner: Principal
    guest_email: std.Email
    topic: Text
    sponsor_fee_cents: Int<0..500000>
    target_release_at: Timestamp
  }
  limits { max_active_wall: 3m, max_wall: 6m, max_cost_usd: 1 }
  step suite = call bench.run_suite@1(
    repo_ref: "PakhomovAlexander/afactory", branch: "main", metric: in.metric, timeout: 1m
  )
  step patch = call bench.run_patch@1(
    repo_ref: suite.verified_repo,
    origin_base_sha: suite.resolved_commit,
    base_ref: suite.resolved_commit,
    patch_ref: in.patch_ref,
    metric: suite.verified_metric,
    expected_worker_fingerprint: suite.worker_fingerprint,
    timeout: 1m
  )
  step approve = decide(
    choice: ["ok", "no"], authorized_choices: ["ok"],
    quorum: 1 of policy.maintainers, exclude: [run.started_by], expires: 2m,
    bind: [in.episode_slug, in.host_owner, in.guest_email, in.topic, in.sponsor_fee_cents, in.target_release_at]
  )
  require approve is "ok" else cancel("rejected")
  step triage = call std_agent.triage_untrusted@1(
    episode_slug: in.episode_slug,
    host_owner: in.host_owner,
    guest_email: in.guest_email,
    topic: in.topic,
    sponsor_fee_cents: in.sponsor_fee_cents,
    target_release_at: in.target_release_at,
    endorse_with: approve,
    timeout: 1m
  )
  outputs { score: patch.score, topic: triage.topic }
}
"#;

struct OutputHost<'a> {
    host: TestHost<'a>,
    rejected: Option<&'static str>,
    usage: Option<Allowance>,
    dispatched: Mutex<BTreeMap<String, EffectKey>>,
}

impl Host for OutputHost<'_> {
    fn trust(&self) -> &VerifiedTrust {
        self.host.trust()
    }

    fn clock(&self) -> Result<ClockSample> {
        self.host.clock()
    }

    fn revoked(&self) -> Result<BTreeSet<String>> {
        self.host.revoked()
    }

    fn cancellation(&self) -> &AtomicBool {
        self.host.cancellation()
    }

    fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
        Ok((self, &self.host.pin.operations[call.operation]))
    }

    fn authorize(&self, _: &RunContext, _: &Call<'_>) -> Result<()> {
        Ok(())
    }

    fn decision(&self, prepared: &PreparedDecision) -> Result<Option<DecisionResponse>> {
        self.host.decision(prepared)
    }

    fn bench_harness_anchor(&self, call: &Call<'_>) -> Result<BenchHarnessAnchor> {
        Ok(BenchHarnessAnchor {
            verifying_key: SigningKey::from_bytes(&HARNESS_KEY)
                .verifying_key()
                .to_bytes(),
            adapter_digest: call.pin.adapter_digest.clone(),
            harness_integrity_digest: digest('b'),
            metric_directions: BTreeMap::from([(METRIC.into(), MetricDirection::LowerIsBetter)]),
        })
    }
}

impl Adapter for OutputHost<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> Result<Value> {
        let previous = self
            .dispatched
            .lock()
            .unwrap()
            .insert(call.operation.into(), effect.key.clone());
        assert!(previous.is_none(), "redispatched {}", call.operation);
        let tree_ref = format!("artifact:{}@application/x-git-tree:10", digest('c'));
        let empty_digest = format!(
            "sha256:{}",
            af_contracts::hex::encode(&sha2::Sha256::digest(b""))
        );
        let mut output = match call.operation {
            SUITE => json!({
                "verified_repo": REPO,
                "verified_metric": METRIC,
                "resolved_commit": SHA,
                "tree_ref": tree_ref,
                "empty_diff_ref": format!("artifact:{empty_digest}@text/x-patch:0"),
                "empty_diff_digest": empty_digest,
                "profile_ref": format!("artifact:{}@application/json:10", digest('d')),
                "score": 100,
                "report_digest": digest('e'),
                "worker_fingerprint": "fixture-worker",
                "harness_integrity_digest": digest('b'),
            }),
            PATCH => json!({
                "patch_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "tree_ref": tree_ref,
                "diff_ref": format!("artifact:{}@text/x-patch:10", digest('f')),
                "diff_digest": digest('f'),
                "changed_paths": ["src/lib.rs"],
                "score": 80,
                "report_digest": digest('0'),
                "worker_fingerprint": "fixture-worker",
                "harness_integrity_digest": digest('b'),
                "touches_protected_paths": false,
            }),
            TRIAGE => {
                let args = call.arguments;
                return Ok(json!({
                    "episode_slug": args["episode_slug"],
                    "verified_host": if self.rejected == Some(TRIAGE) { OWNER } else { MAINTAINER },
                    "guest_email": args["guest_email"],
                    "topic": "Sanitized topic",
                    "sponsor_fee_cents": args["sponsor_fee_cents"],
                    "target_release_at": args["target_release_at"],
                }));
            }
            other => panic!("unexpected operation {other}"),
        };
        output["harness_attestation"] = json!(sign_bench_attestation(
            &HARNESS_KEY,
            &effect.run_id,
            call.frame.as_str(),
            call.operation,
            call.arguments,
            &output,
            MetricDirection::LowerIsBetter,
        )?);
        if self.rejected == Some(call.operation) {
            output["score"] = json!(75);
        }
        Ok(output)
    }

    fn dispatch_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> Result<(Value, Option<Allowance>)> {
        let usage = if self.rejected == Some(call.operation) {
            self.usage
        } else {
            Some(MEASURED)
        };
        Ok((self.dispatch(call, effect)?, usage))
    }
}

fn exercise(rejected: Option<&'static str>, usage: Option<Allowance>) {
    let dir = tempdir().unwrap();
    let fixture = Fixture::new();
    let body = fixture.trust_body_with_pr_read(false).replace(
        r#"allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]

[packages."@std/notify@1"]"#,
        r#"allowed_ops = ["run", "triage_untrusted"]
allowed_effect_classes = ["sandbox_exec"]

[packages."@std/notify@1"]"#,
    );
    let body = format!(
        r#"{body}
[packages."@af/bench@1"]
allowed_ops = ["run_suite", "run_patch"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "verified_op"
allowed_attestations = ["harness_integrity_digest"]

[workflows.rejected_output]
repositories = ["{REPO}"]
allowed_ops = ["{SUITE}", "{PATCH}", "{TRIAGE}"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
    );
    fs::write(dir.path().join("trust.toml"), fixture.sign_trust(&body)).unwrap();
    let program = pinned(dir.path(), Some(SOURCE));
    let mut policy = pin(SUITE, 120);
    policy.run_ceiling.cost_microusd = 1_000;
    let suite = policy.operations.get_mut(SUITE).unwrap();
    suite.ceiling = RESERVED;
    let suite = suite.clone();
    policy.operations.insert(PATCH.into(), suite.clone());
    policy.operations.insert(TRIAGE.into(), suite);
    let host = OutputHost {
        host: TestHost::new(dir.path(), &policy, "output"),
        rejected,
        usage,
        dispatched: Default::default(),
    };
    let inputs = json!({
        "metric": METRIC,
        "patch_ref": format!("artifact:{}@text/x-patch:10", digest('9')),
        "episode_slug": "ep-042",
        "host_owner": MAINTAINER,
        "guest_email": "ada@example.org",
        "topic": "Raw topic",
        "sponsor_fee_cents": 25000,
        "target_release_at": NOW,
    });
    let bindings = json!({"allowed_metrics": [METRIC]});
    let run = program
        .execution_context(run(host.trust(), false), &inputs, &bindings, &policy)
        .unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    start(
        &mut store,
        &fixture,
        &run,
        &Admission {
            trust: host.trust(),
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    let execute =
        |store: &mut Store| program.execute(store, &run.run_id, &inputs, &bindings, &policy, &host);
    let first = execute(&mut store);
    let expected = RunOutcome::Succeeded(json!({"score": 80, "topic": "Sanitized topic"}));
    if let Some(operation) = rejected {
        let message = if operation == TRIAGE {
            "triage_untrusted promoted field differs from endorsed canonical JCS"
        } else {
            "benchmark harness attestation verification failed"
        };
        assert!(
            matches!(first, Err(ReduceError::Invalid(actual)) if actual == message),
            "{operation}: {first:?}"
        );
    } else {
        assert_eq!(first.unwrap(), expected);
    }

    drop(store);
    let mut store = Store::open(&path).unwrap();
    let check_budget = |completed: u64, ambiguous: u64| {
        let connection = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let totals: (i64, i64, i64) = connection
            .query_row(
                "SELECT count(*), sum(cost_microusd), sum(tokens) FROM operation_attempts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let expected = [
            completed + ambiguous,
            completed * MEASURED.cost_microusd + ambiguous * RESERVED.cost_microusd,
            completed * MEASURED.tokens + ambiguous * RESERVED.tokens,
        ]
        .map(|value| i64::try_from(value).unwrap());
        assert_eq!([totals.0, totals.1, totals.2], expected);
    };
    let check_effects = |store: &Store| {
        for (operation, key) in host.dispatched.lock().unwrap().iter() {
            let (_, state) = store.effect(key).unwrap().unwrap();
            if Some(operation.as_str()) == rejected {
                assert_eq!(state, EffectState::Ambiguous, "{operation}");
                assert_eq!(
                    store.provider_failure_usage(key).unwrap(),
                    usage,
                    "{operation}"
                );
            } else {
                assert!(matches!(state, EffectState::Completed(_)), "{operation}");
                assert_eq!(
                    store.provider_failure_usage(key).unwrap(),
                    None,
                    "{operation}"
                );
            }
        }
    };
    check_effects(&store);
    let (completed, ambiguous) = match rejected {
        Some(SUITE) => (0, 1),
        Some(PATCH) => (1, 1),
        Some(TRIAGE) => (2, 1),
        None => (3, 0),
        _ => unreachable!(),
    };
    check_budget(completed, ambiguous);
    if let Some(operation) = rejected {
        let frame = match operation {
            SUITE => "fk1:suite",
            PATCH => "fk1:patch",
            TRIAGE => "fk1:triage",
            _ => unreachable!(),
        };
        assert!(
            matches!(execute(&mut store), Err(ReduceError::UnknownOutcome(actual)) if actual == frame)
        );
    } else {
        assert_eq!(execute(&mut store).unwrap(), expected);
    }
    check_effects(&store);
    check_budget(completed, ambiguous);
}

#[test]
fn suite_rejected_with_usage() {
    exercise(Some(SUITE), Some(MEASURED));
}

#[test]
fn suite_rejected_without_usage() {
    exercise(Some(SUITE), None);
}

#[test]
fn patch_rejected_with_usage() {
    exercise(Some(PATCH), Some(MEASURED));
}

#[test]
fn patch_rejected_without_usage() {
    exercise(Some(PATCH), None);
}

#[test]
fn triage_rejected_with_usage() {
    exercise(Some(TRIAGE), Some(MEASURED));
}

#[test]
fn triage_rejected_without_usage() {
    exercise(Some(TRIAGE), None);
}

#[test]
fn successful_calls_replay() {
    exercise(None, None);
}
