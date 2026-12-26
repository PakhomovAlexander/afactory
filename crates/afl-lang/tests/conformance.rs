use afl_lang::ast::{
    ArgumentKind, BinaryOperator, DeclarationKind, DeferredFeature, DispatchKind, Exit,
    ExpressionKind, Guard, HeaderKind, Literal, PatternKind, Postfix, StatementKind, StepKind,
    TypeArgument, TypeKind,
};
use afl_lang::{DiagnosticKind, Span, TokenKind, lex, parse};

const QUICKSTART: &str = include_str!("fixtures/quickstart.afl");
const DEV_ISSUE: &str = include_str!("fixtures/af-dev-issue.afl");
const REVIEW: &str = include_str!("fixtures/review-pipeline.afl");
const RESEARCH: &str = include_str!("fixtures/autoresearch.afl");
const PODCAST: &str = include_str!("fixtures/podcast-episode.afl");
const PARQUET: &str = include_str!("fixtures/parquet-etl.afl");

#[test]
fn quickstart_and_all_blueprints_parse() {
    for (source, workflow, features) in [
        (QUICKSTART, "quick_pr_check", &[][..]),
        (DEV_ISSUE, "develop_af_issue_rc1", &[][..]),
        (REVIEW, "diverse_code_review_and_merge", &[][..]),
        (RESEARCH, "autoresearch_loop", &[][..]),
        (PODCAST, "produce_podcast_episode", &[][..]),
        (
            PARQUET,
            "high_throughput_parquet_etl",
            &[DeferredFeature::ForBatch][..],
        ),
    ] {
        let program = parse(source).unwrap_or_else(|error| panic!("{workflow}: {error}"));
        let declaration = program.declarations.last().unwrap();
        let DeclarationKind::Workflow { name, body } = &declaration.kind else {
            panic!("expected workflow {workflow}");
        };
        assert_eq!(name.kind, workflow);
        assert!(
            body.outputs
                .as_ref()
                .is_some_and(|output| !output.kind.is_empty())
        );
        assert!(body.statements.len() > 4);
        assert_eq!(
            program
                .deferred
                .iter()
                .map(|feature| feature.kind)
                .collect::<Vec<_>>(),
            features,
            "{workflow}",
        );
    }
}

#[test]
fn quickstart_preserves_headers_paths_and_mixed_approval_arguments() {
    let program = parse(QUICKSTART).unwrap();
    let DeclarationKind::Workflow { body, .. } = &program.declarations[3].kind else {
        panic!("expected workflow");
    };
    let HeaderKind::Inputs(inputs) = &body.headers[0].kind else {
        panic!("expected input fields");
    };
    let TypeKind::Named { args, .. } = &inputs[1].kind.ty.kind else {
        panic!("expected type arguments");
    };
    assert!(
        matches!(args[0].kind, TypeArgument::Range { ref start, ref end }
        if start.kind == "1" && end.kind == "999999")
    );
    let StatementKind::Step { step, .. } = &body.statements.last().unwrap().kind else {
        panic!("expected step");
    };
    let StepKind::Call {
        target,
        args,
        approval: Some(approval),
    } = &step.kind
    else {
        panic!("expected approval call");
    };
    assert_eq!(target.kind.version.as_ref().unwrap().kind, "1");
    assert!(matches!(&args[0].kind, ArgumentKind::Named(arg) if arg.name.kind == "repo"));
    assert!(
        matches!(&approval.kind[0].kind, ArgumentKind::Positional(expr)
        if matches!(&expr.kind, ExpressionKind::Postfix { suffixes, .. }
            if matches!(&suffixes[0].kind, Postfix::Member(name) if name.kind == "maintainers")))
    );
    assert!(
        matches!(&approval.kind[1].kind, ArgumentKind::Named(arg) if arg.name.kind == "quorum")
    );
    assert!(slice(QUICKSTART, approval.span).starts_with("with approval("));
}

