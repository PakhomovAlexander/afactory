use afl_engine::approval::{
    self, Admission, AuthChallenge, Bindable, Consumer, Consumption, DecisionSpec, Error,
    GitSubject, Outcome, PreparedDecision, Proof, Quorum, RunContext, SignedDecision,
    VerifiedTrust,
};
use afl_engine::storage::{DecisionStatus, EffectKey, EffectState, FrameKey, Reservation, Store};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tempfile::tempdir;

#[path = "approval/fixture.rs"]
mod fixture;
use fixture::*;

#[path = "approval/report.rs"]
mod report;

#[path = "publication/mod.rs"]
mod publication;

impl Fixture {
    fn trust(&self) -> VerifiedTrust {
        VerifiedTrust::verify(&self.trust_document(), &self.anchor(), NOW).unwrap()
    }

    fn ci_proof(&self, bytes: &[u8]) -> Proof {
        Proof {
            signer: CI.into(),
            signature: minisign::sign(Some(&self.ci.pk), &self.ci.sk, bytes, None, None)
                .unwrap()
                .into_string(),
        }
    }
}

fn spec(run: &RunContext, paths: &[&str]) -> DecisionSpec {
    let owner = run.workflow == "owner";
    DecisionSpec {
        run_id: run.run_id.clone(),
        frame: FrameKey::new("fk1:approve").unwrap(),
        step_id: "approve".into(),
        expires_at_ms: NOW + 100,
        choices: BTreeSet::from(["deny".into(), "open_pr".into()]),
        authorized_choices: BTreeSet::from(["open_pr".into()]),
        quorum: Quorum {
            group: if owner { "owner" } else { "maintainers" }.into(),
            k: 1,
        },
        require_groups: if owner {
            BTreeSet::new()
        } else {
            BTreeSet::from(["ci_owners".into()])
        },
        all_of_groups: BTreeSet::new(),
        exclude_principals: BTreeSet::new(),
        prompt_digest: digest('3'),
        consumer: Consumer {
            frame: FrameKey::new("fk1:open").unwrap(),
            op_id: OPEN.into(),
            args: BTreeMap::from([("title".into(), Bindable::Text("Exact PR title".into()))]),
            git: Some(GitSubject {
                repository: run.repository.clone(),
                base: "a".repeat(40),
                head: "b".repeat(40),
                cumulative_diff_digest: digest('4'),
                changed_paths: paths.iter().map(|path| (*path).into()).collect(),
            }),
            memory_snapshots: Vec::new(),
        },
    }
}

fn consume(
    store: &mut Store,
    prepared: &PreparedDecision,
    choice: &str,
    receipt: &SignedDecision,
    consumer: &Consumer,
    effect: &str,
    admission: &Admission<'_>,
) -> approval::Result<Outcome> {
    approval::consume(
        store,
        Consumption {
            key: &prepared.key().unwrap(),
            choice,
            receipt,
            current: consumer,
            effect: EffectKey {
                authority_instance_id: "local".into(),
                effect_id: effect.into(),
            },
            idempotency_key: format!("idem_{effect}"),
        },
        admission,
    )
}

