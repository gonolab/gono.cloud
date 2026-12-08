-- Metered usage, prepaid credits and postpaid bills (`crates/server/core/src/metering.rs`,
-- `credits.rs`, `bills.rs`). `../mysql/0045_metering.sql` is its MySQL twin.

-- What each account used, per meter and hour, as each instance counted it: the relay and the
-- HTTP layers count in memory and every instance adds its counts here every minute under its
-- own name (`instance`), so that instances never write the same row; the hourly samples of
-- storage are written under `sample`. `hour` is the UNIX second its hour starts at; `amount`
-- is in the meter's unit (bytes; byte-hours for `storage_gb_days`; requests). The charging job
-- sums what is not charged yet (`amount` beyond `charged`, `open` = 1) and moves `charged` up
-- to what it charged, so counts that arrive late are charged in a later run.
CREATE TABLE usage_counters (
    user_id  INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    meter    TEXT    NOT NULL COLLATE BINARY
                     CHECK (meter IN ('relay_bytes', 'download_bytes', 'storage_gb_days',
                                      'requests')),
    hour     INTEGER NOT NULL,
    instance TEXT    NOT NULL COLLATE BINARY CHECK (length(instance) BETWEEN 1 AND 64),
    amount   INTEGER NOT NULL DEFAULT 0 CHECK (amount >= 0),
    charged  INTEGER NOT NULL DEFAULT 0 CHECK (charged >= 0 AND charged <= amount),
    open     INTEGER NOT NULL DEFAULT 1 CHECK (open IN (0, 1)),
    PRIMARY KEY (user_id, meter, hour, instance)
) STRICT;
CREATE INDEX usage_counters_open ON usage_counters (open, hour);
CREATE INDEX usage_counters_hour ON usage_counters (hour);

