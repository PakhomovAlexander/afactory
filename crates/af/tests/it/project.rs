//! ADR-0158 end to end: one Project per repository, its Workspaces, and `af project`.
//!
//! Two worktrees of one repository register one Project with two Workspaces, and `af project
//! show` answers the same from either; a shallow clone is refused with the way out; a repository
//! without commits registers nothing. Adopting a default Task Store changes none of its bytes.
//! `--workspace` plans exactly what the explicit `--state` and `--bindings` plan.
//! `af project workspace new|remove` create and retire Workspaces without a commit and without
//! removing a Store, and delivery registers the worktree it made. `--delete-worktree` compares a
//! worktree's index with its commit the way delivery does, refusing a staged or unmerged entry,
//! and its files through the committed capture, so a clean filter never runs, and an
//! undone `workspace new` deletes only the administrative entries whose `gitdir` names its path. `workspace new` fills its
//! worktree without a checkout, so a configured smudge filter never runs; it refuses a path inside
//! the checkout, another Workspace or af's state with exit 2, and every refusal leaves worktrees,
//! refs and directories as they were. An undo deletes the worktree's directory only while it
//! keeps its identity, holds only what the add wrote, its `.git` names this add's entry and its
//! index is unchanged, only the parents the command created, and the branch only at the commit it
//! was created at, and reports each entry it leaves alone, also when its final check fails. A
//! `--delete-worktree` records what it inspected before it moves anything, claims each directory
//! into a container of its own and acts only on identities its record holds: a removal whose
//! entry cannot go says where it remains, renamed or not, and a rerun finishes it from the
//! record, refusing while a `gitdir` cannot be read; a crash after any step is finished by the
//! rerun, which unregisters once, and re-checks the file system rather than trusting the step: a
//! checkout moved back out of its container is claimed again, and an entry locked, re-pointed or
//! without its `gitdir` survives with the Workspace registered, the entry checked before every
//! step's action so a checkout already claimed stays in its container; a replaced checkout, foreign content in a container and a
//! directory merely named like a container are kept and reported. The completed record outlives
//! the unregistration, so a crash on either side of it followed by a clean worktree at the same
//! path leaves that worktree untouched and one `WorkspaceRemoved@1`. A git that outlives its deadline fails the command and
//! leaves no child. The first `af task plan --workspace <checkout>` finds the checkout it
//! registers. No command writes inside a checkout, the Surveyor's (ADR-0159) included, and the
//! help answers in under 50 ms.
//!
//! Every test runs with its own `XDG_STATE_HOME`, so the Projects it registers are its own.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::schemas;

/// One machine: a private state home below a temporary root.
struct Machine {
    root: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("state")).unwrap();
        Self { root }
    }

    fn root(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path()).unwrap()
    }

    fn state_home(&self) -> PathBuf {
        self.root().join("state")
    }

    fn af(&self, directory: &Path, args: &[&str]) -> Output {
        crate::common::af()
            .current_dir(directory)
            .env("XDG_STATE_HOME", self.state_home())
            .env("AF_SELF_OFFLINE", "1")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    /// Run `af`, expect `code`, and return stdout.
    fn expect(&self, directory: &Path, args: &[&str], code: i32) -> String {
        let output = self.af(directory, args);
        let (stdout, stderr) = text(&output);
        assert_eq!(
            output.status.code(),
            Some(code),
            "af {args:?}\n{stdout}\n{stderr}"
        );
        stdout
    }

    fn json(&self, directory: &Path, args: &[&str]) -> Value {
        let stdout = self.expect(directory, args, 0);
        serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("not JSON: {stdout}"))
    }

    fn projects(&self) -> PathBuf {
        self.state_home().join("af").join("project")
    }
}

fn text(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A repository with two commits and a `.af/af.toml` that declares its name.
fn repository(root: &Path) -> PathBuf {
    let repo = root.join("fixture");
    std::fs::create_dir_all(repo.join(".af")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(
        repo.join(".af/af.toml"),
        "version = 2\n[project]\nname = \"fixture\"\nmin_af = \"0.1\"\n",
    )
    .unwrap();
    std::fs::write(repo.join("README.md"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("README.md"), "two\n").unwrap();
    git(&repo, &["commit", "-qam", "two"]);
    repo
}

/// What `af` derives, derived here from git alone.
fn expected_project_id(repo: &Path) -> String {
    let mut roots: Vec<String> = git(repo, &["rev-list", "--max-parents=0", "HEAD"])
        .lines()
        .map(str::to_string)
        .collect();
    roots.sort();
    let mut bytes = b"af/project-id@1\0".to_vec();
    bytes.extend_from_slice(roots.join(",").as_bytes());
    format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(&bytes))
    )
}

/// The default Task Store `af task` uses in `checkout` without `--state`.
fn default_store(machine: &Machine, checkout: &Path) -> PathBuf {
    let checkout = std::fs::canonicalize(checkout).unwrap();
    let digest = Sha256::digest(checkout.as_os_str().as_encoded_bytes());
    machine
        .state_home()
        .join("af/task/local")
        .join(&af_contracts::hex::encode(&digest)[..16])
}

/// Every file below `root` except git's own directory, with its bytes.
fn files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn workspace<'a>(document: &'a Value, label: &str) -> &'a Value {
    document["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|workspace| workspace["label"] == label)
        .unwrap_or_else(|| panic!("no Workspace {label} in {document}"))
}

fn labels(document: &Value) -> Vec<String> {
    document["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|workspace| workspace["label"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn two_worktrees_register_one_project_with_two_workspaces() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let second = machine.root().join("fixture-wt-second");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "second",
            second.to_str().unwrap(),
        ],
    );
    let before = (files(&repo), files(&second));

    let first = machine.json(&repo, &["project", "show", "--json"]);
    assert_eq!(labels(&first), ["fixture"]);
    machine.expect(&second, &["project", "show"], 0);
    let from_repo = machine.json(&repo, &["project", "show", "--json"]);
    let from_second = machine.json(&second, &["project", "show", "--json"]);
    assert_eq!(from_repo, from_second);
    let validator = schemas::validator("project-v1.json");
    for document in [&first, &from_repo] {
        schemas::valid(&validator, document);
    }

    let project_id = expected_project_id(&repo);
    assert_eq!(from_repo["project_id"], project_id.as_str());
    assert_eq!(
        from_repo["repository_id"],
        git(&repo, &["rev-list", "--max-parents=0", "HEAD"]).as_str()
    );
    assert_eq!(from_repo["name"], "fixture");
    assert_eq!(from_repo["min_af"], "0.1");
    let store = machine
        .projects()
        .join(project_id.trim_start_matches("sha256:"));
    assert_eq!(from_repo["store"], store.to_str().unwrap());
    assert!(store.join("events.sqlite").is_file() && store.join("cas").is_dir());
    assert_eq!(std::fs::read_dir(machine.projects()).unwrap().count(), 1);
    // The Store registry records the Project Store so the Storage Budget reaches it.
    let registry = std::fs::read_to_string(machine.state_home().join("af/stores.toml")).unwrap();
    assert!(registry.contains(store.to_str().unwrap()), "{registry}");
    assert!(registry.contains("kind = \"project\""), "{registry}");

    assert_eq!(labels(&from_repo), ["fixture", "fixture-wt-second"]);
    for (label, checkout) in [("fixture", &repo), ("fixture-wt-second", &second)] {
        let entry = workspace(&from_repo, label);
        assert_eq!(entry["origin"], "adopted");
        assert_eq!(entry["path"], checkout.to_str().unwrap());
        assert_eq!(
            entry["state"],
            default_store(&machine, checkout).to_str().unwrap()
        );
    }

    // The same Project in text, from either worktree.
    for checkout in [&repo, &second] {
        let shown = machine.expect(checkout, &["project", "show"], 0);
        assert!(
            shown.starts_with(&format!("Project {project_id}\n")),
            "{shown}"
        );
        assert!(shown.contains("2 Workspaces"), "{shown}");
        assert!(shown.contains("this checkout"), "{shown}");
    }
    let listed = machine.json(&second, &["project", "workspaces", "--json"]);
    schemas::valid(&schemas::validator("project-workspaces-v1.json"), &listed);
    assert_eq!(listed["workspaces"], from_repo["workspaces"]);

    // The records hold no path: only IDs, labels and origins.
    let workspaces = std::fs::read_to_string(store.join("workspaces.toml")).unwrap();
    assert!(workspaces.contains(repo.to_str().unwrap()), "{workspaces}");
    let log = rusqlite::Connection::open(store.join("events.sqlite")).unwrap();
    let payloads: Vec<String> = log
        .prepare("SELECT payload FROM events ORDER BY sequence")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(payloads.len(), 3, "{payloads:?}");
    for payload in &payloads {
        assert!(
            !payload.contains(machine.root().to_str().unwrap()),
            "{payload}"
        );
    }
    // Nothing was written inside either checkout.
    assert_eq!((files(&repo), files(&second)), before);
}

#[test]
fn a_shallow_clone_is_refused_and_a_repository_without_commits_registers_nothing() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let shallow = machine.root().join("shallow");
    git(
        &machine.root(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &format!("file://{}", repo.display()),
            shallow.to_str().unwrap(),
        ],
    );
    let refused = machine.af(&shallow, &["project", "show"]);
    let (_, stderr) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("git fetch --unshallow"), "{stderr}");
    let refused = machine.af(&shallow, &["project", "show", "--json"]);
    let document: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(document["schema"], "af/error@2");
    assert!(
        document["error"]
            .as_str()
            .unwrap()
            .contains("git fetch --unshallow")
    );

    // A command that registers lazily warns once and keeps its own exit code: a plan of an
    // absent Task file fails the same way inside and outside a repository.
    let elsewhere = machine.root().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let plan = ["task", "plan", "--file", "absent.json"];
    let outside = machine.af(&elsewhere, &plan);
    let lazily = machine.af(&shallow, &plan);
    let (_, stderr) = text(&lazily);
    assert_eq!(lazily.status.code(), outside.status.code(), "{stderr}");
    assert_eq!(
        stderr.matches("git fetch --unshallow").count(),
        1,
        "{stderr}"
    );
    assert!(!machine.projects().exists());

    let empty = machine.root().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    git(&empty, &["init", "-q", "-b", "main"]);
    let refused = machine.af(&empty, &["project", "show"]);
    let (_, stderr) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("no commit"), "{stderr}");
    let lazily = machine.af(&empty, &plan);
    let (_, stderr) = text(&lazily);
    assert_eq!(lazily.status.code(), outside.status.code(), "{stderr}");
    assert!(!stderr.contains("Project"), "{stderr}");
    assert!(!machine.projects().exists());
    assert!(files(&empty).is_empty());
}

#[test]
fn adopting_an_existing_default_store_changes_no_byte_of_it() {
    let machine = Machine::new();
    let (repo, _) = crate::task_gc::fixture(&machine.root());
    machine.expect(
        &repo,
        &["task", "plan", "--file", "gc-older.json", "--json"],
        0,
    );
    let store = default_store(&machine, &repo);
    assert!(store.join("events.sqlite").is_file());
    // As if the Store predated Projects: no Project Store, no registration.
    std::fs::remove_dir_all(machine.projects()).unwrap();
    let before = files(&store);

    let shown = machine.json(&repo, &["project", "show", "--json"]);
    let adopted = workspace(&shown, "repo");
    assert_eq!(adopted["origin"], "adopted");
    assert_eq!(adopted["state"], store.to_str().unwrap());
    assert_eq!(files(&store), before);
}

#[test]
fn a_task_planned_with_a_workspace_equals_one_planned_with_the_explicit_flags() {
    let machine = Machine::new();
    let (repo, _) = crate::task_gc::fixture(&machine.root());
    let created = machine.json(
        &repo,
        &["project", "workspace", "new", "research", "--json"],
    );
    schemas::valid(&schemas::validator("project-workspaces-v1.json"), &created);
    let research = workspace(&created, "research").clone();
    let worktree = PathBuf::from(research["path"].as_str().unwrap());
    let state = PathBuf::from(research["state"].as_str().unwrap());
    let bindings = PathBuf::from(research["bindings"].as_str().unwrap());
    let tasks = PathBuf::from(research["tasks"].as_str().unwrap());
    let file = tasks.join("gc-older.json");
    std::fs::copy(repo.join("gc-older.json"), &file).unwrap();
    let file = file.to_str().unwrap();

    let by_label = machine.json(
        &worktree,
        &[
            "task",
            "plan",
            "--workspace",
            "research",
            "--file",
            file,
            "--json",
        ],
    );
    assert!(
        state.join("events.sqlite").is_file(),
        "the Workspace's Store"
    );
    let shown = machine.json(
        &worktree,
        &[
            "task",
            "show",
            "gc-older",
            "--workspace",
            "research",
            "--json",
        ],
    );
    assert_eq!(shown["revision_id"], by_label["revision_id"]);
    // The same plan again, by the explicit paths, in a Store at the same path.
    std::fs::rename(&state, state.with_file_name("state-by-label")).unwrap();
    let explicit = machine.json(
        &worktree,
        &[
            "task",
            "plan",
            "--state",
            state.to_str().unwrap(),
            "--bindings",
            bindings.to_str().unwrap(),
            "--file",
            file,
            "--json",
        ],
    );
    let recorded = |state: &Path, document: &Value| -> (Value, Value) {
        let cas = af_store::Cas::open_existing(state.join("cas")).unwrap();
        let revision = cas
            .get_json(document["revision_id"].as_str().unwrap())
            .unwrap()["payload"]
            .clone();
        let adapter = cas
            .get_json(revision["provenance"]["adapter_id"].as_str().unwrap())
            .unwrap();
        (revision, adapter)
    };
    let (by_label_revision, by_label_adapter) =
        recorded(&state.with_file_name("state-by-label"), &by_label);
    let (explicit_revision, explicit_adapter) = recorded(&state, &explicit);
    // Two plans differ only by the wall-clock deadline each computed when it ran, and by the
    // identities derived from it; every captured input, the bindings (in the authority) and the
    // compiled plan are the same.
    let deadline = |revision: &Value| revision["limits"]["deadline_unix_ms"].as_u64().unwrap();
    assert!(deadline(&by_label_revision).abs_diff(deadline(&explicit_revision)) < 60_000);
    let timeless = |value: &Value, pointers: &[&str]| {
        let mut value = value.clone();
        for pointer in pointers {
            let (parent, key) = pointer.rsplit_once('/').unwrap();
            value
                .pointer_mut(parent)
                .and_then(Value::as_object_mut)
                .unwrap()
                .remove(key)
                .unwrap_or_else(|| panic!("{pointer}"));
        }
        value
    };
    let revision_volatile = ["/limits/deadline_unix_ms", "/provenance/adapter_id"];
    assert_eq!(
        timeless(&by_label_revision, &revision_volatile),
        timeless(&explicit_revision, &revision_volatile)
    );
    assert_eq!(
        by_label_adapter["source_adapter_id"],
        explicit_adapter["source_adapter_id"]
    );
    let plan_volatile = [
        "/plan/task_revision_id",
        "/plan/compiled_graph_id",
        "/plan/limits/deadline_unix_ms",
    ];
    assert_eq!(
        timeless(&by_label, &plan_volatile)["plan"],
        timeless(&explicit, &plan_volatile)["plan"]
    );
    assert_eq!(by_label["graph"], explicit["graph"]);
    assert_eq!(
        by_label["selection"]["assessment"],
        explicit["selection"]["assessment"]
    );
    // The bindings were applied: without them the authority is another one.
    std::fs::rename(&state, state.with_file_name("state-explicit")).unwrap();
    let unbound = machine.json(
        &worktree,
        &[
            "task",
            "plan",
            "--state",
            state.to_str().unwrap(),
            "--file",
            file,
            "--json",
        ],
    );
    let (unbound_revision, _) = recorded(&state, &unbound);
    assert_ne!(
        unbound_revision["authority"]["policy_id"],
        by_label_revision["authority"]["policy_id"]
    );

    let both = machine.af(
        &worktree,
        &[
            "task",
            "plan",
            "--workspace",
            "research",
            "--state",
            "/tmp/x",
            "--file",
            file,
        ],
    );
    assert_eq!(both.status.code(), Some(2), "{:?}", text(&both));
    let both = machine.af(
        &worktree,
        &[
            "task",
            "list",
            "--workspace",
            "research",
            "--state",
            "/tmp/x",
        ],
    );
    assert_eq!(both.status.code(), Some(2), "{:?}", text(&both));
    let unknown = machine.af(&worktree, &["task", "list", "--workspace", "nobody"]);
    let (_, stderr) = text(&unknown);
    assert_eq!(unknown.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("af project workspaces"), "{stderr}");
}

#[test]
fn workspace_new_creates_a_worktree_a_branch_and_a_directory_and_commits_nothing() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let commits = git(&repo, &["rev-list", "--all", "--count"]);
    let before = files(&repo);

    let created = machine.expect(&repo, &["project", "workspace", "new", "research"], 0);
    assert!(
        created.starts_with("created Workspace research\n"),
        "{created}"
    );
    let worktree = machine.root().join("fixture-wt-research");
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "af/research"
    );
    assert_eq!(git(&repo, &["rev-list", "--all", "--count"]), commits);
    assert_eq!(files(&repo), before);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let directory = store.join("workspaces/research");
    assert!(directory.join("state").is_dir());
    assert_eq!(
        std::fs::read_dir(directory.join("state")).unwrap().count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(directory.join("tasks")).unwrap().count(),
        0
    );
    let template = std::fs::read_to_string(directory.join("bindings.toml")).unwrap();
    assert!(
        template.contains("schema = \"af.task-bindings/1\""),
        "{template}"
    );
    assert!(template.contains("[providers]"), "{template}");
    let parsed: toml::Value = toml::from_str(&template).unwrap();
    assert_eq!(parsed["providers"].as_table().unwrap().len(), 0);

    let listed = machine.json(&worktree, &["project", "workspaces", "--json"]);
    let research = workspace(&listed, "research");
    assert_eq!(research["origin"], "created");
    assert_eq!(research["path"], worktree.to_str().unwrap());
    assert_eq!(research["state"], directory.join("state").to_str().unwrap());
    assert_eq!(
        research["bindings"],
        directory.join("bindings.toml").to_str().unwrap()
    );
    assert_eq!(research["tasks"], directory.join("tasks").to_str().unwrap());

    // An existing label, path or branch is refused, and nothing is made.
    let taken = machine.af(&repo, &["project", "workspace", "new", "research"]);
    assert_eq!(taken.status.code(), Some(1));
    std::fs::create_dir_all(machine.root().join("occupied")).unwrap();
    let occupied = machine.af(
        &repo,
        &[
            "project",
            "workspace",
            "new",
            "spike",
            "--path",
            "../occupied",
        ],
    );
    assert_eq!(occupied.status.code(), Some(1), "{:?}", text(&occupied));
    let branch = machine.af(
        &repo,
        &["project", "workspace", "new", "spike", "--branch", "main"],
    );
    let (_, stderr) = text(&branch);
    assert_eq!(branch.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("already exists"), "{stderr}");
    assert!(!store.join("workspaces/spike").exists());
    assert!(!machine.root().join("fixture-wt-spike").exists());
    let bad = machine.af(&repo, &["project", "workspace", "new", "../escape"]);
    assert_eq!(bad.status.code(), Some(2), "a label is a safe name");

    // Explicit flags: another branch, from the first commit, at another path.
    let first = git(&repo, &["rev-list", "--max-parents=0", "HEAD"]);
    machine.expect(
        &repo,
        &[
            "project",
            "workspace",
            "new",
            "spike",
            "--branch",
            "agent/spike",
            "--from",
            &first,
            "--path",
            "../spike",
        ],
        0,
    );
    let spike = machine.root().join("spike");
    assert_eq!(git(&spike, &["rev-parse", "HEAD"]), first);
    assert_eq!(
        git(&spike, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "agent/spike"
    );
}

#[test]
fn workspace_remove_keeps_a_store_with_an_uncollected_task_and_names_task_gc() {
    let machine = Machine::new();
    let (repo, _) = crate::task_gc::fixture(&machine.root());
    let created = machine.json(
        &repo,
        &["project", "workspace", "new", "research", "--json"],
    );
    let research = workspace(&created, "research").clone();
    let worktree = PathBuf::from(research["path"].as_str().unwrap());
    let state = PathBuf::from(research["state"].as_str().unwrap());
    let done = machine.json(
        &worktree,
        &[
            "task",
            "start",
            "--execute",
            "--workspace",
            "research",
            "--file",
            "gc-older.json",
            "--json",
        ],
    );
    assert_eq!(done["result"]["acceptance"], "satisfied", "{done}");
    let kept = files(&state);

    let removed = machine.expect(&repo, &["project", "workspace", "remove", "research"], 0);
    assert!(removed.contains("removed Workspace research"), "{removed}");
    assert!(removed.contains("gc-older"), "{removed}");
    assert!(removed.contains("af task gc"), "{removed}");
    assert_eq!(files(&state), kept, "the Store is left as it was");
    assert!(
        worktree.is_dir(),
        "the worktree stays without --delete-worktree"
    );
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["repo"]);
    let unknown = machine.af(&repo, &["project", "workspace", "remove", "research"]);
    assert_eq!(unknown.status.code(), Some(1));

    // --delete-worktree removes a clean worktree, keeps the branch, and refuses a dirty one.
    machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    let spike = machine.root().join("repo-wt-spike");
    std::fs::write(spike.join("scratch.txt"), "work in progress\n").unwrap();
    let dirty = machine.af(
        &repo,
        &[
            "project",
            "workspace",
            "remove",
            "spike",
            "--delete-worktree",
        ],
    );
    let (_, stderr) = text(&dirty);
    assert_eq!(dirty.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("nothing was changed"), "{stderr}");
    assert!(stderr.contains("at `scratch.txt`"), "{stderr}");
    assert!(spike.join("scratch.txt").is_file());
    // Claimed, judged and put back: no container and no removal record is left.
    assert!(named(&machine.root(), "repo-wt-spike.af-removing-").is_empty());
    assert!(!project_store(&machine, &repo).join("removals").exists());
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert!(labels(&listed).contains(&"spike".to_string()));
    std::fs::remove_file(spike.join("scratch.txt")).unwrap();
    let gone = machine.expect(
        &repo,
        &[
            "project",
            "workspace",
            "remove",
            "spike",
            "--delete-worktree",
        ],
        0,
    );
    assert!(gone.contains("removed the worktree"), "{gone}");
    assert!(!spike.exists());
    git(&repo, &["rev-parse", "--verify", "refs/heads/af/spike"]);
}

#[test]
fn workspace_add_adopts_a_checkout_of_this_project_and_refuses_another() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let hand_made = machine.root().join("workstreams/research");
    for directory in ["state", "tasks"] {
        std::fs::create_dir_all(hand_made.join(directory)).unwrap();
    }
    std::fs::write(
        hand_made.join("bindings.toml"),
        "schema = \"af.task-bindings/1\"\n",
    )
    .unwrap();
    let worktree = machine.root().join("fixture-wt-research");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "research",
            worktree.to_str().unwrap(),
        ],
    );
    let added = machine.json(
        &repo,
        &[
            "project",
            "workspace",
            "add",
            worktree.to_str().unwrap(),
            "--label",
            "research",
            "--state",
            hand_made.join("state").to_str().unwrap(),
            "--bindings",
            hand_made.join("bindings.toml").to_str().unwrap(),
            "--tasks",
            hand_made.join("tasks").to_str().unwrap(),
            "--json",
        ],
    );
    let research = workspace(&added, "research");
    assert_eq!(research["origin"], "adopted");
    assert_eq!(research["state"], hand_made.join("state").to_str().unwrap());
    let again = machine.af(
        &repo,
        &["project", "workspace", "add", worktree.to_str().unwrap()],
    );
    let (_, stderr) = text(&again);
    assert_eq!(again.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("already the Workspace `research`"),
        "{stderr}"
    );

    let other = machine.root().join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    git(
        &other,
        &["commit", "-q", "--allow-empty", "-m", "unrelated"],
    );
    let refused = machine.af(
        &repo,
        &["project", "workspace", "add", other.to_str().unwrap()],
    );
    let (_, stderr) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(&expected_project_id(&repo)), "{stderr}");
    assert!(stderr.contains(&expected_project_id(&other)), "{stderr}");
}

