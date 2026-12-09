//! The key-value store of plugins (`plugin_store` table): the `store` import of the WIT package
//! `gono:commerce` (`wit/imports.wit`), which the plugin host (`gono-server-plugins`) serves.
//!
//! - **Owners.** Each plugin has keys of its own, under its [owner](owner): `payment:<channel>`
//!   or `product:<slug>`. The host names the owner; a plugin cannot reach another's keys.
//! - **Limits** ([`MAX_KEY_BYTES`], [`MAX_VALUE_BYTES`], [`MAX_KEYS`]): checked here, so that
//!   every caller keeps them. Only keys that have not expired count.
//! - **Expiry.** A key with an expiry reads as missing from that time on; [`purge_expired`],
//!   which the janitor runs, deletes such rows.
//!
//! Writes that depend on what is stored ([`put`] counts the keys, [`add`] looks for the key)
//! run in one write transaction, so the limits hold under concurrent calls.

use crate::{
    db::{self, Pool, Text},
    error::Result,
};

/// The longest key, in bytes of UTF-8.
pub const MAX_KEY_BYTES: usize = 255;

/// The largest value, in bytes.
pub const MAX_VALUE_BYTES: usize = 64 * 1024;

/// The most keys (that have not expired) a plugin holds: room for a mark of every event a busy
/// product hears within the weeks such marks live, besides the plugin's own data. Each new key
/// counts the owner's keys in its write transaction, which keeps this bounded.
pub const MAX_KEYS: i64 = 100_000;

/// The most keys [`list_keys`] returns at once.
pub const MAX_LIST: u32 = 1000;

/// Why a write was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The key is empty or longer than [`MAX_KEY_BYTES`].
    InvalidKey,
    /// The value is longer than [`MAX_VALUE_BYTES`].
    TooLarge,
    /// The owner holds [`MAX_KEYS`] keys already.
    Full,
}

/// The owner of a plugin's keys: `<world>:<id>`, as `payment:wechat-pay`.
pub fn owner(world: &str, id: &str) -> String {
    format!("{world}:{id}")
}

/// Whether `key` may be stored.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_BYTES
}

/// The value of `key`, unless it is missing or expired at `now`.
pub async fn get(pool: &Pool, owner: &str, key: &str, now: i64) -> Result<Option<Vec<u8>>> {
    Ok(sqlx::query_scalar(
        "SELECT value FROM plugin_store WHERE owner = ? AND name = ? \
         AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(owner)
    .bind(key)
    .bind(now)
    .fetch_optional(pool)
    .await?)
}

/// Sets `key` to `value`, to expire at `expires` (UNIX seconds) if given.
pub async fn put(
    pool: &Pool,
    owner: &str,
    key: &str,
    value: &[u8],
    expires: Option<i64>,
    now: i64,
) -> Result<std::result::Result<(), Refused>> {
    if let Err(refused) = check(key, value) {
        return Ok(Err(refused));
    }
    let mut tx = db::begin_immediate(pool).await?;
    if !exists(&mut tx, owner, key, now).await? && count(&mut tx, owner, now).await? >= MAX_KEYS {
        tx.rollback().await?;
        return Ok(Err(Refused::Full));
    }
    write(&mut tx, owner, key, value, expires, now).await?;
    tx.commit().await?;
    Ok(Ok(()))
}

/// Sets `key` to `value` only if it is missing or expired at `now`: `false` if it was there.
pub async fn add(
    pool: &Pool,
    owner: &str,
    key: &str,
    value: &[u8],
    expires: Option<i64>,
    now: i64,
) -> Result<std::result::Result<bool, Refused>> {
    if let Err(refused) = check(key, value) {
        return Ok(Err(refused));
    }
    let mut tx = db::begin_immediate(pool).await?;
    if exists(&mut tx, owner, key, now).await? {
        tx.rollback().await?;
        return Ok(Ok(false));
    }
    if count(&mut tx, owner, now).await? >= MAX_KEYS {
        tx.rollback().await?;
        return Ok(Err(Refused::Full));
    }
    write(&mut tx, owner, key, value, expires, now).await?;
    tx.commit().await?;
    Ok(Ok(true))
}

/// Removes `key`: `false` if it was missing or expired at `now`.
pub async fn delete(pool: &Pool, owner: &str, key: &str, now: i64) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let existed = exists(&mut tx, owner, key, now).await?;
    sqlx::query("DELETE FROM plugin_store WHERE owner = ? AND name = ?")
        .bind(owner)
        .bind(key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(existed)
}

/// The keys of `owner` that start with `prefix` and have not expired at `now`, in byte order,
/// after `after` if given, at most `limit` (and at most [`MAX_LIST`]).
pub async fn list_keys(
    pool: &Pool,
    owner: &str,
    prefix: &str,
    after: Option<&str>,
    limit: u32,
    now: i64,
) -> Result<Vec<String>> {
    let limit = i64::from(limit.min(MAX_LIST));
    if limit == 0 {
        return Ok(Vec::new());
    }
    // Keys compare byte for byte (`COLLATE BINARY`, `VARBINARY`), so the keys that start with
    // `prefix` are those from `prefix` on, below the first string that does not start with it.
    // The range is checked again in Rust: there is no upper bound for a prefix of only U+10FFFF.
    let lower = match after {
        Some(after) if after > prefix => after,
        _ => prefix,
    };
    let rows: Vec<Text> = sqlx::query_scalar(
        "SELECT name FROM plugin_store WHERE owner = ? AND name >= ? AND name <> ? \
         AND (expires_at IS NULL OR expires_at > ?) ORDER BY name LIMIT ?",
    )
    .bind(owner)
    .bind(lower)
    .bind(after.unwrap_or(""))
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(String::from)
        .take_while(|key| key.starts_with(prefix))
        .collect())
}

