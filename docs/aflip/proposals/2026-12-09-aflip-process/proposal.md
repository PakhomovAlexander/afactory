# AFLIP-2026-12-09-aflip-process — How AFL evolves

Kind: process
Requires: none
Supersedes: none

## Purpose and scope

Any agent or person can propose a change to AFL by giving it a stable name, showing the behavior that should change, and explaining how another implementation could verify the result. An implementer should be able to find the decision offline. An agent generating AFL should also be able to establish which released capability it may use.

| Change | Route |
| --- | --- |
| Changes what AFL accepts, rejects, computes, authorizes, persists or resumes | Language AFLIP. Include removals and changes to previously valid programs. |
| Changes a public agent-facing CLI, diagnostic, help, simulator or interchange contract | Tooling AFLIP. A renamed JSON field counts even if the terminal display looks identical. |
| Changes a shared package contract, extension ABI or rule that crosses package boundaries | Package AFLIP. Explain why the rule belongs at that layer. |
| Changes proposal governance, decision rights or availability reporting | Process AFLIP, reviewed under the process in effect when submitted. |
| Restores behavior already specified, corrects wording without changing meaning, or changes an implementation detail | Ordinary bug, documentation or implementation route. Cite the existing rule. Private observations can enter the Project backlog. A package-local addition follows its package's normal route. |

The steward chooses the primary kind and lists all affected surfaces in the proposal. Split changes that can receive independent decisions. Use the existing language spec for normative behavior and ADRs for binding architectural decisions. A change to a rule governed by an ADR also follows that ADR's amendment or supersession process. Link the two records. [AFL language specification](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5/docs/design/afl-v1/LANGUAGE-SPEC.md) · [Afactory ADR guide](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5/docs/adr/README.md)

## Identity and intake

Use one directory per proposal. Its identity is `AFLIP-YYYY-MM-DD-topic`. Choose a short lowercase, hyphenated topic. Search current proposals, including those declined, deferred or superseded. For an unregistered collision, select a more specific topic. Once shared, keep the ID and path. A title, steward or planned release can change while a draft develops.

If simultaneous drafts describe the same change, their stewards select a continuing record and move the examples and objections there with attribution. Preserve the other ID as withdrawn with a decision reason and link to the continuing ID. If distinct proposals affect the same rule, cross-link them and resolve precedence or dependency before acceptance. Authors can hand off stewardship by recording the new steward and next action.

## What a reviewer needs

Start small. To enter review, supply enough detail for someone outside the original conversation to answer these questions.

1. **What goes wrong today?** Give the smallest example, the AF build and language/package versions, the current observation and the desired result. Separate observed behavior from a prediction.
2. **What is the proposed rule?** Describe the before and after from an author's and an implementer's perspective. Identify the exact spec clauses or machine contracts to change. Give one valid case, one refusal or boundary case, and the diagnostic or recovery an agent should see. For a process change, use contributor actions and outcomes as the examples.
3. **Why this layer?** Consider leaving the language alone, improving tooling, or using an existing package. State the strongest objection and how a counterexample would change the decision.
4. **What happens to existing work?** Address affected source, packages, schema versions, IR, durable identities, pinned runs, authority, and release scope as applicable. Preserve captured Pins and original runtime authority. Follow the repository's versioning policy for changed persisted shapes. [Versioning decision](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5/docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md)
5. **How will we tell that it works?** Name a reproducible fixture or conformance probe and its expected result. An authority change includes a denied path and its observable effect count. An agent-UX change includes a cold-start editing or recovery task. Performance, cost and productivity claims require a measured baseline, comparable candidate and stated conditions.

## Review and decision

The **steward** owns the text and responds to objections. People and agents using the affected surfaces can submit counterexamples on the proposal PR. The steward summarizes substantive dissent and its disposition in the proposal before sealing it for decision. For a breaking change, seek feedback from an affected consumer and record the response or the outstanding uncertainty. A maintainer can return an underspecified proposal to draft with a concrete next action.

The **design reviewers** challenge the same sealed proposal and original requirements. For Afactory design-only acceptance, use the active catalog's design Pipeline. Its independent Terra and Kimi challenges and final evaluator's acceptance must refer to the same design. Record each challenge artifact and the final evaluation. Missing, duplicate, failed, stale or unresolved evidence leaves the design open. The active catalog controls model and provider bindings. [Design Pipeline contract](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5/docs/issue-workflows.md)

The **decision-maker** is the project owner or a human maintainer explicitly delegated by the owner for the affected scope. The decision cites the authority or delegation, exact proposal digest, outcome, rationale and review evidence. The technical evaluator supplies design evidence. The authorized human records the project decision. Additional agent votes cannot substitute for either role. Submission uses the proposal PR for discussion and the repository's ordinary verified merge for adoption.

