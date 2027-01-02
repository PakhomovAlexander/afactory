//! A sandboxed self-managed layout for tests: XDG directories in a temporary root, a directory
//! release source, fake releases whose `af` is a shell script, optional minisign signatures made
//! the way the release job makes them, and the real binary adopted as a receipted install.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

pub fn workspace() -> PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

#[path = "../../../src/providers/fixture_fs.rs"]
pub mod provider_fixture_fs;

#[path = "../../../../af-process/tests/support/executables.rs"]
mod executables;

/// A process a test only read the ID of, signalled only while that ID still names it (issue
/// #331 item 7).
#[path = "../../../../af-process/tests/support/recorded.rs"]
pub mod recorded;

/// The binary under test as this test process starts it: its own link to either the verified
/// runtime override (`AF_TEST_BIN` + `AF_TEST_BIN_SHA256`) for relocated test archives and
/// exact-payload qualification, or the `af` cargo built for these tests (`CARGO_BIN_EXE_af`),
/// taken under the boundary every test builder and launcher of a workspace output shares
/// (ADR-0174). `af-runtime`'s tests build `af` again, and every cargo build replaces
/// `CARGO_BIN_EXE_af` (on macOS it removes and copies the file), so starting that path itself
/// could meet a missing file; the link is the same inode, whatever replaces the path.
pub fn af_binary() -> &'static Path {
    static HELD: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    HELD.get_or_init(|| {
        let fallback = std::env::var_os("CARGO_BIN_EXE_af")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                let exe = std::env::current_exe().ok()?;
                let bin = exe
                    .parent()?
                    .parent()?
                    .join(format!("af{}", std::env::consts::EXE_SUFFIX));
                bin.is_file().then_some(bin)
            })
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_af")));
        executables::held_or_verified_override(&fallback)
    })
}

/// Verified lowercase hex SHA-256 digest of the active [`af_binary`] executable.
pub fn af_binary_sha256() -> String {
    executables::sha256_file_hex(af_binary())
}

/// Install a real native executable within an already-private fixture directory.
/// Linux debug builds can exceed the adapter's 256 MiB executable limit. Strip
/// only this fresh copy, before callers hash/pin it; the held Cargo binary can
/// share its inode with other tests and must never be modified.
pub fn privately_installed_af(directory: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let digest = |path: &Path| {
        let mut file = std::fs::File::open(path).unwrap();
        let mut hash = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = file.read(&mut buffer).unwrap();
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        hash.finalize()
    };
    let source = af_binary();
    let original = std::fs::metadata(source).unwrap();
    let original_digest = digest(source);
    let binary = directory.join("af");
    let mut copy = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&binary)
        .unwrap();
    std::io::copy(&mut std::fs::File::open(source).unwrap(), &mut copy).unwrap();
    drop(copy);
    let copied = std::fs::metadata(&binary).unwrap();
    assert_ne!(
        (original.dev(), original.ino()),
        (copied.dev(), copied.ino())
    );
    assert_eq!(digest(&binary), original_digest);
    // -S removes debug symbols on both GNU/ELF and Apple/Mach-O strip,
    // preserving the native executable and its runtime symbols.
    let stripped = Command::new("/usr/bin/strip")
        .arg("-S")
        .arg(&binary)
        .output()
        .unwrap();
    assert_eq!(digest(source), original_digest);
    let unchanged = std::fs::metadata(source).unwrap();
    assert_eq!(
        (unchanged.dev(), unchanged.ino()),
        (original.dev(), original.ino())
    );
    assert_eq!(
        unchanged.permissions().mode(),
        original.permissions().mode()
    );
    assert!(
        stripped.status.success(),
        "{}",
        String::from_utf8_lossy(&stripped.stderr)
    );
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o500)).unwrap();
    let installed = std::fs::metadata(&binary).unwrap();
    assert!(
        installed.len() <= 256 * 1024 * 1024,
        "private executable still exceeds 256 MiB after stripping: {} bytes",
        installed.len()
    );
    assert_eq!(installed.permissions().mode() & 0o777, 0o500);
    binary
}
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const TARGET: &str = env!("AF_TARGET");
/// The commit every fake nightly's `af --version --json` reports.
pub const NIGHTLY_COMMIT: &str = "0123456789ab";

/// `af` for a test: the binary under test with `HOME` and every XDG directory in a private
/// scratch directory of this test process, so no test reads or changes
/// the developer's real af state. A run ends with the Storage Budget's sweep of everything af
/// keeps on the machine (ADR-0144), so a test that reached the real `~/.local/state/af` could
/// remove a developer's own history. The toolchain stays reachable: rustup hands every process
/// it starts `RUSTUP_HOME` and `CARGO_HOME`. A test that sets any of these names itself
/// afterwards wins, since the last `env` of a name counts.
///
/// It also raises the provider probes' timeouts to [`LOAD_SAFE_PROBE_TIMEOUT_MS`], shortens the
/// in-Attempt retry's first wait to [`TEST_RETRY_BASE_MS`], and sets `AF_SELF_OFFLINE`: an
/// eligible command spawns the detached update check whether or not it has a terminal, and that
/// check would ask the real release source over the network. Tests of the check use
/// [`Sandbox::command`], whose release source is a directory. And it empties
/// [`DETECT_SYSTEM_DIRS_SETTING`], so `af provider detect` never finds the developer's own
/// `/opt/homebrew/bin/claude` or `/usr/local/bin/codex`; a test of those directories names
/// private ones.
pub fn af() -> Command {
    let mut command = Command::new(af_binary());
    let home_env = private_home_env();
    for (name, value) in &home_env {
        command.env(name, value);
    }
    // Start outside the host afactory checkout so tests that do not choose a working directory
    // never inherit this repository's `.af/af.lock` or `.af/af.toml`. Any test that calls
    // `.current_dir(...)` afterwards overrides this default.
    if let Some((_, home)) = home_env.first() {
        command.current_dir(home);
    }
    command.env(PROBE_TIMEOUT_SETTING, LOAD_SAFE_PROBE_TIMEOUT_MS);
    command.env(DETECT_SYSTEM_DIRS_SETTING, "");
    command.env(RETRY_BASE_SETTING, TEST_RETRY_BASE_MS);
    command.env("AF_SELF_OFFLINE", "1");
    // Human text is held to `COLUMNS` without a terminal, as clap holds `--help`: the
    // developer's own terminal width never changes what a test reads. A test of a width sets
    // its own.
    command.env_remove("COLUMNS");
    command
}

/// The debug-only setting that replaces the system install directories `af provider detect`
/// searches (`/opt/homebrew/bin`, `/usr/local/bin`) with a `:`-separated list; a release binary
/// never reads it (ADR-0206).
pub const DETECT_SYSTEM_DIRS_SETTING: &str = "AF_TEST_DETECT_SYSTEM_DIRS";

/// The debug-only setting of the first wait before an Attempt calls its Provider again after a
/// transient failure (ADR-0208); a release binary always waits its production 60 s.
pub const RETRY_BASE_SETTING: &str = "AF_TEST_PROVIDER_RETRY_BASE_MS";

/// Ten milliseconds in place of the production minute: a fake Provider's transient failure is
/// retried as in production, without a test waiting minutes for it. A test whose subject is the
/// wait sets its own.
pub const TEST_RETRY_BASE_MS: &str = "10";

/// The debug-only setting that raises the provider status, subscription, version and usage
/// probes' timeouts (ADR-0114); a release binary never reads it.
pub const PROBE_TIMEOUT_SETTING: &str = "AF_TEST_PROVIDER_PROBE_TIMEOUT_MS";

