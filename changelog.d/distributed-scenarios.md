- Route pinned direct-Task Scenarios through an explicit cluster context. Recover the original
  child after controller loss, answer its Gate Decision through the cluster inbox, and fence
  further child effects when the parent is cancelled.
- Run the controller recovery and cancellation durability cases with a valid Scenario bundle
  and an evaluator pin that matches the cancellation fixture. Validate both terminal records
  and their child bindings against the shipped schemas.
