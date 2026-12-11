use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use afl_lang::parse;

fn workspace_root() -> PathBuf {
    if let Ok(root) = std::env::var("AF_WORKSPACE_ROOT") {
        let path = PathBuf::from(root);
        if path.join("docs/design/afl-v1/LANGUAGE-SPEC.md").is_file() {
            return path;
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/afl-lang lives two levels below workspace root")
        .to_path_buf()
}

fn load_language_spec() -> String {
    let path = workspace_root().join("docs/design/afl-v1/LANGUAGE-SPEC.md");
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn extract_fenced_blocks(markdown: &str, lang: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut current: Option<(usize, String)> = None;
    let fence = format!("```{lang}");
    for (idx, line) in markdown.lines().enumerate() {
        let trimmed = line.trim();
        if let Some((start_line, ref mut body)) = current {
            if trimmed == "```" {
                blocks.push((start_line, std::mem::take(body)));
                current = None;
            } else {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(line);
            }
        } else if trimmed == fence {
            current = Some((idx + 2, String::new()));
        }
    }
    assert!(
        current.is_none(),
        "unterminated ```{lang} fence in LANGUAGE-SPEC.md"
    );
    blocks
}

fn extract_appendix_a_ebnf(spec: &str) -> String {
    let appendix_start = spec
        .find("## Appendix A.")
        .expect("Appendix A heading present in LANGUAGE-SPEC.md");
    let appendix = &spec[appendix_start..];
    let appendix = appendix.lines().next().map_or(appendix, |heading| {
        let after_heading = &appendix[heading.len()..];
        after_heading
            .split_once("\n## ")
            .map_or(after_heading, |(body, _)| body)
    });
    let blocks = extract_fenced_blocks(appendix, "ebnf");
    assert_eq!(
        blocks.len(),
        1,
        "Appendix A must contain exactly one ebnf block"
    );
    blocks.into_iter().next().unwrap().1
}

/// Parses rules while keeping quoted terminals and character classes opaque.
fn parse_ebnf_rules(ebnf: &str) -> BTreeMap<String, String> {
    let mut rules = BTreeMap::new();
    let mut rule = String::new();
    let mut input = ebnf;
    while let Some(first) = input.chars().next() {
        if let Some(comment) = input.strip_prefix("(*") {
            let (_, tail) = comment.split_once("*)").expect("unterminated EBNF comment");
            rule.push(' ');
            input = tail;
            continue;
        }
        let end = match first {
            '"' | '\'' => Some(first),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(end) = end {
            let mut escaped = false;
            let close = input
                .char_indices()
                .skip(1)
                .find_map(|(idx, ch)| {
                    if escaped {
                        escaped = false;
                    } else if ch == end {
                        return Some(idx + ch.len_utf8());
                    } else {
                        escaped = ch == '\\';
                    }
                    None
                })
                .expect("unterminated EBNF terminal");
            rule.push_str(&input[..close]);
            input = &input[close..];
            continue;
        }
        input = &input[first.len_utf8()..];
        if first != ';' {
            rule.push(first);
            continue;
        }
        let (lhs, rhs) = rule.split_once(":=").expect("missing := in EBNF rule");
        let name = lhs.trim().to_string();
        assert!(
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "invalid EBNF non-terminal name: {name:?}"
        );
        assert!(
            rules.insert(name.clone(), rhs.trim().to_string()).is_none(),
            "duplicate EBNF rule for {name}"
        );
        rule.clear();
    }
    assert!(rule.trim().is_empty(), "unterminated EBNF rule: {rule}");
    rules
}

#[test]
fn appendix_a_reader_preserves_quoted_punctuation_and_skips_comments() {
    let rules = parse_ebnf_rules(
        r#"Program := Token EOF ; (* ignored ; rule *) Token := "(*;*)" | [;] | 'é' ;"#,
    );
    assert_eq!(rules["Token"], r#""(*;*)" | [;] | 'é'"#);
    assert_eq!(
        referenced_symbols(&rules["Program"]),
        BTreeSet::from(["Token".to_owned()])
    );
    assert!(referenced_symbols(&rules["Token"]).is_empty());
}

/// Extracts non-terminal references from an EBNF RHS, ignoring quoted terminals and `[...]` classes.
fn referenced_symbols(rhs: &str) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    let bytes = rhs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == quote {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'[' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b']' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let ident = &rhs[start..i];
                if ident != "EOF" {
                    refs.insert(ident.to_string());
                }
            }
            _ => i += 1,
        }
    }
    refs
}

/// Extracts double-quoted string literals from an EBNF RHS (e.g., ContextualKey alternatives).
fn extract_quoted_literals(rhs: &str) -> Vec<String> {
    let mut literals = Vec::new();
    let bytes = rhs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            literals.push(rhs[start..i].to_string());
            i += 1;
        } else {
            i += 1;
        }
    }
    literals
}

