use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use af_contracts::path::{decode_path, encode_path, is_valid_repo_path};
use af_contracts::task::{findings::TaskReadFirstV2, source::NormalizedRequirementsV1};
use af_runner::task::{ChangelogDestination, WorkerRequest};
use af_source_git::{Entry, EntryKind, Manifest, digest_bytes};
use af_store::Cas;
use serde_json::Value;

pub(super) const MAX_FILE_BYTES: usize = 16 * 1024;
pub(super) const MAX_SPAN_BYTES: usize = 4 * 1024;
pub(super) const MAX_BLOB_BYTES: usize = 1024 * 1024;
const MAX_CONTEXT_BYTES: usize = 64 * 1024;
const MAX_SCAN_BYTES: usize = 32 * 1024 * 1024;
const MAX_SCAN_FILES: usize = 8192;
const MAX_LOOKUP_BYTES: usize = 64 * 1024 * 1024;
const MAX_LOOKUP_FILES: usize = 16384;
const MAX_LOOKUP_BLOB_BYTES: usize = 8 * 1024 * 1024;
const NO_CONTEXT: &str = "Kimi source projection found no suitable context within its bounds";
const MAX_PRESENTED_FILES: usize = 32;
const MAX_LITERALS: usize = 16;
const MAX_WORDS: usize = 64;

pub(super) struct PresentedFile {
    pub(super) digest: String,
    pub(super) kind: EntryKind,
    pub(super) size: usize,
    pub(super) span: Option<std::ops::Range<usize>>,
}

pub(super) struct Projection {
    pub(super) files: BTreeMap<String, PresentedFile>,
    pub(super) incomplete: bool,
}

pub(super) fn project(
    cas: &Cas,
    manifest: &Manifest,
    snapshot_id: &str,
    request: &WorkerRequest,
    prompt: &mut String,
    bound_note: bool,
    check_live: impl Fn() -> Result<(), String>,
) -> Result<Projection, String> {
    let files: Vec<_> = manifest
        .entries
        .iter()
        .filter(|entry| {
            entry.kind != EntryKind::Symlink
                && entry.path.len() <= 1024
                && !entry.path.contains('\\')
                && (!entry.path.contains('%') || !decode_path(&entry.path).contains(&b'\\'))
        })
        .collect();

    let mut remaining = MAX_SCAN_BYTES;
    let incomplete = files.len() > MAX_SCAN_FILES
        || files.iter().any(|entry| {
            if entry.size > MAX_BLOB_BYTES.min(remaining) as u64 {
                return true;
            }
            remaining -= entry.size as usize;
            false
        });
    let query = Query::from_request(request, snapshot_id, manifest, incomplete, bound_note)?;
    let mut files: Vec<_> = files
        .into_iter()
        .map(|entry| (query.path_score(entry), entry))
        .collect();
    files.sort_unstable_by_key(|(score, entry)| (Reverse(*score), &entry.path));
    let limit = (prompt.len() + MAX_CONTEXT_BYTES).min(crate::MAX_REQUEST_BYTES);
    if incomplete && (query.excess_selectors || !query.selectors.is_empty()) {
        if query.excess_selectors {
            return Err(format!("{NO_CONTEXT}: too many existing-text selectors"));
        }
        return project_exact(cas, &files, &query, prompt, limit, check_live);
    }

    let mut remaining = MAX_SCAN_BYTES;
    let mut best = Vec::<(Score, &Entry, String, Option<_>)>::new();
    for (path_score, entry) in files.iter().copied().take(MAX_SCAN_FILES) {
        check_live()?;
        if incomplete && !path_score.0 || entry.size > MAX_BLOB_BYTES.min(remaining) as u64 {
            continue;
        }
        let size = entry.size as usize;
        remaining -= size;
        let bytes = verified_blob(cas, entry)?;
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };

        let (explicit_path, named_path, name_words) = path_score;
        let selector = query.existing_text(text);
        let (requirement_quote, quote_len, words, offset) = query.content_score(text);
        let score = Score {
            explicit_path,
            existing_text: selector.is_some(),
            requirement_quote,
            quote_len,
            named_path,
            shared_words: words,
            name_words,
        };
        let span = if size <= MAX_FILE_BYTES {
            None
        } else if let Some((start, len)) = selector {
            Some(window(text, start + len / 2))
        } else if explicit_path || quote_len != 0 || words >= 2 || (named_path && words != 0) {
            Some(window(text, offset))
        } else {
            continue;
        };
        let index = best.partition_point(|(other, ..)| *other >= score);
        if index < MAX_PRESENTED_FILES {
            let excerpt = span.as_ref().map_or(text, |range| &text[range.clone()]);
            best.insert(index, (score, entry, excerpt.to_owned(), span));
            best.truncate(MAX_PRESENTED_FILES);
        }
    }

    let mut shown = BTreeMap::new();
    for (_, entry, text, span) in best {
        if present(prompt, limit, entry, &text, span.as_ref()) {
            shown.insert(entry.path.clone(), presented_file(entry, span));
        }
    }
    query.require_presented_paths(&shown, |path| {
        incomplete || bound_note || manifest.get(path).is_some()
    })?;
    if shown.is_empty() && !manifest.entries.is_empty() {
        return Err(NO_CONTEXT.into());
    }
    Ok(Projection {
        files: shown,
        incomplete,
    })
}

fn verified_blob(cas: &Cas, entry: &Entry) -> Result<Vec<u8>, String> {
    let bytes = cas
        .get_bounded(&entry.content, entry.size)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 != entry.size || digest_bytes(&bytes) != entry.content {
        return Err("Kimi source projection disagrees with its admitted blob".into());
    }
    Ok(bytes)
}

type PathScore = (bool, bool, usize);

fn project_exact(
    cas: &Cas,
    files: &[(PathScore, &Entry)],
    query: &Query,
    prompt: &mut String,
    limit: usize,
    check_live: impl Fn() -> Result<(), String>,
) -> Result<Projection, String> {
    let mut remaining = MAX_LOOKUP_BYTES;
    let scope = files
        .iter()
        .filter(|((explicit, ..), _)| query.paths.is_empty() || *explicit);
    let mut matches = vec![None; query.selectors.len()];
    for (index, (_, entry)) in scope.enumerate() {
        check_live()?;
        if index >= MAX_LOOKUP_FILES || entry.size > MAX_LOOKUP_BLOB_BYTES.min(remaining) as u64 {
            return Err(format!(
                "{NO_CONTEXT}: existing-text lookup could not scan every eligible file"
            ));
        }
        remaining -= entry.size as usize;
        let bytes = verified_blob(cas, entry).map_err(|error| {
            format!(
                "{NO_CONTEXT}: cannot verify eligible file {}: {error}",
                entry.path
            )
        })?;
        let Ok(text) = std::str::from_utf8(&bytes) else {
            // A non-editable blob can still contain a competing copy of the old text.
            for (_, literal) in &query.selectors {
                check_live()?;
                if bytes
                    .utf8_chunks()
                    .any(|chunk| source_matches(chunk.valid(), literal).next().is_some())
                {
                    return Err(format!(
                        "{NO_CONTEXT}: an existing-text selector matches non-UTF-8 file {}",
                        entry.path
                    ));
                }
            }
            continue;
        };
        for (index, (_, literal)) in query.selectors.iter().enumerate() {
            check_live()?;
            let mut starts = source_matches(text, literal);
            if let Some(start) = starts.next() {
                if matches[index].is_some() || starts.next().is_some() {
                    return Err(format!(
                        "{NO_CONTEXT}: existing-text selector {} is ambiguous",
                        index + 1
                    ));
                }
                matches[index] = Some((*entry, start..start + literal.len()));
            }
        }
    }

    let mut targets: BTreeMap<_, (&Entry, Option<std::ops::Range<usize>>)> = files
        .iter()
        .filter(|((explicit, ..), _)| *explicit)
        .map(|(_, entry)| (&entry.path, (*entry, None)))
        .collect();
    for (index, hit) in matches.into_iter().enumerate() {
        let (entry, range) = hit.ok_or_else(|| {
            format!(
                "{NO_CONTEXT}: existing-text selector {} is missing from the eligible files",
                index + 1
            )
        })?;
        targets
            .entry(&entry.path)
            .and_modify(|(_, extent)| {
                let extent = extent.get_or_insert_with(|| range.clone());
                extent.start = extent.start.min(range.start);
                extent.end = extent.end.max(range.end);
            })
            .or_insert((entry, Some(range)));
    }
    let mut shown = BTreeMap::new();
    for (path, (entry, extent)) in targets {
        check_live()?;
        let cannot_present = || {
            if extent.is_some() {
                format!("{NO_CONTEXT}: cannot present all requested preimages in {path}")
            } else {
                format!("{NO_CONTEXT}: cannot present requested file {path}")
            }
        };
        if entry.size > MAX_BLOB_BYTES as u64 {
            return Err(cannot_present());
        }
        let bytes = verified_blob(cas, entry)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| cannot_present())?;
        let span = (text.len() > MAX_FILE_BYTES).then(|| {
            let center = extent.as_ref().map_or_else(
                || query.content_score(text).3,
                |extent| extent.start + extent.len() / 2,
            );
            window(text, center)
        });
        if span
            .as_ref()
            .zip(extent.as_ref())
            .is_some_and(|(span, extent)| extent.start < span.start || extent.end > span.end)
            || shown.len() >= MAX_PRESENTED_FILES
            || !present(
                prompt,
                limit,
                entry,
                span.as_ref().map_or(text, |range| &text[range.clone()]),
                span.as_ref(),
            )
        {
            return Err(cannot_present());
        }
        shown.insert(path.clone(), presented_file(entry, span));
    }
    query.require_presented_paths(&shown, |_| true)?;
    Ok(Projection {
        files: shown,
        incomplete: true,
    })
}

