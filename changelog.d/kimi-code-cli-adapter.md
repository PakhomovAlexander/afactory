- Register Kimi Code CLI (`kimi`) for Provider discovery, setup, status, model listing and
  prompt-only Task Workers. Workers use bounded private profiles with tools disabled and
  report unknown usage when prompt mode supplies no confirmed billing counters.
  See the [staging ADR](../docs/adr/2026-11-30-stage-kimi-code-cli-profiles-per-attempt.md).
- Recognize configured Kimi API keys and bind Kimi Tasks to the selected model route and
  credential method. Refuse route changes before sending a prompt.
- Deliver typed Kimi Worker requests up to 120 KiB with their output schemas and a fixed
  instruction requiring arrays for output ports, including ports with a single payload.
- Let Kimi rotate tokens directly in the verified OAuth directory while keeping session and log
  files in the disposable profile. Report rejected grants with a redacted authentication diagnostic.
- Lock the Kimi OAuth directory through prompts and model discovery. Use the verified OAuth
  pathname on macOS and Linux, and refuse launch if the source profile or its OAuth directory
  has been replaced or turned into a symlink.
- Fix Kimi Task Store replay in the Provider smoke test so it can verify recorded usage.
