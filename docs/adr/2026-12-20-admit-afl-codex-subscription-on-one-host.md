# ADR-2026-12-20-admit-afl-codex-subscription-on-one-host: Admit AFL Codex subscription on one host

**Status:** proposed (2026-12-20; extended for unified provider and shared credential custody by [ADR-2026-12-25-unified-provider-custody](2026-12-25-unified-provider-custody.md))

AFL's signed HTTPS inference transport prices usage against a configured dollar ceiling.
A person with a ChatGPT subscription signs in through the official Codex CLI, which owns its
authentication store and reports token usage without a priced API receipt.

## Options

- Reuse the HTTPS broker and extract the CLI credential. This would put account secrets in
  a transport outside their supported client and would require an invented pricing contract.
- Treat subscription calls as free, unbounded provider work. This would bypass reservation
  and make interruption and absent usage indistinguishable from zero usage.
- Add a distinct native, read-only route backed by the official Codex CLI.

## Decision

The host admits an exact Pin, repository, Codex installation and private profile. The root
and policy-admin quorums sign workflow and package scope. The requester signs the exact Pin,
inputs and host execution declaration. Live admission and the Store's launch claim remain
required. The installed CLI accesses its own authentication store.

Only bounded, read-only calls (top-level or inside statically bounded loops, branches, and
parallel blocks) without tools or retries may use the local subscription route. The host sets the attempt count, time, bytes and token bounds. AFL retains its normal
wall, cancellation and compiled result checks. Subscription calls reserve tokens and zero
metered API microdollars. Complete observed counters settle the token reservation. Missing
counters retain it. Over-limit or schema-invalid results remain unresolved, with observed
usage retained separately when present.

## Consequences

The route uses the existing Pin and journal shapes. Its host declaration commits to the
installation, scope and limits before the requester signs. A launch with no definitive
result cannot be sent again on resume. API routes continue to require positive dollar
ceilings and their existing broker admission.

The Codex CLI controls in-flight generation. AFL's byte and wall limits are local, and its
token cap combines pre-dispatch reservation with post-turn validation. A simulator or fixture
can exercise lifecycle and accounting without establishing eligibility on a live account.
