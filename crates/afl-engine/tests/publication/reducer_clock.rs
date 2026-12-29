use super::*;
use afl_engine::{
    publication::{PendingConsumer, VerifiedReport},
    reducer::{
        Error as ReduceError, Outcome, Program, Result as ReduceResult,
        execution::{
            Adapter, Allowance, Call, ClockEvidence, ClockSample, DecisionResponse, DispatchKind,
            ExecutionPolicy, Host, OperationPin, PublicationAdapter, PublicationCall,
        },
    },
    storage::EffectRequest,
};
use afl_ir::package::{self, LockMode};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicI64, Ordering},
};

const FETCH_PR: &str = "@af/git@1.fetch_pr@1";
const WORKFLOW: &str = r#"afl 1
import "@af/git@1" as git
workflow reference {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    head: git.Sha
    pr: Int<1..999999>
  }
  limits { max_wall: 5m, max_active_wall: 3m }
  step snap = call git.fetch_pr@1(repo: in.repo, pr_number: in.pr, head_sha: in.head, timeout: 1m)
  step approve = decide(choice: ["merge", "reject"], authorized_choices: ["merge"], quorum: 1 of policy.maintainers, require: [policy.ci_owners], exclude: [snap.contributors, run.started_by], expires: 2m, bind: [in.repo, in.pr, snap.base_branch, snap.base_sha, in.head, snap.diff_digest])
  require approve is "merge" else cancel("Merge declined")
  step merge = call git.merge@1(repo: in.repo, pr_number: in.pr, base_branch: snap.base_branch, base_sha: snap.base_sha, head_sha: in.head, diff_digest: snap.diff_digest, endorse_with: approve, timeout: 1m)
  outputs { commit_sha: merge.commit_sha }
}
"#;

struct ClockHost<'a> {
    setup: &'a Setup,
    report: &'a VerifiedReport,
    pin: &'a ExecutionPolicy,
    service: Mutex<Service>,
    cancellation: AtomicBool,
    reads: AtomicI64,
    rollback_at: Option<i64>,
    pending: Option<Pending>,
    answered: AtomicBool,
    late_ms: AtomicI64,
}

/// What a merge finds when its approval was announced but never delivered, and has expired.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pending {
    Unchanged,
    MovedBase,
    Unavailable,
    ChecksPendingBeforeVote,
    ChecksPendingWithVote,
    DeniedBeforeCheckpoint,
    DeniedWithQuorum,
}

impl Host for ClockHost<'_> {
    fn trust(&self) -> &VerifiedTrust {
        &self.setup.trust
    }

    fn clock(&self) -> ReduceResult<ClockSample> {
        let read = self.reads.fetch_add(1, Ordering::Relaxed) + 1;
        let elapsed = read * 5 + self.late_ms.load(Ordering::Relaxed);
        Ok(ClockSample {
            evidence: ClockEvidence {
                boot_id: self.pin.origin.boot_id.clone(),
                boot_ms: elapsed as u64,
                utc_upper_ms: NOW + 120 + elapsed,
                utc_lower_ms: NOW + 80 + elapsed,
            },
            observed_utc_ms: NOW + 100 + elapsed
                - if self.rollback_at == Some(read) { 6 } else { 0 },
        })
    }

    fn revoked(&self) -> ReduceResult<BTreeSet<String>> {
        // A denying maintainer is revoked before the run resumes.
        Ok(
            if self.pending == Some(Pending::DeniedBeforeCheckpoint)
                && self.late_ms.load(Ordering::Relaxed) > 0
            {
                BTreeSet::from([MAINTAINER.into()])
            } else {
                BTreeSet::new()
            },
        )
    }

    fn cancellation(&self) -> &AtomicBool {
        &self.cancellation
    }

    fn adapter(&self, call: &Call<'_>) -> ReduceResult<(&dyn Adapter, &OperationPin)> {
        assert_eq!(call.operation, FETCH_PR);
        Ok((self, &self.pin.operations[FETCH_PR]))
    }

    fn authorize(&self, _: &RunContext, call: &Call<'_>) -> ReduceResult<()> {
        assert!(matches!(call.operation, FETCH_PR | MERGE));
        Ok(())
    }

    fn decision(&self, prepared: &PreparedDecision) -> ReduceResult<Option<DecisionResponse>> {
        match self.pending {
            Some(
                Pending::ChecksPendingBeforeVote
                | Pending::DeniedBeforeCheckpoint
                | Pending::DeniedWithQuorum,
            ) => {
                return Ok(None);
            }
            Some(Pending::ChecksPendingWithVote) if self.late_ms.load(Ordering::Relaxed) > 0 => {}
            Some(_) if self.answered.swap(true, Ordering::Relaxed) => return Ok(None),
            _ => {}
        }
        Ok(Some(DecisionResponse {
            choice: "merge".into(),
            receipt: signed(prepared, "merge", |bytes| {
                vec![
                    proof(MAINTAINER, &self.setup.fixture.maintainer, bytes),
                    self.setup.fixture.ci_proof(bytes),
                ]
            }),
        }))
    }

    fn publication(&self, call: &Call<'_>) -> Option<&dyn PublicationAdapter> {
        (call.operation == MERGE).then_some(self)
    }
}

