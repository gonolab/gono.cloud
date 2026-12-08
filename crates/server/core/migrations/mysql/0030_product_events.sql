-- The events of product plugins and the leases of periodic jobs: the MySQL twin of
-- `../sqlite/0030_product_events.sql`, which explains the tables and columns.

CREATE TABLE event_listeners (
    product VARCHAR(32) NOT NULL PRIMARY KEY,
    since   BIGINT      NOT NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE plugin_events (
    id            BIGINT        NOT NULL PRIMARY KEY,
    product       VARCHAR(32)   NOT NULL,
    user_id       BIGINT        NOT NULL,
    kind          VARCHAR(32)   NOT NULL,
    payload       VARCHAR(4096) NOT NULL,
    at            BIGINT        NOT NULL,
    state         VARCHAR(16)   NOT NULL DEFAULT 'pending',
    attempts      INT           NOT NULL DEFAULT 0,
    next_at       BIGINT        NOT NULL,
    last_error    VARCHAR(1024) NULL,
    holder        VARCHAR(64)   NULL,
    claimed_until BIGINT        NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(kind) BETWEEN 1 AND 32),
    CHECK (state IN ('pending', 'dead')),
    CHECK (attempts >= 0),
    INDEX plugin_events_due (state, next_at),
    INDEX plugin_events_account (product, user_id, id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO id_sequences (name, last_id) VALUES ('plugin_events', 0);

CREATE TABLE job_leases (
    job    VARCHAR(64) NOT NULL PRIMARY KEY,
    holder VARCHAR(64) NOT NULL,
    until  BIGINT      NOT NULL,
    CHECK (LENGTH(job) BETWEEN 1 AND 64)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

ALTER TABLE entitlements
    ADD COLUMN ending_noted BIGINT NULL,
    ADD COLUMN lapse_noted  BIGINT NULL;
