use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Instant,
};

use af_connector::{CheckProfile, MAX_DIFF, MAX_PACK, Overlay, OverlayScope, OverlayTree};
use afl_engine::{
    publication::{LOCAL_TREE_MEDIA_TYPE as TREE, publication_oid},
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, Observation, OperationPin},
    },
    storage::EffectRequest,
};
use afl_ir::value::ArtifactRef;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Result, State, digest, digest_name, host, io_failure, open_regular, refused};

pub(super) const SNAPSHOT: &str = "@af/git@1.snapshot_repo@1";
pub(super) const CHECKOUT: &str = "@af/git@1.checkout_worktree@1";
pub(super) const SEAL: &str = "@af/git@1.seal_snapshot@1";
pub(super) const RELEASE: &str = "@af/git@1.release_worktree@1";
pub(super) const CHECK: &str = "@std/exec@1.run@1";
pub(super) const APPLY: &str = "@af/git@1.apply_patch@1";

const HANDLE: &str = "application/vnd.afl.worktree+json";
const PATCH: &str = "text/x-patch";
const MAX_TREE: usize = MAX_DIFF;
const MAX_RECEIPT: usize = 2 * MAX_DIFF;
const BENCHMARK_PACK: &str = "benchmark-pack-v1";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CheckoutDescriptor<'a> {
    schema: &'a str,
    run_id: &'a str,
    tree_ref: &'a str,
}

pub(super) fn handles(operation: &str) -> bool {
    matches!(operation, SNAPSHOT | CHECKOUT | SEAL | RELEASE | CHECK)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configuration {
    repository: PathBuf,
    git: PathBuf,
    branches: BTreeSet<String>,
    changed_paths: BTreeSet<String>,
    patch_directory: Option<PathBuf>,
    #[serde(default)]
    profiles: BTreeMap<String, CheckProfile>,
}

impl Configuration {
    /// Repository-independent read-only Git configuration used strictly for materializing
    /// already-captured, Store-attested `RepoTree` inputs when a workflow has no local Git
    /// operations or host repository mapping.
    pub(super) fn read_only_git() -> &'static Self {
        static READ_ONLY: std::sync::OnceLock<Configuration> = std::sync::OnceLock::new();
        READ_ONLY.get_or_init(|| Configuration {
            repository: PathBuf::new(),
            git: PathBuf::from("/usr/bin/git"),
            branches: BTreeSet::new(),
            changed_paths: BTreeSet::new(),
            patch_directory: None,
            profiles: BTreeMap::new(),
        })
    }

    pub(super) fn git(&self) -> &Path {
        &self.git
    }

    pub(super) fn repository(&self) -> &Path {
        &self.repository
    }

    pub(super) fn patch_directory(&self) -> Option<&Path> {
        self.patch_directory.as_deref()
    }

    pub(super) fn declaration(&self, repo: &str, operation: &str) -> Result<OperationPin> {
        let bytes = serde_json::to_vec(&json!(["afl/local-git-adapter@2", repo, operation, self]))
            .map_err(refused)?;
        Ok(OperationPin {
            adapter_digest: digest(&bytes),
            authority_instance_id: format!("local-git:{repo}"),
            kind: DispatchKind::Local,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        })
    }

    fn overlay(&self, scratch: &Path, base: String, pack: String) -> reducer::Result<Overlay> {
        let scratch =
            host::canonicalize(scratch).map_err(|error| binding_error(io_failure(error)))?;
        Ok(Overlay::new(
            OverlayScope {
                base_tree_ref: pack,
                base_sha: base,
                changed_paths: self.changed_paths.clone(),
            },
            self.git.clone(),
            scratch,
            BTreeMap::new(),
            [],
        )?)
    }
}

#[derive(Clone, Copy)]
pub(super) struct LocalGit<'a> {
    pub(super) config: &'a Configuration,
    pub(super) repository: &'a str,
    pub(super) state: &'a State,
    pub(super) run: &'a str,
}

pub(super) struct SourceBinding<'a> {
    pub(super) tree: &'a str,
    pub(super) base: &'a str,
    pub(super) prior: &'a str,
    pub(super) diff: &'a str,
}

