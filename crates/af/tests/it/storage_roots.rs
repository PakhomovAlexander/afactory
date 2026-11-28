//! The roots af keeps state under are resolved once, so a home reached through a symbolic link
//! (macOS `/tmp`, a home on another volume) is measured, swept and purged like any other: no
//! `skipped … is a symlink` line in a listing, no warning on a Task command, and `af self
//! uninstall --purge` removes within the resolved root. A registered Store a test left half
//! made is a note of `af storage --verbose`, never a warning after every run.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PRODUCER_REGISTRIES: [&str; 2] = [".af-fleet-cache-roots.v1", ".af-storage-state-homes.v1"];

fn producer_command(root: &Path, client: usize, mask: &str) -> Command {
    let mut command = standalone_command(root, client, mask);
    command.args(["telemetry", "status", "--json"]);
    command
}

fn standalone_command(root: &Path, client: usize, mask: &str) -> Command {
    let home = root.join(format!("home-{client}"));
    crate::common::provider_fixture_fs::create_dir_all(&home).unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "umask \"$1\"; shift; exec \"$@\"", "sh", mask])
        .arg(crate::common::af_binary())
        .current_dir(root)
        .envs(crate::common::private_home_env())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", root.join(format!("state-{client}")))
        .env("AF_TEST_WAKE_ACCOUNT_HOME", root.join("account"))
        .env("AF_SELF_OFFLINE", "1")
        .env("PATH", "/usr/bin:/bin")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("AF_PROVIDERS_FILE");
    command
}

fn assert_producer_succeeded(output: Output) {
    assert!(output.status.success(), "{}", err(&output));
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["schema"], "af/telemetry-status@1");
}

#[test]
fn standalone_producer_registers_state_under_a_restrictive_umask() {
    let fixture = crate::common::provider_fixture_fs::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let account = root.join("account");
    crate::common::provider_fixture_fs::create_dir(&account).unwrap();

    assert_producer_succeeded(producer_command(&root, 0, "0777").output().unwrap());
    let identities = PRODUCER_REGISTRIES.map(|name| {
        let metadata = fs::symlink_metadata(account.join(name)).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.mode() & 0o7777, 0o700);
        assert_eq!(metadata.uid(), nix::unistd::geteuid().as_raw());
        (metadata.dev(), metadata.ino())
    });
    assert_producer_succeeded(producer_command(&root, 1, "0077").output().unwrap());
    for (name, identity) in PRODUCER_REGISTRIES.into_iter().zip(identities) {
        let metadata = fs::symlink_metadata(account.join(name)).unwrap();
        assert_eq!((metadata.dev(), metadata.ino()), identity);
        for client in 0..=1 {
            assert!(!root.join(format!("home-{client}")).join(name).exists());
            assert!(!root.join(format!("state-{client}")).join(name).exists());
        }
    }
    assert_registered_states(&account, &root, 2);
}

