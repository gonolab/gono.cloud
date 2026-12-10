-- Schema of Gono Cloud 4.0.0 on SQLite.
--
-- 4.0.0 started the schema anew: this file creates all of it, and a 4.0.0 server is installed
-- fresh, never on a database of an earlier release. `../mysql/0001_initial.sql` is its MySQL
-- twin: the same tables, columns, keys and cascades in MySQL's dialect. Every change is made to
-- both, and the tests run on both backends. The comments here explain the schema; the MySQL
-- file explains only where MySQL differs.
--
-- Rules that apply to these files and every later migration:
--
-- 1. From 4.0.0 on, migrations are append-only: a published migration is never edited,
--    reformatted or renamed (sqlx refuses a database whose applied migrations changed). A
--    schema change goes into a new, higher-numbered file in both directories, and
--    `crates/server/core/tests/migrations.rs` pins the checksum of every published migration.
--
-- 2. `rel_path` columns use BINARY collation (spelled out explicitly below; MySQL stores them
--    as VARBINARY). Paths compare byte-for-byte; `Foo` and `foo` are different files.
--
-- 3. Subtree ("prefix") queries use a half-open range, never LIKE:
--
--        rel_path >= 'a/' AND rel_path < 'a0'
--
--    '0' is the byte after '/'. LIKE treats '_' and '%' in file names as wildcards and is
--    case-insensitive for ASCII in SQLite, so it matches unrelated rows.
--
-- 4. Ids that must never be handed out again (see `users` below) come from `id_sequences`:
--    the inserting transaction allocates them with `gono_server_core::db::next_id` and names
--    them in the INSERT. There is no AUTOINCREMENT, because MySQL could not match it: MySQL
--    5.7 sets its AUTO_INCREMENT counter back to the highest id plus one when it restarts.
--
-- Conventions:
--
-- - `rel_path` is relative to the owner's root: no leading or trailing slash, '' for the root.
--   Paths have at most 4096 bytes (`gono_server_core::path::MAX_PATH_BYTES`, checked before
--   they are stored), the size of MySQL's path columns.
-- - Timestamps named `*_at` are UNIX seconds (UTC). `mtime_ns` is UNIX nanoseconds.
-- - Booleans are INTEGER 0/1 with a CHECK constraint.
-- - Secrets (app passwords, session cookies, Login Flow tokens, recovery codes) are stored only
--   as SHA-256 digests (32-byte BLOBs). They are high-entropy random tokens, so a fast hash is
--   enough and lookups are a single indexed equality match. The exceptions are secrets the
--   server must read back, TOTP secrets and S3 secret keys (an S3 signature is an HMAC keyed
--   with the secret): they are sealed with the key file of `two_factor.key_file`
--   (`gono_server_core::sealing`), so a copy of the database alone gives none of them away.
-- - A product is named by its slug, `[a-z0-9-]{1,32}`, one the server knows
--   (`crates/server/core/src/products.rs`); its plans and tiers by their IDs in its
--   configuration (`[products.<slug>]`), also `[a-z0-9-]{1,32}`.
-- - Amounts of money are integers in the currency's minor unit (fen, cents), next to the
--   currency's ISO 4217 code.
-- - Tables are STRICT so SQLite enforces the declared column types.

-- ---------------------------------------------------------------------------------------------
-- Ids and settings

-- The last id handed out for each table whose ids are never reused (rule 4). Written only by
-- `gono_server_core::db::next_id`, inside the write transaction that inserts the row, so a
-- rolled back insert also gives its id back.
CREATE TABLE id_sequences (
    name    TEXT    NOT NULL PRIMARY KEY COLLATE BINARY,
    last_id INTEGER NOT NULL CHECK (last_id >= 0)
) STRICT;

INSERT INTO id_sequences (name, last_id) VALUES
    ('app_passwords', 0),
    ('audit_log', 0),
    ('bills', 0),
    ('change_log', 0),
    ('code_batches', 0),
    ('coupon_uses', 0),
    ('coupons', 0),
    ('credit_entries', 0),
    ('device_events', 0),
    ('devices', 0),
    ('email_codes', 0),
    ('entitlement_grants', 0),
    ('external_identities', 0),
    ('files', 0),
    ('login_flows', 0),
    ('mp_messages', 0),
    ('mp_sessions', 0),
    ('orders', 0),
    ('organization_invitations', 0),
    ('organization_seat_history', 0),
    ('organizations', 0),
    ('payment_mandates', 0),
    ('payment_receipts', 0),
    ('payment_refunds', 0),
    ('pending_identities', 0),
    ('plugin_events', 0),
    ('refunds', 0),
    ('s3_buckets', 0),
    ('sign_in_codes', 0),
    ('usage_charges', 0),
    ('users', 0),
    ('web_sessions', 0),
    ('wechat_bind_tickets', 0),
    ('wechat_sign_in_tickets', 0);

