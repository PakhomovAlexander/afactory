# ADR-2026-12-01-admit-cluster-report-collection-ants: Admit cluster Report Collection Ants

**Status:** proposed (2026-12-01). Extends [ADR-0274](0274-orchestrate-pinned-scenarios-and-admit-ant-occurrences.md)
for the explicit cluster context.

## Context

The pinned native Report Collection Scenario already signs Report deliveries, retains
per-origin progress and replays analysis by intent. Cluster metadata already provides a
linearizable transaction boundary bound to a specific recovery generation. Two controllers
must agree on a schedule decision before either can contact the Project Store.

## Considered options

- Use the controller's wall clock alone. A fast successor could admit an occurrence before its
  due instant.
- Use the standalone Ant Store as cluster authority. Its transaction cannot serialize a
  cursor and child reservation with a pause or replacement across controllers.
- Implement a second Report collector in the metadata service. Doing so would duplicate the
  native signed transport and analysis recovery.

## Decision

- Scope execution to the shipped Report Collection Scenario and an exact installed Project
  grant. The confirmed binding includes the profile recovery identity, Scenario and Ant pins,
  overlap policy and analysis budget. A new confirmation binds a replacement to its
  predecessor. Replacement requires an idle Ant and returns it paused.
- Use a bounded chrony observation on the trusted controller. Admission requires the lower
  end of its UTC interval to reach the scheduled instant. Resume and replacement use the
  upper end as a conservative boundary. Reuse the pinned native timezone resolution.
- Commit the cursor, occurrence, native child with its prepared intent, and reservation in
  one transaction. The immutable Ant incarnation, schedule generation and UTC instant
  determine the occurrence identity and derive the stable child and intent identities.
  Re-read quorum after uncertain acknowledgements and reuse the retained child and intent.
- Serialize Report effects on the pinned destination's existing Project Store lock and check
  the live Ant and reservation under that lock. A pause acknowledges after quorum records it
  and the lock drains. The controller sharing the same destination can resume delivery and
  analysis using the same signed Report and intent identities.
- Keep previous generation bindings and occurrence outcomes inspectable. A later generation
  owns instants strictly past the cutover. Treat the old unadmitted tail as retired at that
  boundary. The grant's analysis allowance covers each admitted collection Run, which
  makes zero paid inference calls.

## Consequences

Controllers require access to the same authoritative, lock-coherent Report Collection
destination and to a trusted synchronized clock. A lost quorum prevents new admission.
Recovery of the metadata profile and destination must preserve their history under the
operator's recovery procedure. A profile with a changed recovery identity requires fresh
owner confirmation. The offline Ant and manual Report entry points retain their existing
execution and authorization semantics.
