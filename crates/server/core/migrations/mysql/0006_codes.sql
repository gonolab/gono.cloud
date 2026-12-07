-- Activation codes: the MySQL twin of `../sqlite/0006_codes.sql`, which explains the tables.
--
-- Unlike SQLite, `codes` has no CHECK that a redeemed code has the time of its redemption:
-- MySQL 8.0.16 and later refuse a CHECK on a column whose foreign key has a referential action
-- (error 3823, `redeemed_by` and its ON DELETE SET NULL), and MySQL 5.7 ignores CHECKs. As
-- released in 3.2.0 this file had that CHECK, and so failed on MySQL 8; `db::migrate` takes a
-- database that applied that version, or failed half-way through it, to this one.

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
    INDEX codes_batch_id (batch_id, redeemed_at),
    INDEX codes_redeemed_by (redeemed_by),
    FOREIGN KEY (batch_id) REFERENCES code_batches (id),
    FOREIGN KEY (redeemed_by) REFERENCES users (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO id_sequences (name, last_id) VALUES ('code_batches', 0);
