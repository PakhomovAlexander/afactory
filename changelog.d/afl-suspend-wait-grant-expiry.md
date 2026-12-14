- Validate a grant-backed AFL suspend wait before recording grant expiry or firing its timeout
  hook. Recovery refuses mismatched wait identities, missing or mismatched grant charges, and
  suspended waits or spent probes without a recorded launch.
