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
    pub(super) fn from_parts(
        repository: PathBuf,
        git: PathBuf,
        branches: BTreeSet<String>,
        changed_paths: BTreeSet<String>,
        patch_directory: Option<PathBuf>,
        profiles: BTreeMap<String, CheckProfile>,
    ) -> Self {
        Self {
            repository,
            git,
            branches,
            changed_paths,
            patch_directory,
            profiles,
        }
    }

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

pub(super) enum ImplementerPatchError {
    /// `git apply` itself rejected the submitted candidate patch on `source_tree`.
    /// Eligible for a single corrective model turn even when `diagnostic` is `None`.
    Rejected {
        error: reducer::Error,
        diagnostic: Option<String>,
    },
    /// Any non-apply failure (patch size, tree load, git verification, overlay setup,
    /// parent restoration, supervision, scope check, no-op patch, sealing, or persistence).
    Other(reducer::Error),
}

impl ImplementerPatchError {
    pub(super) fn into_error(self) -> reducer::Error {
        match self {
            Self::Rejected { error, .. } | Self::Other(error) => error,
        }
    }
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

    /// Resolve the Store-attested originating run ID for `tree_ref`, distinguishing valid
    /// attestation, genuine absence, present-but-invalid attestation/delegation evidence,
    /// and resumable local I/O failures.
    fn lookup_attested_origin(&self, tree_ref: &str, digest_id: &str) -> Result<OriginLookup> {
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
            .object(&self.artifacts().kind("origin"), digest_id)?;
        if record_exists(&own_path)? {
            if parse(tree_ref, TREE, MAX_TREE).is_err() {
                return Ok(OriginLookup::Invalid);
            }
            return Ok(match read_bounded(&own_path, MAX_TREE)? {
                Some(bytes) => match validate(&bytes, own_hash_hex) {
                    Some((run_id, repo_slug, origin_issuer)) => OriginLookup::Attested {
                        run_id,
                        repo_slug,
                        origin_issuer,
                    },
                    None => OriginLookup::Invalid,
                },
                None => OriginLookup::Invalid,
            });
        }
        // 2. Check explicit run-scoped parent delegation record (NEVER scan unrelated runs).
        let delegation_path = self
            .state
            .object(&self.artifacts().kind("delegation"), digest_id)?;
        if !record_exists(&delegation_path)? {
            return Ok(OriginLookup::Absent);
        }
        if parse(tree_ref, TREE, MAX_TREE).is_err() {
            return Ok(OriginLookup::Invalid);
        }
        let Some(del_bytes) = read_bounded(&delegation_path, MAX_TREE)? else {
            return Ok(OriginLookup::Invalid);
        };
        let Ok(del) = serde_json::from_slice::<Value>(&del_bytes) else {
            return Ok(OriginLookup::Invalid);
        };
        if del.get("schema").and_then(Value::as_str) != Some("afl/repo-origin-delegation@1")
            || del.get("child_run_id").and_then(Value::as_str) != Some(self.run)
            || del.get("tree_ref").and_then(Value::as_str) != Some(tree_ref)
            || del.get("repo_slug").and_then(Value::as_str) != Some(self.repository)
            || del.get("origin_issuer").and_then(Value::as_str) != Some(expected_issuer.as_str())
        {
            return Ok(OriginLookup::Invalid);
        }
        let Some(parent_run_id) = del.get("parent_run_id").and_then(Value::as_str) else {
            return Ok(OriginLookup::Invalid);
        };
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
            .object(&origin_artifacts.kind("origin"), digest_id)?;
        if !record_exists(&origin_path)? {
            return Ok(OriginLookup::Invalid);
        }
        Ok(match read_bounded(&origin_path, MAX_TREE)? {
            Some(bytes) => match validate(&bytes, origin_hash_hex) {
                Some((run_id, repo_slug, origin_issuer)) => OriginLookup::Attested {
                    run_id,
                    repo_slug,
                    origin_issuer,
                },
                None => OriginLookup::Invalid,
            },
            None => OriginLookup::Invalid,
        })
    }

    /// Resolve the Store-attested originating run ID for `tree_ref`, accepting either the
    /// current run's own capture or an authorized parent/sibling run's Store-recorded origin
    /// attestation for the exact `tree_ref` and admitted `self.repository`.
    fn resolve_attested_origin(&self, tree_ref: &str) -> reducer::Result<(String, String, String)> {
        let parsed = parse(tree_ref, TREE, MAX_TREE).map_err(binding_error)?;
        match self
            .lookup_attested_origin(tree_ref, parsed.digest)
            .map_err(binding_error)?
        {
            OriginLookup::Attested {
                run_id,
                repo_slug,
                origin_issuer,
            } => Ok((run_id, repo_slug, origin_issuer)),
            OriginLookup::Absent | OriginLookup::Invalid => Err(reducer::Error::Invalid(
                "E_FILESYSTEM_MOUNT_ERROR: RepoTree lacks valid run-owned or explicitly delegated origin attestation",
            )),
        }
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

    pub(super) fn report_source(&self, tree_ref: &str) -> reducer::Result<()> {
        self.resolve_attested_origin(tree_ref).map(|_| ())
    }

    pub(super) fn report_citations(
        &self,
        deadline: Instant,
        cancellation: &std::sync::atomic::AtomicBool,
        tree_ref: &str,
        citations: &[af_contracts::task::document::RepositoryCitationV1],
    ) -> reducer::Result<(
        String,
        Vec<af_contracts::task::report_domain::ReportCitationFailureV1>,
    )> {
        use af_contracts::task::report_domain::ReportCitationFailureV1;
        let scratch = tempfile::tempdir_in(&self.state.0).map_err(|e| binding_error(refused(e)))?;
        let repo = scratch.path().join("source");
        self.materialize_repo_tree(tree_ref, &repo, deadline, cancellation)?;
        let cas = af_store::cas::Cas::open(scratch.path().join("cas"))
            .map_err(|e| binding_error(refused(e)))?;
        let repo = af_source_git::git::Repo::open(repo, scratch.path())
            .with_program(&self.config.git)
            .with_deadline(deadline);
        let snapshot = af_source_git::capture::Capture::new(&repo, &cas)
            .committed("HEAD")
            .map_err(|e| binding_error(refused(e)))?;
        let mut failures = Vec::new();
        for citation in citations {
            if Instant::now() >= deadline || cancellation.load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(reducer::Error::Deadline);
            }
            if let Some(reason) = af_runtime::task::report_domain::resolve_citation(
                &cas,
                &snapshot.manifest,
                citation,
            )
            .map_err(|e| binding_error(refused(e)))?
            {
                failures.push(ReportCitationFailureV1 {
                    citation: citation.clone(),
                    reason,
                });
            }
        }
        let manifest =
            serde_json::to_value(&snapshot.manifest).map_err(|e| binding_error(refused(e)))?;
        let manifest_id = cas
            .put_json(&manifest)
            .map_err(|e| binding_error(refused(e)))?;
        Ok((manifest_id, failures))
    }

