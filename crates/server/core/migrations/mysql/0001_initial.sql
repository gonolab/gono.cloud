-- Schema of Gono Cloud 4.0.0 on MySQL 5.7.44 or later: the twin of `../sqlite/0001_initial.sql`.
--
-- Both files have the same tables, columns, keys and cascades, and the rules in the header of
-- the SQLite file apply here as well; its comments explain what the tables are for. This file
-- explains only where MySQL differs:
--
-- - Every table is InnoDB with the DYNAMIC row format (index keys of up to 3072 bytes) and
--   utf8mb4 with the `utf8mb4_bin` collation.
-- - Text that is compared byte for byte (BINARY collation in SQLite: paths, usernames, keys) is
--   VARBINARY, because `utf8mb4_bin` ignores trailing spaces in comparisons ('a' = 'a ') in
--   MySQL 5.7. Its values are UTF-8, and queries read them through `db::Text`. Paths hold at
--   most 4096 bytes (`gono_server_core::path::MAX_PATH_BYTES`, checked before a path is
--   stored); S3 spellings of paths three times that, the most a spelling whose NFC is such a
--   path can have. Text that never holds spaces (product slugs, plans, email addresses) is
--   VARCHAR: `utf8mb4_bin` compares it byte for byte.
-- - Index keys have at most 3072 bytes, so a long path cannot be a key. Unique keys on paths
--   use the SHA-256 of the path (a stored generated column), and subtree range scans
--   (`rel_path >= ? AND rel_path < ?`) use an index on the first 3000 bytes of the path, which
--   MySQL then checks against the whole path. Rule 3 of the SQLite file holds unchanged.
-- - Booleans are INT 0/1 and ids, sizes and timestamps BIGINT: the `Any` driver of sqlx reads
--   neither TINYINT nor DECIMAL.
-- - Ids come from `id_sequences` as in SQLite; there is no AUTO_INCREMENT.
-- - MySQL 5.7 parses CHECK constraints but does not enforce them. They are kept where MySQL
--   accepts their syntax, as documentation; the code keeps every one of them. MySQL 8.0.16
--   and later enforce them, and refuse one on a column whose foreign key has a referential
--   action (error 3823): such a column has none here (so `codes` lacks the CHECK that a
--   redeemed code has the time of its redemption). Partial indexes are plain indexes,
--   expression indexes indexes on generated columns.
-- - MySQL 8.0.16 and later name a CHECK without a name `<table>_chk_<n>`, numbered in the order
--   the table writes its CHECKs. A few tables write out the names of all their CHECKs, some of
--   them named after the rule they keep (`users_created_via`, `orders_plan`). A later migration
--   that changes a CHECK drops it by its name, on 8.0.16 and later only (5.7 keeps none).
-- - TEXT and BLOB columns cannot have defaults in MySQL 5.7; the code always writes them.
-- - `write_lock` exists only here: every write transaction locks its one row first, which
--   serializes writers across processes the way SQLite's single writer does
--   (`gono_server_core::db::begin_immediate`).
-- - The column `key` of `s3_uploads` is a reserved word in MySQL, quoted with backticks
--   (which SQLite accepts as well) wherever it is named. `open`, `hour` and `instance` of
--   `usage_counters` are keywords of MySQL but not reserved ones.
-- - Columns are in the SQLite file's order, but for `product` of `credit_entries` and
--   `usage_charges`, which follows `user_id` here, and the generated columns that stand in for
--   SQLite's keys on paths and expressions, which come last.

-- ---------------------------------------------------------------------------------------------
-- Ids and settings

