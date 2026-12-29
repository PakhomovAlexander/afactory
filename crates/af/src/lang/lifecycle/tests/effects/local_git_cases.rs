use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::lang::lifecycle::local_git::{APPLY, CHECK, CHECKOUT, RELEASE, SEAL};
use afl_engine::{
    migration::{abort_cutover, reconcile_effect},
    publication::{GateEvidence, Pin, Subject, inspect_diff},
    storage::{CutoverState, EffectState, FrameKey, RunFenceStatus},
};

const REFERENCE: &str =
    include_str!("../../../../../../../docs/design/afl-v1/scenarios/af-dev-issue.afl");
const ENVIRONMENT: &str =
    include_str!("../../../../../../../docs/design/afl-v1/scenarios/afl.env.example.toml");
const REVIEW_WORKFLOW: &str =
    include_str!("../../../../../../../docs/design/afl-v1/scenarios/review-pipeline.afl");
const FETCH_PR: &str = "@af/git@1.fetch_pr@1";
const FROZEN_TRUST: &str =
    include_str!("../../../../../../../docs/design/afl-v1/scenarios/afl-trust.example.toml");
const GIT_EXECUTION_EFFECTS: &str = r#"["read_only", "reconcilable_mutation", "cas_mutation"]"#;
const WORKFLOW: &str = r#"afl 1
import "@af/git@1" as git
import "@std/exec@1" as exec
workflow local_git_fixture {
  inputs { repo: git.RepoSlug within policy.allowed_repos, base_branch: git.Branch, first: ArtifactRef, second: ArtifactRef }
  limits { max_wall: 6m, max_active_wall: 5m }
  step wt = call git.checkout_worktree@1(repo: in.repo, branch: in.base_branch, issue_number: 1, timeout: 30s)
  cleanup(on: always) {
    step release = call git.release_worktree@1(worktree_ref: wt.worktree_ref, timeout: 30s)
  }
  step first = call git.seal_snapshot@1(base_tree_ref: wt.tree_ref, base_sha: wt.base_sha, patch_ref: in.first, timeout: 30s)
  step pass = call exec.run@1(tree_ref: first.tree_ref, profile: "task", timeout: 30s)
  step second = call git.seal_snapshot@1(base_tree_ref: first.tree_ref, base_sha: wt.base_sha, patch_ref: in.second, timeout: 30s)
  step fail_check = call exec.run@1(tree_ref: second.tree_ref, profile: "task", timeout: 30s)
  outputs { checkout: wt, passing_tree: first, failing_tree: second, passing_check: pass, failing_check: fail_check }
}
"#;

pub(super) struct Repository {
    path: PathBuf,
    patches: PathBuf,
    base: String,
    base_tree: String,
    pass_tree: String,
    fail_tree: String,
    pass_patch: Vec<u8>,
    fail_patch: Vec<u8>,
}

impl Repository {
    pub(super) fn new(f: &Fixture) -> Self {
        let path = f.dir.path().join("original");
        let patches = f.dir.path().join("patches");
        fs::create_dir(&path).unwrap();
        fs::create_dir(&patches).unwrap();
        let mut repo = Self {
            path,
            patches,
            base: String::new(),
            base_tree: String::new(),
            pass_tree: String::new(),
            fail_tree: String::new(),
            pass_patch: vec![],
            fail_patch: vec![],
        };
        repo.git(&["init", "-q", "-b", "main", "--template="]);
        fs::write(repo.path.join("answer"), b"before\n").unwrap();
        repo.git(&["add", "answer"]);
        repo.git(&["commit", "-qm", "initial"]);
        repo.base = repo.line(&["rev-parse", "HEAD"]);
        repo.base_tree = repo.line(&["rev-parse", "HEAD^{tree}"]);
        fs::write(repo.path.join("answer"), b"pass\n").unwrap();
        repo.pass_patch = repo.git(&["diff", "--binary", "--", "answer"]);
        repo.git(&["add", "answer"]);
        repo.pass_tree = repo.line(&["write-tree"]);
        fs::write(repo.path.join("answer"), b"fail\n").unwrap();
        repo.fail_patch = repo.git(&["diff", "--binary", "--", "answer"]);
        repo.git(&["add", "answer"]);
        repo.fail_tree = repo.line(&["write-tree"]);
        repo.git(&["reset", "--hard", "HEAD"]);
        repo
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let output = Command::new("/usr/bin/git")
            .current_dir(&self.path)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "AFL test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_AUTHOR_DATE", "2001-01-01T00:00:00Z")
            .env("GIT_COMMITTER_NAME", "AFL test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        output.stdout
    }

    fn line(&self, args: &[&str]) -> String {
        String::from_utf8(self.git(args)).unwrap().trim().into()
    }

    pub(super) fn inputs(&self) -> Value {
        let patch_ref = |bytes: &[u8]| {
            let digest = digest(bytes);
            fs::write(self.patches.join(digest_name(&digest).ok().unwrap()), bytes).unwrap();
            format!("artifact:{digest}@text/x-patch:{}", bytes.len())
        };
        json!({"repo": "local/example", "base_branch": "main",
            "first": patch_ref(&self.pass_patch), "second": patch_ref(&self.fail_patch)})
    }

    pub(super) fn assert_intact(&self, f: &Fixture) {
        assert_eq!(
            self.line(&["show-ref"]),
            format!("{} refs/heads/main", self.base)
        );
        assert!(self.git(&["status", "--porcelain"]).is_empty());
        assert_eq!(fs::read(self.path.join("answer")).unwrap(), b"before\n");
        assert!(!self.path.join(".git/worktrees").exists());
        let state = f.dir.path().join("state/afl");
        assert!(fs::read_dir(state).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("afl-overlay-")
        }));
    }
}

fn configure_host(f: &Fixture, repo: Option<&Repository>, include_issue: bool) {
    f.host(false, &[]);
    let mut execution = json!({
        "clock": {"max_slew_ppm": 100, "utc_error_ms": 20},
        "run_ceiling": {"cost_microusd": 0, "tokens": 0},
    });
    if let Some(repo) = repo {
        execution["local_repositories"] = repository_mapping(repo);
    }
    if include_issue {
        let path = f.dir.path().join("issue.c");
        fs::write(
            &path,
            include_bytes!("../../../../../tests/fixtures/afl-connector.c"),
        )
        .unwrap();
        assert!(
            Command::new("cc")
                .arg(path)
                .arg("-o")
                .arg(f.dir.path().join("worker"))
                .status()
                .unwrap()
                .success()
        );
        execution["connectors"] = json!({READ: descriptor(f, READ, "read_only", &json!({
            "type": "object", "additionalProperties": false, "required":["repo", "issue_number"],
            "properties": {"repo": {"const":"local/example"}, "issue_number": {"enum":[1,2,3]}}
        }), json!({
            "type": "object", "additionalProperties": false,
            "required":["author", "editors", "title", "requirements_ref"],
            "properties":{"author":{"type":"string"}, "editors":{"type":"array"},
                "title":{"type":"string"}, "requirements_ref":{"type":"string"}}
        }), json!({"cost_microusd":0, "tokens":0}))});
    }
    let host = f.dir.path().join("host.toml");
    let config = toml::to_string(&json!({"execution":execution})).unwrap();
    fs::write(&host, fs::read_to_string(&host).unwrap() + "\n" + &config).unwrap();
}

fn repository_mapping(repo: &Repository) -> Value {
    json!({"local/example": {
        "repository": repo.path.canonicalize().unwrap(),
        "git": fs::canonicalize("/usr/bin/git").unwrap(),
        "branches": ["main"],
        "changed_paths": ["answer"],
        "patch_directory": repo.patches.canonicalize().unwrap(),
        "profiles": {"task": {
            "program": fs::canonicalize("/bin/sh").unwrap(),
            "arguments": ["-c", "IFS= read -r line < answer && [ \"$line\" = pass ]"],
        }},
    }})
}

pub(super) fn add_repository_mapping(f: &Fixture, repo: &Repository) {
    let host = fs::read_to_string(f.dir.path().join("host.toml")).unwrap();
    let mut host: Value = toml::from_str(&host).unwrap();
    host["execution"]["local_repositories"] = repository_mapping(repo);
    f.write("host.toml", &toml::to_string(&host).unwrap());
}

fn sign_local_trust(f: &Fixture, git_effects: &str) {
    let trust = format!(
        r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."{STARTER}"]
pubkey = "{}"
[principals."{APPROVER}"]
pubkey = "{}"
[principals."principal:maintainer"]
pubkey = "{}"
[principals."principal:security"]
pubkey = "{}"
[principals."principal:ci"]
pubkey = "{}"
[owners]
reviewers = ["{APPROVER}"]
maintainers = ["{APPROVER}", "principal:maintainer"]
sec_lead = ["principal:security"]
ci_owners = ["principal:ci"]

[packages."@af/git@1"]
allowed_ops = ["checkout_worktree", "seal_snapshot", "release_worktree", "open_pr"]
allowed_effect_classes = {git_effects}
allowed_attestations = ["observation"]

[packages."@std/exec@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]

[packages."@af/github@2"]
allowed_ops = ["fetch_issue"]
allowed_effect_classes = ["read_only"]
allowed_attestations = ["observation"]

[packages."@std/agent@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]

[packages."@std/notify@1"]
allowed_ops = ["send"]
allowed_effect_classes = ["idempotent_notify"]

[packages."@af/review@1"]
allowed_ops = ["evaluate_gate", "verify_goal"]
allowed_effect_classes = ["read_only"]

[workflows.local_git_fixture]
repositories = ["local/example"]
allowed_ops = ["{CHECKOUT}", "{SEAL}", "{RELEASE}", "{CHECK}"]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[workflows.develop_af_issue_rc1]
repositories = ["local/example"]
allowed_ops = ["{READ}", "{CHECKOUT}", "{SEAL}", "{RELEASE}", "{CHECK}", "{APPLY}", "{PROVIDER}", "{LOCAL}", "@af/review@1.evaluate_gate@1", "@af/review@1.verify_goal@1", "@af/git@1.open_pr@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
        public(&f.starter),
        public(&f.approver),
        public(&SigningKey::from_bytes(&[10; 32])),
        public(&SigningKey::from_bytes(&[11; 32])),
        public(&SigningKey::from_bytes(&[12; 32])),
    );
    let mut trust: toml::Table = toml::from_str(&trust).unwrap();
    let frozen: toml::Table = toml::from_str(FROZEN_TRUST).unwrap();
    let packages = trust["packages"].as_table_mut().unwrap();
    packages.insert(
        "@af/review@1".into(),
        frozen["packages"]["@af/review@1"].clone(),
    );
    if git_effects == GIT_EXECUTION_EFFECTS {
        packages.insert("@af/git@1".into(), frozen["packages"]["@af/git@1"].clone());
    }
    f.sign_trust(&toml::to_string(&trust).unwrap());
    f.write("policy.toml", &format!("schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\ntrusted_issue_authors = [\"{APPROVER}\"]\nmax_dev_rounds = 1\n"));
}

pub(super) fn signed_start(f: &Fixture, pin: &str, code: i32) -> (String, Option<Value>) {
    let challenge = f.requester_challenge(pin);
    let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let preimage: Value = serde_json::from_str(canonical).unwrap();
    let run = preimage["run"]["run_id"].as_str().unwrap().to_owned();
    let proof = sign(&f.starter, canonical.as_bytes());
    let args = Fixture::signed_args(pin, &challenge, &proof);
    let value = if code == 99 {
        let output = f.run(&args, None);
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        None
    } else {
        Some(f.json(&args, code, None))
    };
    (run, value)
}

fn store(f: &Fixture) -> rusqlite::Connection {
    rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap()
}

fn counts(f: &Fixture, run: &str) -> (i64, i64, i64, i64) {
    store(f).query_row(
        "SELECT count(*), coalesce(sum(cost_microusd), 0), coalesce(sum(tokens), 0), count(result)
         FROM operation_attempts JOIN effects USING (run_id, authority_id, effect_id) WHERE run_id = ?1",
        [run],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap()
}

fn artifact(f: &Fixture, run: &str, kind: &str, value: &Value) -> Vec<u8> {
    let reference = afl_ir::value::ArtifactRef::parse(value.as_str().unwrap()).unwrap();
    let scope = digest(run.as_bytes());
    let path = f.dir.path().join("state/afl").join(format!(
        "local-{kind}-{}-{}",
        digest_name(&scope).ok().unwrap(),
        digest_name(reference.digest).ok().unwrap()
    ));
    let bytes = fs::read(path).unwrap();
    assert_eq!(digest(&bytes), reference.digest);
    assert_eq!(bytes.len() as u64, reference.size);
    bytes
}

fn require_confinement() -> bool {
    if can_confine() {
        return true;
    }
    assert!(std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none());
    eprintln!("AFL_LOCAL_GIT coverage=unavailable reason=confinement");
    false
}

#[test]
fn signed_checkout_and_release_observe_only_the_admitted_branch() {
    let f = Fixture::new();
    let repo = Repository::new(&f);
    configure_host(&f, Some(&repo), false);
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
    );
    let source = r#"afl 1
import "@af/git@1" as git
workflow local_git_fixture {
  inputs { repo: git.RepoSlug within policy.allowed_repos, base_branch: git.Branch }
  limits { max_wall: 5m, max_active_wall: 4m }
  step base = call git.checkout_worktree@1(repo: in.repo, branch: in.base_branch, issue_number: 1, timeout: 30s)
  cleanup(on: always) {
    step release = call git.release_worktree@1(worktree_ref: base.worktree_ref, timeout: 30s)
  }
  outputs { branch: in.base_branch, checkout: base }
}
"#;
    let pin = f.pin(source, true);
    f.write(
        "inputs.json",
        r#"{"repo":"local/example","base_branch":"main"}"#,
    );
    let (run, status) = signed_start(&f, &pin, 0);
    let status = status.unwrap();
    let output = &status["outputs"];
    let checkout = &output["checkout"];
    assert_eq!(output["branch"], "main");
    assert_eq!(checkout["base_sha"], repo.base);
    assert_eq!(checkout["empty_diff_digest"], digest(b""));
    assert!(artifact(&f, &run, "diff", &checkout["empty_diff_ref"]).is_empty());
    let tree: Value =
        serde_json::from_slice(&artifact(&f, &run, "tree", &checkout["tree_ref"])).unwrap();
    assert_eq!(tree["git_tree_sha"], repo.base_tree);
    assert_eq!(counts(&f, &run), (2, 0, 0, 2));
    assert_eq!(f.json(&["resume", &run], 0, None), status);
    repo.assert_intact(&f);
    eprintln!(
        "AFL_LOCAL_GIT git_tree={} start_exit=0 resume_exit=0 cleanup=confirmed replay=identical {status}",
        repo.base_tree,
    );

    f.write(
        "inputs.json",
        r#"{"repo":"local/example","base_branch":"other"}"#,
    );
    let (run, refused) = signed_start(&f, &pin, 1);
    let refused = refused.unwrap();
    assert_eq!(
        refused["reason"],
        "invalid local Git branch or check profile is not admitted in AFL execution"
    );
    assert_eq!(counts(&f, &run), (0, 0, 0, 0));
    repo.assert_intact(&f);
    eprintln!("AFL_LOCAL_GIT unadmitted_branch start_exit=1 {refused}");
}

#[test]
fn signed_checkout_seal_check_and_release_reconcile_on_resume() {
    if !require_confinement() {
        return;
    }
    let f = Fixture::new();
    let repo = Repository::new(&f);
    configure_host(&f, Some(&repo), false);
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
    );
    f.write("inputs.json", &repo.inputs().to_string());
    let pin = f.pin(WORKFLOW, true);
    let state = f.dir.path().join("state/afl");
    fs::write(state.join("stop-after-local-seal"), []).unwrap();

    let (run, _) = signed_start(&f, &pin, 99);
    assert_eq!(counts(&f, &run), (2, 0, 0, 1));
    // The branch and first patch are no longer available. Resume must recover the receipt
    // and use the persisted pack and diff for both the check and the revision.
    let source = repo.path.with_extension("offline");
    fs::rename(&repo.path, &source).unwrap();
    fs::remove_file(
        repo.patches
            .join(digest_name(&digest(&repo.pass_patch)).ok().unwrap()),
    )
    .unwrap();
    let completed = f.json(&["resume", &run], 0, None);
    fs::rename(&source, &repo.path).unwrap();
    let outputs = &completed["outputs"];
    let checkout = &outputs["checkout"];
    assert_eq!(checkout["base_sha"], repo.base);
    assert_eq!(checkout["empty_diff_digest"], digest(b""));
    assert!(artifact(&f, &run, "diff", &checkout["empty_diff_ref"]).is_empty());
    let base: Value =
        serde_json::from_slice(&artifact(&f, &run, "tree", &checkout["tree_ref"])).unwrap();
    assert_eq!(base["git_tree_sha"], repo.base_tree);

    for (field, expected_tree, expected_bytes) in [
        ("passing_tree", repo.pass_tree.as_str(), "+pass\n"),
        ("failing_tree", repo.fail_tree.as_str(), "+fail\n"),
    ] {
        let output = &outputs[field];
        let tree: Value =
            serde_json::from_slice(&artifact(&f, &run, "tree", &output["tree_ref"])).unwrap();
        let diff = artifact(&f, &run, "diff", &output["diff_ref"]);
        let patch = std::str::from_utf8(&diff).unwrap();
        assert!(
            patch.contains("-before\n") && patch.ends_with(expected_bytes),
            "{patch}"
        );
        assert_eq!(output["diff_digest"], digest(&diff));
        assert_eq!(output["changed_paths"], json!(["answer"]));
        assert_eq!(tree["base_tree_ref"], base["base_tree_ref"]);
        assert_eq!(tree["base_sha"], repo.base);
        assert_eq!(tree["git_tree_sha"], expected_tree);
        assert_eq!(tree["commit_sha"], output["commit_sha"]);
    }
    assert_eq!(outputs["passing_check"]["passed"], true);
    assert_eq!(outputs["failing_check"]["passed"], false);
    assert_eq!(
        outputs["passing_check"]["summary"],
        "Profile task exited with status 0"
    );
    assert_eq!(
        outputs["failing_check"]["summary"],
        "Profile task exited with status 1"
    );
    assert_ne!(
        outputs["passing_check"]["checks_digest"],
        outputs["failing_check"]["checks_digest"]
    );
    assert_eq!(counts(&f, &run), (6, 0, 0, 6));
    assert_eq!(f.json(&["resume", &run], 0, None), completed);
    assert_eq!(counts(&f, &run), (6, 0, 0, 6));
    repo.assert_intact(&f);
    eprintln!(
        "AFL_LOCAL_GIT branch=main base_tree={} passing_tree={} failing_tree={} cleanup=confirmed replay=identical settled=6 cost_microusd=0 tokens=0 provider_connections=0 {completed}",
        repo.base_tree, repo.pass_tree, repo.fail_tree,
    );
}

#[test]
fn signed_local_git_refuses_missing_mapping_and_mismatched_patch() {
    let f = Fixture::new();
    let repo = Repository::new(&f);
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
    );
    f.write("inputs.json", &repo.inputs().to_string());
    configure_host(&f, None, false);
    let pin = f.pin(WORKFLOW, true);
    let (run, failed) = signed_start(&f, &pin, 1);
    let failed = failed.unwrap();
    assert!(failed["reason"].as_str().unwrap().contains(CHECKOUT));
    assert_eq!(counts(&f, &run), (0, 0, 0, 0));
    eprintln!("AFL_LOCAL_GIT missing_mapping start_exit=1 {failed}");

    configure_host(&f, Some(&repo), false);
    fs::write(
        repo.patches
            .join(digest_name(&digest(&repo.pass_patch)).ok().unwrap()),
        b"wrong",
    )
    .unwrap();
    // Nothing was started, so the refusal is final instead of an unknown outcome.
    let (run, failed) = signed_start(&f, &pin, 1);
    let failed = failed.unwrap();
    assert_eq!(failed["status"], "failed");
    assert!(
        failed["reason"]
            .as_str()
            .unwrap()
            .contains("patch bytes differ")
    );
    // The cleanup released the worktree.
    assert_eq!(counts(&f, &run), (3, 0, 0, 2));
    let resumed = f.json(&["resume", &run], 1, None);
    assert_eq!(resumed["status"], "failed");
    assert_eq!(resumed["reason"], failed["reason"]);
    assert_eq!(counts(&f, &run), (3, 0, 0, 2));
    repo.assert_intact(&f);
    eprintln!("AFL_LOCAL_GIT mismatched_patch start_exit=1 resume_exit=1 {failed} {resumed}");
}

