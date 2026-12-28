use std::path::{Path, PathBuf};

use afl_engine::{
    approval::{self, RunContext},
    migration::{
        CutoverCommitResult, CutoverRequest, ExpectedFence, MigrationError, RecoveryAction,
        TargetRunAdmission, VerificationInput, abort_cutover, abort_unlaunched_cutover,
        begin_cutover, begin_inferred_cutover, commit_cutover, enter_reconciling,
        infer_restart_step, recover_migration, verify_committed_migration, verify_migration,
    },
    reducer::{
        SourceExecution, execution::ExecutionPolicy, is_teardown_failure_frame,
        reconcile_cutover_effects,
    },
    storage::{CutoverState, Error as StoreError, MigrationRecord, RunFenceStatus, Store},
};
use clap::Args;
use serde_json::{Value, json};

use super::{
    LoadedPin, Pin, Result, State, digest, emit, execution::BoundExecution, finish, host,
    load_run_pin, now, read_text, refused, run_inputs,
};

#[derive(Debug, Args)]
pub(crate) struct Restart {
    /// Source run ID (when omitted, `--from` supplies the source run ID)
    pub(super) run_id: Option<String>,
    /// New workflow pin digest (or path to a pin JSON file)
    #[arg(long)]
    pub(super) pin: String,
    /// Step path to restart from (when `<run_id>` is given) or source run ID (when `<run_id>` is omitted)
    #[arg(long)]
    pub(super) from: String,
    /// Optional step path to restart from when `--from` specifies the source run ID
    #[arg(long)]
    pub(super) step: Option<String>,
    /// Optional explicit path to the AFL Store database
    #[arg(long)]
    pub(super) store: Option<PathBuf>,
    /// Verify migration compatibility without mutating the Store or committing cutover
    #[arg(long)]
    pub(super) dry_run: bool,
    /// Allow development trust when enabled by host policy
    #[arg(long)]
    pub(super) allow_unsafe_local_trust: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(super) json: bool,
}

pub(super) fn run(args: &Restart) -> i32 {
    let subject = args.run_id.as_deref().unwrap_or(&args.from);
    finish("restart", subject, args.json, execute(args))
}

fn load_target_pin(
    state: &State,
    pin_arg: &str,
    host: &host::Host,
    allow_unsafe: bool,
) -> Result<(String, LoadedPin)> {
    if pin_arg.starts_with("sha256:") {
        let loaded = LoadedPin::reopen(state, pin_arg, host, allow_unsafe)?;
        return Ok((pin_arg.to_string(), loaded));
    }

    let path = Path::new(pin_arg);
    let raw = read_text(path)?;
    let parsed: Value = serde_json::from_str(&raw).map_err(refused)?;
    if let Some(pin_digest) = parsed.get("pin_digest").and_then(Value::as_str)
        && pin_digest.starts_with("sha256:")
    {
        let loaded = LoadedPin::reopen(state, pin_digest, host, allow_unsafe)?;
        return Ok((pin_digest.to_string(), loaded));
    }
    let pin: Pin = serde_json::from_value(parsed).map_err(refused)?;
    let encoded = serde_json::to_vec(&pin).map_err(refused)?;
    let pin_digest = digest(&encoded);
    let loaded = LoadedPin::load(
        pin.source.clone(),
        pin.env.clone(),
        pin.trust.clone(),
        pin.policy.clone(),
        Some(&pin.closure_digest),
        |trust| host.verify(trust, allow_unsafe, now()?),
    )
    .map_err(|err| refused(err.message))?;
    if loaded.pin != pin {
        return Err(refused(
            "source, closure, environment, trust or policy differs from the pin file",
        ));
    }
    state.put("pin", &pin_digest, &encoded)?;
    Ok((pin_digest, loaded))
}

fn random_id(prefix: &str) -> Result<String> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(refused)?;
    Ok(format!("{prefix}-{}", af_contracts::hex::encode(&random)))
}

