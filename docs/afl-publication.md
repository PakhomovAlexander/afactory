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

## GitHub opening on the publication host

Use `af lang open-pr` with the private Store holding the admitted run,
the gate checkpoint and the open decision prepared by `Publication::prepare`.
Sign the preparation's `open_pr` choice with the authorized human key. The
publisher signs the report with its own unencrypted Minisign key on the
operator host. Map the repository publication account in the signed identity
directory to a principal separate from the human approvers. Provision that
account with an installed `gh auth login` for github.com. Git uses it via the GitHub CLI
credential helper. The checkout supplies Git objects, and the approved
repository determines the HTTPS push destination.

```sh
af lang open-pr --repo . --source workflow.afl --ir workflow.ir.json \
  --repository owner/repo --base-branch main --base-sha "$BASE_SHA" --head-sha "$HEAD_SHA" \
  --pin /operator/pin.json --pin-digest "$PIN_DIGEST" --trust /operator/afl-trust.toml \
  --trust-anchor /operator/trust-anchor.json --revoked /operator/revoked.json \
  --publisher-key /operator/publisher.pub --publisher-login publication-bot \
  --publisher-secret /operator/keys/publisher.key --store /operator/afl.sqlite \
  --consumer-frame fk1:open --gate-frame fk1:gate --issue 19 \
  --prepared /operator/prepared.json --signed /operator/signed.json
```

