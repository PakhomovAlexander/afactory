- Add opt-in cluster artifact publication and verified fetch through pinned filesystem replicas
  and the etcd metadata adapter, with repair, read leases and version-specific collection.
- Check the artifact release contract and run the independent receipt judge in the functional
  durability fixture, including exact cold downloads and reconciliation after a lost reply.
- Ship version 2 cluster artifact and metadata responses, including version 2 dispatch records.
- Bind cluster Work and Gate dispatches to exact artifact versions. Claims and acknowledgements
  require a fresh verified replica read, and executors receive the verified bytes at handoff.
- Describe the version and local file arguments in `af cluster artifacts` subcommand help.
