- AFL monitors admit explicitly declared read-only watches, persist retry backoff and observation
  timestamps across restarts, and skip missed polling slots. The signed CLI binds external
  settlement observations to repository-scoped host sources and reports unavailable sources.
- Apply the admitted slew bound to anchor-relative monitor deadlines after reboot and recover
  interrupted installed Connector watches from their original durable result or failure receipt.
  Store format 26 lets durably unsent watches dispatch once and leaves ambiguous attempts unresolved.
