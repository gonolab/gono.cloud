-- Payments through payment channels (`crates/server/core/src/orders.rs`,
-- `payment_refunds.rs`; the channels are plugins, `crates/server/bin/src/payments.rs`):
-- orders get the number a channel sees and what checking them needs, and refunds made through
-- a channel are kept from the request until the channel confirms them.
-- `../mysql/0025_payments.sql` is its MySQL twin.

-- `number` is the merchant's order number a channel and the buyer see: unique, ASCII letters
-- and digits. `expires_at` is when an unpaid order is closed (at the channel too).
-- `pay_method` is the channel's method the buyer chose, `pay_qr` the QR code's payload of a
-- method that shows one, kept to show it again while the order is open. The payment watcher
-- asks the channel about a pending order at `next_check_at`, `checks` times so far (it backs
-- off). Orders placed before get a number of their id.
ALTER TABLE orders ADD COLUMN number TEXT COLLATE BINARY
    CHECK (number IS NULL OR length(number) BETWEEN 1 AND 32);
ALTER TABLE orders ADD COLUMN expires_at INTEGER;
ALTER TABLE orders ADD COLUMN pay_method TEXT COLLATE BINARY
    CHECK (pay_method IS NULL OR length(pay_method) BETWEEN 1 AND 32);
ALTER TABLE orders ADD COLUMN pay_qr TEXT COLLATE BINARY
    CHECK (pay_qr IS NULL OR length(pay_qr) BETWEEN 1 AND 1024);
ALTER TABLE orders ADD COLUMN next_check_at INTEGER;
ALTER TABLE orders ADD COLUMN checks INTEGER NOT NULL DEFAULT 0 CHECK (checks >= 0);
UPDATE orders SET number = 'G' || id;
CREATE UNIQUE INDEX orders_number ON orders (number);
CREATE INDEX orders_next_check_at ON orders (status, next_check_at);

-- A refund through a payment channel: `pending` from the request until the channel confirms
-- it (`done`, recorded in `refunds` as `refund_id`) or refuses it (`failed`, with `message`).
-- `number` is the merchant's refund number the channel sees, `channel_ref` the channel's id of
-- the refund; each is unique, so that a channel that reports a refund twice records it once.
-- `effect` and `reason` are what the admin asked for (`refunds.rs`). The watcher asks the
-- channel again about a pending one at `next_check_at`. A refund the channel reports that
-- nobody asked for here (made in the channel's own console) gets a row too. The rows go with
-- their orders (`orders::purge`).
CREATE TABLE payment_refunds (
    id            INTEGER PRIMARY KEY,
    number        TEXT    NOT NULL COLLATE BINARY CHECK (length(number) BETWEEN 1 AND 64),
    order_id      INTEGER NOT NULL,
    channel       TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    amount        INTEGER NOT NULL CHECK (amount >= 0),
    currency      TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    effect        TEXT    NOT NULL COLLATE BINARY CHECK (effect IN ('full', 'keep', 'shrink')),
    reason        TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(reason) <= 255),
    actor         TEXT    NOT NULL COLLATE BINARY CHECK (length(actor) BETWEEN 1 AND 32),
    status        TEXT    NOT NULL COLLATE BINARY CHECK (status IN ('pending', 'done', 'failed')),
    channel_ref   TEXT    COLLATE BINARY
                          CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    refund_id     INTEGER,
    message       TEXT    COLLATE BINARY CHECK (message IS NULL OR length(message) <= 255),
    checks        INTEGER NOT NULL DEFAULT 0 CHECK (checks >= 0),
    next_check_at INTEGER,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    UNIQUE (number),
    UNIQUE (channel, channel_ref)
) STRICT;
CREATE INDEX payment_refunds_order_id ON payment_refunds (order_id);
CREATE INDEX payment_refunds_next_check_at ON payment_refunds (status, next_check_at);

INSERT INTO id_sequences (name, last_id) VALUES ('payment_refunds', 0);
