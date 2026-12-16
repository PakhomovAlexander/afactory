- Show AFL subruns and export their trace links only when a completed host spawn effect and
  the child header agree on the parent, child and spawn frame.
- Stop live AFL watch when a durable denial cancels the run, including before the terminal
  checkpoint is written.
- Report invalid denial receipts and decision checkpoints as errors in AFL status and watch.
- Run the AFL lifecycle and subrun regression in the offline gate, with a separate required
  OpenTelemetry decoder qualification for Stage 7D.
