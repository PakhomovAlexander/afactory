//! Running git with nothing of the host's opinion in it.
//!
//! Capture happens before any sandbox exists, against a repository whose contents — including
//! its `.gitattributes`, its `.gitmodules`, and anything it can talk `.git/config` into — are
//! the very thing under review. So the rule is: **the only inputs are content and the command
//! line**. Configuration cannot select an executable, and it cannot change what a snapshot
//! digests to.
//!
//! That is enforced three ways, and the hostile-configuration test proves each:
//!
//! 1. The environment is cleared and rebuilt from a fixed allowlist. `GIT_EXTERNAL_DIFF`,
//!    `GIT_ATTR_NOSYSTEM`, credential helpers and proxies cannot survive that.
//! 2. Every invocation carries `-c` overrides that neutralize hooks, fsmonitor, filters,
//!    external diff, CRLF translation and the attributes file.
//! 3. The generic runner admits only plumbing that does not transform content. The one exception
//!    is [`Repo::tree_diff`]: it supplies two opaque, resolved tree ids and every option itself,
//!    so neither a caller nor repository configuration can select a worktree diff.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use af_contracts::{ChangeSetV1, PathRenameV1};
use af_process::{
    ExitPolicy, SupervisedError, SupervisedStreamError, run_supervised_captured_bounded_until,
    run_supervised_duplex, run_supervised_streaming, run_supervised_with_policy,
};
use af_store::Cas;

use crate::manifest::{Manifest, decode_path, encode_path};

/// One git process as its `af.git` span records it.
struct GitProcess {
    status: std::process::ExitStatus,
    pid: Option<u32>,
    rusage: Option<af_process::Rusage>,
    stdout_bytes: Option<usize>,
    stderr_bytes: usize,
    stderr_held: bool,
}

impl GitProcess {
    fn output(output: &af_process::SupervisedOutput) -> Self {
        Self {
            status: output.status,
            pid: output.pid,
            rusage: output.rusage,
            stdout_bytes: Some(output.stdout.len()),
            stderr_bytes: output.stderr.len(),
            stderr_held: output.stderr_held,
        }
    }
}

/// The `af.git` process span of one git invocation (telemetry design §7.1), named by its
/// subcommand (`af.git.op`). Opened only inside a recorded span, so a git process outside a run
/// (or on a thread no span was handed to) records nothing.
fn git_span(args: &[String]) -> tracing::Span {
    if !af_telemetry::process::in_run() {
        return tracing::Span::none();
    }
    af_telemetry::process_span!(
        "af.git",
        process.command = "git",
        af.git.op = args.first().map(String::as_str),
    )
}

fn rusage(rusage: af_process::Rusage) -> af_telemetry::process::ResourceUse {
    af_telemetry::process::ResourceUse {
        user_ms: rusage.user_ms,
        system_ms: rusage.system_ms,
        max_rss_bytes: rusage.max_rss_bytes,
    }
}

/// End an `af.git` span. A git process that exited is `ok` whatever its code: git answers
/// questions with its exit code (`rev-parse --verify`, `cat-file -e`), and `process.exit_code`
/// says which; only a process the supervisor had to end or could not start is an `error`.
fn record_git(span: &tracing::Span, outcome: Result<GitProcess, &SupervisedError>) {
    if span.is_disabled() {
        return;
    }
    use af_telemetry::process::{ProcessFacts, finish};
    match outcome {
        Ok(process) => finish(
            span,
            &ProcessFacts {
                pid: process.pid,
                rusage: process.rusage.map(rusage),
                stdout_bytes: process.stdout_bytes.map(|bytes| bytes as u64),
                stderr_bytes: Some(process.stderr_bytes as u64),
                stderr_held: process.stderr_held,
                ..Default::default()
            }
            .with_status(&process.status),
            None,
        ),
        Err(SupervisedError::TimedOut {
            stdout,
            stderr,
            pid,
            rusage: used,
        }) => finish(
            span,
            &ProcessFacts {
                pid: *pid,
                rusage: used.map(rusage),
                stdout_bytes: Some(stdout.len() as u64),
                stderr_bytes: Some(stderr.len() as u64),
                ..Default::default()
            },
            Some(("timed_out", "git exceeded its deadline")),
        ),
        Err(SupervisedError::Spawn(_)) => finish(
            span,
            &ProcessFacts::default(),
            Some(("unavailable", "git could not be started")),
        ),
        Err(error) => finish(
            span,
            &ProcessFacts::default(),
            Some(("failed", &error.to_string())),
        ),
    }
}

pub const DEFAULT_GIT_TIMEOUT_SECONDS: u64 = 300;
const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(DEFAULT_GIT_TIMEOUT_SECONDS);

#[derive(Debug)]
pub enum GitError {
    Spawn(std::io::Error),
    Io(std::io::Error),
    /// git exited non-zero. stderr is carried because a capture failure must be diagnosable.
    Failed {
        args: Vec<String>,
        stderr: String,
    },
    NotUtf8,
    /// A subcommand outside [`SAFE_SUBCOMMANDS`] was attempted.
    UnsafeSubcommand {
        subcommand: String,
    },
    /// Git's machine-readable tree-diff output violated the format requested by this adapter.
    MalformedTreeDiff {
        detail: String,
    },
    Cas(String),
    Supervision {
        args: Vec<String>,
        detail: String,
    },
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitError::Spawn(e) => write!(f, "git could not be started: {e}"),
            GitError::Io(e) => write!(f, "preparing isolated git execution: {e}"),
            GitError::Failed { args, stderr } => {
                write!(f, "git {} failed: {}", args.join(" "), stderr.trim())
            }
            GitError::NotUtf8 => write!(f, "git produced output that is not UTF-8"),
            GitError::UnsafeSubcommand { subcommand } => write!(
                f,
                "refusing to run `git {subcommand}` during capture: it can apply candidate-controlled filters"
            ),
            GitError::MalformedTreeDiff { detail } => {
                write!(f, "git produced a malformed tree diff: {detail}")
            }
            GitError::Cas(detail) => write!(f, "reading a synthetic tree artifact: {detail}"),
            GitError::Supervision { args, detail } => {
                write!(f, "git {} supervision failed: {detail}", args.join(" "))
            }
        }
    }
}

impl std::error::Error for GitError {}

/// The only git subcommands capture may invoke.
///
/// This is a real boundary, not documentation. `status` and `diff` compare the worktree to the
/// index, which means they *hash worktree files* — and hashing runs the `clean` filter that the
/// candidate's own `.gitattributes` selected. A single `git status` therefore executes
/// attacker-chosen code with the operator's privileges, before any sandbox exists.
///
/// There is no configuration that disables an in-tree filter driver by name (the name is
/// attacker-chosen), so the defence is to never call a command that applies one. Enforced in
/// [`Repo::run_raw`] so a future edit cannot reintroduce the hole by reaching for the obvious
/// command.
pub const SAFE_SUBCOMMANDS: &[&str] = &[
    "ls-tree",
    "cat-file",
    "ls-files",
    "rev-parse",
    "rev-list",
    "show-ref",
];

/// The kernel-owned policy whose output M2.4 records with each Change Set.
pub const RENAME_LIMIT: u32 = 1000;
pub const TREE_DIFF_POLICY_VERSION: &str =
    "review.kernel/git-tree-diff@2;binary=git-deflate-level-6;rename-limit=1000";

/// A tree object id admitted by [`Repo::resolve_tree`] or the kernel's synthetic-tree builder.
///
/// The inner value is deliberately private: callers can select a revision, but cannot smuggle a
/// flag, pathspec, or worktree operand into [`Repo::tree_diff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeId(String);