#[test]
fn delivery_registers_the_worktree_it_created_and_its_receipt_is_unchanged() {
    let machine = Machine::new();
    let (repo, _) = crate::task_gc::fixture(&machine.root());
    machine.expect(&repo, &["project", "workspace", "new", "research"], 0);
    let done = machine.json(
        &repo,
        &[
            "task",
            "start",
            "--execute",
            "--workspace",
            "research",
            "--file",
            "gc-older.json",
            "--json",
        ],
    );
    assert_eq!(done["result"]["acceptance"], "satisfied", "{done}");
    let delivered = machine.root().join("delivered");
    let output = machine.af(
        &repo,
        &[
            "task",
            "deliver",
            "gc-older",
            "--workspace",
            "research",
            "--branch",
            "af/gc-older",
            "--worktree",
            delivered.to_str().unwrap(),
            "--confirm",
            "gc-older",
            "--json",
        ],
    );
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(0), "{stdout}\n{stderr}");
    assert_eq!(stdout.lines().count(), 1, "one receipt: {stdout}");
    let receipt: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(receipt["schema"], "af/task-delivery@1");
    let keys: Vec<&String> = receipt.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "schema",
            "delivery_id",
            "task_id",
            "result_id",
            "source_snapshot_id",
            "derived_snapshot_id",
            "target",
            "outcome",
            "ignored_paths",
            "remote_actions"
        ]
    );
    assert_eq!(receipt["target"]["worktree"], delivered.to_str().unwrap());

    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    let entry = workspace(&listed, "gc-older");
    assert_eq!(entry["origin"], "delivered");
    assert_eq!(entry["path"], delivered.to_str().unwrap());
    assert_eq!(
        entry["state"],
        default_store(&machine, &delivered).to_str().unwrap()
    );
    assert!(entry.get("bindings").is_none());
}

/// The best of several runs, so a loaded machine does not decide the answer.
fn fastest(machine: &Machine, args: &[&str]) -> std::time::Duration {
    let directory = machine.root();
    (0..10)
        .map(|_| {
            let started = std::time::Instant::now();
            let output = machine.af(&directory, args);
            let elapsed = started.elapsed();
            assert!(output.status.success(), "{:?}", text(&output));
            elapsed
        })
        .min()
        .unwrap()
}

#[test]
fn af_help_and_af_project_help_answer_in_under_50_ms() {
    let machine = Machine::new();
    for args in [["--help"].as_slice(), ["project", "--help"].as_slice()] {
        let elapsed = fastest(&machine, args);
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "af {args:?} took {elapsed:?}"
        );
    }
    assert!(!machine.projects().exists(), "help registers nothing");
}

/// What a refusal of `workspace new` must leave as it found: the worktrees, every ref, the
/// Project Store's Workspace directories, and the checkout's files.
#[derive(Debug, PartialEq, Eq)]
struct RepositoryState {
    worktrees: String,
    refs: String,
    directories: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

fn repository_state(machine: &Machine, repo: &Path) -> RepositoryState {
    let directories = std::fs::read_dir(machine.projects())
        .map(|stores| {
            let mut found: Vec<PathBuf> = stores
                .flat_map(|store| {
                    std::fs::read_dir(store.unwrap().path().join("workspaces"))
                        .into_iter()
                        .flatten()
                        .map(|entry| entry.unwrap().path())
                })
                .collect();
            found.sort();
            found
        })
        .unwrap_or_default();
    RepositoryState {
        worktrees: git(repo, &["worktree", "list", "--porcelain"]),
        refs: git(repo, &["for-each-ref"]),
        directories,
        files: files(repo),
    }
}

/// Every file below `root` by its path relative to `root`, with its bytes.
fn relative_files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    files(root)
        .into_iter()
        .map(|(path, bytes)| (path.strip_prefix(root).unwrap().to_path_buf(), bytes))
        .collect()
}

#[test]
fn workspace_new_writes_the_commits_tree_without_running_a_checkout_filter() {
    use std::os::unix::fs::PermissionsExt;
    let machine = Machine::new();
    let repo = repository(&machine.root());
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=marker\n").unwrap();
    std::fs::write(repo.join("data.txt"), "filtered on checkout\n").unwrap();
    std::fs::write(repo.join("run.sh"), "#!/bin/sh\necho run\n").unwrap();
    std::fs::set_permissions(repo.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("README.md", repo.join("link")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "attributes"]);
    // The filter is the checkout's own configuration: any checkout of `data.txt` runs it.
    let marker = machine.root().join("smudged");
    git(
        &repo,
        &[
            "config",
            "filter.marker.smudge",
            &format!("touch '{}' && cat", marker.display()),
        ],
    );
    let control = machine.root().join("control");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            control.to_str().unwrap(),
        ],
    );
    assert!(
        marker.is_file(),
        "the fixture's filter runs on a git checkout"
    );
    git(&repo, &["worktree", "remove", control.to_str().unwrap()]);
    std::fs::remove_file(&marker).unwrap();

    machine.expect(&repo, &["project", "workspace", "new", "filtered"], 0);
    let worktree = machine.root().join("fixture-wt-filtered");
    assert!(
        !marker.exists(),
        "workspace new ran the checkout's smudge filter"
    );
    assert_eq!(relative_files(&worktree), relative_files(&repo));
    let mode = std::fs::metadata(worktree.join("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "the executable bit of the commit");
    assert_eq!(
        std::fs::read_link(worktree.join("link")).unwrap(),
        Path::new("README.md")
    );
    assert_eq!(
        git(&worktree, &["rev-parse", "HEAD^{tree}"]),
        git(&repo, &["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(git(&worktree, &["status", "--porcelain"]), "");
    assert!(!marker.exists());
}

#[test]
fn workspace_remove_delete_worktree_compares_through_the_capture_and_runs_no_clean_filter() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=marker\n").unwrap();
    std::fs::write(repo.join("data.txt"), "cleaned on hashing\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "attributes"]);
    // The filter is the checkout's own configuration: git runs it whenever it hashes `data.txt`
    // from the worktree, as `git worktree remove` does to decide whether a worktree is clean.
    let marker = machine.root().join("cleaned");
    git(
        &repo,
        &[
            "config",
            "filter.marker.clean",
            &format!("touch '{}' && cat", marker.display()),
        ],
    );
    git(&repo, &["hash-object", "--path", "data.txt", "data.txt"]);
    assert!(
        marker.is_file(),
        "the fixture's clean filter runs on hashing"
    );
    std::fs::remove_file(&marker).unwrap();
    let entries = || {
        let mut names: Vec<String> = std::fs::read_dir(repo.join(".git/worktrees"))
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    };

    machine.expect(&repo, &["project", "workspace", "new", "clean"], 0);
    machine.expect(&repo, &["project", "workspace", "new", "dirty"], 0);
    let clean = machine.root().join("fixture-wt-clean");
    let dirty = machine.root().join("fixture-wt-dirty");
    assert_eq!(entries(), ["fixture-wt-clean", "fixture-wt-dirty"]);

    // A clean worktree goes with its own administrative entry, and nothing else.
    let removed = machine.expect(
        &repo,
        &[
            "project",
            "workspace",
            "remove",
            "clean",
            "--delete-worktree",
        ],
        0,
    );
    assert!(
        removed.contains(&format!("removed the worktree {}", clean.display())),
        "{removed}"
    );
    assert!(!clean.exists());
    assert_eq!(entries(), ["fixture-wt-dirty"]);
    assert!(
        !git(&repo, &["worktree", "list", "--porcelain"]).contains("fixture-wt-clean"),
        "git still lists the removed worktree"
    );
    git(&repo, &["rev-parse", "--verify", "refs/heads/af/clean"]);
    assert!(!marker.exists(), "--delete-worktree ran the clean filter");

    // A changed tracked file, a changed mode and an untracked file each make a worktree dirty:
    // refused with the first differing path, and nothing changes.
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    for (change, path) in [
        ("content", "data.txt"),
        ("mode", "README.md"),
        ("untracked", "new.txt"),
    ] {
        let mode = |mode: u32| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dirty.join("README.md"),
                std::fs::Permissions::from_mode(mode),
            )
            .unwrap();
        };
        match change {
            "content" => std::fs::write(dirty.join("data.txt"), "changed\n").unwrap(),
            "mode" => mode(0o755),
            _ => std::fs::write(dirty.join("new.txt"), "untracked\n").unwrap(),
        }
        let before = files(&dirty);
        let refused = machine.af(
            &repo,
            &[
                "project",
                "workspace",
                "remove",
                "dirty",
                "--delete-worktree",
            ],
        );
        let (_, stderr) = text(&refused);
        assert_eq!(refused.status.code(), Some(1), "{change}: {stderr}");
        assert!(
            stderr.contains(&format!("at `{path}`")),
            "{change}: {stderr}"
        );
        assert!(stderr.contains("nothing was changed"), "{change}: {stderr}");
        assert_eq!(files(&dirty), before, "{change}");
        assert_eq!(entries(), ["fixture-wt-dirty"], "{change}");
        assert_eq!(
            machine.json(&repo, &["project", "workspaces", "--json"]),
            listed,
            "{change}"
        );
        assert!(
            !marker.exists(),
            "{change}: the refusal ran the clean filter"
        );
        // Undo this change by hand, never through git, so the next case changes one thing only.
        std::fs::write(dirty.join("data.txt"), "cleaned on hashing\n").unwrap();
        mode(0o644);
    }
}

#[test]
fn a_delete_worktree_whose_entry_cannot_go_keeps_the_workspace_and_a_rerun_finishes_it() {
    use std::os::unix::fs::PermissionsExt;
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    let spike = machine.root().join("fixture-wt-spike");
    let worktrees = repo.join(".git/worktrees");
    let entry = worktrees.join("fixture-wt-spike");
    let remove = [
        "project",
        "workspace",
        "remove",
        "spike",
        "--delete-worktree",
    ];
    let mode = |mode: u32| {
        std::fs::set_permissions(&worktrees, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    // The worktree is clean, so its directory goes; its entry cannot once `worktrees/` is
    // read-only, and the message says exactly that.
    mode(0o555);
    let partial = machine.af(&repo, &remove);
    let (_, stderr) = text(&partial);
    assert_eq!(partial.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "removed the worktree {}; its administrative entry {} remains: Permission denied (os \
             error 13); fix it and run the command again",
            spike.display(),
            entry.display()
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("nothing was changed"), "{stderr}");
    assert!(!spike.exists());
    assert_eq!(administrative_entries(&repo), ["fixture-wt-spike"]);
    assert!(entry.join("gitdir").is_file());
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert!(labels(&listed).contains(&"spike".to_string()), "{listed}");

    // Once fixed, the same command removes the entry that still names the checkout and
    // unregisters.
    mode(0o755);
    let finished = machine.expect(&repo, &remove, 0);
    assert!(finished.contains("removed Workspace spike"), "{finished}");
    assert!(
        finished.contains(&format!(
            "the worktree {} was already gone; removed its administrative entry {}; its branch \
             is kept",
            spike.display(),
            entry.display()
        )),
        "{finished}"
    );
    assert!(administrative_entries(&repo).is_empty());
    assert!(!git(&repo, &["worktree", "list", "--porcelain"]).contains("fixture-wt-spike"));
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["fixture"]);
    git(&repo, &["rev-parse", "--verify", "refs/heads/af/spike"]);

    // A checkout gone without an entry naming it is unregistered and reported gone.
    machine.expect(&repo, &["project", "workspace", "new", "gone"], 0);
    let gone = machine.root().join("fixture-wt-gone");
    std::fs::remove_dir_all(&gone).unwrap();
    git(&repo, &["worktree", "prune"]);
    let removed = machine.expect(
        &repo,
        &[
            "project",
            "workspace",
            "remove",
            "gone",
            "--delete-worktree",
        ],
        0,
    );
    assert!(
        removed.contains(&format!(
            "the worktree {} is already gone; its branch is kept",
            gone.display()
        )),
        "{removed}"
    );
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["fixture"]);
}

#[test]
fn workspace_new_refuses_a_path_inside_the_checkout_a_workspace_or_afs_state() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "workspace", "new", "research"], 0);
    let research = machine.root().join("fixture-wt-research");
    let inside_state = machine.state_home().join("af/worktree");
    let before = repository_state(&machine, &repo);
    let research_before = files(&research);
    for (path, reason) in [
        (".af/research", "inside the checkout"),
        (".", "exactly the checkout"),
        (
            "../fixture-wt-research/nested",
            "inside the Workspace `research`",
        ),
        (
            inside_state.to_str().unwrap(),
            "inside af's state directory",
        ),
    ] {
        let output = machine.af(
            &repo,
            &["project", "workspace", "new", "spike", "--path", path],
        );
        let (stdout, stderr) = text(&output);
        assert_eq!(
            output.status.code(),
            Some(2),
            "--path {path}\n{stdout}\n{stderr}"
        );
        assert!(stderr.contains(reason), "--path {path}: {stderr}");
        assert!(stderr.contains("nothing was created"), "{stderr}");
        assert_eq!(repository_state(&machine, &repo), before, "--path {path}");
        assert_eq!(files(&research), research_before, "--path {path}");
    }
    assert!(!repo.join(".af/research").exists());
    assert!(!inside_state.exists());
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["fixture", "research"]);
}

#[test]
fn a_refused_workspace_new_leaves_nothing_behind_and_the_same_command_then_succeeds() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    // An orphan branch: a commit of the same tree without a parent, so its root is another.
    let orphan = git(&repo, &["commit-tree", "HEAD^{tree}", "-m", "orphan"]);
    git(&repo, &["update-ref", "refs/heads/orphan", &orphan]);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let before = repository_state(&machine, &repo);

    let refused = machine.af(
        &repo,
        &["project", "workspace", "new", "spike", "--from", "orphan"],
    );
    let (_, stderr) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(&orphan), "{stderr}");
    assert!(stderr.contains("nothing was created"), "{stderr}");
    assert_eq!(repository_state(&machine, &repo), before);
    assert!(!store.join("workspaces/spike").exists());
    assert!(!machine.root().join("fixture-wt-spike").exists());

    // A failure after the first mutation undoes, newest first, what was made.
    let file = machine.root().join("a-file");
    std::fs::write(&file, "not a directory\n").unwrap();
    let failed = machine.af(
        &repo,
        &[
            "project",
            "workspace",
            "new",
            "spike",
            "--path",
            file.join("worktree").to_str().unwrap(),
        ],
    );
    let (_, stderr) = text(&failed);
    assert_eq!(failed.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("deleted the branch refs/heads/af/spike"),
        "{stderr}"
    );
    assert!(stderr.contains("nothing was left behind"), "{stderr}");
    assert_eq!(repository_state(&machine, &repo), before);
    assert!(!store.join("workspaces/spike").exists());

    let created = machine.expect(
        &repo,
        &["project", "workspace", "new", "spike", "--from", "HEAD"],
        0,
    );
    assert!(
        created.starts_with("created Workspace spike\n"),
        "{created}"
    );
    let spike = machine.root().join("fixture-wt-spike");
    assert_eq!(
        git(&spike, &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "HEAD"])
    );
    assert!(store.join("workspaces/spike/state").is_dir());
}

/// A fake `git` that passes every command to the real one except `worktree add`, which first
/// makes what git makes before it checks anything out (the worktree directory, its `gitdir:`
/// `.git` file and a locked entry under `<gitdir>/worktrees/`) and then runs `then`.
fn partial_worktree_git(bin: &Path, repo: &Path, then: &str) -> PathBuf {
    worktree_add_git(
        bin,
        repo,
        "mkdir -p \"$target\" \"$entry\"\n  echo initializing > \"$entry/locked\"\n  echo \
         \"$target/.git\" > \"$entry/gitdir\"\n  echo \"gitdir: $entry\" > \"$target/.git\"",
        then,
    )
}

/// A fake `git` that passes every command to the real one except `worktree add`, which runs the
/// shell `creates` (with `$target`, the worktree path, and `$entry`, its administrative entry
/// under `<gitdir>/worktrees/`) and then `then`.
fn worktree_add_git(bin: &Path, repo: &Path, creates: &str, then: &str) -> PathBuf {
    hooked_git(bin, repo, ":", creates, then)
}

/// [`worktree_add_git`] that first runs the shell `hook` on every command, with `$real`, the real
/// git, and the arguments in `$*`.
fn hooked_git(bin: &Path, repo: &Path, hook: &str, creates: &str, then: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    // Baked in by its absolute path: af's isolated git inherits only `PATH`, which names the fake.
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8(real.stdout).unwrap().trim().to_string();
    assert!(Path::new(&real).is_absolute(), "git is {real:?}");
    let admin = repo.join(".git/worktrees");
    std::fs::create_dir_all(bin).unwrap();
    let fake = bin.join("git");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\n[ \"$1\" = warm ] && exit 0\nreal='{real}'\n{hook}\nprevious=\nadding=\n\
             target=\nfor argument in \"$@\"; do\n  if [ \"$adding\" = after ]; then target=$argument; break; fi\n  [ \
             \"$previous\" = worktree ] && [ \"$argument\" = add ] && adding=yes\n  [ \"$adding\" \
             = yes ] && [ \"$argument\" = -- ] && adding=after\n  previous=$argument\ndone\nif [ \
             -n \"$target\" ]; then\n  entry='{admin}'/$(basename \"$target\")\n  \
             {creates}\n  {then}\nfi\nexec \"$real\" \"$@\"\n",
            admin = admin.display(),
            real = real,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The first exec of a script just written can take as long as the deadline (macOS scans it).
    assert!(Command::new(&fake).arg("warm").status().unwrap().success());
    fake
}

#[test]
fn a_worktree_add_that_fails_or_is_stopped_midway_is_undone_and_the_same_command_then_succeeds() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let worktree = machine.root().join("fixture-wt-spike");
    let before = repository_state(&machine, &repo);
    for (case, then) in [("fails", "exit 128"), ("is stopped", "sleep 120")] {
        let bin = machine
            .root()
            .join(format!("bin-{}", case.replace(' ', "-")));
        partial_worktree_git(&bin, &repo, then);
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = crate::common::af()
            .current_dir(&repo)
            .env("XDG_STATE_HOME", machine.state_home())
            .env("AF_SELF_OFFLINE", "1")
            .env("NO_COLOR", "1")
            .env("PATH", path)
            .env("AF_TEST_PROJECT_GIT_DEADLINE_MS", "3000")
            .args(["project", "workspace", "new", "spike"])
            .output()
            .unwrap();
        let (stdout, stderr) = text(&output);
        assert_eq!(output.status.code(), Some(1), "{case}\n{stdout}\n{stderr}");
        assert!(
            stderr.contains(&format!("removed the worktree {}", worktree.display())),
            "{case}: {stderr}"
        );
        assert!(
            stderr.contains("deleted the branch refs/heads/af/spike"),
            "{case}: {stderr}"
        );
        assert!(
            stderr.contains("nothing was left behind"),
            "{case}: {stderr}"
        );
        if case == "is stopped" {
            assert!(stderr.contains("deadline of 3s"), "{case}: {stderr}");
        }
        assert_eq!(repository_state(&machine, &repo), before, "{case}");
        let entries = std::fs::read_dir(repo.join(".git/worktrees"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(entries, 0, "{case}: an administrative entry survived");
        assert!(!worktree.exists(), "{case}");
        assert!(!store.join("workspaces/spike").exists(), "{case}");
    }

    let created = machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    assert!(
        created.starts_with("created Workspace spike\n"),
        "{created}"
    );
    assert_eq!(
        git(&worktree, &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "HEAD"])
    );
    assert_eq!(git(&worktree, &["status", "--porcelain"]), "");
    assert!(store.join("workspaces/spike/state").is_dir());
}

/// Run `af project workspace new LABEL` in `repo` with the fake git of `bin` first on `PATH`.
fn new_with_fake_git(machine: &Machine, repo: &Path, bin: &Path, label: &str) -> Output {
    af_with_fake_git(machine, repo, bin, &["project", "workspace", "new", label])
}

/// Run `af ARGS` in `repo` with the fake git of `bin` first on `PATH`.
fn af_with_fake_git(machine: &Machine, repo: &Path, bin: &Path, args: &[&str]) -> Output {
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    crate::common::af()
        .current_dir(repo)
        .env("XDG_STATE_HOME", machine.state_home())
        .env("AF_SELF_OFFLINE", "1")
        .env("NO_COLOR", "1")
        .env("PATH", path)
        .env("AF_TEST_PROJECT_GIT_DEADLINE_MS", "3000")
        .args(args)
        .output()
        .unwrap()
}

/// The names under `<repo>/.git/worktrees`, sorted.
fn administrative_entries(repo: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(repo.join(".git/worktrees"))
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// What the undo says of a locked entry without a `gitdir` that it leaves where it is, the
/// recovery line of ADR-0158 word for word.
fn locked_left_behind(repo: &Path, name: &str) -> String {
    format!(
        "{}: a locked entry without a gitdir, created during this add and possibly another add's; delete that directory once no add is running (git worktree prune keeps a locked entry)",
        repo.join(".git/worktrees").join(name).display()
    )
}

#[test]
fn a_worktree_add_stopped_before_it_made_the_path_deletes_only_an_entry_naming_the_path() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let before = repository_state(&machine, &repo);
    let listed = git(&repo, &["worktree", "list", "--porcelain"]);
    // What git makes first: the entry, locked while it initializes, then its `gitdir` and `HEAD`;
    // the path comes later. Git neither lists nor prunes the locked entry without a `gitdir`, and
    // a concurrent add of another path with the same basename makes one too, so only an entry
    // whose `gitdir` names the path is this add's to delete.
    let locked = "mkdir -p \"$entry\"\n  echo initializing > \"$entry/locked\"";
    let with_gitdir = format!(
        "{locked}\n  echo \"$target/.git\" > \"$entry/gitdir\"\n  echo \
         'ref: refs/heads/main' > \"$entry/HEAD\""
    );
    let mut left = Vec::new();
    // One label per case, so an entry a case leaves behind does not meet the next case's add.
    for (case, creates, then) in [
        ("locked", locked, "exit 128"),
        ("with-gitdir", with_gitdir.as_str(), "exit 128"),
        ("stopped", locked, "sleep 120"),
    ] {
        let label = format!("spike-{case}");
        let name = format!("fixture-wt-{label}");
        let bin = machine.root().join(format!("bin-{case}"));
        worktree_add_git(&bin, &repo, creates, then);
        let output = new_with_fake_git(&machine, &repo, &bin, &label);
        let (stdout, stderr) = text(&output);
        assert_eq!(output.status.code(), Some(1), "{case}\n{stdout}\n{stderr}");
        assert!(
            stderr.contains(&format!("deleted the branch refs/heads/af/{label}")),
            "{case}: {stderr}"
        );
        if case == "with-gitdir" {
            assert!(
                stderr.contains(&format!(
                    "removed the administrative entry worktrees/{name}"
                )),
                "{case}: {stderr}"
            );
            assert!(
                stderr.contains("nothing was left behind"),
                "{case}: {stderr}"
            );
        } else {
            assert!(
                stderr.contains(&format!(
                    "left behind: {}",
                    locked_left_behind(&repo, &name)
                )),
                "{case}: {stderr}"
            );
            assert!(
                !stderr.contains("removed the administrative entry"),
                "{case}: {stderr}"
            );
            assert!(
                !stderr.contains("nothing was left behind"),
                "{case}: {stderr}"
            );
            left.push(name.clone());
        }
        if case == "stopped" {
            assert!(stderr.contains("deadline of 3s"), "{case}: {stderr}");
        }
        assert_eq!(administrative_entries(&repo), left, "{case}");
        assert_eq!(
            git(&repo, &["worktree", "list", "--porcelain"]),
            listed,
            "{case}"
        );
        assert_eq!(repository_state(&machine, &repo), before, "{case}");
        assert!(!machine.root().join(&name).exists(), "{case}");
        assert!(!store.join("workspaces").join(&label).exists(), "{case}");
    }

    // The operator prunes once no add runs; the same commands then succeed with the real git.
    git(&repo, &["worktree", "prune"]);
    for case in ["locked", "with-gitdir", "stopped"] {
        let label = format!("spike-{case}");
        let created = machine.expect(&repo, &["project", "workspace", "new", &label], 0);
        assert!(
            created.starts_with(&format!("created Workspace {label}\n")),
            "{created}"
        );
        let worktree = machine.root().join(format!("fixture-wt-{label}"));
        assert_eq!(
            git(&worktree, &["rev-parse", "HEAD"]),
            git(&repo, &["rev-parse", "HEAD"])
        );
        assert_eq!(git(&worktree, &["status", "--porcelain"]), "");
        assert!(store.join("workspaces").join(&label).join("state").is_dir());
    }
}

#[test]
fn an_undo_leaves_and_reports_entries_another_add_may_own() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let before = repository_state(&machine, &repo);
    // A concurrent add of another path with the same basename: `<basename>`, locked, its `gitdir`
    // naming the other path, and `<basename>1`, locked, without a `gitdir` yet.
    let other = machine.root().join("elsewhere/fixture-wt-spike/.git");
    let bin = machine.root().join("bin");
    worktree_add_git(
        &bin,
        &repo,
        &format!(
            "mkdir -p \"$entry\" \"${{entry}}1\"\n  echo initializing > \"$entry/locked\"\n  \
             echo '{}' > \"$entry/gitdir\"\n  echo 'ref: refs/heads/main' > \"$entry/HEAD\"\n  \
             echo initializing > \"${{entry}}1/locked\"",
            other.display()
        ),
        "exit 128",
    );
    let output = new_with_fake_git(&machine, &repo, &bin, "spike");
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("deleted the branch refs/heads/af/spike"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "{}: an entry created during this add whose gitdir names {}, another add's",
            repo.join(".git/worktrees/fixture-wt-spike").display(),
            other.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&locked_left_behind(&repo, "fixture-wt-spike1")),
        "{stderr}"
    );
    assert!(!stderr.contains("nothing was left behind"), "{stderr}");
    assert!(
        !stderr.contains("removed the administrative entry"),
        "{stderr}"
    );
    assert_eq!(
        administrative_entries(&repo),
        ["fixture-wt-spike", "fixture-wt-spike1"]
    );
    for name in ["fixture-wt-spike", "fixture-wt-spike1"] {
        assert!(
            repo.join(".git/worktrees")
                .join(name)
                .join("locked")
                .is_file(),
            "{name}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(repo.join(".git/worktrees/fixture-wt-spike/gitdir")).unwrap(),
        format!("{}\n", other.display())
    );
    assert_eq!(repository_state(&machine, &repo).refs, before.refs);
    assert!(!machine.root().join("fixture-wt-spike").exists());
    assert!(!store.join("workspaces/spike").exists());

    // The operator prunes once no add runs; the same command then succeeds with the real git.
    git(&repo, &["worktree", "prune"]);
    let created = machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    assert!(
        created.starts_with("created Workspace spike\n"),
        "{created}"
    );
    let worktree = machine.root().join("fixture-wt-spike");
    assert_eq!(git(&worktree, &["status", "--porcelain"]), "");
}

