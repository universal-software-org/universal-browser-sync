-- Indexes for the account-scoped scans that run while the account row is
-- locked (pending-command totals, revocation sweeps) and for foreign-key
-- cascades when an account is deleted.
CREATE INDEX commands_account_idx ON commands (account_id);
CREATE INDEX pairing_channels_account_idx ON pairing_channels (account_id) WHERE account_id IS NOT NULL;
CREATE INDEX invites_used_by_idx ON invites (used_by) WHERE used_by IS NOT NULL;
-- Lets the hourly purge find tombstones without scanning every record.
CREATE INDEX records_tombstones_idx ON records (modified) WHERE deleted;