fn present(
    prompt: &mut String,
    limit: usize,
    entry: &Entry,
    text: &str,
    span: Option<&std::ops::Range<usize>>,
) -> bool {
    let mut line = serde_json::json!({"path": entry.path, "before": entry.content, "text": text});
    if let Some(range) = span {
        line["offset"] = serde_json::json!(range.start);
    }
    let line = line.to_string();
    if line.len() >= limit.saturating_sub(prompt.len()) {
        return false;
    }
    prompt.push_str(&line);
    prompt.push('\n');
    true
}

fn presented_file(entry: &Entry, span: Option<std::ops::Range<usize>>) -> PresentedFile {
    PresentedFile {
        digest: entry.content.clone(),
        kind: entry.kind,
        size: entry.size as usize,
        span,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Score {
    explicit_path: bool,
    existing_text: bool,
    requirement_quote: bool,
    quote_len: usize,
    named_path: bool,
    shared_words: u32,
    name_words: usize,
}

struct Query {
    paths: BTreeSet<String>,
    names: BTreeSet<String>,
    quotes: Vec<(bool, String)>,
    selectors: Vec<(bool, String)>,
    words: BTreeMap<String, usize>,
    excess_selectors: bool,
}

impl Query {
    fn from_request(
        request: &WorkerRequest,
        snapshot_id: &str,
        manifest: &Manifest,
        incomplete: bool,
        bound_note: bool,
    ) -> Result<Self, String> {
        let read_first = format!("\n\n{}\n", TaskReadFirstV2::heading(snapshot_id));
        let mut prose = Vec::new();
        let mut guidance = Vec::new();
        let mut unsupported = false;
        for value in request.inputs.values().flatten() {
            if value.artifact_type == "af/Requirements@1" {
                let requirements: NormalizedRequirementsV1 =
                    serde_json::from_value(value.payload.clone()).map_err(|e| e.to_string())?;
                requirements.validate()?;
                let mut text = requirements.text;
                if let Some((goal, appendix)) = text
                    .rsplit_once(&read_first)
                    .filter(|(_, appendix)| !incomplete || generated_read_first(appendix, manifest))
                {
                    guidance.push(appendix.to_owned());
                    text.truncate(goal.len());
                }
                prose.push(text);
                for (key, value) in requirements.specification.into_iter().flatten() {
                    if matches!(
                        key.as_str(),
                        "goal"
                            | "description"
                            | "instructions"
                            | "requirements"
                            | "fixed_requirements"
                            | "deliverables"
                            | "acceptance"
                            | "issue_text"
                    ) {
                        unsupported |= !collect_prose(value, &mut prose, incomplete);
                    } else {
                        collect_prose(value, &mut guidance, false);
                    }
                }
            }
        }
        let instructions = source_instructions(&request.instructions, bound_note)
            .map_err(|()| format!("{NO_CONTEXT}: ambiguous or unsupported edit directive"))?;
        let mut requested_paths = BTreeSet::new();
        let mut selectors = Vec::new();
        let mut excess_selectors = false;
        let mut replacements = BTreeSet::new();
        let requirements = prose.iter().map(|text| {
            vec![Instruction::Text {
                procedure: false,
                text,
            }]
        });
        for (requirement, fragments) in requirements
            .map(|text| (true, text))
            .chain(std::iter::once((false, instructions)))
        {
            let mut sentences = fragments
                .into_iter()
                .flat_map(|instruction| instruction.clauses(incomplete))
                .peekable();
            let mut instructed_path = false;
            while let Some((procedure, clause)) = sentences.next() {
                let follows_instructed_path = std::mem::take(&mut instructed_path);
                let sentence = clause.text;
                let next = sentences.peek().map_or("", |(_, clause)| clause.text);
                let pair = if clause.paths.is_some() {
                    None
                } else if incomplete {
                    admitted_replacement(sentence, next)
                } else {
                    replacement_pair(sentence, next, false)
                };
                if let Some((old, replacement)) = pair {
                    if replacement_pair(sentence, "", incomplete).is_none() {
                        sentences.next();
                    }
                    replacements.insert(replacement);
                    unsupported |= incomplete && !distinctive(old);
                    if distinctive(old) && !selectors.iter().any(|(_, selector)| selector == old) {
                        if selectors.len() < MAX_LITERALS {
                            selectors.push((requirement, old.to_owned()));
                        } else {
                            excess_selectors = true;
                        }
                    }
                    continue;
                }

                let labeled = clause.paths.is_some();
                let operands = if let Some(paths) = clause.paths {
                    paths
                } else {
                    let clause = sentence.strip_suffix('.').unwrap_or(sentence);
                    admitted_paths(clause).or_else(|()| {
                        if incomplete {
                            Err(())
                        } else {
                            edit_paths(clause).and_then(|paths| {
                                if procedure && paths.is_empty() {
                                    Err(())
                                } else {
                                    Ok(paths)
                                }
                            })
                        }
                    })
                };
                let operands = match operands {
                    Ok(operands) => operands,
                    // A description immediately after a single Worker-instructed file
                    // can specify the change within that file.
                    Err(())
                        if !labeled
                            && follows_instructed_path
                            && describes_instructed_change(sentence) =>
                    {
                        continue;
                    }
                    Err(()) => {
                        unsupported |= labeled || incomplete || procedure;
                        continue;
                    }
                };
                instructed_path = incomplete && !requirement && operands.len() == 1;
                requested_paths.extend(operands);
            }
        }

        // Resolve path spelling only after collecting the operands from the request.
        let mut paths = BTreeSet::new();
        let exists = |path: &str| {
            manifest
                .entries
                .binary_search_by(|entry| entry.path.as_str().cmp(path))
                .is_ok()
        };
        for operand in requested_paths {
            let literal = encode_path(operand.as_bytes());
            let encoded = decode_path(operand);
            if literal != operand && encode_path(&encoded) == operand && exists(operand) {
                unsupported |= incomplete && exists(&literal);
                paths.insert(operand.to_owned());
            } else {
                paths.insert(literal);
            }
        }
        if incomplete && paths.is_empty() && selectors.is_empty() {
            return Err(NO_CONTEXT.into());
        }
        if unsupported {
            return Err(format!(
                "{NO_CONTEXT}: ambiguous or unsupported edit directive"
            ));
        }
        selectors.sort_by_key(|(requirement, literal)| Reverse((*requirement, literal.len())));

        let search = prose
            .iter()
            .map(|text| (true, text.as_str()))
            .chain(guidance.iter().map(|text| (false, text.as_str())))
            .chain(std::iter::once((false, request.instructions.as_str())));
        let mut quotes = Vec::new();
        let mut names = BTreeSet::new();
        let mut words = BTreeMap::new();
        for (requirement, text) in search {
            for name in text.split(|c: char| !path_char(c)) {
                if name.contains(['.', '/']) {
                    names.insert(name.to_owned());
                    names.insert(name.trim_end_matches('.').to_owned());
                }
            }
            for mut line in text.lines() {
                while quotes.len() + selectors.len() < MAX_LITERALS {
                    let Some((quoted, rest)) = next_quote(line) else {
                        break;
                    };
                    line = rest;
                    if (8..=MAX_SPAN_BYTES / 2).contains(&quoted.len())
                        && !replacements.contains(quoted)
                        && !selectors.iter().any(|(_, literal)| literal == quoted)
                        && !quotes.iter().any(|(_, literal)| literal == quoted)
                    {
                        quotes.push((requirement, quoted.to_owned()));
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
        quotes.sort_by_key(|(requirement, literal)| Reverse((*requirement, literal.len())));
        Ok(Self {
            paths,
            names,
            quotes,
            selectors,
            words,
            excess_selectors,
        })
    }

    fn path_score(&self, entry: &Entry) -> PathScore {
        let name = entry.path.rsplit('/').next().unwrap_or(&entry.path);
        let explicit = self.paths.contains(&entry.path);
        let named = explicit
            || self.names.contains(&entry.path)
            || self.quotes.iter().any(|(_, quote)| quote == &entry.path);
        let words = name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| self.words.contains_key(&word.to_ascii_lowercase()))
            .count();
        (explicit, named, words)
    }

    fn require_presented_paths(
        &self,
        shown: &BTreeMap<String, PresentedFile>,
        required: impl Fn(&str) -> bool,
    ) -> Result<(), String> {
        if let Some(path) = self
            .paths
            .iter()
            .find(|path| required(path) && !shown.contains_key(*path))
        {
            return Err(format!(
                "{NO_CONTEXT}: cannot present requested file {path}"
            ));
        }
        Ok(())
    }

    fn existing_text(&self, text: &str) -> Option<(usize, usize)> {
        self.selectors.iter().find_map(|(_, selector)| {
            let mut starts = source_matches(text, selector);
            let start = starts.next()?;
            starts.next().is_none().then_some((start, selector.len()))
        })
    }

    fn content_score(&self, text: &str) -> (bool, usize, u32, usize) {
        for (requirement, quote) in &self.quotes {
            if let Some(offset) = text.find(quote) {
                return (*requirement, quote.len(), 0, offset + quote.len() / 2);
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

struct Clause<'a> {
    text: &'a str,
    paths: Option<Result<Vec<&'a str>, ()>>,
}

enum Instruction<'a> {
    Text { procedure: bool, text: &'a str },
    Labeled(Clause<'a>),
}

impl<'a> Instruction<'a> {
    fn procedure(clause: Clause<'a>) -> Self {
        if clause.paths.is_some() {
            Self::Labeled(clause)
        } else {
            Self::Text {
                procedure: true,
                text: clause.text,
            }
        }
    }

    fn clauses(self, incomplete: bool) -> impl Iterator<Item = (bool, Clause<'a>)> {
        let (procedure, text, labeled) = match self {
            Self::Text { procedure, text } => (procedure, text, None),
            Self::Labeled(clause) => (true, "", Some((true, clause))),
        };
        labeled
            .into_iter()
            .chain(text.lines().flat_map(move |line| {
                let mut line = directive_line(line);
                std::iter::from_fn(move || {
                    if line.is_empty() {
                        return None;
                    }
                    let (clause, rest) = split_sentence(line, incomplete, false, true);
                    line = rest;
                    Some((procedure, clause))
                })
            }))
    }
}

fn source_instructions(instructions: &str, bound_note: bool) -> Result<Vec<Instruction<'_>>, ()> {
    if !bound_note {
        return Ok(vec![Instruction::Text {
            procedure: false,
            text: instructions,
        }]);
    }
    // Keep the issue template's general procedure out of edit admission.
    const PROCEDURE: &str = include_str!(
        "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
    );
    const TEST_PREAMBLE: &str = "Add focused regression coverage";
    let procedure: BTreeSet<_> = PROCEDURE.split("\n\n").map(str::trim).collect();
    let test_clauses: BTreeSet<_> = procedure
        .iter()
        .filter(|paragraph| paragraph.starts_with(TEST_PREAMBLE))
        .flat_map(|paragraph| procedure_clauses(paragraph))
        .map(|clause| normalize_procedure(clause.text))
        .collect();
    let mut source = Vec::new();
    for paragraph in instructions.split("\n\n").map(str::trim) {
        if procedure.contains(paragraph) {
            continue;
        }
        if paragraph.starts_with(TEST_PREAMBLE) {
            for clause in procedure_clauses(paragraph) {
                let normalized = normalize_procedure(clause.text);
                // The coverage preamble can end before the template's usual complement.
                if normalized.eq_ignore_ascii_case(TEST_PREAMBLE)
                    || test_clauses.contains(&normalized)
                {
                    continue;
                }
                if let Some((before, reference)) =
                    test_classification_reference(strip_directive_modifiers(clause.text, true))
                {
                    classification_supplements(before, &mut source)?;
                    classification_edits(reference, &mut source)?;
                } else {
                    source.push(Instruction::procedure(clause));
                }
            }
        } else {
            source.extend(paragraph.lines().map(|line| {
                let line = ChangelogDestination::declaration_suffix(line).map_or(line, |suffix| {
                    let suffix = suffix.trim_start();
                    suffix
                        .strip_prefix("(its README gives the shape)")
                        .unwrap_or(suffix)
                        .trim_start_matches([' ', '.', ';'])
                });
                Instruction::Text {
                    procedure: false,
                    text: line,
                }
            }));
        }
    }
    Ok(source)
}

const CLASSIFY_TESTS: &str = "Classify new tests";

fn procedure_clauses(mut paragraph: &str) -> impl Iterator<Item = Clause<'_>> {
    std::iter::from_fn(move || {
        if paragraph.is_empty() {
            return None;
        }
        let subject = strip_directive_modifiers(paragraph, true);
        let classification = strip_prefix_ci(subject, CLASSIFY_TESTS).is_some()
            || test_classification_reference(subject).is_some();
        let (clause, rest) = split_sentence(paragraph, true, classification, false);
        paragraph = rest;
        Some(clause)
    })
}

fn normalize_procedure(clause: &str) -> String {
    clause
        .trim()
        .trim_end_matches('.')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn test_classification_reference(clause: &str) -> Option<(&str, &str)> {
    if let Some(tail) = strip_prefix_ci(clause, CLASSIFY_TESTS) {
        if tail.is_empty() || tail == "." {
            return Some(("", ""));
        }
        let tail = tail.strip_prefix(char::is_whitespace)?.trim_start();
        let tail = strip_prefix_ci(tail, "by their behavior")
            .or_else(|| strip_prefix_ci(tail, "by behavior"))
            .filter(|rest| rest.is_empty() || *rest == "." || rest.starts_with(char::is_whitespace))
            .unwrap_or(tail)
            .trim_start();
        let mut guide = tail;
        while guide.starts_with('(') {
            guide = after_parenthetical(guide)?.trim_start();
        }
        let before = &tail[..tail.len() - guide.len()];
        if guide.is_empty() || guide == "." {
            return Some((before, ""));
        }
        [
            "and follow ",
            "according to ",
            "as described in ",
            "using ",
            "under ",
            "in ",
        ]
        .iter()
        .find_map(|prefix| strip_prefix_ci(guide, prefix).map(str::trim_start))
        .map(|reference| (before, reference))
    } else {
        [
            "Follow the test classification procedure in ",
            "Follow the test-classification procedure in ",
        ]
        .iter()
        .find_map(|prefix| strip_prefix_ci(clause, prefix))
        .map(|reference| ("", reference))
    }
}

fn after_parenthetical(mut text: &str) -> Option<&str> {
    let mut depth = 0;
    let mut previous = None;
    'scan: loop {
        for (index, c) in text.char_indices() {
            if opens_quote(c, previous) {
                (_, text) = leading_quote(&text[index..])?;
                previous = None;
                continue 'scan;
            }
            previous = Some(c);
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&text[index + 1..]);
                    }
                }
                _ => {}
            }
        }
        return None;
    }
}

// Class introductions are guidance. Their supplements may contain separate
// instructions, including instructions inside a balanced parenthetical.
fn classification_edits<'a>(
    reference: &'a str,
    edits: &mut Vec<Instruction<'a>>,
) -> Result<(), ()> {
    let reference = reference.trim_end_matches('.');
    if reference.is_empty() {
        return Ok(());
    }
    let (guide, tail) = leading_quote(reference).ok_or(())?;
    if guide.is_empty() || guide.contains(char::is_whitespace) {
        return Err(());
    }
    let tail = trim_supplement(tail);
    if !tail.is_empty() && !tail.starts_with('(') && description_body(tail).is_none() {
        return Err(());
    }

    classification_supplements(tail, edits)
}

fn classification_supplements<'a>(
    tail: &'a str,
    edits: &mut Vec<Instruction<'a>>,
) -> Result<(), ()> {
    let mut start = 0;
    let mut depth = 0_usize;
    let mut chars = tail.char_indices().peekable();
    let mut previous = None;
    while let Some((index, c)) = chars.next() {
        if opens_quote(c, previous) {
            let (_, rest) = leading_quote(&tail[index..]).ok_or(())?;
            let end = tail.len() - rest.len();
            while chars.peek().is_some_and(|(offset, _)| *offset < end) {
                chars.next();
            }
        } else if matches!(c, '(' | ')') {
            classification_supplement(&tail[start..index], edits)?;
            depth = if c == '(' {
                depth + 1
            } else {
                depth.checked_sub(1).ok_or(())?
            };
            start = index + 1;
        }
        previous = Some(c);
    }
    if depth != 0 {
        return Err(());
    }
    classification_supplement(&tail[start..], edits)
}

fn trim_supplement(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '—' | '–'))
}

