# ADR-2026-12-09-aflip-governance: Keep AFL proposals and release evidence in a portable registry

**Status:** Accepted on verified merge (2027-01-02). See the
[charter record](../aflip/proposals/2026-12-09-aflip-process/record.json) for the accepted decision
and verified Task Store provenance.

## Context

AFL authors and agents need to discover proposed changes offline and establish what their
pinned release supports. A design decision and evidence of release or policy activation answer
different questions. The [governance charter](../aflip/proposals/2026-12-09-aflip-process/proposal.md)
describes the review and adoption process.

## Options

- Use issues and pull requests as the registry. This leaves discovery dependent on a hosted
  service and gives offline consumers no structured record of release availability.
- Use ADRs alone. ADRs record binding architecture decisions, while proposals need draft intake,
  exact-subject review evidence, and availability by version, surface, and scope.

## Decision

Keep one directory per proposal in the [AFLIP registry](../aflip/README.md), with a permanent
date-topic ID, a Markdown body, and an adjacent machine-readable record. The offline checker
validates structure, exact body digests, and lifecycle consistency. Full and selective validation
run the checker and its fixture suite as separate preflight steps.

Record charter adoption separately in the [charter record](../aflip/proposals/2026-12-09-aflip-process/record.json).
Acceptance requires distinct Terra and Kimi challenges, the final technical evaluation, and an
attributable project owner or scoped human delegate decision on the same exact proposal. Resolve
the evidence against the authoritative Task records before recording a disposition. Record process
availability against effective adoption evidence and capability availability against release and
conformance evidence for the exact version, surface, and scope.

## Consequences

Agents can discover proposals offline and consult availability alongside the specification,
contracts, and conformance evidence for their pinned release. For proposals without recorded
availability, agents need independent evidence that the pinned release supports the behavior.
The registry preserves original decisions and historical availability across supersession.