fn authenticated_source<'a>(
    run: &'a RunContext,
    inputs: &'a Value,
    policy: &'a Value,
    env: &'a Value,
    owners: &'a afl_ir::OwnerGroups,
    inputs_bytes: &'a [u8],
    execution: Option<&'a ExecutionPolicy>,
) -> SourceExecution<'a> {
    let mut source =
        SourceExecution::bindings_only(run, inputs, policy, env, owners, Some(inputs_bytes));
    if let Some(execution) = execution {
        source.binding.execution = execution;
    }
    source
}

fn preview_restart<'a>(
    args: &Restart,
    store: &Store,
    explicit_step: Option<&str>,
    input: VerificationInput<'a>,
) -> Result<Option<VerificationInput<'a>>> {
    if !args.dry_run {
        return Ok(Some(input));
    }
    let inferred_step;
    let from_step = if let Some(step) = explicit_step {
        step
    } else {
        inferred_step = infer_restart_step(store, input.source_run_id, input.old_ir, input.new_ir)
            .map_err(refused)?;
        &inferred_step
    };
    let input = VerificationInput { from_step, ..input };
    let target_run_id = random_id("run")?;
    let report = input
        .verify_for_target(store, &target_run_id)
        .map_err(refused)?;
    let document = json!({
        "schema": "afl/migration@1",
        "dry_run": true,
        "compatible": true,
        "verification": report,
    });
    emit(
        args.json,
        &document,
        &format!(
            "Compatible live migration: {} -> {} from `{from_step}` ({} prefix checkpoints, {} inherited paid keys)",
            input.source_run_id,
            input.new_pin_digest,
            report.prefix_checkpoints_to_copy.len(),
            report.inherited_paid_key_count,
        ),
    )?;
    Ok(None)
}

fn execute(args: &Restart) -> Result<()> {
    execute_in(args, State::locate(false)?)
}

