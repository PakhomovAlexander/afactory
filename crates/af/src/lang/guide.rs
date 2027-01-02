use serde_json::{Value, json};

const GATES: [&str; 7] = [
    "Gate 1 — Parse and resolve names",
    "Gate 2 — Verify types and operation signatures",
    "Gate 3 — Verify graph structure, branch coverage and total loop exits",
    "Gate 4 — Check trust flow, policy refinements and principal scope",
    "Gate 5 — Verify decision authority, exact bindings and affine receipts",
    "Gate 6 — Bound wall time, active time and attempts",
    "Gate 7 — Lower and identify the verified offline IR",
];

struct Construct {
    name: &'static str,
    rule: &'static str,
    stage: &'static str,
}

const CONSTRUCTS: &[Construct] = &[
    Construct::new("workflow", "WorkflowDecl", "rc1"),
    Construct::new("subflow", "SubflowDecl", "rc1"),
    Construct::new("inputs", "InputsSection", "rc1"),
    Construct::new("outputs", "OutputsSection", "rc1"),
    Construct::new("limits", "AttrLimits", "rc1"),
    Construct::new("defaults", "DefaultsDecl", "rc1"),
    Construct::new("schema", "SchemaDecl", "rc1"),
    Construct::new("agent", "AgentDecl", "rc1"),
    Construct::new("agent template", "AgentTemplateDecl", "rc1"),
    Construct::new("agent.run", "RunExpr", "rc1"),
    Construct::new("context", "ContextDecl", "rc1"),
    Construct::new("step", "StepStmt", "rc1"),
    Construct::new("let", "LetStmt", "rc1"),
    Construct::new("require", "RequireStmt", "rc1"),
    Construct::new("escalate", "EscalateStmt", "rc1"),
    Construct::new("call", "CallExpr", "rc1"),
    Construct::new("with approval", "WithApproval", "rc1"),
    Construct::new("decide", "DecideExpr", "rc1"),
    Construct::new("branch", "BranchStmt", "rc1"),
    Construct::new("match", "MatchStmt", "rc1"),
    Construct::new("parallel", "ParallelExpr", "rc1"),
    Construct::new("revise", "ReviseExpr", "rc1"),
    Construct::new("for_each", "ForEachExpr", "rc1"),
    Construct::new("for", "SeqForExpr", "rc1"),
    Construct::new("hook", "HookDecl", "rc1"),
    Construct::new("cleanup", "CleanupStmt", "rc1"),
    Construct::new("Optional", "TypeExpr", "rc1"),
    Construct::new("DecisionReceipt", "TypeExpr", "rc1"),
    Construct::new("memory", "MemoryDecl", "stage_4"),
    Construct::new("settled", "IntrinsicCall", "stage_5"),
    Construct::new("monitor", "MonitorExpr", "stage_5"),
    Construct::new("grant", "GrantExpr", "stage_5"),
    Construct::new("obligation", "ObligationStmt", "stage_5"),
    Construct::new("for_batch", "ForBatchExpr", "stage_6"),
    Construct::new("spawn_subrun", "CallExpr", "stage_7"),
];

impl Construct {
    const fn new(name: &'static str, rule: &'static str, stage: &'static str) -> Self {
        Self { name, rule, stage }
    }

