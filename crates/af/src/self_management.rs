//! `af self`: the binary managing itself, and the dispatch that honours a project's pin.
//!
//! Layout: every installed version under `$XDG_DATA_HOME/af/versions/<v>/` with a receipt; the
//! default is the `$XDG_BIN_HOME/af` symlink; activation history and the pinned projects this
//! machine has seen in `$XDG_STATE_HOME/af/self.toml`; the cached release check in
//! `$XDG_CACHE_HOME/af/self/latest.toml`. Releases come from a `ReleaseSource`: GitHub, anonymously
//! over HTTPS with `curl` and through `gh` only when that is refused (a repository that is not
//! public; no token stored), or a local directory (`AF_RELEASE_SOURCE`, the second implementation
//! and the test double).
//!
//! What binds bytes: the release's `SHA256SUMS`, which every release signs with the key embedded
//! at build time, and under a project lock also the digest the lock records for this target: an
//! install from a lock needs both. A pin without a digest for this target is never installed on
//! demand, and one that is not installed is installed on demand only as `[self] install_pins`
//! says: after a terminal confirmation (`ask`, the default), always, or never. A nightly
//! (`[self] channel = "nightly"`, ADR-0267) is bound by its `SHA256SUMS` signed with the separate
//! nightly key alone, and is never pinned.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{BufRead as _, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use af_pipeline_config::lock::AfPin;
use clap::CommandFactory as _;
use clap_complete::engine::CompletionCandidate;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::{Af, Shell};
use crate::config::{self, AutoUpdate, Channel, InstallPins, SelfPolicy};

mod active_work;
mod transition_lock;

#[cfg(test)]
pub(crate) use transition_lock::acquire_shared_admission_for_exe;
pub(crate) use transition_lock::{
    TransitionGuard, acquire_shared_admission, acquire_shared_admission_current,
    acquire_shared_admission_with_paths, command_mutates_store,
};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const TARGET: &str = env!("AF_TARGET");
pub(crate) const COMMIT: &str = env!("AF_GIT_COMMIT");
/// The minisign public key the release job signs `SHA256SUMS` with, embedded at build time from
/// `crates/af/keys/release.pub`. Empty in a build without the file (a source build).
const RELEASE_KEY: &str = env!("AF_RELEASE_KEY");
/// The minisign public key the nightly build signs a nightly's `SHA256SUMS` with, embedded at
/// build time from `crates/af/keys/nightly.pub`: a key of its own, never the release key
/// (ADR-0267). Empty in a build without the file, which refuses the nightly channel.
const NIGHTLY_KEY: &str = env!("AF_NIGHTLY_KEY");
/// The oldest release `af self` activates, installs or dispatches to: the first whose
/// `SHA256SUMS` is signed. Anything older is never made the default and never dispatched to.
const OLDEST_SUPPORTED: &str = "0.8.0";
const OFFLINE_ENV: &str = "AF_SELF_OFFLINE";
const DISPATCHED_ENV: &str = "AF_DISPATCHED_FROM";
const VERSION_ENV: &str = "AF_VERSION";
const SOURCE_ENV: &str = "AF_RELEASE_SOURCE";
const KEY_ENV: &str = "AF_RELEASE_KEY";
const NIGHTLY_KEY_ENV: &str = "AF_NIGHTLY_KEY";
/// Pinned projects remembered for `remove` and `prune`; the oldest entries age out.
const MAX_SEEN_PINS: usize = 64;

/// The version `af --version`, `af self update` on the nightly channel and `af self status` take
/// the running af for: [`VERSION`]. A debug build reads `AF_TEST_RUNNING_VERSION` in its place, so
/// a fixture can publish the binary under test as a nightly and run the nightly it activated as
/// that nightly runs (ADR-0267); a release binary never reads it.
fn running_version() -> &'static str {
    #[cfg(debug_assertions)]
    {
        static RUNNING: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        if let Some(version) = RUNNING.get_or_init(|| {
            std::env::var("AF_TEST_RUNNING_VERSION")
                .ok()
                .filter(|version| !version.is_empty())
        }) {
            return version;
        }
    }
    VERSION
}

// ------------------------------------------------------------------------------------------
// records

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Receipt {
    pub(crate) version: String,
    pub(crate) target: String,
    pub(crate) source: String,
    pub(crate) asset: String,
    pub(crate) sha256: String,
    /// `lock+signature` (matched both the project lock's digest and a signed `SHA256SUMS`),
    /// `minisign` (a signed `SHA256SUMS`), or `sha256sums` (the checksum alone: a build without a
    /// release key, or `install.sh` under `AF_INSTALL_ALLOW_UNSIGNED=1`; `lock+sha256sums` when
    /// such a build installs from a lock).
    pub(crate) verified_by: String,
    pub(crate) installed_at: String,
    /// A nightly's tag (`nightly-YYYY.MM.DD`), its channel (`nightly`) and the commit its binary
    /// reported; a release's receipt has none of the three (ADR-0267).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) commit: Option<String>,
}

impl Receipt {
    /// The receipt as `af/self-status@3` shows it: the fields every receipt has. A nightly's tag
    /// follows from its version, and its commit is the status's own `commit`.
    fn status_view(self) -> Receipt {
        Receipt {
            tag: None,
            channel: None,
            commit: None,
            ..self
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SelfState {
    #[serde(default)]
    activations: Vec<Activation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_check: Option<String>,
    /// Every project lock dispatch has honoured on this machine, so `remove` and `prune` keep
    /// the versions those projects still pin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pins: Vec<SeenPin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Activation {
    version: String,
    at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SeenPin {
    lock: PathBuf,
    version: String,
    seen: String,
}

/// The cached release check's shape (`schemas/self-check-v4.json`). Version 4 adds the nightly
/// channel, whose `latest` is a nightly's tag (ADR-0267); a cache an earlier release wrote, of
/// any version, is not read: a machine with one is due a check, which writes this one
/// (ADR-0145).
const CHECK_CACHE_SCHEMA: &str = "af/self-check@4";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckCache {
    schema: String,
    /// When a check last answered: the release source listed its releases.
    #[serde(default)]
    checked_at_epoch: u64,
    /// When a check was last attempted, answered or not: `check_every` counts from it, so an
    /// outage costs one query per `check_every`.
    #[serde(default)]
    attempted_at_epoch: u64,
    /// Why the last attempt failed; none once one succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
    /// The newest release on the configured channel: its version, or on the nightly channel the
    /// newest nightly's tag, whose version only its binary says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest: Option<String>,
    /// The newest pre-release, asked for whatever the channel while the running af is a
    /// pre-release or the channel is `rc`: a pre-release user hears of the next one. Never a
    /// nightly, and never recorded on the nightly channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_prerelease: Option<String>,
    #[serde(default)]
    channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_updated: Option<AutoUpdated>,
}

impl Default for CheckCache {
    fn default() -> Self {
        CheckCache {
            schema: CHECK_CACHE_SCHEMA.to_string(),
            checked_at_epoch: 0,
            attempted_at_epoch: 0,
            last_error: None,
            latest: None,
            latest_prerelease: None,
            channel: String::new(),
            auto_updated: None,
        }
    }
}

/// The bound on what a cache records of a failure, in bytes: one line of a status.
const MAX_CHECK_ERROR_BYTES: usize = 512;

/// A failure as the cache records it: one line, at most [`MAX_CHECK_ERROR_BYTES`].
fn check_error(error: &str) -> String {
    let line: String = error
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let mut end = line.len().min(MAX_CHECK_ERROR_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].to_string()
}

/// A default a background check activated, for the one notice that announces it: bound to the
/// [`DefaultMark`] that activation left, so any activation since, even an update back to `to`
/// after a rollback, makes it stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoUpdated {
    from: String,
    to: String,
    default: DefaultMark,
}

// ------------------------------------------------------------------------------------------
// paths

pub(crate) struct Paths {
    pub(crate) versions: PathBuf,
    pub(crate) bin: PathBuf,
    pub(crate) state_file: PathBuf,
    pub(crate) cache_file: PathBuf,
}

pub(crate) fn paths() -> Result<Paths, String> {
    Ok(Paths {
        versions: config::data_home()?.join("af/versions"),
        bin: config::bin_home()?.join("af"),
        state_file: config::state_home()?.join("af/self.toml"),
        cache_file: config::cache_home()?.join("af/self/latest.toml"),
    })
}

fn version_dir(paths: &Paths, version: &str) -> PathBuf {
    paths.versions.join(version)
}

fn version_binary(paths: &Paths, version: &str) -> PathBuf {
    version_dir(paths, version).join("af")
}

fn read_receipt(paths: &Paths, version: &str) -> Option<Receipt> {
    let text = std::fs::read_to_string(version_dir(paths, version).join("receipt.toml")).ok()?;
    toml::from_str(&text).ok()
}

/// The one predicate for "af `version` is installed": the binary is a file and beside it sits a
/// receipt that names this version and this target. A bare binary someone dropped into the
/// directory is not installed; dispatch, activation, listing, and pruning all ask this.
fn installed(paths: &Paths, version: &str) -> Option<PathBuf> {
    let binary = version_binary(paths, version);
    if !binary.is_file() {
        return None;
    }
    let receipt = read_receipt(paths, version)?;
    (receipt.version == version && receipt.target == TARGET).then_some(binary)
}

fn installed_versions(paths: &Paths) -> Vec<Version> {
    let Ok(entries) = std::fs::read_dir(&paths.versions) else {
        return Vec::new();
    };
    let mut versions: Vec<Version> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| installed(paths, name).is_some())
        .filter_map(|name| Version::parse(&name).ok())
        .collect();
    versions.sort();
    versions
}

fn default_version(paths: &Paths) -> Option<String> {
    let target = std::fs::read_link(&paths.bin).ok()?;
    let target = if target.is_absolute() {
        target
    } else {
        paths.bin.parent()?.join(target)
    };
    let canonical_versions = std::fs::canonicalize(&paths.versions).ok()?;
    let canonical = std::fs::canonicalize(&target).ok()?;
    let relative = canonical.strip_prefix(&canonical_versions).ok()?;
    relative
        .components()
        .next()
        .and_then(|component| component.as_os_str().to_str().map(str::to_string))
}

fn running_binary_is(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(running) = std::env::current_exe().and_then(std::fs::metadata) else {
        return false;
    };
    let Ok(candidate) = std::fs::metadata(path) else {
        return false;
    };
    running.dev() == candidate.dev() && running.ino() == candidate.ino()
}

/// One installed version as the Storage Budget sees it (ADR-0144): its directory, when it was
/// installed (its receipt's modification time), and why it may never be evicted — the
/// default, a pin some project on this machine still holds, or the running binary.
pub(crate) struct InstalledVersion {
    pub(crate) directory: PathBuf,
    pub(crate) installed_unix_ms: u64,
    pub(crate) protected: Option<&'static str>,
}

pub(crate) fn installed_for_storage(
    paths: &Paths,
    root: &Path,
    admission: bool,
) -> Result<Vec<InstalledVersion>, String> {
    use std::io::ErrorKind::NotFound;

    let reading = |error| format!("reading {}: {error}", root.display());
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == NotFound => return Ok(Vec::new()),
        Err(error) => return Err(reading(error)),
    };
    let current = root == paths.versions;
    let protection_context = (current && !admission).then(|| {
        (
            default_version(paths),
            pinned_everywhere(paths),
            !active_work::scan_active_work(paths).is_empty(),
        )
    });
    let mut versions = Vec::new();
    for entry in entries {
        let entry = entry.map_err(reading)?;
        let name = entry.file_name();
        let Some(version) = name.to_str() else {
            continue;
        };
        let staging = staging_name(version);
        if (!staging && Version::parse(version).is_err())
            || !entry.file_type().map_err(reading)?.is_dir()
        {
            continue;
        }
        let directory = entry.path();
        // A staging directory's bytes count until it is gone. It need not have a receipt yet.
        let installed_unix_ms = if staging {
            if admission {
                0
            } else {
                modified_unix_ms(&directory)
            }
        } else {
            let receipt_path = directory.join("receipt.toml");
            let bytes = match af_store::local_fs::read_bounded(&receipt_path, 64 * 1024) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == NotFound => continue,
                Err(error) => return Err(format!("reading {}: {error}", receipt_path.display())),
            };
            let receipt = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| toml::from_str::<Receipt>(text).ok())
                .ok_or_else(|| format!("invalid install receipt at {}", receipt_path.display()))?;
            if receipt.version != version || receipt.target != TARGET {
                continue;
            }
            let binary = directory.join("af");
            match std::fs::metadata(&binary) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => continue,
                Err(error) if error.kind() == NotFound => continue,
                Err(error) => return Err(format!("inspecting {}: {error}", binary.display())),
            }
            if admission {
                0
            } else {
                modified_unix_ms(&receipt_path)
            }
        };
        let protected = if !current {
            // The alternate XDG data root does not identify its activation link or pin state.
            Some("an installation under another data root")
        } else if staging {
            (!admission && staging_in_use(&directory)).then_some(STAGING_IN_USE)
        } else {
            protection_context
                .as_ref()
                .and_then(|(default, pinned, active_blocks)| {
                    protection(paths, default.as_deref(), pinned, version).or_else(|| {
                        (*active_blocks).then_some(
                            "blocked while unfinished work, foreign-writer state, or unreadable Store(s) exist",
                        )
                    })
                })
        };
        versions.push(InstalledVersion {
            directory,
            installed_unix_ms,
            protected,
        });
    }
    Ok(versions)
}

fn modified_unix_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX))
}

const STAGING_IN_USE: &str = "staged by a running installer";

/// Whether `name` is a staging directory's: `.<version>.<pid>`, as [`begin_staging`] names it.
fn staging_name(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|rest| rest.rsplit_once('.'))
        .is_some_and(|(version, pid)| {
            !pid.is_empty()
                && pid.bytes().all(|byte| byte.is_ascii_digit())
                && Version::parse(version).is_ok()
        })
}

/// Every staging directory under the versions, a link never counted as one.
fn staging_dirs(paths: &Paths) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(&paths.versions) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_str().is_some_and(staging_name))
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    dirs
}

/// Whether an installer may still own the staging directory `dir`. `af` holds its directory
/// locked for as long as it runs, and the kernel releases the lock when it dies; `install.sh`
/// takes no lock, so the process its name carries must be gone too. Whatever cannot be asked
/// about — the lock, or the process (another user's, or a reused id) — is taken to be in use,
/// never assumed abandoned.
fn staging_in_use(dir: &Path) -> bool {
    let Ok(handle) = std::fs::File::open(dir) else {
        return true;
    };
    if rustix::fs::flock(
        &handle,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .is_err()
    {
        return true;
    }
    let Some(pid) = dir
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.rsplit_once('.'))
        .and_then(|(_, pid)| pid.parse::<i32>().ok())
        .filter(|pid| *pid > 0)
    else {
        return true;
    };
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) != Err(nix::errno::Errno::ESRCH)
}

/// Remove the staging directories killed installers left. Under the versions lock: a live
/// installer creates and locks its directory under it, so one unlocked here has no owner.
fn recover_abandoned_staging(paths: &Paths) {
    for dir in staging_dirs(paths) {
        if !staging_in_use(&dir) && config::protect_wake_authority(&dir).is_ok() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Why `version` may never be evicted: the default, a pin some project on this machine still
/// holds, or the running binary.
fn protection(
    paths: &Paths,
    default: Option<&str>,
    pinned: &BTreeSet<String>,
    version: &str,
) -> Option<&'static str> {
    if default == Some(version) {
        Some("the default version")
    } else if pinned.contains(version) {
        Some("pinned by a project")
    } else if running_binary_is(&version_binary(paths, version)) {
        Some("the running binary")
    } else {
        None
    }
}

/// Why `version` may not be removed now, read afresh: for the Storage Budget immediately before
/// it removes an installed version or a staging directory, under
/// [`try_lock_transition_for_storage`] + [`try_lock_versions`].
pub(crate) fn protected_now(paths: &Paths, version: &str) -> Option<&'static str> {
    if staging_name(version) {
        return staging_in_use(&paths.versions.join(version)).then_some(STAGING_IN_USE);
    }
    if let Some(why) = protection(
        paths,
        default_version(paths).as_deref(),
        &pinned_everywhere_locked(paths),
        version,
    ) {
        return Some(why);
    }
    if !active_work::scan_active_work(paths).is_empty() {
        return Some(
            "blocked while unfinished work, foreign-writer state, or unreadable Store(s) exist",
        );
    }
    None
}

fn current_process_argv() -> Vec<String> {
    std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// Non-blocking exclusive transition lock for Storage Budget `Kind::Version` eviction (taken
/// strictly before [`try_lock_versions`] to preserve the global lock order), verifying managed
/// binary authorization under the lock.
pub(crate) fn try_lock_transition_for_storage(
    paths: &Paths,
) -> Result<transition_lock::TransitionGuard, String> {
    let argv = current_process_argv();
    transition_lock::try_acquire_exclusive_for_storage(paths, &argv)?.ok_or_else(|| {
        "another af command or version transition holds the transition lock now; the next sweep tries again"
            .to_string()
    })
}

/// Non-blocking shared transition lock for Storage Budget Store sweeps so collection never races
/// a concurrent version transition or `af self uninstall`, verifying managed binary authorization
/// under the lock.
pub(crate) fn try_lock_transition_shared_for_storage(
    paths: &Paths,
) -> Result<transition_lock::TransitionGuard, String> {
    let argv = current_process_argv();
    transition_lock::try_acquire_shared_admission_with_paths(paths, &argv)?.ok_or_else(|| {
        "a version transition holds the transition lock now; the next sweep tries again".to_string()
    })
}

/// The versions lock without waiting, for the Storage Budget: an `af self` that holds it now
/// is changing the versions, the default or a pin, so nothing is evicted under it.
pub(crate) fn try_lock_versions(paths: &Paths) -> Result<std::fs::File, String> {
    let path = paths.versions.join(".lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("opening {}: {error}", path.display()))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
        |_| "`af self` holds the versions lock now; the next sweep tries again".to_string(),
    )?;
    Ok(file)
}

fn default_status(paths: &Paths, version: Option<&str>) -> &'static str {
    if version.is_some() {
        return "managed";
    }
    match std::fs::symlink_metadata(&paths.bin) {
        Ok(metadata) if metadata.file_type().is_symlink() => "unmanaged-symlink",
        Ok(metadata) if metadata.is_file() => "unmanaged-file",
        Ok(_) => "unmanaged-path",
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "absent",
        Err(_) => "inaccessible",
    }
}

fn running_receipt(paths: &Paths) -> Option<Receipt> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(exe).ok()?;
    let versions = std::fs::canonicalize(&paths.versions).ok()?;
    let relative = exe.strip_prefix(&versions).ok()?;
    let version = relative.components().next()?.as_os_str().to_str()?;
    read_receipt(paths, version)
}

/// The running binary's install receipt, when `af self` (or the installer) installed it.
pub(crate) fn self_receipt() -> Option<Receipt> {
    paths().ok().and_then(|paths| running_receipt(&paths))
}

fn require_receipt(paths: &Paths) -> Result<Receipt, String> {
    running_receipt(paths).ok_or_else(|| {
        format!(
            "this af was not installed by `af self` (no receipt under {}) — fix: update it with the tool that installed it, or run `af self install {VERSION}` to adopt the self-managed layout",
            paths.versions.display()
        )
    })
}

/// One writer of the installed versions, the default and the pins at a time: two dispatches
/// racing to install the same pin would otherwise replace a directory the other is about to
/// exec, and the Storage Budget re-reads the default and the pins under it before it removes a
/// version (ADR-0144).
fn install_lock(paths: &Paths) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(&paths.versions)
        .map_err(|error| format!("creating {}: {error}", paths.versions.display()))?;
    let path = paths.versions.join(".lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("opening {}: {error}", path.display()))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|error| format!("locking {}: {error}", path.display()))?;
    Ok(file)
}

fn read_state(paths: &Paths) -> SelfState {
    std::fs::read_to_string(&paths.state_file)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_state(paths: &Paths, state: &SelfState) -> Result<(), String> {
    write_toml(&paths.state_file, state)
}

fn read_cache(paths: &Paths) -> CheckCache {
    std::fs::read_to_string(&paths.cache_file)
        .ok()
        .and_then(|text| toml::from_str::<CheckCache>(&text).ok())
        .filter(|cache| cache.schema == CHECK_CACHE_SCHEMA)
        .unwrap_or_default()
}

fn write_cache(paths: &Paths, cache: &CheckCache) -> Result<(), String> {
    write_toml(&paths.cache_file, cache)
}

fn write_toml<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("creating {}: {error}", parent.display()))?;
    }
    let text = toml::to_string_pretty(value).map_err(|error| error.to_string())?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, text).map_err(|error| format!("writing {}: {error}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|error| {
        // A replacement that failed leaves the file as it was, and no temporary beside it.
        let _ = std::fs::remove_file(&tmp);
        format!("renaming into {}: {error}", path.display())
    })
}

// ------------------------------------------------------------------------------------------
// time (no chrono: a record needs a readable stamp, nothing more)

fn epoch_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn iso_now() -> String {
    iso(epoch_now())
}

fn iso(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    // Howard Hinnant's civil-from-days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

// ------------------------------------------------------------------------------------------
// release sources

trait ReleaseSource {
    fn describe(&self) -> String;
    /// Every release tag, newest first is not guaranteed; the caller sorts by semver, or a
    /// nightly's `nightly-YYYY.MM.DD` by its date. Pre-releases, release candidates and
    /// nightlies alike, only when `include_rc` asks: the rc and nightly channels ask.
    fn tags(&self, include_rc: bool) -> Result<Vec<String>, String>;
    fn fetch(&self, tag: &str, asset: &str, dir: &Path) -> Result<PathBuf, String>;
}

/// GitHub as `install.sh` reaches it: anonymously over HTTPS with `curl`, the release download
/// URLs and the public releases API, never with a token. A repository that is not public answers
/// 401, 403 or 404, and a host may have no `curl`: then the GitHub CLI makes the same call under
/// the user's own login. `gh` is judged by that call alone, never by `gh auth status`, whose exit
/// code also counts accounts and hosts the call does not use.
struct GithubSource {
    repo: String,
    /// Set once the releases API refused the anonymous route: every later call goes through `gh`.
    via_gh: std::cell::Cell<bool>,
}

impl GithubSource {
    fn new(repo: String) -> Self {
        GithubSource {
            repo,
            via_gh: std::cell::Cell::new(false),
        }
    }
}

/// The statuses that mean the anonymous route is not open to this repository, so `gh` tries.
fn anonymous_refused(code: u16) -> bool {
    matches!(code, 401 | 403 | 404)
}

impl ReleaseSource for GithubSource {
    fn describe(&self) -> String {
        format!("github:{}", self.repo)
    }

    fn tags(&self, include_rc: bool) -> Result<Vec<String>, String> {
        // Why the anonymous route did not answer, said before anything `gh` adds (finding I1).
        let mut anonymous = None;
        if !self.via_gh.get() {
            let tmp =
                tempfile::tempdir().map_err(|error| format!("temporary directory: {error}"))?;
            let body = tmp.path().join("releases.json");
            let url = format!(
                "https://api.github.com/repos/{}/releases?per_page=100",
                self.repo
            );
            match curl_get(&url, &body, true).map_err(|error| {
                format!(
                    "{error} — fix: check the network and retry, or set {OFFLINE_ENV}=1 to skip \
                     release checks"
                )
            })? {
                Some(200) => {
                    let text = std::fs::read(&body).map_err(|error| error.to_string())?;
                    return api_tags(&text, include_rc);
                }
                Some(code) if anonymous_refused(code) => {
                    anonymous = Some(format!(
                        "the GitHub API answered HTTP {code} to an anonymous listing of the \
                         releases of {}",
                        self.repo
                    ));
                    self.via_gh.set(true);
                }
                None => {
                    anonymous = Some("curl is not installed".to_string());
                    self.via_gh.set(true);
                }
                Some(code) => {
                    return Err(format!(
                        "the GitHub API answered HTTP {code} listing the releases of {} — fix: retry later",
                        self.repo
                    ));
                }
            }
        }
        gh_tags(&self.repo, include_rc).map_err(|error| match anonymous {
            Some(reason) => format!("{reason}; then {error}"),
            None => error,
        })
    }

    fn fetch(&self, tag: &str, asset: &str, dir: &Path) -> Result<PathBuf, String> {
        let mut refused = None;
        // Why the anonymous route did not answer, for a `gh` failure to say both.
        let mut anonymous =
            "the anonymous releases API was refused earlier in this command".to_string();
        if !self.via_gh.get() {
            let to = dir.join(asset);
            let url = format!(
                "https://github.com/{}/releases/download/{tag}/{asset}",
                self.repo
            );
            match curl_get(&url, &to, false)? {
                Some(200) => return Ok(to),
                Some(code) if anonymous_refused(code) => {
                    refused = Some(code);
                    anonymous = format!("HTTP {code}");
                }
                None => anonymous = "curl is not installed".to_string(),
                Some(code) => {
                    return Err(format!(
                        "downloading {asset} of {tag} from {} answered HTTP {code}",
                        self.describe()
                    ));
                }
            }
        }
        match gh_fetch(&self.repo, tag, asset, dir) {
            Err(GhError::Missing) => Err(match refused {
                Some(code) => format!(
                    "{} has no {asset} in release {tag} for an anonymous download (HTTP {code}), and the GitHub CLI is not installed to ask as a signed-in user — fix: check the version (`af self update --check`), or install gh and run `gh auth login` for a repository that is not public",
                    self.describe()
                ),
                None => GhError::Missing.to_string(),
            }),
            Err(GhError::Failed(text)) => {
                Err(format!("{text}; the anonymous route failed: {anonymous}"))
            }
            Ok(path) => Ok(path),
        }
    }
}

/// How long `curl` may take to connect, and to answer a releases API listing, retries
/// included: a release check never stalls on the network (finding S1).
const CONNECT_TIMEOUT_SECS: u64 = 5;
const LISTING_MAX_TIME_SECS: u64 = 30;
/// How long `curl` may take to download one release asset, retries included.
const DOWNLOAD_MAX_TIME_SECS: u64 = 600;
/// The deadline of a `gh` call that lists releases; a download through `gh` has the asset's.
const GH_LISTING_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
/// What af allows a client beyond its own time limit before it ends the client's process group:
/// a `curl` that ignores `--max-time` is still bounded.
const CLIENT_SLACK: std::time::Duration = std::time::Duration::from_secs(10);

/// The deadline af holds a network client to: `bound`, or in a debug build the milliseconds
/// `AF_TEST_SELF_NETWORK_DEADLINE_MS` names, so a fixture can prove a stalled client is ended
/// without waiting half a minute. Production release binaries never read this setting.
fn client_deadline(bound: std::time::Duration) -> std::time::Duration {
    #[cfg(debug_assertions)]
    {
        if let Some(ms) = std::env::var("AF_TEST_SELF_NETWORK_DEADLINE_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            return std::time::Duration::from_millis(ms);
        }
    }
    bound
}

/// Run a network client under `deadline`, its whole process group ended when it passes:
/// `Ok(None)` when the program is not installed.
fn bounded_client(
    command: &mut Command,
    deadline: std::time::Duration,
) -> Result<Option<af_process::SupervisedOutput>, String> {
    let name = command.get_program().to_string_lossy().into_owned();
    match af_process::run_supervised_with_policy(
        command,
        None,
        client_deadline(deadline),
        af_process::ExitPolicy::KillProcessGroup,
    ) {
        Ok(output) => Ok(Some(output)),
        Err(af_process::SupervisedError::Spawn(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(af_process::SupervisedError::TimedOut { .. }) => Err(format!(
            "{name} did not answer within {} s and was stopped",
            client_deadline(deadline).as_secs_f64().ceil() as u64
        )),
        Err(error) => Err(format!("running {name}: {error}")),
    }
}

/// What `curl` answered for `url`, the body in `out` (removed unless the answer is 200): the
/// HTTP status, or `None` when `curl` is not installed. Pinned to HTTPS, redirects included, at
/// TLS 1.2 or later, as `install.sh` pins it, and bounded: 5 s to connect, 30 s for a listing
/// (600 s for an asset) with every retry, and af ends a `curl` that outlives its own limit.
fn curl_get(url: &str, out: &Path, api: bool) -> Result<Option<u16>, String> {
    let max_time = if api {
        LISTING_MAX_TIME_SECS
    } else {
        DOWNLOAD_MAX_TIME_SECS
    };
    let mut command = Command::new("curl");
    command.args([
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "-sSL",
        "--connect-timeout",
        &CONNECT_TIMEOUT_SECS.to_string(),
        "--max-time",
        &max_time.to_string(),
        "--retry",
        "3",
        "--retry-max-time",
        &max_time.to_string(),
        "-w",
        "%{http_code}",
    ]);
    if api {
        command.args(["-H", "Accept: application/vnd.github+json"]);
    }
    command.arg("-o").arg(out).arg(url).stdin(Stdio::null());
    // A retry starts within `max_time` and runs at most `max_time` itself.
    let deadline = std::time::Duration::from_secs(2 * max_time) + CLIENT_SLACK;
    let output = match bounded_client(&mut command, deadline) {
        Ok(Some(output)) => output,
        Ok(None) => return Ok(None),
        Err(error) => {
            let _ = std::fs::remove_file(out);
            return Err(format!("curl {url}: {error}"));
        }
    };
    let code = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u16>()
        .unwrap_or(0);
    if code != 200 {
        let _ = std::fs::remove_file(out);
    }
    if code == 0 {
        return Err(format!(
            "curl {url}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(Some(code))
}

/// The tags of a releases API answer: drafts never, pre-releases when asked for.
fn api_tags(body: &[u8], include_rc: bool) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Row {
        tag_name: String,
        #[serde(default)]
        prerelease: bool,
        #[serde(default)]
        draft: bool,
    }
    let rows: Vec<Row> = serde_json::from_slice(body)
        .map_err(|error| format!("the GitHub releases API answer: {error}"))?;
    Ok(rows
        .into_iter()
        .filter(|row| !row.draft && (include_rc || !row.prerelease))
        .map(|row| row.tag_name)
        .collect())
}

/// Why a `gh` call did not answer: not installed, or the call itself failed (the text says how).
enum GhError {
    Missing,
    Failed(String),
}

impl std::fmt::Display for GhError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GhError::Missing => f.write_str(
                "the GitHub CLI is not installed to ask as a signed-in user — fix: check that [self] source names a public repository and retry, or for one that is not public install gh and run `gh auth login` with an account that can read it",
            ),
            GhError::Failed(text) => f.write_str(text),
        }
    }
}

/// `gh` with `args` under `deadline`: its output, judged by the caller from this very call.
fn gh(
    args: &[&OsStr],
    deadline: std::time::Duration,
) -> Result<af_process::SupervisedOutput, GhError> {
    match bounded_client(Command::new("gh").args(args), deadline) {
        Ok(Some(output)) => Ok(output),
        Ok(None) => Err(GhError::Missing),
        Err(error) => Err(GhError::Failed(error)),
    }
}

fn gh_tags(repo: &str, include_rc: bool) -> Result<Vec<String>, String> {
    let output = gh(
        &[
            OsStr::new("release"),
            OsStr::new("list"),
            OsStr::new("--repo"),
            OsStr::new(repo),
            OsStr::new("--limit"),
            OsStr::new("100"),
            OsStr::new("--json"),
            OsStr::new("tagName,isPrerelease,isDraft"),
        ],
        GH_LISTING_DEADLINE,
    )
    .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "gh release list --repo {repo} failed: {} — fix: `gh auth login` with an account that can read {repo}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    #[derive(Deserialize)]
    struct Row {
        #[serde(rename = "tagName")]
        tag: String,
        #[serde(rename = "isPrerelease", default)]
        prerelease: bool,
        #[serde(rename = "isDraft", default)]
        draft: bool,
    }
    let rows: Vec<Row> =
        serde_json::from_slice(&output.stdout).map_err(|error| format!("gh output: {error}"))?;
    Ok(rows
        .into_iter()
        .filter(|row| !row.draft && (include_rc || !row.prerelease))
        .map(|row| row.tag)
        .collect())
}

fn gh_fetch(repo: &str, tag: &str, asset: &str, dir: &Path) -> Result<PathBuf, GhError> {
    let output = gh(
        &[
            OsStr::new("release"),
            OsStr::new("download"),
            OsStr::new(tag),
            OsStr::new("--repo"),
            OsStr::new(repo),
            OsStr::new("--pattern"),
            OsStr::new(asset),
            OsStr::new("--clobber"),
            OsStr::new("--dir"),
            dir.as_os_str(),
        ],
        std::time::Duration::from_secs(DOWNLOAD_MAX_TIME_SECS) + CLIENT_SLACK,
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        if stderr.contains("release not found") {
            return Err(GhError::Failed(format!(
                "release {tag} does not exist at github:{repo} — fix: `af self update --check` (add --rc for pre-releases) names the newest"
            )));
        }
        return Err(GhError::Failed(format!(
            "gh release download {tag} {asset}: {stderr}"
        )));
    }
    let path = dir.join(asset);
    if !path.is_file() {
        return Err(GhError::Failed(format!(
            "release {tag} has no asset named {asset}"
        )));
    }
    Ok(path)
}

/// `<root>/<tag>/<asset>` on disk. Offline installs, mirrors, and the test double.
struct DirSource {
    root: PathBuf,
}

impl ReleaseSource for DirSource {
    fn describe(&self) -> String {
        format!("dir:{}", self.root.display())
    }

    fn tags(&self, include_rc: bool) -> Result<Vec<String>, String> {
        let entries = std::fs::read_dir(&self.root)
            .map_err(|error| format!("reading {}: {error}", self.root.display()))?;
        Ok(entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .filter(|tag| include_rc || !tag.contains('-'))
            .collect())
    }

    fn fetch(&self, tag: &str, asset: &str, dir: &Path) -> Result<PathBuf, String> {
        let from = self.root.join(tag).join(asset);
        if !from.is_file() {
            return Err(format!(
                "{} has no asset {asset}",
                self.root.join(tag).display()
            ));
        }
        let to = dir.join(asset);
        std::fs::copy(&from, &to)
            .map_err(|error| format!("copying {}: {error}", from.display()))?;
        Ok(to)
    }
}

fn source(policy: &SelfPolicy) -> Box<dyn ReleaseSource> {
    match release_source_override() {
        Some(root) => Box::new(DirSource { root }),
        None => Box::new(GithubSource::new(policy.source.clone())),
    }
}

/// The local release directory `AF_RELEASE_SOURCE` names in place of GitHub, when it is set:
/// every release check, install and update reads it.
pub(crate) fn release_source_override() -> Option<PathBuf> {
    std::env::var_os(SOURCE_ENV)
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
}

fn offline() -> bool {
    std::env::var_os(OFFLINE_ENV).is_some_and(|value| !value.is_empty() && value != "0")
}

/// The archive of `tag` for this target, for every channel: `af-v<version>-<target>.tar.gz` for
/// a release, `af-nightly-YYYY.MM.DD-<target>.tar.gz` for a nightly.
fn asset_name(tag: &str) -> String {
    format!("af-{tag}-{TARGET}.tar.gz")
}

/// The tag `version` is published under: `nightly-YYYY.MM.DD` for a nightly's
/// `<core>-nightly.<YYYYMMDD>`, `v<version>` for anything else.
fn release_tag(version: &str) -> String {
    Version::parse(version)
        .ok()
        .and_then(|version| nightly_version_date(&version))
        .map_or_else(|| format!("v{version}"), nightly_tag)
}

/// A release tag's version: `v` and a semantic version that is no nightly's.
fn parse_tag(tag: &str) -> Option<Version> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .ok()
        .filter(|version| !is_nightly(version))
}

/// The newest release on the stable or rc channel, by semantic version; a nightly is never one,
/// and the nightly channel has none: its newest is [`newest_nightly`]'s tag.
fn newest(tags: &[String], channel: Channel) -> Option<Version> {
    if channel == Channel::Nightly {
        return None;
    }
    tags.iter()
        .filter_map(|tag| parse_tag(tag))
        .filter(|version| channel == Channel::Rc || version.pre.is_empty())
        .max()
}

/// The newest `nightly-YYYY.MM.DD` tag, by its date.
fn newest_nightly(tags: &[String]) -> Option<String> {
    tags.iter()
        .filter_map(|tag| nightly_tag_date(tag).map(|date| (date, tag)))
        .max()
        .map(|(_, tag)| tag.clone())
}

/// What a check records as the newest on `channel`: a release's version, or a nightly's tag.
fn channel_latest(tags: &[String], channel: Channel) -> Option<String> {
    match channel {
        Channel::Nightly => newest_nightly(tags),
        _ => newest(tags, channel).map(|version| version.to_string()),
    }
}

/// The date of a `nightly-YYYY.MM.DD` tag as `YYYYMMDD`; `None` for any other tag.
fn nightly_tag_date(tag: &str) -> Option<u32> {
    let date = tag.strip_prefix("nightly-")?;
    let parts: Vec<&str> = date.split('.').collect();
    let [year, month, day] = parts.as_slice() else {
        return None;
    };
    let digits = |text: &str, len: usize| {
        (text.len() == len && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse::<u32>().ok())
            .flatten()
    };
    let (year, month, day) = (digits(year, 4)?, digits(month, 2)?, digits(day, 2)?);
    ((1..=12).contains(&month) && (1..=31).contains(&day))
        .then_some(year * 10_000 + month * 100 + day)
}

/// The tag of the nightly built on `date` (`YYYYMMDD`).
fn nightly_tag(date: u32) -> String {
    format!(
        "nightly-{:04}.{:02}.{:02}",
        date / 10_000,
        date / 100 % 100,
        date % 100
    )
}

/// The build date of a nightly's version, `<core>-nightly.<YYYYMMDD>`; `None` for a release.
fn nightly_version_date(version: &Version) -> Option<u32> {
    let date = version.pre.as_str().strip_prefix("nightly.")?;
    nightly_tag_date(&nightly_tag(date.parse().ok()?))
        .filter(|_| date.len() == 8 && version.build.is_empty())
}

fn is_nightly(version: &Version) -> bool {
    version.pre.as_str().starts_with("nightly")
}

/// Whether `version` is a nightly's: never pinned, so `af onboard` writes no pin from one.
pub(crate) fn is_nightly_version(version: &str) -> bool {
    Version::parse(version).is_ok_and(|version| is_nightly(&version))
}

/// Whether the nightly `tag` is newer than the running af: by date when it runs a nightly. An af
/// that runs no nightly cannot tell before the nightly's binary says its version, so for it the
/// channel's newest nightly is always news; `af self channel nightly` switches to it.
fn nightly_newer(tag: &str, running: &Version) -> bool {
    match (nightly_tag_date(tag), nightly_version_date(running)) {
        (Some(newest), Some(ran)) => newest > ran,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Whether the newest a check recorded, `latest`, is newer than the running af: a release by
/// semantic version, a nightly's tag by [`nightly_newer`]. For `af doctor`.
pub(crate) fn latest_is_newer(latest: &str) -> bool {
    let Ok(running) = Version::parse(VERSION) else {
        return false;
    };
    if nightly_tag_date(latest).is_some() {
        return nightly_newer(latest, &running);
    }
    Version::parse(latest).is_ok_and(|latest| latest > running)
}

/// The command that installs `latest`, a check's newest, for `af doctor`: `af self update`, or
/// for a nightly while the running af is no nightly, `af self channel nightly`.
pub(crate) fn latest_update_command(latest: &str) -> &'static str {
    match Version::parse(VERSION) {
        Ok(running) if nightly_tag_date(latest).is_some() => nightly_update_command(&running),
        _ => "af self update",
    }
}

fn parse_version(version: &str) -> Result<Version, String> {
    Version::parse(version).map_err(|error| format!("{version}: {error}"))
}

/// The floor under every version `af self` will activate or dispatch to.
fn require_self_managed(version: &str) -> Result<(), String> {
    let parsed = parse_version(version)?;
    let floor = Version::parse(OLDEST_SUPPORTED).expect("the floor is a version");
    if parsed < floor {
        return Err(format!(
            "af {version} is older than the oldest supported release ({OLDEST_SUPPORTED}); it can be neither the default nor a dispatch target"
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------
// the release key and the checksum file

/// Where this binary's release key comes from: `AF_RELEASE_KEY` (a minisign `.pub` file; a
/// developer knob, like `AF_RELEASE_SOURCE`), the key embedded at build time, or nothing.
fn release_key() -> Result<Option<(minisign_verify::PublicKey, &'static str)>, String> {
    key_from(KEY_ENV, RELEASE_KEY, "release")
}

/// Where this binary's nightly key comes from: `AF_NIGHTLY_KEY` (a minisign `.pub` file), the
/// key embedded at build time, or nothing (ADR-0267).
fn nightly_key() -> Result<Option<(minisign_verify::PublicKey, &'static str)>, String> {
    key_from(NIGHTLY_KEY_ENV, &embedded_nightly_key(), "nightly")
}

/// The nightly key this binary embeds. A debug build reads `AF_TEST_EMBEDDED_NIGHTLY_KEY` in
/// its place, so a fixture can prove what a build without one does whatever the checkout holds;
/// production release binaries never read this setting.
fn embedded_nightly_key() -> String {
    #[cfg(debug_assertions)]
    {
        if let Some(key) = std::env::var_os("AF_TEST_EMBEDDED_NIGHTLY_KEY") {
            return key.to_string_lossy().into_owned();
        }
    }
    NIGHTLY_KEY.to_string()
}

/// A key from the `.pub` file the variable `env` names, else the `embedded` one, else none.
fn key_from(
    env: &str,
    embedded: &str,
    what: &str,
) -> Result<Option<(minisign_verify::PublicKey, &'static str)>, String> {
    if let Some(path) = std::env::var_os(env).filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("reading {env} {}: {error}", path.display()))?;
        let key = minisign_verify::PublicKey::decode(&text)
            .map_err(|error| format!("{env} {}: {error}", path.display()))?;
        return Ok(Some((key, "environment")));
    }
    if embedded.trim().is_empty() {
        return Ok(None);
    }
    let key = minisign_verify::PublicKey::from_base64(embedded.trim())
        .map_err(|error| format!("the embedded {what} key is malformed: {error}"))?;
    Ok(Some((key, "embedded")))
}

/// The one sentence a build without a nightly key answers every nightly install with.
const NO_NIGHTLY_KEY: &str = "this af carries no nightly key, so it cannot verify a nightly build — fix: update to an af built with crates/af/keys/nightly.pub, or point AF_NIGHTLY_KEY at the nightly public key file";

/// The nightly key, or the refusal of a build without one.
fn require_nightly_key() -> Result<minisign_verify::PublicKey, String> {
    nightly_key()?
        .map(|(key, _)| key)
        .ok_or_else(|| NO_NIGHTLY_KEY.to_string())
}

/// The key that may sign a tag's `SHA256SUMS`: the nightly key a nightly's, the release key
/// every other tag's. Neither stands in for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SumsKey {
    Release,
    Nightly,
}

fn sums_key(tag: &str) -> SumsKey {
    if tag.starts_with("nightly") {
        SumsKey::Nightly
    } else {
        SumsKey::Release
    }
}

fn release_key_source() -> &'static str {
    match release_key() {
        Ok(Some((_, source))) => source,
        Ok(None) => "none",
        Err(_) => "malformed",
    }
}

/// The release's `SHA256SUMS`, verified as far as this build allows: its signature when a key is
/// available (a missing or bad signature is a refusal), the bare file in a build without one.
/// A nightly's is verified against the nightly key alone, and a build without that key refuses
/// it. Returns the text and how it was verified.
fn verified_sums(
    src: &dyn ReleaseSource,
    tag: &str,
    dir: &Path,
) -> Result<(String, &'static str), String> {
    let which = sums_key(tag);
    // Refused before anything is fetched: no nightly is read without the key that verifies it.
    let nightly = match which {
        SumsKey::Nightly => Some(require_nightly_key()?),
        SumsKey::Release => None,
    };
    let sums_path = src
        .fetch(tag, "SHA256SUMS", dir)
        .map_err(|error| format!("could not fetch SHA256SUMS of {tag} ({error})"))?;
    let sums = std::fs::read_to_string(&sums_path).map_err(|error| error.to_string())?;
    let key = match nightly {
        Some(key) => key,
        None => match release_key()? {
            Some((key, _)) => key,
            None => return Ok((sums, "sha256sums")),
        },
    };
    let key_name = match which {
        SumsKey::Release => "the release key",
        SumsKey::Nightly => "the nightly key",
    };
    let signature_path = src.fetch(tag, "SHA256SUMS.minisig", dir).map_err(|error| {
        format!(
            "release {tag} has no SHA256SUMS.minisig ({error}); every release must be signed — refusing to install from checksums alone"
        )
    })?;
    let signature = std::fs::read_to_string(&signature_path).map_err(|error| error.to_string())?;
    let signature = minisign_verify::Signature::decode(&signature)
        .map_err(|error| format!("SHA256SUMS.minisig of {tag}: {error}"))?;
    key.verify(sums.as_bytes(), &signature, false)
        .map_err(|error| {
            format!("SHA256SUMS of {tag} does not verify against {key_name}: {error}")
        })?;
    Ok((sums, "minisign"))
}

fn find_sum(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == asset).then(|| hash.to_string())
    })
}