    // Use a distinct host-owned namespace for each report artifact type. A generic provider
    // mount-directory blob cannot become a kernel report merely by claiming its media type.
    fn report_artifacts(&self) -> LocalArtifacts<'_> {
        LocalArtifacts {
            state: self.state,
            run: self.repository,
        }
    }

    pub(super) fn put_report_artifact(&self, media: &str, bytes: &[u8]) -> reducer::Result<String> {
        let kind =
            report_artifact_kind(media).ok_or(reducer::Error::Invalid("report media type"))?;
        if bytes.len() > MAX_TREE {
            return Err(reducer::Error::Invalid("report artifact size"));
        }
        self.report_artifacts()
            .reference(kind, media, bytes)
            .map_err(binding_error)
    }

    pub(super) fn read_report_artifact(
        &self,
        media: &str,
        reference: &str,
    ) -> reducer::Result<Vec<u8>> {
        let kind =
            report_artifact_kind(media).ok_or(reducer::Error::Invalid("report media type"))?;
        self.report_artifacts()
            .read_reference(kind, media, reference)
            .map_err(binding_error)
    }

    pub(super) fn mount(
        &self,
        _name: &str,
        reference: &ArtifactRef<'_>,
        fallback: bool,
    ) -> reducer::Result<Option<Vec<u8>>> {
        let try_read = |artifacts: LocalArtifacts<'_>,
                        kind: &str,
                        max_bytes: usize|
         -> reducer::Result<Option<Vec<u8>>> {
            let path = self
                .state
                .object(&artifacts.kind(kind), reference.digest)
                .map_err(mount_error)?;
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(mount_error(io_failure(error))),
                Ok(_) => {
                    let limit = usize::try_from(reference.size)
                        .ok()
                        .filter(|&limit| limit <= max_bytes)
                        .ok_or(af_connector::Error::MountUnavailable)?;
                    let bytes = read(&path, limit).map_err(mount_error)?;
                    if bytes.len() != limit || digest(&bytes) != reference.digest {
                        return Err(af_connector::Error::MountUnavailable.into());
                    }
                    Ok(Some(bytes))
                }
            }
        };
        match reference.media_type {
            TREE => {
                let tree_ref = reference.to_string();
                match self
                    .lookup_attested_origin(&tree_ref, reference.digest)
                    .map_err(mount_error)?
                {
                    OriginLookup::Attested { run_id, .. } => {
                        let owner = LocalArtifacts {
                            state: self.state,
                            run: &run_id,
                        };
                        match try_read(owner, "tree", MAX_TREE)? {
                            Some(bytes) => Ok(Some(bytes)),
                            None => Err(mount_error(io_failure(io::Error::from(
                                io::ErrorKind::NotFound,
                            )))),
                        }
                    }
                    OriginLookup::Invalid => Err(af_connector::Error::MountUnavailable.into()),
                    OriginLookup::Absent => {
                        // A same-run tree blob without a valid origin attestation (such as a
                        // benchmark snapshot or a tree whose origin record was removed) must
                        // fail closed rather than silently falling through.
                        let own_tree = self
                            .state
                            .object(&self.artifacts().kind("tree"), reference.digest)
                            .map_err(mount_error)?;
                        match fs::symlink_metadata(&own_tree) {
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                                if fallback {
                                    Ok(None)
                                } else {
                                    Err(mount_error(io_failure(error)))
                                }
                            }
                            Ok(_) => Err(af_connector::Error::MountUnavailable.into()),
                            Err(error) => Err(mount_error(io_failure(error))),
                        }
                    }
                }
            }
            PATCH => {
                for kind in ["diff", "patch"] {
                    if let Some(bytes) = try_read(self.artifacts(), kind, MAX_DIFF)? {
                        return Ok(Some(bytes));
                    }
                }
                if fallback {
                    Ok(None)
                } else {
                    Err(mount_error(io_failure(io::Error::from(
                        io::ErrorKind::NotFound,
                    ))))
                }
            }
            _ => Ok(None),
        }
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
        check_patch_directory(directory, !cfg!(test))?;
        let bytes = read(&directory.join(digest_name(reference.digest)?), MAX_DIFF)?;
        if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
            return Err(refused(
                "AFL local patch bytes differ from the input ArtifactRef",
            ));
        }
        Ok(bytes)
    }

    pub(super) fn admits_task_profile(&self) -> bool {
        self.admits_profile("task")
    }

    pub(super) fn admits_profile(&self, profile: &str) -> bool {
        self.config.profiles.contains_key(profile)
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
        verify_program(&self.config.git).map_err(binding_error)?;
        let files = overlay.source_text(pack, &tree, &diff, limit, deadline, call.cancellation)?;
        let files_bytes: usize = files.iter().map(|(k, v)| k.len() + v.len()).sum();
        let compact_diff = compact_prior_diff(diff_text, &files);
        if files_bytes.saturating_add(compact_diff.len()) > limit {
            return Err(af_connector::Error::MountUnavailable.into());
        }
        Ok(json!({
            "source_tree": {"editable_paths": self.config.changed_paths, "files": files},
            "prior_diff": compact_diff,
        }))
    }

    pub(super) fn implementer_patch(
        &self,
        tree_ref: &str,
        patch: &[u8],
        deadline: Instant,
        call: &Call<'_>,
    ) -> reducer::Result<(String, String)> {
        self.implementer_patch_diagnosed(tree_ref, patch, deadline, call)
            .map_err(ImplementerPatchError::into_error)
    }

    pub(super) fn implementer_patch_diagnosed(
        &self,
        tree_ref: &str,
        patch: &[u8],
        deadline: Instant,
        call: &Call<'_>,
    ) -> std::result::Result<(String, String), ImplementerPatchError> {
        if patch.is_empty() || patch.len() > MAX_DIFF {
            return Err(ImplementerPatchError::Other(reducer::Error::Invalid(
                "AFL implementer patch size",
            )));
        }
        let (parent, diff, pack, overlay) = self
            .load_tree(tree_ref)
            .map_err(ImplementerPatchError::Other)?;
        verify_program(&self.config.git)
            .map_err(binding_error)
            .map_err(ImplementerPatchError::Other)?;
        let (mut tree, diff) = overlay
            .snapshot_diagnosed(
                pack,
                Some((&parent, &diff)),
                Some(patch),
                deadline,
                call.cancellation,
            )
            .map_err(|failure| {
                if failure.is_patch_rejected() {
                    ImplementerPatchError::Rejected {
                        error: reducer::Error::from(failure.error),
                        diagnostic: failure.diagnostic,
                    }
                } else {
                    ImplementerPatchError::Other(reducer::Error::from(failure.error))
                }
            })?;
        tree.history_mode = parent.history_mode.clone();
        tree.shallow_roots = parent.shallow_roots.clone();
        tree.repo_slug = parent.repo_slug.clone();
        tree.origin_issuer = parent.origin_issuer.clone();
        if tree.git_tree_sha == parent.git_tree_sha {
            return Err(ImplementerPatchError::Other(reducer::Error::Invalid(
                "AFL implementer patch changes no files",
            )));
        }
        let (tree_ref, _) = self
            .artifacts()
            .save_tree(&tree, &diff)
            .map_err(binding_error)
            .map_err(ImplementerPatchError::Other)?;
        self.record_origin_attestation(&tree_ref, &tree)
            .map_err(binding_error)
            .map_err(ImplementerPatchError::Other)?;
        let patch_ref = self
            .artifacts()
            .reference("patch", PATCH, patch)
            .map_err(binding_error)
            .map_err(ImplementerPatchError::Other)?;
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
        // The strict unpack follows parents, so it must know the history boundary first.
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
        run_git(&["unpack-objects", "--strict"], Some(&pack))?;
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
                reducer::Error::Reference(format_local_git_capture_error(
                    "snapshot_repo",
                    repository,
                    &error,
                ))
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
                reducer::Error::Reference(format_local_git_capture_error(
                    "branch", repository, &error,
                ))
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

pub(super) enum RunArtifactLookup {
    Present(Vec<u8>),
    Absent,
    UnsupportedMedia,
}

enum OriginLookup {
    Attested {
        run_id: String,
        repo_slug: String,
        origin_issuer: String,
    },
    Absent,
    Invalid,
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

    pub(super) fn lookup_run_artifact(
        &self,
        reference: &ArtifactRef<'_>,
    ) -> Result<RunArtifactLookup> {
        let (kinds, max_bytes): (&[&str], usize) = match reference.media_type {
            TREE => (&["tree"], MAX_TREE),
            PATCH => (&["diff", "patch"], MAX_DIFF),
            _ => return Ok(RunArtifactLookup::UnsupportedMedia),
        };
        let mut found_bytes: Option<Vec<u8>> = None;
        for kind in kinds {
            let path = self.state.object(&self.kind(kind), reference.digest)?;
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {
                    return Err(refused(format!(
                        "cannot inspect sealed artifact '{}' in the local Store",
                        reference.digest
                    )));
                }
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                        return Err(refused(format!(
                            "sealed artifact '{}' in the local Store is not a regular file",
                            reference.digest
                        )));
                    }
                    let limit = usize::try_from(reference.size)
                        .ok()
                        .filter(|&size| size <= max_bytes)
                        .ok_or_else(|| refused("AFL local artifact exceeds its size limit"))?;
                    let bytes = read(&path, limit).map_err(|_| {
                        refused(format!(
                            "AFL local artifact '{}' failed verification in the local Store",
                            reference.digest
                        ))
                    })?;
                    if bytes.len() != limit || digest(&bytes) != reference.digest {
                        return Err(refused(
                            "AFL local artifact bytes do not match the requested ArtifactRef",
                        ));
                    }
                    if found_bytes.is_none() {
                        found_bytes = Some(bytes);
                    }
                }
            }
        }
        match found_bytes {
            Some(bytes) => Ok(RunArtifactLookup::Present(bytes)),
            None => Ok(RunArtifactLookup::Absent),
        }
    }

    pub(super) fn resolve_run_artifact(&self, reference: &ArtifactRef<'_>) -> Result<Vec<u8>> {
        match self.lookup_run_artifact(reference)? {
            RunArtifactLookup::Present(bytes) => Ok(bytes),
            RunArtifactLookup::UnsupportedMedia => Err(refused(format!(
                "sealed artifact media type '{}' is not exportable from the local Store",
                reference.media_type
            ))),
            RunArtifactLookup::Absent => Err(refused(format!(
                "sealed artifact '{reference}' is not stored for run '{}'",
                self.run
            ))),
        }
    }
}

