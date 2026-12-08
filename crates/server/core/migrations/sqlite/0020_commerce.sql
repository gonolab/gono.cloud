-- The commerce rules that need no payment channel (`crates/server/core/src/quotes.rs`,
-- `orders.rs`, `refunds.rs`, `coupons.rs`, `trials.rs`, `entitlements.rs`): upgrades and
-- downgrades between tiers, free trials, add-on seats, coupons, codes bought to give, refunds,
-- and financial records that outlive their accounts anonymized.
-- `../mysql/0020_commerce.sql` is its MySQL twin.

-- Grants are buckets of time of a tier. The entitlement's time line (`entitlement_periods`) is
-- laid out from them: the highest tier with time left runs first, grants of one tier in the
-- order they were made. So a grant of a higher tier starts at once and the time it interrupts
-- resumes after it, and a grant of a lower tier starts when the higher one ends.
--
-- `tier_rank` is the tier's rank when the grant was made, `secs` its length in seconds, and
-- `shrunk_secs` what partial refunds took off it. An upgrade order consumes the rest of the
-- lower tiers' grants (its credit): `cut_secs` is what was left of such a grant (the part used
-- before the upgrade), `cut_by` the upgrade's order. A full refund revokes the grant of its
-- order (`revoked_at`, `revoked_by` the refund) and puts back what its upgrade cut. `order_id`
-- is the order of a grant whose source is an order. `starts_at` and `ends_at` follow the
-- time line: where the grant's time starts and ends now.
ALTER TABLE entitlement_grants ADD COLUMN tier_rank INTEGER NOT NULL DEFAULT 0;
ALTER TABLE entitlement_grants ADD COLUMN secs INTEGER NOT NULL DEFAULT 0 CHECK (secs >= 0);
ALTER TABLE entitlement_grants ADD COLUMN shrunk_secs INTEGER NOT NULL DEFAULT 0
    CHECK (shrunk_secs >= 0);
ALTER TABLE entitlement_grants ADD COLUMN cut_secs INTEGER CHECK (cut_secs IS NULL OR cut_secs >= 0);
ALTER TABLE entitlement_grants ADD COLUMN cut_by INTEGER;
ALTER TABLE entitlement_grants ADD COLUMN revoked_at INTEGER;
ALTER TABLE entitlement_grants ADD COLUMN revoked_by INTEGER;
ALTER TABLE entitlement_grants ADD COLUMN order_id INTEGER;
UPDATE entitlement_grants SET secs = ends_at - starts_at;
UPDATE entitlement_grants SET order_id = CAST(source_ref AS INTEGER) WHERE source = 'order';
CREATE INDEX entitlement_grants_order_id ON entitlement_grants (order_id);
CREATE INDEX entitlement_grants_cut_by ON entitlement_grants (cut_by);

