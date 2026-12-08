-- Mandates that pay postpaid bills (design D42) and organizations' auto-renewal with their
-- add-on seats (D43): `crates/server/core/src/mandates.rs`, `bills.rs`.
-- `../mysql/0085_bill_mandates.sql` is its MySQL twin.

-- What a mandate pays: `plan` renews a plan each period at the consented `price` (the
-- mandates of 0040), `bills` pays the account's postpaid bills of its metered `product` (0080)
-- as they are issued, each at most `price` (the cap the signer consented to); its `plan` is
-- `bills` and means nothing.
ALTER TABLE payment_mandates ADD COLUMN kind TEXT NOT NULL DEFAULT 'plan' COLLATE BINARY
    CHECK (kind IN ('plan', 'bills'));

-- The add-on seats a renewal order of an organization's mandate renews with its plan, until
-- the end of the period it pays, at the tier's seat price for the plan's length (0 otherwise);
-- `replaces` then holds the seats and their end before, like an order of seats, for a refund.
ALTER TABLE orders ADD COLUMN seats INTEGER NOT NULL DEFAULT 0 CHECK (seats BETWEEN 0 AND 49);

-- A bill's collection through a mandate of kind `bills`: `mandate_id` is the mandate that
-- collects it (or tried), `collection` where that stands: `collecting` from its issue until the
-- charge is paid (`collected`) or fails (`failed`, the bill is then paid on its page like any);
-- `over_cap` when its amount is above the mandate's cap (not charged). Without a mandate both
-- are null.
ALTER TABLE bills ADD COLUMN mandate_id INTEGER;
ALTER TABLE bills ADD COLUMN collection TEXT COLLATE BINARY
    CHECK (collection IS NULL OR collection IN ('collecting', 'collected', 'failed', 'over_cap'));
CREATE INDEX bills_mandate ON bills (mandate_id, collection);