/// Every archive digest a release publishes, keyed by target: what a lock records.
fn parse_sums(sums: &str, version: &str) -> BTreeMap<String, String> {
    let prefix = format!("af-v{version}-");
    sums.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next()?.trim_start_matches('*');
            let target = name.strip_prefix(&prefix)?.strip_suffix(".tar.gz")?;
            (!target.is_empty() && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| (target.to_string(), format!("sha256:{hash}")))
        })
        .collect()
}

/// The per-target digests of a released version, from its verified `SHA256SUMS`, and how they
/// were verified. Needs the release source; `AF_SELF_OFFLINE` refuses.
pub(crate) fn release_digests(
    version: &str,
) -> Result<(BTreeMap<String, String>, &'static str), String> {
    if offline() {
        return Err(format!(
            "could not fetch SHA256SUMS of v{version} ({OFFLINE_ENV} is set)"
        ));
    }
    if parse_version(version).is_ok_and(|version| is_nightly(&version)) {
        return Err(format!(
            "af {version} is a nightly, and a nightly is never pinned — fix: pin a release (`af self channel stable` installs the newest)"
        ));
    }
    parse_version(version)?;
    let policy = config::load_machine()?.self_policy()?;
    let src = source(&policy);
    let tmp = tempfile::tempdir().map_err(|error| format!("temporary directory: {error}"))?;
    let (sums, verified_by) = verified_sums(src.as_ref(), &format!("v{version}"), tmp.path())?;
    let digests = parse_sums(&sums, version);
    if digests.is_empty() {
        return Err(format!("SHA256SUMS of v{version} lists no af archives"));
    }
    Ok((digests, verified_by))
}

// ------------------------------------------------------------------------------------------
// install

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("reading {}: {error}", path.display()))?;
    Ok(af_contracts::hex::encode(&Sha256::digest(bytes)))
}

/// Why an install did not happen. A mismatch is never a reason to run another version instead.
enum InstallError {
    /// The bytes fetched are not the bytes expected (lock digest or release checksums).
    Mismatch(String),
    Other(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::Mismatch(text) | InstallError::Other(text) => f.write_str(text),
        }
    }
}

impl From<String> for InstallError {
    fn from(text: String) -> Self {
        InstallError::Other(text)
    }
}

/// The installed binary of `version`, when one is installed; under a lock its bytes must still be
/// the lock's. Asked under the versions lock.
fn already_installed(
    paths: &Paths,
    version: &str,
    expected: Option<&str>,
) -> Result<Option<PathBuf>, InstallError> {
    let Some(binary) = installed(paths, version) else {
        return Ok(None);
    };
    if let (Some(expected), Some(receipt)) = (expected, read_receipt(paths, version))
        && receipt.sha256 != strip_sha256(expected)
    {
        return Err(InstallError::Mismatch(format!(
            "installed af {version} (sha256 {}) is not the release the project lock recorded for {TARGET} ({expected})",
            receipt.sha256
        )));
    }
    Ok(Some(binary))
}

/// Download, verify, extract, prove the version, and record a receipt. Never touches the default
/// symlink. The bytes must match the release's `SHA256SUMS`, signed whenever this build carries
/// a key; `lock_digest`, the digest a project lock records for this target, must match as well
/// when present: a lock picks bytes the release itself signed, never bytes it did not. A
/// nightly's version names its tag, and it is installed as [`install_nightly`] installs one,
/// never from a lock: a nightly is never pinned.
///
/// The versions lock is held only to look for an installed copy and to publish the verified one,
/// never across the release source: a command that records a seen pin, activates or sweeps waits
/// for no download (ADR-0154).
fn install(
    paths: &Paths,
    policy: &SelfPolicy,
    version: &str,
    lock_digest: Option<&str>,
) -> Result<PathBuf, InstallError> {
    if offline() {
        return Err(InstallError::Other(format!(
            "af {version} is not installed and {OFFLINE_ENV} is set — fix: unset it and run `af self install {version}`"
        )));
    }
    require_self_managed(version)?;
    let parsed = parse_version(version)?;
    if is_nightly(&parsed) {
        if lock_digest.is_some() {
            return Err(InstallError::Other(format!(
                "af {version} is a nightly, and a nightly is never pinned: a project lock cannot install it"
            )));
        }
        let date = nightly_version_date(&parsed).ok_or_else(|| {
            format!("af {version} is no nightly's version: one reads <core>-nightly.YYYYMMDD")
        })?;
        return install_nightly(paths, policy, &nightly_tag(date), Some(version))
            .map(|(_, binary)| binary);
    }
    let anchor = {
        let _guard = install_lock(paths)?;
        if let Some(binary) = already_installed(paths, version, lock_digest)? {
            return Ok(binary);
        }
        std::fs::File::open(&paths.versions)
            .map_err(|error| format!("opening {}: {error}", paths.versions.display()))?
    };
    let src = source(policy);
    let tag = release_tag(version);
    let tmp = tempfile::tempdir().map_err(|error| format!("temporary directory: {error}"))?;
    eprintln!(
        "af self: installing af {version} for {TARGET} from {}",
        src.describe()
    );
    let fetched = fetch_verified(src.as_ref(), &tag, lock_digest, tmp.path())?;
    let reported = af_process::reap::output(
        Command::new(&fetched.binary)
            .arg("--version")
            .env(OFFLINE_ENV, "1"),
    )
    .map_err(|error| format!("running the downloaded af: {error}"))?;
    let reported = String::from_utf8_lossy(&reported.stdout).trim().to_string();
    if reported != format!("af {version}") {
        return Err(InstallError::Other(format!(
            "release binary reported `{reported}`, expected `af {version}`"
        )));
    }
    let receipt = Receipt {
        version: version.to_string(),
        target: TARGET.to_string(),
        source: src.describe(),
        asset: fetched.asset,
        sha256: fetched.sha256,
        verified_by: fetched.verified_by.to_string(),
        installed_at: iso_now(),
        tag: None,
        channel: None,
        commit: None,
    };
    stage_and_publish(
        paths,
        version,
        lock_digest,
        &fetched.binary,
        &receipt,
        &anchor,
    )
}

/// Install the nightly `tag` and return the version its binary reports, with that binary: the
/// installed copy when a nightly of that date is installed already, and only when it is
/// `expected` when the caller names a version ([`installed_nightly`]). The nightly key verifies
/// its `SHA256SUMS`, and a build without one refuses before anything is fetched. Its version is
/// what its `af --version --json` says, asked before it is installed: `<core>-nightly.<YYYYMMDD>`
/// of the tag's date, and `expected` when the caller names one, or the install is refused. Its
/// receipt records the tag, the channel and the commit the binary reported.
fn install_nightly(
    paths: &Paths,
    policy: &SelfPolicy,
    tag: &str,
    expected: Option<&str>,
) -> Result<(String, PathBuf), InstallError> {
    if offline() {
        return Err(InstallError::Other(format!(
            "the nightly {tag} is not installed and {OFFLINE_ENV} is set — fix: unset it and retry"
        )));
    }
    require_nightly_key()?;
    let anchor = {
        let _guard = install_lock(paths)?;
        if let Some(found) = installed_nightly(paths, tag, expected)? {
            return Ok(found);
        }
        std::fs::File::open(&paths.versions)
            .map_err(|error| format!("opening {}: {error}", paths.versions.display()))?
    };
    let src = source(policy);
    let tmp = tempfile::tempdir().map_err(|error| format!("temporary directory: {error}"))?;
    eprintln!(
        "af self: installing the nightly {tag} for {TARGET} from {}",
        src.describe()
    );
    let fetched = fetch_verified(src.as_ref(), tag, None, tmp.path())?;
    let reported = af_process::reap::output(
        Command::new(&fetched.binary)
            .args(["--version", "--json"])
            .env(OFFLINE_ENV, "1"),
    )
    .map_err(|error| format!("running the downloaded af: {error}"))?;
    let (version, commit) = nightly_identity(tag, &reported.stdout)?;
    if let Some(expected) = expected
        && expected != version
    {
        return Err(nightly_not_asked_for(tag, &version, expected));
    }
    require_self_managed(&version)?;
    let receipt = Receipt {
        version: version.clone(),
        target: TARGET.to_string(),
        source: src.describe(),
        asset: fetched.asset,
        sha256: fetched.sha256,
        verified_by: fetched.verified_by.to_string(),
        installed_at: iso_now(),
        tag: Some(tag.to_string()),
        channel: Some(Channel::Nightly.name().to_string()),
        commit: Some(commit),
    };
    let binary = stage_and_publish(paths, &version, None, &fetched.binary, &receipt, &anchor)?;
    Ok((version, binary))
}

/// The installed nightly of `tag`'s date, with its binary, when one is installed: `expected`
/// itself when the caller names a version, and a nightly of that date that is another version
/// is refused as a downloaded one would be, before anything is fetched. Asked under the
/// versions lock.
fn installed_nightly(
    paths: &Paths,
    tag: &str,
    expected: Option<&str>,
) -> Result<Option<(String, PathBuf)>, InstallError> {
    let date = nightly_tag_date(tag).ok_or_else(|| format!("{tag} is no nightly's tag"))?;
    let of_date: Vec<String> = installed_versions(paths)
        .into_iter()
        .rev()
        .filter(|version| nightly_version_date(version) == Some(date))
        .map(|version| version.to_string())
        .collect();
    let found = expected
        .and_then(|expected| of_date.iter().find(|version| *version == expected))
        .or(of_date.first())
        .cloned();
    match (found, expected) {
        (None, _) => Ok(None),
        (Some(version), Some(expected)) if version != expected => {
            Err(nightly_not_asked_for(tag, &version, expected))
        }
        (Some(version), _) => {
            let binary = version_binary(paths, &version);
            Ok(Some((version, binary)))
        }
    }
}

/// The refusal of the nightly `tag`, whose binary is af `version`, for a caller that asked for
/// af `expected`: a nightly is never installed or reused as another version.
fn nightly_not_asked_for(tag: &str, version: &str, expected: &str) -> InstallError {
    InstallError::Other(format!(
        "the nightly {tag} is af {version}, not the af {expected} asked for; nothing was installed"
    ))
}

/// A nightly's version and commit from what its binary answered to `af --version --json`. The
/// version must be `<core>-nightly.<YYYYMMDD>` with the date of `tag`.
fn nightly_identity(tag: &str, answer: &[u8]) -> Result<(String, String), String> {
    #[derive(Deserialize)]
    struct Reported {
        version: String,
        #[serde(default)]
        commit: Option<String>,
    }
    let date = nightly_tag_date(tag).ok_or_else(|| format!("{tag} is no nightly's tag"))?;
    let reported: Reported = serde_json::from_slice(answer).map_err(|_| {
        format!(
            "the binary of the nightly {tag} did not answer `af --version --json` with its version: `{}`; it is not installed",
            check_error(&String::from_utf8_lossy(answer))
        )
    })?;
    match Version::parse(&reported.version) {
        Ok(version) if nightly_version_date(&version) == Some(date) => Ok((
            version.to_string(),
            reported
                .commit
                .filter(|commit| !commit.is_empty())
                .unwrap_or_else(|| "unknown".to_string()),
        )),
        _ => Err(format!(
            "the binary of the nightly {tag} reports version `{}`, expected <core>-nightly.{date:08}; it is not installed",
            check_error(&reported.version)
        )),
    }
}

/// An archive fetched from a release source, its bytes checked against the lock's digest when
/// one is given and against the tag's verified `SHA256SUMS`, then unpacked.
struct Fetched {
    asset: String,
    sha256: String,
    verified_by: &'static str,
    /// The `af` the archive holds, below the caller's temporary directory.
    binary: PathBuf,
}

fn fetch_verified(
    src: &dyn ReleaseSource,
    tag: &str,
    lock_digest: Option<&str>,
    tmp: &Path,
) -> Result<Fetched, InstallError> {
    let asset = asset_name(tag);
    let archive = src.fetch(tag, &asset, tmp)?;
    let actual = sha256_file(&archive)?;
    if let Some(digest) = lock_digest
        && actual != strip_sha256(digest)
    {
        return Err(InstallError::Mismatch(format!(
            "checksum mismatch for {asset} (against the project lock's digest)\nexpected {}\nactual   {actual}",
            strip_sha256(digest)
        )));
    }
    let (sums, sums_verified_by) = verified_sums(src, tag, tmp)?;
    let listed = find_sum(&sums, &asset)
        .ok_or_else(|| format!("SHA256SUMS of {tag} does not list {asset}"))?;
    if actual != listed {
        return Err(InstallError::Mismatch(format!(
            "checksum mismatch for {asset} (against the release checksums{})\nexpected {listed}\nactual   {actual}",
            if lock_digest.is_some() {
                ", which disagree with the project lock's digest"
            } else {
                ""
            }
        )));
    }
    let verified_by = match (lock_digest, sums_verified_by) {
        (None, verified_by) => verified_by,
        (Some(_), "minisign") => "lock+signature",
        (Some(_), _) => "lock+sha256sums",
    };
    let unpack = tmp.join("unpack");
    std::fs::create_dir_all(&unpack).map_err(|error| error.to_string())?;
    let status = af_process::reap::status(
        Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&unpack),
    )
    .map_err(|error| format!("running tar: {error}"))?;
    if !status.success() {
        return Err(InstallError::Other(format!(
            "tar could not extract {asset}"
        )));
    }
    let extracted = unpack.join("af");
    if !extracted.is_file() {
        return Err(InstallError::Other(format!(
            "{asset} does not contain an `af` binary at its root"
        )));
    }
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&extracted, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| error.to_string())?;
    }
    Ok(Fetched {
        asset,
        sha256: actual,
        verified_by,
        binary: extracted,
    })
}

/// Stage the verified `binary` and its receipt beside the versions, one directory per process,
/// so publishing is one rename; a staging directory that did not become the version is removed
/// whatever happened, and one a killed installer left is recovered by the next installer or the
/// Storage Budget.
fn stage_and_publish(
    paths: &Paths,
    version: &str,
    lock_digest: Option<&str>,
    binary: &Path,
    receipt: &Receipt,
    anchor: &std::fs::File,
) -> Result<PathBuf, InstallError> {
    let (staging, _held) = begin_staging(paths, version, anchor)?;
    let published = stage(&staging, binary, receipt)
        .map_err(InstallError::Other)
        .and_then(|()| publish(paths, version, lock_digest, &staging, anchor));
    if config::protect_wake_authority(&staging).is_ok() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    published
}

/// The versions lock for an installer that began in the versions directory `anchor` holds open:
/// refused when that directory is gone or replaced, as `af self uninstall` leaves it, so an
/// installer that fetched meanwhile never recreates the tree an uninstall removed. Asked under
/// the lock the uninstall removes the tree under. While `anchor` is open, its directory's
/// identity is never reused.
fn anchored_lock(paths: &Paths, anchor: &std::fs::File) -> Result<std::fs::File, String> {
    let file = open_anchored_lock(paths)?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).map_err(|error| {
        format!(
            "locking {}: {error}",
            paths.versions.join(".lock").display()
        )
    })?;
    still_anchored(paths, anchor)?;
    Ok(file)
}

/// [`anchored_lock`] without waiting: `None` while another process holds the versions lock, a
/// prune removing releases, an install publishing one or an uninstall tearing the versions down.
fn try_anchored_lock(
    paths: &Paths,
    anchor: &std::fs::File,
) -> Result<Option<std::fs::File>, String> {
    let file = open_anchored_lock(paths)?;
    if rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(None);
    }
    still_anchored(paths, anchor)?;
    Ok(Some(file))
}

/// The versions lock's file, opened in the versions directory as it stands: never creating that
/// directory, refused when it is gone.
fn open_anchored_lock(paths: &Paths) -> Result<std::fs::File, String> {
    let path = paths.versions.join(".lock");
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => versions_gone(paths),
            _ => format!("opening {}: {error}", path.display()),
        })
}

/// Refused unless the versions directory is still the one `anchor` holds open.
fn still_anchored(paths: &Paths, anchor: &std::fs::File) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let began = anchor
        .metadata()
        .map_err(|error| format!("inspecting {}: {error}", paths.versions.display()))?;
    let same = std::fs::metadata(&paths.versions)
        .is_ok_and(|now| began.nlink() > 0 && now.dev() == began.dev() && now.ino() == began.ino());
    if same {
        Ok(())
    } else {
        Err(versions_gone(paths))
    }
}

fn versions_gone(paths: &Paths) -> String {
    format!(
        "{} was removed while the release was fetched (`af self uninstall`); nothing was installed",
        paths.versions.display()
    )
}

/// This process's staging directory for `version`, created and locked under the versions lock
/// after the abandoned ones are recovered, in the versions directory the install began in. The
/// returned handle holds it until the install ends.
fn begin_staging(
    paths: &Paths,
    version: &str,
    anchor: &std::fs::File,
) -> Result<(PathBuf, std::fs::File), String> {
    let _guard = anchored_lock(paths, anchor)?;
    recover_abandoned_staging(paths);
    let staging = paths
        .versions
        .join(format!(".{version}.{}", std::process::id()));
    if config::protect_wake_authority(&staging).is_ok() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    std::fs::create_dir(&staging)
        .map_err(|error| format!("creating {}: {error}", staging.display()))?;
    let held = std::fs::File::open(&staging)
        .map_err(|error| format!("opening {}: {error}", staging.display()))?;
    // Waits only for an inventory that is asking whether the directory is in use.
    rustix::fs::flock(&held, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|error| format!("locking {}: {error}", staging.display()))?;
    Ok((staging, held))
}

/// The verified binary and its receipt in `staging`.
fn stage(staging: &Path, binary: &Path, receipt: &Receipt) -> Result<(), String> {
    std::fs::create_dir_all(staging)
        .map_err(|error| format!("creating {}: {error}", staging.display()))?;
    std::fs::copy(binary, staging.join("af")).map_err(|error| error.to_string())?;
    std::fs::write(
        staging.join("receipt.toml"),
        toml::to_string_pretty(receipt).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())
}

/// Make the staged version the installed one, under the versions lock: unless another installer
/// finished first while this one fetched, whose copy stands, still bound by the lock's digest;
/// and only into the versions directory `anchor` holds, the one the install began in.
fn publish(
    paths: &Paths,
    version: &str,
    expected: Option<&str>,
    staging: &Path,
    anchor: &std::fs::File,
) -> Result<PathBuf, InstallError> {
    let _guard = anchored_lock(paths, anchor)?;
    if let Some(binary) = already_installed(paths, version, expected)? {
        return Ok(binary);
    }
    let dir = version_dir(paths, version);
    config::protect_wake_authority(staging)?;
    config::protect_wake_authority(&dir)?;
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|error| error.to_string())?;
    }
    std::fs::rename(staging, &dir)
        .map_err(|error| format!("installing into {}: {error}", dir.display()))?;
    Ok(dir.join("af"))
}

/// Retarget the default symlink atomically and record the activation.
#[cfg(test)]
fn set_default(paths: &Paths, version: &str) -> Result<(), String> {
    require_self_managed(version)?;
    // No sweep removes a version while it becomes the default.
    let _versions = install_lock(paths)?;
    set_default_locked(paths, version)
}

/// What a background activation must find unchanged before it replaces the default: the
/// default's version, how many activations the state records, and the link itself. Every
/// activation that changes the version records one more and replaces the link, so a change
/// away and back — an update, then a rollback — never reads as no change, even when the new
/// link reuses the old one's inode number. The link is `device:inode:ctime.nanoseconds`, kept
/// as text so a cached notice can carry it whatever the numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultMark {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    activations: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

/// The default's [`DefaultMark`]. Read under the versions lock by an activation that compares it;
/// read without it by the notice, which waits for no lock and for which a change in progress
/// reads as a change.
fn default_mark(paths: &Paths) -> DefaultMark {
    use std::os::unix::fs::MetadataExt;

    DefaultMark {
        version: default_version(paths),
        activations: read_state(paths).activations.len(),
        link: std::fs::symlink_metadata(&paths.bin).ok().map(|link| {
            format!(
                "{}:{}:{}.{:09}",
                link.dev(),
                link.ino(),
                link.ctime(),
                link.ctime_nsec()
            )
        }),
    }
}

/// Make `version` the default only while the default is still as `from` marked it, read under
/// the versions lock before the install: an `af self update` or `rollback` made meanwhile is the
/// operator's choice and stands, even one that ends at the version read. The comparison and the
/// retargeting are one critical section under the versions lock. Returns the mark the
/// activation left, `None` when `version` did not become the default.
#[cfg(test)]
fn set_default_unless_changed(
    paths: &Paths,
    version: &str,
    from: &DefaultMark,
) -> Result<Option<DefaultMark>, String> {
    require_self_managed(version)?;
    let _versions = install_lock(paths)?;
    if default_mark(paths) != *from {
        return Ok(None);
    }
    set_default_locked(paths, version)?;
    Ok(Some(default_mark(paths)))
}

/// [`set_default`] for a caller that holds the versions lock: the link is retargeted, then the
/// activation recorded, and when the record cannot be written the link is put back, so a failed
/// activation leaves the default as it was (ADR-0267); the error says when it could not be.
fn set_default_locked(paths: &Paths, version: &str) -> Result<(), String> {
    let binary = version_binary(paths, version);
    if !binary.is_file() {
        return Err(format!(
            "af {version} is not installed — fix: af self install {version}"
        ));
    }
    if let Some(parent) = paths.bin.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("creating {}: {error}", parent.display()))?;
    }
    let previous = match std::fs::symlink_metadata(&paths.bin) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::read_link(&paths.bin)
            .map(PreviousDefault::Link)
            .map_err(|error| format!("reading {}: {error}", paths.bin.display()))?,
        Ok(_) if running_binary_is(&paths.bin) => PreviousDefault::RunningBinary,
        Ok(_) => {
            return Err(format!(
                "{} exists and is not a symlink — fix: move it aside; af manages this path as a symlink into {}",
                paths.bin.display(),
                paths.versions.display()
            ));
        }
        Err(_) => PreviousDefault::Absent,
    };
    link_default(paths, &binary)?;
    let mut state = read_state(paths);
    if state
        .activations
        .last()
        .is_none_or(|last| last.version != version)
    {
        state.activations.push(Activation {
            version: version.to_string(),
            at: iso_now(),
        });
    }
    let Err(error) = write_state(paths, &state) else {
        return Ok(());
    };
    let put_back = match previous {
        PreviousDefault::Link(target) => link_default(paths, &target),
        PreviousDefault::Absent => std::fs::remove_file(&paths.bin)
            .map_err(|error| format!("removing {}: {error}", paths.bin.display())),
        PreviousDefault::RunningBinary => Err(format!(
            "{} was the running binary, which the link replaced",
            paths.bin.display()
        )),
    };
    Err(match put_back {
        Ok(()) => {
            format!("recording the activation of af {version}: {error}; the default is as it was")
        }
        Err(undo) => format!(
            "recording the activation of af {version}: {error}; and the default could not be put back ({undo}): {} now points at af {version}",
            paths.bin.display()
        ),
    })
}

/// What `$XDG_BIN_HOME/af` was before an activation replaced it, for putting it back.
enum PreviousDefault {
    /// A symlink, to this target.
    Link(PathBuf),
    /// Nothing.
    Absent,
    /// The running binary itself, a file an explicit install replaces and cannot restore.
    RunningBinary,
}

/// Point `$XDG_BIN_HOME/af` at `target` atomically: a temporary link renamed over it.
fn link_default(paths: &Paths, target: &Path) -> Result<(), String> {
    let tmp = paths
        .bin
        .with_extension(format!("tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)
        .map_err(|error| format!("linking {}: {error}", tmp.display()))?;
    std::fs::rename(&tmp, &paths.bin).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("activating {}: {error}", paths.bin.display())
    })
}

// ------------------------------------------------------------------------------------------
// pins and dispatch

/// The `af` pin a repository's lock records, and where the lock is.
pub(crate) struct Pinned {
    pub(crate) pin: AfPin,
    pub(crate) lock: PathBuf,
}

/// The pin a repository carries, read leniently so a lock written by a newer release still
/// dispatches to it. A lock [`read_lock`] refuses pins nothing, and says why in one line on
/// stderr, once per lock and process.
pub(crate) fn pinned(repo: &Path) -> Option<Pinned> {
    match read_pinned(repo) {
        Ok(pinned) => pinned,
        Err(line) => {
            static SAID: std::sync::Mutex<BTreeSet<String>> =
                std::sync::Mutex::new(BTreeSet::new());
            let mut said = SAID.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if said.insert(line.clone()) {
                eprintln!("af: {line}");
            }
            None
        }
    }
}

/// [`pinned`], with a refused lock as its one-line reason. A lock that pins a nightly is
/// refused, whether that nightly is installed, running or neither: a nightly is never pinned
/// (ADR-0267).
fn read_pinned(repo: &Path) -> Result<Option<Pinned>, String> {
    let Some(toplevel) = config::git_toplevel(repo) else {
        return Ok(None);
    };
    let lock = toplevel.join(".af/af.lock");
    let Some(text) = read_lock(&lock)? else {
        return Ok(None);
    };
    let Some(pin) = af_pipeline_config::lock::pinned_af(&text) else {
        return Ok(None);
    };
    if is_nightly_version(&pin.version) {
        return Err(nightly_pin_refused(&lock, &pin.version));
    }
    Ok(Some(Pinned { pin, lock }))
}

/// The one sentence a lock that pins the nightly `version` is refused with.
fn nightly_pin_refused(lock: &Path, version: &str) -> String {
    format!(
        "{} pins af {version}, a nightly, and a nightly is never pinned, so it pins nothing — fix: af onboard --refresh-lock --af <version>",
        lock.display()
    )
}

/// A project's `.af/af.lock`, read as every authority file is ([`config::read_authority`]):
/// as named, without following a link, and within 1 MiB, an oversized lock refused before it is
/// read whole. `None` when nothing is there; a refusal is one line naming the lock.
fn read_lock(lock: &Path) -> Result<Option<String>, String> {
    match std::fs::symlink_metadata(lock) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    config::read_authority(lock)
        .map(Some)
        .map_err(|error| format!("{} is not read as a pin: {error}", lock.display()))
}

fn strip_sha256(digest: &str) -> &str {
    digest.strip_prefix("sha256:").unwrap_or(digest)
}

fn repo_from_argv(argv: &[String]) -> PathBuf {
    let mut iter = argv.iter().skip(1);
    while let Some(word) = iter.next() {
        if word == "--repo" {
            if let Some(value) = iter.next() {
                return PathBuf::from(value);
            }
        } else if let Some(value) = word.strip_prefix("--repo=") {
            return PathBuf::from(value);
        }
    }
    PathBuf::from(".")
}