#[test]
fn signed_git_sandbox_only_ceiling_refuses_reference_before_pin_or_run() {
    let f = Fixture::new();
    sign_local_trust(&f, r#"["sandbox_exec", "reconcilable_mutation"]"#);
    f.write("env.toml", ENVIRONMENT);
    f.write("pipeline.afl", REFERENCE);
    f.json(&["pkg", "lock", "pipeline.afl"], 0, None);
    let refused = f.json(
        &[
            "pin",
            "pipeline.afl",
            "--env",
            "env.toml",
            "--trust",
            "trust.toml",
            "--policy",
            "policy.toml",
        ],
        3,
        None,
    );
    let error = refused["error"].as_str().unwrap();
    assert!(
        error.contains(CHECKOUT) && error.contains("effect class outside signed package ceiling")
    );
    assert!(!f.dir.path().join("state/afl").exists());
    eprintln!("AFL_FROZEN_ISSUE pin_exit=3 store=absent {refused}");
}

#[test]
fn signed_frozen_issue_reaches_development_only_for_trusted_author_and_editor() {
    let confined = require_confinement();
    let f = Fixture::new();
    let repo = Repository::new(&f);
    configure_host(&f, Some(&repo), true);
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    f.write("env.toml", ENVIRONMENT);
    let pin = f.pin(REFERENCE, true);
    for issue in [1, 2, 3] {
        f.write(
            "inputs.json",
            &json!({"repo":"local/example","issue_number":issue}).to_string(),
        );
        let exit = i32::from(issue == 1);
        let challenge = f.requester_challenge(&pin);
        let canonical = challenge["canonical_preimage_jcs"].as_str().unwrap();
        let preimage: Value = serde_json::from_str(canonical).unwrap();
        let run = preimage["run"]["run_id"].as_str().unwrap().to_owned();
        let execution_id = format!("sha256:{}", run.strip_prefix("run-exec-").unwrap());
        let state = State(f.dir.path().join("state/afl"));
        let execution: Value =
            serde_json::from_str(&state.get("execution", &execution_id).ok().unwrap()).unwrap();
        validate("cli-execution-v3", &execution);
        let operations = execution["policy"]["operations"].as_object().unwrap();
        assert_eq!(operations.len(), 7);
        assert_eq!(operations[READ]["kind"], "read_only_observation");
        for operation in [
            CHECKOUT,
            SEAL,
            CHECK,
            RELEASE,
            "@af/review@1.evaluate_gate@1",
            "@af/review@1.verify_goal@1",
        ] {
            assert_eq!(operations[operation]["kind"], "local");
        }
        if !confined {
            return;
        }
        let proof = sign(&f.starter, canonical.as_bytes());
        let status = f.json(&Fixture::signed_args(&pin, &challenge, &proof), exit, None);
        let sql = store(&f);
        let saved: BTreeMap<String, Vec<u8>> = sql
            .prepare("SELECT frame_key, result FROM effects WHERE run_id = ?1")
            .unwrap()
            .query_map([&run], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        if issue == 1 {
            assert!(
                status["reason"].as_str().unwrap().contains(PROVIDER),
                "{status}"
            );
            assert_eq!(counts(&f, &run), (3, 0, 0, 3));
            let wt: Value = serde_json::from_slice(&saved["fk1:worktree"]).unwrap();
            assert_eq!(wt["base_sha"], repo.base);
            let tree: Value =
                serde_json::from_slice(&artifact(&f, &run, "tree", &wt["tree_ref"])).unwrap();
            assert_eq!(tree["git_tree_sha"], repo.base_tree);
            assert_eq!(wt["empty_diff_digest"], digest(b""));
            assert!(artifact(&f, &run, "diff", &wt["empty_diff_ref"]).is_empty());
            eprintln!(
                "AFL_FROZEN_ISSUE branch=main git_tree={} checkout={wt}",
                repo.base_tree
            );
            let journal = state.store(false).ok().unwrap();
            let frame = FrameKey::new("fk1:dev_loop@0/impl_ctx").unwrap();
            let ctx: Value =
                serde_json::from_slice(&journal.checkpoint(&run, &frame).unwrap().unwrap())
                    .unwrap();
            assert_eq!(
                ctx["control"]["value"]["mounts"]["source_tree"],
                wt["tree_ref"]
            );
            assert_eq!(
                ctx["control"]["value"]["mounts"]["prior_diff"],
                wt["empty_diff_ref"]
            );
        } else {
            assert_eq!(status["status"], "cancelled");
            assert_eq!(counts(&f, &run), (1, 0, 0, 1));
            assert_eq!(saved.keys().collect::<Vec<_>>(), vec!["fk1:issue"]);
        }
        assert_eq!(f.json(&["resume", &run], exit, None), status);
        eprintln!(
            "AFL_FROZEN_ISSUE issue={issue} attempts_cost_tokens_settled={:?} provider_connections=0 {status}",
            counts(&f, &run)
        );
    }
    repo.assert_intact(&f);
}

#[test]
fn signed_codex_implementer_applies_checks_and_replays_the_model_patch() {
    signed_codex_issue(false, false, None);
}

#[test]
fn signed_codex_implementer_regenerates_a_diff_git_cannot_apply() {
    signed_codex_issue_with(false, false, None, None, true);
}

#[test]
fn frozen_issue_codex_reviewers_receive_the_sealed_candidate() {
    signed_codex_issue(true, false, None);
}

#[test]
fn frozen_issue_protected_quorum_escalates_without_notification() {
    signed_codex_issue(true, true, None);
}

#[test]
fn frozen_issue_opens_one_pr_after_signed_approval() {
    signed_codex_issue(true, false, Some("open_pr"));
}

#[test]
fn frozen_issue_discard_withholds_publication() {
    signed_codex_issue(true, false, Some("discard"));
}

#[test]
fn frozen_issue_rejected_evaluation_withholds_publication() {
    signed_codex_issue(true, false, Some("reject-evaluation"));
}

#[test]
fn frozen_issue_with_publisher_still_requires_protected_quorum() {
    signed_codex_issue(true, true, Some("open_pr"));
}

#[test]
fn restart_replays_publication_before_and_after_frame_checkpoint() {
    for stop_after_result in [true, false] {
        signed_codex_issue_with(true, false, Some("open_pr"), Some(stop_after_result), false);
    }
}

#[test]
fn signed_codex_subscription_implementer_regenerates_rejected_diff() {
    use std::os::unix::fs::PermissionsExt;

    if !require_confinement() {
        return;
    }
    let f = Fixture::new();
    let repo = Repository::new(&f);
    let requirements = b"Make the tracked answer read pass.\n";
    let requirements_digest = digest(requirements);
    let requirements_ref = format!(
        "artifact:{requirements_digest}@text/markdown:{}",
        requirements.len()
    );
    write_fixture_host(&f, "codex-personal", Some(&requirements_ref));
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    f.write(
        "inputs.json",
        r#"{"repo":"local/example","issue_number":1}"#,
    );

    let env = r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[providers.codex_sol]
backend = "codex-subscription"
endpoint = "codex-cli"
model = "gpt-6.2-sol"
reasoning_effort = "high"
credential_ref = "codex-profile:fixture"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
"#;
    f.write("env.toml", env);
    let artifacts = f.dir.path().join("requirements");
    fs::create_dir(&artifacts).unwrap();
    fs::write(
        artifacts.join(requirements_digest.strip_prefix("sha256:").unwrap()),
        requirements,
    )
    .unwrap();

    let (prefix, _) = REFERENCE.split_once("    context rev_ctx").unwrap();
    let workflow = format!(
        r#"{prefix}
    break {{
      round: state.round + 1
      gate_passed: checks.passed
      best_sha: snap.commit_sha
      best_tree_ref: snap.tree_ref
      best_diff_ref: snap.diff_ref
      diff_digest: snap.diff_digest
      changed_paths: snap.changed_paths
      checks_digest: checks.checks_digest
      last_feedback: checks.summary
    }}
  }}
  outputs {{ result: dev_loop }}
}}
"#
    );
    let workflow = workflow.replace(
        &REFERENCE[REFERENCE.find("  agent bugs_reviewer").unwrap()
            ..REFERENCE.find("  step issue").unwrap()],
        "",
    );

    let patch = String::from_utf8(repo.pass_patch.clone()).unwrap();
    let expected_patch_ref = format!(
        "artifact:{}@text/x-patch:{}",
        digest(patch.as_bytes()),
        patch.len()
    );
    let header: String = patch
        .lines()
        .take_while(|line| !line.starts_with("@@"))
        .map(|line| format!("{line}\n"))
        .collect();
    let unappliable =
        format!("{header}@@ -1 +1 @@\n-this line is not in source_tree\n+replacement\n");
    let bad_json = json!({"patch": unappliable}).to_string();
    let good_json = json!({"patch": patch}).to_string();
    let reply_json = json!({"patch_ref": expected_patch_ref}).to_string();
    let codex_script = format!(
        r#"#!/bin/sh
set -eu
case " $* " in
    *" login status ") echo 'Logged in using ChatGPT' >&2; exit 0 ;;
esac
prompt=$(cat)
turn_file="$CODEX_HOME/turn"
turn=0
[ -f "$turn_file" ] && turn=$(cat "$turn_file")
turn=$((turn + 1))
printf '%s' "$turn" > "$turn_file"
if [ "$turn" -eq 1 ]; then
    reply={bad}
elif [ "$turn" -eq 2 ]; then
    case "$prompt" in
        *'git.apply_patch rejected the previous patch'*) ;;
        *) exit 71 ;;
    esac
    reply={good}
elif [ "$turn" -eq 3 ]; then
    tree_ref=$(printf '%s' "$prompt" | sed -n 's/.*"tree_ref":"\([^"]*\)".*/\1/p')
    reply=$(printf '{{"tree_ref":"%s","profile":"task"}}' "$tree_ref")
elif [ "$turn" -eq 4 ]; then
    case "$prompt" in
        *'"passed":true'*) ;;
        *) exit 72 ;;
    esac
    reply={reply}
else
    exit 73