The Pin JSON holds `source_digest`, `ir_digest`, `env_digest`, `lock_digest`,
`trust_digest` and `trust_serial`. The host queries the exact GitHub issue and
its edit history. Missing, deleted or unmapped actors and edit histories that
exceed the 100-entry observation limit cause refusal. Git must report a new
ref created under the empty lease before the adapter posts the PR.
[GitHub issue fields](https://docs.github.com/en/graphql/reference/issues#issue)

A settled opening returns JSON such as `{"operation":"open","number":42}`.
The review workflow takes `repo`, `pr_number` and `head_sha`. Use the approved
repository and head along with the returned number to construct those inputs.
The report is embedded in the PR and recorded with sponsor linkage in the
Store. The compiled issue workflow still requires a native `open_pr`
connector to reach its publication step through `af lang start` and
`resume`. The standalone receipt provides the data for a review handoff.

After a lost reply, rerun the same command. The Store reconciles using the
saved signed body and current base and head refs. The PR listing and the
read of that PR by number must agree. If
only the branch was created, or the PR cannot be attributed to the approved
effect, publication remains unresolved and the command does not send again.

Live qualification requires the GitHub account, protected publication
namespace, and public verification files described below. The native
`af task report` requirement still applies. For merge, the dedicated
non-bypass identity must report `WRITE` and the branch rules must support
the atomic operation. An `ADMIN` login or a pull-request-only ruleset
currently refuses the merge.

## GitHub merge on the publication host

Use `af lang merge` on the separate publication account with its installed
`gh auth login` for github.com. The command uses the host login and clears
inherited token variables. The host provisions a dedicated repository-scoped
GitHub identity with write access and no branch protection or ruleset bypass.
Use this identity exclusively for this repository's AFL merge dispatches and use
the same private Store for all of them. The Store binds the settled opening
receipt to one merge effect and the authenticated identity.

The command takes the evidence inputs from `af lang run-report verify`, plus
the private Store, the selected merge consumer frame and PR number, the
Store's prepared decision, the detached signed decision JSON, and the admitted
merge login. Prepare the decision through the publication API using the
verified run. The Store must also contain the settled opening receipt.

```sh
af lang merge pr-body.md --repo . --source workflow.afl --ir workflow.ir.json \
  --repository owner/repo --base-branch main --base-sha "$BASE_SHA" --head-sha "$HEAD_SHA" \
  --head-ref "$HEAD_REF" \
  --pin-digest "$PIN_DIGEST" --trust /operator/afl-trust.toml \
  --trust-anchor /operator/trust-anchor.json --revoked /operator/revoked.json \
  --publisher-key /operator/publisher.pub --publisher-login publication-bot \
  --store /operator/afl.sqlite --consumer-frame fk1:merge --pull-request 42 \
  --prepared /operator/prepared.json --signed /operator/signed.json --merge-login merge-bot
```

The adapter verifies the exact same-repository PR, full contributor identities,
passed PR requirements and that the approved head is a fast-forward of the
approved base. GitHub's [atomic `updateRefs` mutation][update-refs] guards both
refs with `beforeOid` and advances only the base, with `force: false`. The
repository's ref-update protections remain in force. Queue and pull-request-only
rulesets cause `UnsupportedAtomicBaseCas` before dispatch. Unsupported
GraphQL fields and definitive permission refusals also fail with that result.

The [GitHub pull request GraphQL inputs][pull-inputs] for merge, queue and
auto-merge expose an expected head OID and offer no corresponding base OID
condition. The [active Afactory ruleset][main-protect] requires pull requests
on `main`, so the current adapter refuses the merge. The refusal and a supported ref transaction
are exercised against a local instrumented service. A successful live merge
on Afactory's protected branch is a separate release criterion.

A receipt requires the exact merged PR and current base commit, backed by an
authenticated [repository activity][activity] entry recording the approved
old and new OIDs on that branch under the dedicated login. If the response is
lost or the activity is delayed, repeat the same command to reconcile. An
uncertain result stays ambiguous until the required observations are available.

[update-refs]: https://docs.github.com/en/graphql/reference/git#updaterefs
[activity]: https://docs.github.com/en/rest/repos/repos#list-repository-activities
[pull-inputs]: https://docs.github.com/en/graphql/reference/pulls
[main-protect]: https://github.com/PakhomovAlexander/afactory/rules/23766499

## Offline report tooling

`afl/run-report@1` carries the exact approved body, Git object identities,
source and IR digests, Pin, signed decision, effect identity, check receipts
and sponsors. The publisher signs the canonical payload. The body contains an
encoded copy of the detached envelope so CI can verify it without an author
Store. Pin and publisher-key inputs come from independent operator
configuration.

The envelope's `decision` field carries the preparation with its
`afl/decision@3` wire tag. The Store uses `afl/prepared-decision@1` for its
preparation record. Report verification preserves the envelope tag in the
publisher's signed bytes and reuses the Store's approval checks in memory.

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
thresholds, and the current revocation list. Set `HEAD_REF` to the full `refs/heads/...` ref
reported by the host.

```sh
af lang run-report verify pr-body.md --repo . --source workflow.afl --ir workflow.ir.json \
  --repository owner/repo --base-branch main --base-sha "$BASE_SHA" --head-sha "$HEAD_SHA" \
  --head-ref "$HEAD_REF" \
  --pin-digest "$PIN_DIGEST" --trust /operator/afl-trust.toml \
  --trust-anchor /operator/trust-anchor.json --revoked /operator/revoked.json \
  --publisher-key /operator/publisher.pub --publisher-login publication-bot
```

The public-key file contains the `minisign:` or `ed25519:` key spelling
documented in [AFL approval](afl-approval.md). The trust-anchor JSON contains
`minimum_serial`, `roots` and `policy_admins`. Each quorum contains its
`threshold` and a map of `keys` by key ID. The revocation file is a JSON array
of revoked principal IDs.

## Hosted pull request verification

The `AFL run report` job in [PR report](../.github/workflows/pr-report.yml)
requires a signed envelope for every same-repository `af-publication/` head
and every pull request opened by the configured publication account. An
envelope marker also triggers verification. These rules apply independently
of the native report exemptions. The publisher and its generated branch must
both match. An ordinary fork without an AFL claim passes this job with
`AFL run report: not required for this pull request`, even when hosted AFL
trust has yet to be configured. A fork cannot qualify as a GitHub AFL
publication because the GitHub publication adapter creates its ref in the
target repository.

### Operator setup

1. Protect the target branch and review changes to the verifier, the
   workflow, and its public verification files through the repository's
   existing controls. Reserve `af-publication/**` for the publication
   account with repository ref rules. Use a dedicated account and keep the
   signing key on the operator host or in its signing service. The hosted
   job needs only GitHub read permissions.
2. Merge these files into `.af/afl-pr-report/` on the target branch through
   an independently reviewed setup change.

   | File | Contents |
   | --- | --- |
   | `publisher-login` | Exact GitHub PR author login, including `[bot]` for a GitHub App |
   | `publisher.pub` | Authorized detached-signature public key |
   | `trust.toml` | Signed AFL trust document for the workflow |
   | `trust-anchor.json` | Independently selected public root and policy-admin quorums |
   | `revoked.json` | Current revoked principal IDs, or an explicit empty array |
   | `pin-digest` | Digest of the approved run Pin, in `sha256:<hex>` form |
   | `workflow.afl` | Exact approved workflow source bytes |
   | `workflow.ir.json` | Exact approved compiler IR bytes, including their serialization |

   This directory admits one publication Pin at a time. Rotate the public
   verification inputs in a reviewed base change before qualifying a run under
   a new Pin. An AFL publication with missing base setup fails.
3. Keep the existing required `af task report` check and project CI
   requirements. The trusted workflow now also requires a successful
   read-only AFL verdict before the existing report check can pass.
   Independently review workflow changes and confirm the checks come from
   this `pull_request_target` workflow during qualification. Require the PR
   to be current with its base.
   [GitHub rulesets](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets)
4. Open the test PR with the configured publisher. Once the open has settled,
   leave the original signed report and its envelope comment at the start of
   the description, byte for byte. Append the genuine `af task report` block
   and any required Lines added and test quarantine blocks. Use the block
   markers without extra headings after the signed comment. The native job
   can fill or refresh Lines added. Take the author Store offline before
   qualifying the hosted jobs. Check that both report jobs pass on the exact
   PR. Removing the envelope must fail the AFL job and the required
   `af task report` check.

The verifier builds `af` from the exact reviewed base commit using the base's
Rust toolchain and Cargo lock. It checks the current GitHub PR number, repository identities, refs, OIDs and
description, reads the trusted inputs as Git blobs on that base, and inspects
the event's exact candidate commit as Git objects. It does not check out or
execute candidate code. The published envelope is tied to the branch derived
from its signed idempotency key. The signed decision and check receipt
digests attest to what the approved run recorded. The repository's own CI
continues to run its usual validation. A changed base or head requires
publication evidence for that exact pair.

This qualifies hosted PR validation. The AFL merge adapter still requires
the exact opening body and its local sponsor linkage. The hosted check's
handling of appended native blocks grants no AFL merge authority. The
existing native PR and merge policies still apply.

The local hosted-check regression imports Git objects into a disposable
repository. Its public fixtures come from the real publication path using
fixture-only signers, and include a publication signed under a different
root from the one installed on its base. No fixture includes an AF Store.