| Current status | Who acts and what changes |
| --- | --- |
| `draft` | The steward completes the review questions and requests `review`, or records a withdrawal. |
| `review` | The steward revises or returns to `draft`. The decision-maker can accept, defer or reject. The steward can withdraw. A substantive edit invalidates reviews of the old bytes. |
| `deferred` | The decision-maker records the blocking question and a condition for reconsideration. When it is met, the steward cites the prior decision and returns to `draft`. |
| `accepted` | The exact design has a recorded, authorized decision. Implementation and release add evidence to its record. |
| `rejected` or `withdrawn` | Retain the disposition, reason and decision evidence. A materially different approach gets a new ID and links its predecessor. |
| `superseded` | An accepted successor expressly replaces the whole design. Accept the successor and update the predecessor's status in the same change. Retain the original decision and its historical availability. If only some clauses change meaning, the successor carries forward the clauses that still apply. |

Decision and review records must match `sha256:` plus the lowercase SHA-256 of the **exact UTF-8 bytes of proposal.md**, including its final newline. The first five lines of that file bind identity, title, kind, dependencies and supersession to the reviewed text. For an attachment that the decision relies on, include its immutable revision or content digest in that text. Store review and decision evidence in the neighboring JSON file so recording a vote cannot change the digest it refers to. During review, changes to the text require fresh evidence. After acceptance, change meaning through a successor AFLIP. Git history preserves prior decisions when a deferred proposal returns to draft.

An accepted design may require other accepted designs. Check dependencies and overlapping decisions against the current merge base before adopting it. An approved scope and budget, placement, and the normal implementation and verification Pipelines govern execution. The repository PR includes its genuine AF Task report. This process grants no budget, host permission or publication authority.

## What agents can rely on

The proposal body is the reviewed design. The decision record tells a reader which revision and outcome the project adopted. Existing released behavior forms the baseline and needs no retroactive AFLIP. The release-specific language spec, package/schema contracts and conformance evidence tell a consumer what works. If they disagree, record the discrepancy and keep targeting the behavior supported by the consumer's pinned release.

For each delivered capability, the implementing maintainer updates the relevant spec and help, runs the named conformance cases, and links the implementation and results. Record an availability entry only when a named released version supports that surface and scope. For example, offline simulation on one target and live execution on another can ship separately. A release candidate entry applies to that candidate. A process proposal records an effective policy revision and its adoption evidence once the policy takes effect. A release removal or scope change gets a new decision and scoped evidence. A historical release entry continues to describe that named version.

## Machine record

Each directory contains `proposal.md` and `record.json`. The record's `schema` field identifies the format as `aflip/1`. The [reader and structural checker](../../aflip.py) implements the format. The [template](../../template/record.json) supplies the field layout for a draft.

| Fields | Meaning |
| --- | --- |
| `schema`, `id`, `title`, `kind` | Format, stable ID, human title, and primary route. |
| `status`, `steward`, `next_action` | Current governance state, responsible contributor and the next step or closure condition. |
| `requires`, `supersedes` | Arrays of known proposal IDs. The latter identifies full replacements. Each superseded design has one immediate accepted successor. |
| `review` | `null` or an object with `subject_sha256`, `terra`, `kimi`, and `evaluation`. Use separate, resolvable artifact references. |
| `decision` | `null` or an object with `disposition`, `by`, `subject_sha256`, `evidence`, and `reason`. An accepted or superseded proposal retains its acceptance. A withdrawal can cite the steward's recorded action. |
| `availability` | An array of objects with `surface`, `version`, `scope`, and `evidence`. Each entry identifies an exact supported configuration and points to release and conformance evidence, or to activation evidence for a process. |

The checker validates shape, references, digest agreement and lifecycle consistency. To trust an outcome, also verify the reviewed artifacts, approving identity and decision in the authoritative repository. A draft copied into a fork is a useful contribution, and a self-authored JSON decision in that fork confers no authority on the upstream project.

## Bootstrap and conformance

This proposal defines how to adopt the first edition. The workspace can accept draft submissions immediately. The existing project owner and AF review rules supply the authority for first product adoption. Review these exact bytes, merge the charter and its decision record into `docs/aflip/`, and record the effective revision. Subsequent changes to these rules use a process AFLIP.

An independent consumer should be able to reproduce four outcomes using the reader and two records:

- A new draft is discoverable by its stable ID and reports an empty availability list.
- Substituting a different proposal body after review makes the old digest fail validation.
- An accepted feature with zero availability entries stays unavailable for code generation until there is separate evidence for the consumer's release.
- Two simultaneous proposals with distinct topics do not modify a shared counter. If one supersedes the other, the registry can resolve both IDs and the older feature's original release evidence.

The main trade-off is the cost of formal review. Routing conformance fixes and local package work directly keeps that cost focused on public contracts. Python's PEP process offers a precedent for a process proposal that defines future proposals. Rust's RFC process distinguishes design acceptance from implementation. AFL adds revision-bound design evidence and release-scoped availability for machine consumers. [PEP 1](https://peps.python.org/pep-0001/) · [Rust RFC lifecycle](https://rust-lang.github.io/rfcs/introduction.html)
