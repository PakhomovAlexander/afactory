- Allow release-target records to merge independently while the repository still pins the
  current publication. Release preparation records the combined target inventory for the new
  version. Pin refresh verifies its signed checksums against that inventory, and hosted
  `nobuild` continues to use the reviewed base without compiling DevRec.
- Rehearse DevRec release preparation and retry with the published pin's complete target
  digests and retained signed evidence where required.
