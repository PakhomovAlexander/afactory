use super::*;
use afl_engine::publication::{
    Approval, Check, Error as PublicationError, GateEvidence, GitHub, GitHubIo, MergeMutation,
    OpenMutation, Pin, Publication, Publisher, PullRequest, Receipt, Remote, RunReport, Subject,
    Target, Verification, inspect_diff,
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

const SOURCE: &[u8] = b"fixture workflow source";
const IR: &[u8] = b"fixture verified IR";
const BOT: &str = "publication-bot";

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
    kill: bool,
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
        assert!(
            endpoint.ends_with("/pulls/42") || endpoint.ends_with("/pulls/43"),
            "{endpoint}"
        );
        Ok(self.pr())
    }

    fn post(&mut self, endpoint: &str, body: &Value) -> Result<Value, PublicationError> {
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

    fn issue_actors(
        &mut self,
        repo: &str,
        issue: i64,
    ) -> Result<BTreeSet<String>, PublicationError> {
        assert_eq!((repo, issue), (REPO, 19));
        Ok(BTreeSet::from(["issue-owner".into()]))
    }

    fn push_create(&mut self, subject: &Subject, full_ref: &str) -> Result<(), PublicationError> {
        git(
            &self.directory,
            &["update-ref", full_ref, &subject.head_sha, &"0".repeat(40)],
        );
        Ok(())
    }
}

