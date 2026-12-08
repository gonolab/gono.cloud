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
//!   moved to `deleted/`;
//! - the trees in `deleted/` older than `storage.deleted_retention_days`
//!   ([`DataLayout::purge_deleted`]), whoever deleted their account;
//! - audit records older than 180 days ([`audit::RETENTION_SECS`]), the device event log
//!   older than 45 days ([`devices::EVENT_RETENTION_SECS`]), and the orders of deleted
//!   accounts, with their refunds and coupon uses, `[billing] retention_years` after their last
//!   change ([`orders::purge`]).
//!
//! It also reminds accounts by mail that their subscription to a product on sale ends within
//! [`sales::REMIND_SECS`] ([`sales::due_reminders`]), when mail and licences are on
//! ([`Reminders`]): once per end, at most [`REMINDERS_PER_PASS`] a pass. A message that cannot
//! be sent is tried again in the next pass; an account without an address is only told on its
//! account pages.
//!
//! Every pass is independent: a failure is logged and the next pass tries again.

use std::{sync::Arc, time::Duration};

use gono_server_core::{
    audit::{self, Actor},
    db, devices, direct_downloads, email, identities, login_flows, orders, plugin_store,
    products::Products,
    sales, sign_in_codes,
    storage::DataLayout,
    users, web_sessions, wechat,
};
use gono_server_nextcloud::chunking::ChunkedUploads;
use gono_server_s3::S3State;
use tokio::task::JoinHandle;
use url::Url;

use crate::mail::{self, Mailer};

/// Time between two cleanup passes.
pub const INTERVAL: Duration = Duration::from_secs(10 * 60);

/// The most renewal reminders one pass sends; the rest wait for the next pass.
pub const REMINDERS_PER_PASS: i64 = 100;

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
}

/// What renewal reminders need.
#[derive(Debug, Clone)]
pub struct Reminders {
    /// The mail server.
    pub mailer: Arc<dyn Mailer>,
    /// `server.base_url`, for the link to the purchase page.
    pub base_url: Url,
    /// `[products.*]`: those on sale are the products whose subscriptions are reminded of,
    /// and their sale has the offset from UTC their messages give times in.
    pub products: Arc<Products>,
}

impl Janitor {
    /// Runs one cleanup pass.
    pub async fn run_once(&self) {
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
        if let Some(reminders) = &self.reminders {
            self.remind(reminders, now).await;
        }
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

    /// Deletes the accounts whose deletion is due at `now`.
    async fn delete_due_accounts(&self, now: i64) {
        let due = match users::due_deletions(&self.db, now).await {
            Ok(due) => due,
            Err(err) => {
                tracing::warn!(error = %err, "cannot look for accounts to delete");
                return;
            }
        };
        for user in due {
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
    }

    /// Reminds the accounts whose subscription ends soon, and records whom it told.
    async fn remind(&self, reminders: &Reminders, now: i64) {
        let products: Vec<&str> = reminders
            .products
            .iter()
            .filter(|product| product.sale.is_some())
            .map(|product| product.slug.as_str())
            .collect();
        let due = match sales::due_reminders(&self.db, &products, now, REMINDERS_PER_PASS).await {
            Ok(due) => due,
            Err(err) => {
                tracing::warn!(error = %err, "cannot look for subscriptions that end soon");
                return;
            }
        };
        let (mut sent, mut failed) = (0_u32, 0_u32);
        for due in due {
            let product = reminders.products.find(&due.product);
            if let (Some(address), Some(product)) = (&due.email, product) {
                let utc_offset = product.sale.as_ref().map_or(0, |sale| sale.utc_offset);
                let message = mail::subscription_ending(
                    &reminders.base_url,
                    &due.username,
                    product,
                    due.paid_until,
                    utc_offset,
                    due.trial,
                );
                if let Err(err) = reminders
                    .mailer
                    .send(address, &message.subject, &message.text)
                    .await
                {
                    // Not recorded: the next pass tries again.
                    tracing::warn!(user = %due.username, product = %due.product, error = %err, "cannot send a renewal reminder");
                    failed += 1;
                    continue;
                }
                sent += 1;
            }
            if let Err(err) = sales::reminded(&self.db, &due).await {
                tracing::warn!(user = %due.username, product = %due.product, error = %err, "cannot record a renewal reminder");
            }
        }
        if sent > 0 || failed > 0 {
            tracing::info!(sent, failed, "renewal reminders");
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
