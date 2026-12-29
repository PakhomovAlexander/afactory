use af_contracts::task::pipeline::*;
use af_contracts::task::plan::*;
use af_contracts::task::verification::*;
use af_contracts::task::*;
use af_contracts::{PortCardinality, Producer};
use af_graph::task::{OperatorAttemptCost, OperatorSignature};
use af_pipeline_config::task::catalog::*;
use af_runtime::task::TaskRuntime;
use af_runtime::task::code::*;
use af_runtime::task::host::*;
use af_runtime::task::source::SnapshotTaskEnvironment;
use af_source_git::task::*;
use af_source_git::{Entry, EntryKind, Manifest};
use af_store::{Cas, EventStore};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

fn producer() -> Producer {
    Producer::KernelOperation {
        run_id: "task-implementation-test".into(),
        node_id: None,
        operation_id: "capture@1".into(),
    }
}
fn same(input: &str) -> PortAffinityV1 {
    PortAffinityV1::SameAs {
        input: input.into(),
    }
}
fn port(kind: &str, affinity: PortAffinityV1) -> PipelinePortV1 {
    PipelinePortV1 {
        artifact_type: kind.into(),
        cardinality: PortCardinality::One,
        optional: false,
        affinity,
        root_default: None,
        brief: None,
        covers: BTreeSet::new(),
    }
}
fn root(port: &str) -> ValueRefV1 {
    ValueRefV1::Input { port: port.into() }
}
fn from(node: &str, port: &str) -> ValueRefV1 {
    ValueRefV1::Node {
        node: node.into(),
        port: port.into(),
    }
}

fn pipeline(implement: &OperatorSignature, evaluate: &OperatorSignature) -> PipelineDefinition {
    let slot = |name: &str,
                role: &str,
                signature: &OperatorSignature,
                independent: BTreeSet<String>| WorkerSlotV1 {
        worker: format!("fixture/{name}"),
        role: role.into(),
        input_type: signature.worker_input_type.clone().unwrap(),
        output_type: signature.worker_output_type.clone().unwrap(),
        min_attempts: 1,
        max_attempts: 1,
        allow_local_replacement: true,
        independent_from: independent,
        recovery_attempts: None,
    };
    let node = |id: &str, operator, inputs| TaskNodeV1 {
        id: id.into(),
        operator,
        inputs,
        when: None,
    };
    let mut evaluation = node(
        "evaluate",
        TaskOperatorV1::Verify {
            slot: "evaluator".into(),
        },
        BTreeMap::from([
            ("source".into(), from("seal", "snapshot")),
            ("checks".into(), from("check", "result")),
            ("requirements".into(), root("requirements")),
        ]),
    );
    evaluation.when = Some(NodeConditionV1 {
        node: "check".into(),
        outcome: ReceiptOutcomeV1::Passed,
    });
    let mut verification = port(
        VERIFICATION_RESULT_V1,
        PortAffinityV1::DerivedFrom {
            input: "source".into(),
        },
    );
    verification.covers.insert("verified".into());
    PipelineDefinition {
        schema: PipelineSchema::V6,
        name: "fixture/implementation".into(),
        version: "1.0.0".into(),
        contract: PipelineContractV1 {
            inputs: BTreeMap::from([
                (
                    "source".into(),
                    port(SOURCE_TREE_V1, PortAffinityV1::Unbound {}),
                ),
                (
                    "requirements".into(),
                    port("af/Requirements@1", PortAffinityV1::Unbound {}),
                ),
            ]),
            outputs: BTreeMap::from([
                (
                    "snapshot".into(),
                    port(
                        SOURCE_TREE_V1,
                        PortAffinityV1::DerivedFrom {
                            input: "source".into(),
                        },
                    ),
                ),
                ("verification".into(), verification),
            ]),
        },
        accepts: PipelineApplicabilityV1 {
            kinds: BTreeSet::from(["implement".into()]),
            required_facts: BTreeMap::new(),
        },
        slots: BTreeMap::from([
            (
                "implementer".into(),
                slot("implementer", "implement", implement, BTreeSet::new()),
            ),
            (
                "evaluator".into(),
                slot(
                    "evaluator",
                    "evaluate",
                    evaluate,
                    BTreeSet::from(["implementer".into()]),
                ),
            ),
        ]),
        nodes: vec![
            node(
                "implement",
                TaskOperatorV1::Worker {
                    slot: "implementer".into(),
                },
                BTreeMap::from([
                    ("source".into(), root("source")),
                    ("requirements".into(), root("requirements")),
                ]),
            ),
            node(
                "seal",
                TaskOperatorV1::Seal {},
                BTreeMap::from([("candidate".into(), from("implement", "candidate"))]),
            ),
            node(
                "check",
                TaskOperatorV1::Check {
                    checks: BTreeSet::from(["pagination".into()]),
                    remote_checks: BTreeSet::new(),
                },
                BTreeMap::from([("source".into(), from("seal", "snapshot"))]),
            ),
            evaluation,
            node(
                "accept",
                TaskOperatorV1::Accept {},
                BTreeMap::from([
                    ("source".into(), from("seal", "snapshot")),
                    ("checks".into(), from("check", "result")),
                    ("evaluation".into(), from("evaluate", "result")),
                ]),
            ),
        ],
        outputs: BTreeMap::from([
            ("snapshot".into(), from("accept", "snapshot")),
            ("verification".into(), from("accept", "result")),
        ]),
        coverage: BTreeMap::from([("verified".into(), from("accept", "result"))]),
        max_attempts: 3,
        max_parallel: 2,
    }
}

fn worker_inputs(ports: &[&str]) -> Value {
    let properties: serde_json::Map<String,Value> = ports.iter().map(|port| (port.to_string(),json!({"type":"array","minItems":1,"maxItems":1,
        "items":{"type":"object","required":["artifact_id","artifact_type","payload"],"properties":{
            "artifact_id":{"type":"string"},"artifact_type":{"type":"string"},"snapshot_id":{"type":"string"},"payload":{"type":"object"}},"additionalProperties":false}}))).collect();
    json!({"type":"object","required":ports,"properties":properties,"additionalProperties":false})
}

