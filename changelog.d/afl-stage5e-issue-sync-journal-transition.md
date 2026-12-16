- Refuse issue-sync exchanges if a database switches to WAL during admission. Keep the rollback
  journal mode stable through commit so a later status exchange can read the new revision.
