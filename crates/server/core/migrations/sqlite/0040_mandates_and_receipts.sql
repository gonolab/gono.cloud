-- Auto-renewal and store purchases (`crates/server/core/src/mandates.rs`, `receipts.rs`; the
-- channels are plugins, `crates/server/bin/src/payments.rs`). `../mysql/0040_mandates_and_receipts.sql`
-- is its MySQL twin.

-- An auto-renewal (a mandate, 委托代扣): the account lets payment channel `channel` charge
-- `price` (minor units of `currency`) for each period of `plan` of `product`, on the server's
-- request, until either side cancels it. `number` is the merchant's number of it the channel
-- sees (unique, ASCII letters and digits), `channel_ref` the channel's id of it once signed
-- (WeChat Pay's contract id), unique per channel. `state`: `pending` until the channel reports
-- it signed (or `expires_at` passes: `ended`, `unsigned`), `active` while the server charges it
-- before each period ends, `awaiting_consent` while a higher price waits for the account's
-- consent (`new_price`; no charges), `cancelled` by the account, the channel or the deletion of
-- the account, `ended` by the server (`end_reason`). `trial` is the trial plan that signing it
-- started (D36); `first_order_id` the order paid while signing. The renewal job looks at it
-- again at `next_at`: `renewal_order_id` is the order of the coming period while it is being
-- charged, `notice_order_id` that order once the channel was told of its charge (WeChat Pay's
-- 预扣费通知), `failures` the failed charges of that period. `cancel_at` is when the channel is
-- asked (again) to cancel it, until it did. Rows of deleted accounts are anonymized like orders
-- and purged with them.
CREATE TABLE payment_mandates (
    id               INTEGER PRIMARY KEY,
    number           TEXT    NOT NULL UNIQUE COLLATE BINARY
                             CHECK (length(number) BETWEEN 1 AND 32),
    user_id          INTEGER NOT NULL,
    product          TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan             TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    currency         TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    price            INTEGER NOT NULL CHECK (price > 0),
    channel          TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    method           TEXT    COLLATE BINARY
                             CHECK (method IS NULL OR length(method) BETWEEN 1 AND 32),
    channel_ref      TEXT    COLLATE BINARY
                             CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    state            TEXT    NOT NULL COLLATE BINARY
                             CHECK (state IN ('pending', 'active', 'awaiting_consent',
                                              'cancelled', 'ended')),
    trial            TEXT    COLLATE BINARY CHECK (trial IS NULL OR length(trial) BETWEEN 1 AND 32),
    first_order_id   INTEGER,
    new_price        INTEGER CHECK (new_price IS NULL OR new_price > 0),
    renewal_order_id INTEGER,
    notice_order_id  INTEGER,
    failures         INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0),
    next_at          INTEGER,
    cancel_at        INTEGER,
    end_reason       TEXT    COLLATE BINARY
                             CHECK (end_reason IS NULL OR length(end_reason) BETWEEN 1 AND 32),
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    expires_at       INTEGER NOT NULL,
    signed_at        INTEGER,
    ended_at         INTEGER
) STRICT;
CREATE UNIQUE INDEX payment_mandates_channel_ref ON payment_mandates (channel, channel_ref);
CREATE INDEX payment_mandates_user ON payment_mandates (user_id, product);
CREATE INDEX payment_mandates_next ON payment_mandates (state, next_at);
CREATE INDEX payment_mandates_cancel ON payment_mandates (cancel_at);
INSERT INTO id_sequences (name, last_id) VALUES ('payment_mandates', 0);

-- The mandate an order pays a period of: its first period, paid while signing, or a renewal.
ALTER TABLE orders ADD COLUMN mandate_id INTEGER;
CREATE INDEX orders_mandate_id ON orders (mandate_id);

-- A purchase in a store (a store-style payment channel: in-app purchases, the mini program's
-- virtual payment), as the channel's plugin verified it from a receipt or a notification:
-- `channel_ref` is the store's id of the transaction, unique per channel, so that a purchase
-- reported twice is granted once; `original_ref` the first transaction of a subscription that
-- its renewals share (its own `channel_ref` otherwise), which finds the account of a renewal
-- the store reports by itself. `sku` is the store's product id, mapped by
-- `[payments.<id>.skus]` to `product` and `plan`; `amount` and `currency` are the store's, as
-- reported. `expires_at` is the end of the period a subscription paid. `order_id` is the paid
-- order that granted it (none for a purchase that granted nothing, such as one revoked before
-- it was reported). `revoked_at` is when the store reported it refunded or revoked: its grant
-- was taken back. Rows of deleted accounts are anonymized like orders and purged with them.
CREATE TABLE payment_receipts (
    id           INTEGER PRIMARY KEY,
    channel      TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    channel_ref  TEXT    NOT NULL COLLATE BINARY CHECK (length(channel_ref) BETWEEN 1 AND 128),
    original_ref TEXT    NOT NULL COLLATE BINARY CHECK (length(original_ref) BETWEEN 1 AND 128),
    user_id      INTEGER NOT NULL,
    sku          TEXT    NOT NULL COLLATE BINARY CHECK (length(sku) BETWEEN 1 AND 128),
    product      TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan         TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    amount       INTEGER NOT NULL CHECK (amount >= 0),
    currency     TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    purchased_at INTEGER NOT NULL,
    expires_at   INTEGER,
    order_id     INTEGER,
    revoked_at   INTEGER,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX payment_receipts_channel_ref ON payment_receipts (channel, channel_ref);
CREATE INDEX payment_receipts_original_ref ON payment_receipts (channel, original_ref);
CREATE INDEX payment_receipts_user ON payment_receipts (user_id);
INSERT INTO id_sequences (name, last_id) VALUES ('payment_receipts', 0);

-- The session key of WeChat's `jscode2session` for the sign-in that opened a mini program
-- session, sealed with the server's key (`sealing.rs`, `two_factor.key_file`), kept only while
-- a payment plugin may sign with it (`[payments.<id>] wechat = true`: the mini program's virtual
-- payment). It goes with its session.
ALTER TABLE mp_sessions ADD COLUMN session_key BLOB
    CHECK (session_key IS NULL OR length(session_key) BETWEEN 1 AND 128);
