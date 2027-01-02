//! Managed hosts never fall back to the interactive, local actor or replay
//! routes. The service controls its Store and pinned paths. Only a committed
//! native success can be sealed. All reads verify again before rendering.
use super::*;
use crate::lang::{
    Command,
    managed::{self, Access},
};

const UNAVAILABLE: &str = "E_PROTECTED_ROUTE_UNAVAILABLE";
const MISMATCH: &str = "E_SUBJECT_MISMATCH";
const MISSING: &str = "E_ADMISSION_REQUIRED";

pub(in crate::lang) fn dispatch(command: &Command) -> Option<i32> {
    let (machine, result) = match command {
        Command::Start(a) => (a.json, start(a)),
        Command::Run(a) => (a.json, one_shot(a)),
        Command::Status(a) if a.revise_state => (a.run.json, Err(refused(UNAVAILABLE))),
        Command::Status(a) => (a.run.json, read(Some(&a.run.run_id))),
        Command::Wait(a) => (a.json, read(Some(&a.run_id))),
        // Host diagnostics inspect caller-selected paths and local repositories.
        Command::Doctor(a) => (a.json, Err(refused(UNAVAILABLE))),
        // These commands inspect unverified Store data, outside the result receipt.
        Command::Artifact { command } => (
            match command {
                ArtifactCommand::List(a) => a.json,
                ArtifactCommand::Export(a) => a.json,
            },
            Err(refused(UNAVAILABLE)),
        ),
        Command::Watch(a) if a.store.is_none() => (a.json || a.jsonl, read(Some(&a.run_id))),
        Command::Trace(a) if a.step.is_none() && (a.latest || a.run_id.is_some()) => {
            (a.json, read(a.run_id.as_deref()))
        }
        Command::Resume(a) if !a.allow_unsafe_local_trust => (a.run.json, recover(&a.run.run_id)),
        Command::Trace(a) => (a.json, Err(refused(UNAVAILABLE))),
        Command::Watch(a) => (a.json || a.jsonl, Err(refused(UNAVAILABLE))),
        Command::Resume(a) => (a.run.json, Err(refused(UNAVAILABLE))),
        Command::Decide(a) => (a.run.json, Err(refused(UNAVAILABLE))),
        Command::Restart(a) => (a.json, Err(refused(UNAVAILABLE))),
        Command::TrustDevInit(a) => (a.json, Err(refused(UNAVAILABLE))),
        Command::AuthChallenge(a) => (a.json, Err(refused(UNAVAILABLE))),
        Command::Worker(_) | Command::OpenPr(_) | Command::Merge(_) => {
            return Some(managed::blocked(UNAVAILABLE, false));
        }
        // Offline authoring, pinning and simulation convey no execution rights.
        Command::Init(_)
        | Command::Pkg { .. }
        | Command::Validate(_)
        | Command::Check(_)
        | Command::Compile(_)
        | Command::Test(_)
        | Command::Dev { .. }
        | Command::Explain { .. }
        | Command::Help { .. }
        | Command::Pin(_)
        | Command::TrustPreimage { .. }
        | Command::ProviderInfo(_)
        | Command::RunReport { .. }
        | Command::Execution { .. } => return None,
    };
    Some(match result.and_then(|reply| reply.render(machine)) {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(error) => {
            let code = match error.message.as_str() {
                "E_OWNER_DENIED"
                | "E_STALE_ADMISSION"
                | "E_ADMISSION_REQUIRED"
                | "E_INVALID_ADMISSION"
                | "E_ADMISSION_USED"
                | "E_PROOF_PENDING"
                | "E_REQUIRED_WORK_MISSING"
                | "E_SUBJECT_MISMATCH"
                | "E_ADMISSION_EXPIRED"
                | "E_INCOMPLETE_EXECUTION"
                | "E_UNCERTAIN_DISPATCH"
                | "E_EXECUTION_FAILED"
                | "E_PROTECTED_ROUTE_UNAVAILABLE"
                | "E_INVALID_EXECUTION_PROOF"
                | "E_NOT_LIVE"
                | "E_SIZE_LIMIT"
                | "E_INVALID_TIME"
                | "E_UNAUTHORIZED_EFFECT" => error.message.as_str(),
                _ => "E_EXECUTION_AUTHORITY_UNAVAILABLE",
            };
            if code == "E_REQUIRED_WORK_MISSING" || crate::lang::execution::rejected_evidence(code)
            {
                if machine {
                    println!(
                        "{}",
                        json!({"state":"rejected","code":code,"publish":false})
                    );
                } else {
                    eprintln!("AFactory result rejected ({code}).");
                }
                1
            } else {
                managed::blocked(code, machine)
            }
        }
    })
}