    fn aliases(&self) -> &'static [&'static str] {
        match self.name {
            "settled" => &[".settled"],
            "Optional" => &["Maybe"],
            "DecisionReceipt" => &["Receipt"],
            _ => &[],
        }
    }

    fn entry(&self) -> Value {
        let mut entry = available(
            json!({"name": self.name, "ebnf_rule": self.rule}),
            self.stage,
        );
        if !self.aliases().is_empty() {
            entry["aliases"] = Value::Array(
                self.aliases()
                    .iter()
                    .map(|name| available(json!({"name": name}), self.stage))
                    .collect(),
            );
        }
        entry
    }

    fn detail(&self) -> Value {
        let mut entry = self.entry();
        entry
            .as_object_mut()
            .expect("construct entry object")
            .remove("name");
        entry["schema"] = json!("afl/help@1");
        entry["kind"] = json!("construct");
        entry["construct"] = json!(self.name);
        entry["properties"] = json!([]);
        entry["examples"] = json!([]);
        match self.name {
            "agent" => {
                entry["properties"] = json!([
                    property("provider", "Provider", true),
                    property("timeout", "Duration", true),
                    property("read_only", "Bool", false),
                    property("workspace_access", "none | readonly | readwrite", false),
                    property("result_schema", "SchemaName | BundledSchemaId", true),
                    property("model", "Text", false),
                    property("role", "Text", false),
                    property("accepts", "List<OperationRef>", false),
                    property("memory", "List<Memory>", false)
                ]);
                entry["execution_modes"] = json!([
                    {
                        "mode": "zero_tool_read_only",
                        "declaration": "read_only: true with tools omitted or []",
                        "behavior": "Pure text/structured completion in an empty scratch directory; any tool call is rejected with E_READONLY_TOOL_ATTEMPT."
                    },
                    {
                        "mode": "codebase_browsing_read_only",
                        "declaration": "Select afl.tools/1, declare workspace_access: readonly and accepts on the agent, and choose named workspace operations at agent.run.",
                        "behavior": "AF mediates the explicitly chosen workspace read operations inside the admitted directory. The provider CLI runs with native tools disabled. Use af lang tools plan to inspect the locked choices offline."
                    },
                    {
                        "mode": "bounded_implementer",
                        "declaration": "select afl.tools/1, declare accepts: [exec.run@1, git.apply_patch@1] on the writable agent, and set tools: [exec.run@1, git.apply_patch@1] at agent.run",
                        "behavior": "Produces verified PatchCandidate diffs inside an isolated host-admitted implementer checkout."
                    }
                ]);
                entry["examples"] = json!([
                    r#"agent planner { provider: env.agy_neon, timeout: 6m, workspace_access: readonly, accepts: [ws.read_file@1], result_schema: ImplementationPlan }"#,
                    r#"tool read = ws.read_file@1 { path: "README.md" }"#,
                    r#"step plan = agent.run(agent: planner, tools: [read])"#
                ]);
            }
            "schema" => {
                entry["properties"] = json!([property(
                    "field",
                    "Bool | Int | Text | List<T> | Optional<T> | LocalSchema",
                    true
                )]);
                entry["examples"] = json!([
                    r#"schema ImplementationPlan { summary: Text, steps: List<Text>, estimated_minutes: Optional<Int> }"#
                ]);
            }
            "decide" => {
                entry["properties"] = json!([
                    property("choice", "List<Text>", true),
                    property("authorized_choices", "List<Text>", true),
                    property("quorum", "Quorum", true),
                    property("require", "List<OwnerGroup>", false),
                    property("exclude", "List<Principal>", false),
                    property("expires", "Duration", true),
                    property("bind", "List<Expression>", false),
                    property("prompt", "Text", false),
                    property("payload_digest", "Digest", false)
                ]);
                entry["examples"] = json!([
                    r#"decide(choice: ["ok"], authorized_choices: ["ok"], quorum: 1 of policy.owners, expires: 24h, bind: [in.repo, in.target_sha])"#
                ]);
            }
            "hook" => {
                entry["properties"] = json!([
                    property("event", "HookEvent", true),
                    property("filter", "HookFilter", false),
                ]);
                let mut variants = Vec::new();
                for (event, stage, filters) in [
                    (
                        "on_step_start",
                        "rc1",
                        &["none", "target", "expression"][..],
                    ),
                    ("on_step_complete", "rc1", &["none", "target", "expression"]),
                    ("on_error", "rc1", &["none", "target", "expression"]),
                    ("on_budget_threshold", "rc1", &["none", "expression"]),
                    (
                        "on_decision_requested",
                        "rc1",
                        &["none", "target", "expression"],
                    ),
                    ("on_exhaust", "rc1", &["none", "target", "expression"]),
                    ("on_drain", "stage_5", &["none", "target", "expression"]),
                    ("on_timeout", "stage_5", &["none", "target", "expression"]),
                ] {
                    variants.push(json!({"field": "event", "value": event, "availability": stage}));
                    variants.extend(filters.iter().map(
                        |filter| json!({"field": event, "value": filter, "availability": stage}),
                    ));
                }
                entry["enum_variants"] = json!(variants);
            }
            _ => {}
        }
        entry
    }
}

