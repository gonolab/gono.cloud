-- Subscription messages of the WeChat mini program: the MySQL twin of
-- `../sqlite/0002_mp_messages.sql`, which explains the tables.

CREATE TABLE mp_subscriptions (
    identity_id BIGINT         NOT NULL,
    message     VARCHAR(32)    NOT NULL,
    template_id VARBINARY(128) NOT NULL,
    remaining   BIGINT         NOT NULL,
    updated_at  BIGINT         NOT NULL,
    CHECK (message IN ('device_added', 'device_revoked', 'services_enabled')),
    CHECK (LENGTH(template_id) BETWEEN 1 AND 128),
    CHECK (remaining > 0),
    PRIMARY KEY (identity_id, message),
    FOREIGN KEY (identity_id) REFERENCES external_identities (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE mp_messages (
    id          BIGINT         NOT NULL PRIMARY KEY,
    identity_id BIGINT         NOT NULL,
    message     VARCHAR(32)    NOT NULL,
    template_id VARBINARY(128) NOT NULL,
    body        MEDIUMTEXT     NOT NULL,
    created_at  BIGINT         NOT NULL,
    CHECK (message IN ('device_added', 'device_revoked', 'services_enabled')),
    CHECK (LENGTH(template_id) BETWEEN 1 AND 128),
    INDEX mp_messages_identity_id (identity_id),
    INDEX mp_messages_created_at (created_at),
    FOREIGN KEY (identity_id) REFERENCES external_identities (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO id_sequences (name, last_id) VALUES ('mp_messages', 0);
