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
        Command::Status(a) | Command::Wait(a) => (a.json, read(Some(&a.run_id))),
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
    Some(match result {
        Ok(document) => {
            if machine {
                println!("{document}");
            } else {
                println!(
                    "Verified AFactory execution · {} · {}\n{}",
                    document["job_id"], document["run_id"], document["outputs"]
                );
            }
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
                | "E_EXECUTION_FAILED"
                | "E_PROTECTED_ROUTE_UNAVAILABLE"
                | "E_INVALID_EXECUTION_PROOF"
                | "E_NOT_LIVE"
                | "E_SIZE_LIMIT"
                | "E_INVALID_TIME"
                | "E_UNAUTHORIZED_EFFECT" => error.message.as_str(),
                _ => "E_EXECUTION_AUTHORITY_UNAVAILABLE",
            };
            if matches!(
                code,
                "E_REQUIRED_WORK_MISSING"
                    | "E_INVALID_EXECUTION_PROOF"
                    | "E_SUBJECT_MISMATCH"
                    | "E_EXECUTION_FAILED"
            ) {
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

fn start(a: &Start) -> Result<Value> {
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

fn one_shot(a: &oneshot::RunArgs) -> Result<Value> {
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

fn launch(
    access: Access,
    source: Option<&Path>,
    input: Option<&Path>,
    signature: Option<&str>,
) -> Result<Value> {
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
    if !pin.program.ir().opcodes.iter().any(|op| {
        op.path == "$limits"
            && op.op == "limits"
            && op.operands["max_wall_ms"].as_u64().is_some_and(|ms| ms > 0)
    }) {
        return Err(refused(UNAVAILABLE));
    }
    for op in &pin.program.ir().opcodes {
        if matches!(op.op.as_str(), "monitor" | "decide" | "grant")
            || (op.op == "call"
                && (op.operands["harness"] != "afl-harness@1"
                    || op.operands["operation"] != "@std/agent@1.run@1"
                    || op.operands["read_only"] != true
                    || op.operands["tools"]
                        .as_array()
                        .is_some_and(|tools| !tools.is_empty())
                    || !op.operands["workspace_access"].is_null()
                    || !op.operands["memory"].is_null()
                    || op.operands["timing"]["retries"].as_u64() != Some(0)
                    || !op.operands["placement"].is_null()
                    || !op.operands["grant"].is_null()))
        {
            return Err(refused(UNAVAILABLE));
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
    execution::BoundExecution::bind(&state, &mut context, &pin, &host)?;
    let binding =
        execution::BoundExecution::open(&state, &context)?.ok_or_else(|| refused(MISSING))?;
    // One missing adapter must block the complete panel before its first call.
    for op in pin.program.ir().opcodes.iter().filter(|op| op.op == "call") {
        let alias = provider::alias(&op.operands["args"]["provider"])
            .ok_or_else(|| refused(UNAVAILABLE))?;
        if !binding.policy().providers.contains_key(alias)
            || !pin.environment.provider(alias).is_some_and(|p| {
                matches!(
                    p.budget_enforcement,
                    crate::lang::config::BudgetEnforcement::Hard
                )
            })
        {
            return Err(refused(UNAVAILABLE));
        }
    }
    access
        .matches_policy(binding.policy(), &pin.program.ir().outputs)
        .map_err(refused)?;
    access.claim(&context.run_id).map_err(refused)?;
    let mut store = state.store(true)?;
    state.put("inputs", &inputs.id, inputs.bytes.as_bytes())?;
    // The service's host identity authenticates the Store row. The independent
    // consumed job, checked above and at each effect, authorizes the operation.
    approval::admit_local_actor(
        &mut store,
        context.clone(),
        &pin.trust,
        &host.revoked_principals,
        now()?,
    )
    .map_err(refused)?;
    access.check_run(&context.run_id).map_err(refused)?;
    let status = advance(
        &state, &mut store, &context, &pin, &inputs, &host, None, None,
    )?;
    if status.status != "succeeded" {
        return Err(refused("E_EXECUTION_FAILED"));
    }
    finish_committed(&access, &store, &context)
}

// No reducer entry here. A lost signing acknowledgement cannot launch a
// second call. A missing terminal or a failed run never becomes a success.
fn recover(run: &str) -> Result<Value> {
    let access = managed::runner().map_err(refused)?;
    access.check_run(run).map_err(refused)?;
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
    finish_committed(&access, &store, &context)
}

fn finish_committed(access: &Access, store: &Store, context: &RunContext) -> Result<Value> {
    let id = &context.run_id;
    access.check_run(id).map_err(refused)?;
    if context.pin_digest != access.job.pin_digest
        || context.inputs_digest != access.job.inputs_digest
        || context.repository != access.job.repository
        || context.workflow != access.job.entrypoint
    {
        return Err(refused(MISMATCH));
    }
    let bytes = store
        .checkpoint(id, &terminal_frame())
        .map_err(refused)?
        .ok_or_else(|| refused("E_PROOF_PENDING"))?;
    let TerminalOutcome::Succeeded { outputs } = decode_terminal(&bytes, id, &context.pin_digest)?
    else {
        return Err(refused("E_EXECUTION_FAILED"));
    };
    let result = af_contracts::canonical_json::canonicalize(&outputs).map_err(refused)?;
    match access.read_artifacts() {
        Ok((_, stored)) if stored != result => return Err(refused(MISMATCH)),
        Ok(_) => (),
        Err("E_PROOF_PENDING") => access.seal(store, id, &result).map_err(refused)?,
        Err(code) => return Err(refused(code)),
    }
    verified(access, Some(id))
}

fn read(id: Option<&str>) -> Result<Value> {
    verified(&managed::active().map_err(refused)?, id)
}

fn verified(access: &Access, id: Option<&str>) -> Result<Value> {
    let (run_id, outputs) = access.verified_result(id).map_err(refused)?;
    Ok(
        json!({"schema":"afl/verified-result@1","status":"succeeded","mode":"live",
        "job_id":access.job.job_id,"run_id":run_id,"pin_digest":access.job.pin_digest,
        "entrypoint":access.job.entrypoint,
        "source_digest":access.job.source_digest,"inputs_digest":access.job.inputs_digest,
        "execution_verified":true,"requirements_met":true,"publish":false,"outputs":outputs}),
    )
}
