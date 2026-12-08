-- Auto-renewal and store purchases: the MySQL twin of `../sqlite/0040_mandates_and_receipts.sql`,
-- which explains the tables and columns.

CREATE TABLE payment_mandates (
    id               BIGINT       NOT NULL PRIMARY KEY,
    number           VARCHAR(32)  NOT NULL,
    user_id          BIGINT       NOT NULL,
    product          VARCHAR(32)  NOT NULL,
    plan             VARCHAR(32)  NOT NULL,
    currency         CHAR(3)      NOT NULL,
    price            BIGINT       NOT NULL,
    channel          VARCHAR(32)  NOT NULL,
    method           VARCHAR(32)  NULL,
    channel_ref      VARCHAR(128) NULL,
    state            VARCHAR(16)  NOT NULL,
    trial            VARCHAR(32)  NULL,
    first_order_id   BIGINT       NULL,
    new_price        BIGINT       NULL,
    renewal_order_id BIGINT       NULL,
    notice_order_id  BIGINT       NULL,
    failures         INT          NOT NULL DEFAULT 0,
    next_at          BIGINT       NULL,
    cancel_at        BIGINT       NULL,
    end_reason       VARCHAR(32)  NULL,
    created_at       BIGINT       NOT NULL,
    updated_at       BIGINT       NOT NULL,
    expires_at       BIGINT       NOT NULL,
    signed_at        BIGINT       NULL,
    ended_at         BIGINT       NULL,
    CHECK (LENGTH(number) BETWEEN 1 AND 32),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CHECK (LENGTH(currency) = 3),
    CHECK (price > 0),
    CHECK (LENGTH(channel) BETWEEN 1 AND 32),
    CHECK (method IS NULL OR LENGTH(method) BETWEEN 1 AND 32),
    CHECK (channel_ref IS NULL OR LENGTH(channel_ref) BETWEEN 1 AND 128),
    CHECK (state IN ('pending', 'active', 'awaiting_consent', 'cancelled', 'ended')),
    CHECK (trial IS NULL OR LENGTH(trial) BETWEEN 1 AND 32),
    CHECK (new_price IS NULL OR new_price > 0),
    CHECK (failures >= 0),
    CHECK (end_reason IS NULL OR LENGTH(end_reason) BETWEEN 1 AND 32),
    UNIQUE (number),
    UNIQUE (channel, channel_ref),
    INDEX payment_mandates_user (user_id, product),
    INDEX payment_mandates_next (state, next_at),
    INDEX payment_mandates_cancel (cancel_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('payment_mandates', 0);

ALTER TABLE orders
    ADD COLUMN mandate_id BIGINT NULL,
    ADD INDEX orders_mandate_id (mandate_id);

CREATE TABLE payment_receipts (
    id           BIGINT       NOT NULL PRIMARY KEY,
    channel      VARCHAR(32)  NOT NULL,
    channel_ref  VARCHAR(128) NOT NULL,
    original_ref VARCHAR(128) NOT NULL,
    user_id      BIGINT       NOT NULL,
    sku          VARCHAR(128) NOT NULL,
    product      VARCHAR(32)  NOT NULL,
    plan         VARCHAR(32)  NOT NULL,
    amount       BIGINT       NOT NULL,
    currency     CHAR(3)      NOT NULL,
    purchased_at BIGINT       NOT NULL,
    expires_at   BIGINT       NULL,
    order_id     BIGINT       NULL,
    revoked_at   BIGINT       NULL,
    created_at   BIGINT       NOT NULL,
    updated_at   BIGINT       NOT NULL,
    CHECK (LENGTH(channel) BETWEEN 1 AND 32),
    CHECK (LENGTH(channel_ref) BETWEEN 1 AND 128),
    CHECK (LENGTH(original_ref) BETWEEN 1 AND 128),
    CHECK (LENGTH(sku) BETWEEN 1 AND 128),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CHECK (amount >= 0),
    CHECK (LENGTH(currency) = 3),
    UNIQUE (channel, channel_ref),
    INDEX payment_receipts_original_ref (channel, original_ref),
    INDEX payment_receipts_user (user_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('payment_receipts', 0);

ALTER TABLE mp_sessions
    ADD COLUMN session_key VARBINARY(128) NULL
        CHECK (session_key IS NULL OR LENGTH(session_key) BETWEEN 1 AND 128);
