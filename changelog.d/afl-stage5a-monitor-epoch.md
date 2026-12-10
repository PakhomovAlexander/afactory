- Implement Stage 5A two-phase `MonitorEpoch` in `afl-lang`, `afl-ir` (`afl/ir@3` /
  `afl/compilation@4`), and `afl-engine` (`afl/store@24`): mandatory `max_polls` validation on
  `mode: on_diff`, durable quiet-poll `(poll_count, last_poll_digest, next_poll_at)` checkpoints,
  atomic Phase-1 diff commit `(diff_epoch, Phase2Running, ev_payload_ref)`, external `until:`
  predicate evaluation, and NTP slew-aware clock + `err_remote` deadline accounting.
