-- Everything the server stores about user data is ciphertext (records.payload,
-- accounts.wrapped_ak*, devices.meta, the pairing blobs) or opaque identifiers.
--
-- IDs are 16-byte UUID blobs. Times are unix milliseconds, always supplied by
-- the server, never by SQLite's clock.

CREATE TABLE accounts (
    id                  BLOB PRIMARY KEY,
    login               TEXT NOT NULL UNIQUE,
    auth_hash           TEXT NOT NULL,          -- Argon2id PHC string of the client's auth_key
    -- Argon2id hash of the auth key derived from the recovery key.
    recovery_auth_hash  TEXT NOT NULL,
    kdf_salt            BLOB NOT NULL,
    kdf_m_cost          INTEGER NOT NULL,
    kdf_t_cost          INTEGER NOT NULL,
    kdf_p_cost          INTEGER NOT NULL,
    wrapped_ak          BLOB NOT NULL,
    wrapped_ak_recovery BLOB NOT NULL,
    -- Highest timestamp handed out for this account; keeps `modified` monotonic.
    last_modified       INTEGER NOT NULL DEFAULT 0,
    -- Storage accounting: a running total kept in step by every write, so quota
    -- checks never scan records. Each record costs its payload plus a fixed
    -- overhead (RECORD_OVERHEAD_BYTES), so empty tombstones aren't free.
    used_bytes          INTEGER NOT NULL DEFAULT 0,
    quota_bytes         INTEGER,                -- NULL means the server's default quota
    -- Devices remember it; when it changes, one that had read a collection
    -- past `restored_until` holds writes a restore lost, and uploads them
    -- again. It belongs to the account, not the database, so an account
    -- moved to another server keeps it.
    sync_epoch          TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    -- Set while the account is copied to another cell: writes are refused,
    -- so nothing is written after the copy is taken.
    frozen              INTEGER NOT NULL DEFAULT 0,
    created_at          INTEGER NOT NULL
) STRICT;

CREATE TABLE devices (
    id          BLOB PRIMARY KEY,
    account_id  BLOB NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    meta        BLOB NOT NULL DEFAULT x'',      -- name and browser, sealed under the account key
    token_hash  BLOB NOT NULL UNIQUE,           -- SHA-256 of the 256-bit bearer token
    last_seen   INTEGER NOT NULL
) STRICT;
CREATE INDEX devices_account ON devices(account_id);

CREATE TABLE collections (
    account_id    BLOB NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name          TEXT NOT NULL,
    last_modified INTEGER NOT NULL,
    -- Newest tombstone the purge has deleted. A device that hasn't read up to
    -- here missed deletions and must re-read the whole collection.
    tombstones_purged_until INTEGER NOT NULL DEFAULT 0,
    -- The collection's `last_modified` when the account's sync epoch began.
    restored_until INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, name)
) STRICT, WITHOUT ROWID;

CREATE TABLE records (
    account_id  BLOB NOT NULL,
    collection  TEXT NOT NULL,
    id          TEXT NOT NULL,
    modified    INTEGER NOT NULL,
    schema      INTEGER NOT NULL,
    deleted     INTEGER NOT NULL,
    payload     BLOB NOT NULL,
    ttl_expires INTEGER,
    PRIMARY KEY (account_id, collection, id),
    FOREIGN KEY (account_id, collection) REFERENCES collections(account_id, name) ON DELETE CASCADE
) STRICT;
-- Serves the keyset-paged "changed since" query.
CREATE INDEX records_changes ON records(account_id, collection, modified, id);
CREATE INDEX records_ttl ON records(ttl_expires) WHERE ttl_expires IS NOT NULL;
-- Lets the hourly purge find tombstones without scanning every record.
CREATE INDEX records_tombstones ON records(modified) WHERE deleted;

-- Send-tab and future device-to-device commands. Payloads are encrypted and
-- bound to the target device by the client.
CREATE TABLE commands (
    id            BLOB PRIMARY KEY,
    account_id    BLOB NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    target_device BLOB NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    -- No foreign key: a command outlives the revocation of its sender.
    sender_device BLOB NOT NULL,
    payload       BLOB NOT NULL,
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
) STRICT;
CREATE INDEX commands_target ON commands(target_device, created_at, id);
CREATE INDEX commands_expiry ON commands(expires_at);
CREATE INDEX commands_account ON commands(account_id);

-- Short-lived device pairing: the signed-in device opens the channel and shows
-- the code, and the new device joins it. The account key never passes through
-- here in a form the server can read: `sealed` is encrypted to the new device
-- under a key the server cannot derive.
CREATE TABLE pairing_channels (
    id                  TEXT PRIMARY KEY,
    account_id          BLOB NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_by          BLOB NOT NULL,         -- the signed-in device that offered it
    join_hash           BLOB NOT NULL,         -- SHA-256 of the code's join token
    existing_public_key BLOB,                  -- sent once a joiner has committed to its key
    existing_meta       BLOB NOT NULL,         -- sealed under the code's secret
    -- Set when a new device joins.
    new_public_key_hash BLOB,                  -- SHA-256 of its public key, committed at joining
    new_public_key      BLOB,                  -- revealed after it has seen the offer's key
    new_meta            BLOB,
    token_hash          BLOB,                  -- SHA-256 of the token the new device made
    -- Set when the offering device approves.
    sealed              BLOB,
    device_id           BLOB,
    expires_at          INTEGER NOT NULL
) STRICT;
CREATE INDEX pairing_expiry ON pairing_channels(expires_at);
CREATE INDEX pairing_account ON pairing_channels(account_id);

-- Single-use invite codes for UBS_REGISTRATION=invite.
CREATE TABLE invites (
    code_hash  BLOB PRIMARY KEY,              -- HMAC of the code (see admin::invite_hash)
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_by    BLOB REFERENCES accounts(id) ON DELETE SET NULL,
    used_at    INTEGER
) STRICT;
CREATE INDEX invites_used_by ON invites(used_by) WHERE used_by IS NOT NULL;

-- Accounts that moved to another cell. A device that still names this cell
-- in its token is told where to go (421), then puts that cell in front of the
-- same secret. Kept 90 days; a device away longer signs in again.
CREATE TABLE moved_tokens (
    token_hash BLOB PRIMARY KEY,
    cell       TEXT NOT NULL,
    moved_at   INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX moved_tokens_age ON moved_tokens(moved_at);

-- Present unless the database was restored from a backup. The server's own
-- backups leave it empty, so a server started on a restored one gives every
-- account a new sync epoch. After restoring any other copy, run
-- `ubs-server admin restored`.
CREATE TABLE restore_marker (
    only_row INTEGER PRIMARY KEY CHECK (only_row = 1)
) STRICT;
