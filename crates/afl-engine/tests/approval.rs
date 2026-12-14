use afl_engine::approval::{
    self, Admission, AuthChallenge, Bindable, Consumer, Consumption, DecisionSpec, Error,
    GitSubject, KeyQuorum, Outcome, PreparedDecision, Proof, Quorum, RunContext, SignedDecision,
    TrustAnchor, VerifiedTrust,
};
use afl_engine::storage::{DecisionStatus, EffectKey, EffectState, FrameKey, Reservation, Store};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tempfile::tempdir;

const NOW: i64 = 1_796_000_000_000;
const REPO: &str = "PakhomovAlexander/afactory";
const OWNER: &str = "principal:owner@example.test";
const MAINTAINER: &str = "principal:maintainer@example.test";
const CI: &str = "principal:ci@example.test";
const REQUESTER: &str = "principal:requester@example.test";
const ROOT: &str = "root";
const ADMIN: &str = "admin";
const OPEN: &str = "@af/git@1.open_pr@1";
const MERGE: &str = "@af/git@1.merge@1";

#[path = "publication/mod.rs"]
mod publication;

struct Fixture {
    root: SigningKey,
    admin: SigningKey,
    owner: SigningKey,
    maintainer: SigningKey,
    ci: minisign::KeyPair,
    requester: SigningKey,
}

impl Fixture {
    fn new() -> Self {
        let key = |seed| SigningKey::from_bytes(&[seed; 32]);
        Self {
            root: key(1),
            admin: key(2),
            owner: key(3),
            maintainer: key(4),
            ci: minisign::KeyPair::generate_unencrypted_keypair().unwrap(),
            requester: key(5),
        }
    }

    fn anchor(&self) -> TrustAnchor {
        let quorum = |name: &str, key: &SigningKey| KeyQuorum {
            keys: BTreeMap::from([(name.into(), pubkey(key))]),
            threshold: 1,
        };
        TrustAnchor {
            minimum_serial: 1,
            roots: quorum(ROOT, &self.root),
            policy_admins: quorum(ADMIN, &self.admin),
        }
    }

    fn trust_document(&self) -> String {
        self.trust_document_with_pr_read(false)
    }

    fn trust_document_with_pr_read(&self, read_pr: bool) -> String {
        self.sign_trust(&self.trust_body_with_pr_read(read_pr))
    }

    fn trust_body(&self) -> String {
        self.trust_body_with_pr_read(false)
    }