#[test]
fn owner_approves_exact_bytes_and_crash_replay_can_only_reconcile() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let revoked = BTreeSet::new();
    let admission = Admission {
        trust: &trust,
        revoked: &revoked,
        now_ms: NOW,
    };
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run = run(&trust, true);
    start(&mut store, &fixture, &run, &admission);
    let spec = spec(&run, &["src/main.rs"]);
    let first = approval::prepare(&mut store, &spec, &admission).unwrap();
    assert_eq!(first.diff_digest().unwrap(), Some(digest('4')));
    let receipt = signed(&first, "open_pr", |bytes| {
        vec![proof(OWNER, &fixture.owner, bytes)]
    });
    drop(store);
    let mut store = Store::open(&path).unwrap();
    let (after, state) = approval::inspect(&store, &first.key().unwrap()).unwrap();
    assert_eq!(state, DecisionStatus::Pending);
    assert_eq!(after, first);
    assert_eq!(
        approval::prepare(&mut store, &spec, &admission).unwrap(),
        first
    );
    assert_eq!(
        receipt.canonical_preimage_jcs.as_bytes(),
        after.signing_bytes("open_pr").unwrap()
    );
    assert!(after.verify("open_pr", &receipt, &run, &admission).unwrap());

    let mut changed = spec.consumer.clone();
    changed.git.as_mut().unwrap().base = "c".repeat(40);
    assert!(matches!(
        consume(
            &mut store, &after, "open_pr", &receipt, &changed, "stale", &admission
        ),
        Err(Error::Binding)
    ));
    let mut changed = spec.consumer.clone();
    changed
        .args
        .insert("title".into(), Bindable::Text("Different".into()));
    assert!(matches!(
        consume(
            &mut store, &after, "open_pr", &receipt, &changed, "changed", &admission
        ),
        Err(Error::Binding)
    ));
    let mut changed = spec.consumer.clone();
    changed.op_id = "@af/git@1.merge@1".into();
    assert!(matches!(
        consume(
            &mut store, &after, "open_pr", &receipt, &changed, "wrong", &admission
        ),
        Err(Error::Binding)
    ));
    let mut changed = spec.consumer.clone();
    changed.frame = FrameKey::new("fk1:another").unwrap();
    assert!(matches!(
        consume(
            &mut store, &after, "open_pr", &receipt, &changed, "frame", &admission
        ),
        Err(Error::Binding)
    ));
    assert_eq!(
        approval::inspect(&store, &after.key().unwrap()).unwrap().1,
        DecisionStatus::Pending
    );
    assert_eq!(
        consume(
            &mut store,
            &after,
            "open_pr",
            &receipt,
            &spec.consumer,
            "open",
            &admission
        )
        .unwrap(),
        Outcome::Approved(Reservation::Send)
    );
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        consume(
            &mut store,
            &after,
            "open_pr",
            &receipt,
            &spec.consumer,
            "open",
            &admission
        )
        .unwrap(),
        Outcome::Approved(Reservation::Replay(EffectState::Reserved))
    );
    let recorded = approval::inspect_receipt(&store, &after.key().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(recorded).unwrap(),
        serde_json::to_value(&receipt).unwrap()
    );

    assert!(matches!(
        consume(
            &mut store,
            &after,
            "open_pr",
            &receipt,
            &spec.consumer,
            "different",
            &admission
        ),
        Err(Error::Store(afl_engine::storage::Error::ReceiptUsed))
    ));
    assert!(
        store
            .effect(&EffectKey {
                authority_instance_id: "local".into(),
                effect_id: "different".into()
            })
            .unwrap()
            .is_none()
    );
}

