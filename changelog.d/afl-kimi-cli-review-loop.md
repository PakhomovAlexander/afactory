- Add a direct AFL Kimi Code CLI broker and a bounded review loop with strict simulations
  for a clean candidate, one successful repair and exhaustion. The source route uses a
  host-pinned CLI profile and a network-denied harness. The review loop declares its
  timeouts and retry limits explicitly. Review and repair can share one provider
  while retaining their distinct result contracts. The broker verifies private
  OAuth file ownership and records supported standalone usage frames.
  Real-model validation is pending.
- Restore captured read-only AFL memory in provider turns, including direct
  Kimi CLI prompts, under the configured request byte ceiling.
- Admit read-only memory as the only provider context. Bound complete Codex and
  Pi requests by the reserved input allowance before signing, and retain
  observed usage from rejected model turns and direct Kimi CLI replies in `afl/store@29`.
- Retain measured provider usage when AFL rejects benchmark attestations or endorsed triage
  output. Reopening the Store preserves the observation and the original dispatch fence.
- The signed Kimi patch fixture checks that valid content passes in isolation and that incomplete
  check evidence rejects the patch on macOS.
- The signed Kimi review and patch fixtures pin a private Node copy with explicit executable
  permissions so the CI tool cache's file modes do not affect harness admission.
- The prior Linux acceptance reported successful focused catalog, direct adapter, and strict
  scenario runs. The implementation sandbox reported the following from `uname -a`.

  ```text
  Linux task-604 6.12.115+deb13.1-amd64 #1 SMP PREEMPT_DYNAMIC Debian 6.12.115-2 (2026-11-01) x86_64 GNU/Linux
  ```

  ```sh
  cargo nextest run --locked -p af --test it catalog_digest::
  cargo nextest run --locked -p af --bin af lang::lifecycle::tests::kimi_cli_cases
  cargo nextest run --locked -p af --test it kimi_cli_review_loop_simulates_one_bounded_repair_and_disposes_worktrees
  ```

  The sandbox rerun passed the catalog and strict scenario tests. Both direct adapter fixtures
  stopped at loopback socket setup with `Operation not permitted`.
