- The bootstrap installer restores owner access to private storage registries left with mode
  `000` by a restrictive umask, so installation can proceed without replacing the lock inode.
