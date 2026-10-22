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
