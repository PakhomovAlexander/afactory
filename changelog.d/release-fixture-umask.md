- Release-contract checks now pass with group-writable caller umasks by creating disposable
  Git checkouts, preflight worktrees and retained signed pin evidence with private write
  permissions.
  The release-contract suite exercises both checkout paths in isolated processes under
  umasks 0002 and 0077 and checks that fixture setup restores the caller's mask.
- Installed Kimi implementers now direct new test classifications to DevRec fragments.
  Catalog tests verify the exact Worker bindings for the product and operator profiles.
