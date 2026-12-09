//! Background cleanup of expired state.
//!
//! Requests never clean up after other requests; one task does it for the whole server, right
//! after startup and then every [`INTERVAL`]:
//!
//! - expired chunked upload sessions with their chunks, and chunk directories that belong to
//!   no session ([`ChunkedUploads::purge`]);
//! - expired Login Flow v2 sign-ins ([`login_flows::purge_expired`]);
//! - expired browser sessions ([`web_sessions::purge_expired`]);
//! - expired direct download links ([`direct_downloads::purge_expired`]);
//! - one-time codes of email addresses that ended (expired, used, replaced or tried too often)
//!   a day after they were made: until then the limit of codes per day counts them
//!   ([`email::purge`]), and so do sign-in codes ([`sign_in_codes::purge`]);
//! - expired WeChat bind tickets and mini program sessions, and subscription messages that
//!   waited longer than an hour ([`wechat::purge_expired`]), whether or not `[wechat]` is on, and expired pending identities, the signup tokens of the
//!   mini program among them ([`identities::purge_expired`]);
//! - expired keys of the plugins' store ([`plugin_store::purge_expired`]);
//! - expired S3 multipart uploads with their parts, and part directories that belong to no
//!   upload ([`gono_server_s3::multipart::purge`]), when the S3 API is on;
//! - the lifecycle rules of S3 buckets ([`gono_server_s3::lifecycle::apply`]), when the S3 API
//!   is on;
//! - the accounts whose cooling-off period after asking for their deletion ended
//!   ([`users::due_deletions`]): deleted as an administrator's deletion would, their files
//!   moved to `deleted/`; one with an unpaid bill or an organization it pays for
//!   ([`deletion::blockers`], D19) waits another cooling-off period, told by mail;
//! - the trees in `deleted/` older than `storage.deleted_retention_days`
//!   ([`DataLayout::purge_deleted`]), whoever deleted their account;
//! - audit records older than 180 days ([`audit::RETENTION_SECS`]), the device event log
//!   older than 45 days ([`devices::EVENT_RETENTION_SECS`]), and the orders of deleted
//!   accounts, with their refunds and coupon uses, `[billing] retention_years` after their last
//!   change ([`orders::purge`]), their credit ledgers, usage charges and bills too
//!   ([`credits::purge`]); usage counters charged more than 400 days ago
//!   ([`metering::purge`]).
//!
//! It also reminds accounts by mail that their subscription to a product on sale ends within
//! [`sales::REMIND_SECS`] ([`sales::due_reminders`]), when mail and licences are on
//! ([`Reminders`]): once per end, at most [`REMINDERS_PER_PASS`] a pass. A message that cannot
//! be sent is tried again in the next pass; an account without an address is only told on its
//! account pages. A subscription that renews automatically is also reminded in the mini
//! program, for the WeChat that subscribed to that message
//! ([`crate::renewals::remind_mini_program`]); with the mini program's renewal templates the
//! reminders run without mail too.
//!
//! It reviews the quotas ([`gono_server_core::quota::review`], [`QuotaReview`]): an account over
//! its quota, or whose file services ended (D18), starts a grace period of
//! `[quota] grace_days`, which ends once it fits again. Its notices go out by mail when they are
//! due, at most [`QUOTA_NOTICES_PER_PASS`] a pass; nothing is deleted here, only by
//! `gono-cloud quota cleanup`.
//!
//! It queues the events `entitlement.ending` and `entitlement.lapsed` for the product plugins
//! that take events ([`events::queue_ends`]).
//!
//! Every pass is independent: a failure is logged and the next pass tries again.
//!
//! **Several instances** may share the database: each job of a pass (cleanup, reminders, the
//! grace periods of quotas, the ends of entitlements) runs on the instance that holds its lease ([`leases`]), which it keeps
//! while it runs the job every [`INTERVAL`]; another instance takes over once a lease ran out.
//!
//! **Events of product plugins** go out apart from the passes, every [`EVENT_INTERVAL`]
//! ([`EventDelivery`]): in order per product and account, at least once, under the lease
//! `events` and a claim per event, failures tried again with backoff up to a day and dead after
//! seven days ([`events`]).
//!
//! **Services that entitlements grant** follow their time lines apart from the passes too, every
//! [`service_grants::JOB_SECS`] ([`ServiceGrants`]), under the lease `service-grants`: the
//! accounts whose granted services change by now get their rows of `service_grants` again.
//! The same job frees the seats of organizations beyond what their entitlements have now
//! ([`organizations::trim`]), keeps the history of seats in step with the organizations'
//! entitlements ([`organizations::follow`]), mails the members whose seat ended
//! ([`organizations::seat_notices`], D41), and removes invitations a month after they expired.

