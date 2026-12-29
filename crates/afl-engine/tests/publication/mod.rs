use super::*;
use afl_engine::publication::{
    Approval, Check, Error as PublicationError, GateEvidence, GitHub, GitHubIo, LiveAdmission, Pin,
    Publication, PublicationTiming, Publisher, Receipt, RunReport, Subject, Target, UnsignedReport,
    Verification, inspect_diff,
};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

mod reducer_clock;

const SOURCE: &[u8] = b"fixture workflow source";
const IR: &[u8] = b"fixture verified IR";
const BOT: &str = "publication-bot";
const MERGE_BOT: &str = "merge-bot";

pub(super) fn hash(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(bytes))
    )
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct Service {
    directory: PathBuf,
    subject: Subject,
    checks: bool,
    move_base: bool,
    move_head: bool,
    blocking_rule: Option<&'static str>,
    kill: bool,
    advance_on_base: Option<(Arc<AtomicI64>, i64)>,
    on_ref_read: Option<Box<dyn FnMut() + Send>>,
    expected_head_filter: Option<String>,
    on_merge_compare: Option<Box<dyn FnMut() + Send>>,
    advance_after_push: Option<(Arc<AtomicI64>, i64)>,
}

impl Service {
    fn pr_path(&self) -> PathBuf {
        self.directory.join("pr.json")
    }

    fn pr(&self) -> Value {
        serde_json::from_slice(&fs::read(self.pr_path()).unwrap()).unwrap()
    }

    fn lose_process(&self) {
        if self.kill {
            Command::new("kill")
                .args(["-KILL", &std::process::id().to_string()])
                .status()
                .unwrap();
            unreachable!("SIGKILL did not terminate test process");
        }
    }
}

impl GitHubIo for Service {
    fn get(&mut self, endpoint: &str) -> Result<Value, PublicationError> {
        if let Some((_, branch)) = endpoint.split_once("/git/ref/heads/") {
            if let Some((elapsed, increment)) = self.advance_on_base.take() {
                elapsed.fetch_add(increment, Ordering::Relaxed);
            }
            if let Some(hook) = &mut self.on_ref_read {
                hook();
            }
            let reference = format!("refs/heads/{}", branch.replace("%2F", "/"));
            let sha = git(&self.directory, &["rev-parse", &reference]);
            return Ok(json!({"ref": reference, "object": {"type":"commit", "sha": sha}}));
        }
        if endpoint.contains("/pulls?") {
            if let Some(filter) = &self.expected_head_filter {
                assert!(endpoint.contains(filter), "{endpoint}");
            }
            return Ok(if self.pr_path().exists() {
                json!([self.pr()])
            } else {
                json!([])
            });
        }
        if endpoint.contains("/rules/branches/") {
            assert_eq!(endpoint, format!("repos/{REPO}/rules/branches/main"));
            return Ok(match self.blocking_rule {
                Some(rule) => json!([{"type": rule}]),
                None => json!([]),
            });
        }
        if endpoint.contains("/compare/") {
            if let Some(hook) = &mut self.on_merge_compare {
                hook();
            }
            assert!(endpoint.ends_with(&format!(
                "{}...{}",
                self.subject.base_sha, self.subject.head_sha
            )));
            return Ok(json!({
                "status": "ahead",
                "base_commit": {"sha": self.subject.base_sha},
                "merge_base_commit": {"sha": self.subject.base_sha},
            }));
        }
        if endpoint.contains("/activity?") {
            assert!(
                endpoint.contains("ref=refs%2Fheads%2Fmain&actor=merge-bot&activity_type=push")
            );
            let activity = self.directory.join("activity.json");
            return Ok(if activity.exists() {
                serde_json::from_slice(&fs::read(activity).unwrap()).unwrap()
            } else {
                json!([])
            });
        }
        assert!(
            endpoint.ends_with("/pulls/42") || endpoint.ends_with("/pulls/43"),
            "{endpoint}"
        );
        Ok(self.pr())
    }

    fn post(&mut self, endpoint: &str, body: &Value) -> Result<Value, PublicationError> {
        if endpoint == "graphql" {
            let query = body["query"].as_str().unwrap();
            if query.contains("query AfMergeView") {
                return Ok(self.merge_view(&body["variables"]));
            }
            assert!(query.contains("updateRefs(input:$input)"));
            return self.update_refs(&body["variables"]["input"]);
        }
        assert!(endpoint.ends_with("/pulls"));
        let branch = body["head"].as_str().unwrap();
        let sha = git(
            &self.directory,
            &["rev-parse", &format!("refs/heads/{branch}")],
        );
        let pr = json!({
            "number": 42, "state": "open", "body": body["body"], "user": {"login": BOT},
            "head": {"ref": branch, "sha": sha, "repo": {"full_name": REPO}},
            "base": {"ref": body["base"], "sha": self.subject.base_sha, "repo": {"full_name": REPO}},
        });
        let mut output = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(self.pr_path())
            .unwrap();
        serde_json::to_writer(&mut output, &pr).unwrap();
        output.sync_all().unwrap();
        self.lose_process();
        Ok(pr)
    }

    fn publisher_login(&mut self) -> Result<String, PublicationError> {
        Ok(BOT.into())
    }

    fn merge_actor(&mut self) -> Result<String, PublicationError> {
        Ok(MERGE_BOT.into())
    }

    fn issue_actors(
        &mut self,
        repo: &str,
        issue: i64,
    ) -> Result<BTreeSet<String>, PublicationError> {
        assert_eq!((repo, issue), (REPO, 19));
        Ok(BTreeSet::from(["issue-owner".into()]))
    }

