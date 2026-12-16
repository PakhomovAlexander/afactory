- Export AFL run spans when the run reaches a terminal state, using its recorded admission time
  across pauses and separate `start`, `resume` and `decide` invocations.
- Decode bounded OTLP collector responses and report partial rejection without changing the
  lifecycle exit status. Escape control characters in human-readable AFL output paths.
