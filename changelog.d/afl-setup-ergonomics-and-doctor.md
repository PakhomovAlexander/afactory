- Enriched AFL admission and trust scope diagnostics across `bounded_subscription_attempts`,
  `claude_subscription` pin checks, `afl-engine`/`afl-ir` signed scope checks, and
  `admit_afl_state_dir` (which now creates missing AFL state ancestors with `0700` permissions).
- Added `claude-subscription` parity in `af worker enroll-provider`, `providers.d` profiles,
  `af lang provider-info`, and local grant `allow_user_home` resolution.
- Auto-pinned `codex-code-mode-host` SHA-256 digests in `af worker enroll-provider` and upgraded
  `af lang doctor` with provider/helper checks, auth-path skew warnings, opt-in `--check-auth`
  probes, and `--workflow` / `--env` zero-token admission bounds dry-runs.
- Added static `E0807` built-in implementer `input`/`context.mounts` key diagnostics in
  `af lang check` and `af lang tools plan`, plus an `implementer` alias for `codex_implementer`.
