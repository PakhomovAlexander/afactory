use std::cmp::Reverse;
use std::collections::BTreeMap;

use af_contracts::task::{findings::TaskReadFirstV2, source::NormalizedRequirementsV1};
use af_runner::task::WorkerRequest;
use af_source_git::{Entry, EntryKind, Manifest, digest_bytes};
use af_store::Cas;
use serde_json::Value;

pub(super) const MAX_FILE_BYTES: usize = 16 * 1024;
pub(super) const MAX_SPAN_BYTES: usize = 4 * 1024;
pub(super) const MAX_BLOB_BYTES: usize = 1024 * 1024;
const MAX_CONTEXT_BYTES: usize = 64 * 1024;
const MAX_SCAN_BYTES: usize = 32 * 1024 * 1024;
const MAX_SCAN_FILES: usize = 8192;
const MAX_PRESENTED_FILES: usize = 32;
const MAX_LITERALS: usize = 16;
const MAX_WORDS: usize = 64;

pub(super) struct PresentedFile {
    pub(super) digest: String,
    pub(super) kind: EntryKind,
    pub(super) size: usize,
    pub(super) span: Option<std::ops::Range<usize>>,
}

pub(super) fn project(
    cas: &Cas,
    manifest: &Manifest,
    snapshot_id: &str,
    request: &WorkerRequest,
    prompt: &mut String,
    check_live: impl Fn() -> Result<(), String>,
) -> Result<BTreeMap<String, PresentedFile>, String> {
    let query = Query::from_request(request, snapshot_id)?;
    let mut files: Vec<_> = manifest
        .entries
        .iter()
        .filter(|entry| {
            entry.kind != EntryKind::Symlink
                && entry.path.len() <= 1024
                && !entry.path.contains(['%', '\\'])
        })
        .map(|entry| (query.path_score(entry), entry))
        .collect();
    files.sort_unstable_by_key(|(score, entry)| (Reverse(*score), &entry.path));

    let mut remaining = MAX_SCAN_BYTES;
    let mut incomplete = files.len() > MAX_SCAN_FILES;
    let mut best = Vec::<(Score, &Entry, String, Option<_>)>::new();
    for (path_score, entry) in files.into_iter().take(MAX_SCAN_FILES) {
        check_live()?;
        if entry.size > MAX_BLOB_BYTES.min(remaining) as u64 {
            incomplete = true;
            continue;
        }
        let size = entry.size as usize;
        remaining -= size;
        let bytes = cas
            .get_bounded(&entry.content, entry.size)
            .map_err(|e| e.to_string())?;
        if bytes.len() != size || digest_bytes(&bytes) != entry.content {
            return Err("Kimi source projection disagrees with its admitted blob".into());
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };

        let (requirement_literal, literal_len, words, offset) = query.content_score(text);
        let (named_path, name_words) = path_score;
        let score = Score {
            requirement_literal,
            literal_len,
            named_path,
            shared_words: words,
            name_words,
        };
        let span = if size <= MAX_FILE_BYTES {
            None
        } else if literal_len != 0 || words >= 2 || (named_path && words != 0) {
            Some(window(text, offset))
        } else {
            continue;
        };
        let index = best.partition_point(|(other, _, _, _)| *other >= score);
        if index < MAX_PRESENTED_FILES {
            let excerpt = span.as_ref().map_or(text, |range| &text[range.clone()]);
            best.insert(index, (score, entry, excerpt.to_owned(), span));
            best.truncate(MAX_PRESENTED_FILES);
        }
    }

    let limit = (prompt.len() + MAX_CONTEXT_BYTES).min(crate::MAX_REQUEST_BYTES);
    let has_requirement_literal = best
        .first()
        .is_some_and(|(score, _, _, _)| score.requirement_literal);
    let mut shown = BTreeMap::new();
    let mut anchored = false;
    for (score, entry, text, span) in best {
        if has_requirement_literal && !score.requirement_literal && !score.named_path {
            continue;
        }
        let mut line =
            serde_json::json!({"path": entry.path, "before": entry.content, "text": text});
        if let Some(range) = &span {
            line["offset"] = serde_json::json!(range.start);
        }
        let line = line.to_string();
        if line.len() < limit - prompt.len() {
            prompt.push_str(&line);
            prompt.push('\n');
            // Ranking cues can surface useful files during a complete scan. When
            // bounds leave files unsearched, require an exact anchor in the prompt.
            anchored |= incomplete && query.has_anchor(&entry.path, &text);
            shown.insert(
                entry.path.clone(),
                PresentedFile {
                    digest: entry.content.clone(),
                    kind: entry.kind,
                    size: entry.size as usize,
                    span,
                },
            );
        }
    }
    if (shown.is_empty() && !manifest.entries.is_empty()) || (incomplete && !anchored) {
        return Err("Kimi source projection found no suitable context within its bounds".into());
    }
    Ok(shown)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Score {
    requirement_literal: bool,
    literal_len: usize,
    named_path: bool,
    shared_words: u32,
    name_words: usize,
}

struct Query {
    names: BTreeMap<String, bool>,
    literals: Vec<(bool, String)>,
    words: BTreeMap<String, usize>,
    has_requirements: bool,
}

impl Query {
    fn from_request(request: &WorkerRequest, snapshot_id: &str) -> Result<Self, String> {
        let read_first = format!("\n\n{}\n", TaskReadFirstV2::heading(snapshot_id));
        let mut prose = Vec::new();
        let mut guidance = Vec::new();
        for value in request.inputs.values().flatten() {
            if value.artifact_type == "af/Requirements@1" {
                let requirements: NormalizedRequirementsV1 =
                    serde_json::from_value(value.payload.clone()).map_err(|e| e.to_string())?;
                requirements.validate()?;
                let mut text = requirements.text;
                if let Some((goal, appendix)) = text.rsplit_once(&read_first) {
                    guidance.push(appendix.to_owned());
                    text.truncate(goal.len());
                }
                prose.push(text);
                if let Some(specification) = requirements.specification {
                    collect_prose(Value::Object(specification), &mut prose);
                }
            }
        }
        let search = prose
            .iter()
            .map(|text| (true, text.as_str()))
            .chain(guidance.iter().map(|text| (false, text.as_str())))
            .chain(std::iter::once((false, request.instructions.as_str())));
        let mut literals = Vec::new();
        let mut names = BTreeMap::new();
        let mut words = BTreeMap::new();
        for (requirement, text) in search {
            for name in
                text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '/' | '_' | '-' | '.'))
            {
                let trimmed = name.trim_end_matches('.');
                if trimmed.contains('.') || name.contains('/') {
                    names.entry(name.to_owned()).or_insert(requirement);
                    names.entry(trimmed.to_owned()).or_insert(requirement);
                }
            }
            for (open, close) in [('`', '`'), ('"', '"'), ('“', '”'), ('\'', '\'')] {
                let mut rest = text;
                while literals.len() < MAX_LITERALS {
                    let Some((_, tail)) = rest.split_once(open) else {
                        break;
                    };
                    let Some((quoted, tail)) = tail.split_once(close) else {
                        break;
                    };
                    rest = tail;
                    if (8..=MAX_SPAN_BYTES / 2).contains(&quoted.len())
                        && !literals.iter().any(|(_, literal)| literal == quoted)
                    {
                        literals.push((requirement, quoted.to_owned()));
                    }
                }
            }
            for word in text.split(|c: char| !c.is_ascii_alphanumeric()) {
                if words.len() >= MAX_WORDS {
                    break;
                }
                if (5..=64).contains(&word.len()) {
                    let index = words.len();
                    words.entry(word.to_ascii_lowercase()).or_insert(index);
                }
            }
        }
        literals.sort_by_key(|(requirement, literal)| Reverse((*requirement, literal.len())));
        Ok(Self {
            names,
            literals,
            words,
            has_requirements: !prose.is_empty(),
        })
    }

    fn has_anchor(&self, path: &str, text: &str) -> bool {
        // Read-first references and reusable Worker instructions help rank context.
        // A typed Requirements input, when present, supplies the cues for the edit.
        let task_specific = |requirement| requirement || !self.has_requirements;
        self.names.get(path).copied().is_some_and(task_specific)
            || self.literals.iter().any(|(requirement, literal)| {
                task_specific(*requirement) && (literal == path || text.contains(literal))
            })
    }

    fn path_score(&self, entry: &Entry) -> (bool, usize) {
        let name = entry.path.rsplit('/').next().unwrap_or(&entry.path);
        let named = self.names.contains_key(&entry.path)
            || self
                .literals
                .iter()
                .any(|(_, literal)| literal == &entry.path);
        let words = name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| self.words.contains_key(&word.to_ascii_lowercase()))
            .count();
        (named, words)
    }

    fn content_score(&self, text: &str) -> (bool, usize, u32, usize) {
        for (requirement, literal) in &self.literals {
            if let Some(offset) = text.find(literal) {
                return (*requirement, literal.len(), 0, offset + literal.len() / 2);
            }
        }
        let lower = text.to_ascii_lowercase();
        let mut best = (0, 0);
        let mut offset = 0;
        for line in lower.split_inclusive('\n') {
            let mut hits = 0_u64;
            let mut first = None;
            for word in line.split(|c: char| !c.is_ascii_alphanumeric()) {
                if let Some(index) = self.words.get(word) {
                    hits |= 1_u64 << index;
                    first.get_or_insert(word.as_ptr() as usize - line.as_ptr() as usize);
                }
            }
            if hits.count_ones() > best.0 {
                best = (hits.count_ones(), offset + first.unwrap_or_default());
            }
            offset += line.len();
        }
        (false, 0, best.0, best.1)
    }
}