use std::{sync::Arc, time::Duration};

use gono_server_core::{
    audit::{self, Actor},
    credits, db,
    deletion::{self, Blocker},
    devices, direct_downloads, email, events, identities, leases, login_flows, metering, orders,
    organizations, plugin_store,
    products::Products,
    quota::{self, Quotas},
    sales, service_grants, sign_in_codes,
    storage::DataLayout,
    users, web_sessions, wechat,
};
use gono_server_nextcloud::chunking::ChunkedUploads;
use gono_server_plugins::Plugins;
use gono_server_s3::S3State;
use tokio::task::JoinHandle;
use url::Url;

use crate::mail::{self, Mailer};

/// Time between two cleanup passes.
pub const INTERVAL: Duration = Duration::from_secs(10 * 60);

/// The most renewal reminders one pass sends; the rest wait for the next pass.
pub const REMINDERS_PER_PASS: i64 = 100;

/// The most notices of grace periods one pass sends; the rest wait for the next pass.
pub const QUOTA_NOTICES_PER_PASS: usize = 100;

/// The most ends of entitlements of each kind one pass queues events for.
pub const ENDS_PER_PASS: i64 = 500;

/// How long an instance holds a job of the passes: longer than [`INTERVAL`], so that the
/// instance that runs a job keeps it while it runs.
const LEASE_SECS: i64 = INTERVAL.as_secs() as i64 + 60;

/// Time between two deliveries of events.
pub const EVENT_INTERVAL: Duration = Duration::from_secs(5);

/// How long an instance holds the delivery of events.
const EVENT_LEASE_SECS: i64 = 60;

/// The most events one delivery hands out.
pub const EVENTS_PER_PASS: i64 = 100;

/// Whether this instance holds the lease of `job` at `now`, claimed for `secs`.
pub(crate) async fn holds(pool: &db::Pool, job: &str, secs: i64, now: i64) -> bool {
    match leases::claim(pool, job, leases::instance(), secs, now).await {
        Ok(held) => held,
        Err(err) => {
            tracing::warn!(job, error = %err, "cannot claim a job's lease");
            false
        }
    }
}

/// What the janitor cleans.
#[derive(Debug, Clone)]
pub struct Janitor {
    /// The database.
    pub db: db::Pool,
    /// Chunked uploads.
    pub uploads: ChunkedUploads,
    /// The S3 API, when it is on.
    pub s3: Option<S3State>,
    /// The data directory, where the files of deleted accounts are moved away.
    pub layout: DataLayout,
    /// How long the files of deleted accounts stay in `deleted/`, in seconds
    /// (`storage.deleted_retention_days`).
    pub deleted_retention_secs: i64,
    /// How many years the anonymized orders of deleted accounts are kept
    /// (`billing.retention_years`).
    pub billing_retention_years: u32,
    /// Renewal reminders, when mail and licences are on and something is on sale.
    pub reminders: Option<Reminders>,
    /// The grace periods of accounts over their quota, when quotas are enforced.
    pub quota: Option<QuotaReview>,
    /// Who is told by mail that the deletion of an account waits, when mail is on.
    pub deletions: Option<DeletionNotices>,
}

/// What telling an account that its deletion waits needs ([`Janitor`]).
#[derive(Debug, Clone)]
pub struct DeletionNotices {
    /// The mail server.
    pub mailer: Arc<dyn Mailer>,
    /// `server.base_url`, for the link to sign in.
    pub base_url: Url,
    /// The offset from UTC the notices give times in, in seconds east.
    pub utc_offset: i64,
}

/// The offset from UTC, in seconds east, that notices of quotas give times in: the sales', else
/// UTC.
pub(crate) fn notice_offset(products: &Products) -> i64 {
    products
        .iter()
        .find_map(|product| product.sale.as_ref().map(|sale| sale.utc_offset))
        .unwrap_or(0)
}

/// What the review of quotas needs ([`gono_server_core::quota::review`]).
#[derive(Debug, Clone)]
pub struct QuotaReview {
    /// The quotas.
    pub quotas: Quotas,
    /// The mail server, when mail is on: without it, grace periods start and end, but nobody
    /// is told (a mail server added later tells the latest notice due).
    pub mailer: Option<Arc<dyn Mailer>>,
    /// `server.base_url`, for the link to the account page.
    pub base_url: Url,
    /// The offset from UTC the notices give times in, in seconds east.
    pub utc_offset: i64,
}

