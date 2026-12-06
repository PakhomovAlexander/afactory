use std::collections::{BTreeMap, BTreeSet};

use afl_ir::trust::VerifiedTrust;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::Object;

use super::{StepResult, denied};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CumulativeDiff {
    schema: DiffSchema,
    repo: String,
    base_sha: String,
    head_sha: String,
    objects: BTreeMap<String, GitObject>,
}

#[derive(Deserialize)]
enum DiffSchema {
    #[serde(rename = "afl/sim-cumulative-diff@2")]
    V2,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitObject {
    kind: Kind,
    data: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Commit,
    Tree,
    Blob,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
        }
    }
}

pub(crate) fn validate_fixtures(fixtures: &Object) -> crate::Result<()> {
    for (digest, fixture) in fixtures {
        if !digest.starts_with("sha256:") || !afl_ir::valid_git_sha(digest) {
            return Err(crate::fail("E0801", "invalid cumulative diff digest key"));
        }
        let diff = CumulativeDiff::deserialize(fixture)
            .map_err(|error| crate::fail("E0801", format!("invalid cumulative diff: {error}")))?;
        if !afl_ir::valid_git_sha(&diff.base_sha)
            || !afl_ir::valid_git_sha(&diff.head_sha)
            || diff.objects.len() > MAX_ENTRIES
            || diff.objects.iter().any(|(id, object)| {
                !afl_ir::valid_git_sha(id)
                    || !object
                        .data
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            })
        {
            return Err(crate::fail(
                "E0801",
                "invalid cumulative diff Git object fixture",
            ));
        }
    }
    Ok(())
}

pub(super) fn checked_paths(
    trust: &VerifiedTrust,
    fixtures: Option<&Object>,
    args: &Object,
) -> StepResult<Vec<String>> {
    let field = |key| args.get(key).and_then(Value::as_str);
    let baseline = || {
        denied(
            "E0401",
            "missing or mismatched authenticated repository capture",
        )
    };
    let repo = field("repo").ok_or_else(baseline)?;
    let base_ref = format!("refs/heads/{}", field("base_branch").ok_or_else(baseline)?);
    let base_sha = field("base_sha").ok_or_else(baseline)?;
    let head_sha = field("head_sha").ok_or_else(baseline)?;
    if !trust.has_repository_capture(repo, &base_ref, base_sha, head_sha) {
        return Err(baseline());
    }
    let missing = || {
        denied(
            "E0401",
            "signed mutation requires a verified cumulative diff",
        )
    };
    let digest = args
        .get("diff_digest")
        .and_then(Value::as_str)
        .ok_or_else(missing)?;
    let fixture = fixtures
        .and_then(|fixtures| fixtures.get(digest))
        .ok_or_else(missing)?;
    let bytes = afl_ir::binding::canonical(fixture).map_err(|detail| denied("E0401", detail))?;
    if afl_ir::source_digest(&bytes) != digest {
        return Err(denied("E0401", "cumulative diff digest mismatch"));
    }
    let diff = CumulativeDiff::deserialize(fixture)
        .map_err(|error| denied("E0401", format!("invalid cumulative diff: {error}")))?;
    let DiffSchema::V2 = diff.schema;
    for (key, expected) in [
        ("repo", &diff.repo),
        ("base_sha", &diff.base_sha),
        ("head_sha", &diff.head_sha),
    ] {
        if args.get(key).and_then(Value::as_str) != Some(expected.as_str()) {
            return Err(denied("E0401", format!("cumulative diff {key} mismatch")));
        }
    }
    diff.changed_paths()
        .map_err(|detail| denied("E0401", detail))
}

