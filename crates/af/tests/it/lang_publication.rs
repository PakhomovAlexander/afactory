use crate::common::{af, err};
use afl_engine::{
    approval::{
        self, Admission, Consumer, DecisionSpec, KeyQuorum, Proof, Quorum, RunContext,
        SignedDecision, TrustAnchor, VerifiedTrust,
    },
    publication::{
        Check, Error, GateEvidence, Pin, Publication, PullRequest, Remote, RunReport, Subject,
        Target, Verification, inspect_diff,
    },
    storage::{FrameKey, Store},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::Path,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

const REPO: &str = "fixture/afl";
const OWNER: &str = "principal:owner@example.test";
const REQUESTER: &str = "principal:requester@example.test";
const EDITOR: &str = "principal:editor@example.test";
const MERGE_MAINTAINER: &str = "principal:merge-maintainer@example.test";
const SOURCE: &[u8] = b"fixture source";
const IR: &[u8] = b"fixture IR";

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", crate::common::sha256_hex(bytes))
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", err(&output));
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn public(key: &SigningKey) -> String {
    format!(
        "ed25519:{}",
        af_contracts::hex::encode(key.verifying_key().as_bytes())
    )
}

fn proof(signer: &str, key: &SigningKey, bytes: &[u8]) -> Proof {
    Proof {
        signer: signer.into(),
        signature: format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(key.sign(bytes).to_bytes())
        ),
    }
}

fn trust(owner: &SigningKey, requester: &SigningKey) -> (String, TrustAnchor) {
    let root = SigningKey::from_bytes(&[3; 32]);
    let admin = SigningKey::from_bytes(&[4; 32]);
    let editor = SigningKey::from_bytes(&[5; 32]);
    let merge_maintainer = SigningKey::from_bytes(&[6; 32]);
    let body = format!(
        r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."{OWNER}"]
pubkey = "{}"
[principals."{REQUESTER}"]
pubkey = "{}"
[principals."{EDITOR}"]
pubkey = "{}"
[principals."{MERGE_MAINTAINER}"]
pubkey = "{}"

[identity_directory]
"github:requester" = "{REQUESTER}"
"github:editor" = "{EDITOR}"
"github:publisher" = "{EDITOR}"

[owners]
maintainers = ["{OWNER}", "{MERGE_MAINTAINER}"]

[workflows.fixture]
repositories = ["{REPO}"]
allowed_ops = ["@af/git@1.open_pr@1", "@af/git@1.merge@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[packages."@af/git@1"]
allowed_ops = ["open_pr", "merge"]
allowed_effect_classes = ["reconcilable_mutation"]
"#,
        public(owner),
        public(requester),
        public(&editor),
        public(&merge_maintainer)
    );
    let bytes = VerifiedTrust::signing_bytes(&body).unwrap();
    let quorum = |name: &str, key: &SigningKey| KeyQuorum {
        threshold: 1,
        keys: BTreeMap::from([(name.into(), public(key))]),
    };
    (
        format!(
            "root_signatures = [{{ signer = \"root\", signature = \"{}\" }}]\n\
             policy_admin_signatures = [{{ signer = \"admin\", signature = \"{}\" }}]\n{body}",
            proof("root", &root, &bytes).signature,
            proof("admin", &admin, &bytes).signature,
        ),
        TrustAnchor {
            minimum_serial: 1,
            roots: quorum("root", &root),
            policy_admins: quorum("admin", &admin),
        },
    )
}

// The preparation host independently observes these fixture actors. The public
// command must fetch them again and bind the exact same signer exclusions.
struct PrepareHost<'a> {
    subject: &'a Subject,
    pr: Option<PullRequest>,
}

impl Remote for PrepareHost<'_> {
    fn base(&mut self, _: &Subject) -> Result<String, Error> {
        Ok(self.subject.base_sha.clone())
    }

    fn issue_actors(&mut self, repo: &str, number: i64) -> Result<BTreeSet<String>, Error> {
        assert_eq!((repo, number), (REPO, 19));
        Ok(BTreeSet::from(["requester".into(), "editor".into()]))
    }

    fn pull_request(&mut self, repo: &str, number: i64) -> Result<PullRequest, Error> {
        assert_eq!((repo, number), (REPO, 42));
        Ok(self.pr.clone().unwrap())
    }

    fn check_merge(&mut self, _: &PullRequest) -> Result<(), Error> {
        Ok(())
    }

    fn find_open(
        &mut self,
        _: &afl_engine::publication::OpenMutation,
    ) -> Result<Option<PullRequest>, Error> {
        unreachable!()
    }

    fn open(
        &mut self,
        _: &afl_engine::publication::OpenMutation,
        _: &dyn Fn() -> Result<(), Error>,
    ) -> Result<(), Error> {
        unreachable!()
    }
}