impl TreeId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Git's classification of one changed path record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeChangeKind {
    Added,
    Copied { similarity: u8 },
    Deleted,
    Modified,
    Renamed { similarity: u8 },
    TypeChanged,
    Unmerged,
    Unknown,
    BrokenPair,
}

/// One parsed `--raw -z` record. Paths remain bytes because Git permits non-UTF-8 names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChange {
    pub kind: TreeChangeKind,
    pub old_path: Option<Vec<u8>>,
    pub new_path: Option<Vec<u8>>,
}

/// The configuration-neutral result of comparing two resolved Git trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeDiff {
    pub changes: Vec<TreeChange>,
    pub git_version: String,
    pub diff_policy: String,
    pub rename_detection_truncated: bool,
    output: Vec<u8>,
    patch_start: usize,
}

impl TreeDiff {
    pub fn patch(&self) -> &[u8] {
        &self.output[self.patch_start..]
    }

    pub fn change_set(
        &self,
        base_snapshot_id: impl Into<String>,
        head_snapshot_id: impl Into<String>,
    ) -> Result<ChangeSetV1, String> {
        let mut paths = Vec::with_capacity(self.changes.len() + 1);
        let mut renames = Vec::new();
        for change in &self.changes {
            if let Some(old_path) = change.old_path.as_deref() {
                paths.push(encode_path(old_path));
            }
            if let Some(new_path) = change.new_path.as_deref()
                && change.old_path.as_deref() != Some(new_path)
            {
                paths.push(encode_path(new_path));
            }
            if let TreeChangeKind::Renamed { similarity } = &change.kind
                && let (Some(old_path), Some(new_path)) =
                    (change.old_path.as_deref(), change.new_path.as_deref())
            {
                renames.push(PathRenameV1 {
                    old_path: encode_path(old_path),
                    new_path: encode_path(new_path),
                    similarity: *similarity,
                });
            }
        }
        ChangeSetV1::new(
            base_snapshot_id,
            head_snapshot_id,
            paths,
            renames,
            self.patch(),
            &self.git_version,
            &self.diff_policy,
        )
        .map(|change_set| {
            change_set.with_rename_detection_truncated(self.rename_detection_truncated)
        })
    }
}

enum DiffHead<'a> {
    Resolved(&'a TreeId),
    Synthetic(&'a Manifest, &'a Cas),
}

/// The options every git invocation carries ahead of its subcommand: no optional lock, and the
/// `-c` overrides that neutralize hooks, fsmonitor, filters, external diff, CRLF translation
/// and the attributes file. Public so the few readers outside capture that must run git against
/// a candidate checkout (the browser, the Task file advice) carry exactly this set, not a copy.
pub const CAPTURE_OVERRIDES: &[&str] = &[
    "--no-optional-locks",
    // A hostile repository cannot run code at any point in the capture path.
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.autocrlf=false",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "core.quotePath=true",
    "-c",
    "core.bigFileThreshold=512m",
    "-c",
    "core.compression=6",
    "-c",
    "core.loosecompression=6",
    "-c",
    "diff.external=",
    "-c",
    "diff.suppressBlankEmpty=false",
    "-c",
    RENAME_LIMIT_CONFIG,
    // No transport may be attempted; a submodule URL cannot become a fetch.
    "-c",
    "protocol.allow=never",
    "-c",
    "credential.helper=",
];

/// `diff.renameLimit` at [`RENAME_LIMIT`]; a test keeps the two equal.
const RENAME_LIMIT_CONFIG: &str = "diff.renameLimit=1000";

/// A git command in `workdir` with nothing of the host's opinion in it: the environment cleared
/// and rebuilt by [`isolated_environment`], and every [`CAPTURE_OVERRIDES`] option ahead of the
/// subcommand the caller appends. `home` must hold no git configuration; an empty directory
/// this process owns, or `/dev/null`, under which no `.gitconfig` can ever exist.
pub fn isolated_command(workdir: &Path, home: &Path) -> Command {
    isolated_git_command(OsStr::new("git"), workdir, home)
}

fn isolated_git_command(program: &OsStr, workdir: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(program);
    // Nothing inherited. Not "most things filtered" — nothing.
    cmd.env_clear();
    for (key, value) in isolated_environment(home) {
        cmd.env(key, value);
    }
    cmd.current_dir(workdir);
    cmd.args(CAPTURE_OVERRIDES);
    cmd
}

/// The whole environment of an [`isolated_command`].
pub fn isolated_environment(home: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
    vec![
        ("PATH", std::env::var_os("PATH").unwrap_or_default()),
        ("HOME", home.as_os_str().to_owned()),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
        ("GIT_ATTR_NOSYSTEM", "1".into()),
        ("GIT_TERMINAL_PROMPT", "0".into()),
        ("GIT_OPTIONAL_LOCKS", "0".into()),
        // Deterministic collation and message text, so output parsing cannot drift by locale.
        ("LC_ALL", "C".into()),
        ("TZ", "UTC".into()),
    ]
}

/// A kernel-owned bare repository whose only input from the candidate is its resolved object
/// database ([`Repo::object_repository`]); removed when dropped. A git run in it gets
/// [`Self::git_dir`] as `--git-dir` and [`Self::environment`] beside its own, and runs from a
/// directory outside the checkout.
pub struct ObjectRepository {
    _administration: tempfile::TempDir,
    git_dir: PathBuf,
    object_dir: PathBuf,
}

impl ObjectRepository {
    /// The administrative directory, the value of `--git-dir`.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The object database it reads and the refusal of replacement refs.
    pub fn environment(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        vec![
            (
                "GIT_OBJECT_DIRECTORY",
                self.object_dir.clone().into_os_string(),
            ),
            ("GIT_NO_REPLACE_OBJECTS", "1".into()),
        ]
    }
}

/// A repository we may only read.
pub struct Repo {
    workdir: PathBuf,
    program: PathBuf,
    /// A private, empty HOME so a global config cannot be discovered even by accident.
    home: PathBuf,
    /// The root-commit walk is O(history) and its answer never changes for an open `Repo`,
    /// so it is paid once, not once per capture.
    repository_id: std::sync::OnceLock<String>,
    timeout: Duration,
    /// One deadline for every subprocess, when a caller has one: each gets the lesser of
    /// `timeout` and what remains of it.
    deadline: Option<Instant>,
}

/// What a failed git command left behind. Its stderr, normally; when there is none, the exit
/// status instead, so a git that was killed by a signal is diagnosable as exactly that rather
/// than as a silent failure.
fn failure_detail(output: &Output) -> String {
    failure_text(&output.stderr, output.status)
}

fn failure_text(stderr: &[u8], status: std::process::ExitStatus) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    if stderr.trim().is_empty() {
        format!("(no stderr; {status})")
    } else {
        stderr.into_owned()
    }
}

impl Repo {
    /// `home` must be a directory this process controls and git may read; it is deliberately
    /// empty, so `GIT_CONFIG_GLOBAL` has nothing to find even if a future git ignores the
    /// `/dev/null` setting below.
    pub fn open(workdir: impl AsRef<Path>, home: impl AsRef<Path>) -> Self {
        Self {
            workdir: workdir.as_ref().to_path_buf(),
            program: "git".into(),
            home: home.as_ref().to_path_buf(),
            repository_id: std::sync::OnceLock::new(),
            timeout: DEFAULT_GIT_TIMEOUT,
            deadline: None,
        }
    }

    /// Use the executable already admitted by the host.
    pub fn with_program(mut self, program: impl AsRef<Path>) -> Self {
        self.program = program.as_ref().to_path_buf();
        self
    }

