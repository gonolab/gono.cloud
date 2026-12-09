-- When a member's metered usage of a product stopped being paid by an organization that pays
-- it afterwards (`crates/server/core/src/organizations.rs`): the member left or was removed,
-- the organization was dissolved, or it stopped being postpaid for the product. The quota
-- review (`quota.rs`, `closed_services`) reads it: file services that organization's metering
-- opened and nothing opens now start the grace period of D18, as when a seat ends (D41). One
-- row per account and product, the latest end; `org_id` is the organization's then, which may
-- be gone. `../mysql/0102_postpaid_membership_ends.sql` is its MySQL twin.

CREATE TABLE postpaid_membership_ends (
    user_id  INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product  TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    org_id   INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, product)
) STRICT;