fn write_json(path: &Path, value: &impl Serialize) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

fn decision(run: &RunContext, frame: &FrameKey, now: i64, choice: &str) -> DecisionSpec {
    DecisionSpec {
        run_id: run.run_id.clone(),
        frame: FrameKey::new(format!("fk1:approve-{choice}")).unwrap(),
        step_id: format!("approve_{choice}"),
        expires_at_ms: now + 300_000,
        choices: BTreeSet::from([choice.into(), "discard".into()]),
        authorized_choices: BTreeSet::from([choice.into()]),
        quorum: Quorum {
            group: "maintainers".into(),
            k: 1,
        },
        require_groups: BTreeSet::new(),
        all_of_groups: BTreeSet::new(),
        exclude_principals: BTreeSet::new(),
        prompt_digest: digest(b"exact approval"),
        consumer: Consumer {
            frame: frame.clone(),
            op_id: String::new(),
            args: BTreeMap::new(),
            git: None,
            memory_snapshots: Vec::new(),
        },
    }
}

fn fixture_path(root: &Path) -> std::ffi::OsString {
    let path = env::var_os("PATH").unwrap();
    let real_git = env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|file| file.is_absolute() && file.is_file())
        .unwrap();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("real-git"), real_git.to_str().unwrap()).unwrap();
    for (name, body) in [
        (
            "git",
            include_bytes!("../fixtures/afl-publication/git").as_slice(),
        ),
        (
            "gh",
            include_bytes!("../fixtures/afl-publication/gh").as_slice(),
        ),
    ] {
        let file = bin.join(name);
        fs::write(&file, body).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
    }
    env::join_paths(std::iter::once(bin).chain(env::split_paths(&path))).unwrap()
}

#[test]
fn signed_open_pr_recovers_through_the_public_host() {
    exercise_open(false);
}

#[test]
fn signed_open_pr_refuses_an_existing_head_with_the_same_oid() {
    exercise_open(true);
}

