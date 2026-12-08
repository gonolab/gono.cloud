-- The commerce rules that need no payment channel: the MySQL twin of
-- `../sqlite/0020_commerce.sql`, which explains the tables and columns. Booleans are INT 0/1,
-- as everywhere in this schema. CHECKs are written as in migrations 4 to 8, unnamed, so that
-- MySQL 5.7 parses them (and ignores them); none is put on a column with a foreign key that has
-- a referential action (MySQL 8.0.16 and later refuse it, error 3823).

ALTER TABLE entitlement_grants
    ADD COLUMN tier_rank   BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN secs        BIGINT NOT NULL DEFAULT 0 CHECK (secs >= 0),
    ADD COLUMN shrunk_secs BIGINT NOT NULL DEFAULT 0 CHECK (shrunk_secs >= 0),
    ADD COLUMN cut_secs    BIGINT NULL CHECK (cut_secs IS NULL OR cut_secs >= 0),
    ADD COLUMN cut_by      BIGINT NULL,
    ADD COLUMN revoked_at  BIGINT NULL,
    ADD COLUMN revoked_by  BIGINT NULL,
    ADD COLUMN order_id    BIGINT NULL,
    ADD INDEX entitlement_grants_order_id (order_id),
    ADD INDEX entitlement_grants_cut_by (cut_by);
UPDATE entitlement_grants SET secs = ends_at - starts_at;
UPDATE entitlement_grants SET order_id = CAST(source_ref AS SIGNED) WHERE source = 'order';

