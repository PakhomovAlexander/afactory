//! Resolve declared read-only context before a signed inference turn.

use std::{io::Read, path::Path};

use af_connector::Error;
use afl_ir::value::ArtifactRef;
use serde_json::{Value, json};

use super::{LocalGit, digest, refused};
use crate::lang::lifecycle::open_regular;

pub(super) fn check_artifact_directory(directory: &Path) -> super::Result<()> {
    if !directory.is_absolute()
        || std::fs::canonicalize(directory).map_err(refused)? != *directory
        || !directory.is_dir()
    {
        return Err(refused(
            "AFL inference requires a canonical artifact directory",
        ));
    }
    #[cfg(not(test))]
    crate::lang::lifecycle::host::check_root_directories(&directory.join("artifact"))?;
    Ok(())
}
pub(super) fn prepare(
    directory: Option<&Path>,
    arguments: &mut Value,
    limit: usize,
    local_git: Option<&LocalGit<'_>>,
) -> Result<(), Error> {
    let mut include = Vec::new();
    if let Some(role) = arguments.get("role") {
        include.push(json!(format!(
            "Reviewer role: {}",
            role.as_str().ok_or(Error::InvalidDeclaration)?
        )));
    }
    if let Some(input) = arguments.get("input") {
        include.push(json!(format!("Review input: {input}")));
    }
    let context = &mut arguments["context"];
    include.append(
        context["include"]
            .as_array_mut()
            .ok_or(Error::InvalidDeclaration)?,
    );
    let mounts = context["mounts"]
        .as_object()
        .ok_or(Error::InvalidDeclaration)?;
    let mut remaining = u64::try_from(limit).map_err(|_| Error::MountUnavailable)?;
    for (name, reference) in mounts {
        let reference = ArtifactRef::parse(reference.as_str().ok_or(Error::MountUnavailable)?)
            .ok_or(Error::MountUnavailable)?;
        remaining = remaining
            .checked_sub(reference.size)
            .ok_or(Error::MountUnavailable)?;
        let local = match local_git {
            Some(repository) => repository.mount(name, &reference)?,
            None => None,
        };
        let bytes = match local {
            Some(bytes) => bytes,
            None => read_text_artifact(directory, &reference)?,
        };
        if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
            return Err(Error::MountUnavailable);
        }
        let text = String::from_utf8(bytes).map_err(|_| Error::MountUnavailable)?;
        include.push(json!(format!("Context artifact {name}:\n{text}")));
    }
    context["include"] = Value::Array(include);
    Ok(())
}

fn read_text_artifact(
    directory: Option<&Path>,
    reference: &ArtifactRef<'_>,
) -> Result<Vec<u8>, Error> {
    if !reference.media_type.starts_with("text/") {
        return Err(Error::MountUnavailable);
    }
    let filename = reference
        .digest
        .strip_prefix("sha256:")
        .ok_or(Error::MountUnavailable)?;
    let directory = directory.ok_or(Error::MountUnavailable)?;
    let mut bytes = Vec::new();
    open_regular(&directory.join(filename))
        .map_err(|_| Error::MountUnavailable)?
        .take(reference.size + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::MountUnavailable)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_named_mounts_in_context_order_with_a_shared_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = ("first\n", "second\n");
        let first_id = digest(first.as_bytes());
        let second_id = digest(second.as_bytes());
        let first_path = dir.path().join(&first_id[7..]);
        std::fs::write(&first_path, first).unwrap();
        std::fs::write(dir.path().join(&second_id[7..]), second).unwrap();
        let arguments = json!({
            "role": "Contract reviewer",
            "input": {"focus": "invariants"},
            "context": {
                "include": ["issue title", "checks passed"],
                "mounts": {
                    "z_patch": format!("artifact:{first_id}@text/x-patch:{}", first.len()),
                    "a_requirements": format!("artifact:{second_id}@text/markdown:{}", second.len()),
                }
            }
        });
        let directory = Some(dir.path());
        let limit = first.len() + second.len();
        let mut actual = arguments.clone();
        prepare(directory, &mut actual, limit, None).unwrap();
        assert_eq!(
            actual["context"]["include"],
            json!([
                "Reviewer role: Contract reviewer",
                "Review input: {\"focus\":\"invariants\"}",
                "issue title",
                "checks passed",
                "Context artifact z_patch:\nfirst\n",
                "Context artifact a_requirements:\nsecond\n",
            ])
        );
        assert_eq!(actual["context"]["mounts"], arguments["context"]["mounts"]);
        assert!(matches!(
            prepare(directory, &mut arguments.clone(), limit - 1, None),
            Err(Error::MountUnavailable)
        ));
        assert!(matches!(
            prepare(None, &mut arguments.clone(), limit, None),
            Err(Error::MountUnavailable)
        ));
        std::fs::write(first_path, "wrong\n").unwrap();
        assert!(matches!(
            prepare(directory, &mut arguments.clone(), limit, None),
            Err(Error::MountUnavailable)
        ));
    }
}
