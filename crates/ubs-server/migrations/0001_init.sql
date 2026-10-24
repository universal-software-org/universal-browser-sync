-- Everything the server stores about user data is ciphertext (records.payload,
-- accounts.wrapped_ak*, devices.meta, the pairing blobs) or opaque identifiers.

CREATE TABLE accounts (
    id                  uuid PRIMARY KEY,
    login               text NOT NULL UNIQUE,
    auth_hash           text NOT NULL,          -- Argon2id PHC string of the client's auth_key
    -- Argon2id hash of the auth key derived from the recovery key.
    recovery_auth_hash  text NOT NULL,
    kdf_salt            bytea NOT NULL,
    kdf_m_cost          integer NOT NULL,
    kdf_t_cost          integer NOT NULL,
    kdf_p_cost          integer NOT NULL,
    wrapped_ak          bytea NOT NULL,
    wrapped_ak_recovery bytea NOT NULL,
    -- Highest timestamp handed out for this account; keeps `modified` monotonic.
    last_modified       bigint NOT NULL DEFAULT 0,
    -- Storage accounting: a running total kept in step by every write, so quota
    -- checks never scan records. Each record costs its payload plus a fixed
    -- overhead (RECORD_OVERHEAD_BYTES), so empty tombstones aren't free.
    used_bytes          bigint NOT NULL DEFAULT 0,
    quota_bytes         bigint,                 -- NULL means the server's default quota
    created_at          timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE devices (
    id          uuid PRIMARY KEY,
    account_id  uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    meta        bytea NOT NULL DEFAULT ''::bytea, -- name and browser, sealed under the account key
    token_hash  bytea NOT NULL UNIQUE,          -- SHA-256 of the 256-bit bearer token
    last_seen   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX devices_account ON devices(account_id);

CREATE TABLE collections (
    account_id    uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name          text NOT NULL,
    last_modified bigint NOT NULL,
    -- Newest tombstone the purge has deleted. A device that hasn't read up to
    -- here missed deletions and must re-read the whole collection.
    tombstones_purged_until bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, name)
);

CREATE TABLE records (
    account_id  uuid NOT NULL,
    collection  text NOT NULL,
    id          text NOT NULL,
    modified    bigint NOT NULL,
    schema      smallint NOT NULL,
    deleted     boolean NOT NULL,
    payload     bytea NOT NULL,
    ttl_expires timestamptz,
    PRIMARY KEY (account_id, collection, id),
    FOREIGN KEY (account_id, collection) REFERENCES collections(account_id, name) ON DELETE CASCADE
);
-- Serves the keyset-paged "changed since" query.
CREATE INDEX records_changes ON records(account_id, collection, modified, id);
CREATE INDEX records_ttl ON records(ttl_expires) WHERE ttl_expires IS NOT NULL;
-- Lets the hourly purge find tombstones without scanning every record.
CREATE INDEX records_tombstones_idx ON records (modified) WHERE deleted;

-- Send-tab and future device-to-device commands. Payloads are encrypted and
-- bound to the target device by the client.
CREATE TABLE commands (
    id            uuid PRIMARY KEY,
    account_id    uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    target_device uuid NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
    -- No foreign key: a command outlives the revocation of its sender.
    sender_device uuid NOT NULL,
    payload       bytea NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL
);
CREATE INDEX commands_target ON commands(target_device, created_at, id);
CREATE INDEX commands_expiry ON commands(expires_at);
-- For the account-scoped scans that run while the account row is locked.
CREATE INDEX commands_account_idx ON commands (account_id);

-- Short-lived device pairing: the signed-in device opens the channel and shows
-- the code, and the new device joins it. The account key never passes through
-- here in a form the server can read: `sealed` is encrypted to the new device
-- under a key the server cannot derive.
CREATE TABLE pairing_channels (
    id                  text PRIMARY KEY,
    account_id          uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_by          uuid NOT NULL,         -- the signed-in device that offered it
    join_hash           bytea NOT NULL,        -- SHA-256 of the code's join token
    existing_public_key bytea NOT NULL,
    existing_meta       bytea NOT NULL,        -- sealed under the code's secret
    -- Set when a new device joins.
    new_public_key      bytea,
    new_meta            bytea,
    token_hash          bytea,                 -- SHA-256 of the token the new device made
    -- Set when the offering device approves.
    sealed              bytea,
    device_id           uuid,
    expires_at          timestamptz NOT NULL
);
CREATE INDEX pairing_expiry ON pairing_channels(expires_at);
CREATE INDEX pairing_channels_account_idx ON pairing_channels(account_id);

-- Single-use invite codes for UBS_REGISTRATION=invite.
CREATE TABLE invites (
    code_hash  bytea PRIMARY KEY,             -- SHA-256 of the code
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    used_by    uuid REFERENCES accounts(id) ON DELETE SET NULL,
    used_at    timestamptz
);
CREATE INDEX invites_used_by_idx ON invites (used_by) WHERE used_by IS NOT NULL;