#[test]
fn implementation_seals_s1_and_negative_or_unavailable_checks_skip_the_evaluator() {
    for case in [
        "passed",
        "failed",
        "inconclusive",
        "process_timeout",
        "named_failure",
        "independent_failed",
        "failed_with_independent",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path().join("cas")).unwrap();
        let mut store = EventStore::open(dir.path().join("events.sqlite")).unwrap();
        let command: af_contracts::Command = match case {
            "passed" | "named_failure" | "independent_failed" => serde_json::from_value(json!({"program":"/usr/bin/python3","args":[{"value":"-B","provenance":"literal"},{"value":"-c","provenance":"literal"},{"value":"import pagination; assert pagination.paginate(list(range(7)),2,3) == [2,3,4]","provenance":"literal"}]})).unwrap(),
            "failed" | "failed_with_independent" => af_contracts::Command::new("/usr/bin/python3",vec![af_contracts::Arg::literal("-c"), af_contracts::Arg::literal("raise SystemExit(1)")]),
            "process_timeout" => af_contracts::Command::new("/bin/sh",vec![af_contracts::Arg::literal("-c"),af_contracts::Arg::literal("sleep 1; exit 0")]),
            _ => af_contracts::Command::new("/no-such-af-check",vec![]),
        };
        let policy = CodeTaskPolicy {
            check_process_wall_ms: (case == "process_timeout").then_some(100),
            schema: "af.code-task-policy/1".into(),
            checks: BTreeMap::from([(
                "pagination".into(),
                af_check::CheckDefinition::new("pagination", command),
            )]),
            check_wall_ms: 5000,
            require_container: false,
            warm: None,
            measures: BTreeMap::new(),
            objectives: BTreeMap::new(),
            rust_toolchain: None,
        };
        let policy_id = cas
            .put_json(&serde_json::to_value(&policy).unwrap())
            .unwrap();
        let source = b"def paginate(items, offset=0, limit=2):\n    return items\n";
        let file = cas.put(source).unwrap();
        let original = Manifest::new(vec![Entry {
            path: "pagination.py".into(),
            kind: EntryKind::File,
            content: file,
            size: source.len() as u64,
        }])
        .unwrap();
        let origin = cas
            .put_json(&json!({"schema":"af.task-source-origin/3","kind":"captured","repository_id":"fixture","source_revision":null,"content_digest":original.content_digest()}))
            .unwrap();
        let s0 = capture_snapshot(&cas, &original, &origin, None).unwrap();
        let source_input = source_tree(&cas, producer(), &s0, vec![]).unwrap();
        let requirements = cas
            .put_artifact(
                "af/Requirements@1",
                producer(),
                vec![],
                None,
                json!({"text":"Implement offset/limit pagination"}),
            )
            .unwrap()
            .0;
        let mut task = TaskRevisionV1 {
            previous_revision_id: None,
            task_id:format!("pagination-{case}"),revision:1,kind:"implement".into(),goal:"Implement this Jira ticket: offset/limit pagination".into(),
            inputs:BTreeMap::from([("source".into(),source_input), ("requirements".into(),ArtifactInputV1 {artifact_ids:vec![requirements.clone()],artifact_type:"af/Requirements@1".into(),cardinality:PortCardinality::One,snapshot_id:None})]),
            required_outputs:serde_json::from_value(json!({"snapshot":{"artifact_type":SOURCE_TREE_V1,"cardinality":"one"},"verification":{"artifact_type":VERIFICATION_RESULT_V1,"cardinality":"one"}})).unwrap(),
            acceptance:serde_json::from_value(json!({"verified":{"evidence_type":VERIFICATION_RESULT_V1,"verifier_policy":policy_id}})).unwrap(),
            provenance:TaskProvenanceV1 {adapter_id:origin,input_artifact_ids:vec![requirements]},
            authority:TaskAuthorityV1 {policy_id:policy_id.clone(),allowed_effects:BTreeSet::from(["read-source".into(),"write-source".into(),"execute-checks".into()]),data_destinations:BTreeSet::new()},
            limits:TaskLimitsV1 {tokens:1000,max_attempts:3,deadline_unix_ms:SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64+60_000,
                verification:VerificationReserveV1 {tokens:200,attempts:2,wall_ms:10000}},
            strategy:"small".into(),pipeline:serde_json::from_value(json!({"name":"fixture/implementation","fallback":"refuse"})).unwrap(),facts:BTreeMap::new(),
        };
        let implement = OperatorSignature {
            unbound_allowed: Default::default(),
            contract: PipelineContractV1 {
                inputs: BTreeMap::from([
                    (
                        "source".into(),
                        port(SOURCE_TREE_V1, PortAffinityV1::Unbound {}),
                    ),
                    (
                        "requirements".into(),
                        port("af/Requirements@1", PortAffinityV1::Unbound {}),
                    ),
                ]),
                outputs: BTreeMap::from([
                    (
                        "report".into(),
                        port("af/ImplementationReport@1", same("source")),
                    ),
                    ("candidate".into(), port(CANDIDATE_TREE_V1, same("source"))),
                ]),
            },
            effects: BTreeSet::from(["write-source".into()]),
            evidence: BTreeMap::new(),
            retains: BTreeMap::new(),
            roles: BTreeSet::from(["implement".into()]),
            worker_input_type: Some("af/ImplementationInput@1".into()),
            worker_output_type: Some("af/ImplementationReport@1".into()),
            outcome_port: None,
            attempt: Some(OperatorAttemptCost {
                tokens: 0,
                wall_ms: 5000,
            }),
        };
        let mut evaluate = implement.clone();
        evaluate
            .contract
            .inputs
            .insert("checks".into(), port(TASK_CHECK_RECEIPT_V2, same("source")));
        evaluate.contract.outputs =
            BTreeMap::from([("result".into(), port(TASK_EVALUATION_V1, same("source")))]);
        evaluate.effects = BTreeSet::from(["read-source".into()]);
        evaluate.evidence =
            BTreeMap::from([("result".into(), BTreeSet::from([policy_id.clone()]))]);
        evaluate.roles = BTreeSet::from(["evaluate".into()]);
        evaluate.worker_input_type = Some("af/EvaluationInput@1".into());
        evaluate.worker_output_type = Some(TASK_EVALUATION_V1.into());
        evaluate.outcome_port = Some("result".into());
        evaluate.retains = BTreeMap::from([(
            "result".into(),
            BTreeSet::from(["requirements".into(), "checks".into()]),
        )]);
        let mut pipeline = pipeline(&implement, &evaluate);
        if case == "named_failure" {
            task.acceptance
                .insert("second".into(), task.acceptance["verified"].clone());
            task.required_outputs.insert(
                "second_verification".into(),
                task.required_outputs["verification"].clone(),
            );
            task.limits.max_attempts = 4;
            task.limits.verification.attempts = 3;
            task.limits.verification.wall_ms = 15000;
            pipeline.max_attempts = 4;
            let mut slot = pipeline.slots["evaluator"].clone();
            slot.worker = "fixture/negative".into();
            pipeline.slots.insert("negative".into(), slot);
            let mut verifier = pipeline
                .nodes
                .iter()
                .find(|n| n.id == "evaluate")
                .unwrap()
                .clone();
            verifier.id = "evaluate_negative".into();
            verifier.operator = TaskOperatorV1::Verify {
                slot: "negative".into(),
            };
            pipeline.nodes.push(verifier);
            let mut accept = pipeline
                .nodes
                .iter()
                .find(|n| n.id == "accept")
                .unwrap()
                .clone();
            accept.id = "accept_negative".into();
            accept
                .inputs
                .insert("evaluation".into(), from("evaluate_negative", "result"));
            pipeline.nodes.push(accept);
            let mut port = pipeline.contract.outputs["verification"].clone();
            port.covers = BTreeSet::from(["second".into()]);
            pipeline
                .contract
                .outputs
                .insert("second_verification".into(), port);
            pipeline.outputs.insert(
                "second_verification".into(),
                from("accept_negative", "result"),
            );
            pipeline
                .coverage
                .insert("second".into(), from("accept_negative", "result"));
        }
        if matches!(case, "independent_failed" | "failed_with_independent") {
            // A separate, declared Worker is outside the successful acceptance chain.
            // Give this new four-Attempt fixture its exact bound; existing cases stay unchanged.
            task.limits.max_attempts = 4;
            pipeline.max_attempts = 4;
            let mut slot = pipeline.slots["implementer"].clone();
            slot.worker = "fixture/independent".into();
            slot.min_attempts = 0;
            pipeline.slots.insert("independent".into(), slot);
            let mut node = pipeline.nodes[0].clone();
            node.id = "independent".into();
            node.operator = TaskOperatorV1::Worker {
                slot: "independent".into(),
            };
            pipeline.nodes.push(node);
        }
        let mut compiler = TaskPlanCompiler::new(
            policy_id.clone(),
            policy_id.clone(),
            code_signatures(&policy_id, &policy).unwrap(),
            task.acceptance
                .keys()
                .map(|name| (name.clone(), "snapshot".into()))
                .collect(),
            IndependencePolicyV1::default(),
        )
        .unwrap();
        let mut packages = vec![(
            pipeline.name.clone(),
            BTreeMap::from([(
                "pipeline.toml".into(),
                toml::to_string(&pipeline).unwrap().into_bytes(),
            )]),
        )];
        for (name, signature, script, output_port, output_schema) in [
            (
                "implementer",
                implement,
                r#"import json,sys
request=json.load(sys.stdin)
open('pagination.py','w').write('def paginate(items, offset=0, limit=2):\n    return items[offset:offset+limit]\n')
print(json.dumps({'schema':'af.worker-reply/1','outputs':{'report':[{'summary':'Implemented pagination'}]}}))
"#,
                "report",
                json!({"type":"object","additionalProperties":false,"required":["summary"],"properties":{"summary":{"type":"string"}}}),
            ),
            (
                "evaluator",
                evaluate,
                r#"import json,sys,runpy
request=json.load(sys.stdin)
assert request['inputs']['checks'][0]['payload']['outcome']=='passed'
scope=runpy.run_path('pagination.py')
assert scope['paginate'](list(range(7)),2,3)==[2,3,4]
print(json.dumps({'schema':'af.worker-reply/1','outputs':{'result':[{'outcome':'passed','reason':'Verified offset and limit on the sealed source'}]}}))
"#,
                "result",
                json!({"type":"object","additionalProperties":false,"required":["outcome","reason"],"properties":{"outcome":{"enum":["passed","failed","inconclusive"]},"reason":{"type":"string","minLength":1}}}),
            ),
        ] {
            let inputs: Vec<_> = signature
                .contract
                .inputs
                .keys()
                .map(String::as_str)
                .collect();
            let input_schema = worker_inputs(&inputs);
            let manifest = TaskWorkerManifest {schema:"af.worker/1".into(),name:format!("fixture/{name}"),version:"1.0.0".into(),signature,
                runner:TaskWorkerRunner::Command {command:serde_json::from_value(json!({"program":"/usr/bin/python3","args":[{"value":"-B","provenance":"literal"},{"value":"@package/worker.py","provenance":"literal"}]})).unwrap()}};
            packages.push((
                manifest.name.clone(),
                BTreeMap::from([
                    (
                        "worker.toml".into(),
                        toml::to_string(&manifest).unwrap().into_bytes(),
                    ),
                    (
                        "input.schema.json".into(),
                        serde_json::to_vec(&input_schema).unwrap(),
                    ),
                    (
                        format!("outputs/{output_port}.schema.json"),
                        serde_json::to_vec(&output_schema).unwrap(),
                    ),
                    ("worker.py".into(), script.as_bytes().to_vec()),
                ]),
            ));
        }
        if case == "named_failure" {
            let mut files = packages
                .iter()
                .find(|(name, _)| name == "fixture/evaluator")
                .unwrap()
                .1
                .clone();
            let mut worker: TaskWorkerManifest =
                toml::from_str(std::str::from_utf8(&files["worker.toml"]).unwrap()).unwrap();
            worker.name = "fixture/negative".into();
            files.insert(
                "worker.toml".into(),
                toml::to_string(&worker).unwrap().into_bytes(),
            );
            let script = String::from_utf8(files["worker.py"].clone())
                .unwrap()
                .replace("'outcome':'passed'", "'outcome':'failed'");
            files.insert("worker.py".into(), script.into_bytes());
            packages.push(("fixture/negative".into(), files));
        }
        if matches!(case, "independent_failed" | "failed_with_independent") {
            let mut files = packages
                .iter()
                .find(|(name, _)| name == "fixture/implementer")
                .unwrap()
                .1
                .clone();
            let mut manifest: TaskWorkerManifest =
                toml::from_str(std::str::from_utf8(&files["worker.toml"]).unwrap()).unwrap();
            manifest.name = "fixture/independent".into();
            files.insert(
                "worker.toml".into(),
                toml::to_string(&manifest).unwrap().into_bytes(),
            );
            files.insert("worker.py".into(), b"import sys; sys.exit(7)\n".to_vec());
            packages.push((manifest.name, files));
        }
        if case == "passed"
            && let Some(destination) = std::env::var_os("AF_WRITE_TASK_FIXTURE")
        {
            export_fixture(
                std::path::Path::new(&destination),
                source,
                &task,
                &policy,
                &packages,
            );
        }
        for (name, files) in packages {
            let pin = TaskPackagePin {
                version: "1.0.0".into(),
                path: "package".into(),
                digest: af_pipeline_config::lock::package_digest_from_files(&files),
            };
            compiler
                .capture_package(
                    &cas,
                    &name,
                    &pin,
                    &files
                        .into_iter()
                        .map(|(p, b)| (format!("package/{p}"), b))
                        .collect(),
                )
                .unwrap();
            if name != pipeline.name {
                compiler
                    .bind_worker(
                        &name,
                        AdmittedWorkerSettings {
                            execution: WorkerExecutionV4::Command {},
                            invocation_policy_id: policy_id.clone(),
                        },
                    )
                    .unwrap();
            }
        }
        let revision = cas
            .put_artifact(
                TASK_REVISION_V1,
                producer(),
                vec![],
                None,
                serde_json::to_value(&task).unwrap(),
            )
            .unwrap()
            .0;
        let (plan, graph) = compiler.compile(&cas, &revision, &pipeline.name).unwrap();
        let plan_id = cas
            .put_artifact(
                EXECUTION_PLAN_V6,
                producer(),
                vec![],
                None,
                serde_json::to_value(&plan).unwrap(),
            )
            .unwrap()
            .0;
        let domain = CodeTaskDomain::captured(&cas, &policy_id, graph.clone()).unwrap();
        let environment = SnapshotTaskEnvironment {
            policy: policy.isolation(),
        };
        let host = CapturedTaskHost::capture_with_models(
            &cas,
            &compiler,
            &task,
            &plan,
            graph,
            &environment,
            &domain,
            &BTreeMap::new(),
        )
        .unwrap();
        let authority = CapturedTaskAuthority::new(&compiler, &host, &NoTaskDeveloper);
        let lease = store
            .open_task(&cas, &revision, "test-writer", 60_000)
            .unwrap();
        store
            .propose_task_plan(&cas, &lease, &plan_id, &authority)
            .unwrap();
        store.admit_task_plan(&cas, &lease, &authority).unwrap();
        let runtime = TaskRuntime::new(&mut store, &cas, lease.clone(), &authority, &host).unwrap();
        let report = runtime.execute().unwrap();
        let state = runtime.projection().unwrap();
        let execution = state.execution.as_ref().unwrap();
        assert!(
            execution.outputs.contains_key("root.nodes.accept"),
            "{case}: {report:?}"
        );
        assert_eq!(
            execution.budget.begun_attempts(),
            match case {
                "passed" => 3,
                "independent_failed" | "named_failure" => 4,
                "failed_with_independent" => 3,
                _ => 2,
            },
            "{case}: {report:?}"
        );
        assert_eq!(
            execution.outputs.contains_key("root.nodes.evaluate"),
            matches!(case, "passed" | "named_failure" | "independent_failed")
        );
        let result = domain.result(&cas, &state, &report).unwrap();
        assert_eq!(
            result.acceptance,
            match case {
                "passed" => TaskAcceptanceV1::Satisfied,
                "failed" | "named_failure" | "failed_with_independent" =>
                    TaskAcceptanceV1::Unsatisfied,
                _ => TaskAcceptanceV1::Inconclusive,
            }
        );
        if case == "named_failure" {
            assert_eq!(
                result.missing_obligations,
                BTreeSet::from(["second".into()])
            );
            assert_eq!(
                result.evidence.len(),
                2,
                "The unrelated passing receipt cannot mask the named failed obligation"
            );
        }
        if matches!(case, "independent_failed" | "failed_with_independent") {
            assert_eq!(result.execution, TaskExecutionV1::Exhausted);
            if case == "independent_failed" {
                assert_eq!(result.domain_conclusion, "incomplete");
                assert!(
                    result.missing_obligations.is_empty(),
                    "the public verification did pass"
                );
            } else {
                assert_eq!(result.domain_conclusion, "changes_requested");
                assert_eq!(
                    result.missing_obligations,
                    BTreeSet::from(["verified".into()]),
                    "the genuine failed receipt remains a negative acceptance verdict"
                );
            }
            assert!(!result.evidence.is_empty());
            assert!(matches!(
                report.outcome("root.nodes.independent"),
                Some(af_graph::NodeOutcome::Failed { .. })
            ));
            domain.validate_result(&cas, &task, &result).unwrap();
        }
        let s1 = result.outputs["snapshot"].snapshot_id.as_ref().unwrap();
        assert_ne!(s1, &s0);
        let (snapshot, manifest) = read_snapshot(&cas, s1).unwrap();
        assert_eq!(snapshot.parent_snapshot_id.as_ref(), Some(&s0));
        assert!(
            String::from_utf8(
                cas.get(&manifest.get("pagination.py").unwrap().content)
                    .unwrap()
            )
            .unwrap()
            .contains("items[offset:offset+limit]")
        );
        assert_eq!(read_snapshot(&cas, &s0).unwrap().1, original);
        if case == "passed" {
            // A plausible positive wrapper is insufficient: final acceptance must independently
            // recheck the actual check/evaluator chain and the plan that produced it.
            for field in ["evaluation_id", "plan_id"] {
                let evidence_id = result.evidence.iter().next().unwrap();
                let mut evidence: af_contracts::ArtifactEnvelope =
                    serde_json::from_value(cas.get_json(evidence_id).unwrap()).unwrap();
                evidence.payload[field] = json!(policy_id);
                let forged_id = cas
                    .put_artifact(
                        &evidence.artifact_type,
                        evidence.producer,
                        evidence.input_artifacts,
                        evidence.subject_snapshot_id,
                        evidence.payload,
                    )
                    .unwrap()
                    .0;
                let mut forged = result.clone();
                forged.evidence = BTreeSet::from([forged_id]);
                assert!(
                    domain.validate_result(&cas, &task, &forged).is_err(),
                    "forged {field} accepted"
                );
            }
        }
        if case == "passed" {
            // Reconstruct a valid envelope chain with unchanged positive payloads but replace
            // the exact requirements provenance. Domain validation must reject this proof.
            for stale in [false, true] {
                let original_id = result.evidence.iter().next().unwrap();
                let mut receipt: af_contracts::ArtifactEnvelope =
                    serde_json::from_value(cas.get_json(original_id).unwrap()).unwrap();
                let evaluation_id = receipt.payload["evaluation_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let mut evaluation: af_contracts::ArtifactEnvelope =
                    serde_json::from_value(cas.get_json(&evaluation_id).unwrap()).unwrap();
                evaluation
                    .input_artifacts
                    .retain(|id| !task.inputs["requirements"].artifact_ids.contains(id));
                if stale {
                    let other = cas
                        .put_artifact(
                            "af/Requirements@1",
                            producer(),
                            vec![],
                            None,
                            json!({"text":"Another ticket"}),
                        )
                        .unwrap()
                        .0;
                    evaluation.input_artifacts.push(other);
                }
                let forged_evaluation = cas
                    .put_artifact(
                        &evaluation.artifact_type,
                        evaluation.producer,
                        evaluation.input_artifacts,
                        evaluation.subject_snapshot_id,
                        evaluation.payload,
                    )
                    .unwrap()
                    .0;
                receipt.payload["evaluation_id"] = json!(forged_evaluation);
                for id in &mut receipt.input_artifacts {
                    if id == &evaluation_id {
                        *id = forged_evaluation.clone();
                    }
                }
                let forged_id = cas
                    .put_artifact(
                        &receipt.artifact_type,
                        receipt.producer,
                        receipt.input_artifacts,
                        receipt.subject_snapshot_id,
                        receipt.payload,
                    )
                    .unwrap()
                    .0;
                let mut forged = result.clone();
                forged.evidence = BTreeSet::from([forged_id]);
                let error = domain.validate_result(&cas, &task, &forged).unwrap_err();
                assert!(error.contains("exact Task Requirements"), "{error}");
            }
        }
        let result_id = cas
            .put_artifact(
                TASK_RESULT_V1,
                producer(),
                vec![],
                None,
                serde_json::to_value(result).unwrap(),
            )
            .unwrap()
            .0;
        runtime.finish(&result_id).unwrap();
        if matches!(case, "independent_failed" | "failed_with_independent") {
            let final_state = runtime.projection().unwrap();
            assert_eq!(
                final_state.phase,
                TaskPhaseV1::Finished {
                    result_id: result_id.clone()
                }
            );
            let begun = final_state
                .execution
                .as_ref()
                .unwrap()
                .budget
                .begun_attempts();
            drop(runtime);
            drop(store);
            let mut reopened = EventStore::open(dir.path().join("events.sqlite")).unwrap();
            let replay = reopened
                .task_projection(&cas, &task.task_id)
                .unwrap()
                .unwrap();
            assert_eq!(replay.phase, final_state.phase);
            assert_eq!(
                replay.execution.as_ref().unwrap().outputs,
                final_state.execution.as_ref().unwrap().outputs
            );
            assert_eq!(
                replay.execution.as_ref().unwrap().budget.committed_tokens(),
                0
            );
            assert_eq!(
                replay.execution.as_ref().unwrap().budget.begun_attempts(),
                begun
            );
            let prefix = reopened
                .len(&af_store::store::task::task_run_id(&task.task_id).unwrap())
                .unwrap();
            assert!(TaskRuntime::new(&mut reopened, &cas, lease, &authority, &host).is_err());
            assert_eq!(
                reopened
                    .len(&af_store::store::task::task_run_id(&task.task_id).unwrap())
                    .unwrap(),
                prefix
            );
        }
    }
}

