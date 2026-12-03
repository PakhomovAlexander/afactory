//! Shipped native Report Collection Scenario. The Project Store supplies the data-plane grant.
use std::collections::{BTreeMap, BTreeSet};

use crate::contract::*;

pub fn bundle(destination: &str) -> Bundle {
    let grant = Grant {
        adapter: "builtin".into(),
        operation: Operation::ReportCollectV1,
        destination: destination.into(),
    };
    let inputs = ["subject", "revision", "body", "key"]
        .into_iter()
        .map(|port| (port.into(), Port::Text))
        .collect();
    let step = Step {
        id: "collect".into(),
        inputs: ["subject", "revision", "body", "key"]
            .into_iter()
            .map(|port| (port.into(), Binding::Input { port: port.into() }))
            .collect(),
        outputs: BTreeMap::from([("result".into(), Port::Action)]),
        when: None,
        max_attempts: 1,
        timeout_ms: 120_000,
        on_timeout: Timeout::Fail,
        operation: Kind::Action {
            grant: grant.clone(),
            requires_decision: false,
            required_condition: None,
        },
    };
    let scenario = Scenario {
        schema: "af/scenario@12".into(),
        inputs,
        outputs: BTreeMap::from([("collection".into(), Port::Action)]),
        steps: vec![step],
        authority: Authority {
            task_plans: BTreeSet::new(),
            task_templates: BTreeSet::new(),
            grants: BTreeSet::from([grant]),
            decision_owners: BTreeSet::new(),
        },
        limits: Limits {
            max_tokens: 0,
            max_wall_ms: 120_000,
            max_dispatches: 1,
        },
        result: BTreeMap::from([(
            "collection".into(),
            Binding::Step {
                step: "collect".into(),
                port: "result".into(),
            },
        )]),
        completion: vec![Binding::Literal {
            value: Box::new(Datum::Boolean(true)),
        }],
        admission: None,
    };
    Bundle {
        schema: "af/scenario-bundle@12".into(),
        root: "report-collection".into(),
        definitions: BTreeMap::from([("report-collection".into(), scenario)]),
    }
}

pub fn id(destination: &str) -> Result<String> {
    hash(&bundle(destination))
}

/// Settle the native collection step using evidence from its data plane. The caller
/// commits the prepared intent before contacting that data plane.
pub fn settle(
    host: &dyn crate::Host,
    run: &mut crate::state::Run,
    dispatch: &crate::state::Dispatch,
    evidence: String,
) -> Result<()> {
    let Kind::Action { grant, .. } = &dispatch.definition.operation else {
        return Err("Expected a Report Collection Action".into());
    };
    require(
        grant.operation == Operation::ReportCollectV1
            && run.cancellation.is_none()
            && run.status.active(),
        "Expected an active Report Collection Run",
    )?;
    let outputs = receipt(dispatch, grant, evidence)?;
    run.complete(host, &dispatch.frame, &dispatch.step, outputs)?;
    run.prepare(host, run.updated_unix_ms)?;
    require(
        run.status == crate::state::Status::Succeeded,
        "Report Collection did not complete",
    )
}

pub(crate) fn receipt(
    dispatch: &crate::state::Dispatch,
    grant: &Grant,
    evidence: String,
) -> Result<BTreeMap<String, Datum>> {
    Ok(BTreeMap::from([(
        "result".into(),
        Datum::Action(ActionReceipt {
            intent_id: dispatch.intent.id.clone(),
            operation: grant.operation,
            destination: grant.destination.clone(),
            subject: dispatch.inputs["subject"].as_text()?.into(),
            revision: dispatch.inputs["revision"].as_text()?.into(),
            evidence,
        }),
    )]))
}

#[cfg(all(test, feature = "scenario-tests"))]
mod tests {
    use super::*;

    #[test]
    fn report_collection_pin_requires_the_exact_shipped_bundle_and_destination() {
        let destination = "/private/report-collection";
        let mut policy = Policy {
            schema: "af/scenario-policy@8".into(),
            adapters: BTreeMap::new(),
            task_plans: BTreeSet::new(),
            task_templates: BTreeSet::new(),
            decision_keys: BTreeMap::new(),
            nightly_releases: BTreeMap::new(),
            performance_publications: BTreeMap::new(),
            file_roots: [destination.into()].into(),
            implementation_startup: None,
        };
        let host = crate::tests::TestHost::default();
        let shipped = bundle(destination);
        assert_eq!(id(destination).unwrap(), hash(&shipped).unwrap());
        assert_ne!(
            id(destination).unwrap(),
            id("/private/other-collection").unwrap()
        );
        Pin::new(&host, shipped.clone(), policy.clone()).unwrap();
        let definition = serde_json::to_value(&shipped.definitions[&shipped.root]).unwrap();
        crate::tests::valid("scenario-v12.json", &definition);
        let mut prior = shipped.clone();
        prior.definitions.get_mut(&prior.root).unwrap().schema = "af/scenario@11".into();
        assert!(Pin::new(&host, prior, policy.clone()).is_err());
        let mut altered = shipped.clone();
        altered
            .definitions
            .get_mut(&altered.root)
            .unwrap()
            .limits
            .max_tokens = 1;
        assert!(Pin::new(&host, altered, policy.clone()).is_err());
        policy.file_roots.clear();
        assert!(Pin::new(&host, shipped, policy).is_err());
    }
}