fn property(name: &str, ty: &str, required: bool) -> Value {
    available(
        json!({"name": name, "type": ty, "required": required}),
        "rc1",
    )
}

fn available(mut entry: Value, stage: &str) -> Value {
    entry["availability"] = json!(stage);
    if stage != "rc1" {
        entry["unsupported_error_code"] = json!("E0901");
    }
    entry
}

fn catalog() -> Value {
    let scope = crate::command_catalog::document(&["lang".into()]).expect("AFL command catalog");
    let commands: Vec<_> = scope["commands"]
        .as_array()
        .expect("catalog commands")
        .iter()
        .filter(|entry| entry["runnable"] == true)
        .map(|entry| {
            let cmd = entry["command"].as_str().expect("command name");
            match cmd {
                "af lang restart" => json!({"command": cmd, "availability": "stage_7"}),
                "af lang pkg add" | "af lang pkg export" | "af lang pkg mirror"
                | "af lang pkg import" => available(json!({"command": cmd}), "stage_5"),
                _ => available(json!({"command": cmd}), "rc1"),
            }
        })
        .collect();
    json!({
        "schema": "afl/help@1", "kind": "catalog", "default_opt_mode": "none",
        "constructs": CONSTRUCTS.iter().map(Construct::entry).collect::<Vec<_>>(),
        "commands": commands,
    })
}

pub(super) fn help(construct: Option<&str>, machine: bool) -> i32 {
    if let Some(name) = construct {
        let Some(construct) = CONSTRUCTS
            .iter()
            .find(|c| c.name == name || c.aliases().contains(&name))
        else {
            return super::fail(
                "help",
                std::path::Path::new(name),
                machine,
                "unknown AFL construct",
                1,
            );
        };
        let detail = construct.detail();
        if machine {
            print_json(&detail);
        } else {
            println!(
                "{} ({}, {})",
                construct.name, construct.rule, construct.stage
            );
            for property in detail["properties"].as_array().expect("properties") {
                println!(
                    "  {}  {}",
                    property["name"].as_str().unwrap(),
                    property["type"].as_str().unwrap()
                );
            }
            if let Some(variants) = detail["enum_variants"].as_array() {
                for variant in variants {
                    let field = variant["field"].as_str().unwrap();
                    let value = variant["value"].as_str().unwrap();
                    let stage = variant["availability"].as_str().unwrap();
                    if field == "event" {
                        println!("  {value}  {stage}");
                    } else {
                        println!("    {field} filter: {value}  {stage}");
                    }
                }
            }
            for example in detail["examples"].as_array().expect("examples") {
                println!("  {}", example.as_str().unwrap());
            }
        }
    } else {
        let catalog = catalog();
        if machine {
            print_json(&catalog);
        } else {
            println!("AFL offline RC1 (default optimizer mode: none)\n");
            for gate in GATES {
                println!("{gate}");
            }
            println!("\nCommands");
            for command in catalog["commands"].as_array().expect("commands") {
                println!(
                    "  {}  {}",
                    command["command"].as_str().unwrap(),
                    command["availability"].as_str().unwrap()
                );
            }
            println!("\nConstructs");
            for construct in CONSTRUCTS {
                println!("  {}  {}", construct.name, construct.stage);
            }
            println!("\nUse af lang help <construct> or af lang explain <code>.");
        }
    }
    0
}

