# AFL approvals on one host

The approval API admits requester identities, prepares decisions, verifies offline signatures,
and consumes a decision in the same transaction that reserves its effect. It requires the
`afl/signed-decision@3` signature contract.

Signed consumer arguments encode a Digest as `{"$digest":"sha256:…"}` and an
ArtifactRef as `{"$artifact_ref":"artifact:sha256:…@text/markdown:4200"}`. The
reference binds the content digest, media type and size in bytes. Git publication
derives these values from the candidate tree object and cumulative binary patch.

The public Store format is `afl/store@38`. Opening it validates the recorded schema and data.
The Store refuses earlier format versions.

For suspend-wait calls, the Store commits a probe attempt and its active allowance before the
adapter starts reconciliation. The reservation includes cancellation grace and remains spent across
errors and restarts. Initiation recovery and timeout reconciliation share the compiled attempt and
active-time limits under the original wait and effect identities. Initiation recovery leaves at
least one full attempt available for timeout reconciliation. A probe cannot exceed the remaining run
time. Once timeout reconciliation starts, reopening the Store cannot return the wait to initiation.
Recovery requires a recorded operation launch whenever a wait has spent a probe reservation.
Contradictory launch evidence stops recovery before adapter preparation, callback polling, or dispatch.

The Store uses standard SQLite WAL recovery. Admission validates pending WAL data on a private
copy in the Store directory before opening the live database. An ordinary directory rename
keeps open handles usable. The last local handle attempts cleanup at the directory's current path.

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

The host is responsible
for resolving the verified Pin, mapping platform identities, and enforcing Git
preconditions when dispatching. Public wire examples are under
[`fixtures/afl-approval`](../fixtures/afl-approval).

## Structural replay

The engine's `reducer::Program` API takes a loaded package closure and compiles its
verified IR. It writes an `afl/structural-run@1` header that binds the IR and closure
digests, input values, and policy values. Resume loads the recorded bindings
and verifies the same program and closure digests. Completed structural frames
use `afl/structural-checkpoint@7` records, or `afl/structural-checkpoint@8` when the frame
registered cleanups that its run still has to execute. Replay rejects earlier checkpoint
identities.
A completed frame records the pending obligations and drain hooks it registered,
with captured bindings and epoch-qualified frame identity. Each captured state
requires `decision_hook`, with explicit null outside a decision hook. Drain hooks
run in registration order. Replay reuses completed hook effects and settled
obligations by run and frame.

The live adapter declaration must match the signed operation pin before suspend-wait
preparation, polling, dispatch, or reconciliation. An authenticated run with a durable
suspend wait can resume after a boot change. A new boot must meet the previous conservative
UTC high-water mark. On the same boot, the raw calibrated UTC sample must be nondecreasing.
The Store keeps both values per run and retains the original signed wall bound and the wait's
persisted deadline. The conservative projection still uses sleep-aware monotonic time and
the pinned slew allowance.

The direct reducer entry point evaluates structural IR. The CLI admits structural
decisions through the approval API. Connector calls require separately admitted
connector authority.

## CLI lifecycle

Use `af lang pkg lock workflow.afl`, then
`af lang pin workflow.afl --env afl.env.toml --trust trust.toml --json`.
Pinning requires a matching `afl.lock` beside the source, including for workflows
without imports. Reopening a Pin also requires the closure digest recorded in
that Pin. Supply `--policy policy.toml` for workflows that use policy bindings.
Pin records bind source, identity IR, package closure, environment, trust and
policy. Keep those files available at their pinned paths. Reopening checks their
digests and the current host policy. An `env.NAME` reference selects the
corresponding `[providers.NAME]` table. When an agent names a model, it must
match that table's model. Owner groups
resolve through the verified trust document. The AFL state directory is
`$XDG_STATE_HOME/afl`, defaulting to
`$HOME/.local/state/afl`.

Host admission reads a root-controlled `/etc/af/host-admission.toml`. Its `anchor`
contains `minimum_serial`, `roots` and `policy_admins`. Each quorum contains a
`threshold` and a map of signer names to public `keys`. The `actors` table maps
numeric effective user IDs to principals. The host can set `revoked_principals`
and `require_inputs_signature`. AF reloads this policy on execution and decision
commands.