fi
printf '{{"type":"item.completed","item":{{"type":"agent_message","text":%s}}}}\n' "$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$reply")"
echo '{{"type":"turn.completed","usage":{{"input_tokens":40,"output_tokens":12}}}}'
"#,
        bad = shell_quote(&bad_json),
        good = shell_quote(&good_json),
        reply = shell_quote(&reply_json),
    );
    f.write("codex-sub-impl", &codex_script);
    let codex_bin = f.dir.path().join("codex-sub-impl").canonicalize().unwrap();
    fs::set_permissions(&codex_bin, fs::Permissions::from_mode(0o700)).unwrap();
    let codex_home = f.dir.path().join("codex-home");
    fs::create_dir(&codex_home).unwrap();
    fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o700)).unwrap();

    let pin = f.pin(&workflow, true);
    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = &mut host["execution"];
    execution["local_repositories"] = repository_mapping(&repo);
    execution["local_repositories"]["local/example"]
        .as_object_mut()
        .unwrap()
        .remove("patch_directory");
    execution["run_ceiling"] = json!({"cost_microusd": 0, "tokens": 270000});
    execution.as_object_mut().unwrap().remove("providers");
    execution["codex_subscriptions"] = json!({
        "codex_sol": {
            "pin_digest": pin,
            "repository": "local/example",
            "authority_instance_id": "fixture-sub-impl",
            "executable": codex_bin,
            "executable_digest": digest(codex_script.as_bytes()),
            "codex_home": codex_home.canonicalize().unwrap(),
            "credential_ref": "codex-profile:fixture",
            "model": "gpt-6.2-sol",
            "effort": "high",
            "max_attempts": 3,
            "max_attempt_ms": 1_500_000,
            "max_input_tokens": 64_000,
            "max_output_tokens": 1_024,
            "max_stream_bytes": 65_536,
            "max_result_bytes": 16_384,
            "max_request_bytes": 65_536,
            "codex_implementer": {
                "artifact_directory": artifacts.canonicalize().unwrap()
            },
            "result_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["patch_ref"],
                "properties": {"patch_ref": {"type": "string"}}
            }
        }
    });
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let (run, status) = signed_start(&f, &pin, 0);
    assert_eq!(
        status.as_ref().unwrap()["outputs"]["result"]["gate_passed"],
        true
    );
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let totals: (i64, i64) = db
        .query_row(
            "SELECT sum(cost_microusd), sum(tokens) FROM operation_attempts WHERE run_id = ?1",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(totals, (0, 208));
}

/// What differs between two subscription CLIs driving the same implementer loop.
struct CliImplementer<'a> {
    backend: &'static str,
    endpoint: &'static str,
    model: &'static str,
    /// The host's `[execution.<table>]` and the key of its profile directory.
    table: &'static str,
    home_key: &'static str,
    /// Shell that sets `cli_home` and `prompt`.
    prologue: &'a str,
    /// Shell that prints the turn's events around `$reply`, charging 40 input and 12 output.
    events: &'static str,
}

#[test]
fn signed_antigravity_implementer_regenerates_rejected_diff() {
    signed_cli_implementer_regenerates_rejected_diff(&CliImplementer {
        backend: "antigravity",
        endpoint: "agy-cli",
        model: "gemini-4-neon-high",
        table: "antigravity",
        home_key: "antigravity_home",
        prologue: r#"cli_home="$HOME/.gemini/antigravity-cli"
prompt=$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["message"]["content"])')"#,
        events: r#"echo '{"event":"init","conversation_id":"conv-impl","init":{"model":"gemini-4-neon-high"}}'
printf '{"event":"result","result":{"status":"SUCCESS","structured_output":%s,"usage":{"input_tokens":40,"output_tokens":12,"total_tokens":52}}}\n' "$reply""#,
    });
}

const CLAUDE_IMPLEMENTER: CliImplementer<'static> = CliImplementer {
    backend: "claude-subscription",
    endpoint: "claude-cli",
    model: "claude-opus-5-6",
    table: "claude_subscriptions",
    home_key: "claude_config_dir",
    prologue: r#"cli_home="$CLAUDE_CONFIG_DIR"
if [ "$1" = auth ]; then
    echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'
    exit 0
fi
prompt=$(cat)"#,
    events: r#"echo '{"type":"system","subtype":"init","model":"claude-opus-5-6","apiKeySource":"none","mcp_servers":[],"tools":["StructuredOutput"]}'
printf '{"type":"assistant","message":{"model":"claude-opus-5-6","content":[{"type":"tool_use","id":"call-1","name":"StructuredOutput","input":%s}]}}\n' "$reply"
printf '{"type":"result","subtype":"success","is_error":false,"structured_output":%s,"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":30,"output_tokens":12},"modelUsage":{"claude-opus-5-6":{"inputTokens":10,"cacheCreationInputTokens":0,"cacheReadInputTokens":30,"outputTokens":12}}}\n' "$reply""#,
};

#[test]
fn signed_claude_implementer_regenerates_rejected_diff() {
    signed_cli_implementer_regenerates_rejected_diff(&CLAUDE_IMPLEMENTER);
}

#[test]
fn signed_claude_implementer_keeps_its_reservation_after_an_uncounted_turn() {
    // The second turn dies before it reports any counter.
    let prologue = format!(
        "{}\n[ ! -f \"$cli_home/turn\" ] || {{ kill -TERM \"$$\"; exit 143; }}",
        CLAUDE_IMPLEMENTER.prologue
    );
    let Some((f, run, _)) = signed_cli_implementer(
        &CliImplementer {
            prologue: &prologue,
            ..CLAUDE_IMPLEMENTER
        },
        3,
    ) else {
        return;
    };
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let (tokens, reserved, observed): (i64, i64, String) = db
        .query_row(
            "SELECT tokens, reserved_tokens, provider_failure_usage FROM operation_attempts
             WHERE run_id = ?1 AND provider_failure_usage IS NOT NULL",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&observed).unwrap(),
        json!({"cost_microusd": 0, "tokens": 52})
    );
    assert!(reserved > 52);
    assert_eq!(tokens, reserved);
}

fn signed_cli_implementer_regenerates_rejected_diff(cli: &CliImplementer<'_>) {
    let Some((f, run, status)) = signed_cli_implementer(cli, 0) else {
        return;
    };
    assert_eq!(status.unwrap()["outputs"]["result"]["gate_passed"], true);
    let db = rusqlite::Connection::open(f.dir.path().join("state/afl/runs.sqlite")).unwrap();
    let totals: (i64, i64) = db
        .query_row(
            "SELECT sum(cost_microusd), sum(tokens) FROM operation_attempts WHERE run_id = ?1",
            [&run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(totals, (0, 208));
}

/// Run the workflow on a CLI whose first diff git cannot place; `None` without confinement.
fn signed_cli_implementer(
    cli: &CliImplementer<'_>,
    exit: i32,
) -> Option<(Fixture, String, Option<Value>)> {
    use std::os::unix::fs::PermissionsExt;

    if !require_confinement() {
        return None;
    }
    let f = Fixture::new();
    let repo = Repository::new(&f);
    let requirements = b"Make the tracked answer read pass.\n";
    let requirements_digest = digest(requirements);
    let requirements_ref = format!(
        "artifact:{requirements_digest}@text/markdown:{}",
        requirements.len()
    );
    write_fixture_host(&f, "cli-personal", Some(&requirements_ref));
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    f.write(
        "inputs.json",
        r#"{"repo":"local/example","issue_number":1}"#,
    );

    let env = format!(
        r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[providers.cli_impl]
backend = "{}"
endpoint = "{}"
model = "{}"
reasoning_effort = "high"
credential_ref = "cli-profile:fixture"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
"#,
        cli.backend, cli.endpoint, cli.model
    );
    f.write("env.toml", &env);
    let artifacts = f.dir.path().join("requirements");
    fs::create_dir(&artifacts).unwrap();
    fs::write(
        artifacts.join(requirements_digest.strip_prefix("sha256:").unwrap()),
        requirements,
    )
    .unwrap();

    let (prefix, _) = REFERENCE.split_once("    context rev_ctx").unwrap();
    let workflow = format!(
        r#"{prefix}
    break {{
      round: state.round + 1
      gate_passed: checks.passed
      best_sha: snap.commit_sha
      best_tree_ref: snap.tree_ref
      best_diff_ref: snap.diff_ref
      diff_digest: snap.diff_digest
      changed_paths: snap.changed_paths
      checks_digest: checks.checks_digest
      last_feedback: checks.summary
    }}
  }}
  outputs {{ result: dev_loop }}
}}
"#
    );
    let workflow = workflow
        .replace(
            &REFERENCE[REFERENCE.find("  agent bugs_reviewer").unwrap()
                ..REFERENCE.find("  step issue").unwrap()],
            "",
        )
        .replace("provider: env.codex_sol", "provider: env.cli_impl")
        .replace(
            r#"model: "gpt-6.2-sol""#,
            &format!("model: {:?}", cli.model),
        );

    let patch = String::from_utf8(repo.pass_patch.clone()).unwrap();
    let expected_patch_ref = format!(
        "artifact:{}@text/x-patch:{}",
        digest(patch.as_bytes()),
        patch.len()
    );
    let header: String = patch
        .lines()
        .take_while(|line| !line.starts_with("@@"))
        .map(|line| format!("{line}\n"))
        .collect();
    let unappliable =
        format!("{header}@@ -1 +1 @@\n-this line is not in source_tree\n+replacement\n");
    let bad_json = json!({"patch": unappliable}).to_string();
    let good_json = json!({"patch": patch}).to_string();
    let reply_json = json!({"patch_ref": expected_patch_ref}).to_string();
    let script = format!(
        r#"#!/bin/sh
set -eu
{prologue}
turn_file="$cli_home/turn"
turn=0
[ -f "$turn_file" ] && turn=$(cat "$turn_file")
turn=$((turn + 1))
printf '%s' "$turn" > "$turn_file"
if [ "$turn" -eq 1 ]; then
    reply={bad}
elif [ "$turn" -eq 2 ]; then
    case "$prompt" in
        *'git.apply_patch rejected the previous patch'*) ;;
        *) exit 71 ;;
    esac
    reply={good}
elif [ "$turn" -eq 3 ]; then
    tree_ref=$(printf '%s' "$prompt" | sed -n 's/.*"tree_ref":"\([^"]*\)".*/\1/p')
    reply=$(printf '{{"tree_ref":"%s","profile":"task"}}' "$tree_ref")
elif [ "$turn" -eq 4 ]; then
    case "$prompt" in
        *'"passed":true'*) ;;
        *) exit 72 ;;
    esac
    reply={reply}
else
    exit 73
fi
{events}
"#,
        prologue = cli.prologue,
        events = cli.events,
        bad = shell_quote(&bad_json),
        good = shell_quote(&good_json),
        reply = shell_quote(&reply_json),
    );
    f.write("cli-impl", &script);
    let binary = f.dir.path().join("cli-impl").canonicalize().unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let home = f.dir.path().join("cli-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();

    let pin = f.pin(&workflow, true);
    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = &mut host["execution"];
    execution["local_repositories"] = repository_mapping(&repo);
    execution["local_repositories"]["local/example"]
        .as_object_mut()
        .unwrap()
        .remove("patch_directory");
    execution["run_ceiling"] = json!({"cost_microusd": 0, "tokens": 270000});
    execution.as_object_mut().unwrap().remove("providers");
    execution[cli.table] = json!({
        "cli_impl": {
            "pin_digest": pin,
            "repository": "local/example",
            "authority_instance_id": "fixture-cli-impl",
            "executable": binary,
            "executable_digest": digest(script.as_bytes()),
            "credential_ref": "cli-profile:fixture",
            "model": cli.model,
            "effort": "high",
            "max_attempts": 3,
            "max_attempt_ms": 1_500_000,
            "max_input_tokens": 64_000,
            "max_output_tokens": 1_024,
            "max_stream_bytes": 65_536,
            "max_result_bytes": 16_384,
            "max_request_bytes": 65_536,
            "implementer": {
                "artifact_directory": artifacts.canonicalize().unwrap()
            },
            "result_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["patch_ref"],
                "properties": {"patch_ref": {"type": "string"}}
            }
        }
    });
    execution[cli.table]["cli_impl"][cli.home_key] = json!(home.canonicalize().unwrap());
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let (run, status) = signed_start(&f, &pin, exit);
    Some((f, run, status))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn signed_codex_issue(review: bool, protected: bool, publication: Option<&str>) {
    signed_codex_issue_with(review, protected, publication, None, false);
}

