-- Storage accounting: a running total kept in step by every write, so quota
-- checks never scan records.
ALTER TABLE accounts
    ADD COLUMN used_bytes  bigint NOT NULL DEFAULT 0,
    -- NULL means the server's default quota.
    ADD COLUMN quota_bytes bigint;

UPDATE accounts a
SET used_bytes = COALESCE((SELECT sum(octet_length(payload)) FROM records r WHERE r.account_id = a.id), 0);

-- Single-use invite codes for UBS_REGISTRATION=invite.
CREATE TABLE invites (
    code_hash  bytea PRIMARY KEY,             -- SHA-256 of the code
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    used_by    uuid REFERENCES accounts(id) ON DELETE SET NULL,
    used_at    timestamptz
);