struct Prepared {
    access: Access,
    run_id: String,
    document: Value,
}

impl Prepared {
    fn render(self, machine: bool) -> Result<String> {
        let Self {
            access,
            run_id,
            document,
        } = self;
        let line = if machine {
            document.to_string()
        } else {
            format!(
                "Verified AFactory execution · {} · {}\n{}",
                document["job_id"], document["run_id"], document["outputs"]
            )
        };
        drop(document);
        // Commit the completed response to the caller here. Never keep the
        // controller waiting on an unbounded stdout write.
        let _guard = access.result_release(&run_id).map_err(refused)?;
        Ok(line)
    }
}

fn start(a: &Start) -> Result<Prepared> {
    let access = managed::runner().map_err(refused)?;
    if a.allow_unsafe_local_trust
        || a.requester_nonce.is_some()
        || a.on_behalf_of.is_some()
        || a.requester_signature.is_some()
    {
        return Err(refused(UNAVAILABLE));
    }
    if access.job.pin_digest != a.pin || a.job.as_ref().is_some_and(|id| id != &access.job.job_id) {
        return Err(refused(MISMATCH));
    }
    launch(access, None, Some(&a.inputs), a.inputs_signature.as_deref())
}

fn one_shot(a: &oneshot::RunArgs) -> Result<Prepared> {
    let access = managed::runner().map_err(refused)?;
    if a.job.as_ref().is_some_and(|id| id != &access.job.job_id) {
        return Err(refused(MISMATCH));
    }
    if a.env.is_some()
        || a.trust.is_some()
        || a.policy.is_some()
        || a.repo.is_some()
        || a.workspace.is_some()
        || a.grant.is_some()
        || a.approve_once
        || a.tokens.is_some()
        || a.out.is_some()
        || !a.inline_inputs.is_empty()
        || !a.input_files.is_empty()
    {
        return Err(refused(UNAVAILABLE));
    }
    launch(access, Some(&a.file), a.inputs.as_deref(), None)
}

pub(super) fn supports_call(op: &afl_ir::Opcode) -> bool {
    let args = &op.operands;
    op.op == "call"
        && args["harness"] == "afl-harness@1"
        && args["operation"] == "@std/agent@1.run@1"
        && args["args"]["context"]["expression"]["ref"].is_string()
        && args["read_only"] == true
        && args["tools"].as_array().is_some_and(Vec::is_empty)
        && args["accepts"].as_array().is_some_and(Vec::is_empty)
        && args["workspace_access"].is_null()
        && args["filesystem_access"].is_null()
        && args["memory"].is_null()
        && args["timing"]["retries"].as_u64() == Some(0)
        && args["placement"].is_null()
        && args["grant"].is_null()
}

pub(super) fn supports_resolved_context(context: &Value) -> bool {
    context["mounts"].as_object().is_some_and(|m| m.is_empty())
        && context["filesystem"].is_null()
        && context["include"]
            .as_array()
            .is_some_and(|entries| entries.iter().all(Value::is_string))
        && context["max_tokens"].as_u64().is_some_and(|n| n > 0)
}

