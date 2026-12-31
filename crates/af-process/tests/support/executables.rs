//! The executables integration tests start, owned by one coordination boundary shared by every
//! crate whose tests build or launch a workspace output (ADR-0173, ADR-0174).
//!
//! Cargo's uplifted paths (`<target>/<profile>/examples/<name>`, `<target>/<profile>/<bin>`) are
//! cargo's, not a test's. Every build, fresh or not, puts a root unit there again unless the path
//! already is the very file of its `deps` output: it removes the old file, then links or copies
//! the new one, and on macOS it always copies. So a test process that builds an output replaces
//! the path any other test process, of this crate or another, is about to start. Nextest runs
//! every test in its own process, and `af-process`, `af-runtime` and `af` tests all run
//! in one gate.
//!
//! The boundary is one directory per profile, [`DIRECTORY`], with one lock file:
//!
//! - **A builder** ([`built`]) builds under the exclusive lock and, still under it, copies the
//!   uplifted output into a snapshot named by its bytes, renamed into place only after the copy
//!   is verified against them; a name that already holds exactly those bytes is reused.
//! - **A launcher of an output cargo built before the tests** ([`held`]), such as `af` tests'
//!   `CARGO_BIN_EXE_af`, takes the lock shared, so no builder is between its removal and its
//!   copy, and links the file it finds.
//! - **Either way** the path returned is this process's own hard link to the verified snapshot
//!   or the held file, named by those bytes or that file and by its process. No build, and no other process, moves or rewrites it,
//!   and a test starts only that path. A link whose process has exited is removed by the next
//!   process that takes the lock, and a snapshot no longer current is removed by the next build
//!   of its output; a process still running keeps its own link, so its inode stays.
//!
//! A test binary started without cargo (copied into a container, say) builds nothing and uses the
//! example or binary beside it as built.

#![allow(dead_code)]

use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where every test process of every crate keeps the lock and the snapshots, beside the
/// profile's `examples`.
pub const DIRECTORY: &str = "af-test-executables";

/// Explicit runtime executable path override for relocated test archives and exact-payload
/// qualification. Must always be paired with [`TEST_BIN_SHA256_ENV`].
pub const TEST_BIN_ENV: &str = "AF_TEST_BIN";

/// Expected lowercase hex SHA-256 digest (optional `sha256:` prefix) for [`TEST_BIN_ENV`].
pub const TEST_BIN_SHA256_ENV: &str = "AF_TEST_BIN_SHA256";

/// The profile directory this test binary was built into: `<target>[/<triple>]/<profile>`.
pub fn profile() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().and_then(Path::parent).unwrap().to_path_buf()
}

/// The coordination directory of `profile`, created if it is missing.
pub fn directory(profile: &Path) -> PathBuf {
    let owned = profile.join(DIRECTORY);
    if !owned.is_dir() {
        let status = Command::new("/bin/sh")
            .args([
                "-c",
                "umask 077; exec /bin/mkdir -p \"$1\"",
                "fixture-mkdir",
            ])
            .arg(&owned)
            .status()
            .unwrap();
        assert!(status.success(), "creating {}: {status}", owned.display());
    }
    owned
}

/// Cargo's uplifted path of `name` (`--example` or `--bin` as `kind`) in `profile`.
pub fn uplifted(profile: &Path, kind: &str, name: &str) -> PathBuf {
    match kind {
        "--example" => profile.join("examples").join(name),
        "--bin" => profile.join(name),
        other => panic!("unknown cargo target kind {other}"),
    }
}

/// The cargo that built this test, if it can build again.
fn cargo() -> Option<PathBuf> {
    std::env::var_os("CARGO")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(env!("CARGO"))).filter(|cargo| cargo.is_file()))
}

