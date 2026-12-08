-- The history of organizations' seats: the MySQL twin of `../sqlite/0075_seat_history.sql`,
-- which explains the table and its columns. No CHECK sits on a column of a foreign key with a
-- referential action.

CREATE TABLE organization_seat_history (
    id         BIGINT      NOT NULL PRIMARY KEY,
    org_id     BIGINT      NOT NULL,
    org_name   VARCHAR(64) NOT NULL,
    product    VARCHAR(32) NOT NULL,
    tier       VARCHAR(32) NOT NULL,
    user_id    BIGINT      NOT NULL,
    started_at BIGINT      NOT NULL,
    ended_at   BIGINT      NULL,
    reason     VARCHAR(16) NULL,
    notice_due TINYINT     NOT NULL DEFAULT 0,
    INDEX organization_seat_history_user (user_id, ended_at),
    INDEX organization_seat_history_seat (org_id, product, user_id, ended_at),
    INDEX organization_seat_history_notices (notice_due, ended_at),
    CHECK (CHAR_LENGTH(org_name) BETWEEN 1 AND 64),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(tier) BETWEEN 1 AND 32),
    CHECK (reason IN ('taken_back', 'left', 'removed', 'reduced', 'lapsed', 'dissolved')),
    CHECK (notice_due IN (0, 1)),
    CHECK ((ended_at IS NULL) = (reason IS NULL)),
    CHECK (ended_at IS NULL OR ended_at >= started_at),
    CHECK (notice_due = 0 OR ended_at IS NOT NULL),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('organization_seat_history', 0);

INSERT INTO organization_seat_history (id, org_id, org_name, product, tier, user_id, started_at)
    SELECT (SELECT COUNT(*) FROM organization_seats n
            WHERE (n.org_id, n.product, n.user_id) <= (s.org_id, s.product, s.user_id)),
           s.org_id, o.name, s.product, e.tier, s.user_id, s.assigned_at
    FROM organization_seats s
    JOIN organizations o ON o.id = s.org_id
    JOIN entitlements e ON e.user_id = o.holder_id AND e.product = s.product;
UPDATE id_sequences SET last_id = (SELECT COALESCE(MAX(id), 0) FROM organization_seat_history)
    WHERE name = 'organization_seat_history';
