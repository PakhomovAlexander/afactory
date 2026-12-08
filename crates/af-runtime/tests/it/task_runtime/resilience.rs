//! ADR-0208 through the common runtime: what one Attempt does about its Provider without failing.
//! A transient failure is called again inside the same Attempt, each wait recorded as a
//! `TaskProviderEvent@2` before it begins; a typed reply that does not parse is re-asked once; a
//! refused admission probe is sent once more in its alternate wording. Every call's usage adds to
//! the one Attempt, and nothing resets its reservation or its deadline.
use super::*;
use af_contracts::task::execution::TaskAttemptResultV1;
use af_contracts::task::provider_event::{ProviderEventV2, TransientClassV1};
use af_contracts::task::usage::TaskTokenUsageV3;
use af_runner::native_failure::{NativeFailureKind, Transient};
use af_runner::task::provider::{PROBE_INPUT, PROBE_INPUT_ALTERNATE};
use af_runner::task::{CallNotes, ModelWorkerReturn, WorkerModelAdapter};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const VALID: &str = r#"{"schema":"af.worker-reply/1","outputs":{"output":[{"outcome":"passed","text":"A checked migration guide"}]}}"#;

/// One scripted answer of the fake Provider.
#[derive(Clone)]
enum Answer {
    /// A reply with this text.
    Reply(&'static str),
    UnreportedReply(&'static str),
    /// A transient failure of this class, asking for a 5 ms wait.
    Transient(TransientClassV1),
    /// The provider connection was lost after dispatch, before any usage was reported.
    LostReply,
    /// A safety-classifier refusal naming this category.
    Refused(&'static str),
    /// A complete usage report alongside a quota failure with conflicting diagnostic text.
    Quota,
    /// Identity probes that proved nothing three times: the Provider's environment failed.
    Environment,
    /// The runner killed the Worker at the deadline it was given, its remaining Attempt wall,
    /// before the Provider reported any usage.
    TimedOut,
}

/// Answers the admission probe with `admission` (then `OK` for its alternate), and each business
/// call with the next scripted answer, the last one repeated.
struct Scripted {
    admission: Answer,
    business: Mutex<Vec<Answer>>,
    calls: AtomicUsize,
    inputs: Mutex<Vec<Vec<u8>>>,
    allowances: Mutex<Vec<u64>>,
    certified_ceiling: Option<std::num::NonZeroU64>,
}

impl Scripted {
    fn new(admission: Answer, business: &[Answer]) -> Self {
        Self {
            admission,
            business: Mutex::new(business.iter().rev().cloned().collect()),
            calls: AtomicUsize::new(0),
            inputs: Mutex::new(Vec::new()),
            allowances: Mutex::new(Vec::new()),
            certified_ceiling: None,
        }
    }
}

impl WorkerModelAdapter for Scripted {
    fn provider_kind(&self) -> &'static str {
        "fixture"
    }
    fn certified_invocation_ceiling(&self) -> Option<std::num::NonZeroU64> {
        self.certified_ceiling
    }
    fn model_settings(&self) -> Option<(String, String)> {
        Some(("typed-model-1".into(), "high".into()))
    }
    fn invoke_with_allowance(
        &self,
        cas: &Cas,
        workdir: &std::path::Path,
        input: Vec<u8>,
        timeout: std::time::Duration,
        access: af_runner::task::WorkerAccess,
        cancellation: Option<&AtomicBool>,
        environment: &[(String, String)],
        allowance: af_runner::task::RemainingTokenAllowance,
        _contract: af_runner::task::reply_schema::ReplyContract,
    ) -> Result<ModelWorkerReturn, af_runner::task::Unstarted> {
        if let Some(ceiling) = self.certified_ceiling {
            assert!(allowance.tokens() <= ceiling.get());
            self.allowances.lock().unwrap().push(allowance.tokens());
        }
        Ok(self.invoke(
            cas,
            workdir,
            input,
            timeout,
            access,
            cancellation,
            environment,
        ))
    }

    fn invoke(
        &self,
        cas: &Cas,
        _: &std::path::Path,
        input: Vec<u8>,
        _: std::time::Duration,
        _: af_runner::task::WorkerAccess,
        _: Option<&AtomicBool>,
        _: &[(String, String)],
    ) -> ModelWorkerReturn {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.inputs.lock().unwrap().push(input.clone());
        let answer = if input == PROBE_INPUT {
            self.admission.clone()
        } else if input == PROBE_INPUT_ALTERNATE {
            Answer::Reply("OK")
        } else {
            let mut business = self.business.lock().unwrap();
            if business.len() > 1 {
                business.pop().unwrap()
            } else {
                business[0].clone()
            }
        };
        let raw = vec![
            cas.put(format!("native capture {call}").as_bytes())
                .unwrap(),
        ];
        // A Worker killed at its wall reported no usage: the Attempt's usage is unknown.
        let reported = !matches!(
            answer,
            Answer::TimedOut | Answer::LostReply | Answer::UnreportedReply(_)
        );
        let (message, native_failure, notes) = match answer {
            Answer::Reply(text) | Answer::UnreportedReply(text) => {
                (Ok(text.as_bytes().to_vec()), None, CallNotes::default())
            }
            Answer::Transient(class) => (
                Err(format!("Claude Worker failed: a fixture failure ({})", class.as_str())),
                match class {
                    TransientClassV1::Network => Some(NativeFailureKind::Network),
                    TransientClassV1::Capacity => Some(NativeFailureKind::Capacity),
                    _ => None,
                },
                CallNotes {
                    transient: Some(Transient {
                        class,
                        retry_after: Some(std::time::Duration::from_millis(5)),
                    }),
                    ..CallNotes::default()
                },
            ),
            Answer::LostReply => (
                Err("Provider connection lost before usage was reported".into()),
                Some(NativeFailureKind::Network),
                CallNotes {
                    transient: Some(Transient {
                        class: TransientClassV1::Network,
                        retry_after: Some(std::time::Duration::from_millis(5)),
                    }),
                    ..CallNotes::default()
                },
            ),
            Answer::Refused(category) => (
                Err("Claude Worker failed: the bound model's safety classifier flagged the request (model_refused)".into()),
                Some(NativeFailureKind::ModelRefused),
                CallNotes {
                    refusal_category: Some(category.into()),
                    ..CallNotes::default()
                },
            ),
            Answer::Quota => (
                Err("Provider quota or rate limit was reached (quota); model_unavailable".into()),
                Some(NativeFailureKind::Quota),
                CallNotes::default(),
            ),
            Answer::Environment => (
                Err("identity recheck: probe timed out 3× (up to 30 s each); the account was \
                     not verified as changed: the Provider's environment failed, not the model \
                     or the login (environment); run the Task again with `af task run`"
                    .into()),
                Some(NativeFailureKind::Environment),
                CallNotes {
                    events: [2, 3]
                        .map(|probe| ProviderEventV2::IdentityReprobed {
                            cause: af_contracts::task::provider_event::ProbeSilenceV1::TimedOut,
                            probe,
                        })
                        .to_vec(),
                    ..CallNotes::default()
                },
            ),
            Answer::TimedOut => (
                Err("Claude Worker ended (reviewer did not answer within 900ms and was killed)"
                    .into()),
                None,
                CallNotes::default(),
            ),
        };
        ModelWorkerReturn {
            notes,
            usage_observation: None,
            message,
            usage: reported.then(|| TaskTokenUsageV3::charge_only(7)),
            raw_artifact_ids: raw,
            native_failure,
        }
    }
}

/// What one run of the configured fixture against `model` left in the Store.
struct Ran {
    f: Fixture,
    report: af_graph::RunReport,
}

impl Ran {
    fn projection(&mut self) -> af_store::store::task::TaskProjection {
        self.f.store = EventStore::open(self.f._directory.path().join("events.sqlite")).unwrap();
        self.f
            .store
            .task_projection(&self.f.cas, &self.f.task.task_id)
            .unwrap()
            .unwrap()
    }

    /// Every settled Attempt of `node`: its charge, its raw evidence and, when it failed, its
    /// diagnostic.
    fn settled(&mut self, node: &str) -> Vec<(u128, Vec<String>, Option<String>)> {
        let projection = self.projection();
        let execution = projection.execution.unwrap();
        execution
            .attempt_accounting()
            .into_iter()
            .filter(|row| row.reservation.node == node && row.settled_unix_ms.is_some())
            .map(|row| {
                let diagnostic = match row.result {
                    Some(TaskAttemptResultV1::Failed { diagnostic_id, .. }) => Some(
                        self.f.cas.get_json(&diagnostic_id).unwrap()["error"]
                            .as_str()
                            .unwrap()
                            .to_owned(),
                    ),
                    _ => None,
                };
                (row.charged_tokens, row.raw_artifact_ids, diagnostic)
            })
            .collect()
    }
}

fn run(model: &Scripted) -> Ran {
    run_with_stage(model, None).0
}

fn run_with_stage(
    model: &Scripted,
    stage: Option<af_runtime::task::DirectTaskStage<'_>>,
) -> (Ran, Option<String>) {
    run_with_controls(model, stage, None)
}

fn run_with_controls(
    model: &Scripted,
    stage: Option<af_runtime::task::DirectTaskStage<'_>>,
    fence: Option<af_runtime::task::EffectFence<'_>>,
) -> (Ran, Option<String>) {
    let mut f = super::wide_usage::configured_fixture();
    let (report, refusal) = {
        let models = f
            .plan
            .bindings
            .iter()
            .map(|(slot, binding)| {
                (
                    slot.clone(),
                    TaskModelBinding {
                        binding: binding.clone(),
                        adapter: model as &dyn WorkerModelAdapter,
                    },
                )
            })
            .collect();
        let domain = af_runtime::task::provider::ProviderTaskDomain {
            graph: &f.graph,
            models: &models,
            inner: &DocumentDomain,
        };
        let host = CapturedTaskHost::capture_with_models(
            &f.cas,
            &f.compiler,
            &f.task,
            &f.plan,
            f.graph.clone(),
            &EmptyTaskEnvironment,
            &domain,
            &models,
        )
        .unwrap();
        let authority = CapturedTaskAuthority::new(&f.compiler, &host, &NoTaskDeveloper);
        let lease = f
            .store
            .open_task(&f.cas, &f.revision_id, "writer", 60000)
            .unwrap();
        f.store
            .propose_task_plan(&f.cas, &lease, &f.plan_id, &authority)
            .unwrap();
        f.store.admit_task_plan(&f.cas, &lease, &authority).unwrap();
        let mut runtime = TaskRuntime::new(&mut f.store, &f.cas, lease, &authority, &host).unwrap();
        if let Some(stage) = stage {
            runtime = runtime.with_direct_stage(stage);
        }
        if let Some(fence) = fence {
            runtime = runtime.with_effect_fence(fence);
        }
        let report = runtime.execute();
        let refusal = runtime.execution_refusal();
        (report.unwrap(), refusal)
    };
    (Ran { f, report }, refusal)
}

#[test]
fn direct_finish_stops_model_dispatch_after_an_unknown_usage_network_failure() {
    let model = Scripted::new(
        Answer::Reply("OK"),
        &[Answer::LostReply, Answer::Reply(VALID)],
    );
    let fences = Mutex::new(Vec::new());
    let fence = |first| {
        fences.lock().unwrap().push(first);
        Ok(())
    };
    let (mut ran, refusal) = run_with_stage(
        &model,
        Some(af_runtime::task::DirectTaskStage::Finish(&fence)),
    );
    assert!(
        refusal
            .unwrap()
            .contains("Provider usage requires reconciliation")
    );
    assert_eq!(*fences.lock().unwrap(), [true, false]);
    assert!(
        !ran.projection()
            .provider_events
            .iter()
            .any(|record| matches!(record.event, ProviderEventV2::RetryWait { .. }))
    );
    // The known-usage admission probe succeeded. The model Worker dispatched exactly once.
    let inputs = model.inputs.lock().unwrap();
    assert_eq!(inputs[0], PROBE_INPUT);
    assert_eq!(inputs.len(), 2);
}

/// Issue #295: each transient class, failing twice, is waited out twice within the one Attempt,
/// each wait recorded before it begins; the third call's reply completes the node, and the
/// Attempt is charged all three calls.
#[test]
fn each_transient_class_failing_twice_is_retried_within_one_attempt() {
    for class in TransientClassV1::ALL {
        let model = Scripted::new(
            Answer::Reply("OK"),
            &[
                Answer::Transient(class),
                Answer::Transient(class),
                Answer::Reply(VALID),
            ],
        );
        let mut ran = run(&model);
        assert!(ran.report.complete(), "{class:?}: {:?}", ran.report);
        let settled = ran.settled("root.nodes.write");
        assert_eq!(settled.len(), 1, "{class:?}: one Attempt");
        let (charged, raw, diagnostic) = &settled[0];
        assert_eq!(*charged, 21, "{class:?}: three calls of 7");
        assert_eq!(raw.len(), 3, "{class:?}: every call's capture kept");
        assert!(diagnostic.is_none());
        let waits: Vec<_> = ran
            .projection()
            .provider_events
            .into_iter()
            .map(|event| (event.node, event.event))
            .collect();
        assert_eq!(
            waits,
            [1, 2].map(|retry| (
                "root.nodes.write".to_string(),
                ProviderEventV2::RetryWait {
                    class,
                    retry,
                    max_retries: 3,
                    wait_ms: 5,
                    retry_after: true,
                }
            )),
            "{class:?}"
        );
        // The admission probe and three business calls.
        assert_eq!(model.calls.load(Ordering::SeqCst), 4, "{class:?}");
    }
}

/// A transient failure that outlasts three retries fails the Attempt with its class and the
/// retry history in its diagnostic.
#[test]
fn an_exhausted_transient_failure_names_its_class_and_retry_history() {
    let model = Scripted::new(
        Answer::Reply("OK"),
        &[Answer::Transient(TransientClassV1::Capacity)],
    );
    let mut ran = run(&model);
    assert!(!ran.report.complete());
    let settled = ran.settled("root.nodes.write");
    assert!(!settled.is_empty());
    let (charged, _, diagnostic) = &settled[0];
    assert_eq!(*charged, 28, "one call and three retries, all charged");
    let diagnostic = diagnostic.as_deref().unwrap();
    assert!(
        diagnostic.starts_with("Claude Worker failed: a fixture failure (capacity)"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains(
            "; transient Provider failure (capacity) after 3 of 3 retries (retry 1 after \
             capacity waited 5 ms, retry 2 after capacity waited 5 ms, retry 3 after capacity \
             waited 5 ms); not retried again: its 3 retries are spent"
        ),
        "{diagnostic}"
    );
}

/// Issue #283: a reply that does not parse is re-asked once in the same Attempt; the second reply
/// completes the node. The broken reply is kept as raw evidence and the re-ask is a recorded
/// Provider event of that Attempt.
#[test]
fn a_reply_that_does_not_parse_once_is_reasked_and_completes_the_node() {
    let model = Scripted::new(
        Answer::Reply("OK"),
        &[
            Answer::Reply(
                r#"{"schema":"af.worker-reply/1","outputs":{"output":[{"outcome":"passed" "text":"x"}]}}"#,
            ),
            Answer::Reply(VALID),
        ],
    );
    let mut ran = run(&model);
    assert!(ran.report.complete(), "{:?}", ran.report);
    let settled = ran.settled("root.nodes.write");
    assert_eq!(settled.len(), 1);
    let (charged, raw, _) = &settled[0];
    assert_eq!(*charged, 14);
    let events = ran.projection().provider_events;
    let [event] = events.as_slice() else {
        panic!("{events:?}");
    };
    let ProviderEventV2::ReplyReasked {
        raw_reply_id,
        reask_id,
    } = &event.event
    else {
        panic!("{event:?}");
    };
    assert!(
        raw.contains(raw_reply_id) && raw.contains(reask_id),
        "{raw:?}"
    );
    assert!(
        String::from_utf8(ran.f.cas.get(raw_reply_id).unwrap())
            .unwrap()
            .contains(r#""outcome":"passed" "text""#)
    );
}

#[test]
fn certified_format_repair_honors_the_exact_reservation_and_remains_unknown_on_reopen() {
    let f = super::wide_usage::configured_fixture();
    let limit = f.graph.allowances["root.nodes.write"].tokens_per_attempt;
    assert_eq!(limit % 2, 0);
    for (ceiling, admits, valid) in [
        (None, false, true),
        (Some(limit / 2 + 1), false, true),
        (Some(limit / 2 - 1), true, true),
        (Some(limit / 2), true, true),
        (Some(limit / 2), true, false),
    ] {
        let mut model = Scripted::new(
            Answer::Reply("OK"),
            &[
                Answer::UnreportedReply("malformed first reply"),
                Answer::UnreportedReply(if valid {
                    VALID
                } else {
                    "malformed second reply"
                }),
            ],
        );
        model.certified_ceiling = ceiling.and_then(std::num::NonZeroU64::new);
        let mut ran = run(&model);
        assert_eq!(model.calls.load(Ordering::SeqCst), 2 + usize::from(admits));
        assert_eq!(ran.report.complete(), admits && valid, "{:?}", ran.report);
        let projection = ran.projection();
        let charged = ceiling.filter(|_| admits).unwrap_or(0) * 2;
        let worker = projection
            .execution
            .as_ref()
            .unwrap()
            .attempt_accounting()
            .into_iter()
            .filter(|attempt| attempt.reservation.node == "root.nodes.write")
            .collect::<Vec<_>>();
        let [attempt] = worker.as_slice() else {
            panic!("{worker:?}")
        };
        assert_eq!(attempt.charged_tokens, u128::from(charged));
        assert!(attempt.usage_id.is_none());
        assert!(attempt.unknown_usage.is_some());
        assert!(!attempt.billing_complete(&ran.f.cas, true).unwrap());
        assert_eq!(
            projection.execution.unwrap().budget.committed_tokens(),
            u128::from(charged) + 7
        );
        if admits {
            let [event] = projection.provider_events.as_slice() else {
                panic!("{:?}", projection.provider_events)
            };
            let ProviderEventV2::CappedReplyReask {
                ceiling_tokens,
                raw_reply_id,
                reask_id,
            } = &event.event
            else {
                panic!("{event:?}")
            };
            assert_eq!(*ceiling_tokens, ceiling.unwrap());
            assert!(attempt.raw_artifact_ids.contains(raw_reply_id));
            assert!(attempt.raw_artifact_ids.contains(reask_id));
        } else {
            assert!(projection.provider_events.is_empty());
        }
    }
}

#[test]
fn certified_transient_retry_respects_remaining_tokens_and_preserves_usage() {
    let f = super::wide_usage::configured_fixture();
    let reservation = f.graph.allowances["root.nodes.write"].tokens_per_attempt;
    // One case is limited by certification, the other by the 7-token transient charge.
    for (ceiling, answer, valid, observed) in [
        (reservation / 2, Answer::Reply(VALID), true, 14),
        (reservation, Answer::Reply(VALID), true, 14),
        (
            reservation / 2,
            Answer::UnreportedReply("malformed retry"),
            false,
            7,
        ),
    ] {
        let mut model = Scripted::new(
            Answer::Reply("OK"),
            &[Answer::Transient(TransientClassV1::Network), answer],
        );
        model.certified_ceiling = std::num::NonZeroU64::new(ceiling);
        let mut ran = run(&model);
        assert_eq!(ran.report.complete(), valid, "{:?}", ran.report);
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            3,
            "one probe and two calls"
        );
        assert_eq!(
            model.allowances.lock().unwrap()[1..],
            [ceiling, ceiling.min(reservation - 7)]
        );
        let projection = ran.projection();
        let [event] = projection.provider_events.as_slice() else {
            panic!("{:?}", projection.provider_events)
        };
        assert!(matches!(
            event.event,
            ProviderEventV2::RetryWait { retry: 1, .. }
        ));
        let attempt = projection
            .execution
            .unwrap()
            .attempt_accounting()
            .into_iter()
            .find(|row| row.reservation.node == "root.nodes.write")
            .unwrap();
        assert_eq!(attempt.billing_complete(&ran.f.cas, false).unwrap(), valid);
        if valid {
            assert_eq!(attempt.charged_tokens, observed);
        } else {
            assert_eq!(attempt.charged_tokens, u128::from(reservation));
            let observation = attempt
                .raw_artifact_ids
                .iter()
                .filter_map(|id| ran.f.cas.get_optional_artifact(id).unwrap())
                .find(|artifact| artifact.artifact_type == "af/TaskUsageObservation@1")
                .unwrap();
            let usage: af_contracts::task::usage::TaskUsageObservationV1 =
                serde_json::from_value(observation.payload).unwrap();
            assert!(!usage.charge_complete);
            assert_eq!(
                usage.reported_usage.unwrap().chargeable_tokens.get(),
                observed
            );
            let Some(TaskAttemptResultV1::Failed { diagnostic_id, .. }) = attempt.result else {
                panic!("{:?}", attempt.result)
            };
            assert!(
                ran.f.cas.get_json(&diagnostic_id).unwrap()["error"]
                    .as_str()
                    .unwrap()
                    .contains("durable capped repair is unavailable")
            );
        }
    }
}

#[test]
fn a_failed_repair_dispatch_fence_stops_before_the_second_call() {
    let mut model = Scripted::new(
        Answer::Reply("OK"),
        &[
            Answer::UnreportedReply("invalid"),
            Answer::UnreportedReply(VALID),
        ],
    );
    model.certified_ceiling = std::num::NonZeroU64::new(20);
    let fence = || {
        if model.calls.load(Ordering::SeqCst) >= 2 {
            Err("fixture repair dispatch refused".into())
        } else {
            Ok(())
        }
    };
    let (mut ran, _) = run_with_controls(&model, None, Some(&fence));
    assert!(!ran.report.complete());
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
    let settled = ran.settled("root.nodes.write");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].0, 0);
    assert!(
        settled[0]
            .2
            .as_ref()
            .unwrap()
            .contains("fixture repair dispatch refused")
    );
    assert!(ran.projection().provider_events.is_empty());
}

/// A reply that does not parse twice fails the Attempt, its diagnostic naming both kept replies;
/// the node's next Attempt gets typed retry feedback, never the reply itself.
#[test]
fn a_reply_that_does_not_parse_twice_fails_the_attempt_and_names_both_kept_replies() {
    let model = Scripted::new(Answer::Reply("OK"), &[Answer::Reply("not json at all")]);
    let mut ran = run(&model);
    assert!(!ran.report.complete());
    let settled = ran.settled("root.nodes.write");
    let (charged, raw, diagnostic) = &settled[0];
    assert_eq!(*charged, 14, "the reply and its re-ask");
    let kept = ran.f.cas.put(b"not json at all").unwrap();
    assert!(raw.contains(&kept), "{raw:?}");
    let diagnostic = diagnostic.as_deref().unwrap();
    assert!(
        diagnostic.starts_with("Invalid typed Worker reply: expected ident at line 1 column 2"),
        "{diagnostic}"
    );
    assert_eq!(
        diagnostic
            .matches(&format!("raw reply kept: {kept}"))
            .count(),
        2,
        "{diagnostic}"
    );
    // The failed node's own line names its class and first line; nothing that follows it reads
    // as the cause.
    let failed: Vec<_> = ran
        .report
        .outcomes
        .iter()
        .filter_map(|(node, outcome)| match outcome {
            af_graph::NodeOutcome::Failed { error, .. } => Some((node.clone(), error.clone())),
            _ => None,
        })
        .collect();
    assert!(
        failed.iter().any(|(node, _)| node == "root.nodes.write"),
        "{failed:?}"
    );
    for (node, error) in &failed {
        if error.starts_with("Required branch receipt was not produced") {
            assert!(
                error.contains(": root.") && error.ends_with(" did not publish one"),
                "{node}: {error}"
            );
        }
    }
}

/// ADR-0208: a safety-classifier refusal of the admission probe itself is answered once with the
/// alternate probe in the same Attempt; its `OK` admits the Provider, the business Worker runs,
/// and the refusal's category is the recorded event's.
#[test]
fn a_refused_admission_probe_is_sent_once_more_in_its_alternate_wording() {
    let mut model = Scripted::new(Answer::Refused("cyber"), &[Answer::Reply(VALID)]);
    model.certified_ceiling = std::num::NonZeroU64::new(20);
    let mut ran = run(&model);
    assert!(ran.report.complete(), "{:?}", ran.report);
    let inputs = model.inputs.lock().unwrap().clone();
    assert_eq!(inputs[0], PROBE_INPUT);
    assert_eq!(inputs[1], PROBE_INPUT_ALTERNATE);
    assert_eq!(*model.allowances.lock().unwrap(), [20, 20, 20]);
    let projection = ran.projection();
    let [event] = projection.provider_events.as_slice() else {
        panic!("{:?}", projection.provider_events);
    };
    assert!(event.node.starts_with("root.providers.admit"), "{event:?}");
    assert_eq!(
        event.event,
        ProviderEventV2::AdmissionReprobed {
            category: Some("cyber".into())
        }
    );
    let admission = projection
        .execution
        .unwrap()
        .attempt_accounting()
        .into_iter()
        .find(|row| row.reservation.node == event.node)
        .unwrap();
    assert_eq!(admission.charged_tokens, 14, "both probes are charged");
    let alternate = ran.f.cas.put(PROBE_INPUT_ALTERNATE).unwrap();
    assert!(admission.raw_artifact_ids.contains(&alternate));
}

/// A second refusal of the alternate probe fails the admission with both refusals named, and no
/// business Worker starts.
#[test]
fn a_second_refusal_fails_the_admission_and_starts_no_worker() {
    struct Refusing(AtomicUsize);
    impl WorkerModelAdapter for Refusing {
        fn provider_kind(&self) -> &'static str {
            "fixture"
        }
        fn model_settings(&self) -> Option<(String, String)> {
            Some(("typed-model-1".into(), "high".into()))
        }
        fn invoke(
            &self,
            cas: &Cas,
            _: &std::path::Path,
            _: Vec<u8>,
            _: std::time::Duration,
            _: af_runner::task::WorkerAccess,
            _: Option<&AtomicBool>,
            _: &[(String, String)],
        ) -> ModelWorkerReturn {
            let call = self.0.fetch_add(1, Ordering::SeqCst);
            ModelWorkerReturn {
                notes: CallNotes::default(),
                usage_observation: None,
                message: Err(format!("refusal {call}")),
                usage: Some(TaskTokenUsageV3::charge_only(3)),
                raw_artifact_ids: vec![cas.put(format!("refusal {call}").as_bytes()).unwrap()],
                native_failure: Some(NativeFailureKind::ModelRefused),
            }
        }
    }
    let model = Refusing(AtomicUsize::new(0));
    let mut f = super::wide_usage::configured_fixture();
    let models = f
        .plan
        .bindings
        .iter()
        .map(|(slot, binding)| {
            (
                slot.clone(),
                TaskModelBinding {
                    binding: binding.clone(),
                    adapter: &model as &dyn WorkerModelAdapter,
                },
            )
        })
        .collect();
    let domain = af_runtime::task::provider::ProviderTaskDomain {
        graph: &f.graph,
        models: &models,
        inner: &DocumentDomain,
    };
    let host = CapturedTaskHost::capture_with_models(
        &f.cas,
        &f.compiler,
        &f.task,
        &f.plan,
        f.graph.clone(),
        &EmptyTaskEnvironment,
        &domain,
        &models,
    )
    .unwrap();
    let authority = CapturedTaskAuthority::new(&f.compiler, &host, &NoTaskDeveloper);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", 60000)
        .unwrap();
    f.store
        .propose_task_plan(&f.cas, &lease, &f.plan_id, &authority)
        .unwrap();
    f.store.admit_task_plan(&f.cas, &lease, &authority).unwrap();
    let runtime = TaskRuntime::new(&mut f.store, &f.cas, lease, &authority, &host).unwrap();
    let report = runtime.execute().unwrap();
    let (node, error) = report
        .outcomes
        .iter()
        .find_map(|(node, outcome)| match outcome {
            af_graph::NodeOutcome::Failed { error, .. } if node.starts_with("root.providers.") => {
                Some((node.clone(), error.clone()))
            }
            _ => None,
        })
        .unwrap();
    assert!(
        error.starts_with(
            "refusal 0; the alternate admission probe was sent once and failed too: refusal 1"
        ),
        "{node}: {error}"
    );
    assert_eq!(
        model.0.load(Ordering::SeqCst),
        2,
        "no business Worker started"
    );
    // The Worker waited for the admission and never started.
    assert!(
        matches!(
            report.outcome("root.nodes.write"),
            Some(af_graph::NodeOutcome::Suppressed { .. })
        ),
        "{report:?}"
    );
}