-- The time line of an entitlement as laid out from its grants: which grant (and so which tier
-- and plan) runs when. Rewritten whenever a grant is made, refunded or cut; the tier at any
-- moment is the one of the period around it.
CREATE TABLE entitlement_periods (
    user_id   INTEGER NOT NULL,
    product   TEXT    NOT NULL COLLATE BINARY,
    starts_at INTEGER NOT NULL,
    ends_at   INTEGER NOT NULL,
    grant_id  INTEGER NOT NULL,
    tier      TEXT    NOT NULL COLLATE BINARY CHECK (length(tier) BETWEEN 1 AND 32),
    plan      TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    -- The grant's source: `trial` periods are told apart in reminders.
    source    TEXT    NOT NULL COLLATE BINARY CHECK (length(source) BETWEEN 1 AND 16),
    CHECK (ends_at > starts_at),
    PRIMARY KEY (user_id, product, starts_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;
INSERT INTO entitlement_periods (user_id, product, starts_at, ends_at, grant_id, tier, plan,
                                 source)
    SELECT user_id, product, starts_at, ends_at, id, tier, plan, source FROM entitlement_grants
    WHERE ends_at > starts_at;

-- `seats` is now the base seats of the tier `seats_tier`: an admin's seats count while the
-- entitlement stays on that tier, the tier's own seats otherwise. Add-on seats bought for the
-- rest of a period (`extra_seats`) count until `extra_seats_until`.
ALTER TABLE entitlements ADD COLUMN seats_tier TEXT NOT NULL DEFAULT 'default' COLLATE BINARY
    CHECK (length(seats_tier) BETWEEN 1 AND 32);
UPDATE entitlements SET seats_tier = tier;
ALTER TABLE entitlements ADD COLUMN extra_seats INTEGER NOT NULL DEFAULT 0
    CHECK (extra_seats BETWEEN 0 AND 49);
ALTER TABLE entitlements ADD COLUMN extra_seats_until INTEGER;

-- What an order buys: `plan` (a grant of its plan), `upgrade` (its plan at once, the rest of
-- the lower tiers credited), `seats` (`quantity` add-on seats until `ends_at`) or `codes`
-- (`quantity` activation codes of its plan, for the buyer to give). `list_amount` is the list
-- price of what it buys, `price` what it costs after the offer, kept price or coupon (`coupon`,
-- the code), and `amount` what is paid: the price less the `credit` of an upgrade (never
-- below 0). `replaces` is what an upgrade or a seats order replaced (the tier, or the seats
-- before it), to undo it on a refund.
ALTER TABLE orders ADD COLUMN kind TEXT NOT NULL DEFAULT 'plan' COLLATE BINARY
    CHECK (kind IN ('plan', 'upgrade', 'seats', 'codes'));
ALTER TABLE orders ADD COLUMN quantity INTEGER NOT NULL DEFAULT 1
    CHECK (quantity BETWEEN 1 AND 10000);
ALTER TABLE orders ADD COLUMN list_amount INTEGER NOT NULL DEFAULT 0 CHECK (list_amount >= 0);
ALTER TABLE orders ADD COLUMN price INTEGER NOT NULL DEFAULT 0 CHECK (price >= 0);
ALTER TABLE orders ADD COLUMN credit INTEGER NOT NULL DEFAULT 0 CHECK (credit >= 0);
ALTER TABLE orders ADD COLUMN replaces TEXT COLLATE BINARY
    CHECK (replaces IS NULL OR length(replaces) BETWEEN 1 AND 64);
ALTER TABLE orders ADD COLUMN coupon TEXT COLLATE BINARY
    CHECK (coupon IS NULL OR length(coupon) BETWEEN 1 AND 64);
ALTER TABLE orders ADD COLUMN ends_at INTEGER;
UPDATE orders SET list_amount = amount, price = amount;

-- The free trials an account took: one per account and product.
CREATE TABLE trials_used (
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan    TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    used_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, product)
) STRICT;

-- Coupons made in bulk with the command line or the admin UI; those of the configuration
-- (`[products.<slug>.coupons.<id>]`) are not here. `code` is the canonical form people type
-- (upper case, without spaces or hyphens). A coupon takes `percent_off` or `amount_off` (in
-- `currency`) off the list price of `plans` (space-separated; empty: every plan), at most
-- `uses` times in all and `per_account` times per account, from `starts_at` until `ends_at`.
CREATE TABLE coupons (
    id          INTEGER PRIMARY KEY,
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    code        TEXT    NOT NULL COLLATE BINARY CHECK (length(code) BETWEEN 1 AND 64),
    batch       TEXT    NOT NULL COLLATE BINARY CHECK (length(batch) BETWEEN 1 AND 64),
    percent_off INTEGER CHECK (percent_off IS NULL OR percent_off BETWEEN 1 AND 100),
    amount_off  INTEGER CHECK (amount_off IS NULL OR amount_off > 0),
    currency    TEXT    COLLATE BINARY CHECK (currency IS NULL OR length(currency) = 3),
    plans       TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(plans) <= 1024),
    uses        INTEGER CHECK (uses IS NULL OR uses >= 1),
    per_account INTEGER CHECK (per_account IS NULL OR per_account >= 1),
    starts_at   INTEGER,
    ends_at     INTEGER,
    created_by  TEXT    NOT NULL COLLATE BINARY CHECK (length(created_by) BETWEEN 1 AND 32),
    created_at  INTEGER NOT NULL,
    disabled_at INTEGER,
    CHECK ((percent_off IS NULL) <> (amount_off IS NULL)),
    CHECK (amount_off IS NULL OR currency IS NOT NULL),
    UNIQUE (product, code)
) STRICT;
CREATE INDEX coupons_batch ON coupons (batch);