-- Server-wide settings that are generated once and must stay stable for the lifetime of the
-- installation.
CREATE TABLE settings (
    name  TEXT NOT NULL PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

-- Instance id in the Nextcloud format: "oc" followed by ten lowercase characters. It is the
-- suffix of every `oc:id` (`<zero-padded file id><instance id>`), which clients use to tell
-- files of different servers apart.
INSERT INTO settings (name, value) VALUES ('instance_id', 'oc' || lower(hex(randomblob(5))));

-- ---------------------------------------------------------------------------------------------
-- Accounts and their credentials

-- Accounts. Users authenticate devices with app passwords; the web login password below and
-- the third-party identities of `external_identities` are used only for the server's HTML
-- pages (sign-in, Login Flow v2, the file and admin UIs). Ids of accounts, credentials,
-- sessions, sign-ins and devices come from `id_sequences` (rule 4): in-memory state keyed by
-- them (the control channel, pending sign-ins, the "shown once" pages) must never carry over to
-- a newer row that reuses a deleted one's id.
CREATE TABLE users (
    id            INTEGER PRIMARY KEY,
    -- Validated by `gono_server_core::Username`: lowercase ASCII, appears verbatim in DAV URLs.
    username      TEXT    NOT NULL UNIQUE COLLATE BINARY,
    display_name  TEXT    NOT NULL,
    -- Argon2id PHC string of the web login password; NULL for an account without one, which
    -- signs in with its third-party identities only. Such an account keeps at least one
    -- identity (`gono_server_core::identities`).
    password_hash TEXT,
    enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    is_admin      INTEGER NOT NULL DEFAULT 0 CHECK (is_admin IN (0, 1)),
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    -- How the account came to be: 'cli' (the command line, the first admin's `init` included)
    -- or 'admin' (the admin UI), or a sign-up: with a third-party identity ('wechat', 'google',
    -- 'github', 'huawei', 'apple') or with a code sent to an address ('email', 'phone';
    -- `sign_in_codes`).
    created_via   TEXT    NOT NULL
                          CHECK (created_via IN ('admin', 'cli', 'wechat', 'google', 'github',
                                                 'email', 'phone', 'huawei', 'apple')),
    -- When the server deletes the account, which asked for its deletion; NULL otherwise. Only
    -- accounts without a web login password ask for it themselves, and the account stays
    -- disabled until then or until the request is undone.
    deleting_at   INTEGER CHECK (deleting_at IS NULL OR enabled = 0),
    -- The account's email address (`gono_server_core::email`): NULL, or an address its user
    -- proved to receive mail at by entering a code sent there. Lets a forgotten web login
    -- password be reset by mail. Stored lower-cased (ASCII only), so that Alice@Example.com and
    -- alice@example.com are one address; an address belongs to one account at most.
    email         TEXT    UNIQUE COLLATE BINARY
                          CHECK (email IS NULL OR (length(email) BETWEEN 3 AND 254
                                                   AND email = lower(email))),
    -- The services the account may use (`gono_server_core::services`), all off until an admin
    -- turns them on: the web file UI, WebDAV and the rest of the Nextcloud surface, the S3 API,
    -- remote access for devices with the relay at the limited rate ("direct"), and the relay at
    -- the full rate, which needs direct. Entitlements (`service_grants`) and metered usage
    -- (`metered_services`) grant services too.
    service_files  INTEGER NOT NULL DEFAULT 0 CHECK (service_files IN (0, 1)),
    service_webdav INTEGER NOT NULL DEFAULT 0 CHECK (service_webdav IN (0, 1)),
    service_s3     INTEGER NOT NULL DEFAULT 0 CHECK (service_s3 IN (0, 1)),
    service_direct INTEGER NOT NULL DEFAULT 0 CHECK (service_direct IN (0, 1)),
    service_relay  INTEGER NOT NULL DEFAULT 0 CHECK (service_relay IN (0, 1)),
    CHECK (service_relay = 0 OR service_direct = 1)
) STRICT;

-- Per-device credentials, minted by Login Flow v2, device registration, the CLI or the web
-- admin UI, and S3 access keys, minted by the CLI, the account page or the web admin UI.
-- A credential of one kind never works as the other: S3 keys never pass HTTP Basic, and app
-- passwords never sign S3 requests.
CREATE TABLE app_passwords (
    id            INTEGER PRIMARY KEY,
    user_id       INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- 'dav': an app password for HTTP Basic (WebDAV, OCS, notify_push), with scopes in
    -- app_password_scopes. 's3': an S3 access key, with grants in s3_key_grants.
    kind          TEXT    NOT NULL DEFAULT 'dav' CHECK (kind IN ('dav', 's3')),
    -- SHA-256 of the token ('dav' only). The plaintext is shown once at creation and never
    -- stored.
    token_hash    BLOB    UNIQUE CHECK (token_hash IS NULL OR length(token_hash) = 32),
    -- The access key id ('s3' only): `GONO` and 16 characters from [A-Z0-9].
    access_key_id TEXT    UNIQUE COLLATE BINARY,
    -- The secret key ('s3' only), sealed for `Purpose::S3Secret` and this row's id. Shown once
    -- at creation like a token.
    secret_sealed BLOB,
    -- Human-readable name, for example the device name reported by Login Flow v2.
    -- Not unique: the same device may sign in more than once.
    label         TEXT    NOT NULL,
    created_at    INTEGER NOT NULL,
    -- NULL means the password never expires.
    expires_at    INTEGER,
    last_used_at  INTEGER,
    CHECK (
        (kind = 'dav' AND token_hash IS NOT NULL AND access_key_id IS NULL
            AND secret_sealed IS NULL)
        OR (kind = 's3' AND token_hash IS NULL AND access_key_id IS NOT NULL
            AND secret_sealed IS NOT NULL)
    )
) STRICT;

CREATE INDEX app_passwords_user_id ON app_passwords (user_id);

-- What an app password can reach. Each row mounts `storage_path` (inside the owner's tree) at
-- `mount_path` (in the tree the client sees). An app password without any scope row has no
-- access at all; full access is an explicit ('', '', 'full') row.
CREATE TABLE app_password_scopes (
    app_password_id INTEGER NOT NULL REFERENCES app_passwords (id) ON DELETE CASCADE,
    mount_path      TEXT    NOT NULL COLLATE BINARY,
    storage_path    TEXT    NOT NULL COLLATE BINARY,
    permission      TEXT    NOT NULL CHECK (permission IN ('view', 'full')),
    PRIMARY KEY (app_password_id, mount_path)
) STRICT;

-- Two-step verification (protocol 13). A row means the account has it enrolled, which remote
-- access requires.
CREATE TABLE two_factor (
    user_id    INTEGER PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    -- The TOTP secret, encrypted with the key file of protocol 13.6.
    secret     BLOB    NOT NULL,
    -- The last accepted time step; codes of this step or earlier are refused.
    last_step  INTEGER NOT NULL DEFAULT 0,
    enabled_at INTEGER NOT NULL
) STRICT;

CREATE TABLE recovery_codes (
    user_id   INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- SHA-256 of the code; 80 random bits are enough for a fast hash.
    code_hash BLOB    NOT NULL CHECK (length(code_hash) = 32),
    used_at   INTEGER,
    PRIMARY KEY (user_id, code_hash)
) STRICT;

-- One-time codes sent by mail (`gono_server_core::email`): 'bind' proves an address before it
-- becomes the account's, 'reset' resets the web login password through the account's address.
-- Ids from `id_sequences`. A code is valid until `expires_at` and for 5 tries (`attempts`,
-- counted before each comparison); a used or replaced code gets `expires_at` set to the time it
-- ended. Rows stay a day after they were created, so that the limits of codes per day can count
-- them, and are removed by the janitor after that.
CREATE TABLE email_codes (
    id             INTEGER PRIMARY KEY,
    user_id        INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    purpose        TEXT    NOT NULL CHECK (purpose IN ('bind', 'reset')),
    -- The address the code was sent to, lower-cased like `users.email`.
    email          TEXT    NOT NULL COLLATE BINARY CHECK (length(email) BETWEEN 3 AND 254),
    -- HMAC-SHA256 of the row's id, the purpose and the code, keyed with a key derived from
    -- `two_factor.key_file`: without that file the 6 digits cannot be found by trying them
    -- all. The code itself is never stored.
    code_hash      BLOB    NOT NULL CHECK (length(code_hash) = 32),
    -- Reset codes only: the keyed digest of the reset cookie of the browser that asked for the
    -- code, the only browser that may try it, and the network it asked from (the /24 of an
    -- IPv4 address or the /64 of an IPv6 one, `192.0.2.0/24`), for the limits per network.
    client_binding BLOB    CHECK (client_binding IS NULL OR length(client_binding) = 32),
    client_net     TEXT    COLLATE BINARY
                           CHECK (client_net IS NULL OR length(client_net) BETWEEN 1 AND 64),
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL,
    attempts       INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    CHECK ((purpose = 'reset') = (client_binding IS NOT NULL AND client_net IS NOT NULL)),
    CHECK ((client_binding IS NULL) = (client_net IS NULL))
) STRICT;

CREATE INDEX email_codes_user ON email_codes (user_id, purpose, created_at);
CREATE INDEX email_codes_created_at ON email_codes (created_at);

-- ---------------------------------------------------------------------------------------------
-- Files: WebDAV, the Nextcloud surface and the S3 API

-- Metadata of every file and directory, written only through MetaStore.
CREATE TABLE files (
    -- Exposed to clients as `oc:fileid`. From `id_sequences`, so that ids of deleted entries
    -- are never handed out again; clients cache them. Preserved across MOVE.
    id            INTEGER PRIMARY KEY,
    owner_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    rel_path      TEXT    NOT NULL COLLATE BINARY,
    is_dir        INTEGER NOT NULL CHECK (is_dir IN (0, 1)),
    -- Changes whenever the entry or, for directories, anything below it changes.
    etag          TEXT    NOT NULL,
    mtime_ns      INTEGER NOT NULL,
    size          INTEGER NOT NULL DEFAULT 0 CHECK (size >= 0),
    favorite      INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0, 1)),
    -- The creation time as the client reports it. Clients send it with uploads (`X-OC-CTime`)
    -- and read it back as `nc:creation_time`, the way Nextcloud stores it. Nextcloud Android
    -- compares it with the local file before it reports a name collision as "same file". UNIX
    -- seconds; 0 when no client reported one, as on Nextcloud.
    creation_time INTEGER NOT NULL DEFAULT 0 CHECK (creation_time >= 0),
    -- The path as S3 keys spell it, when that differs from rel_path: S3 keys need not be in
    -- NFC, the tree's names are. NULL: spelled as rel_path. Its NFC form is always rel_path.
    -- Set for what S3 writes; a row inserted below a spelled folder inherits the folder's
    -- spelling, and a MOVE carries it along (MetaStore).
    s3_path       TEXT    COLLATE BINARY,
    -- The MD5 of a file's content (16 bytes), written with the version it describes: by every
    -- write that streams the content (WebDAV, chunked uploads, single S3 uploads) and by
    -- `rescan --checksums`; carried by COPY and MOVE. NULL when unknown: for directories, S3
    -- multipart objects, and content that changed behind the server's back. It is the S3
    -- ETag of files without one of their own and Nextcloud's `oc:checksums`.
    md5           BLOB    CHECK (md5 IS NULL OR length(md5) = 16),
    -- Also the index for subtree range scans (rule 3 above).
    UNIQUE (owner_id, rel_path)
) STRICT;

-- Favorites lookup for the `filter-files` REPORT.
CREATE INDEX files_favorites ON files (owner_id, rel_path) WHERE favorite = 1;

-- S3 listings: file rows in the byte order of their S3 spelling. Queries must use exactly
-- this expression and `is_dir = 0` for SQLite to use the index. (MySQL indexes a generated
-- column with this expression, `s3_key`, which its queries name instead.)
CREATE INDEX files_s3_listing ON files (owner_id, COALESCE(s3_path, rel_path)) WHERE is_dir = 0;

-- WebDAV dead properties set through PROPPATCH. Keyed by file id, so MOVE keeps them and
-- DELETE removes them.
CREATE TABLE dead_props (
    file_id   INTEGER NOT NULL REFERENCES files (id) ON DELETE CASCADE,
    namespace TEXT    NOT NULL,
    name      TEXT    NOT NULL,
    -- The serialized property element as received from the client.
    xml       BLOB    NOT NULL,
    PRIMARY KEY (file_id, namespace, name)
) STRICT;

-- Append-only journal of changes per owner, written in the same transaction as the change.
-- `id` is a monotonically increasing sequence number (from `id_sequences`).
CREATE TABLE change_log (
    id           INTEGER PRIMARY KEY,
    owner_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- No foreign key: the row outlives the deleted file it describes.
    file_id      INTEGER NOT NULL,
    rel_path     TEXT    NOT NULL COLLATE BINARY,
    -- Previous path of a 'move'; NULL otherwise.
    old_rel_path TEXT    COLLATE BINARY,
    operation    TEXT    NOT NULL CHECK (operation IN ('create', 'modify', 'delete', 'move')),
    changed_at   INTEGER NOT NULL,
    CHECK ((operation = 'move') = (old_rel_path IS NOT NULL))
) STRICT;

CREATE INDEX change_log_owner ON change_log (owner_id, id);

-- WebDAV locks, keyed by storage location so that the same file reached through different
-- mounts conflicts correctly.
CREATE TABLE locks (
    -- `opaquelocktoken:` URI returned to the client.
    token      TEXT    PRIMARY KEY,
    owner_id   INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    rel_path   TEXT    NOT NULL COLLATE BINARY,
    -- Principal that took the lock.
    principal  TEXT,
    -- The <D:owner> element sent by the client, returned verbatim in lock discovery.
    owner_xml  BLOB,
    shared     INTEGER NOT NULL CHECK (shared IN (0, 1)),
    deep       INTEGER NOT NULL CHECK (deep IN (0, 1)),
    created_at INTEGER NOT NULL,
    -- Absolute expiry. NOT NULL on purpose: `Timeout: Infinite` and overly long requests are
    -- clamped to the server maximum, so an abandoned lock always expires.
    timeout_at INTEGER NOT NULL
) STRICT;

CREATE INDEX locks_owner_path ON locks (owner_id, rel_path);
CREATE INDEX locks_timeout_at ON locks (timeout_at);

-- Nextcloud chunked upload v2 sessions (`/remote.php/dav/uploads/<user>/<upload_id>`).
--
-- Chunking v2 clients name the destination when they create a session (`MKCOL` with a
-- `Destination` header); older clients name it only in the final `MOVE`, so `target_path` is
-- NULL until the destination is known.
CREATE TABLE upload_sessions (
    owner_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- Chosen by the client; unique per user only. Compared byte for byte.
    upload_id   TEXT    NOT NULL COLLATE BINARY,
    -- Final destination as a storage rel_path of the owner, or NULL until the MOVE names it.
    target_path TEXT    COLLATE BINARY,
    -- `OC-Total-Length`, when the client sent it.
    total_size  INTEGER CHECK (total_size IS NULL OR total_size >= 0),
    created_at  INTEGER NOT NULL,
    -- Last chunk received; sessions expire a fixed time after it.
    updated_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL,
    -- The bytes of the chunks the session holds, counted in its account's usage
    -- (`storage_usage`) until the upload is assembled, cancelled or expires.
    bytes       INTEGER NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    PRIMARY KEY (owner_id, upload_id)
) STRICT;

CREATE INDEX upload_sessions_expires_at ON upload_sessions (expires_at);

-- Direct download links. The Nextcloud apps stream video and audio that is not downloaded yet
-- from a URL without credentials (`/remote.php/direct/<token>`), which they request through
-- `POST /ocs/v2.php/apps/dav/api/v1/direct`. A link names one file by id and acts with the app
-- password that requested it: revoking that app password, or deleting the file, removes the
-- link.
CREATE TABLE direct_downloads (
    -- SHA-256 of the token in the URL. The token is returned once and never stored.
    token_hash      BLOB    NOT NULL PRIMARY KEY CHECK (length(token_hash) = 32),
    app_password_id INTEGER NOT NULL REFERENCES app_passwords (id) ON DELETE CASCADE,
    file_id         INTEGER NOT NULL REFERENCES files (id) ON DELETE CASCADE,
    created_at      INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL
) STRICT;

-- The cascades look links up by these columns; without the indexes every deleted file would
-- scan the table.
CREATE INDEX direct_downloads_app_password_id ON direct_downloads (app_password_id);
CREATE INDEX direct_downloads_file_id ON direct_downloads (file_id);
CREATE INDEX direct_downloads_expires_at ON direct_downloads (expires_at);

-- S3 buckets: a bucket is a name bound to a folder of its owner's tree, and its objects are the
-- files below that folder.
CREATE TABLE s3_buckets (
    id             INTEGER PRIMARY KEY,
    -- Unique across the server: an anonymous request names only the bucket. 3 to 63 characters
    -- from [a-z0-9-], starting and ending with a letter or digit.
    name           TEXT    NOT NULL UNIQUE COLLATE BINARY,
    owner_id       INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The folder, by file id: the bucket follows it through MOVE, and deleting it deletes the
    -- bucket. A folder is bound to one bucket at most.
    root_file_id   INTEGER NOT NULL UNIQUE REFERENCES files (id) ON DELETE CASCADE,
    -- Anonymous reads: 'private' none; 'acl' objects with the public-read ACL
    -- (object_meta.public_read); 'public-read' every object. Effective only while
    -- `s3.allow_anonymous` is on.
    anonymous      TEXT    NOT NULL DEFAULT 'private'
                           CHECK (anonymous IN ('private', 'acl', 'public-read')),
    -- Anonymous requests may list the bucket.
    anonymous_list INTEGER NOT NULL DEFAULT 0 CHECK (anonymous_list IN (0, 1)),
    -- The bucket's CORS rules (PutBucketCors) as a JSON array, written and read by the S3 API;
    -- NULL: none, so browsers may not read responses of other origins.
    cors           TEXT    CHECK (cors IS NULL OR json_valid(cors)),
    -- The bucket's tags (PutBucketTagging) as a JSON object; NULL: none.
    tags           TEXT    CHECK (tags IS NULL OR json_valid(tags)),
    -- The bucket's lifecycle rules (PutBucketLifecycleConfiguration) as JSON, written and read
    -- by the S3 API and applied by its background task; NULL: none.
    lifecycle      TEXT    CHECK (lifecycle IS NULL OR json_valid(lifecycle)),
    -- The bucket's website configuration (PutBucketWebsite) as JSON, written and read by the
    -- S3 API; NULL: not a website.
    website        TEXT    CHECK (website IS NULL OR json_valid(website)),
    created_at     INTEGER NOT NULL
) STRICT;

CREATE INDEX s3_buckets_owner_id ON s3_buckets (owner_id);

-- What an S3 access key may reach. A key without grants reaches nothing.
CREATE TABLE s3_key_grants (
    app_password_id INTEGER NOT NULL REFERENCES app_passwords (id) ON DELETE CASCADE,
    -- One bucket of the key's owner, or NULL for every bucket of the owner, present and future.
    -- Only a key with a 'full' grant on every bucket may create and delete buckets and change
    -- their anonymous access.
    bucket_id       INTEGER REFERENCES s3_buckets (id) ON DELETE CASCADE,
    permission      TEXT    NOT NULL CHECK (permission IN ('view', 'full'))
) STRICT;

-- One grant per key and bucket; NULL counts as the bucket "every bucket". (MySQL: a generated
-- column with this expression.)
CREATE UNIQUE INDEX s3_key_grants_key_bucket
    ON s3_key_grants (app_password_id, ifnull(bucket_id, 0));
CREATE INDEX s3_key_grants_bucket_id ON s3_key_grants (bucket_id);

-- S3 multipart uploads in progress. Parts are staged in `s3-uploads/<upload id>/` of the data
-- directory and assembled into the object at completion.
CREATE TABLE s3_uploads (
    -- 32 random hex digits, chosen by the server.
    upload_id  TEXT    PRIMARY KEY COLLATE BINARY,
    bucket_id  INTEGER NOT NULL REFERENCES s3_buckets (id) ON DELETE CASCADE,
    -- The key of the object to create.
    key        TEXT    NOT NULL COLLATE BINARY,
    -- The S3 metadata of the object to create (content type, user metadata, ACL), as JSON.
    meta       TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    -- Refreshed with every part; the purge removes uploads after it.
    expires_at INTEGER NOT NULL,
    -- The ETag of the object, once the upload is completed. A completed upload has no parts
    -- left; it is kept for a while so that a client repeating the completion (a retry after a
    -- lost answer) gets the same answer, as from S3.
    completed_etag TEXT,
    -- The checksum of the object (base64, as answered), once the upload is completed, if the
    -- upload has a checksum algorithm (in `meta`).
    completed_checksum TEXT
) STRICT;

CREATE INDEX s3_uploads_bucket_key ON s3_uploads (bucket_id, key);
CREATE INDEX s3_uploads_expires_at ON s3_uploads (expires_at);

CREATE TABLE s3_upload_parts (
    upload_id   TEXT    NOT NULL REFERENCES s3_uploads (upload_id) ON DELETE CASCADE,
    part_number INTEGER NOT NULL CHECK (part_number BETWEEN 1 AND 10000),
    -- The part's file in the upload's directory. Every upload of a part gets a new name, so
    -- a part uploaded twice at once never pairs one upload's file with the other's ETag.
    file_name   TEXT    NOT NULL,
    -- MD5 of the part, lowercase hex.
    etag        TEXT    NOT NULL,
    size        INTEGER NOT NULL CHECK (size >= 0),
    uploaded_at INTEGER NOT NULL,
    -- The part's checksum (base64) in the upload's checksum algorithm, if it has one.
    checksum    TEXT,
    PRIMARY KEY (upload_id, part_number)
) STRICT;

-- S3 metadata of the current version of a file: what a version written through the S3 API
-- carries besides its content, and its object ACL. Only files have rows. Every write of the
-- file that does not come through the S3 API, and every change of its content that `rescan`
-- finds, deletes the row, so the metadata never describes other content and a public object
-- becomes private again when it is overwritten. A MOVE keeps the row (same file id); a COPY
-- does not copy it.
CREATE TABLE object_meta (
    file_id             INTEGER PRIMARY KEY REFERENCES files (id) ON DELETE CASCADE,
    -- The S3 ETag without quotes: the MD5 of the content, or "<MD5 of the part MD5s>-<parts>"
    -- for a multipart upload. NULL for a version that was not written through the S3 API and
    -- only got an ACL: its S3 ETag is its WebDAV ETag.
    s3_etag             TEXT,
    -- The canned ACL `public-read`: anonymous requests may read the object, if its bucket
    -- honors object ACLs.
    public_read         INTEGER NOT NULL DEFAULT 0 CHECK (public_read IN (0, 1)),
    content_type        TEXT,
    content_encoding    TEXT,
    content_disposition TEXT,
    content_language    TEXT,
    cache_control       TEXT,
    expires             TEXT,
    -- `x-amz-meta-*` as a JSON object of strings, names in lowercase without the prefix.
    user_meta           TEXT    NOT NULL DEFAULT '{}',
    -- The `x-amz-checksum-*` the upload carried: algorithm (`CRC32`, `CRC32C`, `CRC64NVME`,
    -- `SHA1`, `SHA256`) and the value as sent (base64). For a multipart upload, the checksum
    -- of the whole content (`FULL_OBJECT`) or of the parts' checksums (`COMPOSITE`, value
    -- `<base64>-<parts>`).
    checksum_algorithm  TEXT,
    checksum_value      TEXT,
    checksum_type       TEXT    CHECK (checksum_type IN ('FULL_OBJECT', 'COMPOSITE')),
    -- The object's tags (`x-amz-tagging`, PutObjectTagging) as a JSON object of strings.
    tags                TEXT    NOT NULL DEFAULT '{}',
    -- When this version was written through the S3 API, UNIX seconds: the age lifecycle rules
    -- count from (never the modification time, which clients set). NULL for a version that
    -- only got an ACL or tags.
    written_at          INTEGER,
    CHECK ((checksum_algorithm IS NULL) = (checksum_value IS NULL)),
    CHECK (checksum_type IS NULL OR checksum_algorithm IS NOT NULL)
) STRICT;