/// The manifest of the workspace crate `package`, resolved at run time first: under `[warm]` a
/// cached test binary may have been compiled in an earlier, destroyed sandbox (ADR-0131), whose
/// root `AF_WORKSPACE_ROOT` replaces.
pub fn manifest(package: &str) -> PathBuf {
    let crates = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(|root| PathBuf::from(root).join("crates"))
        .or_else(|| std::env::var_os("CARGO_MANIFEST_DIR").map(|own| PathBuf::from(own).join("..")))
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
    crates.join(package).join("Cargo.toml")
}

/// Build `name` (`--example` or `--bin` as `kind`) of the workspace crate `package` into this
/// test's own target directory and profile, with the workspace's feature resolution (after a
/// whole-workspace build that is a fingerprint check, never a second, different binary,
/// ADR-0167), and return this process's own link to its verified snapshot. `triple` is the
/// relative triple directory the including crate's `build.rs` recorded.
pub fn built(kind: &str, name: &str, package: &str, triple: &str) -> PathBuf {
    built_with_features(kind, name, package, triple, &[])
}

/// [`built`] with the workspace's feature resolution plus `features` (`package/feature`), as a
/// laboratory calibration or diagnostic build compiles it. The snapshot is named by its bytes,
/// so it never stands in for the default build of the same output.
pub fn built_with_features(
    kind: &str,
    name: &str,
    package: &str,
    triple: &str,
    features: &[&str],
) -> PathBuf {
    let profile = profile();
    let path = uplifted(&profile, kind, name);
    let Some(cargo) = cargo() else {
        assert!(
            path.is_file(),
            "{} is missing and no cargo can build it: `cargo build {kind} {name}`",
            path.display()
        );
        return path;
    };
    let owned = directory(&profile);
    // Held until this process's link exists: no other process of any crate builds meanwhile.
    let _lock = exclusive(&owned.join("lock"));
    let (target, triple) = layout(&profile, triple);
    let mut build = Command::new(cargo);
    build
        .args(["build", "--locked", "--offline", "--quiet", "--workspace"])
        .args([kind, name, "--manifest-path"])
        .arg(manifest(package))
        .arg("--target-dir")
        .arg(target)
        .arg("--profile")
        .arg(match profile.file_name().and_then(|name| name.to_str()) {
            Some("debug") => "dev",
            Some(name) => name,
            None => panic!("{} has no profile name", profile.display()),
        });
    if let Some(triple) = triple {
        build.arg("--target").arg(triple);
    }
    if !features.is_empty() {
        build.arg("--features").arg(features.join(","));
    }
    let output = build.output().unwrap();
    assert!(
        output.status.success(),
        "building {kind} {name} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(path.is_file(), "{} was not built", path.display());
    let current = snapshot(&path, &owned);
    prune_snapshots(&owned, name, &current);
    prune_links(&owned);
    link(&current, &owned)
}

/// This process's own link to `path`, an output cargo built before the tests ran and no test of
/// this crate builds, taken while no builder holds the boundary.
pub fn held(path: &Path) -> PathBuf {
    held_in(&directory(&profile()), path)
}

/// [`held`] in the coordination directory `owned`.
pub fn held_in(owned: &Path, path: &Path) -> PathBuf {
    let _lock = shared(&owned.join("lock"));
    assert!(path.is_file(), "{} was not built", path.display());
    prune_links(owned);
    link(path, owned)
}

/// Resolve [`TEST_BIN_ENV`] + [`TEST_BIN_SHA256_ENV`] when set, failing closed on any partial,
/// relative, or malformed override; otherwise fall back to [`held`] on `fallback`.
pub fn held_or_verified_override(fallback: &Path) -> PathBuf {
    let bin_var = std::env::var_os(TEST_BIN_ENV);
    let sha_var = std::env::var_os(TEST_BIN_SHA256_ENV);
    held_or_verified_override_in(
        &directory(&profile()),
        fallback,
        bin_var.as_deref(),
        sha_var.as_deref(),
    )
}

/// [`held_or_verified_override`] in an explicit coordination directory `owned` with explicit
/// environment values (for deterministic relocation and decoy tests).
pub fn held_or_verified_override_in(
    owned: &Path,
    fallback: &Path,
    bin_var: Option<&OsStr>,
    sha_var: Option<&OsStr>,
) -> PathBuf {
    match verified_runtime_override(bin_var, sha_var) {
        Some((override_path, expected_sha256)) => {
            held_verified(owned, &override_path, &expected_sha256)
        }
        None => held_in(owned, fallback),
    }
}

/// Parse and validate an explicit runtime executable override (`AF_TEST_BIN` +
/// `AF_TEST_BIN_SHA256`). Returns `None` only when both variables are unset.
pub fn verified_runtime_override(
    bin_var: Option<&OsStr>,
    sha_var: Option<&OsStr>,
) -> Option<(PathBuf, String)> {
    match (bin_var, sha_var) {
        (None, None) => None,
        (Some(bin), Some(sha)) => {
            assert!(
                !bin.is_empty(),
                "{TEST_BIN_ENV} must not be empty when {TEST_BIN_SHA256_ENV} is set"
            );
            let path = PathBuf::from(bin);
            assert!(
                path.is_absolute(),
                "{TEST_BIN_ENV} must be an absolute path, got {}",
                path.display()
            );
            let sha_str = sha.to_str().unwrap_or_else(|| {
                panic!("{TEST_BIN_SHA256_ENV} must be valid UTF-8");
            });
            let expected = normalize_sha256_hex(sha_str)
                .unwrap_or_else(|error| panic!("invalid {TEST_BIN_SHA256_ENV}: {error}"));
            Some((path, expected))
        }
        (Some(_), None) => {
            panic!("{TEST_BIN_ENV} is set without required {TEST_BIN_SHA256_ENV}");
        }
        (None, Some(_)) => {
            panic!("{TEST_BIN_SHA256_ENV} is set without required {TEST_BIN_ENV}");
        }
    }
}

/// Normalize a lowercase 64-character hex SHA-256 string (with optional `sha256:` prefix).
pub fn normalize_sha256_hex(raw: &str) -> Result<String, String> {
    let trimmed = raw.strip_prefix("sha256:").unwrap_or(raw);
    if trimmed.len() != 64
        || !trimmed
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(format!(
            "expected 64 lowercase hex characters (optional sha256: prefix), got {raw:?}"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Acquire this process's own held link (or cross-device verified snapshot) for `path` inside
/// `owned` under the shared coordination lock, then verify that the held inode's bytes match
/// `expected_sha256` before returning it. Any mismatch removes the held link and panics.
pub fn held_verified(owned: &Path, path: &Path, expected_sha256: &str) -> PathBuf {
    let expected = normalize_sha256_hex(expected_sha256)
        .unwrap_or_else(|error| panic!("invalid expected SHA-256: {error}"));
    let _lock = shared(&owned.join("lock"));
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|error| {
        panic!(
            "verified executable {} cannot be resolved: {error}",
            path.display()
        )
    });
    assert!(
        resolved.is_file(),
        "verified executable {} is not a regular file",
        resolved.display()
    );
    prune_links(owned);
    let held_path = link(&resolved, owned);
    let actual = sha256_file_hex(&held_path);
    if actual != expected {
        let _ = std::fs::remove_file(&held_path);
        panic!(
            "verified executable {} digest mismatch: expected {expected}, actual {actual}",
            path.display()
        );
    }
    held_path
}

/// Stream-hash a file with FIPS 180-4 SHA-256 and return lowercase hex.
///
/// Prefers the OS's optimized native SHA-256 utility (hardware-accelerated on modern CPUs) so
/// relocated debug test binaries (~250 MiB) verify in ~0.1s per nextest process instead of ~12s
/// in unoptimized (`opt-level = 0`) test-binary Rust, falling back to the built-in pure-Rust
/// implementation when unavailable.
pub fn sha256_file_hex(path: &Path) -> String {
    if let Some(digest) = native_sha256_file_hex(path) {
        return digest;
    }
    let mut file = std::fs::File::open(path).unwrap_or_else(|error| {
        panic!(
            "opening {} for SHA-256 verification: {error}",
            path.display()
        )
    });
    let mut state = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).unwrap_or_else(|error| {
            panic!(
                "reading {} for SHA-256 verification: {error}",
                path.display()
            )
        });
        if count == 0 {
            break;
        }
        state.update(&buffer[..count]);
    }
    encode_hex(&state.finalize())
}

fn native_sha256_file_hex(path: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("/usr/bin/shasum", &["-a", "256", "--"])];
    #[cfg(not(target_os = "macos"))]
    let candidates: &[(&str, &[&str])] = &[
        ("/usr/bin/sha256sum", &["--"]),
        ("/bin/sha256sum", &["--"]),
        ("/usr/bin/shasum", &["-a", "256", "--"]),
    ];
    for &(program, args) in candidates {
        if !Path::new(program).is_file() {
            continue;
        }
        let output = Command::new(program).args(args).arg(path).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = std::str::from_utf8(&output.stdout).ok()?;
        let token = stdout.split_whitespace().next()?.trim_start_matches('\\');
        return normalize_sha256_hex(token).ok();
    }
    None
}

