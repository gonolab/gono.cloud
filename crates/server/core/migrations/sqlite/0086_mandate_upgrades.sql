-- A mandate follows the upgrade (design D50): when an account upgrades while a mandate renews
-- the lower plan, the mandate moves to the higher plan (`crates/server/core/src/mandates.rs`,
-- `follow_upgrade_in`). `../mysql/0086_mandate_upgrades.sql` is its MySQL twin.

-- The upgrade order that moved the mandate, and the plan and consented price it renewed
-- before: a full refund of that order moves it back. Null when no upgrade moved it.
ALTER TABLE payment_mandates ADD COLUMN upgrade_order_id INTEGER;
ALTER TABLE payment_mandates ADD COLUMN plan_before TEXT COLLATE BINARY
    CHECK (plan_before IS NULL OR length(plan_before) BETWEEN 1 AND 32);
ALTER TABLE payment_mandates ADD COLUMN price_before INTEGER
    CHECK (price_before IS NULL OR price_before > 0);