    /// Override the bounded deadline applied independently to every Git subprocess.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Bound every Git subprocess by one shared `deadline` as well, so a sequence of them ends
    /// with it rather than one timeout after another.
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// The one deadline every subprocess ends by, when a caller set one.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// A private bare repository attached only to this repository's resolved object database,
    /// the administrative directory [`Self::tree_diff`] runs in: no checkout, index, local
    /// configuration, attribute file, diff driver, ref or replacement ref of the repository
    /// reaches a git run in it, so what it computes is a function of objects alone.
    pub fn object_repository(&self) -> Result<ObjectRepository, GitError> {
        let (administration, object_dir) = self.prepare_tree_diff_repository()?;
        let git_dir = administration.path().join("repo.git");
        Ok(ObjectRepository {
            _administration: administration,
            git_dir,
            object_dir,
        })
    }

    /// The timeout of the next subprocess: `timeout`, cut to what remains of the deadline.
    fn limit(&self) -> Duration {
        self.deadline.map_or(self.timeout, |deadline| {
            self.timeout
                .min(deadline.saturating_duration_since(Instant::now()))
        })
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    fn command(&self) -> Command {
        isolated_git_command(self.program.as_os_str(), &self.workdir, &self.home)
    }

    /// Capture an exact local branch into a bounded, self-contained object pack.
    /// No checkout, refs, index or source objects are modified.
    pub fn capture_branch_pack(
        self,
        git: &Path,
        branch: &str,
        limit: usize,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<(String, String, Vec<u8>), GitError> {
        self.capture_branch_objects(git, branch, limit, deadline, cancellation, false)
    }

    /// Capture the branch's selected snapshot without traversing commit history.
    pub fn capture_branch_snapshot_pack(
        self,
        git: &Path,
        branch: &str,
        limit: usize,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<(String, String, Vec<u8>), GitError> {
        self.capture_branch_objects(git, branch, limit, deadline, cancellation, true)
    }

    fn capture_branch_objects(
        mut self,
        git: &Path,
        branch: &str,
        limit: usize,
        deadline: Instant,
        cancellation: &AtomicBool,
        snapshot_only: bool,
    ) -> Result<(String, String, Vec<u8>), GitError> {
        self.program = git.to_owned();
        self.deadline = Some(deadline);
        let mut resolve = self.command();
        resolve
            .args(["show-ref", "--verify", "--hash", "--"])
            .arg(format!("refs/heads/{branch}"));
        let base = parse_object_id(
            &self.capture_pack_command(&mut resolve, None, "show-ref", limit, cancellation)?,
            "show-ref",
        )?;
        self.capture_commit_objects((&base, &base), limit, cancellation, snapshot_only)
            .map(|(tree, pack)| (base, tree, pack))
    }

    /// Capture the exact origin and trial base commits from the admitted object database.
    pub fn capture_commit_pack(
        mut self,
        git: &Path,
        origin: &str,
        base: &str,
        limit: usize,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<(String, Vec<u8>), GitError> {
        self.program = git.to_owned();
        self.deadline = Some(deadline);
        self.capture_commit_objects((origin, base), limit, cancellation, false)
    }

    /// Capture exact commit, tree and blob objects for the two selected snapshots.
    /// The receiver must independently bind the selected commits as shallow roots.
    pub fn capture_commit_snapshot_pack(
        mut self,
        git: &Path,
        origin: &str,
        base: &str,
        limit: usize,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<(String, Vec<u8>), GitError> {
        self.program = git.to_owned();
        self.deadline = Some(deadline);
        self.capture_commit_objects((origin, base), limit, cancellation, true)
    }

    /// Capture an exact branch or commit snapshot honoring the requested history mode
    /// (`"none"`, `"shallow:<N>"`, or `"full"`). Returns `(commit_sha, git_tree_sha, shallow_roots, pack)`.
    pub fn capture_repo_snapshot(
        mut self,
        git: &Path,
        selector: (Option<&str>, Option<&str>),
        history_depth: Option<usize>,
        limit: usize,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<(String, String, Vec<String>, Vec<u8>), GitError> {
        let (branch, commit_sha) = selector;
        self.program = git.to_owned();
        self.deadline = Some(deadline);
        let commit = match (branch, commit_sha) {
            (Some(b), None) => {
                let mut resolve = self.command();
                resolve
                    .args(["show-ref", "--verify", "--hash", "--"])
                    .arg(format!("refs/heads/{b}"));
                parse_object_id(
                    &self.capture_pack_command(
                        &mut resolve,
                        None,
                        "show-ref",
                        limit,
                        cancellation,
                    )?,
                    "show-ref",
                )?
            }
            (None, Some(sha)) => {
                if !matches!(sha.len(), 40 | 64)
                    || !sha
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err(GitError::MalformedTreeDiff {
                        detail: "expected a full Git commit ID".into(),
                    });
                }
                sha.to_owned()
            }
            _ => {
                return Err(GitError::MalformedTreeDiff {
                    detail: "snapshot_repo requires exactly one of branch or commit_sha".into(),
                });
            }
        };
        let objects = self.object_repository()?;
        let command = || {
            let mut command = self.command();
            command
                .current_dir(objects.git_dir())
                .arg("--git-dir")
                .arg(objects.git_dir())
                .envs(objects.environment());
            command
        };
        // Peel the commit without its parents: a shallow clone does not have them.
        let mut resolve = command();
        resolve.args([
            "rev-parse",
            &format!("{commit}^{{commit}}"),
            &format!("{commit}^{{tree}}"),
        ]);
        let output =
            self.capture_pack_command(&mut resolve, None, "rev-parse", limit, cancellation)?;
        let mut lines = output.split(|byte| *byte == b'\n');
        if parse_object_id(lines.next().unwrap_or_default(), "rev-parse")? != commit {
            return Err(GitError::MalformedTreeDiff {
                detail: "object does not identify an exact commit".into(),
            });
        }
        let tree = parse_object_id(lines.next().unwrap_or_default(), "rev-parse")?;

        let shallow_roots = match history_depth {
            Some(0) => {
                // history = "none": stop ancestry at the selected commit itself.
                vec![commit.clone()]
            }
            Some(depth) => {
                // history = "shallow:<depth>": compute the longest ancestry depth from `commit`
                // across EVERY merge/diamond path (not shortest distance) so no exposed path
                // exceeds `depth` generations. Any commit whose maximum depth reaches `depth`
                // becomes a shallow boundary, cutting off all of its parents.
                let mut max_depth: std::collections::BTreeMap<String, usize> =
                    std::collections::BTreeMap::from([(commit.clone(), 1usize)]);
                let mut parents_cache: std::collections::BTreeMap<String, Vec<String>> =
                    std::collections::BTreeMap::new();
                let mut queue = std::collections::VecDeque::from([(commit.clone(), 1usize)]);
                while let Some((c, d)) = queue.pop_front() {
                    if max_depth.get(&c).copied().unwrap_or(0) > d {
                        continue;
                    }
                    if d >= depth {
                        continue;
                    }
                    let parents = if let Some(cached) = parents_cache.get(&c) {
                        cached.clone()
                    } else {
                        let mut rev = command();
                        rev.args(["rev-list", "--parents", "-n", "1", &c]);
                        let out = self.capture_pack_command(
                            &mut rev,
                            None,
                            "rev-list",
                            limit,
                            cancellation,
                        )?;
                        let text =
                            std::str::from_utf8(&out).map_err(|_| GitError::MalformedTreeDiff {
                                detail: "non-UTF8 rev-list output".into(),
                            })?;
                        let ps: Vec<String> = text
                            .split_whitespace()
                            .skip(1)
                            .map(ToOwned::to_owned)
                            .collect();
                        parents_cache.insert(c.clone(), ps.clone());
                        ps
                    };
                    let next_d = d + 1;
                    for parent in parents {
                        let prev = max_depth.get(&parent).copied().unwrap_or(0);
                        if next_d > prev {
                            max_depth.insert(parent.clone(), next_d);
                            queue.push_back((parent, next_d));
                        }
                    }
                }
                max_depth
                    .into_iter()
                    .filter_map(|(c, d)| (d >= depth).then_some(c))
                    .collect()
            }
            None => Vec::new(),
        };

        if !shallow_roots.is_empty() {
            let mut shallow_text = String::new();
            for root in &shallow_roots {
                shallow_text.push_str(root);
                shallow_text.push('\n');
            }
            fs::write(objects.git_dir().join("shallow"), shallow_text).map_err(GitError::Io)?;
        }
        let mut pack = command();
        pack.args(["pack-objects", "--stdout", "--revs"]);
        let bytes = self.capture_pack_command(
            &mut pack,
            Some(format!("{commit}\n").into_bytes()),
            "pack-objects",
            limit,
            cancellation,
        )?;
        Ok((commit, tree, shallow_roots, bytes))
    }

    fn capture_commit_objects(
        &self,
        (origin, base): (&str, &str),
        limit: usize,
        cancellation: &AtomicBool,
        snapshot_only: bool,
    ) -> Result<(String, Vec<u8>), GitError> {
        for id in [origin, base] {
            if !matches!(id.len(), 40 | 64)
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(GitError::MalformedTreeDiff {
                    detail: "expected a full Git commit ID".into(),
                });
            }
        }
        let objects = self.object_repository()?;
        let command = || {
            let mut command = self.command();
            command
                .current_dir(objects.git_dir())
                .arg("--git-dir")
                .arg(objects.git_dir())
                .envs(objects.environment());
            command
        };
        let mut origin_tree = String::new();
        for id in [origin, base] {
            // Peel the commit without its parents: a shallow clone does not have them.
            let mut resolve = command();
            resolve.args([
                "rev-parse",
                &format!("{id}^{{commit}}"),
                &format!("{id}^{{tree}}"),
            ]);
            let output =
                self.capture_pack_command(&mut resolve, None, "rev-parse", limit, cancellation)?;
            let mut lines = output.split(|byte| *byte == b'\n');
            if parse_object_id(lines.next().unwrap_or_default(), "rev-parse")? != id {
                return Err(GitError::MalformedTreeDiff {
                    detail: "object does not identify an exact commit".into(),
                });
            }
            let tree = parse_object_id(lines.next().unwrap_or_default(), "rev-parse")?;
            if id == origin {
                origin_tree = tree;
            }
            if origin == base {
                break;
            }
        }
        let revisions = if origin == base {
            format!("{origin}\n")
        } else {
            format!("{origin}\n{base}\n")
        };
        if snapshot_only {
            // These boundaries exist only in the private Git administration.
            // Git walks the selected trees and blobs while preserving commit bytes.
            fs::write(objects.git_dir().join("shallow"), &revisions).map_err(GitError::Io)?;
        }
        let mut pack = command();
        pack.args(["pack-objects", "--stdout", "--revs"]);
        let bytes = self.capture_pack_command(
            &mut pack,
            Some(revisions.into_bytes()),
            "pack-objects",
            limit,
            cancellation,
        )?;
        Ok((origin_tree, bytes))
    }

    fn capture_pack_command(
        &self,
        command: &mut Command,
        input: Option<Vec<u8>>,
        label: &str,
        limit: usize,
        cancellation: &AtomicBool,
    ) -> Result<Vec<u8>, GitError> {
        let failure = |stderr| GitError::Failed {
            args: vec![label.to_owned()],
            stderr,
        };
        let output = run_supervised_captured_bounded_until(
            command,
            input,
            self.deadline.expect("pack capture sets a deadline"),
            ExitPolicy::KillProcessGroup,
            Some(cancellation),
            limit,
        )
        .into_result()
        .map_err(|error| self.supervision_error(vec![label.to_owned()], error))?;
        if !output.status.success() {
            return Err(failure(failure_text(&output.stderr, output.status)));
        }
        if output.truncation.stdout.is_some() {
            return Err(failure("Git capture exceeded the pack size limit".into()));
        }
        Ok(output.stdout)
    }

    /// Every inherited environment variable git is given. The list is exhaustive by
    /// construction: the environment is cleared first, so a variable absent here cannot reach
    /// git no matter what launched the kernel. The typed tree-diff path additionally supplies a
    /// kernel-resolved `GIT_OBJECT_DIRECTORY`; it is authority, not inherited environment.
    pub fn environment(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        isolated_environment(&self.home)
    }

    fn supervision_error(&self, args: Vec<String>, error: SupervisedError) -> GitError {
        match error {
            SupervisedError::Spawn(error) => GitError::Spawn(error),
            error => GitError::Supervision {
                args,
                detail: error.to_string(),
            },
        }
    }

    fn run_command(
        &self,
        command: &mut Command,
        args: Vec<String>,
        input: Option<Vec<u8>>,
    ) -> Result<Output, GitError> {
        let span = git_span(&args);
        let output = span.in_scope(|| {
            run_supervised_with_policy(command, input, self.limit(), ExitPolicy::KillProcessGroup)
        });
        record_git(&span, output.as_ref().map(GitProcess::output));
        let output = output.map_err(|error| self.supervision_error(args, error))?;
        let mut stderr = output.stderr;
        if output.stderr_held {
            stderr.extend_from_slice(b"\nstderr was still held after 5 seconds\n");
        }
        Ok(Output {
            status: output.status,
            stdout: output.stdout,
            stderr,
        })
    }

    fn run_raw<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Output, GitError> {
        let subcommand = args
            .first()
            .map(|a| a.as_ref().to_string_lossy().into_owned())
            .unwrap_or_default();
        if !SAFE_SUBCOMMANDS.contains(&subcommand.as_str()) {
            return Err(GitError::UnsafeSubcommand { subcommand });
        }
        let mut cmd = self.command();
        cmd.args(args);
        let args: Vec<String> = args
            .iter()
            .map(|arg| arg.as_ref().to_string_lossy().into_owned())
            .collect();
        let output = self.run_command(&mut cmd, args.clone(), None)?;
        if !output.status.success() {
            return Err(GitError::Failed {
                args,
                stderr: failure_detail(&output),
            });
        }
        Ok(output)
    }

    /// Run the one command that intentionally remains outside [`SAFE_SUBCOMMANDS`].
    ///
    /// This bypass is private and has exactly one call site, in [`Self::tree_diff`], where the
    /// complete argv is built from constants and opaque [`TreeId`] values. It runs in a
    /// kernel-owned bare administrative directory whose only candidate input is the resolved
    /// object database. Keeping it separate from [`Self::run_raw`] prevents admitting
    /// caller-controlled `git diff` forms globally.
    fn run_tree_diff_unchecked<S: AsRef<OsStr>>(
        &self,
        git_dir: &Path,
        object_dir: &Path,
        alternate_object_dir: Option<&Path>,
        args: &[S],
    ) -> Result<(Output, String, bool), GitError> {
        let mut version_cmd = self.command();
        version_cmd
            .current_dir(&self.home)
            .args(["version", "--build-options"]);
        let version_args = vec!["version".to_string(), "--build-options".to_string()];
        let version_output = self.run_command(&mut version_cmd, version_args.clone(), None)?;
        if !version_output.status.success() {
            return Err(GitError::Failed {
                args: version_args,
                stderr: failure_detail(&version_output),
            });
        }
        let git_version = String::from_utf8(version_output.stdout)
            .map_err(|_| GitError::NotUtf8)?
            .trim()
            .to_string();

        let mut cmd = self.command();
        cmd.current_dir(&self.home)
            .arg("--git-dir")
            .arg(git_dir)
            .env("GIT_OBJECT_DIRECTORY", object_dir)
            .env("GIT_NO_REPLACE_OBJECTS", "1");
        if let Some(alternate) = alternate_object_dir {
            let joined =
                std::env::join_paths([alternate]).map_err(|error| GitError::MalformedTreeDiff {
                    detail: format!("invalid alternate object directory: {error}"),
                })?;
            cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", joined);
        }
        cmd.args(args);
        let args: Vec<String> = args
            .iter()
            .map(|arg| arg.as_ref().to_string_lossy().into_owned())
            .collect();
        let output = self.run_command(&mut cmd, args.clone(), None)?;
        if !output.status.success() {
            return Err(GitError::Failed {
                args,
                stderr: failure_detail(&output),
            });
        }
        let rename_detection_truncated = rename_detection_was_truncated(&output.stderr);
        Ok((output, git_version, rename_detection_truncated))
    }

    fn run_isolated_with_input(
        &self,
        git_dir: &Path,
        object_dir: &Path,
        alternate_object_dir: Option<&Path>,
        args: &[&str],
        input: &[u8],
    ) -> Result<Vec<u8>, GitError> {
        let mut cmd = self.command();
        cmd.current_dir(&self.home)
            .arg("--git-dir")
            .arg(git_dir)
            .env("GIT_OBJECT_DIRECTORY", object_dir)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(args);
        if let Some(alternate) = alternate_object_dir {
            let joined =
                std::env::join_paths([alternate]).map_err(|error| GitError::MalformedTreeDiff {
                    detail: format!("invalid alternate object directory: {error}"),
                })?;
            cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", joined);
        }
        let display_args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let output = self.run_command(&mut cmd, display_args.clone(), Some(input.to_vec()))?;
        if !output.status.success() {
            return Err(GitError::Failed {
                args: display_args,
                stderr: failure_detail(&output),
            });
        }
        Ok(output.stdout)
    }

    fn prepare_tree_diff_repository(&self) -> Result<(tempfile::TempDir, PathBuf), GitError> {
        let object_dir = PathBuf::from(self.line(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ])?);
        let object_format = self.line(&["rev-parse", "--show-object-format=storage"])?;
        if !matches!(object_format.as_str(), "sha1" | "sha256") {
            return Err(GitError::MalformedTreeDiff {
                detail: format!("unsupported Git object format {object_format:?}"),
            });
        }

        let administration = tempfile::Builder::new()
            .prefix("review-kernel-tree-diff-")
            .tempdir()
            .map_err(GitError::Io)?;
        let workdir = self.workdir.canonicalize().map_err(GitError::Io)?;
        let admin_root = administration.path().canonicalize().map_err(GitError::Io)?;
        if admin_root.starts_with(workdir) {
            return Err(GitError::MalformedTreeDiff {
                detail: "temporary tree-diff administration is inside the candidate checkout"
                    .to_string(),
            });
        }
        let git_dir = administration.path().join("repo.git");
        fs::create_dir(&git_dir).map_err(GitError::Io)?;
        fs::create_dir(git_dir.join("objects")).map_err(GitError::Io)?;
        fs::create_dir(git_dir.join("refs")).map_err(GitError::Io)?;
        fs::create_dir(git_dir.join("refs/heads")).map_err(GitError::Io)?;
        fs::create_dir(git_dir.join("info")).map_err(GitError::Io)?;
        write_new(
            &git_dir.join("HEAD"),
            b"ref: refs/heads/review-kernel-unused\n",
        )?;
        let config = if object_format == "sha256" {
            "[core]\n\trepositoryformatversion = 1\n\tbare = true\n[extensions]\n\tobjectformat = sha256\n"
        } else {
            "[core]\n\trepositoryformatversion = 0\n\tbare = true\n"
        };
        write_new(&git_dir.join("config"), config.as_bytes())?;
        write_new(&git_dir.join("info/attributes"), b"")?;
        Ok((administration, object_dir))
    }

    fn prepare_synthetic_diff_repository(&self) -> Result<tempfile::TempDir, GitError> {
        let administration = tempfile::Builder::new()
            .prefix("review-kernel-synthetic-diff-")
            .tempdir()
            .map_err(GitError::Io)?;
        let workdir = self.workdir.canonicalize().map_err(GitError::Io)?;
        let admin_root = administration.path().canonicalize().map_err(GitError::Io)?;
        if admin_root.starts_with(workdir) {
            return Err(GitError::MalformedTreeDiff {
                detail: "temporary synthetic-diff administration is inside the candidate checkout"
                    .to_string(),
            });
        }
        let git_dir = administration.path().join("repo.git");
        fs::create_dir(&git_dir).map_err(GitError::Io)?;
        fs::create_dir(git_dir.join("objects")).map_err(GitError::Io)?;
        fs::create_dir(git_dir.join("refs")).map_err(GitError::Io)?;
        fs::create_dir(git_dir.join("refs/heads")).map_err(GitError::Io)?;
        fs::create_dir(git_dir.join("info")).map_err(GitError::Io)?;
        write_new(
            &git_dir.join("HEAD"),
            b"ref: refs/heads/review-kernel-unused\n",
        )?;
        write_new(
            &git_dir.join("config"),
            b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
        )?;
        write_new(&git_dir.join("info/attributes"), b"")?;
        Ok(administration)
    }

    fn write_synthetic_tree(
        &self,
        git_dir: &Path,
        object_dir: &Path,
        alternate_object_dir: Option<&Path>,
        manifest: &Manifest,
        cas: &Cas,
    ) -> Result<TreeId, GitError> {
        let mut cmd = self.command();
        cmd.current_dir(&self.home)
            .arg("--git-dir")
            .arg(git_dir)
            .env("GIT_OBJECT_DIRECTORY", object_dir)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(["fast-import", "--quiet", "--force"]);
        if let Some(alternate) = alternate_object_dir {
            let joined =
                std::env::join_paths([alternate]).map_err(|error| GitError::MalformedTreeDiff {
                    detail: format!("invalid alternate object directory: {error}"),
                })?;
            cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", joined);
        }
        let display_args = vec!["fast-import".into(), "--quiet".into(), "--force".into()];
        let span = git_span(&display_args);
        let entered = span.enter();
        let output = run_supervised_streaming(
            &mut cmd,
            self.limit(),
            ExitPolicy::KillProcessGroup,
            |input| -> Result<(), GitError> {
                let mut input = BufWriter::with_capacity(256 * 1024, input);
                input
                .write_all(
                    b"feature done\ncommit refs/heads/review-kernel-synthetic\ncommitter Review Kernel <review-kernel@invalid> 0 +0000\ndata 0\ndeleteall\n",
                )
                .map_err(GitError::Io)?;
                for entry in &manifest.entries {
                    let path = decode_path(&entry.path);
                    if path.is_empty()
                        || path.contains(&0)
                        || path.split(|byte| *byte == b'/').any(|component| {
                            component.is_empty() || component == b"." || component == b".."
                        })
                    {
                        return Err(GitError::MalformedTreeDiff {
                            detail: format!("synthetic manifest has invalid path {:?}", entry.path),
                        });
                    }
                    let mut object = cas
                        .open_for_verified_read(&entry.content)
                        .map_err(|error| GitError::Cas(error.to_string()))?;
                    let stored_len = object.len();
                    if stored_len != entry.size {
                        return Err(GitError::MalformedTreeDiff {
                            detail: format!(
                                "synthetic manifest size disagrees at {:?}",
                                entry.path
                            ),
                        });
                    }
                    writeln!(
                        input,
                        "M {} inline {}",
                        entry.kind.mode(),
                        quote_fast_import_path(&path)
                    )
                    .map_err(GitError::Io)?;
                    writeln!(input, "data {stored_len}").map_err(GitError::Io)?;
                    let copied = object
                        .copy_to_and_verify(&mut input)
                        .map_err(|error| GitError::Cas(error.to_string()))?;
                    if copied != stored_len {
                        return Err(GitError::MalformedTreeDiff {
                            detail: format!(
                                "synthetic manifest size disagrees at {:?}",
                                entry.path
                            ),
                        });
                    }
                    input.write_all(b"\n").map_err(GitError::Io)?;
                }
                input.write_all(b"done\n").map_err(GitError::Io)?;
                input.flush().map_err(GitError::Io)?;
                Ok(())
            },
        );
        let input_failed =
            SupervisedError::Stdin(std::io::Error::other("the object stream into git failed"));
        record_git(
            &span,
            match &output {
                Ok(output) => Ok(GitProcess::output(output)),
                Err(SupervisedStreamError::Process(error)) => Err(error),
                Err(SupervisedStreamError::Input(_)) => Err(&input_failed),
            },
        );
        drop(entered);
        let output = output.map_err(|error| match error {
            SupervisedStreamError::Process(error) => {
                self.supervision_error(display_args.clone(), error)
            }
            SupervisedStreamError::Input(error) => error,
        })?;
        if !output.status.success() {
            return Err(GitError::Failed {
                args: display_args,
                stderr: failure_text(&output.stderr, output.status),
            });
        }
        let output = self.run_isolated_with_input(
            git_dir,
            object_dir,
            alternate_object_dir,
            &[
                "rev-parse",
                "--verify",
                "refs/heads/review-kernel-synthetic^{tree}",
            ],
            b"",
        )?;
        Ok(TreeId(parse_object_id(&output, "synthetic rev-parse")?))
    }

    fn tree_diff_with_head(
        &self,
        base: &TreeId,
        head: DiffHead<'_>,
    ) -> Result<(TreeId, TreeDiff), GitError> {
        let (administration, candidate_objects) = self.prepare_tree_diff_repository()?;
        let git_dir = administration.path().join("repo.git");
        let local_objects = git_dir.join("objects");
        let (head, object_dir, alternate) = match head {
            DiffHead::Resolved(head) => (head.clone(), candidate_objects.as_path(), None),
            DiffHead::Synthetic(manifest, cas) => (
                self.write_synthetic_tree(
                    &git_dir,
                    &local_objects,
                    Some(&candidate_objects),
                    manifest,
                    cas,
                )?,
                local_objects.as_path(),
                Some(candidate_objects.as_path()),
            ),
        };
        let rename_limit_arg = format!("-l{RENAME_LIMIT}");
        let (output, git_version, rename_detection_truncated) = self.run_tree_diff_unchecked(
            &git_dir,
            object_dir,
            alternate,
            &[
                "diff",
                "--patch-with-raw",
                "-z",
                "--no-abbrev",
                "--full-index",
                "--binary",
                "--diff-algorithm=myers",
                "--no-indent-heuristic",
                "--find-renames=50%",
                "--unified=3",
                "--inter-hunk-context=0",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--line-prefix=",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-relative",
                "--submodule=short",
                "--ignore-submodules=none",
                &rename_limit_arg,
                "-O/dev/null",
                base.as_str(),
                head.as_str(),
                "--",
            ],
        )?;
        let mut diff = parse_tree_diff(output.stdout, git_version)?;
        diff.rename_detection_truncated = rename_detection_truncated;
        Ok((head, diff))
    }

    /// Raw stdout bytes — required for `-z` output, whose fields may not be UTF-8.
    pub fn bytes<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Vec<u8>, GitError> {
        Ok(self.run_raw(args)?.stdout)
    }

    pub fn text<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<String, GitError> {
        String::from_utf8(self.run_raw(args)?.stdout).map_err(|_| GitError::NotUtf8)
    }

    pub fn line<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<String, GitError> {
        Ok(self.text(args)?.trim().to_string())
    }

    pub fn rev_parse(&self, rev: &str) -> Result<String, GitError> {
        self.line(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ])
    }

    /// Resolve a human-facing revision selector to an opaque tree object id.
    pub fn resolve_tree(&self, rev: &str) -> Result<TreeId, GitError> {
        let commit = self.rev_parse(rev)?;
        let tree = self.line(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commit}^{{tree}}"),
        ])?;
        if !matches!(tree.len(), 40 | 64) || !tree.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(GitError::MalformedTreeDiff {
                detail: format!("resolved tree id is not a full object id: {tree:?}"),
            });
        }
        Ok(TreeId(tree))
    }

    /// Indexed gitlinks cannot be represented by the current synthetic-worktree manifest.
    pub fn indexed_gitlinks(&self) -> Result<Vec<String>, GitError> {
        let mut paths = Vec::new();
        for record in split_nul(&self.bytes(&["ls-files", "-s", "-z"])?) {
            let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
                continue;
            };
            let metadata = std::str::from_utf8(&record[..tab]).map_err(|_| GitError::NotUtf8)?;
            if metadata.split_ascii_whitespace().next() == Some("160000") {
                paths.push(encode_path(&record[tab + 1..]));
            }
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// Compare two resolved trees without exposing Git's worktree-capable diff interface.
    pub fn tree_diff(&self, base: &TreeId, head: &TreeId) -> Result<TreeDiff, GitError> {
        self.tree_diff_with_head(base, DiffHead::Resolved(head))
            .map(|(_, diff)| diff)
    }

    /// Build a content-matching tree in kernel-owned storage and compare it to a resolved Base.
    pub fn tree_diff_synthetic_head(
        &self,
        base: &TreeId,
        manifest: &Manifest,
        cas: &Cas,
    ) -> Result<(TreeId, TreeDiff), GitError> {
        self.tree_diff_with_head(base, DiffHead::Synthetic(manifest, cas))
    }

    /// Compare two immutable manifests without consulting a checkout, index, attributes, or
    /// candidate object database. Both trees are reconstructed from verified CAS bytes inside
    /// one kernel-owned bare repository, so this is the canonical M7 sandbox-diff path.
    pub fn tree_diff_manifests(
        &self,
        base: &Manifest,
        head: &Manifest,
        cas: &Cas,
    ) -> Result<TreeDiff, GitError> {
        let administration = self.prepare_synthetic_diff_repository()?;
        let git_dir = administration.path().join("repo.git");
        let object_dir = git_dir.join("objects");
        let base = self.write_synthetic_tree(&git_dir, &object_dir, None, base, cas)?;
        let head = self.write_synthetic_tree(&git_dir, &object_dir, None, head, cas)?;
        let rename_limit_arg = format!("-l{RENAME_LIMIT}");
        let (output, git_version, rename_detection_truncated) = self.run_tree_diff_unchecked(
            &git_dir,
            &object_dir,
            None,
            &[
                "diff",
                "--patch-with-raw",
                "-z",
                "--no-abbrev",
                "--full-index",
                "--binary",
                "--diff-algorithm=myers",
                "--no-indent-heuristic",
                "--find-renames=50%",
                "--unified=3",
                "--inter-hunk-context=0",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--line-prefix=",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-relative",
                "--submodule=short",
                "--ignore-submodules=none",
                &rename_limit_arg,
                "-O/dev/null",
                base.as_str(),
                head.as_str(),
                "--",
            ],
        )?;
        let mut diff = parse_tree_diff(output.stdout, git_version)?;
        diff.rename_detection_truncated = rename_detection_truncated;
        Ok(diff)
    }

    /// Derive the tree identity of a revalidated worktree without writing into the repository.
    pub fn synthetic_tree(&self, manifest: &Manifest, cas: &Cas) -> Result<TreeId, GitError> {
        let (administration, _) = self.prepare_tree_diff_repository()?;
        let git_dir = administration.path().join("repo.git");
        self.write_synthetic_tree(&git_dir, &git_dir.join("objects"), None, manifest, cas)
    }

    /// A sanitized git invocation the caller will stream, rather than capture whole.
    ///
    /// `cat-file --batch` is a conversation — oids in, objects out — so it cannot go through
    /// [`Self::run_raw`], which reads all of stdout before returning. This is the one path that
    /// does not; it is built from exactly the same cleared environment and `-c` overrides as
    /// every other call ([`Self::command`]), and the subcommand is checked against
    /// [`SAFE_SUBCOMMANDS`] here so the allowlist is not bypassed by taking this door.
    pub(crate) fn streaming<I, R, F, G>(
        &self,
        args: &[&str],
        writer: F,
        reader: G,
    ) -> Result<af_process::SupervisedDuplexOutput<I, R>, GitError>
    where
        I: Send,
        R: Send,
        F: FnOnce(&mut dyn std::io::Write) -> Result<(), I> + Send,
        G: FnOnce(&mut dyn std::io::Read) -> R + Send,
    {
        let subcommand = args.first().copied().unwrap_or_default();
        assert!(
            SAFE_SUBCOMMANDS.contains(&subcommand),
            "streaming refuses `git {subcommand}`: not in the capture allowlist"
        );
        let mut cmd = self.command();
        cmd.args(args);
        let display_args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let span = git_span(&display_args);
        let output = span.in_scope(|| {
            run_supervised_duplex(
                &mut cmd,
                self.limit(),
                ExitPolicy::KillProcessGroup,
                writer,
                reader,
            )
        });
        record_git(
            &span,
            output.as_ref().map(|output| GitProcess {
                status: output.status,
                pid: output.pid,
                rusage: output.rusage,
                // The caller streams stdout itself; the supervisor counts none of it.
                stdout_bytes: None,
                stderr_bytes: output.stderr.len(),
                stderr_held: output.stderr_held,
            }),
        );
        output.map_err(|error| self.supervision_error(display_args, error))
    }

    /// The repository's own identity, independent of clone path: its sorted root commit set.
    ///
    /// A remote URL would be wrong here — the same content served from two remotes is one
    /// repository, and a URL is also attacker-controlled configuration.
    pub fn repository_id(&self) -> Result<String, GitError> {
        if let Some(id) = self.repository_id.get() {
            return Ok(id.clone());
        }
        let roots = self.text(&["rev-list", "--max-parents=0", "HEAD"])?;
        let mut roots: Vec<&str> = roots
            .lines()
            .map(str::trim)
            .filter(|root| !root.is_empty())
            .collect();
        roots.sort_unstable();
        roots.dedup();
        if roots.is_empty() {
            return Err(GitError::Failed {
                args: vec!["rev-list".into(), "--max-parents=0".into(), "HEAD".into()],
                stderr: "git rev-list returned no repository roots".into(),
            });
        }
        let id = roots.join(",");
        Ok(self.repository_id.get_or_init(|| id).clone())
    }
}