impl LocalGit<'_> {
    pub(super) fn authorize(&self, call: &Call<'_>) -> reducer::Result<()> {
        match call.operation {
            SNAPSHOT => {
                if let Some(req_repo) = call.arguments.get("repo").and_then(Value::as_str)
                    && req_repo != self.repository
                {
                    return Err(reducer::Error::Invalid(
                        "E_INVALID_INPUT: snapshot_repo repo does not match admitted local repository",
                    ));
                }
                let branch = call.arguments.get("branch").and_then(Value::as_str);
                let sha = call.arguments.get("commit_sha").and_then(Value::as_str);
                match (branch, sha) {
                    (Some(b), None) => {
                        if !self.config.branches.contains(b) {
                            return Err(reducer::Error::Invalid(
                                "local Git branch is not admitted for snapshot_repo",
                            ));
                        }
                    }
                    (None, Some(s)) => {
                        if s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err(reducer::Error::Invalid(
                                "snapshot_repo commit_sha must be a 40-char hex SHA-1",
                            ));
                        }
                    }
                    _ => {
                        return Err(reducer::Error::Invalid(
                            "snapshot_repo requires exactly one of branch or commit_sha",
                        ));
                    }
                }
                if let Some(history) = call.arguments.get("history").and_then(Value::as_str) {
                    let ok = history == "none"
                        || history == "full"
                        || history
                            .strip_prefix("shallow:")
                            .and_then(|n| n.parse::<u32>().ok())
                            .is_some_and(|n| (1..=1024).contains(&n));
                    if !ok {
                        return Err(reducer::Error::Invalid(
                            "E_INVALID_INPUT: snapshot_repo history must be none, full, or shallow:N (1..=1024)",
                        ));
                    }
                }
                Ok(())
            }
            CHECKOUT if self.config.branches.contains(field(call, "branch")?) => Ok(()),
            SEAL | RELEASE => Ok(()),
            CHECK if self.config.profiles.contains_key(field(call, "profile")?) => Ok(()),
            _ => Err(reducer::Error::Invalid(
                "local Git branch or check profile is not admitted",
            )),
        }
    }

    fn artifacts(&self) -> LocalArtifacts<'_> {
        LocalArtifacts {
            state: self.state,
            run: self.run,
        }
    }

    fn record_origin_attestation(&self, tree_ref: &str, tree: &OverlayTree) -> Result<()> {
        let Some(repo_slug) = tree.repo_slug.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let Some(origin_issuer) = tree.origin_issuer.as_deref() else {
            return Ok(());
        };
        let parsed = parse(tree_ref, TREE, MAX_TREE)?;
        let record = serde_json::to_vec(&json!({
            "schema": "afl/repo-origin-attestation@1",
            "run_id": self.run,
            "tree_ref": tree_ref,
            "repo_slug": repo_slug,
            "origin_issuer": origin_issuer,
        }))
        .map_err(refused)?;
        let path = self
            .state
            .object(&self.artifacts().kind("origin"), parsed.digest)?;
        if record_exists(&path)? {
            if read(&path, MAX_TREE)? != record {
                return Err(refused("conflicting RepoTree origin attestation"));
            }
            Ok(())
        } else {
            host::write_new(&path, &record)
        }
    }

    /// Resolve the Store-attested originating run ID for `tree_ref`, accepting either the
    /// current run's own capture or an authorized parent/sibling run's Store-recorded origin
    /// attestation for the exact `tree_ref` and admitted `self.repository`.
    fn resolve_attested_origin(&self, tree_ref: &str) -> reducer::Result<(String, String, String)> {
        let parsed = parse(tree_ref, TREE, MAX_TREE).map_err(binding_error)?;
        let expected_issuer = format!("local-git:{}", self.repository);
        let validate =
            |bytes: &[u8], expected_run_hash: &str| -> Option<(String, String, String)> {
                let attested: Value = serde_json::from_slice(bytes).ok()?;
                if attested.get("schema").and_then(Value::as_str)
                    != Some("afl/repo-origin-attestation@1")
                    || attested.get("tree_ref").and_then(Value::as_str) != Some(tree_ref)
                {
                    return None;
                }
                let run_id = attested.get("run_id").and_then(Value::as_str)?;
                let run_hash = digest(run_id.as_bytes());
                if run_hash.trim_start_matches("sha256:") != expected_run_hash {
                    return None;
                }
                let repo_slug = attested.get("repo_slug").and_then(Value::as_str)?;
                let origin_issuer = attested.get("origin_issuer").and_then(Value::as_str)?;
                if repo_slug != self.repository || origin_issuer != expected_issuer {
                    return None;
                }
                Some((
                    run_id.to_owned(),
                    repo_slug.to_owned(),
                    origin_issuer.to_owned(),
                ))
            };
        // 1. Check current run's own origin attestation first.
        let own_hash = digest(self.run.as_bytes());
        let own_hash_hex = own_hash.trim_start_matches("sha256:");
        let own_path = self
            .state
            .object(&self.artifacts().kind("origin"), parsed.digest)
            .map_err(binding_error)?;
        if let Some(bytes) = read_optional_record(&own_path).map_err(binding_error)?
            && let Some(found) = validate(&bytes, own_hash_hex)
        {
            return Ok(found);
        }
        // 2. Check explicit run-scoped parent delegation record (NEVER scan unrelated runs).
        let delegation_path = self
            .state
            .object(&self.artifacts().kind("delegation"), parsed.digest)
            .map_err(binding_error)?;
        if let Some(del_bytes) = read_optional_record(&delegation_path).map_err(binding_error)?
            && let Ok(del) = serde_json::from_slice::<Value>(&del_bytes)
            && del.get("schema").and_then(Value::as_str) == Some("afl/repo-origin-delegation@1")
            && del.get("child_run_id").and_then(Value::as_str) == Some(self.run)
            && del.get("tree_ref").and_then(Value::as_str) == Some(tree_ref)
            && del.get("repo_slug").and_then(Value::as_str) == Some(self.repository)
            && del.get("origin_issuer").and_then(Value::as_str) == Some(expected_issuer.as_str())
            && let Some(parent_run_id) = del.get("parent_run_id").and_then(Value::as_str)
        {
            let origin_run_id = del
                .get("origin_run_id")
                .and_then(Value::as_str)
                .unwrap_or(parent_run_id);
            let origin_artifacts = LocalArtifacts {
                state: self.state,
                run: origin_run_id,
            };
            let origin_hash = digest(origin_run_id.as_bytes());
            let origin_hash_hex = origin_hash.trim_start_matches("sha256:");
            let origin_path = self
                .state
                .object(&origin_artifacts.kind("origin"), parsed.digest)
                .map_err(binding_error)?;
            let origin_bytes = read_bounded(&origin_path, MAX_TREE).map_err(binding_error)?;
            if let Some(bytes) = origin_bytes
                && let Some(found) = validate(&bytes, origin_hash_hex)
            {
                return Ok(found);
            }
        }
        Err(reducer::Error::Invalid(
            "E_FILESYSTEM_MOUNT_ERROR: RepoTree lacks valid run-owned or explicitly delegated origin attestation",
        ))
    }

    /// Persist a child-run-scoped `afl/repo-origin-delegation@1` record binding `tree_ref`
    /// from an authorized parent run (`self.run`) to `child_run_id`. Fails closed if the
    /// parent itself does not hold a valid run-owned or delegated origin attestation.
    pub(super) fn delegate_origin_to_child(
        &self,
        tree_ref: &str,
        child_run_id: &str,
    ) -> reducer::Result<()> {
        let parsed = parse(tree_ref, TREE, MAX_TREE).map_err(binding_error)?;
        let (origin_run_id, repo_slug, origin_issuer) = self.resolve_attested_origin(tree_ref)?;
        let child_artifacts = LocalArtifacts {
            state: self.state,
            run: child_run_id,
        };
        let delegation = serde_json::to_vec(&json!({
            "schema": "afl/repo-origin-delegation@1",
            "parent_run_id": self.run,
            "origin_run_id": origin_run_id,
            "child_run_id": child_run_id,
            "tree_ref": tree_ref,
            "repo_slug": repo_slug,
            "origin_issuer": origin_issuer,
        }))
        .map_err(|_| reducer::Error::Invalid("failed to encode RepoTree delegation"))?;
        let path = self
            .state
            .object(&child_artifacts.kind("delegation"), parsed.digest)
            .map_err(binding_error)?;
        if !record_exists(&path).map_err(binding_error)? {
            host::write_new(&path, &delegation).map_err(binding_error)?;
        } else if read(&path, MAX_TREE).map_err(binding_error)? != delegation {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: conflicting RepoTree delegation",
            ));
        }
        Ok(())
    }

    fn verify_origin_attestation(
        &self,
        tree_ref: &str,
        repo_slug: &str,
        origin_issuer: &str,
    ) -> reducer::Result<()> {
        let (_run_id, attested_repo, attested_issuer) = self.resolve_attested_origin(tree_ref)?;
        if attested_repo != repo_slug || attested_issuer != origin_issuer {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: RepoTree origin attestation mismatch",
            ));
        }
        Ok(())
    }

    pub(super) fn mount(
        &self,
        name: &str,
        reference: &ArtifactRef<'_>,
        fallback: bool,
    ) -> reducer::Result<Option<Vec<u8>>> {
        let kind = match (name, reference.media_type) {
            ("candidate_tree", TREE) => "tree",
            ("diff_patch" | "candidate_diff", PATCH) => "diff",
            _ => return Ok(None),
        };
        let path = self
            .state
            .object(&self.artifacts().kind(kind), reference.digest)
            .map_err(mount_error)?;
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && kind == "diff" && fallback => {
                return Ok(None);
            }
            Err(error) => return Err(mount_error(io_failure(error))),
            Ok(_) => {}
        }
        let limit = usize::try_from(reference.size)
            .ok()
            .filter(|&limit| limit <= MAX_TREE)
            .ok_or(af_connector::Error::MountUnavailable)?;
        let bytes = read(&path, limit).map_err(mount_error)?;
        if bytes.len() != limit || digest(&bytes) != reference.digest {
            return Err(af_connector::Error::MountUnavailable.into());
        }
        Ok(Some(bytes))
    }

    fn load_tree(
        &self,
        reference: &str,
    ) -> reducer::Result<(OverlayTree, Vec<u8>, Vec<u8>, Overlay)> {
        let parsed = parse(reference, TREE, MAX_TREE).map_err(binding_error)?;
        let own_tree = self
            .state
            .object(&self.artifacts().kind("tree"), parsed.digest)
            .map_err(binding_error)?;
        let owner_run = if record_exists(&own_tree).map_err(binding_error)? {
            self.run.to_owned()
        } else {
            match self.resolve_attested_origin(reference) {
                Ok((attested_run, _, _)) => attested_run,
                Err(error @ reducer::Error::Invalid(_)) => {
                    let delegation = self
                        .state
                        .object(&self.artifacts().kind("delegation"), parsed.digest)
                        .map_err(binding_error)?;
                    if record_exists(&delegation).map_err(binding_error)? {
                        return Err(error);
                    }
                    self.run.to_owned()
                }
                Err(error) => return Err(error),
            }
        };
        let artifacts = LocalArtifacts {
            state: self.state,
            run: &owner_run,
        };
        let tree: OverlayTree = serde_json::from_slice(
            &artifacts
                .read_reference("tree", TREE, reference)
                .map_err(binding_error)?,
        )
        .map_err(|error| binding_error(refused(error)))?;
        if tree.schema != "afl/repo-tree@2" {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: unsupported RepoTree descriptor schema (expected afl/repo-tree@2)",
            ));
        }
        let diff = artifacts
            .get("diff", &tree.diff_ref, MAX_DIFF)
            .map_err(binding_error)?;
        // The run-owned storage kind attests which capture produced this pack.
        // Full-history checkout packs keep their ordinary strict import.
        let full = self
            .state
            .object(&artifacts.kind("pack"), &tree.base_tree_ref)
            .map_err(binding_error)?;
        let kind = match fs::symlink_metadata(full) {
            Ok(_) => "pack",
            Err(error) if error.kind() == io::ErrorKind::NotFound => BENCHMARK_PACK,
            Err(error) => return Err(binding_error(io_failure(error))),
        };
        let pack = artifacts
            .get(kind, &tree.base_tree_ref, MAX_PACK)
            .map_err(binding_error)?;
        let overlay = self.config.overlay(
            &self.state.0,
            tree.base_sha.clone(),
            tree.base_tree_ref.clone(),
        )?;
        let overlay = if kind == BENCHMARK_PACK {
            overlay.with_shallow_base()
        } else {
            overlay
        };
        Ok((tree, diff, pack, overlay))
    }

    fn patch(&self, value: &str) -> Result<Vec<u8>> {
        let reference = parse(value, PATCH, MAX_DIFF)?;
        let local = self
            .state
            .object(&self.artifacts().kind("patch"), reference.digest)?;
        let missing = match fs::symlink_metadata(local) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => error,
            Err(error) => return Err(io_failure(error)),
            Ok(_) => return self.artifacts().read_reference("patch", PATCH, value),
        };
        let directory = self
            .config
            .patch_directory
            .as_ref()
            .ok_or_else(|| io_failure(missing))?;
        canonical(directory)?;
        #[cfg(not(test))]
        host::check_root_directories(&directory.join("patch"))?;
        let bytes = read(&directory.join(digest_name(reference.digest)?), MAX_DIFF)?;
        if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
            return Err(refused(
                "AFL local patch bytes differ from the input ArtifactRef",
            ));
        }
        Ok(bytes)
    }

    pub(super) fn admits_task_profile(&self) -> bool {
        self.config.profiles.contains_key("task")
    }

    pub(super) fn implementer_source(
        &self,
        binding: SourceBinding<'_>,
        limit: usize,
        deadline: Instant,
        call: &Call<'_>,
    ) -> reducer::Result<Value> {
        self.implementer_source_inner(binding, limit, deadline, call)
            .map_err(super::provider::context::not_dispatched)
    }

    fn implementer_source_inner(
        &self,
        binding: SourceBinding<'_>,
        limit: usize,
        deadline: Instant,
        call: &Call<'_>,
    ) -> reducer::Result<Value> {
        let (tree, diff, pack, overlay) = self.load_tree(binding.tree)?;
        let prior_ref = parse(binding.diff, PATCH, MAX_DIFF).map_err(binding_error)?;
        if tree.base_sha != binding.base
            || tree.commit_sha != binding.prior
            || tree.diff_ref != prior_ref.digest
            || diff.len() as u64 != prior_ref.size
        {
            return Err(reducer::Error::Invalid("AFL implementer source bindings"));
        }
        let diff_text =
            std::str::from_utf8(&diff).map_err(|_| af_connector::Error::MountUnavailable)?;
        let remaining = limit
            .checked_sub(diff.len())
            .ok_or(af_connector::Error::MountUnavailable)?;
        verify_program(&self.config.git).map_err(binding_error)?;
        let files =
            overlay.source_text(pack, &tree, &diff, remaining, deadline, call.cancellation)?;
        Ok(json!({
            "source_tree": {"editable_paths": self.config.changed_paths, "files": files},
            "prior_diff": diff_text,
        }))
    }

    pub(super) fn implementer_patch(
        &self,
        tree_ref: &str,
        patch: &[u8],
        deadline: Instant,
        call: &Call<'_>,
    ) -> reducer::Result<(String, String)> {
        if patch.is_empty() || patch.len() > MAX_DIFF {
            return Err(reducer::Error::Invalid("AFL implementer patch size"));
        }
        let (parent, diff, pack, overlay) = self.load_tree(tree_ref)?;
        verify_program(&self.config.git).map_err(binding_error)?;
        let (mut tree, diff) = overlay.snapshot(
            pack,
            Some((&parent, &diff)),
            Some(patch),
            deadline,
            call.cancellation,
        )?;
        tree.history_mode = parent.history_mode.clone();
        tree.shallow_roots = parent.shallow_roots.clone();
        tree.repo_slug = parent.repo_slug.clone();
        tree.origin_issuer = parent.origin_issuer.clone();
        if tree.git_tree_sha == parent.git_tree_sha {
            return Err(reducer::Error::Invalid(
                "AFL implementer patch changes no files",
            ));
        }
        let (tree_ref, _) = self
            .artifacts()
            .save_tree(&tree, &diff)
            .map_err(binding_error)?;
        self.record_origin_attestation(&tree_ref, &tree)
            .map_err(binding_error)?;
        let patch_ref = self
            .artifacts()
            .reference("patch", PATCH, patch)
            .map_err(binding_error)?;
        Ok((tree_ref, patch_ref))
    }

    pub(super) fn materialize_repo_tree(
        &self,
        tree_ref: &str,
        target_dir: &Path,
        deadline: Instant,
        cancellation: &std::sync::atomic::AtomicBool,
    ) -> reducer::Result<()> {
        let (tree, diff, pack, _overlay) = self.load_tree(tree_ref)?;
        if tree.schema != "afl/repo-tree@2" {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: unsupported RepoTree descriptor schema",
            ));
        }
        // Verify run-owned origin attestation binding exact tree_ref + repo_slug + issuer.
        let repo_slug = tree.repo_slug.as_deref().ok_or(reducer::Error::Invalid(
            "E_FILESYSTEM_MOUNT_ERROR: RepoTree missing authenticated repo_slug origin",
        ))?;
        let origin_issuer = tree
            .origin_issuer
            .as_deref()
            .ok_or(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: RepoTree missing authenticated origin_issuer",
            ))?;
        if repo_slug.is_empty() || origin_issuer != format!("local-git:{repo_slug}") {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: RepoTree origin_issuer does not match repo_slug",
            ));
        }
        self.verify_origin_attestation(tree_ref, repo_slug, origin_issuer)?;
        let history_depth: Option<usize> = if tree.history_mode == "none" {
            Some(0)
        } else if tree.history_mode == "full" {
            None
        } else if let Some(n) = tree
            .history_mode
            .strip_prefix("shallow:")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| (1..=1024).contains(n))
        {
            Some(n)
        } else {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: invalid RepoTree history_mode",
            ));
        };
        if history_depth == Some(0) && tree.shallow_roots != vec![tree.base_sha.clone()] {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: history=none requires shallow_roots == [base_sha]",
            ));
        }
        verify_program(&self.config.git).map_err(binding_error)?;
        fs::create_dir_all(target_dir).map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory => reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: repo mount path is occupied by another entry",
            ),
            _ => host_io_error("E_FILESYSTEM_MOUNT_ERROR: cannot create repo mount dir"),
        })?;
        let run_git_env = |args: &[&str],
                           stdin_bytes: Option<&[u8]>,
                           extra_env: &[(&str, &str)]|
         -> reducer::Result<Vec<u8>> {
            let mut cmd = std::process::Command::new(&self.config.git);
            cmd.env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .current_dir(target_dir)
                .args(args);
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            let out = af_process::run_supervised_captured_bounded_until(
                &mut cmd,
                stdin_bytes.map(|b| b.to_vec()),
                deadline,
                af_process::ExitPolicy::KillProcessGroup,
                Some(cancellation),
                MAX_PACK,
            );
            let message = "E_FILESYSTEM_MOUNT_ERROR: sanitized git materialization command failed";
            let status = out.status.map_err(|_| host_io_error(message))?;
            if out.truncation.is_truncated() {
                return Err(reducer::Error::Invalid(message));
            }
            if !status.success() {
                // `git apply` exits with 1 if the patch does not fit. Any other failure, such as
                // a full disk, says nothing about the sealed input, whose digest is checked.
                return Err(
                    if args.first() == Some(&"apply") && status.code() == Some(1) {
                        reducer::Error::Invalid(message)
                    } else {
                        host_io_error(message)
                    },
                );
            }
            Ok(out.stdout)
        };
        let run_git = |args: &[&str], stdin_bytes: Option<&[u8]>| -> reducer::Result<Vec<u8>> {
            run_git_env(args, stdin_bytes, &[])
        };
        run_git(&["init", "--quiet"], None)?;
        run_git(&["unpack-objects", "--strict"], Some(&pack))?;
        if !tree.shallow_roots.is_empty() {
            let mut shallow_text = String::new();
            for root in &tree.shallow_roots {
                if !matches!(root.len(), 40 | 64) || !root.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(reducer::Error::Invalid(
                        "E_FILESYSTEM_MOUNT_ERROR: invalid shallow root commit SHA",
                    ));
                }
                shallow_text.push_str(root);
                shallow_text.push('\n');
            }
            fs::write(target_dir.join(".git/shallow"), shallow_text).map_err(|_| {
                host_io_error("E_FILESYSTEM_MOUNT_ERROR: failed to write .git/shallow")
            })?;
        }
        // Verify declared history bound and exact permitted Git object closure before exposing.
        let permitted_out = String::from_utf8(run_git(
            &["rev-list", "--objects", &tree.base_sha],
            None,
        )?)
        .map_err(|_| {
            reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 rev-list --objects output")
        })?;
        let permitted_objects: BTreeSet<String> = permitted_out
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .map(ToOwned::to_owned)
            .collect();
        let all_out = String::from_utf8(run_git(
            &[
                "cat-file",
                "--batch-check=%(objectname)",
                "--batch-all-objects",
            ],
            None,
        )?)
        .map_err(|_| {
            reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 batch-all-objects output")
        })?;
        let unpacked_objects: BTreeSet<String> = all_out
            .lines()
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if unpacked_objects != permitted_objects {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: unpacked pack contains unpermitted or missing Git objects outside declared closure",
            ));
        }
        if let Some(depth) = history_depth {
            let max_allowed = depth.max(1);
            let parents_out =
                String::from_utf8(run_git(&["rev-list", "--parents", &tree.base_sha], None)?)
                    .map_err(|_| {
                        reducer::Error::Invalid(
                            "E_FILESYSTEM_MOUNT_ERROR: non-UTF8 rev-list --parents output",
                        )
                    })?;
            let mut parent_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for line in parents_out.lines().filter(|l| !l.is_empty()) {
                let mut parts = line.split_whitespace();
                if let Some(c) = parts.next() {
                    parent_map.insert(c.to_owned(), parts.map(ToOwned::to_owned).collect());
                }
            }
            fn longest_ancestry_depth(
                commit: &str,
                parent_map: &BTreeMap<String, Vec<String>>,
                memo: &mut BTreeMap<String, usize>,
                visiting: &mut BTreeSet<String>,
                max_allowed: usize,
            ) -> std::result::Result<usize, reducer::Error> {
                if let Some(&cached) = memo.get(commit) {
                    return Ok(cached);
                }
                if !visiting.insert(commit.to_owned()) {
                    return Err(reducer::Error::Invalid(
                        "E_FILESYSTEM_MOUNT_ERROR: cyclic commit ancestry in unpacked pack",
                    ));
                }
                let mut best = 1usize;
                if let Some(ps) = parent_map.get(commit) {
                    for p in ps {
                        let d = longest_ancestry_depth(p, parent_map, memo, visiting, max_allowed)?;
                        best = best.max(d.saturating_add(1));
                        if best > max_allowed {
                            return Err(reducer::Error::Invalid(
                                "E_FILESYSTEM_MOUNT_ERROR: unpacked history exceeds declared history_mode depth",
                            ));
                        }
                    }
                }
                visiting.remove(commit);
                memo.insert(commit.to_owned(), best);
                Ok(best)
            }
            let mut memo = BTreeMap::new();
            let mut visiting = BTreeSet::new();
            let _ = longest_ancestry_depth(
                &tree.base_sha,
                &parent_map,
                &mut memo,
                &mut visiting,
                max_allowed,
            )?;
        }
        if !diff.is_empty() {
            if digest(&diff) != tree.diff_ref {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: RepoTree diff digest mismatch",
                ));
            }
            // Reconstruct sealed candidate tree purely in the Git index (zero working-tree
            // extraction) so the complete resulting tree is inspected before any file is written.
            run_git(&["read-tree", &tree.base_sha], None)?;
            run_git(
                &[
                    "apply",
                    "--cached",
                    "--binary",
                    "--whitespace=nowarn",
                    "--check",
                ],
                Some(&diff),
            )?;
            run_git(
                &["apply", "--cached", "--binary", "--whitespace=nowarn"],
                Some(&diff),
            )?;
            let written_tree =
                String::from_utf8(run_git(&["write-tree"], None)?).map_err(|_| {
                    reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 write-tree output")
                })?;
            if written_tree.trim() != tree.git_tree_sha {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: reconstructed sealed tree does not match declared git_tree_sha",
                ));
            }
            let changed_bytes = run_git(
                &[
                    "diff",
                    "--cached",
                    "--no-renames",
                    "-z",
                    "--name-only",
                    &tree.base_sha,
                ],
                None,
            )?;
            let mut actual_changed = Vec::new();
            for raw in changed_bytes
                .split(|b| *b == 0)
                .filter(|slice| !slice.is_empty())
            {
                let path = std::str::from_utf8(raw).map_err(|_| {
                    reducer::Error::Invalid(
                        "E_FILESYSTEM_MOUNT_ERROR: non-UTF8 diff --name-only output",
                    )
                })?;
                actual_changed.push(path.to_owned());
            }
            actual_changed.sort();
            let mut declared_changed = tree.changed_paths.clone();
            declared_changed.sort();
            if actual_changed != declared_changed {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: reconstructed changed_paths diverge from descriptor",
                ));
            }
            // Reconstruct the exact deterministic synthetic sealed commit produced by Overlay::seal
            // and verify its SHA matches tree.commit_sha before exposing HEAD.
            let sealed_commit = String::from_utf8(run_git_env(
                &[
                    "commit-tree",
                    written_tree.trim(),
                    "-p",
                    &tree.base_sha,
                    "-m",
                    "AFL sealed snapshot",
                ],
                None,
                &[
                    ("LC_ALL", "C"),
                    ("GIT_AUTHOR_NAME", "AFL"),
                    ("GIT_AUTHOR_EMAIL", "afl@example.invalid"),
                    ("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z"),
                    ("GIT_COMMITTER_NAME", "AFL"),
                    ("GIT_COMMITTER_EMAIL", "afl@example.invalid"),
                    ("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z"),
                ],
            )?)
            .map_err(|_| {
                reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 commit-tree output")
            })?;
            if sealed_commit.trim() != tree.commit_sha {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: reconstructed sealed commit does not match declared commit_sha",
                ));
            }
        } else {
            let resolved_tree = String::from_utf8(run_git(
                &[
                    "rev-parse",
                    "--verify",
                    &format!("{}^{{tree}}", tree.commit_sha),
                ],
                None,
            )?)
            .map_err(|_| reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 tree sha"))?;
            if resolved_tree.trim() != tree.git_tree_sha {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: commit_sha does not resolve to declared git_tree_sha",
                ));
            }
        }
        // Pre-extraction tree inspection: reject gitlinks, escaping multi-hop symlinks,
        // symlink cycles, .git collisions, and intra-tree case-folded collisions BEFORE
        // any file is checked out or extracted to disk.
        let ls_tree = run_git(&["ls-tree", "-r", "-z", &tree.git_tree_sha], None)?;
        let mut folded_seen = BTreeSet::new();
        let mut symlinks = BTreeMap::new();
        for record in ls_tree.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: malformed ls-tree entry",
                ));
            };
            let meta = std::str::from_utf8(&record[..tab]).map_err(|_| {
                reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 ls-tree metadata")
            })?;
            let rel_path = std::str::from_utf8(&record[tab + 1..]).map_err(|_| {
                reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 tree path")
            })?;
            let mode = meta.split_whitespace().next().unwrap_or("");
            if mode == "160000" {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: gitlink/submodule rejected in RepoTree",
                ));
            }
            if rel_path
                .split('/')
                .any(|seg| seg.eq_ignore_ascii_case(".git") || seg == ".." || seg == ".")
            {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: unsafe path or .git collision in RepoTree",
                ));
            }
            if !folded_seen.insert(rel_path.to_lowercase()) {
                return Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: intra-tree case-folded collision in RepoTree",
                ));
            }
            if mode == "120000" {
                let obj_sha = meta.split_whitespace().nth(2).unwrap_or("");
                let target_bytes = run_git(&["cat-file", "blob", obj_sha], None)?;
                let target = std::str::from_utf8(&target_bytes).map_err(|_| {
                    reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 symlink target")
                })?;
                if target.is_empty() || target.starts_with('/') || target.contains('\0') {
                    return Err(reducer::Error::Invalid(
                        "E_FILESYSTEM_MOUNT_ERROR: unsafe or absolute symlink rejected in RepoTree",
                    ));
                }
                symlinks.insert(rel_path.to_owned(), target.to_owned());
            }
        }
        validate_symlink_graph(&symlinks).map_err(reducer::Error::Invalid)?;
        run_git(
            &[
                "checkout",
                "--quiet",
                "--detach",
                "--force",
                &tree.commit_sha,
            ],
            None,
        )?;
        let head_sha = String::from_utf8(run_git(&["rev-parse", "HEAD"], None)?)
            .map_err(|_| reducer::Error::Invalid("E_FILESYSTEM_MOUNT_ERROR: non-UTF8 HEAD sha"))?;
        if head_sha.trim() != tree.commit_sha {
            return Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: materialized HEAD does not match declared commit_sha",
            ));
        }
        // Delete any hooks and synthesize minimal .git/config exclusively from trusted constants.
        let hooks_dir = target_dir.join(".git/hooks");
        match fs::metadata(&hooks_dir) {
            Ok(metadata) if metadata.is_dir() => {
                fs::remove_dir_all(&hooks_dir).map_err(|error| binding_error(io_failure(error)))?;
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(binding_error(io_failure(error)));
            }
            _ => {}
        }
        let minimal_config = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = false\n\thooksPath = /dev/null\n\tfsmonitor = false\n\tpager = cat\n[protocol \"file\"]\n\tallow = never\n[submodule]\n\trecurse = false\n";
        fs::write(target_dir.join(".git/config"), minimal_config).map_err(|_| {
            host_io_error("E_FILESYSTEM_MOUNT_ERROR: failed to synthesize .git/config")
        })?;
        Ok(())
    }

    fn snapshot_repo(
        &self,
        call: &Call<'_>,
        deadline: Instant,
        started: &mut bool,
    ) -> reducer::Result<Value> {
        let repository = &self.config.repository;
        canonical(repository).map_err(|error| {
            if error.unavailable {
                host_io_error("local repository path")
            } else {
                reducer::Error::Invalid("local repository path")
            }
        })?;
        let source = af_source_git::Repo::open(repository, Path::new("/dev/null"));
        let branch = call.arguments.get("branch").and_then(Value::as_str);
        let req_commit = call.arguments.get("commit_sha").and_then(Value::as_str);
        let history_mode = call
            .arguments
            .get("history")
            .and_then(Value::as_str)
            .unwrap_or("shallow:64");
        let history_depth = if history_mode == "none" {
            Some(0usize)
        } else if history_mode == "full" {
            None
        } else if let Some(n) = history_mode
            .strip_prefix("shallow:")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| (1..=1024).contains(n))
        {
            Some(n)
        } else {
            return Err(reducer::Error::Invalid(
                "E_INVALID_INPUT: snapshot_repo history must be none, full, or shallow:N (1..=1024)",
            ));
        };
        if let Some(req_repo) = call.arguments.get("repo").and_then(Value::as_str)
            && req_repo != self.repository
        {
            return Err(reducer::Error::Invalid(
                "E_INVALID_INPUT: snapshot_repo repo does not match admitted local repository",
            ));
        }
        let repo_slug = Some(self.repository.to_owned());
        let origin_issuer = Some(format!("local-git:{}", self.repository));
        *started = true;
        let (commit_sha, git_tree_sha, shallow_roots, pack) = source
            .capture_repo_snapshot(
                &self.config.git,
                (branch, req_commit),
                history_depth,
                MAX_PACK,
                deadline,
                call.cancellation,
            )
            .map_err(|error| {
                reducer::Error::Reference(format!("local Git snapshot_repo capture: {error}"))
            })?;
        if commit_sha.len() != 40 || git_tree_sha.len() != 40 {
            return Err(reducer::Error::Invalid("AFL local Git SHA-1 object format"));
        }
        let pack_id = self.artifacts().put("pack", &pack).map_err(binding_error)?;
        let tree = OverlayTree {
            schema: "afl/repo-tree@2".into(),
            base_tree_ref: pack_id,
            base_sha: commit_sha.clone(),
            commit_sha: commit_sha.clone(),
            git_tree_sha: git_tree_sha.clone(),
            diff_ref: digest(&[]),
            changed_paths: Vec::new(),
            history_mode: history_mode.to_owned(),
            shallow_roots,
            repo_slug,
            origin_issuer,
        };
        let (tree_ref, _) = self
            .artifacts()
            .save_tree(&tree, &[])
            .map_err(binding_error)?;
        self.record_origin_attestation(&tree_ref, &tree)
            .map_err(binding_error)?;
        Ok(json!({
            "tree_ref": tree_ref,
            "commit_sha": commit_sha,
            "git_tree_sha": git_tree_sha,
        }))
    }

    fn checkout(
        &self,
        call: &Call<'_>,
        deadline: Instant,
        started: &mut bool,
    ) -> reducer::Result<Value> {
        let repository = &self.config.repository;
        canonical(repository).map_err(binding_error)?;
        let source = af_source_git::Repo::open(repository, Path::new("/dev/null"));
        let branch = field(call, "branch")?;
        if let Some(req_repo) = call.arguments.get("repo").and_then(Value::as_str)
            && req_repo != self.repository
        {
            return Err(reducer::Error::Invalid(
                "E_INVALID_INPUT: snapshot_repo repo does not match admitted local repository",
            ));
        }
        *started = true;
        let (base, git_tree_sha, pack) = source
            .capture_branch_pack(
                &self.config.git,
                branch,
                MAX_PACK,
                deadline,
                call.cancellation,
            )
            .map_err(|error| {
                reducer::Error::Reference(format!("local Git branch capture: {error}"))
            })?;
        if base.len() != 40 || git_tree_sha.len() != 40 {
            return Err(reducer::Error::Invalid("AFL local Git SHA-1 object format"));
        }
        let pack_id = self.artifacts().put("pack", &pack).map_err(binding_error)?;
        let repo_slug = Some(self.repository.to_owned());
        let origin_issuer = Some(format!("local-git:{}", self.repository));
        let tree = OverlayTree {
            schema: "afl/repo-tree@2".into(),
            base_tree_ref: pack_id,
            base_sha: base.clone(),
            commit_sha: base.clone(),
            git_tree_sha,
            diff_ref: digest(&[]),
            changed_paths: Vec::new(),
            history_mode: "full".into(),
            shallow_roots: Vec::new(),
            repo_slug,
            origin_issuer,
        };
        let (tree_ref, empty_diff_ref) = self
            .artifacts()
            .save_tree(&tree, &[])
            .map_err(binding_error)?;
        self.record_origin_attestation(&tree_ref, &tree)
            .map_err(binding_error)?;
        // The public handle is an immutable descriptor. Its artifact namespace
        // supplies run ownership, and no live worktree survives this call.
        let handle = serde_json::to_vec(&CheckoutDescriptor {
            schema: "afl/local-worktree@1",
            run_id: self.run,
            tree_ref: &tree_ref,
        })?;
        let worktree_ref = self
            .artifacts()
            .reference("worktree", HANDLE, &handle)
            .map_err(binding_error)?;
        Ok(
            json!({"worktree_ref": worktree_ref, "tree_ref": tree_ref, "base_sha": base,
            "empty_diff_ref": empty_diff_ref, "empty_diff_digest": tree.diff_ref}),
        )
    }

    fn execute(&self, call: &Call<'_>, started: &mut bool) -> reducer::Result<Value> {
        self.authorize(call)?;
        let deadline = Instant::now()
            .checked_add(call.timeout)
            .ok_or(reducer::Error::Deadline)?;
        // Validate any patch and the run-owned input references before opening an overlay.
        match call.operation {
            SNAPSHOT => {
                verify_program(&self.config.git).map_err(binding_error)?;
                self.snapshot_repo(call, deadline, started)
            }
            CHECKOUT => {
                verify_program(&self.config.git).map_err(binding_error)?;
                self.checkout(call, deadline, started)
            }
            SEAL => {
                let patch = self
                    .patch(field(call, "patch_ref")?)
                    .map_err(binding_error)?;
                let (parent, diff, pack, overlay) =
                    self.load_tree(field(call, "base_tree_ref")?)?;
                if parent.base_sha != field(call, "base_sha")? {
                    return Err(reducer::Error::Invalid(
                        "AFL local tree has a different original base",
                    ));
                }
                verify_program(&self.config.git).map_err(binding_error)?;
                *started = true;
                let (mut tree, diff) = overlay.snapshot(
                    pack,
                    Some((&parent, &diff)),
                    Some(&patch),
                    deadline,
                    call.cancellation,
                )?;
                tree.history_mode = parent.history_mode.clone();
                tree.shallow_roots = parent.shallow_roots.clone();
                tree.repo_slug = parent.repo_slug.clone();
                tree.origin_issuer = parent.origin_issuer.clone();
                let (tree_ref, diff_ref) = self
                    .artifacts()
                    .save_tree(&tree, &diff)
                    .map_err(binding_error)?;
                self.record_origin_attestation(&tree_ref, &tree)
                    .map_err(binding_error)?;
                Ok(json!({"commit_sha": tree.commit_sha, "tree_ref": tree_ref,
                    "diff_ref": diff_ref, "diff_digest": tree.diff_ref,
                    "changed_paths": publication_paths(&tree)}))
            }
            CHECK => self.run_check(
                field(call, "tree_ref")?,
                field(call, "profile")?,
                deadline,
                call,
                started,
            ),
            RELEASE => {
                let bytes = self
                    .artifacts()
                    .read_reference("worktree", HANDLE, field(call, "worktree_ref")?)
                    .map_err(binding_error)?;
                let descriptor: CheckoutDescriptor<'_> = serde_json::from_slice(&bytes)?;
                if descriptor.schema != "afl/local-worktree@1" || descriptor.run_id != self.run {
                    return Err(reducer::Error::Invalid(
                        "AFL local checkout descriptor ownership",
                    ));
                }
                self.artifacts()
                    .read_reference("tree", TREE, descriptor.tree_ref)
                    .map_err(binding_error)?;
                Ok(json!({}))
            }
            _ => Err(reducer::Error::AdapterUnavailable(call.operation.into())),
        }
    }

    pub(super) fn check(
        &self,
        tree_ref: &str,
        profile_name: &str,
        deadline: Instant,
        call: &Call<'_>,
    ) -> reducer::Result<Value> {
        self.run_check(tree_ref, profile_name, deadline, call, &mut false)
    }

    fn run_check(
        &self,
        tree_ref: &str,
        profile_name: &str,
        deadline: Instant,
        call: &Call<'_>,
        started: &mut bool,
    ) -> reducer::Result<Value> {
        let (tree, diff, pack, overlay) = self.load_tree(tree_ref)?;
        let profile = self
            .config
            .profiles
            .get(profile_name)
            .ok_or(reducer::Error::Invalid(
                "local Git check profile is not admitted",
            ))?;
        verify_program(&self.config.git).map_err(binding_error)?;
        verify_program(&profile.program).map_err(binding_error)?;
        if let Some(vendor) = &profile.vendor_cargo_home {
            canonical(vendor).map_err(binding_error)?;
            #[cfg(not(test))]
            host::check_root_directories(&vendor.join("artifact")).map_err(binding_error)?;
        }
        *started = true;
        let check =
            overlay.check_snapshot(pack, &tree, &diff, profile, deadline, call.cancellation)?;
        if !check.complete {
            return Err(reducer::Error::Invalid(
                "incomplete AFL local check evidence",
            ));
        }
        let checks_digest = digest(&serde_json::to_vec(&json!([
            "afl/local-check@1",
            call.pin.adapter_digest,
            tree_ref,
            profile_name,
            check
        ]))?);
        let summary = format!(
            "Profile {profile_name} exited with status {}",
            check.exit_code
        );
        Ok(json!({"passed": check.passed, "checks_digest": checks_digest, "summary": summary}))
    }

    pub(super) fn publication_repository(
        &self,
        call: &Call<'_>,
        deadline: Instant,
    ) -> reducer::Result<tempfile::TempDir> {
        let (tree, diff, pack, overlay) = self.load_tree(field(call, "tree_ref")?)?;
        let patch = self
            .artifacts()
            .read_reference("diff", PATCH, field(call, "diff_ref")?)
            .map_err(binding_error)?;
        if patch != diff
            || publication_oid(field(call, "base_sha")?) != tree.base_sha
            || publication_oid(field(call, "head_sha")?) != tree.commit_sha
            || call.arguments["diff_digest"] != tree.diff_ref
            || call.arguments["changed_paths"] != json!(publication_paths(&tree))
        {
            return Err(reducer::Error::Invalid("publication snapshot binding"));
        }
        verify_program(&self.config.git).map_err(binding_error)?;
        overlay
            .snapshot_repository(pack, &tree, &diff, deadline, call.cancellation)
            .map_err(publication_snapshot_error)
    }

    fn receipt(&self, effect: &EffectRequest) -> Result<PathBuf> {
        self.state
            .object(&self.artifacts().kind("receipt"), &effect.key.effect_id)
    }
}

