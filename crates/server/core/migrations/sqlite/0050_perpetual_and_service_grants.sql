-- Perpetual licences (template T2) and service grants (template T3)
-- (`crates/server/core/src/entitlements.rs`, `service_grants.rs`).
-- `../mysql/0050_perpetual_and_service_grants.sql` is its MySQL twin.

-- A grant of a perpetual plan (`kind = "perpetual"`): its account keeps the plan's tier for
-- good, and the grant's time on the time line is the update period it bought.
ALTER TABLE entitlement_grants ADD COLUMN perpetual INTEGER NOT NULL DEFAULT 0
    CHECK (perpetual IN (0, 1));

-- The perpetual licence an entitlement holds: the tier and plan of its perpetual grant of the
-- highest rank that no full refund took back (the latest of that rank), or NULL for none. Kept
-- with the time line, as `plan` and `tier` are. `services_at` is when the services the
-- entitlement grants (`service_grants`) change next, by the time line: the end of the period
-- that runs, or NULL when no change lies ahead.
ALTER TABLE entitlements ADD COLUMN perpetual_tier TEXT COLLATE BINARY
    CHECK (perpetual_tier IS NULL OR length(perpetual_tier) BETWEEN 1 AND 32);
ALTER TABLE entitlements ADD COLUMN perpetual_plan TEXT COLLATE BINARY
    CHECK (perpetual_plan IS NULL OR length(perpetual_plan) BETWEEN 1 AND 32);
ALTER TABLE entitlements ADD COLUMN services_at INTEGER;
CREATE INDEX entitlements_services_at ON entitlements (services_at);

-- The services entitlements grant now: one row per account, service and product while a period
-- of a tier whose services (or its product's) include the service runs on the product's time
-- line. A grant of the relay grants direct connections too. `ends_at` is when the stretch of
-- periods that grant it ends, `tier` the tier that runs. Rows are rewritten with the time line
-- and when `entitlements.services_at` passes; every service check reads them next to the
-- account's own switches (`services.rs`).
CREATE TABLE service_grants (
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    service TEXT    NOT NULL COLLATE BINARY
                    CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay')),
    product TEXT    NOT NULL COLLATE BINARY,
    tier    TEXT    NOT NULL COLLATE BINARY CHECK (length(tier) BETWEEN 1 AND 32),
    ends_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, service, product),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;
CREATE INDEX service_grants_product ON service_grants (user_id, product);
