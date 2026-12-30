use af_extension::{
    Error, Invocation, Operation, OverlayInvocation, OverlayOutput, UnixMount,
    artifact_digest as digest,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;
use tempfile::TempDir;

#[path = "overlay/benchmark.rs"]
mod benchmark;
pub use benchmark::{BenchmarkBaseline, BenchmarkInput, BenchmarkTree};

const EXEC: &str = "@std/exec.run@1";
const APPLY: &str = "@af/git.apply_patch@1";
const SEAL: &str = "@af/git.seal_snapshot@1";
pub const MAX_PACK: usize = 64 * 1024 * 1024;
pub const MAX_DIFF: usize = 4 * 1024 * 1024;
const MAX_RETAINED: usize = 64 * 1024 * 1024;
const MAX_TREES: usize = 256;

pub(crate) fn is_local_operation(name: &str) -> bool {
    matches!(name, EXEC | APPLY | SEAL)
}

/// The host pins the base commit and its Git pack, plus exact
/// repository-relative paths the caller is authorized to change.
pub struct OverlayScope {
    pub base_tree_ref: String,
    pub base_sha: String,
    pub changed_paths: BTreeSet<String>,
}

/// One host-declared check. Requests select a profile by name only.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckProfile {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub vendor_cargo_home: Option<PathBuf>,
}