fn publication_snapshot_error(error: af_connector::Error) -> reducer::Error {
    match error {
        af_connector::Error::TimedOut => reducer::Error::Deadline,
        af_connector::Error::Cancelled
        | af_connector::Error::AgentFailed
        | af_connector::Error::ConfinementUnavailable => {
            reducer::Error::HostUnavailable(error.to_string())
        }
        error => reducer::Error::Connector(error),
    }
}

pub(super) struct LocalArtifacts<'a> {
    pub(super) state: &'a State,
    pub(super) run: &'a str,
}

impl LocalArtifacts<'_> {
    pub(super) fn retain_snapshot(
        &self,
        tree: &OverlayTree,
        descriptor: &[u8],
        diff: &[u8],
        pack: &[u8],
    ) -> Result<()> {
        if digest(pack) != tree.base_tree_ref || digest(diff) != tree.diff_ref {
            return Err(refused("AFL benchmark snapshot digest mismatch"));
        }
        self.put(BENCHMARK_PACK, pack)?;
        self.put("diff", diff)?;
        self.put("tree", descriptor)?;
        Ok(())
    }

    fn kind(&self, kind: &str) -> String {
        format!(
            "local-{kind}-{}",
            digest(self.run.as_bytes()).trim_start_matches("sha256:")
        )
    }

    fn put(&self, kind: &str, bytes: &[u8]) -> Result<String> {
        let id = digest(bytes);
        let path = self.state.object(&self.kind(kind), &id)?;
        match host::write_new(&path, bytes) {
            Ok(()) => Ok(id),
            Err(error) => match read(&path, bytes.len()) {
                Ok(saved) if saved == bytes => Ok(id),
                Ok(_) => Err(refused("AFL local artifact digest mismatch")),
                Err(check) if !check.unavailable => Err(check),
                Err(_) => Err(error),
            },
        }
    }

    fn get(&self, kind: &str, id: &str, limit: usize) -> Result<Vec<u8>> {
        let bytes = read(&self.state.object(&self.kind(kind), id)?, limit)?;
        if digest(&bytes) != id {
            return Err(refused("AFL local artifact digest mismatch"));
        }
        Ok(bytes)
    }

    fn reference(&self, kind: &str, media: &str, bytes: &[u8]) -> Result<String> {
        let id = self.put(kind, bytes)?;
        Ok(ArtifactRef {
            digest: &id,
            media_type: media,
            size: bytes.len() as u64,
        }
        .to_string())
    }

    fn read_reference(&self, kind: &str, media: &str, reference: &str) -> Result<Vec<u8>> {
        let reference = parse(reference, media, MAX_TREE)?;
        let bytes = self.get(kind, reference.digest, MAX_TREE)?;
        if bytes.len() as u64 != reference.size {
            return Err(refused("AFL local artifact length mismatch"));
        }
        Ok(bytes)
    }

    fn save_tree(&self, tree: &OverlayTree, diff: &[u8]) -> Result<(String, String)> {
        let bytes = encode_tree(tree)?;
        Ok((
            self.reference("tree", TREE, &bytes)?,
            self.reference("diff", PATCH, diff)?,
        ))
    }
}

