//! Prompt-mode transport for host-mediated edits to an admitted source checkout.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use af_contracts::path::{decode_path, encode_path, is_valid_repo_path};
use af_runner::task::{ChangelogDestination, WORKER_REPLY_FORMAT, WorkerContract, WorkerRequest};
use af_source_git::task::{SOURCE_TREE_V1, SourceTree, read_snapshot_for_projection};
use af_source_git::{EntryKind, Manifest, digest_bytes, git_refuses_path};
use af_store::Cas;
use rustix::fs::{
    AtFlags, CWD, Mode, OFlags, fstat, linkat, open, openat, renameat, statat, unlinkat,
};
use rustix::io::Errno;
use serde::Deserialize;

#[cfg(test)]
mod adapter_tests;
mod projection;
use projection::{MAX_BLOB_BYTES, MAX_FILE_BYTES, MAX_SPAN_BYTES, PresentedFile, source_matches};
const MAX_EDITS: usize = 32;
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

const INSTRUCTIONS: &str = r#"Propose source edits and the typed Worker reply in one JSON object:
{"changes":[{"path":"docs/example.md","before":null,"text":"new content"}],"reply":{"schema":"af.worker-reply/1","outputs":{"PORT":[PAYLOAD]}}}
Use the supplied source paths and text. For an existing file, set before to its supplied digest.
Use null before to create a file in an existing directory and null text to delete an existing file.
For a source entry with offset, edit only within its excerpt. Echo its offset and full file digest:
{"path":"src/example.rs","before":"sha256:...","span":{"offset":123,"before":"old text"},"text":"new text"}
The old text must be within the excerpt and occur exactly once at token boundaries in its file.
Include surrounding text in both old and replacement text if needed to identify the edit.
Use an empty replacement to remove text. For entries without offset, use complete UTF-8 contents.
Use at most 32 changes, one per path, with at least one effective change.
Return the declared model output ports only in reply. The host applies the edits
and creates the candidate.
"#;