/// Canonical diff between two CAS-backed manifests. The temporary home is empty and exists only
/// for the duration of the fixed Git invocation.
pub fn manifest_diff(base: &Manifest, head: &Manifest, cas: &Cas) -> Result<TreeDiff, GitError> {
    let environment = tempfile::Builder::new()
        .prefix("review-kernel-manifest-diff-")
        .tempdir()
        .map_err(GitError::Io)?;
    Repo::open(environment.path(), environment.path()).tree_diff_manifests(base, head, cas)
}

fn rename_detection_was_truncated(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).lines().any(|line| {
        let warning = line.trim_start();
        warning.contains("inexact rename detection was skipped")
            || warning.contains("exhaustive rename detection was skipped")
    })
}

fn quote_fast_import_path(path: &[u8]) -> String {
    let mut quoted = String::from("\"");
    for byte in path {
        match byte {
            b'"' | b'\\' => {
                quoted.push('\\');
                quoted.push(*byte as char);
            }
            b' '..=b'~' => quoted.push(*byte as char),
            _ => quoted.push_str(&format!("\\{byte:03o}")),
        }
    }
    quoted.push('"');
    quoted
}

fn parse_object_id(output: &[u8], operation: &str) -> Result<String, GitError> {
    let value = std::str::from_utf8(output)
        .map_err(|_| GitError::NotUtf8)?
        .trim();
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GitError::MalformedTreeDiff {
            detail: format!("{operation} returned an invalid object id {value:?}"),
        });
    }
    Ok(value.to_string())
}