Use `af lang auth-challenge PIN --inputs inputs.json --on-behalf-of PRINCIPAL --json`
and sign the exact UTF-8 `canonical_preimage_jcs` with the requester's key. Pass the
principal, nonce and detached signature to `af lang start PIN --inputs inputs.json`
using `--on-behalf-of`, `--requester-nonce` and `--requester-signature`. Without those
flags the host-authenticated local principal requests its own run. An
`--inputs-signature`, when supplied or required by the host, signs the exact JSON
file bytes. Changing whitespace changes the inputs digest.

`af lang start`, `resume`, `wait` and `status` emit
[`afl/status@1`](../schemas/afl-status-v1.json) with `--json`. Status and wait
observe the durable result or wait boundary. A run waiting for a signature reports
`waiting_decision` with the active frame and its pending decision. A terminal run
reports empty `active_frames` and `pending_decisions`. Resume revalidates the pin
and admission and passes the saved inputs and checkpoints to the durable reducer.
A local subrun is visible by its child run ID as soon as its parent records the handoff.
Status and wait report `running` while the handoff is pending and `cancelled` if it is
settled before admission. Execution still requires admission.

Structural decisions use the signed `@std/control@1.decide@1` workflow operation
and its package ceiling. Inspect with
`af lang decide RUN --step STEP --inspect --json` to get an
[`afl/decision@3`](../schemas/afl-decision-v3.json) document. The
[inspection example](../fixtures/afl-approval/decision.json) includes both offered
choices and their preimages. For your selected
choice, canonicalize its `choice_preimages[CHOICE].canonical_jcs_object` using
RFC 8785 and check that the bytes hash to the entry's `sha256`. Sign those exact
UTF-8 bytes and submit an `afl/signed-decision@3` document on stdin to
`af lang decide RUN --step STEP --choice CHOICE`. A verified choice outside
`authorized_choices` cancels the structural run and retains the signed denial
in the Store. The displayed exclusions include current host revocations. The
signed exclusion digest binds the exclusions from decision preparation.
An effectful decision advances through the same execution engine as start and
resume. The engine applies the signed response to the matching prepared frame
and uses its normal decision and reservation transaction.

If a run is still at a decision that has already settled, resubmission exits
with code `3`. With `--json`, the
[`af/error@2`](../schemas/error-v2.json) document reports
`RUN: decision is already settled`, where `RUN` is the run ID.

With `--show-diff`, inspection verifies the saved patch bytes against the signed
Git subject before emitting the decision. It writes the exact patch to stderr
and the decision to stdout. Missing or mismatched patch bytes block inspection.

`af lang trust-dev-init --unsafe-local-dev --out trust.toml` creates disposable
trust for the structural `local_dev` workflow. The host must enable
`allow_unsafe_local_trust` and the operator must pass
`--allow-unsafe-local-trust` on pin, start and resume. The generator writes only
the requested trust file.

## Executing compiled workflows

On Linux and macOS, the CLI can use an optional `execution` table in the root-controlled
host admission file. On macOS, the host samples the sleep-aware `CLOCK_MONOTONIC_RAW` clock
and reads the kernel boot-session UUID. `execution.clock` attests a calibrated `utc_error_ms` upper
bound and a `max_slew_ppm` no greater than the pinned environment's allowance.
`execution.run_ceiling` supplies the run's `cost_microusd` and `tokens` ceilings.
Each `execution.connectors` entry is keyed by a compiled operation ID and
declares `repositories`, `authority_instance_id`, `executable`,
`executable_digest`, `protocol`, `operation`, `result_schema` and `ceiling`.
The executable must be canonical and root-controlled. The operation and
protocol use the [local connector contract](design/afl-local-connector.md).
The CLI supports pure and read-only one-shot connector declarations. A
structural workflow needs only the ordinary host admission configuration.

### Decision notifications

The durable reducer registers `on_decision_requested` hooks when it reaches their
declarations and captures the values in scope there. A hook's `target` selects
the named decision step. The reducer checks the signed owner groups, signer
exclusions and distinct quorum before invoking matching hooks. An unsatisfiable
quorum escalates with `decide_unsatisfiable_escalated`. A bound decision also
requires a live, admitted consumer adapter and, for Git publication, the exact
cumulative Git subject.