#[test]
fn a_failing_final_check_still_reports_each_entry_the_undo_left_alone() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let added = machine.root().join("added");
    let bin = machine.root().join("bin");
    // `worktree add` leaves a new locked entry without a `gitdir` and fails; from then on
    // `worktree list` fails too, so the undo's final check cannot pass.
    hooked_git(
        &bin,
        &repo,
        &format!(
            "case \" $* \" in *\" worktree list \"*) [ -e '{added}' ] && {{ echo 'fatal: the \
             fixture refuses to list' >&2; exit 1; }};; esac",
            added = added.display()
        ),
        &format!(
            "mkdir -p \"$entry\"\n  echo initializing > \"$entry/locked\"\n  touch '{}'",
            added.display()
        ),
        "exit 128",
    );
    let output = new_with_fake_git(&machine, &repo, &bin, "spike");
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("git worktree list --porcelain: fatal: the fixture refuses to list"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&locked_left_behind(&repo, "fixture-wt-spike")),
        "{stderr}"
    );
    assert!(!stderr.contains("nothing was left behind"), "{stderr}");
    assert!(
        stderr.contains("deleted the branch refs/heads/af/spike"),
        "{stderr}"
    );
    assert_eq!(administrative_entries(&repo), ["fixture-wt-spike"]);
    assert!(
        repo.join(".git/worktrees/fixture-wt-spike/locked")
            .is_file()
    );
}

#[test]
fn a_destination_that_appears_after_the_checks_is_refused_and_nothing_of_it_is_deleted() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let before = repository_state(&machine, &repo);
    let worktree = machine.root().join("fixture-wt-spike");
    let bin = machine.root().join("bin");
    // Another process makes the destination after the checks passed, while af creates the
    // branch.
    hooked_git(
        &bin,
        &repo,
        &format!(
            "case \" $* \" in *\" update-ref --stdin \"*) mkdir -p '{path}' && echo theirs > \
             '{path}/keep.txt';; esac",
            path = worktree.display()
        ),
        ":",
        ":",
    );
    let output = new_with_fake_git(&machine, &repo, &bin, "spike");
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "{} appeared after the checks passed, so it is not this command's and nothing of it \
             was deleted",
            worktree.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains("deleted the branch refs/heads/af/spike"),
        "{stderr}"
    );
    assert!(!stderr.contains("removed the worktree"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(worktree.join("keep.txt")).unwrap(),
        "theirs\n"
    );
    assert_eq!(repository_state(&machine, &repo), before);
    assert!(administrative_entries(&repo).is_empty());
    assert!(!store.join("workspaces/spike").exists());
}

#[test]
fn an_undo_keeps_a_directory_whose_git_file_names_another_adds_entry() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let before = repository_state(&machine, &repo);
    let worktree = machine.root().join("fixture-wt-spike");
    let entry = repo.join(".git/worktrees/fixture-wt-spike");
    // A concurrent add of another path with the same basename made the entry, and the `.git`
    // file in this add's directory names it.
    let other = machine.root().join("elsewhere/fixture-wt-spike/.git");
    let bin = machine.root().join("bin");
    worktree_add_git(
        &bin,
        &repo,
        &format!(
            "mkdir -p \"$entry\"\n  echo initializing > \"$entry/locked\"\n  echo '{}' > \
             \"$entry/gitdir\"\n  echo \"gitdir: $entry\" > \"$target/.git\"",
            other.display()
        ),
        "exit 128",
    );
    let output = new_with_fake_git(&machine, &repo, &bin, "spike");
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "the directory {}, kept because its .git names {}, not an entry of this add; delete \
             it once no add uses it",
            worktree.display(),
            entry.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "{}: an entry created during this add whose gitdir names {}, another add's",
            entry.display(),
            other.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains("deleted the branch refs/heads/af/spike"),
        "{stderr}"
    );
    assert!(!stderr.contains("removed the worktree"), "{stderr}");
    assert!(!stderr.contains("nothing was left behind"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(worktree.join(".git")).unwrap(),
        format!("gitdir: {}\n", entry.display())
    );
    assert_eq!(administrative_entries(&repo), ["fixture-wt-spike"]);
    assert_eq!(repository_state(&machine, &repo).refs, before.refs);
    assert!(!store.join("workspaces/spike").exists());
}

#[test]
fn an_undo_keeps_a_branch_that_moved_since_the_add_created_it() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let before = repository_state(&machine, &repo);
    let worktree = machine.root().join("fixture-wt-spike");
    let earlier = git(&repo, &["rev-parse", "HEAD~1"]);
    let bin = machine.root().join("bin");
    // Someone moves the new branch while the add runs, which then fails.
    worktree_add_git(
        &bin,
        &repo,
        &format!("\"$real\" update-ref refs/heads/af/spike {earlier}"),
        "exit 128",
    );
    let output = new_with_fake_git(&machine, &repo, &bin, "spike");
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!("removed the worktree {}", worktree.display())),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "removed {}",
            store.join("workspaces/spike").display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "left behind: the branch refs/heads/af/spike moved since this add created it and is \
             kept"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("deleted the branch"), "{stderr}");
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/af/spike"]), earlier);
    assert!(!worktree.exists());
    assert!(administrative_entries(&repo).is_empty());
    assert_eq!(
        git(&repo, &["worktree", "list", "--porcelain"]),
        before.worktrees
    );
    assert!(!store.join("workspaces/spike").exists());
}

#[test]
fn a_git_that_outlives_its_deadline_fails_the_command_and_leaves_no_child() {
    use std::os::unix::fs::PermissionsExt;
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let bin = machine.root().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let pids = machine.root().join("pids");
    let fake = bin.join("git");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\n[ \"$1\" = warm ] && exit 0\nsleep 120 &\necho $$ $! >> '{}'\nwait\n",
            pids.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The first exec of a script just written can take as long as the deadline (macOS scans it),
    // so the fake could be stopped before it records its processes: start it once beforehand.
    assert!(Command::new(&fake).arg("warm").status().unwrap().success());
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let started = std::time::Instant::now();
    let output = crate::common::af()
        .current_dir(&repo)
        .env("XDG_STATE_HOME", machine.state_home())
        .env("AF_SELF_OFFLINE", "1")
        .env("NO_COLOR", "1")
        .env("PATH", path)
        .env("AF_TEST_PROJECT_GIT_DEADLINE_MS", "2000")
        .args(["project", "show"])
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(stderr.contains("deadline of 2s"), "{stderr}");
    // The fake git holds for two minutes; only the deadline ends the command sooner. The bound
    // leaves room for a loaded machine's first launch of a freshly linked `af`.
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "the command took {elapsed:?}"
    );
    let started: Vec<String> = std::fs::read_to_string(&pids)
        .unwrap()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    assert!(!started.is_empty());
    let alive = |pid: &str| {
        Command::new("kill")
            .args(["-0", pid])
            .output()
            .unwrap()
            .status
            .success()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while started.iter().any(|pid| alive(pid)) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for pid in &started {
        assert!(!alive(pid), "the fake git's process {pid} survived");
    }
    assert!(!machine.projects().exists(), "nothing was registered");
}

#[test]
fn the_first_task_plan_with_the_checkouts_own_label_succeeds() {
    let machine = Machine::new();
    let (repo, _) = crate::task_gc::fixture(&machine.root());
    assert!(!machine.projects().exists(), "no Project Store yet");
    let planned = machine.json(
        &repo,
        &[
            "task",
            "plan",
            "--workspace",
            "repo",
            "--file",
            "gc-older.json",
            "--json",
        ],
    );
    assert!(planned["revision_id"].is_string(), "{planned}");
    assert!(
        default_store(&machine, &repo)
            .join("events.sqlite")
            .is_file(),
        "`--workspace repo` is the checkout's default Task Store"
    );
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["repo"]);
}

#[test]
fn no_project_command_and_no_workspace_plan_writes_inside_the_checkout() {
    let machine = Machine::new();
    let (repo, _) = crate::task_gc::fixture(&machine.root());
    let other = machine.root().join("repo-other");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            other.to_str().unwrap(),
        ],
    );
    let listing = |root: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        (names, files(root))
    };
    let clean = |when: &str| {
        assert_eq!(
            git(&repo, &["status", "--porcelain", "--ignored"]),
            "",
            "after {when}"
        );
    };
    clean("the fixture");
    let before = listing(&repo);
    for args in [
        &["project", "show"][..],
        &["project", "show", "--json"],
        &["project", "workspaces"],
        &["project", "workspaces", "--json"],
        // The Surveyor (ADR-0159): a Survey, an unchanged second one, and every view of them.
        &["project", "refresh"],
        &["project", "refresh", "--json"],
        &["project", "survey"],
        &["project", "survey", "--json"],
        &["project", "history"],
        &["project", "history", "--json"],
        &["project", "workspace", "new", "research"],
        &[
            "project",
            "workspace",
            "add",
            other.to_str().unwrap(),
            "--label",
            "other",
        ],
        &["project", "workspace", "remove", "other"],
        &["project", "workspace", "new", "spike", "--json"],
        &[
            "project",
            "workspace",
            "remove",
            "spike",
            "--delete-worktree",
        ],
        &[
            "task",
            "plan",
            "--workspace",
            "repo",
            "--file",
            "gc-older.json",
        ],
        &[
            "task",
            "plan",
            "--workspace",
            "research",
            "--file",
            "gc-newer.json",
        ],
    ] {
        machine.expect(&repo, args, 0);
        clean(&args.join(" "));
        assert_eq!(listing(&repo), before, "after af {}", args.join(" "));
    }
    assert!(!machine.root().join("repo-wt-spike").exists());
    assert!(machine.root().join("repo-wt-research").is_dir());
}

/// Feed `input` to `git update-index --index-info` in `worktree`.
fn index_info(worktree: &Path, input: &str) {
    use std::io::Write as _;
    let mut child = Command::new("git")
        .current_dir(worktree)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn delete_worktree_refuses_a_staged_change_or_an_unmerged_entry_and_deletes_nothing() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    let worktree = machine.root().join("fixture-wt-spike");
    let index = repo.join(".git/worktrees/fixture-wt-spike/index");
    let head = git(&worktree, &["rev-parse", "HEAD"]);
    let ours = git(&worktree, &["rev-parse", "HEAD:README.md"]);
    let theirs = git(&worktree, &["rev-parse", "HEAD~1:README.md"]);
    let remove = [
        "project",
        "workspace",
        "remove",
        "spike",
        "--delete-worktree",
    ];
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    for case in ["staged", "unmerged"] {
        // The files keep equal to HEAD; only the index differs from it.
        if case == "staged" {
            git(
                &worktree,
                &[
                    "update-index",
                    "--cacheinfo",
                    &format!("100644,{theirs},README.md"),
                ],
            );
        } else {
            index_info(
                &worktree,
                &format!(
                    "0 {zero}\tREADME.md\n100644 {ours} 1\tREADME.md\n100644 {theirs} 2\tREADME.md\n\
                     100644 {ours} 3\tREADME.md\n",
                    zero = "0".repeat(40)
                ),
            );
            assert!(git(&worktree, &["ls-files", "-u"]).contains("README.md"));
        }
        let (files_before, index_before) = (files(&worktree), std::fs::read(&index).unwrap());
        let refused = machine.af(&repo, &remove);
        let (_, stderr) = text(&refused);
        assert_eq!(refused.status.code(), Some(1), "{case}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "the index of the worktree {} differs from its commit {head} at `README.md`",
                worktree.display()
            )),
            "{case}: {stderr}"
        );
        assert!(stderr.contains("nothing was changed"), "{case}: {stderr}");
        assert_eq!(files(&worktree), files_before, "{case}");
        assert_eq!(std::fs::read(&index).unwrap(), index_before, "{case}");
        assert_eq!(
            administrative_entries(&repo),
            ["fixture-wt-spike"],
            "{case}"
        );
        assert_eq!(
            machine.json(&repo, &["project", "workspaces", "--json"]),
            listed,
            "{case}"
        );
        git(&worktree, &["read-tree", "HEAD"]);
    }

    // Index and files equal HEAD again: the worktree goes.
    machine.expect(&repo, &remove, 0);
    assert!(!worktree.exists());
    assert!(administrative_entries(&repo).is_empty());
}

#[test]
fn an_undo_keeps_a_destination_another_writer_wrote_into_or_replaced() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let store = machine
        .projects()
        .join(expected_project_id(&repo).trim_start_matches("sha256:"));
    let before = repository_state(&machine, &repo);
    for (case, creates, reason) in [
        // Another writer's file in the directory this command made.
        (
            "sentinel",
            "echo theirs > \"$target/sentinel.txt\"",
            "it holds `sentinel.txt`, which this add did not write",
        ),
        // Another writer's empty directory: an entry of every kind keeps the destination.
        (
            "directory",
            "mkdir \"$target/sentinel\"",
            "it holds `sentinel`, which this add did not write",
        ),
        // The directory this command made, moved away and replaced by another, empty one.
        (
            "replaced",
            "mv \"$target\" \"$target.moved\" && mkdir \"$target\"",
            "it was replaced since this add created it",
        ),
    ] {
        let label = format!("spike-{case}");
        let worktree = machine.root().join(format!("fixture-wt-{label}"));
        let bin = machine.root().join(format!("bin-{case}"));
        worktree_add_git(&bin, &repo, creates, "exit 128");
        let output = new_with_fake_git(&machine, &repo, &bin, &label);
        let (stdout, stderr) = text(&output);
        assert_eq!(output.status.code(), Some(1), "{case}\n{stdout}\n{stderr}");
        assert!(
            stderr.contains(&format!(
                "left behind: the directory {}, kept because {reason}; delete it once no add uses \
                 it",
                worktree.display()
            )),
            "{case}: {stderr}"
        );
        assert!(!stderr.contains("removed the worktree"), "{case}: {stderr}");
        assert!(
            !stderr.contains("nothing was left behind"),
            "{case}: {stderr}"
        );
        assert!(
            stderr.contains(&format!("deleted the branch refs/heads/af/{label}")),
            "{case}: {stderr}"
        );
        assert!(worktree.is_dir(), "{case}");
        if case == "sentinel" {
            assert_eq!(
                std::fs::read_to_string(worktree.join("sentinel.txt")).unwrap(),
                "theirs\n"
            );
        } else if case == "directory" {
            assert_eq!(
                std::fs::read_dir(worktree.join("sentinel"))
                    .unwrap()
                    .count(),
                0,
                "{case}"
            );
        } else {
            assert!(
                machine
                    .root()
                    .join(format!("{}.moved", worktree.display()))
                    .is_dir()
            );
        }
        assert!(administrative_entries(&repo).is_empty(), "{case}");
        assert_eq!(
            repository_state(&machine, &repo).refs,
            before.refs,
            "{case}"
        );
        assert!(!store.join("workspaces").join(&label).exists(), "{case}");
    }
}

#[test]
fn an_undo_keeps_a_worktree_whose_files_or_index_are_not_what_the_add_wrote() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    // A tracked path of the commit, in the directory this command made, with other bytes.
    let modified = machine.root().join("fixture-wt-modified");
    let bin = machine.root().join("bin-modified");
    worktree_add_git(
        &bin,
        &repo,
        "echo theirs > \"$target/README.md\"",
        "exit 128",
    );
    let output = new_with_fake_git(&machine, &repo, &bin, "modified");
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "the directory {}, kept because `README.md` differs from what this add wrote; delete \
             it once no add uses it",
            modified.display()
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("removed the worktree"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(modified.join("README.md")).unwrap(),
        "theirs\n"
    );

    // The add made the worktree and its index, then a change was staged into that index.
    let staged = machine.root().join("fixture-wt-staged");
    let bin = machine.root().join("bin-staged");
    worktree_add_git(
        &bin,
        &repo,
        "\"$real\" worktree add --no-checkout -- \"$target\" af/staged\n  \"$real\" -C \
         \"$target\" read-tree HEAD\n  blob=$(echo staged | \"$real\" -C \"$target\" hash-object \
         -w --stdin)\n  \"$real\" -C \"$target\" update-index --add --cacheinfo \
         \"100644,$blob,staged.txt\"",
        "exit 128",
    );
    let output = new_with_fake_git(&machine, &repo, &bin, "staged");
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "the worktree {}, kept with its administrative entry worktrees/fixture-wt-staged \
             because its index differs from {head} at `staged.txt`",
            staged.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "the branch refs/heads/af/staged, kept because the worktree {} kept above is on it",
            staged.display()
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("removed the worktree"), "{stderr}");
    assert!(
        !stderr.contains("removed the administrative entry"),
        "{stderr}"
    );
    assert!(staged.join(".git").is_file());
    assert_eq!(administrative_entries(&repo), ["fixture-wt-staged"]);
    assert!(git(&staged, &["ls-files"]).contains("staged.txt"));
    assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains("fixture-wt-staged"));
    git(&repo, &["rev-parse", "--verify", "refs/heads/af/staged"]);
}

#[test]
fn an_undo_removes_only_the_parents_this_command_created() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let theirs = machine.root().join("parents/theirs");
    let ours = theirs.join("ours");
    let worktree = ours.join("spike");
    let bin = machine.root().join("bin");
    // Another process creates the missing parent once the checks passed, before the add.
    hooked_git(
        &bin,
        &repo,
        &format!(
            "case \" $* \" in *\" update-ref --stdin \"*) mkdir -p '{}';; esac",
            theirs.display()
        ),
        ":",
        "exit 128",
    );
    let output = af_with_fake_git(
        &machine,
        &repo,
        &bin,
        &[
            "project",
            "workspace",
            "new",
            "spike",
            "--path",
            worktree.to_str().unwrap(),
        ],
    );
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!("removed the directory {}", ours.display())),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&format!("removed the directory {},", theirs.display())),
        "{stderr}"
    );
    assert!(stderr.contains("nothing was left behind"), "{stderr}");
    assert!(
        theirs.is_dir(),
        "the parent another process made was removed"
    );
    assert!(!ours.exists());
}

#[test]
fn an_undo_leaves_a_parent_recreated_at_the_same_path_and_reports_it() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "show"], 0);
    let parent = machine.root().join("fresh");
    let worktree = parent.join("spike");
    let bin = machine.root().join("bin");
    // The add removes the parent this command created and recreates it, empty, at the same path.
    // The replacement exists before the original goes, so it cannot reuse its inode.
    worktree_add_git(
        &bin,
        &repo,
        "parent=$(dirname \"$target\")\n  mkdir \"$parent.new\" && rm -rf \"$parent\" && mv \
         \"$parent.new\" \"$parent\"",
        "exit 128",
    );
    let output = af_with_fake_git(
        &machine,
        &repo,
        &bin,
        &[
            "project",
            "workspace",
            "new",
            "spike",
            "--path",
            worktree.to_str().unwrap(),
        ],
    );
    let (stdout, stderr) = text(&output);
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "left behind: the directory {}, kept because it was replaced since this add created it",
            parent.display()
        )),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&format!("removed the directory {}", parent.display())),
        "{stderr}"
    );
    assert!(!stderr.contains("nothing was left behind"), "{stderr}");
    assert!(
        stderr.contains("deleted the branch refs/heads/af/spike"),
        "{stderr}"
    );
    assert!(parent.is_dir(), "the replacement was removed");
    assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
    assert!(administrative_entries(&repo).is_empty());
}