fn parse_tree_diff(output: Vec<u8>, git_version: String) -> Result<TreeDiff, GitError> {
    let mut rest = output.as_slice();
    let mut changes = Vec::new();

    while rest.first() == Some(&b':') {
        let (header, after_header) = take_nul(rest, "raw header")?;
        rest = after_header;
        let header = std::str::from_utf8(header).map_err(|_| GitError::MalformedTreeDiff {
            detail: "raw header was not ASCII".to_string(),
        })?;
        let fields: Vec<&str> = header.split_ascii_whitespace().collect();
        if fields.len() != 5
            || !fields[0].starts_with(':')
            || fields[0].len() != 7
            || fields[1].len() != 6
            || !fields[0][1..]
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'7'))
            || !fields[1].bytes().all(|byte| matches!(byte, b'0'..=b'7'))
            || !is_full_object_id(fields[2])
            || !is_full_object_id(fields[3])
        {
            return Err(GitError::MalformedTreeDiff {
                detail: format!("unexpected raw header {header:?}"),
            });
        }

        let status = fields[4];
        let code =
            status
                .as_bytes()
                .first()
                .copied()
                .ok_or_else(|| GitError::MalformedTreeDiff {
                    detail: "raw status was empty".to_string(),
                })?;
        let kind = match code {
            b'A' => TreeChangeKind::Added,
            b'C' => TreeChangeKind::Copied {
                similarity: parse_similarity(status)?,
            },
            b'D' => TreeChangeKind::Deleted,
            b'M' => TreeChangeKind::Modified,
            b'R' => TreeChangeKind::Renamed {
                similarity: parse_similarity(status)?,
            },
            b'T' => TreeChangeKind::TypeChanged,
            b'U' => TreeChangeKind::Unmerged,
            b'X' => TreeChangeKind::Unknown,
            b'B' => TreeChangeKind::BrokenPair,
            _ => {
                return Err(GitError::MalformedTreeDiff {
                    detail: format!("unknown raw status {status:?}"),
                });
            }
        };
        if !matches!(code, b'C' | b'R') && status.len() != 1 {
            return Err(GitError::MalformedTreeDiff {
                detail: format!("unexpected score on raw status {status:?}"),
            });
        }

        let (first_path, after_first) = take_nul(rest, "first path")?;
        if first_path.is_empty() {
            return Err(GitError::MalformedTreeDiff {
                detail: "raw path was empty".to_string(),
            });
        }
        rest = after_first;
        let (old_path, new_path) = match kind {
            TreeChangeKind::Added => (None, Some(first_path.to_vec())),
            TreeChangeKind::Deleted => (Some(first_path.to_vec()), None),
            TreeChangeKind::Copied { .. } | TreeChangeKind::Renamed { .. } => {
                let (second_path, after_second) = take_nul(rest, "second path")?;
                if second_path.is_empty() {
                    return Err(GitError::MalformedTreeDiff {
                        detail: "second raw path was empty".to_string(),
                    });
                }
                rest = after_second;
                (Some(first_path.to_vec()), Some(second_path.to_vec()))
            }
            _ => (Some(first_path.to_vec()), Some(first_path.to_vec())),
        };
        changes.push(TreeChange {
            kind,
            old_path,
            new_path,
        });
    }

    let mut patch_start = output.len() - rest.len();
    if changes.is_empty() {
        if !rest.is_empty() {
            return Err(GitError::MalformedTreeDiff {
                detail: "patch section appeared without raw changes".to_string(),
            });
        }
    } else {
        let Some((&separator, patch)) = rest.split_first() else {
            return Err(GitError::MalformedTreeDiff {
                detail: "raw changes had no patch section".to_string(),
            });
        };
        if separator != 0 || !patch.starts_with(b"diff --git ") {
            return Err(GitError::MalformedTreeDiff {
                detail: "patch section did not follow the NUL separator with a git diff header"
                    .to_string(),
            });
        }
        let actual_headers: Vec<&[u8]> = patch
            .split(|byte| *byte == b'\n')
            .filter(|line| line.starts_with(b"diff --git "))
            .collect();
        let expected_headers = expected_patch_headers(&changes);
        if actual_headers.len() != expected_headers.len()
            || actual_headers
                .iter()
                .zip(&expected_headers)
                .any(|(actual, expected)| *actual != expected.as_slice())
        {
            return Err(GitError::MalformedTreeDiff {
                detail: format!(
                    "raw changes disagree with patch headers ({} expected, {} present)",
                    expected_headers.len(),
                    actual_headers.len()
                ),
            });
        }
        patch_start += 1;
    }

    Ok(TreeDiff {
        changes,
        git_version,
        diff_policy: TREE_DIFF_POLICY_VERSION.to_string(),
        rename_detection_truncated: false,
        output,
        patch_start,
    })
}