/// What renewal reminders need.
#[derive(Debug, Clone)]
pub struct Reminders {
    /// The mail server, if mail is on; without it only the mini program is reminded.
    pub mailer: Option<Arc<dyn Mailer>>,
    /// `server.base_url`, for the link to the purchase page.
    pub base_url: Url,
    /// `[products.*]`: those on sale are the products whose subscriptions are reminded of,
    /// and their sale has the offset from UTC their messages give times in.
    pub products: Arc<Products>,
    /// The payment channels: a subscription that renews automatically gets the reminder of
    /// what its channel charges instead ([`crate::renewals::reminder`]).
    pub plugins: Arc<Plugins>,
}

impl Janitor {
    /// Runs one pass: the jobs whose lease this instance holds.
    pub async fn run_once(&self) {
        let now = db::unix_now();
        if holds(&self.db, "cleanup", LEASE_SECS, now).await {
            self.clean_up().await;
        }
        if let Some(reminders) = &self.reminders
            && holds(&self.db, "reminders", LEASE_SECS, now).await
        {
            self.remind(reminders, now).await;
        }
        if let Some(review) = &self.quota
            && holds(&self.db, "quota", LEASE_SECS, now).await
        {
            Self::review_quotas(review, now).await;
        }
        if holds(&self.db, "entitlement-ends", LEASE_SECS, now).await {
            match events::queue_ends(&self.db, sales::REMIND_SECS, now, ENDS_PER_PASS).await {
                Ok(0) => {}
                Ok(queued) => tracing::debug!(queued, "queued events of entitlements that end"),
                Err(err) => {
                    tracing::warn!(error = %err, "cannot queue events of entitlements that end");
                }
            }
        }
    }

