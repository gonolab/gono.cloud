//! Storage quotas (design D14 and D18, section 6.1).
//!
//! - **One quota per account** over everything it stores: the files of its tree (written by the
//!   file UI, WebDAV, Nextcloud clients and S3) and its unfinished uploads (the chunks of
//!   Nextcloud upload sessions and the parts of S3 multipart uploads in progress).
//! - **The quota** ([`Limit`]) is the account's own, when an admin set one ([`set_own`]): it
//!   wins over every other. Otherwise it is the largest of the quotas of the tiers that run
//!   now for the account (`quota = "200 GB"` on `[products.<slug>.tiers.<id>]`, through the
//!   time line `entitlement_periods`) and `[quota] default`. Without any of them the account is
//!   unlimited.
//! - **Usage** ([`Usage`]): the bytes of its files are kept in `storage_usage.file_bytes`,
//!   changed by the MetaStore in the same transaction as the files' rows and rebuilt by
//!   [`recount`] (`gono-cloud quota recount`); unfinished uploads are summed from their own
//!   tables (`upload_sessions.bytes`, `s3_upload_parts`), which change with them.
//! - **Writes** ask for [`Room`] before they accept data. An account **over** its quota is
//!   read-only: nothing new is stored, not even an empty folder; deletes and moves always
//!   work, and so does finishing an upload whose bytes were counted already (assembling chunks,
//!   completing a multipart upload). Below its quota, a write may not take the account over it.
//!   Concurrent uploads may overshoot a little: each is checked against what was stored when
//!   it started.
//! - **Grace** ([`review`], the janitor's job `quota`): an account found over its quota (after
//!   a lapse or a downgrade: its own writes cannot take it there) gets a grace period of
//!   `[quota] grace_days` from then, with notices when it starts, after 30 and 90 days, then
//!   monthly, and 30, 7 and 1 days before it ends ([`notice_days`]). So does an account that
//!   stores files while the file services a tier gave it lapsed (D18; `over_reason` =
//!   `service`), its own tier's or an organization's through a seat (D41: the seat was taken
//!   back, it left, the organization's entitlement ended or it was dissolved; renewing,
//!   upgrading or a seat given again ends it), or those metered usage gave it (its credits ran out, its cap is reached or a
//!   bill is overdue; `unfunded`, [`crate::credits`]): its whole store is then over. Getting
//!   back under the quota (renewing, upgrading, deleting files) ends the grace period.
//! - **Cleanup** ([`plan_cleanup`]): after the grace period, `gono-cloud quota cleanup` lists
//!   and, when told to, deletes unfinished uploads and then the least recently modified files
//!   until the account fits. It reviews the account again first ([`review_account`]) and
//!   once more before it deletes. Nothing else ever deletes users' files for their quota: not
//!   the janitor, not the web.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use sqlx::FromRow;

use crate::{
    audit::{self, Actor},
    config::QuotaConfig,
    db::{self, Pool, Text, Tx},
    error::Result,
    path::RelPath,
    products::Products,
    services::Service,
};

/// Seconds of a day.
pub const DAY_SECS: i64 = 24 * 60 * 60;

/// The most accounts [`review`] looks at in one query.
const PAGE: usize = db::MAX_LIST;

/// Where an account's quota comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// An admin set it for the account.
    Own,
    /// A tier that runs now for the account.
    Tier {
        /// The product.
        product: String,
        /// The tier.
        tier: String,
    },
    /// `[quota] default`.
    Default,
    /// Nothing limits the account.
    Unlimited,
}

/// An account's quota.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limit {
    /// The quota in bytes; `None`: unlimited.
    pub bytes: Option<u64>,
    /// Where it comes from.
    pub source: Source,
}

impl Limit {
    /// No quota.
    pub const UNLIMITED: Self = Self {
        bytes: None,
        source: Source::Unlimited,
    };
}

/// What an account stores.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// The bytes of its files.
    pub files: u64,
    /// The bytes of its unfinished uploads.
    pub uploads: u64,
}

impl Usage {
    /// Everything it stores.
    pub fn total(&self) -> u64 {
        self.files.saturating_add(self.uploads)
    }
}

/// What an account may still store: what it uses and its quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// Bytes stored.
    pub used: u64,
    /// The quota; `None`: unlimited.
    pub limit: Option<u64>,
}

impl Room {
    /// Room without a quota.
    pub const fn unlimited(used: u64) -> Self {
        Self { used, limit: None }
    }

    /// Whether the account stores more than its quota: it is read-only then.
    pub fn over(&self) -> bool {
        self.limit.is_some_and(|limit| self.used > limit)
    }

    /// Whether a write that stores `adding` bytes and frees `freeing` (the file it replaces)
    /// may go ahead: never while the account is over its quota, and only if it does not take
    /// the account over it.
    pub fn admits(&self, adding: u64, freeing: u64) -> bool {
        match self.limit {
            None => true,
            Some(limit) => {
                self.used <= limit
                    && self.used.saturating_add(adding).saturating_sub(freeing) <= limit
            }
        }
    }

    /// The largest content a write that frees `freeing` bytes may store: `None` for no limit.
    /// Ask [`Room::admits`] first: an account over its quota may store nothing.
    pub fn allowance(&self, freeing: u64) -> Option<u64> {
        self.limit
            .map(|limit| limit.saturating_add(freeing).saturating_sub(self.used))
    }

    /// The bytes left below the quota; `None` for no limit.
    pub fn available(&self) -> Option<u64> {
        self.limit.map(|limit| limit.saturating_sub(self.used))
    }
}

