-- Files sent from one device to another. The bytes are sealed chunks the
-- server cannot read; the key travels in the send command, sealed to the target.

-- The largest file a device on this account may send; 0 turns files off.
-- NULL means the server's default.
ALTER TABLE accounts ADD COLUMN max_file_bytes INTEGER;

CREATE TABLE blobs (
    id            BLOB PRIMARY KEY,
    account_id    BLOB NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    -- No foreign keys on the devices: forgetting a device deletes its blobs
    -- itself, so the storage they were charged comes back to the account.
    sender_device BLOB NOT NULL,
    target_device BLOB NOT NULL,
    size          INTEGER NOT NULL,  -- plaintext bytes
    chunks        INTEGER NOT NULL,
    complete      INTEGER NOT NULL DEFAULT 0,  -- every chunk has arrived
    cost          INTEGER NOT NULL,  -- bytes charged to accounts.used_bytes
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
) STRICT;
CREATE INDEX blobs_account ON blobs(account_id);
CREATE INDEX blobs_expiry ON blobs(expires_at);
CREATE INDEX blobs_sender ON blobs(sender_device);
CREATE INDEX blobs_target ON blobs(target_device);

CREATE TABLE blob_chunks (
    blob_id BLOB NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
    n       INTEGER NOT NULL,
    data    BLOB NOT NULL,
    PRIMARY KEY (blob_id, n)
) STRICT;