/// Two minutes, the load-safe wall (ADR-0114), in place of the production 15 s Codex and 10 s
/// Claude usage probes. Starting a fake provider's shell or Python on a loaded gate (seven
/// nextest threads, load 7-28) took about 5 s, so a test whose subject is not the probe's
/// timeout raced scheduling and reported a provider af could not tell about. A probe that
/// answers still ends when it answers, and an Attempt deadline still bounds every probe; only a
/// hung fixture waits longer, and only to fail. A test whose subject is a probe timeout removes
/// the setting to keep the production value; none of the `af` integration tests is one.
pub const LOAD_SAFE_PROBE_TIMEOUT_MS: &str = "120000";

/// `HOME` and the XDG directories of this test process's private home, created once.
pub fn private_home_env() -> Vec<(&'static str, PathBuf)> {
    static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| {
        let check_scratch = std::env::var_os("AF_CHECK_SCRATCH");
        let standalone = check_scratch.is_none();
        let prefix = if standalone {
            format!("af-check-{}-", std::process::id())
        } else {
            "af-test-".to_owned()
        };
        let scratch = check_scratch.map_or_else(std::env::temp_dir, PathBuf::from);
        let built_target = Path::new(env!("CARGO_TARGET_TMPDIR")).parent().unwrap();
        let targets = [
            Some(built_target.to_path_buf()),
            active_test_target(built_target),
            std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from),
            std::env::var_os("AF_GATE_NEXTEST_TARGET").map(PathBuf::from),
        ];
        let home = create_test_home(
            &scratch,
            &prefix,
            targets.iter().flatten().map(PathBuf::as_path),
        )
        .unwrap_or_else(|error| panic!("creating test home in {}: {error}", scratch.display()));
        // A gate's CheckRuntime owns its scratch. A standalone home is swept only when
        // the test process has exited and all client and inherited leases are closed.
        if standalone {
            return publish_standalone_home(home, &prefix);
        }
        home.keep()
    });
    vec![
        ("HOME", home.clone()),
        ("AF_TEST_WAKE_ACCOUNT_HOME", home.clone()),
        ("XDG_CONFIG_HOME", home.join(".config")),
        ("XDG_STATE_HOME", home.join(".local/state")),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_DATA_HOME", home.join(".local/share")),
        ("XDG_BIN_HOME", home.join(".local/bin")),
    ]
}

fn active_test_target(built_target: &Path) -> Option<PathBuf> {
    let exe = std::env::current_exe().unwrap();
    let deps = exe.parent()?;
    if deps.file_name()? != "deps" {
        return None;
    }
    // Cargo records both paths in the same layout. Retain the optional triple even if
    // the build-time target has since disappeared and the running binary was relocated.
    let built_profile = Path::new(env!("CARGO_BIN_EXE_af")).parent().unwrap();
    let built_layout = built_profile.parent().unwrap();
    let triple = if built_layout == built_target {
        ""
    } else {
        built_layout.file_name().unwrap().to_str().unwrap()
    };
    let (target, _) = executables::layout(deps.parent()?, triple);
    Some(target.to_path_buf())
}

fn publish_standalone_home(staged: tempfile::TempDir, prefix: &str) -> PathBuf {
    use af_sandbox::stale::{TEST_HOME_LEASE, TEST_HOME_TAG, hold_test_home};
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use std::fs::{File, Permissions};
    use std::os::unix::fs::PermissionsExt;

    // Recover interrupted setup as an ordinary check runtime. Publish the standalone
    // name only once the marker is complete, so a missing marker never authorizes removal.
    File::create_new(staged.path().join(TEST_HOME_LEASE))
        .unwrap()
        .set_permissions(Permissions::from_mode(0o400))
        .unwrap();
    let name = staged.path().file_name().unwrap().to_str().unwrap();
    let suffix = name.strip_prefix(prefix).unwrap();
    let home = staged
        .path()
        .with_file_name(format!("{prefix}{TEST_HOME_TAG}{suffix}"));
    renameat_with(CWD, staged.path(), CWD, &home, RenameFlags::NOREPLACE).unwrap();
    let _ = staged.keep();

    static LEASE: std::sync::OnceLock<std::os::fd::OwnedFd> = std::sync::OnceLock::new();
    LEASE.get_or_init(|| hold_test_home(&home).unwrap().unwrap());
    home
}

fn create_test_home<'a>(
    scratch: &Path,
    prefix: &str,
    targets: impl IntoIterator<Item = &'a Path>,
) -> std::io::Result<tempfile::TempDir> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::MetadataExt;

    // Resolve the scratch root once (including Darwin's /var and /tmp aliases). Compare
    // resolved paths so even a TMPDIR alias into a warm target cannot put registry links there.
    let scratch = scratch.canonicalize()?;
    for target in targets {
        match target.canonicalize() {
            Ok(target) if scratch.starts_with(&target) => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "test scratch {} is inside Cargo target {}",
                        scratch.display(),
                        target.display()
                    ),
                ));
            }
            Ok(_) => {}
            // A cached test may still name the build directory of a check that ended.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    let uid = nix::unistd::geteuid().as_raw();
    // Some sandbox mounts remap the system UID. Use the filesystem root's owner
    // as well as UID 0 when checking who can rename entries in the scratch path.
    let system_uid = std::fs::metadata("/")?.uid();
    for ancestor in scratch.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor)?;
        let sticky = metadata.mode() & 0o1000 != 0;
        if !metadata.is_dir()
            || ![uid, 0, system_uid].contains(&metadata.uid())
            || (metadata.mode() & 0o022 != 0 && !sticky)
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!("unsafe test scratch directory {}", ancestor.display()),
            ));
        }
    }

    private_tempdir_in(&scratch, prefix)
}

fn private_tempdir_in(scratch: &Path, prefix: &str) -> std::io::Result<tempfile::TempDir> {
    use nix::sys::stat::{FchmodatFlags, Mode, fchmodat};
    use std::os::unix::fs::PermissionsExt;

    let parent = af_sandbox::open_anchor(scratch)?;
    let home = tempfile::Builder::new()
        .prefix(prefix)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(scratch)?;
    // Fresh names are created atomically. Restore access removed by a restrictive
    // umask without following a symlink or changing any pre-existing directory.
    let name = home.path().file_name().unwrap();
    fchmodat(&parent, name, Mode::S_IRWXU, FchmodatFlags::NoFollowSymlink)?;
    Ok(home)
}

/// This test process's own `TMPDIR`, for a child a helper spawns after `env_clear()`: without
/// it the child falls back to the system's temporary directory (`/var/folders/…` on macOS),
/// which a sandbox whose `TMPDIR` is private forbids. `None` when this process has none.
pub fn inherited_tmpdir() -> Option<(&'static str, std::ffi::OsString)> {
    std::env::var_os("TMPDIR").map(|tmpdir| ("TMPDIR", tmpdir))
}

pub fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    af_contracts::hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(bytes))
}

/// A minisign key pair for signing test releases; `AF_RELEASE_KEY` points the binary at it.
pub struct Signer {
    pair: minisign::KeyPair,
    pub public_key_file: PathBuf,
}

impl Signer {
    pub fn new(dir: &Path) -> Self {
        let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let public_key_file = dir.join("release.pub");
        write(&public_key_file, &pair.pk.to_box().unwrap().into_string());
        Self {
            pair,
            public_key_file,
        }
    }

    pub fn sign(&self, data: &[u8]) -> String {
        minisign::sign(
            Some(&self.pair.pk),
            &self.pair.sk,
            data,
            Some("af test release"),
            None,
        )
        .unwrap()
        .into_string()
    }
}

pub struct Sandbox {
    root: tempfile::TempDir,
    key: Option<PathBuf>,
}