fn exercise_open(occupied_head: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = fixture_path(root);
    git(root, &["init", "-q", "-b", "main", "candidate"]);
    git(root, &["init", "-q", "--bare", "remote"]);
    let repo = root.join("candidate");
    git(&repo, &["config", "user.name", "Fixture"]);
    git(&repo, &["config", "user.email", "fixture@example.test"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "base"]);
    git(&repo, &["push", "-q", "../remote", "main"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("candidate.txt"), "fixture candidate\n").unwrap();
    git(&repo, &["add", "candidate.txt"]);
    git(&repo, &["commit", "-qm", "candidate"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let subject = Subject {
        repository: REPO.into(),
        base_branch: "main".into(),
        base_sha: base,
        head_sha: head,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .try_into()
        .unwrap();
    let owner = SigningKey::from_bytes(&[1; 32]);
    let requester = SigningKey::from_bytes(&[2; 32]);
    let (trust_bytes, anchor) = trust(&owner, &requester);
    let trust = VerifiedTrust::verify(&trust_bytes, &anchor, now).unwrap();
    let revoked = BTreeSet::new();
    let admission = Admission {
        trust: &trust,
        revoked: &revoked,
        now_ms: now,
    };
    let pin = Pin {
        source_digest: digest(SOURCE),
        ir_digest: digest(IR),
        env_digest: digest(b"env"),
        lock_digest: digest(b"lock"),
        trust_digest: trust.digest().into(),
        trust_serial: trust.serial(),
    };
    let run = RunContext {
        run_id: "run_fixture".into(),
        workflow: "fixture".into(),
        repository: REPO.into(),
        pin_digest: pin.digest().unwrap(),
        trust_digest: trust.digest().into(),
        trust_serial: trust.serial(),
        inputs_digest: digest(b"input"),
        on_behalf_of: REQUESTER.into(),
        started_by: REQUESTER.into(),
    };
    let database = root.join("store.sqlite");
    let mut store = Store::create(&database).unwrap();
    let challenge =
        approval::issue_auth_challenge(&mut store, run.clone(), &trust, &revoked, now).unwrap();
    approval::admit_requester(
        &mut store,
        &run,
        challenge.nonce(),
        &proof(REQUESTER, &requester, &challenge.signing_bytes().unwrap()),
        &trust,
        &revoked,
        now,
    )
    .unwrap();
    let frame = FrameKey::new("fk1:open").unwrap();
    let gate = FrameKey::new("fk1:gate").unwrap();
    let git_evidence = inspect_diff(&repo, &subject).unwrap().0;
    GateEvidence {
        schema: "afl/publication-gate@1".into(),
        commit_sha: subject.head_sha.clone(),
        diff_digest: git_evidence.diff_digest,
        checks: BTreeMap::from([(
            "gate".into(),
            Check {
                passed: true,
                receipt_digest: digest(b"check"),
            },
        )]),
        review_digest: digest(b"reviews"),
        evaluation_digest: digest(b"evaluation"),
    }
    .record(&mut store, &run.run_id, &gate)
    .unwrap();
    let prepared = Publication {
        repo: &repo,
        subject: &subject,
        frame: &frame,
        target: Target::Open {
            issue: 19,
            gate_frame: &gate,
            local_tree_ref: None,
        },
    }
    .prepare(
        &mut store,
        decision(&run, &frame, now, "open_pr"),
        &admission,
        &mut PrepareHost {
            subject: &subject,
            pr: None,
        },
    )
    .unwrap();
    drop(store);
    let bytes = prepared.signing_bytes("open_pr").unwrap();
    let signed = SignedDecision {
        schema: "afl/signed-decision@3".into(),
        signatures: vec![proof(OWNER, &owner, &bytes)],
        canonical_preimage_jcs: String::from_utf8(bytes).unwrap(),
    };
    write_json(&root.join("pin.json"), &pin);
    write_json(&root.join("anchor.json"), &anchor);
    write_json(&root.join("revoked.json"), &revoked);
    write_json(&root.join("prepared.json"), &prepared);
    write_json(&root.join("signed.json"), &signed);
    fs::write(root.join("trust.toml"), trust_bytes).unwrap();
    fs::write(root.join("workflow.afl"), SOURCE).unwrap();
    fs::write(root.join("workflow.ir"), IR).unwrap();
    let publisher = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    let publisher_key = format!("minisign:{}", publisher.pk.to_base64());
    fs::write(root.join("publisher.pub"), &publisher_key).unwrap();
    fs::write(
        root.join("publisher.key"),
        publisher.sk.to_box(None).unwrap().into_string(),
    )
    .unwrap();

    let cli = |extra: &[&str], args: &[&str]| -> Output {
        af().current_dir(root)
            .env("PATH", &path)
            .env("GH_CONFIG_DIR", root)
            .arg("lang")
            .args(extra)
            .args([
                "--repo",
                "candidate",
                "--source",
                "workflow.afl",
                "--ir",
                "workflow.ir",
                "--pin-digest",
                &run.pin_digest,
                "--repository",
                REPO,
                "--base-branch",
                "main",
                "--base-sha",
                &subject.base_sha,
                "--head-sha",
                &subject.head_sha,
                "--trust",
                "trust.toml",
                "--trust-anchor",
                "anchor.json",
                "--revoked",
                "revoked.json",
                "--publisher-key",
                "publisher.pub",
                "--publisher-login",
                "publisher",
            ])
            .args(args)
            .output()
            .unwrap()
    };
    let open = |gate_frame: &str| {
        cli(
            &["open-pr"],
            &[
                "--pin",
                "pin.json",
                "--publisher-secret",
                "publisher.key",
                "--store",
                "store.sqlite",
                "--consumer-frame",
                "fk1:open",
                "--gate-frame",
                gate_frame,
                "--issue",
                "19",
                "--prepared",
                "prepared.json",
                "--signed",
                "signed.json",
            ],
        )
    };
    fs::write(root.join("editor"), "unknown").unwrap();
    let missing = open("fk1:missing-gate");
    assert_eq!(missing.status.code(), Some(3));
    assert!(err(&missing).contains("missing gate checkpoint"));
    assert_eq!(open("fk1:gate").status.code(), Some(3));
    fs::write(root.join("editor"), "partial").unwrap();
    let partial = open("fk1:gate");
    assert_eq!(partial.status.code(), Some(3));
    assert!(err(&partial).contains("incomplete GitHub issue edit history"));
    fs::write(root.join("editor"), "editor").unwrap();
    let mut ineligible = signed.clone();
    ineligible.signatures = vec![proof(
        REQUESTER,
        &requester,
        signed.canonical_preimage_jcs.as_bytes(),
    )];
    write_json(&root.join("signed.json"), &ineligible);
    assert_eq!(open("fk1:gate").status.code(), Some(3));
    write_json(&root.join("signed.json"), &signed);
    fs::write(root.join("publisher.pub"), public(&owner)).unwrap();
    let same_key = open("fk1:gate");
    assert_eq!(same_key.status.code(), Some(3));
    assert!(err(&same_key).contains("publisher key also signed the approval"));
    fs::write(root.join("publisher.pub"), &publisher_key).unwrap();
    assert!(!root.join("pushes").exists());
    let remote = root.join("remote");
    if occupied_head {
        fs::write(root.join("occupied-head"), []).unwrap();
        for _ in 0..2 {
            let output = open("fk1:gate");
            assert_eq!(output.status.code(), Some(3), "{}", err(&output));
            assert!(err(&output).contains("AmbiguousEffect"));
        }
        assert!(!root.join("pr.json").exists());
        assert!(!root.join("post-attempts").exists());
        let attempts = fs::read_to_string(root.join("pushes")).unwrap();
        let refs = git(
            &remote,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/af-publication/",
            ],
        );
        assert_eq!(attempts.trim_end(), refs);
        assert_eq!(git(&remote, &["rev-parse", &refs]), subject.head_sha);
        return;
    }
    git(&remote, &["update-ref", "-d", "refs/heads/main"]);
    let output = open("fk1:gate");
    assert_eq!(output.status.code(), Some(3));
    assert!(!root.join("pushes").exists());
    git(
        &remote,
        &["update-ref", "refs/heads/main", &subject.base_sha],
    );
    let unrelated = "refs/heads/unrelated";
    git(&remote, &["update-ref", unrelated, &subject.base_sha]);
    fs::write(root.join("kill-on-post"), []).unwrap();
    assert_eq!(open("fk1:gate").status.signal(), Some(9));
    let pr: Value = serde_json::from_slice(&fs::read(root.join("pr.json")).unwrap()).unwrap();
    let body = pr["body"].as_str().unwrap();
    let branch = format!("refs/heads/{}", pr["head"]["ref"].as_str().unwrap());
    let mut decoy = pr.clone();
    decoy["user"]["login"] = json!("unrelated");
    write_json(&root.join("decoy.json"), &decoy);
    let mismatched = open("fk1:gate");
    assert_eq!(mismatched.status.code(), Some(3));
    assert!(err(&mismatched).contains("AmbiguousEffect"));
    fs::remove_file(root.join("decoy.json")).unwrap();
    git(&remote, &["update-ref", &branch, &subject.base_sha]);
    let moved = open("fk1:gate");
    assert_eq!(moved.status.code(), Some(3));
    assert!(err(&moved).contains("HeadMoved"));
    git(&remote, &["update-ref", &branch, &subject.head_sha]);
    git(
        &remote,
        &["update-ref", "refs/heads/main", &subject.head_sha],
    );
    let moved = open("fk1:gate");
    assert_eq!(moved.status.code(), Some(3));
    assert!(err(&moved).contains("BaseMoved"));
    git(
        &remote,
        &["update-ref", "refs/heads/main", &subject.base_sha],
    );
    fs::remove_file(root.join("publisher.key")).unwrap();
    for _ in 0..2 {
        let output = open("fk1:gate");
        assert!(output.status.success(), "{}", err(&output));
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt, json!({"operation": "open", "number": 42}));
        let review_inputs =
            json!({"repo": REPO, "pr_number": receipt["number"], "head_sha": subject.head_sha});
        assert_eq!(review_inputs["pr_number"], pr["number"]);
        assert_eq!(review_inputs["head_sha"], pr["head"]["sha"]);
    }
    assert_eq!(
        fs::read_to_string(root.join("pushes")).unwrap().trim_end(),
        branch
    );
    assert_eq!(
        git(
            &root.join("remote"),
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/af-publication/"
            ]
        ),
        branch
    );
    assert_eq!(
        git(&root.join("remote"), &["rev-parse", &branch]),
        subject.head_sha
    );
    assert_eq!(git(&remote, &["rev-parse", unrelated]), subject.base_sha);
    assert_eq!(
        fs::read_to_string(root.join("post-attempts")).unwrap(),
        "repos/fixture/afl/pulls\n",
    );
    fs::write(root.join("pr.md"), body).unwrap();
    let verified = cli(&["run-report", "verify", "pr.md"], &["--head-ref", &branch]);
    assert!(verified.status.success(), "{}", err(&verified));

    let report = RunReport::from_body(body)
        .unwrap()
        .verify(&Verification {
            git: &repo,
            source: SOURCE,
            ir: IR,
            pin_digest: &run.pin_digest,
            subject: &subject,
            trust: &trust,
            revoked: &revoked,
            publisher_key: &publisher_key,
            publisher_login: "publisher",
            now_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
                .try_into()
                .unwrap(),
        })
        .unwrap();
    // The merge preparation checks the exact report against the remote subject and
    // requires the settled sponsor link in the public command's Store.
    let mut store = Store::open(&database).unwrap();
    let frame = FrameKey::new("fk1:merge").unwrap();
    Publication {
        repo: &repo,
        subject: &subject,
        frame: &frame,
        target: Target::Merge {
            number: 42,
            report: &report,
        },
    }
    .prepare(
        &mut store,
        decision(&run, &frame, now, "merge"),
        &admission,
        &mut PrepareHost {
            subject: &subject,
            pr: Some(PullRequest {
                number: 42,
                subject: subject.clone(),
                author_login: "publisher".into(),
                contributor_logins: BTreeSet::from(["requester".into()]),
                head_ref: branch,
                body: body.into(),
                open: true,
            }),
        },
    )
    .unwrap();
}
