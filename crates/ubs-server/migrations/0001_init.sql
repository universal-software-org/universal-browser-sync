-- Everything the server stores about user data is ciphertext (records.payload,
-- accounts.wrapped_ak*) or opaque identifiers.

CREATE TABLE accounts (
    id                  uuid PRIMARY KEY,
    login               text NOT NULL UNIQUE,
    auth_hash           text NOT NULL,          -- Argon2id PHC string of the client's auth_key
    kdf_salt            bytea NOT NULL,
    kdf_m_cost          integer NOT NULL,
    kdf_t_cost          integer NOT NULL,
    kdf_p_cost          integer NOT NULL,
    wrapped_ak          bytea NOT NULL,
    wrapped_ak_recovery bytea NOT NULL,
    -- Highest timestamp handed out for this account; keeps `modified` monotonic.
    last_modified       bigint NOT NULL DEFAULT 0,
    created_at          timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE devices (
    id          uuid PRIMARY KEY,
    account_id  uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name        text NOT NULL,
    browser     text NOT NULL,
    token_hash  bytea NOT NULL UNIQUE,          -- SHA-256 of the 256-bit bearer token
    last_seen   timestamptz NOT NULL DEFAULT now(),
    created_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX devices_account ON devices(account_id);

CREATE TABLE collections (
    account_id    uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    name          text NOT NULL,
    last_modified bigint NOT NULL,
    PRIMARY KEY (account_id, name)
);

CREATE TABLE records (
    account_id  uuid NOT NULL,
    collection  text NOT NULL,
    id          text NOT NULL,
    modified    bigint NOT NULL,
    schema      smallint NOT NULL,
    deleted     boolean NOT NULL,
    payload     bytea NOT NULL,
    ttl_expires timestamptz,
    PRIMARY KEY (account_id, collection, id),
    FOREIGN KEY (account_id, collection) REFERENCES collections(account_id, name) ON DELETE CASCADE
);
-- Serves the keyset-paged "changed since" query.
CREATE INDEX records_changes ON records(account_id, collection, modified, id);
CREATE INDEX records_ttl ON records(ttl_expires) WHERE ttl_expires IS NOT NULL;