/// `af onboard --af V`: run the onboarding under release V (moving a pin forward means the new
/// release must write the lock), the same override as `AF_VERSION` for one command.
fn onboard_af_from_argv(argv: &[String]) -> Option<String> {
    if argv.get(1).map(String::as_str) != Some("onboard") {
        return None;
    }
    let mut iter = argv.iter().skip(2);
    while let Some(word) = iter.next() {
        if word == "--af" {
            return iter
                .next()
                .map(|value| value.trim_start_matches('v').to_string());
        } else if let Some(value) = word.strip_prefix("--af=") {
            return Some(value.trim_start_matches('v').to_string());
        }
    }
    None
}

/// `af` with no subcommand — bare, or with only `--repo DIR` — opens the browser, which is
/// machine-local like bootstrap: a project pin naming an older release must not exec it away.
fn browser_invocation(argv: &[String]) -> bool {
    let mut words = argv.iter().skip(1);
    while let Some(word) = words.next() {
        if word == "--repo" {
            if words.next().is_none() {
                return false;
            }
        } else if !word.starts_with("--repo=") {
            return false;
        }
    }
    true
}

/// Where the command words begin: past the leading `--repo DIR` or `--repo=DIR`.
fn command_index(argv: &[String]) -> usize {
    let mut command_index = 1;
    while let Some(word) = argv.get(command_index) {
        if word == "--repo" && argv.get(command_index + 1).is_some() {
            command_index += 2;
        } else if word.starts_with("--repo=") {
            command_index += 1;
        } else {
            break;
        }
    }
    command_index
}

/// `af review plan`: token-free and stateless, so it never installs a release on demand. Any
/// `plan` word after `review` counts: mistaking another command for it only skips an install.
fn plan_invocation(argv: &[String]) -> bool {
    let index = command_index(argv);
    argv.get(index).map(String::as_str) == Some("review")
        && argv.iter().skip(index + 1).any(|word| word == "plan")
}

// Backlog capture and inspection need only the current machine and local release bytes.
fn private_report_invocation(argv: &[String]) -> bool {
    argv.get(command_index(argv))
        .is_some_and(|word| matches!(word.as_str(), "backlog" | "report"))
}

fn exempt_from_dispatch(argv: &[String]) -> bool {
    if browser_invocation(argv) {
        return true;
    }
    let command_index = command_index(argv);
    let first = argv.get(command_index).map(String::as_str);
    // Bootstrap is machine-local, not project authority. Dispatching it through an older project
    // pin would make the newly installed command disappear precisely where users need it.
    // `self optimize` is the exception: it reads project authority, so it dispatches (ADR-0105).
    let binary_management_self = first == Some("self")
        && argv.get(command_index + 1).map(String::as_str) != Some("optimize");
    // `catalog digest` is read-only (ADR-0157): even a malformed invocation that reaches here
    // instead of running early neither dispatches, installs nor schedules a check.
    // `doctor` reads this machine as it is and writes nothing: it never dispatches to a pin,
    // installs one, or schedules an update check.
    // `schema` prints the schemas of this executable. `lang` also belongs to this
    // executable, including malformed invocations that could not dispatch early.
    matches!(
        first,
        None | Some(
            "help" | "schema" | "completions" | "config" | "doctor" | "infra" | "cluster" | "lang"
        )
    ) || binary_management_self
        || matches!(
            (first, argv.get(command_index + 1).map(String::as_str)),
            (
                Some("provider"),
                Some("detect" | "setup" | "remove" | "recover" | "auth" | "disable" | "enable")
            ) | (Some("catalog"), Some("digest"))
        )
        || argv
            .iter()
            .skip(1)
            .any(|word| matches!(word.as_str(), "--version" | "-V" | "--help" | "-h"))
}

struct Request {
    version: String,
    /// The digest the lock records for this target, when a lock made the request.
    digest: Option<String>,
    lock: Option<PathBuf>,
}

/// Remember that a lock pinned a version on this machine, so `remove` and `prune` keep it.
fn record_seen_pin(paths: &Paths, lock: &Path, version: &str) {
    // No sweep removes a version while a pin of it is recorded. Recording stays best effort, but
    // never unlocked: a write without the lock could undo what a check or an activation records.
    let Ok(_versions) = install_lock(paths) else {
        return;
    };
    let _ = record_seen_pin_locked(paths, lock, version);
}

/// [`record_seen_pin`] for a caller that holds the versions lock. `Ok` only once the pin is in
/// the self state: already there, or written.
fn record_seen_pin_locked(paths: &Paths, lock: &Path, version: &str) -> Result<(), String> {
    let mut state = read_state(paths);
    let lock = std::fs::canonicalize(lock).unwrap_or_else(|_| lock.to_path_buf());
    if state
        .pins
        .iter()
        .any(|seen| seen.lock == lock && seen.version == version)
    {
        return Ok(());
    }
    state.pins.retain(|seen| seen.lock != lock);
    state.pins.push(SeenPin {
        lock,
        version: version.to_string(),
        seen: iso_now(),
    });
    let overflow = state.pins.len().saturating_sub(MAX_SEEN_PINS);
    state.pins.drain(..overflow);
    write_state(paths, &state)
}

/// Every version some project on this machine still pins: the lock in the current directory
/// and every lock dispatch has honoured that still exists and still pins. Forgotten entries are
/// dropped from the state on the way, under the versions lock the state's other writers hold,
/// taken only when there is one to drop.
fn pinned_everywhere(paths: &Paths) -> BTreeSet<String> {
    pins_still_held(paths, false)
}

/// [`pinned_everywhere`] for a caller that holds the versions lock: taking it again from this
/// process would wait on itself.
fn pinned_everywhere_locked(paths: &Paths) -> BTreeSet<String> {
    pins_still_held(paths, true)
}

fn pins_still_held(paths: &Paths, locked: bool) -> BTreeSet<String> {
    let mut versions = BTreeSet::new();
    if let Some(here) = pinned(Path::new(".")) {
        versions.insert(here.pin.version);
    }
    let mut state = read_state(paths);
    if !keep_live_pins(&mut state, &mut versions) {
        return versions;
    }
    // Dropping is a read-modify-write: read again under the lock, so what a check or a dispatch
    // wrote since the first read (`last_check`, a pin, an activation) is never undone.
    let _versions = if locked {
        None
    } else {
        match install_lock(paths) {
            Ok(guard) => Some(guard),
            Err(_) => return versions,
        }
    };
    let mut state = read_state(paths);
    if keep_live_pins(&mut state, &mut versions) {
        let _ = write_state(paths, &state);
    }
    versions
}

/// Keep the seen pins whose lock still exists and still pins, adding each version to
/// `versions`. Returns whether any was dropped.
fn keep_live_pins(state: &mut SelfState, versions: &mut BTreeSet<String>) -> bool {
    let before = state.pins.len();
    state.pins.retain_mut(|seen| {
        // Bounded and never through a link, as dispatch reads it: a lock it refuses pins nothing,
        // nor does one that pins a nightly.
        let Ok(Some(text)) = read_lock(&seen.lock) else {
            return false;
        };
        let Some(pin) = af_pipeline_config::lock::pinned_af(&text)
            .filter(|pin| !is_nightly_version(&pin.version))
        else {
            return false;
        };
        seen.version = pin.version.clone();
        versions.insert(pin.version);
        true
    });
    state.pins.len() != before
}

/// The variable a child of this `af` carries so that it runs as this binary, never dispatched
/// to another version: the browser's command-line hand-off (ADR-0123). A browser that was
/// itself dispatched passes on the version it was dispatched from.
pub(crate) fn undispatched_child() -> (&'static str, String) {
    let from = std::env::var(DISPATCHED_ENV)
        .ok()
        .filter(|from| !from.is_empty());
    (DISPATCHED_ENV, from.unwrap_or_else(|| VERSION.to_owned()))
}

/// Exec the version this project pins, when it is not the one running. Installs it on demand.
/// Returns only when the running binary should continue.
pub(crate) fn maybe_dispatch(argv: &[String], producer_held: bool) {
    if exempt_from_dispatch(argv) || std::env::var_os(DISPATCHED_ENV).is_some() {
        return;
    }
    let explicit = std::env::var(VERSION_ENV)
        .ok()
        .map(|version| version.trim().trim_start_matches('v').to_string())
        .filter(|version| !version.is_empty())
        .or_else(|| onboard_af_from_argv(argv));
    let request = match explicit {
        Some(version) => Request {
            version,
            digest: None,
            lock: None,
        },
        None => match pinned(&repo_from_argv(argv)) {
            Some(Pinned { pin, lock }) => Request {
                digest: pin.digest_for(TARGET).map(str::to_string),
                version: pin.version,
                lock: Some(lock),
            },
            None => return,
        },
    };
    let Ok(paths) = paths() else {
        return;
    };
    if request.version == VERSION {
        // The pin names this very release: the running bytes must still be the lock's bytes.
        if let (Some(lock), Some(expected), Some(receipt)) = (
            &request.lock,
            request.digest.as_deref(),
            running_receipt(&paths),
        ) && receipt.sha256 != strip_sha256(expected)
        {
            eprintln!(
                "af: {} pins af {VERSION}, but this af (sha256 {}) is not the release the lock recorded for {TARGET} ({expected}) — fix: af self remove {VERSION} && af self install {VERSION}, or re-pin with `{VERSION_ENV}={VERSION} af onboard --refresh-lock`",
                lock.display(),
                receipt.sha256
            );
            std::process::exit(1);
        }
        if let Some(lock) = &request.lock {
            record_seen_pin(&paths, lock, &request.version);
        }
        return;
    }
    let why = match &request.lock {
        Some(lock) => format!("{} pins af {}", lock.display(), request.version),
        None => format!("af {} was requested", request.version),
    };
    // Below the floor nothing can run under a pin: an explicit request is refused; a lock's pin
    // is treated like any older release this binary cannot dispatch to — it runs instead, and
    // says so.
    if let Err(reason) = require_self_managed(&request.version) {
        if request.lock.is_none() {
            eprintln!("af: {why}: {reason}");
            std::process::exit(1);
        }
        refuse_if_pin_store_conflicts(
            argv,
            &request,
            &why,
            &reason,
            "af onboard --refresh-lock --af <version>",
        );
        eprintln!(
            "af: {why}: {reason}; this af {VERSION} runs instead — fix: af onboard --refresh-lock --af <version>"
        );
        return;
    }
    // The look and the install below take the versions lock only briefly, so under a project
    // lock what they found is bound to its pin in one critical section afterwards: a removal in
    // between is seen there, and the release is looked for once more.
    let mut looked_again = false;
    let binary = loop {
        let binary = match installed(&paths, &request.version) {
            Some(binary) => {
                // The lock binds bytes, so an installed copy must carry the digest it records.
                if let (Some(expected), Some(receipt)) = (
                    request.digest.as_deref(),
                    read_receipt(&paths, &request.version),
                ) && receipt.sha256 != strip_sha256(expected)
                {
                    eprintln!(
                        "af: {why}, but the installed af {} (sha256 {}) is not the release the lock recorded for {TARGET} ({expected}) — fix: af self remove {0} && af self install {0}, or re-pin with `af onboard --refresh-lock --af {0}`",
                        request.version, receipt.sha256
                    );
                    std::process::exit(1);
                }
                binary
            }
            None => {
                let policy = config::load_machine().and_then(|config| config.self_policy());
                let attempt = match policy {
                    Err(error) => Err(InstallError::Other(format!("self policy: {error}"))),
                    Ok(_) if offline() => Err(InstallError::Other(format!("{OFFLINE_ENV} is set"))),
                    Ok(_) if private_report_invocation(argv) => Err(InstallError::Other(
                        "`af backlog` and `af report` use only locally installed releases"
                            .to_string(),
                    )),
                    Ok(_) if plan_invocation(argv) => Err(InstallError::Other(
                        "`af review plan` never installs a release".to_string(),
                    )),
                    Ok(policy) if policy.install_pins == InstallPins::Never => Err(
                        InstallError::Other("[self] install_pins = \"never\"".to_string()),
                    ),
                    Ok(_) if request.lock.is_some() && request.digest.is_none() => {
                        Err(InstallError::Other(format!(
                            "the lock records no digest for {TARGET}, and a pin without bytes is never installed on demand"
                        )))
                    }
                    Ok(policy) => (|| {
                        if let Some(lock) = &request.lock
                            && policy.install_pins == InstallPins::Ask
                        {
                            confirm_pin_install(&request.version, lock, &policy)?;
                        }
                        // Read-only commands can still install a pinned release during dispatch.
                        let _producer = if producer_held {
                            None
                        } else {
                            Some(crate::storage::hold_storage_producer()?.ok_or_else(|| {
                                "Cannot determine the OS account home for release installation"
                                    .to_string()
                            })?)
                        };
                        install(&paths, &policy, &request.version, request.digest.as_deref())
                    })(),
                };
                match attempt {
                    Ok(binary) => binary,
                    Err(InstallError::Mismatch(reason)) => {
                        eprintln!("af: {why}, and the release could not be installed: {reason}");
                        std::process::exit(1);
                    }
                    Err(InstallError::Other(reason)) => {
                        not_installed(argv, &request, &why, &reason);
                        return;
                    }
                }
            }
        };
        let Some(lock) = &request.lock else {
            break binary;
        };
        match pin_installed(&paths, lock, &request.version, request.digest.as_deref()) {
            Ok(Some(binary)) => break binary,
            Ok(None) if !looked_again => looked_again = true,
            Ok(None) => {
                not_installed(
                    argv,
                    &request,
                    &why,
                    "it was removed while this command started",
                );
                return;
            }
            Err(InstallError::Mismatch(reason)) => {
                eprintln!(
                    "af: {why}, but the {reason} — fix: af self remove {0} && af self install {0}, or re-pin with `af onboard --refresh-lock --af {0}`",
                    request.version
                );
                std::process::exit(1);
            }
            Err(InstallError::Other(reason)) => {
                // Nothing was recorded, so nothing keeps the release from `af self remove` or
                // `af self prune` while it runs: it is never run unprotected.
                eprintln!(
                    "af: {why}, but the pin could not be recorded ({reason}), and without it `af self remove` and `af self prune` would not keep af {} — fix: make {} and {} writable, then run the command again",
                    request.version,
                    paths.versions.display(),
                    paths.state_file.display()
                );
                std::process::exit(1);
            }
        }
    };
    // The exec replaces this process, so no `after_command` follows it: the machine's own af
    // shows the cached notice to a person at a terminal and schedules the check for the pinned
    // release's command here, and the pin is not touched.
    if let Some((check_paths, policy)) = update_policy(argv) {
        if notice_wanted(argv, std::io::stderr().is_terminal()) {
            print_notice(&check_paths, &policy);
        }
        schedule_check(&check_paths, &policy);
    }
    {
        use std::os::unix::process::CommandExt as _;
        let error = Command::new(&binary)
            .args(&argv[1..])
            .env(DISPATCHED_ENV, VERSION)
            .exec();
        eprintln!(
            "af: could not exec {} ({error}); running af {VERSION}",
            binary.display()
        );
    }
}

/// Under `install_pins = "ask"`, ask the person at the terminal before the release a project lock
/// pins is installed on demand. Only with stdin and stderr both a terminal; `Err` says why it is
/// not installed: no terminal to ask on, or the answer.
fn confirm_pin_install(version: &str, lock: &Path, policy: &SelfPolicy) -> Result<(), String> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Err(format!(
            "[self] install_pins = \"ask\" and no terminal to ask on; `af self install {version}` installs it, `install_pins = \"always\"` installs pins without asking"
        ));
    }
    eprint!("{}", pin_prompt(version, lock, &source(policy).describe()));
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|error| format!("reading the answer: {error}"))?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err("not confirmed at the prompt".to_string())
    }
}

/// The question [`confirm_pin_install`] asks: the version, the lock that pins it, where it comes
/// from, and whether it is older than this af or a pre-release.
fn pin_prompt(version: &str, lock: &Path, source: &str) -> String {
    let mut caveats = Vec::new();
    if let (Ok(pinned), Ok(running)) = (Version::parse(version), Version::parse(VERSION)) {
        if pinned < running {
            caveats.push(format!("OLDER than the running af {VERSION}"));
        }
        if !pinned.pre.is_empty() {
            caveats.push("a pre-release".to_string());
        }
    }
    let caveats = if caveats.is_empty() {
        String::new()
    } else {
        format!("; it is {}", caveats.join(" and "))
    };
    format!(
        "af: {} pins af {version}, which is not installed{caveats}.\naf: install af {version} from {source} and run this command with it? [y/N] ",
        lock.display()
    )
}

/// The installed binary of `version`, still carrying the lock's bytes, and the pin that keeps it
/// from `af self remove` and `af self prune`, recorded in the same critical section under the
/// versions lock their removals hold. `None` when it is no longer installed. A binary is
/// returned only once its pin is recorded: when the lock cannot be taken or the state cannot be
/// written, the error says why and nothing keeps the release.
fn pin_installed(
    paths: &Paths,
    lock: &Path,
    version: &str,
    digest: Option<&str>,
) -> Result<Option<PathBuf>, InstallError> {
    let _versions = install_lock(paths)?;
    let Some(binary) = already_installed(paths, version, digest)? else {
        return Ok(None);
    };
    record_seen_pin_locked(paths, lock, version)?;
    Ok(Some(binary))
}

fn flag_path_in_slice(args: &[String], flag: &str) -> Option<PathBuf> {
    let prefix = format!("{flag}=");
    let mut iter = args.iter();
    while let Some(word) = iter.next() {
        if word == "--" {
            break;
        }
        if word == flag {
            return iter.next().map(PathBuf::from);
        } else if let Some(value) = word.strip_prefix(&prefix) {
            return Some(PathBuf::from(value));
        }
    }
    None
}

struct TaskStoreSelector<'a> {
    repo: &'a Path,
    state: Option<&'a Path>,
    workspace: Option<&'a str>,
    lazy_register: bool,
}

fn task_store_selector(command: &crate::cli::TaskCommand) -> Option<TaskStoreSelector<'_>> {
    use crate::cli::TaskCommand as T;
    match command {
        T::Eligibility(_) => None,
        T::Start {
            repo,
            state,
            workspace,
            ..
        }
        | T::Plan {
            repo,
            state,
            workspace,
            ..
        } => Some(TaskStoreSelector {
            repo: repo.as_path(),
            state: state.as_deref(),
            workspace: workspace.as_deref(),
            lazy_register: true,
        }),
        T::Run { inspect, .. }
        | T::Wake { inspect, .. }
        | T::Refresh { inspect, .. }
        | T::DecisionPayload { inspect, .. }
        | T::Output { inspect, .. }
        | T::Approve { inspect, .. }
        | T::Reject { inspect, .. }
        | T::Explain { inspect, .. }
        | T::Export { inspect, .. }
        | T::ObserveAdoption { inspect, .. }
        | T::List { inspect, .. }
        | T::Gc { inspect, .. }
        | T::Show { inspect, .. }
        | T::Report { inspect, .. }
        | T::Wait { inspect, .. }
        | T::Status { inspect, .. }
        | T::Cancel { inspect, .. }
        | T::Findings { inspect, .. }
        | T::Materialize { inspect, .. }
        | T::Diff { inspect, .. } => Some(TaskStoreSelector {
            repo: inspect.repo.as_path(),
            state: inspect.state.as_deref(),
            workspace: inspect.workspace.as_deref(),
            lazy_register: false,
        }),
        T::Deliver {
            repo,
            state,
            workspace,
            ..
        } => Some(TaskStoreSelector {
            repo: repo.as_path(),
            state: state.as_deref(),
            workspace: workspace.as_deref(),
            lazy_register: false,
        }),
        T::Events { store, .. } => Some(TaskStoreSelector {
            repo: store.repo.as_path(),
            state: store.state.as_deref(),
            workspace: store.workspace.as_deref(),
            lazy_register: false,
        }),
    }
}

fn review_store_selector(command: &crate::cli::ReviewCommand) -> TaskStoreSelector<'_> {
    use crate::cli::ReviewCommand as R;
    match command {
        R::Run(args) | R::Plan(args) => TaskStoreSelector {
            repo: args.repo.as_path(),
            state: args.state.as_deref(),
            workspace: None,
            lazy_register: false,
        },
        R::Inspect { inspect, .. }
        | R::Show { inspect, .. }
        | R::Ledger { inspect, .. }
        | R::Report { inspect, .. }
        | R::Resume { inspect, .. }
        | R::Continue { inspect, .. }
        | R::Export { inspect, .. }
        | R::DecisionContext { inspect, .. }
        | R::Decide { inspect, .. } => TaskStoreSelector {
            repo: inspect.repo.as_path(),
            state: inspect.state.as_deref(),
            workspace: inspect.workspace.as_deref(),
            lazy_register: false,
        },
    }
}

/// Inspect the Project Store for `repo` when a command requires a git checkout (`af backlog`,
/// `af report`, `af project`, `af ant backlog`). Fails closed if checkout discovery, XDG state
/// lookup, or immutable Project Store header inspection fails.
fn inspect_required_project_store_for_pin(repo: &Path, pinned_version: &str) -> Option<String> {
    let xdg = match crate::xdg_state_root() {
        Ok(xdg) => xdg,
        Err(error) => {
            return Some(format!(
                "could not safely determine XDG state directory ({error})"
            ));
        }
    };
    match af_project::require_checkout(repo) {
        Ok(checkout) => {
            let project_dir = af_project::store_directory(&xdg, &checkout.project_id);
            active_work::inspect_project_store_header(&project_dir, pinned_version)
        }
        Err(error) => Some(format!(
            "could not safely determine the target Project Store ({error})"
        )),
    }
}

/// Inspect the Project Store for `repo` when a command lazily adopts or reads it (e.g.,
/// `project::register_lazily`, `project::register_delivered`, `project::brief::capture`,
/// `project::survey::after_onboard`). Non-checkouts (`NotGit`, `NoCommit`, `Shallow`) never open
/// a Project Store and return `None`; checkout discovery or Project Store errors fail closed.
fn inspect_lazy_project_store_for_pin(repo: &Path, pinned_version: &str) -> Option<String> {
    match af_project::locate(repo) {
        Ok(af_project::Located::Checkout(checkout)) => match crate::xdg_state_root() {
            Ok(xdg) => {
                let project_dir = af_project::store_directory(&xdg, &checkout.project_id);
                active_work::inspect_project_store_header(&project_dir, pinned_version)
            }
            Err(error) => Some(format!(
                "could not safely determine XDG state directory ({error})"
            )),
        },
        Ok(
            af_project::Located::NotGit
            | af_project::Located::NoCommit
            | af_project::Located::Shallow,
        ) => None,
        Err(error) => Some(format!(
            "could not safely determine the target Project Store ({error})"
        )),
    }
}

fn resolve_scenario_store_path_for_pin(
    subcommand_argv: &[String],
) -> Result<(PathBuf, bool), String> {
    match flag_path_in_slice(subcommand_argv, "--state") {
        Some(explicit) => {
            let normalized = active_work::validate_store_path_no_symlink(&explicit)
                .map_err(|reason| format!("Scenario {reason}"))?;
            crate::resolve_filesystem_path(&normalized)
                .map(|dir| (dir, false))
                .map_err(|error| format!("could not safely determine Scenario Store ({error})"))
        }
        None => crate::xdg_state_root()
            .and_then(|xdg| {
                let raw = xdg.join("af/scenarios");
                let normalized = active_work::validate_store_path_no_symlink(&raw)
                    .map_err(|reason| format!("Scenario {reason}"))?;
                crate::resolve_filesystem_path(&normalized)
            })
            .map(|dir| (dir, true))
            .map_err(|error| format!("could not safely determine Scenario Store ({error})")),
    }
}

fn inspect_absolute_task_store_for_pin(
    state: &Path,
    label: &str,
    pinned_version: &str,
) -> Option<String> {
    if !state.is_absolute() {
        return Some(format!(
            "could not safely determine {label} Task Store (path {} is not absolute)",
            state.display()
        ));
    }
    let normalized = match active_work::validate_store_path_no_symlink(state) {
        Ok(normalized) => normalized,
        Err(reason) => return Some(format!("{label} Task {reason}")),
    };
    match crate::resolve_filesystem_path(&normalized) {
        Ok(dir) => active_work::inspect_store_for_pin(&dir, pinned_version),
        Err(error) => Some(format!(
            "could not safely determine {label} Task Store ({error})"
        )),
    }
}

fn inspect_scenario_bundle_targets_for_pin(
    bundle: &af_scenario::contract::Bundle,
    pinned_version: &str,
) -> Option<String> {
    use af_scenario::contract::{Kind, Operation};

    let projects_root = crate::xdg_state_root()
        .ok()
        .map(|xdg| af_project::projects_root(&xdg));
    let canonical_projects_root = projects_root
        .as_deref()
        .and_then(|root| crate::resolve_filesystem_path(root).ok());
    for (def_name, def) in &bundle.definitions {
        for step in &def.steps {
            match &step.operation {
                Kind::Task { target } | Kind::CiDiagnosis { target } => {
                    if let Some(reason) = inspect_absolute_task_store_for_pin(
                        &target.state,
                        &format!("Scenario `{def_name}` step `{}`", step.id),
                        pinned_version,
                    ) {
                        return Some(reason);
                    }
                    if !target.repo.is_absolute() {
                        return Some(format!(
                            "could not safely determine Scenario `{def_name}` step `{}` repository (path {} is not absolute)",
                            step.id,
                            target.repo.display()
                        ));
                    }
                    if let Some(reason) =
                        inspect_lazy_project_store_for_pin(&target.repo, pinned_version)
                    {
                        return Some(reason);
                    }
                }
                Kind::FreshTask { template, .. } => {
                    if let Some(reason) = inspect_absolute_task_store_for_pin(
                        &template.state,
                        &format!("Scenario `{def_name}` template step `{}`", step.id),
                        pinned_version,
                    ) {
                        return Some(reason);
                    }
                    if !template.repo.is_absolute() {
                        return Some(format!(
                            "could not safely determine Scenario `{def_name}` template step `{}` repository (path {} is not absolute)",
                            step.id,
                            template.repo.display()
                        ));
                    }
                    if let Some(reason) =
                        inspect_lazy_project_store_for_pin(&template.repo, pinned_version)
                    {
                        return Some(reason);
                    }
                }
                Kind::Action { grant, .. }
                    if grant.adapter == "builtin"
                        && matches!(
                            grant.operation,
                            Operation::ReportCollectV1
                                | Operation::BacklogSettleV1
                                | Operation::BacklogDispatchV1
                        ) =>
                {
                    let dest = Path::new(&grant.destination);
                    let resolved_dest = crate::resolve_filesystem_path(dest).ok();
                    let under_projects = grant.operation == Operation::ReportCollectV1
                        || projects_root
                            .as_deref()
                            .is_some_and(|root| dest.starts_with(root))
                        || canonical_projects_root
                            .as_deref()
                            .zip(resolved_dest.as_deref())
                            .is_some_and(|(root, r)| r.starts_with(root));
                    if dest.is_absolute()
                        && under_projects
                        && let Some(reason) =
                            active_work::inspect_project_store_header(dest, pinned_version)
                    {
                        return Some(reason);
                    }
                }
                Kind::Scenario { .. }
                | Kind::Action { .. }
                | Kind::Decision { .. }
                | Kind::Wait { .. } => {}
            }
        }
    }
    None
}

fn inspect_scenario_policy_targets_for_pin(
    policy: &af_scenario::contract::Policy,
    pinned_version: &str,
) -> Option<String> {
    if let Some(scope) = &policy.implementation_startup {
        if let Some(reason) = inspect_absolute_task_store_for_pin(
            &scope.task_state,
            "Scenario policy implementation_startup",
            pinned_version,
        ) {
            return Some(reason);
        }
        if let Some(reason) = inspect_lazy_project_store_for_pin(&scope.repo, pinned_version) {
            return Some(reason);
        }
    }
    for (name, scope) in &policy.performance_publications {
        if let Some(reason) = inspect_absolute_task_store_for_pin(
            &scope.task_state,
            &format!("Scenario policy performance_publications `{name}`"),
            pinned_version,
        ) {
            return Some(reason);
        }
        if let Some(reason) = inspect_lazy_project_store_for_pin(&scope.repo, pinned_version) {
            return Some(reason);
        }
    }
    if let Ok(xdg) = crate::xdg_state_root() {
        let projects_root = af_project::projects_root(&xdg);
        let canonical_projects_root = crate::resolve_filesystem_path(&projects_root).ok();
        for root in &policy.file_roots {
            let resolved = crate::resolve_filesystem_path(root).ok();
            let under_projects = root.starts_with(&projects_root)
                || canonical_projects_root
                    .as_deref()
                    .zip(resolved.as_deref())
                    .is_some_and(|(pr, r)| r.starts_with(pr));
            if under_projects
                && let Some(reason) =
                    active_work::inspect_project_store_header(root, pinned_version)
            {
                return Some(reason);
            }
        }
    }
    None
}

fn inspect_scenario_world_targets_for_pin(
    world: &af_scenario::store::World,
    pinned_version: &str,
) -> Option<String> {
    for (run_id, run) in &world.runs {
        if let Some(reason) =
            inspect_scenario_bundle_targets_for_pin(&run.pin.bundle, pinned_version)
        {
            return Some(reason);
        }
        if let Some(reason) =
            inspect_scenario_policy_targets_for_pin(&run.pin.policy, pinned_version)
        {
            return Some(reason);
        }
        for target in run.fresh_tasks.values() {
            if let Some(reason) = inspect_absolute_task_store_for_pin(
                &target.state,
                &format!("Scenario Run `{run_id}` fresh Task"),
                pinned_version,
            ) {
                return Some(reason);
            }
            if let Some(reason) = inspect_lazy_project_store_for_pin(&target.repo, pinned_version) {
                return Some(reason);
            }
        }
    }
    for ant in world.ants.values() {
        if let Some(reason) =
            inspect_scenario_bundle_targets_for_pin(&ant.pin.definition.scenario, pinned_version)
        {
            return Some(reason);
        }
        if let Some(reason) =
            inspect_scenario_policy_targets_for_pin(&ant.pin.scenario.policy, pinned_version)
        {
            return Some(reason);
        }
    }
    None
}

fn inspect_scenario_definition_for_pin(
    subcommand_argv: &[String],
    is_ant: bool,
    pinned_version: &str,
) -> Option<String> {
    let Some(file) = flag_path_in_slice(subcommand_argv, "--file") else {
        return Some("could not safely determine Scenario --file definition path".to_string());
    };
    let Some(authority) = flag_path_in_slice(subcommand_argv, "--authority") else {
        return Some("could not safely determine Scenario --authority policy path".to_string());
    };
    let bundle_conflict = if is_ant {
        match af_scenario::store::definition::<af_scenario::schedule::Ant>(&file) {
            Ok(ant) => inspect_scenario_bundle_targets_for_pin(&ant.scenario, pinned_version),
            Err(error) => Some(format!(
                "could not safely inspect Ant definition {} ({error})",
                file.display()
            )),
        }
    } else {
        match af_scenario::store::definition::<af_scenario::contract::Bundle>(&file) {
            Ok(bundle) => inspect_scenario_bundle_targets_for_pin(&bundle, pinned_version),
            Err(error) => Some(format!(
                "could not safely inspect Scenario definition {} ({error})",
                file.display()
            )),
        }
    };
    bundle_conflict.or_else(|| match af_scenario::store::policy(&authority) {
        Ok(policy) => inspect_scenario_policy_targets_for_pin(&policy, pinned_version),
        Err(error) => Some(format!(
            "could not safely inspect Scenario authority policy {} ({error})",
            authority.display()
        )),
    })
}

/// Inspect EVERY Project Store under `$XDG_STATE_HOME/af/project/*` whose recurring backlog
/// enrollment (`backlog-schedule.json`) shares `selected_scenario_store`, plus its enrolled
/// `task_state` and `repo`, before `af ant tick` or `af ant scheduler run` can open them for
/// writing. Fails closed on any directory, metadata, symlink, or enrollment parse error.
fn inspect_enrolled_projects_for_scenario_store(
    selected_scenario_store: &Path,
    pinned_version: &str,
) -> Option<String> {
    let xdg = match crate::xdg_state_root() {
        Ok(xdg) => xdg,
        Err(error) => {
            return Some(format!(
                "could not safely determine XDG state directory ({error})"
            ));
        }
    };
    let selected_resolved = match crate::resolve_filesystem_path(selected_scenario_store) {
        Ok(path) => path,
        Err(error) => {
            return Some(format!(
                "could not safely resolve Scenario Store {} ({error})",
                selected_scenario_store.display()
            ));
        }
    };
    let projects_root = af_project::projects_root(&xdg);
    match std::fs::symlink_metadata(&projects_root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "could not safely inspect Project Stores root {} ({error})",
                projects_root.display()
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Some(format!(
                "Project Stores root {} is a symlink or not a directory",
                projects_root.display()
            ));
        }
        Ok(_) => {}
    }
    let entries = match std::fs::read_dir(&projects_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "could not safely list Project Stores under {} ({error})",
                projects_root.display()
            ));
        }
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                return Some(format!(
                    "could not safely read Project Store entry under {} ({error})",
                    projects_root.display()
                ));
            }
        };
        let path = entry.path();
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Some(format!(
                    "Project Store directory {} is a symlink",
                    path.display()
                ));
            }
            Ok(meta) if meta.is_dir() => dirs.push(path),
            Ok(_) => {}
            Err(error) => {
                return Some(format!(
                    "could not safely inspect Project Store entry {} ({error})",
                    path.display()
                ));
            }
        }
    }
    dirs.sort();

    for project_dir in dirs {
        let enrollment_path = project_dir.join(af_project::backlog::batch::ENROLLMENT_FILE);
        match std::fs::symlink_metadata(&enrollment_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Some(format!(
                    "could not safely inspect backlog enrollment {} ({error})",
                    enrollment_path.display()
                ));
            }
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Some(format!(
                    "backlog enrollment {} is a symlink or not a regular file",
                    enrollment_path.display()
                ));
            }
            Ok(_) => {}
        }
        let bytes = match af_scenario::store::read(&enrollment_path, 16_384) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Some(format!(
                    "could not safely read backlog enrollment {} ({error})",
                    enrollment_path.display()
                ));
            }
        };
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                return Some(format!(
                    "could not safely parse backlog enrollment {} ({error})",
                    enrollment_path.display()
                ));
            }
        };
        let Some(scope) = value.get("scope").and_then(serde_json::Value::as_object) else {
            return Some(format!(
                "backlog enrollment {} is missing `scope`",
                enrollment_path.display()
            ));
        };
        let Some(enrolled_store_str) = scope
            .get("scenario_state")
            .and_then(serde_json::Value::as_str)
        else {
            return Some(format!(
                "backlog enrollment {} is missing `scope.scenario_state`",
                enrollment_path.display()
            ));
        };
        let enrolled_store = PathBuf::from(enrolled_store_str);
        let enrolled_normalized = match active_work::validate_store_path_no_symlink(&enrolled_store)
        {
            Ok(normalized) => normalized,
            Err(reason) => {
                return Some(format!(
                    "backlog enrollment {} scenario_state {reason}",
                    enrollment_path.display()
                ));
            }
        };
        let enrolled_resolved = match crate::resolve_filesystem_path(&enrolled_normalized) {
            Ok(path) => path,
            Err(error) => {
                return Some(format!(
                    "could not safely resolve backlog enrollment {} scenario_state ({error})",
                    enrollment_path.display()
                ));
            }
        };
        let shares_store = enrolled_store == selected_scenario_store
            || enrolled_store == selected_resolved
            || enrolled_resolved == selected_scenario_store
            || enrolled_resolved == selected_resolved;
        if !shares_store {
            continue;
        }
        if let Some(reason) =
            active_work::inspect_project_store_header(&project_dir, pinned_version)
        {
            return Some(reason);
        }
        if let Some(project_id) = scope.get("project_id").and_then(serde_json::Value::as_str) {
            let by_id = af_project::store_directory(&xdg, project_id);
            if by_id != project_dir
                && let Some(reason) =
                    active_work::inspect_project_store_header(&by_id, pinned_version)
            {
                return Some(reason);
            }
        }
        match scope.get("task_state").and_then(serde_json::Value::as_str) {
            Some(task_state) => {
                if let Some(reason) = inspect_absolute_task_store_for_pin(
                    Path::new(task_state),
                    &format!("enrolled Project {} backlog", project_dir.display()),
                    pinned_version,
                ) {
                    return Some(reason);
                }
            }
            None => {
                return Some(format!(
                    "backlog enrollment {} is missing `scope.task_state`",
                    enrollment_path.display()
                ));
            }
        }
        match scope.get("repo").and_then(serde_json::Value::as_str) {
            Some(repo) => {
                if let Some(reason) =
                    inspect_lazy_project_store_for_pin(Path::new(repo), pinned_version)
                {
                    return Some(reason);
                }
            }
            None => {
                return Some(format!(
                    "backlog enrollment {} is missing `scope.repo`",
                    enrollment_path.display()
                ));
            }
        }
    }
    None
}

