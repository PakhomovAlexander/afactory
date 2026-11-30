- Standalone AF commands can coordinate storage writes under restrictive umasks. They recover
  inaccessible owner-private producer registries in place, preserving the account-wide lock.
- The standalone installer refuses a storage registry replaced with a symlink during permission
  repair and leaves the symlink target's permissions intact.