impl Adapter for ClockHost<'_> {
    fn dispatch(&self, call: &Call<'_>, _: &EffectRequest) -> ReduceResult<Value> {
        assert_eq!(call.operation, FETCH_PR);
        let (diff, patch) = inspect_diff(&self.setup.directory, &self.setup.subject).unwrap();
        Ok(json!({
            "title": "fixture",
            "changed_files_summary": "first, second",
            "diff_ref": format!("artifact:{}@text/x-patch:{}", hash(&patch), patch.len()),
            "base_branch": self.setup.subject.base_branch,
            "base_sha": self.setup.subject.base_sha,
            "diff_digest": diff.diff_digest,
            // Then only the publication adapter knows that the owner sponsored the change.
            "contributors": if self.pending == Some(Pending::DeniedBeforeCheckpoint) {
                json!([])
            } else {
                json!([OWNER])
            },
            "touches_protected_paths": false,
        }))
    }
}

impl ClockHost<'_> {
    fn target<'a>(&'a self, call: &'a PublicationCall<'_>) -> Publication<'a> {
        Publication {
            repo: &self.setup.directory,
            subject: &self.setup.subject,
            frame: call.call.frame,
            target: Target::Merge {
                number: 42,
                report: self.report,
            },
        }
    }
}

impl PublicationAdapter for ClockHost<'_> {
    fn prepare(
        &self,
        store: &mut Store,
        call: &PublicationCall<'_>,
        spec: DecisionSpec,
        _: &Admission<'_>,
        ttl_ms: i64,
        record: bool,
    ) -> ReduceResult<PreparedDecision> {
        self.target(call)
            .prepare_relative(
                store,
                spec,
                &mut GitHub::new(REPO, &mut *self.service.lock().unwrap()),
                ttl_ms,
                record,
                call.timing,
            )
            .map_err(publication_error)
    }

    fn check_pending_consumer(&self, pending: &PendingConsumer<'_>) -> ReduceResult<()> {
        if self.late_ms.load(Ordering::Relaxed) > 0 && self.pending == Some(Pending::Unavailable) {
            return Err(ReduceError::HostUnavailable("fixture".into()));
        }
        pending
            .check(
                &self.target(&pending.call),
                &mut GitHub::new(REPO, &mut *self.service.lock().unwrap()),
            )
            .map_err(|error| match error {
                afl_engine::publication::Error::Approval(error) => error.into(),
                error => ReduceError::Reference(error.to_string()),
            })
    }

    fn publish(
        &self,
        store: &mut Store,
        call: &PublicationCall<'_>,
        approval: Approval<'_>,
        admission: &Admission<'_>,
    ) -> ReduceResult<Value> {
        let receipt = self
            .target(call)
            .publish(
                store,
                approval,
                admission,
                None,
                &mut GitHub::new(REPO, &mut *self.service.lock().unwrap()),
                call.timing,
            )
            .map_err(publication_error)?;
        let Receipt::Merge { commit_sha } = receipt else {
            panic!("expected a merge receipt");
        };
        Ok(json!({"commit_sha": commit_sha}))
    }
}

