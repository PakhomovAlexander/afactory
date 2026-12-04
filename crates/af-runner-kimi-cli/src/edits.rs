//! Prompt-mode transport for host-mediated edits to an admitted source checkout.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use af_contracts::path::{decode_path, encode_path, is_valid_repo_path};
use af_runner::task::{WORKER_REPLY_FORMAT, WorkerContract, WorkerRequest};
use af_source_git::task::{SOURCE_TREE_V1, SourceTree, read_snapshot};
use af_source_git::{EntryKind, Manifest, digest_bytes, git_refuses_path};
use af_store::Cas;
use rustix::fs::{
    AtFlags, CWD, Mode, OFlags, fstat, linkat, open, openat, renameat, statat, unlinkat,
};
use rustix::io::Errno;
use serde::Deserialize;

const MAX_FILE_BYTES: u64 = 16 * 1024;
const MAX_CONTEXT_BYTES: usize = 64 * 1024;
const MAX_EDITS: usize = 32;
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

const INSTRUCTIONS: &str = r#"Propose source edits and the typed Worker reply in one JSON object:
{"changes":[{"path":"docs/example.md","before":null,"text":"new content"}],"reply":{"schema":"af.worker-reply/1","outputs":{"PORT":[PAYLOAD]}}}
Use the supplied source paths and text. For an existing file, set before to its supplied digest.
Use null before to create a file in an existing directory and null text to delete an existing file.
Use complete UTF-8 file contents and at most 32 changes. The host applies the edits. Return the
declared model output ports only in reply. The host creates the candidate.

Worker request:
"#;

