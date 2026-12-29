//! Bundled Stage 4B attested benchmarking (`@af/bench@1`) and untrusted triage
//! (`@std/agent@1.triage_untrusted@1`) runtime verification.

use afl_ir::value::ArtifactRef;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde_json::{Value, json};

use super::{
    Error, Result, State, Step,
    effects::operation_key,
    execution::{BenchHarnessAnchor, Call, Execution, MetricDirection},
};
use crate::{
    approval::encoding::{canonical, hash},
    storage::Store,
};

pub(super) const RUN_SUITE: &str = "@af/bench@1.run_suite@1";
pub(super) const RUN_PATCH: &str = "@af/bench@1.run_patch@1";
pub(super) const EVALUATE_DELTA: &str = "@af/bench@1.evaluate_delta@1";
pub(super) const TRIAGE_UNTRUSTED: &str = "@std/agent@1.triage_untrusted@1";

const SUITE_ATTESTATION_SCHEMA: &str = "afl/bench-attestation@1";
const PATCH_ATTESTATION_SCHEMA: &str = "afl/bench-attestation@2";
const HARNESS_ATTESTATION_FIELD: &str = "harness_attestation";

pub(super) fn registered(operation: &str) -> bool {
    operation == EVALUATE_DELTA
}

/// Sign a canonical Stage 4B benchmark harness attestation receipt for
/// `@af/bench@1.run_suite@1` or `@af/bench@1.run_patch@1`.
pub(super) fn sign_attestation(
    signing_key: &[u8; 32],
    run_id: &str,
    frame: &str,
    operation: &str,
    arguments: &Value,
    output: &Value,
    metric_direction: MetricDirection,
) -> Result<String> {
    let payload = match operation {
        RUN_SUITE => {
            run_suite_attestation_payload(run_id, frame, arguments, output, metric_direction)?
        }
        RUN_PATCH => {
            run_patch_attestation_payload(run_id, frame, arguments, output, metric_direction)?
        }
        _ => return Err(Error::Invalid("benchmark attestation operation")),
    };
    let key = SigningKey::from_bytes(signing_key);
    let signature = key.sign(&payload);
    Ok(format!("ed25519:{}", encode_hex(&signature.to_bytes())))
}

/// Verify a canonical Stage 4B benchmark harness attestation receipt for
/// `@af/bench@1.run_suite@1` or `@af/bench@1.run_patch@1`.
pub(super) fn verify_attestation(
    anchor: &BenchHarnessAnchor,
    run_id: &str,
    frame: &str,
    operation: &str,
    arguments: &Value,
    output: &Value,
    metric_direction: MetricDirection,
) -> Result<()> {
    let attestation = output
        .get(HARNESS_ATTESTATION_FIELD)
        .and_then(Value::as_str)
        .ok_or(Error::Invalid("missing benchmark harness attestation"))?;
    let payload = match operation {
        RUN_SUITE => {
            run_suite_attestation_payload(run_id, frame, arguments, output, metric_direction)?
        }
        RUN_PATCH => {
            run_patch_attestation_payload(run_id, frame, arguments, output, metric_direction)?
        }
        _ => return Err(Error::Invalid("benchmark attestation operation")),
    };
    verify_harness_signature(anchor, &payload, attestation)
}

/// Validate attested benchmark output from `@af/bench@1.run_suite@1` before
/// committing it to the Store. Strips the verified sideband attestation field.
pub(super) fn verify_run_suite(
    exec: &Execution<'_>,
    call: &Call<'_>,
    value: &mut Value,
) -> Result<()> {
    let anchor = exec.host.bench_harness_anchor(call)?;
    let harness_digest = super::string(&value["harness_integrity_digest"])?;
    if !afl_ir::value::is_sha256_digest(harness_digest) {
        return Err(Error::Invalid("benchmark harness_integrity_digest"));
    }
    if anchor.adapter_digest != call.pin.adapter_digest
        || harness_digest != anchor.harness_integrity_digest
    {
        return Err(Error::Invalid(
            "harness_integrity_digest does not match admitted benchmark harness",
        ));
    }
    let repo_ref = super::string(&call.arguments["repo_ref"])?;
    let verified_repo = super::string(&value["verified_repo"])?;
    if verified_repo != repo_ref {
        return Err(Error::Invalid("benchmark verified_repo mismatch"));
    }
    let metric = super::string(&call.arguments["metric"])?;
    let verified_metric = super::string(&value["verified_metric"])?;
    if verified_metric != metric {
        return Err(Error::Invalid("benchmark verified_metric mismatch"));
    }
    let direction = anchor.metric_direction(metric)?;
    let worker_fp = super::string(&value["worker_fingerprint"])?;
    if worker_fp.trim().is_empty() {
        return Err(Error::Invalid("benchmark worker_fingerprint"));
    }
    let report_digest = super::string(&value["report_digest"])?;
    if !af_contracts::is_digest(report_digest) {
        return Err(Error::Invalid("benchmark report_digest"));
    }
    let _ = super::string(&value["resolved_commit"])?;
    let tree_ref = super::string(&value["tree_ref"])?;
    if afl_ir::value::ArtifactRef::parse(tree_ref).is_none() {
        return Err(Error::Invalid("benchmark tree_ref"));
    }
    let empty_digest = hash(b"");
    let empty_ref = ArtifactRef {
        digest: &empty_digest,
        media_type: "text/x-patch",
        size: 0,
    };
    let empty_diff_ref = super::string(&value["empty_diff_ref"])?;
    let empty_diff_digest = super::string(&value["empty_diff_digest"])?;
    if ArtifactRef::parse(empty_diff_ref) != Some(empty_ref) || empty_diff_digest != empty_digest {
        return Err(Error::Invalid("invalid benchmark baseline empty diff"));
    }
    let profile_ref = super::string(&value["profile_ref"])?;
    if afl_ir::value::ArtifactRef::parse(profile_ref).is_none() {
        return Err(Error::Invalid("benchmark profile_ref"));
    }
    let _ = value["score"]
        .as_i64()
        .ok_or(Error::Invalid("benchmark score"))?;

    let attestation = take_attestation(value)?;
    let payload = run_suite_attestation_payload(
        &exec.run.run_id,
        call.frame.as_str(),
        call.arguments,
        value,
        direction,
    )?;
    verify_harness_signature(&anchor, &payload, &attestation)
}

/// Validate attested benchmark output from `@af/bench@1.run_patch@1` before
/// committing it to the Store. Strips the verified sideband attestation field.
pub(super) fn verify_run_patch(
    step: Step<'_>,
    exec: &Execution<'_>,
    call: &Call<'_>,
    value: &mut Value,
) -> Result<()> {
    let independent = step.operands["attested_independent_of"]
        .as_array()
        .filter(|args| {
            args.iter().any(|arg| arg == "base_ref") && args.iter().any(|arg| arg == "patch_ref")
        });
    if independent.is_none() || step.operands["attestation_backed_by"] != "harness_integrity_digest"
    {
        return Err(Error::Invalid("run_patch attestation metadata"));
    }
    let anchor = exec.host.bench_harness_anchor(call)?;
    let harness_digest = super::string(&value["harness_integrity_digest"])?;
    if !afl_ir::value::is_sha256_digest(harness_digest) {
        return Err(Error::Invalid("benchmark harness_integrity_digest"));
    }
    if anchor.adapter_digest != call.pin.adapter_digest
        || harness_digest != anchor.harness_integrity_digest
    {
        return Err(Error::Invalid(
            "harness_integrity_digest does not match admitted benchmark harness",
        ));
    }
    let patch_ref = super::string(&call.arguments["patch_ref"])?;
    if afl_ir::value::ArtifactRef::parse(patch_ref)
        .is_some_and(|artifact| artifact.digest == harness_digest)
    {
        return Err(Error::Invalid(
            "harness_integrity_digest must be independent of patch_ref",
        ));
    }
    if let Some(base_ref) = call.arguments.get("base_ref").and_then(Value::as_str)
        && afl_ir::value::ArtifactRef::parse(base_ref)
            .is_some_and(|artifact| artifact.digest == harness_digest)
    {
        return Err(Error::Invalid(
            "harness_integrity_digest must be independent of base_ref",
        ));
    }
    let metric = super::string(&call.arguments["metric"])?;
    let direction = anchor.metric_direction(metric)?;
    let expected_fp = super::string(&call.arguments["expected_worker_fingerprint"])?;
    let actual_fp = super::string(&value["worker_fingerprint"])?;
    if expected_fp.trim().is_empty() || actual_fp != expected_fp {
        return Err(Error::Invalid("incomparable benchmark worker fingerprint"));
    }
    let report_digest = super::string(&value["report_digest"])?;
    if !af_contracts::is_digest(report_digest) {
        return Err(Error::Invalid("benchmark report_digest"));
    }
    let _ = super::string(&value["patch_sha"])?;
    let _ = value["score"]
        .as_i64()
        .ok_or(Error::Invalid("benchmark score"))?;
    let _ = value["touches_protected_paths"]
        .as_bool()
        .ok_or(Error::Invalid("benchmark touches_protected_paths"))?;

    let attestation = take_attestation(value)?;
    let payload = run_patch_attestation_payload(
        &exec.run.run_id,
        call.frame.as_str(),
        call.arguments,
        value,
        direction,
    )?;
    verify_harness_signature(&anchor, &payload, &attestation)?;
    if ArtifactRef::parse(super::string(&value["tree_ref"])?).is_none() {
        return Err(Error::Invalid("benchmark tree_ref"));
    }
    let diff = ArtifactRef::parse(super::string(&value["diff_ref"])?)
        .filter(|reference| reference.media_type == "text/x-patch")
        .ok_or(Error::Invalid("benchmark diff_ref"))?;
    if diff.digest != super::string(&value["diff_digest"])? {
        return Err(Error::Invalid("benchmark diff_digest mismatch"));
    }
    Ok(())
}

fn take_attestation(value: &mut Value) -> Result<String> {
    let obj = value
        .as_object_mut()
        .ok_or(Error::Invalid("benchmark output object"))?;
    let raw = obj
        .remove(HARNESS_ATTESTATION_FIELD)
        .ok_or(Error::Invalid("missing benchmark harness attestation"))?;
    let sig = raw
        .as_str()
        .ok_or(Error::Invalid("invalid benchmark harness attestation"))?;
    Ok(sig.to_owned())
}

fn run_suite_attestation_payload(
    run_id: &str,
    frame: &str,
    arguments: &Value,
    output: &Value,
    metric_direction: MetricDirection,
) -> Result<Vec<u8>> {
    let score = output["score"]
        .as_i64()
        .ok_or(Error::Invalid("benchmark score"))?;
    canonical(&json!({
        "schema": SUITE_ATTESTATION_SCHEMA,
        "operation": RUN_SUITE,
        "run_id": run_id,
        "frame": frame,
        "repo_ref": super::string(&arguments["repo_ref"])?,
        "branch": super::string(&arguments["branch"])?,
        "metric": super::string(&arguments["metric"])?,
        "metric_direction": metric_direction.as_str(),
        "resolved_commit": super::string(&output["resolved_commit"])?,
        "tree_ref": super::string(&output["tree_ref"])?,
        "empty_diff_ref": super::string(&output["empty_diff_ref"])?,
        "empty_diff_digest": super::string(&output["empty_diff_digest"])?,
        "worker_fingerprint": super::string(&output["worker_fingerprint"])?,
        "harness_integrity_digest": super::string(&output["harness_integrity_digest"])?,
        "score": score,
        "report_digest": super::string(&output["report_digest"])?,
        "profile_ref": super::string(&output["profile_ref"])?,
    }))
    .map_err(Into::into)
}

fn run_patch_attestation_payload(
    run_id: &str,
    frame: &str,
    arguments: &Value,
    output: &Value,
    metric_direction: MetricDirection,
) -> Result<Vec<u8>> {
    let score = output["score"]
        .as_i64()
        .ok_or(Error::Invalid("benchmark score"))?;
    let touches_protected_paths = output["touches_protected_paths"]
        .as_bool()
        .ok_or(Error::Invalid("benchmark touches_protected_paths"))?;
    let changed_paths = output["changed_paths"]
        .as_array()
        .filter(|paths| paths.iter().all(Value::is_string))
        .ok_or(Error::Invalid("benchmark changed_paths"))?;
    canonical(&json!({
        "schema": PATCH_ATTESTATION_SCHEMA,
        "operation": RUN_PATCH,
        "run_id": run_id,
        "frame": frame,
        "repo_ref": super::string(&arguments["repo_ref"])?,
        "origin_base_sha": super::string(&arguments["origin_base_sha"])?,
        "base_ref": super::string(&arguments["base_ref"])?,
        "patch_ref": super::string(&arguments["patch_ref"])?,
        "metric": super::string(&arguments["metric"])?,
        "metric_direction": metric_direction.as_str(),
        "patch_sha": super::string(&output["patch_sha"])?,
        "tree_ref": super::string(&output["tree_ref"])?,
        "diff_ref": super::string(&output["diff_ref"])?,
        "diff_digest": super::string(&output["diff_digest"])?,
        "changed_paths": changed_paths,
        "worker_fingerprint": super::string(&output["worker_fingerprint"])?,
        "harness_integrity_digest": super::string(&output["harness_integrity_digest"])?,
        "score": score,
        "report_digest": super::string(&output["report_digest"])?,
        "touches_protected_paths": touches_protected_paths,
    }))
    .map_err(Into::into)
}

fn verify_harness_signature(
    anchor: &BenchHarnessAnchor,
    payload: &[u8],
    attestation: &str,
) -> Result<()> {
    let hex = attestation
        .strip_prefix("ed25519:")
        .ok_or(Error::Invalid("benchmark harness attestation signature"))?;
    let sig_bytes =
        decode_hex_64(hex).ok_or(Error::Invalid("benchmark harness attestation signature"))?;
    let signature = Signature::from_bytes(&sig_bytes);
    let key = VerifyingKey::from_bytes(&anchor.verifying_key)
        .map_err(|_| Error::Invalid("benchmark harness verifying key"))?;
    if key.is_weak() {
        return Err(Error::Invalid("weak benchmark harness verifying key"));
    }
    key.verify_strict(payload, &signature)
        .map_err(|_| Error::Invalid("benchmark harness attestation verification failed"))
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn decode_hex_64(hex: &str) -> Option<[u8; 64]> {
    if hex.len() != 128
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut out = [0u8; 64];
    for (index, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Validate `@std/agent@1.triage_untrusted@1` output against endorsed canonical JCS
/// arguments before committing it to the Store.
pub(super) fn verify_triage_output(
    step: Step<'_>,
    call: &Call<'_>,
    value: &Value,
    endorsed: bool,
) -> Result<()> {
    if !endorsed {
        return Err(Error::Invalid(
            "triage_untrusted requires an exact decision endorsement",
        ));
    }
    let args = call
        .arguments
        .as_object()
        .ok_or(Error::Invalid("triage_untrusted arguments"))?;
    let output = value
        .as_object()
        .ok_or(Error::Invalid("triage_untrusted output"))?;
    afl_ir::binding::verify_triage_promotion(
        &step.operands["promoted_fields"],
        &step.operands["args"],
        &step.operands["result_type"],
        args,
        output,
    )
    .map_err(Error::Invalid)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BenchLineage<'a> {
    repo_ref: &'a str,
    metric: &'a str,
    metric_direction: MetricDirection,
    worker_fingerprint: &'a str,
    harness_integrity_digest: &'a str,
    origin_base_sha: &'a str,
}

#[derive(Debug, Clone)]
struct RecordedMeasurement {
    frame: String,
    /// Exact producing `run_suite` frame identity for this measurement's search lineage.
    root_suite_frame: Option<String>,
    repo_ref: String,
    metric: String,
    metric_direction: MetricDirection,
    /// `resolved_commit` for `run_suite`, `origin_base_sha` for `run_patch`.
    origin_base_sha: String,
    /// `resolved_commit` for `run_suite`, `patch_sha` for `run_patch`.
    commit_sha: String,
    /// `None` for `run_suite`, `Some(base_ref)` for `run_patch`.
    base_ref: Option<String>,
    expected_worker_fingerprint: Option<String>,
    worker_fingerprint: String,
    harness_integrity_digest: String,
    score: i64,
    report_digest: String,
}

impl RecordedMeasurement {
    fn lineage(&self) -> BenchLineage<'_> {
        BenchLineage {
            repo_ref: &self.repo_ref,
            metric: &self.metric,
            metric_direction: self.metric_direction,
            worker_fingerprint: &self.worker_fingerprint,
            harness_integrity_digest: &self.harness_integrity_digest,
            origin_base_sha: &self.origin_base_sha,
        }
    }
}

#[derive(Debug, Clone)]
struct RecordedDelta {
    frame: String,
    root_suite_frame: Option<String>,
    baseline_report: String,
    candidate_report: String,
    worker_fingerprint: String,
    harness_integrity_digest: String,
    is_improvement: bool,
    measured_score: i64,
    report_digest: String,
}

/// Deterministic native execution for `@af/bench@1.evaluate_delta@1`, anchored to
/// completed, attested `@af/bench@1.run_suite@1`, `@af/bench@1.run_patch@1`, and
/// prior winning `@af/bench@1.evaluate_delta@1` receipts across all epochs in the Store.
pub(super) fn dispatch(
    _ops: &[Step<'_>],
    _state: &State,
    store: &Store,
    exec: &Execution<'_>,
    call: &Call<'_>,
) -> Result<Value> {
    if call.operation != EVALUATE_DELTA {
        return Err(Error::AdapterUnavailable(call.operation.into()));
    }
    let args = call.arguments;
    let baseline_report = super::string(&args["baseline_report"])?;
    let candidate_report = super::string(&args["candidate_report"])?;
    let expected_fp = super::string(&args["expected_worker_fingerprint"])?;
    let actual_fp = super::string(&args["actual_worker_fingerprint"])?;
    let harness_digest = super::string(&args["harness_integrity_digest"])?;
    let candidate_score = args["candidate_score"]
        .as_i64()
        .ok_or(Error::Invalid("benchmark candidate_score"))?;
    let best_score = args["best_score"]
        .as_i64()
        .ok_or(Error::Invalid("benchmark best_score"))?;
    let call_root_suite = args.get("_root_suite_frame").and_then(Value::as_str);

    if !af_contracts::is_digest(baseline_report) || !af_contracts::is_digest(candidate_report) {
        return Err(Error::Invalid("benchmark report digest"));
    }
    if !afl_ir::value::is_sha256_digest(harness_digest) {
        return Err(Error::Invalid("benchmark harness_integrity_digest"));
    }
    if expected_fp.trim().is_empty() || actual_fp != expected_fp {
        return Err(Error::Invalid("incomparable benchmark worker fingerprint"));
    }

    let anchor = exec.host.bench_harness_anchor(call)?;
    if anchor.harness_integrity_digest != harness_digest {
        return Err(Error::Invalid(
            "harness_integrity_digest does not match admitted benchmark harness",
        ));
    }

    let (suites, patches, deltas) = load_recorded_receipts(store, exec, &anchor)?;

    let candidate = select_recorded_trial(matching_recorded_trials(
        &patches,
        call_root_suite,
        candidate_report,
        candidate_score,
        actual_fp,
        harness_digest,
    ))?
    .ok_or(Error::Invalid(
        "missing or inconsistent attested benchmark receipt",
    ))?;

    let explicit_root = call_root_suite.or(candidate.root_suite_frame.as_deref());

    let direction = anchor.metric_direction(&candidate.metric)?;
    if candidate.metric_direction != direction {
        return Err(Error::Invalid("benchmark metric_direction mismatch"));
    }

    let (baseline, resolved_root) = resolve_recorded_baseline(
        &suites,
        &patches,
        &deltas,
        candidate,
        direction,
        call.frame.as_str(),
        baseline_report,
        explicit_root,
        best_score,
    )?;

    verify_configuration_and_lineage(
        &suites,
        baseline,
        candidate,
        resolved_root,
        expected_fp,
        harness_digest,
        best_score,
    )?;

    evaluate_delta_values(
        baseline_report,
        candidate_report,
        resolved_root,
        expected_fp,
        actual_fp,
        harness_digest,
        direction,
        candidate_score,
        best_score,
    )
}

/// A report digest identifies content. Each matching row is a separate admitted
/// trial, whose frame and source identities were bound by its signature.
/// Resolve the row before checking lineage so a failing sibling cannot be
/// discarded in favor of a passing one. Rootless receipts are still eligible
/// because their recorded arguments cannot rule out the requested root.
fn matching_recorded_trials<'a, 'b>(
    patches: &'a [RecordedMeasurement],
    root: Option<&'b str>,
    report: &'b str,
    score: i64,
    fingerprint: &'b str,
    harness_digest: &'b str,
) -> impl Iterator<Item = &'a RecordedMeasurement> + Clone + use<'a, 'b> {
    patches.iter().filter(move |trial| {
        trial.report_digest == report
            && trial.score == score
            && trial.expected_worker_fingerprint.as_deref() == Some(fingerprint)
            && trial.worker_fingerprint == fingerprint
            && trial.harness_integrity_digest == harness_digest
            && root.is_none_or(|root| {
                trial
                    .root_suite_frame
                    .as_deref()
                    .is_none_or(|trial_root| trial_root == root)
            })
    })
}

fn select_recorded_trial<'a>(
    mut matching: impl Iterator<Item = &'a RecordedMeasurement>,
) -> Result<Option<&'a RecordedMeasurement>> {
    let trial = matching.next();
    if matching.next().is_some() {
        return Err(Error::Invalid("ambiguous attested benchmark trial"));
    }
    Ok(trial)
}