fn execute_in(args: &Restart, state: State) -> Result<()> {
    let (source_run_id, explicit_step) = match args.run_id.as_deref() {
        Some(run_id) => (run_id, Some(args.from.as_str())),
        None => (args.from.as_str(), args.step.as_deref()),
    };

    let mut store = match &args.store {
        Some(path) => Store::open(path).map_err(refused)?,
        None => state.store(false)?,
    };
    if store.run(source_run_id).map_err(refused)?.is_none() {
        return Err(refused("run was not found"));
    }
    if store
        .list_checkpoints(source_run_id)
        .map_err(refused)?
        .iter()
        .any(|(frame, _)| is_teardown_failure_frame(frame))
    {
        return Err(refused(MigrationError::InvalidCheckpointLineage(
            "source has a recorded teardown failure".into(),
        )));
    }
    let host = host::Host::load()?;
    let (new_pin_digest, new_pin) =
        load_target_pin(&state, &args.pin, &host, args.allow_unsafe_local_trust)?;

    // Refuse a different cutover before the clock of the source run is recorded.
    let source = approval::recorded_run(&store, source_run_id).map_err(refused)?;
    let recorded = if args.dry_run {
        None
    } else {
        match store.run_fence_status(source_run_id).map_err(refused)? {
            RunFenceStatus::Unfenced => None,
            RunFenceStatus::CutoverActive { migration_id, .. }
            | RunFenceStatus::Migrated { migration_id, .. } => Some(
                store
                    .migration(&migration_id)
                    .map_err(refused)?
                    .ok_or_else(|| refused("missing recorded migration"))?,
            ),
        }
    };
    if let Some(record) = &recorded
        && (record.old_pin_digest != source.pin_digest
            || record.new_pin_digest != new_pin_digest
            || explicit_step.is_some_and(|step| step != record.from_step))
    {
        return Err(refused(
            "requested pin or step differs from the recorded migration",
        ));
    }

    let (old_context, old_pin) = load_run_pin(
        &state,
        &mut store,
        source_run_id,
        &host,
        args.allow_unsafe_local_trust,
        !args.dry_run,
    )?;
    let inputs = run_inputs(&state, &old_context)?;
    new_pin
        .program
        .validate_bindings(&inputs.values, &new_pin.policy, &new_pin.env)
        .map_err(refused)?;

    let source_execution = BoundExecution::open(&state, &old_context)?;
    let old_pin_bytes = state.get("pin", &old_context.pin_digest)?;
    let new_pin_bytes = state.get("pin", &new_pin_digest)?;
    let source = authenticated_source(
        &old_context,
        &inputs.values,
        &old_pin.policy,
        &old_pin.env,
        old_pin.trust.owners(),
        inputs.bytes.as_bytes(),
        source_execution.as_ref().map(BoundExecution::policy),
    );
    let verification_input = VerificationInput {
        source_run_id,
        old_pin_digest: &old_context.pin_digest,
        new_pin_digest: &new_pin_digest,
        old_ir: old_pin.program.ir(),
        old_pin_bytes: old_pin_bytes.as_bytes(),
        source_execution: Some(source),
        new_ir: new_pin.program.ir(),
        new_pin_bytes: new_pin_bytes.as_bytes(),
        from_step: "",
        active_fence: None,
    };

    let Some(verification_input) =
        preview_restart(args, &store, explicit_step, verification_input)?
    else {
        return Ok(());
    };

    let restart_actor = host.actor(new_pin.unsafe_local)?;
    if !new_pin.trust.known(&restart_actor) || host.revoked_principals.contains(&restart_actor) {
        return Err(refused("unresolved or revoked restart actor"));
    }
    let target_context = |run_id| -> Result<RunContext> {
        let workflow = new_pin.program.ir().workflow_id.clone();
        let repository = new_pin
            .trust
            .repository(&workflow, inputs.values["repo"].as_str())
            .map_err(refused)?;
        Ok(RunContext {
            pin_digest: new_pin_digest.clone(),
            trust_digest: new_pin.trust.digest().into(),
            trust_serial: new_pin.trust.serial(),
            workflow,
            run_id,
            repository,
            inputs_digest: old_context.inputs_digest.clone(),
            on_behalf_of: old_context.on_behalf_of.clone(),
            started_by: old_context.started_by.clone(),
        })
    };
    let prepare_target = |target: RunContext, timestamp| -> Result<TargetRunAdmission<'_>> {
        let run_id = target.run_id.clone();
        let (header, nonce, proof) = approval::prepare_migrated_local_actor(
            target,
            &new_pin.trust,
            &host.revoked_principals,
            timestamp,
        )
        .map_err(refused)?;
        Ok(TargetRunAdmission {
            run_id,
            header,
            challenge: Some((nonce, proof)),
            authority: Some(approval::Admission {
                trust: &new_pin.trust,
                revoked: &host.revoked_principals,
                now_ms: timestamp,
            }),
        })
    };
    let owner = format!("cli-restart:{restart_actor}:{}", random_id("op")?);
    let record = if let Some(record) = recorded {
        match recover_migration(&mut store, &record.migration_id, &owner, now()?)
            .map_err(refused)?
        {
            RecoveryAction::ResumeCutoverPending(record)
            | RecoveryAction::ResumeReconciling(record)
            | RecoveryAction::AlreadyCommitted(record) => record,
            RecoveryAction::AlreadyAborted(record) => {
                return Err(refused(
                    record
                        .abort_reason
                        .unwrap_or_else(|| "migration aborted".into()),
                ));
            }
        }
    } else {
        let mut target = target_context(random_id("run")?)?;
        BoundExecution::bind_for_cutover(&state, &mut target, &new_pin, &host, &old_context)?;
        let request = CutoverRequest {
            migration_id: random_id("mig")?,
            source_run_id: source_run_id.into(),
            target_run_id: target.run_id.clone(),
            old_pin_digest: old_context.pin_digest.clone(),
            new_pin_digest: new_pin_digest.clone(),
            from_step: explicit_step.unwrap_or_default().into(),
            fence_owner_id: owner,
        };
        let timestamp = now()?;
        let admission = prepare_target(target, timestamp)?;
        let input = VerificationInput {
            from_step: &request.from_step,
            ..verification_input.clone()
        };
        if explicit_step.is_some() {
            begin_cutover(&mut store, &request, &input, &admission, timestamp)
        } else {
            begin_inferred_cutover(&mut store, &request, &input, &admission, timestamp)
        }
        .map_err(refused)?
    };
    #[cfg(test)]
    if record.state == CutoverState::CutoverPending {
        stop_after(&state, "stop-after-cutover-pending");
    }
    if record.state == CutoverState::Committed {
        let verification =
            verify_committed_migration(&store, &fenced(&verification_input, &record))
                .map_err(refused)?;
        return emit_commit(
            args,
            CutoverCommitResult {
                copied_checkpoints: verification.prefix_checkpoints_to_copy.len(),
                record,
                verification,
            },
        );
    }
    let record = if record.state == CutoverState::CutoverPending {
        enter_reconciling(
            &mut store,
            &record.migration_id,
            &record.fence_owner_id,
            record.fence_epoch,
            now()?,
        )
        .map_err(refused)?
    } else {
        record
    };
    #[cfg(test)]
    stop_after(&state, "stop-after-cutover-reconciling");
    let checked_input = fenced(&verification_input, &record);
    let needs_recovery = match verify_migration(&store, &checked_input) {
        Ok(_) => false,
        Err(
            MigrationError::UnreconciledEffects(_) | MigrationError::MissingEffectCheckpoint(_),
        ) => true,
        Err(
            error @ (MigrationError::Store(_)
            | MigrationError::FenceMismatch { .. }
            | MigrationError::InvalidEffectReplay(_)),
        ) => {
            return Err(refused(error));
        }
        Err(error) => {
            let reason = error.to_string();
            match abort(&mut store, &record, &reason, now()?) {
                Ok(_) => return Err(refused(reason)),
                Err(MigrationError::Store(StoreError::UnresolvedMigrationEffect)) => true,
                Err(error) => return Err(refused(error)),
            }
        }
    };
    abort_if_unlaunched(&mut store, &record)?;
    if needs_recovery
        && let Some((execution, source)) = source_execution
            .as_ref()
            .zip(checked_input.source_execution.as_ref())
    {
        let runtime = execution.runtime(&state, &host, &old_pin, &old_context, None)?;
        crate::interrupt::forwarding(&runtime.cancellation, || {
            reconcile_cutover_effects(
                old_pin.program.ir(),
                &mut store,
                &record,
                source,
                old_pin_bytes.as_bytes(),
                &runtime,
            )
        })
        .map_err(refused)?;
    }
    abort_if_unlaunched(&mut store, &record)?;
    match verify_migration(&store, &checked_input) {
        Ok(_) => {}
        Err(MigrationError::UnreconciledEffects(effects)) => {
            return Err(refused(format!(
                "migration {} remains reconciling: {}",
                record.migration_id,
                effects
                    .iter()
                    .map(|effect| format!("{} ({})", effect.frame_key, effect.state))
                    .collect::<Vec<_>>()
                    .join(", "),
            )));
        }
        Err(
            error @ (MigrationError::Store(_)
            | MigrationError::FenceMismatch { .. }
            | MigrationError::InvalidEffectReplay(_)),
        ) => {
            return Err(refused(error));
        }
        Err(error) => {
            let reason = error.to_string();
            return match abort(&mut store, &record, &reason, now()?) {
                Ok(_) => Err(refused(reason)),
                Err(error) => Err(refused(format!("{reason}. {error}"))),
            };
        }
    }

    let target = target_context(record.target_run_id.clone())?;
    BoundExecution::open(&state, &target)?;
    let timestamp_ms = now()?;
    let result = commit_cutover(
        &mut store,
        &record.migration_id,
        &record.fence_owner_id,
        record.fence_epoch,
        &checked_input,
        prepare_target(target, timestamp_ms)?,
        timestamp_ms,
    )
    .map_err(refused)?;
    emit_commit(args, result)
}

