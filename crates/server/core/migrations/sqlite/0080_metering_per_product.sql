-- Several products may meter usage (design D45, `crates/server/core/src/metering.rs`,
-- `credits.rs`, `bills.rs`): the books of metered usage name the product whose usage they are.
-- `../mysql/0080_metering_per_product.sql` is its MySQL twin.
--
-- Each product with meters meters the usage of the services it grants and is paid for on its
-- own: an account has a billing account (currency, balance, postpaid terms, free tier) per
-- product, a ledger and monthly bills per product. Rows written before this migration name no
-- product (''): the server gives them to its first product with meters, by slug, when it
-- starts (`metering::keep_services`); before, one product at most had meters.

-- What each account used of each product, meter and hour, as each instance counted it.
CREATE TABLE usage_counters_next (
    user_id  INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product  TEXT    NOT NULL COLLATE BINARY CHECK (length(product) <= 32),
    meter    TEXT    NOT NULL COLLATE BINARY
                     CHECK (meter IN ('relay_bytes', 'download_bytes', 'storage_gb_days',
                                      'requests')),
    hour     INTEGER NOT NULL,
    instance TEXT    NOT NULL COLLATE BINARY CHECK (length(instance) BETWEEN 1 AND 64),
    amount   INTEGER NOT NULL DEFAULT 0 CHECK (amount >= 0),
    charged  INTEGER NOT NULL DEFAULT 0 CHECK (charged >= 0 AND charged <= amount),
    open     INTEGER NOT NULL DEFAULT 1 CHECK (open IN (0, 1)),
    PRIMARY KEY (user_id, product, meter, hour, instance)
) STRICT;
INSERT INTO usage_counters_next (user_id, product, meter, hour, instance, amount, charged, open)
    SELECT user_id, '', meter, hour, instance, amount, charged, open FROM usage_counters;
DROP TABLE usage_counters;
ALTER TABLE usage_counters_next RENAME TO usage_counters;
CREATE INDEX usage_counters_open ON usage_counters (open, hour);
CREATE INDEX usage_counters_hour ON usage_counters (hour);

-- The billing account of an account and a product with meters: one currency for good (D32),
-- its balance, its postpaid terms (D24) and its free tier, as 0045 describes.
CREATE TABLE billing_accounts_next (
    user_id         INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product         TEXT    NOT NULL COLLATE BINARY CHECK (length(product) <= 32),
    currency        TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    balance         INTEGER NOT NULL DEFAULT 0,
    postpaid        INTEGER NOT NULL DEFAULT 0 CHECK (postpaid IN (0, 1)),
    cap             INTEGER CHECK (cap IS NULL OR cap > 0),
    limited_since   INTEGER,
    limited_reason  TEXT    COLLATE BINARY
                            CHECK (limited_reason IS NULL
                                   OR limited_reason IN ('credits', 'overdue', 'cap')),
    limited_noticed INTEGER,
    low_since       INTEGER,
    low_noticed     INTEGER,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    PRIMARY KEY (user_id, product),
    CHECK ((limited_since IS NULL) = (limited_reason IS NULL))
) STRICT;
INSERT INTO billing_accounts_next (user_id, product, currency, balance, postpaid, cap,
                                   limited_since, limited_reason, limited_noticed, low_since,
                                   low_noticed, created_at, updated_at)
    SELECT user_id, '', currency, balance, postpaid, cap, limited_since, limited_reason,
           limited_noticed, low_since, low_noticed, created_at, updated_at
    FROM billing_accounts;
DROP TABLE billing_accounts;
ALTER TABLE billing_accounts_next RENAME TO billing_accounts;
CREATE INDEX billing_accounts_limited ON billing_accounts (limited_since);

-- The ledger of credits names the product whose credits each entry changes.
ALTER TABLE credit_entries ADD COLUMN product TEXT NOT NULL DEFAULT '' COLLATE BINARY
    CHECK (length(product) <= 32);
DROP INDEX credit_entries_user;
CREATE INDEX credit_entries_user ON credit_entries (user_id, product, id);

-- Monthly bills: one per account, product and month.
CREATE TABLE bills_next (
    id           INTEGER NOT NULL PRIMARY KEY,
    number       TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(number) BETWEEN 1 AND 32),
    user_id      INTEGER NOT NULL,
    product      TEXT    NOT NULL COLLATE BINARY CHECK (length(product) <= 32),
    currency     TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    period_start INTEGER NOT NULL,
    period_end   INTEGER NOT NULL,
    amount       INTEGER NOT NULL DEFAULT 0 CHECK (amount >= 0),
    forgiven     INTEGER NOT NULL DEFAULT 0 CHECK (forgiven >= 0),
    state        TEXT    NOT NULL DEFAULT 'open' COLLATE BINARY
                         CHECK (state IN ('open', 'issued', 'overdue', 'paid', 'void')),
    issued_at    INTEGER,
    due_at       INTEGER,
    overdue_at   INTEGER,
    paid_at      INTEGER,
    order_id     INTEGER,
    noticed      TEXT    COLLATE BINARY
                         CHECK (noticed IS NULL OR noticed IN ('issued', 'due', 'overdue')),
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    UNIQUE (user_id, product, period_start)
) STRICT;
INSERT INTO bills_next (id, number, user_id, product, currency, period_start, period_end, amount,
                        forgiven, state, issued_at, due_at, overdue_at, paid_at, order_id,
                        noticed, created_at, updated_at)
    SELECT id, number, user_id, '', currency, period_start, period_end, amount, forgiven, state,
           issued_at, due_at, overdue_at, paid_at, order_id, noticed, created_at, updated_at
    FROM bills;
DROP TABLE bills;
ALTER TABLE bills_next RENAME TO bills;
CREATE INDEX bills_state ON bills (state, period_end);

-- What each charging run charged per account, product and meter.
ALTER TABLE usage_charges ADD COLUMN product TEXT NOT NULL DEFAULT '' COLLATE BINARY
    CHECK (length(product) <= 32);
DROP INDEX usage_charges_user;
CREATE INDEX usage_charges_user ON usage_charges (user_id, product, meter, hour_from);

-- The services each product with meters grants a funded account (its own `services`, with
-- direct connections when they include the relay), rewritten from the configuration when the
-- server starts. No two products with meters grant the same metered service.
DROP TABLE metered_services;
CREATE TABLE metered_services (
    product TEXT NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    service TEXT NOT NULL COLLATE BINARY
                 CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay')),
    PRIMARY KEY (product, service)
) STRICT;
CREATE INDEX metered_services_service ON metered_services (service);
