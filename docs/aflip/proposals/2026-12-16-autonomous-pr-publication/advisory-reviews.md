# Advisory review of the autonomous PR publication AFLIP

Astra (`codex-personal` · `gpt-6.3-astra` · `high`) marked the [current proposal](proposal.md) `ready` (`Blocker count: 0`, `Majors: None`, 1 editorial minor) to enter formal Terra/Kimi design review. Each round ran in an independent ephemeral read-only Codex session against `PakhomovAlexander/afactory` `origin/main` commit `e15ee798804680db856202225f0620ca6e3b3065`, verifying the exact frozen UTF-8 proposal SHA-256 and all baseline source citations.

| Revision | Subject SHA-256 | Astra (`gpt-6.3-astra` · high) | Thread ID |
| --- | --- | --- | --- |
| Round 1 | `aac22c02110c6a403d048e89a9389dfed7c57908d5b6f824ebe8ee14f4308a48` | `changes_requested` (11 blockers, 4 majors, 2 minors) | `01a27ee8-c89b-72d3-a552-e08249c386e1` |
| Round 2 | `d974edf4bf3cec1c5ed2f94f21887d61340efa3aea12a9f1ba5fc091382af037` | `changes_requested` (5 blockers, 6 majors, 3 minors) | `01a27ef5-d784-7352-98e5-6360da36c3aa` |
| Round 3 | `52a8717b41f10071a908b319b49f539474e4309406c600ea38c56cb8b0166c01` | `changes_requested` (2 blockers, 4 majors, 3 minors) | `01a27f01-a902-7dd3-97d8-a5d702d7cd70` |
| Round 4 | `ec4934b80c5018cc3c346d26e266c3735b73a4afc339169a5bd51aaf08d55a1b` | `changes_requested` (2 blockers, 0 majors, 2 minors) | `01a27f0c-5298-7e21-98d0-d08081115ceb` |
| Round 5 | `5ca16fc33376f6052553997fa21a4340b2b3dcde99555c75164e03437628276e` | `changes_requested` (1 blocker, 0 majors, 2 minors) | `01a27f16-f294-7b63-a5e3-01c088acf1fd` |
| Round 6 | `5ec587d7382866a9410fd8422254d9cef40fb5b4407c44ae465a191d1833b0bb` | `changes_requested` (0 blockers, 1 major, 1 minor) | `01a27f1f-5394-7b10-9c93-09fcbb8285b2` |
| Round 7 | `12ab63b35233fd0ccd305c320cf80941b874910b13b08b8e2670cae54b7ada24` | `ready` (0 blockers, 0 majors, 1 editorial minor) | `01a27f28-2d23-7121-8342-edf5c835d56c` |
| [Final text](proposal.md) | `78bc2edc1e82bc729a94aabcdd06474476ae022cc42fd1f34473f2909d714604` | **`ready` (0 blockers, 0 majors, 1 editorial minor)** | `01a27f44-37ec-7141-9af4-bf37f0988d9e` |

## How the proposal changed

