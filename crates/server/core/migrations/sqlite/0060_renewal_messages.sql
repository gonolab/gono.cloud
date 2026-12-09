-- Subscription messages of auto-renewal (docs/wechat-miniprogram.md, "Subscription messages"):
-- `renewal_reminder`, `renewal_charged`, `renewal_failed`, `renewal_price`, `renewal_ended` and
-- `renewal_changed` join the messages of migration 2. `../mysql/0060_renewal_messages.sql` is its MySQL twin.
--
-- SQLite cannot change a CHECK constraint, so `mp_subscriptions` and `mp_messages` are rebuilt
-- with the longer list, as migration 2 made them otherwise. No table refers to them, so the
-- rebuild runs in sqlx's transaction with foreign keys on.

CREATE TABLE mp_subscriptions_new (
    identity_id INTEGER NOT NULL REFERENCES external_identities (id) ON DELETE CASCADE,
    message     TEXT    NOT NULL COLLATE BINARY
                        CHECK (message IN ('device_added', 'device_revoked', 'services_enabled',
                                           'renewal_reminder', 'renewal_charged',
                                           'renewal_failed', 'renewal_price', 'renewal_ended',
                                           'renewal_changed')),
    template_id TEXT    NOT NULL COLLATE BINARY CHECK (length(template_id) BETWEEN 1 AND 128),
    remaining   INTEGER NOT NULL CHECK (remaining > 0),
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (identity_id, message)
) STRICT;
INSERT INTO mp_subscriptions_new (identity_id, message, template_id, remaining, updated_at)
    SELECT identity_id, message, template_id, remaining, updated_at FROM mp_subscriptions;
DROP TABLE mp_subscriptions;
ALTER TABLE mp_subscriptions_new RENAME TO mp_subscriptions;

CREATE TABLE mp_messages_new (
    id          INTEGER PRIMARY KEY,
    identity_id INTEGER NOT NULL REFERENCES external_identities (id) ON DELETE CASCADE,
    message     TEXT    NOT NULL COLLATE BINARY
                        CHECK (message IN ('device_added', 'device_revoked', 'services_enabled',
                                           'renewal_reminder', 'renewal_charged',
                                           'renewal_failed', 'renewal_price', 'renewal_ended',
                                           'renewal_changed')),
    template_id TEXT    NOT NULL COLLATE BINARY CHECK (length(template_id) BETWEEN 1 AND 128),
    -- What the message says, as a JSON object; see migration 2.
    body        TEXT    NOT NULL,
    created_at  INTEGER NOT NULL
) STRICT;
INSERT INTO mp_messages_new (id, identity_id, message, template_id, body, created_at)
    SELECT id, identity_id, message, template_id, body, created_at FROM mp_messages;
DROP TABLE mp_messages;
ALTER TABLE mp_messages_new RENAME TO mp_messages;

CREATE INDEX mp_messages_identity_id ON mp_messages (identity_id);
CREATE INDEX mp_messages_created_at ON mp_messages (created_at);
