use super::*;

/// The private Git objects and the exact, separately mounted benchmark input.
pub struct BenchmarkTree {
    overlay: Overlay,
    directory: TempDir,
    worktree: PathBuf,
    tree: String,
    commit: String,
    changed_paths: Vec<String>,
    canonical_diff: Vec<u8>,
}

/// A branch resolved by the host and materialized from its immutable Git objects.
pub struct BenchmarkBaseline {
    _directory: TempDir,
    worktree: PathBuf,
    commit: String,
    tree_bytes: Vec<u8>,
}

impl BenchmarkBaseline {
    pub fn prepare(
        git: PathBuf,
        scratch: PathBuf,
        commit: String,
        expected_tree: &str,
        pack: Vec<u8>,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<Self, Error> {
        let overlay = Overlay::new(
            OverlayScope {
                base_tree_ref: digest(&pack),
                base_sha: commit,
                changed_paths: BTreeSet::new(),
            },
            git,
            scratch,
            BTreeMap::new(),
            [],
        )?;
        Self::prepare_overlay(overlay, expected_tree, pack, deadline, cancellation)
    }

    pub(super) fn prepare_overlay(
        overlay: Overlay,
        expected_tree: &str,
        pack: Vec<u8>,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<Self, Error> {
        let overlay = overlay.with_shallow_base();
        let run = Run {
            overlay: &overlay,
            deadline,
            cancellation,
        };
        let repository = run.unpack(pack)?;
        // Gitlinks require an external checkout and cannot represent measured bytes.
        // Keep names opaque so the baseline preserves Git's lossless path spelling.
        let index = repository.git(&["ls-files", "--stage", "-z"], None)?;
        if nul_fields(&index)?.any(|entry| entry.starts_with(b"160000 "))
            || oid(&repository.git(&["write-tree"], None)?)? != expected_tree
        {
            return Err(Error::InvalidResult);
        }
        let tree_bytes = repository.git(&["cat-file", "tree", expected_tree], None)?;
        let worktree = repository.materialize_index()?;
        Ok(Self {
            _directory: repository.directory,
            worktree,
            commit: overlay.scope.base_sha,
            tree_bytes,
        })
    }

    pub fn worktree(&self) -> &std::path::Path {
        &self.worktree
    }

    pub fn commit(&self) -> &str {
        &self.commit
    }

    pub fn verify_result(&self, commit: &str, tree_bytes: &[u8]) -> Result<(), Error> {
        if commit != self.commit || tree_bytes != self.tree_bytes {
            return Err(Error::InvalidResult);
        }
        Ok(())
    }
}

pub struct BenchmarkInput<'a> {
    pub base: &'a str,
    pub pack: Vec<u8>,
    pub prior_diff: Option<&'a [u8]>,
    pub patch: &'a [u8],
}

impl BenchmarkTree {
    pub fn prepare(
        git: PathBuf,
        scratch: PathBuf,
        origin: String,
        input: BenchmarkInput<'_>,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<Self, Error> {
        let overlay = Overlay::new(
            OverlayScope {
                base_tree_ref: digest(&input.pack),
                base_sha: origin,
                changed_paths: BTreeSet::new(),
            },
            git,
            scratch,
            BTreeMap::new(),
            [],
        )?;
        Self::prepare_overlay(overlay, input, deadline, cancellation)
    }

