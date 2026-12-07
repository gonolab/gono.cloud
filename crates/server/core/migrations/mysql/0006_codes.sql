-- Activation codes: the MySQL twin of `../sqlite/0006_codes.sql`, which explains the tables.

CREATE TABLE code_batches (
    id          BIGINT      NOT NULL PRIMARY KEY,
    name        VARCHAR(64) NOT NULL UNIQUE,
    product     VARCHAR(32) NOT NULL,
    plan        VARCHAR(16) NOT NULL,
    size        INT         NOT NULL,
    created_by  VARCHAR(32) NOT NULL,
    created_at  BIGINT      NOT NULL,
    disabled_at BIGINT      NULL,
    CHECK (LENGTH(name) BETWEEN 1 AND 64),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (plan IN ('month', 'quarter', 'year')),
    CHECK (size BETWEEN 1 AND 10000),
    CHECK (LENGTH(created_by) BETWEEN 1 AND 32)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE codes (
    digest      BINARY(32) NOT NULL PRIMARY KEY,
    batch_id    BIGINT     NOT NULL,
    redeemed_by BIGINT     NULL,
    redeemed_at BIGINT     NULL,
    CHECK (redeemed_by IS NULL OR redeemed_at IS NOT NULL),
    INDEX codes_batch_id (batch_id, redeemed_at),
    INDEX codes_redeemed_by (redeemed_by),
    FOREIGN KEY (batch_id) REFERENCES code_batches (id),
    FOREIGN KEY (redeemed_by) REFERENCES users (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO id_sequences (name, last_id) VALUES ('code_batches', 0);
