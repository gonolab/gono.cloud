-- Records that outlive their accounts (`docs/deployment.md`, "Deleted accounts").
-- `../mysql/0005_retention.sql` is its MySQL twin.

-- The audit log no longer goes with the account it belongs to: network logs must be kept for
-- six months at least, so a record stays until the audit retention ends (180 days,
-- `audit::RETENTION_SECS`), whether its account was deleted or not. Ids are never reused, so
-- `user_id` keeps naming the account it was, and `account.deleted` records its username.
-- SQLite cannot drop a foreign key: the table is rebuilt, without it.
CREATE TABLE audit_log_new (
    id        INTEGER PRIMARY KEY,
    -- The account the record belongs to, which may be deleted; NULL for records about no
    -- account.
    user_id   INTEGER,
    at        INTEGER NOT NULL,
    -- `device.registered`, `connect.requested`, ...
    kind      TEXT    NOT NULL,
    -- Who acted: `user`, `admin`, `cli`, `device`, `server`, `mini_program`.
    actor     TEXT    NOT NULL,
    -- The device the record is about, and the other device involved.
    device    BLOB    CHECK (device IS NULL OR length(device) = 32),
    peer      BLOB    CHECK (peer IS NULL OR length(peer) = 32),
    client_ip TEXT,
    -- Further fields as a JSON object.
    details   TEXT    NOT NULL DEFAULT '{}'
) STRICT;

INSERT INTO audit_log_new (id, user_id, at, kind, actor, device, peer, client_ip, details)
    SELECT id, user_id, at, kind, actor, device, peer, client_ip, details FROM audit_log;
DROP TABLE audit_log;
ALTER TABLE audit_log_new RENAME TO audit_log;

CREATE INDEX audit_log_user_id ON audit_log (user_id, id);
CREATE INDEX audit_log_at ON audit_log (at);

-- Orders: what an account bought, through which payment channel, and for how much
-- (`crates/server/core/src/orders.rs`). Transaction records must be kept for three years at
-- least from the transaction's completion, so an order does not go with its account either:
-- `user_id` has no foreign key, and the orders of a deleted account are deleted three years
-- after their last change (`orders::RETENTION_SECS`). The orders of a live account stay.
CREATE TABLE orders (
    id          INTEGER PRIMARY KEY,
    -- The account that placed it, which may be deleted.
    user_id     INTEGER NOT NULL,
    -- The product (`products.rs`) and the plan bought (`entitlements::Plan`).
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan        TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 16),
    -- Where it is paid (`wechat_pay`, `alipay`, ...), and the channel's id of the transaction
    -- once it has one.
    channel     TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    channel_ref TEXT    COLLATE BINARY
                        CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    -- The price in the currency's minor unit (fen, cents) and the ISO 4217 code.
    amount      INTEGER NOT NULL CHECK (amount >= 0),
    currency    TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    status      TEXT    NOT NULL COLLATE BINARY
                        CHECK (status IN ('pending', 'paid', 'refunded', 'closed')),
    created_at  INTEGER NOT NULL,
    -- The last change of `status`; the retention counts from it.
    updated_at  INTEGER NOT NULL,
    UNIQUE (channel, channel_ref)
) STRICT;

CREATE INDEX orders_user_id ON orders (user_id, id);
CREATE INDEX orders_updated_at ON orders (updated_at);

INSERT INTO id_sequences (name, last_id) VALUES ('orders', 0);