fn take_nul<'a>(bytes: &'a [u8], field: &str) -> Result<(&'a [u8], &'a [u8]), GitError> {
    let end =
        bytes
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| GitError::MalformedTreeDiff {
                detail: format!("unterminated {field}"),
            })?;
    Ok((&bytes[..end], &bytes[end + 1..]))
}

fn parse_similarity(status: &str) -> Result<u8, GitError> {
    let score = status[1..]
        .parse::<u8>()
        .map_err(|_| GitError::MalformedTreeDiff {
            detail: format!("invalid similarity score in {status:?}"),
        })?;
    if score > 100 {
        return Err(GitError::MalformedTreeDiff {
            detail: format!("similarity score exceeds 100 in {status:?}"),
        });
    }
    Ok(score)
}

fn is_full_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn expected_patch_headers(changes: &[TreeChange]) -> Vec<Vec<u8>> {
    let mut headers = Vec::new();
    for change in changes {
        let old_path = change
            .old_path
            .as_deref()
            .or(change.new_path.as_deref())
            .expect("validated raw change has a path");
        let new_path = change
            .new_path
            .as_deref()
            .or(change.old_path.as_deref())
            .expect("validated raw change has a path");
        let mut header = b"diff --git ".to_vec();
        header.extend_from_slice(&quote_patch_path(b"a/", old_path));
        header.push(b' ');
        header.extend_from_slice(&quote_patch_path(b"b/", new_path));
        let copies = if matches!(change.kind, TreeChangeKind::TypeChanged) {
            2
        } else {
            1
        };
        for _ in 0..copies {
            headers.push(header.clone());
        }
    }
    headers
}