pub(super) struct SourceEdits {
    workdir: PathBuf,
    root: OwnedFd,
    shown: BTreeMap<String, (String, EntryKind)>,
    manifest: Manifest,
    contract: WorkerContract,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditReply {
    changes: Vec<Edit>,
    reply: Box<serde_json::value::RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    path: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    before: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    text: Option<String>,
}

struct CheckedEdit {
    directory: OwnedFd,
    name: String,
    existing: bool,
    replacement: Option<tempfile::NamedTempFile>,
}

impl SourceEdits {
    pub(super) fn prepare(
        cas: &Cas,
        workdir: &Path,
        input: &str,
    ) -> Result<(Self, String), String> {
        if input.len() > crate::MAX_REQUEST_BYTES {
            return Err("Kimi source request exceeds the CLI byte bound".into());
        }
        let request: WorkerRequest = serde_json::from_str(input).map_err(|e| e.to_string())?;
        if request.schema != "af.worker-request/1" || request.reply_format != WORKER_REPLY_FORMAT {
            return Err("Kimi source edits require an admitted typed Worker request".into());
        }
        let Some([source]) = request.inputs.get("source").map(Vec::as_slice) else {
            return Err("Kimi source edits require one admitted SourceTree input".into());
        };
        let source_tree: SourceTree =
            serde_json::from_value(source.payload.clone()).map_err(|e| e.to_string())?;
        if source.artifact_type != SOURCE_TREE_V1
            || source.snapshot_id.as_ref() != Some(&source_tree.snapshot_id)
        {
            return Err("Kimi source input disagrees with its Snapshot".into());
        }
        let (_, manifest) = read_snapshot(cas, &source_tree.snapshot_id)?;
        let contract = WorkerContract::capture(cas, serde_json::json!({}), request.output_schemas)?;
        let root = open(workdir, DIR_FLAGS, Mode::empty()).map_err(|e| e.to_string())?;

        let mut prompt = format!("{INSTRUCTIONS}{input}\n\nSource files (JSON lines):\n");
        if prompt.len() > crate::MAX_REQUEST_BYTES {
            return Err("Kimi source prompt exceeds the CLI byte bound".into());
        }
        let mut shown = BTreeMap::new();
        let limit = (prompt.len() + MAX_CONTEXT_BYTES).min(crate::MAX_REQUEST_BYTES);
        // Prefer paths named by the Task, then files whose names match its words. The manifest
        // and blob bounds keep the prompt deterministic, with no search tools in the CLI.
        let words: BTreeSet<_> = input
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| word.len() >= 4)
            .map(str::to_ascii_lowercase)
            .collect();
        let mut files: Vec<_> = manifest
            .entries
            .iter()
            .filter(|entry| {
                entry.kind != EntryKind::Symlink
                    && entry.size <= MAX_FILE_BYTES
                    && !entry.path.contains('%')
                    && !entry.path.contains('\\')
            })
            .collect();
        files.sort_by_cached_key(|entry| {
            let path = entry.path.to_ascii_lowercase();
            let name = path.rsplit('/').next().unwrap_or(&path);
            let matches = name
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|word| words.contains(*word))
                .count();
            (
                std::cmp::Reverse(input.contains(&entry.path)),
                std::cmp::Reverse(matches),
            )
        });
        for entry in files {
            if prompt.len() >= limit || entry.size as usize > limit - prompt.len() {
                continue;
            }
            let bytes = cas
                .get_bounded(&entry.content, MAX_FILE_BYTES)
                .map_err(|e| e.to_string())?;
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let line =
                serde_json::json!({"path": entry.path, "before": entry.content, "text": text})
                    .to_string();
            if line.len() < limit - prompt.len() {
                prompt.push_str(&line);
                prompt.push('\n');
                shown.insert(entry.path.clone(), (entry.content.clone(), entry.kind));
            }
        }
        Ok((
            Self {
                workdir: workdir.into(),
                root,
                shown,
                manifest,
                contract,
            },
            prompt,
        ))
    }

    pub(super) fn apply(
        self,
        bytes: &[u8],
        check_live: impl Fn() -> Result<(), String>,
    ) -> Result<Vec<u8>, String> {
        let EditReply { changes, reply } =
            serde_json::from_slice(bytes).map_err(|_| "Invalid Kimi source-edit response")?;
        let reply = reply.get().as_bytes();
        self.contract.validate_reply(reply)?;
        if changes.is_empty() || changes.len() > MAX_EDITS {
            return Err("Kimi source-edit response requires one to 32 changes".into());
        }
        check_live()?;
        let current = open(&self.workdir, DIR_FLAGS, Mode::empty()).map_err(|e| e.to_string())?;
        let identity = |fd: &OwnedFd| {
            fstat(fd)
                .map(|s| (s.st_dev, s.st_ino))
                .map_err(|e| e.to_string())
        };
        if identity(&current)? != identity(&self.root)? {
            return Err("Kimi source workspace changed during invocation".into());
        }
        let staging =
            tempfile::tempdir_in(self.workdir.parent().ok_or("Missing workspace parent")?)
                .map_err(|e| e.to_string())?;
        let mut seen = BTreeSet::new();
        let mut checked = Vec::new();
        for edit in changes {
            check_live()?;
            if !seen.insert(edit.path.clone()) {
                return Err("Kimi source-edit response repeats a path".into());
            }
            checked.push(self.check_edit(edit, staging.path())?);
        }
        check_live()?;
        // Every path and preimage is checked before any edit is applied. Errors during application
        // fail the Attempt, whose private tree then drops without supplying a candidate.
        for edit in checked {
            edit.apply()
                .map_err(|e| format!("Cannot apply Kimi source edit: {e}"))?;
        }
        Ok(reply.to_vec())
    }

    fn check_edit(&self, edit: Edit, staging: &Path) -> Result<CheckedEdit, String> {
        let raw = decode_path(&edit.path);
        if !is_valid_repo_path(&edit.path)
            || edit.path.contains(['%', '\\'])
            || encode_path(&raw) != edit.path
            || git_refuses_path(&raw, EntryKind::File)
            || edit.path.len() > 1024
        {
            return Err("Kimi source edit has an invalid repository path".into());
        }
        let (parent, name) = edit.path.rsplit_once('/').unwrap_or(("", &edit.path));
        if !parent.is_empty() {
            let prefix = format!("{parent}/");
            let index = self.manifest.entries.partition_point(|e| e.path < prefix);
            if !self
                .manifest
                .entries
                .get(index)
                .is_some_and(|e| e.path.starts_with(&prefix))
            {
                return Err(
                    "Kimi source edit must use a directory in the admitted Snapshot".into(),
                );
            }
        }
        let directory = openat(&self.root, ".", DIR_FLAGS, Mode::empty())
            .and_then(|fd| {
                parent
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .try_fold(fd, |fd, part| openat(fd, part, DIR_FLAGS, Mode::empty()))
            })
            .map_err(|e| format!("Cannot open Kimi source edit directory: {e}"))?;

        let kind = match edit.before {
            Some(expected) => {
                let Some((digest, kind)) = self.shown.get(&edit.path) else {
                    return Err("Kimi source edit must name a presented source file".into());
                };
                if &expected != digest {
                    return Err("Kimi source edit has a stale source digest".into());
                }
                let fd = openat(
                    &directory,
                    name,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| format!("Cannot open Kimi source preimage: {e}"))?;
                let file = File::from(fd);
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                let executable = metadata.permissions().mode() & 0o100 != 0;
                if !metadata.is_file() || executable != (*kind == EntryKind::Executable) {
                    return Err("Kimi source edit has a stale source file type".into());
                }
                let mut bytes = Vec::new();
                file.take(MAX_FILE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| e.to_string())?;
                if bytes.len() as u64 > MAX_FILE_BYTES || digest_bytes(&bytes) != expected {
                    return Err("Kimi source edit has a stale source preimage".into());
                }
                Some(*kind)
            }
            None => {
                if self
                    .manifest
                    .entries
                    .binary_search_by(|e| e.path.cmp(&edit.path))
                    .is_ok()
                    || !matches!(
                        statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW),
                        Err(Errno::NOENT)
                    )
                    || edit.text.is_none()
                {
                    return Err(
                        "Kimi source creation requires an absent destination and text".into(),
                    );
                }
                None
            }
        };
        let replacement = edit
            .text
            .map(|text| {
                if text.len() as u64 > MAX_FILE_BYTES {
                    return Err("Kimi source edit exceeds the file byte bound".into());
                }
                let mut staged =
                    tempfile::NamedTempFile::new_in(staging).map_err(|e| e.to_string())?;
                let permissions = if kind == Some(EntryKind::Executable) {
                    0o700
                } else {
                    0o600
                };
                staged
                    .as_file()
                    .set_permissions(std::fs::Permissions::from_mode(permissions))
                    .and_then(|()| staged.write_all(text.as_bytes()))
                    .map_err(|e| e.to_string())?;
                Ok::<_, String>(staged)
            })
            .transpose()?;
        Ok(CheckedEdit {
            directory,
            name: name.into(),
            existing: kind.is_some(),
            replacement,
        })
    }
}