impl Sandbox {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in [
            "home", "config", "data", "state", "cache", "bin", "releases",
        ] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        Self { root, key: None }
    }

    /// Every command from now on verifies `SHA256SUMS` signatures with this key.
    pub fn with_key(mut self, signer: &Signer) -> Self {
        self.key = Some(signer.public_key_file.clone());
        self
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    pub fn command(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .current_dir(self.path("home"))
            .env("HOME", self.path("home"))
            .env("AF_TEST_WAKE_ACCOUNT_HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_BIN_HOME", self.path("bin"))
            .env("AF_RELEASE_SOURCE", self.path("releases"))
            .env("NO_COLOR", "1")
            .env_remove("AF_SELF_OFFLINE")
            .env_remove("AF_VERSION")
            .env_remove("AF_RELEASE_KEY")
            .env_remove("AF_NIGHTLY_KEY")
            .env_remove("AF_TEST_EMBEDDED_NIGHTLY_KEY")
            .env_remove("CI");
        if let Some(key) = &self.key {
            command.env("AF_RELEASE_KEY", key);
        }
        command
    }

    pub fn versions(&self) -> PathBuf {
        self.path("data/af/versions")
    }

    pub fn default_target(&self) -> Option<String> {
        std::fs::read_link(self.path("bin/af"))
            .ok()
            .and_then(|link| {
                link.parent()
                    .and_then(|dir| dir.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
            })
    }

    pub fn release_dir(&self, version: &str) -> PathBuf {
        self.path(&format!("releases/v{version}"))
    }

    pub fn asset(version: &str) -> String {
        format!("af-v{version}-{TARGET}.tar.gz")
    }

    /// A release whose `af` is a script reporting `version`, with an unsigned `SHA256SUMS`
    /// (tampered when asked). Returns the archive's real digest.
    pub fn publish(&self, version: &str, tamper: bool) -> String {
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"af {version}\"; exit 0; fi\necho \"fake af {version} $*\"\necho \"from=${{AF_DISPATCHED_FROM:-none}}\"\n"
        );
        self.publish_script(version, &script, tamper)
    }

    /// A release like [`Sandbox::publish`]'s whose `af --version`, the proof an installer runs
    /// after fetching and verifying the archive, stalls the install: it creates `stall/reached`,
    /// then waits for the test to create `stall/open`. The wait is bounded: after a minute it
    /// creates `stall/expired` and fails, so a broken test never leaves an installer behind.
    pub fn publish_stalled(&self, version: &str, stall: &Path) -> String {
        std::fs::create_dir_all(stall).unwrap();
        let (reached, open, expired) = (
            stall.join("reached"),
            stall.join("open"),
            stall.join("expired"),
        );
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  : > '{reached}'\n  i=0\n  while [ ! -e '{open}' ]; do\n    i=$((i + 1))\n    if [ \"$i\" -gt 600 ]; then : > '{expired}'; exit 1; fi\n    sleep 0.1\n  done\n  echo \"af {version}\"\n  exit 0\nfi\necho \"fake af {version} $*\"\n",
            reached = reached.display(),
            open = open.display(),
            expired = expired.display(),
        );
        self.publish_script(version, &script, false)
    }

    fn publish_script(&self, version: &str, script: &str, tamper: bool) -> String {
        self.publish_script_for(version, TARGET, script, tamper)
    }

    /// [`Sandbox::publish`] for the target `target`, as `install.sh` names its host.
    pub fn publish_for(&self, version: &str, target: &str) -> String {
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"af {version}\"; exit 0; fi\necho \"fake af {version} $*\"\n"
        );
        self.publish_script_for(version, target, &script, false)
    }

    fn publish_script_for(
        &self,
        version: &str,
        target: &str,
        script: &str,
        tamper: bool,
    ) -> String {
        self.publish_tag(&format!("v{version}"), target, script, tamper)
    }

    /// A nightly tagged `tag` (`nightly-YYYY.MM.DD`) for `target`, whose `af` answers
    /// `--version --json` with `version` (`<core>-nightly.<YYYYMMDD>`) and [`NIGHTLY_COMMIT`],
    /// in the release layout with an unsigned `SHA256SUMS`. Returns the archive's digest.
    pub fn publish_nightly_for(&self, tag: &str, version: &str, target: &str) -> String {
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  if [ \"$2\" = \"--json\" ]; then printf '{{\"version\": \"{version}\", \"commit\": \"{NIGHTLY_COMMIT}\", \"target\": \"{target}\"}}\\n'; exit 0; fi\n  echo \"af {version}\"; exit 0\nfi\necho \"fake af {version} $*\"\n"
        );
        self.publish_tag(tag, target, &script, false)
    }

    /// [`Sandbox::publish_nightly_for`] this machine's target.
    pub fn publish_nightly(&self, tag: &str, version: &str) -> String {
        self.publish_nightly_for(tag, version, TARGET)
    }

    /// A nightly tagged `tag` for this machine's target whose `af` is the binary under test: run
    /// with `AF_TEST_RUNNING_VERSION` set to `version`, it reports that version as its own, so
    /// the nightly a switch installs from it is the af that then runs as that nightly. Returns
    /// the archive's digest.
    pub fn publish_nightly_binary(&self, tag: &str) -> String {
        self.publish_tag_with(tag, TARGET, false, |af| copy_by_a_child(private_af(), af))
    }

    /// `releases/<tag>/af-<tag>-<target>.tar.gz` holding `script` as `af`, beside a
    /// `SHA256SUMS` that lists it (tampered when asked) and a second target.
    fn publish_tag(&self, tag: &str, target: &str, script: &str, tamper: bool) -> String {
        self.publish_tag_with(tag, target, tamper, |af| write(af, script))
    }

    /// [`Sandbox::publish_tag`] with `af` written by `stage`, which gets its path.
    fn publish_tag_with(
        &self,
        tag: &str,
        target: &str,
        tamper: bool,
        stage: impl FnOnce(&Path),
    ) -> String {
        let tag_dir = self.path(&format!("releases/{tag}"));
        std::fs::create_dir_all(&tag_dir).unwrap();
        let staging = self.path(&format!("stage-{tag}"));
        std::fs::create_dir_all(&staging).unwrap();
        let _ = std::fs::remove_file(staging.join("af"));
        stage(&staging.join("af"));
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(staging.join("af"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let asset = format!("af-{tag}-{target}.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(tag_dir.join(&asset))
            .arg("-C")
            .arg(&staging)
            .arg("af")
            .status()
            .unwrap();
        assert!(status.success());
        let real = sha256_hex(&std::fs::read(tag_dir.join(&asset)).unwrap());
        let listed = if tamper {
            real.chars().rev().collect()
        } else {
            real.clone()
        };
        // A second target in the file, so a lock written from it records more than one digest.
        write(
            &tag_dir.join("SHA256SUMS"),
            &format!(
                "{listed}  {asset}\n{}  af-{tag}-other-target.tar.gz\n",
                "1".repeat(64)
            ),
        );
        real
    }

    /// Sign a published release's `SHA256SUMS` (with the file's bytes, or with other bytes to
    /// forge a signature that does not match).
    pub fn sign(&self, version: &str, signer: &Signer, over: Option<&[u8]>) {
        self.sign_tag(&format!("v{version}"), signer, over);
    }

    /// [`Sandbox::sign`] for the release tagged `tag`, a nightly's among them.
    pub fn sign_tag(&self, tag: &str, signer: &Signer, over: Option<&[u8]>) {
        let dir = self.path(&format!("releases/{tag}"));
        let bytes = match over {
            Some(bytes) => bytes.to_vec(),
            None => std::fs::read(dir.join("SHA256SUMS")).unwrap(),
        };
        write(&dir.join("SHA256SUMS.minisig"), &signer.sign(&bytes));
    }

    /// Adopt the real binary under test as an installed, receipted version.
    pub fn adopt_real_binary(&self) -> PathBuf {
        self.adopt_real_binary_with(&sha256_hex(&std::fs::read(af_binary()).unwrap()))
    }

    /// Adopt the real binary with a receipt claiming `digest` for its archive — what a real
    /// install records from the release's `SHA256SUMS`.
    pub fn adopt_real_binary_with(&self, digest: &str) -> PathBuf {
        let dir = self.versions().join(VERSION);
        std::fs::create_dir_all(&dir).unwrap();
        install_private_af(&dir.join("af"));
        write(
            &dir.join("receipt.toml"),
            &format!(
                "version = \"{VERSION}\"\ntarget = \"{TARGET}\"\nsource = \"test\"\nasset = \"{}\"\nsha256 = \"{digest}\"\nverified_by = \"test\"\ninstalled_at = \"2026-09-03T00:00:00Z\"\n",
                Self::asset(VERSION)
            ),
        );
        dir.join("af")
    }

    /// `binary` running `af self refresh-check` as a command schedules it: the command creates
    /// the check lock's file first, which the check never creates itself.
    pub fn refresh_check(&self, binary: &Path) -> Command {
        let lock = self.path("cache/af/self/latest.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&lock)
            .unwrap();
        let mut command = self.command(binary);
        command.args(["self", "refresh-check"]);
        command
    }

    /// `[self] install_pins = <value>` as the whole machine configuration: `"always"` installs a
    /// lock's pin on demand without the terminal confirmation the default `"ask"` needs.
    pub fn install_pins(&self, value: &str) {
        write(
            &self.path("config/af/config.toml"),
            &format!("[self]\ninstall_pins = {value}\n"),
        );
    }

    /// A lock pinning `version`, with the archive digest for this target when given.
    pub fn lock(version: &str, digest: Option<&str>) -> String {
        let mut text = format!("version = 1\n\n[af]\nversion = \"{version}\"\n");
        if let Some(digest) = digest {
            text.push_str(&format!("\n[af.digests]\n{TARGET} = \"sha256:{digest}\"\n"));
        }
        text
    }

    /// A repository directory (a `.git` entry is all pin resolution needs) with the given lock.
    pub fn pinned_repo(&self, name: &str, lock: &str) -> PathBuf {
        let repo = self.path(name);
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        // A `.git` the kernel accepts as a repository holds a HEAD.
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        write(&repo.join(".af/af.lock"), lock);
        repo
    }
}

/// A directory holding links to `tools` as the real `PATH` finds them, those it has, and nothing
/// else: as `PATH`, it has no `gh`, `minisign` or `curl` unless a test puts one there.
pub fn tool_dir(root: &Path, tools: &[&str]) -> PathBuf {
    let dir = root.join("tools");
    std::fs::create_dir_all(&dir).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    for tool in tools {
        if let Some(found) = std::env::split_paths(&path)
            .map(|dir| dir.join(tool))
            .find(|candidate| candidate.is_file())
        {
            std::os::unix::fs::symlink(found, dir.join(tool)).unwrap();
        }
    }
    dir
}

/// Write `script` at `path` and make it executable. A single-threaded writer process writes it
/// (see [`written_by_a_child`]), so a test that starts the script at once never meets `Text
/// file busy`.
pub fn executable(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    written_by_a_child(path, script.as_bytes());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Write `bytes` to `path` through a single-threaded child process, which this process reaps
/// before it returns. Linux refuses to start a file that any process holds open for writing
/// (`ETXTBSY`, `Text file busy`, issue #121), and a child another test thread forks while this
/// multi-threaded process holds such a descriptor inherits it until its own `exec`. Under
/// `cargo test`, which runs a binary's tests as threads of one process, a script a test wrote
/// and started at once failed that way; under nextest, one process per test, it never did. The
/// descriptor here lives only in the writer, so no sibling can inherit it.
pub fn written_by_a_child(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "exec cat > \"$1\"", "fixture-writer"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    writer.stdin.take().unwrap().write_all(bytes).unwrap();
    let output = writer.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "writing {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// This process's one private copy of the binary under test, made once, by a child process
/// (see [`written_by_a_child`]): a test that installs `af` somewhere links this copy instead
/// of copying the binary again, so no later install leaves a written file behind for a sibling
/// thread's child to hold open. It is a copy, not a link to [`af_binary`], so nothing a test
/// does to an installed `af` can reach the file cargo built.
pub fn private_af() -> &'static Path {
    static COPY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    COPY.get_or_init(|| {
        // This is only a regular executable. Keep the copy on the build volume,
        // where the existing PID-named executable cleanup also reaps it.
        let source = af_binary();
        let directory = executables::directory(&executables::profile());
        let staging =
            private_tempdir_in(&directory, &executables::private_staging_prefix()).unwrap();
        let staged = staging.path().join("af");
        copy_by_a_child(source, &staged);
        let copy = staging
            .path()
            .with_extension(std::process::id().to_string());
        std::fs::rename(staged, &copy).unwrap();
        copy
    })
}

/// Install the binary under test at `path`: a hard link to [`private_af`], or where the
/// filesystem refuses one, a copy a child process makes.
pub fn install_private_af(path: &Path) {
    install_private_af_with_link(path, |source, destination| {
        std::fs::hard_link(source, destination)
    });
}

// Keep the fallback exercisable even when the test machine has only one filesystem.
fn install_private_af_with_link(
    path: &Path,
    link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) {
    if link(private_af(), path).is_err() {
        copy_by_a_child(private_af(), path);
    }
}

/// `cp -p source destination` in a child process: its mode and bytes, and no writable
/// descriptor in this one.
fn copy_by_a_child(source: &Path, destination: &Path) {
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            "umask 077; exec cp -p \"$1\" \"$2\"",
            "fixture-copier",
        ])
        .arg(source)
        .arg(destination)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copying {} to {}: {}",
        source.display(),
        destination.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A `curl` that answers as GitHub would from the release directory `$FAKE_RELEASES` for the
/// repository `$FAKE_REPO`, or with `$FAKE_CURL_STATUS` for everything; it logs every call to
/// `$FAKE_CURL_LOG` and refuses one not pinned to HTTPS. It needs `cp` and `basename`.
pub const FAKE_CURL: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_CURL_LOG"
out=""; url=""; proto=""; redir=""; tls=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift ;;
    -w|-H|--retry) shift ;;
    --proto) proto="$2"; shift ;;
    --proto-redir) redir="$2"; shift ;;
    --tlsv1.2) tls=1 ;;
    https://*) url="$1" ;;
  esac
  shift