fn encode_tree(tree: &OverlayTree) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(tree).map_err(refused)?;
    if bytes.len() > MAX_TREE {
        return Err(refused("AFL local tree exceeds its size limit"));
    }
    Ok(bytes)
}

pub(super) struct SnapshotDescriptor {
    pub(super) bytes: Vec<u8>,
    pub(super) digest: String,
    pub(super) tree_ref: String,
}

pub(super) fn snapshot_descriptor(tree: &OverlayTree) -> Result<SnapshotDescriptor> {
    let bytes = encode_tree(tree)?;
    let digest = digest(&bytes);
    let tree_ref = ArtifactRef {
        digest: &digest,
        media_type: TREE,
        size: bytes.len() as u64,
    };
    Ok(SnapshotDescriptor {
        tree_ref: tree_ref.to_string(),
        bytes,
        digest,
    })
}

impl Adapter for LocalGit<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Value> {
        let mut started = false;
        let (value, receipt, bytes) = self
            .execute(call, &mut started)
            .and_then(|value| {
                let receipt = self.receipt(effect).map_err(binding_error)?;
                let bytes = serde_json::to_vec(&value)?;
                Ok((value, receipt, bytes))
            })
            .map_err(|error| {
                if started {
                    error
                } else {
                    reducer::Error::NotDispatched(Box::new(error))
                }
            })?;
        host::write_new(&receipt, &bytes).map_err(binding_error)?;
        #[cfg(test)]
        if [
            (SEAL, "stop-after-local-seal"),
            (CHECKOUT, "stop-after-local-checkout"),
        ]
        .iter()
        .any(|(operation, marker)| {
            call.operation == *operation && fs::remove_file(self.state.0.join(marker)).is_ok()
        }) {
            std::process::exit(99);
        }
        Ok(value)
    }

    fn reconcile(&self, _call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Observation> {
        let path = self.receipt(effect).map_err(binding_error)?;
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Observation::Unknown),
            Err(error) => Err(binding_error(io_failure(error))),
            Ok(_) => {
                let bytes = read(&path, MAX_RECEIPT).map_err(binding_error)?;
                Ok(Observation::Completed(serde_json::from_slice(&bytes)?))
            }
        }
    }
}

