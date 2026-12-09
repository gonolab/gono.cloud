-- The moves of mandates that upgrades made: the MySQL twin of
-- `../sqlite/0100_upgrade_move_backs.sql`, which explains the table. MySQL 5.7 parses the CHECKs
-- and ignores them; 8.0.16 and later enforce them.

CREATE TABLE mandate_upgrades (
    order_id     BIGINT      NOT NULL PRIMARY KEY,
    mandate_id   BIGINT      NOT NULL,
    plan_before  VARCHAR(32) NOT NULL,
    price_before BIGINT      NOT NULL,
    created_at   BIGINT      NOT NULL,
    INDEX mandate_upgrades_mandate (mandate_id),
    CHECK (LENGTH(plan_before) BETWEEN 1 AND 32),
    CHECK (price_before > 0)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO mandate_upgrades (order_id, mandate_id, plan_before, price_before, created_at)
    SELECT upgrade_order_id, id, plan_before, price_before, updated_at FROM payment_mandates
    WHERE upgrade_order_id IS NOT NULL AND plan_before IS NOT NULL AND price_before IS NOT NULL;

ALTER TABLE payment_mandates
    DROP COLUMN upgrade_order_id,
    DROP COLUMN plan_before,
    DROP COLUMN price_before;