fn load_recorded_receipts(
    store: &Store,
    exec: &Execution<'_>,
    anchor: &BenchHarnessAnchor,
) -> Result<(
    Vec<RecordedMeasurement>,
    Vec<RecordedMeasurement>,
    Vec<RecordedDelta>,
)> {
    let mut suites = Vec::new();
    let mut patches = Vec::new();
    let mut deltas = Vec::new();

    for (request, bytes) in store.completed_run_effects(&exec.run.run_id)? {
        let op_id = request.consumer.op_id.as_str();
        if op_id != RUN_SUITE && op_id != RUN_PATCH && op_id != EVALUATE_DELTA {
            continue;
        }
        let pin = exec
            .pin
            .operations
            .get(op_id)
            .ok_or(Error::Invalid("missing pinned benchmark operation"))?;
        let expected_key = operation_key(exec, &request.frame, op_id, pin)?;
        if request.run_id != exec.run.run_id || request.key != expected_key {
            return Err(Error::Invalid("benchmark receipt identity"));
        }
        let binding: Value = serde_json::from_slice(&request.consumer.args_jcs)?;
        let business_args = &binding["business_args"];
        let value: Value = serde_json::from_slice(&bytes)?;

        match op_id {
            RUN_SUITE => {
                let repo_ref = super::recorded_text(&business_args["repo_ref"])?.to_owned();
                let metric = bound_identifier(&business_args["metric"])?.to_owned();
                let metric_direction = anchor.metric_direction(&metric)?;
                let resolved_commit = super::recorded_text(&value["resolved_commit"])?.to_owned();
                let worker_fingerprint =
                    super::recorded_text(&value["worker_fingerprint"])?.to_owned();
                let harness_integrity_digest =
                    super::recorded_text(&value["harness_integrity_digest"])?.to_owned();
                if anchor.adapter_digest != pin.adapter_digest
                    || harness_integrity_digest != anchor.harness_integrity_digest
                {
                    return Err(Error::Invalid(
                        "recorded run_suite harness_integrity_digest mismatch",
                    ));
                }
                if super::recorded_text(&value["verified_repo"])? != repo_ref
                    || super::recorded_text(&value["verified_metric"])? != metric
                {
                    return Err(Error::Invalid("recorded run_suite config mismatch"));
                }
                let score = value["score"]
                    .as_i64()
                    .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
                let report_digest = super::recorded_text(&value["report_digest"])?.to_owned();
                let frame = request.frame.as_str().to_owned();
                suites.push(RecordedMeasurement {
                    root_suite_frame: Some(frame.clone()),
                    frame,
                    repo_ref,
                    metric,
                    metric_direction,
                    origin_base_sha: resolved_commit.clone(),
                    commit_sha: resolved_commit,
                    base_ref: None,
                    expected_worker_fingerprint: None,
                    worker_fingerprint,
                    harness_integrity_digest,
                    score,
                    report_digest,
                });
            }
            RUN_PATCH => {
                let repo_ref = super::recorded_text(&business_args["repo_ref"])?.to_owned();
                let metric = bound_identifier(&business_args["metric"])?.to_owned();
                let metric_direction = anchor.metric_direction(&metric)?;
                let origin_base_sha =
                    super::recorded_text(&business_args["origin_base_sha"])?.to_owned();
                let base_ref = super::recorded_text(&business_args["base_ref"])?.to_owned();
                let expected_worker_fingerprint =
                    super::recorded_text(&business_args["expected_worker_fingerprint"])?.to_owned();
                let root_suite_frame = business_args
                    .get("_root_suite_frame")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let patch_sha = super::recorded_text(&value["patch_sha"])?.to_owned();
                let worker_fingerprint =
                    super::recorded_text(&value["worker_fingerprint"])?.to_owned();
                let harness_integrity_digest =
                    super::recorded_text(&value["harness_integrity_digest"])?.to_owned();
                if anchor.adapter_digest != pin.adapter_digest
                    || harness_integrity_digest != anchor.harness_integrity_digest
                {
                    return Err(Error::Invalid(
                        "recorded run_patch harness_integrity_digest mismatch",
                    ));
                }
                let score = value["score"]
                    .as_i64()
                    .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
                let report_digest = super::recorded_text(&value["report_digest"])?.to_owned();
                patches.push(RecordedMeasurement {
                    frame: request.frame.as_str().to_owned(),
                    root_suite_frame,
                    repo_ref,
                    metric,
                    metric_direction,
                    origin_base_sha,
                    commit_sha: patch_sha,
                    base_ref: Some(base_ref),
                    expected_worker_fingerprint: Some(expected_worker_fingerprint),
                    worker_fingerprint,
                    harness_integrity_digest,
                    score,
                    report_digest,
                });
            }
            EVALUATE_DELTA => {
                let baseline_report = bound_digest(&business_args["baseline_report"])?.to_owned();
                let candidate_report = bound_digest(&business_args["candidate_report"])?.to_owned();
                let worker_fingerprint =
                    super::recorded_text(&business_args["actual_worker_fingerprint"])?.to_owned();
                let harness_integrity_digest =
                    bound_digest(&business_args["harness_integrity_digest"])?.to_owned();
                let root_suite_frame = business_args
                    .get("_root_suite_frame")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let is_improvement = value["is_improvement"]
                    .as_bool()
                    .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
                let measured_score = value["measured_score"]
                    .as_i64()
                    .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
                let report_digest = super::recorded_text(&value["report_digest"])?.to_owned();
                deltas.push(RecordedDelta {
                    frame: request.frame.as_str().to_owned(),
                    root_suite_frame,
                    baseline_report,
                    candidate_report,
                    worker_fingerprint,
                    harness_integrity_digest,
                    is_improvement,
                    measured_score,
                    report_digest,
                });
            }
            _ => {}
        }
    }

    Ok((suites, patches, deltas))
}

fn bound_identifier(value: &Value) -> Result<&str> {
    value
        .get("$ident")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
        .ok_or(Error::Invalid(super::RECORDED_SHAPE))
}

fn bound_digest(value: &Value) -> Result<&str> {
    value
        .get("$digest")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
        .ok_or(Error::Invalid(super::RECORDED_SHAPE))
}

fn frame_epoch_order(frame: &str) -> Vec<u64> {
    frame
        .split('/')
        .filter_map(|segment| segment.rsplit_once('@')?.1.parse::<u64>().ok())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SearchScope {
    /// Calling/delta frame is inside a `revise` loop; scoped to the enclosing loop prefix
    /// (with its iteration `@N` stripped, preserving any outer loop epochs) AND the exact
    /// root `run_suite` frame so independent searches inside the same loop stay isolated.
    Loop {
        loop_prefix: String,
        root_suite_frame: Option<String>,
    },
    /// Calling/delta frame is outside any `revise` loop; scoped to the root `run_suite` frame.
    RootSuite(String),
    /// Fallback when outside a loop and no root `run_suite` can be resolved.
    Frame(String),
}

fn enclosing_loop_scope(frame: &str) -> Option<String> {
    let rest = frame.strip_prefix("fk1:")?;
    let segments: Vec<&str> = rest.split('/').collect();
    let (last_loop_idx, loop_name) = segments.iter().enumerate().rev().find_map(|(i, seg)| {
        let (name, iter) = seg.rsplit_once('@')?;
        (!name.is_empty() && iter.parse::<u64>().is_ok()).then_some((i, name))
    })?;
    let mut scope = String::from("fk1:");
    for seg in &segments[..last_loop_idx] {
        scope.push_str(seg);
        scope.push('/');
    }
    scope.push_str(loop_name);
    Some(scope)
}

fn trial_is_later_than_delta(trial: &RecordedMeasurement, delta: &RecordedDelta) -> bool {
    // Only a strictly later iteration of the same loop rules out a
    // producer. Incomparable frames must still participate in uniqueness.
    let scope = enclosing_loop_scope(&delta.frame);
    scope.is_some()
        && enclosing_loop_scope(&trial.frame) == scope
        && frame_epoch_order(&trial.frame) > frame_epoch_order(&delta.frame)
}

fn trace_root_suite_frame<'a, 'd: 'a>(
    suites: &'a [RecordedMeasurement],
    deltas: impl Iterator<Item = &'d RecordedDelta> + Clone,
    start_report: &'a str,
    explicit_root: Option<&'a str>,
    loop_prefix: Option<&str>,
) -> Result<Option<&'a str>> {
    if explicit_root.is_some() {
        return Ok(explicit_root);
    }
    let mut current = start_report;
    for _ in 0..=deltas.clone().count() {
        let mut matching = suites.iter().filter(|suite| suite.report_digest == current);
        if let Some(suite) = matching.next() {
            if matching.next().is_some() {
                return Err(Error::Invalid(
                    "ambiguous benchmark root suite for report_digest",
                ));
            }
            return Ok(Some(&suite.frame));
        }

        let mut parents = deltas.clone().filter(|delta| {
            let delta_loop = enclosing_loop_scope(&delta.frame);
            let scope_matches = match loop_prefix {
                Some(prefix) => delta_loop.as_deref() == Some(prefix) || delta_loop.is_none(),
                None => delta_loop.is_none(),
            };
            delta.is_improvement
                && scope_matches
                && (delta.report_digest == current || delta.candidate_report == current)
        });
        let Some(parent) = parents.next() else {
            return Ok(None);
        };
        // Several evaluations of a report can supply the same root or the
        // same next hop. Different witnesses cannot resolve a root by order.
        let root = parent.root_suite_frame.as_deref();
        if parents.any(|other| {
            other.root_suite_frame.as_deref() != root
                || (root.is_none() && other.baseline_report != parent.baseline_report)
        }) {
            return Err(Error::Invalid("ambiguous benchmark root along delta chain"));
        }
        if root.is_some() {
            return Ok(root);
        }
        current = &parent.baseline_report;
    }
    Ok(None)
}

fn search_scope_for_call<'a, 'd: 'a>(
    frame: &str,
    baseline_report: &'a str,
    explicit_root: Option<&'a str>,
    suites: &'a [RecordedMeasurement],
    deltas: impl Iterator<Item = &'d RecordedDelta> + Clone,
) -> Result<(SearchScope, Option<&'a str>)> {
    if let Some(loop_prefix) = enclosing_loop_scope(frame) {
        let root_suite_frame = trace_root_suite_frame(
            suites,
            deltas,
            baseline_report,
            explicit_root,
            Some(&loop_prefix),
        )?;
        return Ok((
            SearchScope::Loop {
                loop_prefix,
                root_suite_frame: root_suite_frame.map(str::to_owned),
            },
            root_suite_frame,
        ));
    }
    if let Some(root_suite) =
        trace_root_suite_frame(suites, deltas, baseline_report, explicit_root, None)?
    {
        return Ok((
            SearchScope::RootSuite(root_suite.to_owned()),
            Some(root_suite),
        ));
    }
    Ok((SearchScope::Frame(frame.to_owned()), explicit_root))
}

fn earlier_winning_trial<'a>(
    patches: &'a [RecordedMeasurement],
    deltas: &'a [RecordedDelta],
    trial: &RecordedMeasurement,
    delta: &RecordedDelta,
    root: &str,
) -> Option<(&'a RecordedDelta, &'a RecordedMeasurement)> {
    // Only an earlier iteration of the same loop proves that a baseline
    // evaluation preceded the dependent patch.
    let scope = enclosing_loop_scope(&delta.frame)?;
    let trial_epoch = frame_epoch_order(&trial.frame);
    let mut matches = deltas.iter().filter(|prior| {
        prior.report_digest == delta.baseline_report
            && prior
                .root_suite_frame
                .as_deref()
                .is_none_or(|id| id == root)
            && enclosing_loop_scope(&prior.frame).as_ref() == Some(&scope)
            && frame_epoch_order(&prior.frame) < trial_epoch
    });
    let prior = matches.next()?;
    if matches.next().is_some() || !prior.is_improvement {
        return None;
    }

    let winners = matching_recorded_trials(
        patches,
        prior.root_suite_frame.as_deref(),
        &prior.candidate_report,
        prior.measured_score,
        &prior.worker_fingerprint,
        &prior.harness_integrity_digest,
    );
    let winner =
        select_recorded_trial(winners.filter(|trial| !trial_is_later_than_delta(trial, prior)))
            .ok()??;

    (winner.root_suite_frame.as_deref() == Some(root)
        && enclosing_loop_scope(&winner.frame).as_ref() == Some(&scope))
    .then_some((prior, winner))
}

// A proof belongs to the exact delta row. A digest may be shared by
// evaluations at different frames.
type DisjointProof<'a> = (&'a RecordedDelta, Vec<&'a str>);