/// Hash in-memory bytes with FIPS 180-4 SHA-256 and return lowercase hex.
pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut state = Sha256::new();
    state.update(bytes);
    encode_hex(&state.finalize())
}

fn encode_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buffer: [0; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u64);
        if self.buffer_len > 0 {
            let take = input.len().min(64 - self.buffer_len);
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&input[..take]);
            self.buffer_len += take;
            input = &input[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while input.len() >= 64 {
            let mut block = [0_u8; 64];
            block.copy_from_slice(&input[..64]);
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buffer_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = [0_u8; 32];
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0_u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &word) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// An exclusive advisory lock on `path`, held until the returned value is dropped.
pub fn exclusive(path: &Path) -> nix::fcntl::Flock<std::fs::File> {
    lock(path, nix::fcntl::FlockArg::LockExclusive)
}

/// A shared advisory lock on `path`, held until the returned value is dropped.
pub fn shared(path: &Path) -> nix::fcntl::Flock<std::fs::File> {
    lock(path, nix::fcntl::FlockArg::LockShared)
}

fn lock(path: &Path, kind: nix::fcntl::FlockArg) -> nix::fcntl::Flock<std::fs::File> {
    // Initialize lock files with owner access even under a restrictive test umask.
    if !path.exists() {
        let status = Command::new("/bin/sh")
            .args([
                "-c",
                "umask 077; exec /usr/bin/touch \"$1\"",
                "fixture-lock",
            ])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "creating {}: {status}", path.display());
    }
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    nix::fcntl::Flock::lock(file, kind)
        .map_err(|(_, errno)| errno)
        .unwrap()
}

