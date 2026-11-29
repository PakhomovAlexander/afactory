- Fleet briefings preserve live readings and timeout diagnostics when optional cache access
  stalls. OpenSSH connection timeouts use the same diagnostics as the command deadline.
- Project origin readers hold at most 64 MiB of database and WAL snapshot buffers across
  Project and Task replay.