impl Remote for Service {
    fn base(&mut self, subject: &Subject) -> Result<String, PublicationError> {
        GitHub::new(REPO, self).base(subject)
    }
    fn issue_actors(
        &mut self,
        repository: &str,
        issue: i64,
    ) -> Result<BTreeSet<String>, PublicationError> {
        GitHubIo::issue_actors(self, repository, issue)
    }
    fn pull_request(
        &mut self,
        repository: &str,
        number: i64,
    ) -> Result<PullRequest, PublicationError> {
        GitHub::new(REPO, self).pull_request(repository, number)
    }
    fn find_open(
        &mut self,
        target: &OpenMutation,
    ) -> Result<Option<PullRequest>, PublicationError> {
        GitHub::new(REPO, self).find_open(target)
    }
    fn open(&mut self, target: &OpenMutation) -> Result<(), PublicationError> {
        GitHub::new(REPO, self).open(target)
    }
    fn check_merge(&mut self, _pr: &PullRequest) -> Result<(), PublicationError> {
        if self.checks {
            Ok(())
        } else {
            Err(PublicationError::RequiredChecksUnmet)
        }
    }
    fn merge_cas(&mut self, mutation: &MergeMutation) -> Result<(), PublicationError> {
        self.check_merge(&mutation.pr)?;
        let subject = &mutation.pr.subject;
        if self.move_base {
            let middle = git(
                &self.directory,
                &["rev-parse", &format!("{}^", subject.head_sha)],
            );
            git(
                &self.directory,
                &["update-ref", "refs/heads/main", &middle, &subject.base_sha],
            );
        }
        let mut child = Command::new("git")
            .current_dir(&self.directory)
            .args([
                "update-ref",
                "--create-reflog",
                "-m",
                &mutation.idempotency_key,
                "--stdin",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        write!(
            child.stdin.take().unwrap(),
            "start\nverify {} {}\nupdate refs/heads/main {} {}\nprepare\ncommit\n",
            mutation.pr.head_ref,
            subject.head_sha,
            subject.head_sha,
            subject.base_sha,
        )
        .unwrap();
        if !child.wait().unwrap().success() {
            return if self.base(subject)? == subject.base_sha {
                Err(PublicationError::HeadMoved)
            } else {
                Err(PublicationError::BaseMoved)
            };
        }
        self.lose_process();
        Ok(())
    }
    fn find_merge(
        &mut self,
        mutation: &MergeMutation,
    ) -> Result<Option<MergeMutation>, PublicationError> {
        let log = git(
            &self.directory,
            &["reflog", "show", "--format=%H %gs", "refs/heads/main"],
        );
        let expected = format!(
            "{} {}",
            mutation.pr.subject.head_sha, mutation.idempotency_key
        );
        Ok(log
            .lines()
            .any(|entry| entry == expected)
            .then(|| mutation.clone()))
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
            kill: false,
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

fn approve_publication(
    setup: &Setup,
    store: &mut Store,
    publication: &Publication<'_>,
    service: &mut Service,
    merge: bool,
) -> (PreparedDecision, SignedDecision) {
    let mut run = run(&setup.trust, true);
    if merge {
        run.run_id = "run_merge".into();
    }
    run.pin_digest = setup.pin().digest().unwrap();
    let admission = setup.admission();
    start(store, &setup.fixture, &run, &admission);
    let choice = if merge { "merge" } else { "open_pr" };
    let mut spec = spec(&run, &["first", "second"]);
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
    let prepared = publication
        .prepare(store, spec, &admission, service)
        .unwrap();
    let signed = signed(&prepared, choice, |bytes| {
        vec![proof(OWNER, &setup.fixture.owner, bytes)]
    });
    (prepared, signed)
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
    let publisher = Publisher {
        pin: &setup.pin(),
        login: BOT,
        public_key: &pubkey(&setup.fixture.admin),
        sign: &|bytes| Ok(proof(ADMIN, &setup.fixture.admin, bytes).signature),
    };
    setup.open(&frame, &gate).publish(
        store,
        Approval {
            key: &prepared.key().unwrap(),
            choice: "open_pr",
            signed,
        },
        &setup.admission(),
        Some(&publisher),
        service,
    )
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
        publication
            .publish(
                &mut store,
                Approval {
                    key: &prepared.key().unwrap(),
                    choice: "merge",
                    signed: &signed,
                },
                &setup.admission(),
                None,
                &mut service,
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
    let directory = tempdir().unwrap();
    let setup = setup(directory.path());
    let path = directory.path().join("store");
    let mut store = Store::create(&path).unwrap();
    let mut service = setup.service();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let publication = setup.open(&frame, &gate);
    let (prepared, signed) =
        approve_publication(&setup, &mut store, &publication, &mut service, false);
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
        approve_publication(&setup, &mut store, &publication, &mut service, true);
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
        wrong.publish(
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut service
        ),
        Err(PublicationError::WrongPullRequest)
    ));
    let mut moved = pr.clone();
    moved["head"]["sha"] = json!(git(directory.path(), &["rev-parse", "candidate^"]));
    fs::write(service.pr_path(), serde_json::to_vec(&moved).unwrap()).unwrap();
    assert!(matches!(
        publication.publish(
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut service
        ),
        Err(PublicationError::HeadMoved)
    ));
    fs::write(service.pr_path(), serde_json::to_vec(&pr).unwrap()).unwrap();
    assert!(matches!(
        publication.publish(
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut GitHub::new(REPO, &mut service)
        ),
        Err(PublicationError::UnsupportedAtomicBaseCas)
    ));
    service.checks = false;
    assert!(matches!(
        publication.publish(
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut service
        ),
        Err(PublicationError::RequiredChecksUnmet)
    ));
    service.checks = true;
    drop(store);
    kill_after_commit(directory.path(), &prepared, &signed, true);
    assert_eq!(
        git(directory.path(), &["rev-parse", "main"]),
        setup.subject.head_sha
    );
    let mut store = Store::open(&path).unwrap();
    for _ in 0..2 {
        assert_eq!(
            publication
                .publish(
                    &mut store,
                    approval(),
                    &setup.admission(),
                    None,
                    &mut service
                )
                .unwrap(),
            Receipt::Merge {
                commit_sha: setup.subject.head_sha.clone()
            }
        );
    }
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
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas");
    let read =
        |name| -> Value { serde_json::from_slice(&fs::read(root.join(name)).unwrap()).unwrap() };
    let names = [
        "afl-decision-v3.json",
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
    value["payload"]["unexpected"] = json!(true);
    assert!(!validator.is_valid(&value));
    assert!(serde_json::from_value::<RunReport>(value).is_err());
}

#[test]
fn publication_cas_rejects_an_ancestor_base_move() {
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
        approve_publication(&setup, &mut store, &publication, &mut service, true);
    service.move_base = true;
    let key = prepared.key().unwrap();
    let approval = || Approval {
        key: &key,
        choice: "merge",
        signed: &signed,
    };
    assert!(matches!(
        publication.publish(
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut service
        ),
        Err(PublicationError::BaseMoved)
    ));
    let moved = git(directory.path(), &["rev-parse", "candidate^"]);
    assert_eq!(git(directory.path(), &["rev-parse", "main"]), moved);
    service.move_base = false;
    assert!(matches!(
        publication.publish(
            &mut store,
            approval(),
            &setup.admission(),
            None,
            &mut service
        ),
        Err(PublicationError::AmbiguousEffect)
    ));
    assert_eq!(git(directory.path(), &["rev-parse", "main"]), moved);
}