/// A copy of `built` in `directory`, named by its bytes. Only a builder writes there, by renaming
/// a verified copy into place, and a name that already holds exactly these bytes is used as it
/// is, so a later build never moves or rewrites a snapshot.
pub fn snapshot(built: &Path, directory: &Path) -> PathBuf {
    let bytes = std::fs::read(built).unwrap();
    let name = built.file_name().and_then(|name| name.to_str()).unwrap();
    let owned = directory.join(format!("{name}-{:016x}-{}", fnv1a(&bytes), bytes.len()));
    if std::fs::read(&owned).is_ok_and(|held| held == bytes) {
        return owned;
    }
    let staging = directory.join(format!(".staging-{name}-{}", std::process::id()));
    let _ = std::fs::remove_file(&staging);
    // A copy keeps the executable mode; on macOS it is the clone cargo itself makes.
    std::fs::copy(built, &staging).unwrap();
    assert!(
        std::fs::read(&staging).unwrap() == bytes,
        "{} changed while it was copied",
        built.display()
    );
    std::fs::rename(&staging, &owned).unwrap();
    owned
}

/// This process's hard link to `file` in `directory`: the same inode, so the same bytes, whatever
/// later replaces the name it came from. A snapshot's link is `<snapshot>.<pid>`, so other bytes
/// are another link; a held file's is `<name>-held-<device>-<inode>.<pid>`. A filesystem without
/// hard links gets a verified snapshot instead.
pub fn link(file: &Path, directory: &Path) -> PathBuf {
    let name = file.file_name().and_then(|name| name.to_str()).unwrap();
    let (device, inode) = identity(file).unwrap();
    let label = if file.parent() == Some(directory) {
        name.to_owned()
    } else {
        format!("{name}-held-{device:x}-{inode:x}")
    };
    let mine = directory.join(format!("{label}.{}", std::process::id()));
    if identity(&mine) == Some((device, inode)) {
        return mine;
    }
    let _ = std::fs::remove_file(&mine);
    if std::fs::hard_link(file, &mine).is_err() {
        return snapshot(file, directory);
    }
    assert_eq!(
        identity(&mine),
        Some((device, inode)),
        "{} is not the file it links",
        mine.display()
    );
    mine
}

