use super::*;
use af_process::{ExitPolicy, SupervisedError, run_supervised_captured_bounded_until};
use af_source_git::{Repo, git::GitError};
use nix::{
    errno::Errno,
    fcntl::{OFlag, open},
    sys::stat::Mode,
    unistd::mkfifo,
};
use std::{fs, os::unix::fs::PermissionsExt, process::Command, thread, time::Duration};

struct SnapshotPacks {
    root: TempDir,
    original: PathBuf,
    git: PathBuf,
    base: String,
    scratch: PathBuf,
}

impl SnapshotPacks {
    fn new() -> Self {
        #[cfg(target_os = "macos")]
        let git = [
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
        let root_path = root.path().canonicalize().unwrap();
        let original = root_path.join("source");
        let scratch = root_path.join("import");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&scratch).unwrap();
        let mut fixture = Self {
            root,
            original,
            git,
            base: String::new(),
            scratch,
        };
        fixture.git(&["init", "--quiet", "--template=", "--object-format=sha1"]);
        fs::write(fixture.original.join("answer"), b"before\n").unwrap();
        fixture.git(&["add", "answer"]);
        fixture.git(&["commit", "-qm", "base"]);
        fixture.base = oid(&fixture.git(&["rev-parse", "HEAD"])).unwrap();
        fixture
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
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
            .args(args);
        let output = run_supervised_captured_bounded_until(
            &mut command,
            None,
            deadline(),
            ExitPolicy::KillProcessGroup,
            None,
            MAX_PACK,
        )
        .into_result()
        .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn source(&self) -> Repo {
        Repo::open(&self.original, "/dev/null")
    }

    fn overlay(&self, commit: &str, pack: &[u8]) -> Overlay {
        let mut overlay = Overlay::new(
            OverlayScope {
                base_tree_ref: digest(pack),
                base_sha: commit.to_owned(),
                changed_paths: BTreeSet::new(),
            },
            self.git.clone(),
            self.scratch.clone(),
            BTreeMap::new(),
            [],
        )
        .unwrap()
        .with_shallow_base();
        overlay.fixture_execute = Some(strict_git);
        overlay
    }

    fn empty_scratch(&self) {
        assert!(fs::read_dir(&self.scratch).unwrap().next().is_none());
    }
}

// A qualifying host can require the platform sandbox. Workers without nested confinement
// use the fixture transport with the same strict Git commands and production supervisor.
fn strict_git(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
    if std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_some() {
        return invocation.run();
    }
    let mut command = Command::new(invocation.program);
    command
        .current_dir(invocation.tree)
        .env_clear()
        .envs(invocation.environment.iter().copied())
        .args(invocation.arguments);
    let output = run_supervised_captured_bounded_until(
        &mut command,
        invocation.input,
        invocation.deadline,
        ExitPolicy::KillProcessGroup,
        Some(invocation.cancellation),
        invocation.output_limit,
    )
    .into_result()
    .map_err(|error| match error {
        SupervisedError::Cancelled => Error::Cancelled,
        SupervisedError::TimedOut { .. } => Error::TimedOut,
        _ => Error::AgentFailed,
    })?;
    let stderr_complete = !output.stderr_held && output.truncation.stderr.is_none();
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
        complete: !output.stderr_held && output.truncation.stdout.is_none(),
    })
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(15)
}