pub(super) fn binding_error(error: super::Failure) -> reducer::Error {
    super::failure(error)
}

pub(super) fn mount_error(error: super::Failure) -> reducer::Error {
    if error.unavailable {
        reducer::Error::HostUnavailable(format!("MountUnavailable: {error:?}"))
    } else {
        af_connector::Error::MountUnavailable.into()
    }
}

fn host_io_error(message: &'static str) -> reducer::Error {
    binding_error(io_failure(io::Error::other(message)))
}

pub(super) fn publication_paths(tree: &OverlayTree) -> Vec<String> {
    // Overlay trees keep raw paths for Git and the sandbox allowlist.
    let mut paths: Vec<_> = tree
        .changed_paths
        .iter()
        .map(|path| af_contracts::encode_path(path.as_bytes()))
        .collect();
    paths.sort_unstable();
    paths
}

fn field<'a>(call: &Call<'a>, key: &str) -> reducer::Result<&'a str> {
    call.arguments[key]
        .as_str()
        .ok_or(reducer::Error::Invalid("local Git operation argument"))
}

fn parse<'a>(value: &'a str, media: &str, limit: usize) -> Result<ArtifactRef<'a>> {
    ArtifactRef::parse(value)
        .filter(|reference| reference.media_type == media && reference.size <= limit as u64)
        .ok_or_else(|| refused("invalid AFL local artifact reference"))
}

fn record_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_failure(error)),
    }
}

