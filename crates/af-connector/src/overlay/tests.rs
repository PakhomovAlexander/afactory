use super::*;
use crate::{
    Connector,
    protocol::{EffectClass, Protocol, ToolDescriptor},
    schema_digest,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

struct Fixture {
    root: TempDir,
    original: PathBuf,
    git: PathBuf,
    base: String,
    pack: Vec<u8>,
    patch: Vec<u8>,
    followup: Vec<u8>,
    disallowed: Vec<u8>,
}

impl Fixture {
    fn new() -> Self {
        #[cfg(target_os = "macos")]
        let git: PathBuf = [
            "/Library/Developer/CommandLineTools/usr/bin/git",
            "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .expect("native Git");
        #[cfg(not(target_os = "macos"))]
        let git = PathBuf::from("/usr/bin/git");

        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original");
        fs::create_dir(&original).unwrap();
        let mut fixture = Self {
            root,
            original,
            git,
            base: String::new(),
            pack: vec![],
            patch: vec![],
            followup: vec![],
            disallowed: vec![],
        };
        fixture.git(&["init", "--quiet", "--template="], None);
        fs::write(fixture.original.join("answer"), b"before\n").unwrap();
        fs::write(fixture.original.join("other"), b"keep\n").unwrap();
        fixture.git(&["add", "answer", "other"], None);
        fixture.git(&["commit", "--quiet", "-m", "base"], None);
        fixture.base = oid(&fixture.git(&["rev-parse", "HEAD"], None)).unwrap();
        fixture.pack = fixture.git(
            &["pack-objects", "--stdout", "--revs"],
            Some(format!("{}\n", fixture.base).as_bytes()),
        );
        fs::write(fixture.original.join("answer"), b"after\n").unwrap();
        fixture.patch = fixture.git(&["diff", "--binary", "--", "answer"], None);
        fixture.git(&["add", "answer"], None);
        fs::write(fixture.original.join("answer"), b"after again\n").unwrap();
        fixture.followup = fixture.git(&["diff", "--binary", "--", "answer"], None);
        fs::write(fixture.original.join("other"), b"out of scope\n").unwrap();
        fixture.disallowed = fixture.git(&["diff", "--binary", "--", "other"], None);
        fixture.git(&["reset", "--hard", "HEAD"], None);
        fixture
    }

    fn git(&self, args: &[&str], input: Option<&[u8]>) -> Vec<u8> {
        let mut command = Command::new(&self.git);
        command
            .current_dir(&self.original)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if let Some(input) = input {
            child.stdin.take().unwrap().write_all(input).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn connector(&self, git: &Path, confined: bool) -> Connector {
        let vendor = self.root.path().join("cache-root/vendor");
        fs::create_dir_all(&vendor).unwrap();
        fs::write(vendor.join("cache-entry"), b"pinned\n").unwrap();
        let alias = self.root.path().join("vendor-alias");
        std::os::unix::fs::symlink(vendor, &alias).unwrap();
        let profiles = BTreeMap::from([
            (
                "answer".into(),
                profile("IFS= read -r line < answer && [ \"$line\" = after ]"),
            ),
            (
                "followup".into(),
                profile("IFS= read -r line < answer && [ \"$line\" = 'after again' ]"),
            ),
            (
                "vendor".into(),
                CheckProfile {
                    vendor_cargo_home: Some(alias),
                    ..profile(
                        r#"IFS= read -r line < "$CARGO_HOME/cache-entry" && [ "$line" = pinned ]"#,
                    )
                },
            ),
            (
                "vendor_write".into(),
                CheckProfile {
                    vendor_cargo_home: Some(self.root.path().join("vendor-alias")),
                    ..profile(r#": > "$CARGO_HOME/cache-entry""#)
                },
            ),
            ("cancel".into(), profile(": > started; while :; do :; done")),
            ("other_binary".into(), profile("exec /usr/bin/true")),
            (
                "worktree".into(),
                profile(
                    r#"IFS= read -r line < answer && [ "$line" = before ] &&
                       IFS= read -r line < other && [ "$line" = keep ] &&
                       [ ! -e .git ] && [ "${CARGO_NET_OFFLINE-}" = true ] &&
                       [ -z "${GIT_CONFIG_GLOBAL+x}${GIT_AUTHOR_NAME+x}${CARGO_HOME+x}" ]"#,
                ),
            ),
            (
                "isolation".into(),
                profile(&format!(
                    "[ -z \"${{HOME-}}\" ] && {}
                     ! IFS= read -r setup < ../.git/config &&
                     ! IFS= read -r hidden < '{}'",
                    if cfg!(target_os = "linux") {
                        "[ ! -e /dev/urandom ] &&"
                    } else {
                        ""
                    },
                    self.original.join("other").display()
                )),
            ),
        ]);
        let mut overlay = Overlay::new(
            OverlayScope {
                base_sha: self.base.clone(),
                base_tree_ref: digest(&self.pack),
                changed_paths: BTreeSet::from(["answer".into()]),
            },
            git.to_owned(),
            self.root.path().into(),
            profiles,
            [
                descriptor(
                    EXEC,
                    EffectClass::SandboxExec,
                    &["tree_ref", "profile"],
                    &["passed", "exit_code"],
                ),
                descriptor(
                    APPLY,
                    EffectClass::CasMutation,
                    &["base_tree_ref", "base_sha", "patch_ref"],
                    &["patch_ref", "tree_ref"],
                ),
                descriptor(
                    SEAL,
                    EffectClass::CasMutation,
                    &["base_tree_ref", "base_sha", "patch_ref"],
                    &[
                        "base_sha",
                        "commit_sha",
                        "tree_ref",
                        "diff_ref",
                        "diff_digest",
                        "changed_paths",
                    ],
                ),
            ],
        )
        .unwrap();
        if !confined {
            overlay.fixture_execute = Some(execute_fixture);
        }
        let protocol_digest = schema_digest(&json!({})).unwrap();
        let protocol = Protocol::rc1(protocol_digest.clone(), protocol_digest).unwrap();
        Connector::new("/missing-agent".into(), protocol, [])
            .unwrap()
            .with_overlay(overlay)
    }

    fn exec(
        &self,
        connector: &Connector,
        reference: &str,
        profile: &str,
        cancel: &AtomicBool,
    ) -> Result<Value, Error> {
        self.call(
            connector,
            EXEC,
            json!({"tree_ref": reference, "profile": profile}),
            None,
            cancel,
        )
    }

    fn patch_args(&self, tree: &str, patch: &str) -> Value {
        json!({"base_tree_ref": tree, "base_sha": self.base, "patch_ref": patch})
    }

    fn apply(&self, connector: &Connector, tree: &str, patch: &[u8]) -> Result<Value, Error> {
        self.call(
            connector,
            APPLY,
            self.patch_args(tree, &digest(patch)),
            Some(patch),
            &AtomicBool::new(false),
        )
    }

    fn call(
        &self,
        connector: &Connector,
        name: &str,
        arguments: Value,
        patch: Option<&[u8]>,
        cancel: &AtomicBool,
    ) -> Result<Value, Error> {
        let reference = digest(&self.pack);
        let mut mounts = vec![mount("base_tree", &self.pack)];
        if let Some(patch) = patch {
            mounts.push(mount("patch", patch));
        }
        connector.invoke_with_descriptors(
            Invocation {
                operation: name,
                arguments,
                mounts: vec![],
                resource: Some(&reference),
                permit: None,
                timeout: Duration::from_secs(10),
                cancellation: cancel,
            },
            mounts,
        )
    }

    fn clean(&self) {
        assert!(fs::read_dir(self.root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("afl-overlay-")
        }));
        assert_eq!(fs::read(self.original.join("answer")).unwrap(), b"before\n");
        assert_eq!(fs::read(self.original.join("other")).unwrap(), b"keep\n");
        assert!(self.git(&["status", "--porcelain"], None).is_empty());
        assert_eq!(
            oid(&self.git(&["rev-parse", "HEAD"], None)).unwrap(),
            self.base
        );
    }
}

// The small deterministic Git fixtures also run inside Workers that cannot
// nest a sandbox. Production has only the confined transport.
fn execute_fixture(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
    let input = invocation.input.as_deref().unwrap_or_default();
    assert!(input.len() <= 4096, "fixture stdin must fit in a pipe");
    let mut child = Command::new(invocation.program)
        .current_dir(invocation.tree)
        .env_clear()
        .envs(invocation.environment.iter().copied())
        .args(invocation.arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    while child.try_wait().unwrap().is_none() {
        let stopped = if invocation.cancellation.load(Ordering::Acquire) {
            Error::Cancelled
        } else if Instant::now() >= invocation.deadline {
            Error::TimedOut
        } else {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        let _ = child.kill();
        child.wait().unwrap();
        return Err(stopped);
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.stdout.len() <= invocation.output_limit);
    let stderr_complete = output.stderr.len() <= invocation.output_limit;
    let stderr_diagnostic = (!output.status.success())
        .then(|| {
            af_extension::screen_overlay_stderr(
                &output.stderr,
                stderr_complete,
                Some(invocation.tree),
            )
        })
        .flatten();
    Ok(OverlayOutput {
        status: output.status,
        stdout: output.stdout,
        stderr_diagnostic,
        complete: true,
    })
}

fn mount(name: &str, bytes: &[u8]) -> UnixMount {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    let reference = digest(bytes);
    UnixMount::bind(
        name.into(),
        reference.clone(),
        bytes.len() as u64,
        Some(reference),
        File::open(file.path()).unwrap(),
    )
    .unwrap()
}

fn profile(script: &str) -> CheckProfile {
    CheckProfile {
        // macOS sh dispatches to another executable. Declare the shell that
        // actually runs the script so Seatbelt can admit only that executable.
        program: if cfg!(target_os = "macos") {
            "/bin/bash"
        } else {
            "/bin/sh"
        }
        .into(),
        arguments: vec!["-c".into(), script.into()],
        vendor_cargo_home: None,
    }
}

fn descriptor(name: &str, effect_class: EffectClass, args: &[&str], result: &[&str]) -> Operation {
    let args = json!({
        "type": "object", "required": args, "additionalProperties": false,
        "properties": args.iter().map(|field| ((*field).to_owned(), json!({"type": "string"}))).collect::<serde_json::Map<_, _>>(),
    });
    Operation::new(
        ToolDescriptor {
            name: name.into(),
            args_schema_digest: schema_digest(&args).unwrap(),
            args_schema: args.as_object().unwrap().clone(),
            effect_class,
            max_result_bytes: 8192,
        },
        &json!({"type":"object", "required": result, "maxProperties": result.len()}),
    )
    .unwrap()
}

fn exercise(fixture: &Fixture, connector: &Connector) {
    let base = digest(&fixture.pack);
    let cancel = AtomicBool::new(false);
    assert_eq!(
        fixture.exec(connector, &base, "worktree", &cancel),
        Ok(json!({"passed": true, "exit_code": 0})),
        "materialized worktree and check environment"
    );
    assert_eq!(
        fixture.exec(connector, &base, "answer", &cancel),
        Ok(json!({"passed": false, "exit_code": 1}))
    );
    let result = std::thread::scope(|scope| {
        let other = scope.spawn(|| fixture.apply(connector, &base, &fixture.patch).unwrap());
        let result = fixture.apply(connector, &base, &fixture.patch).unwrap();
        assert_eq!(other.join().unwrap(), result);
        result
    });
    assert_eq!(
        fixture.apply(connector, &base, &fixture.patch).unwrap(),
        result
    );

    let tree = result["tree_ref"].as_str().unwrap();
    assert_eq!(
        fixture.exec(connector, tree, "answer", &cancel),
        Ok(json!({"passed": true, "exit_code": 0}))
    );

    let next = fixture.apply(connector, tree, &fixture.followup).unwrap();
    let patch = next["patch_ref"].as_str().unwrap();
    let sealed = fixture
        .call(
            connector,
            SEAL,
            fixture.patch_args(&base, patch),
            None,
            &cancel,
        )
        .unwrap();
    assert_eq!(sealed["base_sha"], fixture.base);
    assert_eq!(sealed["changed_paths"], json!(["answer"]));
    assert_eq!(sealed["tree_ref"], next["tree_ref"]);
    assert_eq!(sealed["diff_ref"], sealed["diff_digest"]);
    let diff = connector.overlay_artifact(patch).unwrap();
    assert_eq!(digest(&diff), patch);
    let diff = std::str::from_utf8(&diff).unwrap();
    assert!(diff.contains("-before\n+after again\n"), "{diff}");
    let next_tree = next["tree_ref"].as_str().unwrap();
    assert_eq!(
        digest(&connector.overlay_artifact(next_tree).unwrap()),
        next_tree
    );
    assert_eq!(
        fixture.exec(connector, next_tree, "followup", &cancel),
        Ok(json!({"passed": true, "exit_code": 0}))
    );
    fixture.clean();
}

#[test]
fn stage_seal_and_check_real_bytes_through_public_dispatch() {
    let fixture = Fixture::new();
    exercise(&fixture, &fixture.connector(&fixture.git, false));
}

#[test]
fn source_text_reads_only_admitted_files_at_the_verified_tree() {
    let fixture = Fixture::new();
    let mut overlay = Overlay::new(
        OverlayScope {
            base_sha: fixture.base.clone(),
            base_tree_ref: digest(&fixture.pack),
            changed_paths: BTreeSet::from(["answer".into()]),
        },
        fixture.git.clone(),
        fixture.root.path().into(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);
    let deadline = Instant::now() + Duration::from_secs(10);
    let cancel = AtomicBool::new(false);
    let (tree, diff) = overlay
        .snapshot(
            fixture.pack.clone(),
            None,
            Some(&fixture.patch),
            deadline,
            &cancel,
        )
        .unwrap();
    let read = |diff: &[u8], limit| {
        overlay.source_text(fixture.pack.clone(), &tree, diff, limit, deadline, &cancel)
    };
    assert_eq!(
        read(&diff, 12).unwrap(),
        BTreeMap::from([("answer".into(), "after\n".into())])
    );
    assert_eq!(read(&diff, 11), Err(Error::MountUnavailable));
    assert_eq!(read(b"", 12), Err(Error::MountUnavailable));
    fixture.clean();
}

fn confinement_refused() -> bool {
    if std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_some() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let probe = Command::new("/usr/bin/sandbox-exec")
            .args([
                "-p",
                r#"(version 1)(deny default)(allow process-exec (literal "/usr/bin/true"))"#,
                "/usr/bin/true",
            ])
            .output()
            .unwrap();
        !probe.status.success()
            && String::from_utf8_lossy(&probe.stderr)
                .contains("sandbox_apply: Operation not permitted")
    }
    #[cfg(not(target_os = "macos"))]
    true
}

#[test]
fn real_launcher_checks_tree_applies_seals_and_checks_two_rounds() {
    let fixture = Fixture::new();
    let connector = fixture.connector(&fixture.git, true);
    let base = digest(&fixture.pack);
    let run = fixture.exec(&connector, &base, "isolation", &AtomicBool::new(false));
    if run == Err(Error::ConfinementUnavailable) && confinement_refused() {
        eprintln!(
            "Nested confinement unavailable. Set AF_REQUIRE_OVERLAY_CONFINEMENT=1 on a qualifying host."
        );
        fixture.clean();
        return;
    }
    assert_eq!(
        run,
        Ok(json!({"passed": true, "exit_code": 0})),
        "host source and home isolation"
    );
    let cancel = AtomicBool::new(false);
    assert_eq!(
        fixture.exec(&connector, &base, "vendor", &cancel),
        Ok(json!({"passed": true, "exit_code": 0})),
        "declared read-only vendor input"
    );
    for profile in ["vendor_write", "other_binary"] {
        let denied = fixture.exec(&connector, &base, profile, &cancel).unwrap();
        assert_eq!(denied["passed"], false, "{profile}");
    }
    assert_eq!(
        fs::read(fixture.root.path().join("cache-root/vendor/cache-entry")).unwrap(),
        b"pinned\n"
    );
    exercise(&fixture, &connector);
}

#[test]
fn unavailable_launcher_never_runs_a_check() {
    let fixture = Fixture::new();
    let connector = fixture.connector(&fixture.root.path().join("missing-git"), true);
    let base = digest(&fixture.pack);
    assert_eq!(
        fixture.exec(&connector, &base, "answer", &AtomicBool::new(false)),
        Err(Error::ConfinementUnavailable)
    );
    fixture.clean();
}

#[test]
fn refuses_wrong_base_scope_mounts_and_publication() {
    let fixture = Fixture::new();
    let connector = fixture.connector(&fixture.git, false);
    let base = digest(&fixture.pack);
    let cancel = AtomicBool::new(false);
    let mut args = fixture.patch_args(&base, &digest(&fixture.patch));
    args["base_sha"] = json!("0".repeat(40));
    assert_eq!(
        fixture.call(&connector, APPLY, args, None, &cancel),
        Err(Error::PermitDenied)
    );

    let request = Invocation {
        operation: APPLY,
        arguments: fixture.patch_args(&base, &digest(&fixture.patch)),
        mounts: vec![],
        resource: Some("different resource"),
        permit: None,
        timeout: Duration::from_secs(10),
        cancellation: &cancel,
    };
    assert_eq!(
        connector.invoke_with_descriptors(request, vec![]),
        Err(Error::PermitDenied)
    );
    let read_permit = crate::ReadPermit::https_get(
        APPLY.into(),
        base.clone(),
        "fixture.invalid".into(),
        "127.0.0.1".parse().unwrap(),
        "/fixture".into(),
    )
    .unwrap();
    let request = Invocation {
        operation: APPLY,
        arguments: fixture.patch_args(&base, &digest(&fixture.patch)),
        mounts: vec![],
        resource: Some(&base),
        permit: Some(read_permit),
        timeout: Duration::from_secs(10),
        cancellation: &cancel,
    };
    assert_eq!(
        connector.invoke_with_descriptors(request, vec![]),
        Err(Error::PermitDenied)
    );
    assert_eq!(
        fixture.exec(&connector, &base, "/bin/sh", &cancel),
        Err(Error::PermitDenied)
    );
    assert_eq!(
        fixture.call(
            &connector,
            APPLY,
            fixture.patch_args(&base, &digest(&fixture.patch)),
            Some(&fixture.disallowed),
            &cancel
        ),
        Err(Error::MountUnavailable)
    );
    assert_eq!(
        fixture.call(&connector, "@af/git.open_pr@1", json!({}), None, &cancel),
        Err(Error::OperationUnavailable)
    );
    let disallowed = fixture.apply(&connector, &base, &fixture.disallowed);
    assert_eq!(disallowed, Err(Error::PermitDenied));
    assert_eq!(
        fixture.apply(&connector, &base, b"not a patch"),
        Err(Error::AgentFailed)
    );
    fixture.clean();
}

#[test]
fn cancellation_kills_the_running_check_and_removes_its_tree() {
    let fixture = Fixture::new();
    let connector = fixture.connector(&fixture.git, false);
    let base = digest(&fixture.pack);
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| fixture.exec(&connector, &base, "cancel", &cancel));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fs::read_dir(fixture.root.path())
            .unwrap()
            .any(|entry| entry.unwrap().path().join("worktree/started").exists())
        {
            assert!(Instant::now() < deadline, "check never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.store(true, Ordering::Release);
        assert_eq!(running.join().unwrap(), Err(Error::Cancelled));
    });
    fixture.clean();
}

#[test]
fn benchmark_baseline_materializes_pinned_bytes_after_ref_moves() {
    let fixture = Fixture::new();
    let branch = "refs/heads/requested";
    fixture.git(&["update-ref", branch, &fixture.base], None);
    let pinned = oid(&fixture.git(&["rev-parse", branch], None)).unwrap();
    let tree = oid(&fixture.git(&["rev-parse", "HEAD^{tree}"], None)).unwrap();
    let tree_bytes = fixture.git(&["cat-file", "tree", &tree], None);

    fs::write(fixture.original.join("answer"), b"other commit\n").unwrap();
    fixture.git(&["commit", "-am", "checked out elsewhere"], None);
    let current = oid(&fixture.git(&["rev-parse", "HEAD"], None)).unwrap();
    fixture.git(&["update-ref", branch, &current], None);
    fs::write(fixture.original.join("answer"), b"dirty change\n").unwrap();
    fs::write(fixture.original.join("untracked"), b"dirty scratch\n").unwrap();

    let prepare = |expected_tree| {
        let mut overlay = Overlay::new(
            OverlayScope {
                base_tree_ref: digest(&fixture.pack),
                base_sha: pinned.clone(),
                changed_paths: BTreeSet::new(),
            },
            fixture.git.clone(),
            fixture.root.path().to_owned(),
            BTreeMap::new(),
            [],
        )
        .unwrap();
        overlay.fixture_execute = Some(execute_fixture);
        BenchmarkBaseline::prepare_overlay(
            overlay,
            expected_tree,
            fixture.pack.clone(),
            Instant::now() + Duration::from_secs(10),
            &AtomicBool::new(false),
        )
    };
    let baseline = prepare(&tree).unwrap();
    assert_eq!(
        fs::read(baseline.worktree().join("answer")).unwrap(),
        b"before\n"
    );
    assert_eq!(
        fs::read(baseline.worktree().join("other")).unwrap(),
        b"keep\n"
    );
    assert!(!baseline.worktree().join("untracked").exists());
    assert!(!baseline.worktree().join(".git").exists());
    assert_eq!(baseline.verify_result(&pinned, &tree_bytes), Ok(()));
    assert_eq!(
        baseline.verify_result(&current, &tree_bytes),
        Err(Error::InvalidResult)
    );
    let moved_tree = oid(&fixture.git(&["rev-parse", "HEAD^{tree}"], None)).unwrap();
    let moved_tree_bytes = fixture.git(&["cat-file", "tree", &moved_tree], None);
    assert_eq!(
        baseline.verify_result(&pinned, &moved_tree_bytes),
        Err(Error::InvalidResult)
    );
    assert!(matches!(prepare(&moved_tree), Err(Error::InvalidResult)));
    let private_worktree = baseline.worktree().to_owned();
    drop(baseline);
    assert!(!private_worktree.exists());
    assert_eq!(
        fs::read(fixture.original.join("answer")).unwrap(),
        b"dirty change\n",
    );
    assert!(fixture.original.join("untracked").exists());
}

#[test]
fn benchmark_snapshot_import_refuses_incomplete_corrupt_and_oversized_packs() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.original.join("nested")).unwrap();
    fs::write(fixture.original.join("nested/file"), b"origin\n").unwrap();
    fixture.git(&["add", "nested/file"], None);
    fixture.git(&["commit", "-qm", "origin"], None);
    let resolve = |rev| oid(&fixture.git(&["rev-parse", rev], None)).unwrap();
    let origin = resolve("HEAD");
    let origin_tree = resolve("HEAD^{tree}");
    let nested = resolve("HEAD:nested");
    let blob = resolve("HEAD:nested/file");
    fixture.git(&["commit", "--allow-empty", "-qm", "omitted parent"], None);
    let omitted_parent = resolve("HEAD");
    fs::write(fixture.original.join("answer"), b"trial base\n").unwrap();
    fixture.git(&["commit", "-qam", "base"], None);
    let base = resolve("HEAD");
    let base_tree = resolve("HEAD^{tree}");

    let object_list = |selected: &[&str]| {
        fixture.git(
            &[
                "rev-list",
                "--objects",
                "--no-object-names",
                "--no-walk=unsorted",
                "--stdin",
            ],
            Some(format!("{}\n", selected.join("\n")).as_bytes()),
        )
    };
    let pack_objects = |objects: &[u8]| fixture.git(&["pack-objects", "--stdout"], Some(objects));
    let objects = object_list(&[&origin, &base]);
    let pack = pack_objects(&objects);
    let deadline = Instant::now() + Duration::from_secs(30);
    let cancel = AtomicBool::new(false);
    let overlay = |pack: &[u8]| {
        let mut overlay = Overlay::new(
            OverlayScope {
                base_tree_ref: digest(pack),
                base_sha: origin.clone(),
                changed_paths: BTreeSet::new(),
            },
            fixture.git.clone(),
            fixture.root.path().to_owned(),
            BTreeMap::new(),
            [],
        )
        .unwrap();
        overlay.fixture_execute = Some(execute_fixture);
        overlay
    };
    let history_overlay = overlay(&pack);
    let history_run = Run {
        overlay: &history_overlay,
        deadline,
        cancellation: &cancel,
    };
    assert!(matches!(
        history_run.unpack(pack.clone()),
        Err(Error::AgentFailed)
    ));

    let shallow_overlay = overlay(&pack).with_shallow_base();
    let shallow_run = Run {
        overlay: &shallow_overlay,
        deadline,
        cancellation: &cancel,
    };
    let repository = shallow_run
        .unpack_selected(pack.clone(), Some(&base))
        .unwrap();
    assert_eq!(repository.write_tree().unwrap(), origin_tree);
    repository.git(&["read-tree", &base], None).unwrap();
    assert_eq!(repository.write_tree().unwrap(), base_tree);
    for absent in [&fixture.base, &omitted_parent] {
        assert!(matches!(
            repository.verify_commit(absent),
            Err(Error::PermitDenied)
        ));
    }

    let baseline_pack = pack_objects(&object_list(&[&origin]));
    let baseline = BenchmarkBaseline::prepare_overlay(
        overlay(&baseline_pack),
        &origin_tree,
        baseline_pack.clone(),
        deadline,
        &cancel,
    )
    .unwrap();
    assert_eq!(baseline.commit(), origin);
    assert_eq!(
        fs::read(baseline.worktree().join("nested/file")).unwrap(),
        b"origin\n"
    );
    eprintln!(
        "strict test pack sizes: baseline {} bytes, distinct trial {} bytes",
        baseline_pack.len(),
        pack.len()
    );

    let import = |bytes: Vec<u8>, selected: &str| {
        let overlay = overlay(&bytes).with_shallow_base();
        let run = Run {
            overlay: &overlay,
            deadline,
            cancellation: &cancel,
        };
        run.unpack_selected(bytes, Some(selected)).map(|_| ())
    };
    for missing in [&origin, &base, &origin_tree, &base_tree, &nested, &blob] {
        let incomplete: Vec<u8> = objects
            .split_inclusive(|byte| *byte == b'\n')
            .filter(|line| line.strip_suffix(b"\n") != Some(missing.as_bytes()))
            .flatten()
            .copied()
            .collect();
        assert_ne!(incomplete.len(), objects.len());
        let error = import(pack_objects(&incomplete), &base).unwrap_err();
        assert!(
            matches!(error, Error::AgentFailed | Error::PermitDenied),
            "{missing}: {error:?}"
        );
    }
    assert_eq!(
        import(pack.clone(), &omitted_parent),
        Err(Error::AgentFailed)
    );
    let mut corrupt = pack;
    *corrupt.last_mut().unwrap() ^= 1;
    assert_eq!(import(corrupt.clone(), &base), Err(Error::AgentFailed));
    assert!(matches!(
        shallow_run.unpack_selected(corrupt, Some(&base)),
        Err(Error::MountUnavailable)
    ));
    assert_eq!(
        import(vec![0; MAX_PACK + 1], &base),
        Err(Error::MountUnavailable)
    );
}

#[test]
fn benchmark_trial_verifies_cumulative_diff_against_the_materialized_tree() {
    let fixture = Fixture::new();
    let cancellation = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    let make_overlay = |changed_paths| {
        let mut overlay = Overlay::new(
            OverlayScope {
                base_tree_ref: digest(&fixture.pack),
                base_sha: fixture.base.clone(),
                changed_paths,
            },
            fixture.git.clone(),
            fixture.root.path().to_owned(),
            BTreeMap::new(),
            [],
        )
        .unwrap();
        overlay.fixture_execute = Some(execute_fixture);
        overlay
    };
    let prepare = |base, prior_diff, patch| {
        BenchmarkTree::prepare_overlay(
            make_overlay(BTreeSet::new()),
            BenchmarkInput {
                base,
                pack: fixture.pack.clone(),
                prior_diff,
                patch,
            },
            deadline,
            &cancellation,
        )
    };
    let earlier = b"--- /dev/null\n+++ build.rs\n@@ -0,0 +1 @@\n+// earlier trial\n";
    let patch = b"--- answer\n+++ answer\n@@ -1 +1 @@\n-before\n+after\n";
    let cumulative = [earlier.as_slice(), patch.as_slice()].concat();
    let first = |patch| prepare(&fixture.base, None, patch);
    let earlier_commit = first(earlier).unwrap().commit().to_owned();
    let stacked = || prepare(&earlier_commit, Some(earlier), patch).unwrap();
    let verify = |candidate: BenchmarkTree, diff: &[u8]| {
        let commit = candidate.commit().to_owned();
        candidate.verify_result(&commit, diff, deadline, &cancellation)
    };
    let candidate = stacked();
    assert_eq!(
        fs::read(candidate.worktree().join("build.rs")).unwrap(),
        b"// earlier trial\n"
    );
    assert_eq!(
        fs::read(candidate.worktree().join("answer")).unwrap(),
        b"after\n"
    );
    assert!(!candidate.worktree().join(".git").exists());
    let commit = candidate.commit().to_owned();
    assert_ne!(commit, fixture.base);
    let (tree, canonical) = verify(candidate, &cumulative).unwrap();
    assert_eq!(tree.changed_paths, ["answer", "build.rs"]);
    let (_, repeated) = stacked()
        .verify_result(&commit, &cumulative, deadline, &cancellation)
        .unwrap();
    assert_eq!(digest(&canonical), digest(&repeated));
    assert_eq!(tree.commit_sha, commit);
    assert_eq!(tree.diff_ref, digest(&canonical));
    // The separately sealed snapshot uses the same deterministic commit and diff.
    let overlay = make_overlay(tree.changed_paths.iter().cloned().collect());
    let (sealed, sealed_diff) = overlay
        .snapshot(
            fixture.pack.clone(),
            None,
            Some(&canonical),
            deadline,
            &cancellation,
        )
        .unwrap();
    assert!(sealed == tree);
    assert_eq!(sealed_diff, canonical);
    assert!(matches!(
        verify(stacked(), patch),
        Err(Error::InvalidResult)
    ));
    assert!(matches!(
        stacked().verify_result(&fixture.base, &cumulative, deadline, &cancellation),
        Err(Error::InvalidResult)
    ));
    assert!(matches!(
        prepare(&earlier_commit, Some(b""), patch),
        Err(Error::InvalidResult)
    ));
    let unchanged = first(b"").unwrap();
    assert_eq!(unchanged.commit(), fixture.base);
    let (tree, diff) = verify(unchanged, b"").unwrap();
    assert!(tree.changed_paths.is_empty() && diff.is_empty());

    let hunk = b"--- other\n+++ other\n@@ -1 +1,2 @@\n keep\n+++ build.rs\n";
    let candidate = first(hunk).unwrap();
    assert_eq!(
        fs::read(candidate.worktree().join("other")).unwrap(),
        b"keep\n++ build.rs\n"
    );
    let (tree, _) = verify(candidate, hunk).unwrap();
    assert_eq!(tree.changed_paths, ["other"]);

    let rename = b"diff --git a/other b/build.rs\nsimilarity index 100%\nrename from other\nrename to build.rs\n";
    let (tree, _) = verify(first(rename).unwrap(), rename).unwrap();
    assert_eq!(tree.changed_paths, ["build.rs", "other"]);

    for invalid in [
        b"--- ../other\n+++ ../other\n@@ -1 +1 @@\n-keep\n+new\n".as_slice(),
        b"--- /etc/passwd\n+++ /etc/passwd\n@@ -1 +1 @@\n-old\n+new\n".as_slice(),
        b"not a valid unified diff at all\n".as_slice(),
    ] {
        assert!(first(invalid).is_err());
    }
    let protected = b"diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\nnew file mode 100644\n--- /dev/null\n+++ b/.github/workflows/ci.yml\n@@ -0,0 +1 @@\n+name: ci\n";
    let (tree, _) = verify(first(protected).unwrap(), protected).unwrap();
    assert_eq!(tree.changed_paths, [".github/workflows/ci.yml"]);
    fixture.clean();
}

#[test]
fn apply_recounts_imprecise_hunk_headers_and_still_enforces_changed_paths() {
    let fixture = Fixture::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let cancellation = AtomicBool::new(false);
    let make_overlay = |changed_paths| {
        let mut overlay = Overlay::new(
            OverlayScope {
                base_tree_ref: digest(&fixture.pack),
                base_sha: fixture.base.clone(),
                changed_paths,
            },
            fixture.git.clone(),
            fixture.root.path().to_owned(),
            BTreeMap::new(),
            [],
        )
        .unwrap();
        overlay.fixture_execute = Some(execute_fixture);
        overlay
    };
    let overlay = make_overlay(["answer".to_owned()].into_iter().collect());
    // Inaccurate hunk counts (99 instead of 1) fail strict git apply, but succeed under
    // --recount -C1 and seal into a canonical strict diff accepted by restore().
    let imprecise = b"--- a/answer\n+++ b/answer\n@@ -1,99 +1,99 @@\n-before\n+after\n";
    let (tree, canonical) = overlay
        .snapshot(
            fixture.pack.clone(),
            None,
            Some(imprecise),
            deadline,
            &cancellation,
        )
        .unwrap();
    assert_eq!(tree.changed_paths, ["answer"]);
    // Replaying the sealed canonical diff via restore() succeeds strictly.
    let (replayed, _) = overlay
        .snapshot(
            fixture.pack.clone(),
            Some((&tree, &canonical)),
            None,
            deadline,
            &cancellation,
        )
        .unwrap();
    assert!(replayed == tree);
    // Out-of-scope paths remain rejected even when --recount -C1 fallback runs.
    let out_of_scope = b"--- a/other\n+++ b/other\n@@ -1,99 +1,99 @@\n-keep\n+changed\n";
    assert!(matches!(
        overlay.snapshot(
            fixture.pack.clone(),
            None,
            Some(out_of_scope),
            deadline,
            &cancellation,
        ),
        Err(Error::PermitDenied)
    ));
}

#[test]
fn apply_refuses_recount_fallback_for_git_binary_patch_without_nul_bytes() {
    let fixture = Fixture::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let cancellation = AtomicBool::new(false);
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned(), "bin.dat".to_owned()]
                .into_iter()
                .collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);
    // NUL-free patch containing a `GIT binary patch` header combined with an inaccurate
    // text hunk count must fail strictly without entering the `--recount -C1` fallback.
    let mixed = concat!(
        "diff --git a/bin.dat b/bin.dat\n",
        "new file mode 100644\n",
        "index 0000000..e69de29\n",
        "GIT binary patch\n",
        "literal 0\n",
        "HcmV?d00001\n",
        "\n",
        "diff --git a/answer b/answer\n",
        "--- a/answer\n",
        "+++ b/answer\n",
        "@@ -1,99 +1,99 @@\n",
        "-before\n",
        "+after\n",
    );
    assert!(!mixed.as_bytes().contains(&0));
    assert!(matches!(
        overlay.snapshot(
            fixture.pack.clone(),
            None,
            Some(mixed.as_bytes()),
            deadline,
            &cancellation,
        ),
        Err(Error::AgentFailed)
    ));
}

#[test]
fn apply_normalizes_leading_space_before_model_diff_header() {
    let fixture = Fixture::new();
    let cancellation = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned(), "extra.txt".to_owned()]
                .into_iter()
                .collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);
    let patch = concat!(
        "diff --git a/answer b/answer\n",
        "--- a/answer\n",
        "+++ b/answer\n",
        "@@ -1,1 +1,1 @@\n",
        "-before\n",
        "+after\n",
        " diff --git a/extra.txt b/extra.txt\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/extra.txt\n",
        "@@ -0,0 +1,1 @@\n",
        "+hello\n",
    );
    let sealed = overlay
        .snapshot(
            fixture.pack.clone(),
            None,
            Some(patch.as_bytes()),
            deadline,
            &cancellation,
        )
        .unwrap();
    let diff = String::from_utf8(sealed.1).unwrap();
    assert!(diff.contains("diff --git a/answer b/answer"));
    assert!(diff.contains("diff --git a/extra.txt b/extra.txt"));
    assert!(diff.contains("+hello"));
}

