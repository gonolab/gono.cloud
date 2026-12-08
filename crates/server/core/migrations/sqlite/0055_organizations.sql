-- Organizations and their seats (template T6, `crates/server/core/src/organizations.rs`).
-- `../mysql/0055_organizations.sql` is its MySQL twin.

-- An organization: a name, the account that pays for it (`payer_id`) and the account that
-- holds what it buys (`holder_id`): an account of its own that cannot sign in (disabled, no
-- password, no identity), under whose id the commerce engine keeps the organization's
-- entitlements, orders, billing account and bills like any account's. Neither reference has a
-- referential action: an account that pays for an organization cannot be deleted (D19), and a
-- holder goes only with its organization (`organizations::dissolve`). An account pays for one
-- organization at most. Ids come from `id_sequences`.
CREATE TABLE organizations (
    id         INTEGER NOT NULL PRIMARY KEY,
    name       TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    holder_id  INTEGER NOT NULL UNIQUE REFERENCES users (id),
    payer_id   INTEGER NOT NULL UNIQUE REFERENCES users (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
INSERT INTO id_sequences (name, last_id) VALUES ('organizations', 0);

-- The members of each organization, its payer included: accounts that accepted an invitation
-- (or that an admin made its payer). An account belongs to one organization at most; deleting
-- it, or its organization, removes the row.
CREATE TABLE organization_members (
    org_id    INTEGER NOT NULL REFERENCES organizations (id) ON DELETE CASCADE,
    user_id   INTEGER NOT NULL UNIQUE REFERENCES users (id) ON DELETE CASCADE,
    joined_at INTEGER NOT NULL,
    PRIMARY KEY (org_id, user_id)
) STRICT;

-- Invitations to join an organization: a code (and the link that carries it) for one account,
-- valid until `expires_at` and once (`used_by`, `used_at`). The payer sees and withdraws them
-- (deleting the row), so the code is kept in clear, like gift codes.
CREATE TABLE organization_invitations (
    id         INTEGER NOT NULL PRIMARY KEY,
    org_id     INTEGER NOT NULL REFERENCES organizations (id) ON DELETE CASCADE,
    code       TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(code) BETWEEN 1 AND 32),
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_by    INTEGER REFERENCES users (id) ON DELETE SET NULL,
    used_at    INTEGER,
    CHECK (expires_at > created_at)
) STRICT;
CREATE INDEX organization_invitations_org ON organization_invitations (org_id, id);
INSERT INTO id_sequences (name, last_id) VALUES ('organization_invitations', 0);

-- The seats the payer assigned: member `user_id` uses the organization's entitlement to
-- `product` (the holder's) as if it held it. A member leaving takes its seats with it.
CREATE TABLE organization_seats (
    org_id      INTEGER NOT NULL,
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    user_id     INTEGER NOT NULL,
    assigned_at INTEGER NOT NULL,
    PRIMARY KEY (org_id, product, user_id),
    FOREIGN KEY (org_id, user_id) REFERENCES organization_members (org_id, user_id)
        ON DELETE CASCADE
) STRICT;
CREATE INDEX organization_seats_user ON organization_seats (user_id, product);