fn proves_disjoint_root(proofs: &[DisjointProof<'_>], delta: &RecordedDelta, root: &str) -> bool {
    proofs
        .iter()
        .any(|(proved, roots)| std::ptr::eq(*proved, delta) && !roots.contains(&root))
}

fn trial_has_current_suite_baseline(
    suites: &[RecordedMeasurement],
    patches: &[RecordedMeasurement],
    deltas: &[RecordedDelta],
    delta: &RecordedDelta,
    trial: &RecordedMeasurement,
    proofs: &[DisjointProof<'_>],
) -> bool {
    let Some(trial_root) = trial.root_suite_frame.as_deref() else {
        return false;
    };
    let mut roots = suites.iter().filter(|suite| suite.frame == trial_root);
    let Some(suite) = roots.next() else {
        return false;
    };
    if roots.next().is_some() {
        return false;
    }

    let loop_prefix = enclosing_loop_scope(&delta.frame);
    let scope = match &loop_prefix {
        Some(prefix) => SearchScope::Loop {
            loop_prefix: prefix.clone(),
            root_suite_frame: Some(trial_root.to_owned()),
        },
        None => SearchScope::RootSuite(trial_root.to_owned()),
    };
    let mut delta = delta;
    let mut trial = trial;
    let mut check_winner_digest = false;
    loop {
        let trial_epoch = frame_epoch_order(&trial.frame);
        if enclosing_loop_scope(&trial.frame) != loop_prefix
            || trial_epoch > frame_epoch_order(&delta.frame)
        {
            return false;
        }
        let parent = if suite.report_digest == delta.baseline_report {
            None
        } else {
            let Some(parent) = earlier_winning_trial(patches, deltas, trial, delta, trial_root)
            else {
                return false;
            };
            Some(parent)
        };
        // Exclude the evaluation consuming this trial and receipts proved
        // later than the trial. Other evaluations in the trial's epoch
        // cannot establish precedence from their frame names or row order.
        let history = deltas.iter().filter(|prior| {
            !std::ptr::eq(*prior, delta) && frame_epoch_order(&prior.frame) <= trial_epoch
        });
        let Ok(winners) = recorded_winners(
            suites,
            patches,
            history,
            trial.lineage(),
            &scope,
            |prior, root| {
                frame_epoch_order(&prior.frame) < trial_epoch
                    && proves_disjoint_root(proofs, prior, root)
            },
        ) else {
            return false;
        };
        if winners.iter().any(|(prior, patch)| {
            frame_epoch_order(&prior.frame) == trial_epoch
                || enclosing_loop_scope(&patch.frame) != loop_prefix
                || frame_epoch_order(&patch.frame) > frame_epoch_order(&prior.frame)
        }) {
            return false;
        }
        match (
            select_winning_baseline(&winners, trial.metric_direction),
            parent,
        ) {
            (None, None) => (),
            (Some((current, _)), Some((prior, _))) if std::ptr::eq(current, prior) => (),
            _ => return false,
        }

        let baseline = parent.map_or(suite, |(_, winner)| winner);
        if !trial
            .metric_direction
            .is_improvement(trial.score, baseline.score)
            || verify_configuration_and_lineage(
                suites,
                baseline,
                trial,
                Some(trial_root),
                &delta.worker_fingerprint,
                &delta.harness_integrity_digest,
                baseline.score,
            )
            .is_err()
        {
            return false;
        }

        // Reconstruct the native winner receipt using the proved base and
        // score before using it to exclude a dependent delta.
        if check_winner_digest
            && !evaluate_delta_values(
                &delta.baseline_report,
                &delta.candidate_report,
                Some(trial_root),
                &delta.worker_fingerprint,
                &delta.worker_fingerprint,
                &delta.harness_integrity_digest,
                trial.metric_direction,
                trial.score,
                baseline.score,
            )
            .is_ok_and(|result| result["report_digest"].as_str() == Some(&delta.report_digest))
        {
            return false;
        }

        // Each parent has a strictly smaller epoch in this loop, so a
        // malformed cycle cannot keep the walk running.
        let Some((prior, winner)) = parent else {
            return true;
        };
        delta = prior;
        trial = winner;
        check_winner_digest = true;
    }
}

fn prove_disjoint_suite_baseline(
    suites: &[RecordedMeasurement],
    patches: &[RecordedMeasurement],
    deltas: &[RecordedDelta],
    target: &RecordedDelta,
    requested_root: &str,
) -> bool {
    let loop_prefix = enclosing_loop_scope(&target.frame);
    let target_epoch = frame_epoch_order(&target.frame);
    let mut earlier: Vec<_> = deltas
        .iter()
        .filter(|delta| {
            delta.is_improvement
                && delta.root_suite_frame.is_none()
                && enclosing_loop_scope(&delta.frame) == loop_prefix
                && frame_epoch_order(&delta.frame) < target_epoch
        })
        .collect();
    earlier.sort_by_cached_key(|delta| frame_epoch_order(&delta.frame));

    // A historical lookup may use already proved disjoint ambiguities from
    // earlier epochs. It cannot re-enter a proof for the same ambiguity.
    let mut proofs = Vec::new();
    for delta in earlier.into_iter().chain(std::iter::once(target)) {
        let possible_producers = matching_recorded_trials(
            patches,
            None,
            &delta.candidate_report,
            delta.measured_score,
            &delta.worker_fingerprint,
            &delta.harness_integrity_digest,
        )
        .filter(|trial| !trial_is_later_than_delta(trial, delta));
        if select_recorded_trial(possible_producers.clone()).is_err()
            && let Some(roots) = possible_producers
                .map(|trial| {
                    let root = trial.root_suite_frame.as_deref()?;
                    trial_has_current_suite_baseline(suites, patches, deltas, delta, trial, &proofs)
                        .then_some(root)
                })
                .collect::<Option<Vec<_>>>()
        {
            proofs.push((delta, roots));
        }
    }
    proves_disjoint_root(&proofs, target, requested_root)
}

fn current_winning_baseline<'a, 'b>(
    suites: &[RecordedMeasurement],
    patches: &'a [RecordedMeasurement],
    deltas: &'b [RecordedDelta],
    lineage: BenchLineage<'_>,
    direction: MetricDirection,
    scope: &SearchScope,
) -> Result<Option<(&'b RecordedDelta, &'a RecordedMeasurement)>> {
    let winners = recorded_winners(
        suites,
        patches,
        deltas.iter(),
        lineage,
        scope,
        |delta, root| prove_disjoint_suite_baseline(suites, patches, deltas, delta, root),
    )?;
    Ok(select_winning_baseline(&winners, direction))
}

fn recorded_winners<'a, 'b>(
    suites: &[RecordedMeasurement],
    patches: &'a [RecordedMeasurement],
    deltas: impl Iterator<Item = &'b RecordedDelta> + Clone,
    lineage: BenchLineage<'_>,
    scope: &SearchScope,
    mut skip_ambiguity: impl FnMut(&'b RecordedDelta, &str) -> bool,
) -> Result<Vec<(&'b RecordedDelta, &'a RecordedMeasurement)>> {
    let (loop_prefix, root) = match scope {
        SearchScope::RootSuite(root) => (None, Some(root.as_str())),
        SearchScope::Loop {
            loop_prefix,
            root_suite_frame,
        } => (Some(loop_prefix.as_str()), root_suite_frame.as_deref()),
        SearchScope::Frame(_) => (None, None),
    };
    let mut winners = Vec::new();
    for delta in deltas.clone().filter(|delta| delta.is_improvement) {
        let delta_root = delta.root_suite_frame.as_deref();
        if enclosing_loop_scope(&delta.frame).as_deref() != loop_prefix
            || matches!((root, delta_root), (Some(root), Some(delta_root)) if root != delta_root)
        {
            continue;
        }
        // A historical delta can omit the root even when its producing trial
        // recorded it. The current search's root cannot identify that trial.
        let mut matching = matching_recorded_trials(
            patches,
            delta_root,
            &delta.candidate_report,
            delta.measured_score,
            &delta.worker_fingerprint,
            &delta.harness_integrity_digest,
        );
        // Apply chronology to each delta before deciding whether its producer
        // is unique or needs a disjointness proof.
        let possible = matching
            .clone()
            .filter(|trial| !trial_is_later_than_delta(trial, delta));
        let patch = match select_recorded_trial(possible) {
            Ok(None) if matching.next().is_some() => {
                return Err(Error::Invalid(
                    "attested benchmark trial is later than its delta",
                ));
            }
            Ok(patch) => patch,
            // The digest binds report content. Exclude this delta only when
            // every possible producer proves its own disjoint suite and base.
            Err(_)
                if delta_root.is_none() && root.is_some_and(|root| skip_ambiguity(delta, root)) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let (delta_scope, _) = search_scope_for_call(
            &delta.frame,
            &delta.baseline_report,
            delta_root.or_else(|| patch.and_then(|trial| trial.root_suite_frame.as_deref())),
            suites,
            deltas.clone(),
        )?;
        if &delta_scope != scope {
            continue;
        }
        if let Some(patch) = patch.filter(|patch| patch.lineage() == lineage) {
            winners.push((delta, patch));
        }
    }

    Ok(winners)
}

fn select_winning_baseline<'a, 'b>(
    winners: &[(&'b RecordedDelta, &'a RecordedMeasurement)],
    direction: MetricDirection,
) -> Option<(&'b RecordedDelta, &'a RecordedMeasurement)> {
    let is_superseded = |delta: &RecordedDelta| {
        winners.iter().any(|(other, _)| {
            other.report_digest != delta.report_digest
                && (other.baseline_report == delta.report_digest
                    || other.baseline_report == delta.candidate_report)
        })
    };

    winners.iter().copied().max_by(|(a, _), (b, _)| {
        let a_active = !is_superseded(a);
        let b_active = !is_superseded(b);
        a_active
            .cmp(&b_active)
            .then_with(|| direction.compare_better(a.measured_score, b.measured_score))
            .then_with(|| frame_epoch_order(&a.frame).cmp(&frame_epoch_order(&b.frame)))
            .then_with(|| a.frame.cmp(&b.frame))
            .then_with(|| a.report_digest.cmp(&b.report_digest))
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_recorded_baseline<'a>(
    suites: &'a [RecordedMeasurement],
    patches: &'a [RecordedMeasurement],
    deltas: &'a [RecordedDelta],
    candidate: &RecordedMeasurement,
    direction: MetricDirection,
    call_frame: &str,
    baseline_report: &'a str,
    explicit_root: Option<&'a str>,
    best_score: i64,
) -> Result<(&'a RecordedMeasurement, Option<&'a str>)> {
    let (scope, resolved_root) = search_scope_for_call(
        call_frame,
        baseline_report,
        explicit_root,
        suites,
        deltas.iter(),
    )?;
    if let Some((current_delta, current_patch)) = current_winning_baseline(
        suites,
        patches,
        deltas,
        candidate.lineage(),
        direction,
        &scope,
    )? {
        if baseline_report != current_delta.report_digest
            && baseline_report != current_delta.candidate_report
        {
            return Err(Error::Invalid(
                "benchmark baseline_report is superseded by a newer winning trial",
            ));
        }
        if current_delta.measured_score != best_score
            || current_delta.worker_fingerprint != candidate.worker_fingerprint
            || current_delta.harness_integrity_digest != candidate.harness_integrity_digest
        {
            return Err(Error::Invalid(
                "baseline evaluate_delta receipt does not match current winning trial",
            ));
        }
        return Ok((current_patch, resolved_root));
    }
    if let Some(root) = resolved_root {
        if let Some(suite) = suites
            .iter()
            .find(|item| item.frame == root && item.report_digest == baseline_report)
        {
            return Ok((suite, Some(suite.frame.as_str())));
        }
    } else {
        let mut matching = suites
            .iter()
            .filter(|item| item.report_digest == baseline_report);
        if let Some(first) = matching.next() {
            if matching.next().is_some() {
                return Err(Error::Invalid(
                    "ambiguous benchmark root suite for report_digest",
                ));
            }
            return Ok((first, Some(first.frame.as_str())));
        }
    }
    if patches
        .iter()
        .any(|item| item.report_digest == baseline_report)
    {
        return Err(Error::Invalid(
            "baseline run_patch receipt is not an attested winning trial",
        ));
    }
    if deltas
        .iter()
        .any(|item| item.report_digest == baseline_report)
    {
        return Err(Error::Invalid(
            "baseline evaluate_delta receipt is not an attested winning trial",
        ));
    }
    Err(Error::Invalid(
        "missing or inconsistent baseline benchmark receipt",
    ))
}

fn verify_configuration_and_lineage(
    suites: &[RecordedMeasurement],
    baseline: &RecordedMeasurement,
    candidate: &RecordedMeasurement,
    resolved_root: Option<&str>,
    expected_fp: &str,
    harness_digest: &str,
    best_score: i64,
) -> Result<()> {
    if baseline.score != best_score {
        return Err(Error::Invalid("benchmark baseline score mismatch"));
    }
    if baseline.repo_ref != candidate.repo_ref {
        return Err(Error::Invalid("benchmark repository mismatch"));
    }
    if baseline.metric != candidate.metric {
        return Err(Error::Invalid("benchmark metric mismatch"));
    }
    if baseline.metric_direction != candidate.metric_direction {
        return Err(Error::Invalid("benchmark metric_direction mismatch"));
    }
    if baseline.worker_fingerprint != expected_fp
        || candidate.worker_fingerprint != expected_fp
        || baseline.worker_fingerprint != candidate.worker_fingerprint
    {
        return Err(Error::Invalid("incomparable benchmark worker fingerprint"));
    }
    if baseline.harness_integrity_digest != harness_digest
        || candidate.harness_integrity_digest != harness_digest
        || baseline.harness_integrity_digest != candidate.harness_integrity_digest
    {
        return Err(Error::Invalid(
            "benchmark harness_integrity_digest mismatch between baseline and candidate",
        ));
    }
    if baseline.origin_base_sha != candidate.origin_base_sha {
        return Err(Error::Invalid(
            "benchmark origin_base_sha mismatch between baseline and candidate",
        ));
    }
    let has_root_suite = suites.iter().any(|suite| {
        suite.lineage() == candidate.lineage()
            && suite.commit_sha == candidate.origin_base_sha
            && resolved_root.is_none_or(|root| suite.frame == root)
    });
    if !has_root_suite {
        return Err(Error::Invalid(
            "benchmark candidate origin_base_sha does not match attested root run_suite",
        ));
    }
    let candidate_base = candidate
        .base_ref
        .as_deref()
        .ok_or(Error::Invalid("benchmark candidate base_ref"))?;
    if candidate_base != baseline.commit_sha {
        return Err(Error::Invalid(
            "benchmark source lineage mismatch between baseline and candidate",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn evaluate_delta_values(
    baseline_report: &str,
    candidate_report: &str,
    root_suite_frame: Option<&str>,
    expected_fp: &str,
    actual_fp: &str,
    harness_digest: &str,
    direction: MetricDirection,
    candidate_score: i64,
    best_score: i64,
) -> Result<Value> {
    if !af_contracts::is_digest(baseline_report) || !af_contracts::is_digest(candidate_report) {
        return Err(Error::Invalid("benchmark report digest"));
    }
    if !afl_ir::value::is_sha256_digest(harness_digest) {
        return Err(Error::Invalid("benchmark harness_integrity_digest"));
    }
    if expected_fp.trim().is_empty() || actual_fp != expected_fp {
        return Err(Error::Invalid("incomparable benchmark worker fingerprint"));
    }
    let is_improvement = direction.is_improvement(candidate_score, best_score);
    let delta = direction.delta(candidate_score, best_score);
    let mut preimage = json!({
        "schema": "afl/bench-delta@1",
        "baseline_report": baseline_report,
        "candidate_report": candidate_report,
        "worker_fingerprint": actual_fp,
        "harness_integrity_digest": harness_digest,
        "direction": direction.as_str(),
        "best_score": best_score,
        "candidate_score": candidate_score,
        "delta": delta,
        "is_improvement": is_improvement,
    });
    if let Some(root) = root_suite_frame {
        preimage["root_suite_frame"] = Value::String(root.to_owned());
    }
    let report_digest = hash(&canonical(&preimage)?);
    Ok(json!({
        "is_improvement": is_improvement,
        "measured_score": candidate_score,
        "report_digest": report_digest,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::{RunContext, VerifiedTrust};
    use crate::reducer::execution::{
        Adapter, Allowance, BenchHarnessAnchor, ClockEvidence, ClockSample, DispatchKind,
        ExecutionPolicy, Host, OperationPin,
    };
    use crate::storage::{EffectRequest, FrameKey};
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::atomic::AtomicBool,
        time::Duration,
    };

    const HARNESS_SIGNING_KEY: [u8; 32] = [7u8; 32];
    const OTHER_SIGNING_KEY: [u8; 32] = [9u8; 32];

    fn test_anchor_with_directions(
        harness_digest: &str,
        metric_directions: BTreeMap<String, MetricDirection>,
    ) -> BenchHarnessAnchor {
        let verifying_key = SigningKey::from_bytes(&HARNESS_SIGNING_KEY)
            .verifying_key()
            .to_bytes();
        BenchHarnessAnchor {
            verifying_key,
            adapter_digest: harness_digest.into(),
            harness_integrity_digest: harness_digest.into(),
            metric_directions,
        }
    }

    fn test_anchor(harness_digest: &str) -> BenchHarnessAnchor {
        test_anchor_with_directions(
            harness_digest,
            BTreeMap::from([
                ("p99_dispatch_us".into(), MetricDirection::LowerIsBetter),
                ("throughput_rps".into(), MetricDirection::HigherIsBetter),
            ]),
        )
    }

    fn test_pin() -> OperationPin {
        OperationPin {
            adapter_digest: format!("sha256:{}", "a".repeat(64)),
            authority_instance_id: "bench-test".into(),
            kind: DispatchKind::Local,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        }
    }

    struct StubHost {
        anchor: Option<BenchHarnessAnchor>,
        cancel: AtomicBool,
    }

    impl Host for StubHost {
        fn trust(&self) -> &VerifiedTrust {
            unimplemented!("not needed for unit verification tests")
        }
        fn clock(&self) -> Result<ClockSample> {
            unimplemented!()
        }
        fn revoked(&self) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }
        fn cancellation(&self) -> &AtomicBool {
            &self.cancel
        }
        fn adapter(&self, _call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
            unimplemented!()
        }
        fn authorize(&self, _run: &RunContext, _call: &Call<'_>) -> Result<()> {
            Ok(())
        }
        fn bench_harness_anchor(&self, _call: &Call<'_>) -> Result<BenchHarnessAnchor> {
            self.anchor.clone().ok_or(Error::Invalid(
                "missing admitted benchmark harness trust anchor",
            ))
        }
    }

    fn stub_exec<'a>(host: &'a StubHost, pin: &'a ExecutionPolicy) -> Execution<'a> {
        Execution {
            subruns: None,
            pin,
            host,
            run: RunContext {
                run_id: "run-bench-1".into(),
                workflow: "bench_test".into(),
                repository: "acme/af-engine".into(),
                pin_digest: format!("sha256:{}", "f".repeat(64)),
                inputs_digest: format!("sha256:{}", "e".repeat(64)),
                trust_digest: format!("sha256:{}", "d".repeat(64)),
                trust_serial: 1,
                on_behalf_of: "principal:alice@acme.example".into(),
                started_by: "principal:bot@acme.example".into(),
            },
            wall_ms: 60_000,
            run_ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        }
    }

    fn stub_policy(harness_pin: &OperationPin) -> ExecutionPolicy {
        let mut operations = BTreeMap::new();
        operations.insert(RUN_SUITE.into(), harness_pin.clone());
        operations.insert(RUN_PATCH.into(), harness_pin.clone());
        operations.insert(
            EVALUATE_DELTA.into(),
            crate::reducer::execution::builtin_bench(EVALUATE_DELTA).unwrap(),
        );
        ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "boot-1".into(),
                boot_ms: 0,
                utc_upper_ms: 1_700_000_000_000,
                utc_lower_ms: 1_700_000_000_000,
            },
            max_slew_ppm: 100,
            run_ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            operations,
            providers: BTreeMap::new(),
        }
    }

    #[test]
    fn run_suite_and_run_patch_require_verifiable_harness_attestation() {
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let harness_digest = format!("sha256:{}", "b".repeat(64));
        let anchor = BenchHarnessAnchor {
            harness_integrity_digest: harness_digest.clone(),
            ..test_anchor(&pin.adapter_digest)
        };
        let host = StubHost {
            anchor: Some(anchor.clone()),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let cancel = AtomicBool::new(false);
        let result_type = json!({});

        let suite_frame = FrameKey::new("fk1:baseline").unwrap();
        let suite_args = json!({
            "repo_ref": "acme/af-engine",
            "branch": "main",
            "metric": "p99_dispatch_us",
        });
        let suite_call = Call {
            frame: &suite_frame,
            operation: RUN_SUITE,
            arguments: &suite_args,
            provider: None,
            pin: &pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let empty_digest = hash(b"");
        let empty_ref = format!("artifact:{empty_digest}@text/x-patch:0");
        let mut valid_suite = json!({
            "verified_repo": "acme/af-engine",
            "verified_metric": "p99_dispatch_us",
            "resolved_commit": "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa",
            "tree_ref": format!("artifact:sha256:{}@application/vnd.af.tree+tar:512", "5".repeat(64)),
            "empty_diff_ref": empty_ref,
            "empty_diff_digest": empty_digest,
            "worker_fingerprint": "hw:epyc-9354-linux-x86_64:rev4",
            "harness_integrity_digest": harness_digest,
            "score": 840,
            "report_digest": format!("sha256:{}", "4".repeat(64)),
            "profile_ref": format!("artifact:sha256:{}@application/json:256", "8".repeat(64)),
        });
        let suite_sig = sign_attestation(
            &HARNESS_SIGNING_KEY,
            &exec.run.run_id,
            suite_frame.as_str(),
            RUN_SUITE,
            &suite_args,
            &valid_suite,
            MetricDirection::LowerIsBetter,
        )
        .unwrap();
        valid_suite[HARNESS_ATTESTATION_FIELD] = json!(suite_sig);

        let mut verified_suite = valid_suite.clone();
        assert!(verify_run_suite(&exec, &suite_call, &mut verified_suite).is_ok());
        assert!(verified_suite.get(HARNESS_ATTESTATION_FIELD).is_none());

        let patch = b"diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
        let patch_digest = hash(patch);
        let patch_ref = format!("artifact:{patch_digest}@text/x-patch:{}", patch.len());
        for (case, reference, digest) in [
            ("nonempty patch", patch_ref.as_str(), patch_digest.as_str()),
            (
                "mismatched ref digest",
                &format!("artifact:{patch_digest}@text/x-patch:0"),
                &empty_digest,
            ),
            ("empty ref with nonempty digest", &empty_ref, &patch_digest),
            (
                "wrong media type",
                &format!("artifact:{empty_digest}@text/plain:0"),
                &empty_digest,
            ),
            (
                "wrong length",
                &format!("artifact:{empty_digest}@text/x-patch:1"),
                &empty_digest,
            ),
        ] {
            let mut invalid = valid_suite.clone();
            invalid["empty_diff_ref"] = json!(reference);
            invalid["empty_diff_digest"] = json!(digest);
            invalid[HARNESS_ATTESTATION_FIELD] = json!(
                sign_attestation(
                    &HARNESS_SIGNING_KEY,
                    &exec.run.run_id,
                    suite_frame.as_str(),
                    RUN_SUITE,
                    &suite_args,
                    &invalid,
                    MetricDirection::LowerIsBetter,
                )
                .unwrap()
            );
            verify_attestation(
                &anchor,
                &exec.run.run_id,
                suite_frame.as_str(),
                RUN_SUITE,
                &suite_args,
                &invalid,
                MetricDirection::LowerIsBetter,
            )
            .unwrap();
            assert!(
                matches!(
                    verify_run_suite(&exec, &suite_call, &mut invalid),
                    Err(Error::Invalid("invalid benchmark baseline empty diff"))
                ),
                "expected signed run_suite rejection for {case}"
            );
        }

        // Missing attestation rejected.
        let mut unattested_suite = valid_suite.clone();
        unattested_suite
            .as_object_mut()
            .unwrap()
            .remove(HARNESS_ATTESTATION_FIELD);
        assert!(verify_run_suite(&exec, &suite_call, &mut unattested_suite).is_err());

        // Tampered score with original signature rejected.
        let mut tampered_suite = valid_suite.clone();
        tampered_suite["score"] = json!(100);
        assert!(verify_run_suite(&exec, &suite_call, &mut tampered_suite).is_err());

        // Tampering with any promoted run_suite observation field invalidates the signature.
        for (field, replacement) in [
            (
                "tree_ref",
                json!(format!(
                    "artifact:sha256:{}@application/vnd.af.tree+tar:512",
                    "e".repeat(64)
                )),
            ),
            (
                "empty_diff_ref",
                json!(format!("artifact:sha256:{}@text/x-patch:0", "d".repeat(64))),
            ),
            (
                "empty_diff_digest",
                json!(format!("sha256:{}", "c".repeat(64))),
            ),
            (
                "profile_ref",
                json!(format!(
                    "artifact:sha256:{}@application/json:256",
                    "b".repeat(64)
                )),
            ),
        ] {
            let mut tampered = valid_suite.clone();
            tampered[field] = replacement;
            assert!(
                verify_attestation(
                    &anchor,
                    &exec.run.run_id,
                    suite_frame.as_str(),
                    RUN_SUITE,
                    &suite_args,
                    &tampered,
                    MetricDirection::LowerIsBetter,
                )
                .is_err(),
                "expected run_suite signature rejection when tampering {field}"
            );
            assert!(
                verify_run_suite(&exec, &suite_call, &mut tampered).is_err(),
                "expected run_suite admission rejection when tampering {field}"
            );
        }

        // Wrong signing key rejected.
        let mut forged_suite = valid_suite.clone();
        forged_suite[HARNESS_ATTESTATION_FIELD] = json!(
            sign_attestation(
                &OTHER_SIGNING_KEY,
                &exec.run.run_id,
                suite_frame.as_str(),
                RUN_SUITE,
                &suite_args,
                &valid_suite,
                MetricDirection::LowerIsBetter,
            )
            .unwrap()
        );
        assert!(verify_run_suite(&exec, &suite_call, &mut forged_suite).is_err());

        // Verify run_patch attestation.
        let operands = json!({
            "operation": RUN_PATCH,
            "attested_independent_of": ["base_ref", "patch_ref"],
            "attestation_backed_by": "harness_integrity_digest",
        });
        let step = Step {
            path: "trial",
            opcode: "call",
            operands: &operands,
        };
        let frame = FrameKey::new("fk1:trial").unwrap();
        let patch_digest = format!("sha256:{}", "1".repeat(64));
        let diff_digest = format!("sha256:{}", "2".repeat(64));
        let report_digest = format!("sha256:{}", "3".repeat(64));
        let args = json!({
            "repo_ref": "acme/af-engine",
            "origin_base_sha": "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa",
            "base_ref": "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa",
            "patch_ref": format!("artifact:{patch_digest}@text/x-patch:128"),
            "metric": "p99_dispatch_us",
            "expected_worker_fingerprint": "hw:epyc-9354-linux-x86_64:rev4",
        });
        let call = Call {
            frame: &frame,
            operation: RUN_PATCH,
            arguments: &args,
            provider: None,
            pin: &pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let mut valid = json!({
            "patch_sha": "sha1:1111111111111111111111111111111111111111",
            "tree_ref": format!("artifact:sha256:{}@application/x-git-tree:512", "5".repeat(64)),
            "diff_ref": format!("artifact:{diff_digest}@text/x-patch:128"),
            "diff_digest": diff_digest,
            "changed_paths": ["old.rs", "src/lib.rs"],
            "harness_integrity_digest": harness_digest,
            "worker_fingerprint": "hw:epyc-9354-linux-x86_64:rev4",
            "report_digest": report_digest,
            "score": 690,
            "touches_protected_paths": false,
        });
        let sig = sign_attestation(
            &HARNESS_SIGNING_KEY,
            &exec.run.run_id,
            frame.as_str(),
            RUN_PATCH,
            &args,
            &valid,
            MetricDirection::LowerIsBetter,
        )
        .unwrap();
        valid[HARNESS_ATTESTATION_FIELD] = json!(sig);

        let mut verified = valid.clone();
        assert!(verify_run_patch(step, &exec, &call, &mut verified).is_ok());
        assert!(verified.get(HARNESS_ATTESTATION_FIELD).is_none());
        let mut mismatched_diff = valid.clone();
        mismatched_diff["diff_digest"] = json!(patch_digest);
        mismatched_diff[HARNESS_ATTESTATION_FIELD] = json!(
            sign_attestation(
                &HARNESS_SIGNING_KEY,
                &exec.run.run_id,
                frame.as_str(),
                RUN_PATCH,
                &args,
                &mismatched_diff,
                MetricDirection::LowerIsBetter,
            )
            .unwrap()
        );
        assert!(matches!(
            verify_run_patch(step, &exec, &call, &mut mismatched_diff),
            Err(Error::Invalid("benchmark diff_digest mismatch"))
        ));

        // Unattested adapter output (echoed strings only, no signature) must be rejected.
        let mut unattested = valid.clone();
        unattested
            .as_object_mut()
            .unwrap()
            .remove(HARNESS_ATTESTATION_FIELD);
        assert!(verify_run_patch(step, &exec, &call, &mut unattested).is_err());

        // Tampered score or touches_protected_paths must be rejected.
        let mut tampered_score = valid.clone();
        tampered_score["score"] = json!(10);
        assert!(verify_run_patch(step, &exec, &call, &mut tampered_score).is_err());

        let mut tampered_protected = valid.clone();
        tampered_protected["touches_protected_paths"] = json!(true);
        assert!(verify_run_patch(step, &exec, &call, &mut tampered_protected).is_err());

        // Signature from wrong run/frame (replay across frames) must be rejected.
        let mut replayed = valid.clone();
        replayed[HARNESS_ATTESTATION_FIELD] = json!(
            sign_attestation(
                &HARNESS_SIGNING_KEY,
                &exec.run.run_id,
                "fk1:other_frame",
                RUN_PATCH,
                &args,
                &valid,
                MetricDirection::LowerIsBetter,
            )
            .unwrap()
        );
        assert!(verify_run_patch(step, &exec, &call, &mut replayed).is_err());

        // Missing host trust anchor fails closed.
        let no_anchor_host = StubHost {
            anchor: None,
            cancel: AtomicBool::new(false),
        };
        let no_anchor_exec = stub_exec(&no_anchor_host, &policy);
        let mut cloned = valid.clone();
        assert!(verify_run_patch(step, &no_anchor_exec, &call, &mut cloned).is_err());

        // Reject arbitrary SHA-256 digest that does not match the verified executable.
        let mut unpinned = valid.clone();
        unpinned["harness_integrity_digest"] = json!(format!("sha256:{}", "2".repeat(64)));
        assert!(verify_run_patch(step, &exec, &call, &mut unpinned).is_err());

        // Even a valid signature cannot substitute the adapter binding for the executable digest.
        let mut signed_binding = valid.clone();
        signed_binding["harness_integrity_digest"] = json!(pin.adapter_digest);
        signed_binding[HARNESS_ATTESTATION_FIELD] = json!(
            sign_attestation(
                &HARNESS_SIGNING_KEY,
                &exec.run.run_id,
                frame.as_str(),
                RUN_PATCH,
                &args,
                &signed_binding,
                MetricDirection::LowerIsBetter,
            )
            .unwrap()
        );
        assert!(verify_run_patch(step, &exec, &call, &mut signed_binding).is_err());

        // Reject patched repo artifact digest reused as harness_integrity_digest.
        let mut forged = valid.clone();
        forged["harness_integrity_digest"] = json!(patch_digest);
        assert!(verify_run_patch(step, &exec, &call, &mut forged).is_err());

        // Reject non-SHA-256 harness digest.
        let mut sha1 = valid.clone();
        sha1["harness_integrity_digest"] = json!(format!("sha1:{}", "2".repeat(40)));
        assert!(verify_run_patch(step, &exec, &call, &mut sha1).is_err());

        // Reject worker fingerprint mismatch.
        let mut wrong_fp = valid.clone();
        wrong_fp["worker_fingerprint"] = json!("hw:apple-m4-darwin-arm64:rev1");
        assert!(verify_run_patch(step, &exec, &call, &mut wrong_fp).is_err());

        // Reject missing attestation metadata on the compiled step.
        let missing_meta = json!({ "operation": RUN_PATCH });
        let bad_step = Step {
            path: "trial",
            opcode: "call",
            operands: &missing_meta,
        };
        let mut cloned_valid = valid.clone();
        assert!(verify_run_patch(bad_step, &exec, &call, &mut cloned_valid).is_err());

        let wrong_pin = OperationPin {
            adapter_digest: harness_digest,
            ..pin.clone()
        };
        let wrong_binding = Call {
            pin: &wrong_pin,
            ..call
        };
        assert!(verify_run_patch(step, &exec, &wrong_binding, &mut valid).is_err());
    }

    fn record_completed_effect(
        store: &mut Store,
        exec: &Execution<'_>,
        frame: &str,
        op_id: &str,
        business_args: Value,
        result: Value,
    ) {
        store
            .record_run(
                &exec.run.run_id,
                &crate::storage::RunHeader {
                    pin_digest: exec.run.pin_digest.clone(),
                    bytes: b"{}".to_vec(),
                },
            )
            .unwrap();
        let pin = &exec.pin.operations[op_id];
        let frame_key = FrameKey::new(frame).unwrap();
        let key = operation_key(exec, &frame_key, op_id, pin).unwrap();
        let effect = EffectRequest {
            idempotency_key: key.effect_id.clone(),
            key,
            run_id: exec.run.run_id.clone(),
            frame: frame_key,
            consumer: crate::storage::ConsumerBinding {
                op_id: op_id.into(),
                args_jcs: canonical(&json!({ "business_args": business_args })).unwrap(),
            },
        };
        let budget = crate::storage::AttemptBudget {
            attempt: pin.ceiling,
            run: exec.run_ceiling,
        };
        let _ = store.reserve_operation(&effect, budget).unwrap();
        assert!(store.claim_operation_launch(&effect.key, None).unwrap());
        store
            .complete_operation(&effect, canonical(&result).unwrap(), None)
            .unwrap();
    }

    #[test]
    fn multi_epoch_revise_baseline_resolves_winning_trial_and_evaluate_delta_digest() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let harness = pin.adapter_digest.clone();
        let fp = "hw:epyc-9354-linux-x86_64:rev4";

        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";
        let epoch0_patch_sha = "sha1:1111111111111111111111111111111111111111";
        let epoch1_patch_sha = "sha1:2222222222222222222222222222222222222222";
        let baseline_report = format!("sha256:{}", "b".repeat(64));
        let epoch0_report = format!("sha256:{}", "1".repeat(64));
        let epoch1_report = format!("sha256:{}", "2".repeat(64));

        // Top-level baseline run_suite.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:baseline",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "p99_dispatch_us" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "p99_dispatch_us",
                "resolved_commit": base_sha,
                "score": 840,
                "report_digest": baseline_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );

        // Epoch 0 trial improves from 840 -> 690.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": epoch0_patch_sha,
                "score": 690,
                "report_digest": epoch0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        // Epoch 0 evaluate_delta approves improvement and emits its own report_digest.
        let eval0_pin = &policy.operations[EVALUATE_DELTA];
        let eval0_frame = FrameKey::new("fk1:search@0/eval").unwrap();
        let eval0_args = json!({
            "baseline_report": baseline_report,
            "candidate_report": epoch0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 690,
            "best_score": 840,
        });
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let eval0_call = Call {
            frame: &eval0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval0_args,
            provider: None,
            pin: eval0_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let state_epoch0 = State {
            epochs: vec![("search".into(), 0)],
            ..State::default()
        };
        let eval0 = dispatch(&[], &state_epoch0, &store, &exec, &eval0_call).expect("epoch 0 eval");
        assert_eq!(eval0["is_improvement"], true);
        let eval0_report = eval0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": baseline_report },
                "candidate_report": { "$digest": epoch0_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 690,
                "best_score": 840,
            }),
            eval0,
        );

        // Epoch 1 trial stacks on epoch0_patch_sha and improves 690 -> 580.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@1/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": epoch0_patch_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": epoch1_patch_sha,
                "score": 580,
                "report_digest": epoch1_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let state_epoch1 = State {
            epochs: vec![("search".into(), 1)],
            ..State::default()
        };
        let eval1_frame = FrameKey::new("fk1:search@1/eval").unwrap();

        // Case A: Epoch 1 passes epoch 0's retained `evaluate_delta` report_digest (autoresearch.afl pattern).
        let eval1_via_delta_args = json!({
            "_root_suite_frame": "fk1:baseline",
            "baseline_report": eval0_report,
            "candidate_report": epoch1_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 580,
            "best_score": 690,
        });
        let eval1_via_delta_call = Call {
            frame: &eval1_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval1_via_delta_args,
            provider: None,
            pin: eval0_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval1_via_delta = dispatch(&[], &state_epoch1, &store, &exec, &eval1_via_delta_call)
            .expect("epoch 1 eval via retained evaluate_delta digest");
        assert_eq!(eval1_via_delta["is_improvement"], true);
        assert_eq!(eval1_via_delta["measured_score"], 580);

        // Case B: Epoch 1 passes epoch 0's `run_patch` report_digest directly.
        let eval1_via_patch_args = json!({
            "baseline_report": epoch0_report,
            "candidate_report": epoch1_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 580,
            "best_score": 690,
        });
        let eval1_via_patch_call = Call {
            frame: &eval1_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval1_via_patch_args,
            provider: None,
            pin: eval0_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval1_via_patch = dispatch(&[], &state_epoch1, &store, &exec, &eval1_via_patch_call)
            .expect("epoch 1 eval via epoch 0 run_patch digest");
        assert_eq!(eval1_via_patch["is_improvement"], true);
        assert_eq!(eval1_via_patch["measured_score"], 580);

        // The legacy trial has no explicit root. A same-epoch duplicate
        // leaves its winning evaluation ambiguous even if only the original base fits.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/duplicate",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": epoch1_patch_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": "sha1:3333333333333333333333333333333333333333",
                "score": 690,
                "report_digest": epoch0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );
        for call in [eval1_via_delta_call, eval1_via_patch_call] {
            assert!(matches!(
                dispatch(&[], &state_epoch1, &store, &exec, &call),
                Err(Error::Invalid("ambiguous attested benchmark trial"))
            ));
        }
    }

    #[test]
    fn evaluate_delta_rejects_mismatched_repo_metric_lineage_and_harness() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-mismatch.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let harness = pin.adapter_digest.clone();
        let fp = "hw:epyc-9354-linux-x86_64:rev4";
        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";
        let other_sha = "sha1:9999999999999999999999999999999999999999";
        let baseline_report = format!("sha256:{}", "b".repeat(64));

        record_completed_effect(
            &mut store,
            &exec,
            "fk1:baseline",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "p99_dispatch_us" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "p99_dispatch_us",
                "resolved_commit": base_sha,
                "score": 840,
                "report_digest": baseline_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );

        let wrong_repo_report = format!("sha256:{}", "1".repeat(64));
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:trial_wrong_repo",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/other-repo",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": "sha1:1111111111111111111111111111111111111111",
                "score": 690,
                "report_digest": wrong_repo_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let wrong_metric_report = format!("sha256:{}", "2".repeat(64));
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:trial_wrong_metric",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "throughput_qps" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": "sha1:2222222222222222222222222222222222222222",
                "score": 690,
                "report_digest": wrong_metric_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let wrong_lineage_report = format!("sha256:{}", "3".repeat(64));
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:trial_wrong_lineage",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": other_sha,
                "base_ref": other_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": "sha1:3333333333333333333333333333333333333333",
                "score": 690,
                "report_digest": wrong_lineage_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let eval_pin = &policy.operations[EVALUATE_DELTA];
        let eval_frame = FrameKey::new("fk1:eval").unwrap();
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let state = State::default();

        for bad_candidate in [
            &wrong_repo_report,
            &wrong_metric_report,
            &wrong_lineage_report,
        ] {
            let args = json!({
                "baseline_report": baseline_report,
                "candidate_report": bad_candidate,
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "candidate_score": 690,
                "best_score": 840,
            });
            let call = Call {
                frame: &eval_frame,
                operation: EVALUATE_DELTA,
                arguments: &args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            };
            assert!(
                dispatch(&[], &state, &store, &exec, &call).is_err(),
                "expected mismatch rejection for candidate {bad_candidate}"
            );
        }

        // Also reject mismatched harness_integrity_digest between baseline and candidate,
        // and reject a non-improving evaluate_delta used as a baseline.
        let non_improving_delta_report = format!("sha256:{}", "5".repeat(64));
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:eval_non_improving",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": baseline_report },
                "candidate_report": { "$digest": wrong_repo_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 900,
                "best_score": 840,
            }),
            json!({
                "is_improvement": false,
                "measured_score": 900,
                "report_digest": non_improving_delta_report,
            }),
        );
        let good_candidate_report = format!("sha256:{}", "6".repeat(64));
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:trial_good",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": "sha1:4444444444444444444444444444444444444444",
                "score": 690,
                "report_digest": good_candidate_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let non_improving_args = json!({
            "baseline_report": non_improving_delta_report,
            "candidate_report": good_candidate_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 690,
            "best_score": 900,
        });
        let non_improving_call = Call {
            frame: &eval_frame,
            operation: EVALUATE_DELTA,
            arguments: &non_improving_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(dispatch(&[], &state, &store, &exec, &non_improving_call).is_err());

        // Mismatched harness_integrity_digest between baseline and candidate fails closed.
        let other_harness = format!("sha256:{}", "c".repeat(64));
        let mut mismatched_policy = policy.clone();
        mismatched_policy
            .operations
            .get_mut(RUN_SUITE)
            .unwrap()
            .adapter_digest = other_harness.clone();
        let mismatched_exec = stub_exec(&host, &mismatched_policy);
        let dir2 = tempfile::tempdir().unwrap();
        let mut store2 = Store::create(dir2.path().join("bench-harness.store")).unwrap();
        record_completed_effect(
            &mut store2,
            &mismatched_exec,
            "fk1:baseline",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "p99_dispatch_us" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "p99_dispatch_us",
                "resolved_commit": base_sha,
                "score": 840,
                "report_digest": baseline_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": other_harness,
            }),
        );
        record_completed_effect(
            &mut store2,
            &mismatched_exec,
            "fk1:trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": "sha1:4444444444444444444444444444444444444444",
                "score": 690,
                "report_digest": good_candidate_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let harness_mismatch_args = json!({
            "baseline_report": baseline_report,
            "candidate_report": good_candidate_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 690,
            "best_score": 840,
        });
        let harness_mismatch_call = Call {
            frame: &eval_frame,
            operation: EVALUATE_DELTA,
            arguments: &harness_mismatch_args,
            provider: None,
            pin: &mismatched_policy.operations[EVALUATE_DELTA],
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(
                &[],
                &state,
                &store2,
                &mismatched_exec,
                &harness_mismatch_call
            )
            .is_err()
        );
    }

    #[test]
    fn evaluate_delta_computes_deterministic_verdict_and_rejects_mismatches() {
        let baseline = format!("sha256:{}", "a".repeat(64));
        let candidate = format!("sha256:{}", "b".repeat(64));
        let harness = format!("sha256:{}", "c".repeat(64));
        let fp = "hw:epyc-9354-linux-x86_64:rev4";

        let improved = evaluate_delta_values(
            &baseline,
            &candidate,
            None,
            fp,
            fp,
            &harness,
            MetricDirection::LowerIsBetter,
            690,
            840,
        )
        .expect("valid improvement");
        assert_eq!(improved["is_improvement"], true);
        assert_eq!(improved["measured_score"], 690);
        assert!(
            improved["report_digest"]
                .as_str()
                .is_some_and(afl_ir::value::is_sha256_digest)
        );
        assert_eq!(
            improved,
            evaluate_delta_values(
                &baseline,
                &candidate,
                None,
                fp,
                fp,
                &harness,
                MetricDirection::LowerIsBetter,
                690,
                840
            )
            .unwrap()
        );

        let regressed = evaluate_delta_values(
            &baseline,
            &candidate,
            None,
            fp,
            fp,
            &harness,
            MetricDirection::LowerIsBetter,
            900,
            840,
        )
        .expect("valid non-improvement");
        assert_eq!(regressed["is_improvement"], false);
        assert_eq!(regressed["measured_score"], 900);

        // Reject mismatched worker fingerprint or invalid harness_integrity_digest.
        assert!(
            evaluate_delta_values(
                &baseline,
                &candidate,
                None,
                fp,
                "hw:other",
                &harness,
                MetricDirection::LowerIsBetter,
                690,
                840
            )
            .is_err()
        );
        assert!(
            evaluate_delta_values(
                &baseline,
                &candidate,
                None,
                fp,
                fp,
                &format!("sha1:{}", "c".repeat(40)),
                MetricDirection::LowerIsBetter,
                690,
                840
            )
            .is_err()
        );
    }

    #[test]
    fn triage_untrusted_jcs_promotion_rejects_unendorsed_and_tampered_fields() {
        let operands = json!({
            "operation": TRIAGE_UNTRUSTED,
            "promoted_fields": {
                "verified_host": "host_owner",
                "sponsor_fee_cents": "sponsor_fee_cents",
            },
            "args": {
                "host_owner": {"ty": {"kind": "scalar", "value": "Principal"}},
                "sponsor_fee_cents": {"ty": {"kind": "scalar", "value": "Int"}},
                "topic": {"ty": {"kind": "scalar", "value": "Text"}},
            },
            "result_type": {
                "kind": "record",
                "value": {
                    "verified_host": {"kind": "scalar", "value": "Principal"},
                    "sponsor_fee_cents": {"kind": "scalar", "value": "Int"},
                    "topic": {"kind": "scalar", "value": "Text"},
                }
            }
        });
        let step = Step {
            path: "sanitized",
            opcode: "call",
            operands: &operands,
        };
        let frame = FrameKey::new("fk1:sanitized").unwrap();
        let pin = test_pin();
        let cancel = AtomicBool::new(false);
        let args = json!({
            "host_owner": "principal:alice@podcast.example",
            "sponsor_fee_cents": 25_000,
            "topic": "Untrusted raw topic",
        });
        let call = Call {
            frame: &frame,
            operation: TRIAGE_UNTRUSTED,
            arguments: &args,
            provider: None,
            pin: &pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &operands["result_type"],
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let valid = json!({
            "verified_host": "principal:alice@podcast.example",
            "sponsor_fee_cents": 25_000,
            "topic": "Sanitized text summary",
        });
        assert!(verify_triage_output(step, &call, &valid, true).is_ok());
        assert!(verify_triage_output(step, &call, &valid, false).is_err());

        let mut tampered_host = valid.clone();
        tampered_host["verified_host"] = json!("principal:mallory@evil.example");
        assert!(verify_triage_output(step, &call, &tampered_host, true).is_err());

        let mut tampered_fee = valid.clone();
        tampered_fee["sponsor_fee_cents"] = json!(99_999);
        assert!(verify_triage_output(step, &call, &tampered_fee, true).is_err());
    }

    #[test]
    fn evaluate_delta_rejects_unevaluated_and_losing_run_patch_as_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-losing-baseline.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let harness = pin.adapter_digest.clone();
        let fp = "hw:epyc-9354-linux-x86_64:rev4";

        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";
        let losing_patch_sha = "sha1:1111111111111111111111111111111111111111";
        let later_patch_sha = "sha1:2222222222222222222222222222222222222222";
        let unevaluated_patch_sha = "sha1:3333333333333333333333333333333333333333";
        let baseline_report = format!("sha256:{}", "b".repeat(64));
        let losing_report = format!("sha256:{}", "1".repeat(64));
        let later_report = format!("sha256:{}", "2".repeat(64));
        let unevaluated_report = format!("sha256:{}", "3".repeat(64));

        // Baseline run_suite scores 100.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:baseline",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "p99_dispatch_us" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "p99_dispatch_us",
                "resolved_commit": base_sha,
                "score": 100,
                "report_digest": baseline_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );

        // Losing patch regresses from 100 -> 120.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": losing_patch_sha,
                "score": 120,
                "report_digest": losing_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        // Later patch scores 110 (still worse than true baseline 100, but better than 120).
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@1/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": later_patch_sha,
                "score": 110,
                "report_digest": later_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let eval_pin = &policy.operations[EVALUATE_DELTA];
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let state = State::default();

        // Attempt 1: Pass the unevaluated losing run_patch (120) directly as baseline for later patch (110).
        let eval_frame = FrameKey::new("fk1:search@1/eval").unwrap();
        let bad_args = json!({
            "baseline_report": losing_report,
            "candidate_report": later_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 110,
            "best_score": 120,
        });
        let bad_call = Call {
            frame: &eval_frame,
            operation: EVALUATE_DELTA,
            arguments: &bad_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(&[], &state, &store, &exec, &bad_call).is_err(),
            "unevaluated run_patch must not be accepted as baseline"
        );

        // Record the losing evaluate_delta (100 -> 120, is_improvement == false).
        let eval0_frame = FrameKey::new("fk1:search@0/eval").unwrap();
        let eval0_args = json!({
            "baseline_report": baseline_report,
            "candidate_report": losing_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 120,
            "best_score": 100,
        });
        let eval0_call = Call {
            frame: &eval0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval0_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval0 = dispatch(&[], &state, &store, &exec, &eval0_call).unwrap();
        assert_eq!(eval0["is_improvement"], false);
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": baseline_report },
                "candidate_report": { "$digest": losing_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 120,
                "best_score": 100,
            }),
            eval0,
        );

        // Attempt 2: Even after evaluate_delta recorded is_improvement == false, passing
        // the losing run_patch (120) as baseline for later patch (110) must still be rejected.
        assert!(
            dispatch(&[], &state, &store, &exec, &bad_call).is_err(),
            "losing run_patch must not be accepted as baseline"
        );

        // Attempt 3: Even an improving-score run_patch (90) that was never accepted by
        // evaluate_delta must be rejected as baseline.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@2/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": unevaluated_patch_sha,
                "score": 90,
                "report_digest": unevaluated_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let uneval_args = json!({
            "baseline_report": unevaluated_report,
            "candidate_report": later_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 110,
            "best_score": 90,
        });
        let uneval_call = Call {
            frame: &eval_frame,
            operation: EVALUATE_DELTA,
            arguments: &uneval_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(&[], &state, &store, &exec, &uneval_call).is_err(),
            "unevaluated run_patch with better score must not be accepted as baseline"
        );
    }

    #[test]
    fn evaluate_delta_rejects_superseded_suite_and_earlier_winning_baselines() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-superseded.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let harness = pin.adapter_digest.clone();
        let fp = "hw:epyc-9354-linux-x86_64:rev4";

        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";
        let trial0_sha = "sha1:1111111111111111111111111111111111111111";
        let trial1_sha = "sha1:2222222222222222222222222222222222222222";
        let trial2_sha = "sha1:3333333333333333333333333333333333333333";
        let trial3_sha = "sha1:4444444444444444444444444444444444444444";

        let suite_report = format!("sha256:{}", "b".repeat(64));
        let trial0_report = format!("sha256:{}", "1".repeat(64));
        let trial1_report = format!("sha256:{}", "2".repeat(64));
        let trial2_report = format!("sha256:{}", "3".repeat(64));
        let trial3_report = format!("sha256:{}", "4".repeat(64));

        // Root suite scores 100.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:baseline",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "p99_dispatch_us" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "p99_dispatch_us",
                "resolved_commit": base_sha,
                "score": 100,
                "report_digest": suite_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );

        // Winning trial 0 improves 100 -> 70.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": trial0_sha,
                "score": 70,
                "report_digest": trial0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let eval_pin = &policy.operations[EVALUATE_DELTA];
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let state = State::default();

        let eval0_frame = FrameKey::new("fk1:search@0/eval").unwrap();
        let eval0_args = json!({
            "baseline_report": suite_report,
            "candidate_report": trial0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 70,
            "best_score": 100,
        });
        let eval0_call = Call {
            frame: &eval0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval0_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval0 = dispatch(&[], &state, &store, &exec, &eval0_call).expect("eval0 wins");
        assert_eq!(eval0["is_improvement"], true);
        let eval0_report = eval0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": suite_report },
                "candidate_report": { "$digest": trial0_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 70,
                "best_score": 100,
            }),
            eval0,
        );

        // Regressing trial 1 scores 80 (worse than current winner 70, better than original suite 100).
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@1/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": trial1_sha,
                "score": 80,
                "report_digest": trial1_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        // Attempting to evaluate trial 1 (80) against superseded original suite (100) MUST be rejected.
        let eval1_frame = FrameKey::new("fk1:search@1/eval").unwrap();
        let stale_suite_args = json!({
            "baseline_report": suite_report,
            "candidate_report": trial1_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 80,
            "best_score": 100,
        });
        let stale_suite_call = Call {
            frame: &eval1_frame,
            operation: EVALUATE_DELTA,
            arguments: &stale_suite_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(&[], &state, &store, &exec, &stale_suite_call).is_err(),
            "superseded original run_suite baseline must be rejected"
        );

        // Second winning trial 2 improves 70 -> 50 against current winner eval0.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@2/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": trial0_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": trial2_sha,
                "score": 50,
                "report_digest": trial2_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval2_frame = FrameKey::new("fk1:search@2/eval").unwrap();
        let eval2_args = json!({
            "baseline_report": eval0_report,
            "candidate_report": trial2_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 50,
            "best_score": 70,
        });
        let eval2_call = Call {
            frame: &eval2_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval2_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval2 = dispatch(&[], &state, &store, &exec, &eval2_call).expect("eval2 wins");
        assert_eq!(eval2["is_improvement"], true);
        let eval2_report = eval2["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@2/eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": eval0_report },
                "candidate_report": { "$digest": trial2_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 50,
                "best_score": 70,
            }),
            eval2,
        );

        // Regressing trial 3 scores 60 (worse than current winner 50, better than earlier winner 70).
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@3/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": trial2_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": trial3_sha,
                "score": 60,
                "report_digest": trial3_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let eval3_frame = FrameKey::new("fk1:search@3/eval").unwrap();
        for (label, stale_baseline, stale_score) in [
            ("original suite", suite_report.as_str(), 100),
            ("earlier winning evaluate_delta", eval0_report.as_str(), 70),
            ("earlier winning run_patch", trial0_report.as_str(), 70),
        ] {
            let args = json!({
                "baseline_report": stale_baseline,
                "candidate_report": trial3_report,
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "candidate_score": 60,
                "best_score": stale_score,
            });
            let call = Call {
                frame: &eval3_frame,
                operation: EVALUATE_DELTA,
                arguments: &args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            };
            assert!(
                dispatch(&[], &state, &store, &exec, &call).is_err(),
                "superseded {label} must be rejected"
            );
        }

        // Evaluating trial 3 (60) against the current winning baseline eval2 (50) succeeds as non-improvement.
        let current_args = json!({
            "baseline_report": eval2_report,
            "candidate_report": trial3_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 60,
            "best_score": 50,
        });
        let current_call = Call {
            frame: &eval3_frame,
            operation: EVALUATE_DELTA,
            arguments: &current_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval3 = dispatch(&[], &state, &store, &exec, &current_call)
            .expect("evaluation against current winner succeeds");
        assert_eq!(eval3["is_improvement"], false);
        assert_eq!(eval3["measured_score"], 60);
    }

    #[test]
    fn evaluate_delta_rejects_trial_resetting_origin_base_sha_to_winning_patch() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-origin-base.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let harness = pin.adapter_digest.clone();
        let fp = "hw:epyc-9354-linux-x86_64:rev4";

        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";
        let epoch0_patch_sha = "sha1:1111111111111111111111111111111111111111";
        let epoch1_patch_sha = "sha1:2222222222222222222222222222222222222222";
        let suite_report = format!("sha256:{}", "b".repeat(64));
        let epoch0_report = format!("sha256:{}", "1".repeat(64));
        let epoch1_report = format!("sha256:{}", "2".repeat(64));

        // Root suite at base_sha scores 100.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:baseline",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "p99_dispatch_us" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "p99_dispatch_us",
                "resolved_commit": base_sha,
                "score": 100,
                "report_digest": suite_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );

        // Epoch 0 winning trial anchored at origin_base_sha = base_sha scores 70.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": epoch0_patch_sha,
                "score": 70,
                "report_digest": epoch0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let eval_pin = &policy.operations[EVALUATE_DELTA];
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let state = State::default();

        let eval0_frame = FrameKey::new("fk1:search@0/eval").unwrap();
        let eval0_args = json!({
            "baseline_report": suite_report,
            "candidate_report": epoch0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 70,
            "best_score": 100,
        });
        let eval0_call = Call {
            frame: &eval0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval0_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval0 = dispatch(&[], &state, &store, &exec, &eval0_call).expect("eval0 wins");
        assert_eq!(eval0["is_improvement"], true);
        let eval0_report = eval0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": suite_report },
                "candidate_report": { "$digest": epoch0_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 70,
                "best_score": 100,
            }),
            eval0,
        );

        // Epoch 1 trial illicitly resets origin_base_sha to epoch0_patch_sha instead of base_sha.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@1/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": epoch0_patch_sha,
                "base_ref": epoch0_patch_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": epoch1_patch_sha,
                "score": 50,
                "report_digest": epoch1_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let eval1_frame = FrameKey::new("fk1:search@1/eval").unwrap();
        for baseline in [eval0_report.as_str(), epoch0_report.as_str()] {
            let args = json!({
                "baseline_report": baseline,
                "candidate_report": epoch1_report,
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "candidate_score": 50,
                "best_score": 70,
            });
            let call = Call {
                frame: &eval1_frame,
                operation: EVALUATE_DELTA,
                arguments: &args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            };
            assert!(
                dispatch(&[], &state, &store, &exec, &call).is_err(),
                "trial resetting origin_base_sha to winning patch must be rejected"
            );
        }
    }

    #[test]
    fn evaluate_delta_rejects_trial_using_superseded_root_base_ref_against_winning_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-superseded-base-ref.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let harness = pin.adapter_digest.clone();
        let fp = "hw:epyc-9354-linux-x86_64:rev4";

        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";
        let winner_patch_sha = "sha1:1111111111111111111111111111111111111111";
        let stale_base_patch_sha = "sha1:2222222222222222222222222222222222222222";
        let valid_next_patch_sha = "sha1:3333333333333333333333333333333333333333";
        let suite_report = format!("sha256:{}", "b".repeat(64));
        let winner_report = format!("sha256:{}", "1".repeat(64));
        let stale_base_report = format!("sha256:{}", "2".repeat(64));
        let valid_next_report = format!("sha256:{}", "3".repeat(64));

        // Root suite at base_sha scores 100.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:baseline",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "p99_dispatch_us" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "p99_dispatch_us",
                "resolved_commit": base_sha,
                "score": 100,
                "report_digest": suite_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );

        // Winning trial 0 improves 100 -> 70 from base_sha, producing winner_patch_sha.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": winner_patch_sha,
                "score": 70,
                "report_digest": winner_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let eval_pin = &policy.operations[EVALUATE_DELTA];
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let state = State::default();

        let eval0_frame = FrameKey::new("fk1:search@0/eval").unwrap();
        let eval0_args = json!({
            "baseline_report": suite_report,
            "candidate_report": winner_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 70,
            "best_score": 100,
        });
        let eval0_call = Call {
            frame: &eval0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval0_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval0 = dispatch(&[], &state, &store, &exec, &eval0_call).expect("eval0 wins");
        assert_eq!(eval0["is_improvement"], true);
        let eval0_report = eval0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@0/eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": suite_report },
                "candidate_report": { "$digest": winner_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 70,
                "best_score": 100,
            }),
            eval0,
        );

        // Trial 1 scores 60, but uses the superseded root base_sha instead of winner_patch_sha.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@1/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": stale_base_patch_sha,
                "score": 60,
                "report_digest": stale_base_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );

        let eval1_frame = FrameKey::new("fk1:search@1/eval").unwrap();
        for baseline in [eval0_report.as_str(), winner_report.as_str()] {
            let args = json!({
                "baseline_report": baseline,
                "candidate_report": stale_base_report,
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "candidate_score": 60,
                "best_score": 70,
            });
            let call = Call {
                frame: &eval1_frame,
                operation: EVALUATE_DELTA,
                arguments: &args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            };
            assert!(
                dispatch(&[], &state, &store, &exec, &call).is_err(),
                "trial using superseded root base_ref against winning baseline must be rejected"
            );
        }

        // Control: a trial built on winner_patch_sha with score 60 is accepted against eval0_report.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search@2/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": winner_patch_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": valid_next_patch_sha,
                "score": 60,
                "report_digest": valid_next_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval2_frame = FrameKey::new("fk1:search@2/eval").unwrap();
        let eval2_args = json!({
            "baseline_report": eval0_report,
            "candidate_report": valid_next_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 60,
            "best_score": 70,
        });
        let eval2_call = Call {
            frame: &eval2_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval2_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval2 = dispatch(&[], &state, &store, &exec, &eval2_call)
            .expect("trial based on winner_patch_sha succeeds");
        assert_eq!(eval2["is_improvement"], true);
        assert_eq!(eval2["measured_score"], 60);
    }

    #[test]
    fn evaluate_delta_isolates_winning_baselines_between_independent_searches() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-independent-searches.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let harness = pin.adapter_digest.clone();
        let fp = "hw:epyc-9354-linux-x86_64:rev4";
        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";

        let suite_a_report = format!("sha256:{}", "a".repeat(64));
        let suite_b_report = format!("sha256:{}", "b".repeat(64));
        let search_a0_sha = "sha1:1111111111111111111111111111111111111111";
        let search_a0_report = format!("sha256:{}", "1".repeat(64));
        let search_a1_reg_sha = "sha1:2222222222222222222222222222222222222222";
        let search_a1_reg_report = format!("sha256:{}", "2".repeat(64));
        let search_a1_ok_sha = "sha1:3333333333333333333333333333333333333333";
        let search_a1_ok_report = format!("sha256:{}", "3".repeat(64));
        let search_b0_sha = "sha1:4444444444444444444444444444444444444444";
        let search_b0_report = format!("sha256:{}", "4".repeat(64));
        let flat1_sha = "sha1:5555555555555555555555555555555555555555";
        let flat1_report = format!("sha256:{}", "5".repeat(64));
        let flat1_reg_sha = "sha1:6666666666666666666666666666666666666666";
        let flat1_reg_report = format!("sha256:{}", "6".repeat(64));
        let flat2_sha = "sha1:7777777777777777777777777777777777777777";
        let flat2_report = format!("sha256:{}", "7".repeat(64));

        // Two root run_suite calls with identical (repo, metric, fp, harness, resolved_commit).
        for (frame, report) in [
            ("fk1:baseline_a", &suite_a_report),
            ("fk1:baseline_b", &suite_b_report),
        ] {
            record_completed_effect(
                &mut store,
                &exec,
                frame,
                RUN_SUITE,
                json!({
                    "repo_ref": "acme/af-engine",
                    "branch": "main",
                    "metric": { "$ident": "p99_dispatch_us" },
                }),
                json!({
                    "verified_repo": "acme/af-engine",
                    "verified_metric": "p99_dispatch_us",
                    "resolved_commit": base_sha,
                    "score": 100,
                    "report_digest": report,
                    "worker_fingerprint": fp,
                    "harness_integrity_digest": harness,
                }),
            );
        }

        let eval_pin = &policy.operations[EVALUATE_DELTA];
        let cancel = AtomicBool::new(false);
        let result_type = json!({});
        let state = State::default();

        // Part 1: Two independent revise loops sharing identical benchmark configuration.
        // Search A iter 0 improves 100 -> 70.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search_a@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": search_a0_sha,
                "score": 70,
                "report_digest": search_a0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a0_frame = FrameKey::new("fk1:search_a@0/eval").unwrap();
        let eval_a0_args = json!({
            "baseline_report": suite_a_report,
            "candidate_report": search_a0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 70,
            "best_score": 100,
        });
        let eval_a0_call = Call {
            frame: &eval_a0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_a0_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval_a0 = dispatch(&[], &state, &store, &exec, &eval_a0_call).expect("search_a@0 wins");
        assert_eq!(eval_a0["is_improvement"], true);
        let eval_a0_report = eval_a0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search_a@0/eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": suite_a_report },
                "candidate_report": { "$digest": search_a0_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 70,
                "best_score": 100,
            }),
            eval_a0,
        );

        // Search B iter 0 starts independently against the root suite (100 -> 80) and must succeed.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search_b@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": search_b0_sha,
                "score": 80,
                "report_digest": search_b0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_b0_frame = FrameKey::new("fk1:search_b@0/eval").unwrap();
        let eval_b0_args = json!({
            "baseline_report": suite_a_report,
            "candidate_report": search_b0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 80,
            "best_score": 100,
        });
        let eval_b0_call = Call {
            frame: &eval_b0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_b0_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval_b0 = dispatch(&[], &state, &store, &exec, &eval_b0_call)
            .expect("independent search_b@0 must not inherit search_a winner");
        assert_eq!(eval_b0["is_improvement"], true);
        assert_eq!(eval_b0["measured_score"], 80);

        // Regression inside Search A (iter 1 reusing superseded root suite_a_report) is still rejected.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search_a@1/trial_reg",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": search_a1_reg_sha,
                "score": 75,
                "report_digest": search_a1_reg_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a1_frame = FrameKey::new("fk1:search_a@1/eval").unwrap();
        let eval_a1_reg_args = json!({
            "baseline_report": suite_a_report,
            "candidate_report": search_a1_reg_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 75,
            "best_score": 100,
        });
        let eval_a1_reg_call = Call {
            frame: &eval_a1_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_a1_reg_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(&[], &state, &store, &exec, &eval_a1_reg_call).is_err(),
            "regression to superseded baseline inside search_a must still be rejected"
        );

        // Advancing Search A iter 1 against Search A's own winner (70 -> 60) succeeds.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:search_a@1/trial_ok",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": search_a0_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": search_a1_ok_sha,
                "score": 60,
                "report_digest": search_a1_ok_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a1_ok_args = json!({
            "baseline_report": eval_a0_report,
            "candidate_report": search_a1_ok_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 60,
            "best_score": 70,
        });
        let eval_a1_ok_call = Call {
            frame: &eval_a1_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_a1_ok_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval_a1_ok =
            dispatch(&[], &state, &store, &exec, &eval_a1_ok_call).expect("search_a@1 advances");
        assert_eq!(eval_a1_ok["is_improvement"], true);
        assert_eq!(eval_a1_ok["measured_score"], 60);

        // Part 2: Two independent non-loop searches rooted at separate run_suite frames.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:flat1_trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": flat1_sha,
                "score": 75,
                "report_digest": flat1_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let flat1_eval_frame = FrameKey::new("fk1:flat1_eval").unwrap();
        let flat1_eval_args = json!({
            "baseline_report": suite_a_report,
            "candidate_report": flat1_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 75,
            "best_score": 100,
        });
        let flat1_eval_call = Call {
            frame: &flat1_eval_frame,
            operation: EVALUATE_DELTA,
            arguments: &flat1_eval_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let flat1_eval =
            dispatch(&[], &state, &store, &exec, &flat1_eval_call).expect("flat1_eval wins");
        assert_eq!(flat1_eval["is_improvement"], true);
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:flat1_eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": suite_a_report },
                "candidate_report": { "$digest": flat1_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 75,
                "best_score": 100,
            }),
            flat1_eval,
        );

        // Non-loop search 2 rooted at fk1:baseline_b succeeds independently.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:flat2_trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": flat2_sha,
                "score": 85,
                "report_digest": flat2_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let flat2_eval_frame = FrameKey::new("fk1:flat2_eval").unwrap();
        let flat2_eval_args = json!({
            "baseline_report": suite_b_report,
            "candidate_report": flat2_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 85,
            "best_score": 100,
        });
        let flat2_eval_call = Call {
            frame: &flat2_eval_frame,
            operation: EVALUATE_DELTA,
            arguments: &flat2_eval_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let flat2_eval = dispatch(&[], &state, &store, &exec, &flat2_eval_call)
            .expect("independent non-loop search rooted at baseline_b must succeed");
        assert_eq!(flat2_eval["is_improvement"], true);
        assert_eq!(flat2_eval["measured_score"], 85);

        // Non-loop regression against superseded suite_a_report is still rejected.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:flat1_trial_reg",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": flat1_reg_sha,
                "score": 80,
                "report_digest": flat1_reg_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let flat1_reg_frame = FrameKey::new("fk1:flat1_eval_reg").unwrap();
        let flat1_reg_args = json!({
            "baseline_report": suite_a_report,
            "candidate_report": flat1_reg_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 80,
            "best_score": 100,
        });
        let flat1_reg_call = Call {
            frame: &flat1_reg_frame,
            operation: EVALUATE_DELTA,
            arguments: &flat1_reg_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(&[], &state, &store, &exec, &flat1_reg_call).is_err(),
            "non-loop regression to superseded suite_a_report must be rejected"
        );
    }

    #[test]
    fn evaluate_delta_respects_metric_direction_for_throughput_and_rejects_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-direction.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let eval_pin = policy.operations.get(EVALUATE_DELTA).unwrap();
        let state = State::default();
        let cancel = AtomicBool::new(false);
        let result_type = json!({});

        let fp = "hw:epyc-9354-linux-x86_64:rev4";
        let harness = pin.adapter_digest.as_str();
        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";

        let suite_report = format!("sha256:{}", "1".repeat(64));
        let reg_report = format!("sha256:{}", "2".repeat(64));
        let imp_report = format!("sha256:{}", "3".repeat(64));
        let imp2_report = format!("sha256:{}", "4".repeat(64));
        let reg_sha = "sha1:1111111111111111111111111111111111111111";
        let imp_sha = "sha1:2222222222222222222222222222222222222222";
        let imp2_sha = "sha1:3333333333333333333333333333333333333333";

        // Baseline throughput_rps = 100
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:baseline_tp",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "throughput_rps" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "throughput_rps",
                "resolved_commit": base_sha,
                "score": 100,
                "report_digest": suite_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );

        // Regression: throughput_rps 100 -> 80 must be is_improvement == false.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:tp@0/trial_reg",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "throughput_rps" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": reg_sha,
                "score": 80,
                "report_digest": reg_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let reg_frame = FrameKey::new("fk1:tp@0/eval_reg").unwrap();
        let reg_args = json!({
            "baseline_report": suite_report,
            "candidate_report": reg_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 80,
            "best_score": 100,
        });
        let reg_call = Call {
            frame: &reg_frame,
            operation: EVALUATE_DELTA,
            arguments: &reg_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let reg_out = dispatch(&[], &state, &store, &exec, &reg_call).unwrap();
        assert_eq!(
            reg_out["is_improvement"], false,
            "throughput_rps 100 -> 80 must be a regression"
        );
        assert_eq!(reg_out["measured_score"], 80);

        // Improvement: throughput_rps 100 -> 120 must be is_improvement == true.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:tp@0/trial_imp",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "throughput_rps" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": imp_sha,
                "score": 120,
                "report_digest": imp_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let imp_frame = FrameKey::new("fk1:tp@0/eval_imp").unwrap();
        let imp_args = json!({
            "baseline_report": suite_report,
            "candidate_report": imp_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 120,
            "best_score": 100,
        });
        let imp_call = Call {
            frame: &imp_frame,
            operation: EVALUATE_DELTA,
            arguments: &imp_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let imp_out = dispatch(&[], &state, &store, &exec, &imp_call).unwrap();
        assert_eq!(
            imp_out["is_improvement"], true,
            "throughput_rps 100 -> 120 must be an improvement"
        );
        assert_eq!(imp_out["measured_score"], 120);
        let imp_delta_report = imp_out["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:tp@0/eval_imp",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": suite_report },
                "candidate_report": { "$digest": imp_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 120,
                "best_score": 100,
            }),
            imp_out,
        );

        // Next iteration advances 120 -> 150.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:tp@1/trial_imp2",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": imp_sha,
                "metric": { "$ident": "throughput_rps" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": imp2_sha,
                "score": 150,
                "report_digest": imp2_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let imp2_frame = FrameKey::new("fk1:tp@1/eval_imp2").unwrap();
        let imp2_args = json!({
            "baseline_report": imp_delta_report,
            "candidate_report": imp2_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 150,
            "best_score": 120,
        });
        let imp2_call = Call {
            frame: &imp2_frame,
            operation: EVALUATE_DELTA,
            arguments: &imp2_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let imp2_out = dispatch(&[], &state, &store, &exec, &imp2_call).unwrap();
        assert_eq!(imp2_out["is_improvement"], true);
        assert_eq!(imp2_out["measured_score"], 150);

        // Undeclared metric fails closed in BenchHarnessAnchor and evaluate_delta.
        assert!(
            host.anchor
                .as_ref()
                .unwrap()
                .metric_direction("mystery_score")
                .is_err()
        );
        let unk_suite_report = format!("sha256:{}", "8".repeat(64));
        let unk_trial_report = format!("sha256:{}", "9".repeat(64));
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:baseline_unk",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "mystery_score" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "mystery_score",
                "resolved_commit": base_sha,
                "score": 100,
                "report_digest": unk_suite_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:unk@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "mystery_score" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": "sha1:4444444444444444444444444444444444444444",
                "score": 80,
                "report_digest": unk_trial_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let unk_frame = FrameKey::new("fk1:unk@0/eval").unwrap();
        let unk_args = json!({
            "baseline_report": unk_suite_report,
            "candidate_report": unk_trial_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 80,
            "best_score": 100,
        });
        let unk_call = Call {
            frame: &unk_frame,
            operation: EVALUATE_DELTA,
            arguments: &unk_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(&[], &state, &store, &exec, &unk_call).is_err(),
            "unknown metric direction must fail closed"
        );
    }

    #[test]
    fn evaluate_delta_isolates_independently_rooted_searches_inside_same_revise_loop() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-same-loop.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let eval_pin = policy.operations.get(EVALUATE_DELTA).unwrap();
        let state = State::default();
        let cancel = AtomicBool::new(false);
        let result_type = json!({});

        let fp = "hw:epyc-9354-linux-x86_64:rev4";
        let harness = pin.adapter_digest.as_str();
        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";

        let suite_a_report = format!("sha256:{}", "a".repeat(64));
        let suite_b_report = format!("sha256:{}", "b".repeat(64));
        let a0_report = format!("sha256:{}", "1".repeat(64));
        let b0_report = format!("sha256:{}", "2".repeat(64));
        let a1_reg_report = format!("sha256:{}", "3".repeat(64));
        let a1_ok_report = format!("sha256:{}", "4".repeat(64));
        let b1_reg_report = format!("sha256:{}", "5".repeat(64));
        let b1_ok_report = format!("sha256:{}", "6".repeat(64));

        let a0_sha = "sha1:1111111111111111111111111111111111111111";
        let b0_sha = "sha1:2222222222222222222222222222222222222222";
        let a1_reg_sha = "sha1:3333333333333333333333333333333333333333";
        let a1_ok_sha = "sha1:4444444444444444444444444444444444444444";
        let b1_reg_sha = "sha1:5555555555555555555555555555555555555555";
        let b1_ok_sha = "sha1:6666666666666666666666666666666666666666";

        // Two distinct root run_suite frames with identical lineage.
        for (frame, report) in [
            ("fk1:baseline_a", &suite_a_report),
            ("fk1:baseline_b", &suite_b_report),
        ] {
            record_completed_effect(
                &mut store,
                &exec,
                frame,
                RUN_SUITE,
                json!({
                    "repo_ref": "acme/af-engine",
                    "branch": "main",
                    "metric": { "$ident": "p99_dispatch_us" },
                }),
                json!({
                    "verified_repo": "acme/af-engine",
                    "verified_metric": "p99_dispatch_us",
                    "resolved_commit": base_sha,
                    "score": 100,
                    "report_digest": report,
                    "worker_fingerprint": fp,
                    "harness_integrity_digest": harness,
                }),
            );
        }

        // Iter 0 of shared_loop: Search A wins (100 -> 70) rooted at baseline_a.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@0/trial_a",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": a0_sha,
                "score": 70,
                "report_digest": a0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a0_frame = FrameKey::new("fk1:shared_loop@0/eval_a").unwrap();
        let eval_a0_args = json!({
            "baseline_report": suite_a_report,
            "candidate_report": a0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 70,
            "best_score": 100,
        });
        let eval_a0_call = Call {
            frame: &eval_a0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_a0_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval_a0 = dispatch(&[], &state, &store, &exec, &eval_a0_call).expect("a0 wins");
        assert_eq!(eval_a0["is_improvement"], true);
        let eval_a0_report = eval_a0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@0/eval_a",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": suite_a_report },
                "candidate_report": { "$digest": a0_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 70,
                "best_score": 100,
            }),
            eval_a0,
        );

        // Iter 0 of SAME shared_loop: Search B rooted at baseline_b starts independently (100 -> 80).
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@0/trial_b",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": b0_sha,
                "score": 80,
                "report_digest": b0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_b0_frame = FrameKey::new("fk1:shared_loop@0/eval_b").unwrap();
        let eval_b0_args = json!({
            "baseline_report": suite_b_report,
            "candidate_report": b0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 80,
            "best_score": 100,
        });
        let eval_b0_call = Call {
            frame: &eval_b0_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_b0_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval_b0 = dispatch(&[], &state, &store, &exec, &eval_b0_call)
            .expect("search B inside same revise loop must not share search A winner");
        assert_eq!(eval_b0["is_improvement"], true);
        let eval_b0_report = eval_b0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@0/eval_b",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": suite_b_report },
                "candidate_report": { "$digest": b0_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 80,
                "best_score": 100,
            }),
            eval_b0,
        );

        // Iter 1: Search A regressing to superseded suite_a_report is rejected.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@1/trial_a_reg",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": a1_reg_sha,
                "score": 75,
                "report_digest": a1_reg_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a1_frame = FrameKey::new("fk1:shared_loop@1/eval_a").unwrap();
        let eval_a1_reg_args = json!({
            "baseline_report": suite_a_report,
            "candidate_report": a1_reg_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 75,
            "best_score": 100,
        });
        let eval_a1_reg_call = Call {
            frame: &eval_a1_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_a1_reg_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(&[], &state, &store, &exec, &eval_a1_reg_call).is_err(),
            "search A iter 1 regressing to superseded suite_a_report must be rejected"
        );

        // Iter 1: Search A advancing against its own winner (70 -> 60) succeeds.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@1/trial_a_ok",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": a0_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": a1_ok_sha,
                "score": 60,
                "report_digest": a1_ok_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a1_ok_args = json!({
            "baseline_report": eval_a0_report,
            "candidate_report": a1_ok_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 60,
            "best_score": 70,
        });
        let eval_a1_ok_call = Call {
            frame: &eval_a1_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_a1_ok_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval_a1_ok =
            dispatch(&[], &state, &store, &exec, &eval_a1_ok_call).expect("a1 advances");
        assert_eq!(eval_a1_ok["is_improvement"], true);
        assert_eq!(eval_a1_ok["measured_score"], 60);

        // Iter 1: Search B regressing to superseded suite_b_report is rejected.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@1/trial_b_reg",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": b1_reg_sha,
                "score": 85,
                "report_digest": b1_reg_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_b1_frame = FrameKey::new("fk1:shared_loop@1/eval_b").unwrap();
        let eval_b1_reg_args = json!({
            "baseline_report": suite_b_report,
            "candidate_report": b1_reg_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 85,
            "best_score": 100,
        });
        let eval_b1_reg_call = Call {
            frame: &eval_b1_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_b1_reg_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            dispatch(&[], &state, &store, &exec, &eval_b1_reg_call).is_err(),
            "search B iter 1 regressing to superseded suite_b_report must be rejected"
        );

        // Iter 1: Search B advancing against its own winner (80 -> 75) succeeds independently.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@1/trial_b_ok",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": b0_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": b1_ok_sha,
                "score": 75,
                "report_digest": b1_ok_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_b1_ok_args = json!({
            "baseline_report": eval_b0_report,
            "candidate_report": b1_ok_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 75,
            "best_score": 80,
        });
        let eval_b1_ok_call = Call {
            frame: &eval_b1_frame,
            operation: EVALUATE_DELTA,
            arguments: &eval_b1_ok_args,
            provider: None,
            pin: eval_pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let eval_b1_ok =
            dispatch(&[], &state, &store, &exec, &eval_b1_ok_call).expect("b1 advances");
        assert_eq!(eval_b1_ok["is_improvement"], true);
        assert_eq!(eval_b1_ok["measured_score"], 75);
    }

    #[test]
    fn explicit_metric_direction_overrides_spelling_and_rejects_undeclared_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-explicit-dir.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let fp = "hw:epyc-9354-linux-x86_64:rev4";
        let harness = pin.adapter_digest.as_str();
        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";

        // Declare `bytes_processed` and `cpu_score` as HigherIsBetter — spelling prefixes
        // (`bytes*`, `cpu*`) MUST NEVER override the explicit catalog direction.
        let host = StubHost {
            anchor: Some(test_anchor_with_directions(
                harness,
                BTreeMap::from([
                    ("bytes_processed".into(), MetricDirection::HigherIsBetter),
                    ("cpu_score".into(), MetricDirection::HigherIsBetter),
                ]),
            )),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let eval_pin = policy.operations.get(EVALUATE_DELTA).unwrap();
        let state = State::default();
        let cancel = AtomicBool::new(false);
        let result_type = json!({});

        // 1. bytes_processed (HigherIsBetter): 100 -> 150 improves, 150 -> 120 regresses.
        let bytes_suite_report = format!("sha256:{}", "1".repeat(64));
        let bytes_win_report = format!("sha256:{}", "2".repeat(64));
        let bytes_reg_report = format!("sha256:{}", "3".repeat(64));
        let bytes_win_sha = "sha1:1111111111111111111111111111111111111111";
        let bytes_reg_sha = "sha1:2222222222222222222222222222222222222222";

        record_completed_effect(
            &mut store,
            &exec,
            "fk1:suite_bytes",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "bytes_processed" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "bytes_processed",
                "resolved_commit": base_sha,
                "score": 100,
                "report_digest": bytes_suite_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:loop_bytes@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "bytes_processed" },
                "expected_worker_fingerprint": fp,
                "_root_suite_frame": "fk1:suite_bytes",
            }),
            json!({
                "patch_sha": bytes_win_sha,
                "score": 150,
                "report_digest": bytes_win_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_bytes_win_frame = FrameKey::new("fk1:loop_bytes@0/eval").unwrap();
        let eval_bytes_win_args = json!({
            "baseline_report": bytes_suite_report,
            "candidate_report": bytes_win_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 150,
            "best_score": 100,
            "_root_suite_frame": "fk1:suite_bytes",
        });
        let eval_bytes_win = dispatch(
            &[],
            &state,
            &store,
            &exec,
            &Call {
                frame: &eval_bytes_win_frame,
                operation: EVALUATE_DELTA,
                arguments: &eval_bytes_win_args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
        )
        .expect("bytes_processed 100 -> 150 must succeed");
        assert_eq!(eval_bytes_win["is_improvement"], true);
        let eval_bytes_win_report = eval_bytes_win["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:loop_bytes@0/eval",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": bytes_suite_report },
                "candidate_report": { "$digest": bytes_win_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 150,
                "best_score": 100,
                "_root_suite_frame": "fk1:suite_bytes",
            }),
            eval_bytes_win,
        );

        record_completed_effect(
            &mut store,
            &exec,
            "fk1:loop_bytes@1/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": bytes_win_sha,
                "metric": { "$ident": "bytes_processed" },
                "expected_worker_fingerprint": fp,
                "_root_suite_frame": "fk1:suite_bytes",
            }),
            json!({
                "patch_sha": bytes_reg_sha,
                "score": 120,
                "report_digest": bytes_reg_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_bytes_reg_frame = FrameKey::new("fk1:loop_bytes@1/eval").unwrap();
        let eval_bytes_reg_args = json!({
            "baseline_report": eval_bytes_win_report,
            "candidate_report": bytes_reg_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 120,
            "best_score": 150,
            "_root_suite_frame": "fk1:suite_bytes",
        });
        let eval_bytes_reg = dispatch(
            &[],
            &state,
            &store,
            &exec,
            &Call {
                frame: &eval_bytes_reg_frame,
                operation: EVALUATE_DELTA,
                arguments: &eval_bytes_reg_args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
        )
        .expect("bytes_processed 150 -> 120 evaluates cleanly");
        assert_eq!(eval_bytes_reg["is_improvement"], false);

        // 2. cpu_score (HigherIsBetter): 500 -> 650 improves.
        let cpu_suite_report = format!("sha256:{}", "4".repeat(64));
        let cpu_win_report = format!("sha256:{}", "5".repeat(64));
        let cpu_win_sha = "sha1:3333333333333333333333333333333333333333";
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:suite_cpu",
            RUN_SUITE,
            json!({
                "repo_ref": "acme/af-engine",
                "branch": "main",
                "metric": { "$ident": "cpu_score" },
            }),
            json!({
                "verified_repo": "acme/af-engine",
                "verified_metric": "cpu_score",
                "resolved_commit": base_sha,
                "score": 500,
                "report_digest": cpu_suite_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
            }),
        );
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:loop_cpu@0/trial",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "cpu_score" },
                "expected_worker_fingerprint": fp,
                "_root_suite_frame": "fk1:suite_cpu",
            }),
            json!({
                "patch_sha": cpu_win_sha,
                "score": 650,
                "report_digest": cpu_win_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_cpu_frame = FrameKey::new("fk1:loop_cpu@0/eval").unwrap();
        let eval_cpu_args = json!({
            "baseline_report": cpu_suite_report,
            "candidate_report": cpu_win_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 650,
            "best_score": 500,
            "_root_suite_frame": "fk1:suite_cpu",
        });
        let eval_cpu = dispatch(
            &[],
            &state,
            &store,
            &exec,
            &Call {
                frame: &eval_cpu_frame,
                operation: EVALUATE_DELTA,
                arguments: &eval_cpu_args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
        )
        .expect("cpu_score 500 -> 650 must succeed");
        assert_eq!(eval_cpu["is_improvement"], true);

        // 3. Undeclared metric (even with `p99_` prefix!) is rejected in verify_run_suite,
        //    verify_run_patch, and evaluate_delta.
        let undeclared_frame = FrameKey::new("fk1:suite_undeclared").unwrap();
        let undeclared_suite_args = json!({
            "repo_ref": "acme/af-engine",
            "branch": "main",
            "metric": "p99_latency_ms",
        });
        let empty_digest = hash(b"");
        let mut undeclared_suite = json!({
            "verified_repo": "acme/af-engine",
            "verified_metric": "p99_latency_ms",
            "resolved_commit": base_sha,
            "tree_ref": format!("artifact:sha256:{}@application/vnd.af.tree+tar:512", "7".repeat(64)),
            "empty_diff_ref": format!("artifact:{empty_digest}@text/x-patch:0"),
            "empty_diff_digest": empty_digest,
            "worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "score": 100,
            "report_digest": format!("sha256:{}", "6".repeat(64)),
            "profile_ref": format!("artifact:sha256:{}@application/json:256", "c".repeat(64)),
        });
        undeclared_suite[HARNESS_ATTESTATION_FIELD] = json!(
            sign_attestation(
                &HARNESS_SIGNING_KEY,
                &exec.run.run_id,
                undeclared_frame.as_str(),
                RUN_SUITE,
                &undeclared_suite_args,
                &undeclared_suite,
                MetricDirection::LowerIsBetter,
            )
            .unwrap()
        );
        let undeclared_suite_call = Call {
            frame: &undeclared_frame,
            operation: RUN_SUITE,
            arguments: &undeclared_suite_args,
            provider: None,
            pin: &pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            verify_run_suite(&exec, &undeclared_suite_call, &mut undeclared_suite).is_err(),
            "undeclared metric p99_latency_ms must be rejected in verify_run_suite"
        );

        let undeclared_patch_operands = json!({
            "operation": RUN_PATCH,
            "attested_independent_of": ["base_ref", "patch_ref"],
            "attestation_backed_by": "harness_integrity_digest",
        });
        let undeclared_patch_step = Step {
            path: "trial_undeclared",
            opcode: "call",
            operands: &undeclared_patch_operands,
        };
        let undeclared_patch_frame = FrameKey::new("fk1:trial_undeclared").unwrap();
        let undeclared_patch_args = json!({
            "repo_ref": "acme/af-engine",
            "origin_base_sha": base_sha,
            "base_ref": base_sha,
            "patch_ref": format!("artifact:sha256:{}@text/x-patch:32", "d".repeat(64)),
            "metric": "p99_latency_ms",
            "expected_worker_fingerprint": fp,
        });
        let mut undeclared_patch = json!({
            "patch_sha": "sha1:4444444444444444444444444444444444444444",
            "tree_ref": format!("artifact:sha256:{}@application/x-git-tree:512", "7".repeat(64)),
            "diff_ref": format!("artifact:sha256:{}@text/x-patch:32", "d".repeat(64)),
            "diff_digest": format!("sha256:{}", "d".repeat(64)),
            "changed_paths": ["src/lib.rs"],
            "worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "report_digest": format!("sha256:{}", "e".repeat(64)),
            "score": 80,
            "touches_protected_paths": false,
        });
        undeclared_patch[HARNESS_ATTESTATION_FIELD] = json!(
            sign_attestation(
                &HARNESS_SIGNING_KEY,
                &exec.run.run_id,
                undeclared_patch_frame.as_str(),
                RUN_PATCH,
                &undeclared_patch_args,
                &undeclared_patch,
                MetricDirection::LowerIsBetter,
            )
            .unwrap()
        );
        let undeclared_patch_call = Call {
            frame: &undeclared_patch_frame,
            operation: RUN_PATCH,
            arguments: &undeclared_patch_args,
            provider: None,
            pin: &pin,
            timeout: Duration::from_secs(60),
            tools: &[],
            read_only: false,
            result_type: &result_type,
            cancellation: &cancel,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        assert!(
            verify_run_patch(
                undeclared_patch_step,
                &exec,
                &undeclared_patch_call,
                &mut undeclared_patch
            )
            .is_err(),
            "undeclared metric p99_latency_ms must be rejected in verify_run_patch"
        );
    }

    #[test]
    fn equal_report_digests_do_not_collapse_independent_root_suites_in_same_revise_loop() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("bench-equal-digest.store")).unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let host = StubHost {
            anchor: Some(test_anchor(&pin.adapter_digest)),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let eval_pin = policy.operations.get(EVALUATE_DELTA).unwrap();
        let state = State::default();
        let cancel = AtomicBool::new(false);
        let result_type = json!({});

        let fp = "hw:epyc-9354-linux-x86_64:rev4";
        let harness = pin.adapter_digest.as_str();
        let base_sha = "sha1:0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa";

        // Both independent root run_suite calls produce the EXACT SAME report_digest.
        let shared_suite_report = format!("sha256:{}", "a".repeat(64));
        let a0_report = format!("sha256:{}", "1".repeat(64));
        let b0_report = format!("sha256:{}", "2".repeat(64));
        let a1_reg_report = format!("sha256:{}", "3".repeat(64));
        let a1_ok_report = format!("sha256:{}", "4".repeat(64));
        let b1_ok_report = format!("sha256:{}", "5".repeat(64));

        let a0_sha = "sha1:1111111111111111111111111111111111111111";
        let b0_sha = "sha1:2222222222222222222222222222222222222222";
        let a1_reg_sha = "sha1:3333333333333333333333333333333333333333";
        let a1_ok_sha = "sha1:4444444444444444444444444444444444444444";
        let b1_ok_sha = "sha1:5555555555555555555555555555555555555555";

        let root_a = "fk1:shared_loop@0/suite_a";
        let root_b = "fk1:shared_loop@0/suite_b";

        for frame in [root_a, root_b] {
            record_completed_effect(
                &mut store,
                &exec,
                frame,
                RUN_SUITE,
                json!({
                    "repo_ref": "acme/af-engine",
                    "branch": "main",
                    "metric": { "$ident": "p99_dispatch_us" },
                }),
                json!({
                    "verified_repo": "acme/af-engine",
                    "verified_metric": "p99_dispatch_us",
                    "resolved_commit": base_sha,
                    "score": 100,
                    "report_digest": shared_suite_report,
                    "worker_fingerprint": fp,
                    "harness_integrity_digest": harness,
                }),
            );
        }

        // 1. Search A wins (100 -> 70) rooted at suite_a.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@0/trial_a",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
                "_root_suite_frame": root_a,
            }),
            json!({
                "patch_sha": a0_sha,
                "score": 70,
                "report_digest": a0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a0_frame = FrameKey::new("fk1:shared_loop@0/eval_a").unwrap();
        let eval_a0_args = json!({
            "baseline_report": shared_suite_report,
            "candidate_report": a0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 70,
            "best_score": 100,
            "_root_suite_frame": root_a,
        });
        let eval_a0 = dispatch(
            &[],
            &state,
            &store,
            &exec,
            &Call {
                frame: &eval_a0_frame,
                operation: EVALUATE_DELTA,
                arguments: &eval_a0_args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
        )
        .expect("suite_a winning delta must succeed");
        assert_eq!(eval_a0["is_improvement"], true);
        let eval_a0_report = eval_a0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@0/eval_a",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": shared_suite_report },
                "candidate_report": { "$digest": a0_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 70,
                "best_score": 100,
                "_root_suite_frame": root_a,
            }),
            eval_a0,
        );

        // 2. Search B rooted at suite_b (SAME report_digest as suite_a!) MUST remain
        //    isolated — Search A's winning delta must NOT supersede suite_b!
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@0/trial_b",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
                "_root_suite_frame": root_b,
            }),
            json!({
                "patch_sha": b0_sha,
                "score": 80,
                "report_digest": b0_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_b0_frame = FrameKey::new("fk1:shared_loop@0/eval_b").unwrap();
        let eval_b0_args = json!({
            "baseline_report": shared_suite_report,
            "candidate_report": b0_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 80,
            "best_score": 100,
            "_root_suite_frame": root_b,
        });
        let eval_b0 = dispatch(
            &[],
            &state,
            &store,
            &exec,
            &Call {
                frame: &eval_b0_frame,
                operation: EVALUATE_DELTA,
                arguments: &eval_b0_args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
        )
        .expect("suite_b must remain isolated from suite_a despite identical report_digest");
        assert_eq!(eval_b0["is_improvement"], true);
        let eval_b0_report = eval_b0["report_digest"].as_str().unwrap().to_owned();
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@0/eval_b",
            EVALUATE_DELTA,
            json!({
                "baseline_report": { "$digest": shared_suite_report },
                "candidate_report": { "$digest": b0_report },
                "expected_worker_fingerprint": fp,
                "actual_worker_fingerprint": fp,
                "harness_integrity_digest": { "$digest": harness },
                "candidate_score": 80,
                "best_score": 100,
                "_root_suite_frame": root_b,
            }),
            eval_b0,
        );

        // 3. Within Search A's own scope, reverting to the superseded suite_a baseline is rejected.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@1/trial_a_reg",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
                "_root_suite_frame": root_a,
            }),
            json!({
                "patch_sha": a1_reg_sha,
                "score": 85,
                "report_digest": a1_reg_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a1_frame = FrameKey::new("fk1:shared_loop@1/eval_a").unwrap();
        let eval_a1_reg_args = json!({
            "baseline_report": shared_suite_report,
            "candidate_report": a1_reg_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 85,
            "best_score": 100,
            "_root_suite_frame": root_a,
        });
        assert!(
            dispatch(
                &[],
                &state,
                &store,
                &exec,
                &Call {
                    frame: &eval_a1_frame,
                    operation: EVALUATE_DELTA,
                    arguments: &eval_a1_reg_args,
                    provider: None,
                    pin: eval_pin,
                    timeout: Duration::from_secs(60),
                    tools: &[],
                    read_only: false,
                    result_type: &result_type,
                    cancellation: &cancel,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    placement: None,
                    pool_target: None,
                    local_launch_lock: None,
                    workspace_access: None,
                },
            )
            .is_err(),
            "Search A must still reject its own superseded root suite baseline"
        );

        // 4. Both Search A and Search B advance cleanly from their own winning deltas.
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@1/trial_a_ok",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": a0_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
                "_root_suite_frame": root_a,
            }),
            json!({
                "patch_sha": a1_ok_sha,
                "score": 60,
                "report_digest": a1_ok_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_a1_ok_args = json!({
            "baseline_report": eval_a0_report,
            "candidate_report": a1_ok_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 60,
            "best_score": 70,
            "_root_suite_frame": root_a,
        });
        let eval_a1_ok = dispatch(
            &[],
            &state,
            &store,
            &exec,
            &Call {
                frame: &eval_a1_frame,
                operation: EVALUATE_DELTA,
                arguments: &eval_a1_ok_args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
        )
        .expect("Search A advances from its own winning delta");
        assert_eq!(eval_a1_ok["is_improvement"], true);

        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@1/trial_b_ok",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": b0_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
                "_root_suite_frame": root_b,
            }),
            json!({
                "patch_sha": b1_ok_sha,
                "score": 75,
                "report_digest": b1_ok_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let eval_b1_frame = FrameKey::new("fk1:shared_loop@1/eval_b").unwrap();
        let eval_b1_ok_args = json!({
            "baseline_report": eval_b0_report,
            "candidate_report": b1_ok_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 75,
            "best_score": 80,
            "_root_suite_frame": root_b,
        });
        let eval_b1_ok = dispatch(
            &[],
            &state,
            &store,
            &exec,
            &Call {
                frame: &eval_b1_frame,
                operation: EVALUATE_DELTA,
                arguments: &eval_b1_ok_args,
                provider: None,
                pin: eval_pin,
                timeout: Duration::from_secs(60),
                tools: &[],
                read_only: false,
                result_type: &result_type,
                cancellation: &cancel,
                memory_bindings: Vec::new(),
                memory_snapshots: Vec::new(),
                placement: None,
                pool_target: None,
                local_launch_lock: None,
                workspace_access: None,
            },
        )
        .expect("Search B advances from its own winning delta");
        assert_eq!(eval_b1_ok["is_improvement"], true);

        // 5. Without carrying _root_suite_frame, ambiguous equal-digest root suites fail closed.
        let ambig_report = format!("sha256:{}", "6".repeat(64));
        record_completed_effect(
            &mut store,
            &exec,
            "fk1:shared_loop@2/trial_ambig",
            RUN_PATCH,
            json!({
                "repo_ref": "acme/af-engine",
                "origin_base_sha": base_sha,
                "base_ref": base_sha,
                "metric": { "$ident": "p99_dispatch_us" },
                "expected_worker_fingerprint": fp,
            }),
            json!({
                "patch_sha": "sha1:6666666666666666666666666666666666666666",
                "score": 90,
                "report_digest": ambig_report,
                "worker_fingerprint": fp,
                "harness_integrity_digest": harness,
                "touches_protected_paths": false,
            }),
        );
        let ambig_frame = FrameKey::new("fk1:shared_loop@2/eval_ambig").unwrap();
        let ambig_args = json!({
            "baseline_report": shared_suite_report,
            "candidate_report": ambig_report,
            "expected_worker_fingerprint": fp,
            "actual_worker_fingerprint": fp,
            "harness_integrity_digest": harness,
            "candidate_score": 90,
            "best_score": 100,
        });
        assert!(
            dispatch(
                &[],
                &state,
                &store,
                &exec,
                &Call {
                    frame: &ambig_frame,
                    operation: EVALUATE_DELTA,
                    arguments: &ambig_args,
                    provider: None,
                    pin: eval_pin,
                    timeout: Duration::from_secs(60),
                    tools: &[],
                    read_only: false,
                    result_type: &result_type,
                    cancellation: &cancel,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    placement: None,
                    pool_target: None,
                    local_launch_lock: None,
                    workspace_access: None,
                },
            )
            .is_err(),
            "ambiguous equal-digest root suites without carried root_suite_frame must fail closed"
        );
    }

    #[test]
    fn equal_digest_suites_resolve_lineage_through_dotted_refs_let_and_revise() {
        run_dual_lineage_fixture(None, None, false);
    }

    #[test]
    fn rootless_historical_winner_does_not_block_an_unrelated_root() {
        run_dual_lineage_fixture(None, None, true);
    }

    fn rootless_winner_fixture() -> ([RecordedMeasurement; 2], RecordedMeasurement, RecordedDelta) {
        let suite_a = RecordedMeasurement {
            frame: "fk1:suite_a".into(),
            root_suite_frame: Some("fk1:suite_a".into()),
            repo_ref: "acme/af-engine".into(),
            metric: "p99_dispatch_us".into(),
            metric_direction: MetricDirection::LowerIsBetter,
            origin_base_sha: "a".repeat(40),
            commit_sha: "a".repeat(40),
            base_ref: None,
            expected_worker_fingerprint: None,
            worker_fingerprint: "test-worker".into(),
            harness_integrity_digest: hash(b"harness"),
            score: 100,
            report_digest: hash(b"shared suite report"),
        };
        let suite_b = RecordedMeasurement {
            frame: "fk1:suite_b".into(),
            root_suite_frame: Some("fk1:suite_b".into()),
            origin_base_sha: "b".repeat(40),
            commit_sha: "b".repeat(40),
            ..suite_a.clone()
        };
        let trial_b = RecordedMeasurement {
            frame: "fk1:search@0/trial_b".into(),
            commit_sha: "c".repeat(40),
            base_ref: Some(suite_b.commit_sha.clone()),
            expected_worker_fingerprint: Some(suite_b.worker_fingerprint.clone()),
            score: 80,
            report_digest: hash(b"trial b report"),
            ..suite_b.clone()
        };
        let delta_b = RecordedDelta {
            frame: "fk1:search@0/eval_b".into(),
            root_suite_frame: None,
            baseline_report: suite_b.report_digest.clone(),
            candidate_report: trial_b.report_digest.clone(),
            worker_fingerprint: trial_b.worker_fingerprint.clone(),
            harness_integrity_digest: trial_b.harness_integrity_digest.clone(),
            is_improvement: true,
            measured_score: trial_b.score,
            report_digest: hash(b"delta b report"),
        };
        ([suite_a, suite_b], trial_b, delta_b)
    }

    fn signed_winner_trial_receipt(trial: &RecordedMeasurement) -> (Value, Value) {
        let patch_ref = format!("artifact:{}@text/x-patch:10", hash(b"patch input"));
        let diff_digest = hash(b"cumulative diff");
        let args = json!({
            "repo_ref": trial.repo_ref,
            "origin_base_sha": trial.origin_base_sha,
            "base_ref": trial.base_ref,
            "patch_ref": patch_ref,
            "metric": trial.metric,
            "expected_worker_fingerprint": trial.expected_worker_fingerprint,
            "_root_suite_frame": trial.root_suite_frame,
        });
        let mut output = json!({
            "patch_sha": trial.commit_sha,
            "tree_ref": format!("artifact:{}@application/x-git-tree:10", hash(trial.commit_sha.as_bytes())),
            "diff_ref": format!("artifact:{diff_digest}@text/x-patch:15"),
            "diff_digest": diff_digest,
            "changed_paths": ["src/lib.rs"],
            "score": trial.score,
            "report_digest": trial.report_digest,
            "worker_fingerprint": trial.worker_fingerprint,
            "harness_integrity_digest": trial.harness_integrity_digest,
            "touches_protected_paths": false,
        });
        output[HARNESS_ATTESTATION_FIELD] = json!(
            sign_attestation(
                &HARNESS_SIGNING_KEY,
                "run-bench-1",
                &trial.frame,
                RUN_PATCH,
                &args,
                &output,
                trial.metric_direction,
            )
            .unwrap()
        );
        (args, output)
    }

    fn assert_signed_rootless_winner_trial(trial: &RecordedMeasurement) {
        let (args, output) = signed_winner_trial_receipt(trial);
        verify_attestation(
            &test_anchor(&trial.harness_integrity_digest),
            "run-bench-1",
            &trial.frame,
            RUN_PATCH,
            &args,
            &output,
            trial.metric_direction,
        )
        .unwrap();
    }

    fn rootless_winner<'a>(
        suites: &[RecordedMeasurement],
        patches: &'a [RecordedMeasurement],
        deltas: &[RecordedDelta],
        suite: &RecordedMeasurement,
    ) -> Result<Option<&'a RecordedMeasurement>> {
        current_winning_baseline(
            suites,
            patches,
            deltas,
            suite.lineage(),
            suite.metric_direction,
            &SearchScope::Loop {
                loop_prefix: "fk1:search".into(),
                root_suite_frame: suite.root_suite_frame.clone(),
            },
        )
        .map(|winner| winner.map(|(_, trial)| trial))
    }

    #[test]
    fn rootless_winner_uses_its_trial_root_before_tracing_shared_report() {
        let (suites, trial_b, delta_b) = rootless_winner_fixture();
        let patches = [trial_b];
        let deltas = [delta_b];
        assert!(
            rootless_winner(&suites, &patches, &deltas, &suites[0])
                .unwrap()
                .is_none()
        );
        assert_eq!(
            rootless_winner(&suites, &patches, &deltas, &suites[1])
                .unwrap()
                .unwrap()
                .frame,
            patches[0].frame
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn check_rooted_winner_with_later_repeat(reverse: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::storage::create_fixture(&dir, "bench.store").unwrap();
        let pin = test_pin();
        let policy = stub_policy(&pin);
        let anchor = test_anchor(&pin.adapter_digest);
        let host = StubHost {
            anchor: Some(anchor.clone()),
            cancel: AtomicBool::new(false),
        };
        let exec = stub_exec(&host, &policy);
        let ([_, mut suite], _, _) = rootless_winner_fixture();
        suite
            .harness_integrity_digest
            .clone_from(&pin.adapter_digest);
        let (winner, accepted) = signed_rooted_successor(&suite, &suite.report_digest, 0, 80);
        let repeat = RecordedMeasurement {
            frame: "fk1:search@1/repeat_b".into(),
            ..winner.clone()
        };
        let (candidate, next) = signed_rooted_successor(&winner, &accepted.report_digest, 2, 70);

        let record_suite = |store: &mut Store| {
            record_completed_effect(
                store,
                &exec,
                &suite.frame,
                RUN_SUITE,
                json!({ "repo_ref": suite.repo_ref, "metric": suite.metric }),
                json!({
                    "verified_repo": suite.repo_ref,
                    "verified_metric": suite.metric,
                    "resolved_commit": suite.commit_sha,
                    "score": suite.score,
                    "report_digest": suite.report_digest,
                    "worker_fingerprint": suite.worker_fingerprint,
                    "harness_integrity_digest": suite.harness_integrity_digest,
                }),
            );
        };

        let evaluate = |store: &Store, delta: &RecordedDelta, best_score| {
            let args = json!({
                "_root_suite_frame": delta.root_suite_frame,
                "baseline_report": delta.baseline_report,
                "candidate_report": delta.candidate_report,
                "expected_worker_fingerprint": delta.worker_fingerprint,
                "actual_worker_fingerprint": delta.worker_fingerprint,
                "harness_integrity_digest": delta.harness_integrity_digest,
                "candidate_score": delta.measured_score,
                "best_score": best_score,
            });
            let result = dispatch(
                &[],
                &State::default(),
                store,
                &exec,
                &Call {
                    frame: &FrameKey::new(&delta.frame).unwrap(),
                    operation: EVALUATE_DELTA,
                    arguments: &args,
                    provider: None,
                    pin: &policy.operations[EVALUATE_DELTA],
                    timeout: Duration::from_secs(60),
                    tools: &[],
                    read_only: false,
                    result_type: &json!({}),
                    cancellation: &host.cancel,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    placement: None,
                    pool_target: None,
                    local_launch_lock: None,
                    workspace_access: None,
                },
            );
            (args, result)
        };
        let record_trial = |store: &mut Store, trial: &RecordedMeasurement| {
            let (args, mut output) = signed_winner_trial_receipt(trial);
            verify_run_patch(
                Step {
                    path: "trial",
                    opcode: "call",
                    operands: &json!({
                        "attested_independent_of": ["base_ref", "patch_ref"],
                        "attestation_backed_by": "harness_integrity_digest",
                    }),
                },
                &exec,
                &Call {
                    frame: &FrameKey::new(&trial.frame).unwrap(),
                    operation: RUN_PATCH,
                    arguments: &args,
                    provider: None,
                    pin: &pin,
                    timeout: Duration::from_secs(60),
                    tools: &[],
                    read_only: false,
                    result_type: &json!({}),
                    cancellation: &host.cancel,
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    placement: None,
                    pool_target: None,
                    local_launch_lock: None,
                    workspace_access: None,
                },
                &mut output,
            )
            .unwrap();
            record_completed_effect(store, &exec, &trial.frame, RUN_PATCH, args, output);
        };

        record_suite(&mut store);
        record_trial(&mut store, &winner);
        let (args, result) = evaluate(&store, &accepted, suite.score);
        let result = result.expect("epoch 0 evaluation accepts the rooted winner");
        assert_eq!(result["is_improvement"], true);
        assert_eq!(result["report_digest"], accepted.report_digest);

        if reverse {
            store = crate::storage::create_fixture(&dir, "reverse.store").unwrap();
            record_suite(&mut store);
            record_trial(&mut store, &repeat);
            record_trial(&mut store, &winner);
        }
        record_completed_effect(
            &mut store,
            &exec,
            &accepted.frame,
            EVALUATE_DELTA,
            args,
            result,
        );
        if !reverse {
            record_trial(&mut store, &repeat);
        }
        record_trial(&mut store, &candidate);

        let (suites, mut patches, deltas) = load_recorded_receipts(&store, &exec, &anchor).unwrap();
        // SQLite does not promise insertion order. Exercise each order at the lookup boundary.
        patches.sort_by(|a, b| a.frame.cmp(&b.frame));
        if reverse {
            patches.reverse();
        }
        let lookup = rootless_winner(&suites, &patches, &deltas, &suite)
            .map(|trial| trial.map(|trial| trial.frame.as_str()))
            .map_err(|error| error.to_string());
        let (_, evaluation) = evaluate(&store, &next, winner.score);
        assert_eq!(
            (
                lookup,
                evaluation.map_err(|error| error.to_string()).map(|result| (
                    result["is_improvement"].clone(),
                    result["measured_score"].clone(),
                    result["report_digest"].clone(),
                ))
            ),
            (
                Ok(Some(winner.frame.as_str())),
                Ok((json!(true), json!(70), json!(next.report_digest)))
            ),
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn rooted_winner_ignores_later_repeat_first_order() {
        check_rooted_winner_with_later_repeat(false);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn rooted_winner_ignores_later_repeat_reverse_order() {
        check_rooted_winner_with_later_repeat(true);
    }

    fn check_rootless_winner_pair(other_root: Option<usize>, base_root: usize, reverse: bool) {
        let (suites, trial_b, delta_b) = rootless_winner_fixture();
        let root_suite = &suites[other_root.unwrap_or(1)];
        let other_trial = RecordedMeasurement {
            frame: "fk1:search@0/other_trial".into(),
            root_suite_frame: other_root.map(|root| suites[root].frame.clone()),
            origin_base_sha: root_suite.origin_base_sha.clone(),
            commit_sha: "d".repeat(40),
            base_ref: Some(suites[base_root].commit_sha.clone()),
            ..trial_b.clone()
        };
        // Check signatures and source lineage independently of winner lookup.
        for (trial, suite, expected) in [
            (&trial_b, &suites[1], Ok(())),
            (
                &other_trial,
                root_suite,
                if base_root == other_root.unwrap_or(1) {
                    Ok(())
                } else {
                    Err(Error::Invalid(
                        "benchmark source lineage mismatch between baseline and candidate",
                    ))
                },
            ),
        ] {
            assert_signed_rootless_winner_trial(trial);
            assert_eq!(
                verify_configuration_and_lineage(
                    &suites,
                    suite,
                    trial,
                    trial.root_suite_frame.as_deref(),
                    &trial.worker_fingerprint,
                    &trial.harness_integrity_digest,
                    suite.score,
                )
                .map_err(|error| error.to_string()),
                expected.map_err(|error| error.to_string()),
                "{}",
                trial.frame,
            );
        }

        let mut patches = [trial_b, other_trial];
        if reverse {
            patches.reverse();
        }
        let deltas = [delta_b];
        let suite_a = &suites[0];
        if other_root == Some(1) && base_root == 1 {
            let (baseline, root) = resolve_recorded_baseline(
                &suites,
                &patches,
                &deltas,
                suite_a,
                suite_a.metric_direction,
                "fk1:search@1/eval_a",
                &suite_a.report_digest,
                Some(&suite_a.frame),
                suite_a.score,
            )
            .expect("two independently valid trials in B must leave A's baseline available");
            assert_eq!(baseline.frame, suite_a.frame);
            assert_eq!(baseline.commit_sha, suite_a.commit_sha);
            assert_eq!(root, Some(suite_a.frame.as_str()));
        } else {
            assert!(matches!(
                rootless_winner(&suites, &patches, &deltas, suite_a),
                Err(Error::Invalid("ambiguous attested benchmark trial"))
            ));
        }
        assert!(matches!(
            rootless_winner(&suites, &patches, &deltas, &suites[1]),
            Err(Error::Invalid("ambiguous attested benchmark trial"))
        ));
    }

    fn prior_winner_pair_fixture() -> (
        [RecordedMeasurement; 2],
        [RecordedMeasurement; 3],
        [RecordedDelta; 2],
    ) {
        let (suites, winner, mut accepted) = rootless_winner_fixture();
        let suite_b = &suites[1];
        assert_signed_rootless_winner_trial(&winner);
        let (baseline, root) = resolve_recorded_baseline(
            &suites,
            &[],
            &[],
            &winner,
            winner.metric_direction,
            &accepted.frame,
            &accepted.baseline_report,
            Some(&suite_b.frame),
            suite_b.score,
        )
        .unwrap();
        verify_configuration_and_lineage(
            &suites,
            baseline,
            &winner,
            root,
            &winner.worker_fingerprint,
            &winner.harness_integrity_digest,
            baseline.score,
        )
        .unwrap();
        let result = evaluate_delta_values(
            &accepted.baseline_report,
            &accepted.candidate_report,
            root,
            &accepted.worker_fingerprint,
            &accepted.worker_fingerprint,
            &accepted.harness_integrity_digest,
            winner.metric_direction,
            winner.score,
            baseline.score,
        )
        .unwrap();
        assert_eq!(result["is_improvement"], true);
        accepted.root_suite_frame = root.map(str::to_owned);
        accepted.report_digest = result["report_digest"].as_str().unwrap().into();

        let ([later, sibling], ambiguous) = signed_rootless_pair(&suites, &winner, &accepted, 1);
        (suites, [winner, later, sibling], [accepted, ambiguous])
    }

    fn signed_rootless_pair(
        suites: &[RecordedMeasurement],
        baseline: &RecordedMeasurement,
        accepted: &RecordedDelta,
        epoch: u64,
    ) -> ([RecordedMeasurement; 2], RecordedDelta) {
        let later = RecordedMeasurement {
            frame: format!("fk1:search@{epoch}/trial_b"),
            base_ref: Some(baseline.commit_sha.clone()),
            commit_sha: "d".repeat(40),
            report_digest: hash(b"later trial report"),
            score: 60,
            ..baseline.clone()
        };
        let sibling = RecordedMeasurement {
            frame: format!("fk1:search@{epoch}/sibling_trial_b"),
            commit_sha: "e".repeat(40),
            ..later.clone()
        };
        for trial in [&later, &sibling] {
            assert_signed_rootless_winner_trial(trial);
            verify_configuration_and_lineage(
                suites,
                baseline,
                trial,
                baseline.root_suite_frame.as_deref(),
                &baseline.worker_fingerprint,
                &baseline.harness_integrity_digest,
                baseline.score,
            )
            .unwrap();
        }
        let ambiguous = RecordedDelta {
            frame: format!("fk1:search@{epoch}/eval_b"),
            root_suite_frame: None,
            baseline_report: accepted.report_digest.clone(),
            candidate_report: later.report_digest.clone(),
            measured_score: later.score,
            ..accepted.clone()
        };
        let result = evaluate_delta_values(
            &ambiguous.baseline_report,
            &ambiguous.candidate_report,
            None,
            &ambiguous.worker_fingerprint,
            &ambiguous.worker_fingerprint,
            &ambiguous.harness_integrity_digest,
            later.metric_direction,
            later.score,
            baseline.score,
        )
        .unwrap();
        assert_eq!(result["is_improvement"], true);
        let ambiguous = RecordedDelta {
            report_digest: result["report_digest"].as_str().unwrap().into(),
            ..ambiguous
        };
        ([later, sibling], ambiguous)
    }

    fn signed_rooted_successor(
        baseline: &RecordedMeasurement,
        baseline_report: &str,
        epoch: u64,
        score: i64,
    ) -> (RecordedMeasurement, RecordedDelta) {
        let frame = format!("fk1:search@{epoch}/successor_b");
        let report_digest = hash(frame.as_bytes());
        let trial = RecordedMeasurement {
            frame,
            base_ref: Some(baseline.commit_sha.clone()),
            expected_worker_fingerprint: Some(baseline.worker_fingerprint.clone()),
            commit_sha: report_digest[7..47].into(),
            report_digest,
            score,
            ..baseline.clone()
        };
        assert_signed_rootless_winner_trial(&trial);
        let delta = RecordedDelta {
            frame: format!("fk1:search@{epoch}/eval_successor_b"),
            root_suite_frame: trial.root_suite_frame.clone(),
            baseline_report: baseline_report.into(),
            candidate_report: trial.report_digest.clone(),
            worker_fingerprint: trial.worker_fingerprint.clone(),
            harness_integrity_digest: trial.harness_integrity_digest.clone(),
            is_improvement: true,
            measured_score: trial.score,
            report_digest: evaluate_delta_values(
                baseline_report,
                &trial.report_digest,
                trial.root_suite_frame.as_deref(),
                &trial.worker_fingerprint,
                &trial.worker_fingerprint,
                &trial.harness_integrity_digest,
                trial.metric_direction,
                trial.score,
                baseline.score,
            )
            .unwrap()["report_digest"]
                .as_str()
                .unwrap()
                .into(),
        };
        (trial, delta)
    }

    fn assert_rootless_pair_has_superseded_baseline(reverse: bool) {
        let (suites, [winner, ..], [prior, _]) = prior_winner_pair_fixture();
        let (successor, accepted) = signed_rooted_successor(&winner, &prior.report_digest, 1, 70);
        let ([later, sibling], ambiguous) = signed_rootless_pair(&suites, &winner, &prior, 2);
        let mut patches = [winner, successor, later, sibling];
        if reverse {
            patches.swap(2, 3);
        }
        let prefix = [prior, accepted];
        let suite_b = &suites[1];
        assert_eq!(
            rootless_winner(&suites, &patches, &prefix, suite_b)
                .unwrap()
                .unwrap()
                .score,
            70
        );
        for trial in &patches[2..] {
            assert!(matches!(
                resolve_recorded_baseline(
                    &suites,
                    &patches,
                    &prefix,
                    trial,
                    trial.metric_direction,
                    &ambiguous.frame,
                    &ambiguous.baseline_report,
                    trial.root_suite_frame.as_deref(),
                    80,
                ),
                Err(Error::Invalid(
                    "benchmark baseline_report is superseded by a newer winning trial"
                ))
            ));
        }
        let [prior, accepted] = prefix;
        assert!(
            matches!(
                rootless_winner(&suites, &patches, &[prior, accepted, ambiguous], &suites[0]),
                Err(Error::Invalid("ambiguous attested benchmark trial"))
            ),
            "suite A must refuse ambiguous producers based on B's superseded winner (reverse={reverse})"
        );
    }

    #[test]
    fn rootless_winner_refuses_superseded_prior_winner_first_order() {
        assert_rootless_pair_has_superseded_baseline(false);
    }

    #[test]
    fn rootless_winner_refuses_superseded_prior_winner_reverse_order() {
        assert_rootless_pair_has_superseded_baseline(true);
    }

    #[test]
    fn rootless_winner_refuses_stale_initial_base_in_prior_winner_chain() {
        let (suites, [mut winner, ..], [mut prior, _]) = prior_winner_pair_fixture();
        let suite_b = &suites[1];
        let (first, first_delta) = signed_rooted_successor(suite_b, &suite_b.report_digest, 0, 90);
        winner.frame = "fk1:search@1/trial_b".into();
        prior.frame = "fk1:search@1/eval_b".into();
        assert_signed_rootless_winner_trial(&winner);
        let ([later, sibling], ambiguous) = signed_rootless_pair(&suites, &winner, &prior, 2);
        let mut patches = [first, winner, later, sibling];
        let deltas = [first_delta, prior, ambiguous];
        assert_eq!(
            rootless_winner(&suites, &patches, &deltas[..1], suite_b)
                .unwrap()
                .unwrap()
                .score,
            90
        );
        for _ in 0..2 {
            assert!(
                matches!(
                    rootless_winner(&suites, &patches, &deltas, &suites[0]),
                    Err(Error::Invalid("ambiguous attested benchmark trial"))
                ),
                "the prior trial used the initial base after B had a winner"
            );
            patches.swap(2, 3);
        }
    }

    #[test]
    fn rootless_winner_refuses_stale_intermediate_base_in_prior_winner_chain() {
        let (suites, [winner, ..], [prior, _]) = prior_winner_pair_fixture();
        let (first, first_delta) = signed_rooted_successor(&winner, &prior.report_digest, 1, 75);
        let (second, second_delta) = signed_rooted_successor(&winner, &prior.report_digest, 2, 70);
        let ([later, sibling], ambiguous) =
            signed_rootless_pair(&suites, &second, &second_delta, 3);
        let mut patches = [winner, first, second, later, sibling];
        let deltas = [prior, first_delta, second_delta, ambiguous];
        for _ in 0..2 {
            assert!(
                matches!(
                    rootless_winner(&suites, &patches, &deltas, &suites[0]),
                    Err(Error::Invalid("ambiguous attested benchmark trial"))
                ),
                "the intermediate trial used a winner that B had already superseded"
            );
            patches.swap(3, 4);
        }
    }

    #[test]
    fn rootless_winner_accepts_current_chain_with_later_winner_and_unrelated_scope() {
        let (suites, [winner, ..], [prior, _]) = prior_winner_pair_fixture();
        let (current, current_delta) =
            signed_rooted_successor(&winner, &prior.report_digest, 1, 75);
        let (future, future_delta) =
            signed_rooted_successor(&current, &current_delta.report_digest, 3, 70);
        let unrelated_delta = RecordedDelta {
            frame: "fk1:other_search@0/eval_b".into(),
            ..prior.clone()
        };
        let ([later, sibling], ambiguous) =
            signed_rootless_pair(&suites, &current, &current_delta, 2);
        let mut patches = [winner, current, future, later, sibling];
        let deltas = [
            future_delta,
            unrelated_delta,
            prior,
            current_delta,
            ambiguous,
        ];
        for _ in 0..2 {
            assert!(
                rootless_winner(&suites, &patches, &deltas, &suites[0])
                    .unwrap()
                    .is_none()
            );
            assert!(matches!(
                rootless_winner(&suites, &patches, &deltas, &suites[1]),
                Err(Error::Invalid("ambiguous attested benchmark trial"))
            ));
            patches.swap(3, 4);
        }
    }

    fn check_rootless_winner_pair_on_prior_winner(reverse: bool) {
        let (suites, mut patches, deltas) = prior_winner_pair_fixture();
        if reverse {
            patches.swap(1, 2);
        }
        assert!(matches!(
            rootless_winner(&suites, &patches, &deltas, &suites[1]),
            Err(Error::Invalid("ambiguous attested benchmark trial"))
        ));
        assert!(
            rootless_winner(&suites, &patches, &deltas, &suites[0])
                .expect("two valid trials based on B's prior winner must leave A unblocked")
                .is_none()
        );
    }

    #[test]
    fn rootless_winner_ignores_disjoint_producers_on_prior_winner_first_order() {
        check_rootless_winner_pair_on_prior_winner(false);
    }

    #[test]
    fn rootless_winner_ignores_disjoint_producers_on_prior_winner_reverse_order() {
        check_rootless_winner_pair_on_prior_winner(true);
    }

    fn check_rootless_winner_with_later_matching_trial(reverse: bool) {
        let (suites, [winner, first, second], deltas) = prior_winner_pair_fixture();
        let future = RecordedMeasurement {
            frame: "fk1:search@2/trial_b".into(),
            commit_sha: "f".repeat(40),
            ..first.clone()
        };
        assert_signed_rootless_winner_trial(&future);
        let mut patches = [winner, first, second, future];
        if reverse {
            patches[1..].reverse();
        }
        assert!(matches!(
            rootless_winner(&suites, &patches, &deltas, &suites[1]),
            Err(Error::Invalid("ambiguous attested benchmark trial"))
        ));
        assert!(
            rootless_winner(&suites, &patches, &deltas, &suites[0])
                .expect("a later matching trial cannot obscure a disjoint delta")
                .is_none()
        );
    }

    #[test]
    fn rootless_winner_ignores_later_matching_trial_first_order() {
        check_rootless_winner_with_later_matching_trial(false);
    }

    #[test]
    fn rootless_winner_ignores_later_matching_trial_reverse_order() {
        check_rootless_winner_with_later_matching_trial(true);
    }

    fn check_rootless_winner_with_later_matching_ancestor(reverse: bool) {
        let (suites, [winner, first, second], deltas) = prior_winner_pair_fixture();
        let future = RecordedMeasurement {
            frame: "fk1:search@2/trial_b".into(),
            commit_sha: "f".repeat(40),
            ..winner.clone()
        };
        assert_signed_rootless_winner_trial(&future);
        let mut patches = [winner, first, second, future];
        if reverse {
            patches.reverse();
        }
        assert!(matches!(
            rootless_winner(&suites, &patches, &deltas, &suites[1]),
            Err(Error::Invalid("ambiguous attested benchmark trial"))
        ));
        assert!(
            rootless_winner(&suites, &patches, &deltas, &suites[0])
                .expect("a later repeat of the accepted ancestor must leave A unblocked")
                .is_none()
        );
    }

    #[test]
    fn rootless_winner_ignores_later_matching_ancestor_first_order() {
        check_rootless_winner_with_later_matching_ancestor(false);
    }

    #[test]
    fn rootless_winner_ignores_later_matching_ancestor_reverse_order() {
        check_rootless_winner_with_later_matching_ancestor(true);
    }

    #[test]
    fn rootless_winner_refuses_later_only_producers() {
        let (suites, [winner, mut first, mut second], deltas) = prior_winner_pair_fixture();
        first.frame = "fk1:search@2/trial_b".into();
        second.frame = "fk1:search@2/sibling_trial_b".into();
        assert_signed_rootless_winner_trial(&first);
        assert_signed_rootless_winner_trial(&second);
        assert!(matches!(
            rootless_winner(&suites, &[winner, first, second], &deltas, &suites[0]),
            Err(Error::Invalid(
                "attested benchmark trial is later than its delta"
            ))
        ));
    }

    #[test]
    fn rootless_winner_refuses_incomparable_producers() {
        let (suites, [winner, first, mut second], deltas) = prior_winner_pair_fixture();
        second.frame = "fk1:other_search@2/sibling_trial_b".into();
        assert_signed_rootless_winner_trial(&second);
        assert!(matches!(
            rootless_winner(&suites, &[winner, first, second], &deltas, &suites[0]),
            Err(Error::Invalid("ambiguous attested benchmark trial"))
        ));
    }

    #[test]
    fn rootless_winner_refuses_unproven_prior_winner() {
        let (suites, patches, [prior, later]) = prior_winner_pair_fixture();
        let assert_ambiguous = |deltas: &[RecordedDelta]| {
            assert!(matches!(
                rootless_winner(&suites, &patches, deltas, &suites[0]),
                Err(Error::Invalid("ambiguous attested benchmark trial"))
            ));
        };
        assert_ambiguous(std::slice::from_ref(&later));
        let mut future = prior.clone();
        future.frame = "fk1:search@2/eval_b".into();
        assert_ambiguous(&[future, later.clone()]);
        let mut cyclic = prior.clone();
        cyclic.baseline_report.clone_from(&later.report_digest);
        assert_ambiguous(&[cyclic, later.clone()]);
        let mut inconsistent = prior.clone();
        inconsistent.baseline_report = hash(b"unrelated report");
        assert_ambiguous(&[inconsistent, later.clone()]);
        let mut duplicate = prior.clone();
        duplicate.frame = "fk1:search@0/duplicate_eval_b".into();
        assert_ambiguous(&[prior, later, duplicate]);
    }

    #[test]
    fn rootless_winner_ignores_two_valid_disjoint_producers_first_order() {
        check_rootless_winner_pair(Some(1), 1, false);
    }

    #[test]
    fn rootless_winner_ignores_two_valid_disjoint_producers_reverse_order() {
        check_rootless_winner_pair(Some(1), 1, true);
    }

    #[test]
    fn rootless_winner_refuses_relevant_producers_first_order() {
        check_rootless_winner_pair(Some(0), 0, false);
    }

    #[test]
    fn rootless_winner_refuses_relevant_producers_reverse_order() {
        check_rootless_winner_pair(Some(0), 0, true);
    }

    #[test]
    fn rootless_winner_refuses_signed_producer_with_wrong_base_in_both_orders() {
        check_rootless_winner_pair(Some(1), 0, false);
        check_rootless_winner_pair(Some(1), 0, true);
    }

    #[test]
    fn rootless_winner_refuses_pair_with_missing_producer_root_in_both_orders() {
        check_rootless_winner_pair(None, 1, false);
        check_rootless_winner_pair(None, 1, true);
    }

    #[test]
    fn rootless_winner_refuses_unique_trial_with_missing_root_and_shared_report() {
        let (suites, mut trial_b, delta_b) = rootless_winner_fixture();
        trial_b.root_suite_frame = None;
        assert!(matches!(
            rootless_winner(&suites, &[trial_b], &[delta_b], &suites[0]),
            Err(Error::Invalid(
                "ambiguous benchmark root suite for report_digest"
            ))
        ));
    }

    #[test]
    fn evaluate_delta_rejects_equal_signed_trials_with_valid_trial_first() {
        run_dual_lineage_fixture(None, Some(false), false);
    }

    #[test]
    fn evaluate_delta_rejects_equal_signed_trials_with_invalid_trial_first() {
        run_dual_lineage_fixture(None, Some(true), false);
    }

    #[test]
    fn run_patch_rejects_adapter_changes_to_signed_snapshot_identities() {
        run_dual_lineage_fixture(None, None, false);
        for (field, replacement) in [
            (
                "tree_ref",
                json!(format!(
                    "artifact:sha256:{}@application/x-git-tree:10",
                    "4".repeat(64)
                )),
            ),
            (
                "diff_ref",
                json!(format!(
                    "artifact:sha256:{}@text/x-patch:11",
                    "2".repeat(64)
                )),
            ),
            ("diff_digest", json!(hash(b"other diff"))),
            ("changed_paths", json!(["other.rs"])),
        ] {
            run_dual_lineage_fixture(Some((field, replacement)), None, false);
        }
    }

    fn run_dual_lineage_fixture(
        replacement: Option<(&str, Value)>,
        collision_first: Option<bool>,
        rootless_history: bool,
    ) {
        use crate::approval::TrustAnchor;
        use crate::reducer::{Outcome, Program, execution::sign_bench_attestation};
        use afl_ir::package::{self, LockMode};
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::{Signer, SigningKey};
        use std::sync::Mutex;

        const WORKFLOW_SOURCE: &str = r#"afl 1
import "@af/bench@1" as bench

workflow dual_equal_digest_lineage {
  inputs {
    metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
  }
  limits {
    max_wall: 20m,
    max_active_wall: 20m
  }
  step suite_a = call bench.run_suite@1(
    repo_ref: "acme/af-engine",
    branch: "main",
    metric: in.metric,
    timeout: 1m
  )
  step suite_b = call bench.run_suite@1(
    repo_ref: "acme/af-engine",
    branch: "main",
    metric: in.metric,
    timeout: 1m
  )
  let a_commit = suite_a.resolved_commit
  let a_report = suite_a.report_digest
  let b_commit = suite_b.resolved_commit
  let b_report = suite_b.report_digest
  step trial_a0 = call bench.run_patch@1(
    repo_ref: suite_a.verified_repo,
    origin_base_sha: a_commit,
    base_ref: a_commit,
    patch_ref: in.patch_ref,
    metric: suite_a.verified_metric,
    expected_worker_fingerprint: suite_a.worker_fingerprint,
    timeout: 1m
  )
  step eval_a0 = call bench.evaluate_delta@1(
    baseline_report: a_report,
    candidate_report: trial_a0.report_digest,
    expected_worker_fingerprint: suite_a.worker_fingerprint,
    actual_worker_fingerprint: trial_a0.worker_fingerprint,
    harness_integrity_digest: trial_a0.harness_integrity_digest,
    candidate_score: trial_a0.score,
    best_score: suite_a.score,
    timeout: 1m
  )
  step trial_b0 = call bench.run_patch@1(
    repo_ref: suite_b.verified_repo,
    origin_base_sha: b_commit,
    base_ref: b_commit,
    patch_ref: in.patch_ref,
    metric: suite_b.verified_metric,
    expected_worker_fingerprint: suite_b.worker_fingerprint,
    timeout: 1m
  )
  step eval_b0 = call bench.evaluate_delta@1(
    baseline_report: b_report,
    candidate_report: trial_b0.report_digest,
    expected_worker_fingerprint: suite_b.worker_fingerprint,
    actual_worker_fingerprint: trial_b0.worker_fingerprint,
    harness_integrity_digest: trial_b0.harness_integrity_digest,
    candidate_score: trial_b0.score,
    best_score: suite_b.score,
    timeout: 1m
  )
  step loop_res = revise(
    initial: {
      a_report: a_report,
      a_score: suite_a.score,
      a_base: a_commit,
      b_report: b_report,
      b_score: suite_b.score,
      b_base: b_commit,
      iter: 0
    },
    max_iterations: 2,
    on_exhaust: emit_state
  ) state {
    step trial_a_loop = call bench.run_patch@1(
      repo_ref: suite_a.verified_repo,
      origin_base_sha: suite_a.resolved_commit,
      base_ref: state.a_base,
      patch_ref: in.patch_ref,
      metric: suite_a.verified_metric,
      expected_worker_fingerprint: suite_a.worker_fingerprint,
      timeout: 1m
    )
    step eval_a_loop = call bench.evaluate_delta@1(
      baseline_report: state.a_report,
      candidate_report: trial_a_loop.report_digest,
      expected_worker_fingerprint: suite_a.worker_fingerprint,
      actual_worker_fingerprint: trial_a_loop.worker_fingerprint,
      harness_integrity_digest: trial_a_loop.harness_integrity_digest,
      candidate_score: trial_a_loop.score,
      best_score: state.a_score,
      timeout: 1m
    )
    step trial_b_loop = call bench.run_patch@1(
      repo_ref: suite_b.verified_repo,
      origin_base_sha: suite_b.resolved_commit,
      base_ref: state.b_base,
      patch_ref: in.patch_ref,
      metric: suite_b.verified_metric,
      expected_worker_fingerprint: suite_b.worker_fingerprint,
      timeout: 1m
    )
    step eval_b_loop = call bench.evaluate_delta@1(
      baseline_report: state.b_report,
      candidate_report: trial_b_loop.report_digest,
      expected_worker_fingerprint: suite_b.worker_fingerprint,
      actual_worker_fingerprint: trial_b_loop.worker_fingerprint,
      harness_integrity_digest: trial_b_loop.harness_integrity_digest,
      candidate_score: trial_b_loop.score,
      best_score: state.b_score,
      timeout: 1m
    )
    continue {
      a_report: eval_a_loop.report_digest,
      a_score: eval_a_loop.measured_score,
      a_base: trial_a_loop.patch_sha,
      b_report: eval_b_loop.report_digest,
      b_score: eval_b_loop.measured_score,
      b_base: trial_b_loop.patch_sha,
      iter: state.iter + 1
    }
  }
  outputs {
    a_score: loop_res.a_score,
    b_score: loop_res.b_score
  }
}
"#;

        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("dual_lineage.afl");
        let source = if let Some(collision_first) = collision_first {
            // Identical report content at a different signed base and patch commit.
            let collision = r#"  step trial_a_collision = call bench.run_patch@1(
    repo_ref: suite_a.verified_repo,
    origin_base_sha: a_commit,
    base_ref: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    patch_ref: in.patch_ref,
    metric: suite_a.verified_metric,
    expected_worker_fingerprint: suite_a.worker_fingerprint,
    timeout: 1m
  )
"#;
            let before = if collision_first {
                "  step trial_a0"
            } else {
                "  step eval_a0"
            };
            WORKFLOW_SOURCE.replacen(before, &format!("{collision}{before}"), 1)
        } else if rootless_history {
            let (setup, trials) = WORKFLOW_SOURCE.split_once("  step trial_a0").unwrap();
            let (trial_a, trial_b) = trials.split_once("  step trial_b0").unwrap();
            let (trial_b, _) = trial_b.split_once("  step loop_res").unwrap();
            // Mixing references to the two suites suppresses the carried root on eval_b0.
            // Both workers have the same fingerprint and trial_b0 still carries suite B.
            let trial_b = trial_b.replace(
                "expected_worker_fingerprint: suite_b.worker_fingerprint,\n    actual",
                "expected_worker_fingerprint: suite_a.worker_fingerprint,\n    actual",
            );
            format!(
                "{setup}  step trial_b0{trial_b}  step trial_a0{trial_a}  outputs {{
    a_score: eval_a0.measured_score,
    b_score: eval_b0.measured_score
  }}
}}
"
            )
        } else {
            WORKFLOW_SOURCE.to_owned()
        };
        std::fs::write(&src_path, source).unwrap();
        let generated = package::load(&src_path, LockMode::Generate).unwrap();
        std::fs::write(dir.path().join("afl.lock"), generated.lock_bytes()).unwrap();
        let loaded =
            package::load(&src_path, LockMode::Pinned(generated.closure_digest())).unwrap();
        let program = Program::compile(&loaded, "dual_lineage.afl").unwrap();

        let root_key = SigningKey::from_bytes(&[11u8; 32]);
        let starter_key = SigningKey::from_bytes(&[22u8; 32]);
        let pub_hex = |k: &SigningKey| {
            format!(
                "ed25519:{}",
                af_contracts::hex::encode(k.verifying_key().as_bytes())
            )
        };
        let sign_b64 = |k: &SigningKey, bytes: &[u8]| {
            format!(
                "ed25519:{}",
                URL_SAFE_NO_PAD.encode(k.sign(bytes).to_bytes())
            )
        };
        let trust_body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2099-01-01T00:00:00Z"

[principals."principal:starter"]
pubkey = "{}"

[owners]
reviewers = ["principal:starter"]

[packages."@af/bench@1"]
allowed_ops = ["run_suite", "run_patch", "evaluate_delta"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "verified_op"
allowed_attestations = ["harness_integrity_digest"]

[workflows.dual_equal_digest_lineage]
repositories = ["acme/af-engine"]
allowed_ops = [
  "@af/bench@1.run_suite@1",
  "@af/bench@1.run_patch@1",
  "@af/bench@1.evaluate_delta@1",
]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#,
            pub_hex(&starter_key),
        );
        let preimage = VerifiedTrust::signing_bytes(&trust_body).unwrap();
        let sig = sign_b64(&root_key, &preimage);
        let trust_toml = format!(
            "root_signatures = [{{signer = \"root\", signature = \"{sig}\"}}]\npolicy_admin_signatures = [{{signer = \"root\", signature = \"{sig}\"}}]\n{trust_body}"
        );
        let anchor_toml = format!(
            r#"
minimum_serial = 1
[roots]
threshold = 1
[roots.keys]
root = "{pk}"
[policy_admins]
threshold = 1
[policy_admins.keys]
root = "{pk}"
"#,
            pk = pub_hex(&root_key),
        );
        let trust_anchor: TrustAnchor = toml::from_str(&anchor_toml).unwrap();
        let verified_trust =
            VerifiedTrust::verify(&trust_toml, &trust_anchor, 1_700_000_000_000).unwrap();

        let harness = format!("sha256:{}", "a".repeat(64));
        let pin = test_pin();
        let eval_pin = crate::reducer::execution::builtin_bench(EVALUATE_DELTA).unwrap();
        let policy_exec = stub_policy(&pin);

        struct DualLineageAdapter<'a> {
            harness: String,
            observed_roots: Mutex<Vec<(String, Option<String>)>>,
            replacement: Option<(&'a str, Value)>,
            rootless_history: bool,
        }

        impl Adapter for DualLineageAdapter<'_> {
            fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> Result<Value> {
                let fp = "linux-x86_64:test-worker";
                let base_sha = if self.rootless_history && call.frame.as_str() == "fk1:suite_b" {
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                } else {
                    "0000000000000000000000000000000000000000"
                };
                let shared_report = format!("sha256:{}", "e".repeat(64));
                let tree_ref = format!(
                    "artifact:sha256:{}@application/x-git-tree:10",
                    "1".repeat(64)
                );
                let diff_ref = format!("artifact:sha256:{}@text/x-patch:10", "2".repeat(64));
                let empty_digest = hash(b"");
                let profile_ref = format!("artifact:sha256:{}@application/json:10", "3".repeat(64));

                let mut output = match call.operation {
                    RUN_SUITE => json!({
                        "verified_repo": "acme/af-engine",
                        "verified_metric": "p99_dispatch_us",
                        "resolved_commit": base_sha,
                        "tree_ref": tree_ref,
                        "empty_diff_ref": format!("artifact:{empty_digest}@text/x-patch:0"),
                        "empty_diff_digest": empty_digest,
                        "profile_ref": profile_ref,
                        "score": 100,
                        "report_digest": shared_report,
                        "worker_fingerprint": fp,
                        "harness_integrity_digest": self.harness,
                    }),
                    RUN_PATCH => {
                        let carried_root = call
                            .arguments
                            .get("_root_suite_frame")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        self.observed_roots
                            .lock()
                            .unwrap()
                            .push((call.frame.as_str().to_owned(), carried_root));
                        let (patch_sha, report_hex, score) = match call.frame.as_str() {
                            "fk1:trial_a0" => ("1111111111111111111111111111111111111111", "a", 80),
                            "fk1:trial_a_collision" => {
                                ("7777777777777777777777777777777777777777", "a", 80)
                            }
                            "fk1:trial_b0" => (
                                "2222222222222222222222222222222222222222",
                                if self.rootless_history { "b" } else { "a" },
                                80,
                            ),
                            "fk1:loop_res@0/trial_a_loop" => {
                                ("3333333333333333333333333333333333333333", "c", 70)
                            }
                            "fk1:loop_res@0/trial_b_loop" => {
                                ("4444444444444444444444444444444444444444", "d", 75)
                            }
                            "fk1:loop_res@1/trial_a_loop" => {
                                ("5555555555555555555555555555555555555555", "5", 60)
                            }
                            "fk1:loop_res@1/trial_b_loop" => {
                                ("6666666666666666666666666666666666666666", "6", 65)
                            }
                            other => panic!("unexpected run_patch frame: {other}"),
                        };
                        json!({
                            "patch_sha": patch_sha,
                            "tree_ref": tree_ref,
                            "diff_ref": diff_ref,
                            "diff_digest": format!("sha256:{}", "2".repeat(64)),
                            "changed_paths": ["src/lib.rs"],
                            "score": score,
                            "report_digest": format!("sha256:{}", report_hex.repeat(64)),
                            "worker_fingerprint": fp,
                            "harness_integrity_digest": self.harness,
                            "touches_protected_paths": false,
                        })
                    }
                    other => panic!("unexpected adapter op: {other}"),
                };
                let sig = sign_bench_attestation(
                    &HARNESS_SIGNING_KEY,
                    &effect.run_id,
                    call.frame.as_str(),
                    call.operation,
                    call.arguments,
                    &output,
                    MetricDirection::LowerIsBetter,
                )?;
                output["harness_attestation"] = json!(sig);
                if call.frame.as_str() == "fk1:trial_a0"
                    && let Some((field, value)) = &self.replacement
                {
                    output[*field] = value.clone();
                }
                Ok(output)
            }
        }

        struct DualLineageHost<'a> {
            trust: VerifiedTrust,
            cancel: AtomicBool,
            adapter: DualLineageAdapter<'a>,
            pin: OperationPin,
            eval_pin: OperationPin,
            anchor: BenchHarnessAnchor,
        }

        impl Host for DualLineageHost<'_> {
            fn trust(&self) -> &VerifiedTrust {
                &self.trust
            }
            fn clock(&self) -> Result<ClockSample> {
                Ok(ClockSample {
                    evidence: ClockEvidence {
                        boot_id: "boot-1".into(),
                        boot_ms: 1000,
                        utc_upper_ms: 1_700_000_000_000,
                        utc_lower_ms: 1_700_000_000_000,
                    },
                    observed_utc_ms: 1_700_000_000_000,
                })
            }
            fn revoked(&self) -> Result<BTreeSet<String>> {
                Ok(BTreeSet::new())
            }
            fn cancellation(&self) -> &AtomicBool {
                &self.cancel
            }
            fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
                if call.operation == EVALUATE_DELTA {
                    Ok((&self.adapter, &self.eval_pin))
                } else {
                    Ok((&self.adapter, &self.pin))
                }
            }
            fn authorize(&self, _run: &RunContext, _call: &Call<'_>) -> Result<()> {
                Ok(())
            }
            fn bench_harness_anchor(&self, _call: &Call<'_>) -> Result<BenchHarnessAnchor> {
                Ok(self.anchor.clone())
            }
        }

        let host = DualLineageHost {
            trust: verified_trust,
            cancel: AtomicBool::new(false),
            adapter: DualLineageAdapter {
                harness: harness.clone(),
                observed_roots: Mutex::new(Vec::new()),
                replacement,
                rootless_history,
            },
            pin,
            eval_pin,
            anchor: test_anchor(&harness),
        };

        let patch_ref = format!("artifact:sha256:{}@text/x-patch:10", "9".repeat(64));
        let inputs = json!({
            "metric": "p99_dispatch_us",
            "patch_ref": patch_ref,
        });
        let policy = json!({
            "allowed_metrics": ["p99_dispatch_us"],
        });
        let run = RunContext {
            run_id: "run-dual-lineage".into(),
            workflow: "dual_equal_digest_lineage".into(),
            repository: "acme/af-engine".into(),
            pin_digest: program.ir().ir_digest.clone(),
            inputs_digest: format!("sha256:{}", "0".repeat(64)),
            trust_digest: host.trust.digest().into(),
            trust_serial: host.trust.serial(),
            on_behalf_of: "principal:starter".into(),
            started_by: "principal:starter".into(),
        };
        let exec_run = program
            .execution_context(run, &inputs, &policy, &policy_exec)
            .unwrap();
        let mut store = Store::create(dir.path().join("dual-lineage.store")).unwrap();
        crate::approval::admit_local_actor(
            &mut store,
            exec_run.clone(),
            &host.trust,
            &BTreeSet::new(),
            1_700_000_000_000,
        )
        .unwrap();

        let outcome = program.execute(
            &mut store,
            &exec_run.run_id,
            &inputs,
            &policy,
            &policy_exec,
            &host,
        );
        if rootless_history {
            let effects = store.completed_run_effects(&exec_run.run_id).unwrap();
            let receipt = |frame: &str| {
                let (effect, result) = effects
                    .iter()
                    .find(|(effect, _)| effect.frame.as_str() == frame)
                    .unwrap();
                (
                    serde_json::from_slice::<Value>(&effect.consumer.args_jcs).unwrap(),
                    serde_json::from_slice::<Value>(result).unwrap(),
                )
            };
            let (args_b, eval_b) = receipt("fk1:eval_b0");
            assert!(args_b["business_args"].get("_root_suite_frame").is_none());
            assert_eq!(eval_b["is_improvement"], true);
            let (trial_b, _) = receipt("fk1:trial_b0");
            assert_eq!(trial_b["business_args"]["_root_suite_frame"], "fk1:suite_b");
            let (_, suite_a) = receipt("fk1:suite_a");
            let (_, suite_b) = receipt("fk1:suite_b");
            assert_eq!(suite_a["report_digest"], suite_b["report_digest"]);
            assert_ne!(suite_a["resolved_commit"], suite_b["resolved_commit"]);
            let expected = Outcome::Succeeded(json!({"a_score": 80, "b_score": 80}));
            assert_eq!(outcome.expect("suite A evaluates after suite B"), expected);
            let (args_a, eval_a) = receipt("fk1:eval_a0");
            assert_eq!(args_a["business_args"]["_root_suite_frame"], "fk1:suite_a");
            assert_eq!(eval_a["is_improvement"], true);
            assert_eq!(
                program
                    .execute(
                        &mut store,
                        &exec_run.run_id,
                        &inputs,
                        &policy,
                        &policy_exec,
                        &host,
                    )
                    .expect("replay signed trials and evaluations"),
                expected
            );
            return;
        }
        if let Some(collision_first) = collision_first {
            let observed = host.adapter.observed_roots.lock().unwrap();
            let expected_frames = if collision_first {
                ["fk1:trial_a_collision", "fk1:trial_a0"]
            } else {
                ["fk1:trial_a0", "fk1:trial_a_collision"]
            };
            for (attempt, frame) in observed.iter().zip(expected_frames) {
                assert_eq!(attempt.0, frame);
                assert_eq!(attempt.1.as_deref(), Some("fk1:suite_a"));
            }
            assert!(
                matches!(
                    outcome,
                    Err(Error::Invalid("ambiguous attested benchmark trial"))
                ),
                "equal signed trials must be refused before evaluation: {outcome:?}"
            );
            assert_eq!(observed.len(), 2);
            let effects = store.completed_run_effects(&exec_run.run_id).unwrap();
            assert_eq!(
                effects
                    .iter()
                    .filter(|(effect, _)| effect.consumer.op_id == RUN_PATCH)
                    .count(),
                2
            );
            assert!(
                effects
                    .iter()
                    .all(|(effect, _)| effect.consumer.op_id != EVALUATE_DELTA)
            );
            return;
        }
        if let Some((field, _)) = &host.adapter.replacement {
            assert!(
                matches!(
                    outcome,
                    Err(Error::Invalid(
                        "benchmark harness attestation verification failed"
                    ))
                ),
                "changing {field} after signing must invalidate admission: {outcome:?}"
            );
            return;
        }
        let outcome = outcome
            .expect("equal-digest dual suites with dotted refs must not be rejected as ambiguous");
        assert_eq!(
            outcome,
            Outcome::Succeeded(json!({
                "a_score": 60,
                "b_score": 65,
            }))
        );

        assert_eq!(
            program
                .execute(
                    &mut store,
                    &exec_run.run_id,
                    &inputs,
                    &policy,
                    &policy_exec,
                    &host,
                )
                .expect("replay admitted receipts"),
            outcome
        );
        let observed = host.adapter.observed_roots.lock().unwrap();
        assert_eq!(
            *observed,
            vec![
                ("fk1:trial_a0".into(), Some("fk1:suite_a".into())),
                ("fk1:trial_b0".into(), Some("fk1:suite_b".into())),
                (
                    "fk1:loop_res@0/trial_a_loop".into(),
                    Some("fk1:suite_a".into())
                ),
                (
                    "fk1:loop_res@0/trial_b_loop".into(),
                    Some("fk1:suite_b".into())
                ),
                (
                    "fk1:loop_res@1/trial_a_loop".into(),
                    Some("fk1:suite_a".into())
                ),
                (
                    "fk1:loop_res@1/trial_b_loop".into(),
                    Some("fk1:suite_b".into())
                ),
            ]
        );
    }
}