pub(super) fn report_artifact_kind(media: &str) -> Option<&'static str> {
    use afl_engine::reducer::report::{CHECK_MEDIA, REPORT_MEDIA, VERIFICATION_MEDIA};
    match media {
        REPORT_MEDIA => Some("sealed-report-v1"),
        CHECK_MEDIA => Some("report-check-v1"),
        VERIFICATION_MEDIA => Some("report-verification-v1"),
        _ => None,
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

/// Split a canonical Git diff strictly at column-0 `diff --git ` line boundaries so
/// embedded `"diff --git "` substrings inside hunk context/added/removed lines can never
/// create phantom sections.
fn split_git_diff_sections(diff_text: &str) -> Vec<&str> {
    let bytes = diff_text.as_bytes();
    let mut sections = Vec::new();
    let mut start = 0usize;
    for (idx, _) in diff_text.match_indices("diff --git ") {
        if idx == 0 || bytes[idx - 1] == b'\n' {
            if idx > start {
                sections.push(&diff_text[start..idx]);
            }
            start = idx;
        }
    }
    if start < diff_text.len() {
        sections.push(&diff_text[start..]);
    }
    sections
}

/// Decode a Git C-quoted path (`"..."` with optional trailing `\t` delimiter) per Git's
/// `core.quotePath=true` encoding.
fn unquote_git_c_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let tail = &bytes[i + 1..];
                if tail.is_empty() || tail == b"\t" {
                    return String::from_utf8(out).ok();
                }
                return None;
            }
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                match bytes[i] {
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(0x0a),
                    b'r' => out.push(0x0d),
                    b't' => out.push(0x09),
                    b'v' => out.push(0x0b),
                    b'0'..=b'3' => {
                        if i + 2 >= bytes.len() {
                            return None;
                        }
                        let d0 = bytes[i] - b'0';
                        let d1 = bytes[i + 1];
                        let d2 = bytes[i + 2];
                        if !(b'0'..=b'7').contains(&d1) || !(b'0'..=b'7').contains(&d2) {
                            return None;
                        }
                        out.push((d0 << 6) | ((d1 - b'0') << 3) | (d2 - b'0'));
                        i += 2;
                    }
                    _ => return None,
                }
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    None
}

/// Decode a canonical Git `--- ` or `+++ ` patch path (either C-quoted or unquoted with
/// optional trailing `\t`) and strip `expected_prefix` (`"a/"` or `"b/"`).
fn decode_git_patch_path(raw: &str, expected_prefix: &str) -> Option<String> {
    let decoded = if raw.starts_with('"') {
        unquote_git_c_path(raw)?
    } else {
        let trimmed = raw.strip_suffix('\t').unwrap_or(raw);
        if trimmed.contains('\t') {
            return None;
        }
        trimmed.to_owned()
    };
    decoded.strip_prefix(expected_prefix).map(ToOwned::to_owned)
}

/// Parse a pure new-file hunk header `@@ -0,0 +1[,N] @@...`, returning the expected number
/// of added lines `N` (defaulting to `1` when `,N` is omitted).
fn parse_new_file_hunk_count(header: &str) -> Option<usize> {
    let rest = header.strip_prefix("@@ -0,0 +1")?;
    let (count, after_range) = if let Some(after_comma) = rest.strip_prefix(',') {
        let digits_len = after_comma
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits_len == 0 {
            return None;
        }
        let n: usize = after_comma[..digits_len].parse().ok()?;
        (n, &after_comma[digits_len..])
    } else {
        (1usize, rest)
    };
    if count == 0 || !after_range.starts_with(" @@") {
        return None;
    }
    Some(count)
}

/// Collect paths that appear in multiple sections or in any non-pure-addition section
/// (e.g. type-changes emitted as `deleted file mode` + `new file mode` for the same path)
/// so they are always retained verbatim.
fn collect_protected_diff_paths(sections: &[&str]) -> BTreeSet<String> {
    let mut seen_once = BTreeSet::new();
    let mut protected = BTreeSet::new();
    for &section in sections {
        if !section.starts_with("diff --git ") {
            continue;
        }
        let mut src_path: Option<String> = None;
        let mut dst_path: Option<String> = None;
        let mut non_pure_add = false;
        for line in section.split_inclusive('\n').skip(1) {
            let trimmed = line.strip_suffix('\n').unwrap_or(line);
            if trimmed.starts_with("@@ ")
                || trimmed == "GIT binary patch"
                || trimmed.starts_with("Binary files ")
            {
                break;
            }
            if trimmed.starts_with("deleted file mode ")
                || trimmed.starts_with("old mode ")
                || trimmed.starts_with("new mode ")
                || trimmed.starts_with("rename from ")
                || trimmed.starts_with("copy from ")
            {
                non_pure_add = true;
            } else if let Some(rest) = trimmed.strip_prefix("--- ") {
                if rest != "/dev/null" {
                    non_pure_add = true;
                    src_path = decode_git_patch_path(rest, "a/");
                }
            } else if let Some(rest) = trimmed.strip_prefix("+++ ")
                && rest != "/dev/null"
            {
                dst_path = decode_git_patch_path(rest, "b/");
            }
        }
        for path in src_path.into_iter().chain(dst_path) {
            if non_pure_add || !seen_once.insert(path.clone()) {
                protected.insert(path);
            }
        }
    }
    protected
}