/// Why an account is in its grace period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// It stores more than its quota.
    Quota,
    /// It stores files while the file services a tier gave it lapsed (D18).
    Service,
    /// It stores files while the file services metered usage gave it lapsed: its credits ran
    /// out, its cap is reached or a bill is overdue ([`crate::credits`]).
    Unfunded,
}

impl Reason {
    /// The stored form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quota => "quota",
            Self::Service => "service",
            Self::Unfunded => "unfunded",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "quota" => Some(Self::Quota),
            "service" => Some(Self::Service),
            "unfunded" => Some(Self::Unfunded),
            _ => None,
        }
    }
}

/// The grace period of an account over its quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grace {
    /// Since when, UNIX seconds.
    pub since: i64,
    /// Why.
    pub reason: Reason,
    /// When it ends, UNIX seconds: `gono-cloud quota cleanup` may delete files from then on.
    pub ends_at: i64,
}

impl Grace {
    fn new(since: i64, reason: Reason, grace_days: u32) -> Self {
        Self {
            since,
            reason,
            ends_at: since.saturating_add(i64::from(grace_days) * DAY_SECS),
        }
    }

    /// Whether it ended at `now`.
    pub fn ended(&self, now: i64) -> bool {
        now >= self.ends_at
    }
}

/// An account's storage as its pages show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// What it stores.
    pub usage: Usage,
    /// Its quota.
    pub limit: Limit,
    /// The quota an admin set for it, if any (then also `limit`).
    pub own: Option<u64>,
    /// Its grace period, while it is over its quota or its file services lapsed.
    pub grace: Option<Grace>,
}

impl Status {
    /// Its [`Room`].
    pub fn room(&self) -> Room {
        Room {
            used: self.usage.total(),
            limit: self.limit.bytes,
        }
    }

    /// Whether it is read-only: over its quota.
    pub fn read_only(&self) -> bool {
        self.room().over()
    }
}

/// The quotas of a server: its configuration, its products and the database. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Quotas {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    pool: Pool,
    products: Arc<Products>,
    config: QuotaConfig,
    /// Whether a tier has a quota: if none has, the time line is never asked.
    tier_quotas: bool,
    /// The products whose own or tiers' services include a file service (D18).
    storage_products: HashSet<String>,
}

/// Whether `services` names a file service: the web files, WebDAV or S3.
fn has_storage_service(services: &[String]) -> bool {
    services.iter().any(|service| {
        [Service::Files, Service::Webdav, Service::S3]
            .iter()
            .any(|storage| storage.as_str() == service)
    })
}

impl Quotas {
    /// The quotas of `products` with `[quota]` `config`.
    pub fn new(pool: Pool, products: Arc<Products>, config: QuotaConfig) -> Self {
        let tier_quotas = products
            .iter()
            .any(|product| product.tiers.iter().any(|tier| tier.quota.is_some()));
        let storage_products = products
            .iter()
            .filter(|product| {
                has_storage_service(&product.services)
                    || product
                        .tiers
                        .iter()
                        .any(|tier| has_storage_service(&tier.services))
            })
            .map(|product| product.slug.clone())
            .collect();
        Self {
            inner: Arc::new(Inner {
                pool,
                products,
                config,
                tier_quotas,
                storage_products,
            }),
        }
    }

    /// The database.
    pub fn pool(&self) -> &Pool {
        &self.inner.pool
    }

    /// `[quota]`.
    pub fn config(&self) -> &QuotaConfig {
        &self.inner.config
    }

    /// The products.
    pub fn products(&self) -> &Products {
        &self.inner.products
    }

    /// What account `user` may still store at `now`: the check of every write. Unfinished
    /// uploads are counted only when the account has a quota.
    pub async fn room(&self, user: i64, now: i64) -> Result<Room> {
        let row = usage_row(self.pool(), user).await?;
        let limit = self.limit_of(user, row.own_quota(), now).await?;
        let Some(bytes) = limit.bytes else {
            return Ok(Room::unlimited(row.files()));
        };
        let uploads = upload_bytes(self.pool(), user).await?;
        Ok(Room {
            used: row.files().saturating_add(uploads),
            limit: Some(bytes),
        })
    }

    /// Account `user`'s quota at `now`.
    pub async fn limit(&self, user: i64, now: i64) -> Result<Limit> {
        let row = usage_row(self.pool(), user).await?;
        self.limit_of(user, row.own_quota(), now).await
    }

