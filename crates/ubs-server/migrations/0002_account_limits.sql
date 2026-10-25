-- Per-account limits beside `quota_bytes`. NULL means the server's default.

-- Collections the account may not grow, as a JSON array of names. Writes that
-- shrink them are still allowed, so what is stored can be cleared or expire.
ALTER TABLE accounts ADD COLUMN denied_collections TEXT;
-- The longest a record may be kept, in days: longer TTLs are cut to it.
ALTER TABLE accounts ADD COLUMN retention_days INTEGER;
