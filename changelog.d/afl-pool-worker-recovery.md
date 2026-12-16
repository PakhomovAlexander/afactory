- Bind placed connector and provider calls to their durable invocation identity and require
  matching completion evidence from the pinned authority during recovery.
- Recover a Linux worker volume after the kernel confirms that the previous connector's PID
  namespace has terminated.
- Fence local placed connectors and providers on the worker volume across client exit.
  Verify namespace termination after a possible launch, including timeouts before hello.
- Restart a crashed AFL worker on its original Unix socket while preserving invocation recovery
  and excluding competing starters on the same endpoint.
- On Linux, publish the worker endpoint after recording ownership so a crash during listener
  startup also permits safe restart while preserving unrelated socket paths.