fn quote_patch_path(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let bytes: Vec<u8> = prefix.iter().chain(path).copied().collect();
    let quoted = bytes
        .iter()
        .any(|byte| !matches!(byte, b' '..=b'~') || matches!(byte, b'"' | b'\\'));
    if !quoted {
        return bytes;
    }
    let mut output = Vec::with_capacity(bytes.len() + 2);
    output.push(b'"');
    for byte in bytes {
        match byte {
            7 => output.extend_from_slice(b"\\a"),
            8 => output.extend_from_slice(b"\\b"),
            b'\t' => output.extend_from_slice(b"\\t"),
            b'\n' => output.extend_from_slice(b"\\n"),
            11 => output.extend_from_slice(b"\\v"),
            12 => output.extend_from_slice(b"\\f"),
            b'\r' => output.extend_from_slice(b"\\r"),
            b'"' => output.extend_from_slice(b"\\\""),
            b'\\' => output.extend_from_slice(b"\\\\"),
            b' '..=b'~' => output.push(byte),
            _ => output.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    output.push(b'"');
    output
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), GitError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(GitError::Io)?;
    file.write_all(bytes).map_err(GitError::Io)
}

/// Split `-z` output into records without allocating a String — paths need not be UTF-8.
pub fn split_nul(bytes: &[u8]) -> Vec<&[u8]> {
    bytes
        .split(|b| *b == 0)
        .filter(|record| !record.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Repo, parse_tree_diff, rename_detection_was_truncated};
    use std::time::{Duration, Instant};

    #[test]
    fn one_deadline_cuts_every_subprocess_timeout_to_what_remains() {
        let repo = Repo::open("/nonexistent", "/nonexistent").with_timeout(Duration::from_secs(60));
        assert_eq!(
            repo.limit(),
            Duration::from_secs(60),
            "no deadline, the timeout"
        );
        let soon = repo.with_deadline(Instant::now() + Duration::from_secs(5));
        assert!(soon.limit() <= Duration::from_secs(5));
        let passed = soon.with_deadline(Instant::now() - Duration::from_millis(1));
        assert_eq!(passed.limit(), Duration::ZERO);
    }

    const OID: &str = "0123456789012345678901234567890123456789";

    fn raw(status: &str, paths: &[&str]) -> Vec<u8> {
        let mut bytes = format!(":100644 100644 {OID} {OID} {status}").into_bytes();
        bytes.push(0);
        for path in paths {
            bytes.extend_from_slice(path.as_bytes());
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn malformed_combined_output_fails_closed() {
        let mut raw_only = raw("M", &["file"]);
        let mut malformed_mode = format!(":10064x 100644 {OID} {OID} M\0file\0").into_bytes();
        malformed_mode.extend_from_slice(b"\0diff --git a/file b/file\n");
        let cases = [
            b"diff --git a/file b/file\n".to_vec(),
            raw_only.clone(),
            malformed_mode,
            raw("M", &[""]),
            raw("R100", &["old"]),
            b"unexpected\0bytes".to_vec(),
            {
                let mut mismatch = raw("M", &["safe"]);
                mismatch.extend_from_slice(b"\0diff --git a/hidden b/hidden\n");
                mismatch
            },
        ];
        for bytes in cases {
            assert!(
                parse_tree_diff(bytes, "git version test".to_string()).is_err(),
                "malformed output was admitted"
            );
        }
        raw_only.push(0);
        raw_only.extend_from_slice(b"diff --git a/file b/file\n");
        let parsed = parse_tree_diff(raw_only, "git version test".to_string()).unwrap();
        assert_eq!(parsed.diff_policy, super::TREE_DIFF_POLICY_VERSION);
    }

    #[test]
    fn rename_limit_warnings_are_detected_even_when_git_exits_zero() {
        assert_eq!(
            super::RENAME_LIMIT_CONFIG,
            format!("diff.renameLimit={}", super::RENAME_LIMIT)
        );
        assert!(
            super::TREE_DIFF_POLICY_VERSION
                .contains(&format!("rename-limit={}", super::RENAME_LIMIT)),
            "the durable diff-policy identity must record the executable rename limit"
        );
        assert!(rename_detection_was_truncated(
            b"warning: exhaustive rename detection was skipped due to too many files.\n"
        ));
        assert!(rename_detection_was_truncated(
            b"warning: inexact rename detection was skipped due to too many files.\n"
        ));
        assert!(!rename_detection_was_truncated(
            b"warning: an unfamiliar future diff warning\n"
        ));
        assert!(!rename_detection_was_truncated(b""));
    }
}
