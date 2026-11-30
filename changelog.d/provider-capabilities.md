- Provider commands share one registration table for `--kind` validation, help and completion.
  Adapters declare their CLI or SDK transport, discovery rules and supported login paths.
- Provider registration rechecks the directory it authenticated before writing the registry.
  Search-only auth directories remain eligible for `provider add` and `provider detect --apply`.
- Provider discovery applies registrations in bounded batches so large scans can register logins
  under a low open-file limit
  ([ADR-0206](docs/adr/0206-detect-provider-logins-and-register-them-through-add.md)).
- `provider detect --apply` reports `skipped_cli_off_path` and exits 4 if an authenticated
  login's registry entry was removed during the scan and its CLI is off `PATH`.