#[test]
fn reference_requires_distinct_current_signers_for_protected_paths() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let revoked = BTreeSet::new();
    let admission = Admission {
        trust: &trust,
        revoked: &revoked,
        now_ms: NOW,
    };
    let dir = tempdir().unwrap();
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let run = run(&trust, false);
    start(&mut store, &fixture, &run, &admission);
    let mut spec = spec(&run, &[".github/workflows/release.yml"]);
    spec.require_groups.clear();
    assert!(matches!(
        approval::prepare(&mut store, &spec, &admission),
        Err(Error::Trust(_))
    ));
    spec.require_groups.insert("ci_owners".into());
    let only_ci = BTreeSet::from([MAINTAINER.into()]);
    let unsat = Admission {
        revoked: &only_ci,
        ..admission
    };
    assert!(matches!(
        approval::prepare(&mut store, &spec, &unsat),
        Err(Error::Unsatisfiable)
    ));
    let prepared = approval::prepare(&mut store, &spec, &admission).unwrap();
    let one = signed(&prepared, "open_pr", |bytes| vec![fixture.ci_proof(bytes)]);
    assert!(matches!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &one,
            &spec.consumer,
            "one",
            &admission
        ),
        Err(Error::Quorum)
    ));
    let mut duplicate = one.clone();
    duplicate.signatures.push(duplicate.signatures[0].clone());
    assert!(matches!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &duplicate,
            &spec.consumer,
            "duplicate",
            &admission
        ),
        Err(Error::DuplicatePrincipal)
    ));
    let excluded = signed(&prepared, "open_pr", |bytes| {
        vec![
            proof(REQUESTER, &fixture.requester, bytes),
            fixture.ci_proof(bytes),
        ]
    });
    assert!(matches!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &excluded,
            &spec.consumer,
            "excluded",
            &admission
        ),
        Err(Error::Excluded)
    ));
    let both = signed(&prepared, "open_pr", |bytes| {
        vec![
            proof(MAINTAINER, &fixture.maintainer, bytes),
            fixture.ci_proof(bytes),
        ]
    });
    assert!(matches!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &both,
            &spec.consumer,
            "revoked",
            &unsat
        ),
        Err(Error::Excluded)
    ));
    let mut legacy = both.clone();
    legacy.schema = "afl/signed-decision@2".into();
    assert!(matches!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &legacy,
            &spec.consumer,
            "legacy",
            &admission
        ),
        Err(Error::Legacy)
    ));
    let late = Admission {
        now_ms: spec.expires_at_ms,
        ..admission
    };
    assert!(matches!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &both,
            &spec.consumer,
            "expired",
            &late
        ),
        Err(Error::PendingExpired)
    ));
    assert_eq!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &both,
            &spec.consumer,
            "both",
            &admission
        )
        .unwrap(),
        Outcome::Approved(Reservation::Send)
    );
}

#[test]
fn signed_denial_is_durable_and_cannot_endorse_the_consumer() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let revoked = BTreeSet::new();
    let admission = Admission {
        trust: &trust,
        revoked: &revoked,
        now_ms: NOW,
    };
    let dir = tempdir().unwrap();
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let run = run(&trust, true);
    start(&mut store, &fixture, &run, &admission);
    let spec = spec(&run, &["src/lib.rs"]);
    let prepared = approval::prepare(&mut store, &spec, &admission).unwrap();
    let denial = signed(&prepared, "deny", |bytes| {
        vec![proof(OWNER, &fixture.owner, bytes)]
    });
    assert!(matches!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &denial,
            &spec.consumer,
            "wrong_choice",
            &admission
        ),
        Err(Error::Binding)
    ));
    assert_eq!(
        consume(
            &mut store,
            &prepared,
            "deny",
            &denial,
            &spec.consumer,
            "deny",
            &admission
        )
        .unwrap(),
        Outcome::Denied
    );
    assert_eq!(
        approval::inspect(&store, &prepared.key().unwrap())
            .unwrap()
            .1,
        DecisionStatus::Denied
    );
    let approval = signed(&prepared, "open_pr", |bytes| {
        vec![proof(OWNER, &fixture.owner, bytes)]
    });
    assert!(matches!(
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &approval,
            &spec.consumer,
            "open",
            &admission
        ),
        Err(Error::Store(afl_engine::storage::Error::StaleDecision))
    ));
}

#[test]
fn a_decision_whose_frame_has_a_checkpoint_is_not_prepared_again() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let revoked = BTreeSet::new();
    let admission = Admission {
        trust: &trust,
        revoked: &revoked,
        now_ms: NOW,
    };
    let dir = tempdir().unwrap();
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let run = run(&trust, true);
    start(&mut store, &fixture, &run, &admission);
    let spec = spec(&run, &["src/lib.rs"]);
    // Another process expired the decision and committed this checkpoint.
    store
        .record_checkpoint(&run.run_id, &spec.frame, b"{}")
        .unwrap();
    let result = approval::prepare(&mut store, &spec, &admission);
    assert!(
        matches!(
            result,
            Err(Error::Store(afl_engine::storage::Error::Conflict(
                "decision checkpoint"
            )))
        ),
        "{result:?}"
    );
}