pub(super) fn checked_context(op: &afl_ir::Opcode) -> Option<(u64, bool)> {
    let args = &op.operands;
    if !args["filesystem"].is_null()
        || !args["mounts"]["expression"]["record"]
            .as_object()
            .is_some_and(|entries| entries.is_empty())
    {
        return None;
    }
    let include = args["include"].as_array()?;
    if !include
        .iter()
        .all(|entry| entry["ty"]["kind"] == "scalar" && entry["ty"]["value"] == "Text")
    {
        return None;
    }
    Some((
        args["max_tokens"].as_u64().filter(|n| *n > 0)?,
        !include.is_empty(),
    ))
}

// Keep the shared supervisor lock through the actual publication or write.
// Both documents must still be the versions checked after all blocking reads.
pub(super) fn checked_release(
    access: &Access,
    context: &RunContext,
    trust: &VerifiedTrust,
) -> approval::Result<fs::File> {
    checked_release_at(access, context, trust, "release-read")
}

pub(super) fn checked_release_at(
    access: &Access,
    context: &RunContext,
    trust: &VerifiedTrust,
    _point: &'static str,
) -> approval::Result<fs::File> {
    let lock = access.release_guard().map_err(approval::Error::Trust)?;
    let generation = host::Host::generation().map_err(|_| approval::Error::Trust(MISSING))?;
    let revoked = host::Host::live_revocations().map_err(|_| approval::Error::Trust(MISSING))?;
    access
        .check_run(&context.run_id)
        .map_err(approval::Error::Trust)?;
    #[cfg(test)]
    tests::protected_cases::change_authority_at(_point);
    if host::Host::generation().map_err(|_| approval::Error::Trust(MISSING))? != generation {
        // A new valid revocation and a temporarily unreadable policy are
        // different outcomes. Neither permits release on this attempt.
        let current =
            host::Host::live_revocations().map_err(|_| approval::Error::Trust(MISSING))?;
        if approval::check_run(
            context,
            trust,
            &current,
            now().map_err(|_| approval::Error::Expired)?,
        )
        .is_ok()
        {
            return Err(approval::Error::Trust(MISSING));
        }
        return Err(approval::Error::Trust("E_OWNER_DENIED"));
    }
    access.check_generation().map_err(approval::Error::Trust)?;
    approval::check_run(
        context,
        trust,
        &revoked,
        now().map_err(|_| approval::Error::Expired)?,
    )
    .map_err(|_| approval::Error::Trust("E_OWNER_DENIED"))?;
    Ok(lock)
}