const PRIVATE_STAGING: &str = "af-private-";

pub fn private_staging_prefix() -> String {
    format!("{PRIVATE_STAGING}{}-", std::process::id())
}

/// Remove links and private executable staging left by processes that have exited.
/// A live process, or one whose number was reused, keeps its entries.
pub fn prune_links(directory: &Path) {
    for entry in std::fs::read_dir(directory).unwrap().flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let owner = name
                .strip_prefix(PRIVATE_STAGING)
                .and_then(|suffix| suffix.split_once('-'))
                .filter(|(_, random)| {
                    !random.is_empty() && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
                .and_then(|(pid, _)| pid.parse::<i32>().ok());
            if owner.is_some_and(|pid| pid > 0 && !alive(pid)) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
            continue;
        }
        let Some(pid) = name
            .rsplit_once('.')
            .and_then(|(_, pid)| pid.parse::<i32>().ok())
        else {
            continue;
        };
        if pid > 0 && !alive(pid) {
            // Another launcher may remove the same link first.
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Remove the snapshots of `name` other than `current`. No test starts a snapshot itself, only
/// its own link, which keeps the inode however its snapshot name is removed. Only a builder,
/// under the exclusive lock, calls this.
pub fn prune_snapshots(directory: &Path, name: &str, current: &Path) {
    let prefix = format!("{name}-");
    for entry in std::fs::read_dir(directory).unwrap().flatten() {
        let path = entry.path();
        let file = entry.file_name();
        let Some(file) = file.to_str() else { continue };
        let snapshot_of_name = file
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split_once('-'))
            .is_some_and(|(hash, length)| {
                hash.len() == 16
                    && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && !length.is_empty()
                    && length.bytes().all(|byte| byte.is_ascii_digit())
            });
        if snapshot_of_name && path != current {
            std::fs::remove_file(&path).unwrap();
        }
    }
}

fn alive(pid: i32) -> bool {
    !matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

/// 64-bit FNV-1a: a snapshot's name, never its verification (the bytes are compared).
pub fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A file's identity, its device and inode, if it exists.
pub fn identity(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

/// The target directory and explicit triple of a profile directory, from the triple directory
/// cargo's own layout recorded at build time (`build.rs`): empty for `<target>/<profile>`, the
/// triple for `<target>/<triple>/<profile>`. No marker file or directory name decides it, so a
/// precreated, cache-restored or nested target directory resolves like a fresh one (ADR-0168).
pub fn layout<'a>(profile: &'a Path, triple: &'a str) -> (&'a Path, Option<&'a str>) {
    let above = profile.parent().unwrap();
    if triple.is_empty() {
        return (above, None);
    }
    assert_eq!(
        above.file_name().and_then(|name| name.to_str()),
        Some(triple),
        "{} is not below the {triple} layout cargo built",
        profile.display()
    );
    (above.parent().unwrap(), Some(triple))
}