    /// Removes what expired.
    async fn clean_up(&self) {
        match self.uploads.purge().await {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "removed expired chunked uploads"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up chunked uploads"),
        }
        let now = db::unix_now();
        match login_flows::purge_expired(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed expired Login Flow v2 sign-ins"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up Login Flow v2 sign-ins"),
        }
        match web_sessions::purge_expired(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed expired browser sessions"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up browser sessions"),
        }
        match direct_downloads::purge_expired(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed expired direct download links"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up direct download links"),
        }
        match email::purge(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed old email codes"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up email codes"),
        }
        match sign_in_codes::purge(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed old sign-in codes"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up sign-in codes"),
        }
        match wechat::purge_expired(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed expired WeChat tickets and sessions"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up WeChat tickets and sessions"),
        }
        match identities::purge_expired(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed expired pending identities"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up pending identities"),
        }
        match plugin_store::purge_expired(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed expired keys of plugins"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up the keys of plugins"),
        }
        self.delete_due_accounts(now).await;
        self.purge_deleted(now).await;
        self.purge_records(now).await;
        if let Some(s3) = &self.s3 {
            match gono_server_s3::multipart::purge(s3).await {
                Ok(0) => {}
                Ok(removed) => tracing::info!(removed, "removed expired S3 multipart uploads"),
                Err(err) => tracing::warn!(error = %err, "cannot clean up S3 multipart uploads"),
            }
            if let Err(err) = gono_server_s3::lifecycle::apply(s3, db::unix_now()).await {
                tracing::warn!(error = %err, "cannot apply S3 lifecycle rules");
            }
        }
    }

    /// Deletes the accounts whose deletion is due at `now`. One that something still refuses
    /// (a bill issued during its cooling-off period and not paid, an organization it pays for;
    /// D19) waits another cooling-off period instead, and is told by mail.
    async fn delete_due_accounts(&self, now: i64) {
        let due = match users::due_deletions(&self.db, now).await {
            Ok(due) => due,
            Err(err) => {
                tracing::warn!(error = %err, "cannot look for accounts to delete");
                return;
            }
        };
        for user in due {
            match deletion::blockers(&self.db, user.id).await {
                Ok(blockers) if blockers.is_empty() => {}
                Ok(blockers) => {
                    self.postpone_deletion(&user, &blockers, now).await;
                    continue;
                }
                Err(err) => {
                    tracing::warn!(user = %user.username, error = %err, "cannot check what refuses the deletion of an account");
                    continue;
                }
            }
            match users::delete(&self.db, &user.username, Actor::Server, None).await {
                Ok(deleted) => {
                    match self
                        .layout
                        .retire_user(deleted.id, deleted.username.as_str(), now)
                    {
                        Ok(files) => {
                            tracing::info!(user = %deleted.username, files = ?files, "account deleted after its cooling-off period");
                        }
                        Err(err) => {
                            tracing::warn!(user = %deleted.username, error = %err, "account deleted, but its files could not be moved to deleted/");
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(user = %user.username, error = %err, "cannot delete an account whose deletion is due");
                }
            }
        }
    }

    /// Postpones the due deletion of `user` by [`users::DELETION_DELAY_SECS`] because of
    /// `blockers`, and tells it by mail if it has an address.
    async fn postpone_deletion(&self, user: &users::User, blockers: &[Blocker], now: i64) {
        let until = now.saturating_add(users::DELETION_DELAY_SECS);
        let details: Vec<serde_json::Value> = blockers
            .iter()
            .map(|blocker| match blocker {
                Blocker::UnpaidBill { number, .. } => {
                    serde_json::json!({ "code": blocker.as_str(), "bill": number })
                }
                Blocker::PaysForOrganization { name } => {
                    serde_json::json!({ "code": blocker.as_str(), "organization": name })
                }
                _ => serde_json::json!({ "code": blocker.as_str() }),
            })
            .collect();
        match users::postpone_deletion(&self.db, user.id, until, details.into(), now).await {
            Ok(true) => {
                tracing::info!(user = %user.username, until, "deletion postponed: something still refuses it");
            }
            Ok(false) => return,
            Err(err) => {
                tracing::warn!(user = %user.username, error = %err, "cannot postpone the deletion of an account");
                return;
            }
        }
        let Some(notices) = &self.deletions else {
            return;
        };
        let address = match email::address(&self.db, user.id).await {
            Ok(Some(address)) => address,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(user = %user.username, error = %err, "cannot read an address");
                return;
            }
        };
        let message = mail::deletion_postponed(
            &notices.base_url,
            user.username.as_str(),
            blockers,
            until,
            notices.utc_offset,
        );
        if let Err(err) = notices
            .mailer
            .send(&address, &message.subject, &message.text)
            .await
        {
            tracing::warn!(user = %user.username, error = %err, "cannot tell an account that its deletion waits");
        }
    }

    /// Removes the files of deleted accounts whose retention in `deleted/` ended.
    async fn purge_deleted(&self, now: i64) {
        let layout = self.layout.clone();
        let retention = self.deleted_retention_secs;
        match tokio::task::spawn_blocking(move || layout.purge_deleted(now, retention)).await {
            Ok(Ok(removed)) => {
                for tree in removed {
                    tracing::info!(files = %tree.display(), "removed the files of a deleted account");
                }
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "cannot remove the files of deleted accounts");
            }
            Err(err) => {
                tracing::warn!(error = %err, "removing the files of deleted accounts failed");
            }
        }
    }

    /// Removes the audit records, device events and orders whose retention ended.
    async fn purge_records(&self, now: i64) {
        match audit::purge(&self.db, now - audit::RETENTION_SECS).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed old audit records"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up the audit log"),
        }
        match devices::purge_events(&self.db, now - devices::EVENT_RETENTION_SECS).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed old device events"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up the device event log"),
        }
        match orders::purge(&self.db, self.billing_retention_years, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "removed the orders of deleted accounts"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up orders"),
        }
        match credits::purge(&self.db, self.billing_retention_years, now).await {
            Ok(0) => {}
            Ok(removed) => {
                tracing::info!(removed, "removed the credit ledgers of deleted accounts");
            }
            Err(err) => tracing::warn!(error = %err, "cannot clean up credit ledgers"),
        }
        match metering::purge(&self.db, now).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(removed, "removed old usage counters"),
            Err(err) => tracing::warn!(error = %err, "cannot clean up usage counters"),
        }
    }

    /// Reminds the accounts whose subscription ends soon, and records whom it told.
    async fn remind(&self, reminders: &Reminders, now: i64) {
        let products: Vec<&str> = reminders
            .products
            .iter()
            .filter(|product| product.sale.is_some())
            .map(|product| product.slug.as_str())
            .collect();
        let due = match sales::due_reminders(
            &self.db,
            &reminders.products,
            &products,
            now,
            REMINDERS_PER_PASS,
        )
        .await
        {
            Ok(due) => due,
            Err(err) => {
                tracing::warn!(error = %err, "cannot look for subscriptions that end soon");
                return;
            }
        };
        let (mut sent, mut failed) = (0_u32, 0_u32);
        // What the mini program's reminder needs of the payment engine; it mails nothing.
        let engine = crate::payments::Engine {
            db: self.db.clone(),
            products: Arc::clone(&reminders.products),
            plugins: Arc::clone(&reminders.plugins),
            base_url: Arc::new(reminders.base_url.clone()),
            mailer: None,
        };
        for due in due {
            let product = reminders.products.find(&due.product);
            if let (Some(mailer), Some(address), Some(product)) =
                (&reminders.mailer, &due.email, product)
            {
                let utc_offset = product.sale.as_ref().map_or(0, |sale| sale.utc_offset);
                let organization = matches!(
                    organizations::of_holder(&self.db, due.user_id).await,
                    Ok(Some(_))
                );
                let renewal = mail::Renewal {
                    base_url: &reminders.base_url,
                    username: &due.username,
                    product,
                    paid_until: due.paid_until,
                    utc_offset,
                    organization,
                };
                let renewing = match crate::renewals::reminder(
                    &self.db,
                    &reminders.products,
                    &reminders.plugins,
                    &renewal,
                    due.perpetual,
                    due.user_id,
                    now,
                )
                .await
                {
                    Ok(renewing) => renewing,
                    Err(err) => {
                        tracing::warn!(user = %due.username, product = %due.product, error = %err, "cannot look for an auto-renewal");
                        failed += 1;
                        continue;
                    }
                };
                let message = renewing.unwrap_or_else(|| {
                    mail::subscription_ending(
                        &reminders.base_url,
                        &due.username,
                        product,
                        due.paid_until,
                        utc_offset,
                        mail::Ending::of(&due),
                    )
                });
                if let Err(err) = mailer.send(address, &message.subject, &message.text).await {
                    // Not recorded: the next pass tries again.
                    tracing::warn!(user = %due.username, product = %due.product, error = %err, "cannot send a renewal reminder");
                    failed += 1;
                    continue;
                }
                sent += 1;
            }
            if let Err(err) = crate::renewals::remind_mini_program(
                &engine,
                due.user_id,
                &due.product,
                due.paid_until,
                due.perpetual,
                now,
            )
            .await
            {
                tracing::warn!(user = %due.username, product = %due.product, error = %err, "cannot remind the mini program of an auto-renewal");
            }
            if let Err(err) = sales::reminded(&self.db, &due).await {
                tracing::warn!(user = %due.username, product = %due.product, error = %err, "cannot record a renewal reminder");
            }
        }
        if sent > 0 || failed > 0 {
            tracing::info!(sent, failed, "renewal reminders");
        }
    }

    /// Starts and ends the grace periods of accounts over their quota, tells them when their
    /// notices are due, and records whom it told.
    async fn review_quotas(review: &QuotaReview, now: i64) {
        let reviewed = match quota::review(&review.quotas, now, QUOTA_NOTICES_PER_PASS).await {
            Ok(reviewed) => reviewed,
            Err(err) => {
                tracing::warn!(error = %err, "cannot review the quotas");
                return;
            }
        };
        if reviewed.started > 0 || reviewed.cleared > 0 {
            tracing::info!(
                started = reviewed.started,
                ended = reviewed.cleared,
                "grace periods of accounts over their quota"
            );
        }
        let Some(mailer) = &review.mailer else {
            return;
        };
        let pool = review.quotas.pool();
        let (mut sent, mut failed) = (0_u32, 0_u32);
        for notice in reviewed.notices {
            if let Some(address) = &notice.email {
                let message = mail::quota_notice(&review.base_url, &notice, review.utc_offset);
                if let Err(err) = mailer.send(address, &message.subject, &message.text).await {
                    // Not recorded: the next pass tries again.
                    tracing::warn!(user = %notice.username, error = %err, "cannot send the notice of a grace period");
                    failed += 1;
                    continue;
                }
                sent += 1;
            }
            if let Err(err) =
                quota::noticed(pool, notice.user_id, notice.grace.since, notice.day).await
            {
                tracing::warn!(user = %notice.username, error = %err, "cannot record the notice of a grace period");
            }
        }
        if sent > 0 || failed > 0 {
            tracing::info!(sent, failed, "notices of grace periods");
        }
    }

    /// Starts the background task. It runs until the runtime shuts down.
    pub fn spawn(self) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                self.run_once().await;
            }
        })
    }
}

