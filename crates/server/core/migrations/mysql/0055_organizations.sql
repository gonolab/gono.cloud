-- Organizations and their seats: the MySQL twin of `../sqlite/0055_organizations.sql`, which
-- explains the tables and columns. No CHECK sits on a column of a foreign key with a
-- referential action.

CREATE TABLE organizations (
    id         BIGINT      NOT NULL PRIMARY KEY,
    name       VARCHAR(64) NOT NULL,
    holder_id  BIGINT      NOT NULL,
    payer_id   BIGINT      NOT NULL,
    created_at BIGINT      NOT NULL,
    updated_at BIGINT      NOT NULL,
    UNIQUE KEY organizations_holder (holder_id),
    UNIQUE KEY organizations_payer (payer_id),
    CHECK (CHAR_LENGTH(name) BETWEEN 1 AND 64),
    FOREIGN KEY (holder_id) REFERENCES users (id),
    FOREIGN KEY (payer_id) REFERENCES users (id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('organizations', 0);

CREATE TABLE organization_members (
    org_id    BIGINT NOT NULL,
    user_id   BIGINT NOT NULL,
    joined_at BIGINT NOT NULL,
    PRIMARY KEY (org_id, user_id),
    UNIQUE KEY organization_members_user (user_id),
    FOREIGN KEY (org_id) REFERENCES organizations (id) ON DELETE CASCADE,
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE organization_invitations (
    id         BIGINT      NOT NULL PRIMARY KEY,
    org_id     BIGINT      NOT NULL,
    code       VARCHAR(32) NOT NULL,
    created_at BIGINT      NOT NULL,
    expires_at BIGINT      NOT NULL,
    used_by    BIGINT      NULL,
    used_at    BIGINT      NULL,
    UNIQUE KEY organization_invitations_code (code),
    INDEX organization_invitations_org (org_id, id),
    CHECK (LENGTH(code) BETWEEN 1 AND 32),
    CHECK (expires_at > created_at),
    FOREIGN KEY (org_id) REFERENCES organizations (id) ON DELETE CASCADE,
    FOREIGN KEY (used_by) REFERENCES users (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('organization_invitations', 0);

CREATE TABLE organization_seats (
    org_id      BIGINT      NOT NULL,
    product     VARCHAR(32) NOT NULL,
    user_id     BIGINT      NOT NULL,
    assigned_at BIGINT      NOT NULL,
    PRIMARY KEY (org_id, product, user_id),
    INDEX organization_seats_user (user_id, product),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    FOREIGN KEY (org_id, user_id) REFERENCES organization_members (org_id, user_id)
        ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
