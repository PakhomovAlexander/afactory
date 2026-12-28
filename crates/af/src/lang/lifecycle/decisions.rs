use std::io::Write;

use afl_engine::{
    approval::{self, Admission, Outcome, RunContext, SignedDecision},
    reducer::execution::DecisionResponse,
    storage::{
        DecisionDisposition, DecisionKey, DecisionStatus, Reservation, RunFenceStatus, RunSnapshot,
        Store,
    },
};

use super::{
    Decide, Result, State, Status, advance, emit, execution, host, invalid, io, load_run_pin, now,
    observed_outcome, oneshot, refused, run_inputs, terminal, text,
};

pub(super) fn status<'a>(
    store: &Store,
    key: &DecisionKey,
    context: &'a RunContext,
    host: &host::Host,
) -> Result<Status<'a>> {
    let (document, disposition) =
        approval::inspect_decision(store, key, &host.revoked_principals).map_err(refused)?;
    match disposition {
        DecisionStatus::Pending => {
            let mut status = Status::new(context, "waiting_decision");
            status.active_frames.push(key.frame.as_str().into());
            status.pending_decisions.push(document);
            Ok(status)
        }
        DecisionStatus::Denied
            if document["consumer_op_id"] == approval::STRUCTURAL_DECISION_OP =>
        {
            let mut status = Status::new(context, "cancelled");
            status.reason = Some(approval::DECLINED.into());
            Ok(status)
        }
        DecisionStatus::Consumed { .. } | DecisionStatus::Revoked | DecisionStatus::Denied => {
            let mut status = Status::new(context, "running");
            status.active_frames.push(key.frame.as_str().into());
            Ok(status)
        }
    }
}

/// Whether a committed restart continues this run under another id.
pub(super) fn replaced(store: &Store, context: &RunContext) -> Result<bool> {
    Ok(matches!(
        store.run_fence_status(&context.run_id).map_err(refused)?,
        RunFenceStatus::Migrated { .. }
    ))
}

pub(super) fn observe<'a>(
    store: &Store,
    snapshot: Option<&RunSnapshot>,
    context: &'a RunContext,
) -> Result<Status<'a>> {
    let fence = store.run_fence_status(&context.run_id).map_err(refused)?;
    let migrated_to = match &fence {
        RunFenceStatus::Migrated { target_run_id, .. } => Some(target_run_id.as_str()),
        _ => None,
    };
    observe_unfinished(context, migrated_to, || {
        let Some(snapshot) = snapshot else {
            return Ok(Status::new(context, "running"));
        };
        observe_pending(store, snapshot, context)
    })
}

fn observe_unfinished<'a>(
    context: &'a RunContext,
    migrated_to: Option<&str>,
    otherwise: impl FnOnce() -> Result<Status<'a>>,
) -> Result<Status<'a>> {
    if let Some(target) = migrated_to {
        return Ok(Status {
            reason: Some(format!("continued as {target}")),
            ..Status::new(context, "cancelled")
        });
    }
    otherwise()
}

fn observe_pending<'a>(
    store: &Store,
    snapshot: &RunSnapshot,
    context: &'a RunContext,
) -> Result<Status<'a>> {
    let mut active = snapshot.decisions.iter().filter(|decision| {
        decision.status != DecisionDisposition::Revoked
            && !snapshot
                .checkpoints
                .iter()
                .any(|cp| cp.frame == decision.frame)
    });
    let Some(decision) = active.next() else {
        return Ok(Status::new(context, "running"));
    };
    if active.next().is_some() {
        return Err(refused("multiple active decisions"));
    }
    let key = DecisionKey {
        run_id: context.run_id.clone(),
        frame: decision.frame.clone(),
        step_id: decision.step_id.clone(),
        nonce: decision.nonce.clone(),
    };
    status(store, &key, context, &host::Host::load()?)
}