done
[ "$proto" = "=https" ] && [ "$redir" = "=https" ] && [ -n "$tls" ] || { echo "not pinned to https" >&2; exit 2; }
if [ -n "${FAKE_CURL_STATUS:-}" ]; then printf '%s' "$FAKE_CURL_STATUS"; exit 0; fi
case "$url" in
  "https://api.github.com/repos/$FAKE_REPO/releases?per_page=100")
    sep=""; printf '[' > "$out"
    for dir in "$FAKE_RELEASES"/*/; do
      tag=$(basename "$dir")
      case "$tag" in *-*) pre=true ;; *) pre=false ;; esac
      printf '%s{"tag_name":"%s","prerelease":%s,"draft":false}' "$sep" "$tag" "$pre" >> "$out"
      sep=","
    done
    printf ']' >> "$out"
    printf 200 ;;
  "https://github.com/$FAKE_REPO/releases/download/"*)
    rest=${url#"https://github.com/$FAKE_REPO/releases/download/"}
    if [ -f "$FAKE_RELEASES/$rest" ]; then cp "$FAKE_RELEASES/$rest" "$out"; printf 200; else printf 404; fi ;;
  *) printf 404 ;;
esac
"#;

/// A `gh` that serves `release list` and `release download` from `$FAKE_RELEASES`, logging
/// every call to `$FAKE_GH_LOG`.
pub const FAKE_GH: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_GH_LOG"
case "$1 $2" in
  "release list")
    sep=""; printf '['
    for dir in "$FAKE_RELEASES"/*/; do
      tag=$(basename "$dir")
      case "$tag" in *-*) pre=true ;; *) pre=false ;; esac
      printf '%s{"tagName":"%s","isPrerelease":%s,"isDraft":false}' "$sep" "$tag" "$pre"
      sep=","
    done
    printf ']\n' ;;
  "release download")
    tag="$3"; shift 3; pattern=""; dir=""
    while [ $# -gt 0 ]; do
      case "$1" in --pattern) pattern="$2"; shift ;; --dir) dir="$2"; shift ;; esac
      shift
    done
    [ -f "$FAKE_RELEASES/$tag/$pattern" ] || { echo "release not found" >&2; exit 1; }
    cp "$FAKE_RELEASES/$tag/$pattern" "$dir/$pattern" ;;
  *) echo "unexpected gh $*" >&2; exit 1 ;;
