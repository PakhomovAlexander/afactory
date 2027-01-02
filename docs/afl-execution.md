# Protected AFL execution on one host

**Local implementation. Platform qualification is required before deployment.**
This is a service contract for an isolated worker. It does not provision a host,
change an existing installation or grant permission to execute a job.
[Design decision](adr/2026-12-29-attest-admitted-afl-execution.md)

## What the requester sees

A requester can author, check, compile and simulate AFL. The receiving application
records the intended work before submission and supplies the expected job to
AFactory. Only the service can run it. If admission is missing, denied, expired
or withdrawn, stop. Never interpret the program or its IR in Python, generate
an equivalent workflow, switch providers, request a technical grant or retry
through another runner. A hold requires a new owner decision and a fresh job.

The client receives either a verified result, a pending state or a refusal.
There is no signing prompt, key selection, setup dialog or request for elevated
privileges. The service must already have its identities and provider access.
The implementation refuses unavailable routes. It cannot prevent a person with
the source and independent resources from computing the same answer elsewhere.

## AFactory interfaces

The integration supplies the job from its own trusted request. It never takes
the expected job, expected work, trust root or public key from the author or
the delivered evidence. A managed launcher can use the following commands with
closed standard input. The receiving application never executes an agent's
copy of the verifier.

```sh
af lang run review.afl --inputs inputs.json --job JOB_ID --json
af lang start PIN_DIGEST --inputs inputs.json --job JOB_ID --json
af lang execution verify --job JOB_ID --source review.afl --json
af lang execution export --job JOB_ID --out review.afproof --json
af lang execution verify --job JOB_ID --bundle review.afproof --result result.json --json
af lang execution verify --offline --job JOB_ID --bundle review.afproof --result result.json --json
```

The first two commands are alternatives. Both require the assigned service identity
and an already installed, signed, safe Pin. Either `--job` or enrollment selects
the protected path. An explicit job without a service fails closed. An unenrolled
host retains existing authoring and ordinary run behavior. An ordinary run has no
protected execution proof. A protected consumer must always require one.

On a managed host, the independently provisioned job authorizes the exact
input bytes. AFactory checks their digest and canonical encoding before
claiming the job. Neither managed entry point needs the requester to sign.
A signature supplied to managed `start` must still verify. The ordinary
`start` path continues to enforce the host's `require_inputs_signature` setting.

A successful managed run returns `afl/verified-result@1`. The result bytes are
canonical JSON of the terminal outputs, excluding the CLI wrapper and any
trailing newline. The service retains these bytes in the job record. Managed
status, wait, watch and trace read the verified completion, with no raw trace
fallback. Host diagnostics (`doctor`), revision state and raw artifact listing
or export are unavailable on these hosts. Before completion a missing
receipt gives `E_PROOF_PENDING`.
A committed native failure gives `E_EXECUTION_FAILED`. An unresolved provider
dispatch gives `E_UNCERTAIN_DISPATCH`. Its usage and outcome remain unknown.
The runner holds an exclusive lock on the claim from publication through
completion. Recovery returns pending while that owner is active. After it
exits, recovery treats a launched request with no durable provider reply
as uncertain. It never resends the request. A recorded completion without
usable metering gives `E_INCOMPLETE_EXECUTION`. A recorded failure retains
any observed usage. An explicit zero is distinct from a missing measurement.
When the runner confirms that a request was refused before any POST bytes
left the host, it records a failure without provider usage. If it could
not read the authority, the runner reports a block without publishing a
permanent failure. Restoring access cannot restart the spent job. Once a
partial POST may have reached the provider, a lost reply stays uncertain.
An unsealable checkpoint gives `E_SIZE_LIMIT` for oversized evidence or
`E_INCOMPLETE_EXECUTION` for missing or inconsistent native observations.
Corrupt records give `E_INVALID_EXECUTION_PROOF`. No rejection releases output.
If the runner crashes before recording a failure for other readers, it can
detect the failure from its private Store. Other readers may see pending
until resume records the failure. Resume may also finish sealing an existing
successful checkpoint under unchanged authority. It cannot run a step.
Existing interactive approvals, grant overrides, SSH
placement, worker, migration, decision and publication routes are unavailable
for protected runs. Static compile output remains portable.

The verifier returns `afl/execution-verification@1`. Without files it reads the
committed proof and result. Supplied files must arrive together. A live check
also compares those bytes with the committed copies. Optional `--source`
reopens the AFL and pinned import closure offline. Export copies only the proof
to a new private file and never overwrites a destination. An authorized service
delivers the immutable result separately. None of these checks can execute
AFL, contact a provider, issue a grant or repair evidence.

| Exit | Verifier outcome | Consumer behavior |
| --- | --- | --- |
| 0 | Live match for the job and all required work | Use the verified bytes only |
| 1 | Rejected evidence, changed bytes or missing work | Withhold the result |
| 2 | Invalid arguments | Reject the request |
| 3 | Authority unavailable, expired, denied, stale or proof pending | Stop without execution |
| 4 | Historical match to an independent checkpoint | Audit only |