/// Hands the events of product plugins to their plugins (`on-event`).
#[derive(Debug, Clone)]
pub struct EventDelivery {
    /// The database.
    pub db: db::Pool,
    /// The plugins, as loaded now.
    pub plugins: Arc<Plugins>,
}

impl EventDelivery {
    /// Delivers the events that are due, if this instance holds the delivery. Returns how many
    /// it delivered.
    pub async fn run_once(&self) -> usize {
        let now = db::unix_now();
        if !holds(&self.db, "events", EVENT_LEASE_SECS, now).await {
            return 0;
        }
        let due = match events::due(&self.db, now, EVENTS_PER_PASS).await {
            Ok(due) => due,
            Err(err) => {
                tracing::warn!(error = %err, "cannot read the events that are due");
                return 0;
            }
        };
        let holder = leases::instance();
        let mut delivered = 0;
        for queued in due {
            match events::claim(&self.db, queued.id, holder, db::unix_now()).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(err) => {
                    tracing::warn!(event = queued.id, error = %err, "cannot claim an event");
                    continue;
                }
            }
            let outcome = self.deliver(&queued).await;
            let recorded = match &outcome {
                Ok(()) => events::delivered(&self.db, queued.id).await.map(|()| false),
                Err(error) => events::failed(&self.db, queued.id, error, db::unix_now()).await,
            };
            match (outcome, recorded) {
                (Ok(()), Ok(_)) => delivered += 1,
                (Err(error), Ok(dead)) => {
                    tracing::warn!(
                        product = %queued.product,
                        event = queued.id,
                        kind = %queued.kind,
                        dead,
                        error = %error,
                        "a product plugin did not take an event"
                    );
                }
                (_, Err(err)) => {
                    tracing::warn!(event = queued.id, error = %err, "cannot record the delivery of an event");
                }
            }
        }
        delivered
    }

    /// Hands `queued` to its plugin.
    async fn deliver(&self, queued: &events::Queued) -> Result<(), String> {
        let Some(event) = gono_server_plugins::engine::event_of(queued) else {
            return Err(format!(
                "this server cannot read events of kind {}",
                queued.kind
            ));
        };
        let Some(plugin) = self.plugins.product(&queued.product) else {
            return Err("the product has no plugin loaded".to_owned());
        };
        if !plugin.hooks().on_event {
            return Err("the product's plugin takes no events".to_owned());
        }
        match plugin.on_event(&event).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(message),
            Err(err) => Err(err.to_string()),
        }
    }

    /// Starts the background task. It runs until the runtime shuts down.
    pub fn spawn(self) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(EVENT_INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                self.run_once().await;
            }
        })
    }
}