pub(super) struct SourceEdits {
    workdir: PathBuf,
    root: OwnedFd,
    shown: BTreeMap<String, PresentedFile>,
    incomplete_projection: bool,
    changelog: Option<String>,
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
    #[serde(default, deserialize_with = "af_contracts::task::present_option")]
    span: Option<SpanEdit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpanEdit {
    offset: usize,
    before: String,
}

struct CheckedEdit {
    directory: OwnedFd,
    name: OsString,
    existing: bool,
    replacement: Option<tempfile::NamedTempFile>,
}

impl SourceEdits {
    pub(super) fn prepare(
        cas: &Cas,
        workdir: &Path,
        input: &str,
        changelog: Option<ChangelogDestination>,
        check_live: impl Fn() -> Result<(), String>,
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
        let manifest = read_snapshot_for_projection(cas, &source_tree.snapshot_id)?;
        let root = open(workdir, DIR_FLAGS, Mode::empty()).map_err(|e| e.to_string())?;

        let changelog = changelog.map(ChangelogDestination::path);
        let mut prompt = INSTRUCTIONS.to_owned();
        if let Some(path) = &changelog {
            check_changelog_destination(&root, &manifest, path)?;
            writeln!(
                prompt,
                "Create the required change note at {path} with null before. Write one or more Markdown bullets starting with `- `, indent wrapped lines, and omit headings. This is the sole new-file destination."
            )
            .expect("writing to a string");
        }
        write!(
            prompt,
            "\nWorker request:\n{input}\n\nSource files (JSON lines):\n"
        )
        .expect("writing to a string");
        if prompt.len() > crate::MAX_REQUEST_BYTES {
            return Err("Kimi source prompt exceeds the CLI byte bound".into());
        }
        let projection = projection::project(
            cas,
            &manifest,
            &source_tree.snapshot_id,
            &request,
            &mut prompt,
            changelog.is_some(),
            check_live,
        )?;
        let contract = WorkerContract::capture(cas, serde_json::json!({}), request.output_schemas)?;
        Ok((
            Self {
                workdir: workdir.into(),
                root,
                shown: projection.files,
                incomplete_projection: projection.incomplete,
                changelog,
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
            if let Some(edit) = self.check_edit(edit, staging.path())? {
                checked.push(edit);
            }
        }
        if self
            .changelog
            .as_ref()
            .is_some_and(|path| !seen.contains(path))
        {
            return Err("Kimi source-edit response omitted the bound change note".into());
        }
        check_live()?;
        if checked.is_empty() {
            return Err("Kimi source-edit response requires an effective source change".into());
        }
        // Every path and preimage is checked before any edit is applied. Errors during application
        // fail the Attempt, whose private tree then drops without supplying a candidate.
        for edit in checked {
            edit.apply()
                .map_err(|e| format!("Cannot apply Kimi source edit: {e}"))?;
        }
        Ok(reply.to_vec())
    }

    fn check_edit(&self, edit: Edit, staging: &Path) -> Result<Option<CheckedEdit>, String> {
        let raw = decode_path(&edit.path);
        if !is_valid_repo_path(&edit.path)
            || raw.contains(&b'\\')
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
                    .try_fold(fd, |fd, part| {
                        openat(
                            fd,
                            OsStr::from_bytes(&decode_path(part)),
                            DIR_FLAGS,
                            Mode::empty(),
                        )
                    })
            })
            .map_err(|e| format!("Cannot open Kimi source edit directory: {e}"))?;

        let raw_name = decode_path(name);
        let name = OsStr::from_bytes(&raw_name);
        let mut preimage = Vec::new();
        let mut range = 0..0;
        let permissions = match edit.before {
            Some(expected) => {
                let Some(shown) = self.shown.get(&edit.path) else {
                    return Err("Kimi source edit must name a presented source file".into());
                };
                if expected != shown.digest {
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
                if !metadata.is_file() || executable != (shown.kind == EntryKind::Executable) {
                    return Err("Kimi source edit has a stale source file type".into());
                }
                if metadata.len() != shown.size as u64 {
                    return Err("Kimi source edit has a stale source preimage".into());
                }
                file.take(shown.size as u64 + 1)
                    .read_to_end(&mut preimage)
                    .map_err(|e| e.to_string())?;
                if preimage.len() != shown.size || digest_bytes(&preimage) != expected {
                    return Err("Kimi source edit has a stale source preimage".into());
                }
                range = match (shown.span.clone(), edit.span) {
                    (None, None) => 0..shown.size,
                    (Some(window), Some(span)) if edit.text.is_some() => {
                        checked_span(&preimage, window, span)?
                    }
                    _ => return Err("Kimi source edit must use its presented edit format".into()),
                };
                Some(metadata.permissions().mode() & 0o777)
            }
            None => {
                if let Some(path) = &self.changelog {
                    if &edit.path != path {
                        return Err(
                            "Kimi source creation must use the bound change note destination"
                                .into(),
                        );
                    }
                    check_change_note(edit.text.as_deref().unwrap_or_default())?;
                } else if self.incomplete_projection {
                    return Err("Kimi source creation requires a complete projection scan".into());
                }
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
                    || edit.span.is_some()
                {
                    return Err(
                        "Kimi source creation requires an absent destination and text".into(),
                    );
                }
                None
            }
        };
        let replacement = match edit.text {
            Some(text) => {
                let span = self
                    .shown
                    .get(&edit.path)
                    .is_some_and(|file| file.span.is_some());
                let text_limit = if span { MAX_SPAN_BYTES } else { MAX_FILE_BYTES };
                if text.len() > text_limit
                    || preimage.len() - range.len() + text.len() > MAX_BLOB_BYTES
                {
                    return Err("Kimi source edit exceeds the file byte bound".into());
                }
                if permissions.is_some() && text.as_bytes() == &preimage[range.clone()] {
                    return Ok(None);
                }
                let mut staged =
                    tempfile::NamedTempFile::new_in(staging).map_err(|e| e.to_string())?;
                staged
                    .as_file()
                    .set_permissions(std::fs::Permissions::from_mode(
                        permissions.unwrap_or(0o600),
                    ))
                    .and_then(|()| staged.write_all(&preimage[..range.start]))
                    .and_then(|()| staged.write_all(text.as_bytes()))
                    .and_then(|()| staged.write_all(&preimage[range.end..]))
                    .map_err(|e| e.to_string())?;
                Some(staged)
            }
            None => None,
        };
        Ok(Some(CheckedEdit {
            directory,
            name: name.into(),
            existing: permissions.is_some(),
            replacement,
        }))
    }
}

fn check_change_note(text: &str) -> Result<(), String> {
    let mut lines = text.lines();
    let bullet = |line: &str| {
        line.strip_prefix("- ")
            .is_some_and(|text| !text.trim().is_empty())
    };
    if !lines.next().is_some_and(bullet) {
        return Err("Kimi change note must start with a Markdown bullet".into());
    }
    if !lines.all(|line| line.trim().is_empty() || bullet(line) || line.starts_with("  ")) {
        return Err(
            "Kimi change note must contain Markdown bullets with indented continuation lines"
                .into(),
        );
    }
    Ok(())
}

fn check_changelog_destination(
    root: &OwnedFd,
    manifest: &Manifest,
    path: &str,
) -> Result<(), String> {
    let name = path
        .strip_prefix("changelog.d/")
        .expect("kernel change note path");
    let prefix = format!("{path}/");
    let has_child = |prefix: &str| {
        let index = manifest
            .entries
            .partition_point(|entry| entry.path.as_str() < prefix);
        manifest
            .entries
            .get(index)
            .is_some_and(|entry| entry.path.starts_with(prefix))
    };
    if manifest.get(path).is_some() || has_child(&prefix) {
        return Err("Kimi bound change note destination already exists in the Snapshot".into());
    }
    if !has_child("changelog.d/") {
        return Err(
            "Kimi bound change note requires a changelog.d directory in the Snapshot".into(),
        );
    }
    let directory = openat(root, "changelog.d", DIR_FLAGS, Mode::empty())
        .map_err(|error| format!("Cannot open Kimi change note directory: {error}"))?;
    if !matches!(
        statat(directory, name, AtFlags::SYMLINK_NOFOLLOW),
        Err(Errno::NOENT)
    ) {
        return Err("Kimi bound change note destination must be absent in the workspace".into());
    }
    Ok(())
}

fn checked_span(
    preimage: &[u8],
    window: std::ops::Range<usize>,
    span: SpanEdit,
) -> Result<std::ops::Range<usize>, String> {
    if span.offset != window.start || span.before.is_empty() || span.before.len() > window.len() {
        return Err("Kimi source edit has an invalid or unpresented span".into());
    }
    let text = std::str::from_utf8(preimage).map_err(|e| e.to_string())?;
    let mut matches = source_matches(text, &span.before);
    let Some(start) = matches.next() else {
        return Err("Kimi source edit has a stale or unpresented span preimage".into());
    };
    if matches.next().is_some() {
        return Err("Kimi source edit has an ambiguous span preimage".into());
    }
    let end = start + span.before.len();
    if start < window.start || end > window.end {
        return Err("Kimi source edit has a stale or unpresented span preimage".into());
    }
    Ok(start..end)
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
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn normalized_issue_text_selects_the_frozen_help_excerpt() {
        exercise_issue_replacement(
            "crates/af/src/cli.rs",
            "Report exact native Task accounting and Review history",
            "Show recorded Task usage and review history",
            json!({
                "text": "Clarify the description of af review report in its CLI help.",
                "specification": {
                    "acceptance": [
                        "The new first line appears exactly in af review report --help and in the generated command description.",
                        "Command path, arguments, options, usage lines, exit status, report schema and execution behavior are preserved. Run the normal public help path and applicable catalog/documentation checks."
                    ],
                    "execution_scope": "Work in the supplied private check sandbox. Use the existing product gates and provide a comparable native acceptance verdict. Publication is outside this calibration run.",
                    "issue_text": "This private wording calibration changes exactly one description. The current first line of af review report --help is “Report exact native Task accounting and Review history”. Replace it with “Show recorded Task usage and review history”.",
                    "paired_input_sha256": "7444df8c60590905a8d63beb91644b93f5fa91a0a74f21f880f1d3e8cb557536"
                }
            }),
        );
    }

    #[test]
    fn normalized_issue_text_ignores_embedded_matches_in_other_files() {
        exercise_issue_replacement(
            "placards/entrance.txt",
            "Café team’s lantern glows",
            "Porch lamps stay lit",
            json!({
                "text": "Refresh the welcome placard.",
                "specification": {
                    "issue_text": "The existing inscription reads ‘Café team’s lantern glows’. Change it to ‘Porch lamps stay lit’."
                }
            }),
        );
    }

    #[test]
    fn explicit_path_projects_every_replacement_inside_one_excerpt() {
        exercise_issue_replacement(
            "placards/entrance.txt",
            "The eastern gallery is open.\nPrinted maps are beside the door.",
            "The eastern gallery is closed.\nPrinted maps are at reception.",
            json!({
                "text": "Edit placards/entrance.txt.\nReplace ‘The eastern gallery is open.’ with ‘The eastern gallery is closed.’\nReplace ‘Printed maps are beside the door.’ with ‘Printed maps are at reception.’"
            }),
        );
    }

    fn exercise_issue_replacement(path: &str, old: &str, new: &str, mut requirements: Value) {
        use af_contracts::task::findings::TaskReadFirstV2;
        use af_contracts::task::source::NormalizedRequirementsV1;

        let directory = tempfile::tempdir().unwrap();
        let cas = Cas::open(directory.path().join("cas")).unwrap();
        let workdir = directory.path().join("tree");
        fs::create_dir(&workdir).unwrap();
        let padding = "Unrelated matériel 🧭\n".repeat(1300);
        let source = format!("{padding}{old}\n{padding}");
        assert!(source.len() > MAX_FILE_BYTES);
        let entry = |path: &str, text: &str| Entry {
            path: path.into(),
            content: cas.put(text.as_bytes()).unwrap(),
            kind: EntryKind::File,
            size: text.len() as u64,
        };
        let target = entry(path, &source);
        let decoy = format!("é{old}word\n{new}\n");
        let unrelated = entry("background.txt", &decoy);
        let filler = entry(
            "plain.txt",
            "Current issue description and welcome placard.\n",
        );
        let mut entries = vec![target.clone(), unrelated.clone()];
        entries.extend((0..8200).map(|index| Entry {
            path: format!("zz-archive/{index:04}.txt"),
            ..filler.clone()
        }));
        let manifest = Manifest::new(entries).unwrap();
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
        requirements["text"] = json!(format!(
            "{}\n\n{}\n- background.txt ({}) — supporting context",
            requirements["text"].as_str().unwrap(),
            TaskReadFirstV2::heading(&snapshot),
            unrelated.content
        ));
        let normalized: NormalizedRequirementsV1 = serde_json::from_value(requirements).unwrap();
        normalized.validate().unwrap();
        let instructions = "Use the Task requirements as the specification.";
        let request = WorkerRequest::new(
            instructions,
            BTreeMap::from([
                (
                    "requirements".into(),
                    vec![WorkerValue {
                        artifact_id: digest_bytes(b"requirements"),
                        artifact_type: "af/Requirements@1".into(),
                        snapshot_id: None,
                        payload: serde_json::to_value(normalized).unwrap(),
                    }],
                ),
                (
                    "source".into(),
                    vec![WorkerValue {
                        artifact_id: snapshot.clone(),
                        artifact_type: SOURCE_TREE_V1.into(),
                        snapshot_id: Some(snapshot.clone()),
                        payload: json!({"snapshot_id": snapshot}),
                    }],
                ),
            ]),
            vec![],
            BTreeMap::from([(
                "report".into(),
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["summary"],
                    "properties": {"summary": {"type": "string", "minLength": 1}}
                }),
            )]),
        );
        let input = String::from_utf8(request.rendered().unwrap()).unwrap();
        let prepare = || SourceEdits::prepare(&cas, &workdir, &input, None, || Ok(())).unwrap();