    fn push_create(
        &mut self,
        subject: &Subject,
        full_ref: &str,
        authorize_send: &dyn Fn() -> Result<(), PublicationError>,
    ) -> Result<(), PublicationError> {
        authorize_send()?;
        git(
            &self.directory,
            &["update-ref", full_ref, &subject.head_sha, &"0".repeat(40)],
        );
        if let Some((elapsed, increment)) = self.advance_after_push.take() {
            elapsed.fetch_add(increment, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl Service {
    fn merge_view(&self, variables: &Value) -> Value {
        assert_eq!(variables["number"], 42);
        assert_eq!(
            format!(
                "{}/{}",
                variables["owner"].as_str().unwrap(),
                variables["name"].as_str().unwrap()
            ),
            REPO
        );
        let pr = self.pr();
        let actor = json!({"user": {"login": BOT}});
        json!({"data": {"repository": {
            "id": "fixture-repo", "nameWithOwner": REPO, "viewerPermission": "WRITE",
            "pullRequest": {
                "number": 42,
                "baseRefName": pr["base"]["ref"], "baseRefOid": pr["base"]["sha"],
                "headRefName": pr["head"]["ref"], "headRefOid": pr["head"]["sha"],
                "state": "OPEN", "isDraft": false,
                "mergeStateStatus": if self.checks { "CLEAN" } else { "BLOCKED" },
                "commits": {"totalCount": 1, "pageInfo": {"hasNextPage": false},
                    "nodes": [{"commit": {"oid": pr["head"]["sha"], "committer": actor,
                        "authors": {"totalCount": 1, "pageInfo": {"hasNextPage": false},
                                    "nodes": [actor]}}}]}
            }
        }}})
    }

    fn update_refs(&mut self, input: &Value) -> Result<Value, PublicationError> {
        let mut log = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.directory.join("merge-dispatches.jsonl"))
            .unwrap();
        writeln!(log, "{input}").unwrap();
        log.sync_all().unwrap();

        let mut pr = self.pr();
        let reference = format!("refs/heads/{}", pr["head"]["ref"].as_str().unwrap());
        let subject = &self.subject;
        let idem = input["clientMutationId"].as_str().unwrap();
        assert!(af_contracts::is_digest(idem));
        assert_eq!(
            input,
            &json!({
                "repositoryId": "fixture-repo",
                "clientMutationId": idem,
                "refUpdates": [
                    {"name": reference, "beforeOid": subject.head_sha, "afterOid": subject.head_sha, "force": false},
                    {"name": "refs/heads/main", "beforeOid": subject.base_sha, "afterOid": subject.head_sha, "force": false}
                ]
            })
        );
        let middle = git(&self.directory, &["rev-parse", "candidate^"]);
        if self.move_base {
            git(
                &self.directory,
                &["update-ref", "refs/heads/main", &middle, &subject.base_sha],
            );
        }
        if self.move_head {
            git(
                &self.directory,
                &["update-ref", &reference, &middle, &subject.head_sha],
            );
        }
        let mut child = Command::new("git")
            .current_dir(&self.directory)
            .args(["update-ref", "--create-reflog", "-m", idem, "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        write!(
            child.stdin.take().unwrap(),
            "start\nverify {} {}\nupdate refs/heads/main {} {}\nprepare\ncommit\n",
            reference,
            subject.head_sha,
            subject.head_sha,
            subject.base_sha,
        )
        .unwrap();
        if !child.wait().unwrap().success() {
            // A generic remote failure leaves the reserved effect uncertain.
            return Ok(json!({"errors": [{"message": "GitHub could not apply the update"}]}));
        }
        pr["state"] = json!("closed");
        pr["merged"] = json!(true);
        pr["merge_commit_sha"] = json!(subject.head_sha);
        pr["base"]["sha"] = json!(subject.head_sha);
        fs::write(self.pr_path(), serde_json::to_vec(&pr).unwrap()).unwrap();
        fs::write(
            self.directory.join("activity.json"),
            serde_json::to_vec(&json!([{
                "ref": "refs/heads/main", "before": subject.base_sha, "after": subject.head_sha,
                "id": 1234, "push_type": "normal", "pusher": {"login": MERGE_BOT},
            }]))
            .unwrap(),
        )
        .unwrap();
        self.lose_process();
        Ok(json!({"data":{"updateRefs":{"clientMutationId":idem}}}))
    }
}

struct Setup {
    directory: PathBuf,
    subject: Subject,
    fixture: Fixture,
    trust: VerifiedTrust,
    migration_ir: Option<Vec<u8>>,
}

impl Setup {
    fn service(&self) -> Service {
        Service {
            directory: self.directory.clone(),
            subject: self.subject.clone(),
            checks: true,
            move_base: false,
            move_head: false,
            blocking_rule: None,
            kill: false,
            advance_on_base: None,
            on_ref_read: None,
            expected_head_filter: None,
            on_merge_compare: None,
            advance_after_push: None,
        }
    }

    fn admission(&self) -> Admission<'_> {
        static EMPTY: std::sync::LazyLock<BTreeSet<String>> =
            std::sync::LazyLock::new(BTreeSet::new);
        Admission {
            trust: &self.trust,
            revoked: &EMPTY,
            now_ms: NOW,
        }
    }

    fn pin(&self) -> Pin {
        Pin {
            source_digest: hash(SOURCE),
            ir_digest: hash(self.migration_ir.as_deref().unwrap_or(IR)),
            trust_digest: self.trust.digest().into(),
            trust_serial: self.trust.serial(),
            env_digest: digest('e'),
            lock_digest: digest('f'),
        }
    }

    fn verify(
        &self,
        body: &str,
    ) -> Result<afl_engine::publication::VerifiedReport, PublicationError> {
        RunReport::from_body(body)?.verify(&Verification {
            git: &self.directory,
            source: SOURCE,
            ir: self.migration_ir.as_deref().unwrap_or(IR),
            pin_digest: &self.pin().digest().unwrap(),
            subject: &self.subject,
            trust: &self.trust,
            revoked: self.admission().revoked,
            publisher_key: &pubkey(&self.fixture.admin),
            publisher_login: BOT,
            now_ms: NOW,
        })
    }

    fn open<'a>(&'a self, frame: &'a FrameKey, gate: &'a FrameKey) -> Publication<'a> {
        Publication {
            repo: &self.directory,
            subject: &self.subject,
            frame,
            target: Target::Open {
                issue: 19,
                gate_frame: gate,
                local_tree_ref: None,
            },
        }
    }
}

fn setup(directory: &Path) -> Setup {
    let fixture = Fixture::new();
    let trust = fs::read_to_string(directory.join("trust")).unwrap_or_else(|_| {
        let document = fixture.trust_document();
        fs::write(directory.join("trust"), &document).unwrap();
        document
    });
    let trust = VerifiedTrust::verify(&trust, &fixture.anchor(), NOW).unwrap();
    if !directory.join(".git").exists() {
        git(directory, &["init", "-q", "-b", "main"]);
        git(directory, &["config", "user.name", "Publication Test"]);
        git(
            directory,
            &["config", "user.email", "publication@example.invalid"],
        );
        git(directory, &["commit", "--allow-empty", "-qm", "base"]);
        git(directory, &["switch", "-qc", "candidate"]);
        for path in ["first", "second"] {
            fs::write(directory.join(path), path).unwrap();
            git(directory, &["add", path]);
            git(directory, &["commit", "-qm", path]);
        }
        git(
            directory,
            &["update-ref", "refs/test/original-base", "main"],
        );
    }
    let subject = Subject {
        repository: REPO.into(),
        base_branch: "main".into(),
        base_sha: git(directory, &["rev-parse", "refs/test/original-base"]),
        head_sha: git(directory, &["rev-parse", "candidate"]),
    };
    Setup {
        directory: directory.to_path_buf(),
        subject,
        fixture,
        trust,
        migration_ir: fs::read(directory.join("migration-ir")).ok(),
    }
}

fn publication_spec(setup: &Setup, store: &mut Store, merge: bool, ttl_ms: i64) -> DecisionSpec {
    publication_spec_for_workflow(setup, store, merge, ttl_ms, true)
}

fn publication_spec_for_workflow(
    setup: &Setup,
    store: &mut Store,
    merge: bool,
    ttl_ms: i64,
    sole_operator: bool,
) -> DecisionSpec {
    let mut run = run(&setup.trust, sole_operator);
    if merge {
        run.run_id = "run_merge".into();
    }
    run.pin_digest = setup.pin().digest().unwrap();
    if setup.migration_ir.is_some() {
        run.inputs_digest = hash(b"{}");
    }
    let admission = setup.admission();
    start(store, &setup.fixture, &run, &admission);
    let choice = if merge { "merge" } else { "open_pr" };
    let mut spec = spec(&run, &["first", "second"]);
    spec.expires_at_ms = NOW + ttl_ms;
    spec.authorized_choices = BTreeSet::from([choice.into()]);
    spec.choices.insert(choice.into());
    if !merge {
        let evidence = inspect_diff(&setup.directory, &setup.subject).unwrap().0;
        assert_eq!(evidence.changed_paths, ["first", "second"]);
        GateEvidence {
            schema: "afl/publication-gate@1".into(),
            commit_sha: setup.subject.head_sha.clone(),
            diff_digest: evidence.diff_digest,
            checks: BTreeMap::from([(
                "gate".into(),
                Check {
                    passed: true,
                    receipt_digest: digest('8'),
                },
            )]),
            review_digest: digest('9'),
            evaluation_digest: digest('a'),
        }
        .record(store, &run.run_id, &FrameKey::new("fk1:gate").unwrap())
        .unwrap();
    }
    spec
}

fn approve_publication(
    setup: &Setup,
    store: &mut Store,
    publication: &Publication<'_>,
    service: &mut Service,
    merge: bool,
    ttl_ms: i64,
) -> (PreparedDecision, SignedDecision) {
    let spec = publication_spec(setup, store, merge, ttl_ms);
    let choice = if merge { "merge" } else { "open_pr" };
    let admission = setup.admission();
    let prepared = publication
        .prepare(store, spec, &admission, &mut GitHub::new(REPO, service))
        .unwrap();
    let signed = signed(&prepared, choice, |bytes| {
        vec![proof(OWNER, &setup.fixture.owner, bytes)]
    });
    (prepared, signed)
}

// The existing receipt and reconciliation fixtures keep admission fixed.
struct FixturePublisher<'a> {
    pin: &'a Pin,
    login: &'a str,
    public_key: &'a str,
    sign: &'a dyn Fn(&[u8]) -> Result<String, PublicationError>,
    dispatched_at_ms: i64,
}

fn publish_fixed(
    publication: &Publication<'_>,
    store: &mut Store,
    approval: Approval<'_>,
    admission: &Admission<'_>,
    publisher: Option<&FixturePublisher<'_>>,
    remote: &mut GitHub<'_, Service>,
) -> Result<Receipt, PublicationError> {
    let sample = || {
        Ok(LiveAdmission {
            trust: admission.trust,
            revoked: admission.revoked.clone(),
            now_ms: admission.now_ms,
            observed_utc_ms: publisher.map_or(admission.now_ms, |p| p.dispatched_at_ms),
        })
    };
    let timing = PublicationTiming::new(&sample, Some(Instant::now() + Duration::from_secs(30)));
    let publisher = publisher.map(|p| Publisher {
        pin: p.pin,
        login: p.login,
        public_key: p.public_key,
        sign: p.sign,
    });
    publication.publish(
        store,
        approval,
        admission,
        publisher.as_ref(),
        remote,
        &timing,
    )
}

fn publish_open(
    setup: &Setup,
    store: &mut Store,
    service: &mut Service,
    prepared: &PreparedDecision,
    signed: &SignedDecision,
) -> Result<Receipt, PublicationError> {
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publisher = FixturePublisher {
        pin: &setup.pin(),
        login: BOT,
        public_key: &pubkey(&setup.fixture.admin),
        sign: &|bytes| Ok(proof(ADMIN, &setup.fixture.admin, bytes).signature),
        dispatched_at_ms: NOW,
    };
    publish_fixed(
        &setup.open(&frame, &gate),
        store,
        Approval {
            key: &prepared.key().unwrap(),
            choice: "open_pr",
            signed,
        },
        &setup.admission(),
        Some(&publisher),
        &mut GitHub::new(REPO, service),
    )
}

#[test]
fn publication_prepare_checks_recorded_open_decisions() {
    check_open_preparation(false);
}

#[test]
fn publication_prepare_relative_checks_recorded_open_decisions() {
    check_open_preparation(true);
}

fn check_open_preparation(relative: bool) {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let mut store = Store::create(directory.path().join("store")).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publication = setup.open(&frame, &gate);
    let ttl_ms = 60_000;
    let spec = publication_spec(&setup, &mut store, false, ttl_ms);
    let mut prepare = |store: &mut Store, now_ms| {
        let mut remote = GitHub::new(REPO, &mut service);
        if relative {
            let sample = || {
                Ok(LiveAdmission {
                    trust: &setup.trust,
                    revoked: BTreeSet::new(),
                    now_ms,
                    observed_utc_ms: now_ms,
                })
            };
            publication.prepare_relative(
                store,
                spec.clone(),
                &mut remote,
                ttl_ms,
                true,
                &PublicationTiming::new(&sample, None),
            )
        } else {
            let admission = Admission {
                now_ms,
                ..setup.admission()
            };
            publication.prepare(store, spec.clone(), &admission, &mut remote)
        }
    };
    let set_base = |base: &str| {
        git(directory.path(), &["update-ref", "refs/heads/main", base]);
    };

    set_base("candidate^");
    assert!(matches!(
        prepare(&mut store, NOW),
        Err(PublicationError::BaseMoved)
    ));
    assert!(
        store
            .current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)
            .unwrap()
            .is_none()
    );

    set_base(&setup.subject.base_sha);
    let prepared = prepare(&mut store, NOW).unwrap();
    let key = prepared.key().unwrap();
    let expires = prepared.expires_at_ms();
    for (now_ms, base_moved) in [(NOW, true), (expires, false), (expires, true)] {
        set_base(if base_moved {
            "candidate^"
        } else {
            &setup.subject.base_sha
        });
        let error = prepare(&mut store, now_ms).unwrap_err();
        let expected = match (&error, base_moved, relative) {
            (PublicationError::Approval(Error::Binding), true, _)
            | (PublicationError::Approval(Error::PendingExpired), false, false) => true,
            // The reducer needs the decision and the time to expire it.
            (PublicationError::Approval(Error::PendingExpiry(decision, at_ms)), false, true) => {
                **decision == key && *at_ms == now_ms
            }
            _ => false,
        };
        assert!(expected, "{error:?}");
        assert_eq!(
            approval::inspect(&store, &key).unwrap().1,
            DecisionStatus::Pending
        );
    }
}

/// Lets another process change the decision while the issue is read, then moves the base.
struct RacingService<'a> {
    service: &'a mut Service,
    race: Option<Box<dyn FnOnce() + 'a>>,
}

impl GitHubIo for RacingService<'_> {
    fn get(&mut self, endpoint: &str) -> Result<Value, PublicationError> {
        self.service.get(endpoint)
    }

    fn post(&mut self, endpoint: &str, body: &Value) -> Result<Value, PublicationError> {
        self.service.post(endpoint, body)
    }

    fn publisher_login(&mut self) -> Result<String, PublicationError> {
        self.service.publisher_login()
    }

    fn issue_actors(
        &mut self,
        repo: &str,
        issue: i64,
    ) -> Result<BTreeSet<String>, PublicationError> {
        if let Some(race) = self.race.take() {
            race();
        }
        self.service.issue_actors(repo, issue)
    }

    fn push_create(
        &mut self,
        _: &Subject,
        _: &str,
        _: &dyn Fn() -> Result<(), PublicationError>,
    ) -> Result<(), PublicationError> {
        unreachable!("preparation does not push")
    }
}