/// Whether `name` is the container a removal of the entry `entry` moves it into:
/// `<entry>.af-removing-<pid>-<16 lowercase hex digits>`; its pid, when it is.
fn container_pid(name: &str, entry: &str) -> Option<String> {
    let rest = name.strip_prefix(&format!("{entry}.af-removing-"))?;
    let (pid, random) = rest.split_once('-')?;
    (!pid.is_empty()
        && pid.bytes().all(|byte| byte.is_ascii_digit())
        && random.len() == 16
        && random
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then(|| pid.to_string())
}

/// The one container under `<repo>/.git/worktrees` that `--delete-worktree` moved the entry
/// `name` into.
fn removal_container(repo: &Path, name: &str) -> PathBuf {
    let containers: Vec<String> = administrative_entries(repo)
        .into_iter()
        .filter(|entry| container_pid(entry, name).is_some())
        .collect();
    assert_eq!(containers.len(), 1, "{:?}", administrative_entries(repo));
    repo.join(".git/worktrees").join(&containers[0])
}

/// A directory inside `entry` that cannot be emptied: the entry moves whole into its container,
/// and its deletion then fails. `writable` undoes it, wherever the entry is.
fn hold(entry: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let held = entry.join("held");
    if !writable {
        std::fs::create_dir(&held).unwrap();
        std::fs::write(held.join("file"), "held\n").unwrap();
    }
    let mode = if writable { 0o755 } else { 0o555 };
    std::fs::set_permissions(&held, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_failed_entry_deletion_names_the_entry_in_its_container_and_a_rerun_finishes_it() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    for label in ["spike", "bare"] {
        machine.expect(&repo, &["project", "workspace", "new", label], 0);
        let worktree = machine.root().join(format!("fixture-wt-{label}"));
        let name = format!("fixture-wt-{label}");
        let entry = repo.join(".git/worktrees").join(&name);
        let remove = ["project", "workspace", "remove", label, "--delete-worktree"];

        // `worktrees/` stays writable, so the entry moves into the container the removal made;
        // a directory in it cannot be emptied, so the deletion after the move fails, and the
        // message names where the entry now is.
        hold(&entry, false);
        let partial = machine.af(&repo, &remove);
        let (_, stderr) = text(&partial);
        assert_eq!(partial.status.code(), Some(1), "{label}: {stderr}");
        let container = removal_container(&repo, &name);
        let moved = container.join(&name);
        let message = format!(
            "its administrative entry remains at {}: Permission denied (os error 13); fix it and \
             run the command again",
            moved.display()
        );
        assert!(
            stderr.contains(&format!(
                "removed the worktree {}; {message}",
                worktree.display()
            )),
            "{label}: {stderr}"
        );
        assert!(
            !stderr.contains(&format!("{} remains", entry.display())),
            "{label}: {stderr}"
        );
        assert!(!worktree.exists() && !entry.exists(), "{label}");
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert!(labels(&listed).contains(&label.to_string()), "{listed}");

        // A rerun before the fix recognises the container, fails the same way and still
        // unregisters nothing.
        let again = machine.af(&repo, &remove);
        let (_, stderr) = text(&again);
        assert_eq!(again.status.code(), Some(1), "{label}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "the worktree {} is already gone; {message}",
                worktree.display()
            )),
            "{label}: {stderr}"
        );
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert!(labels(&listed).contains(&label.to_string()), "{listed}");

        // Once fixed, the rerun finds the entry in its container by its `gitdir`, or, when a
        // deletion got as far as removing that `gitdir`, by the name recorded at the first run.
        // The failed deletion removed entries in directory order, so each case sets its own.
        hold(&moved, true);
        if label == "bare" {
            let _ = std::fs::remove_file(moved.join("gitdir"));
        } else {
            std::fs::write(
                moved.join("gitdir"),
                format!("{}\n", worktree.join(".git").display()),
            )
            .unwrap();
        }
        let finished = machine.expect(&repo, &remove, 0);
        assert!(
            finished.contains(&format!(
                "the worktree {} was already gone; removed its administrative entry {}; its \
                 branch is kept",
                worktree.display(),
                moved.display()
            )),
            "{label}: {finished}"
        );
        assert!(administrative_entries(&repo).is_empty(), "{label}");
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert_eq!(labels(&listed), ["fixture"], "{label}");
    }
}

#[test]
fn a_removal_never_takes_the_predictable_name_and_a_rerun_recognises_its_leftover_container() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    let worktree = machine.root().join("fixture-wt-spike");
    let name = "fixture-wt-spike";
    let entry = repo.join(".git/worktrees").join(name);
    let remove = [
        "project",
        "workspace",
        "remove",
        "spike",
        "--delete-worktree",
    ];
    // While the removal compares the index, another makes an empty directory at the name the
    // removal of an earlier round renamed onto, `<name>.af-removing-<pid>`, with af's pid (the
    // parent of the git it runs). A rename onto an empty directory replaces it.
    let pid_file = machine.root().join("af-pid");
    let bin = machine.root().join("bin");
    hooked_git(
        &bin,
        &repo,
        &format!(
            "case \" $* \" in *\" diff-index \"*) mkdir -p '{entry}.af-removing-'$PPID; echo \
             $PPID > '{pid}';; esac",
            entry = entry.display(),
            pid = pid_file.display()
        ),
        ":",
        ":",
    );
    hold(&entry, false);
    let partial = af_with_fake_git(&machine, &repo, &bin, &remove);
    let (_, stderr) = text(&partial);
    assert_eq!(partial.status.code(), Some(1), "{stderr}");
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    let predictable = repo
        .join(".git/worktrees")
        .join(format!("{name}.af-removing-{pid}"));
    // The removal ran with that pid, and its container is another directory beside the old name.
    let container = removal_container(&repo, name);
    assert_eq!(
        container_pid(&container.file_name().unwrap().to_string_lossy(), name).as_deref(),
        Some(pid.as_str())
    );
    assert!(
        stderr.contains(&format!(
            "removed the worktree {}; its administrative entry remains at {}",
            worktree.display(),
            container.join(name).display()
        )),
        "{stderr}"
    );
    assert!(predictable.is_dir(), "the predictable name was taken");
    assert_eq!(std::fs::read_dir(&predictable).unwrap().count(), 0);

    // The leftover container is this removal's: the rerun finishes it and leaves the other alone.
    hold(&container.join(name), true);
    let finished = machine.expect(&repo, &remove, 0);
    assert!(
        finished.contains(&format!(
            "the worktree {} was already gone; removed its administrative entry {}",
            worktree.display(),
            container.join(name).display()
        )),
        "{finished}"
    );
    assert_eq!(
        administrative_entries(&repo),
        [format!("{name}.af-removing-{pid}")]
    );
    assert_eq!(std::fs::read_dir(&predictable).unwrap().count(), 0);
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["fixture"]);
}

#[test]
fn an_unreadable_gitdir_makes_the_rerun_refuse_without_unregistering() {
    use std::os::unix::fs::PermissionsExt;
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    let worktree = machine.root().join("fixture-wt-spike");
    let worktrees = repo.join(".git/worktrees");
    let gitdir = worktrees.join("fixture-wt-spike/gitdir");
    let remove = [
        "project",
        "workspace",
        "remove",
        "spike",
        "--delete-worktree",
    ];
    let mode = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    // A partial removal: the directory went, the entry could not.
    mode(&worktrees, 0o555);
    let partial = machine.af(&repo, &remove);
    assert_eq!(partial.status.code(), Some(1), "{}", text(&partial).1);
    mode(&worktrees, 0o755);
    assert!(!worktree.exists());

    // An entry whose `gitdir` cannot be read may name the checkout: never "no entry".
    mode(&gitdir, 0o000);
    let refused = machine.af(&repo, &remove);
    mode(&gitdir, 0o644);
    let (_, stderr) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "the worktree {} is already gone, but {} could not be read (Permission denied (os \
             error 13)), so its entry may name the checkout; the Workspace stays registered; fix \
             it and run the command again; nothing was changed",
            worktree.display(),
            gitdir.display()
        )),
        "{stderr}"
    );
    assert_eq!(administrative_entries(&repo), ["fixture-wt-spike"]);
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert!(labels(&listed).contains(&"spike".to_string()), "{listed}");

    // Readable again, the rerun finishes.
    let finished = machine.expect(&repo, &remove, 0);
    assert!(finished.contains("removed Workspace spike"), "{finished}");
    assert!(administrative_entries(&repo).is_empty());
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["fixture"]);
}

/// The Project Store of `repo` on `machine`.
fn project_store(machine: &Machine, repo: &Path) -> PathBuf {
    machine
        .projects()
        .join(expected_project_id(repo).trim_start_matches("sha256:"))
}

/// How many `WorkspaceRemoved@1` events of `workspace_id` the Project Store of `repo` holds.
fn removals_of(machine: &Machine, repo: &Path, workspace_id: &str) -> usize {
    let log =
        rusqlite::Connection::open(project_store(machine, repo).join("events.sqlite")).unwrap();
    log.prepare("SELECT payload FROM events ORDER BY sequence")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .filter(|payload| {
            let payload: Value = serde_json::from_str(payload).unwrap();
            payload["workspace_id"] == workspace_id && payload.get("removed_unix_ms").is_some()
        })
        .count()
}

/// `<device>:<inode>:<birth time in nanoseconds>` of `path`, as a removal record holds it.
fn recorded_identity(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path).unwrap();
    let born = metadata
        .created()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}:{}:{born}", metadata.dev(), metadata.ino())
}

/// The names in `directory` that start with `prefix`, sorted.
fn named(directory: &Path, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(prefix))
        .collect();
    names.sort();
    names
}

/// Run `af ARGS` in `repo`, stopped as a crash would right after the removal reached `point`.
fn af_stopped_at(machine: &Machine, repo: &Path, point: &str, args: &[&str]) -> Output {
    crate::common::af()
        .current_dir(repo)
        .env("XDG_STATE_HOME", machine.state_home())
        .env("AF_SELF_OFFLINE", "1")
        .env("NO_COLOR", "1")
        .env("AF_TEST_PROJECT_REMOVAL_STOP", point)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn an_interrupted_removal_is_recorded_by_identity_and_a_rerun_finishes_it_unregistering_once() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let store = project_store(&machine, &repo);
    // Each step a crash can follow, the rerun's line, and the steps the record holds by then.
    for (index, (point, line, checkout_step, entry_step)) in [
        // Named, not yet made.
        (
            "checkout-container",
            "removed the worktree",
            "container",
            "inspected",
        ),
        (
            "checkout-contained",
            "removed the worktree",
            "contained",
            "inspected",
        ),
        (
            "checkout-moved",
            "removed the worktree",
            "contained",
            "inspected",
        ),
        (
            "checkout-deleting",
            "removed the worktree",
            "deleting",
            "inspected",
        ),
        // The checkout unlinked, its deletion not yet recorded.
        (
            "checkout-unlinked",
            "removed the worktree",
            "deleting",
            "inspected",
        ),
        // After the checkout's deletion and before the entry's move.
        (
            "checkout-deleted",
            "was already gone; removed its administrative entry",
            "deleted",
            "inspected",
        ),
        // Its container removed, that not yet recorded.
        (
            "checkout-rmdir",
            "was already gone; removed its administrative entry",
            "deleted",
            "inspected",
        ),
        (
            "checkout-done",
            "was already gone; removed its administrative entry",
            "done",
            "inspected",
        ),
        (
            "entry-container",
            "was already gone; removed its administrative entry",
            "done",
            "container",
        ),
        (
            "entry-contained",
            "was already gone; removed its administrative entry",
            "done",
            "contained",
        ),
        (
            "entry-moved",
            "was already gone; removed its administrative entry",
            "done",
            "contained",
        ),
        (
            "entry-deleting",
            "was already gone; removed its administrative entry",
            "done",
            "deleting",
        ),
        // Part way through the entry's deletion: its `gitdir` among what is gone.
        (
            "entry-partial",
            "was already gone; removed its administrative entry",
            "done",
            "deleting",
        ),
        // The entry unlinked, its deletion not yet recorded.
        (
            "entry-unlinked",
            "was already gone; removed its administrative entry",
            "done",
            "deleting",
        ),
        (
            "entry-deleted",
            "was already gone; removed its administrative entry",
            "done",
            "deleted",
        ),
        // Its container removed, that not yet recorded.
        (
            "entry-rmdir",
            "was already gone; removed its administrative entry",
            "done",
            "deleted",
        ),
        // Every directory done, the record not yet deleted.
        (
            "entry-done",
            "is already gone; its branch is kept",
            "done",
            "done",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let label = format!("cut{index}");
        let created = machine.json(&repo, &["project", "workspace", "new", &label, "--json"]);
        let id = workspace(&created, &label)["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let worktree = machine.root().join(format!("fixture-wt-{label}"));
        let name = format!("fixture-wt-{label}");
        let entry = repo.join(".git/worktrees").join(&name);
        let (checkout_identity, entry_identity) =
            (recorded_identity(&worktree), recorded_identity(&entry));
        let remove = [
            "project",
            "workspace",
            "remove",
            label.as_str(),
            "--delete-worktree",
        ];

        let stopped = af_stopped_at(&machine, &repo, point, &remove);
        assert_eq!(
            stopped.status.code(),
            Some(86),
            "{point}: {}",
            text(&stopped).1
        );
        let record = store.join("removals").join(format!("{id}.toml"));
        let held = std::fs::read_to_string(&record).unwrap();
        // The record holds the path and both identities as inspected, and the steps reached.
        for expected in [
            format!("workspace_id = \"{id}\""),
            format!("path = \"{}\"", worktree.display()),
            format!("path = \"{}\"", entry.display()),
            format!("identity = \"{checkout_identity}\""),
            format!("identity = \"{entry_identity}\""),
            format!("step = \"{checkout_step}\""),
            format!("step = \"{entry_step}\""),
        ] {
            assert!(
                held.contains(&expected),
                "{point}: no `{expected}` in\n{held}"
            );
        }
        if point == "checkout-deleted" {
            assert!(!worktree.exists(), "{point}");
            assert!(
                entry.join("gitdir").is_file(),
                "{point}: the entry is not moved yet"
            );
        }
        // Where the crash left the entry: part deleted in its container, its `gitdir` gone
        // with the files before it in name order; then gone from its container; then its
        // container gone too.
        let containers: Vec<PathBuf> = administrative_entries(&repo)
            .into_iter()
            .filter(|left| container_pid(left, &name).is_some())
            .map(|container| repo.join(".git/worktrees").join(container))
            .collect();
        match point {
            "entry-partial" => {
                let [container] = containers.as_slice() else {
                    panic!("{point}: {containers:?}");
                };
                let held = container.join(&name);
                assert!(held.is_dir(), "{point}: part of it is left");
                assert!(!held.join("gitdir").exists(), "{point}: its gitdir is gone");
                assert!(!entry.exists(), "{point}");
            }
            "entry-unlinked" => {
                let [container] = containers.as_slice() else {
                    panic!("{point}: {containers:?}");
                };
                assert!(!container.join(&name).exists(), "{point}: it is unlinked");
                assert!(!entry.exists(), "{point}");
            }
            "entry-rmdir" => {
                assert!(containers.is_empty(), "{point}: {containers:?}");
                assert!(!entry.exists(), "{point}");
            }
            "checkout-unlinked" | "checkout-rmdir" => {
                assert!(!worktree.exists(), "{point}");
                assert!(entry.join("gitdir").is_file(), "{point}");
            }
            _ => {}
        }
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert!(labels(&listed).contains(&label), "{point}: {listed}");
        // Without --delete-worktree the Workspace is not dropped under its unfinished removal.
        let plain = machine.af(&repo, &["project", "workspace", "remove", &label]);
        let (_, stderr) = text(&plain);
        assert_eq!(plain.status.code(), Some(1), "{point}: {stderr}");
        assert!(
            stderr.contains("an unfinished `--delete-worktree`"),
            "{stderr}"
        );

        let finished = machine.expect(&repo, &remove, 0);
        assert!(
            finished.contains(&format!("removed Workspace {label}")),
            "{point}: {finished}"
        );
        assert!(finished.contains(line), "{point}: {finished}");
        assert!(
            !finished.contains("named like a removal's container"),
            "{point}: {finished}"
        );
        assert!(!worktree.exists() && !entry.exists(), "{point}");
        // Nothing of the removal is left: no container, no record.
        assert!(named(&machine.root(), &name).is_empty(), "{point}");
        assert!(
            !administrative_entries(&repo)
                .iter()
                .any(|left| left.starts_with(&name)),
            "{point}: {:?}",
            administrative_entries(&repo)
        );
        assert!(!record.exists(), "{point}");
        assert_eq!(removals_of(&machine, &repo, &id), 1, "{point}");
        git(
            &repo,
            &["rev-parse", "--verify", &format!("refs/heads/af/{label}")],
        );
    }
}

/// Put a clean linked worktree of `repo` at `worktree`, on a branch of its own: what a fresh
/// removal would inspect and delete. Its identity and its entry's.
fn replacement_worktree(repo: &Path, worktree: &Path, branch: &str) -> (String, String) {
    git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            worktree.to_str().unwrap(),
        ],
    );
    let entry = repo
        .join(".git/worktrees")
        .join(worktree.file_name().unwrap());
    assert!(entry.join("gitdir").is_file(), "{}", entry.display());
    (recorded_identity(worktree), recorded_identity(&entry))
}

#[test]
fn a_completed_removal_record_outlives_the_unregistration_and_a_replacement_survives_the_retry() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let store = project_store(&machine, &repo);
    // A crash after every directory is done and before the unregistration, then one after the
    // unregistration and before the completed record is deleted: each time a clean worktree
    // takes the path, and the retry neither inspects nor deletes it.
    for (label, point) in [("cut-before", "entry-done"), ("cut-after", "unregistered")] {
        let created = machine.json(&repo, &["project", "workspace", "new", label, "--json"]);
        let id = workspace(&created, label)["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let name = format!("fixture-wt-{label}");
        let worktree = machine.root().join(&name);
        let entry = repo.join(".git/worktrees").join(&name);
        let remove = ["project", "workspace", "remove", label, "--delete-worktree"];
        let stopped = af_stopped_at(&machine, &repo, point, &remove);
        assert_eq!(
            stopped.status.code(),
            Some(86),
            "{point}: {}",
            text(&stopped).1
        );
        let record = store.join("removals").join(format!("{id}.toml"));
        let held = std::fs::read_to_string(&record)
            .unwrap_or_else(|error| panic!("{point}: the completed record stays: {error}"));
        assert_eq!(
            held.matches("step = \"done\"").count(),
            2,
            "{point}: {held}"
        );
        assert!(!worktree.exists() && !entry.exists(), "{point}");
        let unregistered = usize::from(point == "unregistered");
        assert_eq!(removals_of(&machine, &repo, &id), unregistered, "{point}");
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert_eq!(
            labels(&listed).contains(&label.to_string()),
            unregistered == 0,
            "{point}: {listed}"
        );

        let (worktree_identity, entry_identity) =
            replacement_worktree(&repo, &worktree, &format!("replacement-{label}"));
        let finished = machine.expect(&repo, &remove, 0);
        assert!(
            finished.contains(&format!("removed Workspace {label} ({id})")),
            "{point}: {finished}"
        );
        if point == "unregistered" {
            assert!(
                finished.contains("it was already unregistered"),
                "{finished}"
            );
        } else {
            assert!(
                finished.contains(&format!(
                    "the worktree {} is already gone; its branch is kept",
                    worktree.display()
                )),
                "{point}: {finished}"
            );
        }
        // The replacement is untouched: the same directories, its files, its entry.
        assert_eq!(recorded_identity(&worktree), worktree_identity, "{point}");
        assert_eq!(recorded_identity(&entry), entry_identity, "{point}");
        assert!(worktree.join("README.md").is_file(), "{point}");
        assert!(entry.join("gitdir").is_file(), "{point}");
        assert!(!record.exists(), "{point}");
        assert_eq!(removals_of(&machine, &repo, &id), 1, "{point}");
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert!(!labels(&listed).contains(&label.to_string()), "{point}");
        // Once settled, the label is unknown again, and nothing more is recorded.
        let again = machine.af(&repo, &remove);
        let (_, stderr) = text(&again);
        assert_eq!(again.status.code(), Some(1), "{point}: {stderr}");
        assert!(stderr.contains("has no Workspace labelled"), "{stderr}");
        assert_eq!(removals_of(&machine, &repo, &id), 1, "{point}");
    }

    // A crash after the unregistration, then the replacement registered as a Workspace of its
    // own at the same path (the same Workspace ID): the registration settles the finished
    // record first, so the new Workspace inherits nothing of the old removal.
    let label = "cut-again";
    let created = machine.json(&repo, &["project", "workspace", "new", label, "--json"]);
    let id = workspace(&created, label)["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let worktree = machine.root().join(format!("fixture-wt-{label}"));
    let remove = ["project", "workspace", "remove", label, "--delete-worktree"];
    let stopped = af_stopped_at(&machine, &repo, "unregistered", &remove);
    assert_eq!(stopped.status.code(), Some(86), "{}", text(&stopped).1);
    let record = store.join("removals").join(format!("{id}.toml"));
    assert!(record.is_file());
    replacement_worktree(&repo, &worktree, "replacement-again");
    let added = machine.json(
        &repo,
        &[
            "project",
            "workspace",
            "add",
            worktree.to_str().unwrap(),
            "--label",
            label,
            "--json",
        ],
    );
    assert_eq!(workspace(&added, label)["workspace_id"], id.as_str());
    assert!(
        !record.exists(),
        "the registration settled the finished record"
    );
    assert_eq!(removals_of(&machine, &repo, &id), 1);
    // Its own removal inspects it afresh, as a new Workspace's removal does.
    let finished = machine.expect(&repo, &remove, 0);
    assert!(
        finished.contains(&format!(
            "removed the worktree {}; its branch is kept",
            worktree.display()
        )),
        "{finished}"
    );
    assert!(!worktree.exists());
    assert_eq!(removals_of(&machine, &repo, &id), 2);
}

#[test]
fn a_checkout_replaced_after_inspection_survives_and_is_reported() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    let worktree = machine.root().join("fixture-wt-spike");
    let moved = machine.root().join("fixture-wt-spike.moved");
    let flag = machine.root().join("replaced");
    let remove = [
        "project",
        "workspace",
        "remove",
        "spike",
        "--delete-worktree",
    ];
    // Another process moves the checkout away and puts a directory of its own at its path
    // after the removal inspected it, while it reads the commit (`ls-tree`), before the claim.
    let bin = machine.root().join("bin-before");
    hooked_git(
        &bin,
        &repo,
        &format!(
            "case \" $* \" in *\" ls-tree \"*) [ -e '{flag}' ] || {{ touch '{flag}'; mv '{wt}' \
             '{moved}'; mkdir '{wt}'; echo replacement > '{wt}/sentinel'; }};; esac",
            flag = flag.display(),
            wt = worktree.display(),
            moved = moved.display()
        ),
        ":",
        ":",
    );
    let refused = af_with_fake_git(&machine, &repo, &bin, &remove);
    let (_, stderr) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "the worktree {} was replaced since this removal inspected it: the directory there \
             now is another one, so it is kept; nothing was changed",
            worktree.display()
        )),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("sentinel")).unwrap(),
        "replacement\n"
    );
    assert!(
        moved.join("README.md").is_file(),
        "the moved checkout is left alone"
    );
    assert!(named(&machine.root(), "fixture-wt-spike.af-removing-").is_empty());
    assert_eq!(administrative_entries(&repo), ["fixture-wt-spike"]);
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert!(labels(&listed).contains(&"spike".to_string()), "{listed}");
    assert!(
        !project_store(&machine, &repo).join("removals").exists(),
        "a removal that moved nothing keeps no record"
    );

    // Put back, the checkout is claimed; a directory another process makes at the free path
    // while the claimed checkout is judged (`diff-index`) is never touched, and is reported.
    std::fs::remove_dir_all(&worktree).unwrap();
    std::fs::rename(&moved, &worktree).unwrap();
    let bin = machine.root().join("bin-after");
    hooked_git(
        &bin,
        &repo,
        &format!(
            "case \" $* \" in *\" diff-index \"*) mkdir '{wt}' && echo replacement > \
             '{wt}/sentinel';; esac",
            wt = worktree.display()
        ),
        ":",
        ":",
    );
    let finished = af_with_fake_git(&machine, &repo, &bin, &remove);
    let (stdout, stderr) = text(&finished);
    assert_eq!(finished.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains(&format!(
            "removed the worktree {}; its branch is kept",
            worktree.display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "kept {}: it appeared there after this removal claimed the worktree",
            worktree.display()
        )),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_dir(&worktree).unwrap().count(),
        1,
        "only the replacement is there"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("sentinel")).unwrap(),
        "replacement\n"
    );
    assert!(administrative_entries(&repo).is_empty());
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["fixture"]);
}