-- The billing state of an account that pays for metered usage: its one currency (D32: fixed by
-- its first top-up or by an admin, who alone changes it), its credit balance in minor units
-- (the sum of its `credit_entries`; below 0 when the last hour's usage was more than was left),
-- and whether an admin lets it pay afterwards (`postpaid`, D24) up to `cap` a month.
-- `limited_since` and `limited_reason` say since when and why its metered services are at their
-- free tier: credits spent ('credits'), a bill overdue ('overdue') or the month's cap reached
-- ('cap'); `limited_noticed` is the `limited_since` it was told of. `low_since` is when its
-- balance fell below a fifth of its last top-up, `low_noticed` the one it was told of.
CREATE TABLE billing_accounts (
    user_id         INTEGER NOT NULL PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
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
    CHECK ((limited_since IS NULL) = (limited_reason IS NULL))
) STRICT;
CREATE INDEX billing_accounts_limited ON billing_accounts (limited_since);

-- The ledger of credits, append-only: top-ups (`order_id` the paid order), usage charged
-- (`hour_from` to `hour_to`, the hours it covers), admins' adjustments (with `note`), refunds
-- of top-ups and the balance forfeited when the account is deleted. `amount` is signed, in
-- minor units of `currency`; `balance` is the account's balance after it. `user_id` has no
-- foreign key: entries outlive the account anonymized (a random negative number, D25) and are
-- deleted `[billing] retention_years` after `at`. Ids come from `id_sequences`.
CREATE TABLE credit_entries (
    id        INTEGER NOT NULL PRIMARY KEY,
    user_id   INTEGER NOT NULL,
    kind      TEXT    NOT NULL COLLATE BINARY
                      CHECK (kind IN ('top_up', 'usage', 'adjustment', 'refund', 'forfeit')),
    amount    INTEGER NOT NULL,
    currency  TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    balance   INTEGER NOT NULL,
    order_id  INTEGER,
    hour_from INTEGER,
    hour_to   INTEGER,
    note      TEXT    CHECK (note IS NULL OR length(note) <= 200),
    at        INTEGER NOT NULL
) STRICT;
CREATE INDEX credit_entries_user ON credit_entries (user_id, id);
CREATE INDEX credit_entries_at ON credit_entries (at);
INSERT INTO id_sequences (name, last_id) VALUES ('credit_entries', 0);

-- Monthly bills of postpaid accounts: `open` while the month (`period_start` to `period_end`,
-- in the metered product's time zone) gathers its usage, then `issued` (due at `due_at`),
-- `overdue` once that passed unpaid, `paid` (`paid_at`, through order `order_id`), or `void`
-- when it came to nothing. `amount` is in minor units of `currency`; `forgiven` is the usage
-- beyond the account's monthly cap, which is not billed. `number` is what the buyer and the
-- payment channel see (`B` + id + 8 letters). `noticed` is the last notice sent: 'issued',
-- 'due' (a reminder before `due_at`) or 'overdue'. Kept like orders: anonymized with the
-- account, deleted `[billing] retention_years` after `updated_at`. Ids from `id_sequences`.
CREATE TABLE bills (
    id           INTEGER NOT NULL PRIMARY KEY,
    number       TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(number) BETWEEN 1 AND 32),
    user_id      INTEGER NOT NULL,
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
    UNIQUE (user_id, period_start)
) STRICT;
CREATE INDEX bills_state ON bills (state, period_end);
INSERT INTO id_sequences (name, last_id) VALUES ('bills', 0);

-- What each charging run charged per account and meter: the usage (`used`) of the hours
-- `hour_from` to `hour_to`, how much of it the month's included amount took, the amount in minor units, and
-- the fraction of a minor unit left over (`carry`, in billionths), which the next run of the
-- meter adds. A run's charges go to a credit entry (`entry_id`) or to a bill (`bill_id`), or
-- to neither when nothing was charged. Kept and anonymized like the entries and bills.
CREATE TABLE usage_charges (
    id        INTEGER NOT NULL PRIMARY KEY,
    user_id   INTEGER NOT NULL,
    meter     TEXT    NOT NULL COLLATE BINARY
                      CHECK (meter IN ('relay_bytes', 'download_bytes', 'storage_gb_days',
                                       'requests')),
    hour_from INTEGER NOT NULL,
    hour_to   INTEGER NOT NULL,
    used      INTEGER NOT NULL CHECK (used >= 0),
    included  INTEGER NOT NULL DEFAULT 0 CHECK (included >= 0),
    amount    INTEGER NOT NULL CHECK (amount >= 0),
    currency  TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    carry     INTEGER NOT NULL DEFAULT 0 CHECK (carry >= 0),
    entry_id  INTEGER,
    bill_id   INTEGER,
    at        INTEGER NOT NULL
) STRICT;
CREATE INDEX usage_charges_user ON usage_charges (user_id, meter, hour_from);
CREATE INDEX usage_charges_bill ON usage_charges (bill_id);
CREATE INDEX usage_charges_at ON usage_charges (at);
INSERT INTO id_sequences (name, last_id) VALUES ('usage_charges', 0);

-- The services metered usage grants a funded account (the metered product's own `services`,
-- with direct connections when they include the relay), rewritten from the configuration when
-- the server starts (`metering::keep_services`). Service checks read it (`services.rs`).
CREATE TABLE metered_services (
    service TEXT NOT NULL PRIMARY KEY COLLATE BINARY
                 CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay'))
) STRICT;

-- A grace period also starts when an account stores files while the file services metered
-- usage gave it lapsed (`over_reason` = 'unfunded'): SQLite cannot change a CHECK, so
-- `storage_usage` (0035) is built again with the new reason.
CREATE TABLE storage_usage_next (
    user_id     INTEGER NOT NULL PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    file_bytes  INTEGER NOT NULL DEFAULT 0 CHECK (file_bytes >= 0),
    own_quota   INTEGER CHECK (own_quota IS NULL OR own_quota >= 0),
    over_since  INTEGER,
    over_reason TEXT    COLLATE BINARY CHECK (over_reason IS NULL
                                              OR over_reason IN ('quota', 'service', 'unfunded')),
    noticed_day INTEGER CHECK (noticed_day IS NULL OR noticed_day >= 0),
    CHECK ((over_since IS NULL) = (over_reason IS NULL))
) STRICT;
INSERT INTO storage_usage_next (user_id, file_bytes, own_quota, over_since, over_reason,
                                noticed_day)
    SELECT user_id, file_bytes, own_quota, over_since, over_reason, noticed_day
    FROM storage_usage;
DROP TABLE storage_usage;
ALTER TABLE storage_usage_next RENAME TO storage_usage;
CREATE INDEX storage_usage_over ON storage_usage (over_since);