/// Complete native accounting must retain the final category for both paid admission and
/// business failures, even when the diagnostic contains another category's name.
#[test]
fn complete_quota_failures_keep_context_bound_native_evidence_despite_conflicting_diagnostics() {
    use af_runner::native_failure::{NATIVE_FAILURE_EVIDENCE_V1, NativeFailureEvidenceV1};
    for admission_fails in [false, true] {
        let model = Scripted::new(
            if admission_fails {
                Answer::Quota
            } else {
                Answer::Reply("OK")
            },
            &[Answer::Quota],
        );
        let mut ran = run(&model);
        assert!(!ran.report.complete());
        let projection = ran.projection();
        let execution = projection.execution.unwrap();
        let failed: Vec<_> = execution
            .attempt_accounting()
            .into_iter()
            .filter(|row| matches!(row.result, Some(TaskAttemptResultV1::Failed { .. })))
            .collect();
        assert!(!failed.is_empty());
        for row in failed {
            assert_eq!(row.charged_tokens, 7);
            assert!(row.unknown_usage.is_none());
            assert_eq!(
                row.reservation.node,
                if admission_fails {
                    "root.providers.admit0"
                } else {
                    "root.nodes.write"
                }
            );
            let evidence = ran
                .f
                .cas
                .get_artifact(row.raw_artifact_ids.last().unwrap())
                .unwrap();
            assert_eq!(evidence.artifact_type, NATIVE_FAILURE_EVIDENCE_V1);
            assert!(
                matches!(evidence.producer, Producer::Attempt { attempt_id, node_id, .. }
                if attempt_id == row.attempt_id && node_id == row.reservation.node)
            );
            assert_eq!(evidence.input_artifacts, vec![row.context_id.unwrap()]);
            let evidence = NativeFailureEvidenceV1::decode(evidence.payload).unwrap();
            assert_eq!(
                evidence.task_cause(),
                Some(af_contracts::task::state::TaskCauseV1::ProviderCapacity)
            );
            let Some(TaskAttemptResultV1::Failed { diagnostic_id, .. }) = row.result else {
                unreachable!()
            };
            assert!(
                ran.f.cas.get_json(&diagnostic_id).unwrap()["error"]
                    .as_str()
                    .unwrap()
                    .contains("model_unavailable")
            );
        }
    }
}

