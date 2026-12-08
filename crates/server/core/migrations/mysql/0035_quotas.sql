-- Storage quotas: the MySQL twin of `../sqlite/0035_quotas.sql`, which explains the tables and
-- columns.

CREATE TABLE storage_usage (
    user_id     BIGINT      NOT NULL PRIMARY KEY,
    file_bytes  BIGINT      NOT NULL DEFAULT 0,
    own_quota   BIGINT      NULL,
    over_since  BIGINT      NULL,
    over_reason VARCHAR(16) NULL,
    noticed_day INT         NULL,
    CHECK (file_bytes >= 0),
    CHECK (own_quota IS NULL OR own_quota >= 0),
    CHECK (over_reason IS NULL OR over_reason IN ('quota', 'service')),
    CHECK (noticed_day IS NULL OR noticed_day >= 0),
    CHECK ((over_since IS NULL) = (over_reason IS NULL)),
    INDEX storage_usage_over (over_since),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin ROW_FORMAT=DYNAMIC;
INSERT INTO storage_usage (user_id, file_bytes)
    SELECT owner_id, SUM(size) FROM files WHERE is_dir = 0 GROUP BY owner_id;

ALTER TABLE upload_sessions
    ADD COLUMN bytes BIGINT NOT NULL DEFAULT 0,
    ADD CHECK (bytes >= 0);
