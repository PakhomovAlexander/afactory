- AFL monitors admit explicitly declared read-only watches, persist retry backoff and observation
  timestamps across restarts, and skip missed polling slots. The signed CLI binds external
  settlement observations to repository-scoped host sources and reports unavailable sources.
- Apply the admitted slew bound to anchor-relative monitor deadlines after reboot and recover
  interrupted pure local Connector watches under their original poll and budget reservation.