fn read_optional_record(path: &Path) -> Result<Option<Vec<u8>>> {
    if record_exists(path)? {
        read_bounded(path, MAX_TREE)
    } else {
        Ok(None)
    }
}

fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    read_bounded(path, limit)?.ok_or_else(|| refused("AFL local artifact exceeds its size limit"))
}

fn read_bounded(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    open_regular(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_failure)?;
    Ok((bytes.len() <= limit).then_some(bytes))
}

fn canonical(path: &Path) -> Result<()> {
    host::require_canonical(path, "AFL local Git path")
}

pub(super) fn verify_program(program: &Path) -> Result<()> {
    canonical(program)?;
    #[cfg(not(test))]
    host::check_root_directories(program)?;
    let metadata = open_regular(program)?.metadata().map_err(io_failure)?;
    if !cfg!(test) && metadata.uid() != 0 {
        return Err(refused(format!(
            "AFL local executable must be host-controlled: '{}' is owned by uid {}, expected uid 0",
            program.display(),
            metadata.uid()
        )));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(refused(format!(
            "AFL local executable must be host-controlled: '{}' has mode {:04o} (group/world writable)",
            program.display(),
            metadata.mode() & 0o7777
        )));
    }
    if metadata.mode() & 0o111 == 0 {
        return Err(refused(format!(
            "AFL local executable must be host-controlled: '{}' has mode {:04o} (not executable)",
            program.display(),
            metadata.mode() & 0o7777
        )));
    }
    Ok(())
}

