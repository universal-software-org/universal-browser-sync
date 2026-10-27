-- Each account names its passphrase KDF, so a new one can be added beside
-- Argon2id without guessing which accounts use which.
ALTER TABLE accounts ADD COLUMN kdf_alg TEXT NOT NULL DEFAULT 'argon2id';