        // Preparation reads the admitted Snapshot even when the workspace is empty.
        let (prepared, prompt) = prepare();
        let marker = "\n\nSource files (JSON lines):\n";
        let (rendered, excerpts) = prompt.rsplit_once(marker).unwrap();
        assert!(rendered.ends_with(&input));
        let mut lines = excerpts.lines();
        let shown: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert!(lines.next().is_none());
        assert_eq!(shown["path"], path);
        assert_eq!(shown["before"], target.content);
        let offset = shown["offset"].as_u64().unwrap() as usize;
        let excerpt = shown["text"].as_str().unwrap();
        assert_eq!(excerpt, &source[offset..offset + excerpt.len()]);
        assert!(excerpt.len() <= MAX_SPAN_BYTES);
        assert!(offset > MAX_FILE_BYTES);
        assert!(
            excerpt
                .lines()
                .collect::<Vec<_>>()
                .windows(old.lines().count())
                .any(|lines| lines.iter().copied().eq(old.lines()))
        );
        assert!(!excerpt.contains(new));

        let file = workdir.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, &source).unwrap();
        fs::write(workdir.join(&unrelated.path), &decoy).unwrap();
        let edit = |text: &str| {
            json!({
                "path": path, "before": target.content,
                "span": {"offset": offset, "before": old}, "text": text
            })
        };
        let typed_reply = json!({
            "schema": "af.worker-reply/1",
            "outputs": {"report": [{"summary": "Updated the wording"}]}
        });
        let reply = |changes| {
            serde_json::to_vec(&json!({
                "changes": changes, "reply": typed_reply
            }))
            .unwrap()
        };
        let identical = prepared
            .apply(&reply(vec![edit(old)]), || Ok(()))
            .unwrap_err();
        assert!(
            identical.contains("requires an effective source change"),
            "{identical}"
        );

