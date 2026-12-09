-- The moves of mandates that upgrades made (design D50), one row per upgrade order
-- (`crates/server/core/src/mandates.rs`, `follow_upgrade_in`, `move_back_in`): the plan and
-- the consented price the mandate renewed before that upgrade moved it. A full refund of the
-- order moves the mandate back to them; with two upgrades, refunded latest first, each refund
-- finds its own. They replace the columns of 0086, which kept the latest move only.
-- `../mysql/0100_upgrade_move_backs.sql` is its MySQL twin.

CREATE TABLE mandate_upgrades (
    order_id     INTEGER PRIMARY KEY,
    mandate_id   INTEGER NOT NULL,
    plan_before  TEXT    NOT NULL COLLATE BINARY CHECK (length(plan_before) BETWEEN 1 AND 32),
    price_before INTEGER NOT NULL CHECK (price_before > 0),
    created_at   INTEGER NOT NULL
) STRICT;
CREATE INDEX mandate_upgrades_mandate ON mandate_upgrades (mandate_id);

INSERT INTO mandate_upgrades (order_id, mandate_id, plan_before, price_before, created_at)
    SELECT upgrade_order_id, id, plan_before, price_before, updated_at FROM payment_mandates
    WHERE upgrade_order_id IS NOT NULL AND plan_before IS NOT NULL AND price_before IS NOT NULL;

ALTER TABLE payment_mandates DROP COLUMN upgrade_order_id;
ALTER TABLE payment_mandates DROP COLUMN plan_before;
ALTER TABLE payment_mandates DROP COLUMN price_before;