Only accept exit 0 with `execution_verified=true` and `requirements_met=true`
from the trusted verifier on the exact bytes being consumed. A genuine run can
omit required work and return exit 1. No exit authorizes publication. Copying
a console message, HTML badge or JSON assertion confers no authority.

## Trust and deployment contract

The authority controls the permanent directory `/etc/af/execution`
(`/private/etc/af/execution` on macOS), its ancestors and the binary. An
operator-managed supervisor must pin a clean environment, enforce one host
per job, protect the clock and disks from rollback, deny client logins, and
isolate every adapter and provider from both service identities. Provisioning
and access policy live outside this change. A system with shared credentials,
a shared account or untrusted processes under either UID is ineligible.

- During enrollment the supervisor creates a permanent root-owned file
  `release.lock` in the execution directory, readable by the runner
  (mode 0640 with the runner's service group). Use local storage supporting
  shared and exclusive `flock` locks. Never unlink or replace this file.
  Every controller writer must take the exclusive lock before publishing,
  withdrawing or replacing either `active.json` or
  `/etc/af/host-admission.toml`. Publish by atomic rename, sync the file
  and parent directory, then release the lock. A withdrawal is effective
  when committed. All writers must honor this protocol.
  The runner takes the shared lock without waiting, checks both current
  authorities and holds the lock through each protected write. A missing
  lock or a busy writer blocks release. The runner drops the lock before
  waiting for socket capacity and checks again on every partial send.
- The controller atomically publishes root-controlled `active.json`. Its closed
  `afl/execution-authority@1` record contains `admitted`, distinct non-root
  `runner_uid` and `issuer_uid`, a 32-byte public `verification_key` array, the
  job and policy, and a null `checkpoint_ms`. Withdrawing the file or setting
  `admitted=false` blocks execution. Replacing the file invalidates claims
  bound to the prior file identity. Never remove the permanent enrollment
  directory to express a pause. Independent historical records use
  `history/JOB_ID.json` with a positive past checkpoint time.
- The job (`afl/execution-job@1`) includes `job_id`, `entrypoint`, a fresh
  `challenge`, `runner`, `repository`, `expires_at_ms`, `pin_digest`,
  `source_digest`, `closure_digest`, `ir_digest`, `inputs_digest`, `policy_digest`
  and `required_effects`. All commitments including the challenge use
  `sha256:` plus 64 lowercase hexadecimal digits. The Pin binds environment
  and trust. Inputs are canonical JSON with at most one final LF. The digest
  includes every byte. The controller must independently establish the
  expected source, output expressions and operations.
- The policy binds the host provider declarations, run ceiling in tokens and
  microdollars, an independently approved graph (`required_ir_digest`) and
  the canonical digest of the IR output expressions (`outputs_digest`).
  Every referenced provider must be present with hard budget enforcement
  before the first call. This profile requires zero configured retries.
  Before spending a job the runner checks signed operation permissions,
  text-only context messages, positive output capacity and a fixed cost
  limit. A context with no messages needs a declared role or input.
  Each individual reservation must fit the run's token and cost ceilings.
  The runner retains the prepared runtime for execution. Subsequent calls
  can still exhaust the remaining budget, which permanently ends the run.
  Each required effect specifies a unique frame, operation and digest of the
  canonical bound consumer arguments. Empty means zero expected calls.
  Before claiming the job, the reducer binds the entire list of fixed
  requests and checks it against the grant. Even a mismatch on the last
  turn stops the first turn. The runtime checks each request again at
  dispatch. The verifier compares the
  exact set without depending on parallel completion order. Unknown
  data-dependent requests cannot be admitted through a wildcard.
- The runner owns the private `afl/` directory containing the Pin and Store.
  It spends the job ID and challenge together in a single durable insert in
  `records/.claims.sqlite`. Each column is unique. During initial enrollment
  the supervisor provisions this runner-owned file with mode 0600 using the
  [bundled schema](../crates/af/src/lang/managed/claims.sql). It creates the
  file exclusively, applies the schema verbatim and durably syncs the file
  and directory before publishing the first grant. This is automatic and
  happens once per host, independently of any job request.
  Preserve the database and its journal across restarts. Missing or invalid
  replay state blocks every new claim, even when the directory is empty.
  Never bootstrap it from a request, restart or missing file. Recovery
  requires the authoritative, rollback-protected state. A stale copy can
  have a valid schema. After the insert commits the runner stages and syncs
  the locked claim in a temporary sibling directory. It publishes the
  complete job directory in one atomic rename without replacement, then
  syncs `records/`. The filesystem must support Linux `RENAME_NOREPLACE`
  or Darwin `RENAME_EXCL`. Interruption after the insert leaves both
  identifiers spent. Unpublished directories cannot authorize a run or
  supply evidence. The runner rechecks authority after
  opening the Store, after syncing the private input and inside the actor
  admission transaction. The actor and requester proof commit together
  before the runner publishes the execution binding. The runner checks the
  claim and current principal revocations before releasing harness arguments
  and again before each provider send. Withdrawal cannot recall a request
  already sent. After preparing a live result, digest or verification
  response, the service checks the claim, current grant and expiry again
  before handing the response to the caller. Export repeats the check
  after staging and holds the release lock through file publication.
  A permanent rejection produces a bounded `records/JOB_ID/failed` marker
  containing `afl/execution-rejection@1`, the rejection code and the SHA-256
  digest of the claim, separated by LF. It omits private diagnostics.
  On success, the runner records the
  native output and derives a completion manifest from a consistent Store
  snapshot. Missing checkpoints,
  unmetered provider calls and partial attempts cannot yield usable evidence.
  An explicit report of zero tokens is valid usage evidence. A missing
  report still prevents issuance.
- A service manager supplies `issuer.sock` and starts the same trusted binary
  with the internal `--afl-execution-issuer` switch and a connected Unix socket
  on standard input. The runner checks the socket permissions and verifies
  that the peer is the root service manager or the designated issuer.
  The issuer checks the runner's peer UID and its own UID before handling a
  request. The runner sends a preflight or seal signal and the
  canonical job digest. The issuer reads the current authority and the
  runner-owned claim, result and completion manifest from fixed paths.
  The issuer alone can read `execution.key`, a private 32-byte Ed25519 seed
  with mode 0400, and write the no-replace receipt in `issued/`. Concurrent
  retries validate the winning receipt even if their issue times differ.
  Live readers sync the issued directory after observing the receipt and
  compare the signed effects with the completion manifest. A filesystem
  that cannot sync the directory blocks acceptance. No socket operation
  accepts a statement, output, path or key to sign.
- Give the runner and issuer a dedicated shared group with a nonzero GID.
  Both services need that group as an effective or supplementary group.
  The runner owns `records/` and the issuer owns `issued/`. Assign both
  directories to this group and use standard POSIX permissions without
  inherited ACLs or access overrides. On Linux use mode 02750 to inherit the group
  when the writer's effective GID differs. Mode 0750 works with a matching
  effective GID or on macOS, where new files inherit the parent's group.
  Job directories preserve their parent's mode and group. Each service
  checks creation and inheritance with empty temporary files before the
  runner spends admission. Exchanged files use 0640. The signing key, Store
  and replay database stay private to their owners. The socket is restricted
  to the services. The controller owns its parent. Authorized
  verification runs inside this boundary or uses a separately provisioned
  historical checkpoint. Treat exported hashes as sensitive.
- A DSSE envelope signs a canonical in-toto Statement v1 using Ed25519,
  payload type `application/vnd.in-toto+json`, predicate type
  `urn:afactory:afl:execution:v1` and a single `result` SHA-256 subject. The
  predicate binds job, run, live success, issue time and observed request and
  response digests. The public key comes from the authority.

## Qualification limits

This path requires explicit wall limits, a single root run and fixed requests.
Only bounded local, read-only `codex-personal` turns with a hard cost cap
and observed usage are eligible. The generic HTTPS route cannot report
usage and is refused before a claim. Every turn requires a bounded context
with room for output. Tools, workspace access, artifact mounts, filesystem
access, memory declarations and delegation are excluded. The runner opens
the selected adapters and checks required local files before claiming.
It uses the native expression evaluator to bind each request, checks the
inference permit and sizes both the encoded harness call and the provider
request with its result schema. It checks the byte limits, token reservation
and worst case price. It uses required AFL fields to check that the minimum
encoded provider completion and harness result fit their respective limits.
This lower bound cannot predict actual output length or establish every
custom schema constraint. The live response checks still apply.
Literals, declared inputs and defaults, policy and environment
bindings can supply fixed values. Expressions that require a previous step,
a running frame or dispatch are ineligible. Provider calls in conditional
branches, loops, hooks and cleanup blocks depend on runtime control flow and
are ineligible. The runner also rejects every `obligation` block before
claiming the job. Settlement can skip required work or mask an uncertain
dispatch even with a fixed request. The adapter repeats the request checks
at dispatch.

The protected provider connection uses the pinned IP, authenticates the
hostname with rustls and bundled WebPKI roots, and disables TLS early data.
It sends one HTTP/1.1 POST after the handshake. The route must return an
uncompressed bounded success response with a content length or plain chunked
encoding and no trailers. Redirects and retries are unavailable.
The connector and provider share a release guard. A refusal or connector
abort stops further writes even if authority later returns. If credential
screening rejects a complete reply, only its validated terminal status and
usage can survive for accounting. The reply stays out of the harness,
diagnostics, Store and published result.

Full dynamic panel synthesis, broker-side fencing and independently witnessed
event histories remain outside this scope. Output assurance depends on a
trusted, independently approved program and output contract. This does not
prove arbitrary semantic correctness or that a provider independently
attested its reply.

The test suite uses synthetic inputs, fixed test material, a Unix listener,
socket activation in a child process, simulated identities, native reducer
calls and recording adapters. Before enabling a service,
qualify the two separate identities, service isolation, controller grant
lifecycle, supervised socket and recipient checks on the target host. The
platform must enforce broker access and require verification in each external
consumer. Until then, keep the protected service disabled.