#[test]
fn apply_falls_back_to_c0_ignore_space_change_and_rejects_normalized_binary_patch() {
    let fixture = Fixture::new();
    let cancellation = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned(), "bin.dat".to_owned()]
                .into_iter()
                .collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);

    // A binary marker that becomes recognizable only after header normalization must still be rejected.
    let indented_binary = concat!(
        " diff --git a/bin.dat b/bin.dat\n",
        " new file mode 100644\n",
        " index 0000000..e69de29\n",
        " GIT binary patch\n",
        "literal 0\n",
        "HcmV?d00001\n",
    );
    assert!(matches!(
        overlay.snapshot(
            fixture.pack.clone(),
            None,
            Some(indented_binary.as_bytes()),
            deadline,
            &cancellation,
        ),
        Err(Error::AgentFailed)
    ));

    // A text diff whose context line has minor whitespace drift applies via the -C0 --ignore-space-change fallback.
    let drifted = concat!(
        "diff --git a/answer b/answer\n",
        "--- a/answer\n",
        "+++ b/answer\n",
        "@@ -1,2 +1,2 @@\n",
        "-before\n",
        "+after\n",
        " non-matching-context\n",
    );
    let sealed = overlay
        .snapshot(
            fixture.pack.clone(),
            None,
            Some(drifted.as_bytes()),
            deadline,
            &cancellation,
        )
        .unwrap();
    let diff = String::from_utf8(sealed.1).unwrap();
    assert!(diff.contains("-before"));
    assert!(diff.contains("+after"));
}