#[test]
fn an_expired_decision_of_a_revoked_requester_is_a_trust_error() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let none = BTreeSet::new();
    let admission = Admission {
        trust: &trust,
        revoked: &none,
        now_ms: NOW,
    };
    let dir = tempdir().unwrap();
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let run = run(&trust, true);
    start(&mut store, &fixture, &run, &admission);
    let spec = spec(&run, &["src/lib.rs"]);
    let prepared = approval::prepare(&mut store, &spec, &admission).unwrap();
    let vote = signed(&prepared, "open_pr", |bytes| {
        vec![proof(OWNER, &fixture.owner, bytes)]
    });
    let requester = BTreeSet::from([run.on_behalf_of.clone()]);
    let mut consume_expired = |revoked: &BTreeSet<String>| {
        consume(
            &mut store,
            &prepared,
            "open_pr",
            &vote,
            &spec.consumer,
            "open",
            &Admission {
                trust: &trust,
                revoked,
                now_ms: spec.expires_at_ms,
            },
        )
    };
    assert!(matches!(consume_expired(&none), Err(Error::PendingExpired)));
    assert!(matches!(consume_expired(&requester), Err(Error::Trust(_))));
}

#[test]
fn requester_challenge_is_durable_single_use_and_binds_principal_and_inputs() {
    let fixture = Fixture::new();
    let trust = fixture.trust();
    let revoked = BTreeSet::new();
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let run = run(&trust, false);
    let challenge =
        approval::issue_auth_challenge(&mut store, run.clone(), &trust, &revoked, NOW).unwrap();
    let bytes = challenge.signing_bytes().unwrap();
    let response = proof(OWNER, &fixture.owner, &bytes);
    let mut changed = run.clone();
    changed.on_behalf_of = OWNER.into();
    assert!(matches!(
        challenge.verify(&changed, &response, &trust, &revoked, NOW),
        Err(Error::Challenge)
    ));
    changed = run.clone();
    changed.inputs_digest = digest('6');
    assert!(matches!(
        challenge.verify(&changed, &response, &trust, &revoked, NOW),
        Err(Error::Challenge)
    ));
    assert!(matches!(
        challenge.verify(&run, &response, &trust, &revoked, NOW + 300_000),
        Err(Error::Challenge)
    ));
    schema_valid("auth-challenge-preimage-v1", &challenge);
    let mut bad = serde_json::to_value(&challenge).unwrap();
    bad["schema"] = json!("afl/auth-challenge-preimage@0");
    assert!(!schema_is_valid("auth-challenge-preimage-v1", &bad));
    drop(store);
    let mut store = Store::open(&path).unwrap();
    let read: AuthChallenge = approval::inspect_auth_challenge(&store, challenge.nonce()).unwrap();
    assert_eq!(read.signing_bytes().unwrap(), bytes);
    approval::admit_requester(
        &mut store,
        &run,
        challenge.nonce(),
        &response,
        &trust,
        &revoked,
        NOW,
    )
    .unwrap();
    assert!(matches!(
        approval::admit_requester(
            &mut store,
            &run,
            challenge.nonce(),
            &response,
            &trust,
            &revoked,
            NOW
        ),
        Err(Error::Challenge)
    ));
}