fn signed_codex_issue_with(
    review: bool,
    protected: bool,
    publication: Option<&str>,
    restart: Option<bool>,
    unappliable_first: bool,
) {
    let rejected = publication == Some("reject-evaluation");
    let confined = require_confinement();
    let f = Fixture::new();
    let repo = Repository::new(&f);
    let requirements = b"Make the tracked answer read pass.\n";
    let requirements_digest = digest(requirements);
    let requirements_ref = format!(
        "artifact:{requirements_digest}@text/markdown:{}",
        requirements.len()
    );
    write_fixture_host(&f, "codex-personal", Some(&requirements_ref));
    let listener = confined.then(|| fixture_listener(&f));
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    if protected {
        let trust = fs::read_to_string(f.dir.path().join("trust.toml")).unwrap();
        let mut trust: toml::Table = toml::from_str(&trust).unwrap();
        trust.remove("root_signatures");
        trust.remove("policy_admin_signatures");
        trust["owners"].as_table_mut().unwrap().insert(
            "ci_owners".into(),
            toml::Value::try_from([STARTER, "principal:maintainer"]).unwrap(),
        );
        let policy = trust["workflows"]["develop_af_issue_rc1"]
            .as_table_mut()
            .unwrap();
        policy.insert(
            "protected_paths".into(),
            toml::Value::try_from(["answer"]).unwrap(),
        );
        policy.insert("protected_group".into(), "ci_owners".into());
        f.sign_trust(&toml::to_string(&trust).unwrap());
    }

    f.write(
        "inputs.json",
        r#"{"repo":"local/example","issue_number":1}"#,
    );

    let env = ENVIRONMENT
        .replace("https://api.openai.com/v1", "https://fixture.invalid/v1")
        .replace("https://api.moonshot.ai/v1", "https://fixture.invalid/v1");
    f.write("env.toml", &env);
    let artifacts = f.dir.path().join("requirements");
    fs::create_dir(&artifacts).unwrap();
    fs::write(
        artifacts.join(
            digest_name(&requirements_digest).unwrap_or_else(|error| panic!("{}", error.message)),
        ),
        requirements,
    )
    .unwrap();

    let mut host: Value =
        toml::from_str(&fs::read_to_string(f.dir.path().join("host.toml")).unwrap()).unwrap();
    let execution = &mut host["execution"];
    execution["local_repositories"] = repository_mapping(&repo);
    execution["local_repositories"]["local/example"]
        .as_object_mut()
        .unwrap()
        .remove("patch_directory");
    execution["run_ceiling"] = json!({"cost_microusd": 2500000, "tokens": 260000});
    let mut route = execution["providers"]
        .as_object_mut()
        .unwrap()
        .remove("fixture")
        .unwrap();
    route["environment_digest"] = json!(digest(env.as_bytes()));
    route["credential_ref"] = json!("keychain://af/codex-personal");
    route["codex"]["model"] = json!("gpt-6.2-sol");
    route["codex"]["effort"] = json!("high");
    route["harness"]["ceiling"] = execution["run_ceiling"].clone();
    route["harness"]["result_schema"] = json!({"type":"object","additionalProperties":false,"required":["patch_ref"],
            "properties":{"patch_ref":{"type":"string"}}});
    let operation = &mut route["harness"]["operation"];
    let schema = &mut operation["args_schema"];
    schema["properties"] = json!({
        "provider":{"const":"codex_sol"}, "context":{"type":"object"},
        "model":{"const":"gpt-6.2-sol"}, "effort":{"const":"high"},
        "max_output_tokens":{"const":20}, "role":{"type":"string"}, "input":{"type":"object"}
    });
    operation["args_schema_digest"] = json!(af_connector::schema_digest(schema).unwrap());
    execution["providers"]["codex_sol"] = route;
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let reference_pin = f.pin(REFERENCE, true);
    if let Some(listener) = &listener
        && !review
    {
        let (refused_run, refused) = signed_start(&f, &reference_pin, 1);
        assert_eq!(
            refused.unwrap()["reason"],
            "invalid AFL provider invocation scope in AFL execution"
        );
        assert_eq!(counts(&f, &refused_run), (3, 0, 0, 3));
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    host["execution"]["providers"]["codex_sol"]["codex_implementer"] =
        json!({"artifact_directory": artifacts.canonicalize().unwrap()});
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let workflow = if review {
        register_issue_reviewers(&mut host["execution"]["providers"], &env, &artifacts);
        host["execution"]["run_ceiling"] = json!({"cost_microusd": 7_500_000, "tokens": 395_000});
        f.write("host.toml", &toml::to_string(&host).unwrap());
        // Use the unmodified issue workflow without admitting a remote publication adapter.
        if restart.is_some() {
            // No source-owned worktree cleanup is needed to replay the publication.
            let start = REFERENCE.find("  cleanup(on: always)").unwrap();
            let end = REFERENCE.find("  step dev_loop").unwrap();
            let workflow = format!("{}{}", &REFERENCE[..start], &REFERENCE[end..]);
            let (_, goal) = REFERENCE.split_once("  step eval_gate =").unwrap();
            let (goal, _) = goal.split_once("\n\n  require").unwrap();
            workflow.replace(
                "    step alert = call notify.send@1(\n      recipient: policy.maintainers",
                &format!("    step verify_in_hook ={}\n    step alert = call notify.send@1(\n      recipient: policy.maintainers", goal.replace('\n', "\n  ")),
            )
        } else {
            REFERENCE.to_owned()
        }
    } else {
        // Run the frozen role, context, tool declarations, seal and check through the normal
        // signed lifecycle. End at the local check so this fixture cannot publish anything.
        let (prefix, _) = REFERENCE.split_once("    context rev_ctx").unwrap();
        let workflow = format!(
            r#"{prefix}
    break {{
      round: state.round + 1
      gate_passed: checks.passed
      best_sha: snap.commit_sha
      best_tree_ref: snap.tree_ref
      best_diff_ref: snap.diff_ref
      diff_digest: snap.diff_digest
      changed_paths: snap.changed_paths
      checks_digest: checks.checks_digest
      last_feedback: checks.summary
    }}
  }}
  outputs {{ result: dev_loop }}
}}
"#
        );
        // Only codex_sol is referenced by the executed portion of this fixture.
        let env = env.split_once("[providers.codex_astra]").unwrap().0;
        f.write("env.toml", env);
        host["execution"]["providers"]["codex_sol"]["environment_digest"] =
            json!(digest(env.as_bytes()));
        f.write("host.toml", &toml::to_string(&host).unwrap());
        workflow.replace(
            &REFERENCE[REFERENCE.find("  agent bugs_reviewer").unwrap()
                ..REFERENCE.find("  step issue").unwrap()],
            "",
        )
    };
    let publication_state = publication.map(|_| register_publication(&f, &repo, &mut host));
    let pin = f.pin(&workflow, true);
    let Some(listener) = listener else {
        return;
    };
    if !review {
        assert_writer_requires_signed_apply(&f, &workflow);
    }
    let socket = listener.try_clone().unwrap();
    let patch = String::from_utf8(repo.pass_patch.clone()).unwrap();
    let expected_patch_ref = format!(
        "artifact:{}@text/x-patch:{}",
        digest(patch.as_bytes()),
        patch.len()
    );
    let service = std::thread::spawn(move || {
        let model = "gpt-6.2-sol";
        let first = fixture_exchange(&socket, |request| {
            let prompt = &request["input"];
            assert!(
                prompt
                    .to_string()
                    .contains("Make the tracked answer read pass.")
            );
            assert!(prompt.to_string().contains("Read-only connector answered"));
            assert!(prompt.to_string().contains("before"));
            assert!(prompt.to_string().contains("prior_diff"));
            assert!(
                prompt
                    .to_string()
                    .contains("Implementation input for round 0")
            );
            if unappliable_first {
                // Same file headers, but the removed line is absent from source_tree,
                // so every git apply strategy, including -C0 recount, refuses it.
                let header: String = patch
                    .lines()
                    .take_while(|line| !line.starts_with("@@"))
                    .map(|line| format!("{line}\n"))
                    .collect();
                let unappliable = format!(
                    "{header}@@ -1 +1 @@\n-this line is not in source_tree\n+replacement\n"
                );
                return codex_completion_with(model, json!({"patch": unappliable}));
            }
            codex_completion_with(model, json!({"patch": patch}))
        })
        .unwrap();
        let corrective = unappliable_first.then(|| {
            fixture_exchange(&socket, |request| {
                let prompt = request["input"].to_string();
                assert!(prompt.contains("git.apply_patch rejected the previous patch"));
                assert!(prompt.contains("Implementation input for round 0"));
                codex_completion_with(model, json!({"patch": patch}))
            })
            .unwrap()
        });
        let second = fixture_exchange(&socket, |request| {
            let content = request["input"][0]["content"].as_str().unwrap();
            let (handles, _) = content
                .strip_prefix("git.apply_patch returned ")
                .unwrap()
                .split_once(". Call exec.run")
                .unwrap();
            let handles: Value = serde_json::from_str(handles).unwrap();
            assert_eq!(handles["patch_ref"], expected_patch_ref);
            codex_completion_with(
                model,
                json!({"profile": "task", "tree_ref": handles["tree_ref"]}),
            )
        })
        .unwrap();
        let third = fixture_exchange(&socket, |request| {
            let content = request["input"][0]["content"].as_str().unwrap();
            assert!(content.contains("Profile task exited with status 0"));
            assert!(content.contains("\"passed\":true"));
            codex_completion_with(model, json!({"patch_ref": expected_patch_ref}))
        })
        .unwrap();
        for request in [Some(first), corrective, Some(second), Some(third)]
            .into_iter()
            .flatten()
        {
            assert_eq!(request["model"], model);
            assert_eq!(request["reasoning"]["effort"], "high");
            assert_eq!(request["max_output_tokens"], 20);
            assert!(!request.to_string().contains("fixture-bearer"));
        }
        review.then(|| issue_review_turns(&socket, requirements, !rejected))
    });
    let exit = i32::from(review && !protected && publication.is_none());
    let (run, status) = signed_start(&f, &pin, exit);
    let reviews = service.join().unwrap();
    let status = status.unwrap();
    let result = if review {
        if protected {
            assert_eq!(status["status"], "escalated");
            assert_eq!(status["reason"], "decide_unsatisfiable_escalated");
        } else if rejected {
            assert_eq!(status["status"], "cancelled");
            assert!(
                status["reason"]
                    .as_str()
                    .unwrap()
                    .contains("evaluator rejected")
            );
        } else if publication.is_some() {
            assert_eq!(status["status"], "waiting_decision");
            assert_eq!(status["pending_decisions"].as_array().unwrap().len(), 1);
        } else {
            assert_eq!(status["status"], "failed");
            assert_eq!(
                status["reason"],
                "required AFL adapter unavailable for @af/git@1.open_pr@1"
            );
        }
        if protected || rejected || publication.is_none() {
            assert_eq!(status["pending_decisions"], json!([]));
        }
        let seal = recorded_result(&f, &run, "fk1:dev_loop@0/snap");
        let check = recorded_result(&f, &run, "fk1:dev_loop@0/checks");
        let evaluation = recorded_result(&f, &run, "fk1:eval_gate");
        assert_eq!(evaluation["accepted"], !rejected);
        assert_eq!(evaluation["touches_protected_paths"], protected);
        json!({
            "best_diff_ref": seal["diff_ref"],
            "best_tree_ref": seal["tree_ref"],
            "best_sha": seal["commit_sha"],
            "diff_digest": seal["diff_digest"],
            "changed_paths": seal["changed_paths"],
            "gate_passed": check["passed"],
        })
    } else {
        status["outputs"]["result"].clone()
    };
    let independent_diff = repo.git(&[
        "diff",
        "--no-color",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-indent-heuristic",
        "--diff-algorithm=myers",
        "--binary",
        "--full-index",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        &repo.base_tree,
        &repo.pass_tree,
        "--",
    ]);
    assert_eq!(result["diff_digest"], digest(&independent_diff));
    assert_eq!(
        artifact(&f, &run, "diff", &result["best_diff_ref"]),
        independent_diff
    );
    assert_eq!(result["changed_paths"], json!(["answer"]));
    assert_eq!(result["gate_passed"], true);
    let expected = if let Some((bugs, correctness, evaluation)) = reviews {
        assert_eq!(bugs.as_bytes(), independent_diff);
        assert_eq!(correctness.as_bytes(), independent_diff);
        assert_eq!(evaluation[0].as_bytes(), independent_diff);
        assert_eq!(
            evaluation[1].as_bytes(),
            artifact(&f, &run, "tree", &result["best_tree_ref"])
        );
        let bindings: Value = serde_json::from_str(&evaluation[2]).unwrap();
        assert_eq!(
            bindings,
            json!({"commit_sha":result["best_sha"], "diff_digest":result["diff_digest"]})
        );
        // Pending publication runs the notification and defers the cleanup.
        let hook_verification = i64::from(restart.is_some());
        (11 + hook_verification, 888, 312, 11 + hook_verification)
    } else if unappliable_first {
        (6, 592, 208, 6)
    } else {
        (6, 444, 156, 6)
    };
    assert_eq!(counts(&f, &run), expected);
    assert_eq!(f.json(&["status", &run], 0, None), status);
    assert_eq!(f.json(&["resume", &run], exit, None), status);
    assert_eq!(counts(&f, &run), expected);
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    if let Some(gh_state) = publication_state {
        let notifications: i64 = store(&f).query_row(
            "SELECT count(*) FROM effects WHERE run_id = ?1 AND op_id = '@std/notify@1.send@1' AND result IS NOT NULL",
            [&run], |row| row.get(0),
        ).unwrap();
        assert_eq!(notifications, i64::from(!protected && !rejected));
        if !protected && !rejected {
            let step = status["pending_decisions"][0]["step_path"]
                .as_str()
                .unwrap();
            let choice = publication.unwrap();
            if let Some(stop_after_result) = restart {
                let state = State(f.dir.path().join("state/afl"));
                if stop_after_result {
                    fs::write(state.0.join("stop-after-publication-result"), []).unwrap();
                }
                let settled = decide_publication(&f, &run, &pin, step, &result, &gh_state, choice);
                assert_publication_restart(&f, &state, &run, &pin, settled.as_ref());
            } else {
                decide_publication(&f, &run, &pin, step, &result, &gh_state, choice);
            }
            if choice == "open_pr" && restart.is_none() {
                review_handoff(&f, &mut host, &gh_state, &pin, &result);
            }
        }
        let opened = !protected && publication == Some("open_pr");
        assert_eq!(gh_state.join("pr.json").exists(), opened);
        for file in ["pushes", "post-attempts"] {
            if opened {
                let log = fs::read_to_string(gh_state.join(file)).unwrap();
                assert_eq!(log.lines().count(), 1);
            } else {
                assert!(!gh_state.join(file).exists());
            }
        }
    }
    if restart.is_none() {
        repo.assert_intact(&f);
    }
    match (protected, publication) {
        (false, Some("open_pr")) => {
            println!(
                "AFL publication: signed approval opened one PR, verified the signed report, and completed review handoff"
            );
        }
        (false, Some("discard")) => {
            println!("AFL publication: signed discard cancelled the run without publishing");
        }
        (false, Some("reject-evaluation")) => {
            println!("AFL publication: rejected evaluation cancelled the run without publishing");
        }
        (true, Some("open_pr")) => {
            println!("AFL publication: unsatisfied protected quorum escalated without publishing");
        }
        _ => {}
    }
}

