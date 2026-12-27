use std::{
    collections::{BTreeMap, BTreeSet},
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
    matches!(operation, CHECKOUT | SEAL | RELEASE | CHECK)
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
        Ok(Overlay::new(
            OverlayScope {
                base_tree_ref: pack,
                base_sha: base,
                changed_paths: self.changed_paths.clone(),
            },
            self.git.clone(),
            scratch.to_owned(),
            BTreeMap::new(),
            [],
        )?)
    }
}

#[derive(Clone, Copy)]
pub(super) struct LocalGit<'a> {
    pub(super) config: &'a Configuration,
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

    pub(super) fn mount(
        &self,
        name: &str,
        reference: &ArtifactRef<'_>,
    ) -> std::result::Result<Option<Vec<u8>>, af_connector::Error> {
        let kind = match (name, reference.media_type) {
            ("candidate_tree", TREE) => "tree",
            ("diff_patch" | "candidate_diff", PATCH) => "diff",
            _ => return Ok(None),
        };
        let unavailable = |_| af_connector::Error::MountUnavailable;
        let path = self
            .state
            .object(&self.artifacts().kind(kind), reference.digest)
            .map_err(unavailable)?;
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && kind == "diff" => {
                return Ok(None);
            }
            Err(_) => return Err(af_connector::Error::MountUnavailable),
            Ok(_) => {}
        }
        let limit = usize::try_from(reference.size)
            .ok()
            .filter(|&limit| limit <= MAX_TREE)
            .ok_or(af_connector::Error::MountUnavailable)?;
        let bytes = read(&path, limit).map_err(unavailable)?;
        if bytes.len() != limit || digest(&bytes) != reference.digest {
            return Err(af_connector::Error::MountUnavailable);
        }
        Ok(Some(bytes))
    }

    fn load_tree(
        &self,
        reference: &str,
    ) -> reducer::Result<(OverlayTree, Vec<u8>, Vec<u8>, Overlay)> {
        let artifacts = self.artifacts();
        let tree: OverlayTree = serde_json::from_slice(
            &artifacts
                .read_reference("tree", TREE, reference)
                .map_err(binding_error)?,
        )
        .map_err(|error| binding_error(refused(error)))?;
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
        let (tree, diff) = overlay.snapshot(
            pack,
            Some((&parent, &diff)),
            Some(patch),
            deadline,
            call.cancellation,
        )?;
        if tree.git_tree_sha == parent.git_tree_sha {
            return Err(reducer::Error::Invalid(
                "AFL implementer patch changes no files",
            ));
        }
        let (tree_ref, _) = self
            .artifacts()
            .save_tree(&tree, &diff)
            .map_err(binding_error)?;
        let patch_ref = self
            .artifacts()
            .reference("patch", PATCH, patch)
            .map_err(binding_error)?;
        Ok((tree_ref, patch_ref))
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
        let tree = OverlayTree {
            schema: "afl-local-tree/1".into(),
            base_tree_ref: pack_id,
            base_sha: base.clone(),
            commit_sha: base.clone(),
            git_tree_sha,
            diff_ref: digest(&[]),
            changed_paths: Vec::new(),
        };
        let (tree_ref, empty_diff_ref) = self
            .artifacts()
            .save_tree(&tree, &[])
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
                let (tree, diff) = overlay.snapshot(
                    pack,
                    Some((&parent, &diff)),
                    Some(&patch),
                    deadline,
                    call.cancellation,
                )?;
                let (tree_ref, diff_ref) = self
                    .artifacts()
                    .save_tree(&tree, &diff)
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
        Ok(overlay.snapshot_repository(pack, &tree, &diff, deadline, call.cancellation)?)
    }

    fn receipt(&self, effect: &EffectRequest) -> Result<PathBuf> {
        self.state
            .object(&self.artifacts().kind("receipt"), &effect.key.effect_id)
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

fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_failure)?;
    if bytes.len() > limit {
        return Err(refused("AFL local artifact exceeds its size limit"));
    }
    Ok(bytes)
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

#[cfg(test)]
mod tests {
    use super::*;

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