#[test]
fn trust_requires_both_host_anchored_thresholds_and_current_serial() {
    let fixture = Fixture::new();
    let document = fixture.trust_document();
    let mut anchor = fixture.anchor();
    anchor.roots.threshold = 2;
    anchor
        .roots
        .keys
        .insert("other_root".into(), pubkey(&fixture.maintainer));
    assert!(matches!(
        VerifiedTrust::verify(&document, &anchor, NOW),
        Err(Error::Trust(_))
    ));
    let mut anchor = fixture.anchor();
    anchor
        .policy_admins
        .keys
        .insert(ADMIN.into(), pubkey(&fixture.maintainer));
    assert!(matches!(
        VerifiedTrust::verify(&document, &anchor, NOW),
        Err(Error::Signature)
    ));
    let mut anchor = fixture.anchor();
    anchor.minimum_serial = 2;
    assert!(matches!(
        VerifiedTrust::verify(&document, &anchor, NOW),
        Err(Error::Trust(_))
    ));
    let modified = document.replace("allow_self_approval = true", "allow_self_approval = false");
    assert!(matches!(
        VerifiedTrust::verify(&modified, &fixture.anchor(), NOW),
        Err(Error::Signature)
    ));
    assert!(matches!(
        VerifiedTrust::verify(&document, &fixture.anchor(), i64::MAX),
        Err(Error::Trust(_))
    ));
}

#[test]
fn grant_trust_preimages_match_and_sign_every_grant_field() {
    use afl_ir::trust::{TrustAnchor as IrAnchor, VerifiedTrust as IrTrust};

    let fixture = Fixture::new();
    let anchor = fixture.anchor();
    let ir_anchor: IrAnchor =
        serde_json::from_value(serde_json::to_value(&anchor).unwrap()).unwrap();
    let revoked = BTreeSet::new();
    let absent = fixture.trust_document();
    let empty = format!("{absent}\n[grants]\n");
    let baseline = VerifiedTrust::signing_bytes(&absent).unwrap();
    let baseline_trust = VerifiedTrust::verify(&absent, &anchor, NOW).unwrap();
    assert!(
        serde_json::from_slice::<Value>(&baseline)
            .unwrap()
            .get("grants")
            .is_none()
    );
    for document in [&absent, &empty] {
        assert_eq!(VerifiedTrust::signing_bytes(document).unwrap(), baseline);
        assert_eq!(IrTrust::signing_bytes(document).unwrap(), baseline);
        let trust = VerifiedTrust::verify(document, &anchor, NOW).unwrap();
        assert_eq!(trust.digest(), baseline_trust.digest());
        assert!(trust.grant_delegation("owner", "send").is_none());
        assert!(
            IrTrust::verify(document, &ir_anchor, &revoked, NOW)
                .unwrap()
                .grant_delegation("owner", "send")
                .is_none()
        );
    }

    let grants = r#"
[grants.owner.send]
authority_group = "owner"
allowed_ops = ["@std/notify@1.send@1"]
max_sends = 2
scope_keys = ["repo"]
"#;
    let unsigned = format!("{absent}{grants}");
    assert!(matches!(
        VerifiedTrust::verify(&unsigned, &anchor, NOW),
        Err(Error::Signature)
    ));
    assert!(IrTrust::verify(&unsigned, &ir_anchor, &revoked, NOW).is_err());

    let signed = fixture.sign_trust(&format!(
        "{}{grants}",
        fixture.trust_body_with_pr_read(false)
    ));
    let bytes = VerifiedTrust::signing_bytes(&signed).unwrap();
    assert_eq!(IrTrust::signing_bytes(&signed).unwrap(), bytes);
    assert_ne!(bytes, baseline);
    let trust = VerifiedTrust::verify(&signed, &anchor, NOW).unwrap();
    let ir_trust = IrTrust::verify(&signed, &ir_anchor, &revoked, NOW).unwrap();
    assert_ne!(trust.digest(), baseline_trust.digest());
    let expected = json!({
        "authority_group": "owner",
        "allowed_ops": ["@std/notify@1.send@1"],
        "max_sends": 2,
        "scope_keys": ["repo"]
    });
    for grant in [
        trust.grant_delegation("owner", "send"),
        ir_trust.grant_delegation("owner", "send"),
    ] {
        assert_eq!(serde_json::to_value(grant.unwrap()).unwrap(), expected);
    }
    for (original, altered) in [
        (
            "authority_group = \"owner\"",
            "authority_group = \"maintainers\"",
        ),
        (
            "allowed_ops = [\"@std/notify@1.send@1\"]",
            "allowed_ops = []",
        ),
        ("max_sends = 2", "max_sends = 3"),
        ("scope_keys = [\"repo\"]", "scope_keys = []"),
    ] {
        let tampered = signed.replace(original, altered);
        assert!(matches!(
            VerifiedTrust::verify(&tampered, &anchor, NOW),
            Err(Error::Signature)
        ));
        assert!(IrTrust::verify(&tampered, &ir_anchor, &revoked, NOW).is_err());
    }
}