        let outside_projection = json!({
            "path": unrelated.path, "before": unrelated.content, "text": "Unexpected edit"
        });
        let refused = prepare()
            .0
            .apply(&reply(vec![edit(new), outside_projection]), || Ok(()))
            .unwrap_err();
        assert!(
            refused.contains("must name a presented source file"),
            "{refused}"
        );
        assert_eq!(fs::read(&file).unwrap(), source.as_bytes());

        let applied = prepare()
            .0
            .apply(&reply(vec![edit(new)]), || Ok(()))
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&applied).unwrap(),
            typed_reply
        );
        assert_eq!(
            fs::read(&file).unwrap(),
            source.replacen(old, new, 1).as_bytes()
        );
        assert_eq!(
            fs::read(workdir.join(&unrelated.path)).unwrap(),
            decoy.as_bytes()
        );
    }

    #[test]
    fn source_edits_refuse_stale_paths_symlinks_and_invalid_replies_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path().join("cas")).unwrap();
        let workdir = dir.path().join("tree");
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("note.md"), b"Original\n").unwrap();
        fs::create_dir_all(workdir.join("docs")).unwrap();
        let note = workdir.join("docs/note.md");
        fs::write(&note, b"Original\n").unwrap();
        fs::set_permissions(&note, fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(workdir.join("docs/empty.md"), b"").unwrap();
        let before = cas.put(b"Original\n").unwrap();
        let empty = cas.put(b"").unwrap();
        let manifest = Manifest::new(vec![
            Entry {
                path: "docs/note.md".into(),
                kind: EntryKind::File,
                content: before.clone(),
                size: 9,
            },
            Entry {
                path: "docs/empty.md".into(),
                kind: EntryKind::File,
                content: empty.clone(),
                size: 0,
            },
        ])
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
            "Revise the opening sentence",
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
        let prepare = || {
            SourceEdits::prepare(&cas, &workdir, &request, None, || Ok(()))
                .unwrap()
                .0
        };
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
        let original_metadata = fs::metadata(&note).unwrap();
        let identical = json!({"path":"docs/note.md","before":before,"text":"Original\n"});
        let error = prepare()
            .apply(&reply(vec![identical.clone()], "report"), || Ok(()))
            .unwrap_err();
        assert!(
            error.contains("requires an effective source change"),
            "{error}"
        );
        prepare()
            .apply(
                &reply(
                    vec![
                        identical,
                        json!({"path":"docs/new.md","before":null,"text":""}),
                        json!({"path":"docs/empty.md","before":empty,"text":null}),
                    ],
                    "report",
                ),
                || Ok(()),
            )
            .unwrap();
        assert_eq!(fs::read(workdir.join("docs/new.md")).unwrap(), b"");
        assert!(!workdir.join("docs/empty.md").exists());
        let metadata = fs::metadata(&note).unwrap();
        assert_eq!(metadata.ino(), original_metadata.ino());
        assert_eq!(metadata.mode(), original_metadata.mode());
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
        prepare().apply(&good, || Ok(())).unwrap();
        assert_eq!(fs::read(&note).unwrap(), b"New\n");
        assert_eq!(
            fs::metadata(&note).unwrap().mode(),
            original_metadata.mode()
        );
        fs::write(&note, b"Original\n").unwrap();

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
