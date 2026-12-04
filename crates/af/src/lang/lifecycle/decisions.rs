use afl_engine::{
    approval::{self, Admission, SignedDecision},
    storage::{DecisionKey, DecisionStatus, Store},
};
use serde_json::json;

use super::{
    Decide, Result, RunOutcome, State, Status, advance, digest, emit, host, invalid, io, now,
    refused, run_pin, terminal, text,
};

pub(super) fn status(store: &Store, key: &DecisionKey, pin: &str) -> Result<Status> {
    let outcome = match approval::inspect(store, key).map_err(refused)?.1 {
        DecisionStatus::Denied => RunOutcome::Denied {
            step: key.step_id.clone(),
            receipt: approval::inspect_receipt(store, key)
                .map_err(refused)?
                .ok_or_else(|| refused("recorded denial has no signed receipt"))?,
        },
        DecisionStatus::Consumed { .. } => RunOutcome::Admitted,
        _ => RunOutcome::Waiting {
            step: key.step_id.clone(),
            frame: key.frame.as_str().into(),
            nonce: key.nonce.clone(),
        },
    };
    Ok(Status::create(&key.run_id, pin, outcome))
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
    let host = host::Host::load()?;
    let (context, pin, inputs) = run_pin(&state, &store, &args.run.run_id, &host, false)?;
    if terminal(&store, &context.run_id, &context.pin_digest)?.is_some() {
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
    let (decision, disposition) = approval::inspect(&store, &key).map_err(refused)?;
    if args.inspect {
        let patch = if args.show_diff {
            let id = decision
                .diff_digest()
                .map_err(refused)?
                .ok_or_else(|| refused("the decision has no bound Git patch bytes to verify"))?;
            let bytes = state.get("patch", &id)?;
            Some(json!({"diff_digest": id, "text": bytes}))
        } else {
            None
        };
        let preimages = decision.choices().iter().map(|choice| {
            let bytes = decision.signing_bytes(choice).map_err(refused)?;
            Ok(json!({"choice": choice, "canonical_preimage_jcs": String::from_utf8_lossy(&bytes), "sha256": digest(&bytes)}))
        }).collect::<Result<Vec<_>>>()?;
        let document = json!({
            "decision": decision,
            "status": status(&store, &key, &context.pin_digest)?,
            "signing_choices": preimages,
            "patch": patch,
        });
        return emit(
            args.run.json,
            &document,
            &serde_json::to_string_pretty(&document).map_err(invalid)?,
        );
    }
    if disposition != DecisionStatus::Pending {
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
        now_ms: now()?,
    };
    match approval::apply_structural_decision(&mut store, &key, choice, receipt, &admission)
        .map_err(refused)?
    {
        approval::Outcome::Denied => status(&store, &key, &context.pin_digest)?.emit(args.run.json),
        approval::Outcome::Approved(_) => {
            advance(&mut store, &context, &pin, &inputs, &host)?.emit(args.run.json)
        }
    }
}