fn inspect_scenario_and_task_for_pin(
    subcommand_argv: &[String],
    inspect_world_targets: bool,
    pinned_version: &str,
) -> Option<String> {
    let scenario_conflict = match resolve_scenario_store_path_for_pin(subcommand_argv) {
        Ok((dir, is_default)) => {
            match active_work::inspect_scenario_store_for_pin_world(&dir, is_default) {
                Ok(Some(world)) if inspect_world_targets => {
                    inspect_scenario_world_targets_for_pin(&world, pinned_version)
                }
                Ok(_) => None,
                Err(reason) => Some(reason),
            }
        }
        Err(reason) => Some(reason),
    };
    scenario_conflict.or_else(|| {
        let task_state = flag_path_in_slice(subcommand_argv, "--task-state")?;
        let normalized = match active_work::validate_store_path_no_symlink(&task_state) {
            Ok(normalized) => normalized,
            Err(reason) => return Some(format!("referenced Task {reason}")),
        };
        match crate::resolve_filesystem_path(&normalized) {
            Ok(dir) => active_work::inspect_store_for_pin(&dir, pinned_version),
            Err(error) => Some(format!(
                "could not safely determine referenced Task Store ({error})"
            )),
        }
    })
}

fn inspect_afl_stores_for_pin() -> Option<String> {
    match crate::xdg_state_root() {
        Ok(xdg) => [xdg.join("afl"), xdg.join("af/afl")]
            .into_iter()
            .find_map(|dir| active_work::inspect_afl_store_for_pin(&dir)),
        Err(error) => Some(format!("could not safely determine AFL Store ({error})")),
    }
}

fn inspect_storage_for_pin(request: &Request) -> Option<String> {
    let pinned_repo_conflict = request
        .lock
        .as_deref()
        .and_then(|lock| lock.parent()?.parent())
        .and_then(|repo| {
            let task_conflict = std::fs::canonicalize(repo)
                .map_err(|error| format!("resolving repository {}: {error}", repo.display()))
                .and_then(|canonical| {
                    let xdg = crate::xdg_state_root()?;
                    crate::task_commands::default_task_state(&xdg, &canonical)
                })
                .map_or_else(
                    |error| {
                        Some(format!(
                            "could not safely determine the target Task Store ({error})"
                        ))
                    },
                    |dir| active_work::inspect_store_for_pin(&dir, &request.version),
                );
            task_conflict.or_else(|| inspect_lazy_project_store_for_pin(repo, &request.version))
        });
    pinned_repo_conflict.or_else(|| active_work::inspect_storage_stores_for_pin(&request.version))
}

fn resolve_workspace_store_for_pin(
    repo: &Path,
    workspace: &str,
    lazy_register: bool,
    pinned_version: &str,
) -> Result<PathBuf, String> {
    let checkout = af_project::require_checkout(repo)?;
    let xdg = crate::xdg_state_root()?;
    let project_dir = af_project::store_directory(&xdg, &checkout.project_id);
    match std::fs::symlink_metadata(&project_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => {
            if let Some(reason) =
                active_work::inspect_project_store_header(&project_dir, pinned_version)
            {
                return Err(reason);
            }
            let resolved = af_project::resolve_workspace_state_immutable(
                &xdg,
                &checkout.project_id,
                workspace,
            )?;
            match active_work::inspect_wal(&project_dir.join("events.sqlite")) {
                active_work::WalState::AbsentOrEmpty => {}
                active_work::WalState::NonEmpty => {
                    return Err(format!(
                        "Project Store {} gained uncheckpointed WAL frames during inspection",
                        project_dir.display()
                    ));
                }
                active_work::WalState::Unreadable(error) => {
                    return Err(format!(
                        "Project Store {} WAL sidecar could not be verified ({error})",
                        project_dir.display()
                    ));
                }
            }
            return Ok(resolved);
        }
    }
    if lazy_register {
        let auto_label =
            af_project::label_from_name(checkout.toplevel.file_name().unwrap_or_default());
        if workspace == auto_label {
            return crate::task_commands::default_task_state(&xdg, &checkout.toplevel);
        }
    }
    Err(format!(
        "Workspace `{workspace}` cannot be resolved safely before fallback (no Project Store at {})",
        project_dir.display()
    ))
}

fn resolve_task_store_for_pin(
    selector: &TaskStoreSelector<'_>,
    pinned_version: &str,
) -> Result<PathBuf, String> {
    if let Some(state) = selector.state {
        let normalized = active_work::validate_store_path_no_symlink(state)?;
        return crate::resolve_filesystem_path(&normalized);
    }
    if let Some(workspace) = selector.workspace {
        let resolved = resolve_workspace_store_for_pin(
            selector.repo,
            workspace,
            selector.lazy_register,
            pinned_version,
        )?;
        let normalized = active_work::validate_store_path_no_symlink(&resolved)?;
        return Ok(normalized);
    }
    let canonical = std::fs::canonicalize(selector.repo)
        .map_err(|error| format!("resolving repository {}: {error}", selector.repo.display()))?;
    let xdg = crate::xdg_state_root()?;
    crate::task_commands::default_task_state(&xdg, &canonical)
}

fn inspect_selector_for_pin(
    selector: &TaskStoreSelector<'_>,
    pinned_version: &str,
) -> Option<String> {
    match resolve_task_store_for_pin(selector, pinned_version) {
        Ok(store_dir) => active_work::inspect_store_for_pin(&store_dir, pinned_version),
        Err(resolution_error) => Some(format!(
            "could not safely determine the target Task Store ({resolution_error})"
        )),
    }
}

/// Refuse falling back to this newer binary under an uninstalled older project pin when any
/// Store the command will open, adopt, or lazily register cannot be determined safely or already
/// exists with state written by another release, mixed writers, an uncheckpointed WAL, or
/// unfinished work.
fn refuse_if_pin_store_conflicts(
    argv: &[String],
    request: &Request,
    why: &str,
    reason: &str,
    fix: &str,
) {
    use crate::cli::{
        Command as C, ProjectCli, ProjectCommand, ProviderCommand, ReviewCommand, SelfCommand,
        TaskCommand, WorkspaceCommand,
    };
    use crate::scenario::{AntCommand, ScenarioCommand, SchedulerCommand};
    use clap::Parser as _;

    let parsed = match crate::cli::Af::try_parse_from(argv) {
        Ok(parsed) => parsed,
        // Usage errors / `--help` / `--version` exit inside clap without touching any Store.
        Err(_) => return,
    };
    let Some(command) = parsed.command else {
        return;
    };
    let subcommand_argv = &argv[command_index(argv).min(argv.len())..];

    // Guard every Project Store touched by main.rs's lazy-registration (`af task plan|start`,
    // `af review plan|run`, `af onboard --apply`) and post-delivery (`af task deliver`) hooks,
    // even when an explicit `--state <fresh-dir>` is given without `--workspace`.
    let lazy_project_conflict = crate::project::lazy_target(&command)
        .and_then(|lazy| inspect_lazy_project_store_for_pin(&lazy.repo, &request.version));
    let delivered_project_conflict = match &command {
        C::Task {
            command: TaskCommand::Deliver { repo, .. },
        } => inspect_lazy_project_store_for_pin(repo, &request.version),
        _ => None,
    };

    // Exhaustive over EVERY `cli::Command` variant (no wildcard fallback): adding a new command
    // forces explicit classification of every Store it reads, writes, adopts, or registers.
    let command_conflict = lazy_project_conflict
        .or(delivered_project_conflict)
        .or_else(|| match &command {
            C::Task { command } => {
                let task_conflict = task_store_selector(command)
                    .and_then(|selector| inspect_selector_for_pin(&selector, &request.version));
                let brief_project_conflict = match command {
                    TaskCommand::Run {
                        from: Some(_),
                        inspect,
                        ..
                    } => inspect_lazy_project_store_for_pin(&inspect.repo, &request.version),
                    _ => None,
                };
                task_conflict.or(brief_project_conflict)
            }
            C::Review(review) => {
                let selector = review_store_selector(&review.command);
                let task_conflict = inspect_selector_for_pin(&selector, &request.version);
                let brief_project_conflict = match &review.command {
                    ReviewCommand::Continue { inspect, .. }
                    | ReviewCommand::Decide { inspect, .. } => {
                        inspect_lazy_project_store_for_pin(&inspect.repo, &request.version)
                    }
                    ReviewCommand::Run(_)
                    | ReviewCommand::Plan(_)
                    | ReviewCommand::Inspect { .. }
                    | ReviewCommand::Show { .. }
                    | ReviewCommand::Ledger { .. }
                    | ReviewCommand::Report { .. }
                    | ReviewCommand::Resume { .. }
                    | ReviewCommand::Export { .. }
                    | ReviewCommand::DecisionContext { .. } => None,
                };
                task_conflict.or(brief_project_conflict)
            }
            C::Backlog { command: _ } => {
                let repo = parsed.repo.as_deref().unwrap_or(Path::new("."));
                inspect_required_project_store_for_pin(repo, &request.version)
            }
            C::Report { command } => {
                let repo = parsed.repo.as_deref().unwrap_or(Path::new("."));
                let project_conflict =
                    inspect_required_project_store_for_pin(repo, &request.version);
                let scenario_conflict = match command {
                    crate::report::Command::Collection {
                        command: crate::report::CollectionCommand::Run { .. },
                        ..
                    } => match crate::xdg_state_root() {
                        Ok(xdg) => match active_work::inspect_scenario_store_for_pin_world(
                            &xdg.join("af/scenarios"),
                            true,
                        ) {
                            Ok(Some(world)) => {
                                inspect_scenario_world_targets_for_pin(&world, &request.version)
                            }
                            Ok(None) => None,
                            Err(reason) => Some(reason),
                        },
                        Err(error) => Some(format!(
                            "could not safely determine Scenario Store ({error})"
                        )),
                    },
                    crate::report::Command::Record(_)
                    | crate::report::Command::CollectionScenario
                    | crate::report::Command::Collection {
                        command:
                            crate::report::CollectionCommand::Export { .. }
                            | crate::report::CollectionCommand::Accept { .. }
                            | crate::report::CollectionCommand::Ack { .. }
                            | crate::report::CollectionCommand::Outbox
                            | crate::report::CollectionCommand::Show
                            | crate::report::CollectionCommand::Freeze { .. }
                            | crate::report::CollectionCommand::Analyze { .. }
                            | crate::report::CollectionCommand::Withdraw { .. },
                        ..
                    } => None,
                };
                project_conflict.or(scenario_conflict)
            }
            C::Project { command } => {
                let project_conflict =
                    inspect_required_project_store_for_pin(Path::new("."), &request.version);
                project_conflict.or_else(|| match command {
                    ProjectCli::Core(ProjectCommand::Workspace {
                        command: WorkspaceCommand::Add { path, state, .. },
                    }) => {
                        let target = if let Some(explicit) = state {
                            active_work::validate_store_path_no_symlink(explicit)
                                .and_then(|normalized| crate::resolve_filesystem_path(&normalized))
                        } else {
                            std::fs::canonicalize(path)
                                .map_err(|error| format!("resolving {}: {error}", path.display()))
                                .and_then(|canon| {
                                    let xdg = crate::xdg_state_root()?;
                                    crate::task_commands::default_task_state(&xdg, &canon)
                                })
                        };
                        match target {
                            Ok(store_dir) => {
                                active_work::inspect_store_for_pin(&store_dir, &request.version)
                            }
                            Err(error) => Some(format!(
                                "could not safely determine Workspace Task Store ({error})"
                            )),
                        }
                    }
                    ProjectCli::Core(ProjectCommand::Workspace {
                        command: WorkspaceCommand::Remove { label, .. },
                    }) => {
                        // `af project workspace remove` reads the removed Workspace's Task Store
                        // via `store_note(&paths.state)`. When the Project Store already exists,
                        // resolve `label` immutably and guard its Task Store as well.
                        let xdg = match crate::xdg_state_root() {
                            Ok(xdg) => xdg,
                            Err(error) => {
                                return Some(format!(
                                    "could not safely determine XDG state directory ({error})"
                                ));
                            }
                        };
                        let checkout = match af_project::require_checkout(Path::new(".")) {
                            Ok(checkout) => checkout,
                            Err(error) => {
                                return Some(format!(
                                    "could not safely determine the target Project Store ({error})"
                                ));
                            }
                        };
                        let project_dir = af_project::store_directory(&xdg, &checkout.project_id);
                        match std::fs::symlink_metadata(&project_dir) {
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                            _ => match resolve_workspace_store_for_pin(
                                Path::new("."),
                                label,
                                false,
                                &request.version,
                            ) {
                                Ok(store_dir) => {
                                    active_work::inspect_store_for_pin(&store_dir, &request.version)
                                }
                                Err(error) => Some(format!(
                                    "could not safely determine Workspace `{label}` Task Store ({error})"
                                )),
                            },
                        }
                    }
                    ProjectCli::Brief { .. }
                    | ProjectCli::Core(
                        ProjectCommand::Show { .. }
                        | ProjectCommand::Workspaces { .. }
                        | ProjectCommand::Survey { .. }
                        | ProjectCommand::Refresh { .. }
                        | ProjectCommand::History { .. }
                        | ProjectCommand::Workspace {
                            command: WorkspaceCommand::New { .. },
                        },
                    ) => None,
                })
            }
            C::Scenario { command } => {
                let inspect_world_targets = matches!(
                    command,
                    ScenarioCommand::Start { .. }
                        | ScenarioCommand::Resume { .. }
                        | ScenarioCommand::Drive { .. }
                        | ScenarioCommand::Cancel { .. }
                        | ScenarioCommand::ImplementationProof { .. }
                );
                let base_conflict = inspect_scenario_and_task_for_pin(
                    subcommand_argv,
                    inspect_world_targets,
                    &request.version,
                );
                let target_conflict = match command {
                    ScenarioCommand::Start { .. } | ScenarioCommand::Validate { .. } => {
                        inspect_scenario_definition_for_pin(subcommand_argv, false, &request.version)
                            .or_else(|| {
                                inspect_lazy_project_store_for_pin(Path::new("."), &request.version)
                            })
                    }
                    ScenarioCommand::Prepare {
                        repo, task_state, ..
                    }
                    | ScenarioCommand::TemplatePin {
                        repo, task_state, ..
                    }
                    | ScenarioCommand::EvidenceSource {
                        repo, task_state, ..
                    }
                    | ScenarioCommand::PerformanceProof {
                        repo, task_state, ..
                    }
                    | ScenarioCommand::CandidateSource {
                        repo, task_state, ..
                    }
                    | ScenarioCommand::ExperimentSource {
                        repo, task_state, ..
                    } => active_work::validate_store_path_no_symlink(task_state)
                        .and_then(|normalized| crate::resolve_filesystem_path(&normalized))
                        .map_or_else(
                            |error| {
                                Some(format!(
                                    "could not safely determine referenced Task Store ({error})"
                                ))
                            },
                            |dir| active_work::inspect_store_for_pin(&dir, &request.version),
                        )
                        .or_else(|| inspect_lazy_project_store_for_pin(repo, &request.version)),
                    ScenarioCommand::Resume { .. }
                    | ScenarioCommand::Drive { .. }
                    | ScenarioCommand::Cancel { .. }
                    | ScenarioCommand::ImplementationProof { .. } => {
                        inspect_lazy_project_store_for_pin(Path::new("."), &request.version)
                    }
                    ScenarioCommand::Output { .. }
                    | ScenarioCommand::Roadmap { .. }
                    | ScenarioCommand::Show { .. }
                    | ScenarioCommand::List { .. }
                    | ScenarioCommand::DriverStatus { .. }
                    | ScenarioCommand::DecisionPayload { .. }
                    | ScenarioCommand::Decide { .. } => None,
                };
                base_conflict.or(target_conflict)
            }
            C::Ant { command } => {
                let inspect_world_targets = matches!(
                    command,
                    AntCommand::Tick { .. }
                        | AntCommand::Scheduler {
                            command: SchedulerCommand::Run { .. },
                        }
                );
                let base_conflict = inspect_scenario_and_task_for_pin(
                    subcommand_argv,
                    inspect_world_targets,
                    &request.version,
                );
                let target_conflict = match command {
                    AntCommand::Backlog {
                        command: backlog_cmd,
                        ..
                    } => match backlog_cmd {
                        crate::scenario::backlog::Command::Validate { .. }
                        | crate::scenario::backlog::Command::Enroll { .. } => {
                            let repo = flag_path_in_slice(subcommand_argv, "--repo")
                                .unwrap_or_else(|| PathBuf::from("."));
                            inspect_required_project_store_for_pin(&repo, &request.version)
                        }
                        crate::scenario::backlog::Command::Show { repo }
                        | crate::scenario::backlog::Command::Pause { repo }
                        | crate::scenario::backlog::Command::Resume { repo } => {
                            inspect_required_project_store_for_pin(repo, &request.version)
                        }
                    },
                    AntCommand::Add { .. } | AntCommand::Validate { .. } => {
                        inspect_scenario_definition_for_pin(subcommand_argv, true, &request.version)
                    }
                    AntCommand::Tick { .. }
                    | AntCommand::Scheduler {
                        command: SchedulerCommand::Run { .. },
                    } => {
                        // `backlog::tick` scans EVERY enrolled Project Store sharing the selected
                        // Scenario Store (not just the current checkout's Project Store) and opens
                        // matching Project Stores for writing! Guard every one of them immutably.
                        let enrolled_conflict =
                            match resolve_scenario_store_path_for_pin(subcommand_argv) {
                                Ok((scenario_store, _)) => {
                                    inspect_enrolled_projects_for_scenario_store(
                                        &scenario_store,
                                        &request.version,
                                    )
                                }
                                Err(reason) => Some(reason),
                            };
                        enrolled_conflict.or_else(|| {
                            inspect_lazy_project_store_for_pin(Path::new("."), &request.version)
                        })
                    }
                    AntCommand::Output { .. }
                    | AntCommand::Show { .. }
                    | AntCommand::List { .. }
                    | AntCommand::Enable { .. }
                    | AntCommand::Pause { .. }
                    | AntCommand::Disable { .. }
                    | AntCommand::CancelActive { .. }
                    | AntCommand::Scheduler {
                        command: SchedulerCommand::Stop { .. } | SchedulerCommand::Status { .. },
                    } => None,
                };
                base_conflict.or(target_conflict)
            }
            C::Provider { command } => match command {
                ProviderCommand::Doctor(args) => {
                    let selector = TaskStoreSelector {
                        repo: args.inspect.repo.as_path(),
                        state: args.inspect.state.as_deref(),
                        workspace: args.inspect.workspace.as_deref(),
                        lazy_register: false,
                    };
                    inspect_selector_for_pin(&selector, &request.version)
                }
                ProviderCommand::Detect { .. }
                | ProviderCommand::Disable { .. }
                | ProviderCommand::Enable { .. }
                | ProviderCommand::Status { .. }
                | ProviderCommand::Models { .. }
                | ProviderCommand::Setup { .. }
                | ProviderCommand::Add { .. }
                | ProviderCommand::Remove { .. }
                | ProviderCommand::Auth { .. }
                | ProviderCommand::Recover => None,
            },
            C::SelfCmd { command } => match command {
                SelfCommand::Optimize { repo, state, .. } => {
                    let selector = TaskStoreSelector {
                        repo: repo.as_path(),
                        state: state.as_deref(),
                        workspace: None,
                        lazy_register: false,
                    };
                    inspect_selector_for_pin(&selector, &request.version)
                        .or_else(|| inspect_lazy_project_store_for_pin(repo, &request.version))
                }
                SelfCommand::Status { .. }
                | SelfCommand::Update { .. }
                | SelfCommand::Channel { .. }
                | SelfCommand::Rollback
                | SelfCommand::Install { .. }
                | SelfCommand::Remove { .. }
                | SelfCommand::Prune
                | SelfCommand::SetupShell { .. }
                | SelfCommand::Uninstall { .. }
                | SelfCommand::Man { .. }
                | SelfCommand::RefreshCheck => None,
            },
            // `af onboard --apply` is guarded by `lazy_project_conflict` above; preview and
            // `--refresh-lock` never open any Store.
            C::Onboard(_) => None,
            // `af storage` / `af storage prune` inventory and open registered Task & Project Stores.
            C::Storage { .. } => inspect_storage_for_pin(request),
            // Early-dispatched in main.rs; guarded here for defense-in-depth.
            C::Fleet(_) | C::Lang { .. } => inspect_afl_stores_for_pin(),
            // Stateless, machine-local, or exempt-from-dispatch commands that open no Task,
            // Project, Scenario, or AFL Store under fallback dispatch.
            C::Auth(_)
            | C::Worker(_)
            | C::Infra(_)
            | C::Cluster(_)
            | C::Catalog { .. }
            | C::Telemetry { .. }
            | C::Config { .. }
            | C::Completions { .. }
            | C::Doctor(_)
            | C::Setup { .. }
            | C::Help { .. }
            | C::Schema { .. } => None,
        });
    let Some(store_reason) = command_conflict else {
        return;
    };
    eprintln!(
        "af: {why}, and that release is not installed ({reason}); refusing to run af {VERSION} against incompatible or unfinished state: {store_reason}\n\
         No implicit Store migration is performed, existing Stores are never deleted, and af {VERSION} must not open Stores written by af {0}.\n\
         Safe choices:\n\
           1. Install and finish work on the pinned version: {fix}\n\
           2. Keep the old Store untouched and run af {VERSION} with fresh state: rerun with `--state <new-dir>`\n\
           3. After finishing or archiving old work, update the pin: `af onboard --refresh-lock --af {VERSION}`",
        request.version
    );
    std::process::exit(1);
}

/// The requested release is not installed and will not be, for `reason`. Fail closed whenever
/// running on would mean an older binary interpreting a newer release's pin, or ignoring an
/// explicit request, or running a newer binary against an older pin's existing Store. An older
/// pin under a newer binary with no conflicting Store is the #47 case: return, so this binary
/// runs, and say so.
fn not_installed(argv: &[String], request: &Request, why: &str, reason: &str) {
    let explicit = request.lock.is_none();
    let newer = match (Version::parse(&request.version), Version::parse(VERSION)) {
        (Ok(pinned), Ok(running)) => pinned > running,
        _ => true,
    };
    let fix = if request.lock.is_some() && request.digest.is_none() {
        format!(
            "af onboard --refresh-lock --af {0} (online, records digests), or af self install {0} to trust the release checksums",
            request.version
        )
    } else {
        format!("af self install {}", request.version)
    };
    if explicit || newer {
        eprintln!(
            "af: {why}, {} this af {VERSION}, and that release is not installed ({reason}) — fix: {fix}",
            if explicit { "not" } else { "newer than" }
        );
        std::process::exit(1);
    }
    refuse_if_pin_store_conflicts(argv, request, why, reason, &fix);
    eprintln!(
        "af: {why}; that release is not installed ({reason}), so this af {VERSION} runs instead — fix: {fix}"
    );
}

// ------------------------------------------------------------------------------------------
// update policy: the detached check and the notice

fn ci() -> bool {
    std::env::var_os("CI")
        .is_some_and(|value| !value.is_empty() && value != "0" && value != "false")
}

/// Set once this process has spawned the detached check, so a dispatch whose exec failed and
/// that runs its command after all does not spawn a second one.
static CHECK_SCHEDULED: AtomicBool = AtomicBool::new(false);

/// The update policy for this invocation, when it takes part in the check at all: never for a
/// command exempt from dispatch (help, version, `self`, `config`, `doctor`, completions, the
/// browser),
/// offline, under CI, with `update_check = false`, or with `auto_update = "never"`.
fn update_policy(argv: &[String]) -> Option<(Paths, SelfPolicy)> {
    if exempt_from_dispatch(argv) || private_report_invocation(argv) || offline() || ci() {
        return None;
    }
    let paths = paths().ok()?;
    let policy = config::load_machine()
        .and_then(|config| config.self_policy())
        .ok()?;
    checks_enabled(&policy).then_some((paths, policy))
}

fn checks_enabled(policy: &SelfPolicy) -> bool {
    policy.update_check && policy.auto_update != AutoUpdate::Never
}

/// Whether the cached check is due at `now`: checks are enabled and the last attempt, answered
/// or not, is at least `check_every` old. `check_every` throttles invocations; nothing runs
/// between them.
fn check_due(policy: &SelfPolicy, cache: &CheckCache, now: u64) -> bool {
    let last = cache.checked_at_epoch.max(cache.attempted_at_epoch);
    checks_enabled(policy) && now.saturating_sub(last) >= policy.check_every.as_secs().max(1)
}

/// Whether the cached notice may be printed: only to a person at a terminal, and never by a
/// `--json` run, whose output a program reads.
fn notice_wanted(argv: &[String], stderr_terminal: bool) -> bool {
    stderr_terminal && !argv.iter().any(|word| word == "--json")
}

/// Spawn the detached check when it is due, at most once per process, terminal or not. The
/// child holds none of this process's pipes and needs no terminal: its stdin, stdout and stderr
/// are null, and its own process group keeps a terminal's signals away from it. Its failure is
/// never this command's.
fn schedule_check(paths: &Paths, policy: &SelfPolicy) {
    if !check_due(policy, &read_cache(paths), epoch_now())
        || CHECK_SCHEDULED.swap(true, Ordering::SeqCst)
    {
        return;
    }
    // The check takes the lock this command creates: it never creates one itself, so one that
    // starts after an uninstall removed its files leaves them removed.
    if !matches!(
        create_check_lock_while_installed(paths, running_binary_present),
        Ok(Some(_))
    ) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(exe);
    command
        .args(["self", "refresh-check"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    if let Ok(child) = command.spawn() {
        log_scheduled_check(child.id());
    }
}

/// A debug build tells deterministic fixtures of every detached check it spawns, one line in
/// the file `AF_TEST_SELF_CHECK_LOG` names, so a test can tell "not scheduled" from "not yet
/// finished" without waiting. Production release binaries never read this setting.
fn log_scheduled_check(pid: u32) {
    #[cfg(debug_assertions)]
    {
        if let Some(path) = std::env::var_os("AF_TEST_SELF_CHECK_LOG")
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(file, "{pid}");
        }
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = pid;
    }
}

/// After a command's result is written: to a person at a terminal only, print the notice the
/// cache holds, then maybe spawn the detached check.
pub(crate) fn after_command(argv: &[String]) {
    // A dispatched af runs in place of the af that dispatched it, which scheduled the check
    // before its exec; a browser's command hand-off carries the same variable.
    if std::env::var_os(DISPATCHED_ENV).is_some() {
        return;
    }
    let Some((paths, policy)) = update_policy(argv) else {
        return;
    };
    // The notice comes first, so the check lock it may take is free again when the check this
    // command spawns asks for it.
    if notice_wanted(argv, std::io::stderr().is_terminal()) {
        print_notice(&paths, &policy);
    }
    schedule_check(&paths, &policy);
}

/// Print the notice the cache holds.
fn print_notice(paths: &Paths, policy: &SelfPolicy) {
    if let Some(notice) = take_notice(paths, policy) {
        eprintln!("{notice}");
    }
}

/// The notice the cache holds, read under the check lock, taken without waiting: while a check
/// holds it, that check may be replacing what the cache says, so neither notice is shown and the
/// cache stays as it is for a later command. An update notice is shown once: it is cleared under
/// the same lock, so a check's newer cache is never undone. It is shown only while the default
/// is still the one its activation left, by the [`DefaultMark`] it carries: an update or
/// rollback made since is the operator's, even one that ends at the same version, and the notice
/// it made stale is cleared unshown. The mark is read without the versions lock, never waiting
/// for it. The update notice is shown only once its clearing is written: a cache that could not
/// be replaced keeps it, unshown, for a later command. The lock is taken without creating its
/// file, as a check takes it: a command that finishes after `af self uninstall --purge` removed
/// it recreates nothing, and the purge holds it while it removes it.
fn take_notice(paths: &Paths, policy: &SelfPolicy) -> Option<String> {
    let Ok(Some(_check)) = try_lock_existing_check(paths) else {
        return None;
    };
    let mut cache = read_cache(paths);
    if let Some(updated) = cache.auto_updated.take() {
        if write_cache(paths, &cache).is_err() || default_mark(paths) != updated.default {
            return None;
        }
        Some(format!(
            "af self: updated the default from {} to {}; new shells run it",
            updated.from, updated.to
        ))
    } else if policy.auto_update == AutoUpdate::Notify
        && let Ok(running) = Version::parse(VERSION)
    {
        newer_release(&cache, &running, policy.channel).map(|(newer, command)| {
            format!("af {newer} is available (running {VERSION}) — {command}")
        })
    } else {
        None
    }
}

/// The release newer than `running` the cache names, with the command that installs it: the
/// channel's newest, or for a pre-release user the newest pre-release, through `--rc`. On the
/// nightly channel, the newest nightly's tag when [`nightly_newer`] says it is newer.
fn newer_release(
    cache: &CheckCache,
    running: &Version,
    channel: Channel,
) -> Option<(String, &'static str)> {
    if channel == Channel::Nightly {
        return cache
            .latest
            .as_deref()
            .filter(|tag| nightly_newer(tag, running))
            .map(|tag| (tag.to_string(), nightly_update_command(running)));
    }
    newer_on_release_channel(cache, running).map(|(newer, command)| (newer.to_string(), command))
}

/// The command that moves an af running `running` to the newest nightly: an update from a
/// nightly, the channel switch from anything else.
fn nightly_update_command(running: &Version) -> &'static str {
    if nightly_version_date(running).is_some() {
        "af self update"
    } else {
        "af self channel nightly"
    }
}

fn newer_on_release_channel(
    cache: &CheckCache,
    running: &Version,
) -> Option<(Version, &'static str)> {
    let parse = |version: Option<&str>| version.and_then(|version| Version::parse(version).ok());
    let latest = parse(cache.latest.as_deref());
    let prerelease = parse(cache.latest_prerelease.as_deref());
    match (latest, prerelease) {
        (latest, Some(prerelease))
            if !running.pre.is_empty()
                && prerelease > *running
                && latest.as_ref().is_none_or(|latest| prerelease > *latest) =>
        {
            Some((prerelease, "af self update --rc"))
        }
        (Some(latest), _) if latest > *running => Some((latest, "af self update")),
        _ => None,
    }
}

/// What a status says of the newest releases for an af running `running`: `latest X` alone only
/// when X is no older than a stable `running`; otherwise each qualified (`latest stable X`,
/// `latest pre-release Y`), and the command when a newer pre-release waits for a pre-release
/// user, so a release older than the one running is never shown as simply the latest.
fn latest_text(
    running: &Version,
    latest: Option<&str>,
    prerelease: Option<&str>,
    active_work_blocks_update: bool,
) -> String {
    let parse = |version: Option<&str>| version.and_then(|version| Version::parse(version).ok());
    let (latest, prerelease) = (parse(latest), parse(prerelease));
    let prerelease = prerelease.filter(|pre| latest.as_ref().is_none_or(|latest| pre > latest));
    if running.pre.is_empty()
        && prerelease.is_none()
        && let Some(latest) = &latest
        && latest >= running
    {
        return format!("latest {latest}");
    }
    let mut parts = Vec::new();
    if let Some(latest) = &latest {
        parts.push(if latest.pre.is_empty() {
            format!("latest stable {latest}")
        } else {
            format!("latest pre-release {latest}")
        });
    }
    if let Some(prerelease) = &prerelease {
        let mut part = format!("latest pre-release {prerelease}");
        if prerelease > running {
            let command = if active_work_blocks_update {
                format!("af self install {prerelease}")
            } else {
                "af self update --rc".to_string()
            };
            part.push_str(&format!(" (you run {running}: {command})"));
        }
        parts.push(part);
    }
    parts.join(" · ")
}

/// The check lock without waiting: `None` while another detached check holds it.
fn try_lock_check(paths: &Paths) -> Result<Option<std::fs::File>, String> {
    let file = create_check_lock(paths)?;
    let locked =
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_ok();
    if locked {
        note_lock_holder(&file);
    }
    Ok(locked.then_some(file))
}

/// Write into the check lock's file, just taken, when its holder took it: a later process that
/// finds the lock held can say since when (finding S2). Best effort: the lock is the flock, and
/// a file without the stamp is judged by its modification time.
fn note_lock_holder(file: &std::fs::File) {
    use std::io::{Seek as _, SeekFrom};
    let mut file = file;
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = write!(
        file,
        "started_at_epoch = {}\npid = {}\n",
        epoch_now(),
        std::process::id()
    );
}

/// How long a release check may hold the check lock before a status calls it stalled.
const STALE_CHECK_SECS: u64 = 3600;

/// Since when another process holds the check lock, when one does now: the stamp its holder
/// wrote, or the file's modification time. The lock is probed without waiting and released at
/// once; nothing is created.
fn check_held_since(paths: &Paths) -> Option<u64> {
    let path = paths.cache_file.with_extension("lock");
    let file = std::fs::OpenOptions::new().read(true).open(&path).ok()?;
    if rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockShared).is_ok() {
        return None;
    }
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix("started_at_epoch = "))
        .and_then(|value| value.trim().parse().ok())
        .or_else(|| {
            file.metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_secs())
        })
}

/// The report a release check stalled for over an hour gets: it is not a check, and the lock
/// it holds keeps every later one from starting until it goes.
fn stalled_check(paths: &Paths, since: u64) -> Option<String> {
    (epoch_now().saturating_sub(since) > STALE_CHECK_SECS).then(|| {
        format!(
            "a release check has been running since {}; fix: rm {}",
            iso(since),
            check_lock_path(paths).display()
        )
    })
}

/// The check lock's file.
fn check_lock_path(paths: &Paths) -> PathBuf {
    paths.cache_file.with_extension("lock")
}

/// The one command `af self status` names, as its JSON carries it: `rm` of a stalled check's
/// lock first; else the update to a pre-release newer than both the running af and `latest`,
/// as the text's `(you run …: af self update --rc)` says (or `af self install <pre>` when
/// unfinished work blocks switching the default); else none.
fn status_next_action(
    stalled_lock: Option<&Path>,
    latest: Option<&str>,
    prerelease: Option<&str>,
    active_work_blocks_update: bool,
) -> Option<String> {
    if let Some(lock) = stalled_lock {
        return Some(format!(
            "rm {}",
            shell_words::quote(&lock.display().to_string())
        ));
    }
    let parse = |version: Option<&str>| version.and_then(|version| Version::parse(version).ok());
    let running = Version::parse(running_version()).ok()?;
    let latest = parse(latest);
    parse(prerelease)
        .filter(|pre| latest.as_ref().is_none_or(|latest| pre > latest) && *pre > running)
        .map(|pre| {
            if active_work_blocks_update {
                format!("af self install {pre}")
            } else {
                "af self update --rc".to_string()
            }
        })
}