#[test]
fn a_container_keeps_what_this_removal_did_not_put_there_and_a_name_proves_nothing() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    machine.expect(&repo, &["project", "workspace", "new", "spike"], 0);
    let worktree = machine.root().join("fixture-wt-spike");
    let name = "fixture-wt-spike";
    let worktrees = repo.join(".git/worktrees");
    let entry = worktrees.join(name);
    let remove = [
        "project",
        "workspace",
        "remove",
        "spike",
        "--delete-worktree",
    ];
    // Directories nobody recorded, named like containers of this checkout and of its entry, each
    // with a sentinel: somebody else's, whatever their names say.
    let lookalike = format!("{name}.af-removing-99-0123456789abcdef");
    let unrecorded = [machine.root().join(&lookalike), worktrees.join(&lookalike)];
    for directory in &unrecorded {
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(directory.join("sentinel"), "someone else's\n").unwrap();
    }

    // The entry moves into its container and cannot be emptied there.
    hold(&entry, false);
    let partial = machine.af(&repo, &remove);
    let (_, stderr) = text(&partial);
    assert_eq!(partial.status.code(), Some(1), "{stderr}");
    let containers: Vec<String> = administrative_entries(&repo)
        .into_iter()
        .filter(|left| container_pid(left, name).is_some() && *left != lookalike)
        .collect();
    assert_eq!(containers.len(), 1, "{:?}", administrative_entries(&repo));
    let container = worktrees.join(&containers[0]);
    for directory in &unrecorded {
        assert!(
            stderr.contains(&format!(
                "left {}: it is named like a removal's container, but no removal record names \
                 it, so it is not this removal's",
                directory.display()
            )),
            "{stderr}"
        );
    }

    // Another process puts a file into the leftover container before the rerun.
    let foreign = container.join("foreign.txt");
    std::fs::write(&foreign, "not the removal's\n").unwrap();
    hold(&container.join(name), true);
    let kept = machine.af(&repo, &remove);
    let (_, stderr) = text(&kept);
    assert_eq!(kept.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "the worktree {} is already gone; the directory {}, which this removal made to \
             receive its administrative entry, holds {}, which this removal did not put there, \
             so it is kept with what it holds; remove that once nothing needs it; fix it and run \
             the command again",
            worktree.display(),
            container.display(),
            foreign.display()
        )),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&foreign).unwrap(),
        "not the removal's\n"
    );
    assert!(!container.join(name).exists(), "the entry it moved went");
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert!(labels(&listed).contains(&"spike".to_string()), "{listed}");

    // Once the operator cleared it, the rerun removes the empty container and unregisters.
    std::fs::remove_file(&foreign).unwrap();
    let finished = machine.expect(&repo, &remove, 0);
    assert!(finished.contains("removed Workspace spike"), "{finished}");
    assert!(!container.exists());
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["fixture"]);
    for directory in &unrecorded {
        assert_eq!(
            std::fs::read_to_string(directory.join("sentinel")).unwrap(),
            "someone else's\n",
            "{}",
            directory.display()
        );
    }
}

#[test]
fn a_worktree_whose_name_looks_like_a_container_is_removed_through_its_record() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let plain = machine.root().join("spike");
    let odd = machine.root().join("spike.af-removing-7-0123456789abcdef");
    for (label, path) in [("spike", &plain), ("odd", &odd)] {
        machine.expect(
            &repo,
            &[
                "project",
                "workspace",
                "new",
                label,
                "--path",
                path.to_str().unwrap(),
            ],
            0,
        );
    }
    let odd_name = "spike.af-removing-7-0123456789abcdef";
    assert_eq!(administrative_entries(&repo), ["spike", odd_name]);

    // Removing `spike` leaves the other worktree and its entry alone: their names prove nothing.
    let removed = machine.expect(
        &repo,
        &[
            "project",
            "workspace",
            "remove",
            "spike",
            "--delete-worktree",
        ],
        0,
    );
    assert!(!plain.exists());
    assert!(odd.join("README.md").is_file());
    assert_eq!(administrative_entries(&repo), [odd_name]);
    assert!(
        removed.contains(&format!(
            "left {}: it is named like a removal's container",
            odd.display()
        )),
        "{removed}"
    );

    // And it is removed like any other.
    let removed = machine.expect(
        &repo,
        &["project", "workspace", "remove", "odd", "--delete-worktree"],
        0,
    );
    assert!(
        removed.contains(&format!(
            "removed the worktree {}; its branch is kept",
            odd.display()
        )),
        "{removed}"
    );
    assert!(!odd.exists());
    assert!(administrative_entries(&repo).is_empty());
    assert!(named(&machine.root(), "spike").is_empty());
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert_eq!(labels(&listed), ["fixture"]);
}

#[test]
fn a_container_replaced_or_filled_before_the_move_is_never_used() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    for (label, replace) in [("swap", true), ("fill", false)] {
        machine.expect(&repo, &["project", "workspace", "new", label], 0);
        let name = format!("fixture-wt-{label}");
        let worktree = machine.root().join(&name);
        let remove = ["project", "workspace", "remove", label, "--delete-worktree"];
        // Stopped once its container is made and recorded, before the checkout moves into it.
        let stopped = af_stopped_at(&machine, &repo, "checkout-contained", &remove);
        assert_eq!(stopped.status.code(), Some(86), "{}", text(&stopped).1);
        let made = named(&machine.root(), &format!("{name}.af-removing-"));
        assert_eq!(made.len(), 1, "{made:?}");
        let container = machine.root().join(&made[0]);
        if replace {
            // Another directory takes the container's name; both exist at once, so it is
            // another inode.
            let other = machine.root().join("other");
            std::fs::create_dir(&other).unwrap();
            std::fs::remove_dir(&container).unwrap();
            std::fs::rename(&other, &container).unwrap();
        }
        std::fs::write(container.join("sentinel"), "someone else's\n").unwrap();

        let refused = machine.af(&repo, &remove);
        let (_, stderr) = text(&refused);
        assert_eq!(refused.status.code(), Some(1), "{label}: {stderr}");
        let why = if replace {
            "was replaced since, so it is kept and nothing more is moved".to_string()
        } else {
            format!(
                "holds {}, which this removal did not put there",
                container.join("sentinel").display()
            )
        };
        assert!(
            stderr.contains(&format!(
                "the directory {}, which this removal made to receive the worktree",
                container.display()
            )) && stderr.contains(&why)
                && stderr.contains("nothing was changed"),
            "{label}: {stderr}"
        );
        assert!(worktree.join("README.md").is_file(), "{label}: never moved");
        assert_eq!(
            std::fs::read_to_string(container.join("sentinel")).unwrap(),
            "someone else's\n"
        );

        // The next run starts afresh with a container of its own and leaves that one alone.
        let finished = machine.expect(&repo, &remove, 0);
        assert!(
            finished.contains(&format!(
                "left {}: it is named like a removal's container",
                container.display()
            )),
            "{label}: {finished}"
        );
        assert!(!worktree.exists(), "{label}");
        assert_eq!(
            named(&machine.root(), &format!("{name}.af-removing-")),
            [made[0].clone()],
            "{label}"
        );
        assert_eq!(
            std::fs::read_to_string(container.join("sentinel")).unwrap(),
            "someone else's\n"
        );
    }
}

/// The container beside `worktree` that a removal moved it into, and the checkout inside it.
fn claimed_checkout(machine: &Machine, name: &str) -> (PathBuf, PathBuf) {
    let made = named(&machine.root(), &format!("{name}.af-removing-"));
    assert_eq!(made.len(), 1, "{made:?}");
    let container = machine.root().join(&made[0]);
    let claimed = container.join(name);
    assert!(claimed.join("README.md").is_file(), "{}", claimed.display());
    (container, claimed)
}

#[test]
fn a_checkout_moved_back_out_of_its_container_is_claimed_again_and_never_orphaned() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    for (index, (point, case)) in ["checkout-moved", "checkout-deleting"]
        .into_iter()
        .flat_map(|point| ["clean", "dirty", "replaced"].map(|case| (point, case)))
        .enumerate()
    {
        let label = format!("back{index}");
        let created = machine.json(&repo, &["project", "workspace", "new", &label, "--json"]);
        let id = workspace(&created, &label)["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let name = format!("fixture-wt-{label}");
        let worktree = machine.root().join(&name);
        let entry = repo.join(".git/worktrees").join(&name);
        let remove = [
            "project",
            "workspace",
            "remove",
            label.as_str(),
            "--delete-worktree",
        ];
        let stopped = af_stopped_at(&machine, &repo, point, &remove);
        assert_eq!(
            stopped.status.code(),
            Some(86),
            "{point}: {}",
            text(&stopped).1
        );

        // The claimed checkout leaves its container, which goes: the step says it is in there,
        // the file system says otherwise.
        let (container, claimed) = claimed_checkout(&machine, &name);
        let elsewhere = machine.root().join(format!("{name}.elsewhere"));
        if case == "replaced" {
            std::fs::rename(&claimed, &elsewhere).unwrap();
            std::fs::create_dir(&worktree).unwrap();
            std::fs::write(worktree.join("sentinel"), "replacement\n").unwrap();
        } else {
            std::fs::rename(&claimed, &worktree).unwrap();
        }
        std::fs::remove_dir(&container).unwrap();
        if case == "dirty" {
            std::fs::write(worktree.join("untracked.txt"), "changed since\n").unwrap();
        }

        let rerun = machine.af(&repo, &remove);
        let (stdout, stderr) = text(&rerun);
        let what = format!("{point}/{case}");
        match case {
            // Claimed afresh from inspection, judged again, and removed with its entry.
            "clean" => {
                assert_eq!(rerun.status.code(), Some(0), "{what}: {stdout}\n{stderr}");
                assert!(
                    stdout.contains(&format!(
                        "removed the worktree {}; its branch is kept",
                        worktree.display()
                    )),
                    "{what}: {stdout}"
                );
                assert!(!worktree.exists() && !entry.exists(), "{what}");
                assert!(named(&machine.root(), &name).is_empty(), "{what}");
                assert_eq!(removals_of(&machine, &repo, &id), 1, "{what}");
                continue;
            }
            // No longer clean: put back, refused and reported, with its entry intact.
            "dirty" => {
                assert_eq!(rerun.status.code(), Some(1), "{what}: {stderr}");
                assert!(
                    stderr.contains(&format!(
                        "the worktree {} differs from its commit",
                        worktree.display()
                    )) && stderr.contains("`untracked.txt`")
                        && stderr.contains("nothing was changed"),
                    "{what}: {stderr}"
                );
                assert!(worktree.join("README.md").is_file(), "{what}");
                assert!(worktree.join("untracked.txt").is_file(), "{what}");
                // Its `.git` still names an entry git can open: never an orphaned checkout.
                git(&worktree, &["rev-parse", "--verify", "HEAD"]);
            }
            // Another directory at the path: kept and reported, and so is the moved checkout.
            _ => {
                assert_eq!(rerun.status.code(), Some(1), "{what}: {stderr}");
                assert!(
                    stderr.contains(&format!(
                        "the worktree {} was replaced since this removal inspected it: the \
                         directory there now is another one, so it is kept",
                        worktree.display()
                    )),
                    "{what}: {stderr}"
                );
                assert_eq!(
                    std::fs::read_to_string(worktree.join("sentinel")).unwrap(),
                    "replacement\n",
                    "{what}"
                );
                assert!(elsewhere.join("README.md").is_file(), "{what}");
                git(&elsewhere, &["rev-parse", "--verify", "HEAD"]);
            }
        }
        assert!(entry.join("gitdir").is_file(), "{what}: the entry stays");
        assert!(
            named(&machine.root(), &format!("{name}.af-removing-")).is_empty(),
            "{what}"
        );
        assert_eq!(removals_of(&machine, &repo, &id), 0, "{what}");
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert!(labels(&listed).contains(&label), "{what}: {listed}");
    }
}

#[test]
fn an_entry_that_no_longer_proves_it_names_the_checkout_survives_a_rerun_after_every_step() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let other = machine.root().join("elsewhere/.git");
    // Every step after which the entry still exists, at its path or in its container.
    let points = [
        "checkout-container",
        "checkout-contained",
        "checkout-moved",
        "checkout-deleting",
        "checkout-deleted",
        "checkout-done",
        "entry-container",
        "entry-contained",
        "entry-moved",
        "entry-deleting",
    ];
    for (index, point) in points.into_iter().enumerate() {
        for mutation in ["locked", "repointed", "no-gitdir"] {
            let label = format!("m{index}-{mutation}");
            let created = machine.json(&repo, &["project", "workspace", "new", &label, "--json"]);
            let id = workspace(&created, &label)["workspace_id"]
                .as_str()
                .unwrap()
                .to_string();
            let name = format!("fixture-wt-{label}");
            let worktree = machine.root().join(&name);
            let entry = repo.join(".git/worktrees").join(&name);
            let gitdir = entry.join("gitdir");
            let own = std::fs::read(&gitdir).unwrap();
            let remove = [
                "project",
                "workspace",
                "remove",
                label.as_str(),
                "--delete-worktree",
            ];
            let what = format!("{point}/{mutation}");
            let stopped = af_stopped_at(&machine, &repo, point, &remove);
            assert_eq!(
                stopped.status.code(),
                Some(86),
                "{what}: {}",
                text(&stopped).1
            );

            // Back at its own path from its container, if it was moved, and then changed.
            if !entry.exists() {
                let container = removal_container(&repo, &name);
                std::fs::rename(container.join(&name), &entry).unwrap();
            }
            let checkout_before = checkout_place(&machine, &name);
            let condition = match mutation {
                "locked" => {
                    std::fs::write(entry.join("locked"), "held by a fixture\n").unwrap();
                    format!("its administrative entry {} is locked", entry.display())
                }
                "repointed" => {
                    std::fs::write(&gitdir, format!("{}\n", other.display())).unwrap();
                    format!(
                        "its administrative entry {} is kept: its gitdir names {} now, not this \
                         worktree",
                        entry.display(),
                        other.display()
                    )
                }
                _ => {
                    std::fs::remove_file(&gitdir).unwrap();
                    format!(
                        "its administrative entry {} is kept: its gitdir is missing, so it is \
                         not known to name this checkout",
                        entry.display()
                    )
                }
            };

            let rerun = machine.af(&repo, &remove);
            let (_, stderr) = text(&rerun);
            assert_eq!(rerun.status.code(), Some(1), "{what}: {stderr}");
            assert!(stderr.contains(&condition), "{what}: {stderr}");
            // The changed entry is where it was put, as it was put; the Workspace stays.
            match mutation {
                "locked" => assert!(entry.join("locked").is_file(), "{what}"),
                "repointed" => assert_eq!(
                    std::fs::read_to_string(&gitdir).unwrap(),
                    format!("{}\n", other.display()),
                    "{what}"
                ),
                _ => assert!(entry.is_dir() && !gitdir.exists(), "{what}"),
            }
            assert_eq!(removals_of(&machine, &repo, &id), 0, "{what}");
            // The checkout is left where the rerun found it: at its own path, or in its
            // container by its claim name, reported there, whatever the step.
            assert_eq!(
                checkout_place(&machine, &name),
                checkout_before,
                "{what}: {stderr}"
            );
            if let Some(claimed) = &checkout_before.1 {
                assert!(
                    stderr.contains(&format!(
                        "the worktree {} is kept at {}, where this removal moved it, because",
                        worktree.display(),
                        claimed.display()
                    )),
                    "{what}: {stderr}"
                );
            }

            // Once the operator clears it, the same command finishes and unregisters once.
            match mutation {
                "locked" => std::fs::remove_file(entry.join("locked")).unwrap(),
                _ => std::fs::write(&gitdir, &own).unwrap(),
            }
            let finished = machine.expect(&repo, &remove, 0);
            assert!(
                finished.contains(&format!("removed Workspace {label}")),
                "{what}: {finished}"
            );
            assert!(!worktree.exists() && !entry.exists(), "{what}");
            assert!(named(&machine.root(), &name).is_empty(), "{what}");
            assert!(
                !administrative_entries(&repo)
                    .iter()
                    .any(|left| left.starts_with(&name)),
                "{what}: {:?}",
                administrative_entries(&repo)
            );
            assert_eq!(removals_of(&machine, &repo, &id), 1, "{what}");
        }
    }
}

/// Where the checkout `name` is: whole at its own path, and whole in a container by its claim
/// name.
fn checkout_place(machine: &Machine, name: &str) -> (bool, Option<PathBuf>) {
    let at_path = machine.root().join(name).join("README.md").is_file();
    let claimed = named(&machine.root(), &format!("{name}.af-removing-"))
        .into_iter()
        .map(|made| machine.root().join(made).join(name))
        .find(|claimed| claimed.join("README.md").is_file());
    (at_path, claimed)
}

#[test]
fn a_failed_entry_check_after_checkout_deleting_deletes_nothing_and_a_rerun_finishes() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    // Another checkout of the Project for the entry's `gitdir` to name instead.
    machine.expect(&repo, &["project", "workspace", "new", "other"], 0);
    let other = machine.root().join("fixture-wt-other/.git");
    for mutation in ["locked", "repointed"] {
        let label = format!("gap-{mutation}");
        let created = machine.json(&repo, &["project", "workspace", "new", &label, "--json"]);
        let id = workspace(&created, &label)["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let name = format!("fixture-wt-{label}");
        let worktree = machine.root().join(&name);
        let entry = repo.join(".git/worktrees").join(&name);
        let gitdir = entry.join("gitdir");
        let own = std::fs::read(&gitdir).unwrap();
        let entry_identity = recorded_identity(&entry);
        let remove = [
            "project",
            "workspace",
            "remove",
            label.as_str(),
            "--delete-worktree",
        ];
        // Claimed, judged clean and recorded `deleting`, with nothing of it deleted yet.
        let stopped = af_stopped_at(&machine, &repo, "checkout-deleting", &remove);
        assert_eq!(
            stopped.status.code(),
            Some(86),
            "{mutation}: {}",
            text(&stopped).1
        );
        let (container, claimed) = claimed_checkout(&machine, &name);
        let files_before = files(&claimed);

        // The entry changes in place: it is never moved.
        let condition = if mutation == "locked" {
            std::fs::write(entry.join("locked"), "held by a fixture\n").unwrap();
            format!(
                "its administrative entry {} is locked, so it is kept; unlock it with `git \
                 worktree unlock` first",
                entry.display()
            )
        } else {
            std::fs::write(&gitdir, format!("{}\n", other.display())).unwrap();
            format!(
                "its administrative entry {} is kept: its gitdir names {} now, not this worktree",
                entry.display(),
                other.display()
            )
        };
        let entry_before = files(&entry);

        let rerun = machine.af(&repo, &remove);
        let (_, stderr) = text(&rerun);
        assert_eq!(rerun.status.code(), Some(1), "{mutation}: {stderr}");
        // The checkout is not deleted: it stays in its container by its claim name, and the
        // report says where and why.
        assert!(
            stderr.contains(&format!(
                "the worktree {} is kept at {}, where this removal moved it, because {condition}; \
                 the Workspace stays registered; move it back to {} to keep it",
                worktree.display(),
                claimed.display(),
                worktree.display()
            )),
            "{mutation}: {stderr}"
        );
        assert_eq!(files(&claimed), files_before, "{mutation}");
        assert!(!worktree.exists(), "{mutation}");
        assert_eq!(claimed_checkout(&machine, &name).0, container, "{mutation}");
        // The entry is untouched, at its path with its identity, and the Workspace registered.
        assert_eq!(files(&entry), entry_before, "{mutation}");
        assert_eq!(recorded_identity(&entry), entry_identity, "{mutation}");
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert!(labels(&listed).contains(&label), "{mutation}: {listed}");
        assert_eq!(removals_of(&machine, &repo, &id), 0, "{mutation}");
        let record = project_store(&machine, &repo)
            .join("removals")
            .join(format!("{id}.toml"));
        assert!(
            std::fs::read_to_string(&record)
                .unwrap()
                .contains("step = \"deleting\""),
            "{mutation}"
        );

        // Once the operator clears it, the same command finishes and unregisters once.
        if mutation == "locked" {
            std::fs::remove_file(entry.join("locked")).unwrap();
        } else {
            std::fs::write(&gitdir, &own).unwrap();
        }
        let finished = machine.expect(&repo, &remove, 0);
        assert!(
            finished.contains(&format!("removed Workspace {label}")),
            "{mutation}: {finished}"
        );
        assert!(!worktree.exists() && !entry.exists(), "{mutation}");
        assert!(named(&machine.root(), &name).is_empty(), "{mutation}");
        assert_eq!(removals_of(&machine, &repo, &id), 1, "{mutation}");
    }
    assert!(other.is_file(), "the other checkout is untouched");
}

/// The removal record of Workspace `id` in the Project Store of `repo`.
fn removal_record(machine: &Machine, repo: &Path, id: &str) -> PathBuf {
    project_store(machine, repo)
        .join("removals")
        .join(format!("{id}.toml"))
}

#[test]
fn an_entry_replaced_since_inspection_stops_the_rerun_and_nothing_is_deleted() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let created = machine.json(&repo, &["project", "workspace", "new", "swap", "--json"]);
    let id = workspace(&created, "swap")["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let name = "fixture-wt-swap";
    let worktree = machine.root().join(name);
    let entry = repo.join(".git/worktrees").join(name);
    let aside = repo.join(".git/worktrees/aside");
    let remove = [
        "project",
        "workspace",
        "remove",
        "swap",
        "--delete-worktree",
    ];
    // Claimed, judged clean and recorded `deleting`, with nothing of it deleted yet.
    let stopped = af_stopped_at(&machine, &repo, "checkout-deleting", &remove);
    assert_eq!(stopped.status.code(), Some(86), "{}", text(&stopped).1);
    let (container, claimed) = claimed_checkout(&machine, name);
    let files_before = files(&claimed);
    let record = removal_record(&machine, &repo, &id);
    let recorded = std::fs::read(&record).unwrap();

    // The recorded entry moves aside; another directory takes its path, unlocked, with a
    // `gitdir` naming the checkout: everything the old check read, and not the recorded entry.
    std::fs::rename(&entry, &aside).unwrap();
    std::fs::create_dir(&entry).unwrap();
    std::fs::copy(aside.join("gitdir"), entry.join("gitdir")).unwrap();
    let replacement = files(&entry);

    let rerun = machine.af(&repo, &remove);
    let (_, stderr) = text(&rerun);
    assert_eq!(rerun.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "the worktree {} is kept at {}, where this removal moved it, because its \
             administrative entry was replaced since inspection: {} is not the directory this \
             removal inspected, so it is left alone; the Workspace stays registered",
            worktree.display(),
            claimed.display(),
            entry.display()
        )),
        "{stderr}"
    );
    // Nothing is deleted, nothing unregistered, and the record is as the stop left it.
    assert_eq!(files(&claimed), files_before);
    assert_eq!(claimed_checkout(&machine, name).0, container);
    assert!(!worktree.exists());
    assert_eq!(files(&entry), replacement, "the replacement is left alone");
    assert!(
        aside.join("gitdir").is_file(),
        "the recorded entry is untouched"
    );
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert!(labels(&listed).contains(&"swap".to_string()), "{listed}");
    assert_eq!(removals_of(&machine, &repo, &id), 0);
    assert_eq!(std::fs::read(&record).unwrap(), recorded);

    // The recorded entry back at its path, the next rerun finishes normally.
    std::fs::remove_dir_all(&entry).unwrap();
    std::fs::rename(&aside, &entry).unwrap();
    let finished = machine.expect(&repo, &remove, 0);
    assert!(finished.contains("removed Workspace swap"), "{finished}");
    assert!(!worktree.exists() && !entry.exists());
    assert!(named(&machine.root(), name).is_empty());
    assert!(administrative_entries(&repo).is_empty());
    assert!(!record.exists());
    assert_eq!(removals_of(&machine, &repo, &id), 1);
}