For `@std/notify@1.send@1`, the signed workflow must allow the operation and
the signed package must allow `idempotent_notify`. The host must register a
root-controlled connector for the repository and pin the exact recipient or
group with `operation.args_schema.properties.recipient.const`, or list the
allowed values with `enum` at that location. The one-shot connector runs under the
existing local confinement rules and receives the message as plain text.

The synchronous CLI exposes a pending decision after the selected hooks
complete. Resume replays their completed effect frames with the same decision
identity. If a send was claimed and its outcome is unknown, resume leaves it
unresolved. Publishing still requires a separate admitted publication adapter
and a signature on the exact decision.
[Decision notification authority](adr/2026-12-06-scope-afl-decision-notifications.md).

### Local Git and check profiles

Map a signed repository slug to a canonical local repository path in the host admission file.
The run binds the host mapping, including its allowed branches, patch paths and check profiles.
Pinning and dispatch check the catalog effect class against the signed package ceiling. Dispatch
also checks the signed workflow permission and repository scope.

- `git.checkout_worktree@1` reads the exact branch and captures its commit, tree, and bounded
  object pack. It returns an empty diff and an immutable descriptor scoped to the run. The
  kernel stores the artifacts and receipt without opening a writable Git worktree.
- `git.release_worktree@1` reads the descriptor to confirm it belongs to the run. Each private
  overlay already cleans up before its operation finishes. Checkout and release use `read_only`.
- `git.seal_snapshot@1` reconstructs and validates the admitted tree inside a private overlay.
  Its outputs are content-addressed snapshots and cumulative diffs. It uses `cas_mutation`.
- `exec.run@1` runs a declared check against the reconstructed snapshot under `sandbox_exec`.

The bundled review operations use the `read_only` ceiling from the frozen
[trust example](design/afl-v1/scenarios/afl-trust.example.toml). Panel summaries require five
completed review receipts for the diff, plus a receipt for any supplied optional report.
The development gate reads the sealed tree's check receipt and the distinct bugs and correctness
receipts. Goal verification joins those receipts with the evaluator verdict and the exact
candidate tree and diff mounts. The kernel journals this evidence for later publication admission.
The signed Codex and Pi read-only routes resolve named tree and diff mounts from
same-run local Git artifacts and check their bytes against the declared ArtifactRefs.
Either route can build its prompt from the declared mounts, role or input when
the context has no explicit text.

```toml
[execution.local_repositories."local/example"]
repository = "/srv/af/repositories/example"
git = "/usr/bin/git"
branches = ["main"]
changed_paths = ["src/lib.rs"]
patch_directory = "/srv/af/patches"

[execution.local_repositories."local/example".profiles.task]
program = "/usr/local/libexec/af-example-check"
arguments = ["verify"]
```

Use a host-controlled executable that can run in the overlay sandbox with an empty environment.
A profile can also declare a canonical `vendor_cargo_home` mounted read-only. The check call selects
a profile name. The host selects its executable, arguments and mounts.

Checkout reads a local branch by its full ref and records its commit, a run-owned tree reference
and the canonical empty patch. Seal accepts a `text/x-patch` ArtifactRef and incrementally applies
it to a tree from the same run. The Codex implementer saves its patch within the run. For an external
patch, put the bytes in the declared patch directory under the lowercase SHA-256 hex filename. The
host verifies the reference's size and digest before applying it. The sealed diff is cumulative from
the original checkout. Check reconstructs the exact sealed
tree and records whether the profile passed, its exit summary and a digest bound to the tree and
profile. Each operation disposes of its writable overlay. Release confirms cleanup of the
run-owned handle. The immutable tree and diff remain available on resume.

Resume uses the Store's settled results. If the process stops after saving the local receipt
and before Store settlement, the host reconciles the original effect ID from that receipt.
An interrupted launch with no receipt stays unresolved and resume issues no second launch.

### Inference profiles

An `execution.providers.NAME` entry configures a read-only, tool-free inference
harness by default, with the same connector fields under `harness` and an
inference operation descriptor. The signed broker uses a pinned HTTPS `endpoint` with
`hostname`, `address`, `port` and `path`. The entry also binds the
`environment_digest`, `credential_ref`, `bearer_file`, `minisign_secret_key`,
`minisign_public_key`, `max_request_bytes`, `max_response_bytes`,
`max_output_tokens` and, for a hard route, `hard_cost_cap_microusd`. The
root-controlled files supply the route credential and the unencrypted Minisign
signing key. The generic `backend = "afl-https-inference"` route uses the broker
JSON request and requires `budget_enforcement = "hard"` with an upstream endpoint
that enforces the configured per-request cost cap.