#[test]
fn a_decision_recorded_during_a_remote_read_keeps_the_run_resumable() {
    for (relative, checkpoint) in [(false, false), (true, false), (false, true), (true, true)] {
        let directory = tempdir().unwrap();
        let setup = setup(directory.path());
        let path = directory.path().join("store");
        let mut store = Store::create(&path).unwrap();
        let mut service = setup.service();
        let mut other_service = setup.service();
        let frame = FrameKey::new("fk1:open").unwrap();
        let gate = FrameKey::new("fk1:gate").unwrap();
        let publication = setup.open(&frame, &gate);
        let ttl_ms = 60_000;
        let spec = publication_spec(&setup, &mut store, false, ttl_ms);
        let race = || {
            let mut other = Store::open(&path).unwrap();
            if checkpoint {
                other
                    .record_checkpoint(&spec.run_id, &spec.frame, b"{}")
                    .unwrap();
            } else {
                publication
                    .prepare(
                        &mut other,
                        spec.clone(),
                        &setup.admission(),
                        &mut GitHub::new(REPO, &mut other_service),
                    )
                    .unwrap();
            }
            git(
                directory.path(),
                &["update-ref", "refs/heads/main", "candidate^"],
            );
        };
        let mut racing = RacingService {
            service: &mut service,
            race: Some(Box::new(race)),
        };
        let mut remote = GitHub::new(REPO, &mut racing);
        let result = if relative {
            let sample = || {
                Ok(LiveAdmission {
                    trust: &setup.trust,
                    revoked: BTreeSet::new(),
                    now_ms: NOW,
                    observed_utc_ms: NOW,
                })
            };
            publication.prepare_relative(
                &mut store,
                spec.clone(),
                &mut remote,
                ttl_ms,
                true,
                &PublicationTiming::new(&sample, None),
            )
        } else {
            publication.prepare(&mut store, spec.clone(), &setup.admission(), &mut remote)
        };
        let expected = match &result {
            Err(PublicationError::Approval(Error::Binding)) => !checkpoint,
            Err(PublicationError::Approval(Error::Store(
                afl_engine::storage::Error::Conflict("decision checkpoint"),
            ))) => checkpoint,
            _ => false,
        };
        assert!(expected, "relative={relative} {checkpoint}: {result:?}");
    }
}

#[test]
fn publication_reports_a_committed_expiry_before_reading_the_moved_base() {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let mut store = Store::create(directory.path().join("store")).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publication = setup.open(&frame, &gate);
    let ttl_ms = 60_000;
    let spec = publication_spec(&setup, &mut store, false, ttl_ms);
    // Another process expired the decision and committed this checkpoint.
    store
        .record_checkpoint(&spec.run_id, &spec.frame, b"{}")
        .unwrap();
    git(
        directory.path(),
        &["update-ref", "refs/heads/main", "candidate^"],
    );
    let sample = || {
        Ok(LiveAdmission {
            trust: &setup.trust,
            revoked: BTreeSet::new(),
            now_ms: NOW,
            observed_utc_ms: NOW,
        })
    };
    let mut remote = GitHub::new(REPO, &mut service);
    let relative = publication.prepare_relative(
        &mut store,
        spec.clone(),
        &mut remote,
        ttl_ms,
        false,
        &PublicationTiming::new(&sample, None),
    );
    let absolute = publication.prepare(&mut store, spec, &setup.admission(), &mut remote);
    for result in [relative, absolute] {
        assert!(
            matches!(
                result,
                Err(PublicationError::Approval(Error::Store(
                    afl_engine::storage::Error::Conflict("decision checkpoint")
                )))
            ),
            "{result:?}"
        );
    }
}

#[test]
fn publication_checks_live_binding_before_expiry_without_a_vote() {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let mut store = Store::create(directory.path().join("store")).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let target = setup.open(&frame, &gate);
    let spec = publication_spec(&setup, &mut store, false, 100);
    let prepared = target
        .prepare(
            &mut store,
            spec,
            &setup.admission(),
            &mut GitHub::new(REPO, &mut service),
        )
        .unwrap();
    let key = prepared.key().unwrap();
    let live = LiveAdmission {
        trust: &setup.trust,
        revoked: BTreeSet::new(),
        now_ms: prepared.expires_at_ms(),
        observed_utc_ms: prepared.expires_at_ms(),
    };
    let changed_frame = FrameKey::new("fk1:other").unwrap();
    let changed = setup.open(&changed_frame, &gate);
    let mut check = |target: &Publication<'_>| -> Result<(), PublicationError> {
        target.check_pending_consumer(
            &store,
            &prepared,
            &live,
            &mut GitHub::new(REPO, &mut service),
        )?;
        let (_, status) = approval::inspect(&store, &key)?;
        Ok(prepared.check_pending_expiry(&status, live.now_ms)?)
    };
    assert!(matches!(
        check(&changed),
        Err(PublicationError::Approval(Error::Binding))
    ));
    assert!(matches!(
        check(&target),
        Err(PublicationError::Approval(Error::PendingExpired))
    ));
    // A clock before the issue time is wrong, so it must not expire the decision.
    let vote = signed(&prepared, "open_pr", |bytes| {
        vec![proof(OWNER, &setup.fixture.owner, bytes)]
    });
    let regressed = || {
        Ok(LiveAdmission {
            trust: &setup.trust,
            revoked: BTreeSet::new(),
            now_ms: prepared.expires_at_ms(),
            observed_utc_ms: NOW - 1,
        })
    };
    let result = target.publish(
        &mut store,
        Approval {
            key: &key,
            choice: "open_pr",
            signed: &vote,
        },
        &setup.admission(),
        None,
        &mut GitHub::new(REPO, &mut service),
        &PublicationTiming::new(&regressed, None),
    );
    assert!(
        matches!(result, Err(PublicationError::Approval(Error::Expired))),
        "{result:?}"
    );
    // A revoked requester is a trust error, also when the decision has expired.
    let revoked = || {
        Ok(LiveAdmission {
            trust: &setup.trust,
            revoked: BTreeSet::from([OWNER.into()]),
            now_ms: prepared.expires_at_ms(),
            observed_utc_ms: prepared.expires_at_ms(),
        })
    };
    let result = target.publish(
        &mut store,
        Approval {
            key: &key,
            choice: "open_pr",
            signed: &vote,
        },
        &setup.admission(),
        None,
        &mut GitHub::new(REPO, &mut service),
        &PublicationTiming::new(&revoked, None),
    );
    assert!(
        matches!(result, Err(PublicationError::Approval(Error::Trust(_)))),
        "{result:?}"
    );
    assert_eq!(
        approval::inspect(&store, &key).unwrap().1,
        DecisionStatus::Pending
    );
    assert!(approval::inspect_receipt(&store, &key).unwrap().is_none());
    assert!(store.list_run_effects(&key.run_id).unwrap().is_empty());
    assert!(!service.pr_path().exists());
}

#[test]
fn publication_verifies_immediately_with_observed_issuance() {
    publish_with_controlled_clock(false);
}

#[test]
fn publication_uses_fresh_observed_dispatch_after_restart_before_reservation() {
    publish_with_controlled_clock(true);
}

fn publish_with_controlled_clock(interrupt_before_reservation: bool) {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let path = directory.path().join("store");
    let mut store = Store::create(&path).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publication = setup.open(&frame, &gate);
    let elapsed = Arc::new(AtomicI64::new(30_000_i64));
    let unavailable = Cell::new(false);
    let sample = || {
        if unavailable.get() {
            return Err(PublicationError::Deadline);
        }
        let elapsed = elapsed.load(Ordering::Relaxed);
        Ok(LiveAdmission {
            trust: &setup.trust,
            revoked: BTreeSet::new(),
            now_ms: NOW + elapsed + (elapsed * 100_500 + 999_999) / 1_000_000 + 20,
            observed_utc_ms: NOW + elapsed,
        })
    };
    let timing = PublicationTiming::new(&sample, Some(Instant::now() + Duration::from_secs(30)));
    assert_eq!(
        sample().unwrap().now_ms - sample().unwrap().observed_utc_ms,
        3035
    );
    let spec = publication_spec(&setup, &mut store, false, 60_000);
    let prepared = publication
        .prepare_relative(
            &mut store,
            spec,
            &mut GitHub::new(REPO, &mut service),
            60_000,
            true,
            &timing,
        )
        .unwrap();
    let signed = signed(&prepared, "open_pr", |bytes| {
        vec![proof(OWNER, &setup.fixture.owner, bytes)]
    });
    let key = prepared.key().unwrap();
    let sign_attempts = Cell::new(0);
    let publisher = Publisher {
        pin: &setup.pin(),
        login: BOT,
        public_key: &pubkey(&setup.fixture.admin),
        sign: &|bytes| {
            sign_attempts.set(sign_attempts.get() + 1);
            let signature = proof(ADMIN, &setup.fixture.admin, bytes).signature;
            if interrupt_before_reservation && sign_attempts.get() == 1 {
                unavailable.set(true);
            }
            Ok(signature)
        },
    };
    let publish = |store: &mut Store, service: &mut Service| {
        publication.publish(
            store,
            Approval {
                key: &key,
                choice: "open_pr",
                signed: &signed,
            },
            &setup.admission(),
            Some(&publisher),
            &mut GitHub::new(REPO, service),
            &timing,
        )
    };
    elapsed.store(31_000, Ordering::Relaxed);
    if interrupt_before_reservation {
        assert!(matches!(
            publish(&mut store, &mut service),
            Err(PublicationError::Deadline)
        ));
        assert_eq!(sign_attempts.get(), 1);
        assert!(matches!(
            approval::inspect(&store, &key).unwrap().1,
            DecisionStatus::Pending
        ));
        assert!(!service.pr_path().exists());
        drop(store);
        store = Store::open(&path).unwrap();
        unavailable.set(false);
        elapsed.store(31_001, Ordering::Relaxed);
    }
    service.advance_on_base = Some((elapsed.clone(), 2));
    let dispatch_time = NOW + elapsed.load(Ordering::Relaxed) + 2;
    assert_eq!(
        publish(&mut store, &mut service).unwrap(),
        Receipt::Open { number: 42 }
    );
    let pr = service.pr();
    let report = RunReport::from_body(pr["body"].as_str().unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&report).unwrap()["payload"]["dispatched_at_ms"],
        dispatch_time
    );
    report
        .verify(&Verification {
            git: directory.path(),
            source: SOURCE,
            ir: IR,
            pin_digest: &setup.pin().digest().unwrap(),
            subject: &setup.subject,
            trust: &setup.trust,
            revoked: &BTreeSet::new(),
            publisher_key: publisher.public_key,
            publisher_login: BOT,
            now_ms: dispatch_time,
        })
        .unwrap();
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        publish(&mut store, &mut service).unwrap(),
        Receipt::Open { number: 42 }
    );
    assert_eq!(
        sign_attempts.get(),
        1 + usize::from(interrupt_before_reservation)
    );
    assert_eq!(service.pr(), pr);
}