fn abort_if_unlaunched(store: &mut Store, record: &MigrationRecord) -> Result<()> {
    if let Some(aborted) = abort_unlaunched_cutover(store, record, now()?).map_err(refused)? {
        return Err(refused(format!(
            "migration {}: {}",
            aborted.migration_id,
            aborted.abort_reason.as_deref().unwrap_or("cutover aborted"),
        )));
    }
    Ok(())
}

fn fenced<'a>(input: &VerificationInput<'a>, record: &'a MigrationRecord) -> VerificationInput<'a> {
    VerificationInput {
        from_step: &record.from_step,
        active_fence: Some(ExpectedFence {
            migration_id: &record.migration_id,
            fence_owner_id: &record.fence_owner_id,
            fence_epoch: record.fence_epoch,
        }),
        ..input.clone()
    }
}

fn abort(
    store: &mut Store,
    record: &MigrationRecord,
    reason: &str,
    now_ms: i64,
) -> afl_engine::migration::Result<MigrationRecord> {
    abort_cutover(
        store,
        &record.migration_id,
        &record.fence_owner_id,
        record.fence_epoch,
        reason,
        now_ms,
    )
}

fn emit_commit(args: &Restart, result: CutoverCommitResult) -> Result<()> {
    let from_step = &result.record.from_step;
    let document = json!({
        "schema": "afl/migration@1",
        "dry_run": false,
        "migration_id": result.record.migration_id,
        "state": result.record.state,
        "source_run_id": result.record.source_run_id,
        "target_run_id": result.record.target_run_id,
        "old_pin_digest": result.record.old_pin_digest,
        "new_pin_digest": result.record.new_pin_digest,
        "from_step": result.record.from_step,
        "fence_epoch": result.record.fence_epoch,
        "copied_checkpoints": result.copied_checkpoints,
        "inherited_paid_keys": result.verification.inherited_paid_key_count,
        "verification": result.verification,
    });

    emit(
        args.json,
        &document,
        &format!(
            "Committed live migration {} ({} -> {}, from `{from_step}`, {} checkpoints copied, {} paid keys inherited)",
            result.record.migration_id,
            result.record.source_run_id,
            result.record.target_run_id,
            result.copied_checkpoints,
            result.verification.inherited_paid_key_count,
        ),
    )
}

