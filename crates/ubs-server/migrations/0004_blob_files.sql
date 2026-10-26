-- File chunks move out of the database into files beside it (`files/<blob id>/<n>`).
-- A chunk written through the database went through its one writer, a
-- megabyte at a time, and held up every other write behind it; deleting it
-- left the space inside the database file. Now the database only notes which
-- chunks have arrived.

-- Files waiting under the old layout can't be read any more: give their storage
-- back and drop them. The senders' devices see them as not delivered.
UPDATE accounts SET used_bytes = max(used_bytes - (
    SELECT coalesce(sum(cost), 0) FROM blobs WHERE blobs.account_id = accounts.id
), 0);
DELETE FROM blobs;

DROP TABLE blob_chunks;
CREATE TABLE blob_chunks (
    blob_id BLOB NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
    n       INTEGER NOT NULL,
    PRIMARY KEY (blob_id, n)
) STRICT, WITHOUT ROWID;

-- Blobs deleted, however (by their target, by expiry, or with their device or
-- account), whose files are still to be removed from the disk.
CREATE TABLE blob_trash (
    id BLOB PRIMARY KEY
) STRICT, WITHOUT ROWID;

CREATE TRIGGER blobs_to_trash AFTER DELETE ON blobs BEGIN
    INSERT OR IGNORE INTO blob_trash (id) VALUES (old.id);
END;
