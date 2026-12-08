-- The events of product plugins and the leases of periodic jobs (`crates/server/core/src/events.rs`,
-- `leases.rs`). `../mysql/0030_product_events.sql` is its MySQL twin.

-- The products whose plugin takes events (`on-event`), as the server that loaded the plugins
-- last wrote them. Only these products get events: the outbox stays empty for the others.
CREATE TABLE event_listeners (
    product TEXT    NOT NULL PRIMARY KEY COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    since   INTEGER NOT NULL
) STRICT;

-- The outbox of product events (`wit/product.wit`, interface `events`): written in the same
-- transaction as the change they tell of, delivered to the product's plugin by the janitor, in
-- the order of `id` per product and account, at least once. `user_id` has no foreign key:
-- `account.deleted` outlives the account. `kind` is the event's kind (`order.paid`, ...),
-- `payload` its facts as JSON, `at` when it happened. A delivered event is deleted; one that
-- failed is tried again at `next_at` (`attempts` so far, `last_error` the latest failure), and
-- is `dead` once it failed for 7 days, until an admin retries it. `holder` and
-- `claimed_until` claim it for one instance while it is delivered. Ids come from
-- `id_sequences`.
CREATE TABLE plugin_events (
    id            INTEGER NOT NULL PRIMARY KEY,
    product       TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    user_id       INTEGER NOT NULL,
    kind          TEXT    NOT NULL COLLATE BINARY CHECK (length(kind) BETWEEN 1 AND 32),
    payload       TEXT    NOT NULL CHECK (length(payload) <= 4096),
    at            INTEGER NOT NULL,
    state         TEXT    NOT NULL DEFAULT 'pending' COLLATE BINARY
                          CHECK (state IN ('pending', 'dead')),
    attempts      INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_at       INTEGER NOT NULL,
    last_error    TEXT    CHECK (last_error IS NULL OR length(last_error) <= 1024),
    holder        TEXT    COLLATE BINARY CHECK (holder IS NULL OR length(holder) <= 64),
    claimed_until INTEGER
) STRICT;
CREATE INDEX plugin_events_due ON plugin_events (state, next_at);
CREATE INDEX plugin_events_account ON plugin_events (product, user_id, id);
INSERT INTO id_sequences (name, last_id) VALUES ('plugin_events', 0);

-- The leases of periodic jobs (the janitor's passes, reminders, events, payment queries): an
-- instance runs a job only while it holds its lease, claimed with a conditional UPDATE, so
-- that several instances can run the janitor and each job runs once at a time.
CREATE TABLE job_leases (
    job    TEXT    NOT NULL PRIMARY KEY COLLATE BINARY CHECK (length(job) BETWEEN 1 AND 64),
    holder TEXT    NOT NULL COLLATE BINARY CHECK (length(holder) <= 64),
    until  INTEGER NOT NULL
) STRICT;

-- The `paid_until` an `entitlement.ending` and an `entitlement.lapsed` event were queued for,
-- so that each end is told once; a later `paid_until` is told again.
ALTER TABLE entitlements ADD COLUMN ending_noted INTEGER;
ALTER TABLE entitlements ADD COLUMN lapse_noted INTEGER;