#[test]
fn a_failed_entry_check_keeps_the_removal_record_and_a_rerun_honours_its_identities() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let created = machine.json(&repo, &["project", "workspace", "new", "keep", "--json"]);
    let id = workspace(&created, "keep")["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let name = "fixture-wt-keep";
    let worktree = machine.root().join(name);
    let entry = repo.join(".git/worktrees").join(name);
    let (checkout_identity, entry_identity) =
        (recorded_identity(&worktree), recorded_identity(&entry));
    let remove = [
        "project",
        "workspace",
        "remove",
        "keep",
        "--delete-worktree",
    ];
    let record = removal_record(&machine, &repo, &id);

    // Its container named, then a rerun stopped once the checkout is `inspected` again: an
    // earlier run's record of identities, with nothing moved.
    let stopped = af_stopped_at(&machine, &repo, "checkout-container", &remove);
    assert_eq!(stopped.status.code(), Some(86), "{}", text(&stopped).1);
    let stopped = af_stopped_at(&machine, &repo, "checkout-inspected", &remove);
    assert_eq!(stopped.status.code(), Some(86), "{}", text(&stopped).1);
    let recorded = std::fs::read_to_string(&record).unwrap();
    assert!(
        recorded.contains(&format!("identity = \"{checkout_identity}\""))
            && recorded.contains(&format!("identity = \"{entry_identity}\""))
            && !recorded.contains("step = \"container\""),
        "{recorded}"
    );

    // A locked entry fails the check: the removal stops, and its record stays exactly as it was.
    std::fs::write(entry.join("locked"), "held by a fixture\n").unwrap();
    let refused = machine.af(&repo, &remove);
    let (_, stderr) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "the worktree {} is not claimed, because its administrative entry {} is locked",
            worktree.display(),
            entry.display()
        )) && stderr.contains(&format!(
            "nothing was changed: the removal stays recorded in {}",
            record.display()
        )),
        "{stderr}"
    );
    assert_eq!(std::fs::read_to_string(&record).unwrap(), recorded);
    assert!(worktree.join("README.md").is_file());
    assert_eq!(removals_of(&machine, &repo, &id), 0);

    // Unlocked, a rerun goes by the recorded identities, never a fresh inspection: an identical
    // copy put in the checkout's place is a replacement, kept, and the record still stays.
    std::fs::remove_file(entry.join("locked")).unwrap();
    let original = machine.root().join(format!("{name}.original"));
    std::fs::rename(&worktree, &original).unwrap();
    let copied = std::process::Command::new("cp")
        .arg("-Rp")
        .arg(&original)
        .arg(&worktree)
        .status()
        .unwrap();
    assert!(copied.success());
    let replaced = machine.af(&repo, &remove);
    let (_, stderr) = text(&replaced);
    assert_eq!(replaced.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "the worktree {} was replaced since this removal inspected it",
            worktree.display()
        )),
        "{stderr}"
    );
    assert!(worktree.join("README.md").is_file(), "the copy is kept");
    assert_eq!(std::fs::read_to_string(&record).unwrap(), recorded);
    assert_eq!(removals_of(&machine, &repo, &id), 0);

    // The recorded checkout back in its place, the removal completes from the record.
    std::fs::remove_dir_all(&worktree).unwrap();
    std::fs::rename(&original, &worktree).unwrap();
    let finished = machine.expect(&repo, &remove, 0);
    assert!(
        finished.contains(&format!(
            "removed the worktree {}; its branch is kept",
            worktree.display()
        )) && finished.contains("removed Workspace keep"),
        "{finished}"
    );
    assert!(!worktree.exists() && !entry.exists());
    assert!(named(&machine.root(), name).is_empty());
    assert!(!record.exists());
    assert_eq!(removals_of(&machine, &repo, &id), 1);
}

/// The lines a rerun appended to its trace, `<which>-<event>` each.
fn traced(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn the_rerun_of_every_step_checks_the_entry_before_it_acts() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    // Every step a crash can follow, and the step each directory then holds; `None` where the
    // rerun has nothing of the checkout left to do.
    let points = [
        ("checkout-container", Some("container"), "inspected"),
        ("checkout-contained", Some("contained"), "inspected"),
        ("checkout-moved", Some("contained"), "inspected"),
        ("checkout-deleting", Some("deleting"), "inspected"),
        ("checkout-deleted", Some("deleted"), "inspected"),
        ("checkout-done", None, "inspected"),
        ("entry-container", None, "container"),
        ("entry-contained", None, "contained"),
        ("entry-moved", None, "contained"),
        ("entry-deleting", None, "deleting"),
        ("entry-deleted", None, "deleted"),
        ("entry-done", None, "done"),
    ];
    for (index, (point, checkout_step, entry_step)) in points.into_iter().enumerate() {
        let label = format!("order{index}");
        let created = machine.json(&repo, &["project", "workspace", "new", &label, "--json"]);
        let id = workspace(&created, &label)["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let record = removal_record(&machine, &repo, &id);
        let name = format!("fixture-wt-{label}");
        let entry = repo.join(".git/worktrees").join(&name);
        let remove = [
            "project",
            "workspace",
            "remove",
            label.as_str(),
            "--delete-worktree",
        ];
        let stopped = af_stopped_at(&machine, &repo, point, &remove);
        assert_eq!(
            stopped.status.code(),
            Some(86),
            "{point}: {}",
            text(&stopped).1
        );
        let rerun = |trace: &Path| {
            crate::common::af()
                .current_dir(&repo)
                .env("XDG_STATE_HOME", machine.state_home())
                .env("AF_SELF_OFFLINE", "1")
                .env("NO_COLOR", "1")
                .env("AF_TEST_PROJECT_REMOVAL_TRACE", trace)
                .args(remove)
                .output()
                .unwrap()
        };
        // The checkout's rerun checks its entry while the checkout is live; once its deletion is
        // recorded nothing of it is left to claim, so its rerun only removes its container.
        let checkout_check = checkout_step
            .filter(|step| *step != "deleted")
            .map(|step| format!("checkout-check-{step}"));
        // The entry's own rerun checks it while it is there to read: never once it is recorded
        // deleted or done.
        let entry_check = (!matches!(entry_step, "deleted" | "done"))
            .then(|| format!("entry-check-{entry_step}"));
        let checks = |trace: &Path| -> Vec<String> {
            traced(trace)
                .into_iter()
                .filter(|line| line.contains("-check-"))
                .collect()
        };

        // While its entry, wherever it is, is locked, a step's rerun checks first and then
        // touches nothing: the failed precondition leaves the record exactly as it was.
        let locked_at = std::iter::once(entry.clone())
            .chain(
                administrative_entries(&repo)
                    .into_iter()
                    .filter(|left| container_pid(left, &name).is_some())
                    .map(|container| repo.join(".git/worktrees").join(container).join(&name)),
            )
            .find(|at| at.is_dir());
        if let Some(locked_at) = locked_at {
            std::fs::write(locked_at.join("locked"), "held by a fixture\n").unwrap();
            let checkout_before = checkout_place(&machine, &name);
            let recorded = std::fs::read(&record).unwrap();
            let trace = machine.root().join(format!("trace-{label}-locked"));
            let refused = rerun(&trace);
            let (_, stderr) = text(&refused);
            assert_eq!(refused.status.code(), Some(1), "{point}: {stderr}");
            assert!(stderr.contains("is locked"), "{point}: {stderr}");
            let expected = vec![checkout_check.clone().unwrap_or_else(|| {
                entry_check
                    .clone()
                    .expect("an entry that is there is checked")
            })];
            assert_eq!(checks(&trace), expected, "{point}: {stderr}");
            if checkout_check.is_some() {
                assert_eq!(traced(&trace), expected, "{point}: {stderr}");
            }
            assert_eq!(checkout_place(&machine, &name), checkout_before, "{point}");
            assert!(locked_at.join("locked").is_file(), "{point}");
            if checkout_step == Some("deleted") {
                // Not live: its rerun finished the checkout, its container removed, before the
                // entry's check refused; the entry's claim is as it was.
                let held = std::fs::read_to_string(&record).unwrap();
                assert!(
                    held.contains("step = \"done\"") && held.contains("step = \"inspected\""),
                    "{point}: {held}"
                );
            } else {
                assert_eq!(std::fs::read(&record).unwrap(), recorded, "{point}");
            }
            let recorded = std::fs::read(&record).unwrap();
            std::fs::remove_file(locked_at.join("locked")).unwrap();

            // The recorded entry moved aside and another directory at its path, unlocked and
            // naming the checkout: the check opens the path, finds another identity and reads
            // nothing more; nothing is touched and the record stays as it was.
            let aside = repo.join(".git/worktrees").join(format!("aside-{label}"));
            std::fs::rename(&locked_at, &aside).unwrap();
            std::fs::create_dir(&entry).unwrap();
            std::fs::copy(aside.join("gitdir"), entry.join("gitdir")).unwrap();
            let trace = machine.root().join(format!("trace-{label}-replaced"));
            let refused = rerun(&trace);
            let (stdout, stderr) = text(&refused);
            if entry_step == "deleting" {
                // Its deletion recorded, the entry is in neither place the record names: its
                // deletion finished as far as this removal can know, so no check reads what
                // holds its path now, which is kept and reported, and the removal finishes.
                assert_eq!(refused.status.code(), Some(0), "{point}: {stderr}");
                assert!(
                    stdout.contains(&format!(
                        "kept {}: it is not the administrative entry this removal inspected",
                        entry.display()
                    )),
                    "{point}: {stdout}"
                );
                assert!(
                    !traced(&trace)
                        .iter()
                        .any(|line| line.starts_with("entry-check-")),
                    "{point}: {:?}",
                    traced(&trace)
                );
                assert!(entry.join("gitdir").is_file() && aside.join("gitdir").is_file());
                assert!(!record.exists(), "{point}");
                let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
                assert!(!labels(&listed).contains(&label), "{point}: {listed}");
                std::fs::remove_dir_all(&entry).unwrap();
                std::fs::remove_dir_all(&aside).unwrap();
                continue;
            }
            assert_eq!(refused.status.code(), Some(1), "{point}: {stderr}");
            assert!(
                stderr.contains(&format!(
                    "its administrative entry was replaced since inspection: {} is not the \
                     directory this removal inspected",
                    entry.display()
                )),
                "{point}: {stderr}"
            );
            assert_eq!(checks(&trace), expected, "{point}: {stderr}");
            assert_eq!(checkout_place(&machine, &name), checkout_before, "{point}");
            assert!(entry.join("gitdir").is_file() && aside.join("gitdir").is_file());
            assert_eq!(std::fs::read(&record).unwrap(), recorded, "{point}");
            let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
            assert!(labels(&listed).contains(&label), "{point}: {listed}");
            std::fs::remove_dir_all(&entry).unwrap();
            std::fs::rename(&aside, &locked_at).unwrap();
        } else {
            assert!(
                matches!(point, "entry-deleted" | "entry-done"),
                "{point}: no entry"
            );
        }

        // Cleared, the rerun of each directory again begins with the check, and then finishes.
        let trace = machine.root().join(format!("trace-{label}"));
        let finished = rerun(&trace);
        assert_eq!(
            finished.status.code(),
            Some(0),
            "{point}: {}",
            text(&finished).1
        );
        let lines = traced(&trace);
        for (which, check) in [("checkout", checkout_check), ("entry", entry_check)] {
            let of: Vec<&String> = lines
                .iter()
                .filter(|line| line.starts_with(&format!("{which}-")))
                .collect();
            match check {
                Some(check) => {
                    assert_eq!(of.first().copied(), Some(&check), "{point}: {lines:?}");
                }
                None => assert!(
                    !of.iter().any(|line| line.contains("-check-")),
                    "{point}: {lines:?}"
                ),
            }
        }
        // The checkout's whole rerun precedes its entry's.
        let first_entry = lines.iter().position(|line| line.starts_with("entry-"));
        let last_checkout = lines.iter().rposition(|line| line.starts_with("checkout-"));
        if let (Some(first_entry), Some(last_checkout)) = (first_entry, last_checkout) {
            assert!(last_checkout < first_entry, "{point}: {lines:?}");
        }
        assert!(named(&machine.root(), &name).is_empty(), "{point}");
    }
}

/// A rerun's entry check follows the step it holds (ADR-0158 clause 5): stopped as a crash would
/// once the entry is unlinked, or part way through its deletion with its `gitdir` gone, while a
/// new directory another worktree's add made holds the entry's path, the rerun finds the
/// recorded entry in neither place it can be (and keeps and reports the new one), or what is
/// left of it in its container without the `gitdir` its own deletion removed (and finishes it
/// there), and so finishes and unregisters the Workspace once, never stopping at a check of
/// what is no longer there.
#[test]
fn a_rerun_after_the_entrys_unlink_or_part_of_its_deletion_finishes_beside_a_new_entry() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    for (index, point) in ["entry-unlinked", "entry-partial"].into_iter().enumerate() {
        let label = format!("gone{index}");
        let created = machine.json(&repo, &["project", "workspace", "new", &label, "--json"]);
        let id = workspace(&created, &label)["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let name = format!("fixture-wt-{label}");
        let entry = repo.join(".git/worktrees").join(&name);
        let remove = [
            "project",
            "workspace",
            "remove",
            label.as_str(),
            "--delete-worktree",
        ];
        let stopped = af_stopped_at(&machine, &repo, point, &remove);
        assert_eq!(
            stopped.status.code(),
            Some(86),
            "{point}: {}",
            text(&stopped).1
        );
        // Another add of the same basename made a new entry at the path since.
        std::fs::create_dir(&entry).unwrap();
        std::fs::write(entry.join("gitdir"), "/elsewhere/fixture-wt/.git\n").unwrap();
        let finished = machine.expect(&repo, &remove, 0);
        assert!(
            finished.contains(&format!("removed Workspace {label}")),
            "{point}: {finished}"
        );
        // Gone from both places, the recorded entry is not what holds its path: that is kept
        // and said. Part deleted in its container, it is finished there, and the path is not
        // its to judge.
        assert_eq!(
            finished.contains(&format!(
                "kept {}: it is not the administrative entry this removal inspected",
                entry.display()
            )),
            point == "entry-unlinked",
            "{point}: {finished}"
        );
        assert_eq!(
            std::fs::read_to_string(entry.join("gitdir")).unwrap(),
            "/elsewhere/fixture-wt/.git\n",
            "{point}: the new entry is left as it was"
        );
        assert!(
            !administrative_entries(&repo)
                .iter()
                .any(|left| container_pid(left, &name).is_some()),
            "{point}: no container is left"
        );
        assert!(!removal_record(&machine, &repo, &id).exists(), "{point}");
        assert_eq!(removals_of(&machine, &repo, &id), 1, "{point}");
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert!(!labels(&listed).contains(&label), "{point}: {listed}");
        std::fs::remove_dir_all(&entry).unwrap();
    }
}

/// A removal records only an identity that carries a birth time (ADR-0158 clause 5): on a file
/// system that reports none, `--delete-worktree` is refused at inspection with one sentence
/// naming the file system, nothing changed and no record written; without that condition the
/// same command removes the worktree.
#[cfg(debug_assertions)]
#[test]
fn a_file_system_without_birth_time_refuses_a_removal_and_changes_nothing() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let created = machine.json(&repo, &["project", "workspace", "new", "nobirth", "--json"]);
    let id = workspace(&created, "nobirth")["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let worktree = machine.root().join("fixture-wt-nobirth");
    let remove = [
        "project",
        "workspace",
        "remove",
        "nobirth",
        "--delete-worktree",
    ];
    let refused = crate::common::af()
        .current_dir(&repo)
        .env("XDG_STATE_HOME", machine.state_home())
        .env("AF_SELF_OFFLINE", "1")
        .env("NO_COLOR", "1")
        .env("AF_TEST_NO_BIRTH_TIME", "1")
        .args(remove)
        .output()
        .unwrap();
    let (_, stderr) = text(&refused);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("reports no birth time"), "{stderr}");
    assert!(stderr.contains("nothing was changed"), "{stderr}");
    assert!(worktree.join(".git").is_file(), "the worktree stays");
    assert!(!removal_record(&machine, &repo, &id).exists(), "no record");
    let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
    assert!(labels(&listed).contains(&"nobirth".to_string()));
    machine.expect(&repo, &remove, 0);
    assert!(!worktree.exists());
}

/// Every `*-moved` step checks its original path (ADR-0158 clause 5): stopped right after the
/// checkout or its administrative entry moved into its container, a directory found at the
/// original path on the rerun is a replacement that stops the removal. The recorded directory
/// stays in its container, nothing is deleted, the record stays byte for byte and the Workspace
/// stays registered, the report naming the path and the ways on; cleared, or with the recorded
/// directory moved back in its place, the same command finishes the removal.
#[test]
fn a_directory_at_the_original_path_after_any_moved_step_stops_the_removal() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let cases = ["checkout-moved", "entry-moved"]
        .into_iter()
        .flat_map(|point| ["cleared", "moved back"].map(|resolution| (point, resolution)));
    for (index, (point, resolution)) in cases.enumerate() {
        let label = format!("appear{index}");
        let created = machine.json(&repo, &["project", "workspace", "new", &label, "--json"]);
        let id = workspace(&created, &label)["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let name = format!("fixture-wt-{label}");
        let worktree = machine.root().join(&name);
        let worktrees = repo.join(".git/worktrees");
        let entry = worktrees.join(&name);
        let record = removal_record(&machine, &repo, &id);
        let remove = [
            "project",
            "workspace",
            "remove",
            label.as_str(),
            "--delete-worktree",
        ];
        let what = format!("{point}/{resolution}");
        let stopped = af_stopped_at(&machine, &repo, point, &remove);
        assert_eq!(
            stopped.status.code(),
            Some(86),
            "{what}: {}",
            text(&stopped).1
        );

        // Where the recorded directory now is, in its container, and the path it left.
        let (original, claimed, expected) = if point == "checkout-moved" {
            let (_, claimed) = claimed_checkout(&machine, &name);
            let expected = format!(
                "the worktree {} is kept at {}, where this removal moved it, and the Workspace \
                 stays registered: a new directory appeared at {} since this removal moved the \
                 recorded worktree; clear it or move the recorded worktree back, then run the \
                 command again",
                worktree.display(),
                claimed.display(),
                worktree.display()
            );
            (worktree.clone(), claimed, expected)
        } else {
            let made = named(&worktrees, &format!("{name}.af-removing-"));
            assert_eq!(made.len(), 1, "{what}: {made:?}");
            let claimed = worktrees.join(&made[0]).join(&name);
            assert!(claimed.join("gitdir").is_file(), "{what}");
            let expected = format!(
                "a new administrative entry appeared at {} since this removal moved the recorded \
                 one; clear it or move the recorded entry back, then run the command again",
                entry.display()
            );
            (entry.clone(), claimed, expected)
        };
        assert!(!original.exists(), "{what}: moved off its path");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("sentinel"), "appeared\n").unwrap();
        let recorded = std::fs::read(&record).unwrap();

        let refused = machine.af(&repo, &remove);
        let (_, stderr) = text(&refused);
        assert_eq!(refused.status.code(), Some(1), "{what}: {stderr}");
        assert!(stderr.contains(&expected), "{what}: {stderr}");
        assert!(
            stderr.contains(&claimed.display().to_string()),
            "{what}: {stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(original.join("sentinel")).unwrap(),
            "appeared\n",
            "{what}: the new directory is never touched"
        );
        assert!(
            claimed.is_dir(),
            "{what}: the recorded one stays in its container"
        );
        if point == "checkout-moved" {
            assert!(
                claimed.join("README.md").is_file(),
                "{what}: nothing is deleted"
            );
            assert!(entry.join("gitdir").is_file(), "{what}: its entry stays");
        } else {
            assert!(
                claimed.join("gitdir").is_file(),
                "{what}: nothing is deleted"
            );
        }
        assert_eq!(std::fs::read(&record).unwrap(), recorded, "{what}");
        assert_eq!(removals_of(&machine, &repo, &id), 0, "{what}");
        let listed = machine.json(&repo, &["project", "workspaces", "--json"]);
        assert!(labels(&listed).contains(&label), "{what}: {listed}");

        std::fs::remove_dir_all(&original).unwrap();
        if resolution == "moved back" {
            std::fs::rename(&claimed, &original).unwrap();
        }
        let finished = machine.af(&repo, &remove);
        let (stdout, stderr) = text(&finished);
        assert_eq!(
            finished.status.code(),
            Some(0),
            "{what}: {stdout}\n{stderr}"
        );
        assert!(!worktree.exists() && !entry.exists(), "{what}");
        assert!(named(&machine.root(), &name).is_empty(), "{what}");
        assert!(
            named(&worktrees, &format!("{name}.af-removing-")).is_empty(),
            "{what}"
        );
        assert!(!record.exists(), "{what}");
        assert_eq!(removals_of(&machine, &repo, &id), 1, "{what}");
    }
}