/// Issue #331 item 9: identity probes that proved nothing after their bounded retries fail the
/// Attempt as the Provider's environment, never as an account change: its diagnostic names the
/// closed class `environment`, which `af task show` reads as `provider_environment`, and the
/// re-probes it sent are the Attempt's recorded Provider events.
#[test]
fn an_exhausted_identity_reprobe_is_recorded_as_an_environment_failure() {
    let model = Scripted::new(Answer::Reply("OK"), &[Answer::Environment]);
    let mut ran = run(&model);
    assert!(!ran.report.complete());
    let projection = ran.projection();
    let execution = projection.execution.as_ref().unwrap();
    let failed: Vec<_> = execution
        .attempt_accounting()
        .into_iter()
        .filter(|row| row.reservation.node == "root.nodes.write")
        .collect();
    assert!(!failed.is_empty());
    for row in &failed {
        let Some(TaskAttemptResultV1::Failed { diagnostic_id, .. }) = &row.result else {
            panic!("{:?}", row.result);
        };
        let diagnostic = ran.f.cas.get_json(diagnostic_id).unwrap();
        assert_eq!(diagnostic["cause"], "environment", "{diagnostic}");
        assert!(
            diagnostic["error"]
                .as_str()
                .unwrap()
                .contains("the account was not verified as changed"),
            "{diagnostic}"
        );
        assert!(
            row.abandoned.is_none(),
            "a failed Attempt, not an interrupted one"
        );
    }
    let reprobes = projection
        .provider_events
        .iter()
        .filter(|event| matches!(event.event, ProviderEventV2::IdentityReprobed { .. }))
        .count();
    assert_eq!(
        reprobes,
        2 * failed.len(),
        "{:?}",
        projection.provider_events
    );
}