/// Explicit fixture-generation mode. Normal tests never write into the repository. The
/// exported CLI fixture uses the same typed definitions and digest routine as this test.
fn export_fixture(
    destination: &std::path::Path,
    source: &[u8],
    task: &TaskRevisionV1,
    policy: &CodeTaskPolicy,
    packages: &[(String, BTreeMap<String, Vec<u8>>)],
) {
    assert!(
        !destination.exists(),
        "fixture export requires an absent destination"
    );
    std::fs::create_dir_all(destination.join(".af")).unwrap();
    std::fs::write(destination.join("pagination.py"), source).unwrap();
    let mut pins = BTreeMap::new();
    for (name, files) in packages {
        let path = format!(".af/task-packages/{name}");
        pins.insert(
            name.clone(),
            TaskPackagePin {
                version: "1.0.0".into(),
                path: path.clone(),
                digest: af_pipeline_config::lock::package_digest_from_files(files),
            },
        );
        for (file, bytes) in files {
            let path = destination.join(&path).join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }
    std::fs::write(
        destination.join(".af/code-policy.toml"),
        toml::to_string(policy).unwrap(),
    )
    .unwrap();
    let catalog = json!({"schema":"af.task-catalog/2","code_policy":".af/code-policy.toml","packages":pins,"independence":IndependencePolicyV1::default()});
    std::fs::write(
        destination.join(".af/task-catalog.toml"),
        toml::to_string(&catalog).unwrap(),
    )
    .unwrap();
    let file = json!({"schema":"af.task-file/1","task_id":"pagination-cli","kind":"implement","goal":task.goal,
        "pipeline":task.pipeline,"strategy":task.strategy,"facts":task.facts,"limits":{"tokens":task.limits.tokens,
            "max_attempts":task.limits.max_attempts,"wall_ms":60000,"verification":task.limits.verification}});
    std::fs::write(
        destination.join("ticket.json"),
        serde_json::to_string_pretty(&file).unwrap() + "\n",
    )
    .unwrap();
}

/// Deterministic fault injection (B9, #1098 / #1006): forcing `lease_expired` mid-check-attempt
/// must fail closed with `WRITER_LOST`, never silently omit or fabricate a `TaskCheckReceiptV2`,
/// and leave the pending check attempt for successor recovery to execute and record completely.
#[test]
fn forced_lease_expiry_mid_check_attempt_never_omits_check_receipt_and_recovers_on_successor() {
    use af_contracts::task::execution::TaskAttemptResultV1;
    use af_runtime::task::lease::{LeaseTiming, WRITER_LOST};
    use af_store::store::task::execution::TaskAbandonCause;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const LEASE_MS: u64 = 3_000;
    let dir = tempfile::tempdir().unwrap();
    let markers = tempfile::tempdir().unwrap();
    let ready = markers.path().join("check-ready");
    let proceed = markers.path().join("check-proceed");
    let db_path = dir.path().join("events.sqlite");
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let mut store = EventStore::open(&db_path).unwrap();

    let check_script = format!(
        concat!(
            "import os, pathlib, time, pagination\n",
            "ready = pathlib.Path({ready:?})\n",
            "proceed = pathlib.Path({proceed:?})\n",
            "ready.write_text(str(os.getpid()))\n",
            "deadline = time.monotonic() + 30.0\n",
            "while not proceed.exists() and time.monotonic() < deadline:\n",
            "    time.sleep(0.02)\n",
            "assert proceed.exists(), 'check did not receive proceed marker'\n",
            "assert pagination.paginate(list(range(7)), 2, 3) == [2, 3, 4]\n",
        ),
        ready = ready.to_str().unwrap(),
        proceed = proceed.to_str().unwrap(),
    );
    let command: af_contracts::Command = af_contracts::Command::new(
        "/usr/bin/python3",
        vec![
            af_contracts::Arg::literal("-B"),
            af_contracts::Arg::literal("-c"),
            af_contracts::Arg::literal(check_script),
        ],
    );
    let policy = CodeTaskPolicy {
        check_process_wall_ms: None,
        schema: "af.code-task-policy/1".into(),
        checks: BTreeMap::from([(
            "pagination".into(),
            af_check::CheckDefinition::new("pagination", command),
        )]),
        check_wall_ms: 30_000,
        require_container: false,
        warm: None,
        measures: BTreeMap::new(),
        objectives: BTreeMap::new(),
        rust_toolchain: None,
    };
    let policy_id = cas
        .put_json(&serde_json::to_value(&policy).unwrap())
        .unwrap();
    let source = b"def paginate(items, offset=0, limit=2):\n    return items\n";
    let file = cas.put(source).unwrap();
    let original = Manifest::new(vec![Entry {
        path: "pagination.py".into(),
        kind: EntryKind::File,
        content: file,
        size: source.len() as u64,
    }])
    .unwrap();
    let origin = cas
        .put_json(&json!({"schema":"af.task-source-origin/3","kind":"captured","repository_id":"fixture","source_revision":null,"content_digest":original.content_digest()}))
        .unwrap();
    let s0 = capture_snapshot(&cas, &original, &origin, None).unwrap();
    let source_input = source_tree(&cas, producer(), &s0, vec![]).unwrap();
    let requirements = cas
        .put_artifact(
            "af/Requirements@1",
            producer(),
            vec![],
            None,
            json!({"text":"Implement offset/limit pagination"}),
        )
        .unwrap()
        .0;
    let task = TaskRevisionV1 {
        previous_revision_id: None,
        task_id: "pagination-lease-expired-check".into(),
        revision: 1,
        kind: "implement".into(),
        goal: "Implement offset/limit pagination with lease-expiry recovery".into(),
        inputs: BTreeMap::from([
            ("source".into(), source_input),
            (
                "requirements".into(),
                ArtifactInputV1 {
                    artifact_ids: vec![requirements.clone()],
                    artifact_type: "af/Requirements@1".into(),
                    cardinality: PortCardinality::One,
                    snapshot_id: None,
                },
            ),
        ]),
        required_outputs: serde_json::from_value(json!({
            "snapshot":{"artifact_type":SOURCE_TREE_V1,"cardinality":"one"},
            "verification":{"artifact_type":VERIFICATION_RESULT_V1,"cardinality":"one"}
        }))
        .unwrap(),
        acceptance: serde_json::from_value(json!({
            "verified":{"evidence_type":VERIFICATION_RESULT_V1,"verifier_policy":policy_id}
        }))
        .unwrap(),
        provenance: TaskProvenanceV1 {
            adapter_id: origin,
            input_artifact_ids: vec![requirements],
        },
        authority: TaskAuthorityV1 {
            policy_id: policy_id.clone(),
            allowed_effects: BTreeSet::from([
                "read-source".into(),
                "write-source".into(),
                "execute-checks".into(),
            ]),
            data_destinations: BTreeSet::new(),
        },
        limits: TaskLimitsV1 {
            tokens: 1000,
            max_attempts: 4,
            deadline_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                + 120_000,
            verification: VerificationReserveV1 {
                tokens: 200,
                attempts: 2,
                wall_ms: 45_000,
            },
        },
        strategy: "small".into(),
        pipeline: serde_json::from_value(
            json!({"name":"fixture/implementation","fallback":"refuse"}),
        )
        .unwrap(),
        facts: BTreeMap::new(),
    };
    let implement = OperatorSignature {
        unbound_allowed: Default::default(),
        contract: PipelineContractV1 {
            inputs: BTreeMap::from([
                (
                    "source".into(),
                    port(SOURCE_TREE_V1, PortAffinityV1::Unbound {}),
                ),
                (
                    "requirements".into(),
                    port("af/Requirements@1", PortAffinityV1::Unbound {}),
                ),
            ]),
            outputs: BTreeMap::from([
                (
                    "report".into(),
                    port("af/ImplementationReport@1", same("source")),
                ),
                ("candidate".into(), port(CANDIDATE_TREE_V1, same("source"))),
            ]),
        },
        effects: BTreeSet::from(["write-source".into()]),
        evidence: BTreeMap::new(),
        retains: BTreeMap::new(),
        roles: BTreeSet::from(["implement".into()]),
        worker_input_type: Some("af/ImplementationInput@1".into()),
        worker_output_type: Some("af/ImplementationReport@1".into()),
        outcome_port: None,
        attempt: Some(OperatorAttemptCost {
            tokens: 0,
            wall_ms: 10_000,
        }),
    };
    let mut evaluate = implement.clone();
    evaluate
        .contract
        .inputs
        .insert("checks".into(), port(TASK_CHECK_RECEIPT_V2, same("source")));
    evaluate.contract.outputs =
        BTreeMap::from([("result".into(), port(TASK_EVALUATION_V1, same("source")))]);
    evaluate.effects = BTreeSet::from(["read-source".into()]);
    evaluate.evidence = BTreeMap::from([("result".into(), BTreeSet::from([policy_id.clone()]))]);
    evaluate.roles = BTreeSet::from(["evaluate".into()]);
    evaluate.worker_input_type = Some("af/EvaluationInput@1".into());
    evaluate.worker_output_type = Some(TASK_EVALUATION_V1.into());
    evaluate.outcome_port = Some("result".into());
    evaluate.retains = BTreeMap::from([(
        "result".into(),
        BTreeSet::from(["requirements".into(), "checks".into()]),
    )]);
    let pipeline_def = pipeline(&implement, &evaluate);
    let mut compiler = TaskPlanCompiler::new(
        policy_id.clone(),
        policy_id.clone(),
        code_signatures(&policy_id, &policy).unwrap(),
        task.acceptance
            .keys()
            .map(|name| (name.clone(), "snapshot".into()))
            .collect(),
        IndependencePolicyV1::default(),
    )
    .unwrap();
    let mut packages = vec![(
        pipeline_def.name.clone(),
        BTreeMap::from([(
            "pipeline.toml".into(),
            toml::to_string(&pipeline_def).unwrap().into_bytes(),
        )]),
    )];
    for (name, signature, script, output_port, output_schema) in [
        (
            "implementer",
            implement,
            r#"import json,sys
json.load(sys.stdin)
open('pagination.py','w').write('def paginate(items, offset=0, limit=2):\n    return items[offset:offset+limit]\n')
print(json.dumps({'schema':'af.worker-reply/1','outputs':{'report':[{'summary':'Implemented pagination'}]}}))
"#,
            "report",
            json!({"type":"object","additionalProperties":false,"required":["summary"],"properties":{"summary":{"type":"string"}}}),
        ),
        (
            "evaluator",
            evaluate,
            r#"import json,sys,runpy
request=json.load(sys.stdin)
assert request['inputs']['checks'][0]['payload']['outcome']=='passed'
scope=runpy.run_path('pagination.py')
assert scope['paginate'](list(range(7)),2,3)==[2,3,4]
print(json.dumps({'schema':'af.worker-reply/1','outputs':{'result':[{'outcome':'passed','reason':'Verified pagination check receipt'}]}}))
"#,
            "result",
            json!({"type":"object","additionalProperties":false,"required":["outcome","reason"],"properties":{"outcome":{"enum":["passed","failed","inconclusive"]},"reason":{"type":"string","minLength":1}}}),
        ),
    ] {
        let inputs: Vec<_> = signature
            .contract
            .inputs
            .keys()
            .map(String::as_str)
            .collect();
        let input_schema = worker_inputs(&inputs);
        let manifest = TaskWorkerManifest {
            schema: "af.worker/1".into(),
            name: format!("fixture/{name}"),
            version: "1.0.0".into(),
            signature,
            runner: TaskWorkerRunner::Command {
                command: serde_json::from_value(json!({
                    "program":"/usr/bin/python3",
                    "args":[{"value":"-B","provenance":"literal"},{"value":"@package/worker.py","provenance":"literal"}]
                }))
                .unwrap(),
            },
        };
        packages.push((
            manifest.name.clone(),
            BTreeMap::from([
                (
                    "worker.toml".into(),
                    toml::to_string(&manifest).unwrap().into_bytes(),
                ),
                (
                    "input.schema.json".into(),
                    serde_json::to_vec(&input_schema).unwrap(),
                ),
                (
                    format!("outputs/{output_port}.schema.json"),
                    serde_json::to_vec(&output_schema).unwrap(),
                ),
                ("worker.py".into(), script.as_bytes().to_vec()),
            ]),
        ));
    }
    for (name, files) in packages {
        let pin = TaskPackagePin {
            version: "1.0.0".into(),
            path: "package".into(),
            digest: af_pipeline_config::lock::package_digest_from_files(&files),
        };
        compiler
            .capture_package(
                &cas,
                &name,
                &pin,
                &files
                    .into_iter()
                    .map(|(p, b)| (format!("package/{p}"), b))
                    .collect(),
            )
            .unwrap();
        if name != pipeline_def.name {
            compiler
                .bind_worker(
                    &name,
                    AdmittedWorkerSettings {
                        execution: WorkerExecutionV4::Command {},
                        invocation_policy_id: policy_id.clone(),
                    },
                )
                .unwrap();
        }
    }
    let revision = cas
        .put_artifact(
            TASK_REVISION_V1,
            producer(),
            vec![],
            None,
            serde_json::to_value(&task).unwrap(),
        )
        .unwrap()
        .0;
    let (plan, graph) = compiler
        .compile(&cas, &revision, &pipeline_def.name)
        .unwrap();
    let plan_id = cas
        .put_artifact(
            EXECUTION_PLAN_V6,
            producer(),
            vec![],
            None,
            serde_json::to_value(&plan).unwrap(),
        )
        .unwrap()
        .0;
    let domain = CodeTaskDomain::captured(&cas, &policy_id, graph.clone()).unwrap();
    let environment = SnapshotTaskEnvironment {
        policy: policy.isolation(),
    };
    let host = CapturedTaskHost::capture_with_models(
        &cas,
        &compiler,
        &task,
        &plan,
        graph,
        &environment,
        &domain,
        &BTreeMap::new(),
    )
    .unwrap();
    let authority = CapturedTaskAuthority::new(&compiler, &host, &NoTaskDeveloper);
    // Run un-heartbeated plan setup under a generous 60 s lease so slow CI scheduling
    // never races setup against the tighter execution lease below.
    let setup_lease = store
        .open_task(&cas, &revision, "setup-writer", 60_000)
        .unwrap();
    store
        .propose_task_plan(&cas, &setup_lease, &plan_id, &authority)
        .unwrap();
    store
        .admit_task_plan(&cas, &setup_lease, &authority)
        .unwrap();
    store.release_task_lease(&cas, &setup_lease).unwrap();
    let lease = store
        .take_task_lease(&cas, &task.task_id, "lost-check-writer", LEASE_MS)
        .unwrap();

    let cancellation = AtomicBool::new(false);
    let done = AtomicBool::new(false);
    let fault_injected = AtomicBool::new(false);
    struct SignalDone<'a>(&'a AtomicBool);
    impl Drop for SignalDone<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let runtime = TaskRuntime::new(&mut store, &cas, lease.clone(), &authority, &host)
        .unwrap()
        .with_cancellation(&cancellation)
        .with_lease_timing(LeaseTiming::for_test_lease(LEASE_MS, 150));

    let error = std::thread::scope(|scope| {
        let blocker = scope.spawn(|| {
            let until = Instant::now() + Duration::from_secs(60);
            while !ready.exists() {
                if done.load(Ordering::Acquire) {
                    return;
                }
                assert!(Instant::now() < until, "check attempt never started");
                std::thread::sleep(Duration::from_millis(10));
            }
            // Hold a real SQLite write lock across the lease expiry to force `lease_expired`
            // right in the middle of the check attempt. Use an explicit busy_timeout + retry
            // so concurrent 150 ms heartbeat renewals never cause a spurious SQLITE_BUSY panic.
            let lock = rusqlite::Connection::open(&db_path).unwrap();
            lock.busy_timeout(Duration::from_secs(5)).unwrap();
            loop {
                match lock.execute_batch("BEGIN IMMEDIATE") {
                    Ok(()) => break,
                    Err(rusqlite::Error::SqliteFailure(err, _))
                        if err.code == rusqlite::ErrorCode::DatabaseBusy
                            || err.code == rusqlite::ErrorCode::DatabaseLocked =>
                    {
                        if done.load(Ordering::Acquire) {
                            return;
                        }
                        assert!(
                            Instant::now() < until,
                            "could not acquire SQLite write lock before deadline"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("failed to acquire SQLite write lock: {err}"),
                }
            }
            fault_injected.store(true, Ordering::Release);
            while !cancellation.load(Ordering::Acquire) && !done.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < until,
                    "writer_lost cancellation never fired"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            lock.execute_batch("ROLLBACK").unwrap();
        });
        let result = {
            let _finish = SignalDone(&done);
            runtime.execute()
        };
        blocker.join().unwrap();
        result.unwrap_err()
    });

    assert!(
        fault_injected.load(Ordering::Acquire),
        "SQLite write-lock fault injection must have run during the check attempt"
    );

    assert!(error.starts_with(WRITER_LOST), "{error}");
    assert!(runtime.writer_lost());
    assert!(cancellation.load(Ordering::Acquire));
    {
        let state = runtime.projection().unwrap();
        let execution = state.execution.as_ref().unwrap();
        assert!(
            !execution.outputs.contains_key("root.nodes.check"),
            "lost writer must never record or omit a check receipt silently"
        );
        assert!(!execution.outputs.contains_key("root.nodes.accept"));
        assert_eq!(
            execution.pending_attempts().len(),
            1,
            "the interrupted check attempt stays pending for successor settlement"
        );
    }
    drop(runtime);

    // Allow the recovered check attempt to finish, take over the expired lease on a successor,
    // recover the interrupted attempt, and verify the real `TaskCheckReceiptV2` is recorded.
    std::fs::write(&proceed, b"ok").unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    let successor = loop {
        if let Ok(next) = store.take_task_lease(&cas, &task.task_id, "successor-writer", 60_000) {
            break next;
        }
        assert!(
            Instant::now() < until,
            "expired lease never became available"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    store.recover_task_attempts(&cas, &successor).unwrap();
    {
        let recovered_state = store.task_projection(&cas, &task.task_id).unwrap().unwrap();
        let recovered_exec = recovered_state.execution.as_ref().unwrap();
        let abandoned_check = recovered_exec
            .attempt_accounting()
            .into_iter()
            .find(|row| row.reservation.node == "root.nodes.check")
            .expect("abandoned check attempt must be accounted");
        assert_eq!(
            abandoned_check.abandoned,
            Some(TaskAbandonCause::WriterLost)
        );
        assert!(matches!(
            abandoned_check.result,
            Some(TaskAttemptResultV1::Abandoned { .. })
        ));
    }

    let recovered = TaskRuntime::new(&mut store, &cas, successor, &authority, &host).unwrap();
    let report = recovered.execute().unwrap();
    assert!(report.complete(), "successor must complete the Task");
    let final_state = recovered.projection().unwrap();
    let final_exec = final_state.execution.as_ref().unwrap();
    let (_, check_output) = final_exec
        .outputs
        .get("root.nodes.check")
        .expect("check receipt output must be recorded after recovery");
    let check_receipt_id = &check_output.outputs["result"].artifact_ids[0];
    let check_envelope = cas.get_artifact(check_receipt_id).unwrap();
    assert_eq!(check_envelope.artifact_type, TASK_CHECK_RECEIPT_V2);
    let check_receipt: TaskCheckReceiptV2 = serde_json::from_value(check_envelope.payload).unwrap();
    assert_eq!(check_receipt.outcome, ReceiptOutcomeV1::Passed);
    assert!(
        check_receipt.checks.contains_key("pagination"),
        "expected pagination check inside TaskCheckReceiptV2: {check_receipt:#?}"
    );
    let result = domain.result(&cas, &final_state, &report).unwrap();
    assert_eq!(result.acceptance, TaskAcceptanceV1::Satisfied);
}