fn assert_registered_states(account: &Path, root: &Path, clients: usize) {
    let mut targets: Vec<_> = fs::read_dir(account.join(PRODUCER_REGISTRIES[1]))
        .unwrap()
        .map(|entry| fs::read_link(entry.unwrap().path()).unwrap())
        .collect();
    targets.sort();
    assert_eq!(
        targets,
        (0..clients)
            .map(|client| root.join(format!("state-{client}")))
            .collect::<Vec<_>>()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn catalog_and_provider_retry_after_restrictive_umask() {
    let fixture = crate::common::provider_fixture_fs::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let account = root.join("account");
    crate::common::provider_fixture_fs::create_dir(&account).unwrap();
    let catalog = |mask| {
        standalone_command(&root, 0, mask)
            .args([
                "catalog",
                "init",
                "--profile",
                "software",
                "--destination",
                "demo",
            ])
            .output()
            .unwrap()
    };
    let first = catalog("0777");
    if !first.status.success() {
        assert!(err(&first).contains("Permission denied"), "{}", err(&first));
        let retry = catalog("0077");
        assert!(retry.status.success(), "{}", err(&retry));
        // The scaffold itself may leave its mode-000 staging directory behind.
        for entry in fs::read_dir(&root).unwrap() {
            let entry = entry.unwrap();
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".af-catalog-")
            {
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
    }
    assert!(root.join("demo/catalog.toml").is_file());
    assert_registered_states(&account, &root, 1);

    let registration = fs::read_dir(account.join(PRODUCER_REGISTRIES[1]))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let dir = fs::File::open(registration.parent().unwrap()).unwrap();
    let name = registration.file_name().unwrap();
    let expected = root.join("state-0");
    crate::common::provider_fixture_fs::create_dir_all(&expected).unwrap();
    let wrong = root.join("wrong");
    crate::common::provider_fixture_fs::create_dir(&wrong).unwrap();
    let provider = || {
        standalone_command(&root, 0, "0077")
            .args(["provider", "status", "--json"])
            .output()
            .unwrap()
    };
    fs::remove_file(&registration).unwrap();
    fs::write(&registration, "sentinel").unwrap();
    let spoof = fs::symlink_metadata(&registration).unwrap();
    let refused = provider();
    assert!(!refused.status.success());
    assert!(err(&refused).contains("Cannot register the storage state home"));
    let after = fs::symlink_metadata(&registration).unwrap();
    assert_eq!((after.ino(), after.mode()), (spoof.ino(), spoof.mode()));
    assert_eq!(fs::read_to_string(&registration).unwrap(), "sentinel");
    for (target, accepted) in [(&wrong, false), (&expected, true)] {
        fs::remove_file(&registration).unwrap();
        symlink(target, &registration).unwrap();
        nix::sys::stat::fchmodat(
            &dir,
            name,
            nix::sys::stat::Mode::empty(),
            nix::sys::stat::FchmodatFlags::NoFollowSymlink,
        )
        .unwrap();
        assert_eq!(
            fs::read_link(&registration).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let link = fs::symlink_metadata(&registration).unwrap();
        let before = fs::symlink_metadata(target).unwrap();
        let output = provider();
        assert_eq!(output.status.success(), accepted, "{}", err(&output));
        if !accepted {
            assert!(err(&output).contains("Cannot register the storage state home"));
        }
        let after = fs::symlink_metadata(target).unwrap();
        assert_eq!(
            (after.dev(), after.ino(), after.mode()),
            (before.dev(), before.ino(), before.mode())
        );
        let registration_after = fs::symlink_metadata(&registration).unwrap();
        assert_eq!(
            (registration_after.dev(), registration_after.ino()),
            (link.dev(), link.ino())
        );
    }
    assert_registered_states(&account, &root, 1);
    assert!(provider().status.success());
}

#[test]
fn concurrent_producers_share_fresh_and_recovered_registry_inodes() {
    const CLIENTS: usize = 4;
    for recover in [false, true] {
        let fixture = crate::common::provider_fixture_fs::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let account = root.join("account");
        crate::common::provider_fixture_fs::create_dir(&account).unwrap();
        let before = recover.then(|| {
            PRODUCER_REGISTRIES.map(|name| {
                let path = account.join(name);
                fs::create_dir(&path).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
                fs::metadata(path).unwrap().ino()
            })
        });

        let commands: Vec<_> = (0..CLIENTS)
            .map(|client| producer_command(&root, client, "0777"))
            .collect();
        let start = std::sync::Barrier::new(commands.len());
        std::thread::scope(|scope| {
            for mut command in commands {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    assert_producer_succeeded(command.output().unwrap());
                });
            }
        });
        for (index, name) in PRODUCER_REGISTRIES.into_iter().enumerate() {
            let metadata = fs::symlink_metadata(account.join(name)).unwrap();
            assert!(metadata.is_dir());
            assert_eq!(metadata.mode() & 0o7777, 0o700);
            if let Some(before) = before {
                assert_eq!(metadata.ino(), before[index]);
            }
        }
        assert_registered_states(&account, &root, CLIENTS);
    }
}

#[test]
fn producers_refuse_symlink_regular_file_and_public_registry_directories() {
    for name in PRODUCER_REGISTRIES {
        for kind in ["symlink", "file", "public directory"] {
            let fixture = crate::common::provider_fixture_fs::tempdir().unwrap();
            let root = fixture.path().canonicalize().unwrap();
            let account = root.join("account");
            crate::common::provider_fixture_fs::create_dir(&account).unwrap();
            let path = account.join(name);
            let target = root.join("target");
            match kind {
                "symlink" => {
                    fs::create_dir(&target).unwrap();
                    fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
                    symlink(&target, &path).unwrap();
                }
                "file" => {
                    fs::write(&path, "sentinel").unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
                }
                _ => {
                    fs::create_dir(&path).unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o075)).unwrap();
                }
            }
            let before = fs::symlink_metadata(&path).unwrap();
            let output = producer_command(&root, 0, "0777").output().unwrap();
            assert!(!output.status.success(), "{name} accepted a {kind}");
            let message = if name == PRODUCER_REGISTRIES[0] {
                "Cannot coordinate storage writes"
            } else {
                "Cannot register the storage state home"
            };
            assert!(err(&output).contains(message), "{}", err(&output));
            let after = fs::symlink_metadata(&path).unwrap();
            assert_eq!((after.ino(), after.mode()), (before.ino(), before.mode()));
            if kind == "symlink" {
                assert_eq!(fs::read_link(&path).unwrap(), target);
                assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0);
                fs::set_permissions(target, fs::Permissions::from_mode(0o700)).unwrap();
            } else if kind == "file" {
                assert_eq!(fs::read_to_string(path).unwrap(), "sentinel");
            }
        }
    }
}

/// A home whose every directory is reached through `link`, a symbolic link to `real`.
struct LinkedHome {
    _root: tempfile::TempDir,
    real: PathBuf,
    link: PathBuf,
}