fn description_body(text: &str) -> Option<&str> {
    ["including", "with", "covering", "and include"]
        .iter()
        .find_map(|prefix| strip_prefix_ci(text, prefix)?.strip_prefix(char::is_whitespace))
        .map(str::trim_start)
}

fn classification_supplement<'a>(
    mut text: &'a str,
    edits: &mut Vec<Instruction<'a>>,
) -> Result<(), ()> {
    let mut continued = false;
    while !text.is_empty() {
        let (mut clause, rest) = split_sentence(text, true, true, false);
        clause.text = trim_supplement(clause.text.trim_end_matches('.'));
        if clause.paths.is_some() || continued || directive_syntax(clause.text) {
            edits.push(Instruction::procedure(clause));
        } else if !description_body(clause.text)
            .unwrap_or(clause.text)
            .chars()
            .all(|c| {
                c.is_alphanumeric()
                    || c.is_whitespace()
                    || matches!(c, ',' | ':' | '/' | '-' | '—' | '–' | '\'' | '’')
            })
        {
            return Err(());
        }
        text = rest;
        continued = true;
    }
    Ok(())
}

// A known verb at the start of a list item can be a noun modifier.
// An explicit operand or sequencing modifier marks a coordinated instruction.
fn directive_syntax(text: &str) -> bool {
    let subject = strip_directive_modifiers(text, true);
    if subject != text {
        return true;
    }
    if description_body(subject).is_some() {
        return false;
    }
    // Look only at this list item. An operand in a later sentence or list
    // item cannot turn the current item into an instruction.
    let end = subject
        .char_indices()
        .find(|&(index, c)| {
            matches!(c, ',' | ';' | '(' | ')' | '—' | '–')
                || c == '.' && subject[index + 1..].starts_with(char::is_whitespace)
        })
        .map_or(subject.len(), |(index, _)| index);
    let clause = &subject[..end];
    let verb_tail = edit_verb_tail(subject, true);
    let Some((_, object)) = clause.split_once(char::is_whitespace) else {
        return false;
    };
    let object = object.trim_start();
    let mut words = object
        .split_whitespace()
        .take_while(|word| !word.eq_ignore_ascii_case("and") && !word.eq_ignore_ascii_case("or"));
    let Some(first) = words.next() else {
        return false;
    };
    let path = |word: &str| looks_like_path(word.trim_end_matches('.'));
    let explicit = |word: &str| {
        qualified_path(word.trim_end_matches('.')) || word.starts_with(|c| opens_quote(c, None))
    };
    let direct = verb_tail.is_some();
    (direct && path(first) && words.clone().next().is_none())
        || explicit(first)
        || (direct
            && ["the", "a", "an"]
                .iter()
                .any(|article| first.eq_ignore_ascii_case(article)))
        || std::iter::once(first)
            .chain(words.clone())
            .zip(words.clone())
            .enumerate()
            .any(|(index, (relation, word))| {
                ["in", "of", "inside", "within", "on", "at", "to", "into"]
                    .iter()
                    .any(|marker| relation.eq_ignore_ascii_case(marker))
                    && (path(word) || direct && index > 0)
            })
        || words.any(explicit)
}

