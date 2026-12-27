- Run AFL step start, completion, and terminal error hooks in the durable engine.
- Reject workflows that declare `on_budget_threshold` before executing steps.
- Step hooks keep the trust, order and wall limits of the code around them, also after a restart, and the
  simulator applies the same rules to nested, filtered and later declared hooks.
- A workflow that asks for `pause_for_decide` at a budget threshold is refused before it runs, because the
  engine does not implement the pause. `action: notify` is still accepted.