#[test]
fn publication_refuses_expiry_during_preflight_at_max_slew() {
    refuse_projected_expiry(false);
}

#[test]
fn publication_refuses_pr_write_after_push_crosses_expiry() {
    refuse_projected_expiry(true);
}

fn refuse_projected_expiry(after_push: bool) {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let mut store = Store::create(directory.path().join("store")).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publication = setup.open(&frame, &gate);
    let (prepared, signed) =
        approve_publication(&setup, &mut store, &publication, &mut service, false, 1000);
    let key = prepared.key().unwrap();
    let elapsed = Arc::new(AtomicI64::new(0_i64));
    if after_push {
        service.advance_after_push = Some((Arc::clone(&elapsed), 950));
    } else {
        service.advance_on_base = Some((Arc::clone(&elapsed), 950));
    }
    let sample = || {
        let elapsed = elapsed.load(Ordering::Relaxed);
        Ok(LiveAdmission {
            trust: &setup.trust,
            revoked: BTreeSet::new(),
            now_ms: NOW + elapsed + (elapsed * 100_500 + 999_999) / 1_000_000,
            observed_utc_ms: NOW + elapsed,
        })
    };
    let timing = PublicationTiming::new(&sample, Some(Instant::now() + Duration::from_secs(30)));
    let publisher = Publisher {
        pin: &setup.pin(),
        login: BOT,
        public_key: &pubkey(&setup.fixture.admin),
        sign: &|bytes| Ok(proof(ADMIN, &setup.fixture.admin, bytes).signature),
    };
    let publish = |store: &mut Store, service: &mut Service| {
        publication.publish(
            store,
            Approval {
                key: &key,
                choice: "open_pr",
                signed: &signed,
            },
            &setup.admission(),
            Some(&publisher),
            &mut GitHub::new(REPO, service),
            &timing,
        )
    };
    // Only an unused vote can still end the run as an expired decision.
    match publish(&mut store, &mut service) {
        Err(PublicationError::Approval(Error::Expired)) => assert!(after_push),
        Err(PublicationError::Approval(Error::PendingExpired)) => assert!(!after_push),
        result => panic!("unexpected publication result: {result:?}"),
    }
    assert_eq!(elapsed.load(Ordering::Relaxed), 950);
    assert!(!service.pr_path().exists());
    let branches = git(
        directory.path(),
        &["for-each-ref", "refs/heads/af-publication/"],
    );
    let status = approval::inspect(&store, &key).unwrap().1;
    if after_push {
        assert!(matches!(status, DecisionStatus::Consumed { .. }));
        assert_eq!(branches.lines().count(), 1);
        drop(store);
        let mut store = Store::open(directory.path().join("store")).unwrap();
        assert!(matches!(
            publish(&mut store, &mut service),
            Err(PublicationError::AmbiguousEffect),
        ));
        assert!(!service.pr_path().exists());
        assert_eq!(
            git(
                directory.path(),
                &["for-each-ref", "refs/heads/af-publication/"]
            ),
            branches
        );
    } else {
        assert_eq!(status, DecisionStatus::Pending);
        assert!(branches.is_empty());
    }
}

#[test]
fn publication_refuses_clock_rollback_during_approval_preparation() {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let mut store = Store::create(directory.path().join("store")).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publication = setup.open(&frame, &gate);
    let spec = publication_spec(&setup, &mut store, false, 60_000);
    let elapsed = Arc::new(AtomicI64::new(0));
    service.advance_on_base = Some((elapsed.clone(), 1));
    let sample = || {
        let elapsed = elapsed.load(Ordering::Relaxed);
        Ok(LiveAdmission {
            trust: &setup.trust,
            revoked: BTreeSet::new(),
            now_ms: NOW + 20 + elapsed,
            observed_utc_ms: NOW + 10 - elapsed,
        })
    };
    assert!(matches!(
        publication.prepare_relative(
            &mut store,
            spec.clone(),
            &mut GitHub::new(REPO, &mut service),
            60_000,
            true,
            &PublicationTiming::new(&sample, None),
        ),
        Err(PublicationError::Deadline)
    ));
    assert_eq!(elapsed.load(Ordering::Relaxed), 1);
    assert!(
        store
            .current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)
            .unwrap()
            .is_none()
    );
}

#[derive(Clone, Copy, Debug)]
enum OpenInterruption {
    PreflightRollback,
    SigningDelay,
    SigningHostUnavailable,
    BeforePushDelay,
    BeforePrDelay,
    BeforePrHostUnavailable,
}