#[test]
fn apply_propagates_non_apply_error_from_c1_recount_on_nonempty_parent() {
    let fixture = Fixture::new();
    let cancellation = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned()].into_iter().collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);
    let initial = concat!(
        "diff --git a/answer b/answer\n",
        "--- a/answer\n",
        "+++ b/answer\n",
        "@@ -1,1 +1,1 @@\n",
        "-before\n",
        "+middle\n",
    );
    let parent = overlay
        .snapshot(
            fixture.pack.clone(),
            None,
            Some(initial.as_bytes()),
            deadline,
            &cancellation,
        )
        .unwrap();

    fn fail_c1_with_confinement(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
        if invocation.arguments.contains(&"-C1") {
            return Err(Error::ConfinementUnavailable);
        }
        execute_fixture(invocation)
    }
    overlay.fixture_execute = Some(fail_c1_with_confinement);

    let drifted = concat!(
        "diff --git a/answer b/answer\n",
        "--- a/answer\n",
        "+++ b/answer\n",
        "@@ -1,2 +1,2 @@\n",
        "-middle\n",
        "+after\n",
        " non-matching-context\n",
    );
    assert!(matches!(
        overlay.snapshot(
            fixture.pack.clone(),
            Some((&parent.0, parent.1.as_slice())),
            Some(drifted.as_bytes()),
            deadline,
            &cancellation,
        ),
        Err(Error::ConfinementUnavailable)
    ));
}

