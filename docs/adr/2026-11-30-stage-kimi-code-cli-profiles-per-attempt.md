# ADR-2026-11-30-stage-kimi-code-cli-profiles-per-attempt: Stage Kimi Code CLI profiles per Attempt

Status: proposed, 2026-11-30

## Context

Kimi Code CLI 2.7.2 accepts a single non-interactive prompt as an argument and saves a native
session. Its terminal login stores credentials in a profile under `~/.kimi-code`. The native
prompt help defines neither an AF-compatible strict reply schema nor a tool sandbox option.

## Options

Staging a symbolic link to the operator profile would let an Attempt write session files and
refresh credentials in that profile. Passing the parent home would expose adjacent files and
settings. Resuming a native session from a streamed hint would restore context without the
reservation and lineage checks required for Worker session continuation.

## Decision

Copy bounded regular auth entries into a disposable private home. Copy `config.toml`,
`credentials/`, `device_id` and `tui.toml`. When present, verify the profile's `oauth/` directory
without following links and bind it into the disposable home with a symlink. Keep the prompt
process in a disposable working directory. Retain model and credential routing from the copied
config and set the tool allowlist to `mcp__af_disabled`. Kimi treats an MCP name without a tool segment as a
nonmatching entry. An empty allowlist leaves tools enabled. The adapter refuses source-writing and
shell effects. Run `kimi -p <prompt> --output-format stream-json` with an optional
`-m <model>`. Kimi 2.7.2 rejects `--auto` and `--yolo` in this mode.

The kernel owns typed reply validation. The adapter selects the final assistant frame without
tool calls, preserves native usage fields in the decoder and reports usage as unknown where
prompt mode supplies no confirmed billing mapping. Session resume hints carry no execution
authority. The Provider descriptor uses the existing unavailable-principal policy. Discovery
uses the native `device_id` file as a marker. Status for a registered profile also accepts
`config.toml` as a marker so an operator can register a hand-configured profile before the CLI
creates a device ID. Registration and status look for file-backed OAuth or direct API-key
credentials referenced by configured models. The CLI checks credentials when it runs a prompt
and refreshes OAuth tokens when needed.

## Consequences

Kimi owns token persistence in the linked `oauth/` directory. A completed native rotation is
visible immediately. AF locks admitted token directories during a prompt to coordinate
overlapping AF invocations. For copied `credentials/` tokens, AF also checks the original
token against the staged snapshot before writing back a valid refresh result at mode `0600`.
Sessions and other native runtime state remain in the disposable home and are removed after
the process is reaped. A CLI retry event reporting an invalid grant or required re-login settles
as `AuthRejected` with a redacted authentication diagnostic. Terminal login uses `kimi login`
and the selected profile through `KIMI_CODE_HOME`. The compiled Provider catalog registers
`kimi` for discovery, setup, model listing and Task dispatch. Model listing runs
`kimi provider list` against a staged profile and reports configured aliases. AF gives
each bindable model a selector that identifies its alias, upstream model, provider route and
credential method in the existing catalog ID grammar. AF checks the selector and local credential
evidence against the staged profile and keeps only the selected alias and provider in the prompt
configuration. Credential values do not enter the selector.

[Kimi prompt and command reference](https://moonshotai.github.io/kimi-code/en/reference/kimi-command)

[Kimi configuration reference](https://moonshotai.github.io/kimi-code/en/configuration/config-files)
