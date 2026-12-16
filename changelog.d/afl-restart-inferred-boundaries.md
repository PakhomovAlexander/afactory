- AFL restart can infer a named binding before a later call or the outputs
  immediately after the last completed call. It reconstructs missing call
  checkpoints from durable results and verifies the committed prefix before
  admitting the target run.