#[test]
fn appendix_a_grammar_is_closed_with_zero_undefined_symbols() {
    let spec = load_language_spec();
    let ebnf = extract_appendix_a_ebnf(&spec);
    let rules = parse_ebnf_rules(&ebnf);

    assert!(
        rules.len() >= 90,
        "expected full Appendix A grammar, got only {} rules",
        rules.len()
    );
    assert!(
        rules.contains_key("Program"),
        "missing start symbol Program"
    );

    // 1. Every referenced non-terminal on any RHS must be defined in Appendix A.
    let mut undefined = BTreeMap::<String, Vec<String>>::new();
    for (lhs, rhs) in &rules {
        for sym in referenced_symbols(rhs) {
            if !rules.contains_key(&sym) {
                undefined.entry(sym).or_default().push(lhs.clone());
            }
        }
    }
    assert!(
        undefined.is_empty(),
        "Appendix A grammar has undefined symbols: {undefined:?}"
    );

    // 2. Every non-terminal must be reachable from Program (except standalone lexer skip rules).
    let mut reachable = BTreeSet::new();
    let mut stack = vec!["Program".to_string()];
    while let Some(sym) = stack.pop() {
        if reachable.insert(sym.clone())
            && let Some(rhs) = rules.get(&sym)
        {
            for next in referenced_symbols(rhs) {
                if !reachable.contains(&next) {
                    stack.push(next);
                }
            }
        }
    }
    let lexer_skip: BTreeSet<&str> = ["WS", "COMMENT"].into_iter().collect();
    let unreachable: Vec<&String> = rules
        .keys()
        .filter(|sym| !reachable.contains(*sym) && !lexer_skip.contains(sym.as_str()))
        .collect();
    assert!(
        unreachable.is_empty(),
        "Appendix A grammar has unreachable productions: {unreachable:?}"
    );
}

#[test]
fn language_spec_afl_fenced_snippets_all_parse() {
    let spec = load_language_spec();
    let blocks = extract_fenced_blocks(&spec, "afl");
    assert!(
        blocks.len() >= 2,
        "expected at least 2 ```afl blocks in LANGUAGE-SPEC.md, found {}",
        blocks.len()
    );

    for (line, block) in blocks {
        let candidate = if block.trim_start().starts_with("afl 1") {
            block
        } else {
            format!("afl 1\nworkflow spec_snippet_line_{line} {{\n{block}\n}}\n")
        };
        parse(&candidate).unwrap_or_else(|error| {
            panic!("LANGUAGE-SPEC.md ```afl block at line {line} failed to parse: {error}")
        });
    }
}

#[test]
fn appendix_a_all_contextual_keys_and_hook_events_parse() {
    let spec = load_language_spec();
    let ebnf = extract_appendix_a_ebnf(&spec);
    let rules = parse_ebnf_rules(&ebnf);

    // Every ContextualKey in Appendix A must parse as both a property key and a member access.
    let contextual_keys = extract_quoted_literals(
        rules
            .get("ContextualKey")
            .expect("ContextualKey rule in Appendix A"),
    );
    assert!(
        contextual_keys.len() >= 50,
        "expected full ContextualKey list, found {}",
        contextual_keys.len()
    );
    for key in &contextual_keys {
        let program = format!(
            "afl 1\nworkflow ck_{key} {{\n  let rec = {{ {key}: 1 }}\n  let val = rec.{key}\n  outputs {{ {key}: val }}\n}}\n"
        );
        parse(&program).unwrap_or_else(|error| {
            panic!("ContextualKey `{key}` failed to parse as MemberName: {error}")
        });
    }

    // Every HookEvent in Appendix A must parse in a HookDecl.
    let hook_events = extract_quoted_literals(
        rules
            .get("HookEvent")
            .expect("HookEvent rule in Appendix A"),
    );
    assert_eq!(hook_events.len(), 8, "expected all 8 HookEvent variants");
    for event in &hook_events {
        let program = format!(
            "afl 1\nworkflow hk_{event} {{\n  hook h {event}(step: \"x\") for event {{\n    let msg = event.id\n  }}\n}}\n"
        );
        parse(&program)
            .unwrap_or_else(|error| panic!("HookEvent `{event}` failed to parse: {error}"));
    }

    // Every NamespaceRoot in Appendix A must parse as RootIdent and QualifiedIdent.
    let roots = extract_quoted_literals(
        rules
            .get("NamespaceRoot")
            .expect("NamespaceRoot rule in Appendix A"),
    );
    assert_eq!(roots.len(), 7, "expected all 7 NamespaceRoot variants");
    for root in &roots {
        let program = format!("afl 1\nworkflow nr_{root} {{\n  let x = {root}.value\n}}\n");
        parse(&program)
            .unwrap_or_else(|error| panic!("NamespaceRoot `{root}` failed to parse: {error}"));
    }
}

