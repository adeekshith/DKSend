-- One share link for a batch of files. A collection's code is drawn from the
-- same namespace as upload codes, and its delete token deletes every member.
CREATE TABLE IF NOT EXISTS collections (
    code TEXT PRIMARY KEY,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    delete_token TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS collections_expires_at_idx ON collections (expires_at);

-- NULL for a file shared on its own
ALTER TABLE uploads ADD COLUMN collection TEXT;

CREATE INDEX IF NOT EXISTS uploads_collection_idx ON uploads (collection);

-- So a collection's zip can state each entry's checksum before sending it.
-- NULL for uploads from before this migration, none of which is in a collection.
ALTER TABLE uploads ADD COLUMN crc32 INTEGER;
