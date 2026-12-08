-- Metered usage, prepaid credits and postpaid bills: the MySQL twin of
-- `../sqlite/0045_metering.sql`, which explains the tables and columns. `open`, `hour` and
-- `instance` are keywords of MySQL but not reserved ones.

CREATE TABLE usage_counters (
    user_id  BIGINT      NOT NULL,
    meter    VARCHAR(16) NOT NULL,
    hour     BIGINT      NOT NULL,
    instance VARCHAR(64) NOT NULL,
    amount   BIGINT      NOT NULL DEFAULT 0,
    charged  BIGINT      NOT NULL DEFAULT 0,
    open     INT         NOT NULL DEFAULT 1,
    PRIMARY KEY (user_id, meter, hour, instance),
    CHECK (meter IN ('relay_bytes', 'download_bytes', 'storage_gb_days', 'requests')),
    CHECK (LENGTH(instance) BETWEEN 1 AND 64),
    CHECK (amount >= 0),
    CHECK (charged >= 0 AND charged <= amount),
    CHECK (open IN (0, 1)),
    INDEX usage_counters_open (open, hour),
    INDEX usage_counters_hour (hour),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE billing_accounts (
    user_id         BIGINT      NOT NULL PRIMARY KEY,
    currency        CHAR(3)     NOT NULL,
    balance         BIGINT      NOT NULL DEFAULT 0,
    postpaid        INT         NOT NULL DEFAULT 0,
    cap             BIGINT      NULL,
    limited_since   BIGINT      NULL,
    limited_reason  VARCHAR(16) NULL,
    limited_noticed BIGINT      NULL,
    low_since       BIGINT      NULL,
    low_noticed     BIGINT      NULL,
    created_at      BIGINT      NOT NULL,
    updated_at      BIGINT      NOT NULL,
    CHECK (LENGTH(currency) = 3),
    CHECK (postpaid IN (0, 1)),
    CHECK (cap IS NULL OR cap > 0),
    CHECK (limited_reason IS NULL OR limited_reason IN ('credits', 'overdue', 'cap')),
    CHECK ((limited_since IS NULL) = (limited_reason IS NULL)),
    INDEX billing_accounts_limited (limited_since),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE credit_entries (
    id        BIGINT       NOT NULL PRIMARY KEY,
    user_id   BIGINT       NOT NULL,
    kind      VARCHAR(16)  NOT NULL,
    amount    BIGINT       NOT NULL,
    currency  CHAR(3)      NOT NULL,
    balance   BIGINT       NOT NULL,
    order_id  BIGINT       NULL,
    hour_from BIGINT       NULL,
    hour_to   BIGINT       NULL,
    note      VARCHAR(200) NULL,
    at        BIGINT       NOT NULL,
    CHECK (kind IN ('top_up', 'usage', 'adjustment', 'refund', 'forfeit')),
    CHECK (LENGTH(currency) = 3),
    INDEX credit_entries_user (user_id, id),
    INDEX credit_entries_at (at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('credit_entries', 0);

CREATE TABLE bills (
    id           BIGINT      NOT NULL PRIMARY KEY,
    number       VARCHAR(32) NOT NULL,
    user_id      BIGINT      NOT NULL,
    currency     CHAR(3)     NOT NULL,
    period_start BIGINT      NOT NULL,
    period_end   BIGINT      NOT NULL,
    amount       BIGINT      NOT NULL DEFAULT 0,
    forgiven     BIGINT      NOT NULL DEFAULT 0,
    state        VARCHAR(16) NOT NULL DEFAULT 'open',
    issued_at    BIGINT      NULL,
    due_at       BIGINT      NULL,
    overdue_at   BIGINT      NULL,
    paid_at      BIGINT      NULL,
    order_id     BIGINT      NULL,
    noticed      VARCHAR(16) NULL,
    created_at   BIGINT      NOT NULL,
    updated_at   BIGINT      NOT NULL,
    UNIQUE KEY bills_number (number),
    UNIQUE KEY bills_period (user_id, period_start),
    CHECK (LENGTH(number) BETWEEN 1 AND 32),
    CHECK (LENGTH(currency) = 3),
    CHECK (amount >= 0),
    CHECK (forgiven >= 0),
    CHECK (state IN ('open', 'issued', 'overdue', 'paid', 'void')),
    CHECK (noticed IS NULL OR noticed IN ('issued', 'due', 'overdue')),
    INDEX bills_state (state, period_end)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('bills', 0);

CREATE TABLE usage_charges (
    id        BIGINT      NOT NULL PRIMARY KEY,
    user_id   BIGINT      NOT NULL,
    meter     VARCHAR(16) NOT NULL,
    hour_from BIGINT      NOT NULL,
    hour_to   BIGINT      NOT NULL,
    used      BIGINT      NOT NULL,
    included  BIGINT      NOT NULL DEFAULT 0,
    amount    BIGINT      NOT NULL,
    currency  CHAR(3)     NOT NULL,
    carry     BIGINT      NOT NULL DEFAULT 0,
    entry_id  BIGINT      NULL,
    bill_id   BIGINT      NULL,
    at        BIGINT      NOT NULL,
    CHECK (meter IN ('relay_bytes', 'download_bytes', 'storage_gb_days', 'requests')),
    CHECK (used >= 0),
    CHECK (included >= 0),
    CHECK (amount >= 0),
    CHECK (LENGTH(currency) = 3),
    CHECK (carry >= 0),
    INDEX usage_charges_user (user_id, meter, hour_from),
    INDEX usage_charges_bill (bill_id),
    INDEX usage_charges_at (at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('usage_charges', 0);

CREATE TABLE metered_services (
    service VARCHAR(16) NOT NULL PRIMARY KEY,
    CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- `storage_usage` (0035) built again with the reason 'unfunded': a CHECK without a name cannot
-- be dropped on every MySQL version.
CREATE TABLE storage_usage_next (
    user_id     BIGINT      NOT NULL PRIMARY KEY,
    file_bytes  BIGINT      NOT NULL DEFAULT 0,
    own_quota   BIGINT      NULL,
    over_since  BIGINT      NULL,
    over_reason VARCHAR(16) NULL,
    noticed_day INT         NULL,
    CHECK (file_bytes >= 0),
    CHECK (own_quota IS NULL OR own_quota >= 0),
    CHECK (over_reason IS NULL OR over_reason IN ('quota', 'service', 'unfunded')),
    CHECK (noticed_day IS NULL OR noticed_day >= 0),
    CHECK ((over_since IS NULL) = (over_reason IS NULL)),
    INDEX storage_usage_over (over_since),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO storage_usage_next (user_id, file_bytes, own_quota, over_since, over_reason,
                                noticed_day)
    SELECT user_id, file_bytes, own_quota, over_since, over_reason, noticed_day
    FROM storage_usage;
DROP TABLE storage_usage;
RENAME TABLE storage_usage_next TO storage_usage;
