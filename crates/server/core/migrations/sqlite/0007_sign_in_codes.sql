-- no-transaction
--
-- Sign-in methods of phase 5: codes that sign in to an account or sign up with an address
-- (`crates/server/core/src/sign_in_codes.rs`), and the ways accounts come to be.
-- `../mysql/0007_sign_in_codes.sql` is its MySQL twin.
--
-- `users.created_via` admits the sign-ups of every method of the phase at once: 'email' (a code
-- mailed to the address), 'phone' (a code texted to the number), 'huawei' and 'apple' (their
-- identities). SQLite cannot change a CHECK constraint, so the table is rebuilt. `users` is the
-- parent of most tables, and dropping it with foreign keys enforced would delete their rows
-- (ON DELETE CASCADE), so this migration runs outside sqlx's transaction: foreign keys are off
-- while it rebuilds, in a transaction of its own, the procedure of
-- https://www.sqlite.org/lang_altertable.html#otheralter. The tables that refer to `users` refer
-- to it by name and so to the new table once it is renamed. The script can run again after a
-- crash between its commit and sqlx's record of it.
PRAGMA foreign_keys = OFF;

BEGIN IMMEDIATE;

DROP TABLE IF EXISTS users_new;

-- `users` of migration 1, with the new CHECK of `created_via`; the comments there hold.
CREATE TABLE users_new (
    id            INTEGER PRIMARY KEY,
    username      TEXT    NOT NULL UNIQUE COLLATE BINARY,
    display_name  TEXT    NOT NULL,
    password_hash TEXT,
    enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    is_admin      INTEGER NOT NULL DEFAULT 0 CHECK (is_admin IN (0, 1)),
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    -- How the account came to be: 'cli' or 'admin', or a sign-up: with a third-party identity
    -- ('wechat', 'google', 'github', 'huawei', 'apple') or with a code sent to an address
    -- ('email', 'phone').
    created_via   TEXT    NOT NULL
                          CHECK (created_via IN ('admin', 'cli', 'wechat', 'google', 'github',
                                                 'email', 'phone', 'huawei', 'apple')),
    deleting_at   INTEGER CHECK (deleting_at IS NULL OR enabled = 0),
    email         TEXT    UNIQUE COLLATE BINARY
                          CHECK (email IS NULL OR (length(email) BETWEEN 3 AND 254
                                                   AND email = lower(email))),
    service_files  INTEGER NOT NULL DEFAULT 0 CHECK (service_files IN (0, 1)),
    service_webdav INTEGER NOT NULL DEFAULT 0 CHECK (service_webdav IN (0, 1)),
    service_s3     INTEGER NOT NULL DEFAULT 0 CHECK (service_s3 IN (0, 1)),
    service_direct INTEGER NOT NULL DEFAULT 0 CHECK (service_direct IN (0, 1)),
    service_relay  INTEGER NOT NULL DEFAULT 0 CHECK (service_relay IN (0, 1)),
    CHECK (service_relay = 0 OR service_direct = 1)
) STRICT;

INSERT INTO users_new (id, username, display_name, password_hash, enabled, is_admin,
                       created_at, updated_at, created_via, deleting_at, email, service_files,
                       service_webdav, service_s3, service_direct, service_relay)
    SELECT id, username, display_name, password_hash, enabled, is_admin, created_at,
           updated_at, created_via, deleting_at, email, service_files, service_webdav,
           service_s3, service_direct, service_relay
    FROM users;
DROP TABLE users;
ALTER TABLE users_new RENAME TO users;

-- One-time codes that sign in with an address the user receives them at, or sign up with it
-- (`gono_server_core::sign_in_codes`): mailed to an email address ('email'), or texted to a
-- phone number ('phone', a later phase). A code is for an address, not an account: whether one
-- uses the address is looked up when the code is entered. Anyone may ask for one, so a code is
-- bound to the browser that asked, as reset codes are (`email_codes`), and the limits count
-- codes per address, per client network and per server. Rows stay a day after they end, to be
-- counted. Ids from `id_sequences`.
CREATE TABLE IF NOT EXISTS sign_in_codes (
    id             INTEGER PRIMARY KEY,
    channel        TEXT    NOT NULL COLLATE BINARY CHECK (channel IN ('email', 'phone')),
    -- The address, as stored on accounts (`users.email` for 'email').
    address        TEXT    NOT NULL COLLATE BINARY CHECK (length(address) BETWEEN 3 AND 254),
    -- HMAC-SHA256 of the row's id, the channel and the code, keyed with a key derived from
    -- `two_factor.key_file`, like `email_codes.code_hash`. The code itself is never stored.
    code_hash      BLOB    NOT NULL CHECK (length(code_hash) = 32),
    -- The keyed digest of the code cookie of the browser that asked, the only browser that may
    -- try the code, and the network it asked from (`192.0.2.0/24`, `2001:db8::/64`).
    client_binding BLOB    NOT NULL CHECK (length(client_binding) = 32),
    client_net     TEXT    NOT NULL COLLATE BINARY CHECK (length(client_net) BETWEEN 1 AND 64),
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL,
    attempts       INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0)
) STRICT;

CREATE INDEX IF NOT EXISTS sign_in_codes_address ON sign_in_codes (channel, address, created_at);
CREATE INDEX IF NOT EXISTS sign_in_codes_net ON sign_in_codes (client_net, created_at);
CREATE INDEX IF NOT EXISTS sign_in_codes_created_at ON sign_in_codes (created_at);

INSERT OR IGNORE INTO id_sequences (name, last_id) VALUES ('sign_in_codes', 0);

COMMIT;

PRAGMA foreign_keys = ON;
