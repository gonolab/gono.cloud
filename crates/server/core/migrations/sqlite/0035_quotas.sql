-- Storage quotas (`crates/server/core/src/quota.rs`). `../mysql/0035_quotas.sql` is its MySQL
-- twin.

-- What each account stores and the state of its quota. `file_bytes` is the total size of its
-- files, changed by the MetaStore in the same transaction as the files' rows and rebuilt by
-- `gono-cloud quota recount`; unfinished uploads are summed from their own tables. `own_quota`
-- is the quota an admin set for the account, which wins over every other (NULL: none).
-- `over_since` is when the account was found over its quota (`over_reason` = 'quota') or
-- storing files with its file services lapsed (`'service'`, D18): its grace period runs from
-- then. `noticed_day` is the day of the grace period whose notice was sent last (NULL: none
-- yet). A row exists for every account that ever stored something or got its own quota.
CREATE TABLE storage_usage (
    user_id     INTEGER NOT NULL PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    file_bytes  INTEGER NOT NULL DEFAULT 0 CHECK (file_bytes >= 0),
    own_quota   INTEGER CHECK (own_quota IS NULL OR own_quota >= 0),
    over_since  INTEGER,
    over_reason TEXT    COLLATE BINARY CHECK (over_reason IS NULL
                                              OR over_reason IN ('quota', 'service')),
    noticed_day INTEGER CHECK (noticed_day IS NULL OR noticed_day >= 0),
    CHECK ((over_since IS NULL) = (over_reason IS NULL))
) STRICT;
CREATE INDEX storage_usage_over ON storage_usage (over_since);
INSERT INTO storage_usage (user_id, file_bytes)
    SELECT owner_id, SUM(size) FROM files WHERE is_dir = 0 GROUP BY owner_id;

-- The bytes of the chunks a Nextcloud upload session holds, counted in its account's usage
-- until the upload is assembled, cancelled or expires.
ALTER TABLE upload_sessions ADD COLUMN bytes INTEGER NOT NULL DEFAULT 0 CHECK (bytes >= 0);
