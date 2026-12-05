use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use crate::{Object, values};

use super::{StepResult, denied};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CumulativeDiff {
    schema: DiffSchema,
    repo: String,
    base_sha: String,
    head_sha: String,
    base: BTreeMap<String, String>,
    head: BTreeMap<String, String>,
}

#[derive(Deserialize)]
enum DiffSchema {
    #[serde(rename = "afl/sim-cumulative-diff@1")]
    V1,
}

pub(super) fn checked_paths(fixtures: Option<&Object>, args: &Object) -> StepResult<Vec<String>> {
    let missing = || {
        denied(
            "E0401",
            "signed path policy requires a verified cumulative diff",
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
    let DiffSchema::V1 = diff.schema;
    for (key, expected) in [
        ("repo", diff.repo),
        ("base_sha", diff.base_sha),
        ("head_sha", diff.head_sha),
    ] {
        if args.get(key).and_then(Value::as_str) != Some(expected.as_str()) {
            return Err(denied("E0401", format!("cumulative diff {key} mismatch")));
        }
    }
    for (path, digest) in diff.base.iter().chain(&diff.head) {
        if path.contains(['\\', '\0'])
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
            || !values::digest(digest)
        {
            return Err(denied("E0401", "invalid cumulative diff tree entry"));
        }
    }
    let paths: BTreeSet<_> = diff.base.keys().chain(diff.head.keys()).collect();
    Ok(paths
        .into_iter()
        .filter(|path| diff.base.get(*path) != diff.head.get(*path))
        .cloned()
        .collect())
}