#[cfg(test)]
fn stop_after(state: &State, marker: &str) {
    if std::fs::remove_file(state.0.join(marker)).is_ok() {
        std::process::exit(99);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afl_engine::{
        approval::{KeyQuorum, TrustAnchor, VerifiedTrust},
        migration::execute_cutover,
        storage::FrameKey,
    };
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use clap::Parser;
    use ed25519_dalek::{Signer, SigningKey};

    const ACTOR: &str = "principal:owner@example.test";

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        restart: Restart,
    }

    #[test]
    fn live_restart_uses_explicit_inputs_without_execution() {
        check_restart(false);
    }

    #[test]
    fn dry_run_refuses_changed_run_id_in_copied_prefix() {
        check_restart(true);
    }

    fn check_restart(dry_run: bool) {
        let saved = if dry_run { "run.id" } else { "in.who" };
        let workflow = format!(
            r#"afl 1
workflow run_metadata {{
  inputs {{ repo: Text, who: Principal = run.started_by }}
  let saved = {saved}
  let restart_here = saved
  outputs {{ result: restart_here }}
}}
"#,
        );
        let ir = afl_ir::compile("metadata.afl", &workflow).unwrap().ir;
        let trust = fixture_trust();
        let pin_bytes = serde_json::to_vec(&json!({
            "schema": "afl/pin@1", "source": "metadata.afl", "env": "env.toml",
            "trust": "trust.toml", "policy": null, "policy_digest": null,
            "source_digest": digest(workflow.as_bytes()), "ir_digest": ir.ir_digest,
            "closure_digest": digest(b"closure"), "environment_digest": digest(b"env"),
            "trust_digest": trust.digest(), "trust_document_digest": digest(b"trust"),
        }))
        .unwrap();
        let pin_digest = digest(&pin_bytes);
        let args = [
            "restart",
            "source",
            "--pin",
            pin_digest.as_str(),
            "--from",
            "restart_here",
            "--json",
        ];
        let args = Cli::parse_from(args.into_iter().chain(dry_run.then_some("--dry-run"))).restart;
        let inputs = json!({"repo": "local/example", "who": "principal:explicit@example.test"});
        let inputs_bytes = serde_json::to_vec(&inputs).unwrap();
        let empty = json!({});
        let run = RunContext {
            pin_digest: pin_digest.clone(),
            trust_digest: trust.digest().into(),
            trust_serial: trust.serial(),
            workflow: ir.workflow_id.clone(),
            run_id: "source".into(),
            repository: "local/example".into(),
            inputs_digest: digest(&inputs_bytes),
            on_behalf_of: ACTOR.into(),
            started_by: ACTOR.into(),
        };
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let revoked = Default::default();
        approval::admit_local_actor(&mut store, run.clone(), &trust, &revoked, 0).unwrap();
        let frame = FrameKey::new("fk1:saved").unwrap();
        let value = if dry_run {
            run.run_id.as_str()
        } else {
            inputs["who"].as_str().unwrap()
        };
        let checkpoint = serde_json::to_vec(&json!({
            "schema": "afl/structural-checkpoint@7",
            "control": {"transition": "bind", "value": value},
        }))
        .unwrap();
        store
            .record_checkpoint(&run.run_id, &frame, &checkpoint)
            .unwrap();

        let input = VerificationInput {
            source_run_id: &run.run_id,
            old_pin_digest: &pin_digest,
            new_pin_digest: &pin_digest,
            old_ir: &ir,
            old_pin_bytes: &pin_bytes,
            source_execution: Some(authenticated_source(
                &run,
                &inputs,
                &empty,
                &empty,
                trust.owners(),
                &inputs_bytes,
                None,
            )),
            new_ir: &ir,
            new_pin_bytes: &pin_bytes,
            from_step: &args.from,
            active_fence: None,
        };
        let preview = preview_restart(&args, &store, Some(&args.from), input.clone());
        let live = |store: &mut Store, input: &VerificationInput<'_>| {
            let target = RunContext {
                run_id: "target".into(),
                ..run.clone()
            };
            let request = CutoverRequest {
                migration_id: "migration".into(),
                source_run_id: run.run_id.clone(),
                target_run_id: target.run_id.clone(),
                old_pin_digest: pin_digest.clone(),
                new_pin_digest: pin_digest.clone(),
                from_step: args.from.clone(),
                fence_owner_id: "owner".into(),
            };
            let (header, nonce, proof) =
                approval::prepare_migrated_local_actor(target, &trust, &revoked, 100).unwrap();
            execute_cutover(
                store,
                &request,
                input,
                TargetRunAdmission {
                    run_id: request.target_run_id.clone(),
                    header,
                    challenge: Some((nonce, proof)),
                    authority: Some(approval::Admission {
                        trust: &trust,
                        revoked: &revoked,
                        now_ms: 100,
                    }),
                },
                100,
            )
        };
        if dry_run {
            assert!(preview.is_err(), "dry run reported compatibility");
            assert_eq!(
                store.run_fence_status(&run.run_id).unwrap(),
                RunFenceStatus::Unfenced
            );
            assert!(matches!(
                live(&mut store, &input),
                Err(MigrationError::PrefixDivergence { step, .. }) if step == "saved"
            ));
        } else {
            let input = preview.ok().flatten().expect("live restart input");
            let committed = live(&mut store, &input).unwrap();
            assert_eq!(committed.record.state, CutoverState::Committed);
            assert_eq!(
                store.checkpoint("target", &frame).unwrap().as_deref(),
                Some(checkpoint.as_slice())
            );
        }
    }

    fn fixture_trust() -> VerifiedTrust {
        let key = SigningKey::from_bytes(&[1; 32]);
        let public_key = format!(
            "ed25519:{}",
            af_contracts::hex::encode(key.verifying_key().as_bytes())
        );
        let quorum = || KeyQuorum {
            threshold: 1,
            keys: [("fixture".into(), public_key.clone())].into(),
        };
        let anchor = TrustAnchor {
            minimum_serial: 1,
            roots: quorum(),
            policy_admins: quorum(),
        };
        let body = format!(
            r#"schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"
[principals."{ACTOR}"]
pubkey = "{public_key}"
[owners]
owners = ["{ACTOR}"]
[workflows.run_metadata]
repositories = ["local/example"]
allowed_ops = ["@std/exec@1.run@1"]
allow_self_approval = false
quorum_group = "owners"
minimum_quorum = 1
required_groups = []
protected_paths = []
[packages."@std/exec@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
"#
        );
        let bytes = VerifiedTrust::signing_bytes(&body).unwrap();
        let signature = URL_SAFE_NO_PAD.encode(key.sign(&bytes).to_bytes());
        let document = format!(
            r#"{body}
[[root_signatures]]
signer = "fixture"
signature = "ed25519:{signature}"
[[policy_admin_signatures]]
signer = "fixture"
signature = "ed25519:{signature}"
"#
        );
        VerifiedTrust::verify(&document, &anchor, 0).unwrap()
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;
    use afl_engine::{
        reducer::{BODY_FAILURE_FRAME, TEARDOWN_FAILURE_FRAME},
        storage::{FrameKey, RunHeader},
    };

    #[test]
    fn restart_refuses_recorded_teardown_failure_without_mutating_the_store() {
        assert_teardown_restart_refused(
            TEARDOWN_FAILURE_FRAME,
            br#"["fk1:cleanup","cleanup trapped",null]"#,
        );
    }

    #[test]
    fn restart_refuses_scoped_teardown_failure_without_mutating_the_store() {
        assert_teardown_restart_refused("fk1:$teardown/scope/cleanup", b"null");
    }

    #[test]
    fn restart_ignores_recorded_main_body_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = State(dir.path().into()).store_path();
        let run = "run-fixture";
        let mut store = Store::create(&path).unwrap();
        let header = RunHeader {
            pin_digest: digest(b"source pin"),
            bytes: Vec::new(),
        };
        store.record_run(run, &header).unwrap();
        drop(store);

        let attempts = [false, true].map(|dry_run| Restart {
            run_id: None,
            pin: digest(b"target pin"),
            from: run.into(),
            step: None,
            store: None,
            dry_run,
            allow_unsafe_local_trust: false,
            json: true,
        });
        let execute = |args: &Restart| execute_in(args, State(dir.path().into())).unwrap_err();
        let baseline = attempts.each_ref().map(execute);

        let frame = FrameKey::new(BODY_FAILURE_FRAME).unwrap();
        let mut store = Store::open(&path).unwrap();
        store
            .record_checkpoint(run, &frame, br#"["fk1:body","body failed"]"#)
            .unwrap();
        drop(store);

        for (args, expected) in attempts.iter().zip(baseline) {
            let actual = execute(args);
            assert_eq!(actual.exit, expected.exit);
            assert_eq!(actual.message, expected.message);
        }
    }

    fn assert_teardown_restart_refused(frame: &str, bytes: &[u8]) {
        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let path = state.store_path();
        let run = "run-fixture";
        let mut store = Store::create(&path).unwrap();
        let header = RunHeader {
            pin_digest: digest(b"source pin"),
            bytes: Vec::new(),
        };
        store.record_run(run, &header).unwrap();
        let frame = FrameKey::new(frame).unwrap();
        store.record_checkpoint(run, &frame, bytes).unwrap();
        drop(store);
        let before = std::fs::read(&path).unwrap();
        for dry_run in [false, true] {
            let args = Restart {
                run_id: None,
                pin: digest(b"target pin"),
                from: run.into(),
                step: None,
                store: None,
                dry_run,
                allow_unsafe_local_trust: false,
                json: true,
            };
            let error = execute_in(&args, State(dir.path().into())).unwrap_err();
            assert_eq!(error.exit, 3);
            assert_eq!(
                error.message,
                MigrationError::InvalidCheckpointLineage(
                    "source has a recorded teardown failure".into(),
                )
                .to_string()
            );
            // Closing the Store flushes any changes, including migration records.
            assert_eq!(std::fs::read(&path).unwrap(), before);
            let store = Store::open(&path).unwrap();
            assert!(matches!(
                store.run_fence_status(run).unwrap(),
                RunFenceStatus::Unfenced
            ));
        }
    }
}
