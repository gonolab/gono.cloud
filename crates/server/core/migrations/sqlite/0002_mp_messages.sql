-- Subscription messages of the WeChat mini program (docs/wechat-miniprogram.md, "Subscription
-- messages"). `../mysql/0002_mp_messages.sql` is its MySQL twin.
--
-- A one-time subscription lets the server send its WeChat user one message of one template.
-- WeChat does not say how many a user has left, so the server counts the acceptances the mini
-- program reports, and each message it queues takes one.

-- The sends a WeChat identity of the mini program accepted, per message: `device_added`,
-- `device_revoked`, `services_enabled`. `template_id` is the template the user accepted; when
-- the configuration names another one for the message, the row counts for nothing and the next
-- acceptance replaces it. A row whose last send was taken is deleted. Unbinding the identity
-- removes its rows (the cascade).
CREATE TABLE mp_subscriptions (
    identity_id INTEGER NOT NULL REFERENCES external_identities (id) ON DELETE CASCADE,
    message     TEXT    NOT NULL COLLATE BINARY
                        CHECK (message IN ('device_added', 'device_revoked', 'services_enabled')),
    template_id TEXT    NOT NULL COLLATE BINARY CHECK (length(template_id) BETWEEN 1 AND 128),
    remaining   INTEGER NOT NULL CHECK (remaining > 0),
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (identity_id, message)
) STRICT;

-- Messages queued for the mini program's users, each with the send it took from
-- `mp_subscriptions`. The changes that queue them write them in their own transaction, also in
-- the `gono-cloud` CLI; the server sends them and deletes them, and drops the ones it could not
-- send within an hour. Ids come from `id_sequences`.
CREATE TABLE mp_messages (
    id          INTEGER PRIMARY KEY,
    identity_id INTEGER NOT NULL REFERENCES external_identities (id) ON DELETE CASCADE,
    message     TEXT    NOT NULL COLLATE BINARY
                        CHECK (message IN ('device_added', 'device_revoked', 'services_enabled')),
    template_id TEXT    NOT NULL COLLATE BINARY CHECK (length(template_id) BETWEEN 1 AND 128),
    -- What the message says, as a JSON object: device names, platforms, services, times. The
    -- server turns it into the template's keywords when it sends it.
    body        TEXT    NOT NULL,
    created_at  INTEGER NOT NULL
) STRICT;

CREATE INDEX mp_messages_identity_id ON mp_messages (identity_id);
CREATE INDEX mp_messages_created_at ON mp_messages (created_at);

INSERT INTO id_sequences (name, last_id) VALUES ('mp_messages', 0);