    async fn limit_of(&self, user: i64, own: Option<u64>, now: i64) -> Result<Limit> {
        if let Some(own) = own {
            return Ok(Limit {
                bytes: Some(own),
                source: Source::Own,
            });
        }
        let tiers = if self.inner.tier_quotas {
            running_tiers(self.pool(), &[user], now)
                .await?
                .remove(&user)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(self.combine(None, &tiers))
    }

    /// The quota of an account with its own quota `own` and the tiers `tiers` running.
    fn combine(&self, own: Option<u64>, tiers: &[(String, String)]) -> Limit {
        if let Some(own) = own {
            return Limit {
                bytes: Some(own),
                source: Source::Own,
            };
        }
        let mut best = match self.inner.config.default {
            Some(bytes) => Limit {
                bytes: Some(bytes),
                source: Source::Default,
            },
            None => Limit::UNLIMITED,
        };
        for (product, tier) in tiers {
            let quota = self
                .products()
                .find(product)
                .and_then(|found| found.tier(tier))
                .and_then(|found| found.quota);
            if let Some(quota) = quota
                && best.bytes.is_none_or(|bytes| quota > bytes)
            {
                best = Limit {
                    bytes: Some(quota),
                    source: Source::Tier {
                        product: product.clone(),
                        tier: tier.clone(),
                    },
                };
            }
        }
        best
    }

    /// Account `user`'s storage at `now`, with its grace period as the janitor last found it.
    pub async fn status(&self, user: i64, now: i64) -> Result<Status> {
        let row = usage_row(self.pool(), user).await?;
        let limit = self.limit_of(user, row.own_quota(), now).await?;
        let usage = Usage {
            files: row.files(),
            uploads: upload_bytes(self.pool(), user).await?,
        };
        Ok(Status {
            usage,
            limit,
            own: row.own_quota(),
            grace: row.grace(self.config().grace_days),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Usage
// ---------------------------------------------------------------------------------------------

/// A `storage_usage` row.
#[derive(Debug, Default, FromRow)]
struct UsageRow {
    user_id: i64,
    file_bytes: i64,
    own_quota: Option<i64>,
    over_since: Option<i64>,
    over_reason: Option<Text>,
    noticed_day: Option<i64>,
}

impl UsageRow {
    fn files(&self) -> u64 {
        u64::try_from(self.file_bytes).unwrap_or(0)
    }

    fn own_quota(&self) -> Option<u64> {
        self.own_quota.and_then(|bytes| u64::try_from(bytes).ok())
    }

    fn reason(&self) -> Option<Reason> {
        self.over_reason
            .as_ref()
            .and_then(|reason| Reason::parse(&reason.0))
    }

    fn grace(&self, grace_days: u32) -> Option<Grace> {
        Some(Grace::new(self.over_since?, self.reason()?, grace_days))
    }
}

const USAGE_COLUMNS: &str = "user_id, file_bytes, own_quota, over_since, over_reason, noticed_day";

/// Account `user`'s row, or an empty one.
async fn usage_row(pool: &Pool, user: i64) -> Result<UsageRow> {
    let sql = format!("SELECT {USAGE_COLUMNS} FROM storage_usage WHERE user_id = ?");
    let row: Option<UsageRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user)
        .fetch_optional(pool)
        .await?;
    Ok(row.unwrap_or(UsageRow {
        user_id: user,
        ..UsageRow::default()
    }))
}

/// What account `user` stores.
pub async fn usage(pool: &Pool, user: i64) -> Result<Usage> {
    Ok(Usage {
        files: usage_row(pool, user).await?.files(),
        uploads: upload_bytes(pool, user).await?,
    })
}

/// The bytes of account `user`'s unfinished uploads: the chunks of its Nextcloud upload
/// sessions (expired ones too, until they are removed) and the parts of its S3 multipart
/// uploads in progress.
pub async fn upload_bytes(pool: &Pool, user: i64) -> Result<u64> {
    Ok(upload_bytes_of(pool, &[user])
        .await?
        .remove(&user)
        .unwrap_or(0))
}

/// [`upload_bytes`] of several accounts; accounts without uploads are absent.
async fn upload_bytes_of(pool: &Pool, users: &[i64]) -> Result<HashMap<i64, u64>> {
    let mut bytes: HashMap<i64, u64> = HashMap::new();
    for chunk in users.chunks(PAGE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        for sql in [
            format!(
                "SELECT owner_id, CAST(COALESCE(SUM(bytes), 0) AS SIGNED) FROM upload_sessions \
                 WHERE owner_id IN ({placeholders}) GROUP BY owner_id"
            ),
            format!(
                "SELECT b.owner_id, CAST(COALESCE(SUM(p.size), 0) AS SIGNED) \
                 FROM s3_upload_parts p JOIN s3_uploads u ON u.upload_id = p.upload_id \
                 JOIN s3_buckets b ON b.id = u.bucket_id \
                 WHERE b.owner_id IN ({placeholders}) GROUP BY b.owner_id"
            ),
        ] {
            let mut query = sqlx::query_as::<_, (i64, i64)>(sqlx::AssertSqlSafe(sql));
            for user in chunk {
                query = query.bind(user);
            }
            for (user, sum) in query.fetch_all(pool).await? {
                let entry = bytes.entry(user).or_default();
                *entry = entry.saturating_add(u64::try_from(sum).unwrap_or(0));
            }
        }
    }
    Ok(bytes)
}

/// The tiers that run at `now` for each of `users`, as (product, tier).
async fn running_tiers(
    pool: &Pool,
    users: &[i64],
    now: i64,
) -> Result<HashMap<i64, Vec<(String, String)>>> {
    let mut tiers: HashMap<i64, Vec<(String, String)>> = HashMap::new();
    for chunk in users.chunks(PAGE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        // Its own time lines, and those of the organizations whose seats it holds
        // (`crate::organizations`).
        let sql = format!(
            "SELECT user_id, product, tier FROM entitlement_periods \
             WHERE user_id IN ({placeholders}) AND starts_at <= ? AND ends_at > ? \
             UNION ALL SELECT s.user_id, p.product, p.tier FROM organization_seats s \
             JOIN organizations o ON o.id = s.org_id \
             JOIN entitlement_periods p ON p.user_id = o.holder_id AND p.product = s.product \
             WHERE s.user_id IN ({placeholders}) AND p.starts_at <= ? AND p.ends_at > ?"
        );
        let mut query = sqlx::query_as::<_, (i64, Text, Text)>(sqlx::AssertSqlSafe(sql));
        for user in chunk {
            query = query.bind(user);
        }
        query = query.bind(now).bind(now);
        for user in chunk {
            query = query.bind(user);
        }
        for (user, product, tier) in query.bind(now).bind(now).fetch_all(pool).await? {
            tiers.entry(user).or_default().push((product.0, tier.0));
        }
    }
    Ok(tiers)
}

/// Adds `delta` to the bytes of account `owner`'s files, inside the write transaction that
/// changes them (the MetaStore). Never below zero: usage can only drift (after changes behind
/// the server's back) until the next recount, and a drifted usage must not fail a write.
pub(crate) async fn add_file_bytes(tx: &mut Tx, owner: i64, delta: i64) -> Result<()> {
    if delta == 0 {
        return Ok(());
    }
    sqlx::query(tx.backend().pick(
        "INSERT INTO storage_usage (user_id, file_bytes) VALUES (?, max(?, 0)) \
         ON CONFLICT (user_id) DO UPDATE SET file_bytes = max(file_bytes + ?, 0)",
        "INSERT INTO storage_usage (user_id, file_bytes) VALUES (?, GREATEST(?, 0)) \
         ON DUPLICATE KEY UPDATE file_bytes = GREATEST(file_bytes + ?, 0)",
    ))
    .bind(owner)
    .bind(delta)
    .bind(delta)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Sets the bytes of account `owner`'s files to the sum of its file rows, inside a write
/// transaction (a rescan's, or a recount's). Returns the bytes before and after.
pub(crate) async fn count_file_bytes(tx: &mut Tx, owner: i64) -> Result<(u64, u64)> {
    let before: Option<i64> =
        sqlx::query_scalar("SELECT file_bytes FROM storage_usage WHERE user_id = ?")
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await?;
    let after: i64 = sqlx::query_scalar(
        "SELECT CAST(COALESCE(SUM(size), 0) AS SIGNED) FROM files \
         WHERE owner_id = ? AND is_dir = 0",
    )
    .bind(owner)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query(tx.backend().pick(
        "INSERT INTO storage_usage (user_id, file_bytes) VALUES (?, ?) \
         ON CONFLICT (user_id) DO UPDATE SET file_bytes = excluded.file_bytes",
        "INSERT INTO storage_usage (user_id, file_bytes) VALUES (?, ?) \
         ON DUPLICATE KEY UPDATE file_bytes = VALUES(file_bytes)",
    ))
    .bind(owner)
    .bind(after)
    .execute(&mut **tx)
    .await?;
    let bytes = |value: i64| u64::try_from(value).unwrap_or(0);
    Ok((before.map_or(0, bytes), bytes(after)))
}

/// What [`recount`] found for one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recounted {
    /// The account.
    pub user_id: i64,
    /// The bytes of its files that were recorded.
    pub before: u64,
    /// The bytes of its files now: the sum of its file rows.
    pub after: u64,
}

/// Rebuilds the bytes of the files of account `user`, or of every account (`gono-cloud quota
/// recount`), from the file rows. Files changed behind the server's back are counted as the
/// rows describe them: run `gono-cloud rescan` first for those. Returns every account whose
/// usage changed.
pub async fn recount(pool: &Pool, user: Option<i64>) -> Result<Vec<Recounted>> {
    let users: Vec<i64> = match user {
        Some(user) => vec![user],
        None => {
            sqlx::query_scalar(
                "SELECT id FROM users UNION SELECT user_id FROM storage_usage ORDER BY 1",
            )
            .fetch_all(pool)
            .await?
        }
    };
    let mut changed = Vec::new();
    for user in users {
        let mut tx = db::begin_immediate(pool).await?;
        let (before, after) = count_file_bytes(&mut tx, user).await?;
        tx.commit().await?;
        if before != after {
            changed.push(Recounted {
                user_id: user,
                before,
                after,
            });
        }
    }
    Ok(changed)
}

/// Sets (or with `None` removes) the quota an admin gives account `user`, which wins over
/// every other, and audits it as `quota.set`, with the name of the `admin` of the web UI.
pub async fn set_own(
    pool: &Pool,
    user: i64,
    bytes: Option<u64>,
    actor: Actor,
    client_ip: Option<std::net::IpAddr>,
    admin: Option<&str>,
    now: i64,
) -> Result<()> {
    let value = bytes.map(|bytes| i64::try_from(bytes).unwrap_or(i64::MAX));
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query(tx.backend().pick(
        "INSERT INTO storage_usage (user_id, own_quota) VALUES (?, ?) \
         ON CONFLICT (user_id) DO UPDATE SET own_quota = excluded.own_quota",
        "INSERT INTO storage_usage (user_id, own_quota) VALUES (?, ?) \
         ON DUPLICATE KEY UPDATE own_quota = VALUES(own_quota)",
    ))
    .bind(user)
    .bind(value)
    .execute(&mut *tx)
    .await?;
    audit::record_in(
        &mut tx,
        &audit::Record::new(user, "quota.set", actor)
            .client_ip(client_ip)
            .details(match admin {
                Some(admin) => serde_json::json!({ "bytes": bytes, "admin": admin }),
                None => serde_json::json!({ "bytes": bytes }),
            }),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Grace periods and notices
// ---------------------------------------------------------------------------------------------

/// The days of a grace period of `grace_days` on which the account is told: when it starts,
/// after 30 and 90 days, then every 30 days until a week before the countdown, and 30, 7 and 1
/// days before it ends. Days not before its end are left out.
pub fn notice_days(grace_days: u32) -> Vec<u32> {
    let countdown: Vec<u32> = [30, 7, 1]
        .iter()
        .filter_map(|before| grace_days.checked_sub(*before))
        .collect();
    let first_countdown = grace_days.saturating_sub(30);
    let mut days = vec![0, 30, 90];
    let mut day = 120;
    while day + 7 < first_countdown {
        days.push(day);
        day += 30;
    }
    days.extend(countdown);
    days.retain(|day| *day < grace_days);
    days.sort_unstable();
    days.dedup();
    days
}

/// A notice that [`review`] found due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// The account.
    pub user_id: i64,
    /// Its name.
    pub username: String,
    /// Its email address, if it has one.
    pub email: Option<String>,
    /// Its grace period.
    pub grace: Grace,
    /// The day of the grace period this notice is for ([`notice_days`]).
    pub day: u32,
    /// What it stores and its quota now.
    pub room: Room,
}

/// What [`review`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reviewed {
    /// Accounts whose grace period started.
    pub started: u32,
    /// Accounts whose grace period ended because they fit again.
    pub cleared: u32,
    /// The notices due, oldest grace periods first; [`noticed`] records one once it was sent.
    pub notices: Vec<Notice>,
}

/// What [`review`] knows of an account.
struct Facts {
    row: UsageRow,
    uploads: u64,
    tiers: Vec<(String, String)>,
}

/// Looks at every account that stores files or is in its grace period at `now`: starts the
/// grace period of those over their quota or with their file services lapsed, ends it for those
/// that fit again, and returns the notices due (at most `max`). Run by the janitor under the
/// lease `quota`.
pub async fn review(quotas: &Quotas, now: i64, max: usize) -> Result<Reviewed> {
    let pool = quotas.pool();
    let days = notice_days(quotas.config().grace_days);
    let mut reviewed = Reviewed::default();
    refresh_grants(quotas, now).await?;
    let mut after = 0_i64;
    loop {
        let sql = format!(
            "SELECT {USAGE_COLUMNS} FROM storage_usage WHERE user_id > ? \
             AND (file_bytes > 0 OR over_since IS NOT NULL) ORDER BY user_id LIMIT ?"
        );
        let rows: Vec<UsageRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(after)
            .bind(i64::try_from(PAGE).unwrap_or(i64::MAX))
            .fetch_all(pool)
            .await?;
        let Some(last) = rows.last() else {
            break;
        };
        after = last.user_id;
        let full = rows.len() == PAGE;
        review_rows(quotas, rows, now, &days, &mut reviewed).await?;
        if !full {
            break;
        }
    }
    reviewed.notices.sort_by_key(|notice| notice.grace.since);
    reviewed.notices.truncate(max);
    // Their names and addresses.
    for notice in &mut reviewed.notices {
        let found: Option<(Text, Option<Text>)> =
            sqlx::query_as("SELECT username, email FROM users WHERE id = ?")
                .bind(notice.user_id)
                .fetch_optional(pool)
                .await?;
        if let Some((username, email)) = found {
            notice.username = username.0;
            notice.email = email.map(|email| email.0);
        }
    }
    Ok(reviewed)
}

/// Brings what entitlements grant in step with `now`: the server's job does it every
/// `service_grants::JOB_SECS`, a review at another moment must not read stale grants.
async fn refresh_grants(quotas: &Quotas, now: i64) -> Result<()> {
    let page = i64::try_from(PAGE).unwrap_or(i64::MAX);
    while crate::service_grants::refresh_due(quotas.pool(), quotas.products(), now, page).await?
        >= PAGE
    {}
    Ok(())
}

/// Reviews the accounts of `rows` (at most [`PAGE`]) at `now` for [`review`].
async fn review_rows(
    quotas: &Quotas,
    rows: Vec<UsageRow>,
    now: i64,
    days: &[u32],
    reviewed: &mut Reviewed,
) -> Result<()> {
    let pool = quotas.pool();
    let ids: Vec<i64> = rows.iter().map(|row| row.user_id).collect();
    let mut uploads = upload_bytes_of(pool, &ids).await?;
    let mut tiers = running_tiers(pool, &ids, now).await?;
    let closed = closed_services(quotas, &ids, &tiers, now).await?;
    let unfunded: HashSet<i64> = crate::credits::unfunded_among(pool, &ids)
        .await?
        .into_iter()
        .collect();
    for row in rows {
        let facts = Facts {
            uploads: uploads.remove(&row.user_id).unwrap_or(0),
            tiers: tiers.remove(&row.user_id).unwrap_or_default(),
            row,
        };
        // Paying again opens the services again: that is the reason to tell first.
        let closed = if unfunded.contains(&facts.row.user_id) {
            Some(Reason::Unfunded)
        } else if closed.contains(&facts.row.user_id) {
            Some(Reason::Service)
        } else {
            None
        };
        review_one(quotas, &facts, closed, now, days, reviewed).await?;
    }
    Ok(())
}

/// Reviews account `user` alone at `now`, as [`review`] does: ends its grace period when it
/// fits again or its file services are open again (a renewal, a top-up, a paid bill), changes
/// its reason, or starts one. The notices are left to the janitor's next review. A cleanup runs
/// it before it plans and again before it deletes, so that it never works from a grace period
/// the janitor has not reviewed since the account renewed.
pub async fn review_account(quotas: &Quotas, user: i64, now: i64) -> Result<()> {
    refresh_grants(quotas, now).await?;
    let sql = format!("SELECT {USAGE_COLUMNS} FROM storage_usage WHERE user_id = ?");
    let row: Option<UsageRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user)
        .fetch_optional(quotas.pool())
        .await?;
    if let Some(row) = row {
        let days = notice_days(quotas.config().grace_days);
        review_rows(quotas, vec![row], now, &days, &mut Reviewed::default()).await?;
    }
    Ok(())
}

async fn review_one(
    quotas: &Quotas,
    facts: &Facts,
    closed: Option<Reason>,
    now: i64,
    days: &[u32],
    reviewed: &mut Reviewed,
) -> Result<()> {
    let pool = quotas.pool();
    let row = &facts.row;
    let limit = quotas.combine(row.own_quota(), &facts.tiers);
    let room = Room {
        used: row.files().saturating_add(facts.uploads),
        limit: limit.bytes,
    };
    let reason = if let Some(closed) = closed
        && room.used > 0
    {
        Some(closed)
    } else if room.over() {
        Some(Reason::Quota)
    } else {
        None
    };
    let stored = row.reason().zip(row.over_since);
    match (stored, reason) {
        (None, None) => Ok(()),
        (Some(_), None) => {
            sqlx::query(
                "UPDATE storage_usage SET over_since = NULL, over_reason = NULL, \
                 noticed_day = NULL WHERE user_id = ?",
            )
            .bind(row.user_id)
            .execute(pool)
            .await?;
            reviewed.cleared += 1;
            Ok(())
        }
        (None, Some(reason)) => {
            sqlx::query(
                "UPDATE storage_usage SET over_since = ?, over_reason = ?, noticed_day = NULL \
                 WHERE user_id = ? AND over_since IS NULL",
            )
            .bind(now)
            .bind(reason.as_str())
            .bind(row.user_id)
            .execute(pool)
            .await?;
            reviewed.started += 1;
            reviewed.notices.push(Notice {
                user_id: row.user_id,
                username: String::new(),
                email: None,
                grace: Grace::new(now, reason, quotas.config().grace_days),
                day: 0,
                room,
            });
            Ok(())
        }
        (Some((stored, since)), Some(reason)) => {
            if stored != reason {
                // The grace period goes on; it is only told for another reason now.
                sqlx::query("UPDATE storage_usage SET over_reason = ? WHERE user_id = ?")
                    .bind(reason.as_str())
                    .bind(row.user_id)
                    .execute(pool)
                    .await?;
            }
            let elapsed = u32::try_from(now.saturating_sub(since) / DAY_SECS).unwrap_or(u32::MAX);
            let due = days.iter().rev().find(|day| **day <= elapsed).copied();
            let noticed = row.noticed_day.and_then(|day| u32::try_from(day).ok());
            if let Some(due) = due
                && noticed.is_none_or(|noticed| due > noticed)
            {
                reviewed.notices.push(Notice {
                    user_id: row.user_id,
                    username: String::new(),
                    email: None,
                    grace: Grace::new(since, reason, quotas.config().grace_days),
                    day: due,
                    room,
                });
            }
            Ok(())
        }
    }
}

/// Of `users` (with the tiers `tiers` running at `now`), those whose file services a tier gave
/// lapsed (D18): a tier that gave a file service (the web files, WebDAV or S3, through its own
/// or its product's services) ran for the account before, its own or through an organization's
/// seat (D41: a seat it holds of an entitlement that ended, or one that ended, which the
/// history of seats keeps), none that runs now gives one, and no admin switched one on.
async fn closed_services(
    quotas: &Quotas,
    users: &[i64],
    tiers: &HashMap<i64, Vec<(String, String)>>,
    now: i64,
) -> Result<HashSet<i64>> {
    let mut closed = HashSet::new();
    if quotas.inner.storage_products.is_empty() {
        return Ok(closed);
    }
    let products = quotas.products();
    let gives_storage = |product: &str, tier: &str| {
        products.find(product).is_some_and(|found| {
            has_storage_service(&found.services)
                || found
                    .tier(tier)
                    .is_some_and(|tier| has_storage_service(&tier.services))
        })
    };
    let candidates: Vec<i64> = users
        .iter()
        .copied()
        .filter(|user| {
            !tiers.get(user).is_some_and(|running| {
                running
                    .iter()
                    .any(|(product, tier)| gives_storage(product, tier))
            })
        })
        .collect();
    for chunk in candidates.chunks(PAGE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        // No file service now, by the expression every check reads: neither a switch nor a
        // grant (`service_grants`, funded metered usage) opens one.
        // A tier of its own ran before; or one of an organization whose seat it holds; or a
        // seat it held ended (D41, the history of seats): taken back, it left, its
        // organization's entitlement ended or the organization was dissolved; or a postpaid
        // organization stopped paying its metered usage of a product (it left, the organization
        // was dissolved or is no longer postpaid), whose services are the product's own.
        let closed_now = format!(
            "NOT {} AND NOT {} AND NOT {}",
            crate::services::effective!("files"),
            crate::services::effective!("webdav"),
            crate::services::effective!("s3"),
        );
        let sql = format!(
            "SELECT DISTINCT p.user_id, p.product, p.tier FROM entitlement_periods p \
             JOIN users u ON u.id = p.user_id WHERE p.user_id IN ({placeholders}) \
             AND p.ends_at <= ? AND {closed_now} \
             UNION SELECT DISTINCT u.id, p.product, p.tier FROM organization_seats s \
             JOIN organizations o ON o.id = s.org_id \
             JOIN entitlement_periods p ON p.user_id = o.holder_id AND p.product = s.product \
             JOIN users u ON u.id = s.user_id WHERE s.user_id IN ({placeholders}) \
             AND p.ends_at <= ? AND {closed_now} \
             UNION SELECT DISTINCT h.user_id, h.product, h.tier \
             FROM organization_seat_history h JOIN users u ON u.id = h.user_id \
             WHERE h.user_id IN ({placeholders}) AND h.ended_at <= ? AND {closed_now} \
             UNION SELECT DISTINCT pe.user_id, pe.product, '' \
             FROM postpaid_membership_ends pe JOIN users u ON u.id = pe.user_id \
             WHERE pe.user_id IN ({placeholders}) AND pe.ended_at <= ? AND {closed_now}"
        );
        let mut query = sqlx::query_as::<_, (i64, Text, Text)>(sqlx::AssertSqlSafe(sql));
        for _ in 0..4 {
            for user in chunk {
                query = query.bind(user);
            }
            query = query.bind(now);
        }
        for (user, product, tier) in query.fetch_all(quotas.pool()).await? {
            if gives_storage(&product.0, &tier.0) {
                closed.insert(user);
            }
        }
    }
    Ok(closed)
}

/// Records that the notice of `day` of account `user`'s grace period that started at `since`
/// was sent (or that the account has no address to send it to).
pub async fn noticed(pool: &Pool, user: i64, since: i64, day: u32) -> Result<()> {
    sqlx::query(
        "UPDATE storage_usage SET noticed_day = ? WHERE user_id = ? AND over_since = ? \
         AND (noticed_day IS NULL OR noticed_day < ?)",
    )
    .bind(i64::from(day))
    .bind(user)
    .bind(since)
    .bind(i64::from(day))
    .execute(pool)
    .await?;
    Ok(())
}

/// An account in its grace period, as the admin UI lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Over {
    /// The account.
    pub user_id: i64,
    /// Its name.
    pub username: String,
    /// The bytes of its files.
    pub file_bytes: u64,
    /// Its grace period.
    pub grace: Grace,
}

/// The accounts in their grace period, those whose grace started first first: only those whose
/// grace period ended at `now` when `ended`.
pub async fn over(pool: &Pool, grace_days: u32, ended: bool, now: i64) -> Result<Vec<Over>> {
    let rows: Vec<(i64, Text, i64, i64, Text)> = sqlx::query_as(
        "SELECT s.user_id, u.username, s.file_bytes, s.over_since, s.over_reason \
         FROM storage_usage s JOIN users u ON u.id = s.user_id \
         WHERE s.over_since IS NOT NULL ORDER BY s.over_since, s.user_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(user_id, username, file_bytes, since, reason)| {
            let grace = Grace::new(since, Reason::parse(&reason.0)?, grace_days);
            (!ended || grace.ended(now)).then(|| Over {
                user_id,
                username: username.0,
                file_bytes: u64::try_from(file_bytes).unwrap_or(0),
                grace,
            })
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------------------------

/// An unfinished upload a cleanup removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upload {
    /// A Nextcloud chunked upload session.
    Session {
        /// Its id, chosen by the client.
        upload_id: String,
        /// The bytes of its chunks.
        bytes: u64,
    },
    /// An S3 multipart upload in progress.
    Multipart {
        /// Its id.
        upload_id: String,
        /// Its bucket's name.
        bucket: String,
        /// The key it uploads.
        key: String,
        /// The bytes of its parts.
        bytes: u64,
    },
}

impl Upload {
    /// Its bytes.
    pub fn bytes(&self) -> u64 {
        match self {
            Self::Session { bytes, .. } | Self::Multipart { bytes, .. } => *bytes,
        }
    }
}

/// A file a cleanup deletes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoomedFile {
    /// Its path in the account's tree.
    pub rel_path: RelPath,
    /// Its size.
    pub size: u64,
    /// Its modification time, UNIX nanoseconds.
    pub mtime_ns: i64,
    /// The ETag of the version that was planned: a write since keeps the file.
    pub etag: String,
}

/// What a cleanup of one account deletes, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The account.
    pub user_id: i64,
    /// Its name.
    pub username: String,
    /// Its grace period.
    pub grace: Grace,
    /// What it stores.
    pub used: u64,
    /// What it may store: its quota, or 0 when its file services lapsed.
    pub target: u64,
    /// Unfinished uploads, all of them.
    pub uploads: Vec<Upload>,
    /// Files, least recently modified first, until the account fits.
    pub files: Vec<DoomedFile>,
}

impl Plan {
    /// The bytes it frees.
    pub fn freed(&self) -> u64 {
        let uploads: u64 = self.uploads.iter().map(Upload::bytes).sum();
        let files: u64 = self.files.iter().map(|file| file.size).sum();
        uploads.saturating_add(files)
    }