#[test]
fn snapshot_diagnosed_surfaces_git_apply_stderr_on_rejected_hunk() {
    let fixture = Fixture::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let cancellation = AtomicBool::new(false);
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned()].into_iter().collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);
    let broken = concat!(
        "diff --git a/answer b/answer\n",
        "--- a/answer\n",
        "+++ b/answer\n",
        "@@ -1,1 +1,1 @@\n",
        "-line-that-does-not-exist\n",
        "+replacement\n",
    );
    let err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(broken.as_bytes()),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected rejected hunk error");
    assert!(matches!(err.error, Error::AgentFailed));
    assert!(err.is_patch_rejected());
    let diag = err
        .diagnostic
        .expect("expected git apply stderr diagnostic");
    assert!(
        diag.contains("answer") && diag.contains("patch does not apply"),
        "unexpected git apply diagnostic: {diag}"
    );
}

#[test]
fn snapshot_diagnosed_hides_out_of_scope_index_details_and_preserves_admitted_hunks() {
    let fixture = Fixture::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let cancellation = AtomicBool::new(false);
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned()].into_iter().collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);

    // Out-of-scope existing file ("other") vs out-of-scope absent file ("unlisted.txt")
    // must both withhold path/index diagnostics so Git index existence is never disclosed.
    let probe_existing = concat!(
        "diff --git a/other b/other\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/other\n",
        "@@ -0,0 +1 @@\n",
        "+probe\n",
    );
    let probe_missing = concat!(
        "diff --git a/unlisted.txt b/unlisted.txt\n",
        "--- a/unlisted.txt\n",
        "+++ b/unlisted.txt\n",
        "@@ -1 +1 @@\n",
        "-probe\n",
        "+changed\n",
    );
    let err_existing = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(probe_existing.as_bytes()),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected out-of-scope existing error");
    let err_missing = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(probe_missing.as_bytes()),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected out-of-scope missing error");
    assert!(err_existing.is_patch_rejected());
    assert!(err_missing.is_patch_rejected());
    assert_eq!(err_existing.diagnostic, None);
    assert_eq!(err_missing.diagnostic, None);

    // Mixed patch touching an out-of-scope path AND a failing admitted hunk must surface
    // identical admitted-only diagnostics whether the out-of-scope path exists or not.
    let admitted_fail = concat!(
        "diff --git a/answer b/answer\n",
        "--- a/answer\n",
        "+++ b/answer\n",
        "@@ -1,1 +1,1 @@\n",
        "-absent-context\n",
        "+replacement\n",
    );
    let mixed_existing = format!("{probe_existing}{admitted_fail}");
    let mixed_missing = format!("{probe_missing}{admitted_fail}");
    let diag_existing = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(mixed_existing.as_bytes()),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected mixed existing error")
        .diagnostic
        .expect("admitted hunk failure should still be reported");
    let diag_missing = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(mixed_missing.as_bytes()),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected mixed missing error")
        .diagnostic
        .expect("admitted hunk failure should still be reported");
    assert_eq!(diag_existing, diag_missing);
    assert!(diag_existing.contains("error: patch failed: answer:1"));
    assert!(!diag_existing.contains("other"));
    assert!(!diag_existing.contains("unlisted.txt"));
}

