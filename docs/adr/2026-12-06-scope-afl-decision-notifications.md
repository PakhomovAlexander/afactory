# ADR-2026-12-06-scope-afl-decision-notifications: Scope AFL decision notifications

**Status:** proposed (2026-12-06).

## Context

The frozen AFL workflows declare notifications for ordinary and protected
decision requests. Sections 4.2 and 6 require authority and distinct-quorum
checks before a notification or pending decision. The synchronous CLI already
binds one-shot connectors to the host admission, repository and run.

## Options

A general notification service would introduce a new protocol and egress
authority. Sending to every owner group admitted by signed workflow trust would
give the workflow control over which destinations a connector could reach.

## Decision

Use the existing local connector binding for `@std/notify@1.send@1`. Its
argument schema must name the exact permitted recipients or groups with
`recipient.const` or `recipient.enum`. The host checks that scope before
reserving the notification. Signed workflow and package admission continue
to govern use of the operation.

Check distinct signer eligibility and admit the exact decision consumer before
running matching hooks. Use the existing effect reservation and launch claim
for each notification, keyed by the decision and captured hook frame. Write
the pending decision after the hooks finish.

## Consequences

Status and resume can return the same pending decision without repeating a
confirmed notification. An uncertain send remains unresolved under the
existing effect rules. A Git publication decision still requires its own
admitted adapter and live Git subject.
