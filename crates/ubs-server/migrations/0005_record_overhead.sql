-- Every record now costs its payload plus a fixed overhead against the quota
-- (see RECORD_OVERHEAD_BYTES), so empty tombstones can't be stored for free.
UPDATE accounts a
SET used_bytes = coalesce((SELECT sum(octet_length(r.payload) + 128) FROM records r WHERE r.account_id = a.id), 0);
