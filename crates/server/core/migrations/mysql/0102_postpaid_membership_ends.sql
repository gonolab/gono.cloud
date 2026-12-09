-- When a member's metered usage of a product stopped being paid by a postpaid organization: the
-- MySQL twin of `../sqlite/0102_postpaid_membership_ends.sql`, which explains the table. No
-- CHECK sits on a column of a foreign key with a referential action.

CREATE TABLE postpaid_membership_ends (
    user_id  BIGINT      NOT NULL,
    product  VARCHAR(32) NOT NULL,
    org_id   BIGINT      NOT NULL,
    ended_at BIGINT      NOT NULL,
    PRIMARY KEY (user_id, product),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