/// The most accounts one refresh of granted services takes; the rest wait for the next.
pub const SERVICE_GRANTS_PER_PASS: i64 = 500;

/// The most notices of seats that ended one pass sends; the rest wait for the next pass.
pub const SEAT_NOTICES_PER_PASS: i64 = 100;

/// Keeps the services that entitlements grant in step with their time lines
/// ([`service_grants`]): when a stretch that grants a service ends, the account loses it within
/// [`service_grants::JOB_SECS`]. It keeps organizations' seats in step with their entitlements
/// too, and tells members whose seat ended.
#[derive(Debug, Clone)]
pub struct ServiceGrants {
    /// The database.
    pub db: db::Pool,
    /// The products, with the services their tiers grant.
    pub products: Arc<Products>,
    /// The mail server, when mail is on: without it, the notices of seats that ended are only
    /// recorded.
    pub mailer: Option<Arc<dyn Mailer>>,
    /// `server.base_url`, for the link in the notices.
    pub base_url: Url,
    /// The offset from UTC the notices give times in, in seconds east.
    pub utc_offset: i64,
}

impl ServiceGrants {
    /// Refreshes the accounts whose granted services change by now, if this instance holds the
    /// job. Returns how many it refreshed.
    pub async fn run_once(&self) -> usize {
        let now = db::unix_now();
        let secs = service_grants::JOB_SECS as i64 * 2;
        if !holds(&self.db, "service-grants", secs, now).await {
            return 0;
        }
        // Organizations' seats beyond what their entitlements have now go with them; the
        // history of seats follows their entitlements' ends and renewals, and their members
        // are told of seats that ended.
        match organizations::trim(&self.db, &self.products, now).await {
            Ok(0) => {}
            Ok(freed) => tracing::info!(freed, "freed seats organizations no longer have"),
            Err(err) => tracing::warn!(error = %err, "cannot free the seats organizations lost"),
        }
        match organizations::follow(&self.db, &self.products, now).await {
            Ok(followed) if followed == organizations::Followed::default() => {}
            Ok(followed) => tracing::info!(
                lapsed = followed.lapsed,
                renewed = followed.renewed,
                "seats followed their organizations' entitlements"
            ),
            Err(err) => tracing::warn!(error = %err, "cannot follow the entitlements of seats"),
        }
        self.tell_seats(now).await;
        match service_grants::refresh_due(&self.db, &self.products, now, SERVICE_GRANTS_PER_PASS)
            .await
        {
            Ok(refreshed) => refreshed,
            Err(err) => {
                tracing::warn!(error = %err, "cannot refresh the services that entitlements grant");
                0
            }
        }
    }

