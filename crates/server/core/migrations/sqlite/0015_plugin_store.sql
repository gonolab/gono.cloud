-- The key-value store of plugins (`crates/server/core/src/plugin_store.rs`, the `store` import
-- of `wit/imports.wit`). `../mysql/0015_plugin_store.sql` is its MySQL twin.
--
-- Each plugin has its own keys: `owner` is `payment:<channel>` or `product:<slug>`, so a
-- channel and a product of the same name stay apart. Keys and values are the plugin's: keys
-- are UTF-8 text of 1 to 255 bytes, compared byte for byte; values are at most 64 KiB; a
-- plugin holds at most 10 000 keys that have not expired (all checked by the code). Expired
-- keys read as missing and are deleted by the janitor. The rows of a plugin stay when it is
-- removed from the configuration, so that adding it again finds them.
CREATE TABLE plugin_store (
    owner      TEXT    NOT NULL COLLATE BINARY CHECK (length(owner) BETWEEN 1 AND 64),
    -- The key.
    name       TEXT    NOT NULL COLLATE BINARY CHECK (length(CAST(name AS BLOB)) BETWEEN 1 AND 255),
    value      BLOB    NOT NULL CHECK (length(value) <= 65536),
    -- UNIX seconds from which the key reads as missing; NULL: never.
    expires_at INTEGER,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (owner, name)
) STRICT;

CREATE INDEX plugin_store_expires_at ON plugin_store (expires_at) WHERE expires_at IS NOT NULL;