/// Deletes the rows that expired by `now`; the number deleted.
pub async fn purge_expired(pool: &Pool, now: i64) -> Result<u64> {
    let mut tx = db::begin_immediate(pool).await?;
    let removed =
        sqlx::query("DELETE FROM plugin_store WHERE expires_at IS NOT NULL AND expires_at <= ?")
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    tx.commit().await?;
    Ok(removed)
}

/// The setting (`settings` table) that `gono-cloud plugin reload` changes to ask running
/// servers to reload their plugins; `serve` polls it.
const RELOAD_SETTING: &str = "plugins_reload";

/// Asks running servers to reload their plugins: counts the setting they poll up. The new
/// count.
pub async fn request_reload(pool: &Pool) -> Result<u64> {
    let mut tx = db::begin_immediate(pool).await?;
    let current: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE name = ?")
        .bind(RELOAD_SETTING)
        .fetch_optional(&mut *tx)
        .await?;
    let next = current
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
        + 1;
    sqlx::query("DELETE FROM settings WHERE name = ?")
        .bind(RELOAD_SETTING)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO settings (name, value) VALUES (?, ?)")
        .bind(RELOAD_SETTING)
        .bind(next.to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(next)
}

/// How often reloads were asked for: what `serve` compares.
pub async fn reload_requests(pool: &Pool) -> Result<u64> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE name = ?")
        .bind(RELOAD_SETTING)
        .fetch_optional(pool)
        .await?;
    Ok(value.and_then(|value| value.parse().ok()).unwrap_or(0))
}

fn check(key: &str, value: &[u8]) -> std::result::Result<(), Refused> {
    if !valid_key(key) {
        return Err(Refused::InvalidKey);
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err(Refused::TooLarge);
    }
    Ok(())
}

/// Whether `key` is stored and has not expired at `now`.
async fn exists(tx: &mut db::Tx, owner: &str, key: &str, now: i64) -> Result<bool> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM plugin_store WHERE owner = ? AND name = ? \
         AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(owner)
    .bind(key)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(found.is_some())
}

/// The keys of `owner` that have not expired at `now`.
async fn count(tx: &mut db::Tx, owner: &str, now: i64) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM plugin_store WHERE owner = ? \
         AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(owner)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?)
}

/// Replaces the row of `key`, expired or not. Delete and insert, which both backends spell
/// alike.
async fn write(
    tx: &mut db::Tx,
    owner: &str,
    key: &str,
    value: &[u8],
    expires: Option<i64>,
    now: i64,
) -> Result<()> {
    sqlx::query("DELETE FROM plugin_store WHERE owner = ? AND name = ?")
        .bind(owner)
        .bind(key)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT INTO plugin_store (owner, name, value, expires_at, updated_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(owner)
    .bind(key)
    .bind(value)
    .bind(expires)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
