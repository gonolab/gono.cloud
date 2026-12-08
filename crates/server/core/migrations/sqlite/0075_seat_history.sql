-- The history of organizations' seats (design D41, `crates/server/core/src/organizations.rs`).
-- `../mysql/0075_seat_history.sql` is its MySQL twin.

-- Who used which organization's entitlement to which product through a seat, from when to
-- when, and why it ended. A row opens when a seat is assigned while the organization's
-- entitlement is active, or when that entitlement is active again (renewed) for a seat still
-- assigned; it ends (`ended_at`, `reason`) when the payer or an admin takes the seat back
-- (`taken_back`), the member leaves (`left`) or is removed (`removed`), the organization has
-- fewer seats than it assigned (`reduced`), its entitlement ends (`lapsed`, the assignment
-- stays) or it is dissolved (`dissolved`). One row per member, organization and product is
-- open at a time. `tier` is the tier the seat gives, or gave last. `org_id` has no foreign
-- key and `org_name` keeps the organization's name (its latest while the row is open): the
-- history outlives a dissolved organization. The quota review reads it: file services a seat
-- gave and no longer gives start the grace period of D18 like a tier of the account's own.
-- `notice_due` is 1 while the member is still to be told by mail that the seat ended (every
-- reason but `left`). Deleting the member deletes its rows. Ids come from `id_sequences`.
CREATE TABLE organization_seat_history (
    id         INTEGER NOT NULL PRIMARY KEY,
    org_id     INTEGER NOT NULL,
    org_name   TEXT    NOT NULL CHECK (length(org_name) BETWEEN 1 AND 64),
    product    TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    tier       TEXT    NOT NULL COLLATE BINARY CHECK (length(tier) BETWEEN 1 AND 32),
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    ended_at   INTEGER,
    reason     TEXT    COLLATE BINARY
                       CHECK (reason IN ('taken_back', 'left', 'removed', 'reduced', 'lapsed',
                                         'dissolved')),
    notice_due INTEGER NOT NULL DEFAULT 0 CHECK (notice_due IN (0, 1)),
    CHECK ((ended_at IS NULL) = (reason IS NULL)),
    CHECK (ended_at IS NULL OR ended_at >= started_at),
    CHECK (notice_due = 0 OR ended_at IS NOT NULL)
) STRICT;
CREATE INDEX organization_seat_history_user ON organization_seat_history (user_id, ended_at);
CREATE INDEX organization_seat_history_seat
    ON organization_seat_history (org_id, product, user_id, ended_at);
CREATE INDEX organization_seat_history_notices
    ON organization_seat_history (notice_due, ended_at);
INSERT INTO id_sequences (name, last_id) VALUES ('organization_seat_history', 0);

-- The seats assigned before the history: open from their assignment, with the tier of the
-- organization's entitlement. The server ends those whose entitlement is no longer active.
-- Their ids count the seats in the order of their key (MySQL 5.7 has no window functions).
INSERT INTO organization_seat_history (id, org_id, org_name, product, tier, user_id, started_at)
    SELECT (SELECT COUNT(*) FROM organization_seats n
            WHERE (n.org_id, n.product, n.user_id) <= (s.org_id, s.product, s.user_id)),
           s.org_id, o.name, s.product, e.tier, s.user_id, s.assigned_at
    FROM organization_seats s
    JOIN organizations o ON o.id = s.org_id
    JOIN entitlements e ON e.user_id = o.holder_id AND e.product = s.product;
UPDATE id_sequences SET last_id = (SELECT COALESCE(MAX(id), 0) FROM organization_seat_history)
    WHERE name = 'organization_seat_history';
