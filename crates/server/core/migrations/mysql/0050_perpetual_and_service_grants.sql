-- Perpetual licences and service grants: the MySQL twin of
-- `../sqlite/0050_perpetual_and_service_grants.sql`, which explains the tables and columns.
-- Booleans are INT 0/1; no CHECK sits on a column of a foreign key with a referential action.

ALTER TABLE entitlement_grants
    ADD COLUMN perpetual INT NOT NULL DEFAULT 0 CHECK (perpetual IN (0, 1));

ALTER TABLE entitlements
    ADD COLUMN perpetual_tier VARCHAR(32) NULL
                              CHECK (perpetual_tier IS NULL OR LENGTH(perpetual_tier) BETWEEN 1 AND 32),
    ADD COLUMN perpetual_plan VARCHAR(32) NULL
                              CHECK (perpetual_plan IS NULL OR LENGTH(perpetual_plan) BETWEEN 1 AND 32),
    ADD COLUMN services_at    BIGINT      NULL,
    ADD INDEX entitlements_services_at (services_at);

CREATE TABLE service_grants (
    user_id BIGINT      NOT NULL,
    service VARCHAR(8)  NOT NULL,
    product VARCHAR(32) NOT NULL,
    tier    VARCHAR(32) NOT NULL,
    ends_at BIGINT      NOT NULL,
    CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay')),
    CHECK (LENGTH(tier) BETWEEN 1 AND 32),
    PRIMARY KEY (user_id, service, product),
    INDEX service_grants_product (user_id, product),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE,
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
