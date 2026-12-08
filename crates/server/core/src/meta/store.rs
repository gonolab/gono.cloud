//! [`MetaStore`]: the single writer of file metadata.
//!
//! # Model
//!
//! The file system is authoritative for *what exists* and for file contents; the `files` table
//! holds what the file system cannot: stable numeric file ids (`oc:fileid`), ETags, recursive
//! folder sizes (`oc:size`), favorites and dead properties. The WebDAV layer performs a change
//! on disk first and then reports it here; each report is one `BEGIN IMMEDIATE` transaction
//! that updates the entry, its subtree, every ancestor collection, the owner's usage
//! (`storage_usage`, see [`crate::quota`]) and the change log together.
//!
//! # ETags
//!
//! - A **file** ETag is derived from the file id, the modification time and the size, plus a
//!   random nonce drawn at every write. The nonce matters: many file systems record mtimes
//!   with coarse granularity, so two writes of equal size in quick succession could otherwise
//!   produce the same ETag for different content.
//! - A **directory** ETag is a fresh random value whenever anything below it changes.
//! - Entries that appeared behind the server's back are adopted with
//!   [`derived_file_etag`] (no nonce), the same value the WebDAV layer reports for a file whose
//!   on-disk mtime or size no longer matches its row.
//!
//! # Paths
//!
//! All paths are [`RelPath`]s of one owner. Subtree operations select descendants with the
//! half-open range from [`super::descendant_bounds`], never with `LIKE`.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use rand::RngExt as _;
use sha2::{Digest, Sha256};
use sqlx::FromRow;

use super::{
    changes::{ChangeEvent, ChangeOperation, ChangeSink},
    descendant_bounds,
    objects::{self, ObjectMeta},
};
use crate::{
    db::{self, Backend, Flag, Pool, Text, Tx},
    error::{Error, Result},
    path::{MAX_PATH_BYTES, PathError, RelPath},
};

/// Upper bound of bind parameters per statement in batched lookups.
const BATCH: usize = db::MAX_LIST;

/// One row of the `files` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    /// File id, exposed as `oc:fileid`. Never reused.
    pub id: i64,
    /// Path inside the owner's tree.
    pub rel_path: RelPath,
    /// Directory or file.
    pub is_dir: bool,
    /// ETag without quotes.
    pub etag: String,
    /// Modification time recorded with the last write, UNIX nanoseconds.
    pub mtime_ns: i64,
    /// File size, or the total size of everything below a directory.
    pub size: u64,
    /// Favorite flag (`oc:favorite`).
    pub favorite: bool,
    /// Creation time as a client reported it (`X-OC-CTime`, `nc:creation_time`), UNIX
    /// seconds; 0 when none did.
    pub creation_time: i64,
    /// The path as S3 keys spell it, when that differs from `rel_path` (see the `files` table).
    pub s3_path: Option<String>,
    /// The MD5 of the file's content, if known (see the `files` table).
    pub md5: Option<[u8; 16]>,
}

impl FileRow {
    /// The path as S3 keys spell it: [`FileRow::s3_path`] or else `rel_path`.
    pub fn spelled(&self) -> &str {
        self.s3_path.as_deref().unwrap_or(self.rel_path.as_str())
    }

    /// [`FileRow::md5`] in lowercase hex digits.
    pub fn md5_hex(&self) -> Option<String> {
        self.md5.as_ref().map(md5_hex)
    }
}

/// An MD5 in lowercase hex digits (the S3 ETag of a single upload).
pub fn md5_hex(md5: &[u8; 16]) -> String {
    md5.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The MD5 that 32 hex digits spell, if they do.
pub fn md5_from_hex(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 {
        return None;
    }
    let mut md5 = [0u8; 16];
    for (index, byte) in md5.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(md5)
}

/// What the file system reports about an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskStat {
    /// Directory or regular file.
    pub is_dir: bool,
    /// Modification time, UNIX nanoseconds.
    pub mtime_ns: i64,
    /// Length in bytes (ignored for directories).
    pub size: u64,
}

impl DiskStat {
    /// What `lstat(2)` (or `stat(2)`) reported. Directories have size 0; modification times
    /// before the epoch count as 0.
    pub fn from_metadata(meta: &std::fs::Metadata) -> Self {
        let mtime_ns = meta.modified().map_or(0, |time| {
            time.duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| {
                    i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
                })
        });
        Self {
            is_dir: meta.is_dir(),
            mtime_ns,
            size: if meta.is_dir() { 0 } else { meta.len() },
        }
    }
}

/// What [`MetaStore::reconcile`] changed, or would change in a dry run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// New entries, top-most only (their contents are new as well).
    pub added: Vec<RelPath>,
    /// Number of rows created, including everything below `added`.
    pub added_rows: usize,
    /// Entries that no longer exist, top-most only.
    pub removed: Vec<RelPath>,
    /// Number of rows removed, including everything below `removed`.
    pub removed_rows: usize,
    /// Files whose size or modification time changed.
    pub modified: Vec<RelPath>,
    /// Existing directories whose recorded recursive size was wrong for other reasons than
    /// the changes above (drift).
    pub resized: usize,
}

impl Reconciled {
    /// Whether nothing had to change.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.modified.is_empty()
            && self.resized == 0
    }
}

/// One change of a PROPPATCH, applied in request order (a `remove` followed by a `set` of the
/// same property leaves it set, and the other way round).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropChange {
    /// Store (or replace) a property.
    Set(DeadProp),
    /// Delete a property by `(namespace, name)`.
    Remove(String, String),
}

/// A WebDAV dead property as stored by PROPPATCH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadProp {
    /// Namespace URI; empty for properties without a namespace.
    pub namespace: String,
    /// Local name.
    pub name: String,
    /// The serialized property element.
    pub xml: Vec<u8>,
}

/// A `files` row as selected with [`COLUMNS`].
#[derive(FromRow)]
pub(super) struct Row {
    id: i64,
    rel_path: Text,
    is_dir: Flag,
    etag: String,
    mtime_ns: i64,
    size: i64,
    favorite: Flag,
    creation_time: i64,
    s3_path: Option<Text>,
    md5: Option<Vec<u8>>,
}

impl From<Row> for FileRow {
    fn from(row: Row) -> Self {
        Self {
            id: row.id,
            rel_path: RelPath::from_db(row.rel_path.0),
            is_dir: row.is_dir.0,
            etag: row.etag,
            mtime_ns: row.mtime_ns,
            size: u64::try_from(row.size).unwrap_or(0),
            favorite: row.favorite.0,
            creation_time: row.creation_time,
            s3_path: row.s3_path.map(String::from),
            md5: row.md5.and_then(|md5| <[u8; 16]>::try_from(md5).ok()),
        }
    }
}

const COLUMNS: &str =
    "id, rel_path, is_dir, etag, mtime_ns, size, favorite, creation_time, s3_path, md5";

/// The ETag reported for a file whose metadata was not written by the server: a pure function
/// of the file id and what the file system reports.
pub fn derived_file_etag(id: i64, mtime_ns: i64, size: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"gono-file-etag-v1\0");
    hasher.update(id.to_be_bytes());
    hasher.update(mtime_ns.to_be_bytes());
    hasher.update(size.to_be_bytes());
    hex20(&hasher.finalize())
}

/// The ETag of a file version written by the server (see the module documentation).
fn written_file_etag(id: i64, mtime_ns: i64, size: u64) -> String {
    let nonce: [u8; 16] = rand::rng().random();
    let mut hasher = Sha256::new();
    hasher.update(b"gono-file-etag-v1\x01");
    hasher.update(id.to_be_bytes());
    hasher.update(mtime_ns.to_be_bytes());
    hasher.update(size.to_be_bytes());
    hasher.update(nonce);
    hex20(&hasher.finalize())
}