-- The parts of an object written by a multipart upload, numbered 1 to the number of parts in
-- the object's order: `GetObject` and `HeadObject` with `partNumber` read one of them, and
-- `GetObjectAttributes` lists them. Written with the `object_meta` row and gone with it.
CREATE TABLE object_parts (
    file_id     INTEGER NOT NULL REFERENCES object_meta (file_id) ON DELETE CASCADE,
    part_number INTEGER NOT NULL CHECK (part_number BETWEEN 1 AND 10000),
    size        INTEGER NOT NULL CHECK (size >= 0),
    -- The part's checksum (base64) in the object's checksum algorithm, if it has one.
    checksum    TEXT,
    PRIMARY KEY (file_id, part_number)
) STRICT;

-- What each account stores and the state of its quota (`crates/server/core/src/quota.rs`).
-- `file_bytes` is the total size of its files, changed by the MetaStore in the same transaction
-- as the files' rows and rebuilt by `gono-cloud quota recount`; unfinished uploads are summed
-- from their own tables. `own_quota` is the quota an admin set for the account, which wins over
-- every other (NULL: none). `over_since` is when the account was found over its quota
-- (`over_reason` = 'quota'), storing files with its file services lapsed ('service', D18), or
-- storing files with the file services that metered usage gave it lapsed ('unfunded'): its
-- grace period runs from then. `noticed_day` is the day of the grace period whose notice was
-- sent last (NULL: none yet). A row exists for every account that ever stored something or got
-- its own quota.
CREATE TABLE storage_usage (
    user_id     INTEGER NOT NULL PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    file_bytes  INTEGER NOT NULL DEFAULT 0 CHECK (file_bytes >= 0),
    own_quota   INTEGER CHECK (own_quota IS NULL OR own_quota >= 0),
    over_since  INTEGER,
    over_reason TEXT    COLLATE BINARY CHECK (over_reason IS NULL
                                              OR over_reason IN ('quota', 'service', 'unfunded')),
    noticed_day INTEGER CHECK (noticed_day IS NULL OR noticed_day >= 0),
    CHECK ((over_since IS NULL) = (over_reason IS NULL))
) STRICT;

CREATE INDEX storage_usage_over ON storage_usage (over_since);

-- ---------------------------------------------------------------------------------------------
-- Devices and remote access (docs/connect-protocol.md)