type Explanation = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);

fn explanation(code: &str) -> Option<Explanation> {
    Some(match code {
        "E0101" => (
            "Invalid AFL input",
            "The source grammar or compiled IR could not be read.",
            "afl 2",
            &["Use the afl 1 header and repair the indicated syntax."],
        ),
        "E0102" => (
            "Duplicate name",
            "A declaration or property is repeated in the same scope.",
            "workflow w { limits {} limits {} }",
            &["Keep one declaration or give the names distinct identifiers."],
        ),
        "E0201" => (
            "Type or signature mismatch",
            "An expression or operation argument violates its declared type.",
            "step x = call git.tag@1(repo: 42)",
            &["Check the pinned operation signature and pass the required typed arguments."],
        ),
        "E0301" => (
            "Invalid graph reference",
            "The graph references a name or path unavailable at this point.",
            "let x = missing.result",
            &["Declare the referenced value in scope before this use."],
        ),
        "E0305" => (
            "Non-total revision exit",
            "A revise path does not select an exit.",
            r#"afl 1
workflow w {
  step r = revise(initial: { x: 0 }, max_iterations: 2, on_exhaust: emit_state) state {
    let x = 1
  }
}"#,
            &["Give every path a continue, break or abort exit."],
        ),
        "E0401" => (
            "Untrusted effect input",
            "The operation requires stronger argument or control trust.",
            "step x = call git.fetch_pr@1(repo: in.repo, ...)",
            &["Use a trusted observation or declare and check the appropriate policy allowlist."],
        ),
        "E0402" => (
            "Untrusted refinement",
            "An input refinement requires a compatible trusted allowlist.",
            "repo: git.RepoSlug within in.repos",
            &["Declare the allowlist in policy and reference it from the input."],
        ),
        "E0406" => (
            "Unpinned authority group",
            "A decision must use an owner group from the trusted authority directory.",
            "quorum: 1 of in.owners",
            &["Use a policy owner group."],
        ),
        "E0407" => (
            "Effect in a restricted context",
            "This operation is incompatible with the context's purity or authority limits.",
            "A read-only agent requests a write effect.",
            &["Move the effect into an explicitly authorized workflow step."],
        ),
        "E0501" => (
            "Receipt already consumed",
            "A decision receipt can be spent only once.",
            "Two calls endorse_with the same decision.",
            &["Use a fresh decision for each authority-consuming call."],
        ),
        "E0502" => (
            "Receipt crosses an iteration",
            "A receipt cannot be reused across loop iterations.",
            "A loop body endorses a call with an outer receipt.",
            &["Create and consume the receipt in the same iteration."],
        ),
        "E0503" => (
            "Insufficient decision authority",
            "The principal requirements cannot be satisfied or the required exclusions are absent.",
            "Two required seats share one eligible signer.",
            &[
                "Use distinct eligible principals and cover the affected principals with verified exclusions.",
            ],
        ),
        "E0506" => (
            "Unbound decision consumer",
            "An endorsed call must prove an authorized choice and bind every typed business argument.",
            "bind: [in.repo] for git.tag@1(repo: in.repo, sha: in.target_sha)",
            &[
                "Check the diagnostic's source digest before applying its byte edit.",
                "Append in.target_sha to the approve.bind list.",
                "Use require approve is \"ok\" before the call, then run af lang compile again.",
            ],
        ),
        "E0507" => (
            "Untrusted exclusion",
            "Decision exclusions must come from trusted principal data.",
            "exclude: [in.unverified_principals]",
            &["Use the verified affected principals returned by the observation."],
        ),
        "E0605" => (
            "Incomparable benchmark",
            "Benchmark evidence requires matching worker fingerprints.",
            "Baseline and candidate ran on different worker profiles.",
            &["Use one pinned worker fingerprint for the comparison."],
        ),
        "E0701" => (
            "Invalid resource bound",
            "A workflow exceeds a static ceiling or uses a forbidden effect in a bounded region.",
            "revise (max_iterations: 100) exceeds max_active_wall.",
            &["Reduce the declared work or choose a bounded timeout within the workflow limits."],
        ),
        "E0702" => (
            "Missing finite timeout or expiry",
            "A call or decision lacks a required time bound.",
            r#"afl 1
workflow w {
  step vote = decide(choice: ["ok"], authorized_choices: ["ok"], quorum: 1 of policy.owners)
}"#,
            &["Set expires for decisions and a finite timeout on calls or their defaults."],
        ),
        "E0801" => (
            "Invalid simulation suite",
            "The fixture does not satisfy the closed suite contract.",
            "expect: {status: \"succeeded\", effect_calls: 1}",
            &["Keep effect checks in the test report assertions."],
        ),
        "E0802" => (
            "Invalid mock selector",
            "A mock selector is invalid, duplicated or unused.",
            "A mock names a step that never executes.",
            &["Use af lang test --scaffold-mocks and match the reached steps."],
        ),
        "E0803" => (
            "Missing strict mock result",
            "The strict fixture omits a required result field.",
            "A fetch_pr mock omits base_sha.",
            &["Provide all fields of the declared mock result."],
        ),
        "E0804" => (
            "Simulation assertion failed",
            "The observed execution did not match the expected outcome.",
            "The suite expects success and the run cancels.",
            &["Inspect the per-case terminal state and events in the simulation report."],
        ),
        "E0805" => (
            "Simulation input did not match",
            "The declared mock inputs or mounts differ from the observed values.",
            "expect_input declares a different PR number.",
            &["Check the observed arguments and expected inputs before changing the fixture."],
        ),
        "E0806" => (
            "Static prompt matched auth-material redaction filter",
            "A literal prompt string in an agent step matches AF's auth-material filter and will be rejected at runtime by native CLI providers with [E_REDACT_AUTH_MATERIAL].",
            "context.include contains a literal token or login-URL marker substring.",
            &["Reword static prompt text so it does not include literal auth marker substrings."],
        ),
        "E0807" => (
            "Built-in implementer input or mount schema mismatch",
            "An agent call targeting the built-in PatchCandidate implementer declares unknown or missing keys in `input` or `context.mounts`; the runtime implementer rejects unknown or missing fields fail-closed.",
            "input: { round: 1, base_sha: in.sha, base_tree_ref: tree, prior_sha: in.sha, extra_field: \"x\" }",
            &[
                "Pass exact keys [base_sha, base_tree_ref, prior_sha, round] in `input` and [prior_diff, requirements, source_tree] in `context.mounts`.",
                "Move extra instructions or feedback strings into `context.include` instead of `input`.",
            ],
        ),
        "E0901" => (
            "Feature deferred",
            "The recognized construct or option is unavailable in offline RC1.",
            "af lang compile --opt=default workflow.afl",
            &["Use af lang help to inspect availability and choose an RC1 feature."],
        ),
        _ => return None,
    })
}

pub(super) fn explain(code: &str, machine: bool) -> i32 {
    let Some((title, summary, example, steps)) = explanation(code) else {
        return super::fail(
            "explain",
            std::path::Path::new(code),
            machine,
            "unknown AFL diagnostic code",
            1,
        );
    };
    if machine {
        print_json(&json!({
            "schema": "afl/explain@1", "code": code, "title": title, "summary": summary,
            "minimal_counterexample": example, "remediation_steps": steps,
        }));
    } else {
        println!("{code} — {title}\n{summary}\n\n{example}");
        for step in steps {
            println!("  {step}");
        }
    }
    0
}

fn print_json(document: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(document).expect("guide serializes")
    );
}
