-- Pairing is reversed: the signed-in device opens the channel and shows the code,
-- and the new device joins it. Channels live for minutes, so in-flight ones are
-- simply dropped.
DROP TABLE pairing_channels;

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