-- Pending Login Flow v2 sign-ins, and device registrations, which use the same flow
-- (docs/connect-protocol.md, section 4). The credentials are minted when the client polls after
-- the user granted access, inside the transaction that deletes the flow row, so their plaintext
-- is never stored.
CREATE TABLE login_flows (
    -- From `id_sequences`: the consent page names the flow by id, and a stale page must never
    -- name a newer flow.
    id                 INTEGER PRIMARY KEY,
    -- SHA-256 of the token the client polls with.
    poll_token_hash    BLOB    NOT NULL UNIQUE CHECK (length(poll_token_hash) = 32),
    -- SHA-256 of the token embedded in the login URL opened in the browser.
    login_token_hash   BLOB    NOT NULL UNIQUE CHECK (length(login_token_hash) = 32),
    -- Device name derived from the client's User-Agent, or reported by a registering device;
    -- becomes the app password label.
    client_name        TEXT    NOT NULL,
    -- Set when the user approves the request on the consent page.
    granted_user_id    INTEGER REFERENCES users (id) ON DELETE CASCADE,
    -- The address of the browser that granted it, for the audit log.
    granted_client_ip  TEXT,
    created_at         INTEGER NOT NULL,
    expires_at         INTEGER NOT NULL,
    -- Device registrations only: the device's Ed25519 public key, what it reported about
    -- itself (its product's slug, its platform and version), and the 32 random bytes it signs
    -- to prove that it holds its key. A flow without an endpoint id mints an app password for a
    -- Nextcloud client.
    device_endpoint_id BLOB    CHECK (device_endpoint_id IS NULL
                                      OR length(device_endpoint_id) = 32),
    device_product     TEXT,
    device_platform    TEXT,
    device_version     TEXT,
    device_challenge   BLOB    CHECK (device_challenge IS NULL OR length(device_challenge) = 32),
    -- Set when the consent page refused a device registration because of the account, so that
    -- the device's next poll learns why (protocol 4.3) and the flow ends: 'service_not_enabled'
    -- (the account may not use direct connections).
    refusal            TEXT    CHECK (refusal IS NULL OR refusal IN ('service_not_enabled')),
    CHECK ((device_endpoint_id IS NULL) = (device_challenge IS NULL))
) STRICT;

CREATE INDEX login_flows_expires_at ON login_flows (expires_at);

-- Devices registered for remote access (docs/connect-protocol.md, sections 4 and 6). One row
-- per Ed25519 key: the key is the device's identity and its iroh `EndpointId`.
CREATE TABLE devices (
    id                 INTEGER PRIMARY KEY,
    user_id            INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The 32-byte Ed25519 public key. Unique across accounts: a key belongs to one account.
    endpoint_id        BLOB    NOT NULL UNIQUE CHECK (length(endpoint_id) = 32),
    -- The device's credential for the control channel; NULL exactly when the device is
    -- revoked or signed out. No ON DELETE action: an app password that a device still uses
    -- cannot be deleted on its own (revocation and signing out clear this column first), while
    -- deleting the account removes both rows in one statement.
    app_password_id    INTEGER UNIQUE REFERENCES app_passwords (id),
    -- The slug of the device's product.
    product            TEXT    NOT NULL,
    -- `[a-z0-9-]{1,32}`: macos, windows, linux, harmonyos, ios, android, ...
    platform           TEXT    NOT NULL,
    name               TEXT    NOT NULL,
    version            TEXT    NOT NULL DEFAULT '',
    -- Reported by the device: it accepts remote connections, and unattended access is on.
    accept_remote      INTEGER NOT NULL DEFAULT 0 CHECK (accept_remote IN (0, 1)),
    unattended         INTEGER NOT NULL DEFAULT 0 CHECK (unattended IN (0, 1)),
    -- JSON array of the ALPNs the device accepts.
    services           TEXT    NOT NULL DEFAULT '[]',
    -- The device may send pairing requests until then (protocol 8.6).
    pairing_open_until INTEGER,
    registered_at      INTEGER NOT NULL,
    last_seen_at       INTEGER,
    -- Set once and never cleared: a revoked key never comes back (protocol 9.1). The row stays
    -- as a tombstone until the account is deleted; `revoked_keys` keeps the key after that.
    revoked_at         INTEGER,
    -- Set when the device signed out (protocol 9.4), cleared when it registers again. The row
    -- stays, so that the key remains bound to this account and can still be revoked.
    left_at            INTEGER,
    CHECK ((app_password_id IS NOT NULL) = (revoked_at IS NULL AND left_at IS NULL))
) STRICT;

CREATE INDEX devices_user_id ON devices (user_id);

-- Every key that was ever revoked, also after its account was deleted, so that a revoked key
-- never registers again on this server, into any account (protocol 9.1). Keys only, no
-- account data.
CREATE TABLE revoked_keys (
    endpoint_id BLOB    PRIMARY KEY CHECK (length(endpoint_id) = 32),
    revoked_at  INTEGER NOT NULL
) STRICT;

-- Usernames of deleted accounts that had devices registered for remote access. Statements name
-- the account by its username (protocol 8.3, 8.4), so such a name is never given to a new
-- account: an approval issued for the old account would match the new one until it expired.
-- Accounts that never registered a device leave their names free.
CREATE TABLE retired_usernames (
    username   TEXT    PRIMARY KEY COLLATE BINARY,
    retired_at INTEGER NOT NULL
) STRICT;

-- Events that must reach devices that are offline when they happen (protocol 5.6). `seq` is
-- the event's number on the control channel; it only grows (from `id_sequences`).
CREATE TABLE device_events (
    seq        INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind       TEXT    NOT NULL CHECK (kind IN ('device.added', 'device.revoked', 'pair.approved')),
    -- The event's fields as a JSON object, without `type` and `seq`.
    body       TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    -- The product of the device the event is about: a device hears the events of its own
    -- product, and those that name none (NULL).
    product    TEXT
) STRICT;

CREATE INDEX device_events_user_id ON device_events (user_id, seq);
CREATE INDEX device_events_created_at ON device_events (created_at);

-- Which device approved which newcomer (protocol 8.2), kept for as long as both rows exist, so
-- that revoking a device can list the devices it introduced (protocol 9.1).
CREATE TABLE device_approvals (
    approver_id INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    subject_id  INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    approved_at INTEGER NOT NULL,
    PRIMARY KEY (approver_id, subject_id)
) STRICT;

CREATE INDEX device_approvals_subject_id ON device_approvals (subject_id);

-- Which device has applied which revocation (protocol 9.3).
CREATE TABLE revocations_applied (
    revoked_device_id INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    device_id         INTEGER NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    applied_at        INTEGER NOT NULL,
    PRIMARY KEY (revoked_device_id, device_id)
) STRICT;

CREATE INDEX revocations_applied_device_id ON revocations_applied (device_id);

-- Who did what, and when (protocol 12). Never content, never addresses that devices publish.
-- A record does not go with the account it belongs to (`docs/deployment.md`, "Deleted
-- accounts"): network logs must be kept for six months at least, so a record stays until the
-- audit retention ends (180 days, `audit::RETENTION_SECS`), whether its account was deleted or
-- not. Ids are never reused, so `user_id` keeps naming the account it was, and
-- `account.deleted` records its username.
CREATE TABLE audit_log (
    id        INTEGER PRIMARY KEY,
    -- The account the record belongs to, which may be deleted; NULL for records about no
    -- account.
    user_id   INTEGER,
    at        INTEGER NOT NULL,
    -- `device.registered`, `connect.requested`, ...
    kind      TEXT    NOT NULL,
    -- Who acted: `user`, `admin`, `cli`, `device`, `server`, `mini_program`.
    actor     TEXT    NOT NULL,
    -- The device the record is about, and the other device involved.
    device    BLOB    CHECK (device IS NULL OR length(device) = 32),
    peer      BLOB    CHECK (peer IS NULL OR length(peer) = 32),
    client_ip TEXT,
    -- Further fields as a JSON object.
    details   TEXT    NOT NULL DEFAULT '{}'
) STRICT;

CREATE INDEX audit_log_user_id ON audit_log (user_id, id);
CREATE INDEX audit_log_at ON audit_log (at);

-- ---------------------------------------------------------------------------------------------
-- Signing in: web sessions, sign-in codes, third-party identities and the WeChat mini program

-- Browser sessions of the server's HTML pages. Created only by signing in with the web login
-- password; app passwords cannot create them.
CREATE TABLE web_sessions (
    id           INTEGER PRIMARY KEY,
    -- SHA-256 of the session cookie value.
    token_hash   BLOB    NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at   INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL
) STRICT;

CREATE INDEX web_sessions_user_id ON web_sessions (user_id);
CREATE INDEX web_sessions_expires_at ON web_sessions (expires_at);

-- One-time codes that sign in with an address the user receives them at, or sign up with it
-- (`gono_server_core::sign_in_codes`): mailed to an email address ('email'), or texted to a
-- phone number ('phone'). A code is for an address, not an account: whether one uses the
-- address is looked up when the code is entered. Anyone may ask for one, so a code is bound to
-- the browser that asked, as reset codes are (`email_codes`), and the limits count codes per
-- address, per client network and per server. Rows stay a day after they end, to be counted.
-- Ids from `id_sequences`.
CREATE TABLE sign_in_codes (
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

CREATE INDEX sign_in_codes_address ON sign_in_codes (channel, address, created_at);
CREATE INDEX sign_in_codes_net ON sign_in_codes (client_net, created_at);
CREATE INDEX sign_in_codes_created_at ON sign_in_codes (created_at);

-- Third-party identities bound to accounts (`gono_server_core::identities`): a user of WeChat,
-- known by the AppID of the mini program and the openid WeChat gives that user for it; of
-- Google, by the `sub` of its ID tokens; or of GitHub, by its numeric user id (never the
-- login, which can be renamed and reused). An identity signs in to its account without the web
-- login password. It belongs to one account at most, and an account has one identity per
-- provider and realm at most. Ids from `id_sequences`.
CREATE TABLE external_identities (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    provider     TEXT    NOT NULL CHECK (provider IN ('wechat', 'google', 'github')),
    -- Who issued the subject: the AppID for WeChat (`wx` and 16 letters or digits),
    -- `https://accounts.google.com` for Google, `github.com` for GitHub.
    realm        TEXT    NOT NULL COLLATE BINARY CHECK (length(realm) BETWEEN 1 AND 64),
    -- The provider's opaque, stable id of the user. Never shown and never logged.
    subject      TEXT    NOT NULL COLLATE BINARY CHECK (length(subject) BETWEEN 1 AND 255),
    -- WeChat only: the id WeChat reports across the AppIDs of one developer account, once it
    -- reports one.
    unionid      TEXT    COLLATE BINARY
                         CHECK (unionid IS NULL OR length(unionid) BETWEEN 1 AND 128),
    -- What the account page shows of the identity: '' for WeChat (nothing of the openid), the
    -- address for Google, `@login` for GitHub (refreshed at each sign-in).
    label        TEXT    NOT NULL CHECK (length(label) <= 255),
    created_at   INTEGER NOT NULL,
    -- The last sign-in with it, on the web or in the mini program.
    last_seen_at INTEGER NOT NULL,
    CHECK (unionid IS NULL OR provider = 'wechat'),
    UNIQUE (provider, realm, subject),
    UNIQUE (user_id, provider, realm)
) STRICT;
-- A phone app's WeChat login finds the account by the unionid of its WeChat identities.
CREATE INDEX external_identities_unionid ON external_identities (provider, unionid);

-- Tickets that bind a WeChat identity to an account: made on the account page (once its user
-- confirmed it is them), shown there as a QR code, used up by the mini program that scans it.
-- Valid for 10 minutes; a new one ends the account's earlier ones.
CREATE TABLE wechat_bind_tickets (
    id          INTEGER PRIMARY KEY,
    -- SHA-256 of the ticket (128 random bits). The ticket itself is never stored.
    ticket_hash BLOB    NOT NULL UNIQUE CHECK (length(ticket_hash) = 32),
    user_id     INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL
) STRICT;

CREATE INDEX wechat_bind_tickets_user_id ON wechat_bind_tickets (user_id);
CREATE INDEX wechat_bind_tickets_expires_at ON wechat_bind_tickets (expires_at);

-- Third-party identities that signed in while bound to no account (`gono_server_core::
-- identities`): what the provider reported, kept for 10 minutes for whoever holds the token, so
-- that binding the identity to an account or creating an account with it needs no second round
-- trip to the provider. The mini program holds its token as a signup token, a browser in a
-- cookie. A new one of the same identity and holder ends the earlier ones.
CREATE TABLE pending_identities (
    id             INTEGER PRIMARY KEY,
    -- SHA-256 of the token (256 random bits).
    token_hash     BLOB    NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    -- Who holds the token: 'mini_program' or 'web' (a browser). A token is taken only from its
    -- holder.
    holder         TEXT    NOT NULL CHECK (holder IN ('mini_program', 'web')),
    -- The identity, as in `external_identities`.
    provider       TEXT    NOT NULL CHECK (provider IN ('wechat', 'google', 'github')),
    realm          TEXT    NOT NULL COLLATE BINARY CHECK (length(realm) BETWEEN 1 AND 64),
    subject        TEXT    NOT NULL COLLATE BINARY CHECK (length(subject) BETWEEN 1 AND 255),
    unionid        TEXT    COLLATE BINARY
                           CHECK (unionid IS NULL OR length(unionid) BETWEEN 1 AND 128),
    label          TEXT    NOT NULL CHECK (length(label) <= 255),
    -- The address the provider reported, lower-cased, and whether it verified it. Never written
    -- into `users.email`: the server verifies addresses itself.
    email          TEXT    COLLATE BINARY
                           CHECK (email IS NULL OR length(email) BETWEEN 3 AND 254),
    email_verified INTEGER NOT NULL DEFAULT 0 CHECK (email_verified IN (0, 1)),
    -- The user's name at the provider, offered as the display name of a new account.
    name           TEXT    CHECK (name IS NULL OR length(name) <= 255),
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL,
    CHECK (unionid IS NULL OR provider = 'wechat')
) STRICT;

CREATE INDEX pending_identities_subject ON pending_identities (provider, realm, subject);
CREATE INDEX pending_identities_expires_at ON pending_identities (expires_at);

-- Tickets of signing in on the web by scanning a QR code with the mini program
-- (`gono_server_core::wechat`, `plan/third-party-sign-in-design.md` 5.3): made for a browser,
-- whose sign-in page shows the ticket as a QR code; locked to the WeChat identity whose mini
-- program scanned it; then 6 digits shown on the phone, which the same browser enters. Valid
-- for 2 minutes, extended when scanned and confirmed; a new one of the browser ends its earlier
-- ones.
CREATE TABLE wechat_sign_in_tickets (
    id            INTEGER PRIMARY KEY,
    -- SHA-256 of the ticket (128 random bits) and of the browser's cookie (256 random bits).
    ticket_hash   BLOB    NOT NULL UNIQUE CHECK (length(ticket_hash) = 32),
    browser_hash  BLOB    NOT NULL CHECK (length(browser_hash) = 32),
    -- 'sign_in' (a sign-in page), 'admin' (the admin UI's, for admin accounts only) or
    -- 'reauth' (confirming it is the user of `user_id` on the account page).
    purpose       TEXT    NOT NULL CHECK (purpose IN ('sign_in', 'admin', 'reauth')),
    user_id       INTEGER REFERENCES users (id) ON DELETE CASCADE,
    -- What the mini program shows of the browser: its name from the User-Agent, and its network
    -- (the /24 or /64 of its address), compared with the phone's.
    browser_name  TEXT    NOT NULL CHECK (length(browser_name) <= 64),
    browser_net   TEXT    NOT NULL COLLATE BINARY CHECK (length(browser_net) BETWEEN 1 AND 64),
    -- 'waiting' for a scan; 'scanned': locked to `identity_id`; 'code': the digits were shown on
    -- the phone; 'done': the browser signed in; 'ended': `ended` says why.
    stage         TEXT    NOT NULL CHECK (stage IN ('waiting', 'scanned', 'code', 'done', 'ended')),
    ended         TEXT    CHECK (ended IS NULL OR ended IN ('denied', 'tries')),
    identity_id   INTEGER REFERENCES external_identities (id) ON DELETE CASCADE,
    -- SHA-256 of the digits with the ticket, never the digits; they end at `code_expires_at`.
    code_hash     BLOB    CHECK (code_hash IS NULL OR length(code_hash) = 32),
    code_expires_at INTEGER,
    tries_left    INTEGER NOT NULL DEFAULT 3 CHECK (tries_left >= 0),
    created_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL,
    CHECK ((purpose = 'reauth') = (user_id IS NOT NULL)),
    CHECK ((stage = 'ended') = (ended IS NOT NULL)),
    CHECK (stage = 'waiting' OR identity_id IS NOT NULL),
    CHECK ((code_hash IS NULL) = (code_expires_at IS NULL))
) STRICT;

CREATE INDEX wechat_sign_in_tickets_browser ON wechat_sign_in_tickets (browser_hash);
CREATE INDEX wechat_sign_in_tickets_expires_at ON wechat_sign_in_tickets (expires_at);

-- Sessions of the mini program with a bound WeChat identity. They read the account's name and
-- services and nothing else: no files, no WebDAV, no S3. A session ends 30 days after its last
-- use, when its identity is unbound (with it, by the cascade), and when the account is
-- disabled or deleted.
CREATE TABLE mp_sessions (
    id           INTEGER PRIMARY KEY,
    -- SHA-256 of the bearer token (256 random bits).
    token_hash   BLOB    NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    -- The WeChat identity the session was opened with.
    identity_id  INTEGER NOT NULL REFERENCES external_identities (id) ON DELETE CASCADE,
    created_at   INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    -- The session key of WeChat's `jscode2session` for the sign-in that opened the session,
    -- sealed with the server's key (`sealing.rs`, `two_factor.key_file`), kept only while a
    -- payment plugin may sign with it (`[payments.<id>] wechat = true`: the mini program's
    -- virtual payment).
    session_key  BLOB    CHECK (session_key IS NULL OR length(session_key) BETWEEN 1 AND 128)
) STRICT;

CREATE INDEX mp_sessions_identity_id ON mp_sessions (identity_id);
CREATE INDEX mp_sessions_expires_at ON mp_sessions (expires_at);

-- Subscription messages of the mini program (docs/wechat-miniprogram.md, "Subscription
-- messages"). A one-time subscription lets the server send its WeChat user one message of one
-- template. WeChat does not say how many a user has left, so the server counts the acceptances
-- the mini program reports, and each message it queues takes one. The messages are
-- `device_added`, `device_revoked` and `services_enabled`, and those of auto-renewal:
-- `renewal_reminder`, `renewal_charged`, `renewal_failed`, `renewal_price`, `renewal_ended` and
-- `renewal_changed`.

-- The sends a WeChat identity of the mini program accepted, per message. `template_id` is the
-- template the user accepted; when the configuration names another one for the message, the
-- row counts for nothing and the next acceptance replaces it. A row whose last send was taken
-- is deleted. Unbinding the identity removes its rows (the cascade).
CREATE TABLE mp_subscriptions (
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

-- Messages queued for the mini program's users, each with the send it took from
-- `mp_subscriptions`. The changes that queue them write them in their own transaction, also in
-- the `gono-cloud` CLI; the server sends them and deletes them, and drops the ones it could not
-- send within an hour. Ids come from `id_sequences`.
CREATE TABLE mp_messages (
    id          INTEGER PRIMARY KEY,
    identity_id INTEGER NOT NULL REFERENCES external_identities (id) ON DELETE CASCADE,
    message     TEXT    NOT NULL COLLATE BINARY
                        CHECK (message IN ('device_added', 'device_revoked', 'services_enabled',
                                           'renewal_reminder', 'renewal_charged',
                                           'renewal_failed', 'renewal_price', 'renewal_ended',
                                           'renewal_changed')),
    template_id TEXT    NOT NULL COLLATE BINARY CHECK (length(template_id) BETWEEN 1 AND 128),
    -- What the message says, as a JSON object: device names, platforms, services, times. The
    -- server turns it into the template's keywords when it sends it.
    body        TEXT    NOT NULL,
    created_at  INTEGER NOT NULL
) STRICT;

CREATE INDEX mp_messages_identity_id ON mp_messages (identity_id);
CREATE INDEX mp_messages_created_at ON mp_messages (created_at);

-- ---------------------------------------------------------------------------------------------
-- Entitlements and licences (`docs/account-api.md`; `crates/server/core/src/entitlements.rs`)
--
-- An account is entitled to a product while its time line runs. Grants are buckets of time of
-- a tier, and the time line (`entitlement_periods`) is laid out from them: the highest tier
-- with time left runs first, grants of one tier in the order they were made. So a grant of a
-- higher tier starts at once and the time it interrupts resumes after it, and a grant of a
-- lower tier starts when the higher one ends. A device of the account then asks for a licence:
-- a token signed with the server's licence key, valid for at most `licence.lifetime_days`. A
-- device whose latest token has not expired holds a seat, and an entitlement has a number of
-- them.

-- One row per account and product that was ever granted anything. `account_ref` names the
-- account in licence tokens, which paired devices see: random, never derived from the account
-- (`a_` and 16 characters of [0-9A-Za-z]). `plan` and `tier` are those of the period of the
-- time line that runs (of the last one, once it lapsed), and `paid_until` the end of the time
-- line.
CREATE TABLE entitlements (
    user_id           INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product           TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    account_ref       TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(account_ref) = 18),
    plan              TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    tier              TEXT    NOT NULL DEFAULT 'default' COLLATE BINARY
                              CHECK (length(tier) BETWEEN 1 AND 32),
    paid_until        INTEGER NOT NULL,
    -- The base seats of the tier `seats_tier`: an admin's seats count while the entitlement
    -- stays on that tier, the tier's own seats otherwise.
    seats             INTEGER NOT NULL DEFAULT 5 CHECK (seats BETWEEN 1 AND 50),
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    -- The `paid_until` whose coming end the account was reminded of (`sales::due_reminders`),
    -- so that each end is told once; NULL before the first reminder. A grant moves
    -- `paid_until`, and the new end is told in its turn.
    reminded_until    INTEGER,
    seats_tier        TEXT    NOT NULL DEFAULT 'default' COLLATE BINARY
                              CHECK (length(seats_tier) BETWEEN 1 AND 32),
    -- Add-on seats bought for the rest of a period, which count until `extra_seats_until`.
    extra_seats       INTEGER NOT NULL DEFAULT 0 CHECK (extra_seats BETWEEN 0 AND 49),
    extra_seats_until INTEGER,
    -- The `paid_until` an `entitlement.ending` and an `entitlement.lapsed` event were queued
    -- for (`plugin_events`), so that each end is told once; a later `paid_until` is told again.
    ending_noted      INTEGER,
    lapse_noted       INTEGER,
    -- The perpetual licence the entitlement holds (template T2): the tier and plan of its
    -- perpetual grant of the highest rank that no full refund took back (the latest of that
    -- rank), or NULL for none. Kept with the time line, as `plan` and `tier` are.
    perpetual_tier    TEXT    COLLATE BINARY
                              CHECK (perpetual_tier IS NULL
                                     OR length(perpetual_tier) BETWEEN 1 AND 32),
    perpetual_plan    TEXT    COLLATE BINARY
                              CHECK (perpetual_plan IS NULL
                                     OR length(perpetual_plan) BETWEEN 1 AND 32),
    -- When the services the entitlement grants (`service_grants`) change next, by the time
    -- line: the end of the period that runs, or NULL when no change lies ahead.
    services_at       INTEGER,
    PRIMARY KEY (user_id, product)
) STRICT;

CREATE INDEX entitlements_services_at ON entitlements (services_at);

-- Every grant, never deleted: `secs` of the tier `tier` (of rank `tier_rank` when the grant was
-- made) and plan `plan`. `source` says where it came from: `admin` (an admin or the command
-- line), `code` (a redeemed activation code), `order` (a paid order, `order_id`), `trial` or
-- `plugin` (the product's plugin); `source_ref` what (a code batch, an order), `actor` who (the
-- audit log's actor). `starts_at` and `ends_at` follow the time line: where the grant's time
-- starts and ends now. `shrunk_secs` is what partial refunds took off it. An upgrade order
-- consumes the rest of the lower tiers' grants (its credit): `cut_secs` is what was left of
-- such a grant (the part used before the upgrade), `cut_by` the upgrade's order. A full refund
-- revokes the grant of its order (`revoked_at`, `revoked_by` the refund) and puts back what its
-- upgrade cut. A grant of a perpetual plan (`perpetual`) keeps its account on the plan's tier
-- for good (template T2), and its time on the time line is the update period it bought. Ids
-- come from `id_sequences`.
CREATE TABLE entitlement_grants (
    id          INTEGER PRIMARY KEY,
    user_id     INTEGER NOT NULL,
    product     TEXT    NOT NULL COLLATE BINARY,
    plan        TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    tier        TEXT    NOT NULL DEFAULT 'default' COLLATE BINARY
                        CHECK (length(tier) BETWEEN 1 AND 32),
    starts_at   INTEGER NOT NULL,
    ends_at     INTEGER NOT NULL,
    source      TEXT    NOT NULL COLLATE BINARY CHECK (length(source) BETWEEN 1 AND 16),
    source_ref  TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(source_ref) <= 255),
    actor       TEXT    NOT NULL COLLATE BINARY CHECK (length(actor) BETWEEN 1 AND 32),
    granted_at  INTEGER NOT NULL,
    tier_rank   INTEGER NOT NULL DEFAULT 0,
    secs        INTEGER NOT NULL DEFAULT 0 CHECK (secs >= 0),
    shrunk_secs INTEGER NOT NULL DEFAULT 0 CHECK (shrunk_secs >= 0),
    cut_secs    INTEGER CHECK (cut_secs IS NULL OR cut_secs >= 0),
    cut_by      INTEGER,
    revoked_at  INTEGER,
    revoked_by  INTEGER,
    order_id    INTEGER,
    perpetual   INTEGER NOT NULL DEFAULT 0 CHECK (perpetual IN (0, 1)),
    CHECK (ends_at > starts_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;

CREATE INDEX entitlement_grants_user_product ON entitlement_grants (user_id, product, id);
CREATE INDEX entitlement_grants_order_id ON entitlement_grants (order_id);
CREATE INDEX entitlement_grants_cut_by ON entitlement_grants (cut_by);

-- The time line of an entitlement as laid out from its grants: which grant (and so which tier
-- and plan) runs when. Rewritten whenever a grant is made, refunded or cut; the tier at any
-- moment is the one of the period around it.
CREATE TABLE entitlement_periods (
    user_id   INTEGER NOT NULL,
    product   TEXT    NOT NULL COLLATE BINARY,
    starts_at INTEGER NOT NULL,
    ends_at   INTEGER NOT NULL,
    grant_id  INTEGER NOT NULL,
    tier      TEXT    NOT NULL COLLATE BINARY CHECK (length(tier) BETWEEN 1 AND 32),
    plan      TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    -- The grant's source: `trial` periods are told apart in reminders.
    source    TEXT    NOT NULL COLLATE BINARY CHECK (length(source) BETWEEN 1 AND 16),
    CHECK (ends_at > starts_at),
    PRIMARY KEY (user_id, product, starts_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;

-- The services entitlements grant now (template T3, `crates/server/core/src/service_grants.rs`):
-- one row per account, service and product while a period of a tier whose services (or its
-- product's) include the service runs on the product's time line. A grant of the relay grants
-- direct connections too. `ends_at` is when the stretch of periods that grant it ends, `tier`
-- the tier that runs. Rows are rewritten with the time line and when
-- `entitlements.services_at` passes; every service check reads them next to the account's own
-- switches (`services.rs`).
CREATE TABLE service_grants (
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    service TEXT    NOT NULL COLLATE BINARY
                    CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay')),
    product TEXT    NOT NULL COLLATE BINARY,
    tier    TEXT    NOT NULL COLLATE BINARY CHECK (length(tier) BETWEEN 1 AND 32),
    ends_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, service, product),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;

CREATE INDEX service_grants_product ON service_grants (user_id, product);

-- The latest licence token of each device, while the device is registered: signing out and
-- revocation delete the row, which frees the seat at once (the token itself stays valid until
-- it expires, as tokens are checked offline). A device holds a seat while `expires_at` has not
-- passed; `seated_at` is when it took the seat, kept across renewals. The audit log keeps the
-- history (`licence.issued` when a device takes a seat).
CREATE TABLE licences (
    device_id  INTEGER PRIMARY KEY REFERENCES devices (id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL,
    product    TEXT    NOT NULL COLLATE BINARY,
    -- The token's `id` and `kid`, and the token itself, which the device can fetch again.
    token_id   TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(token_id) = 18),
    kid        TEXT    NOT NULL COLLATE BINARY CHECK (length(kid) BETWEEN 1 AND 64),
    token      TEXT    NOT NULL COLLATE BINARY CHECK (length(token) BETWEEN 1 AND 4096),
    seated_at  INTEGER NOT NULL,
    issued_at  INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    CHECK (expires_at > issued_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) STRICT;

CREATE INDEX licences_user_product ON licences (user_id, product, expires_at);

-- The free trials an account took (`crates/server/core/src/trials.rs`): one per account and
-- product.
CREATE TABLE trials_used (
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan    TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    used_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, product)
) STRICT;

-- ---------------------------------------------------------------------------------------------
-- Commerce: orders, sales, activation codes, coupons and refunds (`crates/server/core/src/`
-- `orders.rs`, `quotes.rs`, `sales.rs`, `codes.rs`, `coupons.rs`, `refunds.rs`)
--
-- Transaction records must be kept for three years at least from the transaction's completion,
-- so the financial records here do not go with their accounts: their `user_id` has no foreign
-- key, and deleting an account anonymizes its records (a random negative number replaces the
-- account, D25), which are deleted `[billing] retention_years` after their last change
-- (`orders::purge`). Those of a live account stay.

-- Orders: what an account bought, through which payment channel, and for how much. Ids come
-- from `id_sequences`.
CREATE TABLE orders (
    id            INTEGER PRIMARY KEY,
    -- The account that placed it, which may be deleted.
    user_id       INTEGER NOT NULL,
    -- The product and the plan bought.
    product       TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan          TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    -- Where it is paid (`wechat_pay`, `alipay`, ...), and the channel's id of the transaction
    -- once it has one.
    channel       TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    channel_ref   TEXT    COLLATE BINARY
                          CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    -- What is paid: the price less the `credit` of an upgrade (never below 0).
    amount        INTEGER NOT NULL CHECK (amount >= 0),
    currency      TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    status        TEXT    NOT NULL COLLATE BINARY
                          CHECK (status IN ('pending', 'paid', 'refunded', 'closed')),
    created_at    INTEGER NOT NULL,
    -- The last change of `status`; the retention counts from it.
    updated_at    INTEGER NOT NULL,
    -- Whether the price is a launch offer price (`[products.<slug>.sale.offer]`): paying the
    -- order locks that price for the account and the plan (`price_locks`).
    offer         INTEGER NOT NULL DEFAULT 0 CHECK (offer IN (0, 1)),
    -- What the order buys: `plan` (a grant of its plan), `upgrade` (its plan at once, the rest
    -- of the lower tiers credited), `seats` (`quantity` add-on seats until `ends_at`) or
    -- `codes` (`quantity` activation codes of its plan, for the buyer to give).
    kind          TEXT    NOT NULL DEFAULT 'plan' COLLATE BINARY
                          CHECK (kind IN ('plan', 'upgrade', 'seats', 'codes')),
    quantity      INTEGER NOT NULL DEFAULT 1 CHECK (quantity BETWEEN 1 AND 10000),
    -- The list price of what it buys, and `price` what it costs after the offer, kept price or
    -- coupon (`coupon`, the code).
    list_amount   INTEGER NOT NULL DEFAULT 0 CHECK (list_amount >= 0),
    price         INTEGER NOT NULL DEFAULT 0 CHECK (price >= 0),
    credit        INTEGER NOT NULL DEFAULT 0 CHECK (credit >= 0),
    -- What an upgrade or a seats order replaced (the tier, or the seats before it), to undo it
    -- on a refund.
    replaces      TEXT    COLLATE BINARY
                          CHECK (replaces IS NULL OR length(replaces) BETWEEN 1 AND 64),
    coupon        TEXT    COLLATE BINARY
                          CHECK (coupon IS NULL OR length(coupon) BETWEEN 1 AND 64),
    ends_at       INTEGER,
    -- The merchant's order number a channel and the buyer see: unique, ASCII letters and
    -- digits.
    number        TEXT    COLLATE BINARY
                          CHECK (number IS NULL OR length(number) BETWEEN 1 AND 32),
    -- When an unpaid order is closed (at the channel too).
    expires_at    INTEGER,
    -- The channel's method the buyer chose, and the QR code's payload of a method that shows
    -- one, kept to show it again while the order is open.
    pay_method    TEXT    COLLATE BINARY
                          CHECK (pay_method IS NULL OR length(pay_method) BETWEEN 1 AND 32),
    pay_qr        TEXT    COLLATE BINARY
                          CHECK (pay_qr IS NULL OR length(pay_qr) BETWEEN 1 AND 1024),
    -- The payment watcher asks the channel about a pending order at `next_check_at`, `checks`
    -- times so far (it backs off).
    next_check_at INTEGER,
    checks        INTEGER NOT NULL DEFAULT 0 CHECK (checks >= 0),
    -- The mandate the order pays a period of (`payment_mandates`): its first period, paid
    -- while signing, or a renewal.
    mandate_id    INTEGER,
    -- The add-on seats a renewal order of an organization's mandate renews with its plan, until
    -- the end of the period it pays, at the tier's seat price for the plan's length (0
    -- otherwise); `replaces` then holds the seats and their end before, like an order of
    -- seats, for a refund (D43).
    seats         INTEGER NOT NULL DEFAULT 0 CHECK (seats BETWEEN 0 AND 49),
    -- When the order was paid (`orders::fulfil`): a refund of add-on seats, or of a renewal
    -- that renewed them, restores the seats before it only when no order paid after it changed
    -- them, which the order's id cannot tell (a renewal is placed days before it is paid).
    paid_at       INTEGER,
    UNIQUE (channel, channel_ref)
) STRICT;

CREATE INDEX orders_user_id ON orders (user_id, id);
CREATE INDEX orders_updated_at ON orders (updated_at);
CREATE UNIQUE INDEX orders_number ON orders (number);
CREATE INDEX orders_next_check_at ON orders (status, next_check_at);
CREATE INDEX orders_mandate_id ON orders (mandate_id);

-- The offer price an account keeps for a plan of a product, per currency, for good, after a
-- lapse too (`[products.<slug>.sale]`): set by the first paid order at an offer price, never
-- changed afterwards. The account's later orders of the plan pay it, whether the offer still
-- runs or not. It goes with the account; the order that set it stays.
CREATE TABLE price_locks (
    user_id   INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product   TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan      TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    amount    INTEGER NOT NULL CHECK (amount > 0),
    currency  TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    -- The paid order that set it.
    order_id  INTEGER NOT NULL,
    locked_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, product, plan, currency)
) STRICT;

-- Activation codes (`docs/account-api.md`, "Activation codes"). Codes come in batches: each
-- code of a batch grants the batch's plan of its product once, to the account that redeems it,
-- as a grant with `source = 'code'` and the batch's name as `source_ref`. Codes never expire,
-- and an unredeemed code is bound to no account, so it may be given away. An admin can disable
-- a batch: its unredeemed codes are then refused.

-- `name` is a slug ([a-z0-9][a-z0-9._-]{0,63}). `size` is the number of codes made with it.
-- `created_by` is the actor that made it (`cli` or `admin`). Codes bought to give: an order of
-- kind `codes` (`order_id`) makes a batch owned by its buyer (`owner_id`). Ids come from
-- `id_sequences`.
CREATE TABLE code_batches (
    id          INTEGER PRIMARY KEY,
    name        TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(name) BETWEEN 1 AND 64),
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan        TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    size        INTEGER NOT NULL CHECK (size BETWEEN 1 AND 10000),
    created_by  TEXT    NOT NULL COLLATE BINARY CHECK (length(created_by) BETWEEN 1 AND 32),
    created_at  INTEGER NOT NULL,
    disabled_at INTEGER,
    order_id    INTEGER,
    owner_id    INTEGER REFERENCES users (id) ON DELETE SET NULL
) STRICT;

CREATE INDEX code_batches_owner_id ON code_batches (owner_id);

-- One row per code: the SHA-256 digest of its canonical form (20 characters of Crockford's
-- base32, upper case, without hyphens), so that the database never holds a usable code. A
-- redeemed code keeps `redeemed_at` for good; `redeemed_by` goes when the account is deleted,
-- and the code stays used.
CREATE TABLE codes (
    digest      BLOB    PRIMARY KEY CHECK (length(digest) = 32),
    batch_id    INTEGER NOT NULL REFERENCES code_batches (id),
    redeemed_by INTEGER REFERENCES users (id) ON DELETE SET NULL,
    redeemed_at INTEGER,
    -- The code itself, of a batch bought to give only: kept readable so that the order page
    -- can show it again.
    code        TEXT    COLLATE BINARY CHECK (code IS NULL OR length(code) = 20),
    CHECK (redeemed_by IS NULL OR redeemed_at IS NOT NULL)
) STRICT;

CREATE INDEX codes_batch_id ON codes (batch_id, redeemed_at);
CREATE INDEX codes_redeemed_by ON codes (redeemed_by);

-- Coupons made in bulk with the command line or the admin UI; those of the configuration
-- (`[products.<slug>.coupons.<id>]`) are not here. `code` is the canonical form people type
-- (upper case, without spaces or hyphens). A coupon takes `percent_off` or `amount_off` (in
-- `currency`) off the list price of `plans` (space-separated; empty: every plan), at most
-- `uses` times in all and `per_account` times per account, from `starts_at` until `ends_at`.
-- Ids come from `id_sequences`.
CREATE TABLE coupons (
    id          INTEGER PRIMARY KEY,
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    code        TEXT    NOT NULL COLLATE BINARY CHECK (length(code) BETWEEN 1 AND 64),
    batch       TEXT    NOT NULL COLLATE BINARY CHECK (length(batch) BETWEEN 1 AND 64),
    percent_off INTEGER CHECK (percent_off IS NULL OR percent_off BETWEEN 1 AND 100),
    amount_off  INTEGER CHECK (amount_off IS NULL OR amount_off > 0),
    currency    TEXT    COLLATE BINARY CHECK (currency IS NULL OR length(currency) = 3),
    plans       TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(plans) <= 1024),
    uses        INTEGER CHECK (uses IS NULL OR uses >= 1),
    per_account INTEGER CHECK (per_account IS NULL OR per_account >= 1),
    starts_at   INTEGER,
    ends_at     INTEGER,
    created_by  TEXT    NOT NULL COLLATE BINARY CHECK (length(created_by) BETWEEN 1 AND 32),
    created_at  INTEGER NOT NULL,
    disabled_at INTEGER,
    CHECK ((percent_off IS NULL) <> (amount_off IS NULL)),
    CHECK (amount_off IS NULL OR currency IS NOT NULL),
    UNIQUE (product, code)
) STRICT;
CREATE INDEX coupons_batch ON coupons (batch);

-- Each use of a coupon by an order: `held` while the order waits for its payment (it counts
-- against the limits, so that pending orders cannot overrun them), `used` once paid. Closing an
-- order unpaid releases its use (the row goes). `discount` is what the coupon took off. A use
-- outlives its account anonymized, as orders do. Ids come from `id_sequences`.
CREATE TABLE coupon_uses (
    id         INTEGER PRIMARY KEY,
    product    TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    code       TEXT    NOT NULL COLLATE BINARY CHECK (length(code) BETWEEN 1 AND 64),
    user_id    INTEGER NOT NULL,
    order_id   INTEGER NOT NULL UNIQUE,
    status     TEXT    NOT NULL COLLATE BINARY CHECK (status IN ('held', 'used')),
    discount   INTEGER NOT NULL CHECK (discount >= 0),
    currency   TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
CREATE INDEX coupon_uses_code ON coupon_uses (product, code, user_id);
CREATE INDEX coupon_uses_user_id ON coupon_uses (user_id);
CREATE INDEX coupon_uses_updated_at ON coupon_uses (updated_at);

-- Refunds of paid orders: `amount` in the order's currency; `effect` says what happened to the
-- order's time: `full` (the whole grant was taken back), `keep` (a partial refund that keeps
-- the time) or `shrink` (a partial refund that shortens it in proportion, `secs` taken off).
-- `channel_ref` is the payment channel's id of the refund, for one made through a channel
-- (`payment_refunds`). A refund outlives its account anonymized, as orders do. Ids come from
-- `id_sequences`.
CREATE TABLE refunds (
    id          INTEGER PRIMARY KEY,
    order_id    INTEGER NOT NULL,
    user_id     INTEGER NOT NULL,
    amount      INTEGER NOT NULL CHECK (amount >= 0),
    currency    TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    effect      TEXT    NOT NULL COLLATE BINARY CHECK (effect IN ('full', 'keep', 'shrink')),
    secs        INTEGER NOT NULL DEFAULT 0 CHECK (secs >= 0),
    reason      TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(reason) <= 255),
    actor       TEXT    NOT NULL COLLATE BINARY CHECK (length(actor) BETWEEN 1 AND 32),
    channel_ref TEXT    COLLATE BINARY
                        CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    created_at  INTEGER NOT NULL
) STRICT;
CREATE INDEX refunds_order_id ON refunds (order_id);
CREATE INDEX refunds_user_id ON refunds (user_id);

-- ---------------------------------------------------------------------------------------------
-- Payments through payment channels: refunds, auto-renewal and store purchases (the channels
-- are plugins, `crates/server/bin/src/payments.rs`; `crates/server/core/src/`
-- `payment_refunds.rs`, `mandates.rs`, `receipts.rs`)

-- A refund through a payment channel: `pending` from the request until the channel confirms
-- it (`done`, recorded in `refunds` as `refund_id`) or refuses it (`failed`, with `message`).
-- `number` is the merchant's refund number the channel sees, `channel_ref` the channel's id of
-- the refund; each is unique, so that a channel that reports a refund twice records it once.
-- `effect` and `reason` are what the admin asked for (`refunds.rs`). The watcher asks the
-- channel again about a pending one at `next_check_at`. A refund the channel reports that
-- nobody asked for here (made in the channel's own console) gets a row too. The rows go with
-- their orders (`orders::purge`). Ids come from `id_sequences`.
CREATE TABLE payment_refunds (
    id            INTEGER PRIMARY KEY,
    number        TEXT    NOT NULL COLLATE BINARY CHECK (length(number) BETWEEN 1 AND 64),
    order_id      INTEGER NOT NULL,
    channel       TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    amount        INTEGER NOT NULL CHECK (amount >= 0),
    currency      TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    effect        TEXT    NOT NULL COLLATE BINARY CHECK (effect IN ('full', 'keep', 'shrink')),
    reason        TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(reason) <= 255),
    actor         TEXT    NOT NULL COLLATE BINARY CHECK (length(actor) BETWEEN 1 AND 32),
    status        TEXT    NOT NULL COLLATE BINARY CHECK (status IN ('pending', 'done', 'failed')),
    channel_ref   TEXT    COLLATE BINARY
                          CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    refund_id     INTEGER,
    message       TEXT    COLLATE BINARY CHECK (message IS NULL OR length(message) <= 255),
    checks        INTEGER NOT NULL DEFAULT 0 CHECK (checks >= 0),
    next_check_at INTEGER,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    UNIQUE (number),
    UNIQUE (channel, channel_ref)
) STRICT;
CREATE INDEX payment_refunds_order_id ON payment_refunds (order_id);
CREATE INDEX payment_refunds_next_check_at ON payment_refunds (status, next_check_at);

-- An auto-renewal (a mandate): the account lets payment channel `channel` charge on the
-- server's request, until either side cancels it. What it pays (`kind`): `plan` renews `plan`
-- of `product` each period at the consented `price` (minor units of `currency`); `bills` pays
-- the account's postpaid bills of its metered `product` (`bills`) as they are issued, each at
-- most `price` (the cap the signer consented to; D42), and its `plan` is `bills` and means
-- nothing. `number` is the merchant's number of it the channel sees (unique, ASCII letters and
-- digits), `channel_ref` the channel's id of it once signed (WeChat Pay's contract id), unique
-- per channel. `state`: `pending` until the channel reports it signed (or `expires_at` passes:
-- `ended`, `unsigned`), `active` while the server charges it before each period ends,
-- `awaiting_consent` while a higher price waits for the account's consent (`new_price`; no
-- charges), `cancelled` by the account, the channel or the deletion of the account, `ended` by
-- the server (`end_reason`). `trial` is the trial plan that signing it started (D36);
-- `first_order_id` the order paid while signing. The renewal job looks at it again at
-- `next_at`: `renewal_order_id` is the order of the coming period while it is being charged,
-- `notice_order_id` that order once the channel was told of its charge (WeChat Pay's
-- pre-debit notice), `failures` the failed charges of that period. `cancel_at` is when the
-- channel is asked (again) to cancel it, until it did. Rows of deleted accounts are anonymized
-- like orders and purged with them. Ids come from `id_sequences`.
CREATE TABLE payment_mandates (
    id               INTEGER PRIMARY KEY,
    number           TEXT    NOT NULL UNIQUE COLLATE BINARY
                             CHECK (length(number) BETWEEN 1 AND 32),
    user_id          INTEGER NOT NULL,
    product          TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan             TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    currency         TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    price            INTEGER NOT NULL CHECK (price > 0),
    channel          TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    method           TEXT    COLLATE BINARY
                             CHECK (method IS NULL OR length(method) BETWEEN 1 AND 32),
    channel_ref      TEXT    COLLATE BINARY
                             CHECK (channel_ref IS NULL OR length(channel_ref) BETWEEN 1 AND 128),
    state            TEXT    NOT NULL COLLATE BINARY
                             CHECK (state IN ('pending', 'active', 'awaiting_consent',
                                              'cancelled', 'ended')),
    trial            TEXT    COLLATE BINARY CHECK (trial IS NULL OR length(trial) BETWEEN 1 AND 32),
    first_order_id   INTEGER,
    new_price        INTEGER CHECK (new_price IS NULL OR new_price > 0),
    renewal_order_id INTEGER,
    notice_order_id  INTEGER,
    failures         INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0),
    next_at          INTEGER,
    cancel_at        INTEGER,
    end_reason       TEXT    COLLATE BINARY
                             CHECK (end_reason IS NULL OR length(end_reason) BETWEEN 1 AND 32),
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    expires_at       INTEGER NOT NULL,
    signed_at        INTEGER,
    ended_at         INTEGER,
    kind             TEXT    NOT NULL DEFAULT 'plan' COLLATE BINARY
                             CHECK (kind IN ('plan', 'bills'))
) STRICT;
CREATE UNIQUE INDEX payment_mandates_channel_ref ON payment_mandates (channel, channel_ref);
CREATE INDEX payment_mandates_user ON payment_mandates (user_id, product);
CREATE INDEX payment_mandates_next ON payment_mandates (state, next_at);
CREATE INDEX payment_mandates_cancel ON payment_mandates (cancel_at);

-- A mandate follows the upgrade (D50): when an account upgrades while a mandate renews the
-- lower plan, the mandate moves to the higher plan (`mandates::follow_upgrade_in`). One row per
-- upgrade order (`order_id`) that moved mandate `mandate_id`: the plan and the consented price
-- the mandate renewed before. A full refund of the order moves the mandate back to them
-- (`mandates::move_back_in`); with two upgrades, refunded latest first, each refund finds its
-- own.
CREATE TABLE mandate_upgrades (
    order_id     INTEGER PRIMARY KEY,
    mandate_id   INTEGER NOT NULL,
    plan_before  TEXT    NOT NULL COLLATE BINARY CHECK (length(plan_before) BETWEEN 1 AND 32),
    price_before INTEGER NOT NULL CHECK (price_before > 0),
    created_at   INTEGER NOT NULL
) STRICT;
CREATE INDEX mandate_upgrades_mandate ON mandate_upgrades (mandate_id);

-- A purchase in a store (a store-style payment channel: in-app purchases, the mini program's
-- virtual payment), as the channel's plugin verified it from a receipt or a notification:
-- `channel_ref` is the store's id of the transaction, unique per channel, so that a purchase
-- reported twice is granted once; `original_ref` the first transaction of a subscription that
-- its renewals share (its own `channel_ref` otherwise), which finds the account of a renewal
-- the store reports by itself. `sku` is the store's product id, mapped by
-- `[payments.<id>.skus]` to `product` and `plan`; `amount` and `currency` are the store's, as
-- reported. `expires_at` is the end of the period a subscription paid. `order_id` is the paid
-- order that granted it (none for a purchase that granted nothing, such as one revoked before
-- it was reported). `revoked_at` is when the store reported it refunded or revoked: its grant
-- was taken back. Rows of deleted accounts are anonymized like orders and purged with them.
-- Ids come from `id_sequences`.
CREATE TABLE payment_receipts (
    id           INTEGER PRIMARY KEY,
    channel      TEXT    NOT NULL COLLATE BINARY CHECK (length(channel) BETWEEN 1 AND 32),
    channel_ref  TEXT    NOT NULL COLLATE BINARY CHECK (length(channel_ref) BETWEEN 1 AND 128),
    original_ref TEXT    NOT NULL COLLATE BINARY CHECK (length(original_ref) BETWEEN 1 AND 128),
    user_id      INTEGER NOT NULL,
    sku          TEXT    NOT NULL COLLATE BINARY CHECK (length(sku) BETWEEN 1 AND 128),
    product      TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    plan         TEXT    NOT NULL COLLATE BINARY CHECK (length(plan) BETWEEN 1 AND 32),
    amount       INTEGER NOT NULL CHECK (amount >= 0),
    currency     TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    purchased_at INTEGER NOT NULL,
    expires_at   INTEGER,
    order_id     INTEGER,
    revoked_at   INTEGER,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX payment_receipts_channel_ref ON payment_receipts (channel, channel_ref);
CREATE INDEX payment_receipts_original_ref ON payment_receipts (channel, original_ref);
CREATE INDEX payment_receipts_user ON payment_receipts (user_id);

-- ---------------------------------------------------------------------------------------------
-- Metered usage, prepaid credits and postpaid bills (`crates/server/core/src/metering.rs`,
-- `credits.rs`, `bills.rs`)
--
-- Several products may meter usage (D45): each product with meters meters the usage of the
-- services it grants and is paid for on its own. An account has a billing account (currency,
-- balance, postpaid terms, free tier) per product, a ledger and monthly bills per product, and
-- every row of these books names the product whose usage it is.

-- What each account used of each product, meter and hour, as each instance counted it: the
-- relay and the HTTP layers count in memory and every instance adds its counts here every
-- minute under its own name (`instance`), so that instances never write the same row; the
-- hourly samples of storage are written under `sample`. `hour` is the UNIX second its hour
-- starts at; `amount` is in the meter's unit (bytes; byte-hours for `storage_gb_days`;
-- requests). The charging job sums what is not charged yet (`amount` beyond `charged`, `open`
-- = 1) and moves `charged` up to what it charged, so counts that arrive late are charged in a
-- later run.
CREATE TABLE usage_counters (
    user_id  INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product  TEXT    NOT NULL COLLATE BINARY CHECK (length(product) <= 32),
    meter    TEXT    NOT NULL COLLATE BINARY
                     CHECK (meter IN ('relay_bytes', 'download_bytes', 'storage_gb_days',
                                      'requests')),
    hour     INTEGER NOT NULL,
    instance TEXT    NOT NULL COLLATE BINARY CHECK (length(instance) BETWEEN 1 AND 64),
    amount   INTEGER NOT NULL DEFAULT 0 CHECK (amount >= 0),
    charged  INTEGER NOT NULL DEFAULT 0 CHECK (charged >= 0 AND charged <= amount),
    open     INTEGER NOT NULL DEFAULT 1 CHECK (open IN (0, 1)),
    PRIMARY KEY (user_id, product, meter, hour, instance)
) STRICT;
CREATE INDEX usage_counters_open ON usage_counters (open, hour);
CREATE INDEX usage_counters_hour ON usage_counters (hour);

-- The billing state of an account and a product with meters: its one currency (D32: fixed by
-- its first top-up or by an admin, who alone changes it), its credit balance in minor units
-- (the sum of its `credit_entries`; below 0 when the last hour's usage was more than was left),
-- and whether an admin lets it pay afterwards (`postpaid`, D24) up to `cap` a month.
-- `limited_since` and `limited_reason` say since when and why its metered services are at their
-- free tier: credits spent ('credits'), a bill overdue ('overdue') or the month's cap reached
-- ('cap'); `limited_noticed` is the `limited_since` it was told of. `low_since` is when its
-- balance fell below a fifth of its last top-up, `low_noticed` the one it was told of.
CREATE TABLE billing_accounts (
    user_id         INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product         TEXT    NOT NULL COLLATE BINARY CHECK (length(product) <= 32),
    currency        TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    balance         INTEGER NOT NULL DEFAULT 0,
    postpaid        INTEGER NOT NULL DEFAULT 0 CHECK (postpaid IN (0, 1)),
    cap             INTEGER CHECK (cap IS NULL OR cap > 0),
    limited_since   INTEGER,
    limited_reason  TEXT    COLLATE BINARY
                            CHECK (limited_reason IS NULL
                                   OR limited_reason IN ('credits', 'overdue', 'cap')),
    limited_noticed INTEGER,
    low_since       INTEGER,
    low_noticed     INTEGER,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    PRIMARY KEY (user_id, product),
    CHECK ((limited_since IS NULL) = (limited_reason IS NULL))
) STRICT;
CREATE INDEX billing_accounts_limited ON billing_accounts (limited_since);

-- The ledger of credits, append-only: top-ups (`order_id` the paid order), usage charged
-- (`hour_from` to `hour_to`, the hours it covers), admins' adjustments (with `note`), refunds
-- of top-ups and the balance forfeited when the account is deleted. `amount` is signed, in
-- minor units of `currency`; `balance` is the account's balance of the product after it.
-- `user_id` has no foreign key: entries outlive the account anonymized (a random negative
-- number, D25) and are deleted `[billing] retention_years` after `at`. Ids come from
-- `id_sequences`.
CREATE TABLE credit_entries (
    id        INTEGER NOT NULL PRIMARY KEY,
    user_id   INTEGER NOT NULL,
    kind      TEXT    NOT NULL COLLATE BINARY
                      CHECK (kind IN ('top_up', 'usage', 'adjustment', 'refund', 'forfeit')),
    amount    INTEGER NOT NULL,
    currency  TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    balance   INTEGER NOT NULL,
    order_id  INTEGER,
    hour_from INTEGER,
    hour_to   INTEGER,
    note      TEXT    CHECK (note IS NULL OR length(note) <= 200),
    at        INTEGER NOT NULL,
    -- The product whose credits the entry changes.
    product   TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(product) <= 32)
) STRICT;
CREATE INDEX credit_entries_at ON credit_entries (at);
CREATE INDEX credit_entries_user ON credit_entries (user_id, product, id);

-- Monthly bills of postpaid accounts, one per account, product and month: `open` while the
-- month (`period_start` to `period_end`, in the product's time zone) gathers its usage, then
-- `issued` (due at `due_at`), `overdue` once that passed unpaid, `paid` (`paid_at`, through
-- order `order_id`), or `void` when it came to nothing. `amount` is in minor units of
-- `currency`; `forgiven` is the usage beyond the account's monthly cap, which is not billed.
-- `number` is what the buyer and the payment channel see (`B` + id + 8 letters). `noticed` is
-- the last notice sent: 'issued', 'due' (a reminder before `due_at`) or 'overdue'. Kept like
-- orders: anonymized with the account, deleted `[billing] retention_years` after `updated_at`.
-- Ids from `id_sequences`.
CREATE TABLE bills (
    id           INTEGER NOT NULL PRIMARY KEY,
    number       TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(number) BETWEEN 1 AND 32),
    user_id      INTEGER NOT NULL,
    product      TEXT    NOT NULL COLLATE BINARY CHECK (length(product) <= 32),
    currency     TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    period_start INTEGER NOT NULL,
    period_end   INTEGER NOT NULL,
    amount       INTEGER NOT NULL DEFAULT 0 CHECK (amount >= 0),
    forgiven     INTEGER NOT NULL DEFAULT 0 CHECK (forgiven >= 0),
    state        TEXT    NOT NULL DEFAULT 'open' COLLATE BINARY
                         CHECK (state IN ('open', 'issued', 'overdue', 'paid', 'void')),
    issued_at    INTEGER,
    due_at       INTEGER,
    overdue_at   INTEGER,
    paid_at      INTEGER,
    order_id     INTEGER,
    noticed      TEXT    COLLATE BINARY
                         CHECK (noticed IS NULL OR noticed IN ('issued', 'due', 'overdue')),
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    -- The bill's collection through a mandate of kind `bills` (D42): `mandate_id` is the
    -- mandate that collects it (or tried), `collection` where that stands: `collecting` from
    -- its issue until the charge is paid (`collected`) or fails (`failed`, the bill is then
    -- paid on its page like any); `over_cap` when its amount is above the mandate's cap (not
    -- charged). Without a mandate both are NULL.
    mandate_id   INTEGER,
    collection   TEXT    COLLATE BINARY
                         CHECK (collection IS NULL
                                OR collection IN ('collecting', 'collected', 'failed',
                                                  'over_cap')),
    UNIQUE (user_id, product, period_start)
) STRICT;
CREATE INDEX bills_state ON bills (state, period_end);
CREATE INDEX bills_mandate ON bills (mandate_id, collection);

-- What each charging run charged per account, product and meter: the usage (`used`) of the
-- hours `hour_from` to `hour_to`, how much of it the month's included amount took, the amount
-- in minor units, and the fraction of a minor unit left over (`carry`, in billionths), which
-- the next run of the meter adds. A run's charges go to a credit entry (`entry_id`) or to a
-- bill (`bill_id`), or to neither when nothing was charged. Kept and anonymized like the
-- entries and bills. Ids come from `id_sequences`.
CREATE TABLE usage_charges (
    id        INTEGER NOT NULL PRIMARY KEY,
    user_id   INTEGER NOT NULL,
    meter     TEXT    NOT NULL COLLATE BINARY
                      CHECK (meter IN ('relay_bytes', 'download_bytes', 'storage_gb_days',
                                       'requests')),
    hour_from INTEGER NOT NULL,
    hour_to   INTEGER NOT NULL,
    used      INTEGER NOT NULL CHECK (used >= 0),
    included  INTEGER NOT NULL DEFAULT 0 CHECK (included >= 0),
    amount    INTEGER NOT NULL CHECK (amount >= 0),
    currency  TEXT    NOT NULL COLLATE BINARY CHECK (length(currency) = 3),
    carry     INTEGER NOT NULL DEFAULT 0 CHECK (carry >= 0),
    entry_id  INTEGER,
    bill_id   INTEGER,
    at        INTEGER NOT NULL,
    product   TEXT    NOT NULL DEFAULT '' COLLATE BINARY CHECK (length(product) <= 32)
) STRICT;
CREATE INDEX usage_charges_bill ON usage_charges (bill_id);
CREATE INDEX usage_charges_at ON usage_charges (at);
CREATE INDEX usage_charges_user ON usage_charges (user_id, product, meter, hour_from);

-- The services each product with meters grants a funded account (its own `services`, with
-- direct connections when they include the relay), rewritten from the configuration when the
-- server starts (`metering::keep_services`). No two products with meters grant the same
-- metered service. Service checks read it (`services.rs`).
CREATE TABLE metered_services (
    product TEXT NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    service TEXT NOT NULL COLLATE BINARY
                 CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay')),
    PRIMARY KEY (product, service)
) STRICT;
CREATE INDEX metered_services_service ON metered_services (service);

-- ---------------------------------------------------------------------------------------------
-- Organizations and their seats (template T6, `crates/server/core/src/organizations.rs`)

-- An organization: a name, the account that pays for it (`payer_id`) and the account that
-- holds what it buys (`holder_id`): an account of its own that cannot sign in (disabled, no
-- password, no identity), under whose id the commerce engine keeps the organization's
-- entitlements, orders, billing account and bills like any account's. Neither reference has a
-- referential action: an account that pays for an organization cannot be deleted (D19), and a
-- holder goes only with its organization (`organizations::dissolve`). An account pays for one
-- organization at most. Ids come from `id_sequences`.
CREATE TABLE organizations (
    id         INTEGER NOT NULL PRIMARY KEY,
    name       TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    holder_id  INTEGER NOT NULL UNIQUE REFERENCES users (id),
    payer_id   INTEGER NOT NULL UNIQUE REFERENCES users (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

-- The members of each organization, its payer included: accounts that accepted an invitation
-- (or that an admin made its payer). An account belongs to one organization at most; deleting
-- it, or its organization, removes the row.
CREATE TABLE organization_members (
    org_id    INTEGER NOT NULL REFERENCES organizations (id) ON DELETE CASCADE,
    user_id   INTEGER NOT NULL UNIQUE REFERENCES users (id) ON DELETE CASCADE,
    joined_at INTEGER NOT NULL,
    PRIMARY KEY (org_id, user_id)
) STRICT;

-- Invitations to join an organization: a code (and the link that carries it) for one account,
-- valid until `expires_at` and once (`used_by`, `used_at`). The payer sees and withdraws them
-- (deleting the row), so the code is kept in clear, like gift codes. Ids come from
-- `id_sequences`.
CREATE TABLE organization_invitations (
    id         INTEGER NOT NULL PRIMARY KEY,
    org_id     INTEGER NOT NULL REFERENCES organizations (id) ON DELETE CASCADE,
    code       TEXT    NOT NULL UNIQUE COLLATE BINARY CHECK (length(code) BETWEEN 1 AND 32),
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_by    INTEGER REFERENCES users (id) ON DELETE SET NULL,
    used_at    INTEGER,
    CHECK (expires_at > created_at)
) STRICT;
CREATE INDEX organization_invitations_org ON organization_invitations (org_id, id);

-- The seats the payer assigned: member `user_id` uses the organization's entitlement to
-- `product` (the holder's) as if it held it. A member leaving takes its seats with it.
CREATE TABLE organization_seats (
    org_id      INTEGER NOT NULL,
    product     TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    user_id     INTEGER NOT NULL,
    assigned_at INTEGER NOT NULL,
    PRIMARY KEY (org_id, product, user_id),
    FOREIGN KEY (org_id, user_id) REFERENCES organization_members (org_id, user_id)
        ON DELETE CASCADE
) STRICT;
CREATE INDEX organization_seats_user ON organization_seats (user_id, product);

-- The history of organizations' seats (D41): who used which organization's entitlement to
-- which product through a seat, from when to when, and why it ended. A row opens when a seat is
-- assigned while the organization's entitlement is active, or when that entitlement is active
-- again (renewed) for a seat still assigned; it ends (`ended_at`, `reason`) when the payer or
-- an admin takes the seat back (`taken_back`), the member leaves (`left`) or is removed
-- (`removed`), the organization has fewer seats than it assigned (`reduced`), its entitlement
-- ends (`lapsed`, the assignment stays) or it is dissolved (`dissolved`). One row per member,
-- organization and product is open at a time. `tier` is the tier the seat gives, or gave last.
-- `org_id` has no foreign key and `org_name` keeps the organization's name (its latest while
-- the row is open): the history outlives a dissolved organization. The quota review reads it:
-- file services a seat gave and no longer gives start the grace period of D18 like a tier of
-- the account's own. `notice_due` is 1 while the member is still to be told by mail that the
-- seat ended (every reason but `left`). Deleting the member deletes its rows. Ids come from
-- `id_sequences`.
CREATE TABLE organization_seat_history (
    id         INTEGER NOT NULL PRIMARY KEY,
    org_id     INTEGER NOT NULL,
    org_name   TEXT    NOT NULL CHECK (length(org_name) BETWEEN 1 AND 64),
    product    TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    tier       TEXT    NOT NULL COLLATE BINARY CHECK (length(tier) BETWEEN 1 AND 32),
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    ended_at   INTEGER,
    reason     TEXT    COLLATE BINARY
                       CHECK (reason IN ('taken_back', 'left', 'removed', 'reduced', 'lapsed',
                                         'dissolved')),
    notice_due INTEGER NOT NULL DEFAULT 0 CHECK (notice_due IN (0, 1)),
    CHECK ((ended_at IS NULL) = (reason IS NULL)),
    CHECK (ended_at IS NULL OR ended_at >= started_at),
    CHECK (notice_due = 0 OR ended_at IS NOT NULL)
) STRICT;
CREATE INDEX organization_seat_history_user ON organization_seat_history (user_id, ended_at);
CREATE INDEX organization_seat_history_seat
    ON organization_seat_history (org_id, product, user_id, ended_at);
CREATE INDEX organization_seat_history_notices
    ON organization_seat_history (notice_due, ended_at);

-- When a member's metered usage of a product stopped being paid by an organization that pays
-- it afterwards: the member left or was removed, the organization was dissolved, or it stopped
-- being postpaid for the product. The quota review (`quota.rs`, `closed_services`) reads it:
-- file services that organization's metering opened and nothing opens now start the grace
-- period of D18, as when a seat ends (D41). One row per account and product, the latest end;
-- `org_id` is the organization's then, which may be gone.
CREATE TABLE postpaid_membership_ends (
    user_id  INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    product  TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    org_id   INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, product)
) STRICT;

-- ---------------------------------------------------------------------------------------------
-- Plugins and periodic jobs (`crates/server/core/src/plugin_store.rs`, `events.rs`,
-- `leases.rs`)

-- The key-value store of plugins (the `store` import of `wit/imports.wit`). Each plugin has its
-- own keys: `owner` is `payment:<channel>` or `product:<slug>`, so a channel and a product of
-- the same name stay apart. Keys and values are the plugin's: keys are UTF-8 text of 1 to 255
-- bytes, compared byte for byte; values are at most 64 KiB; a plugin holds at most 10 000 keys
-- that have not expired (all checked by the code). Expired keys read as missing and are deleted
-- by the janitor. The rows of a plugin stay when it is removed from the configuration, so that
-- adding it again finds them.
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

-- The products whose plugin takes events (`on-event`), as the server that loaded the plugins
-- last wrote them. Only these products get events: the outbox stays empty for the others.
CREATE TABLE event_listeners (
    product TEXT    NOT NULL PRIMARY KEY COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    since   INTEGER NOT NULL
) STRICT;

-- The outbox of product events (`wit/product.wit`, interface `events`): written in the same
-- transaction as the change they tell of, delivered to the product's plugin by the janitor, in
-- the order of `id` per product and account, at least once. `user_id` has no foreign key:
-- `account.deleted` outlives the account. `kind` is the event's kind (`order.paid`, ...),
-- `payload` its facts as JSON, `at` when it happened. A delivered event is deleted; one that
-- failed is tried again at `next_at` (`attempts` so far, `last_error` the latest failure), and
-- is `dead` once it failed for 7 days, until an admin retries it. `holder` and
-- `claimed_until` claim it for one instance while it is delivered. Ids come from
-- `id_sequences`.
CREATE TABLE plugin_events (
    id            INTEGER NOT NULL PRIMARY KEY,
    product       TEXT    NOT NULL COLLATE BINARY CHECK (length(product) BETWEEN 1 AND 32),
    user_id       INTEGER NOT NULL,
    kind          TEXT    NOT NULL COLLATE BINARY CHECK (length(kind) BETWEEN 1 AND 32),
    payload       TEXT    NOT NULL CHECK (length(payload) <= 4096),
    at            INTEGER NOT NULL,
    state         TEXT    NOT NULL DEFAULT 'pending' COLLATE BINARY
                          CHECK (state IN ('pending', 'dead')),
    attempts      INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_at       INTEGER NOT NULL,
    last_error    TEXT    CHECK (last_error IS NULL OR length(last_error) <= 1024),
    holder        TEXT    COLLATE BINARY CHECK (holder IS NULL OR length(holder) <= 64),
    claimed_until INTEGER
) STRICT;
CREATE INDEX plugin_events_due ON plugin_events (state, next_at);
CREATE INDEX plugin_events_account ON plugin_events (product, user_id, id);

-- The leases of periodic jobs (the janitor's passes, reminders, events, payment queries): an
-- instance runs a job only while it holds its lease, claimed with a conditional UPDATE, so
-- that several instances can run the janitor and each job runs once at a time.
CREATE TABLE job_leases (
    job    TEXT    NOT NULL PRIMARY KEY COLLATE BINARY CHECK (length(job) BETWEEN 1 AND 64),
    holder TEXT    NOT NULL COLLATE BINARY CHECK (length(holder) <= 64),
    until  INTEGER NOT NULL
) STRICT;
