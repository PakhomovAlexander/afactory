# AFL approvals on one host

The `afl_engine::approval` Rust API uses the private SQLite Store `afl/store@22`.
It admits requester identities, prepares decisions, verifies offline signatures, and
consumes a decision in the same transaction that reserves its effect. A Store written
as `afl/store@20` is refused. The API explicitly refuses signatures under
`afl/signed-decision@2`. Prepare a fresh decision before obtaining a signature.

## Host and trust

The embedding host supplies the authenticated Pin and run context, a UTC clock,
a current additive principal revocation set, and current consumer state. Use a host
trust anchor provisioned outside the repository. The anchor names root and
policy-admin public keys, independent signature thresholds, and the minimum accepted
serial. Keep private keys in signer-controlled storage.

`VerifiedTrust::signing_bytes` renders the canonical body of an `afl-trust/1` TOML
document. The `root_signatures` and `policy_admin_signatures` arrays are detached
from this body. `VerifiedTrust::verify` authenticates both thresholds over the same
body and checks expiry and serial. Each proof has a `signer` and a `signature`.
Use `ed25519:<lowercase public-key hex>` with
`ed25519:<unpadded base64url signature>`, or `minisign:<base64 public key>` with
the full detached minisign signature text.

The signed body holds principal keys, owner groups, identity directories, delegation,
workflow scope, and package ceilings. The workflow specifies repositories, exact
consumer operations, minimum quorum, required groups, and any sole operator.
Protected-path globs come from the applicable package and workflow. An exact package
ceiling takes precedence over its namespace wildcard.

For a one-person Afactory workflow, restrict the signed workflow scope to
`PakhomovAlexander/afactory`, name the owner as `sole_operator`, set a minimum quorum of
one in a group containing that owner, and explicitly set `allow_self_approval = true`.
Each approval still requires the owner's signature over the exact prepared choice.
If policy requires an independent protected-path signer, that decision escalates in
a one-person workflow. A reference workflow can instead require a maintainer vote
and a separate CI owner vote even when the groups overlap.

## Request and decision flow

1. Use `issue_auth_challenge` with the resolved run context, including the Pin's
   trust digest and serial and the digest of the exact inputs. Show the requester
   `AuthChallenge::signing_bytes`. Reload an unconsumed challenge with
   `inspect_auth_challenge`. `admit_requester` checks the detached signature and in
   one transaction stores the proof and inserts the run. A replay cannot start a run.
2. Use `prepare` with explicit authorized choices, the resolved exclusions and
   quorum, and the typed consumer arguments. Unsatisfiable authority is rejected
   before a pending decision exists. The prepared decision survives restart with the
   same frame key and nonce. `inspect` reloads the decision and its disposition.
3. Show the selected choice, authorized choices, authority, and canonical consumer
   arguments to each signer. `PreparedDecision::signing_bytes` returns the exact
   UTF-8 bytes, without a trailing newline. Signers can compute SHA-256 locally
   before creating a detached signature over those bytes.
4. At consumption, derive the business arguments and Git subject from current
   state. For Git mutation that includes repository, base, head, cumulative diff
   digest and the complete sorted changed paths. Pass that data to `consume`.
   Only `Approved(Reservation::Send)` authorizes the host to attempt dispatch.
   Use the exact reserved request and enforce base/head preconditions at dispatch.
   A replay permits reconciliation. A signed denial records its receipt and
   reserves no effect. `inspect_receipt` returns the first recorded receipt.

The Rust API is the entry point in this source snapshot. The host is responsible
for resolving the verified Pin, mapping platform identities, and enforcing Git
preconditions when dispatching. Public wire examples are under
[`fixtures/afl-approval`](../fixtures/afl-approval).

## Structural replay

The engine's `reducer::Program` API takes a loaded package closure and compiles its
verified IR. It writes an `afl/structural-run@1` header that binds the IR and closure
digests, input values, and policy values. Resume loads the recorded bindings
and verifies the same program and closure digests. Completed structural frames use `afl/structural-checkpoint@1`
records, with iteration epochs in the keys of nested revise frames.

This entry point evaluates structural IR and refuses live call and decision
boundaries. The approval API above requires separately admitted host and
connector authority before dispatch.

## Executing compiled workflows

An embedding host compiles the locked source with `reducer::Program`, then calls
`execution_context` to bind the compiler IR, package closure, inputs, policy,
signed trust and machine operation declarations to the requester challenge.
After requester admission, `Program::execute` starts or resumes that exact run
against the admitted Store. The host supplies its currently usable clock evidence,
revocations, scoped adapters, and any signed responses to prepared decisions.
The boot evidence must use a sleep-aware clock with a calibrated UTC upper bound
and a validated slew ceiling. A changed or regressed boot identity refuses dispatch.

The Store reserves the attempt ceiling and effect identity in the transaction
that consumes a matching positive receipt. A separate atomic launch claim lets
a fresh process dispatch a reservation that had not reached launch. Once a claim
exists, the reducer consults the adapter by the original effect identity. It
checkpoints completed results after validating the compiled result type. An
expired receipt can verify an already launched effect for reconciliation while
live authorization and the run deadline still permit inspection. An
inconclusive observation leaves the frame unresolved and its ceiling reserved.
Ceilings are tracked in integer microdollars and tokens. The reducer keeps the
reserved ceiling even for completed calls and does not automatically retry an
uncertain dispatch.

A `Host` checks the live operation and target and supplies the corresponding
adapter declaration. The host is responsible for enforcing provider and tool
authority, per-call timeout and cancellation, and the effect identity at the
remote sink. Git publication requires a freshly derived cumulative subject as
well as a signed receipt. Remote adapters must provide any operation-specific
atomic compare-and-swap and authoritative reconciliation.