/// The check lock's file, created with its directory when missing.
fn create_check_lock(paths: &Paths) -> Result<std::fs::File, String> {
    let path = paths.cache_file.with_extension("lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("creating {}: {error}", parent.display()))?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("opening {}: {error}", path.display()))
}

/// The check lock's file for a check this command schedules, created only while the binary this
/// process runs is still installed (`present`). Asked under the versions lock, taken in the
/// versions directory as it stands and never creating it, which `af self uninstall` removes the
/// default and the versions under, a self-managed binary among them, before its purge: the file
/// is made before that teardown, and the purge removes it, or the binary is found gone and
/// nothing is made. The lock is taken without waiting: a finished command never waits for a
/// prune, an install or an uninstall holding it, and leaves this check to the next command.
/// Without a versions directory no self-managed binary is installed, so one still present is
/// another installer's, which no uninstall removes. `None` when the binary or its versions are
/// gone, or the versions lock is held.
fn create_check_lock_while_installed(
    paths: &Paths,
    present: impl Fn() -> bool,
) -> Result<Option<std::fs::File>, String> {
    let _versions = match std::fs::File::open(&paths.versions) {
        Ok(anchor) => match try_anchored_lock(paths, &anchor) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) | Err(_) => return Ok(None),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("opening {}: {error}", paths.versions.display())),
    };
    if !present() {
        return Ok(None);
    }
    create_check_lock(paths).map(Some)
}

/// The check lock for the detached check and for the notice, without waiting and without
/// creating anything: the command that schedules the check creates the lock's file first.
/// `None` while another holds it, and when the file is gone or was removed while this process
/// opened it, as `af self uninstall --purge` leaves it: neither recreates what a purge removed.
fn try_lock_existing_check(paths: &Paths) -> Result<Option<std::fs::File>, String> {
    use std::os::unix::fs::MetadataExt;

    let path = paths.cache_file.with_extension("lock");
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("opening {}: {error}", path.display())),
    };
    if rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        return Ok(None);
    }
    let linked = file
        .metadata()
        .map_err(|error| format!("inspecting {}: {error}", path.display()))?
        .nlink()
        > 0;
    if linked {
        note_lock_holder(&file);
    }
    Ok(linked.then_some(file))
}

/// Whether the binary this process runs is still installed where it was started from.
/// `af self uninstall` removes a self-managed one, and the installation a check would serve
/// goes with it.
fn running_binary_present() -> bool {
    std::env::current_exe()
        .and_then(std::fs::metadata)
        .is_ok_and(|metadata| metadata.is_file())
}

/// The detached child: refresh the cache, and under `always` install and activate.
pub(crate) fn refresh_check() -> Result<(), String> {
    let paths = paths()?;
    let policy = config::load_machine()?.self_policy()?;
    if offline() {
        return Ok(());
    }
    // Overlapping commands may each spawn a check; while one runs, the others leave. The cache's
    // other writers, a terminal consuming the update notice and `af self update`, take the same
    // lock without waiting, and `af self uninstall` refuses while a check holds it.
    let Some(_check) = try_lock_existing_check(&paths)? else {
        return Ok(());
    };
    // A check scheduled before an uninstall and started after it finds its binary gone, and
    // leaves without writing: the cache, the state and the versions stay as the uninstall left
    // them. While this check holds the lock, no uninstall starts.
    if !running_binary_present() {
        return Ok(());
    }
    let mut cache = read_cache(&paths);
    // Read again under the lock: two commands that saw the same stale cache spawn two checks,
    // and the later one leaves when the earlier one has answered, a failed query included.
    let now = epoch_now();
    if !check_due(&policy, &cache, now) {
        return Ok(());
    }
    attempt_check(&paths, &policy, &mut cache, now)
}

/// One attempt of the release check, under the check lock its caller holds: run it and write
/// the cache. A failed check is an attempt too, whatever failed: the query, the state's write
/// or an install. The cache records it still under the check lock, with its reason, so an
/// outage or a state that cannot be written costs one query per `check_every`, and what the
/// last good query found stays in the cache.
fn attempt_check(
    paths: &Paths,
    policy: &SelfPolicy,
    cache: &mut CheckCache,
    now: u64,
) -> Result<(), String> {
    cache.attempted_at_epoch = now;
    let checked = run_check(paths, policy, cache);
    cache.last_error = checked.as_ref().err().map(|error| check_error(error));
    let written = write_cache(paths, cache);
    checked.and(written)
}

/// Whether this check asks for pre-releases: on the `rc` and `nightly` channels (a nightly is a
/// pre-release), and whatever the channel while the running af is itself a pre-release
/// (finding E7).
fn asks_prereleases(policy: &SelfPolicy) -> bool {
    policy.channel != Channel::Stable
        || Version::parse(VERSION).is_ok_and(|running| !running.pre.is_empty())
}

/// The newest pre-release a check records beside the channel's newest: never a nightly, and
/// none on the nightly channel, whose user hears of nightlies only.
fn latest_prerelease_of(tags: &[String], channel: Channel) -> Option<Version> {
    newest(tags, Channel::Rc).filter(|newest| channel != Channel::Nightly && !newest.pre.is_empty())
}

/// The query, and under `always` the install and the activation, of a check that is due,
/// recording in `cache` what it found and what it activated. An error leaves in `cache` what
/// was found before it: never an activation that did not happen. On the nightly channel only an
/// af that runs a nightly is moved to a newer one: moving onto the channel is `af self channel`'s.
fn run_check(paths: &Paths, policy: &SelfPolicy, cache: &mut CheckCache) -> Result<(), String> {
    let tags = source(policy).tags(asks_prereleases(policy))?;
    let latest = channel_latest(&tags, policy.channel);
    cache.checked_at_epoch = epoch_now();
    cache.channel = policy.channel.name().into();
    cache.latest = latest.clone();
    cache.latest_prerelease =
        latest_prerelease_of(&tags, policy.channel).map(|newest| newest.to_string());
    // The default this check may replace, marked in the same critical section, before an
    // install that may take long: an explicit change made meanwhile is never overwritten.
    let observed = {
        // The state's other writers (activations, seen pins) hold the versions lock, so this
        // one does too, and a check never drops what they recorded meanwhile.
        let _versions = install_lock(paths)?;
        let mut state = read_state(paths);
        state.last_check = Some(iso_now());
        write_state(paths, &state)?;
        default_mark(paths)
    };
    if policy.auto_update == AutoUpdate::Always
        && let Some(latest) = &latest
        && let Ok(running) = Version::parse(VERSION)
        && running_receipt(paths).is_some()
    {
        let current = observed.version.as_deref().unwrap_or(VERSION);
        if active_work::evaluate_preflight(
            paths,
            current,
            latest,
            active_work::TransitionKind::Update,
        )
        .blocked
        {
            return Ok(());
        }
        let latest = if policy.channel == Channel::Nightly {
            if nightly_version_date(&running).is_none() || !nightly_newer(latest, &running) {
                return Ok(());
            }
            let (version, _) =
                install_nightly(paths, policy, latest, None).map_err(|error| error.to_string())?;
            if !Version::parse(&version).is_ok_and(|version| version > running) {
                return Ok(());
            }
            version
        } else {
            if !Version::parse(latest).is_ok_and(|latest| latest > running) {
                return Ok(());
            }
            if installed(paths, latest).is_none() {
                install(paths, policy, latest, None).map_err(|error| error.to_string())?;
            }
            latest.clone()
        };
        // Authoritative critical section: acquire the exclusive transition lock and versions
        // lock in global order, re-verify the observed default mark AND active work, and activate
        // atomically so no concurrent Store writer can start between discovery and `set_default`.
        let Ok(Some(_transition)) = transition_lock::try_lock_exclusive(paths) else {
            return Ok(());
        };
        require_self_managed(&latest)?;
        let _versions = install_lock(paths)?;
        if default_mark(paths) != observed {
            return Ok(());
        }
        let current_now = default_version(paths).unwrap_or_else(|| VERSION.to_string());
        if active_work::evaluate_preflight(
            paths,
            &current_now,
            &latest,
            active_work::TransitionKind::Update,
        )
        .blocked
        {
            return Ok(());
        }
        set_default_locked(paths, &latest)?;
        let default = default_mark(paths);
        cache.auto_updated = Some(AutoUpdated {
            from: observed.version.unwrap_or_else(|| VERSION.to_string()),
            to: latest,
            default,
        });
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------
// commands

/// `af self status --json`'s shape (`schemas/self-status-v3.json`).
const STATUS_SCHEMA: &str = "af/self-status@3";

#[derive(Serialize)]
struct StatusView {
    schema: &'static str,
    version: &'static str,
    target: &'static str,
    commit: &'static str,
    release_key: &'static str,
    running: PathBuf,
    receipt: Option<Receipt>,
    default: Option<String>,
    default_status: &'static str,
    installed: Vec<String>,
    pin: Option<PinView>,
    pinned_projects: Vec<SeenPin>,
    /// When a release check last answered.
    last_check: Option<String>,
    /// When a release check was last attempted, and why it failed when it did.
    last_attempt: Option<String>,
    last_error: Option<String>,
    /// The newest release on the configured channel, and the newest pre-release.
    latest: Option<String>,
    latest_prerelease: Option<String>,
    /// Since when a release check has held the check lock, when one has for over an hour, and
    /// that lock's file.
    check_stalled_since: Option<String>,
    check_lock: Option<PathBuf>,
    /// The one command the text status names: `rm` of a stalled check's lock, or the update to a
    /// newer pre-release.
    next_action: Option<String>,
    /// Structured unfinished work, held Store locks, incompatible/unreadable Stores, and Store
    /// discovery failures scanned strictly immutably across configured Stores.
    active_work: active_work::ActiveWorkReport,
    policy: PolicyView,
    paths: BTreeMap<&'static str, PathBuf>,
}

#[derive(Serialize)]
struct PinView {
    version: String,
    lock: PathBuf,
    installed: bool,
    /// The digest the lock records for this machine's target: the bytes the pin binds.
    digest: Option<String>,
}

#[derive(Serialize)]
struct PolicyView {
    update_check: bool,
    check_every_secs: u64,
    auto_update: &'static str,
    channel: &'static str,
    install_pins: &'static str,
    keep_versions: usize,
    source: String,
}

pub(crate) fn status(json: bool, refresh: bool) -> Result<(), String> {
    let paths = paths()?;
    let policy = config::load_machine()?.self_policy()?;
    if refresh {
        refresh_inline(&paths, &policy);
    }
    let running = std::env::current_exe().map_err(|error| error.to_string())?;
    let installed_list: Vec<String> = installed_versions(&paths)
        .iter()
        .map(ToString::to_string)
        .collect();
    let pin = pinned(Path::new(".")).map(|pinned| PinView {
        installed: installed(&paths, &pinned.pin.version).is_some(),
        digest: pinned.pin.digest_for(TARGET).map(str::to_string),
        version: pinned.pin.version,
        lock: pinned.lock,
    });
    let state = read_state(&paths);
    let cache = read_cache(&paths);
    let default = default_version(&paths);
    let stalled = check_held_since(&paths).filter(|since| stalled_check(&paths, *since).is_some());
    let receipt = running_receipt(&paths);
    let active_work = active_work::scan_active_work(&paths);
    let prerelease_blocked = cache.latest_prerelease.is_some() && !active_work.is_empty();
    let view = StatusView {
        schema: STATUS_SCHEMA,
        version: running_version(),
        target: TARGET,
        commit: COMMIT,
        release_key: release_key_source(),
        running: running.clone(),
        receipt: receipt.clone().map(Receipt::status_view),
        default_status: default_status(&paths, default.as_deref()),
        default,
        installed: installed_list,
        pin,
        pinned_projects: state.pins,
        last_check: (cache.checked_at_epoch > 0)
            .then(|| iso(cache.checked_at_epoch))
            .or(state.last_check),
        last_attempt: (cache.attempted_at_epoch > 0).then(|| iso(cache.attempted_at_epoch)),
        last_error: cache.last_error.clone(),
        latest: cache.latest.clone(),
        latest_prerelease: cache.latest_prerelease.clone(),
        check_stalled_since: stalled.map(iso),
        check_lock: stalled.map(|_| check_lock_path(&paths)),
        next_action: status_next_action(
            stalled.map(|_| check_lock_path(&paths)).as_deref(),
            cache.latest.as_deref(),
            cache.latest_prerelease.as_deref(),
            prerelease_blocked,
        ),
        active_work: active_work.clone(),
        policy: PolicyView {
            update_check: policy.update_check,
            check_every_secs: policy.check_every.as_secs(),
            auto_update: match policy.auto_update {
                AutoUpdate::Notify => "notify",
                AutoUpdate::Always => "always",
                AutoUpdate::Never => "never",
            },
            channel: policy.channel.name(),
            install_pins: policy.install_pins.name(),
            keep_versions: policy.keep_versions,
            source: policy.source.clone(),
        },
        paths: BTreeMap::from([
            ("versions", paths.versions.clone()),
            ("default", paths.bin.clone()),
            ("state", paths.state_file.clone()),
            ("cache", paths.cache_file.clone()),
        ]),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&view).map_err(|error| error.to_string())?
        );
        schedule_from_status(&paths, &policy);
        return Ok(());
    }
    println!("af {} ({TARGET}, {COMMIT})", running_version());
    println!(
        "running:    {}{}",
        view.running.display(),
        if view.receipt.is_some() {
            ""
        } else {
            "   (no receipt: not installed by af self)"
        }
    );
    println!(
        "key:        {}",
        match view.release_key {
            "embedded" => "embedded release key (SHA256SUMS signatures verified)".to_string(),
            "environment" => format!("{KEY_ENV} (SHA256SUMS signatures verified)"),
            "none" => "none (this build verifies checksums only; not a release build)".to_string(),
            other => other.to_string(),
        }
    );
    match (&view.default, view.default_status) {
        (Some(version), _) => println!("default:    {} -> af {version}", paths.bin.display()),
        (None, "absent") => println!("default:    {} (absent)", paths.bin.display()),
        (None, "unmanaged-file") if running_binary_is(&paths.bin) => println!(
            "default:    {} (unmanaged running binary; `af self install {VERSION}` adopts it)",
            paths.bin.display()
        ),
        (None, status) => println!(
            "default:    {} ({status}; move it aside before `af self install {VERSION}`)",
            paths.bin.display()
        ),
    }
    println!(
        "installed:  {}",
        if view.installed.is_empty() {
            "none".to_string()
        } else {
            view.installed.join(", ")
        }
    );
    match &view.pin {
        Some(pin) => println!(
            "pin here:   af {} ({}) · {} · {}",
            pin.version,
            pin.lock.display(),
            if pin.digest.is_some() {
                format!("bytes bound for {TARGET}")
            } else {
                format!(
                    "no digest for {TARGET} (af onboard --refresh-lock --af {} records one)",
                    pin.version
                )
            },
            if pin.installed {
                "installed".to_string()
            } else {
                format!("not installed — af self install {}", pin.version)
            }
        ),
        None => println!("pin here:   none"),
    }
    if !view.pinned_projects.is_empty() {
        println!(
            "pinned:     {} project(s) seen; their versions survive remove and prune",
            view.pinned_projects.len()
        );
    }
    if policy.channel == Channel::Nightly {
        println!(
            "nightly:    {}",
            nightly_text(
                Version::parse(running_version()).ok().as_ref(),
                receipt.as_ref(),
                view.latest.as_deref()
            )
        );
    }
    let latest = Version::parse(running_version())
        .map(|running| match policy.channel {
            Channel::Nightly => view
                .latest
                .as_deref()
                .map(|tag| format!("newest {tag}"))
                .unwrap_or_default(),
            _ => latest_text(
                &running,
                view.latest.as_deref(),
                view.latest_prerelease.as_deref(),
                prerelease_blocked,
            ),
        })
        .unwrap_or_default();
    println!(
        "last check: {}{}{}",
        view.last_check.as_deref().unwrap_or("never"),
        if latest.is_empty() {
            String::new()
        } else {
            format!(" · {latest}")
        },
        match (&view.last_attempt, &view.last_error) {
            (Some(when), Some(error)) => format!(" · last attempt {when} failed: {error}"),
            _ => String::new(),
        }
    );
    if let Some(stalled) = stalled.and_then(|since| stalled_check(&paths, since)) {
        println!("check:      {stalled}");
    }
    if !active_work.is_empty() {
        println!(
            "active work: {}",
            active_work::format_status_line(&active_work)
        );
    }
    println!(
        "policy:     auto_update={} channel={} check_every={}s install_pins={} keep_versions={} source={}",
        view.policy.auto_update,
        view.policy.channel,
        view.policy.check_every_secs,
        view.policy.install_pins,
        view.policy.keep_versions,
        view.policy.source
    );
    schedule_from_status(&paths, &policy);
    Ok(())
}

/// What `af self status` says on the nightly channel: the running nightly's tag and commit as
/// its receipt records them, the binary's own without one (or that the running af is no
/// nightly), and the newest nightly the last check found, with the
/// command that installs it when it is newer.
fn nightly_text(
    running: Option<&Version>,
    receipt: Option<&Receipt>,
    latest: Option<&str>,
) -> String {
    let date = running.and_then(nightly_version_date);
    let mut text = match date {
        Some(date) => format!(
            "running {} (commit {})",
            receipt
                .and_then(|receipt| receipt.tag.clone())
                .unwrap_or_else(|| nightly_tag(date)),
            receipt
                .and_then(|receipt| receipt.commit.as_deref())
                .unwrap_or(COMMIT)
        ),
        None => format!("running af {}, no nightly", running_version()),
    };
    match (
        latest.filter(|tag| nightly_tag_date(tag).is_some()),
        running,
    ) {
        (Some(tag), Some(running)) if nightly_newer(tag, running) => text.push_str(&format!(
            " · newest {tag} ({})",
            nightly_update_command(running)
        )),
        (Some(tag), _) => text.push_str(&format!(" · newest {tag}")),
        (None, _) => text.push_str(" · newest unknown until a check answers"),
    }
    text
}

/// `af self status` is exempt from dispatch, and so from the check every other command
/// schedules after it: it schedules the detached check itself when one is due, so "last check"
/// never stands still while only status runs (finding S2). Offline, under CI or with checks
/// off, it schedules nothing.
fn schedule_from_status(paths: &Paths, policy: &SelfPolicy) {
    if offline() || ci() || !checks_enabled(policy) || std::env::var_os(DISPATCHED_ENV).is_some() {
        return;
    }
    schedule_check(paths, policy);
}

/// `af self status --refresh`: the release check now, in this process, under the check lock,
/// whether or not it is due; what it found or why it failed goes into the cache the status
/// then prints. Offline it asks nothing; while another check holds the lock it waits for none.
/// Either is said on stderr, and the status still prints.
fn refresh_inline(paths: &Paths, policy: &SelfPolicy) {
    if offline() {
        eprintln!("af self: offline ({OFFLINE_ENV}): check skipped");
        return;
    }
    match try_lock_check(paths) {
        Ok(Some(_check)) => {
            let mut cache = read_cache(paths);
            if let Err(error) = attempt_check(paths, policy, &mut cache, epoch_now()) {
                eprintln!("af self: the release check failed: {error}");
            }
        }
        Ok(None) => eprintln!(
            "af self: {}",
            check_held_since(paths)
                .and_then(|since| stalled_check(paths, since))
                .unwrap_or_else(|| {
                    "another release check is running now; `af self status` shows its result \
                     once it ends"
                        .to_string()
                })
        ),
        Err(error) => eprintln!("af self: the release check cannot start: {error}"),
    }
}

/// Check whether the current repository's `.af/af.lock` conflicts with switching the default
/// binary to `target`. Refuses before mutation if the lock itself is invalid/refused or pins a
/// version different from `target` that is not installed on this machine.
fn check_project_pin_conflict(paths: &Paths, target: &str) -> Result<Option<Pinned>, String> {
    let pinned = match read_pinned(Path::new(".")) {
        Ok(Some(pinned)) => pinned,
        Ok(None) => return Ok(None),
        Err(reason) => {
            return Err(format!(
                "project pin conflict: {reason}; nothing was changed"
            ));
        }
    };
    if active_work::same_release_target(target, &pinned.pin.version) {
        return Ok(Some(pinned));
    }
    if installed(paths, &pinned.pin.version).is_none() {
        if let Some(tag_date) = nightly_tag_date(target) {
            return Err(format!(
                "project pin conflict: {} pins af {}, which is not installed, while this command targets {target}; nothing was changed\n\
                 No implicit Store migration is performed, existing Stores are never deleted, and {target} must not open Stores written by af {}.\n\
                 Safe choices:\n\
                   1. Install and finish work on the pinned version: `af self install {}`\n\
                   2. Retain current state and record the nightly channel without changing the default yet (`af self channel nightly --no-update`), or install a specific nightly version alongside (`af self install <core>-nightly.{tag_date:08}`)\n\
                   3. After finishing existing work, switch to nightly and move this project to fresh state: `af self channel nightly && af onboard --refresh-lock --af <core>-nightly.{tag_date:08}`",
                pinned.lock.display(),
                pinned.pin.version,
                pinned.pin.version,
                pinned.pin.version,
            ));
        }
        return Err(format!(
            "project pin conflict: {} pins af {}, which is not installed, while this command targets af {target}; nothing was changed\n\
             No implicit Store migration is performed, existing Stores are never deleted, and af {target} must not open Stores written by af {}.\n\
             Safe choices:\n\
               1. Install and finish work on the pinned version: `af self install {}`\n\
               2. Retain current state and install af {target} alongside without changing the default: `af self install {target}`\n\
               3. After finishing existing work, install af {target} and move this project to fresh state: `af self install {target} && af onboard --refresh-lock --af {target}`",
            pinned.lock.display(),
            pinned.pin.version,
            pinned.pin.version,
            pinned.pin.version,
        ));
    }
    Ok(Some(pinned))
}

fn note_pinned_project_retained(pinned: Option<&Pinned>, target: &str) {
    if let Some(pinned) = pinned.filter(|pinned| pinned.pin.version != target) {
        println!(
            "note: {} pins af {}; this project keeps running af {} (retained installed) until you refresh the lock (`af onboard --refresh-lock --af {target}`)",
            pinned.lock.display(),
            pinned.pin.version,
            pinned.pin.version,
        );
    }
}

pub(crate) fn update(check: bool, version: Option<String>, rc: bool) -> Result<(), String> {
    let paths = paths()?;
    let policy = config::load_machine()?.self_policy()?;
    // `--check` asks the network for nothing offline: it says so and succeeds (finding S2).
    if check && version.is_none() && offline() {
        println!("offline: check skipped ({OFFLINE_ENV} is set)");
        return Ok(());
    }
    let channel = if rc { Channel::Rc } else { policy.channel };
    if channel == Channel::Nightly && version.is_none() {
        return update_nightly(&paths, &policy, check);
    }
    let src = source(&policy);
    let explicit = version.is_some();
    let running = Version::parse(VERSION).map_err(|error| error.to_string())?;
    // The newest pre-release too, for a pre-release user: what `--check` names for `--rc`.
    let mut prerelease = None;
    let target = match version {
        Some(version) => Version::parse(version.trim_start_matches('v'))
            .map_err(|error| format!("--version {version}: {error}"))?,
        None => {
            let asked = channel == Channel::Rc || (check && !running.pre.is_empty());
            let found = src.tags(asked).and_then(|tags| {
                let latest = newest(&tags, channel)
                    .ok_or_else(|| format!("no release found at {}", src.describe()))?;
                Ok((tags, latest))
            });
            // Only a release the source actually listed is "latest". An explicit
            // `--version` is a request, not a discovery: recording it here made
            // `af self status` report a version that may not exist. The cache is written under
            // the check lock, taken without waiting: a detached check holding it writes its own.
            // A check that failed is an attempt too: its time and cause go into the cache, as a
            // detached check records them.
            let (tags, latest) = match found {
                Ok(found) => found,
                Err(error) => {
                    note_check(&paths, |cache| {
                        cache.attempted_at_epoch = epoch_now();
                        cache.last_error = Some(check_error(&error));
                    });
                    return Err(error);
                }
            };
            prerelease = newest(&tags, Channel::Rc).filter(|newest| !newest.pre.is_empty());
            note_check(&paths, |cache| {
                // `latest` is the configured channel's newest, whatever `--rc` asked this once:
                // a pre-release `--rc` found is the newest pre-release only (finding: an RC
                // check cached a pre-release as the stable channel's latest).
                record_check(cache, channel_latest(&tags, policy.channel), policy.channel);
                if asked {
                    cache.latest_prerelease = latest_prerelease_of(&tags, policy.channel)
                        .map(|newest| newest.to_string());
                }
            });
            latest
        }
    };
    if check {
        if target > running {
            let active = active_work::scan_active_work(&paths);
            if !active.is_empty() {
                eprintln!(
                    "af self: unfinished work detected; finish on af {VERSION} before updating, or install alongside with `af self install {target}`"
                );
            }
            println!("af {target} is available (running {VERSION})");
            std::process::exit(10);
        }
        if let Some(prerelease) = prerelease.filter(|prerelease| *prerelease > running)
            && channel != Channel::Rc
            && !running.pre.is_empty()
        {
            let active = active_work::scan_active_work(&paths);
            if !active.is_empty() {
                eprintln!(
                    "af self: unfinished work detected; finish on af {VERSION} before updating, or install alongside with `af self install {prerelease}`"
                );
            }
            println!("af {prerelease} is available (running {VERSION}) — af self update --rc");
            std::process::exit(10);
        }
        println!("af {VERSION} is up to date");
        return Ok(());
    }
    // A listing that hides newer releases, or a stale mirror, never moves the default back.
    if !explicit && target < running {
        return Err(format!(
            "the newest release {} lists is af {target}, older than the running af {VERSION}; `af self update` never moves the default backwards — fix: `af self update --version {target}` chooses it explicitly",
            src.describe()
        ));
    }
    let target = target.to_string();
    require_self_managed(&target)?;
    require_receipt(&paths)?;
    // Fast-fail preflight before any network download (exclusive lock is NOT held across download).
    let _ = check_project_pin_conflict(&paths, &target)?;
    let current_before = default_version(&paths).unwrap_or_else(|| running_version().to_string());
    active_work::guard_transition(
        &paths,
        &current_before,
        &target,
        active_work::TransitionKind::Update,
    )?;
    if installed(&paths, &target).is_none() {
        install(&paths, &policy, &target, None)
            .map_err(|error| update_failed(&error.to_string(), &target))?;
    }
    // Authoritative critical section: hold the exclusive machine-level transition lock and
    // versions lock continuously from before discovery through activation so no Store writer can
    // start between `guard_transition` and `set_default_locked`.
    let pinned_here = {
        let _transition = transition_lock::acquire_exclusive(&paths, "update", Some(&target))?;
        let _versions = install_lock(&paths)?;
        let pinned_here = check_project_pin_conflict(&paths, &target)?;
        let current = default_version(&paths).unwrap_or_else(|| running_version().to_string());
        active_work::guard_transition(
            &paths,
            &current,
            &target,
            active_work::TransitionKind::Update,
        )?;
        set_default_locked(&paths, &target)?;
        pinned_here
    };
    println!("af {target} is now the default ({})", paths.bin.display());
    note_pinned_project_retained(pinned_here.as_ref(), &target);
    Ok(())
}

/// `af self channel [stable|rc|nightly] [--no-update]` (ADR-0267). Without a channel: the
/// configured one and the layer it comes from. With one: the channel's newest installed and
/// verified first, then `[self] channel` written into the user layer and that newest made the
/// default, even one older than the default it replaces, which is said. Before anything is
/// fetched it asks for the nightly key, that no layer above the user file sets another channel,
/// and, unless `no_update`, a receipted af and no `AF_SELF_OFFLINE`; then it lists the channel,
/// downloads its newest and verifies its signature (and a nightly's identity). Whatever of that
/// fails, the user layer and the default stay as they were, and so they do when the default
/// cannot be moved after the write: the file is put back. `--no-update` only writes. A pinned
/// project keeps running its pin whatever the channel.
pub(crate) fn channel(choice: Option<Channel>, no_update: bool) -> Result<(), String> {
    let config = config::load_machine()?;
    let mut policy = config.self_policy()?;
    let Some(channel) = choice else {
        println!(
            "{} ({})",
            policy.channel.name(),
            config.origin_text("self.channel")
        );
        return Ok(());
    };
    let paths = paths()?;
    if channel == Channel::Nightly {
        require_nightly_key()?;
    }
    if policy.channel != channel && config.set_above_user_file("self.channel") {
        return Err(format!(
            "{} sets [self] channel = \"{}\" above the user layer, so that channel stays in effect; nothing was changed — fix: remove it there",
            config.origin_text("self.channel"),
            policy.channel.name()
        ));
    }
    if no_update {
        let written = config::set_user_string("self", "channel", channel.name())?;
        println!(
            "channel: {} (written to {})",
            channel.name(),
            written.path.display()
        );
        println!(
            "nothing installed: `af self channel {}` without --no-update installs the channel's newest and makes it the default",
            channel.name()
        );
        return Ok(());
    }
    require_receipt(&paths)?;
    if offline() {
        return Err(format!(
            "{OFFLINE_ENV} is set, so the {} channel's newest cannot be installed; nothing was changed — fix: unset it, or add --no-update to record the channel only",
            channel.name()
        ));
    }
    let unchanged = |error: String| {
        format!(
            "{error}\nthe switch to the {0} channel changed nothing: [self] channel and the default are as they were — fix: `af self channel {0}` tries again",
            channel.name()
        )
    };
    let previous = policy.channel;
    policy.channel = channel;
    let current_before = default_version(&paths).unwrap_or_else(|| running_version().to_string());
    let (latest, prerelease) =
        resolve_channel_latest(&paths, &policy, channel).map_err(unchanged)?;
    // Fast-fail preflight before any network download (exclusive lock is NOT held across download).
    let _ = check_project_pin_conflict(&paths, &latest)?;
    active_work::guard_transition(
        &paths,
        &current_before,
        &latest,
        active_work::TransitionKind::Channel,
    )?;
    let staged =
        install_channel_latest(&paths, &policy, channel, latest, prerelease).map_err(unchanged)?;
    // Authoritative critical section: hold the exclusive transition lock and versions lock from
    // before discovery through `[self] channel` write and `set_default_locked`.
    let (pinned_here, written, before) = {
        let _transition =
            transition_lock::acquire_exclusive(&paths, "channel", Some(&staged.version))?;
        let _versions = install_lock(&paths)?;
        require_self_managed(&staged.version)?;
        let pinned_here = check_project_pin_conflict(&paths, &staged.version)?;
        let before = default_version(&paths);
        let current = before
            .clone()
            .unwrap_or_else(|| running_version().to_string());
        active_work::guard_transition(
            &paths,
            &current,
            &staged.version,
            active_work::TransitionKind::Channel,
        )?;
        let written =
            config::set_user_string("self", "channel", channel.name()).map_err(unchanged)?;
        if let Err(error) = set_default_locked(&paths, &staged.version) {
            let default_as_it_was = default_version(&paths) == before;
            return Err(match (default_as_it_was, written.undo()) {
                (true, Ok(())) => unchanged(error),
                (true, Err(undo)) => format!(
                    "{error}\nthe default is as it was, but {} could not be put back ({undo}) and records [self] channel = \"{}\" — fix: `af self channel {} --no-update` records the channel you had",
                    written.path.display(),
                    channel.name(),
                    previous.name()
                ),
                (false, Ok(())) => format!(
                    "{error}\n[self] channel is {} as it was, but the default now points at af {} — fix: once that is repaired, `af self channel {}` finishes the switch and `af self channel {}` moves back",
                    previous.name(),
                    staged.version,
                    channel.name(),
                    previous.name()
                ),
                (false, Err(undo)) => format!(
                    "{error}\nthe default now points at af {}, and {} could not be put back ({undo}), so it records [self] channel = \"{}\" — fix: once that is repaired, `af self channel {}` finishes the switch",
                    staged.version,
                    written.path.display(),
                    channel.name(),
                    channel.name()
                ),
            });
        }
        (pinned_here, written, before)
    };
    println!(
        "channel: {} (written to {})",
        channel.name(),
        written.path.display()
    );
    note_check(&paths, |cache| {
        record_check(cache, Some(staged.latest.clone()), channel);
        if channel != Channel::Stable {
            cache.latest_prerelease = staged.prerelease.clone();
        }
    });
    if before.as_deref() == Some(staged.version.as_str()) {
        println!(
            "{} is the default already ({})",
            staged.shown,
            paths.bin.display()
        );
        return Ok(());
    }
    println!(
        "{} is now the default ({})",
        staged.shown,
        paths.bin.display()
    );
    let from = before.unwrap_or_else(|| VERSION.to_string());
    if let (Ok(from_version), Ok(to)) = (Version::parse(&from), Version::parse(&staged.version))
        && to < from_version
    {
        println!(
            "moved back from af {from} to af {}: the {} channel's newest is older",
            staged.version,
            channel.name()
        );
    }
    note_pinned_project_retained(pinned_here.as_ref(), &staged.version);
    Ok(())
}

/// A channel's newest, installed and verified, and not the default yet.
struct Staged {
    /// The installed version: a nightly's as its binary reported it.
    version: String,
    /// How the switch names it: `af <version>`, with a nightly's tag.
    shown: String,
    /// The channel's newest as the listing named it: a version, or a nightly's tag.
    latest: String,
    /// The newest pre-release the listing held, for the check cache.
    prerelease: Option<String>,
}

/// List `channel` at the release source and resolve its newest version or nightly tag without
/// downloading or installing anything yet.
fn resolve_channel_latest(
    paths: &Paths,
    policy: &SelfPolicy,
    channel: Channel,
) -> Result<(String, Option<String>), String> {
    let src = source(policy);
    let tags = match src.tags(channel != Channel::Stable) {
        Ok(tags) => tags,
        Err(error) => {
            note_check(paths, |cache| {
                cache.attempted_at_epoch = epoch_now();
                cache.last_error = Some(check_error(&error));
            });
            return Err(error);
        }
    };
    let Some(latest) = channel_latest(&tags, channel) else {
        return Err(format!(
            "no {} release found at {}; nothing was installed",
            channel.name(),
            src.describe()
        ));
    };
    let prerelease = latest_prerelease_of(&tags, channel).map(|newest| newest.to_string());
    Ok((latest, prerelease))
}

/// Install `latest` on `channel` unless it is already installed, verified as every install is:
/// nothing here touches the default or the configuration.
fn install_channel_latest(
    paths: &Paths,
    policy: &SelfPolicy,
    channel: Channel,
    latest: String,
    prerelease: Option<String>,
) -> Result<Staged, String> {
    if channel == Channel::Nightly {
        let (version, _) = install_nightly(paths, policy, &latest, None)
            .map_err(|error| update_failed(&error.to_string(), &latest))?;
        return Ok(Staged {
            shown: format!("af {version} ({latest})"),
            version,
            latest,
            prerelease,
        });
    }
    if installed(paths, &latest).is_none() {
        install(paths, policy, &latest, None)
            .map_err(|error| update_failed(&error.to_string(), &latest))?;
    }
    Ok(Staged {
        version: latest.clone(),
        shown: format!("af {latest}"),
        latest,
        prerelease,
    })
}