fn directive_line(line: &str) -> &str {
    let line = line.trim();
    let line = ["- ", "* ", "+ "]
        .iter()
        .find_map(|marker| line.strip_prefix(marker))
        .unwrap_or(line);
    let number = line.bytes().take_while(u8::is_ascii_digit).count();
    if number > 0 {
        for marker in [". ", ") "] {
            if let Some(rest) = line[number..].strip_prefix(marker) {
                return rest.trim_start();
            }
        }
    }
    line.trim_start()
}

fn path_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '/' | '_' | '-' | '.')
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|start| start.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

// The read-first list is inert only when the whole suffix has the generated
// record shape and every path/digest belongs to this manifest.
fn generated_read_first(appendix: &str, manifest: &Manifest) -> bool {
    let mut lines = appendix.lines();
    let valid_entry = |line: &str| {
        let line = line.strip_prefix("- ").ok_or(())?;
        let (reference, identity) = line.rsplit_once(" (").ok_or(())?;
        let identity = if reference == ".af/rules.md" {
            identity
                .strip_suffix(" — the project's standing rules")
                .unwrap_or(identity)
        } else {
            identity
        };
        let digest = identity
            .strip_suffix(" — supporting context")
            .unwrap_or(identity)
            .strip_suffix(')')
            .ok_or(())?;
        let path = match reference.split_once('#') {
            Some((path, anchor)) if structural_label(anchor) => path,
            Some(_) => return Err(()),
            None => reference,
        };
        manifest
            .get(path)
            .filter(|entry| entry.kind != EntryKind::Symlink && entry.content == digest)
            .map(|_| ())
            .ok_or(())
    };
    lines.next().is_some_and(|line| valid_entry(line).is_ok())
        && lines.all(|line| valid_entry(line).is_ok())
}

fn admitted_replacement<'a>(line: &'a str, next: &'a str) -> Option<(&'a str, &'a str)> {
    let direct = ["replace ", "change ", "current text: ", "old text: "]
        .iter()
        .any(|prefix| strip_prefix_ci(line, prefix).is_some());
    if !direct {
        let (subject, _, _) = quote_with_prefix(line)?;
        let subject = strip_prefix_ci(subject, "the ").unwrap_or(subject);
        let subject = strip_prefix_ci(subject, "current ")
            .or_else(|| strip_prefix_ci(subject, "existing "))?;
        let (description, predicate) = subject.trim_end().rsplit_once(' ')?;
        let description = ["first ", "second ", "third ", "last "]
            .into_iter()
            .find_map(|ordinal| strip_prefix_ci(description, ordinal))
            .unwrap_or(description);
        let described_unit = description
            .split_once(" of ")
            .is_some_and(|(unit, subject)| editable_unit(unit) && unnamed_subject(subject));
        let mut words = description.rsplitn(2, ' ');
        let described_text = words.next().is_some_and(editable_unit)
            && words.next().is_none_or(|modifiers| {
                let words: Vec<_> = modifiers.split_whitespace().collect();
                in_file_description(&words) && !words.iter().any(|word| looks_like_path(word))
            });
        if !(described_text || described_unit)
            || !["is", "reads", "says"]
                .iter()
                .any(|verb| predicate.eq_ignore_ascii_case(verb))
        {
            return None;
        }
    }
    replacement_pair(line, next, true)
}

fn editable_unit(word: &str) -> bool {
    [
        "description",
        "heading",
        "inscription",
        "label",
        "line",
        "notice",
        "paragraph",
        "phrase",
        "section",
        "sentence",
        "text",
        "title",
        "word",
    ]
    .iter()
    .any(|unit| word.eq_ignore_ascii_case(unit))
}

