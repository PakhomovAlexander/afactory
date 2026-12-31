//! Offline validation of the original consumed decision, dispatch and result.

use super::*;

pub(crate) fn dispatch_frame(key: &EffectKey) -> Result<FrameKey> {
    Ok(FrameKey::new(format!(
        "fk1:git-publication/{}",
        key.effect_id
    ))?)
}

pub(crate) fn merge_claim_frame(effect_id: &str) -> Result<FrameKey> {
    Ok(FrameKey::new(format!(
        "fk1:git-merge-claim/v1/{effect_id}"
    ))?)
}

pub(crate) fn valid_merge_claim(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(af_contracts::is_digest)
}

pub(crate) fn validate_dispatch_checkpoint(bytes: &[u8]) -> Result<()> {
    let dispatch: Dispatch =
        serde_json::from_slice(bytes).map_err(|_| Error::Invalid("dispatch checkpoint"))?;
    if dispatch.schema != "afl/git-dispatch@1"
        || !af_contracts::is_digest(&dispatch.decision_digest)
        || canonical(&dispatch)? != bytes
    {
        return Err(Error::Invalid("dispatch checkpoint"));
    }
    Ok(())
}

pub(crate) fn completed_replay(
    store: &Store,
    pin: &str,
    workflow: &str,
    effect: &EffectRequest,
    result: &[u8],
) -> Result<Value> {
    let invalid = || Error::Invalid("completed publication receipt");
    let receipt: Receipt = serde_json::from_slice(result).map_err(|_| recorded_shape())?;
    if canonical(&receipt)? != result {
        return Err(invalid());
    }
    let dispatch = dispatch_replay(store, pin, workflow, effect)?;
    let repository = match (&dispatch.mutation, &receipt) {
        (Mutation::Open { target }, Receipt::Open { number }) if *number > 0 => {
            &target.subject.repository
        }
        (Mutation::Merge { target }, Receipt::Merge { commit_sha })
            if *commit_sha == target.pr.subject.head_sha =>
        {
            RunReport::from_body(&target.pr.body)?.check_merge_replay(store, &target.pr)?;
            &target.pr.subject.repository
        }
        _ => return Err(invalid()),
    };
    Ok(receipt.call_result(repository))
}

/// A checked, already reserved publication. The adapter can only look up this mutation.
pub struct PublicationLookup<'a> {
    dispatch: Dispatch,
    merge_claim: Option<Vec<u8>>,
    _lifetime: std::marker::PhantomData<&'a ()>,
}

impl PublicationLookup<'_> {
    pub fn observe(&self, remote: &mut impl Remote) -> Result<Option<Receipt>> {
        let mut observe = || {
            if let Mutation::Merge { target } = &self.dispatch.mutation {
                RunReport::from_body(&target.pr.body)?.check_merge_claim_bytes(
                    self.merge_claim.as_deref(),
                    &target.idempotency_key,
                    remote.merge_identity()?.as_deref(),
                )?;
            }
            self.dispatch.mutation.lookup(remote)
        };
        match observe() {
            Err(Error::AmbiguousEffect) => Ok(None),
            result => result,
        }
    }
}

pub(crate) fn lookup_dispatch(
    store: &Store,
    run: &approval::RunContext,
    effect: &EffectRequest,
) -> Result<PublicationLookup<'static>> {
    let dispatch = dispatch_replay(store, &run.pin_digest, &run.workflow, effect)?;
    let merge_claim = if let Mutation::Merge { target } = &dispatch.mutation {
        RunReport::from_body(&target.pr.body)?.load_merge_claim(store)?
    } else {
        None
    };
    Ok(PublicationLookup {
        dispatch,
        merge_claim,
        _lifetime: std::marker::PhantomData,
    })
}

fn dispatch_replay(
    store: &Store,
    pin: &str,
    workflow: &str,
    effect: &EffectRequest,
) -> Result<Dispatch> {
    let invalid = || Error::Invalid("completed publication evidence");
    let run = approval::recorded_run(store, &effect.run_id)?;
    let key = store
        .effect_decision(&effect.key)?
        .ok_or_else(recorded_shape)?;
    let (pending, _) = store.decision(&key)?.ok_or_else(recorded_shape)?;
    let (decision, status) = approval::inspect(store, &key)?;
    let vote = approval::inspect_receipt(store, &key)?.ok_or_else(recorded_shape)?;
    let signed = vote.canonical_preimage_jcs.as_bytes();
    let preimage: Value = serde_json::from_slice(signed).map_err(|_| recorded_shape())?;
    let binding: Value =
        serde_json::from_slice(&effect.consumer.args_jcs).map_err(|_| recorded_shape())?;
    let dispatch_bytes = store
        .checkpoint(&effect.run_id, &dispatch_frame(&effect.key)?)?
        .ok_or_else(recorded_shape)?;
    let dispatch: Dispatch =
        serde_json::from_slice(&dispatch_bytes).map_err(|_| recorded_shape())?;
    if dispatch.schema != "afl/git-dispatch@1" {
        return Err(recorded_shape());
    }
    // Consumption already authenticated the vote. Replay checks its durable
    // binding without reopening the approval window or approaching the remote.
    if vote.signatures.is_empty()
        || !owns_effect(pin, effect)
        || run.pin_digest != pin
        || run.workflow != workflow
        || binding["repository"] != run.repository
        || key.run_id != effect.run_id
        || !matches!(status, DecisionStatus::Consumed { effect: used, receipt_id }
            if used == effect.key && receipt_id == digest(signed))
        || pending.consumer != effect.consumer
        || preimage["pin_digest"] != pin
        || decision.signing_bytes(&pending.consuming_choice)? != signed
        || binding["consumer_frame"] != effect.frame.as_str()
        || binding["workflow"] != workflow
        || canonical(&dispatch)? != dispatch_bytes
        || dispatch.decision_digest != digest(&canonical(&vote)?)
    {
        return Err(invalid());
    }

    let bound = &binding["business_args"];
    let (subject, idem) = match &dispatch.mutation {
        Mutation::Open { target }
            if effect.consumer.op_id == OPEN && pending.consuming_choice == "open_pr" =>
        {
            RunReport::from_body(&target.body)?.check_dispatch_replay(
                target,
                effect,
                &run,
                &decision,
                &dispatch.decision_digest,
                &binding,
            )?;
            (&target.subject, &target.idempotency_key)
        }
        Mutation::Merge { target }
            if effect.consumer.op_id == MERGE
                && pending.consuming_choice == "merge"
                && oid(&target.pr.subject.head_sha)
                && target.pr.number > 0
                && target.pr.open
                && bound["pr_number"]["$i64"]
                    .as_str()
                    .and_then(|number| number.parse().ok())
                    == Some(target.pr.number)
                && bound["pr_body_digest"]["$digest"] == digest(target.pr.body.as_bytes()) =>
        {
            let report = RunReport::from_body(&target.pr.body)?;
            report.check_merge_dispatch(store, &target.pr)?;
            (&target.pr.subject, &target.idempotency_key)
        }
        _ => return Err(invalid()),
    };
    if idem != &effect.idempotency_key
        || binding["repository"] != subject.repository
        || binding["git"]["repository"] != subject.repository
        || binding["git"]["base"] != subject.base_sha
        || binding["git"]["head"] != subject.head_sha
        || bound["base_branch"] != subject.base_branch
    {
        return Err(invalid());
    }
    Ok(dispatch)
}
