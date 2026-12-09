-- Sales of licence-only products (`crates/server/core/src/sales.rs`,
-- `[products.<slug>.sale]`). `../mysql/0008_sales.sql` is its MySQL twin.

-- Whether the amount of an order is a launch offer price (`[products.<slug>.sale.offer]`): paying
-- the order locks that price for the account and the plan (`price_locks`).
ALTER TABLE orders ADD COLUMN offer INTEGER NOT NULL DEFAULT 0 CHECK (offer IN (0, 1));

-- The offer price an account keeps for a plan of a product, for good, after a lapse too: set by
-- the first paid order at an offer price, never changed afterwards. The account's later orders
-- of the plan pay it, whether the offer still runs or not. It goes with the account; the order
-- that set it stays (`orders` outlive their accounts).
CREATE TABLE price_locks (
    user_id   INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product   TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan      TEXT    NOT NULL COLLATE BINARY CHECK (plan IN ('month', 'quarter', 'year')),
    -- The price in the currency's minor unit (fen, cents) and the ISO 4217 code.
    amount    INTEGER NOT NULL CHECK (amount > 0),
    currency  TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    -- The paid order that set it.
    order_id  INTEGER NOT NULL,
    locked_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, product, plan)
) STRICT;

-- The `paid_until` whose coming end the account was reminded of (`sales::due_reminders`), so
-- that each end is told once; NULL before the first reminder. A grant moves `paid_until`, and
-- the new end is told in its turn.
ALTER TABLE entitlements ADD COLUMN reminded_until INTEGER;
