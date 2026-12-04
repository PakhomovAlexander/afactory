# AFL Git publication

The host-side publication API in `afl_engine::publication` implements the
approval and reservation boundary for `@af/git@1.open_pr@1` and
`@af/git@1.merge@1`. Both operations have the `reconcilable_mutation` effect.
The host supplies the verified run, decision frame, admitted repository adapter
and current revocations. Worker subprocesses receive no network or signing
credentials through this API.

Before collecting votes, the sink reads both approved Git commits, computes the
cumulative binary patch and changed paths and applies the protected path rules
from signed trust. For an open operation the host records an
`afl/publication-gate@1` checkpoint with passed check receipts, the review
digest and the evaluation digest. The sink computes the body from that
checkpoint and resolves issue actors through the signed identity directory.
For a merge it requires the exact live PR, the signed report in its body and a
settled sponsor link in the private Store. It resolves the platform contributors
and includes the opening decision's sponsors in the exclusions. The workflow's
signed sole-operator rule can exempt that operator from self-exclusion.
Protected paths still require the signed protected-path group.

The Store records the exact dispatch payload before consuming the verified
vote and reserving the effect in one transaction. The payload records the
original request, so subsequent calls reconcile it even after the base moves.
An uncertain or empty lookup leaves an ambiguous effect. Recovery never sends
the mutation again.

The GitHub REST adapter opens a PR using a host-injected HTTPS transport and an
exclusive Git head ref created with a zero-OID lease. It checks the base before
and after ref creation and requires exact PR identity and body on reconciliation.
It refuses merges with `UnsupportedAtomicBaseCas`. A host merge adapter must
atomically compare both the original base and PR head, enforce branch protection
and return operation-specific completion evidence. A REST merge guarded only by
the head SHA does not satisfy that contract.

## Offline report tooling

`afl/run-report@1` carries the exact approved body, Git object identities,
source and IR digests, Pin, signed decision, effect identity, check receipts
and sponsors. The publisher signs the canonical payload. The body contains an
encoded copy of the detached envelope so CI can verify it without an author
Store. Pin and publisher-key inputs come from independent operator
configuration.

The host can provide the publisher callback with a detached signing tool.
The two CLI commands for a captured report payload work with signing material
kept outside AF.

```sh
af lang run-report preimage payload.json > payload.jcs
minisign -S -m payload.jcs -s /operator/keys/publisher.key
af lang run-report attach payload.json payload.jcs.minisig > pr-body.md
```

Verify with the expected subject and Pin from CI, the precise source and IR bytes,
the signed trust TOML, its independently configured root and policy-admin
thresholds, and the current revocation list.

```sh
af lang run-report verify pr-body.md --repo . --source workflow.afl --ir workflow.ir.json \
  --repository owner/repo --base-branch main --base-sha "$BASE_SHA" --head-sha "$HEAD_SHA" \
  --pin-digest "$PIN_DIGEST" --trust /operator/afl-trust.toml \
  --trust-anchor /operator/trust-anchor.json --revoked /operator/revoked.json \
  --publisher-key /operator/publisher.pub --publisher-login publication-bot
```

The public-key file contains the `minisign:` or `ed25519:` key spelling
documented in [AFL approval](afl-approval.md). The trust-anchor JSON contains
`minimum_serial`, `roots` and `policy_admins`. Each quorum contains its
`threshold` and a map of `keys` by key ID. The revocation file is a JSON array
of revoked principal IDs.
