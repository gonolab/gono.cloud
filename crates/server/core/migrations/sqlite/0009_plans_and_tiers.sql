-- no-transaction
--
-- Plans and tiers from the configuration (`[products.<slug>]`, `crates/server/core/src/products.rs`).
-- `../mysql/0009_plans_and_tiers.sql` is its MySQL twin.
--
-- Plans are no longer three fixed ones but IDs of the product's configuration,
-- `[a-z0-9-]{1,32}`: the CHECKs that admitted only 'month', 'quarter' and 'year' go, from
-- `entitlements`, `entitlement_grants`, `code_batches` and `price_locks`, and `orders.plan` takes
-- 32 characters. Entitlements and grants record the plan's tier (`default` for a product
-- without tiers, which every product was until now). A grant's `source` admits any short word,
-- for the sources that plugins and trials bring. An offer price is kept per currency:
-- `price_locks` is keyed by the currency too.
--
-- SQLite cannot change a CHECK constraint, so the tables are rebuilt as migration 7 rebuilt
-- `users`: outside sqlx's transaction, with foreign keys off (dropping `entitlements` and
-- `code_batches` with foreign keys enforced would delete or refuse the rows that refer to
-- them), in a transaction of its own. `licences` and `codes` refer to their parents by name
-- and so to the new tables once they are renamed. The script can run again after a crash
-- between its commit and sqlx's record of it.
PRAGMA foreign_keys = OFF;

BEGIN IMMEDIATE;

-- `entitlements` of migrations 4 and 8, with `tier` and without the plan CHECK.
DROP TABLE IF EXISTS entitlements_new;
CREATE TABLE entitlements_new (
    user_id        INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product        TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    account_ref    TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(account_ref) = 18),
    -- The plan and the tier of the latest grant, by their IDs in the configuration.
    plan           TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    tier           TEXT    NOT NULL DEFAULT 'default' COLLATE BINARY
                           CHECK (length(tier) BETWEEN 1 AND 32),
    paid_until     INTEGER NOT NULL,
    seats          INTEGER NOT NULL DEFAULT 5 CHECK (seats BETWEEN 1 AND 50),
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    reminded_until INTEGER,
    PRIMARY KEY (user_id, product)
) STRICT;
INSERT INTO entitlements_new (user_id, product, account_ref, plan, tier, paid_until, seats,
                              created_at, updated_at, reminded_until)
    SELECT user_id, product, account_ref, plan, 'default', paid_until, seats, created_at,
           updated_at, reminded_until
    FROM entitlements;
DROP TABLE entitlements;
ALTER TABLE entitlements_new RENAME TO entitlements;

-- `entitlement_grants` of migration 4, with `tier`, without the plan CHECK, and with any short
-- `source` ('admin', 'code', 'order', and the sources to come).
DROP TABLE IF EXISTS entitlement_grants_new;
CREATE TABLE entitlement_grants_new (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL,
    product    TEXT    NOT NULL COLLATE BINARY,
    plan       TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    tier       TEXT    NOT NULL DEFAULT 'default' COLLATE BINARY
                       CHECK (length(tier) BETWEEN 1 AND 32),
    starts_at  INTEGER NOT NULL,
    ends_at    INTEGER NOT NULL,
    source     TEXT    NOT NULL COLLATE BINARY CHECK (length(source) BETWEEN 1 AND 16),
    source_ref TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(source_ref) <= 255),
    actor      TEXT    NOT NULL COLLATE BINARY CHECK (length(actor) BETWEEN 1 AND 32),
    granted_at INTEGER NOT NULL,
    CHECK (ends_at > starts_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;
INSERT INTO entitlement_grants_new (id, user_id, product, plan, tier, starts_at, ends_at, source,
                                    source_ref, actor, granted_at)
    SELECT id, user_id, product, plan, 'default', starts_at, ends_at, source, source_ref, actor,
           granted_at
    FROM entitlement_grants;
DROP TABLE entitlement_grants;
ALTER TABLE entitlement_grants_new RENAME TO entitlement_grants;
CREATE INDEX entitlement_grants_user_product ON entitlement_grants (user_id, product, id);

-- `code_batches` of migration 6, without the plan CHECK.
DROP TABLE IF EXISTS code_batches_new;
CREATE TABLE code_batches_new (
    id          INTEGER PRIMARY KEY,
    name        TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(name) BETWEEN 1 AND 64),
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan        TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    size        INTEGER NOT NULL CHECK (size BETWEEN 1 AND 10000),
    created_by  TEXT    NOT NULL COLLATE BINARY CHECK (length(created_by) BETWEEN 1 AND 32),
    created_at  INTEGER NOT NULL,
    disabled_at INTEGER
) STRICT;
INSERT INTO code_batches_new (id, name, product, plan, size, created_by, created_at, disabled_at)
    SELECT id, name, product, plan, size, created_by, created_at, disabled_at FROM code_batches;
DROP TABLE code_batches;
ALTER TABLE code_batches_new RENAME TO code_batches;

-- `price_locks` of migration 8, without the plan CHECK and with a lock per currency.
DROP TABLE IF EXISTS price_locks_new;
CREATE TABLE price_locks_new (
    user_id   INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product   TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan      TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    amount    INTEGER NOT NULL CHECK (amount > 0),
    currency  TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    order_id  INTEGER NOT NULL,
    locked_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, product, plan, currency)
) STRICT;
INSERT INTO price_locks_new (user_id, product, plan, amount, currency, order_id, locked_at)
    SELECT user_id, product, plan, amount, currency, order_id, locked_at FROM price_locks;
DROP TABLE price_locks;
ALTER TABLE price_locks_new RENAME TO price_locks;

-- `orders` of migrations 5 and 8, with plans of 32 characters.
DROP TABLE IF EXISTS orders_new;
CREATE TABLE orders_new (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL,
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan        TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    channel     TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    channel_ref TEXT    COLLATE BINARY
                        CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    amount      INTEGER NOT NULL CHECK (amount >= 0),
    currency    TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    status      TEXT    NOT NULL COLLATE BINARY
                        CHECK (status IN ('pending', 'paid', 'refunded', 'closed')),
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    offer       INTEGER NOT NULL DEFAULT 0 CHECK (offer IN (0, 1)),
    UNIQUE (channel, channel_ref)
) STRICT;
INSERT INTO orders_new (id, user_id, product, plan, channel, channel_ref, amount, currency,
                        status, created_at, updated_at, offer)
    SELECT id, user_id, product, plan, channel, channel_ref, amount, currency, status,
           created_at, updated_at, offer
    FROM orders;
DROP TABLE orders;
ALTER TABLE orders_new RENAME TO orders;
CREATE INDEX orders_user_id ON orders (user_id, id);
CREATE INDEX orders_updated_at ON orders (updated_at);

COMMIT;

PRAGMA foreign_keys = ON;
