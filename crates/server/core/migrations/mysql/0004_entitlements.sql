-- Entitlements and licences: the MySQL twin of `../sqlite/0004_entitlements.sql`, which
-- explains the tables.

CREATE TABLE entitlements (
    user_id     BIGINT        NOT NULL,
    product     VARCHAR(32)   NOT NULL,
    account_ref VARCHAR(18)   NOT NULL UNIQUE,
    plan        VARCHAR(16)   NOT NULL,
    paid_until  BIGINT        NOT NULL,
    seats       INT           NOT NULL DEFAULT 5,
    created_at  BIGINT        NOT NULL,
    updated_at  BIGINT        NOT NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(account_ref) = 18),
    CHECK (plan IN ('month', 'quarter', 'year')),
    CHECK (seats BETWEEN 1 AND 50),
    PRIMARY KEY (user_id, product),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE entitlement_grants (
    id         BIGINT       NOT NULL PRIMARY KEY,
    user_id    BIGINT       NOT NULL,
    product    VARCHAR(32)  NOT NULL,
    plan       VARCHAR(16)  NOT NULL,
    starts_at  BIGINT       NOT NULL,
    ends_at    BIGINT       NOT NULL,
    source     VARCHAR(16)  NOT NULL,
    source_ref VARCHAR(255) NOT NULL DEFAULT '',
    actor      VARCHAR(32)  NOT NULL,
    granted_at BIGINT       NOT NULL,
    CHECK (plan IN ('month', 'quarter', 'year')),
    CHECK (source IN ('admin', 'code', 'order')),
    CHECK (LENGTH(actor) BETWEEN 1 AND 32),
    CHECK (ends_at > starts_at),
    INDEX entitlement_grants_user_product (user_id, product, id),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE licences (
    device_id  BIGINT        NOT NULL PRIMARY KEY,
    user_id    BIGINT        NOT NULL,
    product    VARCHAR(32)   NOT NULL,
    token_id   VARCHAR(18)   NOT NULL UNIQUE,
    kid        VARCHAR(64)   NOT NULL,
    token      VARCHAR(4096) NOT NULL,
    seated_at  BIGINT        NOT NULL,
    issued_at  BIGINT        NOT NULL,
    expires_at BIGINT        NOT NULL,
    CHECK (LENGTH(token_id) = 18),
    CHECK (LENGTH(kid) BETWEEN 1 AND 64),
    CHECK (LENGTH(token) BETWEEN 1 AND 4096),
    CHECK (expires_at > issued_at),
    INDEX licences_user_product (user_id, product, expires_at),
    FOREIGN KEY (device_id) REFERENCES devices (id) ON DELETE CASCADE,
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO id_sequences (name, last_id) VALUES ('entitlement_grants', 0);
