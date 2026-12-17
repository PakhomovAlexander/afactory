# Advisory review of the bounded monitor epochs and budgets AFLIP

Astra (`codex-personal` · `gpt-6.3-astra` · `high`) marked the [current proposal](proposal.md) `ready` (`Blocker count: 0`, `Majors: None`, `Minors: None`) to enter formal Terra/Kimi design review. Each round ran in an independent ephemeral read-only Codex session against `PakhomovAlexander/afactory` `origin/main` commit `e15ee798804680db856202225f0620ca6e3b3065`, verifying the exact frozen UTF-8 proposal SHA-256 and all baseline source citations.

| Revision | Subject SHA-256 | Astra (`gpt-6.3-astra` · high) | Thread ID |
| --- | --- | --- | --- |
| Round 1 | `7d6a689836b1ddf9035b1dce9c4ad171de42d628ab22bdeaf8e7f56445afd63a` | `changes_requested` (13 blockers, 6 majors, 3 minors) | `01a27ee8-9d3e-73c1-9025-2b8be0876aac` |
| Round 2 | `107934b8a0fb30b4c6e881138200d7fc61a5b983f5d160587325b0fbe3419f22` | `changes_requested` (4 blockers, 5 majors, 4 minors) | `01a27ef5-b037-73f2-8aa1-e8f737b85b2b` |
| Round 3 | `0f60c237df0d280cab066fdfd5c54bbd4f3b9debcc25ffb048bf2ac207f58816` | `changes_requested` (4 blockers, 2 majors, 2 minors) | `01a27f01-8e61-7ad3-a620-ac3b03e3f8c4` |
| Round 4 | `aaa1650ecab4ee6fb84f5b54af09bb1866f5554ae182b011cba66b20965921ca` | `changes_requested` (2 blockers, 2 majors, 4 minors) | `01a27f0c-2ba7-7ee1-84e8-b0ff353ca9b0` |
| Round 5 | `d58cbe6379ee77b767f853ae2a1e5ddf551045bc4f63a297c870a5d945ac6199` | `changes_requested` (1 blocker, 1 major, 2 minors) | `01a27f16-c955-7e53-b5bd-e5f2da74dd8a` |
| Round 6 | `0b0b4c0efced7a10dcd59161b077ba7cf1047a87f518facf3aec57a92d1e2f6e` | `changes_requested` (0 blockers, 1 major, 1 minor) | `01a27f1f-18fd-7c31-87f3-1ff62bfc4a0d` |
| [Final text](proposal.md) | `2063c6d5488bbc9bdac8f94f451c764ed8b804b7102da53042ad7cddf3d4d31e` | **`ready` (0 blockers, 0 majors, 0 minors)** | `01a27f28-1358-7413-a74b-8beea1bdaf27` |

## How the proposal changed

| Round(s) | Key Astra findings | Steward disposition |
| --- | --- | --- |
| Round 1 | ADR-0145 prohibits read-only replay of `afl/ir@4`/`afl/store@32`; implicit info-flow via shared budget counter; missing `try_budget` total-dispatch continuation & affine receipt rules; Gate 6 exhaustion-hook undercounting; non-durable exhaustion hooks; inconsistent budget scope; concurrent `kv.delete` & crash-replay ABA holes; missing `kv.delete` result trust; baseline reproducer & Stage 7B citations. | Bumped persisted IR/Store to `afl/ir@5` / `afl/store@33` failing closed on `@4`/`@32`; restricted budgets to workflow scope with fixed-point trust labels and full total-dispatch rules; added durable `PendingExhaustion`, atomic request-bound `kv.delete` replay, normative 3-state tombstone generations, indexed `list_prefix`, and live SQLite crash-reopen matrix; split valid baseline reproducers and documented existing Stage 7B subrun execution. |
| Round 2 | Monitor `until` and hook continuation missing from fixed point; `list_prefix` 1 MiB overflow implicit channel; monitor completion losing reducer-journal registrations (`on_drain`, obligations, barrier outboxes); Gate 6 undercharging `revise`/`grant` hooks inside `try_budget`; subflow budget visibility; CAS replay precedence; deterministic `list_prefix` byte counting. | Added joint monitor + budget fixed point, `list_prefix` completion-trust propagation, `journal_delta` persistence, uniform dynamic hook firing bounds across `monitor`/`revise`/`grant`, subflow budget prohibition, fresh vs replayed CAS precedence, and canonical JCS `items` byte bound (`1_048_576` bytes). |
| Round 3 | Untargeted/filtered `on_exhaust` hooks and `revise` hooks escaped continuation trust; nonterminal Phase-2 transitions (`WaitingMonitor`) lost `journal_delta`; `on_drain` bounds omitted monitor-event multiplicities; ancestor hooks could bypass concurrent Memory barriers; separate registration vs capture timing; explicit watch completion trust. | Propagated all matching hook forms and filters into `monitor`/`revise` continuations; persisted cumulative `journal_delta` on every completed Phase-2 transition; folded monitor-event `on_drain` bounds; rejected Memory-writing ancestor hooks inside concurrent barriers (`E0407`); separated descriptor registration from capture materialization; added explicit watch completion trust. |
| Round 4 | Fresh entry into active `Phase2Running` omitted `journal_delta` restoration; sequential `for_each` without `yield` omitted loop back-edge in fixed point; settlement identity could alias enclosing non-monitor bindings; watch trust needed signed attestation downgrade. | Required universal fresh-entry restoration including `Phase2Running`; added all continuing sequential loop back edges (including no-`yield` `for_each`); resolved settlement by unique structural ID rejecting non-monitor collisions (`E0102`); required attestation-respecting watch result and completion trust. |
| Round 5–6 | Concurrent deferred writes could bypass sibling-arm `list_prefix` completion trust at barrier join; exhaustion-hook terminal precedence & lazy reason evaluation needed cross-engine definition; multiline no-`yield` `for_each` syntax and quiet-poll `until` qualification. | Required revalidation of deferred writes against enclosing barrier completion trust (`E0401`); unified first-terminating-hook precedence and deferred reason evaluation (`PendingExhaustion` stores unevaluated reason + frozen environment); fixed multiline no-`yield` fixture and quiet-poll `until` qualification. |

## Closing verdict (Round 7)

`codex-personal` · `gpt-6.3-astra` · `high` · thread `01a27f28-1358-7413-a74b-8beea1bdaf27` · subject SHA-256 `2063c6d5488bbc9bdac8f94f451c764ed8b804b7102da53042ad7cddf3d4d31e`:

> Verdict: ready
> Blocker count: 0
>
> Both Round-6 items (`R6-M01`, `R5-m01`) closed; Blockers: None; Majors: None; Minors: None. No new design blocker, trust violation, Gate 6 accounting defect, crash-recovery or replay hole, ADR-0145 violation, or inaccurate baseline citation in the reviewed revision. Ready for publication and formal Terra/Kimi design review.

Formal Terra and Kimi design review, project decision, and release availability remain tracked separately in [record.json](record.json).