| Round(s) | Key Astra findings | Steward disposition |
| --- | --- | --- |
| Round 1 | Native verification gate required `in.issue_number`; `VerifiedOp` alone lacked provenance; `afl/run-report@1` hardcoded `issue: i64`; pre-dispatch sponsor keying assumed unknown `pr_number`; namespace wildcard fallback bypassed exact package opt-in; protected-path group & `allow_self_approval` discrepancies; split prep/dispatch active deadlines; bundled closure digest compatibility; split baseline reproducers & 3-layer conformance. | Added `@af/review@1.verify_autonomous_goal@1`, `@af/git@1.checkout_worktree@2`, `afl/run-report@2`, two-phase `EffectKey` sponsor linkage, exact `[packages."@af/git@1"]` opt-in, configured `protected_group` + `all_of_groups` alignment, removed compiled `allow_self_approval` exception, scoped root-workflow availability, and split 3-layer conformance. |
| Round 2 | Mandatory agent execution lowers call-site `pc_trust <= TaskOutput`; `afl/publication-gate@1` did not bind autonomous origin/optional args; Gate 6 undercounted preparation on rejection branches; `Receipt::Open { number }` changed without versioning; cross-Pin sponsor key reassignment (`P -> Q`); autonomous-only production Pin selection; exact `signed-decision@3` golden encoding. | Replaced call-site `pc_trust` rule with verified observation production + unswitched data flow; versioned `afl/publication-gate@2`; preserved `Receipt::Open { number }` deriving `pr_url`; added `sponsor_pubkeys` + root `TrustAnchor` continuity; charged preparation before branching; required production publication Pin for autonomous-only workflows; provided golden `signed-decision@3` optional fragments. |
| Round 3 | Positive workflow excerpt mismatched `catalog.rs` (`run_suite@1`, `verify_goal@1`, `seal_snapshot@1`); crash-safe cumulative active/reconciliation allowance needed across interrupted intervals & hook-preflight double preparation; explicit autonomous sponsor union; `evaluate_delta@1` unreachable at `VerifiedOp` entry; renamed-key `T2`/`T3` fixtures; unchanged `afl/git-dispatch@1` wrapper. | Scoped initial producer to `@af/bench@1.run_suite@1.report_digest`; specified durable `afl/store@33` phase/allowance ledger; defined autonomous `sponsors` = requester ∪ starter ∪ signers with normalized Ed25519 `sponsor_pubkeys`; retained unchanged `afl/git-dispatch@1` carrying `afl/run-report@2` in `body`. |
| Round 4–6 | Aligned positive workflow excerpt verbatim with `af-dev-issue.afl` (`"task"` check, declared agents, mounted contexts, independent `EvalVerdict`, typed `in.base_branch`); entered `Dispatching` + persisted verified `signed_approval_ref` atomically before preflight and decision checkpointing; expanded preflight quorum exclusions by normalized `opening_sponsor_pubkeys` before hooks/quorum checks. | Adapted `af-dev-issue.afl:35-232` pattern cleanly; persisted `signed_approval_ref` atomically on `Dispatching` entry for fresh-process pre-reservation recovery; expanded preflight current-principal exclusions by historical name or normalized key (`decide_unsatisfiable_escalated` on sole-member `Q`); fixed `--seed <S>..<S>` and continuation-trust description. |
| Round 7–8 | Round 7 closed all remaining majors/blockers (`ready`). Pre-PR `markdownlint-cli2@0.22.1` reported 9 `MD038/no-space-in-code` errors on line 220 from nested single backticks inside single-backtick inline code spans. | Wrapped the four template string literals on line 220 in CommonMark double backticks (`+8` backticks, zero semantic change); Astra Round 8 delta review independently verified the exact `diff -u`, SHA-256, CommonMark/GFM rendering, and `0` `markdownlint` errors. |

## Closing verdict (Round 8)

`codex-personal` · `gpt-6.3-astra` · `high` · thread `01a27f44-37ec-7141-9af4-bf37f0988d9e` · subject SHA-256 `78bc2edc1e82bc729a94aabcdd06474476ae022cc42fd1f34473f2909d714604`:

> Verdict: ready
> Blocker count: 0
>
> Delta confirmation against Round 7 (`12ab63b3...`, thread `01a27f28-2d23-7121-8342-edf5c835d56c`): `diff -u` confirmed only line 220 changed (+8 backticks across four string literals, purely presentational); CommonMark and GFM preserve all four optional-field combinations verbatim; `markdownlint-cli2@0.22.1` passed with 0 errors. Blockers: 0; Majors: 0; New minors: 0; 1 carried-over non-blocking editorial minor (Alternatives line 275 parenthetical `run.started_by` vs configured GitHub publisher identity). Round 7's readiness verdict stands for the revised digest.

Formal Terra and Kimi design review, project decision, and release availability remain tracked separately in [record.json](record.json).
