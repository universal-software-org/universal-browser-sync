-- Argon2id hash of the auth key derived from the recovery key. NULL for
-- accounts created before recovery login existed (they cannot recover).
ALTER TABLE accounts ADD COLUMN recovery_auth_hash text;

-- Short-lived device pairing ceremonies. The account key itself never passes
-- through here in a form the server can read: `sealed` is encrypted to the
-- new device under a key the server cannot derive.
CREATE TABLE pairing_channels (
    id                  text PRIMARY KEY,
    secret_hash         bytea NOT NULL,        -- SHA-256 of the new device's polling secret
    new_public_key      bytea NOT NULL,
    new_device_name     text NOT NULL,
    new_device_browser  text NOT NULL,
    account_id          uuid REFERENCES accounts(id) ON DELETE CASCADE,
    joined_by           uuid,                  -- the existing device approving the pairing
    existing_public_key bytea,
    sealed              bytea,
    device_id           uuid,
    -- The new device's token, held only until the new device collects it.
    device_token        text,
    expires_at          timestamptz NOT NULL
);
CREATE INDEX pairing_expiry ON pairing_channels(expires_at);
