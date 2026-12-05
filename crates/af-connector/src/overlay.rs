use crate::{Error, Invocation, Operation, UnixMount};
use af_extension::artifact_digest as digest;
use af_process::{
    ExitPolicy, SupervisedError, SupervisedOutput, run_supervised_captured_bounded_until,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;
use tempfile::TempDir;

const EXEC: &str = "@std/exec.run@1";
const APPLY: &str = "@af/git.apply_patch@1";
const SEAL: &str = "@af/git.seal_snapshot@1";
const MAX_PACK: usize = 64 * 1024 * 1024;
const MAX_DIFF: usize = 4 * 1024 * 1024;
const MAX_RETAINED: usize = 64 * 1024 * 1024;
const MAX_TREES: usize = 256;

pub(crate) fn is_local_operation(name: &str) -> bool {
    matches!(name, EXEC | APPLY | SEAL)
}

/// The host pins the base commit and its self-contained Git pack, plus exact
/// repository-relative paths the caller is authorized to change.
pub struct OverlayScope {
    pub base_tree_ref: String,
    pub base_sha: String,
    pub changed_paths: BTreeSet<String>,
}

/// One host-declared check. Requests select a profile by name only.
pub struct CheckProfile {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub vendor_cargo_home: Option<PathBuf>,
}

/// An admitted descriptor table and its bounded, invocation-independent artifacts.
/// The host owns the executable, scratch directory and all profile declarations.
pub struct Overlay {
    scope: OverlayScope,
    git: PathBuf,
    scratch: PathBuf,
    profiles: BTreeMap<String, CheckProfile>,
    operations: BTreeMap<String, Operation>,
    artifacts: Mutex<BTreeMap<String, Arc<Candidate>>>,
    #[cfg(test)]
    launcher: fn(&Path, &Path, Option<&Path>) -> Result<Command, Error>,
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

#[derive(Serialize)]
struct SealedTree {
    schema: &'static str,
    base_tree_ref: String,
    base_sha: String,
    commit_sha: String,
    git_tree_sha: String,
    diff_ref: String,
    changed_paths: Vec<String>,
}

struct Candidate {
    tree: SealedTree,
    tree_bytes: Vec<u8>,
    diff: Vec<u8>,
}

impl Overlay {
    pub fn new(
        scope: OverlayScope,
        git: PathBuf,
        scratch: PathBuf,
        profiles: BTreeMap<String, CheckProfile>,
        operations: impl IntoIterator<Item = Operation>,
    ) -> Result<Self, Error> {
        use crate::protocol::EffectClass::{CasMutation, SandboxExec};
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
            git,
            scratch,
            profiles,
            operations: admitted,
            artifacts: Mutex::default(),
            #[cfg(test)]
            launcher: af_extension::overlay_command,
        })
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
                    repository.apply(&tree.diff)?;
                    if repository.write_tree()? != tree.tree.git_tree_sha {
                        return Err(Error::InvalidResult);
                    }
                }
                let value = repository.check(profile)?;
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
                    repository.apply(&prior.diff)?;
                    if repository.write_tree()? != prior.tree.git_tree_sha {
                        return Err(Error::InvalidResult);
                    }
                }
                repository.apply(&patch)?;
                let candidate = repository.seal()?;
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

    fn command(
        &self,
        program: &Path,
        tree: &Path,
        vendor: Option<&Path>,
    ) -> Result<Command, Error> {
        #[cfg(test)]
        return (self.launcher)(program, tree, vendor);
        #[cfg(not(test))]
        af_extension::overlay_command(program, tree, vendor)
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
        repository.git(&["index-pack", "--stdin", "--strict"], Some(pack))?;
        let base = &self.overlay.scope.base_sha;
        let commit = repository
            .git(
                &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
                None,
            )
            .map_err(|error| {
                if error == Error::AgentFailed {
                    Error::PermitDenied
                } else {
                    error
                }
            })?;
        if oid(&commit)? != *base {
            return Err(Error::PermitDenied);
        }
        repository.git(&["read-tree", base], None)?;
        Ok(repository)
    }

    fn execute(
        &self,
        command: &mut Command,
        input: Option<Vec<u8>>,
        cap: usize,
    ) -> Result<SupervisedOutput, Error> {
        self.active()?;
        let output = run_supervised_captured_bounded_until(
            command,
            input,
            self.deadline,
            ExitPolicy::KillProcessGroup,
            Some(self.cancellation),
            cap,
        )
        .into_result()
        .map_err(|error| match error {
            SupervisedError::Spawn(_) => Error::ConfinementUnavailable,
            SupervisedError::Cancelled => Error::Cancelled,
            SupervisedError::TimedOut { .. } => Error::TimedOut,
            _ => Error::AgentFailed,
        })?;
        self.active()?;
        Ok(output)
    }
}