/// `af self update` on the nightly channel: the newest nightly by date, installed and made the
/// default when it is newer than the running af, by semantic version once its binary has said
/// its version. `--check` asks only: exit 10 when [`nightly_newer`] says the newest nightly is
/// newer, naming its tag. Moving onto the channel from a release, which may go backwards, is
/// `af self channel nightly`'s.
fn update_nightly(paths: &Paths, policy: &SelfPolicy, check: bool) -> Result<(), String> {
    let running = Version::parse(running_version()).map_err(|error| error.to_string())?;
    if !check {
        require_nightly_key()?;
        require_receipt(paths)?;
    }
    let src = source(policy);
    let found = src.tags(true).and_then(|tags| {
        newest_nightly(&tags).ok_or_else(|| format!("no nightly found at {}", src.describe()))
    });
    let tag = match found {
        Ok(tag) => tag,
        Err(error) => {
            note_check(paths, |cache| {
                cache.attempted_at_epoch = epoch_now();
                cache.last_error = Some(check_error(&error));
            });
            return Err(error);
        }
    };
    note_check(paths, |cache| {
        record_check(cache, Some(tag.clone()), Channel::Nightly);
        cache.latest_prerelease = None;
    });
    let (code, answer) = nightly_check_answer(&tag, &running);
    if check || code == 0 {
        println!("{answer}");
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    let current_before = default_version(paths).unwrap_or_else(|| running.to_string());
    // Fast-fail preflight before network download.
    let _ = check_project_pin_conflict(paths, &tag)?;
    active_work::guard_transition(
        paths,
        &current_before,
        &tag,
        active_work::TransitionKind::Update,
    )?;
    let (version, _) = install_nightly(paths, policy, &tag, None)
        .map_err(|error| update_failed(&error.to_string(), &tag))?;
    if !Version::parse(&version).is_ok_and(|version| version > running) {
        return Err(format!(
            "the newest nightly {tag} is af {version}, older than the running af {running}; `af self update` never moves the default backwards — fix: `af self channel nightly` switches to it"
        ));
    }
    let pinned_here = {
        let _transition = transition_lock::acquire_exclusive(paths, "update", Some(&version))?;
        let _versions = install_lock(paths)?;
        require_self_managed(&version)?;
        let pinned_here = check_project_pin_conflict(paths, &version)?;
        let current = default_version(paths).unwrap_or_else(|| running.to_string());
        active_work::guard_transition(
            paths,
            &current,
            &version,
            active_work::TransitionKind::Update,
        )?;
        set_default_locked(paths, &version)?;
        pinned_here
    };
    println!(
        "af {version} ({tag}) is now the default ({})",
        paths.bin.display()
    );
    note_pinned_project_retained(pinned_here.as_ref(), &version);
    Ok(())
}

/// What `af self update --check` answers on the nightly channel, given the newest nightly's
/// `tag`: exit 10 and the line that names it with its command when it is newer than `running`,
/// else 0 and the up-to-date line.
fn nightly_check_answer(tag: &str, running: &Version) -> (i32, String) {
    if nightly_newer(tag, running) {
        (
            10,
            format!(
                "af {tag} is available (running {running}) — {}",
                nightly_update_command(running)
            ),
        )
    } else {
        (
            0,
            format!("af {running} is up to date (the newest nightly is {tag})"),
        )
    }
}

/// Change the cache under the check lock, taken without waiting: a detached check holding it
/// writes its own result, and a stalled one is said on stderr. Best effort.
fn note_check(paths: &Paths, change: impl FnOnce(&mut CheckCache)) {
    match try_lock_check(paths) {
        Ok(Some(_check)) => {
            let mut cache = read_cache(paths);
            change(&mut cache);
            let _ = write_cache(paths, &cache);
        }
        _ => {
            if let Some(stalled) =
                check_held_since(paths).and_then(|since| stalled_check(paths, since))
            {
                eprintln!("af self: {stalled}");
            }
        }
    }
}

/// Note a completed release check in the cache: when it ran, and the newest it found on the
/// configured `channel` (a version, or a nightly's tag), which the cache names with it.
fn record_check(cache: &mut CheckCache, latest: Option<String>, channel: Channel) {
    cache.checked_at_epoch = epoch_now();
    cache.attempted_at_epoch = cache.checked_at_epoch;
    cache.last_error = None;
    cache.latest = latest;
    cache.channel = channel.name().into();
}

/// A failed install leaves the default untouched; say so, because the progress line that
/// preceded the error announced an installation.
fn update_failed(error: &str, target: &str) -> String {
    format!("{error}\naf {target} was not installed — af {VERSION} remains the default")
}

pub(crate) fn rollback() -> Result<(), String> {
    let paths = paths()?;
    require_receipt(&paths)?;
    let (previous, restored_count) = {
        let _transition = transition_lock::acquire_exclusive(&paths, "rollback", None)?;
        let _versions = install_lock(&paths)?;
        let state = read_state(&paths);
        let current = default_version(&paths);
        let previous = state
            .activations
            .iter()
            .rev()
            .map(|activation| activation.version.clone())
            .find(|version| Some(version) != current.as_ref())
            .ok_or("nothing to roll back to: only one version was ever activated")?;
        if installed(&paths, &previous).is_none() {
            return Err(format!(
                "af {previous} is not installed — fix: af self install {previous}"
            ));
        }
        require_self_managed(&previous)?;
        let from = current.unwrap_or_else(|| running_version().to_string());
        active_work::guard_transition(
            &paths,
            &from,
            &previous,
            active_work::TransitionKind::Rollback,
        )?;
        // Count items owned by `previous` before `set_default_locked` appends a new activation and
        // replaces `$XDG_BIN_HOME/af`'s mtime.
        let restored_count = active_work::scan_active_work(&paths)
            .owned_by(&previous)
            .len();
        set_default_locked(&paths, &previous)?;
        (previous, restored_count)
    };
    println!("af {previous} is the default again");
    if restored_count > 0 {
        println!(
            "af {previous} can now continue its {restored_count} unfinished item(s) in existing Store(s) untouched"
        );
    }
    Ok(())
}

pub(crate) fn install_command(version: &str) -> Result<(), String> {
    let paths = paths()?;
    let policy = config::load_machine()?.self_policy()?;
    let version = version.trim_start_matches('v');
    parse_version(version)?;
    let existing_default = default_version(&paths);
    if existing_default.is_none() {
        active_work::guard_transition(
            &paths,
            running_version(),
            version,
            active_work::TransitionKind::FirstDefault,
        )?;
    }
    let binary = match installed(&paths, version) {
        Some(binary) => binary,
        None => install(&paths, &policy, version, None).map_err(|error| error.to_string())?,
    };
    println!("af {version} installed at {}", binary.display());
    if let Some(current) = existing_default {
        // Installing alongside an existing default never mutates the default symlink or deletes
        // anything, so it remains permitted even while active work holds the shared transition lock.
        if version != current && !active_work::scan_active_work(&paths).is_empty() {
            println!(
                "default remains af {current}; existing Store(s) and unfinished work are untouched (run the new version with `AF_VERSION={version} af ...` against fresh state)"
            );
        }
    } else {
        let activated = {
            let _transition = transition_lock::acquire_exclusive(&paths, "install", Some(version))?;
            let _versions = install_lock(&paths)?;
            if let Some(current) = default_version(&paths) {
                Some(current)
            } else {
                require_self_managed(version)?;
                active_work::guard_transition(
                    &paths,
                    running_version(),
                    version,
                    active_work::TransitionKind::FirstDefault,
                )?;
                set_default_locked(&paths, version)?;
                None
            }
        };
        if let Some(current) = activated {
            if version != current && !active_work::scan_active_work(&paths).is_empty() {
                println!(
                    "default remains af {current}; existing Store(s) and unfinished work are untouched (run the new version with `AF_VERSION={version} af ...` against fresh state)"
                );
            }
        } else {
            println!("af {version} is the default ({})", paths.bin.display());
        }
    }
    Ok(())
}

pub(crate) fn remove(version: &str) -> Result<(), String> {
    let paths = paths()?;
    require_receipt(&paths)?;
    let version = version.trim_start_matches('v');
    // Only an installed version names a directory to remove: a version string is never a path.
    parse_version(version)?;
    remove_version(&paths, version)?;
    println!("af {version} removed");
    Ok(())
}

/// Remove the installed `version` unless it is the default, a project pins it, or any
/// unfinished work, held/unreadable lock, foreign-writer state, or unreadable/corrupt Store
/// exists across configured Stores. The check and the removal are one critical section under the
/// exclusive transition lock and versions lock, which every Store writer and activation
/// coordinates with.
fn remove_version(paths: &Paths, version: &str) -> Result<(), String> {
    let _transition = transition_lock::acquire_exclusive(paths, "remove", Some(version))?;
    let _versions = install_lock(paths)?;
    if installed(paths, version).is_none() {
        return Err(format!("af {version} is not installed"));
    }
    if default_version(paths).as_deref() == Some(version) {
        return Err(format!(
            "af {version} is the default — fix: af self update or af self rollback first"
        ));
    }
    if pinned_everywhere_locked(paths).contains(version) {
        return Err(format!(
            "af {version} is pinned by a project this machine has seen (`af self status --json` lists them) — fix: re-pin those projects first"
        ));
    }
    let active = active_work::scan_active_work(paths);
    if !active.is_empty() {
        return Err(active_work::format_release_removal_refusal(
            &format!("remove af {version}"),
            &active,
        ));
    }
    remove_version_dir(paths, version)
}

/// Remove an installed version's directory through the descriptor primitive uninstall uses,
/// never following a link: a version directory that is a link is left in place, and refused.
fn remove_version_dir(paths: &Paths, version: &str) -> Result<(), String> {
    let dir = version_dir(paths, version);
    match measured_directory(&dir)? {
        Some(identity) => remove_below_parent(&dir, identity),
        None => Ok(()),
    }
}

pub(crate) fn prune() -> Result<(), String> {
    let paths = paths()?;
    require_receipt(&paths)?;
    let policy = config::load_machine()?.self_policy()?;
    let keep = policy.keep_versions;
    if prune_versions(&paths, keep)? == 0 {
        println!("nothing to prune (keeping {keep}, plus the default and every pin seen)");
    }
    Ok(())
}

/// Remove the installed versions beyond the newest `keep`, never the default or a pinned one,
/// refusing deletion whenever any unfinished work, held/unreadable lock, foreign-writer state, or
/// unreadable/corrupt Store exists across configured Stores. All read and removed under the
/// exclusive transition lock and versions lock as [`remove_version`] does. Returns how many were
/// removed.
fn prune_versions(paths: &Paths, keep: usize) -> Result<usize, String> {
    let _transition = transition_lock::acquire_exclusive(paths, "prune", None)?;
    let _versions = install_lock(paths)?;
    let active = active_work::scan_active_work(paths);
    if !active.is_empty() {
        return Err(active_work::format_release_removal_refusal(
            "prune installed releases",
            &active,
        ));
    }
    let default = default_version(paths);
    let pinned = pinned_everywhere_locked(paths);
    let versions = installed_versions(paths);
    let mut removed = 0;
    let total = versions.len();
    for (index, version) in versions.iter().enumerate() {
        let version = version.to_string();
        let protected = Some(&version) == default.as_ref() || pinned.contains(&version);
        let within_keep = total - index <= keep;
        if protected || within_keep {
            continue;
        }
        remove_version_dir(paths, &version)?;
        println!("removed af {version}");
        removed += 1;
    }
    Ok(removed)
}

pub(crate) fn uninstall(purge: bool) -> Result<(), String> {
    let paths = paths()?;
    require_receipt(&paths)?;
    // Refuse unsafe configured installation roots before taking locks or removing files.
    config::protect_wake_authority(&paths.versions)?;
    config::protect_wake_authority(&paths.bin)?;
    // A detached check may be fetching a release to install into the versions about to go: refuse
    // rather than wait for its release source. Taken first (non-blocking) to preserve the global
    // lock order (`check.lock` -> `transition.lock` -> `versions/.lock`).
    let Some(_check) = try_lock_check(&paths)? else {
        return Err(
            "a background update check is running now, and it may install a release — fix: run `af self uninstall` again in a minute"
                .to_string(),
        );
    };
    // Hold the exclusive machine-level transition lock continuously from before authoritative
    // active-work discovery through teardown (and purge when requested) so no Store writer can
    // start between discovery and removal.
    let _transition = transition_lock::acquire_exclusive(
        &paths,
        if purge {
            "uninstall --purge"
        } else {
            "uninstall"
        },
        None,
    )?;
    let active_report = active_work::scan_active_work(&paths);
    if !active_report.is_empty() {
        if purge {
            return Err(active_work::format_purge_refusal(&active_report));
        }
        if active_report.has_live_lock() {
            return Err(
                "a running af process holds a Store lock now — fix: wait for it to finish, then run `af self uninstall` again"
                    .to_string(),
            );
        }
        return Err(active_work::format_uninstall_refusal(&active_report));
    }
    if purge {
        // A purge also visits registered Stores and overlapping configured roots. Once
        // authority exists (even partially), refuse the entire teardown before any unlink.
        // Absence is NOT deletion permission for its reserved ancestry: purge_root and
        // every whole-tree remover protect that path independently, closing first-grant races.
        for authority in config::wake_authority_paths()? {
            match std::fs::symlink_metadata(&authority) {
                Ok(_) => return Err("purge refused: reserved OS-account wake authority may retain original-session uncertainty; uninstall without --purge preserves recovery state".into()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                Err(error) => return Err(format!("inspecting wake authority before purge: {error}")),
            }
        }
    }
    // The versions lock serializes the teardown with every publication: an installer that began
    // in these versions finds them gone and installs nothing. One that is staging now keeps its
    // directory. The lock is held only here, never across the purge below.
    let had_versions = std::fs::symlink_metadata(&paths.versions).is_ok();
    {
        let _versions = install_lock(&paths)?;
        if let Some(staging) = staging_dirs(&paths)
            .into_iter()
            .find(|dir| staging_in_use(dir))
        {
            return Err(format!(
                "an installer is staging into {} now — fix: run `af self uninstall` again when it has finished",
                staging.display()
            ));
        }
        match std::fs::symlink_metadata(&paths.bin) {
            Ok(_) if default_link_is_ours(&paths) => {
                std::fs::remove_file(&paths.bin)
                    .map_err(|error| format!("removing {}: {error}", paths.bin.display()))?;
                println!("removed {}", paths.bin.display());
            }
            Ok(_) => println!(
                "left {} in place: it is not af's link into {}",
                paths.bin.display(),
                paths.versions.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("inspecting {}: {error}", paths.bin.display())),
        }
        if let Some(identity) = measured_directory(&paths.versions)? {
            remove_below_parent(&paths.versions, identity)?;
            if had_versions {
                println!("removed {}", paths.versions.display());
            }
        }
    }
    // What `setup-shell --write` installed lives in the shells' own directories, outside af's.
    let shell = shell_files()?;
    if purge {
        // What af left outside its own directories goes first, while the Provider and Store
        // registries it reads are still there (ADR-0144).
        for line in crate::storage::purge_outside_roots() {
            println!("{line}");
        }
        for (_, path) in &shell.completions {
            if remove_shell_file(path)? {
                println!("removed {}", path.display());
            }
        }
        let pages = remove_man_pages(&shell.man_dir)?;
        if pages > 0 {
            println!(
                "removed {pages} af man page(s) from {}",
                shell.man_dir.display()
            );
        }
        // Purge `$XDG_STATE_HOME/af` LAST so `transition.lock` stays live on disk until binaries,
        // outside roots, config, cache, and data are already removed.
        for dir in [
            config::config_home()?.join("af"),
            config::cache_home()?.join("af"),
            config::data_home()?.join("af"),
            config::state_home()?.join("af"),
        ] {
            purge_root(&dir)?;
        }
    } else {
        println!("kept config, state, and cache (add --purge to remove them)");
        // This af is gone now, so what it leaves is named with the command that removes it.
        let mut left: Vec<String> = Vec::new();
        for (shell, path) in &shell.completions {
            println!(
                "kept the {} completions at {}",
                shell.name(),
                path.display()
            );
            left.push(shell_words::quote(&path.display().to_string()).into_owned());
        }
        if !shell.man_pages.is_empty() {
            println!(
                "kept {} af man page(s) in {}",
                shell.man_pages.len(),
                shell.man_dir.display()
            );
            let dir = shell_words::quote(&shell.man_dir.display().to_string()).into_owned();
            left.push(format!("{dir}/af.1 {dir}/af-*.1 {dir}/af-*.7"));
        }
        if !left.is_empty() {
            println!("  remove them with: rm -f {}", left.join(" "));
        }
    }
    Ok(())
}

/// Whether `$XDG_BIN_HOME/af` is the link `af self` made: a symlink into the versions directory,
/// even one whose version is gone. Anything else there, a binary built by hand or another tool's
/// link, is not af's to remove.
fn default_link_is_ours(paths: &Paths) -> bool {
    if !std::fs::symlink_metadata(&paths.bin)
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return false;
    }
    if default_version(paths).is_some() {
        return true;
    }
    std::fs::read_link(&paths.bin).is_ok_and(|target| {
        let target = match paths.bin.parent() {
            Some(parent) if target.is_relative() => parent.join(target),
            _ => target,
        };
        !target
            .components()
            .any(|component| component == std::path::Component::ParentDir)
            && target.starts_with(&paths.versions)
            && target != paths.versions
    })
}

/// The identity of the directory `dir` names when uninstall chooses it, without following a
/// final link; `None` when nothing is there.
fn measured_directory(dir: &Path) -> Result<Option<af_sandbox::Identity>, String> {
    match std::fs::symlink_metadata(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("inspecting {}: {error}", dir.display())),
        Ok(metadata) if !metadata.is_dir() => Err(format!(
            "{} is not a directory af made (a symlink or a file); left in place",
            dir.display()
        )),
        Ok(_) => af_sandbox::Identity::of(dir)
            .map(Some)
            .map_err(|error| format!("inspecting {}: {error}", dir.display())),
    }
}

/// Remove `dir` and everything below it through descriptors opened from its parent as given,
/// never following a link below it, and only while it is still the directory `identity`
/// measured when uninstall chose it (ADR-0144).
fn remove_below_parent(dir: &Path, identity: af_sandbox::Identity) -> Result<(), String> {
    config::protect_wake_authority(dir)?;
    let parent = dir
        .parent()
        .ok_or_else(|| format!("removing {}: it has no parent", dir.display()))?;
    af_sandbox::remove_beneath(parent, dir, Some(identity))
        .map_err(|error| format!("removing {}: {error}", dir.display()))
}

/// Remove siblings along the reserved authority's ancestry, never the ancestry itself.
/// This rule applies before the first grant too: concurrent mkdir cannot race a root rmdir.
/// Canonical configured roots handle aliases and overlapping data/cache/state selectors.
fn purge_root(dir: &Path) -> Result<(), String> {
    let Some(identity) = measured_directory(dir)? else {
        return Ok(());
    };
    for authority in config::wake_authority_paths()? {
        let resolved = config::canonical_root(dir);
        if resolved.starts_with(&authority) {
            println!("kept {}: reserved OS-account wake authority", dir.display());
            return Ok(());
        }
        if authority.starts_with(&resolved) {
            // No links are followed, including a substituted reserved child: it is kept.
            for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let child = entry.path();
                if authority.starts_with(resolved.join(entry.file_name())) {
                    if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                        purge_root(&child)?;
                    }
                } else {
                    config::protect_wake_authority(&child)?;
                    if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                        if let Some(identity) = measured_directory(&child)? {
                            remove_below_parent(&child, identity)?;
                        }
                    } else {
                        std::fs::remove_file(&child).map_err(|e| e.to_string())?;
                    }
                }
            }
            println!("kept {}: reserved wake authority ancestry", dir.display());
            return Ok(());
        }
    }
    remove_below_parent(dir, identity)?;
    println!("removed {}", dir.display());
    Ok(())
}

// ------------------------------------------------------------------------------------------
// completions, shell setup, man pages

pub(crate) fn completion_script(shell: Shell) -> Result<String, String> {
    let shells = clap_complete::env::Shells::builtins();
    let completer = shells
        .completer(shell.name())
        .ok_or_else(|| format!("no completer for {}", shell.name()))?;
    let mut buf = Vec::new();
    completer
        .write_registration("COMPLETE", "af", "af", "af", &mut buf)
        .map_err(|error| error.to_string())?;
    String::from_utf8(buf).map_err(|error| error.to_string())
}

/// Candidates for a version argument: installed versions.
pub(crate) fn complete_version(current: &OsStr) -> Vec<CompletionCandidate> {
    let prefix = current.to_string_lossy();
    paths()
        .map(|paths| installed_versions(&paths))
        .unwrap_or_default()
        .into_iter()
        .map(|version| version.to_string())
        .filter(|version| version.starts_with(prefix.as_ref()))
        .map(CompletionCandidate::new)
        .collect()
}

fn detect_shell() -> Option<Shell> {
    let shell = std::env::var("SHELL").ok()?;
    shell_named(Path::new(&shell).file_name()?.to_str()?)
}

/// The shell a program name such as `$SHELL`'s last component names.
pub(crate) fn shell_named(name: &str) -> Option<Shell> {
    match name {
        "bash" => Some(Shell::Bash),
        "zsh" => Some(Shell::Zsh),
        "fish" => Some(Shell::Fish),
        "elvish" => Some(Shell::Elvish),
        "pwsh" | "powershell" => Some(Shell::Powershell),
        _ => None,
    }
}

/// Every shell `setup-shell` supports, in its message's order.
const SHELLS: [Shell; 5] = [
    Shell::Bash,
    Shell::Zsh,
    Shell::Fish,
    Shell::Elvish,
    Shell::Powershell,
];

/// Where `setup-shell --write` puts `shell`'s completion script, and the rc line the shell needs
/// to load it, if any.
pub(crate) fn completion_target(shell: Shell) -> Result<(PathBuf, Option<String>), String> {
    let data = config::data_home()?;
    Ok(match shell {
        Shell::Fish => (config::config_home()?.join("fish/completions/af.fish"), None),
        Shell::Bash => (
            data.join("bash-completion/completions/af"),
            Some("# bash-completion 2.x loads it on demand; older bash: source the file from ~/.bashrc".into()),
        ),
        Shell::Zsh => (
            data.join("zsh/site-functions/_af"),
            Some(format!(
                "fpath=({} $fpath); autoload -Uz compinit && compinit   # add to ~/.zshrc before compinit",
                data.join("zsh/site-functions").display()
            )),
        ),
        Shell::Elvish => (config::config_home()?.join("elvish/lib/af.elv"), Some("use af   # in rc.elv".into())),
        Shell::Powershell => (
            config::config_home()?.join("powershell/af.ps1"),
            Some(". ~/.config/powershell/af.ps1   # in $PROFILE".into()),
        ),
    })
}

/// The directory `setup-shell --write` renders the man pages into.
pub(crate) fn man_dir() -> Result<PathBuf, String> {
    Ok(config::data_home()?.join("man/man1"))
}

/// The file names of every man page `af self man` renders: one per visible command, one per
/// help topic.
pub(crate) fn man_page_names() -> Vec<String> {
    fn walk(command: &clap::Command, name: &str, names: &mut Vec<String>) {
        if command.is_hide_set() {
            return;
        }
        names.push(format!("{name}.1"));
        for sub in command.get_subcommands() {
            walk(sub, &format!("{name}-{}", sub.get_name()), names);
        }
    }
    let mut root = Af::command();
    root.build();
    let mut names = Vec::new();
    walk(&root, "af", &mut names);
    for (topic, _, _) in crate::topics::TOPICS {
        names.push(format!("af-{topic}.7"));
    }
    names
}

/// What `setup-shell --write` left on this machine, for every supported shell: the completion
/// files that exist and the af man pages present in the man directory.
pub(crate) struct ShellFiles {
    pub(crate) completions: Vec<(Shell, PathBuf)>,
    pub(crate) man_dir: PathBuf,
    pub(crate) man_pages: Vec<PathBuf>,
}

pub(crate) fn shell_files() -> Result<ShellFiles, String> {
    let mut completions = Vec::new();
    for shell in SHELLS {
        let (path, _) = completion_target(shell)?;
        if std::fs::symlink_metadata(&path).is_ok() {
            completions.push((shell, path));
        }
    }
    let man_dir = man_dir()?;
    let man_pages = man_page_names()
        .into_iter()
        .map(|name| man_dir.join(name))
        .filter(|path| std::fs::symlink_metadata(path).is_ok())
        .collect();
    Ok(ShellFiles {
        completions,
        man_dir,
        man_pages,
    })
}

/// Remove `path` when it is a file or a link; anything else there is not af's to remove.
fn remove_shell_file(path: &Path) -> Result<bool, String> {
    config::protect_wake_authority(path)?;
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("inspecting {}: {error}", path.display())),
        Ok(metadata) if metadata.is_dir() => Err(format!(
            "{} is a directory, not a file af wrote; left in place",
            path.display()
        )),
        Ok(_) => std::fs::remove_file(path)
            .map(|()| true)
            .map_err(|error| format!("removing {}: {error}", path.display())),
    }
}

/// Remove the af man pages present in the man directory; returns how many went.
fn remove_man_pages(dir: &Path) -> Result<usize, String> {
    let mut removed = 0;
    for name in man_page_names() {
        if remove_shell_file(&dir.join(name))? {
            removed += 1;
        }
    }
    Ok(removed)
}

pub(crate) fn setup_shell(shell: Option<Shell>, write: bool, remove: bool) -> Result<(), String> {
    let shell = shell.or_else(detect_shell).ok_or(
        "could not detect the shell from $SHELL — fix: af self setup-shell --shell bash|zsh|fish|elvish|powershell",
    )?;
    let (completion_path, rc_line) = completion_target(shell)?;
    let man_dir = man_dir()?;
    if remove {
        let completion = remove_shell_file(&completion_path)?;
        println!(
            "completions: {} ({})",
            completion_path.display(),
            if completion { "removed" } else { "absent" }
        );
        let pages = remove_man_pages(&man_dir)?;
        println!(
            "man pages:   {} ({pages} af page(s) removed)",
            man_dir.display()
        );
        if let Some(line) = &rc_line
            && !line.starts_with('#')
        {
            println!("done — remove the rc line you added for af, if any: {line}");
        } else {
            println!("done");
        }
        return Ok(());
    }
    println!("shell:       {}", shell.name());
    println!("completions: {}", completion_path.display());
    println!("man pages:   {}", man_dir.display());
    if let Some(line) = &rc_line {
        println!("rc line:     {line}");
    }
    if !write {
        println!("(dry run — add --write to install)");
        return Ok(());
    }
    let script = completion_script(shell)?;
    if let Some(parent) = completion_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("creating {}: {error}", parent.display()))?;
    }
    std::fs::write(&completion_path, script)
        .map_err(|error| format!("writing {}: {error}", completion_path.display()))?;
    man(&man_dir)?;
    // What the files do not do by themselves: fish autoloads the directory; every other shell
    // needs the line above in its rc file (bash-completion 2.x loads it on demand).
    match shell {
        Shell::Fish => println!("done — fish picks this up in a new shell"),
        _ => println!("done — add the rc line above, then open a new shell"),
    }
    Ok(())
}

pub(crate) fn man(out_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|error| format!("creating {}: {error}", out_dir.display()))?;
    let mut root = Af::command();
    root.build();
    let mut count = 0;
    render_man(&root, "af", out_dir, &mut count)?;
    for (topic, about, text) in crate::topics::TOPICS {
        let body = crate::topics::body(topic, text);
        let command = clap::Command::new(format!("af-{topic}"))
            .about(*about)
            .long_about(body);
        let page = clap_mangen::Man::new(command).section("7");
        let mut buf = Vec::new();
        page.render(&mut buf).map_err(|error| error.to_string())?;
        std::fs::write(out_dir.join(format!("af-{topic}.7")), buf)
            .map_err(|error| error.to_string())?;
        count += 1;
    }
    eprintln!(
        "af self: wrote {count} man pages into {}",
        out_dir.display()
    );
    Ok(())
}