// Admission accounts for the whole clause before complete-scan ranking is considered.
fn admitted_paths(line: &str) -> Result<Vec<&str>, ()> {
    if non_target_guidance(line) || admitted_replacement(line, "").is_some() {
        return Ok(Vec::new());
    }
    let rest = edit_verb_tail(line, true).ok_or(())?.trim_start();
    path_operands(line, rest, false)
}

// A label directly identifies the first operand, even for a record directive.
// Without a label, recording an entry must name its location.
fn path_operands<'a>(line: &str, rest: &'a str, labeled: bool) -> Result<Vec<&'a str>, ()> {
    let both = strip_prefix_ci(rest, "both ");
    let mut rest = both.unwrap_or(rest);
    let record_entry = !labeled && strip_prefix_ci(line, "record ").is_some();
    if !labeled
        && strip_prefix_ci(line, "append ").is_some()
        && let Some((description, location)) = rest.split_once(" to ")
        && description.starts_with("the ")
        && plain_description(&description.split_whitespace().collect::<Vec<_>>())
    {
        rest = location;
    }
    let mut paths = Vec::new();
    loop {
        let first = paths.is_empty();
        let requires_location = record_entry && first;
        let location = if labeled && first {
            None
        } else {
            location_path(rest, requires_location)
        };
        if requires_location && location.is_none() {
            return Err(());
        }
        let operand = location.unwrap_or(rest);
        let (path, tail) = file_operand(operand)?;
        let mut tail = tail.trim_start();
        if labeled
            || location.is_some()
            || looks_like_path(path)
            || operand.starts_with(|c| opens_quote(c, None))
            || !first
        {
            tail = after_purpose(tail);
        }
        paths.push(path);
        if tail.is_empty() {
            return if both.is_some() && paths.len() != 2 {
                Err(())
            } else {
                Ok(paths)
            };
        }
        rest = after_file_join(tail).ok_or(())?;
    }
}

// Consume a narrow purpose clause without consuming the next operand or a location.
fn after_purpose(tail: &str) -> &str {
    let Some(purpose) = strip_prefix_ci(tail, "to ") else {
        return tail;
    };
    let end = purpose
        .char_indices()
        .find(|&(index, c)| {
            c == ',' || c.is_whitespace() && after_and(&purpose[index + c.len_utf8()..]).is_some()
        })
        .map_or(purpose.len(), |(index, _)| index);
    let mut words = purpose[..end].split_whitespace();
    let action = words.next().unwrap_or_default();
    let description: Vec<_> = words.collect();
    match (action, description.as_slice()) {
        ("fix" | "correct", ["typos" | "spelling" | "grammar"])
        | ("clarify", ["directions" | "wording" | "instructions"]) => purpose[end..].trim_start(),
        ("reflect", ["the", rest @ ..]) if plain_description(rest) => purpose[end..].trim_start(),
        _ => tail,
    }
}

fn plain_description(words: &[&str]) -> bool {
    !words.is_empty()
        && words.iter().all(|word| {
            word.bytes()
                .all(|byte| byte.is_ascii_alphabetic() || byte == b'-')
                && !["and", "or", "in", "at", "on", "of", "to"]
                    .iter()
                    .any(|part| word.eq_ignore_ascii_case(part))
                && edit_verb_tail(word, true).is_none()
        })
}

fn unnamed_subject(text: &str) -> bool {
    let words: Vec<_> = text.split_whitespace().collect();
    words.len() >= 2 && plain_description(&words) && !words.iter().any(|word| looks_like_path(word))
}

fn location_path(text: &str, allow_bare_description: bool) -> Option<&str> {
    let text = strip_prefix_ci(text, "the ").or(allow_bare_description.then_some(text))?;
    let (description, path) = text
        .match_indices(char::is_whitespace)
        .find_map(|(index, _)| {
            let tail = text[index..].trim_start();
            let path = ["in ", "of ", "inside ", "within ", "on ", "at "]
                .iter()
                .find_map(|relation| strip_prefix_ci(tail, relation))?;
            Some((&text[..index], path))
        })?;
    if !plain_description(&description.split_whitespace().collect::<Vec<_>>()) {
        return None;
    }
    let path = path.trim_start();
    let Some(named) = strip_prefix_ci(path, "the ") else {
        return Some(path);
    };
    // A natural-language definite description does not identify a bare file.
    if allow_bare_description
        && !named.starts_with(|c| opens_quote(c, None))
        && !file_operand(named).is_ok_and(|(name, _)| looks_like_path(name))
    {
        return None;
    }
    Some(named)
}

fn non_target_guidance(line: &str) -> bool {
    if [
        "Return a typed report",
        "Use the Task requirements as the specification",
    ]
    .iter()
    .any(|guidance| line.eq_ignore_ascii_case(guidance))
    {
        return true;
    }
    let edit_noun = |word: &str| matches!(word, "change" | "correction" | "edit" | "update");
    if let Some(noun) = strip_prefix_ci(line, "make the requested ")
        && edit_noun(noun)
    {
        return true;
    }
    if let Some((noun, scope)) =
        strip_prefix_ci(line, "keep the ").and_then(|rest| rest.split_once(' '))
        && edit_noun(noun)
        && matches!(scope, "small" | "focused" | "minimal")
    {
        return true;
    }
    if let Some(value) = strip_prefix_ci(line, "Background: ") {
        return leading_quote(value).is_some_and(|(_, tail)| tail.trim().is_empty());
    }
    let has_edit_verb = || {
        line.split(|c: char| c.is_whitespace() || c == ',')
            .any(|word| edit_verb_tail(word, true).is_some())
    };
    if line
        .trim_start_matches('#')
        .strip_prefix(' ')
        .is_some_and(|heading| {
            line.starts_with('#')
                && heading
                    .split_whitespace()
                    .all(|word| !looks_like_path(word) && edit_verb_tail(word, true).is_none())
        })
        || strip_prefix_ci(line, "This ")
            .and_then(|text| text.split_once(" changes "))
            .is_some_and(|(subject, scope)| {
                let scope = strip_prefix_ci(scope, "exactly ").unwrap_or(scope);
                plain_description(&subject.split_whitespace().collect::<Vec<_>>())
                    && strip_prefix_ci(scope, "one ").is_some_and(editable_unit)
            })
        || ((line.starts_with("The ") && line.contains(" appears "))
            || line.ends_with(" are preserved")
            || (line.starts_with("Run ") && line.ends_with(" checks")))
            && !has_edit_verb()
    {
        return true;
    }
    if let Some(description) = ["Clarify the ", "Refresh the ", "Update the "]
        .into_iter()
        .find_map(|prefix| line.strip_prefix(prefix))
    {
        let words: Vec<_> = description.split_whitespace().collect();
        if words.len() >= 2 && plain_description(&words) {
            return true;
        }
        if let Some((subject, _)) = description.split_once(" to ")
            && !subject.split_whitespace().any(looks_like_path)
            && after_purpose(&description[subject.len() + 1..]).is_empty()
        {
            return true;
        }
        if let Some((unit, subject)) = description.split_once(" of ")
            && editable_unit(unit)
            && let Some((subject, context)) = subject.split_once(" in its ")
            && unnamed_subject(subject)
            && let context_words = context.split_whitespace().collect::<Vec<_>>()
            && context_words.len() >= 2
            && plain_description(&context_words)
            && context_words
                .last()
                .is_some_and(|word| !looks_like_path(word))
        {
            return true;
        }
    }
    let Some(rest) = strip_prefix_ci(line, "Read ") else {
        return false;
    };
    let Ok((_, tail)) = file_operand(rest) else {
        return false;
    };
    let tail = tail.trim_start();
    tail.is_empty()
        || strip_prefix_ci(tail, "and review its ")
            .and_then(leading_quote)
            .is_some_and(|(_, end)| end.trim().is_empty())
}

