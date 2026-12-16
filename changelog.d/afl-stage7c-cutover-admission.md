- AFL restart validates both pinned programs and the target run admission
  before fencing the source. Publication checkpoints require replay of the
  original call and endorsement, including calls in decision hooks.
- Restart can settle an interrupted Git publication through a lookup of the
  original dispatch. An unknown outcome leaves the migration fenced and pending.
