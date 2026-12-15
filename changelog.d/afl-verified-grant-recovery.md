- Require signed delegation or an exact signed decision to issue an AFL grant. Commit issuance,
  receipt consumption and the workflow checkpoint together, and enforce expiry when claiming a
  first send. Claimed operations retain their original paid key for reconciliation.
  AFL opens the new run-store format `afl/store@25` and refuses older stores.