fn publication_error(error: PublicationError) -> ReduceError {
    match error {
        PublicationError::Approval(error) => error.into(),
        PublicationError::Deadline => ReduceError::Deadline,
        error => ReduceError::Reference(error.to_string()),
    }
}

#[test]
fn publication_preparation_tracks_first_wall_sample() {
    // After Run admission, PR observation and quorum, read six sets the
    // preparation wall deadline and read seven is the first preflight check.
    execute_merge(Some(7), false);
    execute_merge(None, true);
}

#[test]
fn publication_dispatch_tracks_first_wall_sample() {
    // Preparation issues the decision on read twelve. Read fourteen sets
    // the dispatch wall deadline, then observed UTC retreats by 1 ms on read
    // fifteen, still above issuance. The conservative bound advances by 5 ms.
    execute_merge(Some(15), true);
    execute_merge(None, true);
}

#[test]
fn an_undelivered_approval_checks_its_consumer_before_its_expiry() {
    for pending in [Pending::Unchanged, Pending::MovedBase, Pending::Unavailable] {
        run_merge(None, true, Some(pending));
    }
}

#[test]
fn expired_merge_approval_is_settled_when_required_checks_become_pending() {
    run_merge(None, true, Some(Pending::ChecksPendingBeforeVote));
    run_merge(None, true, Some(Pending::ChecksPendingWithVote));
}

#[test]
fn recorded_denial_counts_the_sponsors_the_publication_adapter_excluded() {
    run_merge(None, true, Some(Pending::DeniedBeforeCheckpoint));
}

#[test]
fn recorded_denial_is_settled_when_required_checks_become_pending() {
    run_merge(None, true, Some(Pending::DeniedWithQuorum));
}

