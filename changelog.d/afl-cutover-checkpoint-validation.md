- Require AFL structural checkpoint version 5 for replay. Captured state includes
  the required decision-hook field under
  [ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).
- Validate completed ordinary call checkpoints against their source effects and
  typed results before publishing an AFL live migration target.