struct Repository<'a> {
    run: &'a Run<'a>,
    directory: TempDir,
}

impl Repository<'_> {
    fn git_output(&self, args: &[&str], input: Option<Vec<u8>>) -> Result<SupervisedOutput, Error> {
        let mut command =
            self.run
                .overlay
                .command(&self.run.overlay.git, self.directory.path(), None)?;
        command
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "AFL")
            .env("GIT_AUTHOR_EMAIL", "afl@example.invalid")
            .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_COMMITTER_NAME", "AFL")
            .env("GIT_COMMITTER_EMAIL", "afl@example.invalid")
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
            .args([
                "-c",
                "core.protectHFS=true",
                "-c",
                "core.protectNTFS=true",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args);
        self.run.execute(&mut command, input, MAX_DIFF)
    }

    fn git(&self, args: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>, Error> {
        let output = self.git_output(args, input)?;
        if !output.status.success() {
            return Err(Error::AgentFailed);
        }
        if output.stderr_held || output.truncation.stdout.is_some() {
            return Err(Error::InvalidResult);
        }
        Ok(output.stdout)
    }

    fn apply(&self, patch: &[u8]) -> Result<(), Error> {
        self.git(
            &["apply", "--cached", "--binary", "--whitespace=nowarn", "-"],
            Some(patch.to_vec()),
        )?;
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

    fn seal(&self) -> Result<Candidate, Error> {
        let base_sha = &self.run.overlay.scope.base_sha;
        let changed_paths = self.changed_paths()?;
        if changed_paths.is_empty() {
            return Err(Error::InvalidResult);
        }
        let git_tree_sha = self.write_tree()?;
        let commit_sha = oid(&self.git(
            &[
                "commit-tree",
                &git_tree_sha,
                "-p",
                base_sha,
                "-m",
                "AFL sealed snapshot",
            ],
            None,
        )?)?;
        let diff = self.git(
            &[
                "diff",
                "--no-color",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-indent-heuristic",
                "--diff-algorithm=myers",
                "--binary",
                "--full-index",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                base_sha,
                &commit_sha,
                "--",
            ],
            None,
        )?;
        let tree = SealedTree {
            schema: "afl-local-tree/1",
            base_tree_ref: self.run.overlay.scope.base_tree_ref.clone(),
            base_sha: base_sha.clone(),
            commit_sha,
            git_tree_sha,
            diff_ref: digest(&diff),
            changed_paths,
        };
        let tree_bytes = serde_json::to_vec(&tree).map_err(|_| Error::InvalidResult)?;
        Ok(Candidate {
            tree,
            tree_bytes,
            diff,
        })
    }

    fn check(&self, profile: &CheckProfile) -> Result<Value, Error> {
        self.validate_index()?;
        // Materialize staged bytes without attributes expanding or transcoding the blobs.
        let info = self.directory.path().join(".git/info");
        std::fs::create_dir_all(&info).map_err(|_| Error::AgentFailed)?;
        std::fs::write(
            info.join("attributes"),
            b"* -text -eol -crlf -filter -ident -working-tree-encoding\n",
        )
        .map_err(|_| Error::AgentFailed)?;
        self.git(&["checkout-index", "--all"], None)?;
        // Checks see only the selected tree, never the pack, index or Git configuration.
        std::fs::remove_dir_all(self.directory.path().join(".git"))
            .map_err(|_| Error::AgentFailed)?;
        let mut command = self.run.overlay.command(
            &profile.program,
            self.directory.path(),
            profile.vendor_cargo_home.as_deref(),
        )?;
        command
            .env("CARGO_NET_OFFLINE", "true")
            .args(&profile.arguments);
        let output = self.run.execute(&mut command, None, 16 * 1024)?;
        let exit_code = output.status.code().ok_or(Error::AgentFailed)?;
        Ok(json!({"passed": output.status.success(), "exit_code": exit_code}))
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

#[cfg(test)]
mod tests;