fn describes_instructed_change(sentence: &str) -> bool {
    let sentence = sentence.strip_suffix('.').unwrap_or(sentence);
    let Some((subject, value)) = ["change the ", "adjust the ", "set the ", "update the "]
        .into_iter()
        .find_map(|prefix| strip_prefix_ci(sentence, prefix))
        .and_then(|rest| rest.split_once(" to "))
    else {
        return false;
    };
    let subject: Vec<_> = subject
        .split_whitespace()
        .map(|word| {
            word.strip_suffix("'s")
                .or_else(|| word.strip_suffix("’s"))
                .unwrap_or(word)
        })
        .collect();
    // Keep file-like values and clauses containing another operand out of this form.
    let plain_value = value.to_ascii_lowercase();
    subject.len() >= 2
        && in_file_description(&subject)
        && !value.split_whitespace().any(looks_like_path)
        && in_file_description(&plain_value.split_whitespace().collect::<Vec<_>>())
}

fn in_file_description(words: &[&str]) -> bool {
    plain_description(words)
        && !words.iter().any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "file"
                    | "files"
                    | "path"
                    | "paths"
                    | "inside"
                    | "within"
                    | "under"
                    | "near"
                    | "over"
                    | "outside"
                    | "across"
                    | "through"
                    | "before"
                    | "after"
                    | "from"
                    | "into"
                    | "for"
                    | "with"
                    | "without"
                    | "by"
                    | "using"
                    | "via"
                    | "but"
                    | "also"
                    | "then"
                    | "set"
            )
        })
}

fn strip_directive_preamble(mut line: &str) -> &str {
    if let Some(rest) = strip_prefix_ci(line, "for ")
        && let Some((purpose, clause)) = rest.split_once(',')
        && plain_description(&purpose.split_whitespace().collect::<Vec<_>>())
    {
        line = clause.trim_start();
    }
    [
        "before the next release ",
        "have the editor ",
        "the editor needs to ",
    ]
    .iter()
    .find_map(|prefix| strip_prefix_ci(line, prefix))
    .unwrap_or(line)
}

fn strip_directive_modifiers(line: &str, incomplete: bool) -> &str {
    let subject = if incomplete {
        strip_directive_preamble(line)
    } else {
        line
    };
    strip_directive_adverbs(subject, !incomplete)
}

fn directive_subject(line: &str) -> &str {
    strip_directive_adverbs(strip_directive_preamble(line.trim_start()), true)
}

fn strip_directive_adverbs(mut line: &str, allow_adverbs: bool) -> &str {
    while let Some(end) = line.find(|c: char| c.is_whitespace() || matches!(c, ',' | ':')) {
        if let Some(rest) = strip_prefix_ci(line, "in addition") {
            if rest.starts_with(|c: char| c.is_whitespace() || matches!(c, ',' | ':')) {
                line =
                    rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':'));
                continue;
            }
        }
        let word = &line[..end];
        let modifier = [
            "also",
            "then",
            "please",
            "next",
            "additionally",
            "independently",
        ]
        .iter()
        .any(|modifier| word.eq_ignore_ascii_case(modifier));
        let adverb = allow_adverbs
            && word.len() > 2
            && word.bytes().all(|byte| byte.is_ascii_alphabetic())
            && word[word.len() - 2..].eq_ignore_ascii_case("ly");
        if !modifier && !adverb {
            break;
        }
        line =
            line[end..].trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':'));
    }
    line
}

fn edit_verb_tail(line: &str, incomplete: bool) -> Option<&str> {
    [
        "edit", "update", "change", "revise", "modify", "fix", "replace", "file:", "touch",
        "remove", "delete", "create", "add", "rename", "refresh", "adjust", "correct", "rewrite",
    ]
    .into_iter()
    .chain(
        ["append", "insert", "amend", "reword", "format"]
            .into_iter()
            .filter(|_| incomplete),
    )
    .find_map(|verb| {
        strip_prefix_ci(line, verb).filter(|tail| {
            verb == "file:"
                || tail.is_empty()
                || tail.starts_with(':')
                || tail.starts_with(char::is_whitespace)
        })
    })
    // "Record" also names the editable unit in directives such as "update the record".
    .or_else(|| strip_prefix_ci(line, "record ").filter(|tail| !tail.trim().is_empty()))
}

// A file list must consume the clause. Descriptive edits can name a file directly or as
// the location of the edit, but an unrecognized suffix cannot silently discard an operand.
fn edit_paths(line: &str) -> Result<Vec<&str>, ()> {
    let Some(rest) = edit_verb_tail(line, false) else {
        return Ok(Vec::new());
    };
    if replacement_pair(line, "", false).is_some() {
        return Ok(Vec::new());
    }

    let rest = rest.trim();
    if rest.is_empty() {
        return Err(());
    }
    let mut words = rest.split_whitespace();
    let first = words.next().unwrap_or_default();
    let next = words.clone().next();
    let single_operand = next.is_none();
    let list = first.contains(',')
        || next.is_some_and(|word| {
            word.eq_ignore_ascii_case("and") || word.eq_ignore_ascii_case("or")
        });
    let path_hint = words.any(|word| {
        let word = word.trim_matches(['\'', '"', '`', '‘', '’', '“', '”', ',', '.', ';']);
        !word.ends_with('/') && qualified_path(word)
    });
    if !single_operand && !list {
        if let Ok((path, tail)) = file_operand(rest) {
            if looks_like_path(path) || rest.starts_with(|c| opens_quote(c, None)) {
                return if has_edit_description(tail.trim_start())
                    && strip_prefix_ci(line, "rename").is_none()
                {
                    Ok(vec![path])
                } else {
                    file_list(rest)
                };
            }
        }
        if let Some(paths) = location_operands(rest) {
            return paths;
        }
    }
    if !single_operand
        && !list
        && !looks_like_path(first)
        && !path_hint
        && !rest.starts_with(|c| opens_quote(c, None))
        && !rest.ends_with(':')
        && strip_prefix_ci(rest, "the following ").is_none()
    {
        return Ok(Vec::new());
    }

    file_list(rest)
}

fn labeled_operands(line: &str) -> Option<&str> {
    let tail = edit_verb_tail(line, true)?;
    let colon = tail.strip_prefix(':');
    let text = colon.unwrap_or(tail).trim_start();
    ["the files ", "files ", "the file ", "file "]
        .iter()
        .find_map(|prefix| strip_prefix_ci(text, prefix))
        .or_else(|| (colon.is_some() || strip_prefix_ci(line, "file:").is_some()).then_some(text))
}

fn looks_like_path(word: &str) -> bool {
    qualified_path(word)
        || (word.bytes().any(|byte| byte.is_ascii_uppercase())
            && word.bytes().all(|byte| {
                byte.is_ascii_uppercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            }))
}

fn qualified_path(word: &str) -> bool {
    word.contains(['/', '%']) || word.trim_matches('.').contains('.')
}

fn has_edit_description(tail: &str) -> bool {
    ["to ", "by ", "so "]
        .iter()
        .any(|prefix| strip_prefix_ci(tail, prefix).is_some())
}

fn location_operands(mut text: &str) -> Option<Result<Vec<&str>, ()>> {
    while !text.is_empty() {
        if text.starts_with(|c| opens_quote(c, None)) {
            text = leading_quote(text)?.1.trim_start();
            continue;
        }
        let (word, tail) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        text = tail.trim_start();
        if !["in", "of"].iter().any(|p| word.eq_ignore_ascii_case(p)) {
            continue;
        }
        let quoted = text.starts_with(|c| opens_quote(c, None));
        if let Ok((path, tail)) = file_operand(text) {
            if quoted || qualified_path(path) {
                return Some(if has_edit_description(tail.trim_start()) {
                    Ok(vec![path])
                } else {
                    file_list(text)
                });
            }
            if looks_like_path(path) {
                return Some(Err(()));
            }
        }
    }
    None
}

fn file_operand(rest: &str) -> Result<(&str, &str), ()> {
    let (path, tail) = if rest.starts_with(|c| opens_quote(c, None)) {
        leading_quote(rest).ok_or(())?
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == ',')
            .unwrap_or(rest.len());
        let path = &rest[..end];
        if !path
            .chars()
            .all(|c| path_char(c) || matches!(c, '%' | '+' | '@'))
        {
            return Err(());
        }
        (path, &rest[end..])
    };
    if path.len() > 1024 || !is_valid_repo_path(path) {
        return Err(());
    }
    Ok((path, tail))
}

fn file_list(mut rest: &str) -> Result<Vec<&str>, ()> {
    let mut paths = Vec::new();
    loop {
        let (path, tail) = file_operand(rest)?;
        paths.push(path);
        let tail = tail.trim_start();
        if tail.is_empty() {
            return Ok(paths);
        }
        rest = after_file_join(tail).ok_or(())?;
    }
}