    pub(super) fn prepare_overlay(
        overlay: Overlay,
        input: BenchmarkInput<'_>,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<Self, Error> {
        let BenchmarkInput {
            base,
            pack,
            prior_diff,
            patch,
        } = input;
        if !is_oid(base) {
            return Err(Error::InvalidArguments);
        }
        let overlay = overlay.with_shallow_base();
        let run = Run {
            overlay: &overlay,
            deadline,
            cancellation,
        };
        let repository = run.unpack_selected(pack, prior_diff.is_none().then_some(base))?;
        if let Some(prior_diff) = prior_diff {
            // The private index starts at the admitted origin. Reconstruct the
            // predecessor there and check the identity before applying this trial.
            repository.apply_benchmark_patch(prior_diff)?;
            if repository.benchmark_commit(&repository.write_tree()?)? != base {
                return Err(Error::InvalidResult);
            }
        } else {
            repository.git(&["read-tree", base], None)?;
        }
        repository.apply_benchmark_patch(patch)?;
        let tree = repository.write_tree()?;
        // Disabling rename detection gives both endpoints as deletion and addition.
        let names = repository.git(
            &[
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                &overlay.scope.base_sha,
                &tree,
                "--",
            ],
            None,
        )?;
        let mut changed_paths = BTreeSet::new();
        for name in nul_fields(&names)? {
            let path = std::str::from_utf8(name).map_err(|_| Error::InvalidResult)?;
            if !valid_path(path) {
                return Err(Error::InvalidResult);
            }
            changed_paths.insert(path.to_owned());
        }
        let canonical_diff = repository.canonical_diff(&tree)?;
        let commit = repository.benchmark_commit(&tree)?;
        let worktree = repository.materialize_index()?;
        Ok(Self {
            directory: repository.directory,
            overlay,
            worktree,
            tree,
            commit,
            canonical_diff,
            changed_paths: changed_paths.into_iter().collect(),
        })
    }

    pub fn worktree(&self) -> &std::path::Path {
        &self.worktree
    }

    pub fn commit(&self) -> &str {
        &self.commit
    }

    pub fn cumulative_diff(&self) -> &[u8] {
        &self.canonical_diff
    }

    /// Describe the immutable candidate prepared for measurement.
    pub fn snapshot(&self) -> OverlayTree {
        OverlayTree {
            schema: "afl/repo-tree@2".into(),
            base_tree_ref: self.overlay.scope.base_tree_ref.clone(),
            base_sha: self.overlay.scope.base_sha.clone(),
            commit_sha: self.commit.clone(),
            git_tree_sha: self.tree.clone(),
            diff_ref: digest(&self.canonical_diff),
            changed_paths: self.changed_paths.clone(),
            history_mode: "full".into(),
            shallow_roots: Vec::new(),
            repo_slug: None,
            origin_issuer: None,
        }
    }

    /// Resolve the returned commit and independently replay the cumulative diff on the
    /// origin index. Both must identify the tree materialized for measurement.
    pub fn verify_result(
        self,
        commit: &str,
        diff: &[u8],
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> Result<(OverlayTree, Vec<u8>), Error> {
        let snapshot = self.snapshot();
        let run = Run {
            overlay: &self.overlay,
            deadline,
            cancellation,
        };
        let repository = Repository {
            run: &run,
            directory: self.directory,
        };
        if commit != self.commit || repository.commit_tree_oid(commit)? != self.tree {
            return Err(Error::InvalidResult);
        }
        repository.git(&["read-tree", &self.overlay.scope.base_sha], None)?;
        repository.apply_benchmark_patch(diff)?;
        if repository.write_tree()? != self.tree {
            return Err(Error::InvalidResult);
        }
        Ok((snapshot, self.canonical_diff))
    }
}

impl Repository<'_> {
    fn commit_tree_oid(&self, commit: &str) -> Result<String, Error> {
        oid(&self.git(
            &[
                "rev-parse",
                "--verify",
                &format!("{commit}^{{commit}}^{{tree}}"),
            ],
            None,
        )?)
    }

    fn benchmark_commit(&self, tree: &str) -> Result<String, Error> {
        let origin = &self.run.overlay.scope.base_sha;
        if self.commit_tree_oid(origin)? == tree {
            return Ok(origin.clone());
        }
        self.sealed_commit(tree)
    }

    fn apply_benchmark_patch(&self, patch: &[u8]) -> Result<(), Error> {
        if patch.is_empty() {
            return Ok(());
        }
        let prefix = if patch.starts_with(b"diff --git ") {
            "-p1"
        } else {
            "-p0"
        };
        self.git(
            &[
                "apply",
                "--cached",
                "--binary",
                "--whitespace=nowarn",
                prefix,
                "-",
            ],
            Some(patch.to_vec()),
        )?;
        Ok(())
    }
}
