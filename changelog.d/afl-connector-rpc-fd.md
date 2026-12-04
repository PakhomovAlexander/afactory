- Add the public `af-connector` library with a private `--rpc-fd` Unix socket for confined AFL
  calls and read-only mounts via `SCM_RIGHTS`. Resolve extension fixtures from
  `AF_WORKSPACE_ROOT` when a warm Task gate reuses relocated test binaries.