#[test]
fn appendix_a_production_closure_doctests_cover_every_rule() {
    let spec = load_language_spec();
    let ebnf = extract_appendix_a_ebnf(&spec);
    let rules = parse_ebnf_rules(&ebnf);

    // Comprehensive AFL v1 doctest corpus covering every syntactic and lexical production
    // in Appendix A. Each entry names the Appendix A rules it exercises.
    let snippets: &[(&[&str], &str)] = &[
        // Top-level declarations, imports, defaults, agent templates, agents, hooks, headers, outputs
        (
            &[
                "Program",
                "TopDecl",
                "ImportDecl",
                "DefaultsDecl",
                "TopItem",
                "AgentTemplateDecl",
                "AgentDecl",
                "WorkflowDecl",
                "WorkflowBody",
                "HeaderSection",
                "InputsSection",
                "PolicySection",
                "PolicyDecl",
                "OutputsSection",
                "FieldDecl",
                "AttrLimits",
                "PkgRef",
                "PropList",
                "Prop",
                "PropSep",
                "Sep",
                "OptNL",
                "WS",
                "COMMENT",
                "NEWLINE",
            ],
            r#"// Appendix A top-level declarations and workflow headers
afl 1

import "@af/git@1" as git

defaults @af/git@1 {
  timeout: 2m,
  retries: 2
}

agent template base_reviewer {
  read_only: true
  timeout: 15m
}

agent global_auditor from base_reviewer {
  provider: env.codex_sol
  model: "gpt-6.2-sol"
}

workflow header_and_top_items {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    pr_number: Int<1..999999> = 42
  }

  policy {
    allowed_repos: List<git.RepoSlug>
    owners: PrincipalGroup
  }

  limits {
    max_active_wall: 1h
    max_wall: 24h
    max_cost_usd: 10
  }

  outputs {
    repo_out: in.repo
  }
}
"#,
        ),
        // Subflow, MonitorDecl, MonitorBody, SubBody, ParamList, Param, MemoryDecl, ContextDecl,
        // HookDecl, HookFilter, CleanupStmt, ObligationStmt, EscalateStmt, RequireStmt
        (
            &[
                "MonitorDecl",
                "MonitorBody",
                "SubflowDecl",
                "SubBody",
                "ParamList",
                "Param",
                "StmtSeq",
                "Stmt",
                "LetStmt",
                "StepStmt",
                "RequireStmt",
                "EscalateStmt",
                "CleanupStmt",
                "ObligationStmt",
                "MemoryDecl",
                "ContextDecl",
                "HookDecl",
                "HookEvent",
                "HookFilter",
                "VoidBlock",
                "MonitorExpr",
                "GrantDecl",
                "OnExhaustVal",
            ],
            r#"afl 1

subflow helper(a: Int, b: Text = "default") -> Text {
  limits {
    max_wall: 5m
  }
  let x: Text = b
  emit x
}

monitor release_watcher {
  inputs {
    channel: Text
  }
  limits {
    max_wall: 7d
  }
  monitor feed {
    every: 5m
    mode: on_diff
    max_polls: 100
    on_exhaust: escalate("poll limit reached")
    grant notify_grant {
      targets: [in.channel]
      max_sends: 5
    }
    on_event(ev) {
      let seen = ev.id
    }
  }
}

workflow stmts_and_decls {
  memory notes: EventLog<Text> {
    scope: run
  }

  context ctx {
    include: [in.title]
    max_tokens: 4096
    on_overflow: fail
  }

  hook budget_alert on_budget_threshold(80) for event {
    let spent = event.cost
  }

  hook step_done on_step_complete(step: "s1") for event {
    let ok = event.ok
  }

  cleanup(on: always) {
    let cleaned = true
  }

  obligation close_ticket(timeout: 10m) {
    let closed = true
  }

  require true else cancel("cancelled")
  require true else escalate("escalated")
  escalate("manual stop")
}
"#,
        ),
        // StepExpr variants: CallExpr + WithApproval + CallTarget, RunExpr, DecideExpr, GrantExpr,
        // ParallelExpr + ParallelArm, BranchStmt + BranchArm + Block + BlockBody,
        // MatchStmt + MatchArm, QuorumSpec, AllOfSpec
        (
            &[
                "StepExpr",
                "WithApproval",
                "CallTarget",
                "CallExpr",
                "RunExpr",
                "DecideExpr",
                "GrantExpr",
                "ParallelExpr",
                "ParallelArm",
                "BranchStmt",
                "BranchArm",
                "MatchStmt",
                "MatchArm",
                "Block",
                "BlockBody",
                "ArgList",
                "Arg",
                "QuorumSpec",
                "AllOfSpec",
            ],
            r#"afl 1

workflow step_exprs {
  step fetched = call git.fetch_pr@1(repo: in.repo, pr_number: 1) with approval(
    policy.maintainers,
    quorum: 1 of policy.maintainers,
    exclude: [all of policy.excluded],
    expires: 24h
  )

  step reviewed = agent.run(agent: auditor, context: ctx, timeout: 15m)

  step approve_step = decide(
    choice: ["approve", "reject"],
    authorized_choices: ["approve"],
    quorum: 2 of policy.owners,
    require: [all of policy.security],
    expires: 12h,
    bind: [in.repo]
  )

  step scoped = grant(policy.owners, timeout: 1h) {
    authority: policy.owners
    scope: in.repo
  }

  step par = parallel(limit: 2) {
    left: call git.fetch_pr@1(in.repo)
    right: optional(timeout: 5m) call git.fetch_pr@1(in.repo)
  }

  step branched = branch in.mode {
    "fast" => { emit 1 }
    when in.flag => {
      let y = 2
      emit y
    }
    else => { emit 0 }
  }

  step matched = match in.opt {
    some(v) => { emit v },
    none => { emit "empty" },
    _ => { emit "other" }
  }
}
"#,
        ),
        // ReviseExpr, ReviseExit, ReviseBranch, ReviseMatch, ReviseBlock, ReviseTerminal,
        // ForBatchExpr, ForEachExpr, SeqForExpr, PathExpr
        (
            &[
                "ReviseExpr",
                "ReviseExit",
                "ReviseBranch",
                "ReviseMatch",
                "ReviseBlock",
                "ReviseTerminal",
                "ForBatchExpr",
                "ForEachExpr",
                "SeqForExpr",
                "PathExpr",
            ],
            r#"afl 1

workflow loops_and_revise {
  step rev1 = revise(max_iterations: 3, initial: { round: 0 }) state {
    let next_round = state.round + 1
    branch next_round >= 3 {
      true => {
        break { round: next_round }
      }
      else => {
        continue { round: next_round }
      }
    }
  }

  step rev2 = revise(max_iterations: 2, initial: { ok: false }) state {
    match state.ok {
      true => { break { ok: true } },
      false => { abort("failed") }
    }
  }

  step batches = for_batch chunk in in.shards with (
    batch_size: 16,
    parallel: 4,
    buffer_batches: 8,
    max_items: 128,
    max_shm_bytes: 64MiB,
    max_batch_shm_bytes: 4MiB
  ) {
    let n = chunk.len
    yield n
  }

  step each = for_each item in in.items with (parallel: 2, max_items: 10) {
    let v = item
    yield v
  }

  step folded = for item in in.items acc total: Int = 0 with (max_items: 10) {
    let next = total + item
    emit next
  }
}
"#,
        ),
        // TypeExpr, PostfixType, TupleType, TypeArg (all 4 variants), ExtId,
        // Pattern, PatternAlt (all 6 variants), PatternList
        (
            &[
                "TypeExpr",
                "PostfixType",
                "TupleType",
                "TypeArg",
                "ExtId",
                "Pattern",
                "PatternAlt",
                "PatternList",
            ],
            r#"afl 1

workflow types_and_patterns {
  inputs {
    union_val: Int | Text
    pair_val: (Int, Text, Bool)
    range_val: Int<1..100>
    schema_val: Record<"@std/agent@1/ReviewReport">
    ext_val: Receipt<@af/git@1>
    short_ext: Receipt<git.merge@1>
  }

  step p = match in.union_val {
    0 | 1 => { emit "small" },
    Ok(x, _) => { emit x },
    some(y) => { emit y },
    none => { emit "none" },
    other => { emit other }
  }
}
"#,
        ),
        // Expressions, BranchExpr, BranchExprArm, MatchExpr, PureMatchArm, PureBlock,
        // OrExpr, AndExpr, CmpExpr, AddExpr, MulExpr, UnaryExpr, PostfixExpr, Primary,
        // IntrinsicCall, RootIdent, OpRef, QualifiedIdent, NamespaceRoot, MemberName,
        // ContextualKey, TupleLit, ListLit, ListElem, RecordLit,
        // Literal, HEX, IDENT, STRING, INT, DURATION, SIZE, BOOL
        (
            &[
                "Expr",
                "BranchExpr",
                "BranchExprArm",
                "MatchExpr",
                "PureMatchArm",
                "PureBlock",
                "OrExpr",
                "AndExpr",
                "CmpExpr",
                "AddExpr",
                "MulExpr",
                "UnaryExpr",
                "PostfixExpr",
                "Primary",
                "IntrinsicCall",
                "RootIdent",
                "OpRef",
                "QualifiedIdent",
                "NamespaceRoot",
                "MemberName",
                "ContextualKey",
                "TupleLit",
                "ListLit",
                "ListElem",
                "RecordLit",
                "Literal",
                "HEX",
                "IDENT",
                "STRING",
                "INT",
                "DURATION",
                "SIZE",
                "BOOL",
            ],
            r#"afl 1

workflow expressions_and_literals {
  let s = "hello\n\t\"\\\u0041"
  let d = 500ms
  let sz = 16KiB
  let sz2 = 2MiB
  let sz3 = 1GiB
  let sz4 = 1TiB
  let n = -42
  let b = !false && true || false
  let cmp = (1 + 2 * 3 - 4 / 2 % 2) == 5 && 1 != 2 && 1 < 2 && 1 <= 2 && 2 > 1 && 2 >= 1
  let checks = (in.x is Text) && (in.repo within policy.allowed_repos)
  let fk = frame_key()
  let st = settled("my_step")
  let sm = some(n)
  let nn = none
  let op = git.merge@1
  let tup = (1, "two", true)
  let lst = [1, 2, all of policy.owners]
  let rec = { step: 1, model: "m", timeout: 10s }
  let idx = lst[0]
  let proj = tup.0
  let call_val = helper(1, "a")
  let br_expr = branch n {
    0 => {
      let z = "zero"
      emit z
    }
    when n > 0 => { emit "pos" }
    else => { emit "neg" }
  }
  let m_expr = match sm {
    some(v) => { emit v },
    none => { emit 0 }
  }
  let roots = [in.a, out.b, policy.c, run.d, env.e, state.f, ev.g]
}
"#,
        ),
    ];

    let mut covered = BTreeSet::new();
    for (idx, (rule_names, source)) in snippets.iter().enumerate() {
        parse(source).unwrap_or_else(|error| {
            panic!("Appendix A doctest snippet #{idx} failed to parse: {error}\n--- source ---\n{source}")
        });
        for name in *rule_names {
            assert!(
                rules.contains_key(*name),
                "doctest snippet #{idx} references unknown Appendix A rule `{name}`"
            );
            covered.insert((*name).to_string());
        }
    }

    let uncovered: Vec<&String> = rules.keys().filter(|r| !covered.contains(*r)).collect();
    assert!(
        uncovered.is_empty(),
        "Appendix A rules missing from parser-closure doctests: {uncovered:?}"
    );
}

#[test]
fn design_doc_afl_scenarios_all_parse() {
    let dir = workspace_root().join("docs/design/afl-v1/scenarios");
    let mut count = 0usize;
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "afl"))
        .collect();
    entries.sort();
    for path in entries {
        let source = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        parse(&source)
            .unwrap_or_else(|error| panic!("scenario {} failed to parse: {error}", path.display()));
        count += 1;
    }
    assert!(
        count >= 4,
        "expected at least 4 design scenarios, found {count}"
    );
}