    /// Mails the members whose seat ended (D41), and records whom it told. Without mail, or
    /// for an account without an address, the notice is only recorded; a failed send is tried
    /// again by the next pass.
    async fn tell_seats(&self, now: i64) {
        let notices = match organizations::seat_notices(&self.db, now, SEAT_NOTICES_PER_PASS).await
        {
            Ok(notices) => notices,
            Err(err) => {
                tracing::warn!(error = %err, "cannot read the notices of seats that ended");
                return;
            }
        };
        for notice in notices {
            if let Some(mailer) = &self.mailer {
                let address = match users::addressee(&self.db, notice.period.user_id).await {
                    Ok(addressee) => addressee.and_then(|(_, email)| email),
                    Err(err) => {
                        tracing::warn!(error = %err, "cannot read the address of a notice");
                        continue;
                    }
                };
                if let Some(address) = address {
                    let message =
                        mail::seat_ended(&self.base_url, &self.products, &notice, self.utc_offset);
                    if let Err(err) = mailer.send(&address, &message.subject, &message.text).await {
                        tracing::warn!(user = %notice.period.username, error = %err, "cannot send the notice of a seat that ended");
                        continue;
                    }
                }
            }
            if let Err(err) = organizations::seat_noticed(&self.db, notice.period.id).await {
                tracing::warn!(error = %err, "cannot record the notice of a seat that ended");
            }
        }
    }