fn launch(
    access: Access,
    source: Option<&Path>,
    input: Option<&Path>,
    signature: Option<&str>,
) -> Result<Prepared> {
    let state = State(access.state_dir().map_err(refused)?);
    let mut host = host::Host::load()?;
    if host.cluster.is_some() || host.execution.is_none() {
        return Err(refused(UNAVAILABLE));
    }
    let job = &access.job;
    let pin = LoadedPin::reopen(&state, &job.pin_digest, &host, false)?;
    if pin.unsafe_local
        || job.entrypoint != pin.program.ir().workflow_id
        || job.source_digest != pin.pin.source_digest
        || job.closure_digest != pin.pin.closure_digest
        || job.ir_digest != pin.pin.ir_digest
        || source.is_some_and(|file| fs::canonicalize(file).ok().as_ref() != Some(&pin.pin.source))
    {
        return Err(refused(MISMATCH));
    }
    // Reject unsupported effects up front. The runtime repeats the check on
    // the resolved call and checks its complete, durable argument binding.
    let limits = &pin
        .program
        .ir()
        .opcodes
        .iter()
        .find(|op| {
            op.path == "$limits"
                && op.op == "limits"
                && op.operands["max_wall_ms"].as_u64().is_some_and(|ms| ms > 0)
        })
        .ok_or_else(|| refused(UNAVAILABLE))?
        .operands;
    let mut contexts = BTreeMap::new();
    for op in pin
        .program
        .ir()
        .opcodes
        .iter()
        .filter(|op| op.op == "context")
    {
        contexts.insert(
            op.path.as_str(),
            checked_context(op).ok_or_else(|| refused(UNAVAILABLE))?,
        );
    }
    for op in &pin.program.ir().opcodes {
        if matches!(
            op.op.as_str(),
            "monitor" | "decide" | "grant" | "memory" | "obligation"
        ) || (op.op == "call" && !supports_call(op))
        {
            return Err(refused(UNAVAILABLE));
        }
        if op.op == "call" {
            let alias = provider::alias(&op.operands["args"]["provider"])
                .ok_or_else(|| refused(UNAVAILABLE))?;
            let (tokens, has_messages) = op.operands["args"]["context"]["expression"]["ref"]
                .as_str()
                .and_then(|path| contexts.get(path))
                .copied()
                .ok_or_else(|| refused(UNAVAILABLE))?;
            if !has_messages
                && op.operands["args"].get("role").is_none()
                && op.operands["args"].get("input").is_none()
            {
                return Err(refused(UNAVAILABLE));
            }
            let operation = op.operands["operation"]
                .as_str()
                .ok_or_else(|| refused(UNAVAILABLE))?;
            if !pin
                .trust
                .allows_workflow_operation(&job.entrypoint, &job.repository, operation)
                .unwrap_or(false)
                || pin.trust.check_execution_operation(operation).is_err()
            {
                return Err(refused("E_OWNER_DENIED"));
            }
            // A cost ceiling alone does not establish observed provider usage.
            // Refuse an incapable route before reading inputs or spending the job.
            let eligible = host
                .execution
                .as_ref()
                .and_then(|config| config.provider_config(alias))
                .zip(pin.environment.provider(alias))
                .is_some_and(|(route, p)| {
                    route.supports_managed(p) && route.supports_context_budget(tokens)
                });
            if !eligible {
                return Err(refused(UNAVAILABLE));
            }
        }
    }
    access.recheck().map_err(refused)?;
    let inputs = Inputs::parse(match input {
        Some(path) if path != Path::new("-") => read_text(path)?,
        Some(_) => return Err(refused(UNAVAILABLE)),
        None => "{}".to_string(),
    })?;
    let canonical = af_contracts::canonical_json::canonicalize(&inputs.values).map_err(refused)?;
    if inputs.id != job.inputs_digest
        || inputs
            .bytes
            .strip_suffix('\n')
            .unwrap_or(&inputs.bytes)
            .as_bytes()
            != canonical
    {
        return Err(refused(MISMATCH));
    }
    let mut context = pin.context(&job.pin_digest, &inputs, &host, None)?;
    if context.repository != job.repository {
        return Err(refused(MISMATCH));
    }
    // The independently provisioned job authenticates the exact input bytes
    // above. Its authority is rechecked at claim. The ordinary host's
    // require_inputs_signature rule needs no extra user action on this path,
    // but a supplied principal proof must still be valid.
    if let Some(signature) = signature {
        pin.trust
            .verify_principal(
                &Proof {
                    signer: context.on_behalf_of.clone(),
                    signature: signature.into(),
                },
                inputs.bytes.as_bytes(),
            )
            .map_err(refused)?;
    }
    approval::check_run(&context, &pin.trust, &host.revoked_principals, now()?).map_err(refused)?;
    host.managed = Some(access.clone());
    let binding = execution::BoundExecution::prepare(&state, &mut context, &pin, &host, None)?
        .ok_or_else(|| refused(MISSING))?;
    let mut required: BTreeMap<_, _> = job
        .required_effects
        .iter()
        .map(|r| (r.frame.as_str(), r))
        .collect();
    let mut routes = BTreeMap::new();
    // One missing adapter must block the complete panel before its first call.
    for op in pin.program.ir().opcodes.iter().filter(|op| op.op == "call") {
        let alias = provider::alias(&op.operands["args"]["provider"])
            .ok_or_else(|| refused(UNAVAILABLE))?;
        let policy = binding.policy();
        let provider = policy
            .providers
            .get(alias)
            .ok_or_else(|| refused(UNAVAILABLE))?;
        let cost = limits["max_cost_usd"]
            .as_u64()
            .unwrap_or(u64::MAX)
            .saturating_mul(1_000_000);
        if !limits["max_cost_usd_expr"].is_null()
            || provider.ceiling.tokens > policy.run_ceiling.tokens
            || provider.ceiling.cost_microusd > policy.run_ceiling.cost_microusd.min(cost)
        {
            return Err(refused(UNAVAILABLE));
        }
        let route = host
            .execution
            .as_ref()
            .and_then(|config| config.provider_config(alias))
            .ok_or_else(|| refused(UNAVAILABLE))?;
        let (arguments, request) = pin
            .program
            .fixed_provider_request(
                &op.path,
                AdmittedExecution {
                    run: &context,
                    inputs: &inputs.values,
                    policy: &pin.policy,
                    env: &pin.env,
                    execution: policy,
                },
            )
            .map_err(|_| refused(UNAVAILABLE))?;
        if required.remove(request.frame.as_str()) != Some(&request) {
            return Err(refused(MISMATCH));
        }
        route
            .check_fixed_request(alias, arguments, &op.operands["result_type"])
            .map_err(|_| refused(UNAVAILABLE))?;
        routes.insert(alias, route);
    }
    if !required.is_empty() {
        return Err(refused(MISMATCH));
    }
    access
        .matches_policy(binding.policy(), &pin.program.ir().outputs)
        .map_err(refused)?;
    for route in routes.values() {
        route
            .check_managed_confinement()
            .map_err(|_| refused(UNAVAILABLE))?;
    }
    // Open every local prerequisite now. A missing credential or adapter
    // must be repairable without asking for another one-use job.
    host.revoked_principals = host.current_revocations()?;
    let runtime = binding.runtime(&state, &host, &pin, &context, None)?;
    #[cfg(test)]
    tests::protected_cases::change_provider_after_preflight();
    approval::check_run(&context, &pin.trust, &host.revoked_principals, now()?).map_err(refused)?;
    let _launch_owner = access
        .claim(&context.run_id, || {
            #[cfg(test)]
            tests::protected_cases::change_authority_at("claim-writer");
            let revoked = host.current_revocations().map_err(|_| MISSING)?;
            approval::check_run(&context, &pin.trust, &revoked, now().map_err(|_| MISSING)?)
                .map_err(|_| "E_OWNER_DENIED")
        })
        .map_err(refused)?;
    let mut store = state.store(true)?;
    // The Store may block on initialization. Recheck both the principal and
    // the live service claim at each boundary after a potentially slow write.
    #[cfg(test)]
    tests::protected_cases::change_authority_at("store");
    let check = || checked_release(&access, &context, &pin.trust);
    let deny = |err| match err {
        approval::Error::Trust(code) => refused(code),
        other => refused(other),
    };
    check().map_err(deny)?;
    state.put_checked("inputs", &inputs.id, inputs.bytes.as_bytes(), || {
        #[cfg(test)]
        tests::protected_cases::change_authority_at("input-sync");
        check().map_err(deny)
    })?;
    #[cfg(test)]
    tests::protected_cases::change_authority_at("inputs");
    check().map_err(deny)?;
    // The service's host identity authenticates the Store row. The independent
    // consumed job, checked above and at each effect, authorizes the operation.
    approval::admit_local_actor_checked(
        &mut store,
        context.clone(),
        &pin.trust,
        &host.revoked_principals,
        now()?,
        || {
            #[cfg(test)]
            tests::protected_cases::change_authority_at("actor-writer");
            check()
        },
    )
    .map_err(deny)?;
    binding.persist(&state, &context, || check().map_err(deny))?;
    check().map_err(deny)?;
    #[cfg(test)]
    tests::protected_cases::before_reducer();
    advance_prepared(
        &state,
        &mut store,
        &context,
        &pin,
        &inputs,
        &host,
        None,
        None,
        Some((&binding, runtime)),
    )?;
    check().map_err(deny)?;
    finish_committed(access, &store, &context)
}

