-- A mandate follows the upgrade: the MySQL twin of `../sqlite/0086_mandate_upgrades.sql`,
-- which explains the columns. MySQL 5.7 parses the column CHECKs and ignores them; 8.0.16 and
-- later enforce them.

ALTER TABLE payment_mandates
    ADD COLUMN upgrade_order_id BIGINT NULL,
    ADD COLUMN plan_before VARCHAR(32) NULL
        CHECK (plan_before IS NULL OR LENGTH(plan_before) BETWEEN 1 AND 32),
    ADD COLUMN price_before BIGINT NULL CHECK (price_before IS NULL OR price_before > 0);