#[test]
fn snapshot_diagnosed_prefers_recounted_hunk_location_over_strict_parser_error() {
    let fixture = Fixture::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let cancellation = AtomicBool::new(false);
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned()].into_iter().collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);

    // Wrong hunk line count (99 vs 1) causes strict apply to fail with a corrupt-patch
    // parser error, while --recount -C1 reaches the hunk and reports the exact failing path/line.
    let wrong_count_and_context = concat!(
        "diff --git a/answer b/answer\n",
        "--- a/answer\n",
        "+++ b/answer\n",
        "@@ -1,99 +1,99 @@\n",
        "-does-not-match\n",
        "+replacement\n",
    );
    let err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(wrong_count_and_context.as_bytes()),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected recounted hunk failure");
    assert!(err.is_patch_rejected());
    let diag = err.diagnostic.expect("expected hunk location diagnostic");
    assert!(
        diag.contains("error: patch failed: answer:1"),
        "expected recounted hunk diagnostic to override strict parser error, got: {diag}"
    );
    assert!(
        !diag.contains("corrupt patch"),
        "parser error should not hide available hunk diagnostic: {diag}"
    );
}

#[test]
fn snapshot_diagnosed_classifies_non_apply_failures_as_other_not_patch_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let cancellation = AtomicBool::new(false);

    // 1. Out-of-scope clean patch -> PermitDenied with kind Other.
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned()].into_iter().collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    overlay.fixture_execute = Some(execute_fixture);
    let err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(&fixture.disallowed),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected out-of-scope permit denied");
    assert_eq!(err.error, Error::PermitDenied);
    assert_eq!(err.kind, PatchApplyErrorKind::Other);
    assert!(!err.is_patch_rejected());

    // 2. Unpack scratch failure -> Error::AgentFailed with kind Other (must NOT retry model).
    let scratch_dir = tempfile::tempdir().unwrap();
    let unwritable = scratch_dir.path().join("readonly");
    fs::create_dir(&unwritable).unwrap();
    let mut ro_overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned()].into_iter().collect(),
        },
        fixture.git.clone(),
        unwritable.clone(),
        BTreeMap::new(),
        [],
    )
    .unwrap();
    ro_overlay.fixture_execute = Some(execute_fixture);
    fs::set_permissions(&unwritable, fs::Permissions::from_mode(0o555)).unwrap();
    let unpack_err = ro_overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(&fixture.patch),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected unpack error");
    fs::set_permissions(&unwritable, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(unpack_err.error, Error::AgentFailed);
    assert_eq!(unpack_err.kind, PatchApplyErrorKind::Other);
    assert!(!unpack_err.is_patch_rejected());

    // 3. Supervision / execution failure during git apply -> kind Other.
    fn fail_apply_supervision(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
        if invocation.arguments.contains(&"apply") {
            return Err(Error::AgentFailed);
        }
        execute_fixture(invocation)
    }
    overlay.fixture_execute = Some(fail_apply_supervision);
    let sup_err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(&fixture.patch),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected supervision error");
    assert_eq!(sup_err.error, Error::AgentFailed);
    assert_eq!(sup_err.kind, PatchApplyErrorKind::Other);

    // 4. Sealing failure after successful apply -> kind Other.
    fn fail_commit_tree(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
        if invocation.arguments.contains(&"commit-tree") {
            return Err(Error::AgentFailed);
        }
        execute_fixture(invocation)
    }
    overlay.fixture_execute = Some(fail_commit_tree);
    let seal_err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(&fixture.patch),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected seal error");
    assert_eq!(seal_err.error, Error::AgentFailed);
    assert_eq!(seal_err.kind, PatchApplyErrorKind::Other);

    // 5. Parent restoration failure -> kind Other.
    let (parent_tree, parent_diff) = {
        overlay.fixture_execute = Some(execute_fixture);
        overlay
            .snapshot(
                fixture.pack.clone(),
                None,
                Some(&fixture.patch),
                deadline,
                &cancellation,
            )
            .unwrap()
    };
    fn fail_parent_restore(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
        // Restore runs strict `git apply --cached --binary` first; fail it as if parent replay broke.
        if invocation.arguments.contains(&"apply") {
            return Ok(OverlayOutput {
                status: std::os::unix::process::ExitStatusExt::from_raw(1 << 8),
                stdout: Vec::new(),
                stderr_diagnostic: None,
                complete: true,
            });
        }
        execute_fixture(invocation)
    }
    overlay.fixture_execute = Some(fail_parent_restore);
    let restore_err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            Some((&parent_tree, &parent_diff)),
            Some(&fixture.followup),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected parent restore error");
    assert_eq!(restore_err.error, Error::AgentFailed);
    assert_eq!(restore_err.kind, PatchApplyErrorKind::Other);

    // 6. Signal-terminated git apply (e.g. SIGKILL / OOM) -> kind Other, not PatchRejected.
    fn fail_apply_sigkill(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
        if invocation.arguments.contains(&"apply") {
            return Ok(OverlayOutput {
                status: std::os::unix::process::ExitStatusExt::from_raw(9),
                stdout: Vec::new(),
                stderr_diagnostic: None,
                complete: true,
            });
        }
        execute_fixture(invocation)
    }
    overlay.fixture_execute = Some(fail_apply_sigkill);
    let sig_err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(&fixture.patch),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected signal-terminated apply error");
    assert_eq!(sig_err.error, Error::AgentFailed);
    assert_eq!(sig_err.kind, PatchApplyErrorKind::Other);
}