-- Each use of a coupon by an order: `held` while the order waits for its payment (it counts
-- against the limits, so that pending orders cannot overrun them), `used` once paid. Closing an
-- order unpaid releases its use (the row goes). `discount` is what the coupon took off. A use
-- outlives its account anonymized, as orders do.
CREATE TABLE coupon_uses (
    id         INTEGER PRIMARY KEY,
    product    TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    code       TEXT    NOT NULL COLLATE BINARY CHECK (length(code) BETWEEN 1 AND 64),
    user_id    INTEGER NOT NULL,
    order_id   INTEGER NOT NULL UNIQUE,
    status     TEXT    NOT NULL COLLATE BINARY CHECK (status IN ('held', 'used')),
    discount   INTEGER NOT NULL CHECK (discount >= 0),
    currency   TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
CREATE INDEX coupon_uses_code ON coupon_uses (product, code, user_id);
CREATE INDEX coupon_uses_user_id ON coupon_uses (user_id);
CREATE INDEX coupon_uses_updated_at ON coupon_uses (updated_at);

-- Refunds of paid orders, recorded by an admin: `amount` in the order's currency; `effect` says
-- what happened to the order's time: `full` (the whole grant was taken back), `keep` (a partial
-- refund that keeps the time) or `shrink` (a partial refund that shortens it in proportion,
-- `secs` taken off). `channel_ref` is the payment channel's id of the refund, once channels
-- refund. A refund outlives its account anonymized, as orders do.
CREATE TABLE refunds (
    id          INTEGER PRIMARY KEY,
    order_id    INTEGER NOT NULL,
    user_id     INTEGER NOT NULL,
    amount      INTEGER NOT NULL CHECK (amount >= 0),
    currency    TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    effect      TEXT    NOT NULL COLLATE BINARY CHECK (effect IN ('full', 'keep', 'shrink')),
    secs        INTEGER NOT NULL DEFAULT 0 CHECK (secs >= 0),
    reason      TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(reason) <= 255),
    actor       TEXT    NOT NULL COLLATE BINARY CHECK (length(actor) BETWEEN 1 AND 32),
    channel_ref TEXT    COLLATE BINARY
                        CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    created_at  INTEGER NOT NULL
) STRICT;
CREATE INDEX refunds_order_id ON refunds (order_id);
CREATE INDEX refunds_user_id ON refunds (user_id);

-- Codes bought to give: an order of kind `codes` makes a batch owned by its buyer, whose codes
-- are kept readable (`codes.code`) so that the order page can show them again.
ALTER TABLE code_batches ADD COLUMN order_id INTEGER;
ALTER TABLE code_batches ADD COLUMN owner_id INTEGER REFERENCES users (id) ON DELETE SET NULL;
ALTER TABLE codes ADD COLUMN code TEXT COLLATE BINARY CHECK (code IS NULL OR length(code) = 20);
CREATE INDEX code_batches_owner_id ON code_batches (owner_id);

INSERT INTO id_sequences (name, last_id) VALUES ('coupons', 0), ('coupon_uses', 0), ('refunds', 0);
