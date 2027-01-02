- Inspect locked AFL agent operations with `af lang tools list --locked` and
  `af lang tools inspect`. Use `af lang tools plan` for a read-only view of each call's
  bindings, scope, budget, and route readiness before provider admission.
- Tool plans distinguish literal cost ceilings from compiled upper bounds that
  still require authenticated inputs. Workspace binding schemas describe the
  compiler's canonical relative-path rules and UTF-8 byte limit.
- Compare a legacy AFL source with a locked migration using
  `af lang tools plan PLAN.afl --migration-preview LEGACY.afl`. The preview explains inherited
  tool lists and call-site overrides without executing the workflow.
- Discover the three offline commands and their read-only effects through
  `af help lang tools --json`.
- Refresh shipped workflow locks to match the bundled AFL compiler and verify
  their bytes alongside offline workflow simulations.
- Report unsupported remote placement and incompatible implementer mounts or inputs
  as unavailable. Report implementer scopes that depend on unresolved runtime
  values as unknown.
- For Antigravity and Codex subscription read-only workspace routes, report mismatched
  models as unavailable and unresolved model expressions as unknown.