#[test]
fn sealed_percent_path_opens_and_merges_with_typed_commit_ids() {
    use crate::lang::lifecycle::{
        host::Host,
        local_git::{Configuration, LocalGit},
        publication::GitHubPublication,
    };
    use afl_engine::{
        approval::{Consumer, DecisionSpec, Proof, Quorum, SignedDecision},
        publication::{Approval, Check, GateEvidence, MERGE, OPEN},
        reducer::execution::{Call, PublicationAdapter, PublicationCall},
    };

    let f = Fixture::new();
    let repo = Repository::new(&f);
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    configure_host(&f, Some(&repo), false);
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\npublish = 0\n",
    );
    let read = |name| fs::read_to_string(f.dir.path().join(name)).unwrap();
    let (credentials, mut config) = publication_fixture(&f, &repo);
    config["merge"] = json!({
        "gh_config_dir":credentials, "login":"publisher", "git_repository":credentials.join("remote"),
    });
    let mut trust: toml::Table = toml::from_str(&read("trust.toml")).unwrap();
    trust.remove("root_signatures");
    trust.remove("policy_admin_signatures");
    trust["principals"].as_table_mut().unwrap().insert(
        "principal:publisher".into(),
        toml::Value::try_from(json!({"pubkey":config["publisher_key"]})).unwrap(),
    );
    trust.insert(
        "identity_directory".into(),
        toml::Value::try_from(json!({
            "github:publisher":"principal:publisher", "github:requester":APPROVER,
        }))
        .unwrap(),
    );
    trust["packages"].as_table_mut().unwrap().insert(
        "@std/control@1".into(),
        toml::Value::try_from(json!({
            "allowed_ops": ["decide"],
            "allowed_effect_classes": ["pure"],
        }))
        .unwrap(),
    );
    trust["owners"]["maintainers"]
        .as_array_mut()
        .unwrap()
        .push("principal:security".into());
    let policy = trust["workflows"]["local_git_fixture"]
        .as_table_mut()
        .unwrap();
    policy.insert(
        "allowed_ops".into(),
        toml::Value::try_from([
            READ,
            CHECKOUT,
            SEAL,
            RELEASE,
            "@std/control@1.decide@1",
            OPEN,
            MERGE,
        ])
        .unwrap(),
    );
    policy.insert("quorum_group".into(), "maintainers".into());
    f.sign_trust(&toml::to_string(&trust).unwrap());

    let mut host: Value = toml::from_str(&read("host.toml")).unwrap();
    host["execution"]["local_repositories"]["local/example"]["changed_paths"] =
        json!(["docs/50%-off.md"]);
    host["execution"]["github_publication"]["local/example"] = config.clone();
    f.write("host.toml", &toml::to_string(&host).unwrap());
    let git_config: Configuration =
        serde_json::from_value(host["execution"]["local_repositories"]["local/example"].clone())
            .unwrap();
    let host: Host = toml::from_str(&read("host.toml")).unwrap();
    let config = serde_json::from_value(config).unwrap();
    let now = now().unwrap_or_else(|err| panic!("{}", err.message));
    let (trust, _) = host
        .verify(&read("trust.toml"), false, now)
        .unwrap_or_else(|err| panic!("{}", err.message));
    let admission = approval::Admission {
        trust: &trust,
        revoked: &host.revoked_principals,
        now_ms: now,
    };

    let patch = b"diff --git a/docs/50%-off.md b/docs/50%-off.md\nnew file mode 100644\n--- /dev/null\n+++ b/docs/50%-off.md\n@@ -0,0 +1 @@\n+Half off\n";
    let patch_digest = digest(patch);
    fs::write(repo.patches.join(&patch_digest[7..]), patch).unwrap();
    // Run checkout and seal through the signed lifecycle. Exercise publication below
    // at the host adapter boundary so both invalid wire spellings can reuse this seal.
    f.write(
        "inputs.json",
        &json!({
            "repo": "local/example",
            "patch": format!("artifact:{patch_digest}@text/x-patch:{}", patch.len()),
            "summary": "",
            "evidence_digest": digest(b"unused in seal-only branch"),
        })
        .to_string(),
    );
    let pin = f.pin(
        r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as gh
workflow local_git_fixture {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    base_branch: git.Branch = "main"
    patch: ArtifactRef
    summary: Text
    evidence_digest: Digest
  }
  policy { publish: Int<0..1> }
  limits { max_wall: 6m, max_active_wall: 5m }
  let issue_number = 1
  step wt = call git.checkout_worktree@1(repo: in.repo, branch: "main", issue_number: issue_number, timeout: 30s)
  cleanup(on: always) {
    step release = call git.release_worktree@1(worktree_ref: wt.worktree_ref, timeout: 30s)
  }
  step sealed = branch policy.publish == 1 {
    true => {
      step issue = call gh.fetch_issue@2(repo: in.repo, issue_number: issue_number, timeout: 30s)
      step seal = call git.seal_snapshot@1(base_tree_ref: wt.tree_ref, base_sha: wt.base_sha, patch_ref: in.patch, timeout: 30s)
      step approve = decide(
        choice: ["open_pr", "discard"]
        authorized_choices: ["open_pr"]
        quorum: 1 of policy.maintainers
        exclude: [issue.author, issue.editors]
        expires: 1m
        bind: [in.repo, in.base_branch, wt.base_sha, issue_number, seal.commit_sha, seal.tree_ref, seal.diff_ref, seal.diff_digest, seal.changed_paths, in.evidence_digest, in.summary]
      )
      require approve is "open_pr" else cancel("Publication declined")
      step opened = call git.open_pr@1(
        repo: in.repo
        base_branch: in.base_branch
        base_sha: wt.base_sha
        head_sha: seal.commit_sha
        tree_ref: seal.tree_ref
        diff_ref: seal.diff_ref
        diff_digest: seal.diff_digest
        changed_paths: seal.changed_paths
        evidence_digest: in.evidence_digest
        issue_number: issue_number
        summary: in.summary
        endorse_with: approve
        timeout: 30s
      )
      emit seal
    }
    else => {
      step seal = call git.seal_snapshot@1(base_tree_ref: wt.tree_ref, base_sha: wt.base_sha, patch_ref: in.patch, timeout: 30s)
      emit seal
    }
  }
  outputs { checkout: wt, sealed: sealed }
}
"#,
        true,
    );
    let (run, status) = signed_start(&f, &pin, 0);
    let status = status.unwrap();
    assert_eq!(status["status"], "succeeded");
    let output = &status["outputs"];
    let sealed = &output["sealed"];
    let base = output["checkout"]["base_sha"].as_str().unwrap();
    let head = sealed["commit_sha"].as_str().unwrap();
    assert_eq!(sealed["changed_paths"], json!(["docs/50%25-off.md"]));

    let state = State(f.dir.path().join("state/afl"));
    let raw_tree: Value =
        serde_json::from_slice(&artifact(&f, &run, "tree", &sealed["tree_ref"])).unwrap();
    assert_eq!(raw_tree["changed_paths"], json!(["docs/50%-off.md"]));
    let mut store = state
        .store(false)
        .unwrap_or_else(|err| panic!("{}", err.message));
    let admitted = approval::read_run(&store, &run, &trust).unwrap();
    assert_eq!(admitted.pin_digest, pin);
    let public_pin: Pin =
        serde_json::from_slice(&state.verified_object("pin", &pin).unwrap()).unwrap();
    assert_eq!(public_pin.digest().unwrap(), pin);
    let ir: afl_ir::Ir = serde_json::from_slice(
        &state
            .verified_object("publication-ir", &public_pin.ir_digest)
            .unwrap(),
    )
    .unwrap();
    let open_call = ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.operands["operation"] == OPEN)
        .unwrap();
    let open_frame = FrameKey::new(format!("fk1:{}", open_call.path)).unwrap();
    let open_decision = open_call.operands["endorse_with"]["ref"].as_str().unwrap();
    let gate_frame = FrameKey::new("fk1:publication-gate").unwrap();
    let gate = GateEvidence {
        schema: "afl/publication-gate@1".into(),
        commit_sha: head.into(),
        diff_digest: sealed["diff_digest"].as_str().unwrap().into(),
        checks: BTreeMap::from([(
            "fixture".into(),
            Check {
                passed: true,
                receipt_digest: digest(b"check"),
            },
        )]),
        review_digest: digest(b"review"),
        evaluation_digest: digest(b"evaluation"),
    };
    gate.record(&mut store, &run, &gate_frame).unwrap();
    let adapter = GitHubPublication {
        config: &config,
        repository: "local/example",
        local_git: Some(LocalGit {
            config: &git_config,
            repository: "local/example",
            state: &state,
            run: &run,
        }),
        state: &state,
        host: &host,
    };
    let arguments = json!({
        "repo":"local/example", "base_branch":"main", "base_sha":format!("sha1:{base}"),
        "head_sha":format!("sha1:{head}"), "diff_digest":sealed["diff_digest"],
    });
    let mut open = arguments.clone();
    open["issue_number"] = json!(1);
    open["summary"] = json!(gate.body(1).unwrap());
    open["evidence_digest"] = json!(gate.evidence_digest().unwrap());
    for field in ["tree_ref", "diff_ref", "changed_paths"] {
        open[field] = sealed[field].clone();
    }
    let mut merge = arguments;
    merge["pr_number"] = json!(42);
    let mut invoke = |operation, choice: &str, args: Value, gate: Option<&FrameKey>, publish| {
        let frame = if operation == OPEN {
            open_frame.clone()
        } else {
            FrameKey::new("fk1:merge").unwrap()
        };
        let operation_pin = config
            .declaration("local/example", operation)
            .unwrap_or_else(|err| panic!("{}", err.message));
        let call = Call {
            frame: &frame,
            operation,
            arguments: &args,
            provider: None,
            pin: &operation_pin,
            timeout: Duration::from_secs(30),
            tools: &[],
            read_only: false,
            result_type: &Value::Null,
            cancellation: &std::sync::atomic::AtomicBool::new(false),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let sample = || {
            Ok(afl_engine::publication::LiveAdmission {
                trust: admission.trust,
                revoked: admission.revoked.clone(),
                now_ms: admission.now_ms,
                observed_utc_ms: admission.now_ms,
            })
        };
        let deadline = Instant::now() + call.timeout;
        let invocation = PublicationCall {
            call: &call,
            gate,
            deadline,
            timing: &afl_engine::publication::PublicationTiming::new(&sample, Some(deadline)),
        };
        let decision = if operation == OPEN {
            open_decision
        } else {
            "approve_merge"
        };
        let spec = DecisionSpec {
            run_id: run.clone(),
            frame: FrameKey::new(format!("fk1:{decision}")).unwrap(),
            step_id: decision.rsplit('/').next().unwrap().into(),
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
                op_id: operation.into(),
                args: BTreeMap::new(),
                git: None,
                memory_snapshots: Vec::new(),
            },
        };
        let prepared =
            adapter.prepare(&mut store, &invocation, spec, &admission, 300_000, publish)?;
        if !publish {
            return Ok(Value::Null);
        }
        let canonical_preimage_jcs =
            String::from_utf8(prepared.signing_bytes(choice).unwrap()).unwrap();
        let (signer, seed) = if operation == OPEN {
            ("principal:maintainer", 10)
        } else {
            ("principal:security", 11)
        };
        let signed = SignedDecision {
            schema: "afl/signed-decision@3".into(),
            signatures: vec![Proof {
                signer: signer.into(),
                signature: sign(
                    &SigningKey::from_bytes(&[seed; 32]),
                    canonical_preimage_jcs.as_bytes(),
                ),
            }],
            canonical_preimage_jcs,
        };
        let key = prepared.key().unwrap();
        adapter.publish(
            &mut store,
            &invocation,
            Approval {
                key: &key,
                choice,
                signed: &signed,
            },
            &admission,
        )
    };
    for path in ["docs/50%-off.md", "docs/50%2525-off.md"] {
        let mut wrong = open.clone();
        wrong["changed_paths"] = json!([path]);
        assert!(matches!(
            invoke(OPEN, "open_pr", wrong, Some(&gate_frame), false),
            Err(afl_engine::reducer::Error::Invalid(
                "publication snapshot binding"
            ))
        ));
    }
    assert!(!credentials.join("pr.json").exists());
    let receipt = invoke(OPEN, "open_pr", open, Some(&gate_frame), true).unwrap();
    assert_eq!(
        receipt["pr_url"],
        "https://github.com/local/example/pull/42"
    );
    let subject = Subject {
        repository: "local/example".into(),
        base_branch: "main".into(),
        base_sha: base.into(),
        head_sha: head.into(),
    };
    let pr: Value =
        serde_json::from_slice(&fs::read(credentials.join("pr.json")).unwrap()).unwrap();
    let host: Value = toml::from_str(&read("host.toml")).unwrap();
    verify_issue_report(&f, &host, &credentials, &pin, &pr, &subject);

    let mut bare = merge.clone();
    bare["head_sha"] = json!(head);
    bare["base_sha"] = json!(base);
    invoke(MERGE, "merge", bare, None, false).unwrap();
    let mut malformed = merge.clone();
    malformed["base_sha"] = json!(format!("sha1:{base}0"));
    assert!(matches!(
        invoke(MERGE, "merge", malformed, None, false),
        Err(afl_engine::reducer::Error::Reference(message))
            if message == "invalid publication repository, branch or commit identity"
    ));
    let receipt = invoke(MERGE, "merge", merge, None, true).unwrap();
    assert_eq!(receipt["commit_sha"], head);
    let pr: Value =
        serde_json::from_slice(&fs::read(credentials.join("pr.json")).unwrap()).unwrap();
    assert_eq!(pr["merge_commit_sha"], head);
    repo.assert_intact(&f);
}

