- Sign AFL publication reports with the host's observed dispatch time so they can be verified
  immediately. The calibrated upper bound still governs approval expiry and wall budgets.
- Refuse AFL publication when the dispatch clock rolls back or the dispatch sample grows stale
  before a write. Recheck the signed opening authority and live revocations before merge.