/// Attempt to compact a single verified pure `100644` new-file section whose reconstructed
/// added bytes exactly match `files.get(&path)`. Returns `None` to preserve the section
/// verbatim for any non-100644 mode (`100755`, `120000`), type-change, modification,
/// binary patch, undecodable path, or byte mismatch.
fn try_compact_new_file_section(
    section: &str,
    files: &BTreeMap<String, String>,
    protected_paths: &BTreeSet<String>,
) -> Option<String> {
    let mut lines = section.split_inclusive('\n');
    let first = lines.next()?;
    let header_line = first.strip_suffix('\n').unwrap_or(first);
    if !header_line.starts_with("diff --git ") {
        return None;
    }
    let mut saw_new_file_mode_100644 = false;
    let mut saw_dev_null = false;
    let mut new_path: Option<String> = None;
    let mut hunk_header: Option<&str> = None;
    for line in &mut lines {
        let trimmed = line.strip_suffix('\n').unwrap_or(line);
        if trimmed == "new file mode 100644" {
            if saw_new_file_mode_100644 {
                return None;
            }
            saw_new_file_mode_100644 = true;
        } else if trimmed.starts_with("index ") {
            // Canonical new-file index header (e.g. `index 0000000..abcdef0`).
            continue;
        } else if trimmed == "--- /dev/null" {
            if saw_dev_null {
                return None;
            }
            saw_dev_null = true;
        } else if let Some(rest) = trimmed.strip_prefix("+++ ") {
            if new_path.is_some() {
                return None;
            }
            new_path = Some(decode_git_patch_path(rest, "b/")?);
        } else if trimmed.starts_with("@@ ") {
            hunk_header = Some(trimmed);
            break;
        } else {
            // Any other header (`new file mode 100755`, `new file mode 120000`,
            // `deleted file mode`, `old mode`, `new mode`, `rename from`, `copy from`,
            // `Binary files`, `GIT binary patch`, or unknown metadata) stays verbatim.
            return None;
        }
    }
    if !saw_new_file_mode_100644 || !saw_dev_null {
        return None;
    }
    let path = new_path?;
    if protected_paths.contains(&path) {
        return None;
    }
    let expected_content = files.get(&path)?;
    let expected_line_count = parse_new_file_hunk_count(hunk_header?)?;

    let mut reconstructed = String::with_capacity(expected_content.len());
    let mut added_lines = 0usize;
    let mut saw_no_newline = false;
    for line in lines {
        if saw_no_newline {
            return None;
        }
        if let Some(added) = line.strip_prefix('+') {
            reconstructed.push_str(added);
            added_lines += 1;
        } else if line == "\\ No newline at end of file\n" || line == "\\ No newline at end of file"
        {
            if added_lines == 0 || !reconstructed.ends_with('\n') {
                return None;
            }
            reconstructed.pop();
            saw_no_newline = true;
        } else {
            return None;
        }
    }
    if added_lines != expected_line_count || reconstructed != *expected_content {
        return None;
    }
    let line_count = expected_content.lines().count();
    Some(format!(
        "{header_line}\nnew file mode 100644\nnew file: {path} ({line_count} lines, {} bytes; full content already provided in source_tree.files)\n",
        expected_content.len()
    ))
}

/// Compact pure `100644` new-file additions inside `prior_diff` when the reconstructed
/// added bytes exactly equal the file text already present in `source_tree.files`,
/// preventing 2x token duplication while preserving modifications, deletions, executable
/// (`100755`), symlink (`120000`), and type-change sections byte-for-byte.
fn compact_prior_diff(diff_text: &str, files: &BTreeMap<String, String>) -> String {
    if diff_text.is_empty() || !diff_text.contains("diff --git ") {
        return diff_text.to_owned();
    }
    let sections = split_git_diff_sections(diff_text);
    let protected_paths = collect_protected_diff_paths(&sections);
    let mut out = String::with_capacity(diff_text.len().min(4096));
    for section in sections {
        if let Some(compacted) = try_compact_new_file_section(section, files, &protected_paths) {
            out.push_str(&compacted);
        } else {
            out.push_str(section);
        }
    }
    out
}