#[test]
fn snapshot_diagnosed_withholds_incomplete_stderr_and_enforces_2048_byte_bound() {
    use std::os::unix::process::ExitStatusExt;

    let fixture = Fixture::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let cancellation = AtomicBool::new(false);
    let mut overlay = Overlay::new(
        OverlayScope {
            base_tree_ref: digest(&fixture.pack),
            base_sha: fixture.base.clone(),
            changed_paths: ["answer".to_owned()].into_iter().collect(),
        },
        fixture.git.clone(),
        fixture.root.path().to_owned(),
        BTreeMap::new(),
        [],
    )
    .unwrap();

    // Supervisor truncated stderr -> screen_overlay_stderr returns None -> PatchRejected with diagnostic None.
    fn fail_apply_truncated_stderr(
        invocation: OverlayInvocation<'_>,
    ) -> Result<OverlayOutput, Error> {
        if invocation.arguments.contains(&"apply") {
            return Ok(OverlayOutput {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: Vec::new(),
                stderr_diagnostic: af_extension::screen_overlay_stderr(
                    b"error: patch failed: answer:1\n",
                    false,
                    Some(invocation.tree),
                ),
                complete: false,
            });
        }
        execute_fixture(invocation)
    }
    overlay.fixture_execute = Some(fail_apply_truncated_stderr);
    let err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(&fixture.patch),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected truncated stderr rejection");
    assert!(err.is_patch_rejected());
    assert_eq!(err.diagnostic, None);

    // Over 2048 bytes of admitted hunk failures -> strictly <= 2048 bytes with marker and no cut line.
    fn fail_apply_many_hunks(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
        if invocation.arguments.contains(&"apply") {
            let mut big = String::new();
            for line in 1..=120 {
                big.push_str(&format!("error: patch failed: answer:{line}\n"));
            }
            assert!(big.len() > MAX_APPLY_DIAGNOSTIC_BYTES);
            return Ok(OverlayOutput {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: Vec::new(),
                stderr_diagnostic: af_extension::screen_overlay_stderr(
                    big.as_bytes(),
                    true,
                    Some(invocation.tree),
                ),
                complete: true,
            });
        }
        execute_fixture(invocation)
    }
    overlay.fixture_execute = Some(fail_apply_many_hunks);
    let err = overlay
        .snapshot_diagnosed(
            fixture.pack.clone(),
            None,
            Some(&fixture.patch),
            deadline,
            &cancellation,
        )
        .err()
        .expect("expected many-hunks rejection");
    assert!(err.is_patch_rejected());
    let diag = err.diagnostic.expect("expected bounded diagnostic");
    assert!(
        diag.len() <= MAX_APPLY_DIAGNOSTIC_BYTES,
        "diagnostic len {} exceeded {}",
        diag.len(),
        MAX_APPLY_DIAGNOSTIC_BYTES
    );
    assert!(diag.ends_with(TRUNCATION_MARKER), "{diag}");
    // Every retained line before the truncation marker must be a complete recognized line.
    let prefix = diag.strip_suffix(TRUNCATION_MARKER).unwrap();
    for line in prefix.lines() {
        assert!(
            line.starts_with("error: patch failed: answer:"),
            "corrupted line: {line}"
        );
    }
}