#[test]
fn recorded_merge_checks_binding_and_opening_authority_before_expiry() {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let mut store = Store::create(directory.path().join("store")).unwrap();
    let mut service = setup.service();
    let open_frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let open = setup.open(&open_frame, &gate);
    let spec = publication_spec_for_workflow(&setup, &mut store, false, 60_000, false);
    let opening = open
        .prepare(
            &mut store,
            spec,
            &setup.admission(),
            &mut GitHub::new(REPO, &mut service),
        )
        .unwrap();
    let vote = signed(&opening, "open_pr", |bytes| {
        vec![
            proof(MAINTAINER, &setup.fixture.maintainer, bytes),
            setup.fixture.ci_proof(bytes),
        ]
    });
    publish_open(&setup, &mut store, &mut service, &opening, &vote).unwrap();
    let pr = service.pr();
    let report = setup.verify(pr["body"].as_str().unwrap()).unwrap();
    let frame = FrameKey::new("fk1:merge").unwrap();
    let target = Publication {
        repo: directory.path(),
        subject: &setup.subject,
        frame: &frame,
        target: Target::Merge {
            number: 42,
            report: &report,
        },
    };
    let spec = publication_spec(&setup, &mut store, true, 100);
    let prepare = |store: &mut Store, service: &mut Service, admission: &Admission<'_>| {
        target.prepare(
            store,
            spec.clone(),
            admission,
            &mut GitHub::new(REPO, service),
        )
    };
    let prepared = prepare(&mut store, &mut service, &setup.admission()).unwrap();
    let vote = signed(&prepared, "merge", |bytes| {
        vec![proof(OWNER, &setup.fixture.owner, bytes)]
    });
    let key = prepared.key().unwrap();
    let expired = Admission {
        now_ms: prepared.expires_at_ms(),
        ..setup.admission()
    };
    let live = |now_ms, revoked: &BTreeSet<String>| LiveAdmission {
        trust: &setup.trust,
        revoked: revoked.clone(),
        now_ms,
        observed_utc_ms: now_ms,
    };
    let sample_expired = || Ok(live(expired.now_ms, expired.revoked));
    let expired_timing = PublicationTiming::new(&sample_expired, None);
    let publish = |store: &mut Store, service: &mut Service, timing: &PublicationTiming<'_>| {
        target.publish(
            store,
            Approval {
                key: &key,
                choice: "merge",
                signed: &vote,
            },
            &expired,
            None,
            &mut GitHub::new(REPO, service),
            timing,
        )
    };
    let prepare_relative =
        |store: &mut Store, service: &mut Service, revoked: &BTreeSet<String>| {
            let sample = || Ok(live(expired.now_ms, revoked));
            target.prepare_relative(
                store,
                spec.clone(),
                &mut GitHub::new(REPO, service),
                100,
                false,
                &PublicationTiming::new(&sample, None),
            )
        };

    service.checks = false;
    let error = prepare(&mut store, &mut service, &expired).unwrap_err();
    assert!(
        matches!(
            &error,
            PublicationError::Approval(approval::Error::PendingExpired)
        ),
        "{error:?}"
    );
    assert!(matches!(
        publish(&mut store, &mut service, &expired_timing),
        Err(PublicationError::Approval(approval::Error::PendingExpired))
    ));
    let revoked = BTreeSet::from([CI.into()]);
    assert!(matches!(
        prepare_relative(&mut store, &mut service, &revoked),
        Err(PublicationError::Approval(approval::Error::Excluded))
    ));
    assert!(matches!(
        target.check_pending_consumer(
            &store,
            &prepared,
            &live(expired.now_ms, &revoked),
            &mut GitHub::new(REPO, &mut service),
        ),
        Err(PublicationError::Approval(approval::Error::Excluded))
    ));
    for late_revocation in [false, true] {
        service.checks = late_revocation;
        let reads = Cell::new(0);
        let sample = || {
            let read = reads.get() + 1;
            reads.set(read);
            // Let preflight finish before the next sample sees expiry and revocation.
            if late_revocation && read <= 3 {
                Ok(live(expired.now_ms - 1, expired.revoked))
            } else {
                Ok(live(expired.now_ms, &revoked))
            }
        };
        let result = publish(
            &mut store,
            &mut service,
            &PublicationTiming::new(&sample, None),
        );
        assert!(
            matches!(
                result,
                Err(PublicationError::Approval(approval::Error::Excluded))
            ),
            "late revocation={late_revocation}: {result:?}"
        );
    }
    service.checks = false;

    let middle = git(directory.path(), &["rev-parse", "candidate^"]);
    for (state, head, base) in [
        ("closed", &setup.subject.head_sha, &setup.subject.base_sha),
        ("open", &middle, &setup.subject.base_sha),
        ("open", &setup.subject.head_sha, &middle),
    ] {
        let mut changed = pr.clone();
        changed["state"] = json!(state);
        changed["head"]["sha"] = json!(head);
        fs::write(service.pr_path(), serde_json::to_vec(&changed).unwrap()).unwrap();
        git(directory.path(), &["update-ref", "refs/heads/main", base]);
        for result in [
            prepare(&mut store, &mut service, &expired).map(drop),
            prepare_relative(&mut store, &mut service, expired.revoked).map(drop),
            publish(&mut store, &mut service, &expired_timing).map(drop),
        ] {
            assert!(
                matches!(
                    result,
                    Err(PublicationError::Approval(approval::Error::Binding))
                ),
                "{state} {head} {base}: {result:?}"
            );
        }
    }
    assert_eq!(
        approval::inspect(&store, &key).unwrap().1,
        DecisionStatus::Pending
    );
    assert!(store.list_run_effects(&key.run_id).unwrap().is_empty());
    assert!(!directory.path().join("merge-dispatches.jsonl").exists());
}

fn execute_merge(rollback_at: Option<i64>, expect_decision: bool) {
    run_merge(rollback_at, expect_decision, None);
}

