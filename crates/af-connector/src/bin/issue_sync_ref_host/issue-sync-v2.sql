CREATE TABLE effects (
    key_digest TEXT PRIMARY KEY NOT NULL,
    arguments_digest TEXT NOT NULL,
    external_id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision > 0),
    issue_key TEXT NOT NULL,
    state TEXT NOT NULL,
    UNIQUE (external_id, revision)
) STRICT;
PRAGMA user_version = 2;