    /// Starts the background task. It runs until the runtime shuts down.
    pub fn spawn(self) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(service_grants::JOB_SECS));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                self.run_once().await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use gono_server_core::{
        Username,
        entitlements::{self, NewGrant, Source},
        products,
        users::NewUser,
    };
    use gono_server_plugins::{
        CallError, Hooks, Product, Set,
        events::{Event, EventKind},
        product_types::{Claim, CodeInfo, Device, Grant, Purchase, Request, Response},
        types::{AccountId, Refusal},
    };

    use super::*;

    /// A plugin of `example-app` that takes the events of every account but `refused`.
    struct Listener {
        refused: i64,
        taken: Mutex<Vec<Event>>,
    }

    #[async_trait]
    impl Product for Listener {
        fn id(&self) -> &str {
            "example-app"
        }

        fn hooks(&self) -> Hooks {
            Hooks {
                on_event: true,
                ..Hooks::default()
            }
        }

        async fn may_buy(&self, _: &Purchase) -> Result<Result<(), Refusal>, CallError> {
            unreachable!()
        }

        async fn adjust_grant(&self, _: &Grant) -> Result<Grant, CallError> {
            unreachable!()
        }

        async fn licence_claims(&self, _: AccountId, _: &Device) -> Result<Vec<Claim>, CallError> {
            unreachable!()
        }

        async fn redeem(
            &self,
            _: &CodeInfo,
            _: &Grant,
        ) -> Result<Result<Grant, Refusal>, CallError> {
            unreachable!()
        }

        async fn redeem_foreign(
            &self,
            _: &str,
            _: AccountId,
        ) -> Result<Result<Option<Grant>, Refusal>, CallError> {
            unreachable!()
        }

        async fn on_event(&self, event: &Event) -> Result<Result<(), String>, CallError> {
            if event.account == self.refused {
                return Ok(Err("the shop is closed".into()));
            }
            self.taken.lock().unwrap().push(event.clone());
            Ok(Ok(()))
        }

        async fn handle(&self, _: &Request) -> Result<Response, CallError> {
            unreachable!()
        }
    }

    async fn user(pool: &db::Pool, name: &str) -> i64 {
        users::create(
            pool,
            &NewUser {
                username: &Username::new(name).unwrap(),
                display_name: name,
                password_hash: "x",
                is_admin: false,
                services: gono_server_core::services::Services::ALL,
            },
            |_| Ok(()),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn events_go_to_their_plugin_and_failures_wait() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::testing::database(dir.path()).await;
        let registry = products::testing();
        let alice = user(&pool, "alice").await;
        let bob = user(&pool, "bob").await;
        let now = db::unix_now();
        events::set_listeners(&pool, &["example-app".to_owned()], now)
            .await
            .unwrap();
        let (product, plan) = registry.plan("example-app", "month").unwrap();
        for account in [alice, bob, alice] {
            entitlements::grant(
                &pool,
                &registry,
                account,
                &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
                now,
            )
            .await
            .unwrap();
        }
        let delivery = EventDelivery {
            db: pool.clone(),
            plugins: Arc::new(Plugins::default()),
        };

        // No plugin loaded: every event waits.
        assert_eq!(delivery.run_once().await, 0);
        let waiting = events::list(&pool, false, 10).await.unwrap();
        assert_eq!(waiting.len(), 3);
        assert_eq!(
            waiting[0].last_error.as_deref(),
            Some("the product has no plugin loaded")
        );

        let listener = Arc::new(Listener {
            refused: bob,
            taken: Mutex::new(Vec::new()),
        });
        let mut set = Set::default();
        set.products.insert("example-app".into(), listener.clone());
        delivery.plugins.replace(set);
        for id in waiting.iter().map(|queued| queued.id) {
            events::retry(&pool, id, now).await.unwrap();
        }
        // Alice's first, then (in the next pass) her second; Bob's is refused and waits.
        assert_eq!(delivery.run_once().await, 1);
        assert_eq!(delivery.run_once().await, 1);
        assert_eq!(delivery.run_once().await, 0);
        let taken = listener.taken.lock().unwrap().clone();
        assert_eq!(taken.len(), 2);
        assert!(taken.iter().all(|event| event.account == alice
            && matches!(&event.kind, EventKind::EntitlementGranted(granted) if granted.plan == "month")));
        assert!(taken[0].id < taken[1].id);
        let left = events::list(&pool, false, 10).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0].user_id, left[0].last_error.as_deref()),
            (bob, Some("the shop is closed"))
        );
        assert!(left[0].next_at > now);
    }
    #[tokio::test]
    async fn members_are_told_when_their_seat_ends() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::testing::database(dir.path()).await;
        let registry = Arc::new(
            Products::from_toml(
                r#"
[products.team]
name = "Team"
name_zh = "团队版"
class = "licence-only"
organizations = true
seats = 3
services = ["files"]

[products.team.tiers.team]
rank = 1

[products.team.plans.team-month]
tier = "team"
months = 1
"#,
            )
            .unwrap(),
        );
        let alice = user(&pool, "alice").await;
        let bob = user(&pool, "bob").await;
        let carol = user(&pool, "carol").await;
        for member in [bob, carol] {
            sqlx::query("UPDATE users SET email = ? WHERE id = ?")
                .bind(format!("{member}@example.com"))
                .bind(member)
                .execute(&pool)
                .await
                .unwrap();
        }
        let now = db::unix_now();
        let by = credits::By::from(Actor::Cli);
        let acme = organizations::create(&pool, "Acme", alice, &by, now)
            .await
            .unwrap()
            .unwrap();
        for member in [bob, carol] {
            let invitation = organizations::invite(&pool, acme.id, &by, now)
                .await
                .unwrap()
                .unwrap();
            organizations::accept(&pool, &invitation.code, member, &by, now)
                .await
                .unwrap()
                .unwrap();
        }
        let (product, plan) = registry.plan("team", "team-month").unwrap();
        entitlements::grant(
            &pool,
            &registry,
            acme.holder_id,
            &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
            now,
        )
        .await
        .unwrap();
        for member in [bob, carol] {
            organizations::assign(&pool, &registry, acme.id, "team", member, &by, now)
                .await
                .unwrap()
                .unwrap();
        }
        // Bob's seat is taken back; Carol leaves of her own accord.
        organizations::unassign(&pool, acme.id, "team", bob, &by, now)
            .await
            .unwrap();
        organizations::leave(&pool, acme.id, carol, &by, false, now)
            .await
            .unwrap()
            .unwrap();
        let mailer = Arc::new(mail::MemoryMailer::default());
        let job = ServiceGrants {
            db: pool.clone(),
            products: Arc::clone(&registry),
            mailer: Some(mailer.clone()),
            base_url: Url::parse("https://cloud.example.com").unwrap(),
            utc_offset: 8 * 3600,
        };
        mailer.fail(true);
        job.run_once().await;
        assert!(mailer.sent().is_empty());
        // A failed send is tried again.
        mailer.fail(false);
        job.run_once().await;
        let sent = mailer.sent();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].to, format!("{bob}@example.com"));
        assert!(sent[0].subject.contains("团队版"), "{}", sent[0].subject);
        assert!(sent[0].subject.contains("your seat of Team ended"));
        assert!(sent[0].text.contains("the organization took it back."));
        assert!(sent[0].text.contains("组织收回了该席位。"));
        assert!(sent[0].text.contains("Acme"));
        assert!(
            sent[0]
                .text
                .contains("https://cloud.example.com/account/products")
        );
        // Told once.
        job.run_once().await;
        assert_eq!(mailer.sent().len(), 1);
    }
}