#[test]
fn revise_dispatch_and_monitor_handler_keep_nested_bodies() {
    let dev = parse(DEV_ISSUE).unwrap();
    let DeclarationKind::Workflow { body, .. } = &dev.declarations.last().unwrap().kind else {
        panic!("expected workflow");
    };
    let revise = body
        .statements
        .iter()
        .find_map(|stmt| match &stmt.kind {
            StatementKind::Step { step, .. } => match &step.kind {
                StepKind::Revise { body, .. } => Some(body),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    assert!(revise.kind.statements.len() >= 6);
    let Exit::ReviseDispatch(dispatch) = &revise.kind.exit.as_ref().unwrap().kind else {
        panic!("expected terminal dispatch");
    };
    assert!(matches!(
        dispatch.arms[0].kind.body.kind.exit.as_ref().unwrap().kind,
        Exit::Break(_)
    ));
    assert!(matches!(
        dispatch
            .fallback
            .as_ref()
            .unwrap()
            .kind
            .exit
            .as_ref()
            .unwrap()
            .kind,
        Exit::Continue(_)
    ));

    let podcast = parse(PODCAST).unwrap();
    let DeclarationKind::Workflow { body, .. } = &podcast.declarations.last().unwrap().kind else {
        panic!("expected workflow");
    };
    let monitor = body
        .statements
        .iter()
        .find_map(|stmt| match &stmt.kind {
            StatementKind::Monitor(monitor) => Some(monitor),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        monitor.grant.as_ref().unwrap().kind.name.kind,
        "reminder_grant"
    );
    let handler = &monitor.handler.as_ref().unwrap().kind;
    assert_eq!(handler.event.kind, "ev");
    let StatementKind::Dispatch(dispatch) = &handler.body.kind.statements[0].kind else {
        panic!("expected handler dispatch");
    };
    assert!(matches!(
        dispatch.arms[0].kind.body.kind.statements[0].kind,
        StatementKind::Step { .. }
    ));
}

#[test]
fn parses_subflows_pure_dispatch_and_bounded_loop_tails() {
    let source = r#"afl 1
subflow total(items: List<Int>, seed: (Int, Bool) = (0, true)) -> Int | none_type {
  limits { max_active_wall: 1m }
  step results = for_each item in items with (max_items: 10) {
    yield item.0
  }
  step result = for item in results acc sum: Int = seed.0 with (max_items: 10) {
    let value = match item {
      some(x) | Present(x) => { emit x },
      none => { emit 0 },
    }
    emit sum + value * 2
  }
  emit branch (result > 0) {
    when result < 10 => { let hint = result
      emit hint }
    else => { emit 0 }
  }
}
"#;
    let program = parse(source).unwrap();
    let DeclarationKind::Subflow {
        result,
        params,
        limits,
        body,
        ..
    } = &program.declarations[0].kind
    else {
        panic!("expected subflow");
    };
    assert!(limits.is_some());
    assert!(matches!(result.kind, TypeKind::Union(_)));
    assert!(matches!(params[1].kind.ty.kind, TypeKind::Tuple(_)));
    let StatementKind::Step { step, .. } = &body.kind.statements[0].kind else {
        panic!("expected for_each step");
    };
    assert!(matches!(&step.kind, StepKind::ForEach(loop_)
        if matches!(loop_.body.kind.exit.as_ref().unwrap().kind, Exit::Yield(_))));
    let StatementKind::Step { step, .. } = &body.kind.statements[1].kind else {
        panic!("expected sequential loop step");
    };
    let StepKind::For {
        accumulator,
        body: loop_body,
        ..
    } = &step.kind
    else {
        panic!("expected sequential loop");
    };
    assert_eq!(accumulator.kind.name.kind, "sum");
    let StatementKind::Let { value, .. } = &loop_body.kind.statements[0].kind else {
        panic!("expected match binding");
    };
    assert!(matches!(&value.kind, ExpressionKind::Dispatch(dispatch)
        if dispatch.kind == DispatchKind::Match
            && matches!(&dispatch.arms[0].kind.guard, Guard::Pattern(pattern)
                if matches!(pattern.kind, PatternKind::Alternatives(_)))));
    let Exit::Emit(expr) = &loop_body.kind.exit.as_ref().unwrap().kind else {
        panic!("expected loop emit");
    };
    assert!(matches!(&expr.kind, ExpressionKind::Binary { rest, .. }
        if rest[0].operator.kind == BinaryOperator::Add
            && matches!(&rest[0].operand.kind, ExpressionKind::Binary { rest, .. }
                if rest[0].operator.kind == BinaryOperator::Mul)));
    assert!(
        matches!(&body.kind.exit.as_ref().unwrap().kind, Exit::Emit(expr)
        if matches!(&expr.kind, ExpressionKind::Dispatch(dispatch)
            if matches!(dispatch.arms[0].kind.guard, Guard::When(_)) && dispatch.fallback.is_some()))
    );
}

#[test]
fn reports_precise_syntax_errors() {
    for (source, expected, snippet) in [
        (
            "afl 1\nworkflow demo { limits { timeout: 10msfoo } }",
            DiagnosticKind::InvalidNumericSuffix,
            "msfoo",
        ),
        (
            "afl 1\nworkflow demo { stray }",
            DiagnosticKind::UnexpectedToken,
            "stray",
        ),
        (
            "afl 1\nworkflow demo { step x = call demo.op(a: [1, 2) }",
            DiagnosticKind::UnexpectedToken,
            ")",
        ),
        (
            "afl 1\nworkflow demo {",
            DiagnosticKind::UnexpectedToken,
            "",
        ),
        (
            "afl 1\nworkflow demo { step x = call demo.op(a: \"bad\\q\") }",
            DiagnosticKind::InvalidString,
            "q",
        ),
        ("afl 10", DiagnosticKind::UnsupportedVersion, "10"),
        (
            "afl 1\nworkflow demo { step x = for a in items acc n: Int = 0 with (max_items: 1) {} }",
            DiagnosticKind::UnexpectedToken,
            "}",
        ),
        (
            "afl 1\nworkflow demo { step x = revise(max_iterations: 1) state {} }",
            DiagnosticKind::MissingReviseExit,
            "}",
        ),
        (
            "afl 1\nworkflow demo { step x = revise(max_iterations: 1) state { branch true { true => { break {} } } } }",
            DiagnosticKind::MissingReviseExit,
            "}",
        ),
        (
            "afl 1\nworkflow demo { let p = branch true { true => { step x = call f()\n emit x } else => { emit 0 } } }",
            DiagnosticKind::UnexpectedToken,
            "step",
        ),
        (
            "afl 1\nworkflow demo { step x = agent.run() with approval(owners) }",
            DiagnosticKind::UnexpectedToken,
            "with",
        ),
    ] {
        let error = parse(source).expect_err(source);
        assert_eq!(error.kind, expected, "{source}: {error}");
        assert_eq!(slice(source, error.span), snippet, "{source}: {error}");
        if snippet.is_empty() {
            assert_eq!(error.span.start, source.len());
        }
    }
}

#[test]
fn spans_count_utf8_bytes_and_preserve_crlf_layout() {
    let source =
        "// 🎧\r\nafl 1\r\nworkflow demo {\r\n  let title = \"雪🦀\\u0021\" // résumé\r\n}";
    let program = parse(source).unwrap();
    let DeclarationKind::Workflow { body, .. } = &program.declarations[0].kind else {
        panic!("expected workflow");
    };
    let StatementKind::Let { value, .. } = &body.statements[0].kind else {
        panic!("expected binding");
    };
    let raw = "\"雪🦀\\u0021\"";
    assert_eq!(value.kind, ExpressionKind::Literal(Literal::String(raw)));
    let start = source.find(raw).unwrap();
    assert_eq!(
        value.span,
        Span {
            start,
            end: start + raw.len()
        }
    );
    assert!(
        lex(source)
            .unwrap()
            .iter()
            .filter(|token| token.kind == TokenKind::Newline)
            .all(|token| token.text == "\r\n")
    );
    let error = parse("afl 1\nworkflow demo { 🦀 }").unwrap_err();
    assert_eq!(slice("afl 1\nworkflow demo { 🦀 }", error.span), "🦀");
}

#[test]
fn rejects_deep_recursion_with_a_diagnostic() {
    let nested = format!(
        "afl 1\nworkflow demo {{ let x = {}0{} }}",
        "(".repeat(500),
        ")".repeat(500)
    );
    assert_eq!(
        parse(&nested).unwrap_err().kind,
        DiagnosticKind::NestingLimit
    );
}

fn slice(source: &str, span: Span) -> &str {
    &source[span.start..span.end]
}

#[test]
fn preserves_top_level_monitor_and_deferred_syntax() {
    let source = r#"afl 1
monitor watch_jobs {
  inputs { ref: Ref<"text/plain", @std/types@1, std.Id@1> }
  obligation cleanup_jobs(on: always) {
    step released = call jobs.release@1(ref: in.ref)
  }
  step ticket = grant(policy.owners) { max_sends: 1 }
  let done = ticket.settled && settled("released")
}
"#;
    let program = parse(source).unwrap();
    assert!(matches!(
        program.declarations[0].kind,
        DeclarationKind::Monitor { .. }
    ));
    assert_eq!(
        program
            .deferred
            .iter()
            .map(|node| (node.kind, slice(source, node.span)))
            .collect::<Vec<_>>(),
        [(DeferredFeature::Monitor, "monitor")],
    );
}

#[test]
fn preserves_monitor_bounds_external_predicate_and_handler() {
    let source = r#"afl 1
workflow demo {
  monitor issue {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: 1)
    mode: on_diff
    every: 1m
    max_polls: 2
    max_events: 1
    until: settled("merged")
    on_event(change) { }
  }
  outputs { done: true }
}
"#;
    let parsed = parse(source).unwrap();
    let DeclarationKind::Workflow { body, .. } = &parsed.declarations[0].kind else {
        panic!("expected workflow");
    };
    let StatementKind::Monitor(monitor) = &body.statements[0].kind else {
        panic!("expected monitor");
    };
    assert_eq!(
        monitor
            .properties
            .iter()
            .map(|p| slice(source, p.span))
            .collect::<Vec<_>>(),
        [
            "watch: github.fetch_issue@2(repo: in.repo, issue_number: 1)",
            "mode: on_diff",
            "every: 1m",
            "max_polls: 2",
            "max_events: 1",
            r#"until: settled("merged")"#,
        ],
    );
    assert_eq!(monitor.handler.as_ref().unwrap().kind.event.kind, "change");
}

#[test]
fn appendix_a_size_suffixes_are_closed() {
    for suffix in ["KiB", "MiB", "GiB", "TiB"] {
        afl_lang::parse(&format!("afl 1\nworkflow w {{ let x = 1{suffix} }}\n")).unwrap();
    }
    assert!(afl_lang::parse("afl 1\nworkflow w { let x = 1B }\n").is_err());
}

#[test]
fn stage5b_grant_obligation_settled_and_hooks_parse_without_deferral() {
    let source = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow stage5b_ok {
  policy {
    allowed_repos: List<git.RepoSlug>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    sha: git.Sha
  }
  obligation release_res(on: always) {
    step alert = call notify.send@1(recipient: policy.owners, message: "cleanup", timeout: 30s)
  }
  hook on_ex on_exhaust(target: tag_grant) for stage5b_ok {
    step alert = call notify.send@1(recipient: policy.owners, message: "exhausted", timeout: 30s)
  }
  hook on_dr on_drain() for stage5b_ok {
    step alert = call notify.send@1(recipient: policy.owners, message: "drained", timeout: 30s)
  }
  hook on_to on_timeout(target: wait_tag) for stage5b_ok {
    step alert = call notify.send@1(recipient: policy.owners, message: "timed out", timeout: 30s)
  }
  step tag_grant = grant(policy.owners) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 2
    expires: 1h
  }
  step wait_tag = call git.tag@1(
    repo: in.repo
    sha: in.sha
    grant: tag_grant
    execution_mode: "suspend_wait"
    suspend_timeout: 10m
    timeout: 2m
  )
  let done = release_res.settled || settled("wait_tag")
  outputs { done: done }
}
"#;
    let program = parse(source).unwrap();
    assert!(
        program.deferred.is_empty(),
        "expected no deferred features, found {:?}",
        program.deferred
    );
}

#[test]
fn obligations_accept_every_exit_mode() {
    for mode in ["always", "error", "cancel", "escalate"] {
        for properties in [
            format!("on: {mode}"),
            format!("\n    on: {mode}\n  "),
            format!("\n    on: {mode} // note\n  "),
        ] {
            let source = format!(
                "afl 1\nworkflow w {{\n  obligation tidy({properties}) {{ let x = 1 }}\n  outputs {{ ok: true }}\n}}\n"
            );
            assert!(
                parse(&source).is_ok(),
                "{source}: {:?}",
                parse(&source).err()
            );
        }
    }
}