type Checked<T> = Result<T, &'static str>;
type TreeEntries = BTreeMap<String, (&'static str, String)>;
const MAX_ENTRIES: usize = 10_000;

impl CumulativeDiff {
    fn changed_paths(self) -> Checked<Vec<String>> {
        let algorithm = if self.base_sha.starts_with("sha1:") {
            "sha1"
        } else {
            "sha256"
        };
        if self.objects.len() > MAX_ENTRIES {
            return Err("cumulative diff contains too many Git objects");
        }
        let mut objects = BTreeMap::new();
        for (oid, object) in self.objects {
            let data = URL_SAFE_NO_PAD
                .decode(object.data)
                .map_err(|_| "invalid Git object encoding")?;
            let header = format!("{} {}\0", object.kind.name(), data.len());
            let actual = if algorithm == "sha1" {
                let mut hasher = sha1_checked::Sha1::new();
                hasher.update(header.as_bytes());
                hasher.update(&data);
                let result = hasher.try_finalize();
                if result.has_collision() {
                    return Err("collision detected in Git object");
                }
                format!("sha1:{:x}", result.hash())
            } else {
                let mut hasher = Sha256::new();
                hasher.update(header.as_bytes());
                hasher.update(&data);
                format!("sha256:{:x}", hasher.finalize())
            };
            if actual != oid {
                return Err("Git object digest mismatch");
            }
            objects.insert(oid, (object.kind, data));
        }
        let objects = GitObjects { algorithm, objects };
        let base = objects.entries(&self.base_sha)?;
        let head = objects.entries(&self.head_sha)?;
        let paths: BTreeSet<_> = base.keys().chain(head.keys()).collect();
        Ok(paths
            .into_iter()
            .filter(|path| base.get(*path) != head.get(*path))
            .cloned()
            .collect())
    }
}

struct GitObjects {
    algorithm: &'static str,
    objects: BTreeMap<String, (Kind, Vec<u8>)>,
}

impl GitObjects {
    fn data(&self, oid: &str, kind: Kind) -> Checked<&[u8]> {
        self.objects
            .get(oid)
            .filter(|(actual, _)| *actual == kind)
            .map(|(_, data)| data.as_slice())
            .ok_or("missing Git object or unexpected object kind")
    }

    fn entries(&self, commit: &str) -> Checked<TreeEntries> {
        let data = self.data(commit, Kind::Commit)?;
        let tree = data
            .split(|byte| *byte == b'\n')
            .next()
            .and_then(|line| line.strip_prefix(b"tree "))
            .and_then(|oid| std::str::from_utf8(oid).ok())
            .ok_or("invalid Git commit tree header")?;
        let mut entries = BTreeMap::new();
        let mut remaining = MAX_ENTRIES;
        self.walk(
            &format!("{}:{tree}", self.algorithm),
            "",
            &mut entries,
            &mut remaining,
        )?;
        Ok(entries)
    }

    fn walk(
        &self,
        oid: &str,
        prefix: &str,
        entries: &mut TreeEntries,
        remaining: &mut usize,
    ) -> Checked<()> {
        let oid_len = if self.algorithm == "sha1" { 20 } else { 32 };
        let mut tree = self.data(oid, Kind::Tree)?;
        let mut names = BTreeSet::new();
        while !tree.is_empty() {
            *remaining = remaining
                .checked_sub(1)
                .ok_or("cumulative diff tree is too large")?;
            let end = tree
                .iter()
                .position(|&byte| byte == 0)
                .ok_or("invalid Git tree entry")?;
            let (hash, rest) = tree[end + 1..]
                .split_at_checked(oid_len)
                .ok_or("invalid Git tree object ID")?;
            let (mode, name) = std::str::from_utf8(&tree[..end])
                .ok()
                .and_then(|entry| entry.split_once(' '))
                .ok_or("invalid Git tree entry")?;
            if matches!(name, "" | "." | "..") || name.contains(['/', '\\']) || !names.insert(name)
            {
                return Err("invalid or ambiguous Git tree path");
            }
            let path = format!("{prefix}{name}");
            if path.len() > 4096 {
                return Err("cumulative diff Git tree path is too long");
            }
            use std::fmt::Write as _;
            let mut child = format!("{}:", self.algorithm);
            for byte in hash {
                write!(child, "{byte:02x}").expect("write to String");
            }
            let mode = match mode {
                "40000" => {
                    if path.bytes().filter(|&byte| byte == b'/').count() >= 63 {
                        return Err("cumulative diff Git tree is too deep");
                    }
                    self.walk(&child, &format!("{path}/"), entries, remaining)?;
                    tree = rest;
                    continue;
                }
                "100644" => "100644",
                "100755" => "100755",
                "120000" => "120000",
                _ => return Err("unsupported Git tree entry mode"),
            };
            self.data(&child, Kind::Blob)?;
            entries.insert(path, (mode, child));
            tree = rest;
        }
        Ok(())
    }
}
