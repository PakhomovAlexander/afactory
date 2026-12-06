use std::collections::BTreeMap;

use super::*;
use crate::lang::lifecycle::local_git::{CHECK, CHECKOUT, RELEASE, SEAL};

const REFERENCE: &str =
    include_str!("../../../../../../../docs/design/afl-v1/scenarios/af-dev-issue.afl");
const ENVIRONMENT: &str =
    include_str!("../../../../../../../docs/design/afl-v1/scenarios/afl.env.example.toml");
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
allowed_ops = ["{READ}", "{CHECKOUT}", "{SEAL}", "{RELEASE}", "{CHECK}", "{PROVIDER}", "{LOCAL}", "@af/review@1.evaluate_gate@1", "@af/review@1.verify_goal@1", "@af/git@1.open_pr@1"]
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
    if !require_confinement() {
        return;
    }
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
        let (run, status) = signed_start(&f, &pin, exit);
        let status = status.unwrap();
        let execution_id = format!("sha256:{}", run.strip_prefix("run-exec-").unwrap());
        let state = State(f.dir.path().join("state/afl"));
        let execution: Value =
            serde_json::from_str(&state.get("execution", &execution_id).ok().unwrap()).unwrap();
        let operations = execution["policy"]["operations"].as_object().unwrap();
        assert_eq!(operations.len(), 7);
        for operation in [
            READ,
            CHECKOUT,
            SEAL,
            CHECK,
            RELEASE,
            "@af/review@1.evaluate_gate@1",
            "@af/review@1.verify_goal@1",
        ] {
            assert_eq!(operations[operation]["kind"], "local");
        }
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