/// ADR-0257: a model Worker its runner killed at its Attempt wall fails with that cause first,
/// the wall and the time it took, and one typed `af/TaskAttemptWallEnd@1` among its raw
/// evidence. A Worker that writes no source keeps no partial tree. The Attempt is settled and
/// charged as every failed Attempt is: it reported no usage, so it is charged zero with its
/// usage unknown (ADR-0143), and it is not abandoned, so no recovery allowance is spent.
#[test]
fn a_worker_killed_at_its_attempt_wall_records_the_wall_end_and_is_charged_as_before() {
    use af_contracts::task::attempt_wall::*;
    let model = Scripted::new(Answer::Reply("OK"), &[Answer::TimedOut]);
    let mut ran = run(&model);
    assert!(!ran.report.complete());
    let projection = ran.projection();
    let execution = projection.execution.as_ref().unwrap();
    let rows: Vec<_> = execution
        .attempt_accounting()
        .into_iter()
        .filter(|row| row.reservation.node == "root.nodes.write")
        .collect();
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row.charged_tokens, 0, "{row:?}");
        assert_eq!(
            row.unknown_usage,
            Some(af_contracts::task::usage::TaskUnknownUsageCauseV1::Unreported)
        );
        assert!(row.abandoned.is_none());
        let Some(TaskAttemptResultV1::Failed { diagnostic_id, .. }) = &row.result else {
            panic!("{:?}", row.result);
        };
        let diagnostic = ran.f.cas.get_json(diagnostic_id).unwrap();
        assert_eq!(diagnostic["cause"], "attempt_wall", "{diagnostic}");
        let error = diagnostic["error"].as_str().unwrap();
        assert!(
            error.starts_with("author reached its Attempt wall of 5 s after ")
                && error.ends_with("did not answer within 900ms and was killed)"),
            "{error}"
        );
        let ends: Vec<TaskAttemptWallEndV1> = row
            .raw_artifact_ids
            .iter()
            .filter_map(|id| ran.f.cas.get_optional_artifact(id).ok().flatten())
            .filter(|envelope| envelope.artifact_type == TASK_ATTEMPT_WALL_END_V1)
            .map(|envelope| serde_json::from_value(envelope.payload).unwrap())
            .collect();
        let [end] = ends.as_slice() else {
            panic!("{ends:?}");
        };
        end.validate().unwrap();
        assert_eq!(end.attempt_id, row.attempt_id);
        assert_eq!(end.node, "root.nodes.write");
        assert_eq!(end.task_id, ran.f.task.task_id);
        assert_eq!(
            end.partial_candidate_id, None,
            "a writer of no source keeps no tree"
        );
        assert_eq!(
            Some(end.wall_ms),
            ran.f
                .graph
                .allowances
                .get("root.nodes.write")
                .map(|a| a.wall_ms_per_attempt)
        );
    }
    assert!(
        execution.recoveries().is_empty(),
        "no Attempt was abandoned, so no recovery allowance is spent"
    );
}