impl CheckedEdit {
    fn apply(self) -> rustix::io::Result<()> {
        match (self.existing, self.replacement) {
            (true, Some(staged)) => renameat(CWD, staged.path(), &self.directory, self.name),
            (false, Some(staged)) => linkat(
                CWD,
                staged.path(),
                &self.directory,
                self.name,
                AtFlags::empty(),
            ),
            (_, None) => unlinkat(&self.directory, self.name, AtFlags::empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_runner::task::WorkerValue;
    use af_source_git::Entry;
    use af_source_git::task::{
        TASK_SOURCE_ORIGIN_SCHEMA, TaskSourceOrigin, capture_snapshot, write_origin,
    };
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn source_edits_refuse_stale_paths_symlinks_and_invalid_replies_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path().join("cas")).unwrap();
        let workdir = dir.path().join("tree");
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("note.md"), b"Original\n").unwrap();
        fs::create_dir_all(workdir.join("docs")).unwrap();
        fs::write(workdir.join("docs/note.md"), b"Original\n").unwrap();
        let before = cas.put(b"Original\n").unwrap();
        let manifest = Manifest::new(vec![Entry {
            path: "docs/note.md".into(),
            kind: EntryKind::File,
            content: before.clone(),
            size: 9,
        }])
        .unwrap();
        let origin = write_origin(
            &cas,
            &TaskSourceOrigin::Captured {
                schema: TASK_SOURCE_ORIGIN_SCHEMA.into(),
                repository_id: "fixture".into(),
                content_digest: manifest.content_digest(),
                source_revision: None,
            },
        )
        .unwrap();
        let snapshot = capture_snapshot(&cas, &manifest, &origin, None).unwrap();
        let request = WorkerRequest::new(
            "Edit docs/note.md",
            BTreeMap::from([(
                "source".into(),
                vec![WorkerValue {
                    artifact_id: snapshot.clone(),
                    artifact_type: SOURCE_TREE_V1.into(),
                    snapshot_id: Some(snapshot.clone()),
                    payload: json!({"snapshot_id": snapshot}),
                }],
            )]),
            vec![],
            BTreeMap::from([("report".into(), json!({"type":"object"}))]),
        );
        let request = String::from_utf8(request.rendered().unwrap()).unwrap();
        let prepare = || SourceEdits::prepare(&cas, &workdir, &request).unwrap().0;
        let edit = |path: &str, digest: Value| json!({"path":path,"before":digest,"text":"New\n"});
        let valid = edit("docs/note.md", json!(before));
        let reply = |changes, port: &str| {
            serde_json::to_vec(&json!({
                "changes": changes, "reply": {"schema":"af.worker-reply/1","outputs":{(port):[{}]}}
            }))
            .unwrap()
        };
        for invalid in [
            edit("../outside/note.md", Value::Null),
            edit("%2E%2E/outside/note.md", Value::Null),
            edit(outside.join("note.md").to_str().unwrap(), Value::Null),
            edit("docs/note.md", json!(digest_bytes(b"stale"))),
            json!({"path":"docs/new.md","text":"Missing preimage field"}),
        ] {
            let first = edit("docs/new.md", Value::Null);
            assert!(
                prepare()
                    .apply(&reply(vec![first, invalid], "report"), || Ok(()))
                    .is_err()
            );
            assert!(!workdir.join("docs/new.md").exists());
        }
        let good = reply(vec![valid.clone()], "report");
        assert!(
            prepare()
                .apply(&reply(vec![valid], "extra"), || Ok(()))
                .is_err()
        );
        assert!(prepare().apply(&good, || Err("cancelled".into())).is_err());
        assert_eq!(
            fs::read(workdir.join("docs/note.md")).unwrap(),
            b"Original\n"
        );

        let prepared = prepare();
        fs::write(workdir.join("docs/note.md"), b"Changed concurrently\n").unwrap();
        let error = prepared.apply(&good, || Ok(())).unwrap_err();
        assert!(error.contains("stale source preimage"), "{error}");
        fs::rename(workdir.join("docs"), workdir.join("saved")).unwrap();
        symlink(&outside, workdir.join("docs")).unwrap();
        assert!(prepare().apply(&good, || Ok(())).is_err());
        assert_eq!(fs::read(outside.join("note.md")).unwrap(), b"Original\n");
    }
}
