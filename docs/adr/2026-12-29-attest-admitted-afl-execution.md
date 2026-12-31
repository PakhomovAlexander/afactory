# ADR-2026-12-29-attest-admitted-afl-execution: Verify the results of admitted AFL execution

**Status:** proposed (2026-12-29)

## Context

An author who knows a workflow can implement the same computation elsewhere.
In the motivating incident a client interpreted compiled AFL after no execution
admission had been granted. A recipient needs a way to distinguish a result
from the authorized native runner, including the specific revision and inputs.
The author must retain offline editing, compilation and simulation. Users
should decide whether work proceeds without being asked to manage keys.

## Options considered

- Encrypting portable IR cannot stop a client that already knows the source.
- A digest or client signature authenticates a file or its author. Neither
  establishes that the native reducer ran.
- Giving the runner a signing key exposes it to a larger process tree.
- Unrestricted distributed execution would require coordinated consumption
  of challenges, cross-host fencing and trustworthy delegated evidence.
  Defer those routes until those mechanisms are available.

## Decision

Use a protected authority outside the checkout. Bind the expected program,
inputs, provider policy, required calls, output expressions and a one-use
challenge before execution. The runner claims both job and challenge before
starting the Store run. A failed or interrupted start can strand a claim.
Releasing it automatically would risk a second execution. Require a fresh
decision and challenge for replacement work.

The runner rechecks admission after staging private inputs, before publishing
them and inside the actor admission transaction. The native reducer checks it
at dispatch. The adapter checks the job and current principal revocations
before releasing arguments and again at transmission after TLS setup.
Serialize controller changes against release with a permanent, root-owned
advisory lock. Both admission documents share the same lock. The runner
checks their identities after reading and holds the shared lock through
each nonblocking write. Backpressure releases the lock so the controller
can withdraw permission before another byte is sent. This guarantee
requires every controller writer to acquire the exclusive lock.
Require a metered read-only turn
and reject unsupported capabilities before spending the job. A separate issuer
with a distinct service identity reads the runner's private completion records
and signs the one committed result. Its socket accepts a wake-up only.
Concurrent issuers verify and reuse the first valid receipt. Live verification
requires durable publication and matching signed observations. Record permanent
failures and uncertain dispatches separately in claim-bound rejection records.
The claim stays locked for the lifetime of the launcher. Recovery can then
distinguish a slow owner from a lost one. Record provider terminal status
and observed usage separately so missing metering cannot look like a lost
reply or a report of zero usage.
A single verifier checks the subject, expected job and actual calls on
completion, on subsequent reads and when evidence is delivered separately.
An incomplete call set can yield authentic evidence of an insufficient run.
Refuse the result in that case. Publication remains independently authorized.

## Consequences

The isolated runner, its private Store and its service-written completion
records are trusted. The issuer authenticates the runner by Unix peer UID.
The runner checks listener permissions and the issuer or supervisor peer UID.
The issuer does not independently replay the calculation or witness a
provider. The trust model excludes arbitrary execution as either service user,
host compromise and disk rollback. A shared developer login is ineligible.
The controller must maintain the dedicated service identities, immutable
authority, protected inputs, provider isolation, trustworthy time and unique
placement. The service stays unavailable when those prerequisites are missing.

Unenrolled authoring tools retain ordinary behavior. A protected integration
must select its own job and require a fresh successful verification before
using a result. An older binary, local simulation, copied terminal output or
prior PR report supplies no such proof. See [the integration contract](../afl-execution.md).