impl LinkedHome {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().canonicalize().unwrap().join("real");
        std::fs::create_dir_all(real.join("home")).unwrap();
        let link = root.path().canonicalize().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        Self {
            _root: root,
            real,
            link,
        }
    }

    fn env(&self, command: &mut Command) {
        let home = self.link.join("home");
        command
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_BIN_HOME", home.join(".local/bin"))
            .env("AF_SELF_OFFLINE", "1")
            .env("NO_COLOR", "1")
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("AF_PROVIDERS_FILE");
    }

    /// `af` with this home, the private one every test `af` gets replaced by the linked one.
    fn af(&self, dir: &Path, args: &[&str]) -> Output {
        let mut command = crate::common::af();
        self.env(&mut command);
        command.args(args).current_dir(dir).output().unwrap()
    }
}

fn err(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn git(repo: &Path, args: &[&str]) {
    let done = Command::new("git")
        .current_dir(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(done.status.success(), "git {args:?}: {done:?}");
}

/// Nothing about a link, a skipped path or a measurement on either stream.
fn quiet(what: &str, output: &Output) {
    let both = format!("{}{}", out(output), err(output));
    for word in ["symlink", "skipped", "warning", "could not be measured"] {
        assert!(!both.contains(word), "{what} says {word:?}:\n{both}");
    }
}

#[test]
fn a_home_through_a_symlink_is_measured_without_a_warning() {
    let home = LinkedHome::new();
    let repo = home.real.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "# Repo\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    // The Project Store lands under the linked state root.
    let shown = home.af(&repo, &["project", "show"]);
    assert!(shown.status.success(), "{}", err(&shown));
    let listed = home.af(&repo, &["storage"]);
    assert!(listed.status.success(), "{}", err(&listed));
    quiet("af storage", &listed);
    assert!(
        out(&listed)
            .lines()
            .any(|line| line.starts_with("Project Stores") && !line.contains("  0  ")),
        "{}",
        out(&listed)
    );
    for args in [
        &["task", "list"][..],
        &["storage", "prune", "--apply"],
        &["project", "show"],
    ] {
        let ran = home.af(&repo, args);
        assert!(ran.status.success(), "{args:?}: {}", err(&ran));
        quiet(&format!("af {}", args.join(" ")), &ran);
    }

    // A registered Store a test left half made: counted once in the listing, named only with
    // --verbose, and no warning from the sweep.
    let half = home.real.join("half/state");
    std::fs::create_dir_all(&half).unwrap();
    let conn = rusqlite::Connection::open(half.join("events.sqlite")).unwrap();
    conn.execute_batch("CREATE TABLE unrelated (x);").unwrap();
    drop(conn);
    let registry = home.real.join("home/.local/state/af/stores.toml");
    let existing = std::fs::read_to_string(&registry).unwrap_or_else(|_| "version = 2\n".into());
    std::fs::write(
        &registry,
        format!(
            "{existing}\n[[store]]\npath = \"{}\"\nkind = \"task\"\nfirst_use_unix_ms = 1\n\
             last_use_unix_ms = 1\n",
            half.display()
        ),
    )
    .unwrap();
    let listed = out(&home.af(&repo, &["storage"]));
    assert!(
        listed.contains(
            "1 path could not be measured and is left alone; af storage --verbose names it"
        ),
        "{listed}"
    );
    assert!(!listed.contains(half.to_str().unwrap()), "{listed}");
    let verbose = out(&home.af(&repo, &["storage", "--verbose"]));
    assert!(
        verbose.contains(&format!("skipped {}: ", half.display())),
        "{verbose}"
    );
    let swept = home.af(&repo, &["storage", "prune", "--apply"]);
    assert!(swept.status.success(), "{}", err(&swept));
    assert!(!err(&swept).contains("warning"), "{}", err(&swept));
}

#[test]
fn uninstall_purge_removes_within_the_resolved_root() {
    let sandbox = crate::common::Sandbox::new();
    let real = sandbox.adopt_real_binary();
    let root = sandbox.path("").canonicalize().unwrap();
    let link = root.parent().unwrap().join(format!(
        "{}-link",
        root.file_name().unwrap().to_string_lossy()
    ));
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let state = sandbox.path("state/af");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("marker"), "kept until purged").unwrap();
    let purged = sandbox
        .command(&real)
        .args(["self", "uninstall", "--purge"])
        .env("HOME", link.join("home"))
        .env("XDG_CONFIG_HOME", link.join("config"))
        .env("XDG_DATA_HOME", link.join("data"))
        .env("XDG_STATE_HOME", link.join("state"))
        .env("XDG_CACHE_HOME", link.join("cache"))
        .env("XDG_BIN_HOME", link.join("bin"))
        .env("AF_SELF_OFFLINE", "1")
        .current_dir(sandbox.path("home"))
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&link);
    assert!(purged.status.success(), "{}", err(&purged));
    assert!(!err(&purged).contains("symlink"), "{}", err(&purged));
    for gone in ["data/af", "state/af", "cache/af", "config/af"] {
        assert!(
            std::fs::symlink_metadata(sandbox.path(gone)).is_err(),
            "{gone} is left: {}",
            err(&purged)
        );
    }
}