fn publication_fixture(f: &Fixture, repo: &Repository) -> (PathBuf, Value) {
    let root = f.dir.path();
    let bin = root.join("publication-bin");
    let credentials = root.join("publication-state");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&credentials).unwrap();
    fs::set_permissions(&credentials, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(bin.join("real-git"), "/usr/bin/git").unwrap();
    for (name, source) in [
        (
            "gh",
            include_str!("../../../../../tests/fixtures/afl-publication/gh"),
        ),
        (
            "git",
            include_str!("../../../../../tests/fixtures/afl-publication/git"),
        ),
    ] {
        let path = bin.join(name);
        let fixture = source
            .replace("fixture/afl", "local/example")
            .replace("head=fixture%3A", "head=local%3A")
            .replace("\"owner\": \"fixture\"", "\"owner\": \"local\"")
            .replace("\"name\": \"afl\"", "\"name\": \"example\"")
            .replace("19", "1");
        fs::write(&path, fixture).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(credentials.join("editor"), "requester").unwrap();
    let remote = credentials.join("remote");
    repo.git(&["init", "-q", "--bare", remote.to_str().unwrap()]);
    repo.git(&["push", "-q", remote.to_str().unwrap(), "main"]);

    let keys = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    let secret = root.join("publication.key");
    fs::write(&secret, keys.sk.to_box(None).unwrap().into_string()).unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();

    let config = json!({
        "branches":["main"],
        "gh":bin.join("gh"),
        "git":bin.join("git"),
        "publisher_login":"publisher",
        "publisher_key":format!("minisign:{}", keys.pk.to_base64()),
        "open":{"gh_config_dir":credentials,"signing_key":secret},
    });
    (credentials, config)
}

fn register_publication(f: &Fixture, repo: &Repository, host: &mut Value) -> PathBuf {
    const MAINTAINER: &str = "principal:maintainer";
    let root = f.dir.path();
    let (credentials, config) = publication_fixture(f, repo);
    let mut trust: toml::Table =
        toml::from_str(&fs::read_to_string(root.join("trust.toml")).unwrap()).unwrap();
    trust.remove("root_signatures");
    trust.remove("policy_admin_signatures");
    trust["principals"].as_table_mut().unwrap().insert(
        "principal:publisher".into(),
        toml::Value::try_from(json!({"pubkey": config["publisher_key"]})).unwrap(),
    );
    trust.insert(
        "identity_directory".into(),
        toml::Value::try_from(json!({
            "github:publisher": "principal:publisher",
            "github:requester": APPROVER,
        }))
        .unwrap(),
    );
    trust["workflows"].as_table_mut().unwrap().insert(
        "diverse_code_review_and_merge".into(),
        toml::Value::try_from(json!({
            "repositories":["local/example"],
            "allowed_ops":[FETCH_PR, PROVIDER, LOCAL, "@af/review@1.summarize_reviews@1", "@af/git@1.merge@1"],
            "allow_self_approval":false,
            "quorum_group":"maintainers",
            "minimum_quorum":2,
            "required_groups":[],
            "protected_paths":[],
        })).unwrap(),
    );
    f.sign_trust(&toml::to_string(&trust).unwrap());

    // Keep the same issue connector and instrument the frozen notification's exact arguments.
    let source = root.join("connector.c");
    let old = fs::read_to_string(&source).unwrap();
    let message = "Issue #1 verified and ready for PR decision";
    let notified = old
        .replace(
            r#"message\":\"fixture"#,
            &format!(r#"message\":\"{message}"#),
        )
        .replace(
            r#"recipient\":[\"principal:approver\"]"#,
            r#"recipient\":[\"principal:approver\",\"principal:maintainer\"]"#,
        );
    assert_ne!(old, notified);
    fs::write(&source, notified).unwrap();
    let worker = root.join("worker");
    assert!(
        Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&worker)
            .status()
            .unwrap()
            .success()
    );
    let execution = &mut host["execution"];
    execution["connectors"][LOCAL] = descriptor(
        f,
        LOCAL,
        "pure",
        &json!({
            "type":"object", "required":["recipient","message"], "additionalProperties":false,
            "properties": {"recipient":{"const":[APPROVER, MAINTAINER]},"message":{"const":message}},
        }),
        json!({"type":"object","additionalProperties":false}),
        json!({"cost_microusd":0,"tokens":0}),
    );
    execution["connectors"][READ]["executable_digest"] = json!(digest(&fs::read(worker).unwrap()));
    execution["github_publication"]["local/example"] = config;
    f.write("host.toml", &toml::to_string(host).unwrap());
    credentials
}

fn decide_publication(
    f: &Fixture,
    run: &str,
    pin: &str,
    step: &str,
    candidate: &Value,
    gh_state: &Path,
    choice: &str,
) -> Option<Value> {
    let document = f.json(
        &["decide", run, "--step", step, "--inspect", "--show-diff"],
        0,
        None,
    );
    assert_eq!(
        document["diff_ref"],
        candidate["best_diff_ref"]
            .as_str()
            .map(|value| { afl_ir::value::ArtifactRef::parse(value).unwrap().digest })
            .unwrap()
    );
    assert!(!gh_state.join("pr.json").exists());
    let preimage = fixture_jcs(&document["choice_preimages"][choice]["canonical_jcs_object"]);
    let object: Value = serde_json::from_str(&preimage).unwrap();
    assert_eq!(object["pin_digest"], pin);
    let binding: Value =
        serde_json::from_str(object["consumer_binding"]["args_jcs"].as_str().unwrap()).unwrap();
    assert_eq!(binding["git"]["head"], candidate["best_sha"]);
    let receipt = |principal, key: &SigningKey| {
        json!({
            "schema":"afl/signed-decision@3",
            "canonical_preimage_jcs":preimage,
            "signatures":[{"signer":principal,"signature":sign(key, preimage.as_bytes())}],
        })
    };
    let args = ["decide", run, "--step", step, "--choice", choice];
    f.json(&args, 3, Some(&receipt(APPROVER, &f.approver)));
    assert!(!gh_state.join("pushes").exists());
    let signed = receipt("principal:maintainer", &SigningKey::from_bytes(&[10; 32]));
    if choice == "open_pr" {
        // Another `gh` login must leave the run and its decision pending.
        fs::write(gh_state.join("login"), "other").unwrap();
        for (args, vote) in [(&["resume", run][..], None), (&args[..], Some(&signed))] {
            let output = f.run(args, vote);
            assert_eq!(output.status.code(), Some(3), "{args:?}: {output:?}");
            let status = f.json(&["status", run], 0, None);
            assert_eq!(status["pending_decisions"][0]["step_path"], step);
        }
        fs::remove_file(gh_state.join("login")).unwrap();
    }
    if f.dir
        .path()
        .join("state/afl/stop-after-publication-result")
        .exists()
    {
        assert_eq!(f.run(&args, Some(&signed)).status.code(), Some(99));
        return None;
    }
    let settled = f.json(&args, 0, Some(&signed));
    if choice == "open_pr" {
        assert_eq!(settled["status"], "succeeded");
        assert_eq!(
            settled["outputs"]["pr_url"],
            "https://github.com/local/example/pull/42"
        );
    } else {
        assert_eq!(settled["status"], "cancelled");
        assert!(!gh_state.join("pr.json").exists());
    }
    assert_eq!(f.json(&["status", run], 0, None), settled);
    assert_eq!(f.json(&["resume", run], 0, None), settled);
    Some(settled)
}

fn assert_publication_restart(
    f: &Fixture,
    state: &State,
    run: &str,
    pin: &str,
    original: Option<&Value>,
) {
    let journal = state.store(false).ok().unwrap();
    let effects = journal.list_run_effects(run).unwrap();
    let publication = effects
        .iter()
        .find(|effect| effect.request.consumer.op_id == afl_engine::publication::OPEN)
        .unwrap();
    assert!(matches!(publication.state, EffectState::Completed(_)));
    let frame = &publication.request.frame;
    let hook = effects
        .iter()
        .find(|effect| effect.request.consumer.op_id == LOCAL)
        .unwrap();
    assert!(matches!(hook.state, EffectState::Completed(_)));
    let hook_frame = &hook.request.frame;
    assert_eq!(
        hook_frame.as_str(),
        "fk1:pr_pub/$arm1/approve_pr/$hook/notify_owner/alert"
    );
    let hook_checkpoint = journal.checkpoint(run, hook_frame).unwrap().unwrap();
    let review_call =
        FrameKey::new("fk1:pr_pub/$arm1/approve_pr/$hook/notify_owner/verify_in_hook").unwrap();
    let evidence_frame = GateEvidence::review_frame(&review_call).unwrap();
    let evidence = journal.checkpoint(run, &evidence_frame).unwrap().unwrap();
    let review_checkpoint = journal.checkpoint(run, &review_call).unwrap().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&review_checkpoint).unwrap()["control"]["value"]["accepted"],
        true
    );
    assert_eq!(
        journal.checkpoint(run, frame).unwrap().is_some(),
        original.is_some()
    );
    let source_usage = counts(f, run);
    drop(journal);

    let args = ["restart", "--pin", pin, "--from", run];
    fs::write(state.0.join("stop-after-cutover-reconciling"), []).unwrap();
    assert_eq!(f.run(&args, None).status.code(), Some(99));
    let journal = state.store(false).ok().unwrap();
    let pending = journal.active_migration_for_source(run).unwrap().unwrap();
    assert_eq!(pending.state, CutoverState::Reconciling);
    assert!(journal.run(&pending.target_run_id).unwrap().is_none());
    assert_eq!(
        journal.checkpoint(run, frame).unwrap().is_some(),
        original.is_some()
    );
    drop(journal);

    let db = store(f);
    if original.is_none() {
        assert_eq!(
            db.execute(
                "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
                [run, review_call.as_str()],
            )
            .unwrap(),
            1
        );
    }
    assert_eq!(
        db.execute(
            "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
            [run, evidence_frame.as_str()],
        )
        .unwrap(),
        1
    );
    let check_refusal = |reason: &str, expected_effects: &[_]| {
        for _ in 0..2 {
            let error = f.json(&args, 3, None);
            assert!(error["error"].as_str().unwrap().contains(reason), "{error}");
            let journal = state.store(false).ok().unwrap();
            assert!(matches!(
                journal.run_fence_status(run).unwrap(),
                RunFenceStatus::CutoverActive {
                    state: CutoverState::Reconciling,
                    ..
                }
            ));
            assert!(journal.run(&pending.target_run_id).unwrap().is_none());
            assert!(
                journal
                    .list_checkpoints(&pending.target_run_id)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(journal.list_run_effects(run).unwrap(), expected_effects);
            assert_eq!(counts(f, run), source_usage);
        }
    };
    check_refusal("missing publication gate evidence", &effects);

    let mut conflicting: Value = serde_json::from_slice(&evidence).unwrap();
    conflicting["evaluation_digest"] = json!(digest(b"different evaluation"));
    let conflicting = af_contracts::canonical_json::canonicalize(&conflicting).unwrap();
    db.execute(
        "INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
        rusqlite::params![run, evidence_frame.as_str(), conflicting],
    )
    .unwrap();
    check_refusal(
        "publication evidence differs from the completed result",
        &effects,
    );
    db.execute(
        "UPDATE checkpoints SET checkpoint = ?3 WHERE run_id = ?1 AND frame_key = ?2",
        rusqlite::params![run, evidence_frame.as_str(), evidence],
    )
    .unwrap();
    let update_consumer = |effect_id: &str, arguments: &[u8]| {
        assert_eq!(
            db.execute(
                "UPDATE effects SET args_jcs = ?3 WHERE run_id = ?1 AND effect_id = ?2",
                rusqlite::params![run, effect_id, arguments],
            )
            .unwrap(),
            1
        );
    };
    let notification = effects
        .iter()
        .position(|effect| &effect.request.frame == hook_frame)
        .unwrap();
    let verification = effects
        .iter()
        .position(|effect| effect.request.frame == review_call)
        .unwrap();
    for (index, field, replacement) in [
        (
            notification,
            "recipient",
            Some(json!([{"$principal": APPROVER}])),
        ),
        (
            notification,
            "message",
            Some(json!("different notification")),
        ),
        (notification, "message", None),
        (verification, "evaluation", None),
    ] {
        let original = &effects[index].request;
        let mut modified = effects.clone();
        let stored = &mut modified[index].request;
        let mut bound: Value = serde_json::from_slice(&stored.consumer.args_jcs).unwrap();
        let args = bound["business_args"].as_object_mut().unwrap();
        assert!(args.remove(field).is_some());
        if let Some(value) = replacement {
            args.insert(field.into(), value);
        }
        stored.consumer.args_jcs = af_contracts::canonical_json::canonicalize(&bound).unwrap();
        update_consumer(&stored.key.effect_id, &stored.consumer.args_jcs);
        check_refusal("completed effect consumer binding", &modified);
        update_consumer(&original.key.effect_id, &original.consumer.args_jcs);
    }
    drop(db);

    let migrated = f.json(&args, 0, None);
    assert_eq!(migrated["state"], "committed");
    assert_eq!(migrated["migration_id"], pending.migration_id);
    assert_eq!(migrated["target_run_id"], pending.target_run_id);
    assert_eq!(migrated["from_step"], "$outputs");
    let target = migrated["target_run_id"].as_str().unwrap();
    let journal = state.store(false).ok().unwrap();
    let replay = journal.checkpoint(target, frame).unwrap().unwrap();
    assert_eq!(journal.checkpoint(run, frame).unwrap(), Some(replay));
    assert_eq!(
        journal.checkpoint(target, hook_frame).unwrap(),
        Some(hook_checkpoint)
    );
    let replayed_review = journal.checkpoint(target, &review_call).unwrap().unwrap();
    assert_eq!(
        journal.checkpoint(run, &review_call).unwrap(),
        Some(replayed_review.clone())
    );
    if original.is_some() {
        assert_eq!(replayed_review, review_checkpoint);
    } else {
        assert_eq!(
            serde_json::from_slice::<Value>(&replayed_review).unwrap(),
            serde_json::from_slice::<Value>(&review_checkpoint).unwrap()
        );
    }
    assert_eq!(
        journal.checkpoint(target, &evidence_frame).unwrap(),
        Some(evidence)
    );
    drop(journal);
    let completed = f.json(&["resume", target], 0, None);
    assert_eq!(completed["status"], "succeeded");
    assert_eq!(
        completed["outputs"]["pr_url"],
        "https://github.com/local/example/pull/42"
    );
    if let Some(original) = original {
        assert_eq!(completed["outputs"], original["outputs"]);
    }
    assert_eq!(f.json(&args, 0, None), migrated);
    assert_eq!(f.json(&["resume", target], 0, None), completed);
    let journal = state.store(false).ok().unwrap();
    assert_eq!(journal.migrations_for_source(run).unwrap().len(), 1);
    assert_eq!(journal.list_run_effects(run).unwrap(), effects);
    assert!(journal.list_run_effects(target).unwrap().is_empty());
    assert_eq!(counts(f, run), source_usage);
    assert_eq!(counts(f, target), (0, 0, 0, 0));
}

fn review_handoff(
    f: &Fixture,
    host: &mut Value,
    service: &Path,
    issue_pin: &str,
    candidate: &Value,
) {
    let pr: Value = serde_json::from_slice(&fs::read(service.join("pr.json")).unwrap()).unwrap();
    let head = pr["head"]["sha"].as_str().unwrap();
    let number = pr["number"].as_i64().unwrap();
    let subject = Subject {
        repository: "local/example".into(),
        base_branch: pr["base"]["ref"].as_str().unwrap().into(),
        base_sha: pr["base"]["sha"].as_str().unwrap().into(),
        head_sha: head.into(),
    };
    assert_eq!(pr["head"]["repo"]["full_name"], subject.repository);
    assert_eq!(pr["base"]["repo"]["full_name"], subject.repository);
    assert_eq!(head, candidate["best_sha"]);
    verify_issue_report(f, host, service, issue_pin, &pr, &subject);
    let (git, patch) = inspect_diff(&service.join("remote"), &subject).unwrap();
    assert_eq!(git.diff_digest, candidate["diff_digest"]);
    assert_eq!(json!(git.changed_paths), candidate["changed_paths"]);
    let reference = format!("artifact:{}@text/x-patch:{}", git.diff_digest, patch.len());
    let observed = json!({
        "title":"Implement issue #1",
        "changed_files_summary":git.changed_paths.join(", "),
        "diff_ref":reference,
        "base_branch":subject.base_branch,
        "base_sha":subject.base_sha,
        "diff_digest":git.diff_digest,
        "contributors":["principal:publisher"],
        "touches_protected_paths":false,
    });
    // The confined connector has only the native executable and the RPC descriptor.
    let reader = f.dir.path().join("fetch-pr");
    let source = f.dir.path().join("fetch-pr.c");
    let c_literal = |value: &str| serde_json::to_string(value).unwrap();
    let body = json!({"method":"result", "params":observed}).to_string();
    fs::write(
        &source,
        format!(
            "#define FIXTURE_PR_RESULT {}\n#define FIXTURE_PR_NUMBER {}\n#define FIXTURE_PR_HEAD {}\n{}",
            c_literal(&body),
            c_literal(&format!("\"pr_number\":{number}")),
            c_literal(&format!("\"head_sha\":\"{head}\"")),
            include_str!("../../../../../tests/fixtures/afl-connector.c"),
        ),
    )
    .unwrap();
    assert!(
        Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&reader)
            .status()
            .unwrap()
            .success()
    );
    let mut connector = descriptor(
        f,
        FETCH_PR,
        "read_only",
        &json!({
            "type":"object","required":["repo", "pr_number", "head_sha"],"additionalProperties":false,
            "properties":{"repo":{"const":subject.repository},"pr_number":{"const":number},"head_sha":{"const":head}},
        }),
        json!({
            "type":"object",
            "additionalProperties":false,
            "required":[
                "title", "changed_files_summary", "diff_ref", "base_branch", "base_sha",
                "diff_digest", "contributors", "touches_protected_paths"
            ],
            "properties":{
                "title":{"type":"string"},
                "changed_files_summary":{"type":"string"},
                "diff_ref":{"type":"string"},
                "base_branch":{"type":"string"},
                "base_sha":{"type":"string"},
                "diff_digest":{"type":"string"},
                "contributors":{"type":"array","items":{"type":"string"}},
                "touches_protected_paths":{"type":"boolean"}
            }
        }),
        json!({"cost_microusd":0,"tokens":0}),
    );
    connector["executable"] = json!(reader.canonicalize().unwrap());
    connector["executable_digest"] = json!(digest(&fs::read(reader).unwrap()));
    host["execution"]["connectors"][FETCH_PR] = connector;
    host["execution"]["github_publication"]["local/example"]["merge"] = json!({
        "gh_config_dir":service,
        "login":"publisher",
        "git_repository":service.join("remote"),
    });
    let sol = &mut host["execution"]["providers"]["codex_sol"];
    sol.as_object_mut().unwrap().remove("codex_implementer");
    sol["codex_artifact_directory"] = json!(f.dir.path().join("requirements"));
    fs::write(
        f.dir
            .path()
            .join("requirements")
            .join(&git.diff_digest[7..]),
        &patch,
    )
    .unwrap();
    f.write("host.toml", &toml::to_string(host).unwrap());

    fs::create_dir(f.dir.path().join("review")).unwrap();
    f.write("review/review.afl", REVIEW_WORKFLOW);
    f.write(
        "review/policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
    );
    f.json(&["pkg", "lock", "review/review.afl"], 0, None);
    let pin = f.json(
        &[
            "pin",
            "review/review.afl",
            "--env",
            "env.toml",
            "--trust",
            "trust.toml",
            "--policy",
            "review/policy.toml",
        ],
        0,
        None,
    );
    let review_pin = pin["pin_digest"].as_str().unwrap();
    assert_ne!(review_pin, issue_pin);
    f.write(
        "inputs.json",
        &json!({"repo":subject.repository, "pr_number":number, "head_sha":head}).to_string(),
    );
    let (run, status) = signed_start(f, review_pin, 1);
    let status = status.unwrap();
    assert_eq!(status["workflow_id"], "diverse_code_review_and_merge");
    assert_eq!(status["status"], "failed");
    assert_eq!(
        status["reason"],
        "required AFL adapter unavailable for @std/agent@1.run@1"
    );
    assert_eq!(status["pending_decisions"], json!([]));
    assert_eq!(recorded_result(f, &run, "fk1:snap"), observed);
    assert_eq!(f.json(&["status", &run], 0, None), status);
    assert_eq!(f.json(&["resume", &run], 1, None), status);
}

fn verify_issue_report(
    f: &Fixture,
    host: &Value,
    service: &Path,
    issue_pin: &str,
    pr: &Value,
    subject: &Subject,
) {
    let state = State(f.dir.path().join("state/afl"));
    let pin: Pin = serde_json::from_slice(
        &state
            .verified_object("pin", issue_pin)
            .unwrap_or_else(|error| panic!("{}", error.message)),
    )
    .unwrap();
    let ir = state
        .object("publication-ir", &pin.ir_digest)
        .unwrap_or_else(|error| panic!("{}", error.message));
    f.write("pr.md", pr["body"].as_str().unwrap());
    f.write("anchor.json", &host["anchor"].to_string());
    f.write("revoked.json", &host["revoked_principals"].to_string());
    let publisher = &host["execution"]["github_publication"][&subject.repository];
    f.write(
        "publisher.pub",
        publisher["publisher_key"].as_str().unwrap(),
    );
    let head_ref = format!("refs/heads/{}", pr["head"]["ref"].as_str().unwrap());
    let output = f.run(
        &[
            "run-report",
            "verify",
            "pr.md",
            "--repo",
            service.join("remote").to_str().unwrap(),
            "--source",
            "pipeline.afl",
            "--ir",
            ir.to_str().unwrap(),
            "--pin-digest",
            issue_pin,
            "--repository",
            &subject.repository,
            "--base-branch",
            &subject.base_branch,
            "--base-sha",
            &subject.base_sha,
            "--head-sha",
            &subject.head_sha,
            "--head-ref",
            &head_ref,
            "--trust",
            "trust.toml",
            "--trust-anchor",
            "anchor.json",
            "--revoked",
            "revoked.json",
            "--publisher-key",
            "publisher.pub",
            "--publisher-login",
            publisher["publisher_login"].as_str().unwrap(),
        ],
        None,
    );
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Verified afl/run-report@1"));
}

