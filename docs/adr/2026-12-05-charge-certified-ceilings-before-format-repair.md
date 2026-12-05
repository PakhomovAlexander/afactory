# ADR-2026-12-05-charge-certified-ceilings-before-format-repair: Charge certified ceilings before format repair

**Status:** proposed (2026-12-05). Narrows the unknown-usage re-ask refusal in
[ADR-0208](0208-recover-an-attempt-from-a-transient-provider-failure-and-a-reply-that-does-not-parse.md)
and the zero-charge and abandoned-charge rules for this admission only in
[ADR-0143](0143-charge-zero-and-record-unknown-usage-when-no-usage-is-reported.md) and
[ADR-0209](0209-recover-a-lost-or-interrupted-attempt-without-charging-its-reservation.md).

## Context

A malformed Worker reply can arrive without a complete bill. A reservation alone does not
prove how much of it remains. Some adapter implementations can enforce a verified bound on
the full bill of one invocation on a configured route.

## Considered options

- Use the Task reservation as the bill. This would conflate reserved capacity with
  provider-reported usage and could authorize another call without a bound on the first.
- Permit a repair when a configured model name or reply claims a ceiling. Neither source
  can enforce a ceiling.
- Obtain an enforceable ceiling from the trusted adapter and commit both calls' ceilings
  within the live Attempt reservation before the repair. This bounds the extra request
  and retains the distinction between budget charges and reported usage.

## Decision

An adapter may certify an enforced bound on all chargeable tokens of each invocation on its
configured route, including inputs, outputs and any internal turns. The common runner can use
this capability for one format re-ask under the existing recovery policy. It checks both
ceilings against the remaining original reservation and passes the per-invocation allowance
to the adapter. The Store commits the conservative charge under the active Attempt's lease
and deadline before the caller can dispatch the corrective request. The Store refuses a
duplicate admission, a preceding in-Attempt retry or a charge that exceeds the reservation.
An unsuccessful or interrupted dispatch after that commit retains the conservative charge.

`TaskProviderEvent@2` records the admission separately from usage and settlement. Replay
reinstates its charge, including after writer loss. A charge alone supplies no usage counters.
A partially observed bill remains incomplete, and the kernel still validates the returned
Worker reply and applies independent verification. The structured single-call limit remains
binding. Metered format repairs continue under ADR-0208.

## Consequences

Kimi Code CLI does not certify a ceiling. A format failure with unknown usage gives it zero
additional calls. The admitted path is covered with a counted adapter using configured
ceilings and the same Task Store and scheduler code used by production Workers.

`RunEvent@7` encloses every current journal event, including `TaskProviderEvent@2`. A fresh Store
writes the current SQLite layout. Open refuses earlier layouts before setting journal mode or
writing schema. Use the executable pinned to the earlier release to read an earlier Store.

The Task event stream uses `af/task-event@6` for all events and its terminal record. The terminal
record carries the Task state. `af/task-inspection@25` displays current Provider records in log
order. Direct Task bundles use `af/cluster-direct-bundle@5` with current journal envelopes.
