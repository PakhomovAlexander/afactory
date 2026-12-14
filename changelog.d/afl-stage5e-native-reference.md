- Package the AFL issue-sync reference executable and its operation schemas for Linux GNU,
  Linux musl, macOS arm64, and Windows x86_64. CI qualifies each installed offline bundle
  with native confinement and aggregates evidence from all four targets for the same revision.
  The functional gate checks bundle and receipt admission. The reference host uses the confined
  extension transport for bounded, supervised request and response batches.
- Forward issue-sync mutation errors only after a same-session lookup confirms the effect is
  absent. Withhold replies when that lookup fails to settle the mutation.
- Fix the Windows native reference build by compiling the Unix connector implementation only
  on Unix.