If a provider binding fails the shared admission checks, the refusal names the first
mismatched field. It omits the configured and expected values.

For `backend = "codex-personal"`, the host registers a `codex` table inside the
same entry. Its `backend`, `model` and `effort` must match the signed environment.
Its `pricing` table supplies `input`, `cached_input` and `output` rates in
microdollars per million tokens for the admitted model and default service tier.
The HTTPS resource is the environment's base URL plus `/responses`. The harness
executable is the canonical installed `af` binary with its recorded SHA-256.
Set the following values in `harness.protocol`.

```toml
rpc_version = "afl-ext/rpc@1"
harness_abi_version = "afl-harness@1"
harness_schemas_digest = "sha256:a8ba4f7efddb2f83e73d13ddcdf8d9d9f973f0308e00562e58e4fdc3dc5310b8"
wit_world_digest = "sha256:2505805ee4d6abd27c603dcd848c11c5216e5e22dbe7431a048435201eaeb41f"
```

The Codex harness argument schema admits the same `provider`, `context` and
`model` fields plus the host-supplied `effort` and `max_output_tokens`. For
declared agent roles and call inputs, admit the optional `role` and `input`
fields in the argument schema and update its digest. The result schema must
support Responses structured output and match the compiled AFL result.
The host renders the role, structured input, included text and named mounts
in that order, with mounts in compiled record order. The child exchanges
one tool-free request and one confirmed typed turn over
the broker. The host handles the HTTPS Responses stream, token usage and
credential. The child runs in the same network-denied sandbox as other
connectors. Claude and Antigravity require their own admitted adapters.

A Codex route accepts `soft_per_attempt` and reserves the pinned maximum before
launch. A soft route can let an in-flight send settle and the run ceiling still
applies to subsequent reservations. Codex in `hard` mode also requires a route
that enforces the configured per-request cost cap upstream. The host checks the
input and output token limits and prices a confirmed turn from the provider's
observed usage. Interrupts and deadlines propagate to the broker watchdog.

For external read-only text artifacts, the operator adds a directory to the
registered provider entry in `/etc/af/host-admission.toml`.

```toml
[execution.providers.codex_sol]
codex_artifact_directory = "/srv/af/review-artifacts"
```

Merge this key into the existing provider table. Use a canonical root-controlled
directory and store each immutable UTF-8 artifact under its bare lowercase
SHA-256 filename. Register the corresponding directory on each reader that
needs it, such as issue correctness and evaluation for the requirements mount.
The host checks each digest and size and enforces the configured request bound.
A declared artifact that cannot be resolved or whose bytes have changed fails
the call before any request is sent.

After registering the provider and locking the workflow, use the public CLI
to capture the signed environment and inspect the run.

```sh
af lang pin review.afl --env afl.env.toml --trust trust.toml --policy policy.toml --json
af lang auth-challenge "$PIN" --inputs inputs.json --on-behalf-of "$PRINCIPAL" --json
af lang start "$PIN" --inputs inputs.json --on-behalf-of "$PRINCIPAL" \
  --requester-nonce "$NONCE" --requester-signature "$SIGNATURE" --json
af lang status "$RUN_ID" --json
```

Set `PIN` from the pin response, `NONCE` and `SIGNATURE` from the signed requester
challenge, and `RUN_ID` from the start response.

#### Codex CLI with a ChatGPT subscription

Use `backend = "codex-subscription"` with the bundled
[critic and verifier workflow](../fixtures/afl-approval/codex-subscription.afl) and
[public input](../fixtures/afl-approval/codex-subscription.inputs.json).
Copy the [environment fixture](../fixtures/afl-approval/codex-subscription.env.toml) and replace
`gpt-6.2-sol` with a model available on the subscription. The `credential_ref` identifies
the admitted profile. It carries no credential.

The host administrator installs the official Codex CLI as a root-controlled native executable
and provisions a dedicated `CODEX_HOME` with mode `0700`, owned by the account running AFL and
under root-controlled directories. As that account, sign in using the official CLI.