/// A fresh directory ETag.
fn dir_etag() -> String {
    let random: [u8; 10] = rand::rng().random();
    hex20(&random)
}

/// The first 10 bytes as 20 lowercase hex digits.
fn hex20(bytes: &[u8]) -> String {
    bytes.iter().take(10).map(|b| format!("{b:02x}")).collect()
}

fn to_db_size(size: u64) -> i64 {
    i64::try_from(size).unwrap_or(i64::MAX)
}

/// File metadata store. Cheap to clone.
#[derive(Debug, Clone)]
pub struct MetaStore {
    pool: Pool,
    /// Receives the event of every committed change.
    sink: Option<Arc<dyn ChangeSink>>,
}

impl MetaStore {
    /// Wraps a connection pool. Changes are logged but not published anywhere.
    pub fn new(pool: Pool) -> Self {
        Self { pool, sink: None }
    }

    /// Publishes the event of every committed change to `sink` (see [`super::changes`]).
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn ChangeSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// The underlying pool.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Hands committed changes to the sink, in commit order.
    fn publish(&self, events: &[ChangeEvent]) {
        if let Some(sink) = &self.sink {
            for event in events {
                sink.publish(event);
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Change log
    // -----------------------------------------------------------------------------------------

    /// The id of the newest `change_log` row, or 0 when the log is empty.
    pub async fn latest_change_id(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM change_log")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Up to `limit` logged changes with an id greater than `after`, oldest first.
    pub async fn changes_since(&self, after: i64, limit: u32) -> Result<Vec<ChangeEvent>> {
        let rows: Vec<(i64, i64, i64, Text, Option<Text>, String)> = sqlx::query_as(
            "SELECT id, owner_id, file_id, rel_path, old_rel_path, operation FROM change_log \
             WHERE id > ? ORDER BY id LIMIT ?",
        )
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        let mut events = Vec::with_capacity(rows.len());
        for (id, owner_id, file_id, rel_path, old_rel_path, operation) in rows {
            let Ok(operation) = operation.parse() else {
                // The CHECK constraint makes this impossible; skip rather than fail the reader.
                continue;
            };
            events.push(ChangeEvent {
                id,
                owner_id,
                file_id,
                rel_path: RelPath::from_db(rel_path.0),
                old_rel_path: old_rel_path.map(|path| RelPath::from_db(path.0)),
                operation,
            });
        }
        Ok(events)
    }

    // -----------------------------------------------------------------------------------------
    // Reads
    // -----------------------------------------------------------------------------------------

    /// The row of one entry.
    pub async fn get(&self, owner: i64, rel: &RelPath) -> Result<Option<FileRow>> {
        let sql = format!("SELECT {COLUMNS} FROM files WHERE owner_id = ? AND rel_path = ?");
        let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(owner)
            .bind(rel.as_str())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(FileRow::from))
    }

    /// The row of `owner`'s entry with file id `id`, wherever it is now.
    pub async fn get_by_id(&self, owner: i64, id: i64) -> Result<Option<FileRow>> {
        let sql = format!("SELECT {COLUMNS} FROM files WHERE owner_id = ? AND id = ?");
        let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(owner)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(FileRow::from))
    }

    /// The rows of several entries, keyed by path. Missing entries are simply absent.
    pub async fn get_many(
        &self,
        owner: i64,
        rels: &[RelPath],
    ) -> Result<HashMap<RelPath, FileRow>> {
        let mut found = HashMap::with_capacity(rels.len());
        for chunk in rels.chunks(BATCH) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT {COLUMNS} FROM files WHERE owner_id = ? AND rel_path IN ({placeholders})"
            );
            let mut query = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql)).bind(owner);
            for rel in chunk {
                query = query.bind(rel.as_str());
            }
            for row in query.fetch_all(&self.pool).await? {
                let row = FileRow::from(row);
                found.insert(row.rel_path.clone(), row);
            }
        }
        Ok(found)
    }

    /// Every row at `dir` or below it, ordered by path.
    pub async fn subtree(&self, owner: i64, dir: &RelPath) -> Result<Vec<FileRow>> {
        let rows: Vec<Row> = match descendant_bounds(dir.as_str()) {
            Some((lower, upper)) => {
                let sql = format!(
                    "SELECT {COLUMNS} FROM files WHERE owner_id = ? \
                     AND (rel_path = ? OR (rel_path >= ? AND rel_path < ?)) ORDER BY rel_path"
                );
                sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(owner)
                    .bind(dir.as_str())
                    .bind(lower)
                    .bind(upper)
                    .fetch_all(&self.pool)
                    .await?
            }
            None => {
                let sql =
                    format!("SELECT {COLUMNS} FROM files WHERE owner_id = ? ORDER BY rel_path");
                sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(owner)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        Ok(rows.into_iter().map(FileRow::from).collect())
    }

    /// The number of entries strictly below `dir`.
    pub async fn count_below(&self, owner: i64, dir: &RelPath) -> Result<i64> {
        let count: (i64,) = match descendant_bounds(dir.as_str()) {
            Some((lower, upper)) => {
                sqlx::query_as(
                    "SELECT COUNT(*) FROM files WHERE owner_id = ? \
                     AND rel_path >= ? AND rel_path < ?",
                )
                .bind(owner)
                .bind(lower)
                .bind(upper)
                .fetch_one(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as("SELECT COUNT(*) FROM files WHERE owner_id = ? AND rel_path <> ''")
                    .bind(owner)
                    .fetch_one(&self.pool)
                    .await?
            }
        };
        Ok(count.0)
    }

    /// Up to `limit` entries strictly below `dir` whose name (last path segment) contains
    /// `needle`, ignoring case, ordered by path (the web file UI's search).
    ///
    /// The subtree is selected by range as everywhere else. For an ASCII needle, a `LIKE` on
    /// the whole path narrows the rows first (SQLite's `LIKE` ignores ASCII case only); the
    /// name itself is then compared with full Unicode lowercasing. At most `MAX_SCANNED` rows
    /// are looked at, so a search of a huge tree stays bounded.
    ///
    /// MySQL narrows exactly as SQLite does, so that both find the same rows: its `LIKE` on
    /// the bytes of `VARBINARY` is case-sensitive, so it compares the path with ASCII letters
    /// lowercased. `LOWER` of the bytes read as latin1 lowercases A to Z and maps no other byte
    /// to ASCII (the needle is ASCII, and in UTF-8 no byte of a multi-byte character is), and
    /// the comparison is then made on the resulting bytes.
    pub async fn search_names(
        &self,
        owner: i64,
        dir: &RelPath,
        needle: &str,
        limit: usize,
    ) -> Result<Vec<FileRow>> {
        const PAGE: i64 = 1000;
        const MAX_SCANNED: usize = 200_000;
        let needle = needle.to_lowercase();
        if needle.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let (lower, upper) = descendant_bounds(dir.as_str())
            .unwrap_or_else(|| (String::new(), "\u{10ffff}".to_owned()));
        // `%`, `_` and the escape character itself are literal in the needle.
        let pattern = needle.is_ascii().then(|| {
            let mut pattern = String::from("%");
            for ch in needle.chars() {
                if matches!(ch, '%' | '_' | '\\') {
                    pattern.push('\\');
                }
                pattern.push(ch);
            }
            pattern.push('%');
            pattern
        });
        let like = Backend::of(&self.pool).pick(
            "rel_path LIKE ? ESCAPE '\\'",
            "CAST(LOWER(CONVERT(rel_path USING latin1)) AS BINARY) LIKE ? ESCAPE '\\'",
        );
        let sql = format!(
            "SELECT {COLUMNS} FROM files WHERE owner_id = ? AND rel_path > ? AND rel_path < ? \
             AND rel_path <> '' AND (? IS NULL OR {like}) ORDER BY rel_path LIMIT ?"
        );
        let mut found = Vec::new();
        let mut after = lower.clone();
        let mut scanned = 0;
        loop {
            let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql.clone()))
                .bind(owner)
                .bind(&after)
                .bind(&upper)
                .bind(pattern.as_deref())
                .bind(pattern.as_deref())
                .bind(PAGE)
                .fetch_all(&self.pool)
                .await?;
            let count = rows.len();
            scanned += count;
            for row in rows {
                let row = FileRow::from(row);
                after = row.rel_path.as_str().to_owned();
                let matches = row
                    .rel_path
                    .file_name()
                    .is_some_and(|name| name.to_lowercase().contains(&needle));
                if matches {
                    found.push(row);
                    if found.len() == limit {
                        return Ok(found);
                    }
                }
            }
            if count < PAGE as usize || scanned >= MAX_SCANNED {
                return Ok(found);
            }
        }
    }

    /// The favorites strictly below `dir` (and `dir` itself when `include_dir` is set), ordered
    /// by path. Served by the partial index `files_favorites`.
    pub async fn favorites(
        &self,
        owner: i64,
        dir: &RelPath,
        include_dir: bool,
    ) -> Result<Vec<FileRow>> {
        let rows: Vec<Row> = match descendant_bounds(dir.as_str()) {
            Some((lower, upper)) => {
                let sql = format!(
                    "SELECT {COLUMNS} FROM files WHERE owner_id = ? AND favorite = 1 \
                     AND ((rel_path >= ? AND rel_path < ?) OR (? AND rel_path = ?)) \
                     ORDER BY rel_path"
                );
                sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(owner)
                    .bind(lower)
                    .bind(upper)
                    .bind(include_dir)
                    .bind(dir.as_str())
                    .fetch_all(&self.pool)
                    .await?
            }
            None => {
                let sql = format!(
                    "SELECT {COLUMNS} FROM files WHERE owner_id = ? AND favorite = 1 \
                     AND (rel_path <> '' OR ?) ORDER BY rel_path"
                );
                sqlx::query_as(sqlx::AssertSqlSafe(sql))
                    .bind(owner)
                    .bind(include_dir)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        Ok(rows.into_iter().map(FileRow::from).collect())
    }

    /// All dead properties of an entry.
    pub async fn dead_props(&self, file_id: i64) -> Result<Vec<DeadProp>> {
        let rows: Vec<(Text, Text, Vec<u8>)> = sqlx::query_as(
            "SELECT namespace, name, xml FROM dead_props WHERE file_id = ? \
             ORDER BY namespace, name",
        )
        .bind(file_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(namespace, name, xml)| DeadProp {
                namespace: namespace.0,
                name: name.0,
                xml,
            })
            .collect())
    }

    /// The dead properties of several entries, keyed by file id; entries without any are
    /// absent. One query per [`BATCH`] ids, so that listing a folder does not cost a query per
    /// entry.
    pub async fn dead_props_many(&self, file_ids: &[i64]) -> Result<HashMap<i64, Vec<DeadProp>>> {
        let mut found: HashMap<i64, Vec<DeadProp>> = HashMap::new();
        for chunk in file_ids.chunks(BATCH) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT file_id, namespace, name, xml FROM dead_props \
                 WHERE file_id IN ({placeholders}) ORDER BY file_id, namespace, name"
            );
            let mut query =
                sqlx::query_as::<_, (i64, Text, Text, Vec<u8>)>(sqlx::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            for (file_id, namespace, name, xml) in query.fetch_all(&self.pool).await? {
                found.entry(file_id).or_default().push(DeadProp {
                    namespace: namespace.0,
                    name: name.0,
                    xml,
                });
            }
        }
        Ok(found)
    }

    /// One dead property of an entry.
    pub async fn dead_prop(
        &self,
        file_id: i64,
        namespace: &str,
        name: &str,
    ) -> Result<Option<Vec<u8>>> {
        Ok(sqlx::query_scalar(
            "SELECT xml FROM dead_props WHERE file_id = ? AND namespace = ? AND name = ?",
        )
        .bind(file_id)
        .bind(namespace)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?)
    }

    // -----------------------------------------------------------------------------------------
    // Adoption of entries the server did not create
    // -----------------------------------------------------------------------------------------

    /// Creates rows for entries that exist on disk but have no row yet, and returns the rows of
    /// all of them.
    ///
    /// This happens for the root of a new tree, after a crash between a file system change and
    /// its metadata update, and for changes made behind the server's back. Adoption is
    /// discovery, not a change: it neither bumps ancestor ETags nor writes the change log
    /// (that is `rescan`'s job). Existing rows are left untouched. The bytes of the files it
    /// adopts count for the owner's quota at once (`storage_usage`, [`crate::quota`]).
    pub async fn adopt(&self, owner: i64, entries: &[(RelPath, DiskStat)]) -> Result<Vec<FileRow>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = db::begin_immediate(&self.pool).await?;
        let mut rows = Vec::with_capacity(entries.len());
        let mut adopted = 0_i64;
        for (rel, stat) in entries {
            let row = match select(&mut tx, owner, rel).await? {
                Some(row) => row,
                None => {
                    if !stat.is_dir {
                        adopted = adopted.saturating_add(to_db_size(stat.size));
                    }
                    insert(&mut tx, owner, rel, *stat, Etag::Derived, None).await?
                }
            };
            rows.push(row);
        }
        crate::quota::add_file_bytes(&mut tx, owner, adopted).await?;
        tx.commit().await?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------------------------
    // Changes
    // -----------------------------------------------------------------------------------------

    /// Records that a file was written (created or overwritten) at `rel`.
    ///
    /// An existing file row keeps its id; otherwise a new id is allocated and stale rows at or
    /// below `rel` (for example a directory that was replaced out of band) are removed first,
    /// so that dead properties never survive a delete and re-create. The S3 metadata of the
    /// previous version is removed: it described other content, and an overwritten public
    /// object becomes private. `md5` is the MD5 of the new content, if the writer computed it.
    pub async fn record_write(
        &self,
        owner: i64,
        rel: &RelPath,
        stat: DiskStat,
        md5: Option<[u8; 16]>,
    ) -> Result<FileRow> {
        self.write_version(owner, rel, stat, md5, None, None).await
    }

    /// Records that a file was written through the S3 API at `rel`, like
    /// [`MetaStore::record_write`], and stores `object` as the new version's S3 metadata in the
    /// same transaction. `spelled` is the path as the S3 key spelled it (NFC of it is `rel`);
    /// `None` keeps the row's spelling.
    pub async fn record_object_write(
        &self,
        owner: i64,
        rel: &RelPath,
        stat: DiskStat,
        md5: Option<[u8; 16]>,
        object: &ObjectMeta,
        spelled: Option<&str>,
    ) -> Result<FileRow> {
        self.write_version(owner, rel, stat, md5, Some(object), spelled)
            .await
    }

    async fn write_version(
        &self,
        owner: i64,
        rel: &RelPath,
        stat: DiskStat,
        md5: Option<[u8; 16]>,
        object: Option<&ObjectMeta>,
        spelled: Option<&str>,
    ) -> Result<FileRow> {
        debug_assert!(!stat.is_dir);
        let mut tx = db::begin_immediate(&self.pool).await?;
        let existing = select(&mut tx, owner, rel).await?;
        let (row, delta, operation) = match existing {
            Some(old) if !old.is_dir => {
                let etag = written_file_etag(old.id, stat.mtime_ns, stat.size);
                sqlx::query(
                    "UPDATE files SET etag = ?, mtime_ns = ?, size = ?, md5 = ? WHERE id = ?",
                )
                .bind(&etag)
                .bind(stat.mtime_ns)
                .bind(to_db_size(stat.size))
                .bind(md5.as_ref().map(<[u8; 16]>::as_slice))
                .bind(old.id)
                .execute(&mut *tx)
                .await?;
                let delta = to_db_size(stat.size) - to_db_size(old.size);
                let row = FileRow {
                    etag,
                    mtime_ns: stat.mtime_ns,
                    size: stat.size,
                    md5,
                    ..old
                };
                (row, delta, ChangeOperation::Modify)
            }
            stale => {
                let removed = delete_subtree(&mut tx, owner, rel).await?;
                let stale_size = stale.map_or(removed, |row| to_db_size(row.size));
                let row = insert(&mut tx, owner, rel, stat, Etag::Written, md5).await?;
                (
                    row,
                    to_db_size(stat.size) - stale_size,
                    ChangeOperation::Create,
                )
            }
        };
        let row = match spelled {
            Some(spelled) => FileRow {
                s3_path: set_spelling(&mut tx, row.id, rel, spelled).await?,
                ..row
            },
            None => row,
        };
        // A new row has no metadata yet; an overwritten one loses its old version's.
        match object {
            Some(object) => objects::store_object_meta(&mut tx, row.id, object).await?,
            None => objects::clear_object_meta(&mut tx, row.id).await?,
        }
        propagate(&mut tx, owner, rel, delta).await?;
        let event = log_change(&mut tx, owner, row.id, rel, None, operation).await?;
        tx.commit().await?;
        self.publish(&[event]);
        Ok(row)
    }

    /// Sets the MD5 of file `file_id`'s version with ETag `etag` (`rescan --checksums`).
    /// Returns `false`, and changes nothing, when the file is gone, is a directory or has been
    /// written since: the MD5 always describes the version it was computed for. Nothing about
    /// the content changes, so ETags stay and nothing is logged.
    pub async fn set_md5(&self, file_id: i64, etag: &str, md5: [u8; 16]) -> Result<bool> {
        let mut tx = db::begin_immediate(&self.pool).await?;
        let updated =
            sqlx::query("UPDATE files SET md5 = ? WHERE id = ? AND etag = ? AND is_dir = 0")
                .bind(md5.as_slice())
                .bind(file_id)
                .bind(etag)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        tx.commit().await?;
        Ok(updated == 1)
    }

    /// Up to `limit` files without an MD5 whose ids follow `after`, by id, with their owners:
    /// what `rescan --checksums` works through. Only the owner `owner`'s, if given.
    pub async fn files_without_md5(
        &self,
        owner: Option<i64>,
        after: i64,
        limit: u32,
    ) -> Result<Vec<(i64, FileRow)>> {
        #[derive(FromRow)]
        struct Owned {
            owner_id: i64,
            #[sqlx(flatten)]
            row: Row,
        }
        let sql = format!(
            "SELECT owner_id, {COLUMNS} FROM files WHERE is_dir = 0 AND md5 IS NULL AND id > ? \
             AND (? IS NULL OR owner_id = ?) ORDER BY id LIMIT ?"
        );
        let rows: Vec<Owned> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(after)
            .bind(owner)
            .bind(owner)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|owned| (owned.owner_id, FileRow::from(owned.row)))
            .collect())
    }

    /// Records that a directory was created at `rel`.
    pub async fn record_mkdir(&self, owner: i64, rel: &RelPath, mtime_ns: i64) -> Result<FileRow> {
        self.record_spelled_mkdir(owner, rel, mtime_ns, None).await
    }

    /// Records that a directory was created at `rel` for an S3 key that spells it `spelled`
    /// (`None`: as its parent's spelling and its name say). Below a parent spelled otherwise
    /// than `spelled` says, the directory is spelled as its parent instead, so that a row's
    /// spelling always continues its parent's (the key's writer then finds the conflict).
    pub async fn record_spelled_mkdir(
        &self,
        owner: i64,
        rel: &RelPath,
        mtime_ns: i64,
        spelled: Option<&str>,
    ) -> Result<FileRow> {
        let mut tx = db::begin_immediate(&self.pool).await?;
        let stale = select(&mut tx, owner, rel).await?;
        let removed = delete_subtree(&mut tx, owner, rel).await?;
        let stale_size = stale.map_or(removed, |row| to_db_size(row.size));
        let stat = DiskStat {
            is_dir: true,
            mtime_ns,
            size: 0,
        };
        let mut row = insert(&mut tx, owner, rel, stat, Etag::Written, None).await?;
        if let Some(spelled) = spelled {
            // `insert` spelled it as its parent; only the name may differ.
            let parent = |path: &str| path.rsplit_once('/').map(|(parent, _)| parent.to_owned());
            if parent(row.spelled()) == parent(spelled) {
                row.s3_path = set_spelling(&mut tx, row.id, rel, spelled).await?;
            }
        }
        propagate(&mut tx, owner, rel, -stale_size).await?;
        let event = log_change(&mut tx, owner, row.id, rel, None, ChangeOperation::Create).await?;
        tx.commit().await?;
        self.publish(&[event]);
        Ok(row)
    }

    /// Gives the folder `rel` and everything below it the S3 spelling `spelled` for `rel`, if no
    /// file is below it (S3 sees nothing there, so another spelling of it may be used). Returns
    /// `false`, and changes nothing, when files are below it or it is gone.
    pub async fn respell_empty_folder(
        &self,
        owner: i64,
        rel: &RelPath,
        spelled: &str,
    ) -> Result<bool> {
        let mut tx = db::begin_immediate(&self.pool).await?;
        let Some(folder) = select(&mut tx, owner, rel).await? else {
            return Ok(false);
        };
        let (lower, upper) = descendant_bounds(rel.as_str()).unwrap_or_default();
        let Flag(has_files) = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM files WHERE owner_id = ? AND is_dir = 0 \
             AND rel_path >= ? AND rel_path < ?)",
        )
        .bind(owner)
        .bind(&lower)
        .bind(&upper)
        .fetch_one(&mut *tx)
        .await?;
        if !folder.is_dir || has_files {
            return Ok(false);
        }
        // `length` and `substr` count characters in SQLite and bytes of the VARBINARY column in
        // MySQL; either way they agree with each other.
        sqlx::query(
            "UPDATE files SET s3_path = ? || substr(COALESCE(s3_path, rel_path), length(?) + 1) \
             WHERE owner_id = ? AND (rel_path = ? OR (rel_path >= ? AND rel_path < ?))",
        )
        .bind(spelled)
        .bind(folder.spelled())
        .bind(owner)
        .bind(rel.as_str())
        .bind(&lower)
        .bind(&upper)
        .execute(&mut *tx)
        .await?;
        drop_plain_spellings(&mut tx, owner, rel).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Records that `rel` and everything below it were deleted. Returns the removed row of
    /// `rel` itself, if it had one.
    pub async fn record_delete(&self, owner: i64, rel: &RelPath) -> Result<Option<FileRow>> {
        assert!(!rel.is_root(), "the root cannot be deleted");
        let mut tx = db::begin_immediate(&self.pool).await?;
        let row = select(&mut tx, owner, rel).await?;
        let removed = delete_subtree(&mut tx, owner, rel).await?;
        let size = row.as_ref().map_or(removed, |row| to_db_size(row.size));
        propagate(&mut tx, owner, rel, -size).await?;
        let mut events = Vec::new();
        if let Some(row) = &row {
            events.push(
                log_change(&mut tx, owner, row.id, rel, None, ChangeOperation::Delete).await?,
            );
        }
        tx.commit().await?;
        self.publish(&events);
        Ok(row)
    }

    /// Records that `from` (with its subtree) was renamed to `to`, replacing whatever was at
    /// `to`. Ids, ETags of the moved entries, favorites and dead properties move along.
    ///
    /// `stat` describes the moved entry at its new location; it is used when `from` had no row
    /// (the entry is then adopted at `to` as if newly created).
    pub async fn record_move(
        &self,
        owner: i64,
        from: &RelPath,
        to: &RelPath,
        stat: DiskStat,
    ) -> Result<FileRow> {
        assert!(
            !from.is_root() && !to.is_root() && !to.starts_with(from) && !from.starts_with(to),
            "invalid move {from} -> {to}"
        );
        let mut tx = db::begin_immediate(&self.pool).await?;
        check_moved_length(&mut tx, owner, from, to).await?;

        // Whatever was at the destination has been replaced.
        let replaced = select(&mut tx, owner, to).await?;
        let replaced_removed = delete_subtree(&mut tx, owner, to).await?;
        let replaced_size = replaced.map_or(replaced_removed, |row| to_db_size(row.size));
        propagate(&mut tx, owner, to, -replaced_size).await?;

        let (row, event) = match select(&mut tx, owner, from).await? {
            Some(source) => {
                respell_moved(&mut tx, owner, &source, from, to).await?;
                sqlx::query("UPDATE files SET rel_path = ? WHERE owner_id = ? AND rel_path = ?")
                    .bind(to.as_str())
                    .bind(owner)
                    .bind(from.as_str())
                    .execute(&mut *tx)
                    .await?;
                if let Some((lower, upper)) = descendant_bounds(from.as_str()) {
                    // `<to> || substr(rel_path, length(<from>) + 1)` keeps the part below
                    // `from`, including its leading slash.
                    sqlx::query(
                        "UPDATE files SET rel_path = ? || substr(rel_path, length(?) + 1) \
                         WHERE owner_id = ? AND rel_path >= ? AND rel_path < ?",
                    )
                    .bind(to.as_str())
                    .bind(from.as_str())
                    .bind(owner)
                    .bind(lower)
                    .bind(upper)
                    .execute(&mut *tx)
                    .await?;
                }
                drop_plain_spellings(&mut tx, owner, to).await?;
                let size = to_db_size(source.size);
                propagate(&mut tx, owner, from, -size).await?;
                propagate(&mut tx, owner, to, size).await?;
                let event = log_change(
                    &mut tx,
                    owner,
                    source.id,
                    to,
                    Some(from),
                    ChangeOperation::Move,
                )
                .await?;
                let row = select(&mut tx, owner, to).await?.unwrap_or(FileRow {
                    rel_path: to.clone(),
                    ..source
                });
                (row, event)
            }
            None => {
                let row = insert(&mut tx, owner, to, stat, Etag::Derived, None).await?;
                propagate(&mut tx, owner, from, 0).await?;
                propagate(&mut tx, owner, to, to_db_size(row.size)).await?;
                let event =
                    log_change(&mut tx, owner, row.id, to, None, ChangeOperation::Create).await?;
                (row, event)
            }
        };
        tx.commit().await?;
        self.publish(&[event]);
        Ok(row)
    }

    /// Records that the subtree at `from` was copied to `to`, replacing whatever was there.
    ///
    /// `entries` lists what the copy produced on disk, as paths relative to `to` (the root
    /// entry is [`RelPath::root`]), parents before children. Every copied entry gets a new
    /// id; dead properties and creation times are copied from the corresponding source
    /// entries, favorites are not.
    pub async fn record_copy(
        &self,
        owner: i64,
        from: &RelPath,
        to: &RelPath,
        entries: &[(RelPath, DiskStat)],
    ) -> Result<FileRow> {
        assert!(
            !to.is_root() && !to.starts_with(from),
            "invalid copy {from} -> {to}"
        );
        assert!(
            entries.first().is_some_and(|(rel, _)| rel.is_root()),
            "the copied entry itself must come first"
        );
        let mut tx = db::begin_immediate(&self.pool).await?;

        let replaced = select(&mut tx, owner, to).await?;
        let replaced_removed = delete_subtree(&mut tx, owner, to).await?;
        let replaced_size = replaced.map_or(replaced_removed, |row| to_db_size(row.size));

        // Source ids by path relative to `from` (a range query over the source subtree).
        let mut sources: HashMap<RelPath, i64> = HashMap::new();
        for source in select_subtree(&mut tx, owner, from).await? {
            if let Some(relative) = source.rel_path.strip_prefix(from) {
                sources.insert(relative, source.id);
            }
        }

        // Recursive directory sizes of the copy.
        let mut dir_sizes: HashMap<RelPath, u64> = HashMap::new();
        for (relative, stat) in entries.iter().filter(|(_, stat)| !stat.is_dir) {
            for ancestor in relative.ancestors() {
                *dir_sizes.entry(ancestor).or_default() += stat.size;
            }
        }

        let mut top = None;
        let count = u32::try_from(entries.len()).unwrap_or(u32::MAX);
        let mut next_id = db::next_ids(&mut tx, "files", count).await?;
        for (relative, stat) in entries {
            let mut stat = *stat;
            if stat.is_dir {
                stat.size = dir_sizes.get(relative).copied().unwrap_or(0);
            }
            let rel = to.join_path(relative);
            let id = next_id;
            next_id += 1;
            let mut row = insert_as(&mut tx, id, owner, &rel, stat, Etag::Written, None).await?;
            if let Some(source_id) = sources.get(relative) {
                sqlx::query(
                    "INSERT INTO dead_props (file_id, namespace, name, xml) \
                     SELECT ?, namespace, name, xml FROM dead_props WHERE file_id = ?",
                )
                .bind(row.id)
                .bind(source_id)
                .execute(&mut *tx)
                .await?;
                // The same content: the MD5 is the source's, if its size still matches.
                let (creation_time, Flag(source_is_dir), source_size, source_md5): (
                    i64,
                    Flag,
                    i64,
                    Option<Vec<u8>>,
                ) = sqlx::query_as(
                    "SELECT creation_time, is_dir, size, md5 FROM files WHERE id = ?",
                )
                .bind(source_id)
                .fetch_one(&mut *tx)
                .await?;
                let md5 = source_md5
                    .filter(|_| !source_is_dir && source_size == to_db_size(stat.size))
                    .and_then(|md5| <[u8; 16]>::try_from(md5).ok());
                sqlx::query("UPDATE files SET creation_time = ?, md5 = ? WHERE id = ?")
                    .bind(creation_time)
                    .bind(md5.as_ref().map(<[u8; 16]>::as_slice))
                    .bind(row.id)
                    .execute(&mut *tx)
                    .await?;
                row.creation_time = creation_time;
                row.md5 = md5;
            }
            top.get_or_insert(row);
        }
        let top = top.expect("entries is not empty");
        propagate(&mut tx, owner, to, to_db_size(top.size) - replaced_size).await?;
        let event = log_change(&mut tx, owner, top.id, to, None, ChangeOperation::Create).await?;
        tx.commit().await?;
        self.publish(&[event]);
        Ok(top)
    }

    /// Brings the rows of `scope` and everything below it in line with what is on disk (the
    /// core of `gono-cloud rescan`), in one transaction.
    ///
    /// - `ancestors` are the strict ancestors of `scope` as found on disk (from the root down);
    ///   missing rows are created for them silently, like [`MetaStore::adopt`].
    /// - `entries` are `scope` and everything below it on disk; empty when `scope` is gone.
    ///
    /// Rows without an entry (or of the wrong kind) are removed, entries without a row get
    /// one, and files whose size or modification time differ get the ETag the WebDAV layer
    /// already reports for them ([`derived_file_etag`]). Directory sizes inside `scope` are
    /// recomputed from the entries, the ancestors of `scope` are adjusted by the difference,
    /// and every directory above a change gets a new ETag. The change log records the top-most
    /// added and removed entries and every modified file, so clients and notify_push see the
    /// changes.
    ///
    /// With `dry_run`, the transaction is rolled back: the result says what would change.
    pub async fn reconcile(
        &self,
        owner: i64,
        scope: &RelPath,
        ancestors: &[(RelPath, DiskStat)],
        entries: &[(RelPath, DiskStat)],
        dry_run: bool,
    ) -> Result<Reconciled> {
        let mut tx = db::begin_immediate(&self.pool).await?;
        let mut report = Reconciled::default();
        let mut events = Vec::new();

        // The root and the ancestors of the scope are adopted, never reported.
        let mut known: Vec<(RelPath, DiskStat)> = ancestors.to_vec();
        if scope.is_root()
            && let Some(root) = entries.iter().find(|(rel, _)| rel.is_root())
        {
            known.push(root.clone());
        }
        // Adopted rows start with size 0; correcting that is not drift.
        let mut adopted: HashSet<RelPath> = HashSet::new();
        for (rel, stat) in &known {
            if select(&mut tx, owner, rel).await?.is_none() {
                insert(&mut tx, owner, rel, *stat, Etag::Derived, None).await?;
                adopted.insert(rel.clone());
            }
        }

        let rows: HashMap<RelPath, FileRow> = select_subtree(&mut tx, owner, scope)
            .await?
            .into_iter()
            .map(|row| (row.rel_path.clone(), row))
            .collect();
        let disk: HashMap<&RelPath, DiskStat> =
            entries.iter().map(|(rel, stat)| (rel, *stat)).collect();
        let old_scope_size = rows.get(scope).map_or(0, |row| to_db_size(row.size));

        // Paths whose ancestors need a new ETag.
        let mut changed: Vec<RelPath> = Vec::new();

        // 1. Rows without a matching entry.
        let stale: BTreeSet<RelPath> = rows
            .values()
            .filter(|row| {
                disk.get(&row.rel_path)
                    .is_none_or(|stat| stat.is_dir != row.is_dir)
            })
            .map(|row| row.rel_path.clone())
            .collect();
        report.removed_rows = stale.len();
        for rel in &stale {
            let below_stale = rel.parent().is_some_and(|parent| stale.contains(&parent));
            if below_stale || rel.is_root() {
                continue;
            }
            delete_subtree(&mut tx, owner, rel).await?;
            let id = rows[rel].id;
            events.push(log_change(&mut tx, owner, id, rel, None, ChangeOperation::Delete).await?);
            report.removed.push(rel.clone());
            changed.push(rel.clone());
        }

        // 2. Entries without a row (including those whose row was of the wrong kind).
        let mut current: HashMap<RelPath, FileRow> = rows
            .into_iter()
            .filter(|(rel, _)| !stale.contains(rel))
            .collect();
        // `entries` lists parents before children, so a new entry's parent is new exactly when
        // it was inserted earlier in this loop.
        let mut new_paths: HashSet<RelPath> = HashSet::new();
        let is_new = |rel: &RelPath| {
            !current.contains_key(rel) && !known.iter().any(|(known, _)| known == rel)
        };
        let count = entries.iter().filter(|(rel, _)| is_new(rel)).count();
        let mut next_id = match u32::try_from(count) {
            Ok(0) => 0,
            Ok(count) => db::next_ids(&mut tx, "files", count).await?,
            Err(_) => db::next_ids(&mut tx, "files", u32::MAX).await?,
        };
        for (rel, stat) in entries {
            if current.contains_key(rel) || known.iter().any(|(known, _)| known == rel) {
                continue;
            }
            let id = next_id;
            next_id += 1;
            let row = insert_as(&mut tx, id, owner, rel, *stat, Etag::Derived, None).await?;
            report.added_rows += 1;
            let parent_is_new = rel
                .parent()
                .is_some_and(|parent| new_paths.contains(&parent));
            if !parent_is_new || rel == scope {
                events.push(
                    log_change(&mut tx, owner, row.id, rel, None, ChangeOperation::Create).await?,
                );
                report.added.push(rel.clone());
                changed.push(rel.clone());
            }
            new_paths.insert(rel.clone());
            current.insert(rel.clone(), row);
        }

        // 3. Files whose size or time changed.
        for (rel, stat) in entries.iter().filter(|(_, stat)| !stat.is_dir) {
            let Some(row) = current.get(rel) else {
                continue;
            };
            if row.mtime_ns == stat.mtime_ns && row.size == stat.size {
                continue;
            }
            let etag = derived_file_etag(row.id, stat.mtime_ns, stat.size);
            sqlx::query(
                "UPDATE files SET etag = ?, mtime_ns = ?, size = ?, md5 = NULL WHERE id = ?",
            )
            .bind(&etag)
            .bind(stat.mtime_ns)
            .bind(to_db_size(stat.size))
            .bind(row.id)
            .execute(&mut *tx)
            .await?;
            // New content behind the server's back: the S3 metadata and the MD5 described the
            // old one.
            objects::clear_object_meta(&mut tx, row.id).await?;
            if !new_paths.contains(rel) {
                events.push(
                    log_change(&mut tx, owner, row.id, rel, None, ChangeOperation::Modify).await?,
                );
                report.modified.push(rel.clone());
                changed.push(rel.clone());
            }
        }

        // 4. Recursive directory sizes inside the scope, from the entries.
        let mut sizes: HashMap<RelPath, u64> = entries
            .iter()
            .filter(|(_, stat)| stat.is_dir)
            .map(|(rel, _)| (rel.clone(), 0))
            .collect();
        for (rel, stat) in entries.iter().filter(|(_, stat)| !stat.is_dir) {
            for ancestor in rel.ancestors() {
                if let Some(size) = sizes.get_mut(&ancestor) {
                    *size += stat.size;
                }
            }
        }
        // Directories above a reported change get a new ETag (and their new size is explained
        // by that change); any other size difference is drift.
        let mut bump: BTreeSet<RelPath> = changed.iter().flat_map(RelPath::ancestors).collect();
        let explained = bump.clone();
        for (rel, size) in &sizes {
            let Some(row) = current.get(rel) else {
                continue;
            };
            if row.size == *size {
                continue;
            }
            sqlx::query("UPDATE files SET size = ? WHERE id = ?")
                .bind(to_db_size(*size))
                .bind(row.id)
                .execute(&mut *tx)
                .await?;
            if !new_paths.contains(rel) && !adopted.contains(rel) && !explained.contains(rel) {
                report.resized += 1;
                bump.insert(rel.clone());
                bump.extend(rel.ancestors());
            }
        }

        // 5. The ancestors of the scope follow the scope's new total.
        let new_scope_size = match disk.get(scope) {
            Some(stat) if stat.is_dir => sizes.get(scope).copied().map_or(0, to_db_size),
            Some(stat) => to_db_size(stat.size),
            None => 0,
        };
        let delta = new_scope_size - old_scope_size;
        if delta != 0 {
            bump.extend(scope.ancestors());
        }
        for ancestor in scope.ancestors() {
            sqlx::query(tx.backend().pick(
                "UPDATE files SET size = max(size + ?, 0) WHERE owner_id = ? AND rel_path = ?",
                "UPDATE files SET size = GREATEST(size + ?, 0) WHERE owner_id = ? AND rel_path = ?",
            ))
            .bind(delta)
            .bind(owner)
            .bind(ancestor.as_str())
            .execute(&mut *tx)
            .await?;
        }

        // 6. New ETags for every directory above a change.
        for dir in &bump {
            sqlx::query(
                "UPDATE files SET etag = ? WHERE owner_id = ? AND rel_path = ? AND is_dir = 1",
            )
            .bind(dir_etag())
            .bind(owner)
            .bind(dir.as_str())
            .execute(&mut *tx)
            .await?;
        }

        // The owner's usage follows the rows (`storage_usage`, [`crate::quota`]).
        crate::quota::count_file_bytes(&mut tx, owner).await?;

        if dry_run {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
            self.publish(&events);
        }
        Ok(report)
    }

    /// Sets the creation time a client reported (`X-OC-CTime`, `nc:creation_time`), in UNIX
    /// seconds. Not content, so ETags stay the same.
    pub async fn set_creation_time(&self, file_id: i64, seconds: i64) -> Result<()> {
        let mut tx = db::begin_immediate(&self.pool).await?;
        sqlx::query("UPDATE files SET creation_time = ? WHERE id = ?")
            .bind(seconds.max(0))
            .bind(file_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Sets or clears the favorite flag. Favorites are not content, so ETags stay the same.
    pub async fn set_favorite(&self, file_id: i64, favorite: bool) -> Result<()> {
        let mut tx = db::begin_immediate(&self.pool).await?;
        sqlx::query("UPDATE files SET favorite = ? WHERE id = ?")
            .bind(favorite)
            .bind(file_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Applies the changes of a PROPPATCH to the dead properties of an entry, in order and in
    /// one transaction. Properties are not content, so ETags stay the same.
    pub async fn patch_dead_props(&self, file_id: i64, changes: &[PropChange]) -> Result<()> {
        let mut tx = db::begin_immediate(&self.pool).await?;
        for change in changes {
            match change {
                PropChange::Set(prop) => {
                    sqlx::query(tx.backend().pick(
                        "INSERT INTO dead_props (file_id, namespace, name, xml) \
                         VALUES (?, ?, ?, ?) \
                         ON CONFLICT (file_id, namespace, name) DO UPDATE SET xml = excluded.xml",
                        "INSERT INTO dead_props (file_id, namespace, name, xml) \
                         VALUES (?, ?, ?, ?) ON DUPLICATE KEY UPDATE xml = VALUES(xml)",
                    ))
                    .bind(file_id)
                    .bind(&prop.namespace)
                    .bind(&prop.name)
                    .bind(&prop.xml)
                    .execute(&mut *tx)
                    .await?;
                }
                PropChange::Remove(namespace, name) => {
                    sqlx::query(
                        "DELETE FROM dead_props WHERE file_id = ? AND namespace = ? AND name = ?",
                    )
                    .bind(file_id)
                    .bind(namespace)
                    .bind(name)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

/// How the ETag of an inserted file row is chosen.
#[derive(Clone, Copy)]
enum Etag {
    /// A version written by the server ([`written_file_etag`]).
    Written,
    /// An adopted entry ([`derived_file_etag`]).
    Derived,
}

/// Before the subtree at `from` (whose row is `source`) moves to `to`: gives it the S3
/// spelling of its new place. The moved entry keeps the spelling of its own name if the move
/// keeps the name, and everything below keeps the spelling of its path below it; rows whose
/// spelling ends up equal to their path lose it.
async fn respell_moved(
    tx: &mut Tx,
    owner: i64,
    source: &FileRow,
    from: &RelPath,
    to: &RelPath,
) -> Result<()> {
    let old_spelled = source.spelled().to_owned();
    let parent_spelled = match to.parent().filter(|parent| !parent.is_root()) {
        Some(parent) => select(tx, owner, &parent).await?.map_or_else(
            || parent.as_str().to_owned(),
            |row| row.spelled().to_owned(),
        ),
        None => String::new(),
    };
    let name = if to.file_name() == from.file_name() {
        old_spelled
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned()
    } else {
        to.file_name().unwrap_or_default().to_owned()
    };
    let new_spelled = if parent_spelled.is_empty() {
        name
    } else {
        format!("{parent_spelled}/{name}")
    };
    if old_spelled == from.as_str() && new_spelled == to.as_str() {
        // Spelled as the tree on both sides: only rows below with a spelling of their own
        // change, and their prefix maps as rel_path does.
        let Flag(has_spellings) = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM files WHERE owner_id = ? AND s3_path IS NOT NULL \
             AND rel_path >= ? AND rel_path < ?)",
        )
        .bind(owner)
        .bind(format!("{}/", from.as_str()))
        .bind(format!("{}0", from.as_str()))
        .fetch_one(&mut **tx)
        .await?;
        if !has_spellings {
            return Ok(());
        }
    }
    // `<new> || substr(spelled, length(<old>) + 1)` keeps the part below `from`, with its
    // slash.
    sqlx::query(
        "UPDATE files SET s3_path = ? || substr(COALESCE(s3_path, rel_path), length(?) + 1) \
         WHERE owner_id = ? AND (rel_path = ? OR (rel_path >= ? AND rel_path < ?))",
    )
    .bind(&new_spelled)
    .bind(&old_spelled)
    .bind(owner)
    .bind(from.as_str())
    .bind(format!("{}/", from.as_str()))
    .bind(format!("{}0", from.as_str()))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// After a move to `to`: drops the spelling of rows at and below `to` that are spelled as
/// their path.
async fn drop_plain_spellings(tx: &mut Tx, owner: i64, to: &RelPath) -> Result<()> {
    sqlx::query(
        "UPDATE files SET s3_path = NULL WHERE owner_id = ? AND s3_path = rel_path \
         AND (rel_path = ? OR (rel_path >= ? AND rel_path < ?))",
    )
    .bind(owner)
    .bind(to.as_str())
    .bind(format!("{}/", to.as_str()))
    .bind(format!("{}0", to.as_str()))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn select(tx: &mut Tx, owner: i64, rel: &RelPath) -> Result<Option<FileRow>> {
    let sql = format!("SELECT {COLUMNS} FROM files WHERE owner_id = ? AND rel_path = ?");
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(owner)
        .bind(rel.as_str())
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.map(FileRow::from))
}

async fn select_subtree(tx: &mut Tx, owner: i64, dir: &RelPath) -> Result<Vec<FileRow>> {
    let (lower, upper) = descendant_bounds(dir.as_str()).unwrap_or_default();
    let sql = format!(
        "SELECT {COLUMNS} FROM files WHERE owner_id = ? \
         AND (rel_path = ? OR (rel_path >= ? AND rel_path < ?) OR ? = '')"
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(owner)
        .bind(dir.as_str())
        .bind(lower)
        .bind(upper)
        .bind(dir.as_str())
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.into_iter().map(FileRow::from).collect())
}

/// Inserts a row with a new id and returns it. See [`insert_as`].
async fn insert(
    tx: &mut Tx,
    owner: i64,
    rel: &RelPath,
    stat: DiskStat,
    etag: Etag,
    md5: Option<[u8; 16]>,
) -> Result<FileRow> {
    let id = db::next_id(tx, "files").await?;
    insert_as(tx, id, owner, rel, stat, etag, md5).await
}

/// Inserts the row `id` (from [`db::next_id`] or [`db::next_ids`]) and returns it.
/// Directories start with size 0 unless `stat.size` says otherwise (used by
/// [`MetaStore::record_copy`]). A file's content has the MD5 `md5`, if known. Paths longer
/// than [`MAX_PATH_BYTES`] are refused, so that every backend stores the same paths.
#[allow(clippy::too_many_arguments)]
async fn insert_as(
    tx: &mut Tx,
    id: i64,
    owner: i64,
    rel: &RelPath,
    stat: DiskStat,
    etag: Etag,
    md5: Option<[u8; 16]>,
) -> Result<FileRow> {
    rel.check_length().map_err(|source| too_long(rel, source))?;
    let size = to_db_size(stat.size);
    // Below a folder that S3 spelled otherwise, the new entry is spelled that way too.
    let s3_path = match (rel.parent(), rel.file_name()) {
        (Some(parent), Some(name)) if !parent.is_root() => {
            let parent_spelling: Option<Option<Text>> =
                sqlx::query_scalar("SELECT s3_path FROM files WHERE owner_id = ? AND rel_path = ?")
                    .bind(owner)
                    .bind(parent.as_str())
                    .fetch_optional(&mut **tx)
                    .await?;
            parent_spelling
                .flatten()
                .map(|parent| format!("{}/{name}", &*parent))
        }
        _ => None,
    };
    let etag = match (stat.is_dir, etag) {
        (true, _) => dir_etag(),
        (false, Etag::Written) => written_file_etag(id, stat.mtime_ns, stat.size),
        (false, Etag::Derived) => derived_file_etag(id, stat.mtime_ns, stat.size),
    };
    sqlx::query(
        "INSERT INTO files (id, owner_id, rel_path, is_dir, etag, mtime_ns, size, s3_path, md5) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(owner)
    .bind(rel.as_str())
    .bind(stat.is_dir)
    .bind(&etag)
    .bind(stat.mtime_ns)
    .bind(size)
    .bind(s3_path.as_deref())
    .bind(md5.as_ref().map(<[u8; 16]>::as_slice))
    .execute(&mut **tx)
    .await?;
    Ok(FileRow {
        id,
        rel_path: rel.clone(),
        is_dir: stat.is_dir,
        etag,
        mtime_ns: stat.mtime_ns,
        size: stat.size,
        favorite: false,
        creation_time: 0,
        s3_path,
        md5,
    })
}

fn too_long(rel: &RelPath, source: PathError) -> Error {
    Error::InvalidPath {
        path: rel.to_string(),
        source,
    }
}

/// Refuses a move of `from` to `to` that would give a row at or below `to` a path longer than
/// [`MAX_PATH_BYTES`]. Checked before anything changes, so that every backend refuses the same
/// moves.
async fn check_moved_length(tx: &mut Tx, owner: i64, from: &RelPath, to: &RelPath) -> Result<()> {
    to.check_length().map_err(|source| too_long(to, source))?;
    let Some((lower, upper)) = descendant_bounds(from.as_str()) else {
        return Ok(());
    };
    // The longest path below `from`, in bytes.
    let longest: i64 = sqlx::query_scalar(tx.backend().pick(
        "SELECT COALESCE(MAX(length(CAST(rel_path AS BLOB))), 0) FROM files \
         WHERE owner_id = ? AND rel_path >= ? AND rel_path < ?",
        "SELECT COALESCE(MAX(LENGTH(rel_path)), 0) FROM files \
         WHERE owner_id = ? AND rel_path >= ? AND rel_path < ?",
    ))
    .bind(owner)
    .bind(lower)
    .bind(upper)
    .fetch_one(&mut **tx)
    .await?;
    let longest = usize::try_from(longest).unwrap_or(usize::MAX);
    if longest.saturating_sub(from.as_str().len()) + to.as_str().len() > MAX_PATH_BYTES {
        return Err(too_long(to, PathError::PathTooLong));
    }
    Ok(())
}

/// Sets how S3 spells the row `id` at `rel`: `spelled`, or no spelling of its own if that is
/// `rel` itself. Returns the stored value.
async fn set_spelling(
    tx: &mut Tx,
    id: i64,
    rel: &RelPath,
    spelled: &str,
) -> Result<Option<String>> {
    let s3_path = (spelled != rel.as_str()).then(|| spelled.to_owned());
    sqlx::query("UPDATE files SET s3_path = ? WHERE id = ?")
        .bind(s3_path.as_deref())
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(s3_path)
}

/// Deletes the rows at and below `rel` (dead properties follow through `ON DELETE CASCADE`).
/// Returns the total size of the deleted file rows.
async fn delete_subtree(tx: &mut Tx, owner: i64, rel: &RelPath) -> Result<i64> {
    let (lower, upper) = descendant_bounds(rel.as_str()).expect("never the root");
    // Summed, then deleted: the write transaction keeps the two in step.
    let removed: i64 = sqlx::query_scalar(
        "SELECT CAST(COALESCE(SUM(size), 0) AS SIGNED) FROM files WHERE owner_id = ? \
         AND is_dir = 0 AND (rel_path = ? OR (rel_path >= ? AND rel_path < ?))",
    )
    .bind(owner)
    .bind(rel.as_str())
    .bind(&lower)
    .bind(&upper)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM files WHERE owner_id = ? \
         AND (rel_path = ? OR (rel_path >= ? AND rel_path < ?))",
    )
    .bind(owner)
    .bind(rel.as_str())
    .bind(lower)
    .bind(upper)
    .execute(&mut **tx)
    .await?;
    Ok(removed)
}

/// Gives every ancestor of `rel` a new ETag and adds `delta` to its recursive size, and to the
/// bytes of the owner's files (`storage_usage`, [`crate::quota`]).
///
/// Sizes are clamped at zero: they can only drift (after changes behind the server's back)
/// until the next `rescan`, and a drifted size must never make a write fail.
async fn propagate(tx: &mut Tx, owner: i64, rel: &RelPath, delta: i64) -> Result<()> {
    crate::quota::add_file_bytes(tx, owner, delta).await?;
    for ancestor in rel.ancestors() {
        sqlx::query(tx.backend().pick(
            "UPDATE files SET etag = ?, size = max(size + ?, 0) WHERE owner_id = ? AND rel_path = ?",
            "UPDATE files SET etag = ?, size = GREATEST(size + ?, 0) \
             WHERE owner_id = ? AND rel_path = ?",
        ))
        .bind(dir_etag())
        .bind(delta)
        .bind(owner)
        .bind(ancestor.as_str())
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Appends a `change_log` row and returns the event to publish once the transaction commits.
async fn log_change(
    tx: &mut Tx,
    owner: i64,
    file_id: i64,
    rel: &RelPath,
    old: Option<&RelPath>,
    operation: ChangeOperation,
) -> Result<ChangeEvent> {
    let id = db::next_id(tx, "change_log").await?;
    sqlx::query(
        "INSERT INTO change_log (id, owner_id, file_id, rel_path, old_rel_path, operation, \
         changed_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(owner)
    .bind(file_id)
    .bind(rel.as_str())
    .bind(old.map(RelPath::as_str))
    .bind(operation.as_str())
    .bind(db::unix_now())
    .execute(&mut **tx)
    .await?;
    Ok(ChangeEvent {
        id,
        owner_id: owner,
        file_id,
        rel_path: rel.clone(),
        old_rel_path: old.cloned(),
        operation,
    })
}
