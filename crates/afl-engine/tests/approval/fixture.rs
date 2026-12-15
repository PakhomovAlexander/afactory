use afl_engine::{
    approval::{
        self, Admission, KeyQuorum, PreparedDecision, Proof, RunContext, SignedDecision,
        TrustAnchor, VerifiedTrust,
    },
    storage::Store,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use std::collections::BTreeMap;

pub(super) const NOW: i64 = 1_796_000_000_000;
pub(super) const REPO: &str = "PakhomovAlexander/afactory";
pub(super) const OWNER: &str = "principal:owner@example.test";
pub(super) const MAINTAINER: &str = "principal:maintainer@example.test";
pub(super) const CI: &str = "principal:ci@example.test";
pub(super) const REQUESTER: &str = "principal:requester@example.test";
pub(super) const ROOT: &str = "root";
pub(super) const ADMIN: &str = "admin";
pub(super) const OPEN: &str = "@af/git@1.open_pr@1";
pub(super) const MERGE: &str = "@af/git@1.merge@1";

pub(super) struct Fixture {
    pub(super) root: SigningKey,
    pub(super) admin: SigningKey,
    pub(super) owner: SigningKey,
    pub(super) maintainer: SigningKey,
    pub(super) ci: minisign::KeyPair,
    pub(super) requester: SigningKey,
}

impl Fixture {
    pub(super) fn new() -> Self {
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

    pub(super) fn anchor(&self) -> TrustAnchor {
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

    pub(super) fn trust_document(&self) -> String {
        self.trust_document_with_pr_read(false)
    }

    pub(super) fn trust_document_with_pr_read(&self, read_pr: bool) -> String {
        self.sign_trust(&self.trust_body_with_pr_read(read_pr))
    }

    pub(super) fn trust_body(&self) -> String {
        self.trust_body_with_pr_read(false)
    }

    pub(super) fn trust_body_with_pr_read(&self, read_pr: bool) -> String {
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

[workflows.subrun_parent]
repositories = ["{REPO}"]
allowed_ops = ["@std/control@1.spawn_subrun@1", "@af/github@2.fetch_issue@2"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[workflows.subrun_child]
repositories = ["{REPO}"]
allowed_ops = ["@std/control@1.spawn_subrun@1", "@af/github@2.fetch_issue@2"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []

[workflows.subrun_leaf]
repositories = ["{REPO}"]
allowed_ops = ["@af/github@2.fetch_issue@2"]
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

[packages."@std/control@1"]
allowed_ops = ["spawn_subrun"]
allowed_effect_classes = ["pure"]

[packages."@af/github@2"]
allowed_ops = ["fetch_issue"]
allowed_effect_classes = ["read_only"]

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

    pub(super) fn sign_trust(&self, body: &str) -> String {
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
}

pub(super) fn pubkey(key: &SigningKey) -> String {
    format!(
        "ed25519:{}",
        af_contracts::hex::encode(key.verifying_key().as_bytes())
    )
}

pub(super) fn proof(signer: &str, key: &SigningKey, bytes: &[u8]) -> Proof {
    Proof {
        signer: signer.into(),
        signature: format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(key.sign(bytes).to_bytes())
        ),
    }
}

pub(super) fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

pub(super) fn run(trust: &VerifiedTrust, owner: bool) -> RunContext {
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

pub(super) fn start(
    store: &mut Store,
    fixture: &Fixture,
    run: &RunContext,
    admission: &Admission<'_>,
) {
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

pub(super) fn signed(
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