```sh
CODEX_HOME=/var/lib/af-codex/personal /usr/local/libexec/codex \
  -c 'cli_auth_credentials_store="file"' -c 'forced_login_method="chatgpt"' login
```

Keep the CLI's profile private. Leave the dedicated profile free of custom endpoint
configuration. AF checks the official CLI's login status and launches the pinned executable in
an empty private work directory with a cleared environment, ephemeral sessions, read-only
sandboxing, and agent tools disabled. Only the CLI accesses the authentication store.
[Codex authentication](https://learn.chatgpt.com/docs/auth) ·
[Non-interactive Codex CLI](https://developers.openai.com/codex/noninteractive)

Use a trust body with the following package and workflow scope. Populate the public principal
key, owner group, serial and expiry as described in [Host and trust](#host-and-trust).

```toml
[packages."@std/agent@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]

[workflows.subscription_review]
repositories = ["local/example"]
allowed_ops = ["@std/agent@1.run@1"]
allow_self_approval = false
quorum_group = "reviewers"
minimum_quorum = 1
required_groups = []
protected_paths = []
```

Run `af lang trust-preimage trust.toml > trust.jcs`. Have the host anchor's root and policy-admin
quorums sign those exact bytes offline. Insert the detached proofs into the top-level
`root_signatures` and `policy_admin_signatures` arrays. Build the package lock with
`af lang pkg lock codex-subscription.afl`, then create the Pin using the signed trust and the
edited environment. Read the `pin_digest` from `af lang pin --json`.

The administrator enrolls that exact digest in the root-owned host admission file. The following
example uses placeholder digests and model. The alias, model, effort and credential reference
must match the environment. Set the run's token allowance in `[execution.run_ceiling]` alongside
the host clock calibration. For a dedicated two-call host, the example needs `tokens = 4352`
and can use `cost_microusd = 0`.

```toml
[execution.codex_subscriptions.personal]
pin_digest = "<pin_digest>"
repository = "local/example"
authority_instance_id = "subscription-review-personal"
executable = "/usr/local/libexec/codex"
executable_digest = "sha256:<codex_executable_digest>"
codex_home = "/var/lib/af-codex/personal"
credential_ref = "codex-profile:fixture"
model = "gpt-6.2-sol"
effort = "low"
max_attempts = 2
max_attempt_ms = 5000
max_input_tokens = 2048
max_output_tokens = 128
max_stream_bytes = 1048576
max_result_bytes = 8192

[execution.codex_subscriptions.personal.result_schema]
type = "object"
additionalProperties = false
required = ["blockers", "summary"]

[execution.codex_subscriptions.personal.result_schema.properties.blockers]
type = "integer"

[execution.codex_subscriptions.personal.result_schema.properties.summary]
type = "string"
```

Use the requester challenge and signed start shown above. The requester signs the exact Pin,
inputs and bound host route. Source, trust or environment changes require a new Pin and host
enrollment. Start and resume revalidate the declaration. Use a local, tool-free workflow with
bounded read-only provider calls, no retries, and explicit AFL run and call deadlines.

AFL reserves the admitted input and output tokens before launch. Prompt and schema bytes must
fit within the context token allowance using a conservative byte bound. The CLI supplies its
own request framing and generation controls, so the token limit is soft for an in-flight turn.
AFL refuses a result whose observed counters exceed either bound and retains observed usage
on schema failure. Complete counters settle the reservation using total input and output
tokens, including cached input in the input total. Without complete counters the full token
reservation stays charged. Zero microdollars on this route denotes the absence of a metered API
allocation. It conveys no information about subscription pricing or remaining quota.

Resume reads the durable result or reports an unresolved launched Attempt. It uses the existing
effect identity and issues no second Codex launch for that Attempt. The bundled CLI fixture
exercises the signed workflow and the native journal with synthetic events. It provides no
live subscription or macOS qualification evidence.

#### Claude Code CLI with a claude.ai subscription

Use `backend = "claude-subscription"` with `endpoint = "claude-cli"`, `max_attempt_cost_usd = 0.0`
and `budget_enforcement = "soft_per_attempt"`. The workflow, trust scope, Pin and signed start are
those of the Codex subscription route above; only the environment entry and the host table differ.

```toml
[providers.claude_reviewer]
backend = "claude-subscription"
endpoint = "claude-cli"
model = "claude-opus-5-6"
reasoning_effort = "medium"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
credential_ref = "claude-profile:fixture"
```

The host administrator installs the official Claude Code CLI as a root-controlled native
executable and provisions a dedicated `CLAUDE_CONFIG_DIR` with mode `0700`, owned by the account
running AFL and under root-controlled directories. As that account, sign in with the CLI's own
`claude auth login --claudeai`. AF passes the CLI the directory and never opens its credentials.

```toml
[execution.claude_subscriptions.claude_reviewer]
pin_digest = "<pin_digest>"
repository = "local/example"
authority_instance_id = "claude-review-personal"
executable = "/usr/local/libexec/claude"
executable_digest = "sha256:<claude_executable_digest>"
claude_config_dir = "/var/lib/af-claude/personal"
credential_ref = "claude-profile:fixture"
model = "claude-opus-5-6"
effort = "medium"
max_attempts = 2
max_attempt_ms = 120000
max_input_tokens = 16384
max_output_tokens = 4096
max_stream_bytes = 1048576
max_result_bytes = 8192
```

Add the `result_schema` table as in the Codex example. It is passed inline and may take at most
64 KiB. Input counts uncached and cached tokens together. The CLI adds its own framing,
about 1,200 tokens in Claude Code 2.1.355, so `max_input_tokens` must leave room above the
workflow's context limit. As on the Codex route, the token limits are checked after the turn.

Before each call AF requires `claude auth status --json` to report a first-party claude.ai login.
It then runs `claude -p` in an empty private directory with a cleared environment, in safe and
restricted mode, without tools, MCP servers, slash commands or a stored session. The turn is
refused unless the CLI's own stream reports the admitted model, no API key, no MCP server, no tool
but its `StructuredOutput` reply, usage by the admitted model alone, no safety stop, no announced
model switch, no web search, and a result that matches the one reply the CLI did not reject. The CLI
reports each counter, cached input included, once in total and once per model. A turn is also
refused if a counter is missing, a total exceeds the model's own entry, or the model has two
entries. A refused turn keeps its reservation charged, or the usage it reported if that is larger.
AF reads that usage even past `max_stream_bytes`, in up to 64 MiB of output. It also turns off every
model substitution the CLI offers, compaction's included.

Start and the resume of an unfinished run refuse a host table that differs from the signed run.
As on every route, resuming a finished run only returns its stored result. It launches nothing and
does not compare the table.

The CLI tells the model its work directory (inside the profile), platform, date and the signed-in
account's email address, and offers no switch to leave them out. AF's system prompt forbids
repeating them, which is an instruction and not a filter. Use an account whose email may appear
in a workflow's outputs.

An `implementer` table with an `artifact_directory` admits the bounded implementer described
below for any alias and model. AF applies patches and runs checks; the CLI still has no tools.

The fixtures drive a synthetic CLI. On macOS the CLI finds its login through the account's
keychain, so AF passes the account's own `HOME` and `USER`; that path has no qualification evidence.

#### Codex issue implementer

To admit the frozen development workflow's `env.codex_sol` implementer, add a
separate opt-in to its Codex entry. Use the signed `gpt-6.2-sol` model and effort
with `soft_per_attempt`, and pin a local repository mapping with the `task`
profile and exact editable paths.

```toml
[execution.providers.codex_sol.codex_implementer]
artifact_directory = "/srv/af/issue-requirements"
```

The canonical root-controlled directory holds the declared UTF-8 requirements
under their bare SHA-256 names. The harness argument schema also admits `role`
and `input`. Set the harness result schema to a closed object with one required
string property, `patch_ref`, and bound `max_result_bytes` to accommodate the
intermediate patch reply. The signed package ceilings must admit
`git.apply_patch@1` as `cas_mutation` and `exec.run@1` as `sandbox_exec`.
The signed workflow must also allow both operations for the mapped repository.
Use the read-only Sol registration for PR review and the dedicated implementer
registration with the PatchCandidate result schema for issue development.

The first signed request receives the declared role, input, included text,
requirements, prior diff, and the editable UTF-8 files from the verified
`source_tree` mount. The model proposes an incremental diff. The host applies
it inside an isolated overlay, then gives the model handles for the patch and
patched tree. The second request must name that exact tree and the `task`
profile. The host runs the predeclared profile in the overlay and includes its
receipt in the third request. The final reply must return the exact patch handle
for the workflow's `git.seal_snapshot@1`. That operation verifies the same-run
patch and reconstructs the resulting tree from the named parent.

All three requests share one Attempt deadline and reservation. The token
ceiling must fund three copies of the context limit plus the output allowance
for each request. The settled charge sums the observed usage of the confirmed
requests using the pinned prices. An unresolved Attempt retains its reservation.
Each request uses a fresh signed permit and the existing network-denied child.
The separate read-only route still exchanges one tool-free request.

#### Pi Kimi reviewer

For `env.pi_kimi`, the signed environment selects `backend = "pi-personal"`
and `model = "kimi-for-coding"`. Register a `binding` table under
`execution.providers.pi_kimi.pi` with `backend = "kimi-coding"` (the Pi
provider ID), the same model and effort as the signed environment, and a
`pricing` table with `input`, `cached_input` and `output` in microdollars per
million tokens.
The HTTPS resource appends `/chat/completions` to the signed base URL.
Use the installed `af` executable. The harness accepts the Codex argument
fields and the reviewer's optional `role` and `input`. For external text mounts,
set `execution.providers.pi_kimi.pi.artifact_directory` to a canonical root-controlled
directory containing UTF-8 artifacts named by their bare SHA-256 hex digest. The host verifies
each mount by size and digest before including it in the bounded prompt. Set the following
protocol values in `harness.protocol`.

```toml
rpc_version = "afl-ext/rpc@1"
harness_abi_version = "afl-harness@1"
harness_schemas_digest = "sha256:8d39364d06062dc176758f5a6a68e0fb8e9e5fbb9662c507304c21b9da375b31"
wit_world_digest = "sha256:9ab3ae93a098bbbbeb18ac6b66e5ecab38fcd3531c38084b6461a1497e5342c9"
```

The tool-free Pi reviewer uses the Kimi Chat Completions stream. The host
requires a complete JSON reply with terminal provider usage, and the broker
validates the result schema before the AFL engine admits the typed result. The
token charge is total prompt plus completion. The cost uses the host rates and
requires an observed cache count when cached input has a different price.
The Pi route uses `soft_per_attempt` and requires the entire attempt reservation
before opening the stream. When the run ceiling cannot fund the attempt, `af lang
start` and `af lang resume` exit 3 with `AFL attempt exceeds the pinned run reservation`,
prefixed by the pin digest and `AFL run <run ID>` on start and by the run ID on resume.
The host records no operation attempt for that refusal. An interrupted or
incomplete turn retains its reservation on resume. The confined child exchanges a typed request and result
over the broker descriptor, while the bearer and signing key stay with the host.

The requester challenge's run ID commits to the execution declarations and
initial clock evidence. Start, decide and resume verify the declaration against
the current host configuration before dispatch. The engine checks the live
signed workflow and package scope and records its reservation and checked result
in the existing Store. A missing adapter refuses the call before reservation.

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
Ceilings are tracked in integer microdollars and tokens. The reducer commits a
confirmed result and its known usage in one transaction. When there is no
confirmed usage, the full reservation remains charged against the run ceiling.
An uncertain dispatch is eligible for reconciliation by its original effect
identity.

A `Host` checks the live operation and target and supplies the corresponding
adapter declaration. The host is responsible for enforcing provider and tool
authority, per-call timeout and cancellation, and the effect identity at the
remote sink. Git publication requires a freshly derived cumulative subject as
well as a signed receipt. Remote adapters must provide any operation-specific
atomic compare-and-swap and authoritative reconciliation.

## Qualifying process confinement on macOS

Run these commands on a macOS host that can install a Seatbelt profile.

```sh
AF_REQUIRE_OVERLAY_CONFINEMENT=1 cargo test --locked -p af-connector --lib
AF_REQUIRE_OVERLAY_CONFINEMENT=1 cargo test --locked -p af-extension --lib macos_worker_launches_a_real_signed_child
AF_REQUIRE_OVERLAY_CONFINEMENT=1 cargo test --locked -p afl-engine --test approval actual_local_connector_advances_compiled_call_if_confinement_is_available
```

The qualification requires the signed `/usr/bin/true` worker, the native Git and
shell overlay across two cumulative patches, and the compiled one-shot connector.
Seatbelt needs to open the root directory for dyld's `openat` lookup and read
the OS cryptex's dyld cache. The profiles admit the cache and metadata for its
ancestors. Executable identity and overlay tree and vendor access remain scoped
to their declared paths.

## Bundled review operations

Signed runs admit the three `@af/review@1` operations as `pure` through their
existing workflow and package policy. The runtime pins the bundled implementation
and journals its calls with zero token and cost reservations. Provide host execution
configuration for the run and admitted adapters for its Git, check and agent calls.

`summarize_reviews` sums blockers reported by five required reviewers and an
optional sixth reviewer. `evaluate_gate` returns the check status and both review
summaries, and passes only when the check passes and both blocker counts are zero.

`verify_goal` joins the selected round's completed gate, sealed cumulative
difference, task-profile check and two read-only reviews to an independent
read-only evaluation of that tree and difference. The signed Git publication
policy determines the protected-path result. On acceptance, the verifier returns
the canonical publication body and evidence digest and records the
`afl/publication-gate@1` checkpoint. Publication code can resolve the checkpoint
with `GateEvidence::review_frame` and still requires its own Git readback, signed
decision and publisher authority.

## Connector suspension and callbacks

An admitted read-only or pure subprocess connector can handle a call compiled with
`execution_mode: "suspend_wait"` and a finite `suspend_timeout`. Add a `gateway` table to the
operation's existing entry in `execution.connectors` in the host admission file:

```toml
[execution.connectors."@af/github@2.fetch_issue@2".gateway]
database = "/var/lib/af-gateway/ingress.sqlite"
max_total_stored_bytes = 268435456
max_clock_width_ms = 5000
```

Use the existing database of the colocated gateway. The af process needs SQLite write access
to register waits in the root-controlled database and directory. Use the gateway's storage
budget and a clock width at least as large as its configured bound. The signed run binds this
connector declaration alongside the executable digest, schemas, repository scope and ceiling.

The private descriptor RPC sends `suspend/initiate` after its normal hello. Its parameters are
the ordinary `call` object, `idempotency_key`, `host_wait_token` and `deadline_anchor_utc_hi_ms`.
A worker may reply with `result` or `suspend/pending` and then exits. A producer can later
submit the operation's JSON result to the gateway's authenticated webhook for that token.
The host checks the connector result schema and the compiled AFL result type. The gateway
retains the callback for replay through the registered horizon.

`af lang resume RUN` checks the recorded token for a timely callback. A pending run reports
`suspended_call`. A process restart can recover a callback even if initiation lost its reply.
A claimed initiation keeps its original reservation and is never sent a second time. The
runtime clamps a parked wait to the earlier of the initiation anchor and the suspended time
plus the compiled suspend timeout. Signed Git publication and provider harnesses retain their
own dispatch paths.

## Watch a live AFL run

Use `af lang watch RUN_ID` to refresh the read-only view until the run reaches a
terminal state or you press Ctrl-C. Use `--once` for one human-readable view or
`--json` for a snapshot document. The view shows recorded checkpoints, effects,
decisions, memory, barrier epochs and subruns. Grant and monitor state is
unavailable until the runtime persists typed records for those resources.

A durable structural denial appears as `cancelled` before and after its decision frame is
checkpointed. After an effect-bound denial, watch keeps following the selected branch.
Both `status` and `watch` give the committed terminal result precedence and report an error
if the evidence needed to project a denial is invalid.

On the operator's machine, set `AF_AFL_OTLP_ENDPOINT` to an OTLP/HTTP JSON
receiver such as `http://127.0.0.1:4318/v1/traces` to export Span Links from
`start`, `resume` and `decide`. The CLI flushes the command result before
sending and gives DNS, connection and HTTP I/O a shared two-second deadline.
Export problems, including partial span rejection and invalid or incomplete
responses, are reported on stderr when it is writable. The command outcome is
preserved. The exporter keeps no local copy.

A run span uses the time recorded at admission and the time observed at its
terminal commit, including when another command resumes or decides a paused
run. Checkpoint, barrier and decision commits observed by the exporting
command are represented as points in time. Historical records without timing
evidence are omitted from export. The watch command can still display them.