#[test]
fn backlog_recovers_a_lost_receipt_and_shares_privately_across_worktrees() {
    use std::process::Stdio;

    let machine = Machine::new();
    let repo = repository(&machine.root());
    let worktree = machine.root().join("other-worktree");
    git(
        &repo,
        &["worktree", "add", "--detach", worktree.to_str().unwrap()],
    );
    let unrelated_root = machine.root().join("unrelated");
    std::fs::create_dir_all(&unrelated_root).unwrap();
    git(&unrelated_root, &["init", "-q"]);
    git(
        &unrelated_root,
        &["commit", "--allow-empty", "-qm", "unrelated root"],
    );

    let evidence = machine.root().join("evidence.txt");
    std::fs::write(&evidence, "private evidence sentinel\n").unwrap();
    let record = [
        "backlog",
        "record",
        "--report-id",
        "producer-1",
        "--title",
        "Private title",
        "--observed",
        "Observed condition",
        "--evidence-file",
        evidence.to_str().unwrap(),
        "--json",
    ];
    let (reader, writer) = nix::unistd::pipe().unwrap();
    drop(reader);
    let mut interrupted = crate::common::af()
        .current_dir(&repo)
        .env("XDG_STATE_HOME", machine.state_home())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::null())
        .args(record)
        .spawn()
        .unwrap();
    // Close the only reader before the child can finish capture. Printing the acknowledgement
    // fails after SQLite commits. The retry must recover the existing report.
    assert!(!interrupted.wait().unwrap().success());

    let private_args = ["backlog", "show", "producer-1", "--private", "--json"];
    let before = machine.expect(&worktree, &private_args, 0);
    let receipt = machine.expect(&repo, &record, 0);
    let receipt: Value = serde_json::from_str(&receipt).unwrap();
    let report: Value = serde_json::from_str(&before).unwrap();
    let schema = schemas::validator("backlog-v2.json");
    schemas::valid(&schema, &receipt);
    schemas::valid(&schema, &report);
    assert_eq!(
        receipt["data"]["captured_unix_ms"],
        report["data"]["captured_unix_ms"]
    );
    assert_eq!(receipt["data"]["local_capture"], true);
    assert!(receipt["data"]["authority_receipt"].is_null());
    assert!(report["data"]["task_id"].is_null());
    assert!(report["data"]["run_id"].is_null());
    assert_eq!(
        report["data"]["source_revision"],
        git(&repo, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        report["data"]["evidence"][0]["text"],
        "private evidence sentinel\n"
    );

    let mut conflict = record;
    conflict[7] = "A conflicting observation";
    assert!(!machine.af(&repo, &conflict).status.success());
    assert!(!machine.af(&worktree, &record).status.success());
    let mut separate = record;
    separate[3] = "producer-2";
    machine.expect(&worktree, &separate, 0);

    let inbox = machine.expect(&worktree, &["backlog", "inbox", "--json"], 0);
    let inbox: Value = serde_json::from_str(&inbox).unwrap();
    schemas::valid(&schema, &inbox);
    let reports = inbox["data"]["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 2);
    assert_ne!(reports[0]["workspace_id"], reports[1]["workspace_id"]);

    let list = machine.expect(&worktree, &["backlog", "list", "--json"], 0);
    let list: Value = serde_json::from_str(&list).unwrap();
    schemas::valid(&schema, &list);
    assert_eq!(list["data"]["items"], serde_json::json!([]));
    let public = machine.af(&worktree, &["backlog", "show", "producer-1", "--json"]);
    assert!(!public.status.success());
    assert!(!String::from_utf8_lossy(&public.stdout).contains("private evidence sentinel"));
    assert!(!machine.af(&unrelated_root, &private_args).status.success());
    let other = machine.expect(&unrelated_root, &["backlog", "inbox", "--json"], 0);
    let other: Value = serde_json::from_str(&other).unwrap();
    assert_eq!(other["data"]["reports"], serde_json::json!([]));

    let pruned = crate::common::af()
        .current_dir(&repo)
        .env("XDG_STATE_HOME", machine.state_home())
        .env("AF_STORAGE__MAX_BYTES", "1")
        .args(["storage", "prune", "--apply", "--json"])
        .output()
        .unwrap();
    assert!(pruned.status.success(), "{}", text(&pruned).1);
    assert_eq!(machine.expect(&worktree, &private_args, 0), before);
}

#[test]
fn backlog_refuses_bad_fact_and_evidence_before_capture() {
    let machine = Machine::new();
    let repo = repository(&machine.root());
    let record = ["backlog", "record", "--title", "Report", "--observed"];
    assert!(
        !machine
            .af(&repo, &[record.as_slice(), &[" \t"]].concat())
            .status
            .success()
    );

    let evidence = machine.root().join("evidence.txt");
    let link = machine.root().join("link.txt");
    std::os::unix::fs::symlink(&evidence, &link).unwrap();
    let attempt = |path: &Path| {
        let args = [
            record.as_slice(),
            &["A fact", "--evidence-file", path.to_str().unwrap()],
        ]
        .concat();
        assert!(!machine.af(&repo, &args).status.success());
    };
    std::fs::write(&evidence, [0xff]).unwrap();
    attempt(&evidence);
    std::fs::write(&evidence, vec![b'a'; 65537]).unwrap();
    attempt(&evidence);
    std::fs::write(&evidence, "real evidence").unwrap();
    attempt(&link);
    assert!(!machine.projects().exists());
}

#[test]
fn backlog_verified_cli_prints_only_the_approved_projection() {
    use af_contracts::EventType::BacklogRecordStoredV2;
    use af_store::{Cas, EventStore, NewEvent, content_id};
    use serde_json::json;

    let machine = Machine::new();
    let repo = repository(&machine.root());
    let project_id = expected_project_id(&repo);
    let store = machine
        .projects()
        .join(project_id.trim_start_matches("sha256:"));
    for id in ["private", "held", "needs-evidence"] {
        machine.expect(
            &repo,
            &[
                "backlog",
                "record",
                "--report-id",
                id,
                "--title",
                "Raw title",
                "--observed",
                "Raw fact",
            ],
            0,
        );
    }
    let authority_key = minisign::KeyPair::generate_unencrypted_keypair()
        .unwrap()
        .pk;
    let authority_id = af_store::canonical::blob_content_id(&authority_key.to_bytes());
    write_backlog_policy(&store, &project_id, &authority_key, None, &[]);

    // These fixtures represent authority records in the private Store. The CLI has no command
    // that appends them.
    let mut events = EventStore::open(store.join("events.sqlite")).unwrap();
    let cas = Cas::open_existing(store.join("cas")).unwrap();
    let digest = |byte: &str| format!("sha256:{}", byte.repeat(64));
    let mut add = |data: Value| {
        let id = content_id(&data).unwrap();
        events
            .append(
                "backlog-processing",
                &cas,
                NewEvent::new(BacklogRecordStoredV2, data),
            )
            .unwrap();
        id
    };
    let item = digest("1");
    let evidence = vec![digest("2")];
    let batch = add(json!({
        "schema": "af/BacklogBatch@2", "settlement_id": null, "project_id": project_id, "authority_id": authority_id,
        "first_sequence": "1", "last_sequence": "3",
        "report_ids": ["private", "held", "needs-evidence"],
        "scenario_id": digest("4"), "policy_id": digest("5")
    }));
    let schema = schemas::validator("backlog-v2.json");
    let mut verified_revision = String::new();
    for (id, item, disposition, reason) in [
        (
            "private",
            item.clone(),
            "verified",
            "raw verification reason",
        ),
        ("held", digest("7"), "held", "raw hold reason"),
        (
            "needs-evidence",
            digest("8"),
            "needs_evidence",
            "raw evidence request",
        ),
    ] {
        let revision = add(json!({
            "schema": "af/BacklogItemRevision@1", "project_id": project_id, "item_id": item,
            "report_ids": [id], "claim": "raw internal claim", "evidence_ids": evidence,
            "source_revision": git(&repo, &["rev-parse", "HEAD"]),
            "proposed": {"title": "Public title", "body": "Approved description"}
        }));
        let decision = add(json!({
            "schema": "af/BacklogDecision@2", "project_id": project_id, "batch_id": batch, "local_match": null,
            "revision_id": revision, "task_results": [digest("6")],
            "independent_verification_id": (disposition == "verified").then(|| digest("6")),
            "disposition": disposition, "reason": reason, "evidence_ids": evidence
        }));
        let shown = machine.json(&repo, &["backlog", "show", id, "--private", "--json"]);
        schemas::valid(&schema, &shown);
        assert_eq!(shown["data"]["report"]["observed"], "Raw fact");
        assert_eq!(
            shown["data"]["outcomes"],
            json!([{
                "decision_id": decision, "batch_id": batch, "revision_id": revision,
                "item_id": item, "local_match": null, "disposition": disposition, "reason": reason
            }])
        );
        let human = machine.expect(&repo, &["backlog", "show", id, "--private"], 0);
        assert!(human.contains(disposition) && human.contains(reason));
        assert!(!machine.af(&repo, &["backlog", "show", id]).status.success());
        if disposition == "verified" {
            verified_revision = revision;
        } else {
            assert!(
                !machine
                    .af(&repo, &["backlog", "show", &item])
                    .status
                    .success()
            );
        }
    }
    drop(events);

    let shown = machine.expect(&repo, &["backlog", "show", &item, "--json"], 0);
    let shown: Value = serde_json::from_str(&shown).unwrap();
    schemas::valid(&schema, &shown);
    assert_eq!(
        shown["data"],
        json!({
            "item_id": item,
            "revision_id": verified_revision,
            "public": {"title": "Public title", "body": "Approved description"}
        })
    );
    let human = machine.expect(&repo, &["backlog", "show", &item], 0);
    assert!(human.contains("Approved description"));
    assert!(!human.contains("raw"));
    let list = machine.expect(&repo, &["backlog", "list", "--json"], 0);
    let list: Value = serde_json::from_str(&list).unwrap();
    schemas::valid(&schema, &list);
    assert_eq!(list["data"]["items"], json!([shown["data"]]));
}

fn write_backlog_policy(
    store: &Path,
    project_id: &str,
    authority: &minisign::PublicKey,
    producer: Option<&minisign::PublicKey>,
    enrolled: &[&minisign::PublicKey],
) {
    let policy = serde_json::json!({
        "schema": "af/backlog-intake-policy@1",
        "project_id": project_id,
        "authority_key": authority.to_base64(),
        "producer_key": producer.map(minisign::PublicKey::to_base64),
        "enrolled_keys": enrolled.iter().map(|k| k.to_base64()).collect::<Vec<_>>(),
    });
    schemas::valid(
        &schemas::validator("backlog-intake-policy-v1.json"),
        &policy,
    );
    std::fs::write(store.join("backlog-intake-v1.json"), policy.to_string()).unwrap();
}

#[test]
fn backlog_offline_intake_commits_before_ack_and_replays_exactly_once() {
    use serde_json::json;
    use std::process::Stdio;

    let machine = Machine::new();
    let destination = Machine::new();
    let other_producer = Machine::new();
    let repo = repository(&machine.root());
    let destination_repo = destination.root().join("clone");
    let other_repo = other_producer.root().join("clone");
    for clone in [&destination_repo, &other_repo] {
        git(
            &repo,
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
    }

    let evidence = machine.root().join("evidence.txt");
    std::fs::write(&evidence, "private intake evidence\n").unwrap();
    let capture = |owner: &Machine, checkout: &Path, id: &str| {
        owner.json(
            checkout,
            &[
                "backlog",
                "record",
                "--report-id",
                id,
                "--title",
                "Observed issue",
                "--observed",
                "Observed condition",
                "--evidence-file",
                evidence.to_str().unwrap(),
                "--json",
            ],
        )
    };
    for id in ["offline-1", "offline-2"] {
        let captured = capture(&machine, &repo, id);
        assert!(captured["data"]["authority_receipt"].is_null());
    }
    capture(&other_producer, &other_repo, "offline-1");
    let pending = || machine.json(&repo, &["backlog", "outbox", "--json"]);
    let command_schema = schemas::validator("backlog-v2.json");
    schemas::valid(&command_schema, &pending());
    assert_eq!(
        pending()["data"]["report_ids"],
        json!(["offline-1", "offline-2"])
    );

    let authority = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    let producer = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    let second = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    let key_file = |owner: &Machine, key: &minisign::SecretKey| {
        use std::io::Write as _;
        let path = owner.root().join("signing.key");
        let mut file = af_store::local_fs::private_file_options()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(key.to_box(None).unwrap().into_string().as_bytes())
            .unwrap();
        path
    };
    let authority_key = key_file(&destination, &authority.sk);
    let producer_key = key_file(&machine, &producer.sk);
    let second_key = key_file(&other_producer, &second.sk);
    let configure =
        |owner: &Machine, checkout: &Path, producer, enrolled: &[&minisign::PublicKey]| {
            let data = owner.json(checkout, &["project", "show", "--json"]);
            write_backlog_policy(
                Path::new(data["store"].as_str().unwrap()),
                data["project_id"].as_str().unwrap(),
                &authority.pk,
                producer,
                enrolled,
            );
        };
    configure(&machine, &repo, Some(&producer.pk), &[]);
    configure(&other_producer, &other_repo, Some(&second.pk), &[]);
    configure(&destination, &destination_repo, None, &[]);

    let packet = machine.root().join("submission.json");
    let receipt_path = machine.root().join("receipt.json");
    let export = |owner: &Machine, checkout: &Path, id: &str, key: &Path| {
        let value = owner.json(
            checkout,
            &["backlog", "export", id, "--key", key.to_str().unwrap()],
        );
        schemas::valid(
            &schemas::validator("backlog-signed-submission-v1.json"),
            &value,
        );
        value
    };
    let first = export(&machine, &repo, "offline-1", &producer_key);
    let write_packet = |packet_value: &Value| {
        std::fs::write(&packet, packet_value.to_string()).unwrap();
    };
    write_packet(&first);
    let accept = [
        "backlog",
        "accept",
        packet.to_str().unwrap(),
        "--key",
        authority_key.to_str().unwrap(),
    ];
    let refuse = |args: &[&str], expected: &str| {
        let result = destination.af(&destination_repo, args);
        let (stdout, stderr) = text(&result);
        assert!(
            !result.status.success() && stdout.is_empty() && stderr.contains(expected),
            "{stdout} {stderr}"
        );
    };
    refuse(&accept, "producer is not enrolled");

    let unrelated = Machine::new();
    // Ensure a different root even on filesystems and clocks shared by both fixture checkouts.
    let other = unrelated.root().join("other");
    std::fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q"]);
    git(
        &other,
        &["commit", "--allow-empty", "-qm", "distinct Project"],
    );
    assert_ne!(expected_project_id(&repo), expected_project_id(&other));
    configure(&unrelated, &other, None, &[&producer.pk]);
    let result = unrelated.af(&other, &accept);
    assert!(text(&result).1.contains("different Project"));
    assert_eq!(
        unrelated.json(&other, &["backlog", "inbox", "--json"])["data"]["reports"],
        json!([])
    );

    configure(
        &destination,
        &destination_repo,
        None,
        &[&producer.pk, &second.pk],
    );
    let mut missing = first.clone();
    missing["body"]["report"]["evidence"][0]
        .as_object_mut()
        .unwrap()
        .remove("text");
    write_packet(&missing);
    refuse(&accept, "invalid backlog exchange document");
    let mut altered = first.clone();
    altered["body"]["report"]["evidence"][0]["text"] = json!("mismatched evidence");
    write_packet(&altered);
    refuse(&accept, "authentication failed");
    altered["signature"] = json!(
        minisign::sign(
            Some(&producer.pk),
            &producer.sk,
            af_store::canonicalize(&altered["body"]).unwrap().as_slice(),
            None,
            None,
        )
        .unwrap()
        .into_string()
    );
    write_packet(&altered);
    refuse(&accept, "differs from its recorded content identity");
    assert_eq!(
        destination.json(&destination_repo, &["backlog", "inbox", "--json"])["data"]["reports"],
        json!([])
    );
    write_packet(&first);

    let (reader, writer) = nix::unistd::pipe().unwrap();
    drop(reader);
    let status = crate::common::af()
        .current_dir(&destination_repo)
        .env("XDG_STATE_HOME", destination.state_home())
        .env("AF_SELF_OFFLINE", "1")
        .stdout(Stdio::from(writer))
        .stderr(Stdio::null())
        .args(accept)
        .status()
        .unwrap();
    assert!(
        !status.success(),
        "the first authority receipt must be lost"
    );
    let stored = destination.json(
        &destination_repo,
        &["backlog", "show", "offline-1", "--private", "--json"],
    );
    assert_eq!(stored["data"]["authority_receipt"]["sequence"], "1");
    assert_eq!(
        stored["data"]["report"]["evidence"][0]["text"],
        "private intake evidence\n"
    );
    assert_eq!(
        pending()["data"]["report_ids"],
        json!(["offline-1", "offline-2"])
    );

    let wrong_key = [
        "backlog",
        "accept",
        packet.to_str().unwrap(),
        "--key",
        producer_key.to_str().unwrap(),
    ];
    refuse(&wrong_key, "does not match configured public key");
    let ack = ["backlog", "ack", receipt_path.to_str().unwrap(), "--json"];
    let mut forged = destination.json(&destination_repo, &accept);
    forged["signature"] = json!(
        minisign::sign(
            Some(&producer.pk),
            &producer.sk,
            af_store::canonicalize(&forged["body"]).unwrap().as_slice(),
            None,
            None,
        )
        .unwrap()
        .into_string()
    );
    std::fs::write(&receipt_path, forged.to_string()).unwrap();
    let refused = machine.af(&repo, &ack);
    assert!(!refused.status.success());
    let (stdout, stderr) = text(&refused);
    assert!(stdout.contains("authentication failed") || stderr.contains("authentication failed"));
    assert_eq!(
        pending()["data"]["report_ids"],
        json!(["offline-1", "offline-2"])
    );

    let receipt_schema = schemas::validator("backlog-signed-receipt-v1.json");
    for (id, sequence) in [("offline-1", "1"), ("offline-2", "2")] {
        write_packet(&export(&machine, &repo, id, &producer_key));
        let receipt = destination.json(&destination_repo, &accept);
        schemas::valid(&receipt_schema, &receipt);
        assert_eq!(receipt["body"]["sequence"], sequence);
        assert_eq!(receipt["body"]["report_id"], id);
        assert!(!receipt.to_string().contains("private intake evidence"));
        assert_eq!(receipt, destination.json(&destination_repo, &accept));
        std::fs::write(&receipt_path, receipt.to_string()).unwrap();
        let acked = machine.json(&repo, &ack);
        schemas::valid(&command_schema, &acked);
        assert_eq!(acked, machine.json(&repo, &ack));
        assert_eq!(
            capture(&machine, &repo, id)["data"]["authority_receipt"],
            acked["data"]["authority_receipt"]
        );
    }
    assert_eq!(pending()["data"]["report_ids"], json!([]));

    write_packet(&export(
        &other_producer,
        &other_repo,
        "offline-1",
        &second_key,
    ));
    refuse(&accept, "different content or producer");
    configure(&destination, &destination_repo, None, &[&second.pk]);
    write_packet(&first);
    refuse(&accept, "producer is not enrolled");
    let inbox = destination.json(&destination_repo, &["backlog", "inbox", "--json"]);
    let reports = inbox["data"]["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0]["report_id"], "offline-1");
    assert_eq!(reports[1]["report_id"], "offline-2");

    capture(&other_producer, &other_repo, "second-producer");
    write_packet(&export(
        &other_producer,
        &other_repo,
        "second-producer",
        &second_key,
    ));
    let second_receipt = destination.json(&destination_repo, &accept);
    assert_eq!(second_receipt["body"]["sequence"], "3");
    std::fs::write(&receipt_path, second_receipt.to_string()).unwrap();
    other_producer.json(&other_repo, &ack);

    let pruned = crate::common::af()
        .current_dir(&destination_repo)
        .env("XDG_STATE_HOME", destination.state_home())
        .env("AF_STORAGE__MAX_BYTES", "1")
        .args(["storage", "prune", "--apply", "--json"])
        .output()
        .unwrap();
    assert!(pruned.status.success(), "{}", text(&pruned).1);
    assert_eq!(
        stored,
        destination.json(
            &destination_repo,
            &["backlog", "show", "offline-1", "--private", "--json"]
        )
    );
    assert_eq!(
        destination.json(&destination_repo, &["backlog", "list", "--json"])["data"]["items"],
        json!([])
    );
    assert!(
        !destination
            .af(&destination_repo, &["backlog", "show", "offline-1"])
            .status
            .success()
    );
}

#[test]
fn backlog_daily_batch_replays_frozen_intake_and_accounts_for_every_report() {
    use serde_json::json;

    let machine = Machine::new();
    let repo = repository(&machine.root());
    let authority = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    let producer = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
    let write_key = |name: &str, key: &minisign::SecretKey| {
        use std::io::Write as _;
        let path = machine.root().join(name);
        af_store::local_fs::private_file_options()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap()
            .write_all(key.to_box(None).unwrap().into_string().as_bytes())
            .unwrap();
        path
    };
    let authority_key = write_key("authority.key", &authority.sk);
    let producer_key = write_key("producer.key", &producer.sk);
    let evidence = machine.root().join("private.txt");
    std::fs::write(&evidence, "early private evidence").unwrap();
    let capture = |id| {
        machine.json(
            &repo,
            &[
                "backlog",
                "record",
                "--report-id",
                id,
                "--title",
                "Observed issue",
                "--observed",
                "Observed condition",
                "--evidence-file",
                evidence.to_str().unwrap(),
                "--json",
            ],
        )
    };
    for id in ["first", "capacity", "competing"] {
        capture(id);
    }
    std::fs::write(&evidence, "late private evidence").unwrap();
    for id in ["late", "local-only"] {
        capture(id);
    }
    let project = machine.json(&repo, &["project", "show", "--json"]);
    let project_id = project["project_id"].as_str().unwrap();
    let store = Path::new(project["store"].as_str().unwrap());
    write_backlog_policy(
        store,
        project_id,
        &authority.pk,
        Some(&producer.pk),
        &[&producer.pk],
    );
    let digest = |ch: char| format!("sha256:{}", ch.to_string().repeat(64));
    let (item, other_item) = (digest('a'), digest('b'));
    // 02:30 America/New_York, March 6 and 7 EST. March 8 has no 02:30.
    const FIRST: &str = "1772782200000";
    const BUSY: &str = "1772868600000";
    const BUDGET: &str = "1773124200000"; // March 10 at 02:30 EDT.
    const NEXT: &str = "1773297000000"; // March 12 at 02:30 EDT.
    let policy = json!({
        "schema": "af/backlog-batch-policy@2",
        "project_id": project_id,
        "authority_id": af_store::canonical::blob_content_id(&authority.pk.to_bytes()),
        "scenario_id": digest('c'),
        "destination_id": digest('d'),
        "timezone": "America/New_York",
        "hour": 2, "minute": 30, "start_unix_ms": FIRST.parse::<u64>().unwrap(),
        "lateness_ms": 60000, "run_tokens": 5, "run_wall_ms": 30000, "run_dispatches": 1,
        "rolling_tokens": 5, "rolling_window_ms": 4 * 86_400_000u64, "publication_limit": 1,
        "evidence_access": "evidence_ids", "hold_policy": "allow_local_reservations",
    });
    let policy_file = store.join("backlog-batch-policy-v2.json");
    let put_policy = |value: &Value| std::fs::write(&policy_file, value.to_string()).unwrap();
    put_policy(&policy);

    let accept = |id| {
        let packet = machine.json(
            &repo,
            &[
                "backlog",
                "export",
                id,
                "--key",
                producer_key.to_str().unwrap(),
            ],
        );
        let submission = machine.root().join("packet.json");
        std::fs::write(&submission, packet.to_string()).unwrap();
        machine.json(
            &repo,
            &[
                "backlog",
                "accept",
                submission.to_str().unwrap(),
                "--key",
                authority_key.to_str().unwrap(),
            ],
        )
    };
    let receipt = accept("first");
    assert_eq!(accept("first"), receipt);
    accept("capacity");
    accept("competing");

    let audit = || machine.json(&repo, &["backlog", "batch", "audit"]);
    let tick = |time| machine.json(&repo, &["backlog", "batch", "tick", "--at-unix-ms", time]);
    let refuse = |args: &[&str], reason: &str| {
        let output = machine.af(&repo, args);
        assert!(
            !output.status.success() && text(&output).1.contains(reason),
            "{:?}",
            text(&output)
        );
    };
    let initial = std::thread::scope(|scope| {
        let competing_tick = scope.spawn(|| tick(FIRST));
        let initial = tick(FIRST);
        assert_eq!(competing_tick.join().unwrap(), initial);
        initial
    });
    let audit_schema = schemas::validator("backlog-batch-audit-v3.json");
    schemas::valid(&audit_schema, &initial);
    let batch = initial["active_batch_id"].as_str().unwrap();
    assert_eq!(initial["high_water"], "3");
    assert_eq!(initial["closed_high_water"], "0");
    assert_eq!(initial["occurrences"].as_array().unwrap().len(), 1);
    assert_eq!(initial["occurrences"][0]["outcome"]["reserved_tokens"], 5);
    assert_eq!(
        initial["batches"][batch]["members"]
            .as_object()
            .unwrap()
            .len(),
        3
    );
    let reserve = |batch, member, item| {
        machine.json(
            &repo,
            &[
                "backlog",
                "batch",
                "settle",
                batch,
                member,
                "reserve-publication",
                "--item-id",
                item,
            ],
        )
    };
    let close = |batch, time| {
        machine.json(
            &repo,
            &["backlog", "batch", "close", batch, "--at-unix-ms", time],
        )
    };

    // Kill the local driver after AF emits its first committed disposition and before the
    // driver can close the batch. The next invocation must reload the claim from SQLite.
    let af = crate::common::af();
    let mut driver = Command::new("/bin/sh");
    driver
        .args(["-c", r#""$@" && read -r ignored"#, "batch-driver"])
        .arg(af.get_program())
        .args([
            "backlog",
            "batch",
            "settle",
            batch,
            "first",
            "reserve-publication",
            "--item-id",
            &item,
        ])
        .current_dir(&repo)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    for (key, value) in af.get_envs() {
        if let Some(value) = value {
            driver.env(key, value);
        } else {
            driver.env_remove(key);
        }
    }
    let mut driver = driver
        .env("XDG_STATE_HOME", machine.state_home())
        .spawn()
        .unwrap();
    let partial = serde_json::Deserializer::from_reader(driver.stdout.take().unwrap())
        .into_iter::<Value>()
        .next()
        .unwrap()
        .unwrap();
    driver.kill().unwrap();
    assert!(!driver.wait().unwrap().success());
    assert_eq!(audit(), partial);
    assert_eq!(reserve(batch, "first", &item), partial);
    assert_eq!(
        partial["batches"][batch]["publication_reservations"],
        json!([item])
    );
    refuse(
        &["backlog", "batch", "close", batch, "--at-unix-ms", FIRST],
        "all members",
    );
    let late = accept("late");
    assert_eq!(late["body"]["sequence"], "4");
    assert_eq!(accept("late"), late);
    let resumed = tick(FIRST);
    assert_eq!(resumed["pending_member_ids"], json!(["late"]));
    assert_eq!(resumed["batches"][batch], partial["batches"][batch]);
    assert!(!resumed.to_string().contains("late private evidence"));
    let late_digest = af_store::canonical::blob_content_id(b"late private evidence");
    assert!(!resumed["batches"][batch].to_string().contains(&late_digest));
    let mut changed = policy.clone();
    changed["publication_limit"] = json!(2);
    put_policy(&changed);
    refuse(
        &["backlog", "batch", "tick", "--at-unix-ms", BUSY],
        "during an active batch",
    );
    assert_eq!(audit(), resumed);
    put_policy(&policy);
    let overlap = tick(BUSY);
    assert_eq!(overlap["occurrences"][1]["outcome"]["kind"], "skipped_busy");
    assert_eq!(overlap["high_water"], "3");
    refuse(
        &["backlog", "batch", "settle", batch, "late", "held"],
        "outside the frozen",
    );

    let conflict = reserve(batch, "competing", &item);
    assert_eq!(
        conflict["batches"][batch]["members"]["competing"]["disposition"],
        "deferred_item_claim"
    );
    let capacity = reserve(batch, "capacity", &other_item);
    assert_eq!(
        capacity["batches"][batch]["members"]["capacity"]["disposition"],
        "deferred_publication_cap"
    );
    let closed = close(batch, BUSY);
    assert_eq!(close(batch, BUSY), closed);
    assert_eq!(closed["closed_high_water"], "3");
    assert_eq!(
        closed["pending_member_ids"],
        json!(["capacity", "competing", "late"])
    );

    let request = [
        "backlog",
        "batch",
        "reconsider",
        "--item-id",
        &item,
        "--report-id",
        "first",
        "--evidence-report-id",
        "late",
        "--eligible-unix-ms",
        NEXT,
    ];
    let reconsidered = machine.json(&repo, &request);
    assert_eq!(machine.json(&repo, &request), reconsidered);
    let reconsider_id = reconsidered["reconsiderations"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap();
    assert!(reconsidered["reconsiderations"][reconsider_id]["admitted_batch_id"].is_null());

    changed["run_tokens"] = json!(2);
    changed["evidence_access"] = json!("metadata_only");
    put_policy(&changed);
    let skipped = tick(BUDGET);
    assert_ne!(skipped["pin_id"], initial["pin_id"]);
    let occurrences = skipped["occurrences"].as_array().unwrap();
    assert_eq!(occurrences[2]["outcome"]["kind"], "skipped_missing_time");
    assert_eq!(occurrences[2]["due_unix_ms"], 1_772_953_200_000u64);
    assert_eq!(occurrences[3]["outcome"]["kind"], "skipped_missed");
    assert_eq!(occurrences[3]["due_unix_ms"], 1_773_037_800_000u64);
    assert_eq!(occurrences[4]["outcome"]["kind"], "skipped_budget");
    assert_eq!(skipped["high_water"], "3");

    let next = tick(NEXT);
    assert_eq!(next["pin_id"], skipped["pin_id"]);
    let admitted = next["occurrences"].as_array().unwrap().last().unwrap();
    assert_eq!(admitted["outcome"]["reserved_tokens"], 2);
    assert_eq!(next["batches"][batch]["policy_id"], initial["pin_id"]);
    assert_eq!(
        next["batches"][next["active_batch_id"].as_str().unwrap()]["policy_id"],
        next["pin_id"]
    );
    let next_batch = next["active_batch_id"].as_str().unwrap();
    assert_ne!(next_batch, batch);
    let members = next["batches"][next_batch]["members"].as_object().unwrap();
    assert_eq!(members.len(), 4);
    assert_eq!(members["capacity"]["item_id"], other_item);
    assert_eq!(members[reconsider_id]["evidence_report_id"], "late");
    assert_eq!(members["late"]["evidence_ids"], json!([]));
    assert_eq!(members[reconsider_id]["evidence_ids"], json!([]));
    assert_eq!(
        next["reconsiderations"][reconsider_id]["admitted_batch_id"],
        next_batch
    );
    assert_eq!(
        next["intake"][0]["report_digest"],
        receipt["body"]["report_digest"]
    );
    assert_eq!(
        next["intake"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["report_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["first", "capacity", "competing", "late"]
    );
    schemas::valid(&audit_schema, &next);
    for id in ["capacity", "competing", "late", reconsider_id] {
        machine.json(
            &repo,
            &["backlog", "batch", "settle", next_batch, id, "accounted"],
        );
    }
    let complete = close(next_batch, NEXT);
    assert_eq!(complete["closed_high_water"], "4");
    assert_eq!(complete["pending_member_ids"], json!([]));
    assert!(complete["active_batch_id"].is_null());
    assert_eq!(complete, audit());
    assert_eq!(
        machine.json(&repo, &["backlog", "list", "--json"])["data"]["items"],
        json!([])
    );
}

#[test]
fn report_collection_cold_recovery_keeps_origin_provenance() {
    use serde_json::json;
    use std::process::Stdio;

    let first = Machine::new();
    let second = Machine::new();
    let central = Machine::new();
    let excluded = Machine::new();
    let first_repo = repository(&first.root());
    let second_repo = second.root().join("clone");
    let central_repo = central.root().join("clone");
    let excluded_repo = repository(&excluded.root());
    git(&excluded_repo, &["checkout", "--orphan", "other-customer"]);
    git(
        &excluded_repo,
        &["commit", "--allow-empty", "-qm", "other customer"],
    );
    for clone in [&second_repo, &central_repo] {
        git(
            &first_repo,
            &[
                "clone",
                "-q",
                first_repo.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
    }

    let capture = |machine: &Machine, repo: &Path, id: &str| {
        let evidence = machine.root().join("evidence.txt");
        std::fs::write(
            &evidence,
            format!("private evidence in {}\n", machine.root().display()),
        )
        .unwrap();
        let output = crate::common::af()
            .current_dir(repo)
            .env("XDG_STATE_HOME", machine.state_home())
            .env_remove("AF_SELF_OFFLINE")
            .args([
                "report",
                "record",
                "--report-id",
                id,
                "--title",
                "Local title",
                "--observed",
                "Same independently observed fault",
                "--repro",
                "Private repro",
                "--evidence-file",
                evidence.to_str().unwrap(),
                "--json",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", text(&output));
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        schemas::valid(&schemas::validator("backlog-v2.json"), &receipt);
        assert!(receipt["data"]["authority_receipt"].is_null());
        assert!(!central.projects().exists() || id != "same-id");
    };
    capture(&first, &first_repo, "same-id");
    capture(&second, &second_repo, "other-id");
    capture(&excluded, &excluded_repo, "same-id");

    let setup = |machine: &Machine, repo: &Path| {
        let info = machine.json(repo, &["project", "show", "--json"]);
        (
            PathBuf::from(info["store"].as_str().unwrap()),
            info["project_id"].as_str().unwrap().to_owned(),
        )
    };
    let (first_store, project) = setup(&first, &first_repo);
    let (second_store, _) = setup(&second, &second_repo);
    let (central_store, _) = setup(&central, &central_repo);
    let (excluded_store, excluded_project) = setup(&excluded, &excluded_repo);
    assert_ne!(project, excluded_project);

    let make_key = |owner: &Machine| {
        let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let path = owner.root().join("signing.key");
        use std::io::Write as _;
        af_store::local_fs::private_file_options()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap()
            .write_all(pair.sk.to_box(None).unwrap().into_string().as_bytes())
            .unwrap();
        (path, pair)
    };
    let (authority_key, authority) = make_key(&central);
    let (first_key, producer_a) = make_key(&first);
    let (second_key, producer_b) = make_key(&second);
    let (excluded_key, outsider) = make_key(&excluded);
    write_backlog_policy(
        &first_store,
        &project,
        &authority.pk,
        Some(&producer_a.pk),
        &[],
    );
    write_backlog_policy(
        &second_store,
        &project,
        &authority.pk,
        Some(&producer_b.pk),
        &[],
    );
    write_backlog_policy(
        &excluded_store,
        &excluded_project,
        &authority.pk,
        Some(&outsider.pk),
        &[],
    );

    write_backlog_policy(
        &central_store,
        &project,
        &authority.pk,
        None,
        &[&producer_a.pk, &producer_b.pk],
    );
    let scenario = central.json(&central_repo, &["report", "collection-scenario"]);
    schemas::valid(
        &schemas::validator("scenario-bundle-v12.json"),
        &scenario["bundle"],
    );
    let grant = json!({
        "schema": "af/report-collection-grant@1",
        "project_id": project,
        "destination": central_store,
        "authority_key": authority.pk.to_base64(),
        "scenario_id": scenario["scenario_id"],
        "report_type": "af/BacklogReport@1",
        "fields": ["observed", "evidence_ids"],
        "retention_ms": 3600000,
        "analysis_budget": 2,
        "origins": [
            {"producer_key": producer_a.pk.to_base64(),
                "mount": {"state_home": first.state_home(), "signing_key": first_key}},
            {"producer_key": producer_b.pk.to_base64(),
                "mount": {"state_home": second.state_home(), "signing_key": second_key}},
        ],
    });
    let write_grant = |grant: &Value| {
        schemas::valid(
            &schemas::validator("report-collection-grant-v1.json"),
            grant,
        );
        let bytes = serde_json::to_vec(grant).unwrap();
        for store in [&central_store, &first_store, &second_store, &excluded_store] {
            std::fs::write(store.join("report-collection-grant-v1.json"), &bytes).unwrap();
        }
        af_store::canonical::blob_content_id(&bytes)
    };
    let mut fabricated = grant.clone();
    fabricated["scenario_id"] = json!(format!("sha256:{}", "1".repeat(64)));
    let fabricated_pin = write_grant(&fabricated);
    let refused = central.af(
        &central_repo,
        &[
            "report",
            "collection",
            "--grant-id",
            &fabricated_pin,
            "run",
            "--key",
            authority_key.to_str().unwrap(),
        ],
    );
    assert!(!refused.status.success());
    assert!(
        text(&refused)
            .1
            .contains("does not pin the shipped Scenario")
    );
    let pin = write_grant(&grant);
    let options = ["report", "collection", "--grant-id", &pin];
    let args = |tail: &[&str]| {
        options
            .iter()
            .copied()
            .chain(tail.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let run = |machine: &Machine, repo: &Path, tail: &[&str]| {
        let argv = args(tail);
        machine.json(repo, &argv.iter().map(String::as_str).collect::<Vec<_>>())
    };
    let collect = |tail: &[&str]| run(&central, &central_repo, tail);
    let pending = |machine: &Machine, repo: &Path| {
        machine.json(repo, &["backlog", "outbox", "--json"])["data"]["report_ids"].clone()
    };

    let collection_pending = |machine: &Machine, repo: &Path| run(machine, repo, &["outbox"]);
    let native_deliver = |machine: &Machine, repo: &Path, id: &str, key: &Path| {
        let packet = machine.json(
            repo,
            &["backlog", "export", id, "--key", key.to_str().unwrap()],
        );
        let packet_path = machine.root().join("native-packet.json");
        std::fs::write(&packet_path, packet.to_string()).unwrap();
        let receipt = central.json(
            &central_repo,
            &[
                "backlog",
                "accept",
                packet_path.to_str().unwrap(),
                "--key",
                authority_key.to_str().unwrap(),
            ],
        );
        std::fs::write(&packet_path, receipt.to_string()).unwrap();
        machine.json(
            repo,
            &["backlog", "ack", packet_path.to_str().unwrap(), "--json"],
        );
    };
    native_deliver(&first, &first_repo, "same-id", &first_key);
    assert_eq!(pending(&first, &first_repo), json!([]));
    assert_eq!(collection_pending(&first, &first_repo), json!(["same-id"]));
    let packet = run(
        &first,
        &first_repo,
        &["export", "same-id", "--key", first_key.to_str().unwrap()],
    );
    schemas::valid(
        &schemas::validator("report-collection-export-v1.json"),
        &packet,
    );
    assert!(!packet.to_string().contains("Private repro"));
    assert!(!packet.to_string().contains("private evidence in"));
    let outsider_args = args(&["export", "same-id", "--key", excluded_key.to_str().unwrap()]);
    let denied = excluded.af(
        &excluded_repo,
        &outsider_args.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert!(text(&denied).1.contains("grant scope"));
    let packet_path = first.root().join("packet.json");
    let write_packet = |value: &Value| std::fs::write(&packet_path, value.to_string()).unwrap();
    write_packet(&packet);
    let accept = [
        "accept",
        packet_path.to_str().unwrap(),
        "--key",
        authority_key.to_str().unwrap(),
    ];
    let (reader, writer) = nix::unistd::pipe().unwrap();
    drop(reader);
    let status = crate::common::af()
        .current_dir(&central_repo)
        .env("XDG_STATE_HOME", central.state_home())
        .args(args(&accept))
        .stdout(Stdio::from(writer))
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success(), "fixture lost the receipt channel");
    assert_eq!(collection_pending(&first, &first_repo), json!(["same-id"]));
    let committed = collect(&["show"]);
    assert_eq!(committed["ledger"].as_array().unwrap().len(), 1);

    let receipt = collect(&accept);
    assert_eq!(receipt, collect(&accept));
    assert_eq!(receipt["body"]["sequence"], "1");
    schemas::valid(
        &schemas::validator("report-collection-receipt-v1.json"),
        &receipt,
    );
    let receipt_path = first.root().join("collection-receipt.json");
    std::fs::write(&receipt_path, receipt.to_string()).unwrap();
    let rejected = first.af(
        &first_repo,
        &["backlog", "ack", receipt_path.to_str().unwrap()],
    );
    assert!(!rejected.status.success());
    let a = run(
        &first,
        &first_repo,
        &["ack", receipt_path.to_str().unwrap()],
    );
    assert_eq!(
        a,
        run(
            &first,
            &first_repo,
            &["ack", receipt_path.to_str().unwrap()]
        )
    );
    assert_eq!(collection_pending(&first, &first_repo), json!([]));
    let signed = |mut changed: Value, refresh_digest: bool| {
        if refresh_digest {
            let body = &changed["body"];
            changed["projection_digest"] = json!(
                af_store::content_id(&json!([
                    changed["schema"],
                    body["destination_id"],
                    body["source"],
                    body["fields"],
                ]))
                .unwrap()
            );
        }
        changed["signature"] = json!(
            minisign::sign(
                Some(&producer_a.pk),
                &producer_a.sk,
                af_store::canonicalize(&json!([
                    changed["schema"],
                    changed["body"],
                    changed["projection_digest"],
                ]))
                .unwrap()
                .as_slice(),
                None,
                None,
            )
            .unwrap()
            .into_string()
        );
        changed
    };
    let accept_args = args(&accept);
    let accept_args = accept_args.iter().map(String::as_str).collect::<Vec<_>>();
    let mut altered = packet.clone();
    altered["body"]["fields"]["observed"] = json!("changed under the same identity");
    write_packet(&signed(altered.clone(), false));
    assert!(
        text(&central.af(&central_repo, &accept_args))
            .1
            .contains("projection digest")
    );
    write_packet(&signed(altered, true));
    assert!(
        text(&central.af(&central_repo, &accept_args))
            .1
            .contains("immutable import identity")
    );

    let mut foreign = packet.clone();
    foreign["body"]["source"]["project_id"] = json!(excluded_project);
    write_packet(&signed(foreign, true));
    assert!(
        text(&central.af(&central_repo, &accept_args))
            .1
            .contains("different Project")
    );
    assert_eq!(collect(&["show"])["ledger"], committed["ledger"]);

    let offline = first.root().join("offline");
    std::fs::rename(first.state_home(), &offline).unwrap();
    let progress = collect(&["run", "--key", authority_key.to_str().unwrap()]);
    let enrolled_a = packet["body"]["source"]["producer_incarnation"]
        .as_str()
        .unwrap();
    assert_eq!(progress["coverage"][enrolled_a]["cursor"], 1);
    assert_eq!(progress["coverage"][enrolled_a]["pending"], true);
    assert!(progress["coverage"][enrolled_a]["lag"].is_null());
    assert_eq!(progress["observation_count"], 2);
    assert_eq!(pending(&second, &second_repo), json!(["other-id"]));
    assert_eq!(collection_pending(&second, &second_repo), json!([]));
    native_deliver(&second, &second_repo, "other-id", &second_key);
    std::fs::rename(offline, first.state_home()).unwrap();
    assert_eq!(collection_pending(&first, &first_repo), json!([]));

    let frozen = collect(&["freeze", "batch-a"])["batches"][0].clone();
    assert_eq!(frozen["cutoff"], 2);
    assert_eq!(frozen["analysis_budget"], 2);
    assert_eq!(frozen["members"], json!([1, 2]));
    capture(&second, &second_repo, "later");
    let run_args = [
        "run",
        "--key",
        authority_key.to_str().unwrap(),
        "--batch-id",
        "batch-a",
        "--run-id",
        "original-run",
    ];
    let resumed = collect(&run_args);
    let run_id = resumed["scenario_run_id"].as_str().unwrap();
    let recorded = central.json(&central_repo, &["scenario", "show", run_id, "--json"]);
    assert_eq!(recorded["status"], "succeeded");
    assert_eq!(recorded["limits"]["max_tokens"], 0);
    assert_eq!(
        resumed["action_receipt"],
        recorded["frames"]["root"]["outputs"]["collection"]["value"]
    );
    let evidence: Value = serde_json::from_str(
        recorded["frames"]["root"]["outputs"]["collection"]["value"]["evidence"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(evidence["grant_id"], pin);
    assert_eq!(evidence["batch"], frozen);
    assert_eq!(resumed["observation_count"], 3);
    assert_eq!(resumed["batch"], frozen);
    let view = collect(&["show"]);
    schemas::valid(
        &schemas::validator("report-collection-result-v2.json"),
        &view,
    );
    assert_eq!(view["analyses"][0]["paid_inference_calls"], 0);
    let sources = view["analyses"][0]["items"][0]["sources"]
        .as_array()
        .unwrap();
    assert_eq!(sources.len(), 2);
    assert_ne!(
        sources[0]["source"]["producer_incarnation"],
        sources[1]["source"]["producer_incarnation"]
    );
    assert_ne!(
        sources[0]["fields"]["evidence_ids"],
        sources[1]["fields"]["evidence_ids"]
    );
    assert_eq!(pending(&first, &first_repo), json!([]));
    assert_eq!(pending(&second, &second_repo), json!(["later"]));
    assert_eq!(pending(&excluded, &excluded_repo), json!(["same-id"]));
    let split = collect(&["analyze", "batch-a", "split", "--split", "2"]);
    let split_items = split["analyses"][1]["items"].as_array().unwrap();
    assert_eq!(split_items.len(), 2);
    assert_eq!(split_items[0]["sources"][0], sources[0]);
    assert_eq!(split_items[1]["sources"][0], sources[1]);
    assert_eq!(split["analyses"][1]["disputed"], json!([2]));

    let mut expanded = grant.clone();
    expanded["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!("repro"));
    let expanded_pin = write_grant(&expanded);
    let scoped = |machine: &Machine, repo: &Path, tail: &[&str]| {
        let mut argv = vec!["report", "collection", "--grant-id", expanded_pin.as_str()];
        argv.extend_from_slice(tail);
        machine.json(repo, &argv)
    };
    assert_eq!(scoped(&first, &first_repo, &["outbox"]), json!(["same-id"]));
    let old_ack = first.af(
        &first_repo,
        &[
            "report",
            "collection",
            "--grant-id",
            &expanded_pin,
            "ack",
            receipt_path.to_str().unwrap(),
        ],
    );
    assert!(
        text(&old_ack)
            .1
            .contains("does not cover the exact local Report")
    );
    let expanded_packet = scoped(
        &first,
        &first_repo,
        &["export", "same-id", "--key", first_key.to_str().unwrap()],
    );
    assert_eq!(expanded_packet["body"]["source"], packet["body"]["source"]);
    assert_ne!(
        expanded_packet["projection_digest"],
        packet["projection_digest"]
    );

    let mut changed_source = expanded_packet.clone();
    changed_source["body"]["source"]["report_digest"] = json!(format!("sha256:{}", "2".repeat(64)));
    write_packet(&signed(changed_source, true));
    let conflict = central.af(
        &central_repo,
        &[
            "report",
            "collection",
            "--grant-id",
            &expanded_pin,
            "accept",
            packet_path.to_str().unwrap(),
            "--key",
            authority_key.to_str().unwrap(),
        ],
    );
    assert!(text(&conflict).1.contains("immutable import identity"));

    write_packet(&expanded_packet);
    let expanded_receipt = scoped(&central, &central_repo, &accept);
    assert_eq!(expanded_receipt["body"]["sequence"], "4");
    assert_eq!(scoped(&central, &central_repo, &accept), expanded_receipt);
    assert_eq!(scoped(&first, &first_repo, &["outbox"]), json!(["same-id"]));
    let expanded_run = scoped(
        &central,
        &central_repo,
        &[
            "run",
            "--key",
            authority_key.to_str().unwrap(),
            "--run-id",
            "expanded-run",
        ],
    );
    assert_eq!(expanded_run["observation_count"], 3);
    assert!(
        expanded_run["coverage"][enrolled_a]["cursor"]
            .as_u64()
            .unwrap()
            > resumed["coverage"][enrolled_a]["cursor"].as_u64().unwrap()
    );
    assert_eq!(scoped(&first, &first_repo, &["outbox"]), json!([]));
    let expanded_view = scoped(&central, &central_repo, &["show"]);
    assert_eq!(expanded_view["ledger"].as_array().unwrap().len(), 3);
    let projection = expanded_view["ledger"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["source"] == packet["body"]["source"])
        .unwrap();
    assert_eq!(
        projection["fields"]["repro"],
        expanded_packet["body"]["fields"]["repro"]
    );
    assert!(projection["fields"]["repro"].is_string());
    assert_eq!(expanded_view["analyses"], split["analyses"]);

    assert_eq!(write_grant(&grant), pin);
    assert_eq!(collect(&run_args), resumed);
    let withdrawn = collect(&["withdraw", "1"]);
    assert_eq!(withdrawn["analyses"][0]["items"], json!([]));
    assert_eq!(
        withdrawn["analyses"][1]["items"].as_array().unwrap().len(),
        1
    );
    write_packet(&packet);
    assert_eq!(collect(&accept), receipt);
    assert_eq!(collect(&["show"])["ledger"], withdrawn["ledger"]);
    let stored: Value = serde_json::from_slice(
        &std::fs::read(central_store.join("report-collection-v3.json")).unwrap(),
    )
    .unwrap();
    schemas::valid(
        &schemas::validator("report-collection-store-v3.json"),
        &stored,
    );
    assert!(stored["imports"][0]["fields"].is_null());
    assert!(stored["imports"][3]["fields"].is_null());
    assert_eq!(stored["imports"][0]["receipt"], receipt);
    assert_eq!(stored["imports"][3]["receipt"], expanded_receipt);

    let mut revoked = grant.clone();
    revoked["origins"].as_array_mut().unwrap().pop();
    let new_pin = write_grant(&revoked);
    let revoked_view = central.json(
        &central_repo,
        &["report", "collection", "--grant-id", &new_pin, "show"],
    );
    assert_eq!(revoked_view["ledger"], json!([]));
    assert_eq!(revoked_view["analyses"][1]["items"], json!([]));
    assert_eq!(revoked_view["coverage"].as_object().unwrap().len(), 1);
    assert_eq!(pin, write_grant(&grant));
    // Start after the prior cursor (same-id) and fill one window with conflicts before zz-valid.
    for number in 0..64 {
        let id = format!("same-id-blocked-{number:02}");
        capture(&first, &first_repo, &id);
        let mut conflicting = packet.clone();
        conflicting["body"]["source"]["report_id"] = json!(id);
        write_packet(&signed(conflicting, true));
        collect(&accept);
    }
    capture(&first, &first_repo, "zz-valid");
    let run = ["run", "--key", authority_key.to_str().unwrap()];
    let rejected = collect(&run);
    let rejected_reports = collect(&["show"])["coverage"][enrolled_a]["rejected_reports"].clone();
    assert_eq!(rejected_reports.as_array().unwrap().len(), 64);
    assert_eq!(rejected["coverage"][enrolled_a]["rejected_count"], 64);
    assert_eq!(rejected["coverage"][enrolled_a]["lag"], 65);
    let advanced = collect(&run);
    assert_eq!(advanced["coverage"][enrolled_a]["lag"], 64);
    assert_eq!(advanced["coverage"][enrolled_a]["rejected_count"], 64);
    let view = collect(&["show"]);
    assert_eq!(
        view["coverage"][enrolled_a]["rejected_reports"],
        rejected_reports
    );
    assert!(
        view["ledger"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["source"]["report_id"] == "zz-valid")
    );
}
