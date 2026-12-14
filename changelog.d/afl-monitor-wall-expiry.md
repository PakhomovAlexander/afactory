- Keep AFL monitors on their original wall deadline across clock adjustment and reboot while
  preserving the UTC bounds for signed authority, poll cadence and remote retention.
  Persist consumed wall time and the highest signed-admission clock bound in `afl/store@29`
  so a restart cannot replenish time already spent or revive expired authority.