fn collect_prose(value: Value, prose: &mut Vec<String>) {
    match value {
        Value::String(text) => prose.push(text),
        Value::Array(values) => {
            for value in values {
                collect_prose(value, prose);
            }
        }
        Value::Object(fields) => {
            for value in fields.into_values() {
                collect_prose(value, prose);
            }
        }
        _ => {}
    }
}

fn window(text: &str, offset: usize) -> std::ops::Range<usize> {
    let mut start = offset.saturating_sub(MAX_SPAN_BYTES / 2);
    let mut end = (start + MAX_SPAN_BYTES).min(text.len());
    while !text.is_char_boundary(start) {
        start += 1;
    }
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_runner::task::WorkerValue;
    use serde_json::json;

    #[test]
    fn oversized_blob_is_not_read_and_missing_context_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let cas = Cas::open(root.path().join("cas")).unwrap();
        let manifest = Manifest::new(vec![Entry {
            path: "oversized.txt".into(),
            kind: EntryKind::File,
            content: digest_bytes(b"not stored"),
            size: MAX_BLOB_BYTES as u64 + 1,
        }])
        .unwrap();
        let request = WorkerRequest::new(
            "Change the passage marked \"western map inset\"",
            BTreeMap::new(),
            vec![],
            BTreeMap::new(),
        );
        let mut prompt = String::from("request\n");
        let snapshot_id = digest_bytes(b"snapshot");
        let Err(error) = project(&cas, &manifest, &snapshot_id, &request, &mut prompt, || {
            Ok(())
        }) else {
            panic!("expected bounded context refusal");
        };
        assert_eq!(
            error,
            "Kimi source projection found no suitable context within its bounds"
        );
        assert_eq!(prompt, "request\n");
    }

    #[test]
    fn incomplete_scan_requires_task_evidence_in_the_rendered_context() {
        let root = tempfile::tempdir().unwrap();
        let cas = Cas::open(root.path().join("cas")).unwrap();
        let snapshot_id = digest_bytes(b"snapshot");
        let text = b"Requested supplies are ready. See the orientation chapter.\n";
        let manifest = Manifest::new(vec![
            Entry {
                path: "handbook.md".into(),
                kind: EntryKind::File,
                content: cas.put(text).unwrap(),
                size: text.len() as u64,
            },
            Entry {
                path: "oversized.txt".into(),
                kind: EntryKind::File,
                content: digest_bytes(b"not stored"),
                size: MAX_BLOB_BYTES as u64 + 1,
            },
        ])
        .unwrap();
        let request = |goal| {
            WorkerRequest::new(
                "Read handbook.md and review its \"orientation chapter\".",
                BTreeMap::from([(
                    "requirements".into(),
                    vec![WorkerValue {
                        artifact_id: digest_bytes(b"requirements"),
                        artifact_type: "af/Requirements@1".into(),
                        snapshot_id: None,
                        payload: json!({"text": goal}),
                    }],
                )]),
                vec![],
                BTreeMap::new(),
            )
        };
        let unrelated = request("Revise the requested rendering.");
        let project_request = |request: &WorkerRequest, prompt: &mut String| {
            project(&cas, &manifest, &snapshot_id, request, prompt, || Ok(()))
        };
        assert!(project_request(&unrelated, &mut String::new()).is_err());
        for goal in [
            "Revise handbook.md.",
            "Revise the phrase \"orientation chapter\".",
        ] {
            let request = request(goal);
            let shown = project_request(&request, &mut String::new()).unwrap();
            assert!(shown["handbook.md"].span.is_none());
            let mut full_prompt = " ".repeat(crate::MAX_REQUEST_BYTES - 1);
            assert!(project_request(&request, &mut full_prompt).is_err());
        }
    }
}