    /// Whether it deletes nothing.
    pub fn is_empty(&self) -> bool {
        self.uploads.is_empty() && self.files.is_empty()
    }
}

/// What a cleanup of account `user` would delete at `now`, if its grace period ended: its
/// unfinished uploads, then its files by last modification, oldest first, until it fits its
/// quota (all of them when its file services lapsed). Empty files free nothing and stay, and
/// so do folders. The account is reviewed first ([`review_account`]), so a renewal, a top-up
/// or a paid bill since the janitor's last review counts. `None` when the account is not past
/// its grace period.
pub async fn plan_cleanup(quotas: &Quotas, user: i64, now: i64) -> Result<Option<Plan>> {
    let pool = quotas.pool();
    review_account(quotas, user, now).await?;
    let row = usage_row(pool, user).await?;
    let Some(grace) = row
        .grace(quotas.config().grace_days)
        .filter(|grace| grace.ended(now))
    else {
        return Ok(None);
    };
    let username: Option<Text> = sqlx::query_scalar("SELECT username FROM users WHERE id = ?")
        .bind(user)
        .fetch_optional(pool)
        .await?;
    let Some(username) = username else {
        return Ok(None);
    };
    let limit = quotas.limit_of(user, row.own_quota(), now).await?;
    let target = match grace.reason {
        Reason::Service | Reason::Unfunded => 0,
        Reason::Quota => limit.bytes.unwrap_or(u64::MAX),
    };
    let mut uploads = Vec::new();
    let sessions: Vec<(Text, i64)> = sqlx::query_as(
        "SELECT upload_id, bytes FROM upload_sessions WHERE owner_id = ? ORDER BY upload_id",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    for (upload_id, bytes) in sessions {
        uploads.push(Upload::Session {
            upload_id: upload_id.0,
            bytes: u64::try_from(bytes).unwrap_or(0),
        });
    }
    let multipart: Vec<(Text, Text, Text, i64)> = sqlx::query_as(
        "SELECT u.upload_id, b.name, u.`key`, CAST(COALESCE(SUM(p.size), 0) AS SIGNED) \
         FROM s3_uploads u JOIN s3_buckets b ON b.id = u.bucket_id \
         LEFT JOIN s3_upload_parts p ON p.upload_id = u.upload_id \
         WHERE b.owner_id = ? AND u.completed_etag IS NULL \
         GROUP BY u.upload_id, b.name, u.`key` ORDER BY u.upload_id",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    for (upload_id, bucket, key, bytes) in multipart {
        uploads.push(Upload::Multipart {
            upload_id: upload_id.0,
            bucket: bucket.0,
            key: key.0,
            bytes: u64::try_from(bytes).unwrap_or(0),
        });
    }
    let upload_total: u64 = uploads.iter().map(Upload::bytes).sum();
    let used = row.files().saturating_add(upload_total);
    let mut left = row.files();
    let mut files = Vec::new();
    // Files by last modification, a page at a time, until the account fits.
    let mut cursor: Option<(i64, String)> = None;
    'pages: while left > target {
        let rows: Vec<(Text, i64, i64, Text)> = match &cursor {
            None => {
                sqlx::query_as(
                    "SELECT rel_path, size, mtime_ns, etag FROM files \
                     WHERE owner_id = ? AND is_dir = 0 AND size > 0 \
                     ORDER BY mtime_ns, rel_path LIMIT ?",
                )
                .bind(user)
                .bind(i64::try_from(PAGE).unwrap_or(i64::MAX))
                .fetch_all(pool)
                .await?
            }
            Some((mtime, path)) => {
                sqlx::query_as(
                    "SELECT rel_path, size, mtime_ns, etag FROM files \
                     WHERE owner_id = ? AND is_dir = 0 AND size > 0 \
                     AND (mtime_ns > ? OR (mtime_ns = ? AND rel_path > ?)) \
                     ORDER BY mtime_ns, rel_path LIMIT ?",
                )
                .bind(user)
                .bind(mtime)
                .bind(mtime)
                .bind(path.as_str())
                .bind(i64::try_from(PAGE).unwrap_or(i64::MAX))
                .fetch_all(pool)
                .await?
            }
        };
        let full = rows.len() == PAGE;
        for (rel_path, size, mtime_ns, etag) in rows {
            cursor = Some((mtime_ns, rel_path.0.clone()));
            let size = u64::try_from(size).unwrap_or(0);
            files.push(DoomedFile {
                rel_path: RelPath::from_db(rel_path.0),
                size,
                mtime_ns,
                etag: etag.0,
            });
            left = left.saturating_sub(size);
            if left <= target {
                break 'pages;
            }
        }
        if !full {
            break;
        }
    }
    Ok(Some(Plan {
        user_id: user,
        username: username.0,
        grace,
        used,
        target,
        uploads,
        files,
    }))
}

/// Audits a cleanup of account `user` as `quota.cleaned`: what it deleted and freed.
pub async fn record_cleanup(
    pool: &Pool,
    user: i64,
    uploads: u64,
    files: u64,
    bytes: u64,
    now: i64,
) -> Result<()> {
    audit::record(
        pool,
        &audit::Record::new(user, "quota.cleaned", Actor::Cli).details(serde_json::json!({
            "uploads": uploads,
            "files": files,
            "bytes": bytes,
        })),
        now,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rooms_admit_writes_below_their_quota_only() {
        let room = Room {
            used: 90,
            limit: Some(100),
        };
        assert!(room.admits(10, 0));
        assert!(!room.admits(11, 0));
        assert!(room.admits(20, 10), "replacing a file frees its bytes");
        assert_eq!(room.allowance(5), Some(15));
        assert_eq!(room.available(), Some(10));

        let over = Room {
            used: 101,
            limit: Some(100),
        };
        assert!(over.over());
        assert!(!over.admits(0, 0), "an account over its quota is read-only");
        assert!(!over.admits(0, 50));

        let free = Room::unlimited(1 << 40);
        assert!(free.admits(u64::MAX, 0));
        assert_eq!(free.allowance(0), None);
    }

    #[test]
    fn notices_follow_the_grace_period() {
        assert_eq!(
            notice_days(365),
            vec![0, 30, 90, 120, 150, 180, 210, 240, 270, 300, 335, 358, 364]
        );
        assert_eq!(notice_days(60), vec![0, 30, 53, 59]);
        assert_eq!(notice_days(10), vec![0, 3, 9]);
        assert_eq!(notice_days(1), vec![0]);
    }
}
