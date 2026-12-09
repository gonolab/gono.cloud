-- Sales of licence-only products (`[products.<slug>.sale]`): the twin of
-- `../sqlite/0008_sales.sql`, whose comments explain the columns. Booleans are INT 0/1, as
-- everywhere in this schema.

ALTER TABLE orders ADD COLUMN offer INT NOT NULL DEFAULT 0 CHECK (offer IN (0, 1));

CREATE TABLE price_locks (
    user_id   BIGINT      NOT NULL,
    product   VARCHAR(32) NOT NULL,
    plan      VARCHAR(16) NOT NULL,
    amount    BIGINT      NOT NULL,
    currency  CHAR(3)     NOT NULL,
    order_id  BIGINT      NOT NULL,
    locked_at BIGINT      NOT NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (plan IN ('month', 'quarter', 'year')),
    CHECK (amount > 0),
    CHECK (LENGTH(currency) = 3),
    PRIMARY KEY (user_id, product, plan),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

ALTER TABLE entitlements ADD COLUMN reminded_until BIGINT;