fn workspace() -> std::path::PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn schema_is_valid(name: &str, value: &Value) -> bool {
    let root = workspace().join("schemas");
    let bytes = std::fs::read(root.join(format!("afl-{name}.json"))).unwrap();
    let schema: Value = serde_json::from_slice(&bytes).unwrap();
    jsonschema::validator_for(&schema).unwrap().is_valid(value)
}

fn schema_valid(name: &str, value: &impl Serialize) {
    assert!(
        schema_is_valid(name, &serde_json::to_value(value).unwrap()),
        "{name}"
    );
}

#[test]
fn prepared_fixture_and_public_signing_bytes_are_canonical() {
    let fixture = include_str!("../../../fixtures/afl-approval/prepared-decision.json");
    let prepared: PreparedDecision = serde_json::from_str(fixture).unwrap();
    assert_eq!(prepared.diff_digest().unwrap(), None);
    let bytes = prepared.signing_bytes("open_pr").unwrap();
    assert_eq!(
        bytes,
        include_bytes!("../../../fixtures/afl-approval/decision-preimage.jcs")
    );
    schema_valid("prepared-decision-v1", &prepared);
    schema_valid(
        "decision-preimage-v3",
        &serde_json::from_slice::<Value>(&bytes).unwrap(),
    );
    let keys = Fixture::new();
    let receipt = signed(&prepared, "open_pr", |bytes| {
        vec![proof(OWNER, &keys.owner, bytes)]
    });
    schema_valid("signed-decision-v3", &receipt);
    let mut bad = serde_json::to_value(receipt).unwrap();
    bad["schema"] = json!("afl/signed-decision@2");
    assert!(!schema_is_valid("signed-decision-v3", &bad));
    let mut bad: Value = serde_json::from_str(fixture).unwrap();
    bad["preimage"]["unexpected"] = json!(true);
    assert!(!schema_is_valid("prepared-decision-v1", &bad));
    assert!(serde_json::from_value::<PreparedDecision>(bad).is_err());
    assert_eq!(
        Bindable::Int(i64::MIN).signing_bytes().unwrap(),
        br#"{"$i64":"-9223372036854775808"}"#
    );
    assert_eq!(
        Bindable::Uri("HTTP://EXAMPLE.TEST/%7e".into())
            .signing_bytes()
            .unwrap(),
        br#"{"$uri":"http://example.test/~"}"#
    );
    assert_ne!(
        Bindable::Principal(OWNER.into()).signing_bytes().unwrap(),
        Bindable::Text(OWNER.into()).signing_bytes().unwrap()
    );
    assert!(
        Bindable::Record(BTreeMap::from([(
            "$principal".into(),
            Bindable::Text(OWNER.into())
        )]))
        .signing_bytes()
        .is_err()
    );
    assert_eq!(
        String::from_utf8(
            Bindable::Record(BTreeMap::from([
                ("\u{10000}".into(), Bindable::Bool(true)),
                ("\u{e000}".into(), Bindable::Optional(None)),
            ]))
            .signing_bytes()
            .unwrap()
        )
        .unwrap(),
        "{\"\u{10000}\":true,\"\u{e000}\":null}",
    );
}
