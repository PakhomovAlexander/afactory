# ADR-2026-12-14-cut-next-minor-rc: Select the next minor RC explicitly

**Status:** proposed (2026-12-14). Extends version selection in
[the developer CLI release decision](2026-11-12-own-release-cuts-in-a-repository-dev-cli.md).

## Context

From published stable main, `make release` selects an RC on the next patch line. A maintainer
preparing the next minor needs to start its RC sequence through the same release controller
and protections. An ordinary cut should continue to advance the patch line.

## Considered options

- Keep the patch line as the only choice. This leaves no way to start the next minor through
  the release controller.
- Default to the next minor. This changes the version selected by every implicit cut from
  published stable main.
- Allow arbitrary explicit versions. This permits skipping release lines or bypassing the RC
  sequence and the stable promotion prerequisites.

## Decision

From fetched main at stable workspace version `X.Y.Z`, the release controller permits an
explicit `make release VERSION=X.(Y+1).0-rc.N`, with a well-formed version and a positive RC
number. The current stable version must have a published, non-prerelease release record and a
tag naming matching versioned source in main's ancestry. An implicit cut selects an RC on
`X.Y.(Z+1)`. The two eligible RC lines at this starting point are the next patch and the
immediate next minor of the same major with patch zero.

Git tags and release records, including drafts and published releases, reserve versions on the
selected line. A reservation for the plain version blocks the cut. An explicit RC number must
exceed every reserved RC number on that line, and implicit sequencing chooses the next number
above the applicable maximum. The controller revalidates the selected version before creating
the release PR and before merging it.

Once fetched main carries an RC, further RCs stay on that line and must also exceed the RC
number on main. Stable selection requires an explicit plain version matching the RC on main,
its published prerelease record and matching tag in main's ancestry, an unused plain version,
and no newer RC reserved on that line.

## Consequences

Maintainers can opt into a minor release through the same RC and stable promotion sequence.
The release controller continues to require exact source and validation evidence, the reviewed
pin prerequisites and separate pin adoption, and the protected signing and publication checks.
Retries reconcile the same captured source and version under the existing authorization.
