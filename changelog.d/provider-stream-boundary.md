- CLI Workers share process supervision and native stream decoders with Telemetry. Dropped
  Telemetry frames do not affect replies, billing, model substitution refusals, or transcript
  cleanup. Task planning uses Provider capabilities to preflight strict reply schemas.
- The Telemetry dependency guard checks Cargo's resolved package IDs, including patched packages,
  to enforce the `af-provider-api` leaf boundary.