// No reducer entry here. A lost signing acknowledgement cannot launch a
// second call. A missing terminal or a failed run never becomes a success.
fn recover(run: &str) -> Result<Prepared> {
    let access = managed::runner().map_err(refused)?;
    // Probe before opening any Store snapshot. A blocked owner can still
    // commit a result. An exited owner can never reacquire this spent claim.
    if access.launch_active(run).map_err(refused)? {
        return Err(refused("E_PROOF_PENDING"));
    }
    match stopped_completion(&access, run)? {
        ManagedCompletion::Blocked => return Err(refused(MISSING)),
        ManagedCompletion::Rejected(reason) => {
            access.record_failure(run, reason).map_err(refused)?;
            return Err(refused(reason.code()));
        }
        ManagedCompletion::Pending | ManagedCompletion::Ready(_) => {}
    }
    let state = State(access.state_dir().map_err(refused)?);
    let mut store = state.store(false)?;
    let host = host::Host::load()?;
    if host.cluster.is_some() || host.execution.is_none() {
        return Err(refused(UNAVAILABLE));
    }
    let (context, pin) = load_run_pin(&state, &mut store, run, &host, false, false)?;
    approval::check_run(&context, &pin.trust, &host.revoked_principals, now()?).map_err(refused)?;
    let binding =
        execution::BoundExecution::open(&state, &context)?.ok_or_else(|| refused(MISSING))?;
    access
        .matches_policy(binding.policy(), &pin.program.ir().outputs)
        .map_err(refused)?;
    finish_committed(access, &store, &context)
}

