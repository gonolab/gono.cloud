-- The key-value store of plugins: the twin of `../sqlite/0015_plugin_store.sql`, whose
-- comments explain the columns. `owner` and `name` (the key) are VARBINARY so that they
-- compare byte for byte (the collation `utf8mb4_bin` ignores trailing spaces); a value of
-- 64 KiB needs MEDIUMBLOB.

CREATE TABLE plugin_store (
    owner      VARBINARY(64)  NOT NULL,
    name       VARBINARY(255) NOT NULL,
    value      MEDIUMBLOB     NOT NULL,
    expires_at BIGINT,
    updated_at BIGINT         NOT NULL,
    CHECK (LENGTH(owner) BETWEEN 1 AND 64),
    CHECK (LENGTH(name) BETWEEN 1 AND 255),
    CHECK (LENGTH(value) <= 65536),
    PRIMARY KEY (owner, name),
    INDEX plugin_store_expires_at (expires_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
