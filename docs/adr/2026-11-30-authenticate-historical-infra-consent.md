# ADR-2026-11-30-authenticate-historical-infra-consent: Authenticate historical infrastructure consent

**Status:** accepted on reviewed merge (2026-11-30). Narrows
[ADR-0145](0145-read-only-what-this-release-writes-and-version-every-changed-shape.md)
for the specific v1 infrastructure journal exception below.

## Context

The single-allocation Proxmox trial left physical resources on the management host. The VM608
journal ties an original release approval to verified shutdown and retained disk capacity.
Discarding that record would hide the charge. Rewriting the original consent into batch fields
would put different approved values under the same approval ID.

## Considered options

- Discard the trial journal under the general release rule. The retained disk would lose its
  accounting record.
- Translate saved intents into current executable plans. This would change the approved
  representation and could replay a physical effect under a different controller.

## Decision

The controller may service original `af/infra-journal@1` receipts for the configured scope and
owner policy. It reads the v1 file in place and exposes the exact original setup, allocation and
release approvals as `historical_v1`. It checks each receipt's canonical JSON representation and
recomputes its original ID. The applied setup receipt in the journal must agree with its indexed
copy. Missing or altered fields, alternate shapes and unverifiable identities fail closed before
any receipt or provider effect.

Current allocation status and quota accounting are separate from the original consent. Recorded
verified shutdown and measured retained disk may inform that accounting. Replaying completed setup
and release consent returns its saved receipt. Pending v1 operations remain visible for inspection.
Every historical provider mutation remains under the original controller.

## Consequences

The current writer emits `af/infra-journal@3`. The exception grants no write, migration or provider
authority over v1 journals. The general refusal rule applies to other unsupported journal versions.