fn render_man(
    command: &clap::Command,
    name: &str,
    out_dir: &Path,
    count: &mut usize,
) -> Result<(), String> {
    if command.is_hide_set() {
        return Ok(());
    }
    let page = clap_mangen::Man::new(command.clone().name(name.to_string()));
    let mut buf = Vec::new();
    page.render(&mut buf).map_err(|error| error.to_string())?;
    std::fs::write(out_dir.join(format!("{name}.1")), buf).map_err(|error| error.to_string())?;
    *count += 1;
    for sub in command.get_subcommands() {
        render_man(sub, &format!("{name}-{}", sub.get_name()), out_dir, count)?;
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------
// version

#[derive(Serialize)]
struct VersionView {
    version: &'static str,
    commit: &'static str,
    target: &'static str,
    release_key: &'static str,
    dispatched_from: Option<String>,
    receipt: Option<PathBuf>,
}

fn version_view() -> VersionView {
    let receipt = paths().ok().and_then(|paths| {
        running_receipt(&paths)
            .map(|receipt| version_dir(&paths, &receipt.version).join("receipt.toml"))
    });
    VersionView {
        version: running_version(),
        commit: COMMIT,
        target: TARGET,
        release_key: release_key_source(),
        dispatched_from: std::env::var(DISPATCHED_ENV).ok(),
        receipt,
    }
}

/// What `af --version --json` prints, for the telemetry configuration record; the dispatcher
/// variable's value is an environment value and never leaves here (`<env>` stands for it).
pub(crate) fn version_document() -> serde_json::Value {
    let mut view = version_view();
    if view.dispatched_from.is_some() {
        view.dispatched_from = Some("<env>".into());
    }
    serde_json::to_value(view).unwrap_or(serde_json::Value::Null)
}

pub(crate) fn print_version(json: bool) -> Result<(), String> {
    if !json {
        println!("af {}", running_version());
        return Ok(());
    }
    let view = version_view();
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &view).map_err(|error| error.to_string())?;
    writeln!(stdout).map_err(|error| error.to_string())
}

// ------------------------------------------------------------------------------------------
// what `af doctor` reads

/// This installation as `af doctor` reads it; reading it writes nothing.
pub(crate) struct Installation {
    pub(crate) running: Option<PathBuf>,
    pub(crate) receipt: Option<Receipt>,
    /// Where the running version's receipt is, or would be.
    pub(crate) receipt_path: PathBuf,
    /// The default link, `$XDG_BIN_HOME/af`.
    pub(crate) bin: PathBuf,
    pub(crate) default: Option<String>,
    pub(crate) default_status: &'static str,
    /// Staging directories no running installer holds: what a killed install left behind.
    pub(crate) abandoned_stagings: Vec<PathBuf>,
}

pub(crate) fn installation() -> Result<Installation, String> {
    let paths = paths()?;
    let default = default_version(&paths);
    Ok(Installation {
        running: std::env::current_exe().ok(),
        receipt: running_receipt(&paths),
        receipt_path: version_dir(&paths, VERSION).join("receipt.toml"),
        default_status: default_status(&paths, default.as_deref()),
        default,
        abandoned_stagings: staging_dirs(&paths)
            .into_iter()
            .filter(|dir| !staging_in_use(dir))
            .collect(),
        bin: paths.bin,
    })
}

/// A repository's af pin as `af doctor` reads it.
pub(crate) struct PinHere {
    pub(crate) version: String,
    pub(crate) lock: PathBuf,
    /// The lock records this target's archive digest: the pin names bytes, not just a version.
    pub(crate) bound: bool,
    /// The pinned version is installed here.
    pub(crate) installed: bool,
    /// The installed copy's receipt names the digest the lock records; `None` when either is
    /// missing.
    pub(crate) matches: Option<bool>,
}

/// The pin of the repository at `repo`, read as dispatch reads it; `Err` is the reason a lock
/// is refused.
pub(crate) fn pin_here(repo: &Path) -> Result<Option<PinHere>, String> {
    let Some(pinned) = read_pinned(repo)? else {
        return Ok(None);
    };
    let paths = paths()?;
    let digest = pinned.pin.digest_for(TARGET).map(str::to_string);
    let receipt = read_receipt(&paths, &pinned.pin.version);
    Ok(Some(PinHere {
        bound: digest.is_some(),
        installed: installed(&paths, &pinned.pin.version).is_some(),
        matches: match (&digest, &receipt) {
            (Some(digest), Some(receipt)) => Some(strip_sha256(digest) == receipt.sha256),
            _ => None,
        },
        version: pinned.pin.version,
        lock: pinned.lock,
    }))
}

/// Where the running version's install receipt is, or would be.
pub(crate) fn receipt_path() -> Result<PathBuf, String> {
    Ok(version_dir(&paths()?, VERSION).join("receipt.toml"))
}

/// The update check as `af doctor` reads it: the cache, the policy, and why checks are off.
pub(crate) struct UpdateFacts {
    pub(crate) checked_at_epoch: Option<u64>,
    pub(crate) now_epoch: u64,
    pub(crate) latest: Option<String>,
    pub(crate) policy: SelfPolicy,
    /// Why no check runs, when none does.
    pub(crate) off: Option<String>,
    /// The last attempt, when it failed: its time and its cause, as `af self status` prints them.
    pub(crate) failed: Option<(String, String)>,
    /// A check that has held the check lock for over an hour: what `af self status` says of it,
    /// and the command that clears it.
    pub(crate) stalled: Option<(String, String)>,
}

pub(crate) fn update_facts() -> Result<UpdateFacts, String> {
    let paths = paths()?;
    let policy = config::load_machine()?.self_policy()?;
    let cache = read_cache(&paths);
    let off = if offline() {
        Some(format!("{OFFLINE_ENV} is set"))
    } else if ci() {
        Some("CI is set".to_string())
    } else if !policy.update_check {
        Some("[self] update_check = false".to_string())
    } else if policy.auto_update == AutoUpdate::Never {
        Some("[self] auto_update = \"never\"".to_string())
    } else {
        None
    };
    let failed = cache
        .last_error
        .clone()
        .map(|error| (iso(cache.attempted_at_epoch), error));
    let lock = check_lock_path(&paths);
    let stalled = check_held_since(&paths)
        .and_then(|since| stalled_check(&paths, since))
        .map(|said| {
            let fix = format!("rm {}", shell_words::quote(&lock.display().to_string()));
            (said, fix)
        });
    Ok(UpdateFacts {
        checked_at_epoch: (cache.checked_at_epoch > 0).then_some(cache.checked_at_epoch),
        now_epoch: epoch_now(),
        latest: cache.latest,
        policy,
        off,
        failed,
        stalled,
    })
}

/// Whether the release source answers the way updates reach it: a local directory that can be
/// read, or GitHub's releases API anonymously over HTTPS. One bounded request whose answer is
/// discarded; nothing is written. `Err` says why the anonymous route is closed.
pub(crate) fn release_source_reachability(policy: &SelfPolicy) -> Result<String, String> {
    if let Some(root) = release_source_override() {
        return if root.is_dir() {
            Ok(format!(
                "{SOURCE_ENV} {} is a readable directory",
                root.display()
            ))
        } else {
            Err(format!(
                "{SOURCE_ENV} {} is not a directory",
                root.display()
            ))
        };
    }
    let url = format!(
        "https://api.github.com/repos/{}/releases?per_page=1",
        policy.source
    );
    let mut command = Command::new("curl");
    command
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "-sS",
            "--max-time",
            "10",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-H",
            "Accept: application/vnd.github+json",
        ])
        .arg(&url)
        .stdin(Stdio::null());
    let output = match af_process::reap::output(&mut command) {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("curl is not installed, so releases are reached through gh only".into());
        }
        Err(error) => return Err(format!("running curl: {error}")),
    };
    match String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u16>()
    {
        Ok(200) => Ok(format!("github:{} answers anonymously", policy.source)),
        Ok(code) if anonymous_refused(code) => Err(format!(
            "github:{} refuses anonymous requests (HTTP {code}), so updates need `gh auth login`",
            policy.source
        )),
        Ok(code) if code != 0 => Err(format!("github:{} answered HTTP {code}", policy.source)),
        _ => Err(format!(
            "github:{} cannot be reached: {}",
            policy.source,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(schema: &str, document: &serde_json::Value) {
        let schema: serde_json::Value = serde_json::from_str(schema).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(document)
            .map(|error| format!("{error} at {}", error.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:?}: {document}");
    }

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    /// Finding E7: a pre-release user hears of the next pre-release, and a release older than
    /// the one running is never printed as simply `latest`.
    #[test]
    fn a_status_qualifies_every_latest_below_or_beside_a_pre_release() {
        let rc3 = version("0.12.0-rc.3");
        assert_eq!(
            latest_text(&rc3, Some("0.11.0"), Some("0.12.0-rc.5"), false),
            "latest stable 0.11.0 · latest pre-release 0.12.0-rc.5 (you run 0.12.0-rc.3: af self \
             update --rc)"
        );
        // Active work steers text and JSON `next_action` identically to `af self install <pre>`.
        assert_eq!(
            latest_text(&rc3, Some("0.11.0"), Some("0.12.0-rc.5"), true),
            "latest stable 0.11.0 · latest pre-release 0.12.0-rc.5 (you run 0.12.0-rc.3: af self \
             install 0.12.0-rc.5)"
        );
        // Nothing newer: both named, no command.
        assert_eq!(
            latest_text(
                &version("0.12.0-rc.5"),
                Some("0.11.0"),
                Some("0.12.0-rc.5"),
                false
            ),
            "latest stable 0.11.0 · latest pre-release 0.12.0-rc.5"
        );
        // A stable release below the running stable one is qualified too.
        assert_eq!(
            latest_text(&version("0.12.1"), Some("0.12.0"), None, false),
            "latest stable 0.12.0"
        );
        // The plain form only for a stable af at or below the newest stable release.
        assert_eq!(
            latest_text(&version("0.11.0"), Some("0.12.0"), None, false),
            "latest 0.12.0"
        );
        assert_eq!(
            latest_text(&version("0.12.0"), Some("0.12.0"), None, false),
            "latest 0.12.0"
        );
        // A pre-release older than the newest stable release is not news.
        assert_eq!(
            latest_text(&rc3, Some("0.12.0"), Some("0.12.0-rc.4"), false),
            "latest stable 0.12.0"
        );
        assert_eq!(latest_text(&rc3, None, None, false), "");
        for (running, latest, pre) in [
            ("0.12.0-rc.3", Some("0.11.0"), Some("0.12.0-rc.5")),
            ("0.12.1", Some("0.12.0"), None),
            ("0.13.0-rc.1", Some("0.12.0"), None),
        ] {
            let text = latest_text(&version(running), latest, pre, false);
            assert!(!text.starts_with("latest 0"), "{running}: {text}");
        }
    }

    #[test]
    fn a_pre_release_user_is_told_of_the_next_pre_release_through_rc() {
        let cache = |latest: Option<&str>, pre: Option<&str>| CheckCache {
            latest: latest.map(str::to_string),
            latest_prerelease: pre.map(str::to_string),
            ..CheckCache::default()
        };
        let rc3 = version("0.12.0-rc.3");
        assert_eq!(
            newer_release(
                &cache(Some("0.11.0"), Some("0.12.0-rc.5")),
                &rc3,
                Channel::Stable
            ),
            Some(("0.12.0-rc.5".to_string(), "af self update --rc"))
        );
        assert_eq!(
            newer_release(
                &cache(Some("0.12.0"), Some("0.12.0-rc.5")),
                &rc3,
                Channel::Stable
            ),
            Some(("0.12.0".to_string(), "af self update"))
        );
        assert_eq!(
            newer_release(
                &cache(Some("0.11.0"), Some("0.12.0-rc.3")),
                &rc3,
                Channel::Stable
            ),
            None
        );
        // A stable af hears of stable releases only.
        assert_eq!(
            newer_release(
                &cache(Some("0.11.0"), Some("0.12.0-rc.5")),
                &version("0.11.0"),
                Channel::Stable
            ),
            None
        );
    }

    /// The cache this release writes is `af/self-check@4`, its schema's shape, a nightly's tag
    /// as the nightly channel's `latest` included, and a cache of version 3 is due a check, never
    /// read (ADR-0145).
    #[test]
    fn the_check_cache_is_version_4_and_matches_its_schema() {
        let mut cache = CheckCache {
            checked_at_epoch: 1_700_000_000,
            attempted_at_epoch: 1_700_000_100,
            last_error: Some(check_error(
                "curl https://api.github.com/x: curl did not answer\nwithin 70 s",
            )),
            latest: Some("0.11.0".into()),
            latest_prerelease: Some("0.12.0-rc.5".into()),
            channel: "stable".into(),
            ..CheckCache::default()
        };
        cache.auto_updated = Some(AutoUpdated {
            from: "0.11.0".into(),
            to: "0.12.0".into(),
            default: DefaultMark {
                version: Some("0.12.0".into()),
                activations: 2,
                link: Some("1:2:3.000000004".into()),
            },
        });
        let text = toml::to_string_pretty(&cache).unwrap();
        let value: toml::Value = toml::from_str(&text).unwrap();
        let schema = include_str!("../../../schemas/self-check-v4.json");
        valid(schema, &serde_json::to_value(&value).unwrap());
        valid(
            schema,
            &serde_json::to_value(CheckCache::default()).unwrap(),
        );
        let nightly = CheckCache {
            latest: Some("nightly-2026.10.29".into()),
            channel: "nightly".into(),
            ..CheckCache::default()
        };
        let nightly: toml::Value =
            toml::from_str(&toml::to_string_pretty(&nightly).unwrap()).unwrap();
        valid(schema, &serde_json::to_value(&nightly).unwrap());
        assert_eq!(
            cache.last_error.as_deref(),
            Some("curl https://api.github.com/x: curl did not answer within 70 s")
        );
        let back: CheckCache = toml::from_str(&text).unwrap();
        assert_eq!(back.schema, "af/self-check@4");
        assert_eq!(back.latest_prerelease.as_deref(), Some("0.12.0-rc.5"));
        // Version 3 fails closed: its cache is read as none.
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            versions: dir.path().join("versions"),
            bin: dir.path().join("bin/af"),
            state_file: dir.path().join("self.toml"),
            cache_file: dir.path().join("latest.toml"),
        };
        std::fs::write(
            &paths.cache_file,
            "schema = \"af/self-check@3\"\nchecked_at_epoch = 5\nlatest = \"0.11.0\"\n",
        )
        .unwrap();
        assert_eq!(read_cache(&paths).checked_at_epoch, 0);
        std::fs::write(&paths.cache_file, &text).unwrap();
        assert_eq!(read_cache(&paths).checked_at_epoch, 1_700_000_000);
    }

    #[test]
    fn a_recorded_failure_is_one_bounded_line() {
        let long = format!("first\nsecond\t{}", "é".repeat(400));
        let line = check_error(&long);
        assert!(line.len() <= MAX_CHECK_ERROR_BYTES, "{}", line.len());
        assert!(line.starts_with("first second é"), "{line}");
        assert!(!line.chars().any(char::is_control));
    }

    /// `check_every` counts from the last attempt, answered or not.
    #[test]
    fn a_failed_attempt_throttles_the_next_check() {
        let policy = SelfPolicy {
            update_check: true,
            check_every: std::time::Duration::from_secs(100),
            auto_update: AutoUpdate::Notify,
            channel: Channel::Stable,
            install_pins: InstallPins::Ask,
            keep_versions: 3,
            source: "owner/repo".into(),
        };
        let mut cache = CheckCache {
            checked_at_epoch: 1_000,
            ..CheckCache::default()
        };
        assert!(check_due(&policy, &cache, 1_200));
        cache.attempted_at_epoch = 1_150;
        assert!(!check_due(&policy, &cache, 1_200));
        assert!(check_due(&policy, &cache, 1_250));
    }

    /// `af self status --json` is `af/self-status@3`, its schema's shape.
    #[test]
    fn the_status_document_matches_its_schema() {
        let view = StatusView {
            schema: STATUS_SCHEMA,
            version: VERSION,
            target: TARGET,
            commit: COMMIT,
            release_key: release_key_source(),
            running: PathBuf::from("/usr/local/bin/af"),
            receipt: Some(Receipt {
                version: "0.11.0".into(),
                target: TARGET.into(),
                source: "github:owner/repo".into(),
                asset: asset_name("v0.11.0"),
                sha256: "0".repeat(64),
                verified_by: "minisign".into(),
                installed_at: "2026-10-01T00:00:00Z".into(),
                tag: None,
                channel: None,
                commit: None,
            }),
            default: Some("0.11.0".into()),
            default_status: "managed",
            installed: vec!["0.11.0".into()],
            pin: Some(PinView {
                version: "0.11.0".into(),
                lock: PathBuf::from("/repo/.af/af.lock"),
                installed: true,
                digest: None,
            }),
            pinned_projects: vec![SeenPin {
                lock: PathBuf::from("/repo/.af/af.lock"),
                version: "0.11.0".into(),
                seen: "2026-10-01T00:00:00Z".into(),
            }],
            last_check: Some(iso(1_700_000_000)),
            last_attempt: Some(iso(1_700_000_100)),
            last_error: Some("the GitHub API answered HTTP 404".into()),
            latest: Some("0.11.0".into()),
            latest_prerelease: Some("0.12.0-rc.5".into()),
            check_stalled_since: Some(iso(1_699_000_000)),
            check_lock: Some(PathBuf::from("/c/latest.lock")),
            next_action: Some("rm /c/latest.lock".into()),
            active_work: active_work::ActiveWorkReport {
                items: vec![
                    active_work::ActiveWorkItem {
                        kind: active_work::ActiveWorkKind::Task,
                        store: PathBuf::from("/s/task/local/abc"),
                        id: "t-1".into(),
                        state: "waiting (plan approval)".into(),
                        pending_approval: true,
                        writer_release: Some("0.11.0".into()),
                    },
                    active_work::ActiveWorkItem {
                        kind: active_work::ActiveWorkKind::AflRun,
                        store: PathBuf::from("/s/afl/runs.sqlite"),
                        id: "run-1".into(),
                        state: "in-flight".into(),
                        pending_approval: false,
                        writer_release: None,
                    },
                ],
            },
            policy: PolicyView {
                update_check: true,
                check_every_secs: 86_400,
                auto_update: "notify",
                channel: "stable",
                install_pins: "ask",
                keep_versions: 3,
                source: "owner/repo".into(),
            },
            paths: BTreeMap::from([
                ("versions", PathBuf::from("/d/versions")),
                ("default", PathBuf::from("/b/af")),
                ("state", PathBuf::from("/s/self.toml")),
                ("cache", PathBuf::from("/c/latest.toml")),
            ]),
        };
        let schema = include_str!("../../../schemas/self-status-v3.json");
        valid(schema, &serde_json::to_value(&view).unwrap());
        let bare = StatusView {
            receipt: None,
            default: None,
            pin: None,
            last_check: None,
            last_attempt: None,
            last_error: None,
            latest: None,
            latest_prerelease: None,
            check_stalled_since: None,
            check_lock: None,
            next_action: None,
            active_work: active_work::ActiveWorkReport::default(),
            ..view
        };
        valid(schema, &serde_json::to_value(&bare).unwrap());
        // On the nightly channel the document keeps its shape: the policy names the channel,
        // `latest` the newest nightly's tag, and a nightly's receipt shows the fields every
        // receipt has.
        let nightly = StatusView {
            receipt: Some(
                Receipt {
                    version: "0.14.0-nightly.20261029".into(),
                    target: TARGET.into(),
                    source: "github:owner/repo".into(),
                    asset: asset_name("nightly-2026.10.29"),
                    sha256: "0".repeat(64),
                    verified_by: "minisign".into(),
                    installed_at: "2026-10-29T00:00:00Z".into(),
                    tag: Some("nightly-2026.10.29".into()),
                    channel: Some("nightly".into()),
                    commit: Some("0123456789ab".into()),
                }
                .status_view(),
            ),
            latest: Some("nightly-2026.10.30".into()),
            policy: PolicyView {
                channel: Channel::Nightly.name(),
                ..bare.policy
            },
            ..bare
        };
        valid(schema, &serde_json::to_value(&nightly).unwrap());
    }

    /// Finding S2: the holder of the check lock stamps when it took it, and a lock held for over
    /// an hour is reported with the command that clears it.
    #[test]
    fn a_check_lock_held_for_over_an_hour_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            versions: dir.path().join("versions"),
            bin: dir.path().join("bin/af"),
            state_file: dir.path().join("self.toml"),
            cache_file: dir.path().join("self/latest.toml"),
        };
        assert_eq!(check_held_since(&paths), None, "no lock file");
        let held = try_lock_check(&paths).unwrap().expect("free");
        let stamp = std::fs::read_to_string(paths.cache_file.with_extension("lock")).unwrap();
        assert!(stamp.starts_with("started_at_epoch = "), "{stamp}");
        let since = check_held_since(&paths).expect("held");
        assert!(epoch_now().saturating_sub(since) < 60);
        assert_eq!(
            stalled_check(&paths, since),
            None,
            "a fresh check is no stall"
        );
        let stalled = stalled_check(&paths, epoch_now() - 2 * 3600).unwrap();
        assert!(
            stalled.starts_with("a release check has been running since ")
                && stalled.ends_with(&format!(
                    "; fix: rm {}",
                    paths.cache_file.with_extension("lock").display()
                )),
            "{stalled}"
        );
        drop(held);
        assert_eq!(check_held_since(&paths), None, "released");
    }

    #[test]
    fn iso_renders_known_instants() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(1_756_857_600), "2025-09-03T00:00:00Z");
    }

    #[test]
    fn record_check_stores_the_discovered_release() {
        let mut cache = CheckCache::default();
        record_check(&mut cache, Some("0.9.0-rc.8".to_string()), Channel::Rc);
        assert_eq!(cache.latest.as_deref(), Some("0.9.0-rc.8"));
        assert_eq!(cache.channel, "rc");
        assert!(cache.checked_at_epoch > 0);
        record_check(
            &mut cache,
            Some("nightly-2026.10.29".to_string()),
            Channel::Nightly,
        );
        assert_eq!(cache.latest.as_deref(), Some("nightly-2026.10.29"));
        assert_eq!(cache.channel, "nightly");
    }

    #[test]
    fn update_failure_names_the_surviving_default() {
        let text = update_failed("release v9.9.9 does not exist", "9.9.9");
        assert!(text.starts_with("release v9.9.9 does not exist\n"));
        assert!(text.contains("af 9.9.9 was not installed"));
        assert!(text.contains(&format!("af {VERSION} remains the default")));
    }

    fn policy(update_check: bool, auto_update: AutoUpdate) -> SelfPolicy {
        SelfPolicy {
            update_check,
            check_every: std::time::Duration::from_secs(86_400),
            auto_update,
            channel: Channel::Stable,
            install_pins: InstallPins::Ask,
            keep_versions: 3,
            source: "owner/repo".to_string(),
        }
    }

    #[test]
    fn check_every_throttles_invocations_and_the_policy_can_turn_checks_off() {
        let now = 1_000_000;
        let fresh = CheckCache {
            checked_at_epoch: now - 60,
            ..CheckCache::default()
        };
        let stale = CheckCache {
            checked_at_epoch: now - 86_400,
            ..CheckCache::default()
        };
        let notify = policy(true, AutoUpdate::Notify);
        assert!(check_due(&notify, &CheckCache::default(), now));
        assert!(check_due(&notify, &stale, now));
        assert!(!check_due(&notify, &fresh, now));
        assert!(check_due(&policy(true, AutoUpdate::Always), &stale, now));
        assert!(!check_due(&policy(false, AutoUpdate::Notify), &stale, now));
        assert!(!check_due(&policy(true, AutoUpdate::Never), &stale, now));
    }

    fn staged(staging: &Path, version: &str, sha256: &str) {
        let receipt = Receipt {
            version: version.to_string(),
            target: TARGET.to_string(),
            source: "test".to_string(),
            asset: asset_name(&release_tag(version)),
            sha256: sha256.to_string(),
            verified_by: "test".to_string(),
            installed_at: iso_now(),
            tag: None,
            channel: None,
            commit: None,
        };
        let binary = staging.with_extension("bin");
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();
        stage(staging, &binary, &receipt).unwrap();
    }

    #[test]
    fn publishing_keeps_a_copy_another_installer_finished_first_and_its_lock_digest() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths {
            versions: root.path().join("versions"),
            bin: root.path().join("bin/af"),
            state_file: root.path().join("state/self.toml"),
            cache_file: root.path().join("cache/latest.toml"),
        };
        std::fs::create_dir_all(&paths.versions).unwrap();
        let anchor = std::fs::File::open(&paths.versions).unwrap();
        let first = paths.versions.join(".0.9.0.1");
        staged(&first, "0.9.0", "aa");
        let Ok(binary) = publish(&paths, "0.9.0", Some("sha256:aa"), &first, &anchor) else {
            panic!("the first installer publishes");
        };
        assert_eq!(binary, version_binary(&paths, "0.9.0"));
        assert!(
            !first.exists(),
            "publishing is the staging directory's rename"
        );

        // A second installer that fetched meanwhile keeps the published copy, not its own.
        let second = paths.versions.join(".0.9.0.2");
        staged(&second, "0.9.0", "bb");
        let Ok(kept) = publish(&paths, "0.9.0", None, &second, &anchor) else {
            panic!("the second installer keeps the published copy");
        };
        assert_eq!(kept, binary);
        assert_eq!(read_receipt(&paths, "0.9.0").unwrap().sha256, "aa");
        // Under a project lock the published bytes must still be the lock's.
        assert!(matches!(
            publish(&paths, "0.9.0", Some("sha256:bb"), &second, &anchor),
            Err(InstallError::Mismatch(_))
        ));
        assert!(matches!(
            already_installed(&paths, "0.9.0", Some("sha256:aa")),
            Ok(Some(_))
        ));
        assert!(matches!(already_installed(&paths, "0.9.1", None), Ok(None)));
    }

    fn private_paths(root: &Path) -> Paths {
        Paths {
            versions: root.join("versions"),
            bin: root.join("bin/af"),
            state_file: root.join("state/self.toml"),
            cache_file: root.join("cache/latest.toml"),
        }
    }

    /// A pid no process can have: past every system's process id limit.
    const NO_PROCESS: i32 = i32::MAX;

    #[test]
    fn only_an_abandoned_staging_directory_is_recovered() {
        assert!(staging_name(".0.9.0.123"));
        assert!(staging_name(".0.9.0-rc.1.123"));
        assert!(!staging_name(".lock"));
        assert!(!staging_name("0.9.0"));
        assert!(!staging_name(".0.9.0."));
        assert!(!staging_name(".nope.123"));

        let root = tempfile::tempdir().unwrap();
        let paths = private_paths(root.path());
        let dir = |name: String| {
            let dir = paths.versions.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("af"), "partial").unwrap();
            dir
        };
        // Killed after it began staging: nothing holds the directory and its process is gone.
        let abandoned = dir(format!(".0.9.0.{NO_PROCESS}"));
        // An `af` installer holds its directory locked.
        let held = dir(format!(".0.9.1.{NO_PROCESS}"));
        let lock = std::fs::File::open(&held).unwrap();
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        // `install.sh` holds no lock, but its process is alive.
        let live = dir(format!(".0.9.2.{}", std::process::id()));
        // A link is never a staging directory, nor is what it leads to removed.
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(
            &elsewhere,
            paths.versions.join(format!(".0.9.3.{NO_PROCESS}")),
        )
        .unwrap();

        assert_eq!(
            staging_dirs(&paths),
            vec![abandoned.clone(), held.clone(), live.clone()]
        );
        let inventory = installed_for_storage(&paths, &paths.versions, false).unwrap();
        let protected = |dir: &Path| {
            inventory
                .iter()
                .find(|version| version.directory == dir)
                .map(|version| version.protected)
        };
        assert_eq!(protected(&abandoned), Some(None), "counted and evictable");
        assert_eq!(protected(&held), Some(Some(STAGING_IN_USE)));
        assert_eq!(protected(&live), Some(Some(STAGING_IN_USE)));

        recover_abandoned_staging(&paths);
        assert!(!abandoned.exists());
        assert!(held.join("af").is_file());
        assert!(live.join("af").is_file());
        assert!(elsewhere.is_dir());
        drop(lock);
        assert_eq!(
            protected_now(&paths, &format!(".0.9.1.{NO_PROCESS}")),
            None,
            "released by its installer"
        );
        assert_eq!(
            protected_now(&paths, &format!(".0.9.2.{}", std::process::id())),
            Some(STAGING_IN_USE)
        );
    }

    #[test]
    fn an_activation_never_overwrites_a_default_changed_since_it_was_read() {
        let root = tempfile::tempdir().unwrap();
        let paths = private_paths(root.path());
        std::fs::create_dir_all(&paths.versions).unwrap();
        let anchor = std::fs::File::open(&paths.versions).unwrap();
        for (version, sha256) in [("0.9.0", "aa"), ("0.9.1", "bb"), ("0.9.2", "cc")] {
            let staging = paths.versions.join(format!(".{version}.1"));
            staged(&staging, version, sha256);
            assert!(publish(&paths, version, None, &staging, &anchor).is_ok());
        }
        // Read before the install: no default. An explicit update made 0.9.0 the default since.
        let none = default_mark(&paths);
        set_default(&paths, "0.9.0").unwrap();
        assert_eq!(set_default_unless_changed(&paths, "0.9.2", &none), Ok(None));
        assert_eq!(default_version(&paths).as_deref(), Some("0.9.0"));
        assert_eq!(read_state(&paths).activations.len(), 1);

        // Read at 0.9.0; since, an update to 0.9.1 and a rollback to 0.9.0. The version is the
        // one read, but the operator chose it again: kept.
        let read = default_mark(&paths);
        set_default(&paths, "0.9.1").unwrap();
        set_default(&paths, "0.9.0").unwrap();
        assert_eq!(default_mark(&paths).version, read.version);
        assert_eq!(set_default_unless_changed(&paths, "0.9.2", &read), Ok(None));
        assert_eq!(default_version(&paths).as_deref(), Some("0.9.0"));
        assert_eq!(read_state(&paths).activations.len(), 3);

        // Unchanged since it was read, what other writers record meanwhile included: activated.
        let read = default_mark(&paths);
        let mut state = read_state(&paths);
        state.last_check = Some(iso_now());
        write_state(&paths, &state).unwrap();
        let left = set_default_unless_changed(&paths, "0.9.2", &read).unwrap();
        assert_eq!(default_version(&paths).as_deref(), Some("0.9.2"));
        assert_eq!(
            left,
            Some(default_mark(&paths)),
            "the mark the activation left"
        );
    }

    /// A private layout with `versions` installed, published as an installer publishes them.
    fn installed_releases(root: &Path, versions: &[&str]) -> Paths {
        let paths = private_paths(root);
        std::fs::create_dir_all(&paths.versions).unwrap();
        let anchor = std::fs::File::open(&paths.versions).unwrap();
        for version in versions {
            let staging = paths.versions.join(format!(".{version}.1"));
            staged(&staging, version, "aa");
            assert!(publish(&paths, version, None, &staging, &anchor).is_ok());
        }
        paths
    }

    #[test]
    fn a_removal_never_deletes_a_version_activated_or_pinned_while_it_waited() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.0", "0.9.1", "0.9.2"]);
        set_default(&paths, "0.9.0").unwrap();
        // Read before: neither 0.9.1 nor 0.9.2 is protected.
        assert_eq!(protected_now(&paths, "0.9.1"), None);
        assert_eq!(protected_now(&paths, "0.9.2"), None);
        let remove_later = |version: &'static str| {
            let root = root.path().to_path_buf();
            std::thread::spawn(move || remove_version(&private_paths(&root), version))
        };

        // A background check holds the versions lock and activates 0.9.2 while its removal
        // waits: the removal reads the default again under the lock and keeps it.
        let activation = install_lock(&paths).unwrap();
        let removal = remove_later("0.9.2");
        set_default_locked(&paths, "0.9.2").unwrap();
        drop(activation);
        let removed = removal.join().unwrap();
        assert!(
            removed
                .as_ref()
                .is_err_and(|error| error.contains("is the default")),
            "{removed:?}"
        );
        assert_eq!(default_version(&paths).as_deref(), Some("0.9.2"));
        assert!(version_binary(&paths, "0.9.2").is_file());

        // A dispatch records a pin of 0.9.1 under the lock while its removal waits: kept.
        let lock = root.path().join("repo/.af/af.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "version = 1\n\n[af]\nversion = \"0.9.1\"\n").unwrap();
        let dispatch = install_lock(&paths).unwrap();
        let removal = remove_later("0.9.1");
        let mut state = read_state(&paths);
        state.pins.push(SeenPin {
            lock: lock.clone(),
            version: "0.9.1".to_string(),
            seen: iso_now(),
        });
        write_state(&paths, &state).unwrap();
        drop(dispatch);
        let removed = removal.join().unwrap();
        assert!(
            removed
                .as_ref()
                .is_err_and(|error| error.contains("pinned by a project")),
            "{removed:?}"
        );
        assert!(version_binary(&paths, "0.9.1").is_file());

        // Neither the default nor pinned any longer: removed.
        set_default(&paths, "0.9.0").unwrap();
        remove_version(&paths, "0.9.2").unwrap();
        assert!(!version_dir(&paths, "0.9.2").exists());
        std::fs::remove_file(&lock).unwrap();
        remove_version(&paths, "0.9.1").unwrap();
        assert!(!version_dir(&paths, "0.9.1").exists());
        assert_eq!(default_version(&paths).as_deref(), Some("0.9.0"));
    }

    #[test]
    fn a_prune_keeps_a_version_activated_while_it_waited() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.0", "0.9.1", "0.9.2"]);
        set_default(&paths, "0.9.0").unwrap();

        // Keeping none, the prune would remove 0.9.1 and 0.9.2; a background check activates
        // 0.9.2 under the versions lock while the prune waits for it.
        let activation = install_lock(&paths).unwrap();
        let pruning = {
            let root = root.path().to_path_buf();
            std::thread::spawn(move || prune_versions(&private_paths(&root), 0))
        };
        set_default_locked(&paths, "0.9.2").unwrap();
        drop(activation);
        assert_eq!(pruning.join().unwrap(), Ok(2));

        assert_eq!(default_version(&paths).as_deref(), Some("0.9.2"));
        assert!(version_binary(&paths, "0.9.2").is_file());
        assert!(
            !version_dir(&paths, "0.9.0").exists(),
            "no longer the default"
        );
        assert!(!version_dir(&paths, "0.9.1").exists());
    }

    #[test]
    fn an_update_notice_is_shown_only_while_the_activation_it_names_stands() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.0", "0.9.2"]);
        let always = policy(true, AutoUpdate::Always);
        // What a background check caches once it activated 0.9.2 over 0.9.0.
        let activated = |paths: &Paths| {
            set_default(paths, "0.9.0").unwrap();
            let from = default_mark(paths);
            let default = set_default_unless_changed(paths, "0.9.2", &from)
                .unwrap()
                .unwrap();
            let cache = CheckCache {
                checked_at_epoch: 1_000_000,
                latest: Some("0.9.2".to_string()),
                channel: "stable".to_string(),
                auto_updated: Some(AutoUpdated {
                    from: "0.9.0".to_string(),
                    to: "0.9.2".to_string(),
                    default,
                }),
                ..CheckCache::default()
            };
            write_cache(paths, &cache).unwrap();
            // Beside the lock's file, which the command that scheduled the check created.
            drop(create_check_lock(paths).unwrap());
        };
        let assert_cleared = |paths: &Paths| {
            let cache = read_cache(paths);
            assert_eq!(cache.auto_updated, None);
            assert_eq!(cache.latest.as_deref(), Some("0.9.2"));
            assert_eq!(cache.checked_at_epoch, 1_000_000);
        };

        // Shown once, while the default is the one the activation left.
        activated(&paths);
        assert_eq!(
            take_notice(&paths, &always).as_deref(),
            Some("af self: updated the default from 0.9.0 to 0.9.2; new shells run it")
        );
        assert_cleared(&paths);
        assert_eq!(take_notice(&paths, &always), None);

        // Rolled back to 0.9.0 before the next command: cleared unshown.
        activated(&paths);
        set_default(&paths, "0.9.0").unwrap();
        // While a check holds the check lock, even a stale notice is left to it.
        let check = try_lock_check(&paths).unwrap().unwrap();
        assert_eq!(take_notice(&paths, &always), None);
        assert!(read_cache(&paths).auto_updated.is_some());
        drop(check);
        assert_eq!(take_notice(&paths, &always), None);
        assert_cleared(&paths);

        // Rolled back to 0.9.0 and updated to 0.9.2 again by the operator: the default is the
        // version the notice names, but not the activation that made it. Cleared unshown.
        activated(&paths);
        set_default(&paths, "0.9.0").unwrap();
        set_default(&paths, "0.9.2").unwrap();
        assert_eq!(default_version(&paths).as_deref(), Some("0.9.2"));
        assert_eq!(take_notice(&paths, &always), None);
        assert_cleared(&paths);
    }

    #[test]
    fn the_check_cache_reads_only_the_shape_this_release_writes() {
        let root = tempfile::tempdir().unwrap();
        let paths = private_paths(root.path());
        let cache = CheckCache {
            checked_at_epoch: 1_000_000,
            latest: Some("0.9.2".to_string()),
            channel: "stable".to_string(),
            auto_updated: Some(AutoUpdated {
                from: "0.9.0".to_string(),
                to: "0.9.2".to_string(),
                default: DefaultMark {
                    version: Some("0.9.2".to_string()),
                    activations: 2,
                    link: Some("1:2:3.000000004".to_string()),
                },
            }),
            ..CheckCache::default()
        };
        write_cache(&paths, &cache).unwrap();
        let text = std::fs::read_to_string(&paths.cache_file).unwrap();
        assert!(
            text.starts_with(&format!("schema = \"{CHECK_CACHE_SCHEMA}\"\n")),
            "{text}"
        );
        let read = read_cache(&paths);
        assert_eq!(read.checked_at_epoch, 1_000_000);
        assert_eq!(read.latest.as_deref(), Some("0.9.2"));
        assert_eq!(read.channel, "stable");
        assert_eq!(read.auto_updated, cache.auto_updated);

        // The unversioned shape earlier releases wrote, another schema, and an unknown field
        // are each read as no cache: the next command is due a check.
        for refused in [
            "checked_at_epoch = 1000000\nlatest = \"0.9.2\"\nchannel = \"stable\"\nauto_updated_to = \"0.9.2\"\nauto_updated_from = \"0.9.0\"\n".to_string(),
            text.replace(CHECK_CACHE_SCHEMA, "af/self-check@1"),
            format!("{text}surprise = 1\n"),
        ] {
            std::fs::write(&paths.cache_file, &refused).unwrap();
            let read = read_cache(&paths);
            assert_eq!(read.checked_at_epoch, 0, "{refused}");
            assert_eq!(read.latest, None, "{refused}");
            assert_eq!(read.auto_updated, None, "{refused}");
            assert_eq!(read.schema, CHECK_CACHE_SCHEMA);
        }
    }

    #[test]
    fn an_install_never_publishes_into_versions_removed_while_it_fetched() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.0"]);
        // An installer began in these versions, then fetched while an uninstall removed them.
        let anchor = std::fs::File::open(&paths.versions).unwrap();
        std::fs::remove_dir_all(&paths.versions).unwrap();
        let staging = root.path().join("fetched");
        staged(&staging, "0.9.1", "bb");
        let gone = |result: Result<PathBuf, InstallError>| matches!(result, Err(InstallError::Other(text)) if text.contains("was removed while the release was fetched"));
        assert!(gone(publish(&paths, "0.9.1", None, &staging, &anchor)));
        assert!(begin_staging(&paths, "0.9.1", &anchor).is_err());
        assert!(!paths.versions.exists(), "nothing recreated the versions");

        // Versions made again since, by another installation, are not the ones it began in.
        std::fs::create_dir_all(&paths.versions).unwrap();
        assert!(gone(publish(&paths, "0.9.1", None, &staging, &anchor)));
        assert!(begin_staging(&paths, "0.9.1", &anchor).is_err());
        assert!(!version_dir(&paths, "0.9.1").exists());
        assert!(staging_dirs(&paths).is_empty());
        assert!(
            staging.join("af").is_file(),
            "the staged bytes stay the installer's"
        );
    }

    #[test]
    fn a_dispatch_pins_only_the_release_still_installed_under_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.0", "0.9.1"]);
        set_default(&paths, "0.9.0").unwrap();
        let lock = root.path().join("repo/.af/af.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "version = 1\n\n[af]\nversion = \"0.9.1\"\n").unwrap();

        // A dispatch saw 0.9.1 installed without the lock; a removal took the lock first and
        // deleted it before the pin was recorded. The dispatch's recheck finds it gone and
        // records nothing.
        assert!(installed(&paths, "0.9.1").is_some());
        remove_version(&paths, "0.9.1").unwrap();
        assert!(matches!(
            pin_installed(&paths, &lock, "0.9.1", Some("sha256:aa")),
            Ok(None)
        ));
        assert!(read_state(&paths).pins.is_empty());

        // Installed again, it is pinned in the same critical section that finds it, and a
        // removal that comes after keeps it.
        let staging = paths.versions.join(".0.9.1.1");
        staged(&staging, "0.9.1", "aa");
        let anchor = std::fs::File::open(&paths.versions).unwrap();
        assert!(publish(&paths, "0.9.1", None, &staging, &anchor).is_ok());
        let Ok(Some(binary)) = pin_installed(&paths, &lock, "0.9.1", Some("sha256:aa")) else {
            panic!("the installed release is pinned");
        };
        assert_eq!(binary, version_binary(&paths, "0.9.1"));
        let removed = remove_version(&paths, "0.9.1");
        assert!(
            removed
                .as_ref()
                .is_err_and(|error| error.contains("pinned by a project")),
            "{removed:?}"
        );
        assert!(binary.is_file());

        // Bytes that are not the lock's are refused under the lock as well, and not pinned.
        let other = root.path().join("repo2/.af/af.lock");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "version = 1\n\n[af]\nversion = \"0.9.0\"\n").unwrap();
        assert!(matches!(
            pin_installed(&paths, &other, "0.9.0", Some("sha256:bb")),
            Err(InstallError::Mismatch(_))
        ));
        assert!(
            !read_state(&paths)
                .pins
                .iter()
                .any(|seen| seen.version == "0.9.0")
        );
    }

    #[test]
    fn a_scheduled_check_never_creates_its_lock() {
        let root = tempfile::tempdir().unwrap();
        let paths = private_paths(root.path());
        // Purged, or never scheduled: nothing to lock, and nothing is created.
        assert!(matches!(try_lock_existing_check(&paths), Ok(None)));
        assert!(!paths.cache_file.parent().unwrap().exists());

        // Scheduled: the command created the lock, which one check holds at a time.
        drop(create_check_lock(&paths).unwrap());
        let held = try_lock_existing_check(&paths).unwrap().unwrap();
        assert!(matches!(try_lock_existing_check(&paths), Ok(None)));
        assert!(matches!(try_lock_check(&paths), Ok(None)));
        drop(held);

        // Removed by a purge: a check that starts after never makes it again.
        let lock = paths.cache_file.with_extension("lock");
        std::fs::remove_dir_all(lock.parent().unwrap()).unwrap();
        assert!(matches!(try_lock_existing_check(&paths), Ok(None)));
        assert!(!lock.parent().unwrap().exists());
    }

    #[test]
    fn a_command_that_finishes_after_a_purge_recreates_nothing() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.1"]);
        let notify = policy(true, AutoUpdate::Notify);
        let notice = format!("af 999.0.0 is available (running {VERSION}) — af self update");
        let cache = CheckCache {
            checked_at_epoch: 1_000_000,
            latest: Some("999.0.0".to_string()),
            channel: "stable".to_string(),
            ..CheckCache::default()
        };
        write_cache(&paths, &cache).unwrap();
        let lock = paths.cache_file.with_extension("lock");
        let cache_dir = paths.cache_file.parent().unwrap().to_path_buf();

        // Without its lock's file the notice is not read, and the file is not made for it; a
        // binary that is gone schedules nothing, its versions standing or not.
        assert_eq!(take_notice(&paths, &notify), None);
        assert!(matches!(
            create_check_lock_while_installed(&paths, || false),
            Ok(None)
        ));
        assert!(!lock.exists());

        // Installed: the command makes the lock's file under the versions lock, and the notice
        // is read under it.
        assert!(matches!(
            create_check_lock_while_installed(&paths, || true),
            Ok(Some(_))
        ));
        assert!(lock.is_file());
        assert_eq!(
            take_notice(&paths, &notify).as_deref(),
            Some(notice.as_str())
        );

        // An uninstall holds the check lock to the end: removes the versions, with the binary
        // they hold, then purges the cache. A command that finishes meanwhile or afterwards reads
        // no notice and makes no lock, cache or versions again.
        let uninstall = try_lock_check(&paths).unwrap().unwrap();
        assert_eq!(take_notice(&paths, &notify), None);
        std::fs::remove_dir_all(&paths.versions).unwrap();
        std::fs::remove_dir_all(&cache_dir).unwrap();
        assert_eq!(take_notice(&paths, &notify), None);
        drop(uninstall);
        assert_eq!(take_notice(&paths, &notify), None);
        assert!(matches!(
            create_check_lock_while_installed(&paths, || false),
            Ok(None)
        ));
        assert!(!cache_dir.exists(), "the purged cache was recreated");
        assert!(
            !paths.versions.exists(),
            "the removed versions were recreated"
        );

        // A binary another installer put there, which no uninstall removes, still schedules,
        // and makes no versions directory for it.
        assert!(matches!(
            create_check_lock_while_installed(&paths, || true),
            Ok(Some(_))
        ));
        assert!(lock.is_file());
        assert!(!paths.versions.exists());
    }

    #[test]
    fn scheduling_a_check_never_waits_for_the_versions_lock() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.1"]);
        let lock = paths.cache_file.with_extension("lock");

        // A prune, an install or an uninstall holds the versions lock: the attempt is skipped
        // at once, and nothing is made for it.
        let prune = install_lock(&paths).unwrap();
        assert!(matches!(
            create_check_lock_while_installed(&paths, || true),
            Ok(None)
        ));
        assert!(!lock.exists());

        // Free again: a later command makes the lock's file.
        drop(prune);
        assert!(matches!(
            create_check_lock_while_installed(&paths, || true),
            Ok(Some(_))
        ));
        assert!(lock.is_file());
    }

    #[test]
    fn an_update_notice_whose_clearing_failed_is_kept_for_a_later_command() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.0", "0.9.2"]);
        let always = policy(true, AutoUpdate::Always);
        set_default(&paths, "0.9.0").unwrap();
        let from = default_mark(&paths);
        let default = set_default_unless_changed(&paths, "0.9.2", &from)
            .unwrap()
            .unwrap();
        let cache = CheckCache {
            checked_at_epoch: 1_000_000,
            latest: Some("0.9.2".to_string()),
            channel: "stable".to_string(),
            auto_updated: Some(AutoUpdated {
                from: "0.9.0".to_string(),
                to: "0.9.2".to_string(),
                default,
            }),
            ..CheckCache::default()
        };
        write_cache(&paths, &cache).unwrap();
        drop(create_check_lock(&paths).unwrap());
        let written = std::fs::read(&paths.cache_file).unwrap();

        // The cache stays readable, but its replacement cannot be written: the temporary's path
        // is a directory. Nothing is shown, however often, and the notice stays.
        let tmp = paths
            .cache_file
            .with_extension(format!("tmp.{}", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        assert_eq!(take_notice(&paths, &always), None);
        assert_eq!(take_notice(&paths, &always), None);
        assert_eq!(std::fs::read(&paths.cache_file).unwrap(), written);

        // Writable again: shown exactly once, and cleared.
        std::fs::remove_dir(&tmp).unwrap();
        assert_eq!(
            take_notice(&paths, &always).as_deref(),
            Some("af self: updated the default from 0.9.0 to 0.9.2; new shells run it")
        );
        assert_eq!(take_notice(&paths, &always), None);
        assert_eq!(read_cache(&paths).auto_updated, None);
        assert_eq!(read_cache(&paths).latest.as_deref(), Some("0.9.2"));
    }

    #[test]
    fn a_dispatch_gets_its_binary_only_once_the_pin_that_keeps_it_is_recorded() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.1"]);
        let lock = root.path().join("repo/.af/af.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "version = 1\n\n[af]\nversion = \"0.9.1\"\n").unwrap();

        // The state cannot be written: its path is a directory. No binary, and no pin.
        std::fs::create_dir_all(&paths.state_file).unwrap();
        assert!(matches!(
            pin_installed(&paths, &lock, "0.9.1", Some("sha256:aa")),
            Err(InstallError::Other(_))
        ));
        std::fs::remove_dir(&paths.state_file).unwrap();

        // The versions lock cannot be taken: its path is a directory. No binary, and no state.
        let versions_lock = paths.versions.join(".lock");
        std::fs::remove_file(&versions_lock).unwrap();
        std::fs::create_dir(&versions_lock).unwrap();
        assert!(matches!(
            pin_installed(&paths, &lock, "0.9.1", Some("sha256:aa")),
            Err(InstallError::Other(_))
        ));
        assert!(!paths.state_file.exists());
        std::fs::remove_dir(&versions_lock).unwrap();

        // Both writable: recorded, then returned, and a removal keeps it.
        let Ok(Some(binary)) = pin_installed(&paths, &lock, "0.9.1", Some("sha256:aa")) else {
            panic!("the installed release is pinned");
        };
        assert_eq!(binary, version_binary(&paths, "0.9.1"));
        assert_eq!(read_state(&paths).pins.len(), 1);
        assert!(remove_version(&paths, "0.9.1").is_err());
        assert!(binary.is_file());
    }

    #[test]
    fn a_pin_is_never_recorded_without_the_versions_lock() {
        let root = tempfile::tempdir().unwrap();
        let paths = private_paths(root.path());
        let lock = root.path().join("repo/.af/af.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "version = 1\n\n[af]\nversion = \"0.9.7\"\n").unwrap();
        let state = SelfState {
            last_check: Some("2026-10-19T00:00:00Z".to_string()),
            ..SelfState::default()
        };
        write_state(&paths, &state).unwrap();
        let before = std::fs::read(&paths.state_file).unwrap();

        // The versions lock cannot be taken: its path is a directory, which no one opens to write.
        let versions_lock = paths.versions.join(".lock");
        std::fs::create_dir_all(&versions_lock).unwrap();
        assert!(install_lock(&paths).is_err());
        record_seen_pin(&paths, &lock, "0.9.7");
        assert_eq!(std::fs::read(&paths.state_file).unwrap(), before);

        // With the lock, the pin is recorded beside what was there.
        std::fs::remove_dir(&versions_lock).unwrap();
        record_seen_pin(&paths, &lock, "0.9.7");
        let state = read_state(&paths);
        assert_eq!(state.last_check.as_deref(), Some("2026-10-19T00:00:00Z"));
        assert_eq!(state.pins.len(), 1);
        assert_eq!(state.pins[0].version, "0.9.7");
    }

    /// V2 of the security close-out: dispatch's `pinned` and `keep_live_pins` read a
    /// `.af/af.lock` as every authority file is read: an oversized lock is refused in one line
    /// before it is read whole, a linked lock is refused rather than followed, and neither pins.
    #[test]
    fn an_oversized_or_linked_lock_is_refused_by_dispatch_and_by_the_remembered_pins() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(repo.join(".af")).unwrap();
        let lock = repo.join(".af/af.lock");
        let pin = "version = 1\n\n[af]\nversion = \"0.9.7\"\n";
        std::fs::write(&lock, pin).unwrap();
        assert_eq!(pinned(&repo).unwrap().pin.version, "0.9.7");

        let seen = || SelfState {
            pins: vec![SeenPin {
                lock: lock.clone(),
                version: "0.9.7".to_string(),
                seen: iso_now(),
            }],
            ..SelfState::default()
        };
        let mut versions = BTreeSet::new();
        let mut state = seen();
        assert!(!keep_live_pins(&mut state, &mut versions));
        assert_eq!(versions, BTreeSet::from(["0.9.7".to_string()]));

        // Over 1 MiB: refused from its size, before it is read whole.
        std::fs::write(&lock, format!("{pin}# {}\n", "x".repeat(2 * 1024 * 1024))).unwrap();
        let Err(refused) = read_pinned(&repo) else {
            panic!("the lock is refused");
        };
        assert!(
            refused.starts_with(&lock.display().to_string()),
            "{refused}"
        );
        assert!(
            refused.contains("over the bound of 1048576 bytes"),
            "{refused}"
        );
        assert_eq!(refused.lines().count(), 1);
        assert!(pinned(&repo).is_none());
        let (mut state, mut versions) = (seen(), BTreeSet::new());
        assert!(keep_live_pins(&mut state, &mut versions));
        assert!(state.pins.is_empty() && versions.is_empty());

        // A link to a lock elsewhere: refused, never followed.
        let elsewhere = root.join("elsewhere.lock");
        std::fs::write(&elsewhere, pin).unwrap();
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &lock).unwrap();
        let Err(refused) = read_pinned(&repo) else {
            panic!("the lock is refused");
        };
        assert!(refused.contains("symbolic link"), "{refused}");
        assert_eq!(refused.lines().count(), 1);
        assert!(pinned(&repo).is_none());
        let (mut state, mut versions) = (seen(), BTreeSet::new());
        assert!(keep_live_pins(&mut state, &mut versions));
        assert!(state.pins.is_empty() && versions.is_empty());

        // No lock at all pins nothing, and is no refusal.
        std::fs::remove_file(&lock).unwrap();
        assert!(read_pinned(&repo).unwrap().is_none());
    }

    #[test]
    fn dropping_a_forgotten_pin_keeps_what_another_writer_recorded_under_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let paths = private_paths(root.path());
        let live = root.path().join("repo/.af/af.lock");
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::write(&live, "version = 1\n\n[af]\nversion = \"0.9.7\"\n").unwrap();
        let seen = |lock: &Path, version: &str| SeenPin {
            lock: lock.to_path_buf(),
            version: version.to_string(),
            seen: iso_now(),
        };
        let state = SelfState {
            pins: vec![
                seen(&root.path().join("gone/.af/af.lock"), "0.9.6"),
                seen(&live, "0.9.7"),
            ],
            ..SelfState::default()
        };
        write_state(&paths, &state).unwrap();

        // A check holds the versions lock and records itself while a sweep reads the pins.
        let guard = install_lock(&paths).unwrap();
        let reader = {
            let root = root.path().to_path_buf();
            std::thread::spawn(move || pinned_everywhere(&private_paths(&root)))
        };
        write_state(
            &paths,
            &SelfState {
                last_check: Some("2026-10-19T00:00:00Z".to_string()),
                ..state
            },
        )
        .unwrap();
        drop(guard);
        let pinned = reader.join().unwrap();

        assert!(pinned.contains("0.9.7"), "{pinned:?}");
        assert!(!pinned.contains("0.9.6"), "{pinned:?}");
        let state = read_state(&paths);
        assert_eq!(state.last_check.as_deref(), Some("2026-10-19T00:00:00Z"));
        assert_eq!(state.pins.len(), 1);
        assert_eq!(state.pins[0].version, "0.9.7");
    }

    #[test]
    fn the_notice_is_for_a_terminal_only_and_the_check_never_checks_itself() {
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert!(notice_wanted(&argv(&["af", "task", "list"]), true));
        assert!(!notice_wanted(&argv(&["af", "task", "list"]), false));
        assert!(!notice_wanted(
            &argv(&["af", "task", "list", "--json"]),
            true
        ));
        // The detached child is exempt, so it never schedules another.
        assert!(exempt_from_dispatch(&argv(&[
            "af",
            "self",
            "refresh-check"
        ])));
        assert!(update_policy(&argv(&["af", "self", "refresh-check"])).is_none());
    }

    #[test]
    fn the_install_prompt_names_the_version_the_lock_and_what_is_unusual_about_it() {
        let lock = Path::new("/work/repo/.af/af.lock");
        let older = pin_prompt("0.8.1", lock, "github:owner/repo");
        assert!(
            older.starts_with("af: /work/repo/.af/af.lock pins af 0.8.1, which is not installed; it is OLDER than the running af "),
            "{older}"
        );
        assert!(
            older.ends_with(
                "install af 0.8.1 from github:owner/repo and run this command with it? [y/N] "
            ),
            "{older}"
        );
        assert!(!older.contains("pre-release"), "{older}");
        let candidate = pin_prompt("0.8.1-rc.1", lock, "dir:/r");
        assert!(
            candidate.contains("OLDER than the running af")
                && candidate.contains("and a pre-release"),
            "{candidate}"
        );
        let newer = pin_prompt("999.0.0", lock, "dir:/r");
        assert!(
            newer.contains("pins af 999.0.0, which is not installed.\n"),
            "{newer}"
        );
        assert!(!newer.contains("OLDER"), "{newer}");
    }

    #[test]
    fn review_plan_is_recognized_wherever_its_repository_is_named() {
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert!(plan_invocation(&argv(&["af", "review", "plan"])));
        assert!(plan_invocation(&argv(&[
            "af", "--repo", "/x", "review", "plan", "--json"
        ])));
        assert!(plan_invocation(&argv(&[
            "af",
            "--repo=/x",
            "review",
            "plan"
        ])));
        assert!(!plan_invocation(&argv(&["af", "review", "run"])));
        assert!(!plan_invocation(&argv(&["af", "review"])));
        assert!(!plan_invocation(&argv(&["af", "task", "plan"])));
    }

    #[test]
    fn the_releases_api_answer_yields_tags_without_drafts_and_pre_releases_on_request() {
        let body = br#"[{"tag_name":"v0.9.0","prerelease":false,"draft":false},
            {"tag_name":"v1.0.0-rc.1","prerelease":true,"draft":false},
            {"tag_name":"v1.0.0","prerelease":false,"draft":true}]"#;
        assert_eq!(api_tags(body, false).unwrap(), vec!["v0.9.0"]);
        assert_eq!(api_tags(body, true).unwrap(), vec!["v0.9.0", "v1.0.0-rc.1"]);
        assert!(api_tags(b"{\"message\":\"Not Found\"}", false).is_err());
        for code in [401, 403, 404] {
            assert!(anonymous_refused(code));
        }
        for code in [200, 429, 500, 502] {
            assert!(!anonymous_refused(code));
        }
    }

    #[test]
    fn only_afs_own_link_is_the_default_uninstall_removes() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.0"]);
        std::fs::create_dir_all(paths.bin.parent().unwrap()).unwrap();
        assert!(!default_link_is_ours(&paths), "nothing is there");

        // A binary built by hand, and a link elsewhere: not af's.
        std::fs::write(&paths.bin, "#!/bin/sh\n").unwrap();
        assert!(!default_link_is_ours(&paths));
        std::fs::remove_file(&paths.bin).unwrap();
        let elsewhere = root.path().join("elsewhere/af");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::write(&elsewhere, "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &paths.bin).unwrap();
        assert!(!default_link_is_ours(&paths));
        // Nor one that only spells its way through the versions directory to leave it.
        std::fs::remove_file(&paths.bin).unwrap();
        std::os::unix::fs::symlink(paths.versions.join("../elsewhere/af"), &paths.bin).unwrap();
        assert!(!default_link_is_ours(&paths));

        // The link an activation makes, and one whose version has gone since.
        std::fs::remove_file(&paths.bin).unwrap();
        set_default(&paths, "0.9.0").unwrap();
        assert!(default_link_is_ours(&paths));
        std::fs::remove_file(&paths.bin).unwrap();
        std::os::unix::fs::symlink(version_binary(&paths, "0.9.9"), &paths.bin).unwrap();
        assert!(default_link_is_ours(&paths));
    }

    #[test]
    fn remove_and_prune_never_follow_a_link_in_the_versions() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.9.0", "0.9.1"]);
        set_default(&paths, "0.9.1").unwrap();
        // An installed-looking version that is a link to a directory elsewhere, the oldest, so a
        // prune keeping one reaches it first.
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        staged(&elsewhere.join("0.8.9"), "0.8.9", "cc");
        std::os::unix::fs::symlink(elsewhere.join("0.8.9"), version_dir(&paths, "0.8.9")).unwrap();
        assert!(installed(&paths, "0.8.9").is_some());
        // And a link inside a real version, to a file elsewhere.
        std::fs::write(elsewhere.join("keep"), "mine").unwrap();
        std::os::unix::fs::symlink(
            elsewhere.join("keep"),
            version_dir(&paths, "0.9.0").join("link"),
        )
        .unwrap();

        let refused = remove_version(&paths, "0.8.9");
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.contains("left in place")),
            "{refused:?}"
        );
        assert!(version_dir(&paths, "0.8.9").is_symlink());
        assert!(elsewhere.join("0.8.9/af").is_file());

        let refused = prune_versions(&paths, 1);
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.contains("left in place")),
            "{refused:?}"
        );
        assert!(elsewhere.join("0.8.9/af").is_file());

        // The real directory goes, its link with it, and what the link names stays.
        remove_version(&paths, "0.9.0").unwrap();
        assert!(!version_dir(&paths, "0.9.0").exists());
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("keep")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn newest_respects_channel() {
        let tags = vec!["v0.7.0".into(), "v0.8.0-rc.1".into(), "v0.6.0".into()];
        assert_eq!(newest(&tags, Channel::Stable).unwrap().to_string(), "0.7.0");
        assert_eq!(
            newest(&tags, Channel::Rc).unwrap().to_string(),
            "0.8.0-rc.1"
        );
    }

    /// A nightly is tagged `nightly-YYYY.MM.DD` (ADR-0265), which is no version: neither
    /// channel ever chooses one, even when it is the newest tag.
    #[test]
    fn newest_never_chooses_a_nightly_tag() {
        let tags = vec![
            "v0.13.0".into(),
            "nightly-2026.10.29".into(),
            "v0.14.0-rc.3".into(),
        ];
        assert_eq!(
            newest(&tags, Channel::Stable).unwrap().to_string(),
            "0.13.0"
        );
        assert_eq!(
            newest(&tags, Channel::Rc).unwrap().to_string(),
            "0.14.0-rc.3"
        );
        let only = vec!["nightly-2026.10.29".to_string()];
        assert_eq!(newest(&only, Channel::Stable), None);
        assert_eq!(newest(&only, Channel::Rc), None);
    }

    /// Each channel picks its own: stable the newest release, rc the newest release or
    /// pre-release, nightly the newest `nightly-YYYY.MM.DD` by date. A nightly is never stable's
    /// or rc's, and a release never the nightly channel's, whatever sorts higher.
    #[test]
    fn newest_respects_the_three_channels() {
        let tags: Vec<String> = [
            "v0.13.0",
            "v0.14.0-rc.3",
            "nightly-2026.10.29",
            "nightly-2026.09.30",
            "nightly-2026.10.03",
            "nightly-2026.13.01",
            "nightly-latest",
            "v0.15.0-nightly.20261101",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            channel_latest(&tags, Channel::Stable).as_deref(),
            Some("0.13.0")
        );
        assert_eq!(
            channel_latest(&tags, Channel::Rc).as_deref(),
            Some("0.14.0-rc.3")
        );
        assert_eq!(
            channel_latest(&tags, Channel::Nightly).as_deref(),
            Some("nightly-2026.10.29")
        );
        assert_eq!(newest(&tags, Channel::Nightly), None);
        let releases: Vec<String> = vec!["v0.13.0".into(), "v0.14.0-rc.3".into()];
        assert_eq!(channel_latest(&releases, Channel::Nightly), None);
        let nightlies: Vec<String> = vec!["nightly-2026.10.29".into()];
        assert_eq!(channel_latest(&nightlies, Channel::Stable), None);
        assert_eq!(channel_latest(&nightlies, Channel::Rc), None);
    }

    #[test]
    fn a_nightly_tag_and_its_version_name_the_same_date() {
        assert_eq!(nightly_tag_date("nightly-2026.10.29"), Some(20_261_029));
        for refused in [
            "nightly-2026.1.29",
            "nightly-2026.00.29",
            "nightly-2026.10.32",
            "nightly-2026.10",
            "v0.14.0",
            "nightly-26.10.29",
        ] {
            assert_eq!(nightly_tag_date(refused), None, "{refused}");
        }
        assert_eq!(nightly_tag(20_261_029), "nightly-2026.10.29");
        assert_eq!(
            nightly_version_date(&Version::parse("0.14.0-nightly.20261029").unwrap()),
            Some(20_261_029)
        );
        assert_eq!(
            nightly_version_date(&Version::parse("0.14.0-rc.3").unwrap()),
            None
        );
        assert_eq!(release_tag("0.14.0-nightly.20261029"), "nightly-2026.10.29");
        assert_eq!(release_tag("0.13.0"), "v0.13.0");
        assert_eq!(
            asset_name("nightly-2026.10.29"),
            format!("af-nightly-2026.10.29-{TARGET}.tar.gz")
        );
        assert_eq!(asset_name("v0.13.0"), format!("af-v0.13.0-{TARGET}.tar.gz"));
        // A nightly sorts as a pre-release of its core.
        assert!(
            Version::parse("0.14.0-nightly.20261029").unwrap() < Version::parse("0.14.0").unwrap()
        );
    }

    /// A newer nightly is told by date to an af that runs one; to an af that runs a release the
    /// channel's newest nightly is always news, and the channel switch is the command.
    #[test]
    fn a_newer_nightly_is_told_by_its_date() {
        let ran = version("0.14.0-nightly.20261029");
        assert!(nightly_newer("nightly-2026.10.30", &ran));
        assert!(!nightly_newer("nightly-2026.10.29", &ran));
        assert!(!nightly_newer("nightly-2026.10.28", &ran));
        assert!(!nightly_newer("v0.15.0", &ran));
        assert!(nightly_newer("nightly-2026.10.01", &version("0.13.0")));
        // `af self update --check` on the nightly channel: 10 for a newer date, 0 otherwise.
        assert_eq!(
            nightly_check_answer("nightly-2026.10.30", &ran),
            (
                10,
                "af nightly-2026.10.30 is available (running 0.14.0-nightly.20261029) — af self update"
                    .to_string()
            )
        );
        for same_or_older in ["nightly-2026.10.29", "nightly-2026.10.28"] {
            assert_eq!(
                nightly_check_answer(same_or_older, &ran),
                (
                    0,
                    format!(
                        "af 0.14.0-nightly.20261029 is up to date (the newest nightly is {same_or_older})"
                    )
                )
            );
        }
        let cache = CheckCache {
            latest: Some("nightly-2026.10.30".into()),
            channel: "nightly".into(),
            ..CheckCache::default()
        };
        assert_eq!(
            newer_release(&cache, &ran, Channel::Nightly),
            Some(("nightly-2026.10.30".to_string(), "af self update"))
        );
        assert_eq!(
            newer_release(&cache, &version("0.14.0-rc.3"), Channel::Nightly),
            Some(("nightly-2026.10.30".to_string(), "af self channel nightly"))
        );
        // A cache of another channel tells the nightly channel nothing, and the other way round.
        assert_eq!(newer_release(&cache, &ran, Channel::Stable), None);
        let stable = CheckCache {
            latest: Some("0.15.0".into()),
            channel: "stable".into(),
            ..CheckCache::default()
        };
        assert_eq!(newer_release(&stable, &ran, Channel::Nightly), None);
    }

    /// A nightly's installed version is what its binary reports, and only a version of the
    /// tag's date is accepted.
    #[test]
    fn a_nightly_is_installed_only_as_the_version_of_its_tags_date() {
        let answer =
            br#"{"version": "0.14.0-nightly.20261029", "commit": "0123456789ab", "target": "x"}"#;
        assert_eq!(
            nightly_identity("nightly-2026.10.29", answer),
            Ok((
                "0.14.0-nightly.20261029".to_string(),
                "0123456789ab".to_string()
            ))
        );
        for (answer, says) in [
            (
                &br#"{"version": "0.14.0-nightly.20261028", "commit": "a"}"#[..],
                "expected <core>-nightly.20261029",
            ),
            (
                &br#"{"version": "0.14.0-rc.3", "commit": "a"}"#[..],
                "expected <core>-nightly.20261029",
            ),
            (&b"af 0.14.0-nightly.20261029"[..], "did not answer"),
        ] {
            let refused = nightly_identity("nightly-2026.10.29", answer).unwrap_err();
            assert!(
                refused.contains(says) && refused.contains("it is not installed"),
                "{refused}"
            );
        }
    }

    /// An installed nightly is reused for its tag only as the version asked for: another core
    /// version of the same date is refused as a downloaded one is, before anything is fetched,
    /// and nothing is installed or activated.
    #[test]
    fn an_installed_nightly_is_reused_only_as_the_version_asked_for() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.13.0", "0.14.0-nightly.20261029"]);
        set_default(&paths, "0.13.0").unwrap();
        let tag = "nightly-2026.10.29";
        let before = installed_versions(&paths);

        let Err(InstallError::Other(refused)) =
            installed_nightly(&paths, tag, Some("0.15.0-nightly.20261029"))
        else {
            panic!("another version of the date is refused");
        };
        assert_eq!(
            refused,
            "the nightly nightly-2026.10.29 is af 0.14.0-nightly.20261029, not the af 0.15.0-nightly.20261029 asked for; nothing was installed"
        );
        assert_eq!(installed_versions(&paths), before);
        assert_eq!(default_version(&paths).as_deref(), Some("0.13.0"));

        // The version asked for, or none named: the installed copy.
        for expected in [Some("0.14.0-nightly.20261029"), None] {
            let Ok(Some((version, binary))) = installed_nightly(&paths, tag, expected) else {
                panic!("the installed nightly is reused for {expected:?}");
            };
            assert_eq!(version, "0.14.0-nightly.20261029");
            assert_eq!(binary, version_binary(&paths, "0.14.0-nightly.20261029"));
        }
        // Another date: nothing installed to reuse, so the caller fetches.
        assert!(matches!(
            installed_nightly(
                &paths,
                "nightly-2026.10.30",
                Some("0.15.0-nightly.20261030")
            ),
            Ok(None)
        ));
        // Two versions of one date: the one asked for is the one reused.
        let paths = installed_releases(
            &root.path().join("two"),
            &["0.14.0-nightly.20261029", "0.15.0-nightly.20261029"],
        );
        let Ok(Some((version, _))) =
            installed_nightly(&paths, tag, Some("0.14.0-nightly.20261029"))
        else {
            panic!("the version asked for is reused");
        };
        assert_eq!(version, "0.14.0-nightly.20261029");
    }

    /// A lock that pins a nightly pins nothing, in one line naming the lock, and a seen pin
    /// whose lock names a nightly is dropped; a release pin still pins.
    #[test]
    fn a_lock_that_pins_a_nightly_pins_nothing() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(repo.join(".af")).unwrap();
        let lock = repo.join(".af/af.lock");
        std::fs::write(
            &lock,
            "version = 1\n\n[af]\nversion = \"0.14.0-nightly.20261029\"\n",
        )
        .unwrap();
        let Err(refused) = read_pinned(&repo) else {
            panic!("a nightly pin is refused");
        };
        assert_eq!(
            refused,
            format!(
                "{} pins af 0.14.0-nightly.20261029, a nightly, and a nightly is never pinned, so it pins nothing — fix: af onboard --refresh-lock --af <version>",
                lock.display()
            )
        );
        assert!(pinned(&repo).is_none());
        let mut state = SelfState {
            pins: vec![SeenPin {
                lock: lock.clone(),
                version: "0.13.0".to_string(),
                seen: iso_now(),
            }],
            ..SelfState::default()
        };
        let mut versions = BTreeSet::new();
        assert!(keep_live_pins(&mut state, &mut versions));
        assert!(state.pins.is_empty() && versions.is_empty());

        std::fs::write(&lock, "version = 1\n\n[af]\nversion = \"0.13.0\"\n").unwrap();
        assert_eq!(pinned(&repo).unwrap().pin.version, "0.13.0");
    }

    /// A nightly's sums are the nightly key's alone and every other tag's the release key's;
    /// neither key stands in for the other.
    #[test]
    fn each_tag_is_verified_by_its_own_key() {
        assert_eq!(sums_key("nightly-2026.10.29"), SumsKey::Nightly);
        assert_eq!(sums_key("v0.13.0"), SumsKey::Release);
        assert_eq!(sums_key("v0.14.0-rc.3"), SumsKey::Release);
        assert!(NO_NIGHTLY_KEY.starts_with("this af carries no nightly key"));
    }

    #[test]
    fn sums_are_found_by_asset_name_and_parsed_per_target() {
        let sums = "abc  af-v0.8.0-x.tar.gz\ndef *af-v0.8.0-y.tar.gz\n";
        assert_eq!(find_sum(sums, "af-v0.8.0-y.tar.gz").as_deref(), Some("def"));
        assert_eq!(find_sum(sums, "nope"), None);
        let hex = "0".repeat(64);
        let sums = format!(
            "{hex}  af-v0.8.0-aarch64-apple-darwin.tar.gz\n{hex}  af-v0.8.0-x86_64-unknown-linux-musl.tar.gz\nshort  af-v0.8.0-bad.tar.gz\n{hex}  install.sh\n"
        );
        let digests = parse_sums(&sums, "0.8.0");
        assert_eq!(
            digests.keys().cloned().collect::<Vec<_>>(),
            vec!["aarch64-apple-darwin", "x86_64-unknown-linux-musl"]
        );
        assert_eq!(digests["aarch64-apple-darwin"], format!("sha256:{hex}"));
        assert!(parse_sums(&sums, "0.9.0").is_empty());
    }

    #[test]
    fn the_floor_is_the_oldest_supported_release() {
        assert!(require_self_managed("0.7.1").is_err());
        assert!(require_self_managed("0.8.0-rc.1").is_err());
        assert!(require_self_managed("0.8.0").is_ok());
        assert!(require_self_managed("0.9.0-rc.3").is_ok());
        assert!(require_self_managed("latest").is_err());
    }

    #[test]
    fn dispatch_exemptions_and_overrides() {
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert!(exempt_from_dispatch(&argv(&["af", "self", "status"])));
        assert!(!exempt_from_dispatch(&argv(&["af", "self", "optimize"])));
        assert_eq!(
            repo_from_argv(&argv(&["af", "self", "optimize", "--repo", "/optimizer"])),
            PathBuf::from("/optimizer")
        );
        assert!(exempt_from_dispatch(&argv(&[
            "af", "review", "plan", "--help"
        ])));
        assert!(exempt_from_dispatch(&argv(&[
            "af",
            "provider",
            "setup",
            "codex-main",
            "--kind",
            "codex"
        ])));
        assert!(exempt_from_dispatch(&argv(&["af", "provider", "recover"])));
        // Detection reads and writes only the machine-local registry and the machine's CLIs.
        assert!(exempt_from_dispatch(&argv(&[
            "af", "provider", "detect", "--apply"
        ])));
        // An older pinned release has no `remove`, and the registry is machine-local (ADR-0136).
        assert!(exempt_from_dispatch(&argv(&[
            "af",
            "provider",
            "remove",
            "codex-main"
        ])));
        assert!(exempt_from_dispatch(&argv(&[
            "af",
            "provider",
            "disable",
            "codex-main",
            "--for",
            "2d"
        ])));
        assert!(exempt_from_dispatch(&argv(&[
            "af",
            "provider",
            "enable",
            "codex-main"
        ])));
        assert!(!exempt_from_dispatch(&argv(&["af", "provider", "status"])));
        assert!(exempt_from_dispatch(&argv(&[
            "af", "catalog", "digest", "pkg"
        ])));
        // `doctor` reads the machine as it is: no pin dispatch, install or update check.
        assert!(exempt_from_dispatch(&argv(&["af", "doctor", "--json"])));
        // `schema` prints the running af's schemas, as `help --json` describes its commands.
        assert!(exempt_from_dispatch(&argv(&[
            "af",
            "schema",
            "show",
            "af/error@2"
        ])));
        assert!(exempt_from_dispatch(&argv(&["af", "help", "--json"])));
        assert!(exempt_from_dispatch(&argv(&[
            "af", "--repo", "/w", "doctor"
        ])));
        assert!(exempt_from_dispatch(&argv(&[
            "af", "--repo", "x", "catalog", "digest"
        ])));
        assert!(!exempt_from_dispatch(&argv(&["af", "catalog", "sync"])));
        assert!(exempt_from_dispatch(&argv(&[
            "af", "--repo", "/tmp/x", "provider", "auth", "begin"
        ])));
        assert!(exempt_from_dispatch(&argv(&[
            "af",
            "--repo=/tmp/x",
            "provider",
            "auth",
            "status"
        ])));

        // The browser: bare, or with only a repository to open.
        assert!(exempt_from_dispatch(&argv(&["af", "--repo", "/tmp/x"])));
        assert!(exempt_from_dispatch(&argv(&["af", "--repo=/tmp/x"])));
        assert!(!exempt_from_dispatch(&argv(&["af", "--repo"])));
        assert!(!exempt_from_dispatch(&argv(&[
            "af", "--repo", "/tmp/x", "task", "list"
        ])));
        assert!(!exempt_from_dispatch(&argv(&["af", "review", "plan"])));
        assert_eq!(
            repo_from_argv(&argv(&["af", "review", "plan", "--repo", "/x"])),
            PathBuf::from("/x")
        );
        assert_eq!(
            repo_from_argv(&argv(&["af", "review", "--repo=/y"])),
            PathBuf::from("/y")
        );
        assert_eq!(
            onboard_af_from_argv(&argv(&[
                "af",
                "onboard",
                "--refresh-lock",
                "--af",
                "v0.9.0"
            ])),
            Some("0.9.0".to_string())
        );
        assert_eq!(
            onboard_af_from_argv(&argv(&["af", "onboard", "--af=0.9.0"])),
            Some("0.9.0".to_string())
        );
        assert_eq!(
            onboard_af_from_argv(&argv(&["af", "review", "--af", "1"])),
            None
        );
    }

    #[test]
    fn remove_prune_and_storage_protection_refuse_any_version_when_any_blocking_store_exists() {
        let root = tempfile::tempdir().unwrap();
        let paths = installed_releases(root.path(), &["0.8.1", "0.8.2", "0.9.0"]);
        set_default(&paths, "0.9.0").unwrap();

        // Create a foreign-writer Task Store owned solely by `0.8.1`.
        let af_state = paths.state_file.parent().unwrap();
        let foreign_store = af_state.join("task/local/foreign-owner-081");
        std::fs::create_dir_all(&foreign_store).unwrap();
        {
            let conn = rusqlite::Connection::open(foreign_store.join("events.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE store_writers (
                    af_version TEXT PRIMARY KEY NOT NULL,
                    first_seen_unix_ms INTEGER NOT NULL,
                    last_seen_unix_ms INTEGER NOT NULL
                );
                CREATE TABLE events (id INTEGER PRIMARY KEY);
                INSERT INTO store_writers (af_version, first_seen_unix_ms, last_seen_unix_ms)
                VALUES ('0.8.1', 1000, 1000);
                INSERT INTO events (id) VALUES (1);",
            )
            .unwrap();
        }

        // Even targeting `0.8.2` (which is neither the default, nor pinned, nor the owner `0.8.1`),
        // `remove_version`, `prune_versions`, `protected_now`, and `installed_for_storage` MUST
        // all refuse deletion while `0.8.1`'s foreign-writer Store exists!
        let rm_err = remove_version(&paths, "0.8.2")
            .expect_err("remove_version must refuse unrelated release while blocking Store exists");
        assert!(rm_err.contains("refusing to remove af 0.8.2"), "{rm_err}");
        assert!(version_binary(&paths, "0.8.2").is_file());

        let prune_err = prune_versions(&paths, 1)
            .expect_err("prune_versions must refuse while blocking Store exists");
        assert!(
            prune_err.contains("refusing to prune installed releases"),
            "{prune_err}"
        );
        assert!(version_binary(&paths, "0.8.1").is_file());
        assert!(version_binary(&paths, "0.8.2").is_file());

        assert!(
            protected_now(&paths, "0.8.2").is_some(),
            "Storage Budget Kind::Version eviction must protect unrelated release while blocking Store exists"
        );
        let for_storage = installed_for_storage(&paths, &paths.versions, false).unwrap();
        assert!(
            for_storage
                .iter()
                .find(|v| v.directory.ends_with("0.8.2"))
                .unwrap()
                .protected
                .is_some(),
            "Storage Budget preview must also mark 0.8.2 protected"
        );

        // Once all configured Stores are idle/resolved, `remove_version`, `prune_versions`, and
        // `protected_now` all succeed cleanly.
        std::fs::remove_dir_all(&foreign_store).unwrap();
        assert_eq!(protected_now(&paths, "0.8.2"), None);
        remove_version(&paths, "0.8.2").unwrap();
        assert!(!version_dir(&paths, "0.8.2").exists());
        assert_eq!(prune_versions(&paths, 1).unwrap(), 1);
        assert!(!version_dir(&paths, "0.8.1").exists());
    }
}
