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
    rc::Rc,
    time::{Duration, Instant},
};

mod reducer_clock;

const SOURCE: &[u8] = b"fixture workflow source";
const IR: &[u8] = b"fixture verified IR";
const BOT: &str = "publication-bot";
const MERGE_BOT: &str = "merge-bot";

fn hash(bytes: &[u8]) -> String {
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
    advance_on_base: Option<(Rc<Cell<i64>>, i64)>,
    on_ref_read: Option<Box<dyn FnMut()>>,
    on_merge_compare: Option<Box<dyn FnMut()>>,
    advance_after_push: Option<(Rc<Cell<i64>>, i64)>,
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
                elapsed.set(elapsed.get() + increment);
            }
            if let Some(hook) = &mut self.on_ref_read {
                hook();
            }
            let reference = format!("refs/heads/{}", branch.replace("%2F", "/"));
            let sha = git(&self.directory, &["rev-parse", &reference]);
            return Ok(json!({"ref": reference, "object": {"type":"commit", "sha": sha}}));
        }
        if endpoint.contains("/pulls?") {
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
            elapsed.set(elapsed.get() + increment);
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
            ir_digest: hash(IR),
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
            ir: IR,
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
    let elapsed = Rc::new(Cell::new(30_000_i64));
    let unavailable = Cell::new(false);
    let sample = || {
        if unavailable.get() {
            return Err(PublicationError::Deadline);
        }
        let elapsed = elapsed.get();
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
    elapsed.set(31_000);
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
        elapsed.set(31_001);
    }
    service.advance_on_base = Some((elapsed.clone(), 2));
    let dispatch_time = NOW + elapsed.get() + 2;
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
    let elapsed = Rc::new(Cell::new(0_i64));
    if after_push {
        service.advance_after_push = Some((Rc::clone(&elapsed), 950));
    } else {
        service.advance_on_base = Some((Rc::clone(&elapsed), 950));
    }
    let sample = || {
        let elapsed = elapsed.get();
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
    assert!(matches!(
        publish(&mut store, &mut service),
        Err(PublicationError::Approval(Error::Expired)),
    ));
    assert_eq!(elapsed.get(), 950);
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
    let elapsed = Rc::new(Cell::new(0));
    service.advance_on_base = Some((elapsed.clone(), 1));
    let sample = || {
        let elapsed = elapsed.get();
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
    assert_eq!(elapsed.get(), 1);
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
    BeforePushDelay,
    BeforePrDelay,
}

#[test]
fn publication_refuses_rollback_and_stale_open_dispatch() {
    use OpenInterruption::*;

    for interruption in [
        PreflightRollback,
        SigningDelay,
        BeforePushDelay,
        BeforePrDelay,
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
            60_000,
        );
        let key = prepared.key().unwrap();
        let observed = Rc::new(Cell::new(NOW + 10));
        let bound = Rc::new(Cell::new(NOW + 20));
        let refs = Rc::new(Cell::new(0));
        service.on_ref_read = Some(Box::new({
            let (observed, bound, refs) = (observed.clone(), bound.clone(), refs.clone());
            move || {
                let count = refs.get() + 1;
                refs.set(count);
                match (interruption, count) {
                    (PreflightRollback, 1) => {
                        observed.set(NOW + 5);
                        bound.set(NOW + 21);
                    }
                    (BeforePushDelay, 2) | (BeforePrDelay, 4) => {
                        observed.set(NOW + 6_010);
                        bound.set(NOW + 6_020);
                    }
                    _ => {}
                }
            }
        }));
        let sample = || {
            Ok(LiveAdmission {
                trust: &setup.trust,
                revoked: BTreeSet::new(),
                now_ms: bound.get(),
                observed_utc_ms: observed.get(),
            })
        };
        let sign_attempts = Cell::new(0);
        let publisher = Publisher {
            pin: &setup.pin(),
            login: BOT,
            public_key: &pubkey(&setup.fixture.admin),
            sign: &|bytes| {
                sign_attempts.set(sign_attempts.get() + 1);
                if matches!(interruption, SigningDelay) {
                    observed.set(NOW + 6_010);
                    bound.set(NOW + 6_020);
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

        assert!(
            matches!(
                publish(&mut store, &mut service),
                Err(PublicationError::Deadline)
            ),
            "{interruption:?}"
        );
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
            usize::from(matches!(interruption, BeforePrDelay)),
        );
        let status = approval::inspect(&store, &key).unwrap().1;
        if matches!(interruption, BeforePushDelay | BeforePrDelay) {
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
        let comparisons = Rc::new(Cell::new(0));
        service.on_merge_compare = Some(Box::new({
            let comparisons = comparisons.clone();
            move || comparisons.set(comparisons.get() + 1)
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
        let interrupted = || comparisons.get() >= compare_to_interrupt;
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
        Err(PublicationError::Approval(Error::Expired))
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
        Err(PublicationError::WrongPullRequest)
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
        Err(PublicationError::HeadMoved)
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
        Err(PublicationError::RequiredChecksUnmet)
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
