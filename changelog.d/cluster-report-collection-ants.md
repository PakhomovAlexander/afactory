- Enable scheduled Report Collection on an attached cluster profile. Cluster Ants retain
  occurrence reservations across controller replacement, fence collection on acknowledged
  pause, and record owner-confirmed schedule cutovers. Cluster Ant registration version 2
  supersedes version 1.
  The JSON command catalog lists `af ant cancel-active` as a token-free cluster state write.
  See [cluster Ant admission](../docs/adr/2026-12-01-admit-cluster-report-collection-ants.md).
