use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::lang::lifecycle::local_git::{APPLY, CHECK, CHECKOUT, RELEASE, SEAL};
use afl_engine::publication::{Pin, Subject, inspect_diff};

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
    let (run, failed) = signed_start(&f, &pin, 3);
    let failed = failed.unwrap();
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("patch bytes differ")
    );
    assert_eq!(counts(&f, &run), (2, 0, 0, 1));
    let unknown = f.json(&["resume", &run], 3, None);
    assert!(unknown["error"].as_str().unwrap().contains("unresolved"));
    assert_eq!(counts(&f, &run), (2, 0, 0, 1));
    repo.assert_intact(&f);
    eprintln!("AFL_LOCAL_GIT mismatched_patch start_exit=3 resume_exit=3 {failed} {unknown}");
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

fn signed_codex_issue(review: bool, protected: bool, publication: Option<&str>) {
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
    execution["run_ceiling"] = json!({"cost_microusd": 2500000, "tokens": 200000});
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
        REFERENCE.to_owned()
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
            codex_completion_with(model, json!({"patch": patch}))
        })
        .unwrap();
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
        for request in [first, second, third] {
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
        (11, 888, 312, 11)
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
            decide_publication(&f, &run, &pin, step, &result, &gh_state, choice);
            if choice == "open_pr" {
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
    repo.assert_intact(&f);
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
) {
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
    let settled = f.json(
        &args,
        0,
        Some(&receipt(
            "principal:maintainer",
            &SigningKey::from_bytes(&[10; 32]),
        )),
    );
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