CREATE TABLE id_sequences (
    name    VARCHAR(64) NOT NULL PRIMARY KEY,
    last_id BIGINT      NOT NULL,
    CHECK (last_id >= 0)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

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

-- The row every write transaction locks first (`SELECT ... FOR UPDATE`), so that one writer
-- at a time changes the database, across all processes, as with SQLite.
CREATE TABLE write_lock (
    id INT NOT NULL PRIMARY KEY,
    CHECK (id = 1)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO write_lock (id) VALUES (1);

CREATE TABLE settings (
    name  VARCHAR(64)   NOT NULL PRIMARY KEY,
    value VARCHAR(1024) NOT NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

INSERT INTO settings (name, value)
    VALUES ('instance_id', CONCAT('oc', LOWER(HEX(RANDOM_BYTES(5)))));

-- ---------------------------------------------------------------------------------------------
-- Accounts and their credentials

CREATE TABLE users (
    id            BIGINT        NOT NULL PRIMARY KEY,
    -- `gono_server_core::Username`: at most 64 bytes.
    username      VARBINARY(64) NOT NULL UNIQUE,
    display_name  VARCHAR(255)  NOT NULL,
    password_hash VARCHAR(255),
    enabled       INT           NOT NULL DEFAULT 1,
    is_admin      INT           NOT NULL DEFAULT 0,
    created_at    BIGINT        NOT NULL,
    updated_at    BIGINT        NOT NULL,
    created_via   VARCHAR(8)    NOT NULL,
    deleting_at   BIGINT,
    -- VARCHAR rather than VARBINARY: addresses are lower-cased ASCII without spaces, so
    -- `utf8mb4_bin`, which ignores trailing spaces, compares them byte for byte.
    email         VARCHAR(254)  UNIQUE,
    service_files  INT NOT NULL DEFAULT 0,
    service_webdav INT NOT NULL DEFAULT 0,
    service_s3     INT NOT NULL DEFAULT 0,
    service_direct INT NOT NULL DEFAULT 0,
    service_relay  INT NOT NULL DEFAULT 0,
    CONSTRAINT users_chk_1 CHECK (enabled IN (0, 1)),
    CONSTRAINT users_chk_2 CHECK (is_admin IN (0, 1)),
    CONSTRAINT users_created_via
        CHECK (created_via IN ('admin', 'cli', 'wechat', 'google', 'github', 'email', 'phone',
                               'huawei', 'apple')),
    CONSTRAINT users_chk_4 CHECK (deleting_at IS NULL OR enabled = 0),
    CONSTRAINT users_chk_5
        CHECK (email IS NULL OR (LENGTH(email) BETWEEN 3 AND 254 AND email = LOWER(email))),
    CONSTRAINT users_chk_6 CHECK (service_files IN (0, 1)),
    CONSTRAINT users_chk_7 CHECK (service_webdav IN (0, 1)),
    CONSTRAINT users_chk_8 CHECK (service_s3 IN (0, 1)),
    CONSTRAINT users_chk_9 CHECK (service_direct IN (0, 1)),
    CONSTRAINT users_chk_10 CHECK (service_relay IN (0, 1)),
    CONSTRAINT users_chk_11 CHECK (service_relay = 0 OR service_direct = 1)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE app_passwords (
    id            BIGINT        NOT NULL PRIMARY KEY,
    user_id       BIGINT        NOT NULL,
    kind          VARCHAR(8)    NOT NULL DEFAULT 'dav',
    token_hash    BINARY(32)    UNIQUE,
    -- `GONO` and 16 characters.
    access_key_id VARBINARY(20) UNIQUE,
    secret_sealed VARBINARY(1024),
    label         VARCHAR(255)  NOT NULL,
    created_at    BIGINT        NOT NULL,
    expires_at    BIGINT,
    last_used_at  BIGINT,
    CHECK (kind IN ('dav', 's3')),
    CHECK (token_hash IS NULL OR LENGTH(token_hash) = 32),
    CHECK (
        (kind = 'dav' AND token_hash IS NOT NULL AND access_key_id IS NULL
            AND secret_sealed IS NULL)
        OR (kind = 's3' AND token_hash IS NULL AND access_key_id IS NOT NULL
            AND secret_sealed IS NOT NULL)
    ),
    INDEX app_passwords_user_id (user_id),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE app_password_scopes (
    app_password_id BIGINT          NOT NULL,
    mount_path      VARBINARY(4096) NOT NULL,
    storage_path    VARBINARY(4096) NOT NULL,
    permission      VARCHAR(4)      NOT NULL,
    -- The primary key of SQLite, (app_password_id, mount_path), with the path's digest.
    mount_hash      BINARY(32)      AS (UNHEX(SHA2(mount_path, 256))) STORED NOT NULL,
    CHECK (permission IN ('view', 'full')),
    PRIMARY KEY (app_password_id, mount_hash),
    FOREIGN KEY (app_password_id) REFERENCES app_passwords (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE two_factor (
    user_id    BIGINT          NOT NULL PRIMARY KEY,
    secret     VARBINARY(1024) NOT NULL,
    last_step  BIGINT          NOT NULL DEFAULT 0,
    enabled_at BIGINT          NOT NULL,
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE recovery_codes (
    user_id   BIGINT     NOT NULL,
    code_hash BINARY(32) NOT NULL,
    used_at   BIGINT,
    CHECK (LENGTH(code_hash) = 32),
    PRIMARY KEY (user_id, code_hash),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- See the SQLite schema: `code_hash` and `client_binding` are keyed digests, and only reset
-- codes have a `client_binding` and a `client_net`.
CREATE TABLE email_codes (
    id             BIGINT       NOT NULL PRIMARY KEY,
    user_id        BIGINT       NOT NULL,
    purpose        VARCHAR(8)   NOT NULL,
    email          VARCHAR(254) NOT NULL,
    code_hash      BINARY(32)   NOT NULL,
    client_binding BINARY(32),
    client_net     VARCHAR(64),
    created_at     BIGINT       NOT NULL,
    expires_at     BIGINT       NOT NULL,
    attempts       BIGINT       NOT NULL DEFAULT 0,
    CHECK (purpose IN ('bind', 'reset')),
    CHECK (LENGTH(email) BETWEEN 3 AND 254),
    CHECK (LENGTH(code_hash) = 32),
    CHECK (client_binding IS NULL OR LENGTH(client_binding) = 32),
    CHECK (client_net IS NULL OR LENGTH(client_net) BETWEEN 1 AND 64),
    CHECK ((purpose = 'reset') = (client_binding IS NOT NULL AND client_net IS NOT NULL)),
    CHECK ((client_binding IS NULL) = (client_net IS NULL)),
    CHECK (attempts >= 0),
    INDEX email_codes_user (user_id, purpose, created_at),
    INDEX email_codes_created_at (created_at),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- ---------------------------------------------------------------------------------------------
-- Files: WebDAV, the Nextcloud surface and the S3 API

CREATE TABLE files (
    id            BIGINT           NOT NULL PRIMARY KEY,
    owner_id      BIGINT           NOT NULL,
    rel_path      VARBINARY(4096)  NOT NULL,
    is_dir        INT              NOT NULL,
    etag          VARCHAR(64)      NOT NULL,
    mtime_ns      BIGINT           NOT NULL,
    size          BIGINT           NOT NULL DEFAULT 0,
    favorite      INT              NOT NULL DEFAULT 0,
    creation_time BIGINT           NOT NULL DEFAULT 0,
    s3_path       VARBINARY(12288),
    md5           BINARY(16),
    -- The unique key of SQLite, (owner_id, rel_path), with the path's digest.
    path_hash     BINARY(32)       AS (UNHEX(SHA2(rel_path, 256))) STORED NOT NULL,
    -- The expression SQLite's `files_s3_listing` indexes; S3 listings on MySQL name this
    -- column instead of the expression.
    s3_key        VARBINARY(12288) AS (COALESCE(s3_path, rel_path)) STORED NOT NULL,
    CHECK (is_dir IN (0, 1)),
    CHECK (size >= 0),
    CHECK (favorite IN (0, 1)),
    CHECK (creation_time >= 0),
    CHECK (md5 IS NULL OR LENGTH(md5) = 16),
    UNIQUE files_owner_path (owner_id, path_hash),
    -- Subtree range scans (rule 3).
    INDEX files_owner_rel_path (owner_id, rel_path(3000)),
    -- Favorites lookup for the `filter-files` REPORT (a partial index in SQLite).
    INDEX files_favorites (owner_id, favorite, rel_path(3000)),
    -- S3 listings: file rows in the byte order of their S3 spelling.
    INDEX files_s3_listing (owner_id, is_dir, s3_key(3000)),
    FOREIGN KEY (owner_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE dead_props (
    file_id   BIGINT     NOT NULL,
    -- Byte-compared like SQLite's TEXT, and as long as a request body allows.
    namespace BLOB       NOT NULL,
    name      BLOB       NOT NULL,
    xml       MEDIUMBLOB NOT NULL,
    -- The primary key of SQLite, (file_id, namespace, name), with the digest of the two names;
    -- the length prefix keeps ('a', 'bc') and ('ab', 'c') apart.
    prop_hash BINARY(32) AS (UNHEX(SHA2(CONCAT(LENGTH(namespace), ':', namespace, name), 256)))
              STORED NOT NULL,
    PRIMARY KEY (file_id, prop_hash),
    FOREIGN KEY (file_id) REFERENCES files (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE change_log (
    id           BIGINT          NOT NULL PRIMARY KEY,
    owner_id     BIGINT          NOT NULL,
    file_id      BIGINT          NOT NULL,
    rel_path     VARBINARY(4096) NOT NULL,
    old_rel_path VARBINARY(4096),
    operation    VARCHAR(8)      NOT NULL,
    changed_at   BIGINT          NOT NULL,
    CHECK (operation IN ('create', 'modify', 'delete', 'move')),
    CHECK ((operation = 'move') = (old_rel_path IS NOT NULL)),
    INDEX change_log_owner (owner_id, id),
    FOREIGN KEY (owner_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE locks (
    token      VARBINARY(255)  NOT NULL PRIMARY KEY,
    owner_id   BIGINT          NOT NULL,
    rel_path   VARBINARY(4096) NOT NULL,
    principal  VARCHAR(255),
    owner_xml  MEDIUMBLOB,
    shared     INT             NOT NULL,
    deep       INT             NOT NULL,
    created_at BIGINT          NOT NULL,
    timeout_at BIGINT          NOT NULL,
    CHECK (shared IN (0, 1)),
    CHECK (deep IN (0, 1)),
    INDEX locks_owner_path (owner_id, rel_path(3000)),
    INDEX locks_timeout_at (timeout_at),
    FOREIGN KEY (owner_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE upload_sessions (
    owner_id    BIGINT          NOT NULL,
    -- Chosen by the client: at most 255 bytes (the Nextcloud chunking code checks).
    upload_id   VARBINARY(255)  NOT NULL,
    target_path VARBINARY(4096),
    total_size  BIGINT,
    created_at  BIGINT          NOT NULL,
    updated_at  BIGINT          NOT NULL,
    expires_at  BIGINT          NOT NULL,
    bytes       BIGINT          NOT NULL DEFAULT 0,
    CHECK (total_size IS NULL OR total_size >= 0),
    CHECK (bytes >= 0),
    PRIMARY KEY (owner_id, upload_id),
    INDEX upload_sessions_expires_at (expires_at),
    FOREIGN KEY (owner_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE direct_downloads (
    token_hash      BINARY(32) NOT NULL PRIMARY KEY,
    app_password_id BIGINT     NOT NULL,
    file_id         BIGINT     NOT NULL,
    created_at      BIGINT     NOT NULL,
    expires_at      BIGINT     NOT NULL,
    INDEX direct_downloads_app_password_id (app_password_id),
    INDEX direct_downloads_file_id (file_id),
    INDEX direct_downloads_expires_at (expires_at),
    FOREIGN KEY (app_password_id) REFERENCES app_passwords (id) ON DELETE CASCADE,
    FOREIGN KEY (file_id) REFERENCES files (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE s3_buckets (
    id             BIGINT        NOT NULL PRIMARY KEY,
    name           VARBINARY(63) NOT NULL UNIQUE,
    owner_id       BIGINT        NOT NULL,
    root_file_id   BIGINT        NOT NULL UNIQUE,
    anonymous      VARCHAR(16)   NOT NULL DEFAULT 'private',
    anonymous_list INT           NOT NULL DEFAULT 0,
    cors           MEDIUMTEXT,
    tags           MEDIUMTEXT,
    lifecycle      MEDIUMTEXT,
    website        MEDIUMTEXT,
    created_at     BIGINT        NOT NULL,
    CHECK (anonymous IN ('private', 'acl', 'public-read')),
    CHECK (anonymous_list IN (0, 1)),
    CHECK (cors IS NULL OR JSON_VALID(cors)),
    CHECK (tags IS NULL OR JSON_VALID(tags)),
    CHECK (lifecycle IS NULL OR JSON_VALID(lifecycle)),
    CHECK (website IS NULL OR JSON_VALID(website)),
    INDEX s3_buckets_owner_id (owner_id),
    FOREIGN KEY (owner_id) REFERENCES users (id) ON DELETE CASCADE,
    FOREIGN KEY (root_file_id) REFERENCES files (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE s3_key_grants (
    app_password_id BIGINT     NOT NULL,
    bucket_id       BIGINT,
    permission      VARCHAR(4) NOT NULL,
    -- SQLite's `ifnull(bucket_id, 0)` index. VIRTUAL: MySQL forbids a stored generated column
    -- on a base column with a cascading foreign key.
    bucket_key      BIGINT     AS (IFNULL(bucket_id, 0)) VIRTUAL,
    CHECK (permission IN ('view', 'full')),
    UNIQUE s3_key_grants_key_bucket (app_password_id, bucket_key),
    INDEX s3_key_grants_bucket_id (bucket_id),
    FOREIGN KEY (app_password_id) REFERENCES app_passwords (id) ON DELETE CASCADE,
    FOREIGN KEY (bucket_id) REFERENCES s3_buckets (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE s3_uploads (
    upload_id          VARBINARY(32)   NOT NULL PRIMARY KEY,
    bucket_id          BIGINT          NOT NULL,
    -- An S3 key: at most 1024 bytes.
    `key`              VARBINARY(1024) NOT NULL,
    meta               MEDIUMTEXT      NOT NULL,
    created_at         BIGINT          NOT NULL,
    expires_at         BIGINT          NOT NULL,
    completed_etag     VARCHAR(64),
    completed_checksum VARCHAR(255),
    INDEX s3_uploads_bucket_key (bucket_id, `key`),
    INDEX s3_uploads_expires_at (expires_at),
    FOREIGN KEY (bucket_id) REFERENCES s3_buckets (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE s3_upload_parts (
    upload_id   VARBINARY(32) NOT NULL,
    part_number INT           NOT NULL,
    file_name   VARCHAR(255)  NOT NULL,
    etag        VARCHAR(64)   NOT NULL,
    size        BIGINT        NOT NULL,
    uploaded_at BIGINT        NOT NULL,
    checksum    VARCHAR(255),
    CHECK (part_number BETWEEN 1 AND 10000),
    CHECK (size >= 0),
    PRIMARY KEY (upload_id, part_number),
    FOREIGN KEY (upload_id) REFERENCES s3_uploads (upload_id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE object_meta (
    file_id             BIGINT       NOT NULL PRIMARY KEY,
    s3_etag             VARCHAR(64),
    public_read         INT          NOT NULL DEFAULT 0,
    content_type        TEXT,
    content_encoding    TEXT,
    content_disposition TEXT,
    content_language    TEXT,
    cache_control       TEXT,
    expires             TEXT,
    -- SQLite's default is '{}'; here every INSERT names a value.
    user_meta           MEDIUMTEXT   NOT NULL,
    checksum_algorithm  VARCHAR(16),
    checksum_value      VARCHAR(255),
    checksum_type       VARCHAR(16),
    -- SQLite's default is '{}'; here every INSERT names a value.
    tags                MEDIUMTEXT   NOT NULL,
    written_at          BIGINT,
    CHECK (public_read IN (0, 1)),
    CHECK (checksum_type IN ('FULL_OBJECT', 'COMPOSITE')),
    CHECK ((checksum_algorithm IS NULL) = (checksum_value IS NULL)),
    CHECK (checksum_type IS NULL OR checksum_algorithm IS NOT NULL),
    FOREIGN KEY (file_id) REFERENCES files (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE object_parts (
    file_id     BIGINT       NOT NULL,
    part_number INT          NOT NULL,
    size        BIGINT       NOT NULL,
    checksum    VARCHAR(255),
    CHECK (part_number BETWEEN 1 AND 10000),
    CHECK (size >= 0),
    PRIMARY KEY (file_id, part_number),
    FOREIGN KEY (file_id) REFERENCES object_meta (file_id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE storage_usage (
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

-- ---------------------------------------------------------------------------------------------
-- Devices and remote access

CREATE TABLE login_flows (
    id                 BIGINT       NOT NULL PRIMARY KEY,
    poll_token_hash    BINARY(32)   NOT NULL UNIQUE,
    login_token_hash   BINARY(32)   NOT NULL UNIQUE,
    client_name        TEXT         NOT NULL,
    granted_user_id    BIGINT,
    granted_client_ip  VARCHAR(64),
    created_at         BIGINT       NOT NULL,
    expires_at         BIGINT       NOT NULL,
    device_endpoint_id BINARY(32),
    device_product     VARCHAR(255),
    device_platform    VARCHAR(255),
    device_version     VARCHAR(255),
    device_challenge   BINARY(32),
    -- Why the consent page refused a device registration; see the SQLite schema.
    refusal            VARCHAR(32),
    CHECK (LENGTH(poll_token_hash) = 32),
    CHECK (LENGTH(login_token_hash) = 32),
    CHECK ((device_endpoint_id IS NULL) = (device_challenge IS NULL)),
    INDEX login_flows_expires_at (expires_at),
    FOREIGN KEY (granted_user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE devices (
    id                 BIGINT        NOT NULL PRIMARY KEY,
    user_id            BIGINT        NOT NULL,
    endpoint_id        BINARY(32)    NOT NULL UNIQUE,
    -- No ON DELETE action, as in SQLite. InnoDB checks it at once rather than at the end of the
    -- statement, so deleting an account deletes its devices first (`users::delete`).
    app_password_id    BIGINT        UNIQUE,
    product            VARCHAR(32)   NOT NULL,
    platform           VARCHAR(32)   NOT NULL,
    name               VARCHAR(255)  NOT NULL,
    version            VARCHAR(255)  NOT NULL DEFAULT '',
    accept_remote      INT           NOT NULL DEFAULT 0,
    unattended         INT           NOT NULL DEFAULT 0,
    services           VARCHAR(4096) NOT NULL DEFAULT '[]',
    pairing_open_until BIGINT,
    registered_at      BIGINT        NOT NULL,
    last_seen_at       BIGINT,
    revoked_at         BIGINT,
    left_at            BIGINT,
    CHECK (LENGTH(endpoint_id) = 32),
    CHECK (accept_remote IN (0, 1)),
    CHECK (unattended IN (0, 1)),
    CHECK ((app_password_id IS NOT NULL) = (revoked_at IS NULL AND left_at IS NULL)),
    INDEX devices_user_id (user_id),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE,
    FOREIGN KEY (app_password_id) REFERENCES app_passwords (id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE revoked_keys (
    endpoint_id BINARY(32) NOT NULL PRIMARY KEY,
    revoked_at  BIGINT     NOT NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE retired_usernames (
    username   VARBINARY(64) NOT NULL PRIMARY KEY,
    retired_at BIGINT        NOT NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE device_events (
    seq        BIGINT      NOT NULL PRIMARY KEY,
    user_id    BIGINT      NOT NULL,
    kind       VARCHAR(32) NOT NULL,
    body       MEDIUMTEXT  NOT NULL,
    created_at BIGINT      NOT NULL,
    product    VARCHAR(32) NOT NULL,
    CHECK (kind IN ('device.added', 'device.revoked', 'pair.approved')),
    INDEX device_events_user_id (user_id, seq),
    INDEX device_events_created_at (created_at),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE device_approvals (
    approver_id BIGINT NOT NULL,
    subject_id  BIGINT NOT NULL,
    approved_at BIGINT NOT NULL,
    PRIMARY KEY (approver_id, subject_id),
    INDEX device_approvals_subject_id (subject_id),
    FOREIGN KEY (approver_id) REFERENCES devices (id) ON DELETE CASCADE,
    FOREIGN KEY (subject_id) REFERENCES devices (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE revocations_applied (
    revoked_device_id BIGINT NOT NULL,
    device_id         BIGINT NOT NULL,
    applied_at        BIGINT NOT NULL,
    PRIMARY KEY (revoked_device_id, device_id),
    INDEX revocations_applied_device_id (device_id),
    FOREIGN KEY (revoked_device_id) REFERENCES devices (id) ON DELETE CASCADE,
    FOREIGN KEY (device_id) REFERENCES devices (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE audit_log (
    id        BIGINT      NOT NULL PRIMARY KEY,
    user_id   BIGINT,
    at        BIGINT      NOT NULL,
    kind      VARCHAR(64) NOT NULL,
    actor     VARCHAR(16) NOT NULL,
    device    BINARY(32),
    peer      BINARY(32),
    client_ip VARCHAR(64),
    -- SQLite's default is '{}'; here every INSERT names a value.
    details   MEDIUMTEXT  NOT NULL,
    CHECK (device IS NULL OR LENGTH(device) = 32),
    CHECK (peer IS NULL OR LENGTH(peer) = 32),
    INDEX audit_log_user_id (user_id, id),
    INDEX audit_log_at (at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- ---------------------------------------------------------------------------------------------
-- Signing in: web sessions, sign-in codes, third-party identities and the WeChat mini program

CREATE TABLE web_sessions (
    id           BIGINT     NOT NULL PRIMARY KEY,
    token_hash   BINARY(32) NOT NULL UNIQUE,
    user_id      BIGINT     NOT NULL,
    created_at   BIGINT     NOT NULL,
    last_seen_at BIGINT     NOT NULL,
    expires_at   BIGINT     NOT NULL,
    INDEX web_sessions_user_id (user_id),
    INDEX web_sessions_expires_at (expires_at),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE sign_in_codes (
    id             BIGINT       NOT NULL PRIMARY KEY,
    channel        VARCHAR(8)   NOT NULL,
    -- VARCHAR as `users.email`: addresses are stored without spaces, so `utf8mb4_bin` compares
    -- them byte for byte.
    address        VARCHAR(254) NOT NULL,
    code_hash      BINARY(32)   NOT NULL,
    client_binding BINARY(32)   NOT NULL,
    client_net     VARCHAR(64)  NOT NULL,
    created_at     BIGINT       NOT NULL,
    expires_at     BIGINT       NOT NULL,
    attempts       BIGINT       NOT NULL DEFAULT 0,
    CHECK (channel IN ('email', 'phone')),
    CHECK (LENGTH(address) BETWEEN 3 AND 254),
    CHECK (LENGTH(code_hash) = 32),
    CHECK (LENGTH(client_binding) = 32),
    CHECK (LENGTH(client_net) BETWEEN 1 AND 64),
    CHECK (attempts >= 0),
    INDEX sign_in_codes_address (channel, address, created_at),
    INDEX sign_in_codes_net (client_net, created_at),
    INDEX sign_in_codes_created_at (created_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- Realms, subjects, AppIDs and unionids are VARBINARY: they are compared byte for byte.
CREATE TABLE external_identities (
    id           BIGINT         NOT NULL PRIMARY KEY,
    user_id      BIGINT         NOT NULL,
    provider     VARCHAR(8)     NOT NULL,
    realm        VARBINARY(64)  NOT NULL,
    subject      VARBINARY(255) NOT NULL,
    unionid      VARBINARY(128),
    label        VARCHAR(255)   NOT NULL,
    created_at   BIGINT         NOT NULL,
    last_seen_at BIGINT         NOT NULL,
    CHECK (provider IN ('wechat', 'google', 'github')),
    CHECK (LENGTH(realm) BETWEEN 1 AND 64),
    CHECK (LENGTH(subject) BETWEEN 1 AND 255),
    CHECK (unionid IS NULL OR LENGTH(unionid) BETWEEN 1 AND 128),
    CHECK (unionid IS NULL OR provider = 'wechat'),
    UNIQUE KEY external_identities_subject (provider, realm, subject),
    UNIQUE KEY external_identities_user (user_id, provider, realm),
    INDEX external_identities_unionid (provider, unionid),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE wechat_bind_tickets (
    id          BIGINT     NOT NULL PRIMARY KEY,
    ticket_hash BINARY(32) NOT NULL UNIQUE,
    user_id     BIGINT     NOT NULL,
    created_at  BIGINT     NOT NULL,
    expires_at  BIGINT     NOT NULL,
    CHECK (LENGTH(ticket_hash) = 32),
    INDEX wechat_bind_tickets_user_id (user_id),
    INDEX wechat_bind_tickets_expires_at (expires_at),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE pending_identities (
    id             BIGINT         NOT NULL PRIMARY KEY,
    token_hash     BINARY(32)     NOT NULL UNIQUE,
    holder         VARCHAR(16)    NOT NULL,
    provider       VARCHAR(8)     NOT NULL,
    realm          VARBINARY(64)  NOT NULL,
    subject        VARBINARY(255) NOT NULL,
    unionid        VARBINARY(128),
    label          VARCHAR(255)   NOT NULL,
    email          VARCHAR(254),
    email_verified INT            NOT NULL DEFAULT 0,
    name           VARCHAR(255),
    created_at     BIGINT         NOT NULL,
    expires_at     BIGINT         NOT NULL,
    CHECK (LENGTH(token_hash) = 32),
    CHECK (holder IN ('mini_program', 'web')),
    CHECK (provider IN ('wechat', 'google', 'github')),
    CHECK (LENGTH(realm) BETWEEN 1 AND 64),
    CHECK (LENGTH(subject) BETWEEN 1 AND 255),
    CHECK (unionid IS NULL OR LENGTH(unionid) BETWEEN 1 AND 128),
    CHECK (email IS NULL OR LENGTH(email) BETWEEN 3 AND 254),
    CHECK (email_verified IN (0, 1)),
    CHECK (unionid IS NULL OR provider = 'wechat'),
    INDEX pending_identities_subject (provider, realm, subject),
    INDEX pending_identities_expires_at (expires_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE wechat_sign_in_tickets (
    id              BIGINT       NOT NULL PRIMARY KEY,
    ticket_hash     BINARY(32)   NOT NULL UNIQUE,
    browser_hash    BINARY(32)   NOT NULL,
    purpose         VARCHAR(8)   NOT NULL,
    user_id         BIGINT,
    browser_name    VARCHAR(64)  NOT NULL,
    browser_net     VARCHAR(64)  NOT NULL,
    stage           VARCHAR(8)   NOT NULL,
    ended           VARCHAR(8),
    identity_id     BIGINT,
    code_hash       BINARY(32),
    code_expires_at BIGINT,
    tries_left      BIGINT       NOT NULL DEFAULT 3,
    created_at      BIGINT       NOT NULL,
    expires_at      BIGINT       NOT NULL,
    CHECK (LENGTH(ticket_hash) = 32),
    CHECK (LENGTH(browser_hash) = 32),
    CHECK (purpose IN ('sign_in', 'admin', 'reauth')),
    CHECK (stage IN ('waiting', 'scanned', 'code', 'done', 'ended')),
    CHECK (ended IS NULL OR ended IN ('denied', 'tries')),
    CHECK (tries_left >= 0),
    CHECK ((purpose = 'reauth') = (user_id IS NOT NULL)),
    CHECK ((stage = 'ended') = (ended IS NOT NULL)),
    CHECK (stage = 'waiting' OR identity_id IS NOT NULL),
    CHECK ((code_hash IS NULL) = (code_expires_at IS NULL)),
    INDEX wechat_sign_in_tickets_browser (browser_hash),
    INDEX wechat_sign_in_tickets_expires_at (expires_at),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE,
    FOREIGN KEY (identity_id) REFERENCES external_identities (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE mp_sessions (
    id           BIGINT         NOT NULL PRIMARY KEY,
    token_hash   BINARY(32)     NOT NULL UNIQUE,
    identity_id  BIGINT         NOT NULL,
    created_at   BIGINT         NOT NULL,
    last_seen_at BIGINT         NOT NULL,
    expires_at   BIGINT         NOT NULL,
    session_key  VARBINARY(128) NULL,
    CHECK (LENGTH(token_hash) = 32),
    CHECK (session_key IS NULL OR LENGTH(session_key) BETWEEN 1 AND 128),
    INDEX mp_sessions_identity_id (identity_id),
    INDEX mp_sessions_expires_at (expires_at),
    FOREIGN KEY (identity_id) REFERENCES external_identities (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE mp_subscriptions (
    identity_id BIGINT         NOT NULL,
    message     VARCHAR(32)    NOT NULL,
    template_id VARBINARY(128) NOT NULL,
    remaining   BIGINT         NOT NULL,
    updated_at  BIGINT         NOT NULL,
    CONSTRAINT mp_subscriptions_message
        CHECK (message IN ('device_added', 'device_revoked', 'services_enabled',
                           'renewal_reminder', 'renewal_charged', 'renewal_failed',
                           'renewal_price', 'renewal_ended', 'renewal_changed')),
    CONSTRAINT mp_subscriptions_chk_2 CHECK (LENGTH(template_id) BETWEEN 1 AND 128),
    CONSTRAINT mp_subscriptions_chk_3 CHECK (remaining > 0),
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
    CONSTRAINT mp_messages_message
        CHECK (message IN ('device_added', 'device_revoked', 'services_enabled',
                           'renewal_reminder', 'renewal_charged', 'renewal_failed',
                           'renewal_price', 'renewal_ended', 'renewal_changed')),
    CONSTRAINT mp_messages_chk_2 CHECK (LENGTH(template_id) BETWEEN 1 AND 128),
    INDEX mp_messages_identity_id (identity_id),
    INDEX mp_messages_created_at (created_at),
    FOREIGN KEY (identity_id) REFERENCES external_identities (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- ---------------------------------------------------------------------------------------------
-- Entitlements and licences

CREATE TABLE entitlements (
    user_id           BIGINT      NOT NULL,
    product           VARCHAR(32) NOT NULL,
    account_ref       VARCHAR(18) NOT NULL UNIQUE,
    plan              VARCHAR(32) NOT NULL,
    tier              VARCHAR(32) NOT NULL DEFAULT 'default',
    paid_until        BIGINT      NOT NULL,
    seats             INT         NOT NULL DEFAULT 5,
    created_at        BIGINT      NOT NULL,
    updated_at        BIGINT      NOT NULL,
    reminded_until    BIGINT      NULL,
    seats_tier        VARCHAR(32) NOT NULL DEFAULT 'default',
    extra_seats       INT         NOT NULL DEFAULT 0,
    extra_seats_until BIGINT      NULL,
    ending_noted      BIGINT      NULL,
    lapse_noted       BIGINT      NULL,
    perpetual_tier    VARCHAR(32) NULL,
    perpetual_plan    VARCHAR(32) NULL,
    services_at       BIGINT      NULL,
    CONSTRAINT entitlements_chk_1 CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CONSTRAINT entitlements_chk_2 CHECK (LENGTH(account_ref) = 18),
    CONSTRAINT entitlements_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CONSTRAINT entitlements_chk_4 CHECK (seats BETWEEN 1 AND 50),
    CONSTRAINT entitlements_chk_5 CHECK (LENGTH(seats_tier) BETWEEN 1 AND 32),
    CONSTRAINT entitlements_chk_6 CHECK (extra_seats BETWEEN 0 AND 49),
    CONSTRAINT entitlements_chk_7
        CHECK (perpetual_tier IS NULL OR LENGTH(perpetual_tier) BETWEEN 1 AND 32),
    CONSTRAINT entitlements_chk_8
        CHECK (perpetual_plan IS NULL OR LENGTH(perpetual_plan) BETWEEN 1 AND 32),
    PRIMARY KEY (user_id, product),
    INDEX entitlements_services_at (services_at),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- The CHECKs of SQLite on `source` and `source_ref` are the columns' lengths here.
CREATE TABLE entitlement_grants (
    id          BIGINT       NOT NULL PRIMARY KEY,
    user_id     BIGINT       NOT NULL,
    product     VARCHAR(32)  NOT NULL,
    plan        VARCHAR(32)  NOT NULL,
    tier        VARCHAR(32)  NOT NULL DEFAULT 'default',
    starts_at   BIGINT       NOT NULL,
    ends_at     BIGINT       NOT NULL,
    source      VARCHAR(16)  NOT NULL,
    source_ref  VARCHAR(255) NOT NULL DEFAULT '',
    actor       VARCHAR(32)  NOT NULL,
    granted_at  BIGINT       NOT NULL,
    tier_rank   BIGINT       NOT NULL DEFAULT 0,
    secs        BIGINT       NOT NULL DEFAULT 0,
    shrunk_secs BIGINT       NOT NULL DEFAULT 0,
    cut_secs    BIGINT       NULL,
    cut_by      BIGINT       NULL,
    revoked_at  BIGINT       NULL,
    revoked_by  BIGINT       NULL,
    order_id    BIGINT       NULL,
    perpetual   INT          NOT NULL DEFAULT 0,
    CONSTRAINT entitlement_grants_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CONSTRAINT entitlement_grants_chk_3 CHECK (LENGTH(actor) BETWEEN 1 AND 32),
    CONSTRAINT entitlement_grants_chk_4 CHECK (ends_at > starts_at),
    CONSTRAINT entitlement_grants_chk_5 CHECK (secs >= 0),
    CONSTRAINT entitlement_grants_chk_6 CHECK (shrunk_secs >= 0),
    CONSTRAINT entitlement_grants_chk_7 CHECK (cut_secs IS NULL OR cut_secs >= 0),
    CONSTRAINT entitlement_grants_chk_8 CHECK (perpetual IN (0, 1)),
    INDEX entitlement_grants_user_product (user_id, product, id),
    INDEX entitlement_grants_order_id (order_id),
    INDEX entitlement_grants_cut_by (cut_by),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE entitlement_periods (
    user_id   BIGINT      NOT NULL,
    product   VARCHAR(32) NOT NULL,
    starts_at BIGINT      NOT NULL,
    ends_at   BIGINT      NOT NULL,
    grant_id  BIGINT      NOT NULL,
    tier      VARCHAR(32) NOT NULL,
    plan      VARCHAR(32) NOT NULL,
    source    VARCHAR(16) NOT NULL,
    CHECK (LENGTH(tier) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CHECK (LENGTH(source) BETWEEN 1 AND 16),
    CHECK (ends_at > starts_at),
    PRIMARY KEY (user_id, product, starts_at),
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE service_grants (
    user_id BIGINT      NOT NULL,
    service VARCHAR(8)  NOT NULL,
    product VARCHAR(32) NOT NULL,
    tier    VARCHAR(32) NOT NULL,
    ends_at BIGINT      NOT NULL,
    CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay')),
    CHECK (LENGTH(tier) BETWEEN 1 AND 32),
    PRIMARY KEY (user_id, service, product),
    INDEX service_grants_product (user_id, product),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE,
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE licences (
    device_id  BIGINT        NOT NULL PRIMARY KEY,
    user_id    BIGINT        NOT NULL,
    product    VARCHAR(32)   NOT NULL,
    token_id   VARCHAR(18)   NOT NULL UNIQUE,
    kid        VARCHAR(64)   NOT NULL,
    token      VARCHAR(4096) NOT NULL,
    seated_at  BIGINT        NOT NULL,
    issued_at  BIGINT        NOT NULL,
    expires_at BIGINT        NOT NULL,
    CHECK (LENGTH(token_id) = 18),
    CHECK (LENGTH(kid) BETWEEN 1 AND 64),
    CHECK (LENGTH(token) BETWEEN 1 AND 4096),
    CHECK (expires_at > issued_at),
    INDEX licences_user_product (user_id, product, expires_at),
    FOREIGN KEY (device_id) REFERENCES devices (id) ON DELETE CASCADE,
    FOREIGN KEY (user_id, product) REFERENCES entitlements (user_id, product) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE trials_used (
    user_id BIGINT      NOT NULL,
    product VARCHAR(32) NOT NULL,
    plan    VARCHAR(32) NOT NULL,
    used_at BIGINT      NOT NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    PRIMARY KEY (user_id, product),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- ---------------------------------------------------------------------------------------------
-- Commerce: orders, sales, activation codes, coupons and refunds

CREATE TABLE orders (
    id            BIGINT        NOT NULL PRIMARY KEY,
    user_id       BIGINT        NOT NULL,
    product       VARCHAR(32)   NOT NULL,
    plan          VARCHAR(32)   NOT NULL,
    channel       VARCHAR(32)   NOT NULL,
    channel_ref   VARCHAR(128),
    amount        BIGINT        NOT NULL,
    currency      CHAR(3)       NOT NULL,
    status        VARCHAR(16)   NOT NULL,
    created_at    BIGINT        NOT NULL,
    updated_at    BIGINT        NOT NULL,
    offer         INT           NOT NULL DEFAULT 0,
    kind          VARCHAR(16)   NOT NULL DEFAULT 'plan',
    quantity      INT           NOT NULL DEFAULT 1,
    list_amount   BIGINT        NOT NULL DEFAULT 0,
    price         BIGINT        NOT NULL DEFAULT 0,
    credit        BIGINT        NOT NULL DEFAULT 0,
    replaces      VARCHAR(64)   NULL,
    coupon        VARCHAR(64)   NULL,
    ends_at       BIGINT        NULL,
    number        VARCHAR(32)   NULL,
    expires_at    BIGINT        NULL,
    pay_method    VARCHAR(32)   NULL,
    pay_qr        VARCHAR(1024) NULL,
    next_check_at BIGINT        NULL,
    checks        INT           NOT NULL DEFAULT 0,
    mandate_id    BIGINT        NULL,
    seats         INT           NOT NULL DEFAULT 0,
    paid_at       BIGINT        NULL,
    CONSTRAINT orders_chk_1 CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CONSTRAINT orders_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CONSTRAINT orders_chk_3 CHECK (LENGTH(channel) BETWEEN 1 AND 32),
    CONSTRAINT orders_chk_4 CHECK (channel_ref IS NULL OR LENGTH(channel_ref) BETWEEN 1 AND 128),
    CONSTRAINT orders_chk_5 CHECK (amount >= 0),
    CONSTRAINT orders_chk_6 CHECK (LENGTH(currency) = 3),
    CONSTRAINT orders_chk_7 CHECK (status IN ('pending', 'paid', 'refunded', 'closed')),
    CONSTRAINT orders_chk_8 CHECK (offer IN (0, 1)),
    CONSTRAINT orders_chk_9 CHECK (kind IN ('plan', 'upgrade', 'seats', 'codes')),
    CONSTRAINT orders_chk_10 CHECK (quantity BETWEEN 1 AND 10000),
    CONSTRAINT orders_chk_11 CHECK (list_amount >= 0),
    CONSTRAINT orders_chk_12 CHECK (price >= 0),
    CONSTRAINT orders_chk_13 CHECK (credit >= 0),
    CONSTRAINT orders_chk_14 CHECK (replaces IS NULL OR LENGTH(replaces) BETWEEN 1 AND 64),
    CONSTRAINT orders_chk_15 CHECK (coupon IS NULL OR LENGTH(coupon) BETWEEN 1 AND 64),
    CONSTRAINT orders_chk_16 CHECK (number IS NULL OR LENGTH(number) BETWEEN 1 AND 32),
    CONSTRAINT orders_chk_17 CHECK (pay_method IS NULL OR LENGTH(pay_method) BETWEEN 1 AND 32),
    CONSTRAINT orders_chk_18 CHECK (pay_qr IS NULL OR LENGTH(pay_qr) BETWEEN 1 AND 1024),
    CONSTRAINT orders_chk_19 CHECK (checks >= 0),
    CONSTRAINT orders_chk_20 CHECK (seats BETWEEN 0 AND 49),
    UNIQUE (channel, channel_ref),
    UNIQUE KEY orders_number (number),
    INDEX orders_user_id (user_id, id),
    INDEX orders_updated_at (updated_at),
    INDEX orders_next_check_at (status, next_check_at),
    INDEX orders_mandate_id (mandate_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE price_locks (
    user_id   BIGINT      NOT NULL,
    product   VARCHAR(32) NOT NULL,
    plan      VARCHAR(32) NOT NULL,
    amount    BIGINT      NOT NULL,
    currency  CHAR(3)     NOT NULL,
    order_id  BIGINT      NOT NULL,
    locked_at BIGINT      NOT NULL,
    CONSTRAINT price_locks_chk_1 CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CONSTRAINT price_locks_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CONSTRAINT price_locks_chk_3 CHECK (amount > 0),
    CONSTRAINT price_locks_chk_4 CHECK (LENGTH(currency) = 3),
    PRIMARY KEY (user_id, product, plan, currency),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE code_batches (
    id          BIGINT      NOT NULL PRIMARY KEY,
    name        VARCHAR(64) NOT NULL UNIQUE,
    product     VARCHAR(32) NOT NULL,
    plan        VARCHAR(32) NOT NULL,
    size        INT         NOT NULL,
    created_by  VARCHAR(32) NOT NULL,
    created_at  BIGINT      NOT NULL,
    disabled_at BIGINT      NULL,
    order_id    BIGINT      NULL,
    owner_id    BIGINT      NULL,
    CONSTRAINT code_batches_chk_1 CHECK (LENGTH(name) BETWEEN 1 AND 64),
    CONSTRAINT code_batches_chk_2 CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CONSTRAINT code_batches_plan CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CONSTRAINT code_batches_chk_4 CHECK (size BETWEEN 1 AND 10000),
    CONSTRAINT code_batches_chk_5 CHECK (LENGTH(created_by) BETWEEN 1 AND 32),
    INDEX code_batches_owner_id (owner_id),
    CONSTRAINT code_batches_owner FOREIGN KEY (owner_id) REFERENCES users (id)
        ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- No CHECK that a redeemed code has the time of its redemption: `redeemed_by` has a foreign key
-- with a referential action (see the header).
CREATE TABLE codes (
    digest      BINARY(32) NOT NULL PRIMARY KEY,
    batch_id    BIGINT     NOT NULL,
    redeemed_by BIGINT     NULL,
    redeemed_at BIGINT     NULL,
    code        CHAR(20)   NULL,
    CHECK (code IS NULL OR LENGTH(code) = 20),
    INDEX codes_batch_id (batch_id, redeemed_at),
    INDEX codes_redeemed_by (redeemed_by),
    FOREIGN KEY (batch_id) REFERENCES code_batches (id),
    FOREIGN KEY (redeemed_by) REFERENCES users (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE coupons (
    id          BIGINT        NOT NULL PRIMARY KEY,
    product     VARCHAR(32)   NOT NULL,
    code        VARCHAR(64)   NOT NULL,
    batch       VARCHAR(64)   NOT NULL,
    percent_off INT           NULL,
    amount_off  BIGINT        NULL,
    currency    CHAR(3)       NULL,
    plans       VARCHAR(1024) NOT NULL DEFAULT '',
    uses        INT           NULL,
    per_account INT           NULL,
    starts_at   BIGINT        NULL,
    ends_at     BIGINT        NULL,
    created_by  VARCHAR(32)   NOT NULL,
    created_at  BIGINT        NOT NULL,
    disabled_at BIGINT        NULL,
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(code) BETWEEN 1 AND 64),
    CHECK (LENGTH(batch) BETWEEN 1 AND 64),
    CHECK (percent_off IS NULL OR percent_off BETWEEN 1 AND 100),
    CHECK (amount_off IS NULL OR amount_off > 0),
    CHECK (currency IS NULL OR LENGTH(currency) = 3),
    CHECK (uses IS NULL OR uses >= 1),
    CHECK (per_account IS NULL OR per_account >= 1),
    CHECK (LENGTH(created_by) BETWEEN 1 AND 32),
    CHECK ((percent_off IS NULL) <> (amount_off IS NULL)),
    CHECK (amount_off IS NULL OR currency IS NOT NULL),
    UNIQUE KEY coupons_product_code (product, code),
    INDEX coupons_batch (batch)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE coupon_uses (
    id         BIGINT      NOT NULL PRIMARY KEY,
    product    VARCHAR(32) NOT NULL,
    code       VARCHAR(64) NOT NULL,
    user_id    BIGINT      NOT NULL,
    order_id   BIGINT      NOT NULL UNIQUE,
    status     VARCHAR(16) NOT NULL,
    discount   BIGINT      NOT NULL,
    currency   CHAR(3)     NOT NULL,
    created_at BIGINT      NOT NULL,
    updated_at BIGINT      NOT NULL,
    CHECK (status IN ('held', 'used')),
    CHECK (discount >= 0),
    CHECK (LENGTH(currency) = 3),
    INDEX coupon_uses_code (product, code, user_id),
    INDEX coupon_uses_user_id (user_id),
    INDEX coupon_uses_updated_at (updated_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE refunds (
    id          BIGINT       NOT NULL PRIMARY KEY,
    order_id    BIGINT       NOT NULL,
    user_id     BIGINT       NOT NULL,
    amount      BIGINT       NOT NULL,
    currency    CHAR(3)      NOT NULL,
    effect      VARCHAR(16)  NOT NULL,
    secs        BIGINT       NOT NULL DEFAULT 0,
    reason      VARCHAR(255) NOT NULL DEFAULT '',
    actor       VARCHAR(32)  NOT NULL,
    channel_ref VARCHAR(128) NULL,
    created_at  BIGINT       NOT NULL,
    CHECK (amount >= 0),
    CHECK (LENGTH(currency) = 3),
    CHECK (effect IN ('full', 'keep', 'shrink')),
    CHECK (secs >= 0),
    CHECK (LENGTH(actor) BETWEEN 1 AND 32),
    CHECK (channel_ref IS NULL OR LENGTH(channel_ref) BETWEEN 1 AND 128),
    INDEX refunds_order_id (order_id),
    INDEX refunds_user_id (user_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- ---------------------------------------------------------------------------------------------
-- Payments through payment channels: refunds, auto-renewal and store purchases

CREATE TABLE payment_refunds (
    id            BIGINT       NOT NULL PRIMARY KEY,
    number        VARCHAR(64)  NOT NULL,
    order_id      BIGINT       NOT NULL,
    channel       VARCHAR(32)  NOT NULL,
    amount        BIGINT       NOT NULL,
    currency      CHAR(3)      NOT NULL,
    effect        VARCHAR(16)  NOT NULL,
    reason        VARCHAR(255) NOT NULL DEFAULT '',
    actor         VARCHAR(32)  NOT NULL,
    status        VARCHAR(16)  NOT NULL,
    channel_ref   VARCHAR(128) NULL,
    refund_id     BIGINT       NULL,
    message       VARCHAR(255) NULL,
    checks        INT          NOT NULL DEFAULT 0,
    next_check_at BIGINT       NULL,
    created_at    BIGINT       NOT NULL,
    updated_at    BIGINT       NOT NULL,
    CHECK (LENGTH(number) BETWEEN 1 AND 64),
    CHECK (LENGTH(channel) BETWEEN 1 AND 32),
    CHECK (amount >= 0),
    CHECK (LENGTH(currency) = 3),
    CHECK (effect IN ('full', 'keep', 'shrink')),
    CHECK (LENGTH(actor) BETWEEN 1 AND 32),
    CHECK (status IN ('pending', 'done', 'failed')),
    CHECK (channel_ref IS NULL OR LENGTH(channel_ref) BETWEEN 1 AND 128),
    CHECK (checks >= 0),
    UNIQUE (number),
    UNIQUE (channel, channel_ref),
    INDEX payment_refunds_order_id (order_id),
    INDEX payment_refunds_next_check_at (status, next_check_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE payment_mandates (
    id               BIGINT       NOT NULL PRIMARY KEY,
    number           VARCHAR(32)  NOT NULL,
    user_id          BIGINT       NOT NULL,
    product          VARCHAR(32)  NOT NULL,
    plan             VARCHAR(32)  NOT NULL,
    currency         CHAR(3)      NOT NULL,
    price            BIGINT       NOT NULL,
    channel          VARCHAR(32)  NOT NULL,
    method           VARCHAR(32)  NULL,
    channel_ref      VARCHAR(128) NULL,
    state            VARCHAR(16)  NOT NULL,
    trial            VARCHAR(32)  NULL,
    first_order_id   BIGINT       NULL,
    new_price        BIGINT       NULL,
    renewal_order_id BIGINT       NULL,
    notice_order_id  BIGINT       NULL,
    failures         INT          NOT NULL DEFAULT 0,
    next_at          BIGINT       NULL,
    cancel_at        BIGINT       NULL,
    end_reason       VARCHAR(32)  NULL,
    created_at       BIGINT       NOT NULL,
    updated_at       BIGINT       NOT NULL,
    expires_at       BIGINT       NOT NULL,
    signed_at        BIGINT       NULL,
    ended_at         BIGINT       NULL,
    kind             VARCHAR(8)   NOT NULL DEFAULT 'plan',
    CHECK (LENGTH(number) BETWEEN 1 AND 32),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CHECK (LENGTH(currency) = 3),
    CHECK (price > 0),
    CHECK (LENGTH(channel) BETWEEN 1 AND 32),
    CHECK (method IS NULL OR LENGTH(method) BETWEEN 1 AND 32),
    CHECK (channel_ref IS NULL OR LENGTH(channel_ref) BETWEEN 1 AND 128),
    CHECK (state IN ('pending', 'active', 'awaiting_consent', 'cancelled', 'ended')),
    CHECK (trial IS NULL OR LENGTH(trial) BETWEEN 1 AND 32),
    CHECK (new_price IS NULL OR new_price > 0),
    CHECK (failures >= 0),
    CHECK (end_reason IS NULL OR LENGTH(end_reason) BETWEEN 1 AND 32),
    CHECK (kind IN ('plan', 'bills')),
    UNIQUE (number),
    UNIQUE (channel, channel_ref),
    INDEX payment_mandates_user (user_id, product),
    INDEX payment_mandates_next (state, next_at),
    INDEX payment_mandates_cancel (cancel_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE mandate_upgrades (
    order_id     BIGINT      NOT NULL PRIMARY KEY,
    mandate_id   BIGINT      NOT NULL,
    plan_before  VARCHAR(32) NOT NULL,
    price_before BIGINT      NOT NULL,
    created_at   BIGINT      NOT NULL,
    INDEX mandate_upgrades_mandate (mandate_id),
    CHECK (LENGTH(plan_before) BETWEEN 1 AND 32),
    CHECK (price_before > 0)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE payment_receipts (
    id           BIGINT       NOT NULL PRIMARY KEY,
    channel      VARCHAR(32)  NOT NULL,
    channel_ref  VARCHAR(128) NOT NULL,
    original_ref VARCHAR(128) NOT NULL,
    user_id      BIGINT       NOT NULL,
    sku          VARCHAR(128) NOT NULL,
    product      VARCHAR(32)  NOT NULL,
    plan         VARCHAR(32)  NOT NULL,
    amount       BIGINT       NOT NULL,
    currency     CHAR(3)      NOT NULL,
    purchased_at BIGINT       NOT NULL,
    expires_at   BIGINT       NULL,
    order_id     BIGINT       NULL,
    revoked_at   BIGINT       NULL,
    created_at   BIGINT       NOT NULL,
    updated_at   BIGINT       NOT NULL,
    CHECK (LENGTH(channel) BETWEEN 1 AND 32),
    CHECK (LENGTH(channel_ref) BETWEEN 1 AND 128),
    CHECK (LENGTH(original_ref) BETWEEN 1 AND 128),
    CHECK (LENGTH(sku) BETWEEN 1 AND 128),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (LENGTH(plan) BETWEEN 1 AND 32),
    CHECK (amount >= 0),
    CHECK (LENGTH(currency) = 3),
    UNIQUE (channel, channel_ref),
    INDEX payment_receipts_original_ref (channel, original_ref),
    INDEX payment_receipts_user (user_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- ---------------------------------------------------------------------------------------------
-- Metered usage, prepaid credits and postpaid bills

CREATE TABLE usage_counters (
    user_id  BIGINT      NOT NULL,
    product  VARCHAR(32) NOT NULL DEFAULT '',
    meter    VARCHAR(16) NOT NULL,
    hour     BIGINT      NOT NULL,
    instance VARCHAR(64) NOT NULL,
    amount   BIGINT      NOT NULL DEFAULT 0,
    charged  BIGINT      NOT NULL DEFAULT 0,
    open     INT         NOT NULL DEFAULT 1,
    PRIMARY KEY (user_id, product, meter, hour, instance),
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
    user_id         BIGINT      NOT NULL,
    product         VARCHAR(32) NOT NULL DEFAULT '',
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
    PRIMARY KEY (user_id, product),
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
    product   VARCHAR(32)  NOT NULL DEFAULT '',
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
    INDEX credit_entries_at (at),
    INDEX credit_entries_user (user_id, product, id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE bills (
    id           BIGINT      NOT NULL PRIMARY KEY,
    number       VARCHAR(32) NOT NULL,
    user_id      BIGINT      NOT NULL,
    product      VARCHAR(32) NOT NULL DEFAULT '',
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
    mandate_id   BIGINT      NULL,
    collection   VARCHAR(16) NULL,
    UNIQUE KEY bills_number (number),
    UNIQUE KEY bills_period (user_id, product, period_start),
    CHECK (LENGTH(number) BETWEEN 1 AND 32),
    CHECK (LENGTH(currency) = 3),
    CHECK (amount >= 0),
    CHECK (forgiven >= 0),
    CHECK (state IN ('open', 'issued', 'overdue', 'paid', 'void')),
    CHECK (noticed IS NULL OR noticed IN ('issued', 'due', 'overdue')),
    CHECK (collection IS NULL
           OR collection IN ('collecting', 'collected', 'failed', 'over_cap')),
    INDEX bills_state (state, period_end),
    INDEX bills_mandate (mandate_id, collection)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE usage_charges (
    id        BIGINT      NOT NULL PRIMARY KEY,
    user_id   BIGINT      NOT NULL,
    product   VARCHAR(32) NOT NULL DEFAULT '',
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
    INDEX usage_charges_bill (bill_id),
    INDEX usage_charges_at (at),
    INDEX usage_charges_user (user_id, product, meter, hour_from)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE metered_services (
    product VARCHAR(32) NOT NULL,
    service VARCHAR(16) NOT NULL,
    PRIMARY KEY (product, service),
    INDEX metered_services_service (service),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    CHECK (service IN ('files', 'webdav', 's3', 'direct', 'relay'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- ---------------------------------------------------------------------------------------------
-- Organizations and their seats

CREATE TABLE organizations (
    id         BIGINT      NOT NULL PRIMARY KEY,
    name       VARCHAR(64) NOT NULL,
    holder_id  BIGINT      NOT NULL,
    payer_id   BIGINT      NOT NULL,
    created_at BIGINT      NOT NULL,
    updated_at BIGINT      NOT NULL,
    UNIQUE KEY organizations_holder (holder_id),
    UNIQUE KEY organizations_payer (payer_id),
    CHECK (CHAR_LENGTH(name) BETWEEN 1 AND 64),
    FOREIGN KEY (holder_id) REFERENCES users (id),
    FOREIGN KEY (payer_id) REFERENCES users (id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE organization_members (
    org_id    BIGINT NOT NULL,
    user_id   BIGINT NOT NULL,
    joined_at BIGINT NOT NULL,
    PRIMARY KEY (org_id, user_id),
    UNIQUE KEY organization_members_user (user_id),
    FOREIGN KEY (org_id) REFERENCES organizations (id) ON DELETE CASCADE,
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE organization_invitations (
    id         BIGINT      NOT NULL PRIMARY KEY,
    org_id     BIGINT      NOT NULL,
    code       VARCHAR(32) NOT NULL,
    created_at BIGINT      NOT NULL,
    expires_at BIGINT      NOT NULL,
    used_by    BIGINT      NULL,
    used_at    BIGINT      NULL,
    UNIQUE KEY organization_invitations_code (code),
    INDEX organization_invitations_org (org_id, id),
    CHECK (LENGTH(code) BETWEEN 1 AND 32),
    CHECK (expires_at > created_at),
    FOREIGN KEY (org_id) REFERENCES organizations (id) ON DELETE CASCADE,
    FOREIGN KEY (used_by) REFERENCES users (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

CREATE TABLE organization_seats (
    org_id      BIGINT      NOT NULL,
    product     VARCHAR(32) NOT NULL,
    user_id     BIGINT      NOT NULL,
    assigned_at BIGINT      NOT NULL,
    PRIMARY KEY (org_id, product, user_id),
    INDEX organization_seats_user (user_id, product),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    FOREIGN KEY (org_id, user_id) REFERENCES organization_members (org_id, user_id)
        ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- `notice_due` is TINYINT, unlike the other booleans: the code only compares and sets it and
-- never reads it, which the `Any` driver allows.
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

CREATE TABLE postpaid_membership_ends (
    user_id  BIGINT      NOT NULL,
    product  VARCHAR(32) NOT NULL,
    org_id   BIGINT      NOT NULL,
    ended_at BIGINT      NOT NULL,
    PRIMARY KEY (user_id, product),
    CHECK (LENGTH(product) BETWEEN 1 AND 32),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

-- ---------------------------------------------------------------------------------------------
-- Plugins and periodic jobs

-- `owner` and `name` (the key) are VARBINARY so that they compare byte for byte (the collation
-- `utf8mb4_bin` ignores trailing spaces); a value of 64 KiB needs MEDIUMBLOB.
CREATE TABLE plugin_store (
    owner      VARBINARY(64)  NOT NULL,
    name       VARBINARY(255) NOT NULL,
    value      MEDIUMBLOB     NOT NULL,
    expires_at BIGINT,
    updated_at BIGINT         NOT NULL,
    CHECK (LENGTH(owner) BETWEEN 1 AND 64),
    CHECK (LENGTH(name) BETWEEN 1 AND 255),
    CHECK (LENGTH(value) <= 65536),
    PRIMARY KEY (owner, name),
    INDEX plugin_store_expires_at (expires_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;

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

CREATE TABLE job_leases (
    job    VARCHAR(64) NOT NULL PRIMARY KEY,
    holder VARCHAR(64) NOT NULL,
    until  BIGINT      NOT NULL,
    CHECK (LENGTH(job) BETWEEN 1 AND 64)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