fn finish_committed(access: Access, store: &Store, context: &RunContext) -> Result<Prepared> {
    let id = &context.run_id;
    access.check_run(id).map_err(refused)?;
    if context.pin_digest != access.job.pin_digest
        || context.inputs_digest != access.job.inputs_digest
        || context.repository != access.job.repository
        || context.workflow != access.job.entrypoint
    {
        return Err(refused(MISMATCH));
    }
    let seal = match managed_completion(&access, store, id)? {
        ManagedCompletion::Blocked => return Err(refused(MISSING)),
        ManagedCompletion::Rejected(reason) => {
            access.record_failure(id, reason).map_err(refused)?;
            return Err(refused(reason.code()));
        }
        ManagedCompletion::Pending => return Err(refused("E_PROOF_PENDING")),
        ManagedCompletion::Ready(seal) => seal,
    };
    match access.read_artifacts_for(Some(id)) {
        Ok(stored) if stored.result != seal.result => return Err(refused(MISMATCH)),
        Ok(_) => (),
        Err("E_PROOF_PENDING") => access.seal(id, &seal).map_err(refused)?,
        Err(code) => return Err(refused(code)),
    }
    verified(access, Some(id))
}

fn read(id: Option<&str>) -> Result<Prepared> {
    verified(managed::active().map_err(refused)?, id)
}

fn verified(access: Access, id: Option<&str>) -> Result<Prepared> {
    let (run_id, outputs) = access.verified_result(id).map_err(refused)?;
    let mut document = json!({"schema":"afl/verified-result@1","status":"succeeded","mode":"live",
        "job_id":access.job.job_id,"run_id":run_id,"pin_digest":access.job.pin_digest,
        "entrypoint":access.job.entrypoint,
        "source_digest":access.job.source_digest,"inputs_digest":access.job.inputs_digest,
        "execution_verified":true,"requirements_met":true,"publish":false});
    document["outputs"] = outputs;
    Ok(Prepared {
        access,
        run_id,
        document,
    })
}
