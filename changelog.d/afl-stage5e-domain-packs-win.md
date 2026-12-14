- Implement AFL Stage 5E domain packs (`@af/calendar@1`, `@af/media@1`, `@af/ledger@1`,
  `@af/podcast@1`, `@af/release@1`), non-SHM JSON-RPC reference extension
  `@ext/issue_sync_ref@1`, Windows AppContainer/WFP/JobObject/`win_ro_mapping` confinement
  modules (`unsafe_code = "forbid"`), `afl/ext-test-report@1` with `cross_os_claim_eligible`
  derivation, and 100-seed fault-injected simulation for `podcast-episode.afl`.
