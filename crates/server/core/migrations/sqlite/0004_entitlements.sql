-- Entitlements and licences (`docs/account-api.md`; `crates/server/core/src/entitlements.rs`).
-- `../mysql/0004_entitlements.sql` is its MySQL twin.
--
-- An account is entitled to a product until `paid_until`. Grants add calendar months to it
-- (an admin's grant, later redeemed codes and paid orders); every grant is kept. A device of
-- the account then asks for a licence: a token signed with the server's licence key, valid
-- for at most `licence.lifetime_days`. A device whose latest token has not expired holds a
-- seat, and an entitlement has `seats` of them.

-- One row per account and product that was ever granted anything. `account_ref` names the
-- account in licence tokens, which paired devices see: random, never derived from the account
-- (`a_` and 16 characters of [0-9A-Za-z]). `plan` is the plan of the latest grant.
CREATE TABLE entitlements (
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- `[a-z0-9-]{1,32}`, a product the server knows (`products.rs`).
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    account_ref TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(account_ref) = 18),
    plan        TEXT    NOT NULL COLLATE BINARY CHECK (plan IN ('month', 'quarter', 'year')),
    paid_until  INTEGER NOT NULL,
    seats       INTEGER NOT NULL DEFAULT 5 CHECK (seats BETWEEN 1 AND 50),
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (user_id, product)
) STRICT;

-- Every grant, append-only: a grant starts at the later of its time and `paid_until`, and
-- adds 1, 3 or 12 calendar months (UTC, clamped at the end of a month). `source` says where it
-- came from (`admin`: an admin or the CLI; later `code` and `order`), `source_ref` what (a
-- code batch, an order), `actor` who (the audit log's actor). Ids come from `id_sequences`.
CREATE TABLE entitlement_grants (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL,
    product    TEXT    NOT NULL COLLATE BINARY,
    plan       TEXT    NOT NULL COLLATE BINARY CHECK (plan IN ('month', 'quarter', 'year')),
    starts_at  INTEGER NOT NULL,
    ends_at    INTEGER NOT NULL,
    source     TEXT    NOT NULL COLLATE BINARY CHECK (source IN ('admin', 'code', 'order')),
    source_ref TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(source_ref) <= 255),
    actor      TEXT    NOT NULL COLLATE BINARY CHECK (length(actor) BETWEEN 1 AND 32),
    granted_at INTEGER NOT NULL,
    CHECK (ends_at > starts_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;

CREATE INDEX entitlement_grants_user_product ON entitlement_grants (user_id, product, id);

-- The latest licence token of each device, while the device is registered: signing out and
-- revocation delete the row, which frees the seat at once (the token itself stays valid until
-- it expires, as tokens are checked offline). A device holds a seat while `expires_at` has not
-- passed; `seated_at` is when it took the seat, kept across renewals. The audit log keeps the
-- history (`licence.issued` when a device takes a seat).
CREATE TABLE licences (
    device_id  INTEGER PRIMARY KEY REFERENCES devices (id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL,
    product    TEXT    NOT NULL COLLATE BINARY,
    -- The token's `id` and `kid`, and the token itself, which the device can fetch again.
    token_id   TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(token_id) = 18),
    kid        TEXT    NOT NULL COLLATE BINARY CHECK (length(kid) BETWEEN 1 AND 64),
    token      TEXT    NOT NULL COLLATE BINARY CHECK (length(token) BETWEEN 1 AND 4096),
    seated_at  INTEGER NOT NULL,
    issued_at  INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    CHECK (expires_at > issued_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;

CREATE INDEX licences_user_product ON licences (user_id, product, expires_at);

INSERT INTO id_sequences (name, last_id) VALUES ('entitlement_grants', 0);
