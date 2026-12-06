# AFL 1 syntax

Use `afl_lang::parse` to parse one complete source file and `afl_lang::lex` to inspect
individual tokens. Both return the first diagnostic with a half-open byte span.
The syntax tree borrows source spellings, including literal spellings, complete
argument values, and nested statement bodies. A Size literal ends in `KiB`, `MiB`,
`GiB` or `TiB`. The conformance tests exercise both
entry points with standalone copies of the quickstart and five design blueprints.

The parser uses Appendix A's newline and comma separators. Word tokens are
classified in context so keywords such as `agent`, `grant`, and `state`
can also appear in member positions. Top-level monitors have workflow-style
headers, while a monitor statement has properties and an optional grant and
event handler, as exercised by the podcast blueprint.

The tree records post-RC1 syntax with source spans for the verifier. Availability
that depends on package resolution, such as the standard control package's
`spawn_subrun` operation or a connector's `suspend_wait` execution mode, is determined
when a verifier resolves the call target. Names, types, argument contracts and
loop bounds are also checked during verification.