fn wait_for<T>(description: &str, mut observe: impl FnMut() -> Option<T>) -> T {
    let limit = deadline();
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(Instant::now() < limit, "{description}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn assert_snapshot(
    repository: &Repository<'_>,
    commit: &str,
    tree: &str,
    entries: &[(&str, &str, &[u8])],
) {
    let selected_tree = repository
        .git(&["rev-parse", &format!("{commit}^{{tree}}")], None)
        .unwrap();
    assert_eq!(oid(&selected_tree).unwrap(), tree);
    repository.git(&["read-tree", commit], None).unwrap();
    assert_eq!(repository.write_tree().unwrap(), tree);
    let index = repository
        .git(&["ls-files", "--stage", "-z", "--", "nested"], None)
        .unwrap();
    let staged: Vec<_> = nul_fields(&index).unwrap().collect();
    assert_eq!(staged.len(), entries.len());
    for (entry, &(path, expected_mode, bytes)) in staged.iter().zip(entries) {
        let (identity, name) = std::str::from_utf8(entry)
            .unwrap()
            .split_once('\t')
            .unwrap();
        assert_eq!(name, path);
        let mut fields = identity.split(' ');
        assert_eq!(fields.next(), Some(expected_mode), "{path}");
        let blob = fields.next().unwrap();
        assert_eq!(fields.next(), Some("0"), "{path}");
        assert_eq!(fields.next(), None);
        assert_eq!(
            repository.git(&["cat-file", "blob", blob], None).unwrap(),
            bytes,
            "{path} blob"
        );
    }
}

#[test]
fn production_snapshot_packs_round_trip_selected_tree_modes_and_bytes() {
    let packs = SnapshotPacks::new();
    let nested = packs.original.join("nested/deep");
    fs::create_dir_all(&nested).unwrap();
    packs.git(&["config", "core.filemode", "true"]);
    packs.git(&["config", "core.symlinks", "true"]);
    let regular = nested.join("regular");
    let run_file = nested.join("run");
    let shortcut = nested.join("shortcut");
    fs::write(&regular, b"before\0regular\xff").unwrap();
    fs::write(&run_file, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&run_file, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("../missing", &shortcut).unwrap();
    packs.git(&["add", "--all"]);
    packs.git(&["commit", "-qm", "origin modes"]);
    packs.git(&["branch", "suite"]);
    let resolve = |revision| oid(&packs.git(&["rev-parse", revision])).unwrap();
    let origin = resolve("HEAD");
    let origin_tree = resolve("HEAD^{tree}");

    fs::write(&regular, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&regular, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(&run_file).unwrap();
    std::os::unix::fs::symlink("regular", &run_file).unwrap();
    fs::remove_file(&shortcut).unwrap();
    fs::write(&shortcut, b"now\0regular\xfe").unwrap();
    packs.git(&["add", "--all"]);
    packs.git(&["commit", "-qm", "trial modes"]);
    let trial = resolve("HEAD");
    let trial_tree = resolve("HEAD^{tree}");

    let origin_entries = [
        (
            "nested/deep/regular",
            "100644",
            b"before\0regular\xff".as_slice(),
        ),
        ("nested/deep/run", "100755", b"#!/bin/sh\n".as_slice()),
        ("nested/deep/shortcut", "120000", b"../missing".as_slice()),
    ];
    let trial_entries = [
        (
            "nested/deep/regular",
            "100755",
            b"#!/bin/sh\nexit 0\n".as_slice(),
        ),
        ("nested/deep/run", "120000", b"regular".as_slice()),
        (
            "nested/deep/shortcut",
            "100644",
            b"now\0regular\xfe".as_slice(),
        ),
    ];
    let cancellation = AtomicBool::new(false);
    let (branch, tree, pack) = packs
        .source()
        .capture_branch_snapshot_pack(&packs.git, "suite", MAX_PACK, deadline(), &cancellation)
        .unwrap();
    assert_eq!(branch, origin);
    assert_eq!(tree, origin_tree);
    let overlay = packs.overlay(&origin, &pack);
    let run = Run {
        overlay: &overlay,
        deadline: deadline(),
        cancellation: &cancellation,
    };
    let repository = run.unpack(pack).unwrap();
    assert_snapshot(&repository, &origin, &origin_tree, &origin_entries);
    drop(repository);
    packs.empty_scratch();

    let (tree, pack) = packs
        .source()
        .capture_commit_snapshot_pack(
            &packs.git,
            &origin,
            &trial,
            MAX_PACK,
            deadline(),
            &cancellation,
        )
        .unwrap();
    assert_eq!(tree, origin_tree);
    let overlay = packs.overlay(&origin, &pack);
    let run = Run {
        overlay: &overlay,
        deadline: deadline(),
        cancellation: &cancellation,
    };
    let repository = run.unpack_selected(pack, Some(&trial)).unwrap();
    assert_snapshot(&repository, &origin, &origin_tree, &origin_entries);
    assert_snapshot(&repository, &trial, &trial_tree, &trial_entries);
    drop(repository);
    packs.empty_scratch();
    assert!(packs.git(&["status", "--porcelain"]).is_empty());
}

#[test]
fn snapshot_pack_capture_cancels_after_emitting_an_incomplete_pack() {
    let packs = SnapshotPacks::new();
    // Keep Git's stdout blocked after the header with more compressed bytes than
    // its pipe can hold. A fixed seed gives the fixture reproducible blob bytes.
    let mut data = vec![0; 4 * 1024 * 1024];
    let mut seed = 1_u64;
    for chunk in data.chunks_exact_mut(size_of::<u64>()) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        chunk.copy_from_slice(&seed.to_le_bytes());
    }
    fs::write(packs.original.join("data"), data).unwrap();
    packs.git(&["add", "data"]);
    packs.git(&["commit", "-qm", "add pack payload"]);
    let selected = oid(&packs.git(&["rev-parse", "HEAD"])).unwrap();
    let refs = packs.git(&["show-ref"]);
    let wrapper = packs.root.path().join("pause-pack");
    // Forward Git's header, then hold the pipe open without draining the pack.
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
set -eu
for arg do
    if [ "$arg" = pack-objects ]; then
        /usr/bin/mkfifo pack-stream
        exec 3<&0
        "{git}" "$@" <&3 > pack-stream &
        writer=$!
        exec 4<pack-stream
        /bin/dd bs=1 count=12 <&4 > header 2>/dev/null
        /bin/cat header
        kill -0 "$writer"
        marker="${{0%/*}}/pack-started"
        printf '%s\n' "$PWD" > "$marker.tmp"
        /bin/mv "$marker.tmp" "$marker"
        kill -STOP "$$"
        exit 99
    fi
done
exec "{git}" "$@"
"#,
            git = packs.git.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();

    let cancellation = AtomicBool::new(false);
    let (administration, partial) = thread::scope(|scope| {
        let running = scope.spawn(|| {
            packs.source().capture_commit_snapshot_pack(
                &wrapper,
                &selected,
                &selected,
                MAX_PACK,
                deadline(),
                &cancellation,
            )
        });
        let marker = packs.root.path().join("pack-started");
        let administration =
            wait_for(
                "pack writer never emitted its header",
                || match fs::read_to_string(&marker) {
                    Ok(path) => Some(PathBuf::from(path.trim_end())),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => panic!("reading {}: {error}", marker.display()),
                },
            );
        assert!(administration.join("shallow").is_file());
        let partial = fs::read(administration.join("header")).unwrap();
        assert_eq!(partial.len(), 12);
        assert_eq!(&partial[..4], b"PACK");
        cancellation.store(true, Ordering::Release);
        let error = running.join().unwrap().unwrap_err();
        assert!(
            matches!(&error, GitError::Supervision { args, detail }
                if args == &["pack-objects"] && detail == "process was cancelled"),
            "{error:?}"
        );
        (administration, partial)
    });
    assert!(!administration.parent().unwrap().exists());
    assert_eq!(packs.git(&["show-ref"]), refs);
    assert!(!packs.original.join(".git/shallow").exists());
    let overlay = packs.overlay(&selected, &partial);
    let independent = AtomicBool::new(false);
    let run = Run {
        overlay: &overlay,
        deadline: deadline(),
        cancellation: &independent,
    };
    assert!(matches!(run.unpack(partial), Err(Error::AgentFailed)));
    let publication = "@af/git.open_pr@1";
    assert!(!is_local_operation(publication));
    assert_eq!(
        overlay.invoke(
            Invocation {
                operation: publication,
                arguments: json!({}),
                mounts: vec![],
                resource: Some(&overlay.scope.base_tree_ref),
                permit: None,
                timeout: Duration::from_secs(15),
                cancellation: &independent,
            },
            vec![],
        ),
        Err(Error::OperationUnavailable)
    );
    packs.empty_scratch();

    let (tree, pack) = packs
        .source()
        .capture_commit_snapshot_pack(
            &packs.git,
            &selected,
            &selected,
            MAX_PACK,
            deadline(),
            &independent,
        )
        .unwrap();
    let overlay = packs.overlay(&selected, &pack);
    let baseline =
        BenchmarkBaseline::prepare_overlay(overlay, &tree, pack, deadline(), &independent).unwrap();
    assert_eq!(baseline.commit(), selected);
    assert_eq!(
        fs::read(baseline.worktree().join("answer")).unwrap(),
        b"before\n"
    );
    drop(baseline);
    packs.empty_scratch();
}

fn pause_strict_import(invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
    let mut arguments = invocation.arguments;
    while let ["-c", _, remaining @ ..] = arguments {
        arguments = remaining;
    }
    if arguments == ["index-pack", "--stdin", "--strict"] {
        // Git opens this FIFO while checking the incoming pack against its object database.
        let fifo = invocation.tree.join(".git/objects/info/alternates");
        mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    }
    strict_git(invocation)
}

#[test]
fn snapshot_pack_import_cancels_during_strict_index_pack_and_removes_repository() {
    let packs = SnapshotPacks::new();
    let refs = packs.git(&["show-ref"]);
    let independent = AtomicBool::new(false);
    let (tree, pack) = packs
        .source()
        .capture_commit_snapshot_pack(
            &packs.git,
            &packs.base,
            &packs.base,
            MAX_PACK,
            deadline(),
            &independent,
        )
        .unwrap();
    let cancellation = AtomicBool::new(false);
    let mut overlay = packs.overlay(&packs.base, &pack);
    overlay.fixture_execute = Some(pause_strict_import);
    let repository = thread::scope(|scope| {
        let bytes = pack.clone();
        let expected_tree = tree.as_str();
        let cancel = &cancellation;
        let running = scope.spawn(move || {
            BenchmarkBaseline::prepare_overlay(overlay, expected_tree, bytes, deadline(), cancel)
        });
        let (repository, hold_open) =
            wait_for("strict index-pack never opened its object database", || {
                let repository = fs::read_dir(&packs.scratch)
                    .unwrap()
                    .next()?
                    .unwrap()
                    .path();
                let fifo = repository.join(".git/objects/info/alternates");
                // A nonblocking writer opens only after Git opens the reader. Keep it
                // open without writing so Git cannot finish reading or observe EOF.
                match open(&fifo, OFlag::O_WRONLY | OFlag::O_NONBLOCK, Mode::empty()) {
                    Ok(writer) => Some((repository, writer)),
                    Err(Errno::ENOENT | Errno::ENXIO) => None,
                    Err(error) => panic!("opening {}: {error}", fifo.display()),
                }
            });
        assert!(!running.is_finished());
        assert!(!repository.join(".git/index").exists());
        assert!(!repository.join("worktree").exists());
        cancellation.store(true, Ordering::Release);
        assert!(matches!(running.join().unwrap(), Err(Error::Cancelled)));
        drop(hold_open);
        repository
    });
    assert!(!repository.exists());
    packs.empty_scratch();
    assert_eq!(packs.git(&["show-ref"]), refs);
    assert!(packs.git(&["status", "--porcelain"]).is_empty());

    let overlay = packs.overlay(&packs.base, &pack);
    let baseline =
        BenchmarkBaseline::prepare_overlay(overlay, &tree, pack, deadline(), &independent).unwrap();
    let tree_bytes = packs.git(&["cat-file", "tree", &tree]);
    assert_eq!(baseline.verify_result(&packs.base, &tree_bytes), Ok(()));
    assert_eq!(
        fs::read(baseline.worktree().join("answer")).unwrap(),
        b"before\n"
    );
    drop(baseline);
    packs.empty_scratch();
}