    fn trust_body_with_pr_read(&self, read_pr: bool) -> String {
        let (workflow_read, package_read, effect_read) = if read_pr {
            (
                r#", "@af/git@1.fetch_pr@1""#,
                r#", "fetch_pr""#,
                r#", "read_only""#,
            )
        } else {
            ("", "", "")
        };
        format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"

[principals."{OWNER}"]
pubkey = "{}"

[principals."{MAINTAINER}"]
pubkey = "{}"

[principals."{CI}"]
pubkey = "minisign:{}"

[principals."{REQUESTER}"]
pubkey = "{}"

[owners]
owner = ["{OWNER}"]
maintainers = ["{MAINTAINER}", "{CI}", "{REQUESTER}"]
ci_owners = ["{CI}"]

[identity_directory]
"github:issue-owner" = "{OWNER}"
"github:publication-bot" = "{OWNER}"

[requester_delegates]
"{REQUESTER}" = ["{OWNER}"]

[workflows.owner]
repositories = ["{REPO}"]
allowed_ops = ["{OPEN}", "{MERGE}"]
allow_self_approval = true
sole_operator = "{OWNER}"
quorum_group = "owner"
minimum_quorum = 1
required_groups = []
protected_group = "ci_owners"
protected_paths = []

[workflows.reference]
repositories = ["{REPO}"]
allowed_ops = ["{OPEN}", "{MERGE}"{workflow_read}]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = ["ci_owners"]
protected_group = "ci_owners"
protected_paths = []

[workflows.tag_release]
repositories = ["{REPO}"]
allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[workflows.local_call]
repositories = ["{REPO}"]
allowed_ops = ["@std/notify@1.send@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[workflows.provider_call]
repositories = ["{REPO}"]
allowed_ops = ["@std/agent@1.run@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[workflows.review_fixture]
repositories = ["{REPO}"]
allowed_ops = ["@std/agent@1.run@1", "@std/exec@1.run@1", "@af/git@1.seal_snapshot@1", "@af/review@1.summarize_reviews@1", "@af/review@1.evaluate_gate@1", "@af/review@1.verify_goal@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_group = "ci_owners"
protected_paths = ["policy/**"]

[packages."@af/review@1"]
allowed_ops = ["summarize_reviews", "evaluate_gate", "verify_goal"]
allowed_effect_classes = ["read_only"]

[packages."@std/exec@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]

[packages."@std/agent@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]

[packages."@std/notify@1"]
allowed_ops = ["send"]
allowed_effect_classes = ["idempotent_notify"]

[packages."@af/git@1"]
allowed_ops = ["open_pr", "tag", "merge", "seal_snapshot"{package_read}]
allowed_effect_classes = ["reconcilable_mutation", "cas_mutation"{effect_read}]
protected_paths = [".github/**", "build.rs", ".cargo/**"]
"#,
            pubkey(&self.owner),
            pubkey(&self.maintainer),
            self.ci.pk.to_base64(),
            pubkey(&self.requester)
        )
    }

    fn sign_trust(&self, body: &str) -> String {
        let bytes = VerifiedTrust::signing_bytes(body).unwrap();
        let root = proof(ROOT, &self.root, &bytes);
        let admin = proof(ADMIN, &self.admin, &bytes);
        format!(
            r#"root_signatures = [{{ signer = "{ROOT}", signature = "{}" }}]
policy_admin_signatures = [{{ signer = "{ADMIN}", signature = "{}" }}]
{body}"#,
            root.signature, admin.signature
        )
    }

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

fn pubkey(key: &SigningKey) -> String {
    format!(
        "ed25519:{}",
        af_contracts::hex::encode(key.verifying_key().as_bytes())
    )
}

fn proof(signer: &str, key: &SigningKey, bytes: &[u8]) -> Proof {
    Proof {
        signer: signer.into(),
        signature: format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(key.sign(bytes).to_bytes())
        ),
    }
}

fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

fn run(trust: &VerifiedTrust, owner: bool) -> RunContext {
    let (workflow, principal) = if owner {
        ("owner", OWNER)
    } else {
        ("reference", REQUESTER)
    };
    RunContext {
        pin_digest: digest('1'),
        trust_digest: trust.digest().to_owned(),
        trust_serial: trust.serial(),
        workflow: workflow.into(),
        run_id: format!("run_{workflow}"),
        repository: REPO.into(),
        inputs_digest: digest('2'),
        on_behalf_of: principal.into(),
        started_by: principal.into(),
    }
}

fn start(store: &mut Store, fixture: &Fixture, run: &RunContext, admission: &Admission<'_>) {
    let challenge =
        approval::issue_auth_challenge(store, run.clone(), admission.trust, admission.revoked, NOW)
            .unwrap();
    let key = if run.on_behalf_of == OWNER {
        &fixture.owner
    } else {
        &fixture.requester
    };
    let response = proof(&run.on_behalf_of, key, &challenge.signing_bytes().unwrap());
    approval::admit_requester(
        store,
        run,
        challenge.nonce(),
        &response,
        admission.trust,
        admission.revoked,
        NOW,
    )
    .unwrap();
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

fn signed(
    prepared: &PreparedDecision,
    choice: &str,
    signatures: impl FnOnce(&[u8]) -> Vec<Proof>,
) -> SignedDecision {
    let bytes = prepared.signing_bytes(choice).unwrap();
    SignedDecision {
        schema: "afl/signed-decision@3".into(),
        signatures: signatures(&bytes),
        canonical_preimage_jcs: String::from_utf8(bytes).unwrap(),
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
        Err(Error::Expired)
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

    let signed = fixture.sign_trust(&format!("{}{grants}", fixture.trust_body()));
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

#[path = "approval/execution.rs"]
mod execution;