CREATE TABLE entitlement_periods (
    user_id   BIGINT      NOT NULL,
    product   VARCHAR(32) NOT NULL,
    starts_at BIGINT      NOT NULL,
    ends_at   BIGINT      NOT NULL,
    grant_id  BIGINT      NOT NULL,
    tier      VARCHAR(32) NOT NULL,
    plan      VARCHAR(32) NOT NULL,
    source    VARCHAR(16) NOT NULL,
    CHECK (LENGTH(tier) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CHECK (LENGTH(source) BETWEEN 1 AND 16),
    CHECK (ends_at > starts_at),
    PRIMARY KEY (user_id, product, starts_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO entitlement_periods (user_id, product, starts_at, ends_at, grant_id, tier, plan,
                                 source)
    SELECT user_id, product, starts_at, ends_at, id, tier, plan, source FROM entitlement_grants
    WHERE ends_at > starts_at;

ALTER TABLE entitlements
    ADD COLUMN seats_tier        VARCHAR(32) NOT NULL DEFAULT 'default'
                                 CHECK (LENGTH(seats_tier) BETWEEN 1 AND 32),
    ADD COLUMN extra_seats       INT         NOT NULL DEFAULT 0 CHECK (extra_seats BETWEEN 0 AND 49),
    ADD COLUMN extra_seats_until BIGINT      NULL;
UPDATE entitlements SET seats_tier = tier;

ALTER TABLE orders
    ADD COLUMN kind        VARCHAR(16) NOT NULL DEFAULT 'plan'
                           CHECK (kind IN ('plan', 'upgrade', 'seats', 'codes')),
    ADD COLUMN quantity    INT         NOT NULL DEFAULT 1 CHECK (quantity BETWEEN 1 AND 10000),
    ADD COLUMN list_amount BIGINT      NOT NULL DEFAULT 0 CHECK (list_amount >= 0),
    ADD COLUMN price       BIGINT      NOT NULL DEFAULT 0 CHECK (price >= 0),
    ADD COLUMN credit      BIGINT      NOT NULL DEFAULT 0 CHECK (credit >= 0),
    ADD COLUMN replaces    VARCHAR(64) NULL CHECK (replaces IS NULL OR LENGTH(replaces) BETWEEN 1 AND 64),
    ADD COLUMN coupon      VARCHAR(64) NULL CHECK (coupon IS NULL OR LENGTH(coupon) BETWEEN 1 AND 64),
    ADD COLUMN ends_at     BIGINT      NULL;
UPDATE orders SET list_amount = amount, price = amount;

CREATE TABLE trials_used (
    user_id BIGINT      NOT NULL,
    product VARCHAR(32) NOT NULL,
    plan    VARCHAR(32) NOT NULL,
    used_at BIGINT      NOT NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    PRIMARY KEY (user_id, product),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE coupons (
    id          BIGINT        NOT NULL PRIMARY KEY,
    product     VARCHAR(32)   NOT NULL,
    code        VARCHAR(64)   NOT NULL,
    batch       VARCHAR(64)   NOT NULL,
    percent_off INT           NULL,
    amount_off  BIGINT        NULL,
    currency    CHAR(3)       NULL,
    plans       VARCHAR(1024) NOT NULL DEFAULT '',
    uses        INT           NULL,
    per_account INT           NULL,
    starts_at   BIGINT        NULL,
    ends_at     BIGINT        NULL,
    created_by  VARCHAR(32)   NOT NULL,
    created_at  BIGINT        NOT NULL,
    disabled_at BIGINT        NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(code) BETWEEN 1 AND 64),
    CHECK (LENGTH(batch) BETWEEN 1 AND 64),
    CHECK (percent_off IS NULL OR percent_off BETWEEN 1 AND 100),
    CHECK (amount_off IS NULL OR amount_off > 0),
    CHECK (currency IS NULL OR LENGTH(currency) = 3),
    CHECK (uses IS NULL OR uses >= 1),
    CHECK (per_account IS NULL OR per_account >= 1),
    CHECK (LENGTH(created_by) BETWEEN 1 AND 32),
    CHECK ((percent_off IS NULL) <> (amount_off IS NULL)),
    CHECK (amount_off IS NULL OR currency IS NOT NULL),
    UNIQUE KEY coupons_product_code (product, code),
    INDEX coupons_batch (batch)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE coupon_uses (
    id         BIGINT      NOT NULL PRIMARY KEY,
    product    VARCHAR(32) NOT NULL,
    code       VARCHAR(64) NOT NULL,
    user_id    BIGINT      NOT NULL,
    order_id   BIGINT      NOT NULL UNIQUE,
    status     VARCHAR(16) NOT NULL,
    discount   BIGINT      NOT NULL,
    currency   CHAR(3)     NOT NULL,
    created_at BIGINT      NOT NULL,
    updated_at BIGINT      NOT NULL,
    CHECK (status IN ('held', 'used')),
    CHECK (discount >= 0),
    CHECK (LENGTH(currency) = 3),
    INDEX coupon_uses_code (product, code, user_id),
    INDEX coupon_uses_user_id (user_id),
    INDEX coupon_uses_updated_at (updated_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE refunds (
    id          BIGINT       NOT NULL PRIMARY KEY,
    order_id    BIGINT       NOT NULL,
    user_id     BIGINT       NOT NULL,
    amount      BIGINT       NOT NULL,
    currency    CHAR(3)      NOT NULL,
    effect      VARCHAR(16)  NOT NULL,
    secs        BIGINT       NOT NULL DEFAULT 0,
    reason      VARCHAR(255) NOT NULL DEFAULT '',
    actor       VARCHAR(32)  NOT NULL,
    channel_ref VARCHAR(128) NULL,
    created_at  BIGINT       NOT NULL,
    CHECK (amount >= 0),
    CHECK (LENGTH(currency) = 3),
    CHECK (effect IN ('full', 'keep', 'shrink')),
    CHECK (secs >= 0),
    CHECK (LENGTH(actor) BETWEEN 1 AND 32),
    CHECK (channel_ref IS NULL OR LENGTH(channel_ref) BETWEEN 1 AND 128),
    INDEX refunds_order_id (order_id),
    INDEX refunds_user_id (user_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

ALTER TABLE code_batches
    ADD COLUMN order_id BIGINT NULL,
    ADD COLUMN owner_id BIGINT NULL,
    ADD INDEX code_batches_owner_id (owner_id),
    ADD CONSTRAINT code_batches_owner FOREIGN KEY (owner_id) REFERENCES users (id)
        ON DELETE SET NULL;
ALTER TABLE codes ADD COLUMN code CHAR(20) NULL CHECK (code IS NULL OR LENGTH(code) = 20);

INSERT INTO id_sequences (name, last_id) VALUES ('coupons', 0), ('coupon_uses', 0), ('refunds', 0);
