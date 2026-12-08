-- Several products may meter usage: the MySQL twin of `../sqlite/0080_metering_per_product.sql`,
-- which explains the change. Rows written before it name no product (''), until the server
-- gives them to its first product with meters when it starts.

ALTER TABLE usage_counters
    ADD COLUMN product VARCHAR(32) NOT NULL DEFAULT '' AFTER user_id,
    DROP PRIMARY KEY,
    ADD PRIMARY KEY (user_id, product, meter, hour, instance);

ALTER TABLE billing_accounts
    ADD COLUMN product VARCHAR(32) NOT NULL DEFAULT '' AFTER user_id,
    DROP PRIMARY KEY,
    ADD PRIMARY KEY (user_id, product);

ALTER TABLE credit_entries
    ADD COLUMN product VARCHAR(32) NOT NULL DEFAULT '' AFTER user_id,
    DROP INDEX credit_entries_user,
    ADD INDEX credit_entries_user (user_id, product, id);

ALTER TABLE bills
    ADD COLUMN product VARCHAR(32) NOT NULL DEFAULT '' AFTER user_id,
    DROP INDEX bills_period,
    ADD UNIQUE KEY bills_period (user_id, product, period_start);

ALTER TABLE usage_charges
    ADD COLUMN product VARCHAR(32) NOT NULL DEFAULT '' AFTER user_id,
    DROP INDEX usage_charges_user,
    ADD INDEX usage_charges_user (user_id, product, meter, hour_from);

DROP TABLE metered_services;
CREATE TABLE metered_services (
    product VARCHAR(32) NOT NULL,
    service VARCHAR(16) NOT NULL,
    PRIMARY KEY (product, service),
    INDEX metered_services_service (service),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