/// An admitted descriptor table and its bounded, invocation-independent artifacts.
/// The host owns the executable, scratch directory and all profile declarations.
pub struct Overlay {
    scope: OverlayScope,
    shallow_base: bool,
    git: PathBuf,
    scratch: PathBuf,
    profiles: BTreeMap<String, CheckProfile>,
    operations: BTreeMap<String, Operation>,
    artifacts: Mutex<BTreeMap<String, Arc<Candidate>>>,
    #[cfg(test)]
    fixture_execute: Option<fn(OverlayInvocation<'_>) -> Result<OverlayOutput, Error>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecArgs {
    tree_ref: String,
    profile: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchArgs {
    base_tree_ref: String,
    base_sha: String,
    patch_ref: String,
}

fn default_history_mode() -> String {
    "full".to_owned()
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OverlayTree {
    pub schema: String,
    pub base_tree_ref: String,
    pub base_sha: String,
    pub commit_sha: String,
    pub git_tree_sha: String,
    pub diff_ref: String,
    pub changed_paths: Vec<String>,
    #[serde(default = "default_history_mode")]
    pub history_mode: String,
    #[serde(default)]
    pub shallow_roots: Vec<String>,
    #[serde(default)]
    pub repo_slug: Option<String>,
    #[serde(default)]
    pub origin_issuer: Option<String>,
}

struct Candidate {
    tree: OverlayTree,
    tree_bytes: Vec<u8>,
    diff: Vec<u8>,
}

#[derive(Serialize)]
pub struct CheckResult {
    pub passed: bool,
    pub exit_code: i32,
    pub stdout_digest: String,
    pub complete: bool,
}

impl Overlay {
    pub fn new(
        scope: OverlayScope,
        git: PathBuf,
        scratch: PathBuf,
        profiles: BTreeMap<String, CheckProfile>,
        operations: impl IntoIterator<Item = Operation>,
    ) -> Result<Self, Error> {
        use af_extension::protocol::EffectClass::{CasMutation, SandboxExec};
        if !is_digest(&scope.base_tree_ref)
            || !is_oid(&scope.base_sha)
            || !scope.changed_paths.iter().all(|path| valid_path(path))
            || !git.is_absolute()
            || !scratch.is_absolute()
            || profiles.iter().any(|(name, profile)| {
                name.is_empty()
                    || !profile.program.is_absolute()
                    || profile
                        .vendor_cargo_home
                        .as_ref()
                        .is_some_and(|path| !path.is_absolute())
            })
        {
            return Err(Error::InvalidDeclaration);
        }
        let mut admitted = BTreeMap::new();
        for operation in operations {
            let descriptor = operation.descriptor();
            match (descriptor.name.as_str(), descriptor.effect_class) {
                (EXEC, SandboxExec) | (APPLY | SEAL, CasMutation) => {}
                _ => return Err(Error::InvalidDeclaration),
            }
            if admitted
                .insert(descriptor.name.clone(), operation)
                .is_some()
            {
                return Err(Error::InvalidDeclaration);
            }
        }
        let scratch = scratch
            .canonicalize()
            .map_err(|_| Error::InvalidDeclaration)?;
        if !scratch.is_dir() {
            return Err(Error::InvalidDeclaration);
        }
        Ok(Self {
            scope,
            shallow_base: false,
            git,
            scratch,
            profiles,
            operations: admitted,
            artifacts: Mutex::default(),
            #[cfg(test)]
            fixture_execute: None,
        })
    }

    /// Admit a snapshot pack whose only history boundary is the pinned base commit.
    pub fn with_shallow_base(mut self) -> Self {
        self.shallow_base = true;
        self
    }

    /// Read the exact canonical bytes named by an emitted patch, diff or tree reference.
    pub fn artifact(&self, reference: &str) -> Option<Vec<u8>> {
        let artifacts = self.artifacts.lock().ok()?;
        if let Some(candidate) = artifacts.get(reference) {
            return Some(candidate.tree_bytes.clone());
        }
        artifacts
            .values()
            .find(|candidate| candidate.tree.diff_ref == reference)
            .map(|candidate| candidate.diff.clone())
    }

    /// Capture the base (no parent or patch), or seal an incremental patch on a verified tree.
    pub fn snapshot(
        &self,
        pack: Vec<u8>,
        parent: Option<(&OverlayTree, &[u8])>,
        patch: Option<&[u8]>,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<(OverlayTree, Vec<u8>), Error> {
        self.snapshot_diagnosed(pack, parent, patch, deadline, cancellation)
            .map_err(|failure| failure.error)
    }

    /// Capture or seal an incremental patch, returning bounded `git apply` stderr diagnostics
    /// when a model-authored patch cannot be placed on the source tree.
    pub fn snapshot_diagnosed(
        &self,
        pack: Vec<u8>,
        parent: Option<(&OverlayTree, &[u8])>,
        patch: Option<&[u8]>,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<(OverlayTree, Vec<u8>), PatchApplyError> {
        let run = Run {
            overlay: self,
            deadline,
            cancellation,
        };
        let repository = run.unpack(pack)?;
        if let Some((tree, diff)) = parent {
            repository.restore(tree, diff)?;
        }
        if let Some(patch) = patch {
            repository.apply_diagnosed(patch)?;
        }
        let candidate = repository.seal(parent.is_none() && patch.is_none())?;
        Ok((candidate.tree, candidate.diff))
    }

    /// Reconstruct the exact sealed Git objects in a disposable repository.
    pub fn snapshot_repository(
        &self,
        pack: Vec<u8>,
        tree: &OverlayTree,
        diff: &[u8],
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<TempDir, Error> {
        let run = Run {
            overlay: self,
            deadline,
            cancellation,
        };
        let repository = run.unpack(pack)?;
        repository.restore(tree, diff)?;
        let candidate = repository.seal(false)?;
        if candidate.tree.schema != tree.schema
            || candidate.tree.base_tree_ref != tree.base_tree_ref
            || candidate.tree.base_sha != tree.base_sha
            || candidate.tree.commit_sha != tree.commit_sha
            || candidate.tree.git_tree_sha != tree.git_tree_sha
            || candidate.tree.diff_ref != tree.diff_ref
            || candidate.tree.changed_paths != tree.changed_paths
            || candidate.diff != diff
        {
            return Err(Error::InvalidResult);
        }
        Ok(repository.directory)
    }

    /// Run a fixed host profile against bytes reconstructed and verified from the sealed tree.
    pub fn check_snapshot(
        &self,
        pack: Vec<u8>,
        tree: &OverlayTree,
        diff: &[u8],
        profile: &CheckProfile,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<CheckResult, Error> {
        let run = Run {
            overlay: self,
            deadline,
            cancellation,
        };
        let repository = run.unpack(pack)?;
        repository.restore(tree, diff)?;
        repository.check(profile)
    }

    /// Read the admitted paths from the verified snapshot's index without materializing links.
    pub fn source_text(
        &self,
        pack: Vec<u8>,
        tree: &OverlayTree,
        diff: &[u8],
        mut remaining: usize,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<BTreeMap<String, String>, Error> {
        let run = Run {
            overlay: self,
            deadline,
            cancellation,
        };
        let repository = run.unpack(pack)?;
        repository.restore(tree, diff)?;
        let index = repository.git(&["ls-files", "--stage", "-z"], None)?;
        let mut files = BTreeMap::new();
        for entry in nul_fields(&index)? {
            let (_, path) = std::str::from_utf8(entry)
                .ok()
                .and_then(|entry| entry.split_once('\t'))
                .ok_or(Error::MountUnavailable)?;
            if self.scope.changed_paths.contains(path) {
                let bytes = repository.git(&["cat-file", "blob", &format!(":0:{path}")], None)?;
                remaining = remaining
                    .checked_sub(path.len() + bytes.len())
                    .ok_or(Error::MountUnavailable)?;
                let text = String::from_utf8(bytes).map_err(|_| Error::MountUnavailable)?;
                files.insert(path.to_owned(), text);
            }
        }
        Ok(files)
    }

    pub(crate) fn invoke(
        &self,
        request: Invocation<'_>,
        mounts: Vec<UnixMount>,
    ) -> Result<Value, Error> {
        let operation = self
            .operations
            .get(request.operation)
            .ok_or(Error::OperationUnavailable)?;
        if request.permit.is_some() || request.resource != Some(self.scope.base_tree_ref.as_str()) {
            return Err(Error::PermitDenied);
        }
        operation.validate_arguments(&request.arguments)?;
        if !request.mounts.is_empty() {
            return Err(Error::MountUnavailable);
        }
        let run = Run {
            overlay: self,
            deadline: Instant::now()
                .checked_add(request.timeout)
                .ok_or(Error::InvalidDeclaration)?,
            cancellation: request.cancellation,
        };
        run.active()?;
        match request.operation {
            EXEC => {
                let args: ExecArgs = arguments(request.arguments)?;
                let profile = self
                    .profiles
                    .get(&args.profile)
                    .ok_or(Error::PermitDenied)?;
                let tree = self.resolve_tree(&args.tree_ref)?;
                let repository = run.repository(&mounts)?;
                if let Some(tree) = &tree {
                    repository.restore(&tree.tree, &tree.diff)?;
                }
                let check = repository.check(profile)?;
                let value = json!({"passed": check.passed, "exit_code": check.exit_code});
                operation.validate_result(&value)?;
                run.active()?;
                Ok(value)
            }
            APPLY | SEAL => {
                let args: PatchArgs = arguments(request.arguments)?;
                if args.base_sha != self.scope.base_sha
                    || (request.operation == SEAL && args.base_tree_ref != self.scope.base_tree_ref)
                {
                    return Err(Error::PermitDenied);
                }
                let prior = self.resolve_tree(&args.base_tree_ref)?;
                let (patch, base_mounts) = if request.operation == APPLY {
                    let mut base_mounts = mounts;
                    let index = base_mounts
                        .iter()
                        .position(|mount| mount.name() == "patch")
                        .ok_or(Error::MountUnavailable)?;
                    let patch = base_mounts.remove(index).read_artifact(
                        "patch",
                        &args.patch_ref,
                        MAX_DIFF,
                        || run.active(),
                    )?;
                    (patch, base_mounts)
                } else {
                    let patch = self
                        .artifacts
                        .lock()
                        .map_err(|_| Error::AgentFailed)?
                        .values()
                        .find(|candidate| candidate.tree.diff_ref == args.patch_ref)
                        .ok_or(Error::MountUnavailable)?
                        .diff
                        .clone();
                    (patch, mounts)
                };
                let repository = run.repository(&base_mounts)?;
                if let Some(prior) = prior {
                    repository.restore(&prior.tree, &prior.diff)?;
                }
                repository.apply(&patch)?;
                let candidate = repository.seal(false)?;
                let tree_ref = digest(&candidate.tree_bytes);
                let patch_ref = &candidate.tree.diff_ref;
                let value = if request.operation == APPLY {
                    json!({"patch_ref": patch_ref, "tree_ref": tree_ref})
                } else {
                    json!({
                        "base_sha": candidate.tree.base_sha,
                        "commit_sha": candidate.tree.commit_sha,
                        "changed_paths": candidate.tree.changed_paths,
                        "diff_ref": patch_ref,
                        "diff_digest": patch_ref,
                        "tree_ref": tree_ref,
                    })
                };
                operation.validate_result(&value)?;
                self.retain(&run, tree_ref, candidate)?;
                Ok(value)
            }
            _ => Err(Error::OperationUnavailable),
        }
    }

    fn resolve_tree(&self, reference: &str) -> Result<Option<Arc<Candidate>>, Error> {
        if reference == self.scope.base_tree_ref {
            return Ok(None);
        }
        self.artifacts
            .lock()
            .map_err(|_| Error::AgentFailed)?
            .get(reference)
            .cloned()
            .map(Some)
            .ok_or(Error::MountUnavailable)
    }

    fn retain(&self, run: &Run<'_>, reference: String, candidate: Candidate) -> Result<(), Error> {
        let mut artifacts = self.artifacts.lock().map_err(|_| Error::AgentFailed)?;
        run.active()?;
        if !artifacts.contains_key(&reference) {
            let retained: usize = artifacts
                .values()
                .map(|item| item.diff.len() + item.tree_bytes.len())
                .sum();
            if artifacts.len() >= MAX_TREES
                || retained + candidate.diff.len() + candidate.tree_bytes.len() > MAX_RETAINED
            {
                return Err(Error::InvalidResult);
            }
            artifacts.insert(reference, Arc::new(candidate));
        }
        Ok(())
    }
}

struct Run<'a> {
    overlay: &'a Overlay,
    deadline: Instant,
    cancellation: &'a AtomicBool,
}

impl Run<'_> {
    fn active(&self) -> Result<(), Error> {
        if self.cancellation.load(Ordering::Acquire) {
            Err(Error::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(Error::TimedOut)
        } else {
            Ok(())
        }
    }

    fn repository(&self, mounts: &[UnixMount]) -> Result<Repository<'_>, Error> {
        let [base] = mounts else {
            return Err(Error::MountUnavailable);
        };
        let pack = base.read_artifact(
            "base_tree",
            &self.overlay.scope.base_tree_ref,
            MAX_PACK,
            || self.active(),
        )?;
        self.unpack(pack)
    }

    fn unpack(&self, pack: Vec<u8>) -> Result<Repository<'_>, Error> {
        self.unpack_selected(pack, None)
    }

    fn unpack_selected(
        &self,
        pack: Vec<u8>,
        trial_base: Option<&str>,
    ) -> Result<Repository<'_>, Error> {
        if pack.len() > MAX_PACK || digest(&pack) != self.overlay.scope.base_tree_ref {
            return Err(Error::MountUnavailable);
        }
        self.active()?;
        let directory = TempDir::with_prefix_in("afl-overlay-", &self.overlay.scratch)
            .map_err(|_| Error::AgentFailed)?;
        let repository = Repository {
            run: self,
            directory,
        };
        let init = repository.git_output(
            &["init", "--quiet", "--template=", "--object-format=sha1"],
            None,
        )?;
        if !init.status.success() {
            return Err(Error::ConfinementUnavailable);
        }
        let base = &self.overlay.scope.base_sha;
        let trial_base = trial_base.filter(|selected| *selected != base);
        if self.overlay.shallow_base {
            // Boundary IDs come from the host's bindings. Git must still check
            // every selected commit's tree and all reachable trees and blobs.
            let mut shallow = format!("{base}\n");
            if let Some(selected) = trial_base {
                if !is_oid(selected) {
                    return Err(Error::InvalidArguments);
                }
                shallow.push_str(selected);
                shallow.push('\n');
            }
            std::fs::write(repository.directory.path().join(".git/shallow"), shallow)
                .map_err(|_| Error::AgentFailed)?;
        }
        repository.git(&["index-pack", "--stdin", "--strict"], Some(pack))?;
        repository.verify_commit(base)?;
        if let Some(selected) = trial_base {
            repository.verify_commit(selected)?;
        }
        repository.git(&["read-tree", base], None)?;
        Ok(repository)
    }
}

struct Repository<'a> {
    run: &'a Run<'a>,
    directory: TempDir,
}

impl Repository<'_> {
    fn verify_commit(&self, commit: &str) -> Result<(), Error> {
        let resolved = self
            .git(
                &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
                None,
            )
            .map_err(|error| {
                if error == Error::AgentFailed {
                    Error::PermitDenied
                } else {
                    error
                }
            })?;
        if oid(&resolved)? != commit {
            return Err(Error::PermitDenied);
        }
        Ok(())
    }

    fn restore(&self, tree: &OverlayTree, diff: &[u8]) -> Result<(), Error> {
        let scope = &self.run.overlay.scope;
        if tree.schema != "afl/repo-tree@2"
            || tree.base_tree_ref != scope.base_tree_ref
            || tree.base_sha != scope.base_sha
            || tree.diff_ref != digest(diff)
        {
            return Err(Error::MountUnavailable);
        }
        if !diff.is_empty() {
            self.apply_strict(diff)?;
        }
        if self.write_tree()? != tree.git_tree_sha {
            return Err(Error::InvalidResult);
        }
        Ok(())
    }

    fn git_output(&self, args: &[&str], input: Option<Vec<u8>>) -> Result<OverlayOutput, Error> {
        let mut arguments = vec![
            "-c",
            "core.protectHFS=true",
            "-c",
            "core.protectNTFS=true",
            "-c",
            "core.hooksPath=/dev/null",
        ];
        arguments.extend_from_slice(args);
        self.execute(OverlayInvocation {
            program: &self.run.overlay.git,
            tree: self.directory.path(),
            vendor: None,
            git_entropy: true,
            arguments: &arguments,
            environment: &[
                ("LC_ALL", "C"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_ATTR_NOSYSTEM", "1"),
                ("GIT_AUTHOR_NAME", "AFL"),
                ("GIT_AUTHOR_EMAIL", "afl@example.invalid"),
                ("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z"),
                ("GIT_COMMITTER_NAME", "AFL"),
                ("GIT_COMMITTER_EMAIL", "afl@example.invalid"),
                ("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z"),
            ],
            input,
            deadline: self.run.deadline,
            cancellation: self.run.cancellation,
            output_limit: MAX_DIFF,
        })
    }

    fn execute(&self, invocation: OverlayInvocation<'_>) -> Result<OverlayOutput, Error> {
        self.run.active()?;
        #[cfg(test)]
        let output = match self.run.overlay.fixture_execute {
            Some(execute) => execute(invocation),
            None => invocation.run(),
        }?;
        #[cfg(not(test))]
        let output = invocation.run()?;
        self.run.active()?;
        Ok(output)
    }

    fn git(&self, args: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>, Error> {
        let output = self.git_output(args, input)?;
        if !output.status.success() {
            return Err(Error::AgentFailed);
        }
        if !output.complete {
            return Err(Error::InvalidResult);
        }
        Ok(output.stdout)
    }

    fn git_apply_attempt(&self, args: &[&str], input: Vec<u8>) -> Result<(), ApplyAttemptError> {
        let output = self
            .git_output(args, Some(input))
            .map_err(ApplyAttemptError::Other)?;
        if !output.status.success() {
            // A process killed by a signal (e.g. SIGKILL/OOM) is an infrastructure
            // failure, not a clean git-apply patch rejection.
            if output.status.code().is_none() {
                return Err(ApplyAttemptError::Other(Error::AgentFailed));
            }
            let parsed = parse_apply_diagnostic(
                output.stderr_diagnostic.as_deref(),
                &self.run.overlay.scope.changed_paths,
            );
            return Err(ApplyAttemptError::Rejected(parsed));
        }
        if !output.complete {
            return Err(ApplyAttemptError::Other(Error::InvalidResult));
        }
        Ok(())
    }

    fn apply_strict(&self, patch: &[u8]) -> Result<(), Error> {
        self.git(
            &["apply", "--cached", "--binary", "--whitespace=nowarn", "-"],
            Some(patch.to_vec()),
        )?;
        // Check the actual index against the pinned base after each apply. Comparing the
        // final cumulative diff alone would miss an out-of-scope change followed by a revert.
        self.changed_paths()?;
        Ok(())
    }

    fn apply(&self, patch: &[u8]) -> Result<(), Error> {
        self.apply_diagnosed(patch).map_err(|failure| failure.error)
    }

    fn apply_diagnosed(&self, patch: &[u8]) -> Result<(), PatchApplyError> {
        match self.git_apply_attempt(
            &["apply", "--cached", "--binary", "--whitespace=nowarn", "-"],
            patch.to_vec(),
        ) {
            Ok(()) => {}
            Err(ApplyAttemptError::Rejected(strict_diag)) if !is_binary_patch(patch) => {
                // Model-authored unified diffs frequently have slightly off hunk counts,
                // outer context lines, or an accidental leading space before a file header;
                // normalize leading-space diff headers, re-verify the binary guard, and
                // recount with -C1 while seal() emits a strict canonical git diff and
                // changed_paths() enforces path-scope confinement below.
                let normalized = normalize_diff_headers(patch);
                if is_binary_patch(&normalized) {
                    return Err(PatchApplyError::rejected(strict_diag.render()));
                }
                match self.git_apply_attempt(
                    &[
                        "apply",
                        "--cached",
                        "--recount",
                        "-C1",
                        "--whitespace=nowarn",
                        "-",
                    ],
                    normalized.clone(),
                ) {
                    Ok(()) => {}
                    Err(ApplyAttemptError::Rejected(c1_diag)) => match self.git_apply_attempt(
                        &[
                            "apply",
                            "--cached",
                            "--recount",
                            "-C0",
                            "--ignore-space-change",
                            "--whitespace=nowarn",
                            "-",
                        ],
                        normalized,
                    ) {
                        Ok(()) => {}
                        Err(ApplyAttemptError::Rejected(c0_diag)) => {
                            let diagnostic =
                                select_best_apply_diagnostic([strict_diag, c1_diag, c0_diag]);
                            return Err(PatchApplyError::rejected(diagnostic));
                        }
                        Err(ApplyAttemptError::Other(error)) => return Err(error.into()),
                    },
                    Err(ApplyAttemptError::Other(error)) => return Err(error.into()),
                }
            }
            Err(ApplyAttemptError::Rejected(strict_diag)) => {
                return Err(PatchApplyError::rejected(strict_diag.render()));
            }
            Err(ApplyAttemptError::Other(error)) => return Err(error.into()),
        }
        // Check the actual index against the pinned base after each apply. Comparing the
        // final cumulative diff alone would miss an out-of-scope change followed by a revert.
        self.changed_paths()?;
        Ok(())
    }

    fn changed_paths(&self) -> Result<Vec<String>, Error> {
        let base = &self.run.overlay.scope.base_sha;
        let names = self.git(
            &[
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--no-renames",
                base,
                "--",
            ],
            None,
        )?;
        let mut paths = BTreeSet::new();
        for path in nul_fields(&names)? {
            let path = std::str::from_utf8(path).map_err(|_| Error::PermitDenied)?;
            if !self.run.overlay.scope.changed_paths.contains(path) {
                return Err(Error::PermitDenied);
            }
            paths.insert(path.to_owned());
        }
        Ok(paths.into_iter().collect())
    }

    fn validate_index(&self) -> Result<(), Error> {
        let index = self.git(&["ls-files", "--stage", "-z"], None)?;
        for entry in nul_fields(&index)? {
            let entry = std::str::from_utf8(entry).map_err(|_| Error::InvalidResult)?;
            let (header, path) = entry.split_once('\t').ok_or(Error::InvalidResult)?;
            if !valid_path(path)
                || !header.ends_with(" 0")
                || !matches!(
                    header.split(' ').next(),
                    Some("100644" | "100755" | "120000")
                )
            {
                return Err(Error::PermitDenied);
            }
        }
        Ok(())
    }

    fn write_tree(&self) -> Result<String, Error> {
        self.validate_index()?;
        oid(&self.git(&["write-tree"], None)?)
    }

    fn seal(&self, capture_base: bool) -> Result<Candidate, Error> {
        let base_sha = &self.run.overlay.scope.base_sha;
        let changed_paths = self.changed_paths()?;
        if changed_paths.is_empty() != capture_base {
            return Err(Error::InvalidResult);
        }
        let git_tree_sha = self.write_tree()?;
        let (commit_sha, diff) = if capture_base {
            (base_sha.clone(), Vec::new())
        } else {
            let commit_sha = self.sealed_commit(&git_tree_sha)?;
            let diff = self.canonical_diff(&commit_sha)?;
            (commit_sha, diff)
        };
        let tree = OverlayTree {
            schema: "afl/repo-tree@2".into(),
            base_tree_ref: self.run.overlay.scope.base_tree_ref.clone(),
            base_sha: base_sha.clone(),
            commit_sha,
            git_tree_sha,
            diff_ref: digest(&diff),
            changed_paths,
            history_mode: default_history_mode(),
            shallow_roots: Vec::new(),
            repo_slug: None,
            origin_issuer: None,
        };
        let tree_bytes = serde_json::to_vec(&tree).map_err(|_| Error::InvalidResult)?;
        Ok(Candidate {
            tree,
            tree_bytes,
            diff,
        })
    }

    fn sealed_commit(&self, tree: &str) -> Result<String, Error> {
        oid(&self.git(
            &[
                "commit-tree",
                tree,
                "-p",
                &self.run.overlay.scope.base_sha,
                "-m",
                "AFL sealed snapshot",
            ],
            None,
        )?)
    }

    fn canonical_diff(&self, head: &str) -> Result<Vec<u8>, Error> {
        self.git(
            &super::canonical_patch_args(&self.run.overlay.scope.base_sha, head),
            None,
        )
    }

    fn materialize_index(&self) -> Result<PathBuf, Error> {
        let worktree = self.directory.path().join("worktree");
        std::fs::create_dir(&worktree).map_err(|_| Error::AgentFailed)?;
        // Materialize staged bytes without attributes expanding or transcoding the blobs.
        let info = self.directory.path().join(".git/info");
        std::fs::create_dir_all(&info).map_err(|_| Error::AgentFailed)?;
        std::fs::write(
            info.join("attributes"),
            b"* -text -eol -crlf -filter -ident -working-tree-encoding\n",
        )
        .map_err(|_| Error::AgentFailed)?;
        self.git(&["checkout-index", "--all", "--prefix=worktree/"], None)?;
        Ok(worktree)
    }

    fn check(&self, profile: &CheckProfile) -> Result<CheckResult, Error> {
        self.validate_index()?;
        let worktree = self.materialize_index()?;
        let arguments: Vec<_> = profile.arguments.iter().map(String::as_str).collect();
        let output = self.execute(OverlayInvocation {
            program: &profile.program,
            tree: &worktree,
            vendor: profile.vendor_cargo_home.as_deref(),
            git_entropy: false,
            arguments: &arguments,
            environment: &[("CARGO_NET_OFFLINE", "true")],
            input: None,
            deadline: self.run.deadline,
            cancellation: self.run.cancellation,
            output_limit: 16 * 1024,
        })?;
        let exit_code = output.status.code().ok_or(Error::AgentFailed)?;
        Ok(CheckResult {
            passed: output.status.success(),
            exit_code,
            stdout_digest: digest(&output.stdout),
            complete: output.complete,
        })
    }
}

fn arguments<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::InvalidArguments)
}

fn nul_fields(bytes: &[u8]) -> Result<impl Iterator<Item = &[u8]>, Error> {
    if !bytes.is_empty() && !bytes.ends_with(&[0]) {
        return Err(Error::InvalidResult);
    }
    Ok(bytes
        .strip_suffix(&[0])
        .into_iter()
        .flat_map(|bytes| bytes.split(|byte| *byte == 0)))
}

fn oid(bytes: &[u8]) -> Result<String, Error> {
    let value = std::str::from_utf8(bytes.strip_suffix(b"\n").ok_or(Error::InvalidResult)?)
        .map_err(|_| Error::InvalidResult)?;
    is_oid(value)
        .then(|| value.to_owned())
        .ok_or(Error::InvalidResult)
}

fn valid_path(path: &str) -> bool {
    !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git"))
}

fn is_oid(value: &str) -> bool {
    value.len() == 40 && lower_hex(value)
}

fn is_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && lower_hex(hex))
}

fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_binary_patch(patch: &[u8]) -> bool {
    patch.contains(&0)
        || patch.split(|&b| b == b'\n').any(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            line == b"GIT binary patch"
                || (line.starts_with(b"Binary files ") && line.ends_with(b" differ"))
        })
}

fn is_diff_file_header_continuation(line: &[u8]) -> bool {
    let trimmed = line.strip_prefix(b" ").unwrap_or(line);
    [
        b"--- ".as_slice(),
        b"+++ ".as_slice(),
        b"index ".as_slice(),
        b"new file mode ".as_slice(),
        b"deleted file mode ".as_slice(),
        b"old mode ".as_slice(),
        b"new mode ".as_slice(),
        b"rename from ".as_slice(),
        b"rename to ".as_slice(),
        b"copy from ".as_slice(),
        b"copy to ".as_slice(),
        b"similarity index ".as_slice(),
        b"dissimilarity index ".as_slice(),
        b"Binary files ".as_slice(),
        b"GIT binary patch".as_slice(),
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

/// Strip an accidental single leading space before `diff --git ` (and any immediately
/// following git file-header lines) when a model-authored unified diff mistakes a file
/// header boundary for a context line.
fn normalize_diff_headers(patch: &[u8]) -> Vec<u8> {
    let lines: Vec<&[u8]> = patch.split_inclusive(|&b| b == b'\n').collect();
    let mut out = Vec::with_capacity(patch.len());
    let mut in_header = false;
    for (idx, &line) in lines.iter().enumerate() {
        if let Some(rest) = line.strip_prefix(b" diff --git ")
            && lines
                .get(idx + 1)
                .is_some_and(|next| is_diff_file_header_continuation(next))
        {
            out.extend_from_slice(b"diff --git ");
            out.extend_from_slice(rest);
            in_header = true;
            continue;
        }
        if line.starts_with(b"diff --git ") {
            out.extend_from_slice(line);
            in_header = true;
            continue;
        }
        if in_header && is_diff_file_header_continuation(line) {
            out.extend_from_slice(line.strip_prefix(b" ").unwrap_or(line));
            continue;
        }
        in_header = false;
        out.extend_from_slice(line);
    }
    out
}

/// Classification of a failure returned by [`Overlay::snapshot_diagnosed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchApplyErrorKind {
    /// `git apply` itself rejected the submitted candidate patch (e.g. non-matching hunk,
    /// corrupt diff syntax, or binary patch refused by recount fallback). Eligible for a
    /// corrective model retry even when `diagnostic` is `None`.
    PatchRejected,
    /// Setup (`unpack`), parent restoration (`restore`), supervision/execution error,
    /// path-scope refusal (`changed_paths`), or sealing (`seal`) failed. Must propagate
    /// directly without triggering a corrective model turn.
    Other,
}

/// Error returned by [`Overlay::snapshot_diagnosed`], distinguishing genuine `git apply`
/// rejections from setup, restore, supervision, scope-check, and seal failures while
/// preserving a safe, path-scoped, screened, bounded diagnostic when available.
#[derive(Debug)]
pub struct PatchApplyError {
    pub error: Error,
    pub kind: PatchApplyErrorKind,
    pub diagnostic: Option<String>,
}

impl PatchApplyError {
    fn rejected(diagnostic: Option<String>) -> Self {
        Self {
            error: Error::AgentFailed,
            kind: PatchApplyErrorKind::PatchRejected,
            diagnostic,
        }
    }

    pub fn is_patch_rejected(&self) -> bool {
        self.kind == PatchApplyErrorKind::PatchRejected
    }
}

impl From<Error> for PatchApplyError {
    fn from(error: Error) -> Self {
        Self {
            error,
            kind: PatchApplyErrorKind::Other,
            diagnostic: None,
        }
    }
}

enum ApplyAttemptError {
    Rejected(ParsedApplyDiagnostic),
    Other(Error),
}

const MAX_APPLY_DIAGNOSTIC_BYTES: usize = af_extension::MAX_OVERLAY_STDERR_BYTES;
const TRUNCATION_MARKER: &str = "\n<truncated>";

#[derive(Debug, Clone, Default)]
struct ParsedApplyDiagnostic {
    admitted_lines: Vec<String>,
    has_hunk_location: bool,
    parser_lines: Vec<String>,
    truncated: bool,
}

impl ParsedApplyDiagnostic {
    fn tier(&self) -> u8 {
        if self.has_hunk_location {
            3
        } else if !self.admitted_lines.is_empty() {
            2
        } else if !self.parser_lines.is_empty() {
            1
        } else {
            0
        }
    }

    fn render(&self) -> Option<String> {
        let lines = if !self.admitted_lines.is_empty() {
            &self.admitted_lines
        } else if !self.parser_lines.is_empty() {
            &self.parser_lines
        } else {
            return None;
        };
        let mut out = String::new();
        let mut was_truncated = self.truncated;
        let line_budget = if was_truncated {
            MAX_APPLY_DIAGNOSTIC_BYTES.saturating_sub(TRUNCATION_MARKER.len())
        } else {
            MAX_APPLY_DIAGNOSTIC_BYTES
        };
        for line in lines {
            let needed = if out.is_empty() {
                line.len()
            } else {
                1 + line.len()
            };
            if out.len() + needed > line_budget {
                was_truncated = true;
                break;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
        if out.is_empty() {
            return af_extension::bound_diagnostic_utf8(&lines[0], MAX_APPLY_DIAGNOSTIC_BYTES);
        }
        if was_truncated {
            let max_prefix = MAX_APPLY_DIAGNOSTIC_BYTES.saturating_sub(TRUNCATION_MARKER.len());
            if out.len() <= max_prefix {
                out.push_str(TRUNCATION_MARKER);
                return Some(out);
            }
            return af_extension::bound_diagnostic_utf8(&out, MAX_APPLY_DIAGNOSTIC_BYTES);
        }
        Some(out)
    }
}

fn select_best_apply_diagnostic(attempts: [ParsedApplyDiagnostic; 3]) -> Option<String> {
    let mut best: Option<ParsedApplyDiagnostic> = None;
    for attempt in attempts {
        if attempt.tier() == 0 {
            continue;
        }
        if best.as_ref().is_none_or(|cur| attempt.tier() > cur.tier()) {
            best = Some(attempt);
        }
    }
    best.and_then(|diag| diag.render())
}

fn parse_u64_digits(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse::<u64>().ok())
        .flatten()
}

/// Extract only recognized, safely structured `git apply` diagnostics whose paths resolve
/// strictly within the admitted `changed_paths` set, plus path-independent parser errors.
/// Out-of-scope paths, index existence hints outside `changed_paths`, and unrecognized
/// messages are omitted so the caller falls back to generic feedback.
fn parse_apply_diagnostic(
    stderr_diagnostic: Option<&str>,
    changed_paths: &BTreeSet<String>,
) -> ParsedApplyDiagnostic {
    let Some(raw) = stderr_diagnostic else {
        return ParsedApplyDiagnostic::default();
    };
    let (body, truncated) = match raw.strip_suffix(TRUNCATION_MARKER) {
        Some(prefix) => (prefix, true),
        None => (raw, false),
    };
    // If stderr was truncated at the byte cap, discard the trailing line because it may
    // have been cut mid-path or mid-line-number.
    let complete_body = if truncated {
        match body.rsplit_once('\n') {
            Some((before_last, _)) => before_last,
            None => "",
        }
    } else {
        body
    };
    let mut parsed = ParsedApplyDiagnostic {
        truncated,
        ..ParsedApplyDiagnostic::default()
    };
    for line in complete_body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("error: patch failed: ") {
            if let Some((path, line_str)) = rest.rsplit_once(':')
                && let Some(line_no) = parse_u64_digits(line_str)
                && changed_paths.contains(path)
            {
                parsed.has_hunk_location = true;
                parsed
                    .admitted_lines
                    .push(format!("error: patch failed: {path}:{line_no}"));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("error: ") {
            let mut matched_path = false;
            for suffix in [
                ": patch does not apply",
                ": does not exist in index",
                ": already exists in index",
            ] {
                if let Some(path) = rest.strip_suffix(suffix)
                    && changed_paths.contains(path)
                {
                    parsed.admitted_lines.push(format!("error: {path}{suffix}"));
                    matched_path = true;
                    break;
                }
            }
            if matched_path {
                continue;
            }
            if let Some(line_str) = rest
                .strip_prefix("corrupt patch at line ")
                .or_else(|| rest.strip_prefix("corrupt patch at <stdin>:"))
                && let Some(line_no) = parse_u64_digits(line_str)
            {
                parsed
                    .parser_lines
                    .push(format!("error: corrupt patch at line {line_no}"));
            } else if let Some(after) = rest.strip_prefix("patch fragment without header at line ")
            {
                let line_str = after.split(':').next().unwrap_or(after);
                if let Some(line_no) = parse_u64_digits(line_str) {
                    parsed.parser_lines.push(format!(
                        "error: patch fragment without header at line {line_no}"
                    ));
                }
            } else if let Some(line_str) = rest.strip_prefix("patch with only garbage at line ")
                && let Some(line_no) = parse_u64_digits(line_str)
            {
                parsed
                    .parser_lines
                    .push(format!("error: patch with only garbage at line {line_no}"));
            } else if rest.starts_with("No valid patches in input") {
                parsed
                    .parser_lines
                    .push("error: No valid patches in input".to_owned());
            } else if rest == "unrecognized input" {
                parsed
                    .parser_lines
                    .push("error: unrecognized input".to_owned());
            }
        }
    }
    parsed
}
