-- Payments through payment channels: the MySQL twin of `../sqlite/0025_payments.sql`, which
-- describes the columns and the table.

ALTER TABLE orders
    ADD COLUMN number        VARCHAR(32)   NULL
                             CHECK (number IS NULL OR LENGTH(number) BETWEEN 1 AND 32),
    ADD COLUMN expires_at    BIGINT        NULL,
    ADD COLUMN pay_method    VARCHAR(32)   NULL
                             CHECK (pay_method IS NULL OR LENGTH(pay_method) BETWEEN 1 AND 32),
    ADD COLUMN pay_qr        VARCHAR(1024) NULL
                             CHECK (pay_qr IS NULL OR LENGTH(pay_qr) BETWEEN 1 AND 1024),
    ADD COLUMN next_check_at BIGINT        NULL,
    ADD COLUMN checks        INT           NOT NULL DEFAULT 0 CHECK (checks >= 0);
UPDATE orders SET number = CONCAT('G', id);
ALTER TABLE orders
    ADD UNIQUE INDEX orders_number (number),
    ADD INDEX orders_next_check_at (status, next_check_at);

CREATE TABLE payment_refunds (
    id            BIGINT       NOT NULL PRIMARY KEY,
    number        VARCHAR(64)  NOT NULL,
    order_id      BIGINT       NOT NULL,
    channel       VARCHAR(32)  NOT NULL,
    amount        BIGINT       NOT NULL,
    currency      CHAR(3)      NOT NULL,
    effect        VARCHAR(16)  NOT NULL,
    reason        VARCHAR(255) NOT NULL DEFAULT '',
    actor         VARCHAR(32)  NOT NULL,
    status        VARCHAR(16)  NOT NULL,
    channel_ref   VARCHAR(128) NULL,
    refund_id     BIGINT       NULL,
    message       VARCHAR(255) NULL,
    checks        INT          NOT NULL DEFAULT 0,
    next_check_at BIGINT       NULL,
    created_at    BIGINT       NOT NULL,
    updated_at    BIGINT       NOT NULL,
    CHECK (LENGTH(number) BETWEEN 1 AND 64),
    CHECK (LENGTH(channel) BETWEEN 1 AND 32),
    CHECK (amount >= 0),
    CHECK (LENGTH(currency) = 3),
    CHECK (effect IN ('full', 'keep', 'shrink')),
    CHECK (LENGTH(actor) BETWEEN 1 AND 32),
    CHECK (status IN ('pending', 'done', 'failed')),
    CHECK (channel_ref IS NULL OR LENGTH(channel_ref) BETWEEN 1 AND 128),
    CHECK (checks >= 0),
    UNIQUE (number),
    UNIQUE (channel, channel_ref),
    INDEX payment_refunds_order_id (order_id),
    INDEX payment_refunds_next_check_at (status, next_check_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO id_sequences (name, last_id) VALUES ('payment_refunds', 0);