fn recorded_result(f: &Fixture, run: &str, frame: &str) -> Value {
    let bytes: Vec<u8> = store(f)
        .query_row(
            "SELECT result FROM effects WHERE run_id = ?1 AND frame_key = ?2",
            [run, frame],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn assert_writer_requires_signed_apply(f: &Fixture, workflow: &str) {
    let original = fs::read_to_string(f.dir.path().join("trust.toml")).unwrap();
    let mut trust: toml::Table = toml::from_str(&original).unwrap();
    trust.remove("root_signatures");
    trust.remove("policy_admin_signatures");
    trust["workflows"]["develop_af_issue_rc1"]["allowed_ops"]
        .as_array_mut()
        .unwrap()
        .retain(|operation| operation.as_str() != Some(APPLY));
    f.sign_trust(&toml::to_string(&trust).unwrap());
    let pin = f.pin(workflow, true);
    let (run, status) = signed_start(f, &pin, 1);
    assert_eq!(
        status.unwrap()["reason"],
        af_connector::Error::PermitDenied.to_string()
    );
    assert_eq!(counts(f, &run), (3, 0, 0, 3));
    f.write("trust.toml", &original);
}

fn register_issue_reviewers(providers: &mut Value, env: &str, artifacts: &Path) {
    let writer = providers["codex_sol"].clone();
    for (alias, model, effort, ceiling) in [
        ("pi_kimi", "kimi-for-coding", "low", 1_000_000),
        ("codex_astra", "gpt-6.2-astra", "high", 2_000_000),
        ("codex_terra", "gpt-6.1-terra", "high", 2_000_000),
    ] {
        let mut route = writer.clone();
        route.as_object_mut().unwrap().remove("codex_implementer");
        if alias == "pi_kimi" {
            let mut binding = route.as_object_mut().unwrap().remove("codex").unwrap();
            binding["backend"] = json!(af_runner_pi::kimi::BACKEND);
            route["pi"] = json!({"binding": binding, "artifact_directory": artifacts});
            route["endpoint"]["path"] = json!("/v1/chat/completions");
            route["harness"]["protocol"] = json!(provider::pi_protocol().unwrap());
        } else {
            route["codex_artifact_directory"] = json!(artifacts);
        }
        bind_frozen_route(&mut route, alias, model, effort, env, ceiling);
        route["harness"]["result_schema"] = if alias == "codex_terra" {
            json!({"type":"object", "additionalProperties":false, "required":["accepted","reason"],
                "properties":{"accepted":{"type":"boolean"},"reason":{"type":"string"}}})
        } else {
            json!({"type":"object", "additionalProperties":false, "required":["blockers","summary"],
                "properties":{"blockers":{"type":"integer"},"summary":{"type":"string"}}})
        };
        providers[alias] = route;
    }
}

fn issue_review_turns(
    socket: &UnixListener,
    requirements: &[u8],
    accepted: bool,
) -> (String, String, Vec<String>) {
    let mut reviews = BTreeMap::new();
    for _ in 0..3 {
        let request =
            fixture_exchange(socket, |request| match request["model"].as_str().unwrap() {
                "kimi-for-coding" => pi_completion_with(&json!({"blockers":0,"summary":"bugs"})),
                "gpt-6.2-astra" => codex_completion_with(
                    "gpt-6.2-astra",
                    json!({"blockers":0,"summary":"correctness"}),
                ),
                "gpt-6.1-terra" => codex_completion_with(
                    "gpt-6.1-terra",
                    json!({"accepted":accepted,"reason":"fixture evaluation"}),
                ),
                model => panic!("unexpected issue review model {model}"),
            })
            .unwrap();
        let model = request["model"].as_str().unwrap();
        let pi = model == "kimi-for-coding";
        let messages = request[if pi { "messages" } else { "input" }]
            .as_array()
            .unwrap();
        let messages = if pi {
            &messages[1..]
        } else {
            messages.as_slice()
        };
        let contents = messages
            .iter()
            .map(|message| message["content"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(contents[2], "Read-only connector answered");
        if !pi {
            assert_eq!(request["reasoning"]["effort"], "high");
            assert_eq!(request["tools"], json!([]));
            assert_eq!(request["max_output_tokens"], 20);
        } else {
            assert_eq!(request["reasoning_effort"], "low");
            assert_eq!(request["max_tokens"], 20);
        }
        let expected_requirements = format!(
            "Context artifact requirements:\n{}",
            std::str::from_utf8(requirements).unwrap()
        );
        assert_eq!(contents.last().unwrap(), &expected_requirements);
        let input = contents[1].strip_prefix("Review input: ").unwrap();
        let mounts = if model == "gpt-6.1-terra" {
            assert_eq!(
                contents[0],
                "Reviewer role: Independent acceptance evaluator against issue requirements"
            );
            assert_eq!(contents.len(), 8);
            assert!(contents[3].contains("Bugs (0 blockers): bugs"));
            assert!(contents[3].contains("Correctness (0 blockers): correctness"));
            vec![
                contents[5]
                    .strip_prefix("Context artifact candidate_diff:\n")
                    .unwrap()
                    .to_owned(),
                contents[6]
                    .strip_prefix("Context artifact candidate_tree:\n")
                    .unwrap()
                    .to_owned(),
                input.to_owned(),
            ]
        } else {
            let (role, focus) = if pi {
                ("Bug and failure-mode reviewer", "bugs")
            } else {
                ("Contract, invariant, and security reviewer", "correctness")
            };
            assert_eq!(contents[0], format!("Reviewer role: {role}"));
            assert_eq!(
                serde_json::from_str::<Value>(input).unwrap(),
                json!({"focus":focus})
            );
            assert_eq!(contents[3], "Profile task exited with status 0");
            assert_eq!(contents.len(), 6);
            vec![
                contents[4]
                    .strip_prefix("Context artifact diff_patch:\n")
                    .unwrap()
                    .to_owned(),
            ]
        };
        assert!(reviews.insert(model.to_owned(), mounts).is_none());
    }
    (
        reviews.remove("kimi-for-coding").unwrap().remove(0),
        reviews.remove("gpt-6.2-astra").unwrap().remove(0),
        reviews.remove("gpt-6.1-terra").unwrap(),
    )
}

const RESTART_WORKFLOW: &str = r#"afl 1
import "@af/git@1" as git
workflow local_git_fixture {
  inputs { repo: git.RepoSlug within policy.allowed_repos, base_branch: git.Branch }
  limits { max_wall: 6m, max_active_wall: 5m }
  step wt = call git.checkout_worktree@1(repo: in.repo, branch: in.base_branch, issue_number: 1, timeout: 30s)
  let tail = wt.base_sha
  outputs { base: tail }
}
"#;

fn restart_source(workflow: &str) -> (Fixture, Repository, String) {
    let f = Fixture::new();
    let repo = Repository::new(&f);
    configure_host(&f, Some(&repo), false);
    sign_local_trust(&f, GIT_EXECUTION_EFFECTS);
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
    );
    f.write(
        "inputs.json",
        r#"{"repo":"local/example","base_branch":"main"}"#,
    );
    let pin = f.pin(workflow, true);
    fs::create_dir(f.dir.path().join("next")).unwrap();
    (f, repo, pin)
}

fn restart_fixture() -> (Fixture, Repository, String, String) {
    let (f, repo, pin) = restart_source(RESTART_WORKFLOW);
    let next_pin = restart_target_pin(
        &f,
        &RESTART_WORKFLOW.replace("let tail = wt.base_sha", "let tail = wt.empty_diff_digest"),
    );
    assert_ne!(next_pin, pin);
    (f, repo, pin, next_pin)
}

fn restart_target_pin(f: &Fixture, workflow: &str) -> String {
    f.write("next/pipeline.afl", workflow);
    f.json(&["pkg", "lock", "next/pipeline.afl"], 0, None);
    let next_pin = f.json(
        &[
            "pin",
            "next/pipeline.afl",
            "--env",
            "env.toml",
            "--trust",
            "trust.toml",
            "--policy",
            "policy.toml",
        ],
        0,
        None,
    );
    next_pin["pin_digest"].as_str().unwrap().to_owned()
}

fn stop_after_checkout_dispatch(f: &Fixture, pin: &str) -> (String, PathBuf) {
    let state = State(f.dir.path().join("state/afl"));
    fs::write(state.0.join("stop-after-local-checkout"), []).unwrap();
    let (run, _) = signed_start(f, pin, 99);
    let saved = state.store(false).ok().unwrap();
    let effects = saved.list_run_effects(&run).unwrap();
    let [effect] = effects.as_slice() else {
        panic!("expected only the checkout to have dispatched: {effects:?}");
    };
    assert_eq!(effect.state, EffectState::Reserved);
    let receipt = state
        .object(
            &format!(
                "local-receipt-{}",
                digest_name(&digest(run.as_bytes())).ok().unwrap()
            ),
            &effect.request.key.effect_id,
        )
        .ok()
        .unwrap();
    assert!(saved.list_checkpoints(&run).unwrap().is_empty());
    assert_eq!(counts(f, &run), (1, 0, 0, 0));
    (run, receipt)
}

fn start_with_durable_checkout(f: &Fixture, pin: &str) -> String {
    let (run, receipt) = stop_after_checkout_dispatch(f, pin);
    let state = State(f.dir.path().join("state/afl"));
    let mut saved = state.store(false).ok().unwrap();
    let request = saved.list_run_effects(&run).unwrap().pop().unwrap().request;
    // Settle the actual dispatch receipt without resuming the reducer to write
    // its structural checkpoint or to run any suffix.
    let value: Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    let result = af_contracts::canonical_json::canonicalize(&value).unwrap();
    saved
        .record_reconciliation(&request, &EffectState::Completed(result))
        .unwrap();
    fs::remove_file(receipt).unwrap();
    assert!(saved.list_checkpoints(&run).unwrap().is_empty());
    assert_eq!(counts(f, &run), (1, 0, 0, 1));
    run
}

fn assert_unresolved_checkout_stays_fenced(f: &Fixture, state: &State, pin: &str) {
    let (run, receipt) = stop_after_checkout_dispatch(f, pin);
    fs::remove_file(receipt).unwrap();
    let args = ["restart", "--pin", pin, "--from", &run];
    let restart = || {
        let refusal = f.json(&args, 3, None);
        assert!(
            refusal["error"].as_str().unwrap().contains("ambiguous"),
            "{refusal}"
        );
        let saved = state.store(false).ok().unwrap();
        let pending = saved.active_migration_for_source(&run).unwrap().unwrap();
        assert_eq!(pending.state, CutoverState::Reconciling);
        assert!(saved.run(&pending.target_run_id).unwrap().is_none());
        assert_eq!(
            saved.list_run_effects(&run).unwrap()[0].state,
            EffectState::Ambiguous
        );
        assert_eq!(counts(f, &run), (1, 0, 0, 0));
        pending
    };
    let first = restart();
    let retry = restart();
    assert_eq!(retry.migration_id, first.migration_id);
    assert_eq!(retry.target_run_id, first.target_run_id);
    assert_eq!(retry.fence_epoch, first.fence_epoch + 1);
    assert!(
        f.json(&["resume", &run], 3, None)["error"]
            .as_str()
            .unwrap()
            .contains("fenced")
    );
}

fn assert_inferred_checkout_restart(
    f: &Fixture,
    state: &State,
    run: &str,
    pin: &str,
    boundary: &str,
    outputs: Value,
    suffix_frame: Option<&str>,
) {
    let args = ["restart", "--pin", pin, "--from", run];
    let saved = state.store(false).ok().unwrap();
    let effects = saved.list_run_effects(run).unwrap();
    let frame = &effects[0].request.frame;
    let mut paid = saved.list_effective_paid_keys(run).unwrap();
    assert_eq!(paid.len(), 1);
    assert!(!paid[0].inherited);
    paid[0].inherited = true;
    drop(saved);

    fs::write(state.0.join("stop-after-cutover-reconciling"), []).unwrap();
    assert_eq!(f.run(&args, None).status.code(), Some(99));
    let saved = state.store(false).ok().unwrap();
    let pending = saved.active_migration_for_source(run).unwrap().unwrap();
    assert_eq!(pending.state, CutoverState::Reconciling);
    assert_eq!(pending.from_step, boundary);
    assert!(saved.checkpoint(run, frame).unwrap().is_none());
    assert!(saved.run(&pending.target_run_id).unwrap().is_none());
    drop(saved);
    assert!(
        f.json(&["resume", run], 3, None)["error"]
            .as_str()
            .unwrap()
            .contains("fenced")
    );

    let migrated = f.json(&args, 0, None);
    let target = pending.target_run_id.as_str();
    assert_eq!(migrated["target_run_id"], target);
    assert_eq!(migrated["migration_id"], pending.migration_id);
    assert_eq!(migrated["new_pin_digest"], pin);
    assert_eq!(migrated["from_step"], boundary);
    assert_eq!(
        migrated["verification"]["committed_prefix_steps"],
        json!(["wt"])
    );
    assert_eq!(
        migrated["verification"]["prefix_checkpoints_to_copy"],
        json!([frame.as_str()])
    );
    assert_eq!(migrated["copied_checkpoints"], 1);
    assert_eq!(migrated["inherited_paid_keys"], 1);
    let saved = state.store(false).ok().unwrap();
    let restored = saved.checkpoint(run, frame).unwrap().unwrap();
    assert_eq!(saved.checkpoint(target, frame).unwrap(), Some(restored));
    assert_eq!(saved.list_effective_paid_keys(target).unwrap(), paid);
    assert_eq!(counts(f, target), (0, 0, 0, 0));
    drop(saved);

    let completed = f.json(&["resume", target], 0, None);
    assert_eq!(completed["outputs"], outputs);
    assert_eq!(f.json(&args, 0, None), migrated);
    assert_eq!(f.json(&["resume", target], 0, None), completed);
    let saved = state.store(false).ok().unwrap();
    let target_effects = saved.list_run_effects(target).unwrap();
    let suffix_count = i64::from(suffix_frame.is_some());
    assert_eq!(counts(f, target), (suffix_count, 0, 0, suffix_count));
    assert_eq!(target_effects.len(), suffix_frame.iter().len());
    if let Some(frame) = suffix_frame {
        assert_eq!(target_effects[0].request.frame.as_str(), frame);
        assert!(matches!(target_effects[0].state, EffectState::Completed(_)));
    }
    assert_eq!(saved.migrations_for_source(run).unwrap().len(), 1);
    assert_eq!(saved.list_run_effects(run).unwrap(), effects);
    assert_eq!(counts(f, run), (1, 0, 0, 1));
    assert!(!f.dir.path().join("state/af/telemetry").exists());
}

fn assert_inferred_restart_rejects_changed_prefix(
    f: &Fixture,
    state: &State,
    run: &str,
    pin: &str,
    boundary: &str,
) {
    let args = ["restart", "--pin", pin, "--from", run];
    for count in 1..=2 {
        let error = f.json(&args, 3, None);
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("committed prefix diverged"),
            "{error}"
        );
        let saved = state.store(false).ok().unwrap();
        let migrations = saved.migrations_for_source(run).unwrap();
        assert_eq!(migrations.len(), count);
        for migration in migrations {
            assert_eq!(migration.from_step, boundary);
            assert_eq!(migration.state, CutoverState::AbortedUnfenced);
            assert!(saved.run(&migration.target_run_id).unwrap().is_none());
        }
        assert_eq!(counts(f, run), (1, 0, 0, 1));
    }
}

#[test]
fn restart_infers_binding_before_a_later_call() {
    let workflow = RESTART_WORKFLOW.replace(
        "  outputs { base: tail }",
        "  step suffix = call git.checkout_worktree@1(repo: in.repo, branch: in.base_branch, issue_number: 3, timeout: 30s)\n  outputs { base: tail, suffix: suffix.base_sha }",
    );
    let (f, repo, pin) = restart_source(&workflow);
    let state = State(f.dir.path().join("state/afl"));
    let changed = restart_target_pin(&f, &workflow.replace("wt.base_sha", "wt.empty_diff_digest"));
    let changed_run = start_with_durable_checkout(&f, &pin);
    assert_inferred_checkout_restart(
        &f,
        &state,
        &changed_run,
        &changed,
        "tail",
        json!({"base": digest(&[]), "suffix": repo.base}),
        Some("fk1:suffix"),
    );

    let unchanged_run = start_with_durable_checkout(&f, &pin);
    assert_inferred_checkout_restart(
        &f,
        &state,
        &unchanged_run,
        &pin,
        "tail",
        json!({"base": repo.base, "suffix": repo.base}),
        Some("fk1:suffix"),
    );

    let divergent = restart_target_pin(&f, &workflow.replace("issue_number: 1", "issue_number: 2"));
    let divergent_run = start_with_durable_checkout(&f, &pin);
    assert_inferred_restart_rejects_changed_prefix(&f, &state, &divergent_run, &divergent, "tail");
    assert_unresolved_checkout_stays_fenced(&f, &state, &pin);
    repo.assert_intact(&f);
}

#[test]
fn restart_infers_outputs_after_the_final_completed_call() {
    let workflow = RESTART_WORKFLOW.replace(
        "  let tail = wt.base_sha\n  outputs { base: tail }",
        "  outputs { base: wt.base_sha }",
    );
    let (f, repo, pin) = restart_source(&workflow);
    let state = State(f.dir.path().join("state/afl"));
    let run = start_with_durable_checkout(&f, &pin);
    let divergent = restart_target_pin(&f, &workflow.replace("issue_number: 1", "issue_number: 2"));
    let divergent_run = start_with_durable_checkout(&f, &pin);

    let offline = repo.path.with_extension("offline");
    fs::rename(&repo.path, &offline).unwrap();
    assert_inferred_checkout_restart(
        &f,
        &state,
        &run,
        &pin,
        "$outputs",
        json!({"base": repo.base}),
        None,
    );
    assert_inferred_restart_rejects_changed_prefix(
        &f,
        &state,
        &divergent_run,
        &divergent,
        "$outputs",
    );
    fs::rename(offline, &repo.path).unwrap();
    assert_unresolved_checkout_stays_fenced(&f, &state, &pin);
    repo.assert_intact(&f);
}

#[test]
fn restart_infers_past_a_completed_call_without_a_checkpoint() {
    let (f, repo, pin, _) = restart_fixture();
    let (run, _) = signed_start(&f, &pin, 0);
    let state = State(f.dir.path().join("state/afl"));
    let saved = state.store(false).ok().unwrap();
    let effect = saved.list_run_effects(&run).unwrap().pop().unwrap();
    assert!(matches!(effect.state, EffectState::Completed(_)));
    assert!(
        saved
            .checkpoint(&run, &effect.request.frame)
            .unwrap()
            .is_some()
    );
    // Recreate the interruption after durable completion but before the reducer
    // writes the call checkpoint or evaluates later workflow steps.
    store(&f)
        .execute("DELETE FROM checkpoints WHERE run_id = ?1", [&run])
        .unwrap();
    let offline = repo.path.with_extension("offline");
    fs::rename(&repo.path, &offline).unwrap();

    let args = ["restart", "--pin", &pin, "--from", &run];
    let migrated = f.json(&args, 0, None);
    assert_eq!(migrated["from_step"], "tail");
    assert_eq!(migrated["copied_checkpoints"], 1);
    let target = migrated["target_run_id"].as_str().unwrap();
    for _ in 0..2 {
        assert_eq!(f.json(&args, 0, None), migrated);
        assert_eq!(
            f.json(&["resume", target], 0, None)["outputs"]["base"],
            repo.base
        );
    }
    assert_eq!(saved.migrations_for_source(&run).unwrap().len(), 1);
    assert_eq!(saved.list_run_effects(&run).unwrap(), vec![effect]);
    assert_eq!(counts(&f, &run), (1, 0, 0, 1));
    assert_eq!(counts(&f, target), (0, 0, 0, 0));
    assert!(!f.dir.path().join("state/af/telemetry").exists());
    fs::rename(offline, &repo.path).unwrap();
    repo.assert_intact(&f);
}

#[test]
fn restart_keeps_the_fence_on_prefix_divergence_with_a_claimed_effect() {
    let (f, repo, pin, _) = restart_fixture();
    let workflow = fs::read_to_string(f.dir.path().join("next/pipeline.afl")).unwrap();
    let divergent_pin =
        restart_target_pin(&f, &workflow.replace("issue_number: 1", "issue_number: 2"));
    let state = State(f.dir.path().join("state/afl"));
    fs::write(state.0.join("stop-after-local-checkout"), []).unwrap();
    let (run, _) = signed_start(&f, &pin, 99);
    let mut saved = state.store(false).ok().unwrap();
    let effect = saved.list_run_effects(&run).unwrap().pop().unwrap().request;
    let receipt = state
        .object(
            &format!(
                "local-receipt-{}",
                digest_name(&digest(run.as_bytes())).ok().unwrap()
            ),
            &effect.key.effect_id,
        )
        .ok()
        .unwrap();
    let bytes = fs::read(&receipt).unwrap();
    fs::remove_file(&receipt).unwrap();
    let args = [
        "restart",
        "--pin",
        &divergent_pin,
        "--from",
        &run,
        "--step",
        "tail",
    ];
    fs::write(state.0.join("stop-after-cutover-reconciling"), []).unwrap();
    assert_eq!(f.run(&args, None).status.code(), Some(99));
    let initial = saved.active_migration_for_source(&run).unwrap().unwrap();

    for epoch in 1..=2 {
        let error = f.json(&args, 3, None);
        let message = error["error"].as_str().unwrap();
        assert!(message.contains("committed prefix diverged"), "{error}");
        assert!(
            message.contains("potentially launched effect is unresolved"),
            "{error}"
        );
        let current = saved.active_migration_for_source(&run).unwrap().unwrap();
        assert_eq!(current.state, CutoverState::Reconciling);
        assert_eq!(current.fence_epoch, initial.fence_epoch + epoch);
        assert_eq!(current.target_run_id, initial.target_run_id);
        assert_eq!(
            saved.effect(&effect.key).unwrap().unwrap().1,
            EffectState::Ambiguous
        );
        assert!(saved.run(&initial.target_run_id).unwrap().is_none());
        assert_eq!(counts(&f, &run), (1, 0, 0, 0));
        let wrong_pin = f.json(&["restart", "--pin", &pin, "--from", &run], 3, None);
        assert!(
            wrong_pin["error"]
                .as_str()
                .unwrap()
                .contains("recorded migration")
        );
        assert_eq!(
            saved.active_migration_for_source(&run).unwrap(),
            Some(current)
        );
    }
    assert!(
        abort_cutover(
            &mut saved,
            &initial.migration_id,
            &initial.fence_owner_id,
            initial.fence_epoch,
            "stale abort",
            now().ok().unwrap(),
        )
        .is_err()
    );
    assert!(
        f.json(&["resume", &run], 3, None)["error"]
            .as_str()
            .unwrap()
            .contains("fenced")
    );

    fs::write(receipt, bytes).unwrap();
    assert!(
        f.json(&args, 3, None)["error"]
            .as_str()
            .unwrap()
            .contains("committed prefix diverged")
    );
    assert_eq!(
        saved
            .migration(&initial.migration_id)
            .unwrap()
            .unwrap()
            .state,
        CutoverState::AbortedUnfenced
    );
    assert!(saved.run(&initial.target_run_id).unwrap().is_none());
    assert_eq!(counts(&f, &run), (1, 0, 0, 1));
    assert!(!f.dir.path().join("state/af/telemetry").exists());
    repo.assert_intact(&f);
}

#[test]
fn restart_aborts_after_unlaunched_reservation_without_dispatch() {
    use afl_engine::{
        migration::{RecoveryAction, abort_unlaunched_cutover, recover_migration},
        storage::RunFenceStatus,
    };

    let (f, repo, pin, next_pin) = restart_fixture();
    let state = State(f.dir.path().join("state/afl"));
    fs::write(state.0.join("stop-after-operation-reservation"), []).unwrap();
    let (run, _) = signed_start(&f, &pin, 99);
    let mut store = state.store(false).ok().unwrap();
    let effect = store.list_run_effects(&run).unwrap().pop().unwrap();
    assert_eq!(effect.state, EffectState::Reserved);
    assert!(
        store
            .checkpoint(&run, &effect.request.frame)
            .unwrap()
            .is_none()
    );

    let args = [
        "restart", "--pin", &next_pin, "--from", &run, "--step", "tail",
    ];
    fs::write(state.0.join("stop-after-cutover-pending"), []).unwrap();
    assert_eq!(f.run(&args, None).status.code(), Some(99));
    let pending = store.active_migration_for_source(&run).unwrap().unwrap();
    fs::write(state.0.join("stop-after-cutover-reconciling"), []).unwrap();
    assert_eq!(f.run(&args, None).status.code(), Some(99));
    let reconciling = store.active_migration_for_source(&run).unwrap().unwrap();
    assert_eq!(reconciling.state, CutoverState::Reconciling);
    assert_eq!(reconciling.migration_id, pending.migration_id);
    assert_eq!(reconciling.target_run_id, pending.target_run_id);
    assert!(abort_unlaunched_cutover(&mut store, &pending, now().ok().unwrap()).is_err());
    let refusal = f.json(&args, 3, None);
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("unlaunched effect reservation")
    );
    let aborted = store.migration(&pending.migration_id).unwrap().unwrap();
    assert_eq!(aborted.state, CutoverState::AbortedUnfenced);
    assert_eq!(aborted.fence_epoch, reconciling.fence_epoch + 1);
    assert_eq!(
        store.run_fence_status(&run).unwrap(),
        RunFenceStatus::Unfenced
    );
    assert!(store.run(&aborted.target_run_id).unwrap().is_none());
    assert_eq!(store.list_run_effects(&run).unwrap(), vec![effect.clone()]);
    assert_eq!(counts(&f, &run), (1, 0, 0, 0));
    assert_eq!(
        recover_migration(
            &mut store,
            &aborted.migration_id,
            "repeat",
            now().ok().unwrap()
        )
        .unwrap(),
        RecoveryAction::AlreadyAborted(aborted),
    );
    assert_eq!(
        f.json(&["resume", &run], 0, None)["outputs"]["base"],
        repo.base
    );
    f.json(&["resume", &run], 0, None);
    let completed = store.list_run_effects(&run).unwrap().pop().unwrap();
    assert_eq!(completed.request, effect.request);
    assert!(matches!(completed.state, EffectState::Completed(_)));
    assert_eq!(counts(&f, &run), (1, 0, 0, 1));
    repo.assert_intact(&f);
}

#[test]
fn restart_refuses_completed_suffix_without_publishing_target() {
    let (f, _repo, pin, next_pin) = restart_fixture();
    let (run, _) = signed_start(&f, &pin, 0);
    let args = ["restart", &run, "--pin", &next_pin, "--from", "wt"];
    let refusal = f.json(&args, 3, None);
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("checkpointed migration prefix")
    );
    let state = State(f.dir.path().join("state/afl"));
    let store = state.store(false).ok().unwrap();
    let migrations = store.migrations_for_source(&run).unwrap();
    assert_eq!(migrations.len(), 1);
    assert_eq!(migrations[0].state, CutoverState::AbortedUnfenced);
    assert!(store.run(&migrations[0].target_run_id).unwrap().is_none());
    assert_eq!(counts(&f, &run), (1, 0, 0, 1));
}

