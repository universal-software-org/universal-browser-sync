-- Restores from a backup. Devices remember the epoch; when it changes, one
-- that had read a collection past `restored_until` holds writes the restore
-- lost, and uploads them again.
--
-- A dump should leave this table's data out (the compose backup job does):
-- the server then starts a new epoch when it finds the table empty. After
-- restoring anything else, run `ubs-server admin restored`.
CREATE TABLE sync_epoch (
    only_row boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    epoch    uuid NOT NULL
);

-- The collection's `last_modified` when the current epoch began.
ALTER TABLE collections ADD COLUMN restored_until bigint NOT NULL DEFAULT 0;
