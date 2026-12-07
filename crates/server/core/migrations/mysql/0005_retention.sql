-- Records that outlive their accounts: the MySQL twin of `../sqlite/0005_retention.sql`, which
-- explains the changes.

-- The audit log no longer goes with its account. `audit_log_ibfk_1` is the name InnoDB gave the
-- only foreign key of `audit_log` in migration 1; its index stays.
ALTER TABLE audit_log DROP FOREIGN KEY audit_log_ibfk_1;

CREATE TABLE orders (
    id          BIGINT       NOT NULL PRIMARY KEY,
    user_id     BIGINT       NOT NULL,
    product     VARCHAR(32)  NOT NULL,
    plan        VARCHAR(16)  NOT NULL,
    channel     VARCHAR(32)  NOT NULL,
    channel_ref VARCHAR(128),
    amount      BIGINT       NOT NULL,
    currency    CHAR(3)      NOT NULL,
    status      VARCHAR(16)  NOT NULL,
    created_at  BIGINT       NOT NULL,
    updated_at  BIGINT       NOT NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 16),
    CHECK (LENGTH(channel) BETWEEN 1 AND 32),
    CHECK (channel_ref IS NULL OR LENGTH(channel_ref) BETWEEN 1 AND 128),
    CHECK (amount >= 0),
    CHECK (LENGTH(currency) = 3),
    CHECK (status IN ('pending', 'paid', 'refunded', 'closed')),
    UNIQUE (channel, channel_ref),
    INDEX orders_user_id (user_id, id),
    INDEX orders_updated_at (updated_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO id_sequences (name, last_id) VALUES ('orders', 0);