/// Resolve every symlink in the tree component-by-component through the complete in-memory
/// symlink graph, rejecting any multi-hop escape above mount root, cycle, hop-limit overflow,
/// or unsafe intermediate target before any checkout or extraction occurs.
fn validate_symlink_graph(
    symlinks: &BTreeMap<String, String>,
) -> std::result::Result<(), &'static str> {
    const MAX_HOPS: usize = 40;
    for link_path in symlinks.keys() {
        let mut resolved: Vec<String> = Vec::new();
        let mut pending: VecDeque<String> = link_path.split('/').map(ToOwned::to_owned).collect();
        let mut hops = 0usize;
        while let Some(seg) = pending.pop_front() {
            match seg.as_str() {
                "" | "." => {}
                ".." => {
                    if resolved.pop().is_none() {
                        return Err(
                            "E_FILESYSTEM_MOUNT_ERROR: escaping symlink chain rejected in RepoTree",
                        );
                    }
                }
                normal => {
                    resolved.push(normal.to_owned());
                    let candidate = resolved.join("/");
                    if let Some(target) = symlinks.get(&candidate) {
                        hops += 1;
                        if hops > MAX_HOPS {
                            return Err(
                                "E_FILESYSTEM_MOUNT_ERROR: symlink cycle or hop limit exceeded in RepoTree",
                            );
                        }
                        if target.is_empty() || target.starts_with('/') || target.contains('\0') {
                            return Err(
                                "E_FILESYSTEM_MOUNT_ERROR: unsafe symlink target rejected in RepoTree",
                            );
                        }
                        resolved.pop();
                        for part in target.split('/').rev() {
                            pending.push_front(part.to_owned());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Recursively collect every `RepoTree` artifact ref passed in `inputs` and persist
/// authenticated child-run-scoped `afl/repo-origin-delegation@1` records when the parent
/// run holds a valid run-owned or delegated origin attestation for each tree.
pub(super) fn delegate_repo_trees_to_child(
    state: &State,
    parent_run_id: &str,
    child_run_id: &str,
    repository: &str,
    inputs: &Value,
) -> reducer::Result<()> {
    fn collect_tree_refs(value: &Value, out: &mut BTreeSet<String>) {
        match value {
            Value::String(s) => {
                if s.starts_with("artifact:") && parse(s, TREE, MAX_TREE).is_ok() {
                    out.insert(s.clone());
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_tree_refs(item, out);
                }
            }
            Value::Object(map) => {
                for v in map.values() {
                    collect_tree_refs(v, out);
                }
            }
            _ => {}
        }
    }

    let mut refs = BTreeSet::new();
    collect_tree_refs(inputs, &mut refs);
    if refs.is_empty() {
        return Ok(());
    }
    let parent_git = LocalGit {
        state,
        run: parent_run_id,
        repository,
        config: Configuration::read_only_git(),
    };
    for tree_ref in refs {
        parent_git.delegate_origin_to_child(&tree_ref, child_run_id)?;
    }
    Ok(())
}

#[cfg(test)]
mod symlink_graph_tests {
    use super::*;

    #[test]
    fn parent_repotree_delegation_admits_child_and_grandchild_and_rejects_unrelated() {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().to_path_buf());
        let tree_digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let tree_ref = format!("artifact:{tree_digest}@{TREE}:128");
        let repo = "owner/repo";
        let parent_run = "run-parent-1";
        let child_run = "run-child-1";
        let grandchild_run = "run-grandchild-1";
        let unrelated_run = "run-unrelated-1";

        let parent_git = LocalGit {
            state: &state,
            run: parent_run,
            repository: repo,
            config: Configuration::read_only_git(),
        };
        let parent_origin = serde_json::to_vec(&json!({
            "schema": "afl/repo-origin-attestation@1",
            "run_id": parent_run,
            "tree_ref": tree_ref,
            "repo_slug": repo,
            "origin_issuer": format!("local-git:{repo}"),
        }))
        .unwrap();
        let origin_path = state
            .object(&parent_git.artifacts().kind("origin"), tree_digest)
            .unwrap();
        host::write_new(&origin_path, &parent_origin).unwrap();

        let inputs = json!({ "repo_tree": tree_ref, "nested": [ { "tree": tree_ref } ] });
        delegate_repo_trees_to_child(&state, parent_run, child_run, repo, &inputs)
            .expect("parent delegation to child must succeed");

        let child_git = LocalGit {
            state: &state,
            run: child_run,
            repository: repo,
            config: Configuration::read_only_git(),
        };
        let (origin_id, origin_repo, _) = child_git
            .resolve_attested_origin(&tree_ref)
            .expect("child must resolve parent-delegated origin");
        assert_eq!(origin_id, parent_run);
        assert_eq!(origin_repo, repo);

        // Transitive child -> grandchild delegation must also succeed.
        delegate_repo_trees_to_child(&state, child_run, grandchild_run, repo, &inputs)
            .expect("child delegation to grandchild must succeed");
        let grandchild_git = LocalGit {
            state: &state,
            run: grandchild_run,
            repository: repo,
            config: Configuration::read_only_git(),
        };
        assert_eq!(
            grandchild_git.resolve_attested_origin(&tree_ref).unwrap().0,
            parent_run
        );

        // Unrelated run without delegation MUST still fail closed.
        let unrelated_git = LocalGit {
            state: &state,
            run: unrelated_run,
            repository: repo,
            config: Configuration::read_only_git(),
        };
        assert!(matches!(
            unrelated_git.resolve_attested_origin(&tree_ref),
            Err(reducer::Error::Invalid(_))
        ));
        assert!(
            delegate_repo_trees_to_child(&state, unrelated_run, "run-bad", repo, &inputs).is_err()
        );
    }

    #[test]
    fn rejects_multi_hop_escaping_symlinks_and_cycles() {
        let mut escape_1 = BTreeMap::new();
        escape_1.insert("x/b".into(), "../z".into());
        escape_1.insert("x/a".into(), "b/../../secret".into());
        assert!(validate_symlink_graph(&escape_1).is_err());

        let mut escape_2 = BTreeMap::new();
        escape_2.insert("d/l".into(), "..".into());
        escape_2.insert("a".into(), "d/l/../../etc/passwd".into());
        assert!(validate_symlink_graph(&escape_2).is_err());

        let mut cycle = BTreeMap::new();
        cycle.insert("a".into(), "b".into());
        cycle.insert("b".into(), "a".into());
        assert!(validate_symlink_graph(&cycle).is_err());

        let mut safe_multi_hop = BTreeMap::new();
        safe_multi_hop.insert("x/b".into(), "../z".into());
        safe_multi_hop.insert("x/a".into(), "b/file.txt".into());
        assert!(validate_symlink_graph(&safe_multi_hop).is_ok());
    }

    #[test]
    fn materialize_sealed_repo_tree_verifies_changed_paths_with_siblings_and_quoted_names() {
        let root = tempfile::tempdir().unwrap();
        let src_repo = root.path().join("src");
        fs::create_dir_all(&src_repo).unwrap();
        let git_ok = |dir: &Path, args: &[&str]| -> Vec<u8> {
            let out = std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "AFL")
                .env("GIT_AUTHOR_EMAIL", "afl@example.invalid")
                .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
                .env("GIT_COMMITTER_NAME", "AFL")
                .env("GIT_COMMITTER_EMAIL", "afl@example.invalid")
                .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
                .output()
                .expect("git should run");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        git_ok(&src_repo, &["init", "-q"]);
        fs::write(src_repo.join("keep.txt"), b"unchanged sibling\n").unwrap();
        fs::write(src_repo.join("mod.txt"), b"before\n").unwrap();
        fs::write(src_repo.join("del.txt"), b"remove me\n").unwrap();
        git_ok(&src_repo, &["add", "."]);
        git_ok(&src_repo, &["commit", "-q", "-m", "base"]);
        let base_sha = String::from_utf8(git_ok(&src_repo, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned();

        let pack_out = std::process::Command::new("git")
            .current_dir(&src_repo)
            .args(["pack-objects", "--stdout", "--revs"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            let mut stdin = pack_out.stdin.as_ref().unwrap();
            writeln!(stdin, "{base_sha}").unwrap();
        }
        let pack_bytes = pack_out.wait_with_output().unwrap().stdout;

        // Apply modification, deletion, and a filename requiring Git C-quoting (quote + UTF-8).
        fs::write(src_repo.join("mod.txt"), b"after\n").unwrap();
        fs::remove_file(src_repo.join("del.txt")).unwrap();
        let quoted_rel = "dir/quote \"name\" caf\u{00e9}.txt";
        fs::create_dir_all(src_repo.join("dir")).unwrap();
        fs::write(src_repo.join(quoted_rel), b"quoted content\n").unwrap();
        git_ok(&src_repo, &["add", "-A"]);
        let diff_bytes = git_ok(&src_repo, &["diff", "--cached", "--binary", &base_sha]);
        let git_tree_sha = String::from_utf8(git_ok(&src_repo, &["write-tree"]))
            .unwrap()
            .trim()
            .to_owned();
        let sealed_commit = String::from_utf8(git_ok(
            &src_repo,
            &[
                "commit-tree",
                &git_tree_sha,
                "-p",
                &base_sha,
                "-m",
                "AFL sealed snapshot",
            ],
        ))
        .unwrap()
        .trim()
        .to_owned();

        let state_dir = root.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let state = State(state_dir);
        let run = "run-sealed-materialize";
        let repo_slug = "org/repo";
        let lg = LocalGit {
            state: &state,
            run,
            repository: repo_slug,
            config: Configuration::read_only_git(),
        };
        let pack_id = lg.artifacts().put("pack", &pack_bytes).unwrap();
        let tree = OverlayTree {
            schema: "afl/repo-tree@2".into(),
            base_tree_ref: pack_id,
            base_sha,
            commit_sha: sealed_commit,
            git_tree_sha,
            diff_ref: digest(&diff_bytes),
            changed_paths: vec!["del.txt".into(), quoted_rel.into(), "mod.txt".into()],
            history_mode: "full".into(),
            shallow_roots: Vec::new(),
            repo_slug: Some(repo_slug.into()),
            origin_issuer: Some(format!("local-git:{repo_slug}")),
        };
        let (tree_ref, _) = lg.artifacts().save_tree(&tree, &diff_bytes).unwrap();
        lg.record_origin_attestation(&tree_ref, &tree).unwrap();

        let target = root.path().join("mounted");
        lg.materialize_repo_tree(
            &tree_ref,
            &target,
            Instant::now() + std::time::Duration::from_secs(30),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .expect("sealed RepoTree with sibling, deletion, and quoted filename must materialize");
        assert_eq!(
            fs::read_to_string(target.join("keep.txt")).unwrap(),
            "unchanged sibling\n"
        );
        assert_eq!(
            fs::read_to_string(target.join("mod.txt")).unwrap(),
            "after\n"
        );
        assert!(!target.join("del.txt").exists());
        assert_eq!(
            fs::read_to_string(target.join(quoted_rel)).unwrap(),
            "quoted content\n"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_snapshot_errors_preserve_resumability() {
        use af_connector::Error;

        let error = publication_snapshot_error(Error::TimedOut);
        assert!(matches!(error, reducer::Error::Deadline));
        assert!(error.stops_teardown());

        for error in [
            Error::Cancelled,
            Error::AgentFailed,
            Error::ConfinementUnavailable,
        ] {
            let message = error.to_string();
            let error = publication_snapshot_error(error);
            assert!(matches!(
                &error,
                reducer::Error::HostUnavailable(detail) if detail == &message
            ));
            assert!(error.stops_teardown());
        }

        let error = publication_snapshot_error(Error::InvalidResult);
        assert!(matches!(
            error,
            reducer::Error::Connector(Error::InvalidResult)
        ));
        assert!(!error.stops_teardown());
    }

    fn delegation_resumes_with_restored_record(kind: &str, delegated: bool, missing: bool) {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().to_path_buf());
        let tree_digest = digest(b"fixture tree");
        let tree_ref = format!("artifact:{tree_digest}@{TREE}:12");
        let origin = LocalGit {
            state: &state,
            run: "origin",
            repository: "owner/repo",
            config: Configuration::read_only_git(),
        };
        let record = serde_json::to_vec(&json!({
            "schema": "afl/repo-origin-attestation@1",
            "run_id": origin.run,
            "tree_ref": tree_ref,
            "repo_slug": origin.repository,
            "origin_issuer": format!("local-git:{}", origin.repository),
        }))
        .unwrap();
        let origin_path = state
            .object(&origin.artifacts().kind("origin"), &tree_digest)
            .unwrap();
        host::write_new(&origin_path, &record).unwrap();

        let parent = if delegated {
            origin
                .delegate_origin_to_child(&tree_ref, "parent")
                .unwrap();
            LocalGit {
                run: "parent",
                ..origin
            }
        } else {
            origin
        };
        let path = if kind == "delegation" {
            state
                .object(&parent.artifacts().kind(kind), &tree_digest)
                .unwrap()
        } else {
            origin_path
        };
        let backup = path.with_extension("backup");
        fs::rename(&path, &backup).unwrap();
        if !missing {
            // Opening a socket fails with ENXIO for every user, root included. Bind it through
            // the directory descriptor, because socket addresses are short.
            use std::os::fd::AsRawFd as _;
            let directory = fs::File::open(dir.path()).unwrap();
            let address = format!("/proc/self/fd/{}/socket", directory.as_raw_fd());
            std::os::unix::net::UnixListener::bind(address).unwrap();
            fs::rename(dir.path().join("socket"), &path).unwrap();
        }
        assert!(open_regular(&path).unwrap_err().unavailable);

        let delegate = || parent.delegate_origin_to_child(&tree_ref, "child");
        assert!(matches!(
            delegate(),
            Err(reducer::Error::HostUnavailable(_))
        ));
        if !missing {
            fs::remove_file(&path).unwrap();
        }
        fs::rename(&backup, &path).unwrap();
        delegate().unwrap();
        let child = LocalGit {
            run: "child",
            ..parent
        };
        assert_eq!(
            child.resolve_attested_origin(&tree_ref).unwrap().0,
            origin.run
        );
    }

    #[test]
    fn unreadable_parent_origin_is_resumable() {
        delegation_resumes_with_restored_record("origin", false, false);
    }

    #[test]
    fn unreadable_parent_delegation_is_resumable() {
        delegation_resumes_with_restored_record("delegation", true, false);
    }

    #[test]
    fn missing_delegated_origin_is_resumable() {
        delegation_resumes_with_restored_record("origin", true, true);
    }

    #[test]
    fn corrupt_delegation_refuses_local_tree_load() {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let git = LocalGit {
            config: Configuration::read_only_git(),
            repository: "owner/repo",
            state: &state,
            run: "child",
        };
        let tree_digest = digest(b"tree");
        let tree_ref = format!("artifact:{tree_digest}@{TREE}:4");
        let path = state
            .object(&git.artifacts().kind("delegation"), &tree_digest)
            .unwrap();
        fs::write(path, b"not JSON").unwrap();

        assert!(matches!(
            git.load_tree(&tree_ref),
            Err(reducer::Error::Invalid(_))
        ));
    }

    #[test]
    fn repo_mount_refuses_path_occupied_by_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let git = LocalGit {
            config: Configuration::read_only_git(),
            repository: "owner/repo",
            state: &state,
            run: "fixture",
        };
        let sha = "a".repeat(40);
        let tree = OverlayTree {
            schema: "afl/repo-tree@2".into(),
            base_tree_ref: git.artifacts().put("pack", b"pack").unwrap(),
            base_sha: sha.clone(),
            commit_sha: sha.clone(),
            git_tree_sha: sha,
            diff_ref: digest(&[]),
            changed_paths: Vec::new(),
            history_mode: "full".into(),
            shallow_roots: Vec::new(),
            repo_slug: Some(git.repository.into()),
            origin_issuer: Some(format!("local-git:{}", git.repository)),
        };
        let (tree_ref, _) = git.artifacts().save_tree(&tree, &[]).unwrap();
        git.record_origin_attestation(&tree_ref, &tree).unwrap();

        let blocked = dir.path().join("blocked");
        fs::write(&blocked, b"not a directory").unwrap();
        for target in [blocked.join("repo"), blocked] {
            assert!(matches!(
                git.materialize_repo_tree(
                    &tree_ref,
                    &target,
                    Instant::now() + std::time::Duration::from_secs(30),
                    &std::sync::atomic::AtomicBool::new(false),
                ),
                Err(reducer::Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: repo mount path is occupied by another entry"
                ))
            ));
        }
    }

    #[test]
    fn a_failed_git_process_is_no_verdict_on_a_repo_mount() {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let git = LocalGit {
            config: Configuration::read_only_git(),
            repository: "owner/repo",
            state: &state,
            run: "fixture",
        };
        let sha = "a".repeat(40);
        let tree = OverlayTree {
            schema: "afl/repo-tree@2".into(),
            base_tree_ref: git.artifacts().put("pack", b"pack").unwrap(),
            base_sha: sha.clone(),
            commit_sha: sha.clone(),
            git_tree_sha: sha,
            diff_ref: digest(&[]),
            changed_paths: Vec::new(),
            history_mode: "full".into(),
            shallow_roots: Vec::new(),
            repo_slug: Some(git.repository.into()),
            origin_issuer: Some(format!("local-git:{}", git.repository)),
        };
        let (tree_ref, _) = git.artifacts().save_tree(&tree, &[]).unwrap();
        git.record_origin_attestation(&tree_ref, &tree).unwrap();

        // `git init` fails with status 128, as it does on a full disk.
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join(".git"), b"no repository").unwrap();
        assert!(matches!(
            git.materialize_repo_tree(
                &tree_ref,
                &target,
                Instant::now() + std::time::Duration::from_secs(30),
                &std::sync::atomic::AtomicBool::new(false),
            ),
            Err(reducer::Error::HostUnavailable(_))
        ));
    }

    #[test]
    fn local_tree_mount_distinguishes_missing_and_changed_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let git = LocalGit {
            config: Configuration::read_only_git(),
            repository: "local/example",
            state: &state,
            run: "fixture",
        };
        let reference = ArtifactRef {
            digest: &digest(b"tree"),
            media_type: TREE,
            size: 4,
        };
        let mount = || git.mount("candidate_tree", &reference, true);
        assert!(matches!(
            mount(),
            Err(reducer::Error::HostUnavailable(message)) if message.contains("MountUnavailable")
        ));
        let path = state
            .object(&git.artifacts().kind("tree"), reference.digest)
            .unwrap();
        for bytes in [b"Tree".as_slice(), b"tre".as_slice()] {
            fs::write(&path, bytes).unwrap();
            assert!(matches!(
                mount(),
                Err(reducer::Error::Connector(
                    af_connector::Error::MountUnavailable
                ))
            ));
        }
    }

    #[test]
    fn missing_local_patches_are_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = State(root.clone());
        let reference = ArtifactRef {
            digest: &digest(b"patch"),
            media_type: PATCH,
            size: 5,
        };
        for patch_directory in [None, Some(root.clone())] {
            let config = Configuration {
                repository: root.join("repo"),
                git: root.join("git"),
                branches: BTreeSet::new(),
                changed_paths: BTreeSet::new(),
                patch_directory,
                profiles: BTreeMap::new(),
            };
            let git = LocalGit {
                config: &config,
                repository: "local/example",
                state: &state,
                run: "fixture",
            };
            assert!(matches!(
                git.patch(&reference.to_string()).map_err(binding_error),
                Err(reducer::Error::HostUnavailable(_))
            ));
            for invalid in [
                ArtifactRef {
                    media_type: "application/octet-stream",
                    ..reference
                },
                ArtifactRef {
                    size: MAX_DIFF as u64 + 1,
                    ..reference
                },
            ] {
                assert!(matches!(
                    git.patch(&invalid.to_string()).map_err(binding_error),
                    Err(reducer::Error::Reference(_))
                ));
            }
        }
    }

    #[test]
    fn local_git_path_errors_are_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        fs::write(&blocked, b"not a directory").unwrap();
        let state = State(blocked.clone());
        let config = Configuration {
            repository: blocked.join("repo"),
            git: blocked.join("git"),
            branches: BTreeSet::new(),
            changed_paths: BTreeSet::new(),
            patch_directory: None,
            profiles: BTreeMap::new(),
        };
        let git = LocalGit {
            config: &config,
            repository: "local/example",
            state: &state,
            run: "fixture",
        };
        let reference = ArtifactRef {
            digest: &digest(b"patch"),
            media_type: PATCH,
            size: 5,
        };
        assert!(matches!(
            git.patch(&reference.to_string()).map_err(binding_error),
            Err(reducer::Error::HostUnavailable(_))
        ));
        let pin = config.declaration("local/example", CHECKOUT).unwrap();
        let call = Call {
            workspace_access: None,
            frame: &afl_engine::storage::FrameKey::new("fk1:checkout").unwrap(),
            operation: CHECKOUT,
            arguments: &json!({"branch": "main"}),
            provider: None,
            pin: &pin,
            timeout: std::time::Duration::from_secs(1),
            tools: &[],
            read_only: false,
            result_type: &Value::Null,
            cancellation: &std::sync::atomic::AtomicBool::new(false),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        assert!(matches!(
            git.checkout(&call, Instant::now() + call.timeout, &mut false),
            Err(reducer::Error::HostUnavailable(_))
        ));
    }

    fn dispatch_capture_error(
        root: &Path,
        repository: &Path,
        operation: &str,
        repo: &str,
    ) -> reducer::Error {
        use afl_engine::storage::{ConsumerBinding, EffectKey, FrameKey};

        let state = State(root.to_path_buf());
        let config = Configuration {
            repository: repository.to_path_buf(),
            git: Configuration::read_only_git().git().canonicalize().unwrap(),
            branches: BTreeSet::from(["main".into()]),
            changed_paths: BTreeSet::new(),
            patch_directory: None,
            profiles: BTreeMap::new(),
        };
        let git = LocalGit {
            config: &config,
            repository: "local/example",
            state: &state,
            run: "fixture",
        };
        let pin = config.declaration(git.repository, operation).unwrap();
        let arguments = json!({"branch": "main", "repo": repo});
        let id = digest(operation.as_bytes());
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: pin.authority_instance_id.clone(),
                effect_id: id.clone(),
            },
            run_id: git.run.into(),
            frame: FrameKey::new("fk1:capture").unwrap(),
            idempotency_key: id,
            consumer: ConsumerBinding {
                op_id: operation.into(),
                args_jcs: serde_json::to_vec(&arguments).unwrap(),
            },
        };
        let call = Call {
            workspace_access: None,
            frame: &effect.frame,
            operation,
            arguments: &arguments,
            provider: None,
            pin: &pin,
            timeout: std::time::Duration::from_secs(1),
            tools: &[],
            read_only: false,
            result_type: &Value::Null,
            cancellation: &std::sync::atomic::AtomicBool::new(false),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        git.dispatch(&call, &effect).unwrap_err()
    }

    #[test]
    fn snapshot_refuses_symlink_before_capture() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let link = root.join("repo-link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(matches!(
            dispatch_capture_error(&root, &link, SNAPSHOT, "local/example"),
            reducer::Error::NotDispatched(source)
                if matches!(*source, reducer::Error::Invalid("local repository path"))
                    && !source.stops_teardown()
        ));
    }

    #[test]
    fn missing_snapshot_repository_is_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let missing = root.join("missing");
        assert!(matches!(
            dispatch_capture_error(&root, &missing, SNAPSHOT, "local/example"),
            reducer::Error::NotDispatched(source)
                if matches!(*source, reducer::Error::HostUnavailable(_)) && source.stops_teardown()
        ));
    }

    #[test]
    fn checkout_refuses_mismatched_repo_before_capture() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert!(matches!(
            dispatch_capture_error(&root, &root, CHECKOUT, "other/repo"),
            reducer::Error::NotDispatched(source)
                if !source.stops_teardown()
                    && matches!(
                        *source,
                        reducer::Error::Invalid(
                            "E_INVALID_INPUT: snapshot_repo repo does not match admitted local repository"
                        )
                    )
        ));
    }

    #[test]
    fn local_git_dispatch_distinguishes_corrupt_and_unavailable_patches() {
        use afl_engine::storage::{ConsumerBinding, EffectKey, FrameKey};

        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().join("state"));
        fs::create_dir(&state.0).unwrap();
        let config = Configuration {
            repository: dir.path().join("repo"),
            git: dir.path().join("git"),
            branches: BTreeSet::new(),
            changed_paths: BTreeSet::new(),
            patch_directory: None,
            profiles: BTreeMap::new(),
        };
        let git = LocalGit {
            config: &config,
            repository: "local/example",
            state: &state,
            run: "fixture",
        };
        let patch_digest = digest(b"patch");
        let patch_path = state
            .object(&git.artifacts().kind("patch"), &patch_digest)
            .unwrap();
        fs::write(&patch_path, b"Patch").unwrap();
        let frame = FrameKey::new("fk1:seal").unwrap();
        let pin = config.declaration("local/example", SEAL).unwrap();
        let call = Call {
            workspace_access: None,
            frame: &frame,
            operation: SEAL,
            arguments: &json!({"patch_ref": format!("artifact:{patch_digest}@text/x-patch:5")}),
            provider: None,
            pin: &pin,
            timeout: std::time::Duration::from_secs(1),
            tools: &[],
            read_only: false,
            result_type: &Value::Null,
            cancellation: &std::sync::atomic::AtomicBool::new(false),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: pin.authority_instance_id.clone(),
                effect_id: "seal".into(),
            },
            run_id: git.run.into(),
            frame: frame.clone(),
            idempotency_key: "seal".into(),
            consumer: ConsumerBinding {
                op_id: SEAL.into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        assert!(matches!(
            git.dispatch(&call, &effect),
            Err(reducer::Error::NotDispatched(error))
                if matches!(&*error, reducer::Error::Reference(message) if message == "AFL local artifact digest mismatch")
        ));

        fs::remove_file(patch_path).unwrap();
        fs::remove_dir(&state.0).unwrap();
        fs::write(&state.0, b"not a directory").unwrap();
        assert!(matches!(
            git.dispatch(&call, &effect),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::HostUnavailable(_))
        ));
    }

    #[test]
    fn unreadable_local_receipt_metadata_is_resumable() {
        use afl_engine::storage::{ConsumerBinding, EffectKey, FrameKey};

        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().join("state"));
        fs::write(&state.0, b"not a directory").unwrap();
        let config = Configuration {
            repository: dir.path().join("repo"),
            git: dir.path().join("git"),
            branches: BTreeSet::new(),
            changed_paths: BTreeSet::new(),
            patch_directory: None,
            profiles: BTreeMap::new(),
        };
        let git = LocalGit {
            config: &config,
            repository: "local/example",
            state: &state,
            run: "fixture",
        };
        let pin = config.declaration("local/example", SEAL).unwrap();
        let id = digest(b"seal");
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: pin.authority_instance_id.clone(),
                effect_id: id.clone(),
            },
            run_id: git.run.into(),
            frame: FrameKey::new("fk1:seal").unwrap(),
            idempotency_key: id,
            consumer: ConsumerBinding {
                op_id: SEAL.into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let call = Call {
            workspace_access: None,
            frame: &effect.frame,
            operation: SEAL,
            arguments: &Value::Null,
            provider: None,
            pin: &pin,
            timeout: std::time::Duration::from_secs(1),
            tools: &[],
            read_only: false,
            result_type: &Value::Null,
            cancellation: &std::sync::atomic::AtomicBool::new(false),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        let error = fs::symlink_metadata(git.receipt(&effect).unwrap()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
        assert!(matches!(
            git.reconcile(&call, &effect),
            Err(reducer::Error::HostUnavailable(_))
        ));
    }

    #[test]
    fn implementer_source_wraps_pre_dispatch_failures_once() {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let git = LocalGit {
            config: Configuration::read_only_git(),
            repository: "local/example",
            state: &state,
            run: "fixture",
        };
        let pin = git.config.declaration(git.repository, CHECK).unwrap();
        let call = Call {
            workspace_access: None,
            frame: &afl_engine::storage::FrameKey::new("fk1:implementer-source").unwrap(),
            operation: CHECK,
            arguments: &Value::Null,
            provider: None,
            pin: &pin,
            timeout: std::time::Duration::from_secs(1),
            tools: &[],
            read_only: false,
            result_type: &Value::Null,
            cancellation: &std::sync::atomic::AtomicBool::new(false),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        let tree_ref = format!("artifact:{}@{TREE}:4", digest(b"tree"));
        let source = |tree: &str| {
            git.implementer_source(
                SourceBinding {
                    tree,
                    base: "",
                    prior: "",
                    diff: "",
                },
                0,
                Instant::now(),
                &call,
            )
        };
        assert!(matches!(
            source(&tree_ref),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::HostUnavailable(_))
        ));
        assert!(matches!(
            source("invalid"),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Reference(_))
        ));
    }

    #[test]
    fn missing_local_artifacts_are_resumable_and_corrupt_artifacts_are_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let artifacts = LocalArtifacts {
            state: &state,
            run: "fixture",
        };
        let bytes = b"snapshot";
        let id = digest(bytes);
        for kind in ["tree", "diff", "pack"] {
            let get = || artifacts.get(kind, &id, bytes.len()).map_err(binding_error);
            assert!(matches!(get(), Err(reducer::Error::HostUnavailable(_))));
            fs::write(
                state.object(&artifacts.kind(kind), &id).unwrap(),
                b"changed",
            )
            .unwrap();
            assert!(matches!(get(), Err(reducer::Error::Reference(_))));
            assert!(matches!(
                artifacts.put(kind, bytes).map_err(binding_error),
                Err(reducer::Error::Reference(_))
            ));
        }
    }
}