fn after_and(text: &str) -> Option<&str> {
    strip_prefix_ci(text.trim_start(), "and")?
        .strip_prefix(char::is_whitespace)
        .map(str::trim_start)
}

fn after_file_join(tail: &str) -> Option<&str> {
    if let Some(rest) = tail.strip_prefix(',') {
        let rest = rest.trim_start();
        return Some(after_and(rest).unwrap_or(rest));
    }
    after_and(tail)
}

fn split_sentence(
    line: &str,
    incomplete: bool,
    classification: bool,
    strip_modifiers: bool,
) -> (Clause<'_>, &str) {
    // Parse labeled clauses before using the scan mode's heuristics for prose.
    let directive = directive_subject(line);
    if let Some(operands) = labeled_operands(directive) {
        let (text, rest) = sentence_boundary(operands, true, false, true);
        let text = text.trim_end();
        let end = directive.len() - operands.len() + text.len();
        let paths = path_operands(
            directive,
            text.strip_suffix('.').unwrap_or(text).trim_end(),
            true,
        );
        return (
            Clause {
                text: &directive[..end],
                paths: Some(paths),
            },
            rest,
        );
    }
    let subject = if strip_modifiers {
        if edit_verb_tail(directive, true).is_some() {
            directive
        } else {
            strip_directive_modifiers(line, incomplete)
        }
    } else {
        line
    };
    let (text, rest) = sentence_boundary(subject, incomplete, classification, false);
    (Clause { text, paths: None }, rest)
}

fn sentence_boundary(
    line: &str,
    incomplete: bool,
    classification: bool,
    labeled: bool,
) -> (&str, &str) {
    let edit_clause = labeled || classification || edit_verb_tail(line, true).is_some();
    let guide_end = classification
        .then(|| test_classification_reference(strip_directive_modifiers(line, true)))
        .flatten()
        .and_then(|(_, reference)| leading_quote(reference))
        .map_or(0, |(_, tail)| line.len() - tail.len());
    let mut rest = line;
    let mut previous = None;
    let mut depth = 0_usize;
    'scan: loop {
        for (index, c) in rest.char_indices() {
            let start = line.len() - rest.len() + index;
            let tail = &rest[index + c.len_utf8()..];
            if opens_quote(c, previous) {
                if let Some((_, tail)) = leading_quote(&rest[index..]) {
                    rest = tail;
                    previous = None;
                    continue 'scan;
                }
                break;
            }
            previous = Some(c);
            if classification {
                match c {
                    '(' => depth += 1,
                    ')' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                if depth != 0 || c == ')' {
                    continue;
                }
            }
            if c == '.' && tail.starts_with(char::is_whitespace) {
                return (&line[..start + 1], tail.trim_start());
            }
            if c == ';'
                || (matches!(c, '!' | '?')
                    && (tail.starts_with(char::is_whitespace)
                        || (labeled || incomplete) && tail.is_empty()))
            {
                return (line[..start].trim_end(), tail.trim_start());
            }
            let coordinated = match c {
                ',' if edit_clause => after_file_join(&line[start..]),
                ':' | '—' | '–' if classification => {
                    let next = tail.trim_start();
                    Some(after_and(next).unwrap_or(next))
                }
                c if c.is_whitespace() && edit_clause => after_and(tail),
                _ => None,
            };
            if let Some(mut next) = coordinated.filter(|_| start >= guide_end) {
                let directive = directive_subject(next);
                // In a labeled list, a verb can be a filename. Require an
                // explicit path operand to start an unlabeled clause there.
                let is_directive = labeled_operands(directive).is_some()
                    || if classification {
                        directive_syntax(next)
                    } else {
                        edit_verb_tail(directive, true)
                            .map(str::trim_start)
                            .is_some_and(|operand| {
                                if !labeled {
                                    return !operand.is_empty();
                                }
                                if operand.starts_with(|c| opens_quote(c, None)) {
                                    return file_operand(operand).is_ok();
                                }
                                let token = operand
                                    .split(|c: char| c.is_whitespace() || c == ',')
                                    .next()
                                    .unwrap_or_default();
                                let explicit = file_operand(token.trim_end_matches(['!', '?']))
                                    .is_ok_and(|(path, _)| {
                                        looks_like_path(path.trim_end_matches('.'))
                                    });
                                if explicit && token == operand {
                                    // Strip terminal punctuation only from the coordinated target.
                                    next = next.trim_end_matches(['!', '?']);
                                }
                                explicit
                            })
                    };
                if is_directive {
                    return (line[..start].trim_end(), next);
                }
            }
        }
        return (line, "");
    }
}

fn replacement_value(text: &str, strict: bool) -> Option<&str> {
    let (value, tail) = leading_quote(text)?;
    (!strict || matches!(tail.trim(), "" | ".")).then_some(value)
}

fn replacement_pair<'a>(line: &'a str, next: &'a str, strict: bool) -> Option<(&'a str, &'a str)> {
    if let Some(rest) =
        strip_prefix_ci(line, "current text: ").or_else(|| strip_prefix_ci(line, "old text: "))
    {
        let (old, tail) = leading_quote(rest.trim_start())?;
        let replacement = if tail.trim().trim_end_matches('.').is_empty() {
            next
        } else {
            tail.trim_start()
        };
        let new = replacement_value(
            strip_prefix_ci(replacement, "replacement: ")?.trim_start(),
            strict,
        )?;
        return Some((old, new));
    }

    if let Some((rest, connector)) = strip_prefix_ci(line, "replace ")
        .map(|rest| (rest, "with "))
        .or_else(|| strip_prefix_ci(line, "change ").map(|rest| (rest, "to ")))
    {
        let rest = strip_prefix_ci(rest, "the ")
            .map(|description| {
                strip_prefix_ci(description, "current ")
                    .or_else(|| strip_prefix_ci(description, "existing "))
                    .unwrap_or(description)
            })
            .and_then(|description| description.split_once(' '))
            .filter(|(unit, _)| editable_unit(unit))
            .map_or(rest, |(_, operand)| operand);
        let (old, tail) = leading_quote(rest.trim_start())?;
        let (new, tail) =
            leading_quote(strip_prefix_ci(tail.trim_start(), connector)?.trim_start())?;
        return matches!(tail.trim(), "" | ".").then_some((old, new));
    }

    // A current-state observation supplies the old text only when the next
    // sentence expressly refers back to it as the object of a replacement.
    let (subject, old, tail) = quote_with_prefix(line)?;
    let state = strip_prefix_ci(subject, "the ").unwrap_or(subject);
    let predicate = state.split_whitespace().last()?;
    if !(strip_prefix_ci(state, "current ").is_some()
        || strip_prefix_ci(state, "existing ").is_some())
        || !["is", "reads", "says"]
            .iter()
            .any(|verb| predicate.eq_ignore_ascii_case(verb))
        || tail.trim() != "."
    {
        return None;
    }
    let new = strip_prefix_ci(next, "replace it with ")
        .or_else(|| strip_prefix_ci(next, "change it to "))?;
    let new = replacement_value(new.trim_start(), strict)?;
    Some((old, new))
}

fn distinctive(old: &str) -> bool {
    (8..=MAX_SPAN_BYTES / 2).contains(&old.len())
        && old
            .split_whitespace()
            .filter(|part| part.chars().any(char::is_alphanumeric))
            .take(2)
            .count()
            == 2
}

pub(super) fn source_matches<'a>(
    text: &'a str,
    selector: &'a str,
) -> impl Iterator<Item = usize> + 'a {
    let first = selector.chars().next().unwrap();
    let last = selector.chars().next_back().unwrap();
    let mut offset = 0;
    std::iter::from_fn(move || {
        while let Some(found) = text[offset..].find(selector) {
            let start = offset + found;
            let end = start + selector.len();
            // Advance one character to include overlapping matches.
            offset = start + first.len_utf8();
            if source_boundary(text[..start].chars().next_back(), Some(first))
                && source_boundary(text[end..].chars().next(), Some(last))
            {
                return Some(start);
            }
        }
        None
    })
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn source_boundary(neighbor: Option<char>, edge: Option<char>) -> bool {
    !(neighbor.is_some_and(word_char) && edge.is_some_and(word_char))
}

