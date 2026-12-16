use super::{Error, Result, digest};
use af_process::{ExitPolicy, run_supervised_captured_bounded, sanitized_path};
use afl_ir::value::{ArtifactRef, is_sha256_digest};
use serde::{Deserialize, Serialize};
use std::{path::Path, process::Command, time::Duration};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    pub repository: String,
    pub base_branch: String,
    pub base_sha: String,
    pub head_sha: String,
}

impl Subject {
    pub(super) fn check(&self) -> Result<()> {
        let slug_part = |value: &str| {
            !value.is_empty()
                && !matches!(value, "." | "..")
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        let branch = &self.base_branch;
        if !self
            .repository
            .split_once('/')
            .is_some_and(|(owner, repo)| slug_part(owner) && slug_part(repo))
            || branch == "@"
            || branch.starts_with('-')
            || branch.ends_with('.')
            || branch.contains("..")
            || branch.contains("@{")
            || branch
                .split('/')
                .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
            || branch
                .bytes()
                .any(|b| !b.is_ascii_graphic() || b"~^:?*[\\".contains(&b))
            || !oid(&self.base_sha)
            || !oid(&self.head_sha)
            || self.base_sha.len() != self.head_sha.len()
            || self.base_sha == self.head_sha
        {
            return Err(Error::Invalid("repository, branch or commit identity"));
        }
        Ok(())
    }
}

pub(crate) fn oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && value.bytes().any(|b| b != b'0')
}

/// Use the same SHA-1 spelling in the live consumer and source replay.
pub fn publication_oid(value: &str) -> &str {
    value
        .strip_prefix("sha1:")
        .filter(|_| afl_ir::valid_git_sha(value))
        .unwrap_or(value)
}

pub const LOCAL_TREE_MEDIA_TYPE: &str = "application/vnd.afl.local-tree+json";

pub(super) fn local_tree_reference(value: &str) -> bool {
    ArtifactRef::parse(value).is_some_and(|reference| {
        reference.media_type == LOCAL_TREE_MEDIA_TYPE
            && is_sha256_digest(reference.digest)
            && (1..=af_connector::MAX_DIFF as u64).contains(&reference.size)
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitEvidence {
    pub tree_sha: String,
    pub diff_digest: String,
    pub changed_paths: Vec<String>,
}

/// Uses the complete binary patch and NUL-delimited path list of two full
/// commit identities. The merge-base must be the approved original base.
pub fn inspect_diff(repo: &Path, subject: &Subject) -> Result<(GitEvidence, Vec<u8>)> {
    subject.check()?;
    let base = subject.base_sha.as_str();
    let head = subject.head_sha.as_str();
    if git(repo, &["merge-base", base, head])? != format!("{base}\n").as_bytes() {
        return Err(Error::Invalid("original base is not an ancestor of head"));
    }
    // The ^{commit} comparison rejects full object IDs for tags or trees.
    for commit in [base, head] {
        let resolved = git(
            repo,
            &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
        )?;
        if resolved != format!("{commit}\n").as_bytes() {
            return Err(Error::Invalid("expected exact commit object"));
        }
    }
    let tree = git(
        repo,
        &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
    )?;
    let tree = std::str::from_utf8(&tree).map_err(|_| Error::Git)?;
    let tree_sha = tree
        .strip_suffix('\n')
        .filter(|value| oid(value))
        .ok_or(Error::Git)?;
    let paths = git(
        repo,
        &[
            "diff-tree",
            "--no-commit-id",
            "-r",
            "--no-renames",
            "--name-only",
            "-z",
            base,
            head,
            "--",
        ],
    )?;
    let paths = paths
        .strip_suffix(b"\0")
        .ok_or(Error::Invalid("empty cumulative diff"))?;
    let mut changed_paths: Vec<_> = paths
        .split(|b| *b == 0)
        .map(af_contracts::encode_path)
        .collect();
    changed_paths.sort_unstable();
    if changed_paths.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(Error::Invalid("duplicate cumulative diff path"));
    }
    let patch = git(repo, &af_connector::canonical_patch_args(base, head))?;
    if patch.is_empty() {
        return Err(Error::Invalid("empty cumulative diff"));
    }
    Ok((
        GitEvidence {
            tree_sha: tree_sha.into(),
            diff_digest: digest(&patch),
            changed_paths,
        },
        patch,
    ))
}

pub(super) struct GitArtifacts {
    pub tree: String,
    pub patch: String,
}

impl GitArtifacts {
    pub fn read(
        repo: &Path,
        evidence: &GitEvidence,
        patch: &[u8],
        local_tree_ref: Option<&str>,
    ) -> Result<Self> {
        let tree = if let Some(reference) = local_tree_ref {
            if !local_tree_reference(reference) {
                return Err(Error::Invalid("local snapshot reference"));
            }
            reference.to_owned()
        } else {
            let tree = git(repo, &["cat-file", "tree", &evidence.tree_sha])?;
            ArtifactRef {
                digest: &digest(&tree),
                media_type: "application/vnd.af.tree",
                size: tree.len() as u64,
            }
            .to_string()
        };
        Ok(Self {
            tree,
            patch: ArtifactRef {
                digest: &evidence.diff_digest,
                media_type: "text/x-patch",
                size: patch.len() as u64,
            }
            .to_string(),
        })
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("PATH", sanitized_path())
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "core.quotePath=true",
            "-c",
            "core.attributesFile=/dev/null",
        ])
        .args(args);
    let output = run_supervised_captured_bounded(
        &mut command,
        None,
        Duration::from_secs(30),
        ExitPolicy::KillProcessGroup,
        None,
        32 * 1024 * 1024,
    );
    if !output.status.is_ok_and(|status| status.success())
        || output.stderr_held
        || output.truncation.is_truncated()
    {
        return Err(Error::Git);
    }
    Ok(output.stdout)
}
