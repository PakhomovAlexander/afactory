- Keep the Pi wake recording tests within their macOS deadline by modeling fsync boundaries in
  high-volume recording loops without physical disk flushes, while preserving real post-flush crash
  coverage and every durability, crash-consistency and no-resend assertion.
