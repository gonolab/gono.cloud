-- Activation codes (`docs/account-api.md`, "Activation codes"; `crates/server/core/src/codes.rs`).
-- `../mysql/0006_codes.sql` is its MySQL twin.
--
-- Codes come in batches: each code of a batch grants the batch's plan of its product once, to
-- the account that redeems it, as a grant with `source = 'code'` and the batch's name as
-- `source_ref`. Codes never expire, and an unredeemed code is bound to no account, so it may be
-- given away. An admin can disable a batch: its unredeemed codes are then refused.

-- `name` is a slug ([a-z0-9][a-z0-9._-]{0,63}). `size` is the number of codes made with it.
-- `created_by` is the actor that made it (`cli` or `admin`).
CREATE TABLE code_batches (
    id          INTEGER PRIMARY KEY,
    name        TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(name) BETWEEN 1 AND 64),
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan        TEXT    NOT NULL COLLATE BINARY CHECK (plan IN ('month', 'quarter', 'year')),
    size        INTEGER NOT NULL CHECK (size BETWEEN 1 AND 10000),
    created_by  TEXT    NOT NULL COLLATE BINARY CHECK (length(created_by) BETWEEN 1 AND 32),
    created_at  INTEGER NOT NULL,
    disabled_at INTEGER
) STRICT;

-- One row per code: the SHA-256 digest of its canonical form (20 characters of Crockford's
-- base32, upper case, without hyphens), so that the database never holds a usable code. A
-- redeemed code keeps `redeemed_at` for good; `redeemed_by` goes when the account is deleted,
-- and the code stays used.
CREATE TABLE codes (
    digest      BLOB    PRIMARY KEY CHECK (length(digest) = 32),
    batch_id    INTEGER NOT NULL REFERENCES code_batches (id),
    redeemed_by INTEGER REFERENCES users (id) ON DELETE SET NULL,
    redeemed_at INTEGER,
    CHECK (redeemed_by IS NULL OR redeemed_at IS NOT NULL)
) STRICT;

CREATE INDEX codes_batch_id ON codes (batch_id, redeemed_at);
CREATE INDEX codes_redeemed_by ON codes (redeemed_by);

INSERT INTO id_sequences (name, last_id) VALUES ('code_batches', 0);