#[test]
fn publication_refuses_rollback_and_stale_open_dispatch() {
    use OpenInterruption::*;

    for interruption in [
        PreflightRollback,
        SigningDelay,
        SigningHostUnavailable,
        BeforePushDelay,
        BeforePrDelay,
        BeforePrHostUnavailable,
    ] {
        let directory = tempdir().unwrap();
        let setup = setup(directory.path());
        let store_path = directory.path().join("store");
        let mut store = Store::create(&store_path).unwrap();
        let mut service = setup.service();
        let frame = FrameKey::new("fk1:open").unwrap();
        let gate = FrameKey::new("fk1:gate").unwrap();
        let publication = setup.open(&frame, &gate);
        let (prepared, signed) = approve_publication(
            &setup,
            &mut store,
            &publication,
            &mut service,
            false,
            120_000,
        );
        let key = prepared.key().unwrap();
        let observed = Arc::new(AtomicI64::new(NOW + 10));
        let bound = Arc::new(AtomicI64::new(NOW + 20));
        let refs = Arc::new(AtomicI64::new(0));
        service.on_ref_read = Some(Box::new({
            let (observed, bound, refs) = (observed.clone(), bound.clone(), refs.clone());
            move || {
                let count = refs.fetch_add(1, Ordering::Relaxed) + 1;
                match (interruption, count) {
                    (PreflightRollback, 1) => {
                        observed.store(NOW + 5, Ordering::Relaxed);
                        bound.store(NOW + 21, Ordering::Relaxed);
                    }
                    (BeforePushDelay, 2) | (BeforePrDelay, 4) => {
                        observed.store(NOW + 91_010, Ordering::Relaxed);
                        bound.store(NOW + 91_020, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        }));
        let sample = || {
            if matches!(interruption, BeforePrHostUnavailable) && refs.load(Ordering::Relaxed) >= 4
            {
                return Err(PublicationError::Host(Box::new(
                    afl_engine::reducer::Error::HostUnavailable("revocations".into()),
                )));
            }
            Ok(LiveAdmission {
                trust: &setup.trust,
                revoked: BTreeSet::new(),
                now_ms: bound.load(Ordering::Relaxed),
                observed_utc_ms: observed.load(Ordering::Relaxed),
            })
        };
        let sign_attempts = Cell::new(0);
        let publisher = Publisher {
            pin: &setup.pin(),
            login: BOT,
            public_key: &pubkey(&setup.fixture.admin),
            sign: &|bytes| {
                sign_attempts.set(sign_attempts.get() + 1);
                if matches!(interruption, SigningHostUnavailable) {
                    return Err(PublicationError::Host(Box::new(
                        afl_engine::reducer::Error::HostUnavailable("signing key".into()),
                    )));
                }
                if matches!(interruption, SigningDelay) {
                    observed.store(NOW + 91_010, Ordering::Relaxed);
                    bound.store(NOW + 91_020, Ordering::Relaxed);
                }
                Ok(proof(ADMIN, &setup.fixture.admin, bytes).signature)
            },
        };
        let publish = |store: &mut Store, service: &mut Service| {
            publication.publish(
                store,
                Approval {
                    key: &key,
                    choice: "open_pr",
                    signed: &signed,
                },
                &setup.admission(),
                Some(&publisher),
                &mut GitHub::new(REPO, service),
                &PublicationTiming::new(&sample, None),
            )
        };

        let result = publish(&mut store, &mut service);
        let unavailable = match interruption {
            BeforePrHostUnavailable => Some("revocations"),
            SigningHostUnavailable => Some("signing key"),
            _ => None,
        };
        if let Some(unavailable) = unavailable {
            assert!(matches!(
                result,
                Err(PublicationError::Host(error)) if matches!(
                    error.as_ref(),
                    afl_engine::reducer::Error::HostUnavailable(state) if state == unavailable
                )
            ));
        } else {
            assert!(
                matches!(result, Err(PublicationError::Deadline)),
                "{interruption:?}"
            );
        }
        assert!(!service.pr_path().exists(), "{interruption:?}");
        assert_eq!(
            sign_attempts.get(),
            usize::from(!matches!(interruption, PreflightRollback)),
        );
        let branches = || {
            git(
                directory.path(),
                &["for-each-ref", "refs/heads/af-publication/"],
            )
        };
        let before_restart = branches();
        assert_eq!(
            before_restart.lines().count(),
            usize::from(matches!(
                interruption,
                BeforePrDelay | BeforePrHostUnavailable
            )),
        );
        let status = approval::inspect(&store, &key).unwrap().1;
        if matches!(
            interruption,
            BeforePushDelay | BeforePrDelay | BeforePrHostUnavailable
        ) {
            assert!(matches!(status, DecisionStatus::Consumed { .. }));
            drop(store);
            let mut store = Store::open(&store_path).unwrap();
            assert!(matches!(
                publish(&mut store, &mut service),
                Err(PublicationError::AmbiguousEffect)
            ));
            assert_eq!(sign_attempts.get(), 1);
            assert_eq!(branches(), before_restart);
            assert!(!service.pr_path().exists());
        } else {
            assert_eq!(status, DecisionStatus::Pending);
        }
    }
}

#[test]
fn publication_merge_rechecks_opening_revocation_and_dispatch_age() {
    // A reference-workflow opening vote from CI is independent of the
    // sole-operator merge vote. Only the opening authority is revoked.
    for (compare_to_interrupt, revoke) in [(1, true), (2, true), (2, false)] {
        let directory = tempdir().unwrap();
        let setup = setup(directory.path());
        let store_path = directory.path().join("store");
        let mut store = Store::create(&store_path).unwrap();
        let mut service = setup.service();
        let frame = FrameKey::new("fk1:open").unwrap();
        let gate = FrameKey::new("fk1:gate").unwrap();
        let open_spec = publication_spec_for_workflow(&setup, &mut store, false, 100, false);
        let opening = setup
            .open(&frame, &gate)
            .prepare(
                &mut store,
                open_spec,
                &setup.admission(),
                &mut GitHub::new(REPO, &mut service),
            )
            .unwrap();
        let opening_vote = signed(&opening, "open_pr", |bytes| {
            vec![
                proof(MAINTAINER, &setup.fixture.maintainer, bytes),
                setup.fixture.ci_proof(bytes),
            ]
        });
        publish_open(&setup, &mut store, &mut service, &opening, &opening_vote).unwrap();
        let pr = service.pr();
        let report = setup.verify(pr["body"].as_str().unwrap()).unwrap();
        let merge = Publication {
            repo: directory.path(),
            subject: &setup.subject,
            frame: &FrameKey::new("fk1:merge").unwrap(),
            target: Target::Merge {
                number: 42,
                report: &report,
            },
        };
        let (prepared, signed) =
            approve_publication(&setup, &mut store, &merge, &mut service, true, 60_000);
        let key = prepared.key().unwrap();
        let comparisons = Arc::new(AtomicI64::new(0));
        service.on_merge_compare = Some(Box::new({
            let comparisons = comparisons.clone();
            move || {
                comparisons.fetch_add(1, Ordering::Relaxed);
            }
        }));
        let merge_run = approval::read_run(&store, &key.run_id, &setup.trust).unwrap();
        assert!(
            prepared
                .verify(
                    "merge",
                    &signed,
                    &merge_run,
                    &Admission {
                        trust: &setup.trust,
                        revoked: &BTreeSet::from([CI.into()]),
                        now_ms: NOW + 6_000,
                    },
                )
                .unwrap()
        );
        let interrupted = || comparisons.load(Ordering::Relaxed) >= compare_to_interrupt;
        let sample = || {
            let now_ms = if interrupted() && !revoke {
                NOW + 6_000
            } else {
                NOW
            };
            let revoked = if interrupted() && revoke {
                BTreeSet::from([CI.into()])
            } else {
                BTreeSet::new()
            };
            Ok(LiveAdmission {
                trust: &setup.trust,
                revoked,
                now_ms,
                observed_utc_ms: now_ms,
            })
        };
        let publish = |store: &mut Store, service: &mut Service| {
            merge.publish(
                store,
                Approval {
                    key: &key,
                    choice: "merge",
                    signed: &signed,
                },
                &setup.admission(),
                None,
                &mut GitHub::new(REPO, service),
                &PublicationTiming::new(&sample, None),
            )
        };
        let error = publish(&mut store, &mut service).unwrap_err();
        if revoke {
            assert!(
                matches!(error, PublicationError::Approval(Error::Excluded)),
                "{error:?}"
            );
        } else {
            assert!(matches!(error, PublicationError::Deadline), "{error:?}");
        }
        let status = approval::inspect(&store, &key).unwrap().1;
        if compare_to_interrupt == 2 {
            assert!(matches!(status, DecisionStatus::Consumed { .. }));
            drop(store);
            let mut store = Store::open(&store_path).unwrap();
            assert!(matches!(
                publish(&mut store, &mut service),
                Err(PublicationError::AmbiguousEffect)
            ));
        } else {
            assert_eq!(status, DecisionStatus::Pending);
        }
        assert!(!directory.path().join("merge-dispatches.jsonl").exists());
        assert_eq!(
            git(directory.path(), &["rev-parse", "main"]),
            setup.subject.base_sha
        );
        assert_eq!(service.pr(), pr);
    }
}

#[test]
fn publication_open_allows_git_push_latency_and_enforces_open_dispatch_age() {
    for (advance_ms, expect_ok) in [(10_000_i64, true), (90_000_i64, false)] {
        let directory = tempdir().unwrap();
        let setup = setup(directory.path());
        let path = directory.path().join("store");
        let mut store = Store::create(&path).unwrap();
        let mut service = setup.service();
        let frame = FrameKey::new("fk1:open").unwrap();
        let gate = FrameKey::new("fk1:gate").unwrap();
        let publication = setup.open(&frame, &gate);
        let (prepared, signed) = approve_publication(
            &setup,
            &mut store,
            &publication,
            &mut service,
            false,
            180_000,
        );
        let key = prepared.key().unwrap();
        let calls = Cell::new(0_u32);
        let sample = || {
            let n = calls.get();
            calls.set(n + 1);
            // Samples 0..=3 occur through the initial dispatch observation (`sampled`);
            // samples 4..=5 occur during reservation; samples >= 6 occur inside
            // `post_mutation` after `git push` completes.
            let now_ms = if n >= 6 { NOW + advance_ms } else { NOW };
            Ok(LiveAdmission {
                trust: &setup.trust,
                revoked: BTreeSet::new(),
                now_ms,
                observed_utc_ms: now_ms,
            })
        };
        let publisher = Publisher {
            pin: &setup.pin(),
            login: BOT,
            public_key: &pubkey(&setup.fixture.admin),
            sign: &|bytes| Ok(proof(ADMIN, &setup.fixture.admin, bytes).signature),
        };
        let result = publication.publish(
            &mut store,
            Approval {
                key: &key,
                choice: "open_pr",
                signed: &signed,
            },
            &setup.admission(),
            Some(&publisher),
            &mut GitHub::new(REPO, &mut service),
            &PublicationTiming::new(&sample, None),
        );
        if expect_ok {
            assert!(
                result.is_ok(),
                "advance_ms={advance_ms} should succeed, got {result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(PublicationError::Deadline)),
                "advance_ms={advance_ms} should fail with Deadline, got {result:?}"
            );
        }
    }
}

#[test]
fn publication_signs_observed_dispatch_and_keeps_conservative_expiry_on_replay() {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let path = directory.path().join("store");
    let mut store = Store::create(&path).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publication = setup.open(&frame, &gate);
    let (prepared, signed) = approve_publication(
        &setup,
        &mut store,
        &publication,
        &mut service,
        false,
        60_000,
    );
    let key = prepared.key().unwrap();
    let approval = || Approval {
        key: &key,
        choice: "open_pr",
        signed: &signed,
    };

    // A 30 s boot interval at 100500 ppm and 20 ms UTC error yields a
    // bound 3035 ms later than the observed UTC sample.
    const MARGIN: i64 = 3_035;
    let observed = NOW + 30_000;
    let mut admission = setup.admission();
    let signatures = std::cell::Cell::new(0);
    let mut publisher = FixturePublisher {
        pin: &setup.pin(),
        login: BOT,
        public_key: &pubkey(&setup.fixture.admin),
        sign: &|bytes| {
            signatures.set(signatures.get() + 1);
            Ok(proof(ADMIN, &setup.fixture.admin, bytes).signature)
        },
        dispatched_at_ms: prepared.expires_at_ms() - MARGIN,
    };

    // The vote is valid at the observation but expired at the bound.
    admission.now_ms = publisher.dispatched_at_ms;
    let run = approval::read_run(&store, &key.run_id, admission.trust).unwrap();
    assert!(
        prepared
            .verify("open_pr", &signed, &run, &admission)
            .unwrap()
    );
    admission.now_ms += MARGIN;
    assert!(matches!(
        publish_fixed(
            &publication,
            &mut store,
            approval(),
            &admission,
            Some(&publisher),
            &mut GitHub::new(REPO, &mut service),
        ),
        Err(PublicationError::Approval(Error::PendingExpired))
    ));
    assert_eq!(signatures.get(), 0);
    assert!(!service.pr_path().exists());

    admission.now_ms = observed + MARGIN;
    publisher.dispatched_at_ms = NOW - 1;
    assert!(matches!(
        publish_fixed(
            &publication,
            &mut store,
            approval(),
            &admission,
            Some(&publisher),
            &mut GitHub::new(REPO, &mut service),
        ),
        Err(PublicationError::Approval(Error::Expired))
    ));
    assert_eq!(signatures.get(), 0);
    assert!(!service.pr_path().exists());

    publisher.dispatched_at_ms = observed;
    assert_eq!(
        publish_fixed(
            &publication,
            &mut store,
            approval(),
            &admission,
            Some(&publisher),
            &mut GitHub::new(REPO, &mut service),
        )
        .unwrap(),
        Receipt::Open { number: 42 }
    );
    let pr = service.pr();
    let report = RunReport::from_body(pr["body"].as_str().unwrap()).unwrap();
    let mut verification = Verification {
        git: directory.path(),
        source: SOURCE,
        ir: IR,
        pin_digest: &setup.pin().digest().unwrap(),
        subject: &setup.subject,
        trust: &setup.trust,
        revoked: admission.revoked,
        publisher_key: publisher.public_key,
        publisher_login: BOT,
        now_ms: observed,
    };
    let mut payload = serde_json::to_value(&report).unwrap()["payload"].clone();
    assert_eq!(payload["dispatched_at_ms"], observed);
    assert!(report.verify(&verification).is_ok());

    payload["dispatched_at_ms"] = json!(observed + 1);
    let future: UnsignedReport = serde_json::from_value(payload).unwrap();
    let signature = proof(
        ADMIN,
        &setup.fixture.admin,
        &future.signing_bytes().unwrap(),
    )
    .signature;
    let future = future.attach(signature).unwrap();
    assert!(matches!(
        future.verify(&verification),
        Err(PublicationError::Report)
    ));
    assert!(
        future
            .verify(&Verification {
                now_ms: observed + 1,
                ..verification
            })
            .is_ok()
    );

    let revoked = BTreeSet::from([OWNER.into()]);
    verification.revoked = &revoked;
    assert!(report.verify(&verification).is_err());

    drop(store);
    let mut store = Store::open(&path).unwrap();
    admission.now_ms += 1;
    publisher.dispatched_at_ms += 1;
    assert_eq!(
        publish_fixed(
            &publication,
            &mut store,
            approval(),
            &admission,
            Some(&publisher),
            &mut GitHub::new(REPO, &mut service),
        )
        .unwrap(),
        Receipt::Open { number: 42 }
    );
    assert_eq!(service.pr(), pr);
    assert_eq!(signatures.get(), 1);
}

#[test]
fn publication_child() {
    let Some(path) = std::env::var_os("AFL_PUBLICATION_CHILD") else {
        return;
    };
    let setup = setup(Path::new(&path));
    let mut store = Store::open(setup.directory.join("store")).unwrap();
    let mut service = setup.service();
    service.kill = true;
    let (prepared, signed, merge): (PreparedDecision, SignedDecision, bool) =
        serde_json::from_slice(&fs::read(setup.directory.join("vote")).unwrap()).unwrap();
    if merge {
        let pr = service.pr();
        let report = setup.verify(pr["body"].as_str().unwrap()).unwrap();
        let frame = FrameKey::new("fk1:merge").unwrap();
        let publication = Publication {
            repo: &setup.directory,
            subject: &setup.subject,
            frame: &frame,
            target: Target::Merge {
                number: 42,
                report: &report,
            },
        };
        publish_fixed(
            &publication,
            &mut store,
            Approval {
                key: &prepared.key().unwrap(),
                choice: "merge",
                signed: &signed,
            },
            &setup.admission(),
            None,
            &mut GitHub::new(REPO, &mut service),
        )
        .unwrap();
    } else {
        publish_open(&setup, &mut store, &mut service, &prepared, &signed).unwrap();
    }
    panic!("child must die after the remote commit");
}

fn kill_after_commit(
    path: &Path,
    prepared: &PreparedDecision,
    signed: &SignedDecision,
    merge: bool,
) {
    use std::os::unix::process::ExitStatusExt;
    fs::write(
        path.join("vote"),
        serde_json::to_vec(&(prepared, signed, merge)).unwrap(),
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "publication::publication_child"])
        .env("AFL_PUBLICATION_CHILD", path)
        .output()
        .unwrap();
    assert_eq!(
        output.status.signal(),
        Some(9),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn publication_kill_and_restart() {
    publish_and_observe(true);
}

#[test]
fn publication_reads_the_accepted_graphql_response_and_observes_the_pr() {
    publish_and_observe(false);
}

fn publish_and_observe(lose_reply: bool) {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let path = directory.path().join("store");
    let mut store = Store::create(&path).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publication = setup.open(&frame, &gate);
    let (prepared, signed) =
        approve_publication(&setup, &mut store, &publication, &mut service, false, 100);
    drop(store);
    kill_after_commit(directory.path(), &prepared, &signed, false);

    let pr = service.pr();
    let body = pr["body"].as_str().unwrap();
    let report = setup.verify(body).unwrap();
    report_schema_parity(&RunReport::from_body(body).unwrap());
    assert!(
        setup
            .verify(&body.replace("Implements issue", "Different issue"))
            .is_err()
    );
    assert!(matches!(
        setup.verify("unsigned body"),
        Err(PublicationError::Report)
    ));
    let mut store = Store::open(&path).unwrap();
    let mut decoy = pr.clone();
    decoy["user"]["login"] = json!("issue-owner");
    fs::write(service.pr_path(), serde_json::to_vec(&decoy).unwrap()).unwrap();
    assert!(matches!(
        publish_open(&setup, &mut store, &mut service, &prepared, &signed),
        Err(PublicationError::AmbiguousEffect)
    ));
    fs::write(service.pr_path(), serde_json::to_vec(&pr).unwrap()).unwrap();
    assert_eq!(
        publish_open(&setup, &mut store, &mut service, &prepared, &signed).unwrap(),
        Receipt::Open { number: 42 }
    );

    // A newer version can use a record that this one cannot, so the run stays resumable.
    let db = rusqlite::Connection::open(&path).unwrap();
    let saved: Vec<u8> = db
        .query_row(
            "SELECT checkpoint FROM checkpoints WHERE frame_key LIKE 'fk1:git-publication/%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let write = |bytes: &[u8]| {
        let changed = db
            .execute(
                "UPDATE checkpoints SET checkpoint = ?1
                 WHERE frame_key LIKE 'fk1:git-publication/%'",
                [bytes],
            )
            .unwrap();
        assert_eq!(changed, 1);
    };
    let mut newer: Value = serde_json::from_slice(&saved).unwrap();
    newer["schema"] = json!("afl/git-dispatch@2");
    for unusable in [
        b"{".to_vec(),
        af_contracts::canonical_json::canonicalize(&newer).unwrap(),
    ] {
        write(&unusable);
        let error = publish_open(&setup, &mut store, &mut service, &prepared, &signed).unwrap_err();
        assert!(
            matches!(&error, PublicationError::Host(source) if source.stops_teardown()),
            "{error:?}"
        );
    }
    write(&saved);
    drop(db);

    let frame = FrameKey::new("fk1:merge").unwrap();
    let publication = Publication {
        repo: &setup.directory,
        subject: &setup.subject,
        frame: &frame,
        target: Target::Merge {
            number: 42,
            report: &report,
        },
    };
    let (prepared, signed) =
        approve_publication(&setup, &mut store, &publication, &mut service, true, 100);
    let wrong = Publication {
        target: Target::Merge {
            number: 43,
            report: &report,
        },
        ..publication
    };
    let key = prepared.key().unwrap();
    let approval = || Approval {
        key: &key,
        choice: "merge",
        signed: &signed,
    };
    assert!(matches!(
        publish_fixed(
            &wrong,
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut GitHub::new(REPO, &mut service)
        ),
        Err(PublicationError::Approval(approval::Error::Binding))
    ));
    let mut moved = pr.clone();
    moved["head"]["sha"] = json!(git(directory.path(), &["rev-parse", "candidate^"]));
    fs::write(service.pr_path(), serde_json::to_vec(&moved).unwrap()).unwrap();
    assert!(matches!(
        publish_fixed(
            &publication,
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut GitHub::new(REPO, &mut service)
        ),
        Err(PublicationError::Approval(approval::Error::Binding))
    ));
    fs::write(service.pr_path(), serde_json::to_vec(&pr).unwrap()).unwrap();
    for rule in ["pull_request", "merge_queue"] {
        service.blocking_rule = Some(rule);
        assert!(matches!(
            publish_fixed(
                &publication,
                &mut store,
                approval(),
                &setup.admission(),
                None,
                &mut GitHub::new(REPO, &mut service)
            ),
            Err(PublicationError::UnsupportedAtomicBaseCas)
        ));
        assert!(!directory.path().join("merge-dispatches.jsonl").exists());
        assert_eq!(
            git(directory.path(), &["rev-parse", "main"]),
            setup.subject.base_sha
        );
        assert_eq!(service.pr(), pr);
    }
    service.blocking_rule = None;
    service.checks = false;
    assert!(matches!(
        publish_fixed(
            &publication,
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut GitHub::new(REPO, &mut service)
        ),
        Err(PublicationError::Host(error))
            if error.stops_teardown() && error.to_string().contains("RequiredChecksUnmet")
    ));
    service.checks = true;
    if lose_reply {
        drop(store);
        kill_after_commit(directory.path(), &prepared, &signed, true);
    } else {
        assert_eq!(
            publish_fixed(
                &publication,
                &mut store,
                approval(),
                &setup.admission(),
                None,
                &mut GitHub::new(REPO, &mut service)
            )
            .unwrap(),
            Receipt::Merge {
                commit_sha: setup.subject.head_sha.clone()
            }
        );
        drop(store);
    }
    assert_eq!(
        git(directory.path(), &["rev-parse", "main"]),
        setup.subject.head_sha
    );
    assert_eq!(
        git(directory.path(), &["rev-parse", "main^{tree}"]),
        inspect_diff(directory.path(), &setup.subject)
            .unwrap()
            .0
            .tree_sha
    );
    let merged = service.pr();
    assert_eq!(merged["number"], 42);
    assert_eq!(merged["merged"], true);
    assert_eq!(merged["merge_commit_sha"], setup.subject.head_sha);
    let mut store = Store::open(&path).unwrap();
    if lose_reply {
        let activity = directory.path().join("activity.json");
        let saved = fs::read(&activity).unwrap();
        let mut decoy: Value = serde_json::from_slice(&saved).unwrap();
        decoy[0]["pusher"]["login"] = json!("different-actor");
        fs::write(&activity, serde_json::to_vec(&decoy).unwrap()).unwrap();
        assert!(matches!(
            publish_fixed(
                &publication,
                &mut store,
                approval(),
                &setup.admission(),
                None,
                &mut GitHub::new(REPO, &mut service)
            ),
            Err(PublicationError::AmbiguousEffect)
        ));
        fs::write(activity, saved).unwrap();
    }
    for _ in 0..2 {
        assert_eq!(
            publish_fixed(
                &publication,
                &mut store,
                approval(),
                &setup.admission(),
                None,
                &mut GitHub::new(REPO, &mut service)
            )
            .unwrap(),
            Receipt::Merge {
                commit_sha: setup.subject.head_sha.clone()
            }
        );
    }
    let dispatches = fs::read_to_string(directory.path().join("merge-dispatches.jsonl")).unwrap();
    assert_eq!(dispatches.lines().count(), 1);
    let dispatch: Value = serde_json::from_str(dispatches.trim()).unwrap();
    assert_eq!(
        dispatch["refUpdates"][1]["beforeOid"],
        setup.subject.base_sha
    );
    assert_eq!(
        dispatch["refUpdates"][1]["afterOid"],
        setup.subject.head_sha
    );
    let log = git(
        directory.path(),
        &["reflog", "show", "--format=%gs", "main"],
    );
    assert_eq!(
        log.lines()
            .filter(|line| line.starts_with("sha256:"))
            .count(),
        1
    );
}

fn report_schema_parity(report: &RunReport) {
    let root = workspace().join("schemas");
    let read =
        |name| -> Value { serde_json::from_slice(&fs::read(root.join(name)).unwrap()).unwrap() };
    let names = [
        "afl-prepared-decision-v1.json",
        "afl-signed-decision-v3.json",
        "afl-publication-gate-v1.json",
    ];
    let refs: Vec<_> = names.into_iter().map(read).collect();
    let mut registry = jsonschema::Registry::new();
    for schema in &refs {
        registry = registry
            .add(schema["$id"].as_str().unwrap(), schema)
            .unwrap();
    }
    let registry = registry.prepare().unwrap();
    let schema = read("afl-run-report-v1.json");
    let validator = jsonschema::options()
        .with_registry(&registry)
        .build(&schema)
        .unwrap();
    let mut value = serde_json::to_value(report).unwrap();
    assert!(
        validator.is_valid(&value),
        "{:?}",
        validator.validate(&value)
    );
    let mut wrong_schema = value.clone();
    wrong_schema["payload"]["decision"]["schema"] = json!("afl/prepared-decision@1");
    assert!(!validator.is_valid(&wrong_schema));
    assert!(serde_json::from_value::<RunReport>(wrong_schema).is_err());
    value["payload"]["unexpected"] = json!(true);
    assert!(!validator.is_valid(&value));
    assert!(serde_json::from_value::<RunReport>(value).is_err());
}

#[test]
fn publication_cas_rejects_an_ancestor_base_move() {
    assert_racing_ref_is_rejected(true);
}

#[test]
fn publication_cas_rejects_a_racing_head_move() {
    assert_racing_ref_is_rejected(false);
}

fn assert_racing_ref_is_rejected(move_base: bool) {
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let mut store = Store::create(directory.path().join("store")).unwrap();
    let mut service = setup.service();
    let open = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let (prepared, signed) = approve_publication(
        &setup,
        &mut store,
        &setup.open(&open, &gate),
        &mut service,
        false,
        100,
    );
    publish_open(&setup, &mut store, &mut service, &prepared, &signed).unwrap();
    let report = setup
        .verify(service.pr()["body"].as_str().unwrap())
        .unwrap();
    let frame = FrameKey::new("fk1:merge").unwrap();
    let publication = Publication {
        repo: &setup.directory,
        subject: &setup.subject,
        frame: &frame,
        target: Target::Merge {
            number: 42,
            report: &report,
        },
    };
    let (prepared, signed) =
        approve_publication(&setup, &mut store, &publication, &mut service, true, 100);
    service.move_base = move_base;
    service.move_head = !move_base;
    let key = prepared.key().unwrap();
    let approval = || Approval {
        key: &key,
        choice: "merge",
        signed: &signed,
    };
    assert!(matches!(
        publish_fixed(
            &publication,
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut GitHub::new(REPO, &mut service)
        ),
        Err(PublicationError::AmbiguousEffect)
    ));
    let moved = if move_base {
        git(directory.path(), &["rev-parse", "candidate^"])
    } else {
        setup.subject.base_sha.clone()
    };
    assert_eq!(git(directory.path(), &["rev-parse", "main"]), moved);
    service.move_base = false;
    service.move_head = false;
    assert!(matches!(
        publish_fixed(
            &publication,
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut GitHub::new(REPO, &mut service)
        ),
        Err(PublicationError::AmbiguousEffect)
    ));
    assert_eq!(git(directory.path(), &["rev-parse", "main"]), moved);
}

struct RecoveryHost<'a> {
    trust: &'a VerifiedTrust,
    service: Mutex<Service>,
    lookups: AtomicUsize,
    head_filter: String,
    cancellation: std::sync::atomic::AtomicBool,
}

impl afl_engine::reducer::execution::Host for RecoveryHost<'_> {
    fn trust(&self) -> &VerifiedTrust {
        self.trust
    }

    fn clock(&self) -> afl_engine::reducer::Result<afl_engine::reducer::execution::ClockSample> {
        Ok(afl_engine::reducer::execution::ClockSample {
            evidence: afl_engine::reducer::execution::ClockEvidence {
                boot_id: "fixture".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            observed_utc_ms: NOW,
        })
    }

    fn revoked(&self) -> afl_engine::reducer::Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }

    fn cancellation(&self) -> &std::sync::atomic::AtomicBool {
        &self.cancellation
    }

    fn adapter(
        &self,
        _: &afl_engine::reducer::execution::Call<'_>,
    ) -> afl_engine::reducer::Result<(
        &dyn afl_engine::reducer::execution::Adapter,
        &afl_engine::reducer::execution::OperationPin,
    )> {
        panic!("publication must use its original lookup adapter")
    }

    fn authorize(
        &self,
        _: &RunContext,
        call: &afl_engine::reducer::execution::Call<'_>,
    ) -> afl_engine::reducer::Result<()> {
        assert_eq!(call.operation, OPEN);
        assert_eq!(call.arguments["repo"], REPO);
        Ok(())
    }

    fn publication(
        &self,
        _: &afl_engine::reducer::execution::Call<'_>,
    ) -> Option<&dyn afl_engine::reducer::execution::PublicationAdapter> {
        Some(self)
    }
}

impl afl_engine::reducer::execution::PublicationAdapter for RecoveryHost<'_> {
    fn prepare(
        &self,
        _: &mut Store,
        _: &afl_engine::reducer::execution::PublicationCall<'_>,
        _: DecisionSpec,
        _: &Admission<'_>,
        _: i64,
        _: bool,
    ) -> afl_engine::reducer::Result<PreparedDecision> {
        panic!("recovery must not prepare a new approval")
    }

    fn check_pending_consumer(
        &self,
        _: &afl_engine::publication::PendingConsumer<'_>,
    ) -> afl_engine::reducer::Result<()> {
        panic!("recovery must not check a new approval")
    }

    fn publish(
        &self,
        _: &mut Store,
        _: &afl_engine::reducer::execution::PublicationCall<'_>,
        _: Approval<'_>,
        _: &Admission<'_>,
    ) -> afl_engine::reducer::Result<Value> {
        panic!("recovery must not dispatch")
    }

    fn lookup(
        &self,
        _: &afl_engine::reducer::execution::Call<'_>,
        lookup: &afl_engine::publication::PublicationLookup<'_>,
    ) -> afl_engine::reducer::Result<Option<Receipt>> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let mut service = self.service.lock().unwrap();
        service.expected_head_filter = Some(self.head_filter.clone());
        lookup
            .observe(&mut GitHub::new(REPO, &mut *service))
            .map_err(|error| afl_engine::reducer::Error::Reference(error.to_string()))
    }
}

fn migration_ir(
    setup: &Setup,
    wrong_arguments: bool,
    hook: bool,
    local_tree_ref: Option<&str>,
) -> afl_ir::Ir {
    let (git, patch) = inspect_diff(&setup.directory, &setup.subject).unwrap();
    let tree = Command::new("git")
        .current_dir(&setup.directory)
        .args(["cat-file", "tree", &git.tree_sha])
        .output()
        .unwrap();
    assert!(tree.status.success());
    let git_tree_ref = format!(
        "artifact:{}@application/vnd.af.tree:{}",
        hash(&tree.stdout),
        tree.stdout.len()
    );
    let tree_ref = local_tree_ref.unwrap_or(&git_tree_ref);
    let source_sha = |sha: &str| {
        if local_tree_ref.is_some() {
            format!("sha1:{sha}")
        } else {
            sha.to_owned()
        }
    };
    let diff_ref = format!("artifact:{}@text/x-patch:{}", git.diff_digest, patch.len());
    let evidence = GateEvidence {
        schema: "afl/publication-gate@1".into(),
        commit_sha: setup.subject.head_sha.clone(),
        diff_digest: git.diff_digest.clone(),
        checks: BTreeMap::from([(
            "gate".into(),
            Check {
                passed: true,
                receipt_digest: digest('8'),
            },
        )]),
        review_digest: digest('9'),
        evaluation_digest: digest('a'),
    };
    let mut args = serde_json::Map::new();
    for (name, kind, value) in [
        ("repo", "Text", json!(REPO)),
        ("base_branch", "Text", json!(setup.subject.base_branch)),
        (
            "base_sha",
            "Text",
            json!(source_sha(&setup.subject.base_sha)),
        ),
        (
            "head_sha",
            "Text",
            json!(source_sha(&setup.subject.head_sha)),
        ),
        ("tree_ref", "ArtifactRef", json!(tree_ref)),
        ("diff_ref", "ArtifactRef", json!(diff_ref)),
        ("diff_digest", "Digest", json!(git.diff_digest)),
        (
            "evidence_digest",
            "Digest",
            json!(evidence.evidence_digest().unwrap()),
        ),
        (
            "issue_number",
            "Int",
            json!(if wrong_arguments { 20 } else { 19 }),
        ),
        ("summary", "Text", json!(evidence.body(19).unwrap())),
    ] {
        args.insert(
            name.into(),
            json!({"expression":{"literal":value},"ty":{"kind":"scalar","value":kind}}),
        );
    }
    args.insert(
        "changed_paths".into(),
        json!({
            "expression":{"literal":git.changed_paths},
            "ty":{"kind":"list","value":{"kind":"scalar","value":"Text"}}
        }),
    );
    let mut opcodes = vec![
        json!({"path":"$limits","op":"limits","operands":{"max_wall_ms":300000}}),
        json!({"path":"approve","op":"decide","operands":{}}),
    ];
    if hook {
        opcodes.extend([
            json!({"path":"notify","op":"hook","operands":{"event":"on_decision_requested","target":"trigger","workflow":"owner"}}),
            json!({"path":"trigger","op":"decide","operands":{}}),
        ]);
    }
    opcodes.extend([
        json!({"path":if hook {"notify/open"} else {"open"},"op":"call","operands":{
            "operation":OPEN,"args":args,"endorse_with":{"ref":"approve"},"timing":{"timeout_ms":1000},
            "result_type":{"kind":"record","value":{"pr_url":{"kind":"scalar","value":"Uri"}}}}}),
        json!({"path":"$outputs","op":"outputs","operands":{}}),
        json!({"path":"gate","op":"let","operands":{}}),
    ]);
    let mut ir: afl_ir::Ir = serde_json::from_value(json!({
        "schema":"afl/ir@7", "afl_version":1, "workflow_id":"owner",
        "inputs":[], "outputs":[], "edges":[], "ir_digest":"", "opt_mode":"none",
        "opcodes":opcodes,
    }))
    .unwrap();
    ir.ir_digest = hash(&serde_json::to_vec(&ir).unwrap());
    ir
}

#[test]
fn completed_publication_cutover_replays_the_original_receipt() {
    use afl_engine::migration::{
        CutoverRequest, MigrationError, RecoveryAction, VerificationInput, execute_cutover,
        recover_migration, verify_committed_migration,
    };
    use afl_engine::storage::{CutoverState, RunFenceStatus};

    for case in [
        "missing-frame",
        "saved-frame",
        "bad-frame",
        "missing-dispatch",
        "wrong-effect-identity",
        "bad-receipt",
        "unresolved",
        "wrong-source-arguments",
        "hook",
        "hook-wrong-source-arguments",
        "local-tree-missing-frame",
        "local-tree-saved-frame",
        "local-tree-altered",
        "hook-local-tree-altered",
    ] {
        let directory = tempdir().unwrap();
        let mut setup = setup(directory.path());
        let hook = case.starts_with("hook");
        let local_tree_ref = |fill| {
            format!(
                "artifact:{}@{}:128",
                digest(fill),
                afl_engine::publication::LOCAL_TREE_MEDIA_TYPE,
            )
        };
        let original_tree = local_tree_ref('c');
        let altered_tree = local_tree_ref('d');
        let source_tree = if case.ends_with("altered") {
            Some(altered_tree.as_str())
        } else if case.contains("local-tree") {
            Some(original_tree.as_str())
        } else {
            None
        };
        let ir = migration_ir(
            &setup,
            case.ends_with("wrong-source-arguments"),
            hook,
            source_tree,
        );
        let ir_bytes = serde_json::to_vec(&ir).unwrap();
        fs::write(directory.path().join("migration-ir"), &ir_bytes).unwrap();
        setup.migration_ir = Some(ir_bytes);
        let path = directory.path().join("store");
        let mut store = Store::create(&path).unwrap();
        let mut service = setup.service();
        let frame = FrameKey::new(if hook {
            "fk1:trigger/$hook/notify/open"
        } else {
            "fk1:open"
        })
        .unwrap();
        let gate = FrameKey::new("fk1:gate").unwrap();
        let open = Publication {
            target: Target::Open {
                issue: 19,
                gate_frame: &gate,
                local_tree_ref: source_tree.map(|_| original_tree.as_str()),
            },
            ..setup.open(&frame, &gate)
        };
        let (prepared, signed) =
            approve_publication(&setup, &mut store, &open, &mut service, false, 100);
        if case == "unresolved" {
            drop(store);
            kill_after_commit(directory.path(), &prepared, &signed, false);
            store = Store::open(&path).unwrap();
        } else {
            let publisher = FixturePublisher {
                pin: &setup.pin(),
                login: BOT,
                public_key: &pubkey(&setup.fixture.admin),
                sign: &|bytes| Ok(proof(ADMIN, &setup.fixture.admin, bytes).signature),
                dispatched_at_ms: NOW,
            };
            assert_eq!(
                publish_fixed(
                    &open,
                    &mut store,
                    Approval {
                        key: &prepared.key().unwrap(),
                        choice: "open_pr",
                        signed: &signed
                    },
                    &setup.admission(),
                    Some(&publisher),
                    &mut GitHub::new(REPO, &mut service)
                )
                .unwrap(),
                Receipt::Open { number: 42 }
            );
        }
        let original_pr = if source_tree.is_some() {
            let pr = service.pr();
            setup.verify(pr["body"].as_str().unwrap()).unwrap();
            Some(pr)
        } else {
            None
        };
        let key = prepared.key().unwrap();
        let run = key.run_id;
        let decision = |choice: &str, nonce: &str| {
            serde_json::to_vec(&json!({"schema":"afl/structural-checkpoint@7",
                "control":{"transition":"bind","value":{"choice":choice,"$nonce":nonce}}}))
            .unwrap()
        };
        store
            .record_checkpoint(&run, &key.frame, &decision("open_pr", &key.nonce))
            .unwrap();
        if hook {
            store
                .record_checkpoint(
                    &run,
                    &FrameKey::new("fk1:trigger").unwrap(),
                    &decision("ok", "trigger"),
                )
                .unwrap();
        }
        let pin = setup.pin().digest().unwrap();
        let saved = store.list_run_effects(&run).unwrap();
        assert_eq!(saved.len(), 1);
        let dispatch = FrameKey::new(format!(
            "fk1:git-publication/{}",
            saved[0].request.key.effect_id,
        ))
        .unwrap();
        let proof = store.checkpoint(&run, &dispatch).unwrap().unwrap();
        let checkpoint = json!({
            "schema":"afl/structural-checkpoint@7",
            "control":{"transition":"bind","value":(Receipt::Open { number: 42 }).call_result(REPO)}
        });
        if matches!(
            case,
            "saved-frame" | "wrong-effect-identity" | "local-tree-saved-frame"
        ) {
            store
                .record_checkpoint(
                    &run,
                    &frame,
                    &format!(
                        r#"{{"schema":"afl/structural-checkpoint@7","control":{}}}"#,
                        checkpoint["control"]
                    )
                    .into_bytes(),
                )
                .unwrap();
        } else if case == "bad-frame" {
            store.record_checkpoint(&run, &frame, b"{}").unwrap();
        }
        drop(store);
        if matches!(
            case,
            "missing-dispatch" | "wrong-effect-identity" | "bad-receipt"
        ) {
            let conn = rusqlite::Connection::open(&path).unwrap();
            if matches!(case, "missing-dispatch" | "wrong-effect-identity") {
                conn.execute(
                    "DELETE FROM checkpoints WHERE frame_key = ?1",
                    [dispatch.as_str()],
                )
                .unwrap();
                if case == "wrong-effect-identity" {
                    conn.execute("UPDATE effects SET idem = 'wrong-identity'", [])
                        .unwrap();
                }
            } else {
                conn.execute(
                    "UPDATE effects SET result = ?1",
                    [br#"{"number":0,"operation":"open"}"#.as_slice()],
                )
                .unwrap();
            }
        }

        let mut store = Store::open(&path).unwrap();
        let saved = store.list_run_effects(&run).unwrap();
        let from_step = afl_engine::migration::infer_restart_step(&store, &run, &ir, &ir).unwrap();
        assert_eq!(from_step, "$outputs");
        let pin_bytes = serde_json::to_vec(&setup.pin()).unwrap();
        let run_context = approval::recorded_run(&store, &run).unwrap();
        let empty = json!({});
        let execution = serde_json::from_value(json!({
            "origin": {"boot_id":"fixture","boot_ms":0,"utc_lower_ms":NOW,"utc_upper_ms":NOW},
            "max_slew_ppm":100500,"run_ceiling":{"cost_microusd":0,"tokens":0},
            "operations":{OPEN:{"adapter_digest":digest('b'),"authority_instance_id":"fixture-publication",
                "kind":"remote_mutation","ceiling":{"cost_microusd":0,"tokens":0}}},"providers":{}
        }))
        .unwrap();
        let input = VerificationInput {
            source_run_id: &run,
            old_pin_digest: &pin,
            new_pin_digest: &pin,
            old_ir: &ir,
            old_pin_bytes: &pin_bytes,
            source_execution: Some(afl_engine::reducer::SourceExecution {
                binding: afl_engine::reducer::execution::AdmittedExecution {
                    run: &run_context,
                    inputs: &empty,
                    policy: &empty,
                    env: &empty,
                    execution: &execution,
                },
                owners: setup.trust.owners(),
                inputs_bytes: None,
            }),
            new_ir: &ir,
            new_pin_bytes: &pin_bytes,
            from_step: &from_step,
            active_fence: None,
        };
        let request = CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: run.clone(),
            target_run_id: "target".into(),
            old_pin_digest: pin.clone(),
            new_pin_digest: pin.clone(),
            from_step: from_step.clone(),
            fence_owner_id: "original".into(),
        };
        let admission = || {
            let (header, nonce, proof) = approval::prepare_migrated_local_actor(
                RunContext {
                    run_id: "target".into(),
                    ..run_context.clone()
                },
                &setup.trust,
                setup.admission().revoked,
                NOW,
            )
            .unwrap();
            afl_engine::migration::TargetRunAdmission {
                run_id: "target".into(),
                header,
                challenge: Some((nonce, proof)),
                authority: Some(setup.admission()),
            }
        };
        let mut result = execute_cutover(&mut store, &request, &input, admission(), NOW);
        if case == "unresolved" {
            assert!(matches!(
                result,
                Err(MigrationError::UnreconciledEffects(_))
            ));
            assert!(store.run("target").unwrap().is_none());
            let record = store.active_migration_for_source(&run).unwrap().unwrap();
            assert_eq!(record.state, CutoverState::Reconciling);
            let effect = &saved[0];
            assert!(
                afl_engine::migration::reconcile_effect(
                    &mut store,
                    "migration",
                    "original",
                    record.fence_epoch,
                    &effect.request,
                    &EffectState::Completed(br#"{"number":42,"operation":"open"}"#.to_vec()),
                )
                .is_err()
            );
            assert!(store.checkpoint(&run, &frame).unwrap().is_none());
            let visible = service.pr_path();
            let hidden = directory.path().join("unobserved-pr");
            let branch = service.pr()["head"]["ref"].as_str().unwrap().to_owned();
            let host = RecoveryHost {
                trust: &setup.trust,
                service: Mutex::new(setup.service()),
                lookups: AtomicUsize::new(0),
                head_filter: format!("head=PakhomovAlexander%3A{}", branch.replace('/', "%2F")),
                cancellation: Default::default(),
            };
            fs::rename(&visible, &hidden).unwrap();
            for restart in 1..=4 {
                if restart == 3 {
                    fs::rename(&hidden, &visible).unwrap();
                }
                drop(store);
                store = Store::open(&path).unwrap();
                let RecoveryAction::ResumeReconciling(record) =
                    recover_migration(&mut store, "migration", "reopened", NOW + restart).unwrap()
                else {
                    panic!("expected migration fence");
                };
                assert_eq!(record.fence_epoch, restart as u64 + 1);
                afl_engine::reducer::reconcile_cutover_effects(
                    &ir,
                    &mut store,
                    &record,
                    input.source_execution.as_ref().unwrap(),
                    &pin_bytes,
                    &host,
                )
                .unwrap();
                let effects = store.list_run_effects(&run).unwrap();
                assert_eq!(effects.len(), 1);
                assert_eq!(effects[0].request, saved[0].request);
                assert_eq!(effects[0].cost_microusd, saved[0].cost_microusd);
                assert!(store.checkpoint(&run, &frame).unwrap().is_none());
                assert!(store.run("target").unwrap().is_none());
                if restart < 3 {
                    assert_eq!(effects, saved);
                } else {
                    assert_eq!(
                        effects[0].state,
                        EffectState::Completed(br#"{"number":42,"operation":"open"}"#.to_vec())
                    );
                }
                if restart == 4 {
                    result = afl_engine::migration::commit_cutover(
                        &mut store,
                        &record.migration_id,
                        &record.fence_owner_id,
                        record.fence_epoch,
                        &input,
                        admission(),
                        NOW,
                    );
                }
            }
            assert_eq!(host.lookups.load(Ordering::Relaxed), 3);
        }
        if !matches!(
            case,
            "missing-frame"
                | "saved-frame"
                | "hook"
                | "unresolved"
                | "local-tree-missing-frame"
                | "local-tree-saved-frame"
        ) {
            assert!(
                matches!(result, Err(MigrationError::InvalidEffectReplay(_))),
                "{case}: {result:?}"
            );
            if case.ends_with("wrong-source-arguments") || case.ends_with("altered") {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("publication arguments differ")
                );
            }
            assert!(store.run("target").unwrap().is_none());
            assert!(store.list_checkpoints("target").unwrap().is_empty());
            assert_eq!(store.list_run_effects(&run).unwrap(), saved);
            if let Some(pr) = original_pr {
                assert!(store.checkpoint(&run, &dispatch).unwrap().as_ref() == Some(&proof));
                assert_eq!(service.pr(), pr);
            }
            assert!(matches!(
                store.run_fence_status(&run).unwrap(),
                RunFenceStatus::CutoverActive {
                    state: CutoverState::Reconciling,
                    ..
                }
            ));
            continue;
        }
        let committed = result.unwrap();
        assert_eq!(committed.record.state, CutoverState::Committed);
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(
            recover_migration(&mut store, "migration", "reopened", NOW).unwrap(),
            RecoveryAction::AlreadyCommitted(committed.record.clone())
        );
        let report = verify_committed_migration(
            &store,
            &VerificationInput {
                active_fence: Some(afl_engine::migration::ExpectedFence {
                    migration_id: "migration",
                    fence_owner_id: &committed.record.fence_owner_id,
                    fence_epoch: committed.record.fence_epoch,
                }),
                ..input
            },
        )
        .unwrap();
        assert_eq!(report, committed.verification);
        assert!(matches!(
            store.run_fence_status(&run).unwrap(),
            RunFenceStatus::Migrated { .. }
        ));
        let target_frame = store.checkpoint("target", &frame).unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&target_frame).unwrap(),
            checkpoint
        );
        assert_eq!(store.checkpoint(&run, &frame).unwrap(), Some(target_frame));
        assert_eq!(store.checkpoint(&run, &dispatch).unwrap(), Some(proof));
        assert!(store.checkpoint("target", &dispatch).unwrap().is_none());
        assert!(store.list_run_effects("target").unwrap().is_empty());
        if case != "unresolved" {
            assert_eq!(store.list_run_effects(&run).unwrap(), saved);
        }
        assert_eq!(store.migrations_for_source(&run).unwrap().len(), 1);
        assert_eq!(service.pr()["number"], 42);
        if let Some(pr) = original_pr {
            assert_eq!(service.pr(), pr);
        }
    }
}