pub(super) fn run(args: &Decide) -> Result<()> {
    // Read a detached receipt before loading the live revocations. An operator
    // can leave stdin open while collecting the signatures.
    let receipt = args
        .choice
        .as_ref()
        .map(|_| {
            serde_json::from_str::<SignedDecision>(&text(io::stdin().lock())?).map_err(refused)
        })
        .transpose()?;
    let state = State::locate(false)?;
    let mut store = state.store(false)?;
    let mut host = host::Host::load()?;
    let root = approval::recorded_root_id(&store, &args.run.run_id).map_err(refused)?;
    let bound_grant = match oneshot::load_run_grant_binding(&state, &root)? {
        Some((grant, readonly_ws)) => {
            if !args.inspect {
                crate::auth::verify_bound_grant_active(
                    &grant.grant_id,
                    &root,
                    &["*".to_owned()],
                    None,
                    crate::auth::GrantMode::ReadOnly,
                )
                .map_err(refused)?;
            }
            host.attach_user_grant(grant.clone())?;
            host.readonly_workspace_override = readonly_ws;
            Some(grant)
        }
        None => None,
    };
    let allow_unsafe_decide = bound_grant.is_some();
    let clustered = super::cluster_slot::bound(&state, &root)?;
    let (context, mut pin) = load_run_pin(
        &state,
        &mut store,
        &args.run.run_id,
        &host,
        allow_unsafe_decide,
        !args.inspect && !clustered,
    )?;
    let at = if args.inspect {
        now()?
    } else if clustered {
        store.run_utc_upper(&root, now()?).map_err(refused)?
    } else {
        store.record_run_utc_upper(&root, now()?).map_err(refused)?
    };
    approval::check_run(&context, &pin.trust, &host.revoked_principals, at).map_err(refused)?;
    let mut inputs = run_inputs(&state, &context)?;
    if terminal(&store, &context)?.is_some() {
        return Err(refused("run is already terminal"));
    }
    let key = approval::waiting_decision(&store, &context.run_id)
        .map_err(refused)?
        .filter(|key| {
            let frame = key
                .frame
                .as_str()
                .strip_prefix("fk1:")
                .expect("validated frame");
            let path = frame
                .split('/')
                .map(|part| part.split('@').next().unwrap_or(part))
                .collect::<Vec<_>>()
                .join("/");
            args.step == path || args.step == frame
        })
        .ok_or_else(|| refused("no waiting decision at that step"))?;
    if args.inspect {
        let (document, _) =
            approval::inspect_decision(&store, &key, &host.revoked_principals).map_err(refused)?;
        if args.show_diff {
            let id = document["diff_ref"]
                .as_str()
                .ok_or_else(|| refused("the decision has no bound Git patch bytes to verify"))?;
            let bytes = state.verified_object("patch", id)?;
            io::stderr().lock().write_all(&bytes).map_err(refused)?;
        }
        return emit(
            args.run.json,
            &document,
            &serde_json::to_string_pretty(&document).map_err(invalid)?,
        );
    }
    let slot = if root == context.run_id {
        super::cluster_slot::Slot::open(&state, &mut store, &context, &host)?
    } else {
        let (root_context, _) =
            load_run_pin(&state, &mut store, &root, &host, allow_unsafe_decide, false)?;
        super::cluster_slot::Slot::open(&state, &mut store, &root_context, &host)?
    };
    if slot.is_some() {
        (_, pin) = load_run_pin(
            &state,
            &mut store,
            &context.run_id,
            &host,
            allow_unsafe_decide,
            true,
        )?;
        inputs = run_inputs(&state, &context)?;
    }
    if approval::inspect(&store, &key).map_err(refused)?.1 != DecisionStatus::Pending {
        return Err(refused("decision is already settled"));
    }
    let choice = args
        .choice
        .as_deref()
        .expect("clap requires a choice or inspection");
    let receipt = receipt.as_ref().expect("choice requires a signed receipt");
    let admission = Admission {
        trust: &pin.trust,
        revoked: &host.revoked_principals,
        now_ms: store
            .record_run_utc_upper(&context.run_id, now()?)
            .map_err(refused)?,
    };
    let export = super::super::otlp::Export::observe(&mut store);
    let response = if execution::BoundExecution::open(&state, &context)?.is_some() {
        let (prepared, _) = approval::inspect(&store, &key).map_err(refused)?;
        prepared
            .verify(choice, receipt, &context, &admission)
            .map_err(refused)?;
        Some((
            &key,
            DecisionResponse {
                choice: choice.into(),
                receipt: receipt.clone(),
            },
        ))
    } else {
        match approval::apply_structural_decision(&mut store, &key, choice, receipt, &admission)
            .map_err(refused)?
        {
            Outcome::Approved(Reservation::Replay(_)) => {
                return Err(refused("decision is already settled"));
            }
            Outcome::Approved(Reservation::Send) | Outcome::Denied => {}
        }
        #[cfg(test)]
        if std::env::var("AF_TEST_AFL_STOP_AFTER_DECISION").as_deref() == Ok("1") {
            std::process::exit(86);
        }
        None
    };
    let adv = advance(
        &state,
        &mut store,
        &context,
        &pin,
        &inputs,
        &host,
        slot.as_ref(),
        response,
    );
    let status_doc = match adv {
        Ok(doc) => {
            if let Some(grant) = &bound_grant {
                let is_terminal = matches!(
                    doc.status,
                    "succeeded" | "failed" | "cancelled" | "escalated"
                );
                oneshot::reconcile_bound_grant_for_run(
                    &state.store_path(),
                    grant,
                    &root,
                    is_terminal,
                )?;
            }
            doc
        }
        Err(err) => {
            if let Some(grant) = &bound_grant {
                let is_terminal = store
                    .inspect_run(&root)
                    .ok()
                    .flatten()
                    .and_then(|snapshot| observed_outcome(&store, &snapshot).ok().flatten())
                    .is_some();
                if is_terminal {
                    oneshot::reconcile_bound_grant_for_run(
                        &state.store_path(),
                        grant,
                        &root,
                        true,
                    )?;
                }
            }
            return Err(err);
        }
    };
    status_doc.execution_result(args.run.json, &state, &store, export)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_cutover_hides_stale_pending_decision() {
        let context = RunContext {
            pin_digest: String::new(),
            trust_digest: String::new(),
            trust_serial: 1,
            workflow: "review".into(),
            run_id: "run-source".into(),
            repository: "example/repo".into(),
            inputs_digest: String::new(),
            on_behalf_of: "principal:tester@example.com".into(),
            started_by: "principal:tester@example.com".into(),
        };
        let waiting = || {
            let mut status = Status::new(&context, "waiting_decision");
            status.active_frames.push("fk1:approve".into());
            status.pending_decisions.push(serde_json::json!({}));
            Ok(status)
        };

        let ordinary = observe_unfinished(&context, None, waiting).unwrap();
        assert_eq!(ordinary.status, "waiting_decision");
        assert_eq!(ordinary.active_frames.len(), 1);
        assert_eq!(ordinary.pending_decisions.len(), 1);

        let migrated = observe_unfinished(&context, Some("run-target"), waiting).unwrap();
        assert_eq!(migrated.schema, "afl/status@1");
        assert_eq!(migrated.status, "cancelled");
        assert_eq!(migrated.reason.as_deref(), Some("continued as run-target"));
        assert!(migrated.active_frames.is_empty());
        assert!(migrated.pending_decisions.is_empty());
    }
}
