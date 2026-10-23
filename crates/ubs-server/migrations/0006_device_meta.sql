-- Device names and browsers move to the clients: each device stores them sealed
-- under the account key, so the database holds an opaque blob. Existing
-- plaintext names are discarded; devices show as unnamed until they upload theirs.
-- Creation times are dropped as well: nothing used them.
ALTER TABLE devices
    ADD COLUMN meta bytea NOT NULL DEFAULT ''::bytea,
    DROP COLUMN name,
    DROP COLUMN browser,
    DROP COLUMN created_at;

-- Pairing: the new device's name travels sealed under the pairing code's secret,
-- and its token is made on the device, so only the hash is ever stored.
DELETE FROM pairing_channels;
ALTER TABLE pairing_channels
    ADD COLUMN new_device_meta bytea,
    ADD COLUMN token_hash bytea NOT NULL,
    DROP COLUMN new_device_name,
    DROP COLUMN new_device_browser,
    DROP COLUMN device_token;
