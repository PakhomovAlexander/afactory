- AFL live migration always verifies the committed prefix before cutover.
  Restart reuses settled Git publication receipts and restores a missing
  workflow checkpoint without sending the publication again.