/// Read-only patch directory admission shared between `LocalGit::patch` and `af lang doctor`.
pub(super) fn check_patch_directory(directory: &Path, enforce_root_ownership: bool) -> Result<()> {
    host::require_canonical(directory, "AFL local patch directory")?;
    let meta = fs::symlink_metadata(directory).map_err(|error| {
        refused(format!(
            "cannot inspect AFL local patch directory '{}': {error}",
            directory.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(refused(format!(
            "AFL local patch directory '{}' must be a real directory",
            directory.display()
        )));
    }
    if enforce_root_ownership {
        host::check_root_directories(&directory.join("patch"))?;
    } else if meta.mode() & 0o022 != 0 {
        return Err(refused(format!(
            "AFL local patch directory '{}' has mode {:04o} (group/world writable)",
            directory.display(),
            meta.mode() & 0o7777
        )));
    }
    Ok(())
}

fn check_git_component_uid(
    component_path: &Path,
    component_label: &str,
    observed_uid: u32,
    expected_uid: u32,
    repo_path: &Path,
) -> std::result::Result<(), (String, String)> {
    if observed_uid != expected_uid {
        let hint = if component_path == repo_path {
            format!(
                "run `chown -R {expected_uid} '{}'` while keeping artifact/patch directories root-owned",
                repo_path.display()
            )
        } else {
            format!(
                "run `chown -R {expected_uid} '{}'` (or recursively on '{}') while keeping artifact/patch directories root-owned",
                component_path.display(),
                repo_path.display()
            )
        };
        return Err((
            format!(
                "{component_label} '{}' is owned by uid {observed_uid} (invoking euid is {expected_uid}); isolated Git (GIT_CONFIG_GLOBAL=/dev/null) will fail with `dubious ownership`",
                component_path.display()
            ),
            hint,
        ));
    }
    Ok(())
}

fn read_small_git_pointer_file(path: &Path) -> std::result::Result<String, String> {
    let mut bytes = Vec::new();
    open_regular(path)
        .map_err(|err| err.message)?
        .take(4097)
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    if bytes.len() > 4096 {
        return Err("file exceeds 4096-byte pointer limit".into());
    }
    String::from_utf8(bytes).map_err(|_| "file is not valid UTF-8".into())
}

/// Read-only preflight for an admitted `local_repositories` entry: validates `git_program`
/// host-control admission, canonical repository path, checkout directory ownership, `.git`
/// directory / gitfile / `commondir` ownership, and runs a read-only isolated Git probe
/// (`git rev-parse --git-dir`) preserving `GIT_CONFIG_GLOBAL=/dev/null`.
pub(super) fn check_repository_preflight(
    repo_path: &Path,
    git_program: &Path,
    expected_uid: u32,
) -> std::result::Result<String, (String, String)> {
    if let Err(err) = verify_program_with_ownership(git_program, true) {
        return Err((
            err.message,
            format!(
                "configure '{}' as a canonical, root-owned, non-group/world-writable executable",
                git_program.display()
            ),
        ));
    }
    if let Err(err) = host::require_canonical(repo_path, "admitted repository") {
        return Err((
            err.message,
            format!(
                "configure the canonical physical path for '{}' in host admission",
                repo_path.display()
            ),
        ));
    }
    let repo_meta = fs::symlink_metadata(repo_path).map_err(|err| {
        (
            format!(
                "cannot inspect admitted repository '{}': {err}",
                repo_path.display()
            ),
            format!(
                "verify '{}' exists and is accessible by uid {expected_uid}",
                repo_path.display()
            ),
        )
    })?;
    if repo_meta.file_type().is_symlink() || !repo_meta.is_dir() {
        return Err((
            format!(
                "admitted repository '{}' is not a real directory",
                repo_path.display()
            ),
            "point host admission at a canonical repository directory".to_owned(),
        ));
    }
    check_git_component_uid(
        repo_path,
        "admitted repository checkout",
        repo_meta.uid(),
        expected_uid,
        repo_path,
    )?;

    let dot_git = repo_path.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(dot_git_meta) => {
            if dot_git_meta.file_type().is_symlink() {
                check_git_component_uid(
                    &dot_git,
                    "Git administration symlink",
                    dot_git_meta.uid(),
                    expected_uid,
                    repo_path,
                )?;
                let target = fs::canonicalize(&dot_git).map_err(|err| {
                    (
                        format!("cannot resolve Git symlink '{}': {err}", dot_git.display()),
                        format!("fix or replace '{}' so it points to a valid Git directory owned by uid {expected_uid}", dot_git.display()),
                    )
                })?;
                let target_meta = fs::symlink_metadata(&target).map_err(|err| {
                    (
                        format!(
                            "cannot inspect Git administration directory '{}': {err}",
                            target.display()
                        ),
                        format!(
                            "ensure '{}' is a directory owned by uid {expected_uid}",
                            target.display()
                        ),
                    )
                })?;
                if !target_meta.is_dir() {
                    return Err((
                        format!(
                            "Git administration target '{}' is not a directory",
                            target.display()
                        ),
                        format!(
                            "ensure '{}' points to a Git directory owned by uid {expected_uid}",
                            dot_git.display()
                        ),
                    ));
                }
                check_git_component_uid(
                    &target,
                    "Git administration directory",
                    target_meta.uid(),
                    expected_uid,
                    repo_path,
                )?;
            } else if dot_git_meta.is_dir() {
                check_git_component_uid(
                    &dot_git,
                    "Git administration directory",
                    dot_git_meta.uid(),
                    expected_uid,
                    repo_path,
                )?;
            } else if dot_git_meta.is_file() {
                check_git_component_uid(
                    &dot_git,
                    "Git gitfile",
                    dot_git_meta.uid(),
                    expected_uid,
                    repo_path,
                )?;
                let content = read_small_git_pointer_file(&dot_git).map_err(|err| {
                    (
                        format!("cannot read Git gitfile '{}': {err}", dot_git.display()),
                        format!(
                            "verify '{}' is a readable `gitdir: <path>` file",
                            dot_git.display()
                        ),
                    )
                })?;
                let raw_target = content
                    .lines()
                    .next()
                    .and_then(|line| line.strip_prefix("gitdir:"))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        (
                            format!(
                                "Git gitfile '{}' is missing a valid `gitdir:` target",
                                dot_git.display()
                            ),
                            format!(
                                "repair '{}' so its first line is `gitdir: <path>`",
                                dot_git.display()
                            ),
                        )
                    })?;
                let resolved_gitdir = if Path::new(raw_target).is_absolute() {
                    PathBuf::from(raw_target)
                } else {
                    repo_path.join(raw_target)
                };
                let canonical_gitdir = fs::canonicalize(&resolved_gitdir).map_err(|err| {
                    (
                        format!(
                            "cannot resolve gitdir '{}' referenced by '{}': {err}",
                            resolved_gitdir.display(),
                            dot_git.display()
                        ),
                        format!(
                            "ensure the gitdir referenced by '{}' exists and is owned by uid {expected_uid}",
                            dot_git.display()
                        ),
                    )
                })?;
                let gitdir_meta = fs::symlink_metadata(&canonical_gitdir).map_err(|err| {
                    (
                        format!(
                            "cannot inspect resolved gitdir '{}': {err}",
                            canonical_gitdir.display()
                        ),
                        format!(
                            "ensure '{}' is owned by uid {expected_uid}",
                            canonical_gitdir.display()
                        ),
                    )
                })?;
                if !gitdir_meta.is_dir() {
                    return Err((
                        format!(
                            "resolved gitdir '{}' referenced by '{}' is not a directory",
                            canonical_gitdir.display(),
                            dot_git.display()
                        ),
                        format!(
                            "repair '{}' to point at a valid Git administration directory",
                            dot_git.display()
                        ),
                    ));
                }
                check_git_component_uid(
                    &canonical_gitdir,
                    "Git administration directory (from gitfile)",
                    gitdir_meta.uid(),
                    expected_uid,
                    repo_path,
                )?;
                let commondir_file = canonical_gitdir.join("commondir");
                if let Ok(cd_meta) = fs::symlink_metadata(&commondir_file)
                    && cd_meta.is_file()
                    && let Ok(cd_text) = read_small_git_pointer_file(&commondir_file)
                    && let Some(cd_rel) = cd_text
                        .lines()
                        .next()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    let cd_path = if Path::new(cd_rel).is_absolute() {
                        PathBuf::from(cd_rel)
                    } else {
                        canonical_gitdir.join(cd_rel)
                    };
                    if let Ok(canonical_cd) = fs::canonicalize(&cd_path)
                        && let Ok(cd_dir_meta) = fs::symlink_metadata(&canonical_cd)
                    {
                        check_git_component_uid(
                            &canonical_cd,
                            "Git common directory (from gitfile commondir)",
                            cd_dir_meta.uid(),
                            expected_uid,
                            repo_path,
                        )?;
                    }
                }
            } else {
                return Err((
                    format!(
                        "Git administration entry '{}' is neither a directory nor a regular gitfile",
                        dot_git.display()
                    ),
                    format!(
                        "inspect '{}' and ensure it is a valid Git repository",
                        repo_path.display()
                    ),
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Bare repositories have HEAD/objects directly inside `repo_path`.
            for bare_entry in ["HEAD", "objects"] {
                let candidate = repo_path.join(bare_entry);
                if let Ok(entry_meta) = fs::symlink_metadata(&candidate) {
                    check_git_component_uid(
                        &candidate,
                        "bare Git administration entry",
                        entry_meta.uid(),
                        expected_uid,
                        repo_path,
                    )?;
                }
            }
        }
        Err(err) => {
            return Err((
                format!("cannot inspect '{}': {err}", dot_git.display()),
                format!("check permissions on '{}'", repo_path.display()),
            ));
        }
    }

    // Read-only isolated Git probe preserving full capture isolation (`GIT_CONFIG_GLOBAL=/dev/null`,
    // `CAPTURE_OVERRIDES`, `rev-parse` is in `af_source_git::git::SAFE_SUBCOMMANDS`).
    let mut cmd = std::process::Command::new(git_program);
    cmd.env_clear();
    for (key, value) in af_source_git::git::isolated_environment(Path::new("/dev/null")) {
        cmd.env(key, value);
    }
    cmd.current_dir(repo_path)
        .args(af_source_git::git::CAPTURE_OVERRIDES)
        .args(["rev-parse", "--git-dir"]);
    let capture = af_process::run_supervised_captured_bounded_until(
        &mut cmd,
        None,
        Instant::now() + std::time::Duration::from_secs(5),
        af_process::ExitPolicy::KillProcessGroup,
        None,
        16 * 1024,
    );
    if !capture.status.as_ref().is_ok_and(|s| s.success()) || capture.truncation.is_truncated() {
        let stderr_text = String::from_utf8_lossy(&capture.stderr);
        if stderr_text.contains("dubious ownership") {
            return Err((
                format!(
                    "isolated Git (GIT_CONFIG_GLOBAL=/dev/null) rejected '{}' with `dubious ownership`",
                    repo_path.display()
                ),
                format!(
                    "run `chown -R {expected_uid} '{}'` while keeping artifact/patch directories root-owned",
                    repo_path.display()
                ),
            ));
        }
        let detail = super::provider::sanitize_cli_stderr(&capture.stderr)
            .unwrap_or_else(|| "isolated git rev-parse --git-dir failed".into());
        return Err((
            format!(
                "isolated Git rejected admitted repository '{}': {detail}",
                repo_path.display()
            ),
            format!(
                "verify '{}' is a valid Git repository owned by uid {expected_uid} and '{}' is executable",
                repo_path.display(),
                git_program.display()
            ),
        ));
    }
    if let Ok(resolved_out) = std::str::from_utf8(&capture.stdout) {
        let trimmed = resolved_out.trim();
        if !trimmed.is_empty() {
            let discovered = if Path::new(trimmed).is_absolute() {
                PathBuf::from(trimmed)
            } else {
                repo_path.join(trimmed)
            };
            if let Ok(canonical_discovered) = fs::canonicalize(&discovered)
                && let Ok(meta) = fs::symlink_metadata(&canonical_discovered)
            {
                check_git_component_uid(
                    &canonical_discovered,
                    "resolved Git administration directory",
                    meta.uid(),
                    expected_uid,
                    repo_path,
                )?;
            }
        }
    }

    Ok(format!(
        "admitted repository '{}' and its Git administration directory are canonical and match invoking uid {expected_uid}",
        repo_path.display()
    ))
}

fn format_local_git_capture_error(
    operation: &str,
    repository: &Path,
    error: &impl std::fmt::Display,
) -> String {
    let message = error.to_string();
    if message.contains("dubious ownership") {
        let euid = nix::unistd::geteuid().as_raw();
        format!(
            "local Git {operation} capture: {message} (AFL runs Git with GIT_CONFIG_GLOBAL=/dev/null for isolation; ensure admitted repository '{}' and its Git administration directory are owned by uid {euid} (`chown -R`) while keeping artifact/patch directories root-owned; run `af lang doctor` to inspect)",
            repository.display()
        )
    } else {
        format!("local Git {operation} capture: {message}")
    }
}

pub(super) fn verify_program(program: &Path) -> Result<()> {
    verify_program_with_ownership(program, !cfg!(test))
}

fn verify_program_with_ownership(program: &Path, enforce_root_ownership: bool) -> Result<()> {
    canonical(program)?;
    if enforce_root_ownership {
        host::check_root_directories(program)?;
    }
    let metadata = open_regular(program)?.metadata().map_err(io_failure)?;
    if enforce_root_ownership && metadata.uid() != 0 {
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
        let citation = |path: &str, line| af_contracts::task::document::RepositoryCitationV1 {
            path: path.into(),
            line: Some(line),
        };
        let absent = citation("del.txt", 1);
        let past_end = citation("mod.txt", 2);
        let (manifest, failures) = lg
            .report_citations(
                Instant::now() + std::time::Duration::from_secs(30),
                &std::sync::atomic::AtomicBool::new(false),
                &tree_ref,
                &[citation("mod.txt", 1), absent.clone(), past_end.clone()],
            )
            .unwrap();
        assert!(afl_ir::value::is_sha256_digest(&manifest));
        use af_contracts::task::report_domain::{
            ReportCitationFailureReasonV1, ReportCitationFailureV1,
        };
        assert_eq!(
            failures,
            [
                ReportCitationFailureV1 {
                    citation: absent,
                    reason: ReportCitationFailureReasonV1::Absent
                },
                ReportCitationFailureV1 {
                    citation: past_end,
                    reason: ReportCitationFailureReasonV1::LineOutOfRange
                },
            ]
        );
        assert_eq!(
            fs::read_to_string(target.join(quoted_rel)).unwrap(),
            "quoted content\n"
        );
    }

    #[test]
    fn compact_prior_diff_deduplicates_new_files_while_preserving_modifications() {
        let mut files = BTreeMap::new();
        files.insert(
            "design.md".to_owned(),
            "line 1\nline 2\nline 3\n".to_owned(),
        );
        files.insert(
            "existing.rs".to_owned(),
            "fn main() { new(); }\n".to_owned(),
        );
        let raw_diff = concat!(
            "diff --git a/design.md b/design.md\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/design.md\n",
            "@@ -0,0 +1,3 @@\n",
            "+line 1\n",
            "+line 2\n",
            "+line 3\n",
            "diff --git a/existing.rs b/existing.rs\n",
            "--- a/existing.rs\n",
            "+++ b/existing.rs\n",
            "@@ -1 +1 @@\n",
            "-fn main() { old(); }\n",
            "+fn main() { new(); }\n",
        );
        let compacted = compact_prior_diff(raw_diff, &files);
        assert!(
            compacted.contains("new file mode 100644\nnew file: design.md (3 lines, 21 bytes; full content already provided in source_tree.files)"),
            "{compacted}"
        );
        assert!(!compacted.contains("+line 1\n"), "{compacted}");
        assert!(compacted.contains("-fn main() { old(); }\n"), "{compacted}");
        assert!(compacted.contains("+fn main() { new(); }\n"), "{compacted}");
    }

    #[test]
    fn compact_prior_diff_preserves_embedded_diff_text_and_non_100644_modes_and_decodes_quoted_paths()
     {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git_ok = |args: &[&str]| -> Vec<u8> {
            let out = std::process::Command::new("git")
                .current_dir(&repo)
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
        git_ok(&["init", "-q"]);
        fs::write(
            repo.join("mod.txt"),
            "diff --git a/x b/x\n-- /dev/null\nkeep\n",
        )
        .unwrap();
        fs::write(repo.join("typechg_reg_to_link"), "regular\n").unwrap();
        std::os::unix::fs::symlink("mod.txt", repo.join("typechg_link_to_reg")).unwrap();
        git_ok(&["add", "-A"]);
        git_ok(&["commit", "-q", "-m", "base"]);
        let base = String::from_utf8(git_ok(&["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned();

        // 1. Modified file whose hunk contains embedded `diff --git `, `--- /dev/null`, `+++ b/doc.md`.
        fs::write(
            repo.join("mod.txt"),
            "diff --git a/x b/x\n++ b/doc.md\nkeep\n",
        )
        .unwrap();
        // 2. Pure 100644 new file whose body itself contains embedded diff text.
        let doc_body = "# Example\ndiff --git a/x b/x\n--- /dev/null\n+++ b/x\n@@ -0,0 +1 @@\n";
        fs::write(repo.join("doc.md"), doc_body).unwrap();
        // 3. New 100755 executable file.
        let exec_path = repo.join("run.sh");
        fs::write(&exec_path, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&exec_path, fs::Permissions::from_mode(0o755)).unwrap();
        // 4. New 120000 symlink.
        std::os::unix::fs::symlink("doc.md", repo.join("link.md")).unwrap();
        // 5. Type-changes (regular -> symlink AND symlink -> regular).
        fs::remove_file(repo.join("typechg_reg_to_link")).unwrap();
        std::os::unix::fs::symlink("doc.md", repo.join("typechg_reg_to_link")).unwrap();
        fs::remove_file(repo.join("typechg_link_to_reg")).unwrap();
        fs::write(repo.join("typechg_link_to_reg"), "now regular\n").unwrap();
        // 6. Canonical Git-quoted UTF-8, space-containing, quote+space, and no-trailing-newline paths.
        fs::write(repo.join("café.md"), "coffee\n").unwrap();
        fs::write(repo.join("résumé.md"), "cv").unwrap();
        fs::write(repo.join("my file.md"), "spaced\n").unwrap();
        fs::write(repo.join("q \"name\".md"), "quoted\n").unwrap();

        git_ok(&["add", "-A"]);
        git_ok(&["commit", "-q", "-m", "head"]);
        let head = String::from_utf8(git_ok(&["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned();
        let canonical_args = af_connector::canonical_patch_args(&base, &head);
        let raw_diff = String::from_utf8(git_ok(&canonical_args)).unwrap();

        let files = BTreeMap::from([
            (
                "mod.txt".to_owned(),
                "diff --git a/x b/x\n++ b/doc.md\nkeep\n".to_owned(),
            ),
            ("doc.md".to_owned(), doc_body.to_owned()),
            ("run.sh".to_owned(), "#!/bin/sh\necho hi\n".to_owned()),
            ("link.md".to_owned(), "doc.md".to_owned()),
            ("typechg_reg_to_link".to_owned(), "doc.md".to_owned()),
            ("typechg_link_to_reg".to_owned(), "now regular\n".to_owned()),
            ("café.md".to_owned(), "coffee\n".to_owned()),
            ("résumé.md".to_owned(), "cv".to_owned()),
            ("my file.md".to_owned(), "spaced\n".to_owned()),
            ("q \"name\".md".to_owned(), "quoted\n".to_owned()),
        ]);

        let compacted = compact_prior_diff(&raw_diff, &files);

        // Embedded diff inside modification hunk must be preserved byte-for-byte.
        assert!(
            compacted.contains(" diff --git a/x b/x\n--- /dev/null\n+++ b/doc.md\n keep\n"),
            "modification hunk corrupted:\n{compacted}"
        );
        // Pure 100644 new file containing embedded diff text compacts cleanly with zero leftover hunk.
        assert!(
            compacted.contains("new file: doc.md ("),
            "doc.md should be compacted:\n{compacted}"
        );
        assert!(
            !compacted.contains("+# Example\n"),
            "doc.md hunk body should be omitted:\n{compacted}"
        );
        assert!(
            !compacted.contains("+diff --git a/x b/x\n"),
            "embedded diff in doc.md must not leak as phantom section:\n{compacted}"
        );
        // Executable 100755 and symlink 120000 modes must be preserved verbatim.
        assert!(
            compacted.contains("new file mode 100755\n") && compacted.contains("+#!/bin/sh\n"),
            "100755 mode/body must be preserved:\n{compacted}"
        );
        assert!(
            compacted.contains("diff --git a/link.md b/link.md\nnew file mode 120000\n")
                && compacted.contains("+doc.md\n\\ No newline at end of file\n"),
            "120000 symlink mode/target must be preserved:\n{compacted}"
        );
        // Both type-change pairs (regular->symlink and symlink->regular) stay verbatim.
        assert!(
            compacted.contains("deleted file mode 120000\n")
                && compacted.contains("+now regular\n"),
            "symlink->regular type-change must stay verbatim:\n{compacted}"
        );
        assert!(
            compacted.contains("deleted file mode 100644\n")
                && compacted.contains(
                    "diff --git a/typechg_reg_to_link b/typechg_reg_to_link\nnew file mode 120000\n"
                ),
            "regular->symlink type-change must stay verbatim:\n{compacted}"
        );
        // Git-quoted UTF-8, space-delimited, quote+space, and no-EOF-newline 100644 files compact.
        assert!(
            compacted.contains("new file: café.md (1 lines, 7 bytes; full content already provided in source_tree.files)"),
            "UTF-8 quoted path café.md should compact:\n{compacted}"
        );
        assert!(!compacted.contains("+coffee\n"), "{compacted}");
        assert!(
            compacted.contains("new file: résumé.md (1 lines, 2 bytes; full content already provided in source_tree.files)"),
            "UTF-8 quoted no-newline path résumé.md should compact:\n{compacted}"
        );
        assert!(!compacted.contains("+cv\n"), "{compacted}");
        assert!(
            compacted.contains("new file: my file.md (1 lines, 7 bytes; full content already provided in source_tree.files)"),
            "space path with trailing tab should compact:\n{compacted}"
        );
        assert!(!compacted.contains("+spaced\n"), "{compacted}");
        assert!(
            compacted.contains("new file: q \"name\".md (1 lines, 7 bytes; full content already provided in source_tree.files)"),
            "quoted+space path with trailing tab should compact:\n{compacted}"
        );
        assert!(!compacted.contains("+quoted\n"), "{compacted}");

        // Byte mismatch or malformed quoted path must leave the section unchanged byte-for-byte.
        let mismatched = concat!(
            "diff --git a/doc.md b/doc.md\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/doc.md\n",
            "@@ -0,0 +1 @@\n",
            "+different content\n",
        );
        assert_eq!(compact_prior_diff(mismatched, &files), mismatched);

        let bad_quote = concat!(
            "diff --git \"a/bad\\999.md\" \"b/bad\\999.md\"\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ \"b/bad\\999.md\"\n",
            "@@ -0,0 +1 @@\n",
            "+x\n",
        );
        assert_eq!(compact_prior_diff(bad_quote, &files), bad_quote);
    }

    #[test]
    fn mount_resolves_local_git_artifacts_by_media_type_with_origin_attestation() {
        let root = tempfile::tempdir().unwrap();
        let state = State(root.path().to_path_buf());
        let repo_slug = "org/repo";
        let lg = LocalGit {
            state: &state,
            run: "run-custom-mount",
            repository: repo_slug,
            config: Configuration::read_only_git(),
        };
        let diff_bytes = b"diff --git a/design.md b/design.md\n+hello\n";
        let patch_bytes = b"diff --git a/notes.md b/notes.md\n+world\n";
        let diff_ref = lg.artifacts().reference("diff", PATCH, diff_bytes).unwrap();
        let patch_ref = lg
            .artifacts()
            .reference("patch", PATCH, patch_bytes)
            .unwrap();

        // 1. Custom mount names resolve PATCH from diff and patch namespaces.
        assert_eq!(
            lg.mount("design_patch", &ArtifactRef::parse(&diff_ref).unwrap(), true)
                .unwrap()
                .as_deref(),
            Some(diff_bytes.as_slice())
        );
        assert_eq!(
            lg.mount(
                "incremental_patch",
                &ArtifactRef::parse(&patch_ref).unwrap(),
                true
            )
            .unwrap()
            .as_deref(),
            Some(patch_bytes.as_slice())
        );

        // 2. Unattested same-run RepoTree (e.g. benchmark snapshot or missing origin record)
        // MUST fail closed even when its local blob matches digest and size.
        let unattested_tree_bytes = br#"{"schema":"afl/repo-tree@2","kind":"benchmark"}"#;
        let unattested_tree_ref = lg
            .artifacts()
            .reference("tree", TREE, unattested_tree_bytes)
            .unwrap();
        assert!(matches!(
            lg.mount(
                "review_snapshot",
                &ArtifactRef::parse(&unattested_tree_ref).unwrap(),
                true
            ),
            Err(reducer::Error::Connector(
                af_connector::Error::MountUnavailable
            ))
        ));

        // 3. Attested same-run RepoTree mounts cleanly under any custom mount name.
        let tree = OverlayTree {
            schema: "afl/repo-tree@2".into(),
            base_tree_ref: digest(b"pack"),
            base_sha: "1111111111111111111111111111111111111111".into(),
            commit_sha: "2222222222222222222222222222222222222222".into(),
            git_tree_sha: "3333333333333333333333333333333333333333".into(),
            diff_ref: digest(diff_bytes),
            changed_paths: vec!["design.md".into()],
            history_mode: "full".into(),
            shallow_roots: Vec::new(),
            repo_slug: Some(repo_slug.into()),
            origin_issuer: Some(format!("local-git:{repo_slug}")),
        };
        let (tree_ref, _) = lg.artifacts().save_tree(&tree, diff_bytes).unwrap();
        let tree_bytes = encode_tree(&tree).unwrap();
        lg.record_origin_attestation(&tree_ref, &tree).unwrap();
        assert_eq!(
            lg.mount(
                "review_snapshot",
                &ArtifactRef::parse(&tree_ref).unwrap(),
                true
            )
            .unwrap()
            .as_deref(),
            Some(tree_bytes.as_slice())
        );

        // 4. Explicitly delegated RepoTree mounts cleanly in the child run under custom name.
        let child = LocalGit {
            state: &state,
            run: "run-child-mount",
            repository: repo_slug,
            config: Configuration::read_only_git(),
        };
        lg.delegate_origin_to_child(&tree_ref, child.run).unwrap();
        assert_eq!(
            child
                .mount(
                    "delegated_snapshot",
                    &ArtifactRef::parse(&tree_ref).unwrap(),
                    true
                )
                .unwrap()
                .as_deref(),
            Some(tree_bytes.as_slice())
        );

        // 5. Mismatched repository attestation fails closed on both same-run and delegated mounts.
        let wrong_repo = LocalGit {
            state: &state,
            run: lg.run,
            repository: "other/repo",
            config: Configuration::read_only_git(),
        };
        assert!(matches!(
            wrong_repo.mount(
                "review_snapshot",
                &ArtifactRef::parse(&tree_ref).unwrap(),
                true
            ),
            Err(reducer::Error::Connector(
                af_connector::Error::MountUnavailable
            ))
        ));
        let wrong_child_repo = LocalGit {
            state: &state,
            run: child.run,
            repository: "other/repo",
            config: Configuration::read_only_git(),
        };
        assert!(matches!(
            wrong_child_repo.mount(
                "delegated_snapshot",
                &ArtifactRef::parse(&tree_ref).unwrap(),
                true
            ),
            Err(reducer::Error::Connector(
                af_connector::Error::MountUnavailable
            ))
        ));

        // 6. Missing PATCH or absent/undelegated TREE returns clean Ok(None) lookup miss.
        let missing_patch = format!("artifact:{}@{PATCH}:5", digest(b"other"));
        assert_eq!(
            lg.mount(
                "static_patch",
                &ArtifactRef::parse(&missing_patch).unwrap(),
                true
            )
            .unwrap(),
            None
        );
        let missing_tree = format!("artifact:{}@{TREE}:12", digest(b"never-stored"));
        assert_eq!(
            lg.mount(
                "absent_tree",
                &ArtifactRef::parse(&missing_tree).unwrap(),
                true
            )
            .unwrap(),
            None
        );

        let other = LocalGit {
            state: &state,
            run: "run-other",
            repository: repo_slug,
            config: Configuration::read_only_git(),
        };
        assert_eq!(
            other
                .mount("design_patch", &ArtifactRef::parse(&diff_ref).unwrap(), true)
                .unwrap(),
            None
        );
        assert_eq!(
            other
                .mount(
                    "review_snapshot",
                    &ArtifactRef::parse(&tree_ref).unwrap(),
                    true
                )
                .unwrap(),
            None
        );

        // 7. Non-local-git media types exceeding MAX_TREE return Ok(None) for external fallback
        // instead of failing the local_git size limit check.
        let oversized_text_size = MAX_TREE as u64 + 4096;
        let oversized_text = format!(
            "artifact:{}@text/plain:{oversized_text_size}",
            digest(b"large-doc")
        );
        assert_eq!(
            lg.mount(
                "large_notes",
                &ArtifactRef::parse(&oversized_text).unwrap(),
                true
            )
            .unwrap(),
            None
        );
        let oversized_markdown = format!(
            "artifact:{}@text/markdown:{oversized_text_size}",
            digest(b"large-md")
        );
        assert_eq!(
            lg.mount(
                "large_spec",
                &ArtifactRef::parse(&oversized_markdown).unwrap(),
                true
            )
            .unwrap(),
            None
        );

        // 8. Tampered origin record or deleted owner origin fails closed.
        let tree_parsed = ArtifactRef::parse(&tree_ref).unwrap();
        let origin_path = state
            .object(&lg.artifacts().kind("origin"), tree_parsed.digest)
            .unwrap();
        let mut origin_perms = fs::metadata(&origin_path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut origin_perms, 0o600);
        fs::set_permissions(&origin_path, origin_perms).unwrap();
        fs::write(&origin_path, b"not-json").unwrap();
        assert!(matches!(
            lg.mount("review_snapshot", &tree_parsed, true),
            Err(reducer::Error::Connector(
                af_connector::Error::MountUnavailable
            ))
        ));
        assert!(matches!(
            child.mount("delegated_snapshot", &tree_parsed, true),
            Err(reducer::Error::Connector(
                af_connector::Error::MountUnavailable
            ))
        ));

        // 9. Tampered PATCH blob fails closed even under custom mount name.
        let diff_parsed = ArtifactRef::parse(&diff_ref).unwrap();
        let stored_path = state
            .object(&lg.artifacts().kind("diff"), diff_parsed.digest)
            .unwrap();
        let mut perms = fs::metadata(&stored_path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o600);
        fs::set_permissions(&stored_path, perms).unwrap();
        fs::write(&stored_path, vec![b'X'; diff_bytes.len()]).unwrap();
        assert!(matches!(
            lg.mount("design_patch", &diff_parsed, true),
            Err(reducer::Error::Connector(
                af_connector::Error::MountUnavailable
            ))
        ));
    }

    #[test]
    fn lookup_run_artifact_distinguishes_absence_unsupported_media_and_corruption() {
        let root = tempfile::tempdir().unwrap();
        let state = State(root.path().to_path_buf());
        let artifacts = LocalArtifacts {
            state: &state,
            run: "run-lookup-test",
        };
        let patch_bytes = b"diff --git a/a b/a\n+ok\n";
        let patch_ref = artifacts.reference("diff", PATCH, patch_bytes).unwrap();
        let parsed = ArtifactRef::parse(&patch_ref).unwrap();

        // Present valid blob.
        match artifacts.lookup_run_artifact(&parsed).unwrap() {
            RunArtifactLookup::Present(bytes) => assert_eq!(bytes, patch_bytes),
            _ => panic!("expected Present"),
        }

        // Genuinely absent local-git media type.
        let missing_ref = format!("artifact:{}@{PATCH}:10", digest(b"absent-patch"));
        assert!(matches!(
            artifacts
                .lookup_run_artifact(&ArtifactRef::parse(&missing_ref).unwrap())
                .unwrap(),
            RunArtifactLookup::Absent
        ));

        // Unsupported media type.
        let text_ref = format!("artifact:{}@text/plain:10", digest(b"plain-text"));
        assert!(matches!(
            artifacts
                .lookup_run_artifact(&ArtifactRef::parse(&text_ref).unwrap())
                .unwrap(),
            RunArtifactLookup::UnsupportedMedia
        ));

        let stored_path = state
            .object(&artifacts.kind("diff"), parsed.digest)
            .unwrap();
        let root_str = root.path().to_str().unwrap();

        // Digest mismatch fails closed without exposing internal Store path.
        let mut perms = fs::metadata(&stored_path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o600);
        fs::set_permissions(&stored_path, perms).unwrap();
        fs::write(&stored_path, vec![b'Z'; patch_bytes.len()]).unwrap();
        let err = artifacts.lookup_run_artifact(&parsed).err().unwrap();
        assert!(
            !err.message.contains(root_str),
            "leaked path: {}",
            err.message
        );

        // Size mismatch fails closed without exposing internal Store path.
        fs::write(&stored_path, b"short").unwrap();
        let err = artifacts.lookup_run_artifact(&parsed).err().unwrap();
        assert!(
            !err.message.contains(root_str),
            "leaked path: {}",
            err.message
        );

        // Symlink replacement fails closed without exposing internal Store path.
        let outside = root.path().join("outside.patch");
        fs::write(&outside, patch_bytes).unwrap();
        fs::remove_file(&stored_path).unwrap();
        std::os::unix::fs::symlink(&outside, &stored_path).unwrap();
        let err = artifacts.lookup_run_artifact(&parsed).err().unwrap();
        assert!(
            !err.message.contains(root_str),
            "leaked path: {}",
            err.message
        );
    }

    #[test]
    fn check_git_component_uid_reports_separate_guidance_for_dot_git_and_checkout() {
        let repo = Path::new("/srv/repo");
        let dot_git = Path::new("/srv/repo/.git");
        let (checkout_detail, checkout_hint) =
            check_git_component_uid(repo, "admitted repository checkout", 0, 1000, repo)
                .unwrap_err();
        assert!(
            checkout_detail.contains("/srv/repo")
                && checkout_detail.contains("uid 0")
                && checkout_detail.contains("1000")
                && checkout_hint.contains("chown -R 1000 '/srv/repo'"),
            "{checkout_detail} / {checkout_hint}"
        );

        let (git_detail, git_hint) =
            check_git_component_uid(dot_git, "Git administration directory", 0, 1000, repo)
                .unwrap_err();
        assert!(
            git_detail.contains("/srv/repo/.git")
                && git_detail.contains("dubious ownership")
                && git_hint.contains("chown -R 1000 '/srv/repo/.git'")
                && git_hint.contains("root-owned"),
            "{git_detail} / {git_hint}"
        );
    }

    /// A bounded history leaves parents out of the pack. The strict unpack must accept that.
    #[test]
    fn materialize_repo_tree_with_bounded_history() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&source)
                .args([
                    "-c",
                    "user.name=AFL",
                    "-c",
                    "user.email=afl@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        for content in ["first", "second", "third"] {
            fs::write(source.join("note.txt"), content).unwrap();
            git(&["add", "."]);
            git(&["commit", "-q", "-m", content]);
        }
        let state_dir = root.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        let state = State(state_dir);
        let repo_slug = "org/repo";
        let lg = LocalGit {
            state: &state,
            run: "run-bounded-history",
            repository: repo_slug,
            config: Configuration::read_only_git(),
        };
        for (depth, mode) in [(0, "none"), (2, "shallow:2")] {
            let deadline = Instant::now() + std::time::Duration::from_secs(30);
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let (commit, git_tree_sha, shallow_roots, pack) =
                af_source_git::Repo::open(&source, Path::new("/dev/null"))
                    .capture_repo_snapshot(
                        Path::new("/usr/bin/git"),
                        (Some("main"), None),
                        Some(depth),
                        MAX_PACK,
                        deadline,
                        &cancel,
                    )
                    .unwrap();
            let tree = OverlayTree {
                schema: "afl/repo-tree@2".into(),
                base_tree_ref: lg.artifacts().put("pack", &pack).unwrap(),
                base_sha: commit.clone(),
                commit_sha: commit,
                git_tree_sha,
                diff_ref: digest(&[]),
                changed_paths: Vec::new(),
                history_mode: mode.into(),
                shallow_roots,
                repo_slug: Some(repo_slug.into()),
                origin_issuer: Some(format!("local-git:{repo_slug}")),
            };
            let (tree_ref, _) = lg.artifacts().save_tree(&tree, &[]).unwrap();
            lg.record_origin_attestation(&tree_ref, &tree).unwrap();
            let target = root.path().join(mode);
            lg.materialize_repo_tree(&tree_ref, &target, deadline, &cancel)
                .unwrap_or_else(|error| panic!("{mode}: {error}"));
            assert_eq!(
                fs::read_to_string(target.join("note.txt")).unwrap(),
                "third"
            );
        }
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
        let mount = || git.mount("candidate_tree", &reference, false);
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