fn leading_quote(text: &str) -> Option<(&str, &str)> {
    let open = text.chars().next()?;
    let close = match open {
        '\'' | '"' | '`' => open,
        '‘' => '’',
        '“' => '”',
        _ => return None,
    };
    let body = &text[open.len_utf8()..];
    for (index, _) in body.match_indices(close) {
        let tail = &body[index + close.len_utf8()..];
        if !tail.starts_with(|c: char| word_char(c) || c == close)
            && !body[..index].ends_with(['\\', close])
        {
            return Some((&body[..index], tail));
        }
    }
    None
}

fn next_quote(text: &str) -> Option<(&str, &str)> {
    quote_with_prefix(text).map(|(_, quoted, rest)| (quoted, rest))
}

fn quote_with_prefix(text: &str) -> Option<(&str, &str, &str)> {
    let mut previous = None;
    for (index, c) in text.char_indices() {
        if opens_quote(c, previous) {
            return leading_quote(&text[index..])
                .map(|(quoted, tail)| (&text[..index], quoted, tail));
        }
        previous = Some(c);
    }
    None
}

fn opens_quote(c: char, previous: Option<char>) -> bool {
    matches!(c, '\'' | '‘' | '"' | '`' | '“')
        && !previous.is_some_and(|ch| {
            word_char(ch) || matches!(ch, '\\' | '\'' | '‘' | '’' | '"' | '`' | '“' | '”')
        })
}

fn structural_label(label: &str) -> bool {
    !label.is_empty()
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn collect_prose(value: Value, prose: &mut Vec<String>, require_labels: bool) -> bool {
    match value {
        Value::String(text) => {
            prose.push(text);
            true
        }
        Value::Array(values) => values
            .into_iter()
            .all(|value| collect_prose(value, prose, require_labels)),
        Value::Object(fields) => fields.into_iter().all(|(label, value)| {
            (!require_labels || structural_label(&label))
                && collect_prose(value, prose, require_labels)
        }),
        _ => true,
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
    fn modified_and_mixed_directives_admit_exactly_the_requested_paths() {
        let snapshot_id = digest_bytes(b"snapshot");
        let manifest = Manifest::new(vec![]).unwrap();
        for (directive, expected) in [
            ("Carefully update file register.", &["register"][..]),
            (
                "Amend docs/index.md and update file roster.",
                &["docs/index.md", "roster"],
            ),
            (
                "Update file register and edit docs/index.md.",
                &["docs/index.md", "register"],
            ),
        ] {
            let request = WorkerRequest::new(directive, BTreeMap::new(), vec![], BTreeMap::new());
            for incomplete in [false, true] {
                let query =
                    Query::from_request(&request, &snapshot_id, &manifest, incomplete, false)
                        .unwrap();
                let paths: Vec<_> = query.paths.iter().map(String::as_str).collect();
                assert_eq!(paths, expected, "{directive}, incomplete={incomplete}");
            }
        }
    }

    #[test]
    fn labeled_operands_share_classification_and_admission_grammar() {
        for (clause, expected) in [
            ("update file register to fix typos", Ok(vec!["register"])),
            ("record the file register", Ok(vec!["register"])),
            (
                "Record files ‘register’ to correct spelling",
                Ok(vec!["register"]),
            ),
            ("File:register to clarify wording", Ok(vec!["register"])),
            (
                "format: \"reading room\" to clarify instructions",
                Ok(vec!["reading room"]),
            ),
            (
                "amend the files both register and notices/hours.md",
                Ok(vec!["register", "notices/hours.md"]),
            ),
            (
                "append files register to reflect the new hours, \"notices/desk.md\", and hours",
                Ok(vec!["register", "notices/desk.md", "hours"]),
            ),
            ("update file register or roster", Err(())),
            (
                "edit the file register to fix the heading in roster",
                Err(()),
            ),
            ("record file register and", Err(())),
            ("rename file register to roster", Err(())),
        ] {
            for incomplete in [false, true] {
                let (parsed, rest) = split_sentence(clause, incomplete, false, true);
                assert!(rest.is_empty(), "{clause}");
                assert_eq!(parsed.paths.unwrap(), expected, "{clause}");
            }
        }
        for (clause, expected) in [
            ("record new test classes in register", Ok(vec!["register"])),
            ("append the new hours to register", Ok(vec!["register"])),
            ("record results in the register", Err(())),
            ("record class outcomes", Err(())),
        ] {
            assert!(labeled_operands(clause).is_none(), "{clause}");
            assert_eq!(admitted_paths(clause), expected, "{clause}");
        }
        assert!(!directive_syntax("update tests"));
    }

    #[test]
    fn quoted_selectors_follow_replacement_syntax_and_quote_boundaries() {
        assert_eq!(
            replacement_pair(
                "Current text: ‘The team's cabinet is locked’",
                "Replacement: \"The cabinet is open\"",
                true,
            ),
            Some(("The team's cabinet is locked", "The cabinet is open"))
        );
        assert_eq!(
            replacement_pair(
                "Replace 'Don't close the hatch' with 'Keep the hatch open'",
                "",
                true,
            ),
            Some(("Don't close the hatch", "Keep the hatch open"))
        );
        assert_eq!(next_quote("User's profile and team's settings"), None);
        assert_eq!(next_quote("User’s profile and teams’ settings"), None);
        assert_eq!(
            replacement_pair("Change \"requested\" to \"ready\"", "", true),
            Some(("requested", "ready"))
        );
        assert!(!distinctive("requested"));
        assert!(
            admitted_paths("Change \"draft.md\" to \"ready.md\"")
                .unwrap()
                .is_empty()
        );
    }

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
        let Err(error) = project(
            &cas,
            &manifest,
            &snapshot_id,
            &request,
            &mut prompt,
            false,
            || Ok(()),
        ) else {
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
        let other = b"The orientation chapter covers regional storage.\n";
        let manifest = Manifest::new(vec![
            Entry {
                path: "inventory.md".into(),
                kind: EntryKind::File,
                content: cas.put(other).unwrap(),
                size: other.len() as u64,
            },
            Entry {
                path: "handbook.md".into(),
                kind: EntryKind::File,
                content: cas.put(text).unwrap(),
                size: text.len() as u64,
            },
            Entry {
                path: "oversized.txt".into(),
                kind: EntryKind::File,
                content: cas.put(&vec![b'x'; MAX_BLOB_BYTES + 1]).unwrap(),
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
        let mut missing = manifest.clone();
        let oversized = missing
            .entries
            .iter_mut()
            .find(|entry| entry.path == "oversized.txt")
            .unwrap();
        oversized.content = digest_bytes(b"not stored");
        let goal = request("Replace ‘Requested supplies’ with ‘Expected inventory’.");
        let error = project(
            &cas,
            &missing,
            &snapshot_id,
            &goal,
            &mut String::new(),
            false,
            || Ok(()),
        )
        .err()
        .expect("an unread eligible file cannot prove uniqueness");
        assert!(
            error.contains("cannot verify eligible file oversized.txt"),
            "{error}"
        );
        let unrelated = request("Revise the requested rendering.");
        let project_request = |request: &WorkerRequest, prompt: &mut String| {
            project(
                &cas,
                &manifest,
                &snapshot_id,
                request,
                prompt,
                false,
                || Ok(()),
            )
        };
        assert!(project_request(&unrelated, &mut String::new()).is_err());
        for goal in [
            "Replace \"orientation chapter\" with \"opening chapter\".",
            "Revise handbook.md. Replace \"regional storage\" with \"local shelves\".",
        ] {
            assert!(project_request(&request(goal), &mut String::new()).is_err());
        }
        for goal in [
            "Revise handbook.md.",
            "Replace \"Requested supplies\" with \"Expected inventory\".",
            "Revise handbook.md. Replace \"orientation chapter\" with \"opening chapter\".",
        ] {
            let request = request(goal);
            let shown = project_request(&request, &mut String::new()).unwrap();
            assert_eq!(shown.files.len(), 1);
            assert!(shown.files["handbook.md"].span.is_none());
            let mut full_prompt = " ".repeat(crate::MAX_REQUEST_BYTES - 1);
            assert!(project_request(&request, &mut full_prompt).is_err());
        }
    }
}