#[test]
fn restart_recovers_pending_and_reconciling_cutover_without_redispatch() {
    let (f, repo, pin, next_pin) = restart_fixture();
    let state = State(f.dir.path().join("state/afl"));
    fs::write(state.0.join("stop-after-local-checkout"), []).unwrap();
    let (run, _) = signed_start(&f, &pin, 99);
    assert_eq!(counts(&f, &run), (1, 0, 0, 0));
    let mut store = state.store(false).ok().unwrap();
    let effect = store.list_run_effects(&run).unwrap().pop().unwrap().request;
    let receipt = state
        .object(
            &format!(
                "local-receipt-{}",
                digest_name(&digest(run.as_bytes())).ok().unwrap()
            ),
            &effect.key.effect_id,
        )
        .ok()
        .unwrap();
    let saved = fs::read(&receipt).unwrap();
    fs::remove_file(&receipt).unwrap();

    let args = [
        "restart", "--pin", &next_pin, "--from", &run, "--step", "tail",
    ];
    fs::write(state.0.join("stop-after-cutover-pending"), []).unwrap();
    assert_eq!(f.run(&args, None).status.code(), Some(99));
    let pending = store.active_migration_for_source(&run).unwrap().unwrap();
    assert_eq!(pending.state, CutoverState::CutoverPending);
    assert_eq!(pending.old_pin_digest, pin);
    assert_eq!(pending.new_pin_digest, next_pin);
    let wrong_pin = f.json(&["restart", "--pin", &pin, "--from", &run], 3, None);
    assert!(
        wrong_pin["error"]
            .as_str()
            .unwrap()
            .contains("recorded migration")
    );
    let wrong = f.json(
        &["restart", &run, "--pin", &next_pin, "--from", "wt"],
        3,
        None,
    );
    assert!(
        wrong["error"]
            .as_str()
            .unwrap()
            .contains("recorded migration")
    );
    assert_eq!(
        store.active_migration_for_source(&run).unwrap(),
        Some(pending.clone())
    );

    fs::write(state.0.join("stop-after-cutover-reconciling"), []).unwrap();
    assert_eq!(f.run(&args, None).status.code(), Some(99));
    let reconciling = store.active_migration_for_source(&run).unwrap().unwrap();
    assert_eq!(reconciling.state, CutoverState::Reconciling);
    assert_eq!(reconciling.fence_epoch, pending.fence_epoch + 1);
    assert_eq!(reconciling.target_run_id, pending.target_run_id);
    let fenced = f.json(&["resume", &run], 3, None);
    assert!(fenced["error"].as_str().unwrap().contains("fenced"));
    assert!(
        abort_cutover(
            &mut store,
            &pending.migration_id,
            &pending.fence_owner_id,
            pending.fence_epoch,
            "stale abort",
            now().ok().unwrap(),
        )
        .is_err()
    );

    for _ in 0..2 {
        let unknown = f.json(&args, 3, None);
        assert!(
            unknown["error"].as_str().unwrap().contains("ambiguous"),
            "{unknown}"
        );
        assert!(store.run(&pending.target_run_id).unwrap().is_none());
        assert_eq!(
            store.effect(&effect.key).unwrap(),
            Some((effect.clone(), EffectState::Ambiguous))
        );
        assert_eq!(counts(&f, &run), (1, 0, 0, 0));
    }
    assert!(
        reconcile_effect(
            &mut store,
            &reconciling.migration_id,
            &reconciling.fence_owner_id,
            reconciling.fence_epoch,
            &effect,
            &EffectState::Completed(saved.clone()),
        )
        .is_err()
    );

    // Recover from the original receipt even though dispatch could no longer capture the branch.
    fs::write(&receipt, saved).unwrap();
    let offline = repo.path.with_extension("offline");
    fs::rename(&repo.path, &offline).unwrap();
    let migrated = f.json(&args, 0, None);
    assert_eq!(migrated["migration_id"], pending.migration_id);
    assert_eq!(migrated["target_run_id"], pending.target_run_id);
    assert_eq!(migrated["fence_epoch"], pending.fence_epoch + 4);
    assert_eq!(migrated["inherited_paid_keys"], 1);
    assert_eq!(migrated["copied_checkpoints"], 1);
    assert_eq!(f.json(&args, 0, None), migrated);
    assert_eq!(
        f.json(&["restart", "--pin", &next_pin, "--from", &run], 0, None),
        migrated,
    );
    let target = f.json(&["resume", &pending.target_run_id], 0, None);
    assert_eq!(target["outputs"]["base"], digest(&[]));
    assert_eq!(counts(&f, &run), (1, 0, 0, 1));
    assert_eq!(counts(&f, &pending.target_run_id), (0, 0, 0, 0));
    assert_eq!(store.migrations_for_source(&run).unwrap().len(), 1);
    fs::rename(offline, &repo.path).unwrap();
    repo.assert_intact(&f);
}