esac
"#;

pub fn out(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn err(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Whether a printed `line` keeps to `width` columns, or is one unbreakable unit on a line of
/// its own: a path or a word, or a `--flag value` pair, indented and continued with ` \`. A
/// path wider than the terminal (a long `TMPDIR`) cannot be broken without breaking the copied
/// command, so af gives it a line to itself instead.
pub fn fits_or_unbreakable(line: &str, width: usize) -> bool {
    if line.chars().count() <= width {
        return true;
    }
    let unit = line.trim().trim_end_matches('\\').trim_end();
    match shell_words::split(unit).as_deref() {
        Ok([_]) => true,
        Ok([flag, _]) => flag.starts_with("--"),
        _ => false,
    }
}

/// An empty directory in `parent` (created when absent) named as a removal of process `pid`
/// claims it, `.af-removing-<pid>-<device>-<inode>`, binding its own device and inode: a claim
/// af can prove it made (ADR-0144), unlike a name that is only claim-shaped.
pub fn af_claim(parent: &Path, pid: u32) -> PathBuf {
    std::fs::create_dir_all(parent).unwrap();
    let made = tempfile::Builder::new()
        .prefix("claimed-")
        .tempdir_in(parent)
        .unwrap()
        .keep();
    let identity = af_sandbox::Identity::of(&made).unwrap();
    let claim = parent.join(af_sandbox::claim_name(pid, identity));
    std::fs::rename(&made, &claim).unwrap();
    claim
}

/// Copy a quiescent checkout or Store with independent files and preserved modes.
pub fn copy_fixture(source: &Path, destination: &Path) {
    let output = Command::new("cp")
        .arg("-a")
        .args([source, destination])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "copying {}: {}",
        source.display(),
        err(&output)
    );
}

/// A narrowly injected libc account resolver, not an AF production override. Tests exercise
/// the actual getpwuid_r path for an unmapped numeric UID and I/O errors without host changes.
/// Compile once per process and keep each caller's library at its original fixture location.
#[cfg(target_os = "linux")]
pub fn account_resolver(directory: &Path) -> PathBuf {
    static COMPILED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let compiled = COMPILED.get_or_init(|| {
        let home = private_home_env()[0].1.clone();
        let library = home.join("account-resolver.so");
        let source = workspace().join("fixtures/task-wake-probe/account-resolver.c");
        let output = Command::new("cc")
            .args(["-shared", "-fPIC", "-Wall", "-Wextra", "-Werror"])
            .arg(source)
            .args(["-ldl", "-o"])
            .arg(&library)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", err(&output));
        library
    });
    let library = directory.join("account-resolver.so");
    std::fs::copy(compiled, &library).unwrap();
    library
}

/// Reopen the Store for a Task captured by the CLI, with the same linked Provider authority.
pub fn open_existing_task_cas(
    path: impl AsRef<std::path::Path>,
) -> Result<af_store::Cas, af_store::CasError> {
    let catalog = af_runner::provider::ProviderCatalogView::new([
        af_runner_claude::PROVIDER.authority,
        af_runner_codex::PROVIDER.authority,
        af_runner_antigravity::PROVIDER.authority,
        af_runner_pi::PROVIDER.authority,
        af_runner_kimi_cli::PROVIDER.authority,
    ])
    .unwrap();
    Ok(af_store::Cas::open_existing(path)?.with_provider_catalog(&catalog))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_test_home_and_executable_creation_works_under_both_umasks() {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

        const CHILD: &str = "AF_TEST_HOME_CREATION_CHILD";
        const TEST: &str =
            "common::tests::first_test_home_and_executable_creation_works_under_both_umasks";
        if let Some(mask) = std::env::var_os(CHILD) {
            let mask = u32::from_str_radix(mask.to_str().unwrap(), 8).unwrap();
            let scratch = std::env::temp_dir();
            let probe = scratch.join("umask-probe");
            std::fs::DirBuilder::new()
                .mode(0o777)
                .create(&probe)
                .unwrap();
            assert_eq!(probe.metadata().unwrap().mode() & 0o777, 0o777 & !mask);
            std::fs::remove_dir(probe).unwrap();
            std::fs::write(scratch.join("sentinel"), "keep").unwrap();

            let env = private_home_env();
            assert_eq!(private_home_env(), env);
            let home = &env[0].1;
            assert_eq!(home.parent().unwrap(), scratch.canonicalize().unwrap());
            let metadata = home.metadata().unwrap();
            assert_eq!(metadata.uid(), nix::unistd::geteuid().as_raw());
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
            let binary = private_af();
            assert_ne!(
                executables::identity(binary),
                executables::identity(af_binary())
            );
            assert_eq!(
                binary.metadata().unwrap().permissions().mode(),
                af_binary().metadata().unwrap().permissions().mode()
            );
            assert!(
                Command::new(binary)
                    .arg("--version")
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            return;
        }

        for mask in ["000", "777"] {
            let scratch = tempfile::tempdir().unwrap();
            let output = Command::new("/bin/sh")
                .args([
                    "-c",
                    "umask \"$1\"; exec \"$2\" --exact \"$3\" --nocapture --test-threads=1",
                    "test-home-regression",
                    mask,
                ])
                .arg(std::env::current_exe().unwrap())
                .arg(TEST)
                .env_clear()
                .env(CHILD, mask)
                .env("TMPDIR", scratch.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                out(&output),
                err(&output)
            );
            assert!(out(&output).contains("1 passed; 0 failed"));
            let report = af_sandbox::sweep_stale_sandboxes_in(scratch.path());
            assert_eq!(report.removed, 1);
            let mut entries = std::fs::read_dir(scratch.path()).unwrap();
            assert_eq!(entries.next().unwrap().unwrap().file_name(), "sentinel");
            assert!(entries.next().is_none());
        }
    }

    #[test]
    fn relocated_test_binary_refuses_scratch_in_its_running_target() {
        const CHILD: &str = "AF_TEST_RELOCATED_HOME_CHILD";
        const TEST: &str =
            "common::tests::relocated_test_binary_refuses_scratch_in_its_running_target";
        if std::env::var_os(CHILD).is_some() {
            private_home_env();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("relocated-target");
        let built_target = Path::new(env!("CARGO_TARGET_TMPDIR")).parent().unwrap();
        let current_exe = std::env::current_exe().unwrap();
        let current_target = active_test_target(built_target).unwrap();
        let binary = target.join(current_exe.strip_prefix(current_target).unwrap());
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        if std::fs::hard_link(&current_exe, &binary).is_err() {
            std::fs::copy(&current_exe, &binary).unwrap();
        }
        let scratch = target.join("tmp");
        std::fs::create_dir(&scratch).unwrap();
        let output = Command::new(binary)
            .args(["--exact", TEST, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("TMPDIR", &scratch)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(101),
            "{}\n{}",
            out(&output),
            err(&output)
        );
        assert!(
            err(&output).contains(&format!(
                "is inside Cargo target {}",
                target.canonicalize().unwrap().display()
            )),
            "{}",
            err(&output)
        );
        assert_eq!(std::fs::read_dir(scratch).unwrap().count(), 0);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn standalone_home_survives_its_test_parent_until_af_exits() {
        use nix::fcntl::{Flock, FlockArg};
        use std::fs::File;
        use std::time::{Duration, Instant};

        const CHILD: &str = "AF_TEST_ORPHAN_HOME_CHILD";
        const TEST: &str = "common::tests::standalone_home_survives_its_test_parent_until_af_exits";
        if let Some(scratch) = std::env::var_os(CHILD) {
            let scratch = PathBuf::from(scratch);
            let mut af = af()
                .args(["telemetry", "status", "--json"])
                .env("AF_TEST_WAKE_ACCOUNT_HOME", scratch.join("account"))
                .stdout(File::create(scratch.join("stdout")).unwrap())
                .stderr(File::create(scratch.join("stderr")).unwrap())
                .spawn()
                .unwrap();
            // spawn returns only once the child has inherited the lease and execed AF.
            std::fs::write(scratch.join("ready"), b"").unwrap();
            panic!(
                "AF exited before the outer test released it: {}",
                af.wait().unwrap()
            );
        }

        let scratch = tempfile::tempdir().unwrap();
        let scratch = scratch.path();
        let account = scratch.join("account");
        provider_fixture_fs::create_dir(&account).unwrap();
        // Hold AF at startup until after the first stale sweep. Dropping this guard
        // allows AF to finish even if an assertion fails, with no orphan to signal.
        let producer = account.join(".af-fleet-cache-roots.v1");
        provider_fixture_fs::create_dir(&producer).unwrap();
        let producer = Flock::lock(File::open(producer).unwrap(), FlockArg::LockExclusive)
            .map_err(|(_, error)| error)
            .unwrap();
        let mut parent = crate::task_interrupt::ChildGuard(Some(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env_remove("AF_CHECK_SCRATCH")
                .env("TMPDIR", scratch)
                .env(CHILD, scratch)
                .spawn()
                .unwrap(),
        ));
        let parent = parent.0.as_mut().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !scratch.join("ready").is_file() {
            assert_eq!(
                parent.try_wait().unwrap(),
                None,
                "fixture exited before spawning AF"
            );
            assert!(Instant::now() < deadline, "fixture did not spawn AF");
            std::thread::sleep(Duration::from_millis(10));
        }
        let prefix = format!("af-check-{}-", parent.id());
        let home = std::fs::read_dir(scratch)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .unwrap()
            .path();
        parent.kill().unwrap();
        parent.wait().unwrap();

        let report = af_sandbox::sweep_stale_sandboxes_in(scratch);
        assert_eq!((report.live, report.removed, report.failed), (1, 0, 0));
        assert!(home.is_dir());
        let canonical_home = std::fs::canonicalize(&home).unwrap();
        drop(producer);
        let deadline = Instant::now() + Duration::from_secs(60);
        while home.exists() {
            assert!(
                Instant::now() < deadline,
                "AF did not release its test home"
            );
            af_sandbox::sweep_stale_sandboxes_in(scratch);
            std::thread::sleep(Duration::from_millis(10));
        }
        let stdout = std::fs::read_to_string(scratch.join("stdout")).unwrap();
        let stderr = std::fs::read_to_string(scratch.join("stderr")).unwrap();
        let status: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|error| panic!("{error}: {stdout}\n{stderr}"));
        assert_eq!(
            status["schema"], "af/telemetry-status@1",
            "{stdout}\n{stderr}"
        );
        let state_homes: Vec<_> = std::fs::read_dir(account.join(".af-storage-state-homes.v1"))
            .unwrap()
            .map(|entry| std::fs::read_link(entry.unwrap().path()).unwrap())
            .collect();
        assert_eq!(state_homes, [canonical_home.join(".local/state")]);
    }

    #[test]
    fn standalone_home_survives_for_an_independent_telemetry_client() {
        use af_telemetry::level::Level;
        use af_telemetry::record::{Attrs, SealExit, SpanKind, SpanStatus};
        use af_telemetry::segment::writer::{Writer, WriterOptions};
        use std::os::unix::fs::symlink;
        use std::os::unix::process::ExitStatusExt;
        use std::process::Stdio;

        const READY: &str = "AF_TEST_INDEPENDENT_HOME_READY";
        const TEST: &str =
            "common::tests::standalone_home_survives_for_an_independent_telemetry_client";
        if let Some(ready) = std::env::var_os(READY) {
            let env = private_home_env();
            let home = &env[0].1;
            std::fs::write(home.join("marker"), b"fixture state").unwrap();
            std::fs::write(ready, []).unwrap();
            loop {
                std::thread::park();
            }
        }

        let scratch = tempfile::tempdir().unwrap();
        let scratch = scratch.path().canonicalize().unwrap();
        let ready = scratch.join("ready");
        let mut creator = crate::task_interrupt::ChildGuard(Some(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env_clear()
                .env("TMPDIR", &scratch)
                .env(READY, &ready)
                .spawn()
                .unwrap(),
        ));
        let creator = creator.0.as_mut().unwrap();
        wait_for_fixture(creator, || ready.is_file());
        let prefix = format!("af-check-{}-test-home-", creator.id());
        let home = std::fs::read_dir(&scratch)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .unwrap()
            .path();
        let state = home.join(".local/state");
        let telemetry = state.join("af/telemetry");
        let writer = Writer::new(WriterOptions::new(telemetry, Level::Spans)).unwrap();
        let span = writer
            .span_start(None, None, "af.command", SpanKind::Internal, Attrs::new())
            .unwrap();
        writer.event(&span, "af.fixture.ready", Attrs::new());
        writer.flush();
        let live = writer.path().unwrap();
        let prior_state = std::fs::read(&live).unwrap();
        let account = scratch.join("account");
        provider_fixture_fs::create_dir(&account).unwrap();
        let start_tail = |home: &Path, stdout: &Path| {
            crate::task_interrupt::ChildGuard(Some(
                Command::new(af_binary())
                    .args(["telemetry", "tail", "--json"])
                    .current_dir(&scratch)
                    .env_clear()
                    .env("TMPDIR", &scratch)
                    .env("HOME", home)
                    .env("XDG_CONFIG_HOME", home.join(".config"))
                    .env("XDG_STATE_HOME", home.join(".local/state"))
                    .env("XDG_CACHE_HOME", home.join(".cache"))
                    .env("XDG_DATA_HOME", home.join(".local/share"))
                    .env("XDG_BIN_HOME", home.join(".local/bin"))
                    .env("AF_TEST_WAKE_ACCOUNT_HOME", &account)
                    .env("AF_SELF_OFFLINE", "1")
                    .stdout(std::fs::File::create(stdout).unwrap())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            ))
        };
        let stdout = scratch.join("tail.stdout");
        let mut tail = start_tail(&home, &stdout);
        let client = tail.0.as_mut().unwrap();
        wait_for_fixture(client, || {
            std::fs::read_to_string(&stdout).is_ok_and(|output| output.contains("af.fixture.ready"))
        });
        creator.kill().unwrap();
        assert_eq!(creator.wait().unwrap().signal(), Some(nix::libc::SIGKILL));

        let report = af_sandbox::sweep_stale_sandboxes_in(&scratch);
        assert_eq!((report.live, report.removed, report.failed), (1, 0, 0));
        assert_eq!(client.try_wait().unwrap(), None);
        assert_eq!(
            std::fs::read(home.join("marker")).unwrap(),
            b"fixture state"
        );
        assert_eq!(std::fs::read(&live).unwrap(), prior_state);

        let alias = scratch.join("aliased-home");
        symlink(&home, &alias).unwrap();
        let alias_stdout = scratch.join("alias-tail.stdout");
        let mut alias_tail = start_tail(&alias, &alias_stdout);
        let alias_client = alias_tail.0.as_mut().unwrap();
        wait_for_fixture(alias_client, || {
            std::fs::read_to_string(&alias_stdout)
                .is_ok_and(|output| output.contains("af.fixture.ready"))
        });
        client.kill().unwrap();
        assert_eq!(client.wait().unwrap().signal(), Some(nix::libc::SIGKILL));
        let report = af_sandbox::sweep_stale_sandboxes_in(&scratch);
        assert_eq!((report.live, report.removed, report.failed), (1, 0, 0));
        assert_eq!(
            std::fs::read(home.join("marker")).unwrap(),
            b"fixture state"
        );
        assert_eq!(std::fs::read(&live).unwrap(), prior_state);

        writer.event(&span, "af.fixture.finished", Attrs::new());
        writer.span_end(&span, SpanStatus::Ok, Attrs::new(), 0);
        writer.finish(SealExit::Ok).unwrap().unwrap();
        wait_for_fixture(alias_client, || {
            std::fs::read_to_string(&alias_stdout)
                .is_ok_and(|output| output.contains("af.fixture.finished"))
        });
        let output = alias_tail.0.take().unwrap().wait_with_output().unwrap();
        assert!(output.status.success(), "{}", err(&output));
        let report = af_sandbox::sweep_stale_sandboxes_in(&scratch);
        assert_eq!((report.live, report.removed, report.failed), (0, 1, 0));
        assert!(!home.exists());
    }

    fn wait_for_fixture(child: &mut std::process::Child, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !ready() {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(ready(), "fixture exited before it was ready: {status}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fixture did not get ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn read_only_invocation_leaves_an_ordinary_home_untouched() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().unwrap();
        let scratch = root.path().join("scratch");
        let users = root.path().join("users");
        std::fs::create_dir(&scratch).unwrap();
        std::fs::create_dir(&users).unwrap();
        for parent in [&users, &scratch] {
            let name = "af-check-2000000000-test-home-buildagent";
            let home = parent.join(name);
            std::fs::create_dir(&home).unwrap();
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o555)).unwrap();
            let links = tempfile::tempdir_in(root.path()).unwrap();
            let alias = links.path().join(name);
            symlink(&home, &alias).unwrap();
            for path in [&home, &alias] {
                for (arg, expected) in [("--version", "af "), ("--help", "Usage:")] {
                    let output = Command::new(af_binary())
                        .arg(arg)
                        .current_dir(root.path())
                        .env_clear()
                        .env("TMPDIR", &scratch)
                        .env("HOME", path)
                        .env("AF_SELF_OFFLINE", "1")
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "{arg} {}: {}",
                        path.display(),
                        err(&output)
                    );
                    assert!(output.stderr.is_empty(), "{}", err(&output));
                    assert!(out(&output).contains(expected), "{}", out(&output));
                }
            }
            assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
            assert_eq!(home.metadata().unwrap().permissions().mode() & 0o777, 0o555);
        }
    }

    #[test]
    fn executable_coordination_reaps_only_abandoned_private_staging() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let owner = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let abandoned = root.join(format!("af-private-{}-copy", owner.id()));
        let active = root.join(format!("{}copy", executables::private_staging_prefix()));
        let unrelated = root.join("other.2000000000");
        for staging in [&abandoned, &active, &unrelated] {
            std::fs::create_dir(staging).unwrap();
            std::fs::write(staging.join("af"), b"partial copy").unwrap();
        }
        let mut owner = owner;
        assert!(owner.wait().unwrap().success());
        executables::prune_links(root);
        assert!(!abandoned.exists());
        for staging in [active, unrelated] {
            assert_eq!(std::fs::read(staging.join("af")).unwrap(), b"partial copy");
        }
    }

    #[test]
    fn test_home_setup_refuses_public_directories_without_changing_their_modes() {
        use std::os::unix::fs::PermissionsExt;

        for unsafe_depth in 0..4 {
            let root = tempfile::tempdir().unwrap();
            let first = root.path().join("first");
            let second = first.join("second");
            let third = second.join("third");
            let scratch = third.join("scratch");
            let directories = [&first, &second, &third, &scratch];
            for directory in directories {
                provider_fixture_fs::create_dir(directory).unwrap();
            }
            std::fs::set_permissions(
                directories[unsafe_depth],
                std::fs::Permissions::from_mode(0o777),
            )
            .unwrap();

            let error = create_test_home(&scratch, "af-test-", []).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            for (depth, directory) in directories.into_iter().enumerate() {
                assert_eq!(
                    directory.metadata().unwrap().permissions().mode() & 0o777,
                    if depth == unsafe_depth { 0o777 } else { 0o700 },
                    "{} was not chmodded by setup",
                    directory.display()
                );
            }
            assert_eq!(std::fs::read_dir(scratch).unwrap().count(), 0);
        }
    }

    #[test]
    fn test_home_setup_resolves_scratch_aliases_and_refuses_aliases_into_the_target() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("cargo-target");
        let target_tmp = target.join("tmp");
        std::fs::create_dir_all(&target_tmp).unwrap();
        let scratch = root.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let scratch_alias = root.path().join("scratch-alias");
        symlink(&scratch, &scratch_alias).unwrap();
        let target_alias = root.path().join("target-alias");
        symlink(&target, &target_alias).unwrap();
        let target_tmp_alias = root.path().join("target-tmp-alias");
        symlink(&target_tmp, &target_tmp_alias).unwrap();

        let home = create_test_home(&scratch_alias, "af-test-", [&target_alias as &Path]).unwrap();
        assert_eq!(
            home.path().parent().unwrap(),
            scratch.canonicalize().unwrap()
        );
        for inside in [&target, &target_alias, &target_tmp_alias, &target_tmp] {
            assert_eq!(
                create_test_home(inside, "af-test-", [&target_alias as &Path])
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
        let planted = scratch.join("af-test-planted");
        symlink(&target_tmp, &planted).unwrap();
        home.close().unwrap();
        assert!(planted.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_dir(target_tmp).unwrap().count(), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_home_setup_accepts_the_darwin_system_tmp_alias() {
        let home = create_test_home(Path::new("/tmp"), "af-test-", []).unwrap();
        assert_eq!(home.path().parent().unwrap(), Path::new("/private/tmp"));
    }

    #[test]
    fn registry_links_stay_outside_a_reusable_target_after_exit_or_sigkill() {
        use af_sandbox::{Ensured, TaskBuildCacheLock, lock_task_build_cache};
        use std::os::unix::{
            ffi::{OsStrExt, OsStringExt},
            process::{CommandExt, ExitStatusExt},
        };
        use std::time::{Duration, Instant};

        const TEST: &str =
            "common::tests::registry_links_stay_outside_a_reusable_target_after_exit_or_sigkill";
        const READY: &str = "AF_TEST_HOME_REGISTRY_READY";
        const INTERRUPT: &str = "AF_TEST_HOME_INTERRUPT";
        const REGISTRY: &str = ".af-storage-state-homes.v1";

        if let Some(ready) = std::env::var_os(READY) {
            let mut af = af();
            let env = private_home_env();
            let home = &env[0].1;
            let ready = PathBuf::from(ready);
            let pending = ready.with_extension("pending");
            std::fs::write(&pending, home.as_os_str().as_bytes()).unwrap();
            std::fs::rename(pending, ready).unwrap();
            let command = if std::env::var_os(INTERRUPT).is_some() {
                "tail"
            } else {
                "status"
            };
            // Replace the fixture subprocess so the parent interrupts AF itself.
            panic!(
                "exec AF: {}",
                af.args(["telemetry", command, "--json"]).exec()
            );
        }

        let root = tempfile::tempdir().unwrap();
        let TaskBuildCacheLock::Held(target) = lock_task_build_cache(
            &root.path().join("cache"),
            &"a".repeat(64),
            &"b".repeat(64),
            "cargo_target",
            Duration::ZERO,
        )
        .unwrap() else {
            panic!("private cache lock is busy");
        };
        assert_eq!(target.ensure().unwrap(), Ensured::Created);
        let target_tmp = target.path().join("tmp");
        std::fs::create_dir(&target_tmp).unwrap();
        let cached = target.path().join("cached");
        std::fs::write(&cached, "build output").unwrap();

        for interrupt in [false, true] {
            let runtime = af_sandbox::check_runtime::CheckRuntime::new().unwrap();
            let scratch = runtime.path().join("scratch");
            let ready = root.path().join("ready");
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture"])
                .current_dir(root.path())
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("CARGO_TARGET_DIR", target.path())
                .env("TMPDIR", &target_tmp)
                .env("AF_CHECK_SCRATCH", &scratch)
                .env(READY, &ready);
            if interrupt {
                command.env(INTERRUPT, "1");
            }
            let mut process = crate::task_interrupt::ChildGuard(Some(command.spawn().unwrap()));
            let child = process.0.as_mut().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            while !ready.is_file() {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(
                        ready.is_file(),
                        "fixture exited before choosing a home: {status}"
                    );
                }
                assert!(Instant::now() < deadline, "fixture did not choose a home");
                std::thread::sleep(Duration::from_millis(10));
            }
            let home = PathBuf::from(std::ffi::OsString::from_vec(std::fs::read(&ready).unwrap()));
            std::fs::remove_file(&ready).unwrap();
            assert_eq!(home.parent().unwrap(), scratch.canonicalize().unwrap());
            let registry = home.join(REGISTRY);
            let state = home.join(".local/state");
            if interrupt {
                // The fresh registry is written by AF before tail begins to wait.
                while !std::fs::read_dir(&registry)
                    .is_ok_and(|mut entries| entries.next().is_some())
                {
                    assert_eq!(
                        child.try_wait().unwrap(),
                        None,
                        "AF exited before registration"
                    );
                    assert!(
                        Instant::now() < deadline,
                        "AF did not register a state home"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(target.inspect(), None);
                child.kill().unwrap();
                assert_eq!(child.wait().unwrap().signal(), Some(nix::libc::SIGKILL));
            } else {
                assert!(child.wait().unwrap().success());
            }
            let registrations: Vec<_> = std::fs::read_dir(registry)
                .unwrap()
                .map(|entry| std::fs::read_link(entry.unwrap().path()).unwrap())
                .collect();
            assert_eq!(registrations, [state]);
            assert_eq!(target.inspect(), None);
            assert_eq!(target.ensure().unwrap(), Ensured::Reused);
            assert_eq!(std::fs::read_to_string(&cached).unwrap(), "build output");
            let runtime_path = runtime.path().to_path_buf();
            drop(runtime);
            assert!(!runtime_path.exists());
            assert!(cached.is_file());
        }
    }

    /// Issue #121: under `cargo test` every test of this binary is a thread of one process, and
    /// a script one thread wrote and started at once failed with `Text file busy` whenever
    /// another thread had just forked. Eight threads each write a fresh script and start it
    /// at once, 40 times, while four more spawn processes the whole time; every start succeeds.
    #[test]
    fn scripts_written_while_other_threads_spawn_start_without_text_file_busy() {
        let directory = tempfile::tempdir().unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawners: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        Command::new("/bin/sh").args(["-c", ":"]).status().unwrap();
                    }
                })
            })
            .collect();
        let writers: Vec<_> = (0..8)
            .map(|thread| {
                let root = directory.path().to_path_buf();
                std::thread::spawn(move || {
                    for round in 0..40 {
                        let script = root.join(format!("script-{thread}-{round}"));
                        executable(&script, &format!("#!/bin/sh\necho {thread}-{round}\n"));
                        let output = Command::new(&script).output().unwrap_or_else(|error| {
                            panic!("starting {}: {error}", script.display())
                        });
                        assert_eq!(out(&output), format!("{thread}-{round}\n"));
                    }
                })
            })
            .collect();
        let results: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for spawner in spawners {
            spawner.join().unwrap();
        }
        for result in results {
            result.unwrap();
        }
    }

    /// The binary under test is copied once per process: same-filesystem installs link that
    /// one copy, which holds exactly the built bytes, keeps its mode and starts.
    #[test]
    fn the_binary_under_test_is_copied_once_per_process() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // TMPDIR may be a different mount from cargo's target (issue #349).
        let directory = tempfile::tempdir_in(private_af().parent().unwrap()).unwrap();
        let (first, second) = (directory.path().join("one"), directory.path().join("two"));
        install_private_af(&first);
        install_private_af(&second);
        assert_eq!(private_af(), private_af());
        let copy = std::fs::metadata(private_af()).unwrap();
        for installed in [&first, &second] {
            let metadata = std::fs::metadata(installed).unwrap();
            assert_eq!((metadata.dev(), metadata.ino()), (copy.dev(), copy.ino()));
            assert_eq!(metadata.permissions().mode() & 0o111, 0o111);
            assert_installed_binary(installed);
            eprintln!(
                "hard-link install: private=({},{}) installed=({},{})",
                copy.dev(),
                copy.ino(),
                metadata.dev(),
                metadata.ino()
            );
        }
        let held = std::fs::metadata(af_binary()).unwrap();
        assert_ne!(
            (copy.dev(), copy.ino()),
            (held.dev(), held.ino()),
            "the private copy is not the file cargo built"
        );
    }

    /// Force the supported link-refusal route on every platform, through the same installer
    /// and intentional child copy as a real cross-device destination.
    #[test]
    fn the_binary_under_test_is_copied_when_a_hard_link_is_refused() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir_in(private_af().parent().unwrap()).unwrap();
        let installed = directory.path().join("af");
        let mut attempted = false;
        install_private_af_with_link(&installed, |source, destination| {
            assert_eq!(source, private_af());
            assert_eq!(destination, installed);
            attempted = true;
            Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
        });
        assert!(attempted, "the installer must attempt the refused link");
        let copy = std::fs::metadata(&installed).unwrap();
        for source in [private_af(), af_binary()] {
            let metadata = std::fs::metadata(source).unwrap();
            assert_ne!(
                (copy.dev(), copy.ino()),
                (metadata.dev(), metadata.ino()),
                "the fallback copy is isolated from {}",
                source.display()
            );
            eprintln!(
                "forced CrossesDevices fallback: source=({},{}) installed=({},{})",
                metadata.dev(),
                metadata.ino(),
                copy.dev(),
                copy.ino()
            );
        }
        assert_installed_binary(&installed);
    }

    fn assert_installed_binary(installed: &Path) {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::read(installed).unwrap(),
            std::fs::read(af_binary()).unwrap()
        );
        let mode = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(installed), mode(private_af()));
        assert_eq!(mode(installed), mode(af_binary()));
        assert_eq!(mode(installed) & 0o111, 0o111);
        let output = Command::new(installed)
            .envs(private_home_env())
            .env("AF_SELF_OFFLINE", "1")
            .arg("--version")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", err(&output));
        assert_eq!(out(&output).trim(), format!("af {VERSION}"));
    }

    #[test]
    fn verified_runtime_override_ignores_decoy_at_compile_time_fallback() {
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let owned = dir.path().join(executables::DIRECTORY);
        std::fs::create_dir_all(&owned).unwrap();
        let decoy = dir.path().join("old-build/debug/af");
        let relocated = dir.path().join("relocated/bin/af");
        write(&decoy, "#!/bin/sh\necho DECOY\nexit 99\n");
        write(&relocated, "#!/bin/sh\necho VERIFIED\n");
        std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&relocated, std::fs::Permissions::from_mode(0o755)).unwrap();
        let expected_sha = sha256_hex(&std::fs::read(&relocated).unwrap());
        let held = executables::held_or_verified_override_in(
            &owned,
            &decoy,
            Some(relocated.as_os_str()),
            Some(OsStr::new(&expected_sha)),
        );
        assert_eq!(executables::sha256_file_hex(&held), expected_sha);
        let output = Command::new(&held).output().unwrap();
        assert!(output.status.success(), "{}", err(&output));
        assert_eq!(out(&output), "VERIFIED\n");
    }
}