fn run_merge(rollback_at: Option<i64>, expect_decision: bool, pending: Option<Pending>) {
    let directory = tempdir().unwrap();
    let file = directory.path().join("workflow.afl");
    fs::write(&file, WORKFLOW).unwrap();
    let package = package::load(&file, LockMode::Generate).unwrap();
    let program = Program::compile(&package, "workflow.afl").unwrap();
    let mut setup = setup(directory.path());
    let mut trust = setup.fixture.trust_body_with_pr_read(true);
    if pending == Some(Pending::DeniedBeforeCheckpoint) {
        // The owner sponsored the change, so this membership must not add an eligible voter.
        let members = format!(r#"maintainers = ["{MAINTAINER}""#);
        assert!(trust.contains(&members));
        trust = trust.replace(&members, &format!(r#"{members}, "{OWNER}""#));
    }
    setup.trust = VerifiedTrust::verify(
        &setup.fixture.sign_trust(&trust),
        &setup.fixture.anchor(),
        NOW,
    )
    .unwrap();
    let mut store = Store::create(directory.path().join("store")).unwrap();
    let mut service = setup.service();
    let (opening, vote) = approve_publication(
        &setup,
        &mut store,
        &setup.open(
            &FrameKey::new("fk1:open").unwrap(),
            &FrameKey::new("fk1:gate").unwrap(),
        ),
        &mut service,
        false,
        60_000,
    );
    publish_open(&setup, &mut store, &mut service, &opening, &vote).unwrap();
    let report = setup
        .verify(service.pr()["body"].as_str().unwrap())
        .unwrap();
    let pin = ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "fixture-boot".into(),
            boot_ms: 0,
            utc_upper_ms: NOW,
            utc_lower_ms: NOW,
        },
        max_slew_ppm: 100_500,
        run_ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
        operations: [
            (MERGE, DispatchKind::RemoteMutation),
            (FETCH_PR, DispatchKind::Local),
        ]
        .into_iter()
        .map(|(operation, kind)| {
            (
                operation.into(),
                OperationPin {
                    adapter_digest: digest('a'),
                    authority_instance_id: "merge-fixture".into(),
                    kind,
                    ceiling: Allowance {
                        cost_microusd: 0,
                        tokens: 0,
                    },
                },
            )
        })
        .collect(),
        providers: BTreeMap::new(),
    };
    let host = ClockHost {
        setup: &setup,
        report: &report,
        pin: &pin,
        service: Mutex::new(service),
        cancellation: AtomicBool::new(false),
        reads: AtomicI64::new(0),
        rollback_at,
        pending,
        answered: AtomicBool::new(false),
        late_ms: AtomicI64::new(0),
    };
    let inputs = json!({
        "repo": REPO,
        "pr": 42,
        "head": setup.subject.head_sha,
    });
    let policy = json!({"allowed_repos": [REPO]});
    let run = program
        .execution_context(run(&setup.trust, false), &inputs, &policy, &pin)
        .unwrap();
    start(&mut store, &setup.fixture, &run, &setup.admission());
    let outcome = program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host);
    let decision = store
        .current_decision_key(
            &run.run_id,
            &FrameKey::new("fk1:approve").unwrap(),
            "approve",
        )
        .unwrap();
    assert_eq!(
        decision.is_some(),
        expect_decision,
        "{outcome:?}, reads={}",
        host.reads.load(Ordering::Relaxed)
    );
    let writes = directory.path().join("merge-dispatches.jsonl");
    if let Some(pending) = pending {
        if matches!(
            pending,
            Pending::ChecksPendingBeforeVote
                | Pending::DeniedBeforeCheckpoint
                | Pending::DeniedWithQuorum
        ) {
            assert!(
                matches!(&outcome, Ok(Outcome::Waiting(key)) if Some(key) == decision.as_ref())
            );
        } else {
            assert!(
                matches!(&outcome, Err(ReduceError::DecisionRequired(path)) if path == "approve"),
                "{pending:?}: {outcome:?}"
            );
        }
        host.late_ms.store(
            if matches!(
                pending,
                Pending::DeniedBeforeCheckpoint | Pending::DeniedWithQuorum
            ) {
                1_000
            } else {
                120_000
            },
            Ordering::Relaxed,
        );
        if matches!(
            pending,
            Pending::DeniedBeforeCheckpoint | Pending::DeniedWithQuorum
        ) {
            // The process stopped after it recorded the denial, before the frame checkpoint.
            let key = decision.as_ref().unwrap();
            let (prepared, _) = approval::inspect(&store, key).unwrap();
            let denial = signed(&prepared, "reject", |bytes| {
                vec![
                    proof(MAINTAINER, &setup.fixture.maintainer, bytes),
                    setup.fixture.ci_proof(bytes),
                ]
            });
            let changed = rusqlite::Connection::open(directory.path().join("store"))
                .unwrap()
                .execute(
                    "UPDATE decisions SET revoked = 2, denial_receipt = ?1 WHERE nonce = ?2",
                    rusqlite::params![
                        af_contracts::canonical_json::canonicalize(
                            &serde_json::to_value(&denial).unwrap()
                        )
                        .unwrap(),
                        key.nonce
                    ],
                )
                .unwrap();
            assert_eq!(changed, 1);
        }
        if matches!(
            pending,
            Pending::ChecksPendingBeforeVote
                | Pending::ChecksPendingWithVote
                | Pending::DeniedBeforeCheckpoint
                | Pending::DeniedWithQuorum
        ) {
            host.service.lock().unwrap().checks = false;
        }
        if pending == Pending::MovedBase {
            let middle = git(directory.path(), &["rev-parse", "candidate^"]);
            git(
                directory.path(),
                &["update-ref", "refs/heads/main", &middle],
            );
        }
        let outcome = program.execute(&mut store, &run.run_id, &inputs, &policy, &pin, &host);
        let status = approval::inspect(&store, &decision.unwrap()).unwrap().1;
        match pending {
            Pending::Unchanged
            | Pending::ChecksPendingBeforeVote
            | Pending::ChecksPendingWithVote => {
                assert_eq!(
                    outcome.unwrap(),
                    Outcome::Cancelled("decide_expired".into())
                );
                assert_eq!(status, DecisionStatus::Revoked);
            }
            Pending::DeniedBeforeCheckpoint => {
                assert_eq!(
                    outcome.unwrap(),
                    Outcome::Escalated("decide_unsatisfiable_escalated".into())
                );
                assert_eq!(status, DecisionStatus::Denied);
            }
            Pending::DeniedWithQuorum => {
                assert_eq!(
                    outcome.unwrap(),
                    Outcome::Cancelled("Merge declined".into())
                );
                assert_eq!(status, DecisionStatus::Denied);
            }
            Pending::MovedBase => {
                assert!(
                    matches!(
                        outcome,
                        Err(ReduceError::Approval(approval::Error::Binding))
                    ),
                    "{outcome:?}"
                );
                assert_eq!(status, DecisionStatus::Pending);
            }
            Pending::Unavailable => {
                assert!(
                    matches!(outcome, Err(ReduceError::HostUnavailable(_))),
                    "{outcome:?}"
                );
                assert_eq!(status, DecisionStatus::Pending);
            }
        }
        assert!(!writes.exists());
        return;
    }
    if let Some(read) = rollback_at {
        assert!(
            matches!(outcome, Err(ReduceError::Deadline)),
            "{outcome:?}, reads={}",
            host.reads.load(Ordering::Relaxed)
        );
        assert_eq!(host.reads.load(Ordering::Relaxed), read);
        assert!(!writes.exists());
        assert_eq!(
            git(directory.path(), &["rev-parse", "main"]),
            setup.subject.base_sha
        );
        if let Some(key) = decision {
            assert_eq!(
                approval::inspect(&store, &key).unwrap().1,
                DecisionStatus::Pending
            );
        }
    } else {
        assert_eq!(
            outcome.unwrap(),
            Outcome::Succeeded(json!({"commit_sha": setup.subject.head_sha}))
        );
        assert_eq!(fs::read_to_string(writes).unwrap().lines().count(), 1);
        assert_eq!(
            git(directory.path(), &["rev-parse", "main"]),
            setup.subject.head_sha
        );
    }
}
