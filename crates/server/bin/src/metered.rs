//! Metered usage of the HTTP server ([`gono_server_core::metering`]): the requests of WebDAV
//! and of the web file UI, and the bytes of files they send (WebDAV `GET`s, direct links,
//! downloads, previews and zip archives), counted for the account that reads them under the
//! service that serves them: WebDAV (direct links included) or the web file UI. The product
//! with meters that grants the service meters it (D45). S3 counts its own, for the buckets'
//! owners (anonymous reads of public buckets included).
//!
//! A response is counted when it is made, by its `Content-Length`: a client that goes away
//! early is counted in full. Zip archives, which have no length, are counted as they stream.
//!
//! [`Metering`] writes the counts every minute and runs the hourly charge, the bills and their
//! notices.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Bytes,
    http::{Method, header},
    response::Response,
};
use futures_util::{Stream, StreamExt as _};
use gono_server_core::{
    bills, credits, db, leases,
    mandates::{self, Collected, Collection},
    metering::{self, Counters, Meter},
    products::Products,
    services::Service,
    users,
};
use tokio::task::JoinHandle;
use url::Url;

use crate::{
    app::AppState,
    files::account::purchase::money,
    i18n::{Lang, fill},
    mail::{self, Composed, Mailer},
};

/// Counts a request of `user_id` to `service`, when metering is on.
pub(crate) fn count_request(state: &AppState, user_id: i64, service: Service) {
    if let Some(counters) = &state.metering {
        counters.add(user_id, service, Meter::Requests, 1);
    }
}

/// Counts the body of `response` to a `GET` (`method`) of `service` as `user_id`'s downloaded
/// bytes, when metering is on and it succeeded.
pub(crate) fn count_response(
    state: &AppState,
    user_id: i64,
    service: Service,
    method: &Method,
    response: &Response,
) {
    let Some(counters) = &state.metering else {
        return;
    };
    if method != Method::GET || !response.status().is_success() {
        return;
    }
    let length = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if let Some(length) = length {
        counters.add(user_id, service, Meter::DownloadBytes, length);
    }
}

/// `stream`, counting the bytes that pass as `user_id`'s downloaded bytes of `service` when
/// `counters` is set.
pub(crate) fn counting<S, E>(
    counters: Option<Counters>,
    user_id: i64,
    service: Service,
    stream: S,
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>>,
{
    let slot = counters.and_then(|counters| counters.slot(user_id, service, Meter::DownloadBytes));
    stream.inspect(move |item| {
        if let (Some(slot), Ok(bytes)) = (&slot, item) {
            slot.add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        }
    })
}

/// How often each instance writes what it counted, and the leased jobs run.
pub const INTERVAL: Duration = Duration::from_secs(60);

/// How long an instance holds the jobs of metered usage: longer than [`INTERVAL`].
const LEASE_SECS: i64 = INTERVAL.as_secs() as i64 * 2 + 30;

/// The most accounts one charge run takes in a batch.
const CHARGE_BATCH: i64 = 100;

/// The most bills and notices of each kind one pass handles.
const PER_PASS: i64 = 100;

/// The task of metered usage: every [`INTERVAL`] each instance adds what it counted to the
/// database under its own name ([`metering::flush`]); the instance that holds the lease
/// `metering` then samples storage once an hour, charges the hours that ended, issues bills
/// (collecting those a mandate pays, and again those whose collection never started) and marks
/// them overdue, and mails the notices due.
#[derive(Debug, Clone)]
pub struct Metering {
    /// The database.
    pub db: db::Pool,
    /// `[products.*]`: the prices of the products with meters.
    pub products: Arc<Products>,
    /// What this instance counted.
    pub counters: Counters,
    /// `[billing] due_days`.
    pub due_days: u32,
    /// The mail server, when mail is on.
    pub mailer: Option<Arc<dyn Mailer>>,
    /// `server.base_url`, for the links of the mails.
    pub base_url: Url,
}

impl Metering {
    /// Writes what this instance counted since the last write; given back when it fails, for
    /// the next one.
    pub async fn flush(&self, now: i64) {
        let counts = self.counters.take();
        if counts.is_empty() {
            return;
        }
        // Counts of the minute that just ended belong to its hour.
        let hour = metering::hour_of(now - 30);
        if let Err(err) = metering::flush(&self.db, leases::instance(), hour, &counts).await {
            tracing::warn!(error = %err, "cannot write the counts of metered usage");
            self.counters.give_back(&counts);
        }
    }

    /// One pass: the flush, then the leased jobs if this instance holds them.
    pub async fn run_once(&self) {
        let now = db::unix_now();
        self.flush(now).await;
        if !crate::janitor::holds(&self.db, "metering", LEASE_SECS, now).await {
            return;
        }
        if let Err(err) =
            metering::sample_storage(&self.db, &self.products, metering::hour_of(now)).await
        {
            tracing::warn!(error = %err, "cannot sample the storage of metered accounts");
        }
        loop {
            match metering::charge(&self.db, &self.products, now, CHARGE_BATCH).await {
                Ok(charged) => {
                    for (user, product) in &charged.limited {
                        tracing::info!(user, product, "metered services fell to their free tier");
                    }
                    if i64::try_from(charged.accounts).unwrap_or(0) < CHARGE_BATCH {
                        break;
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "cannot charge metered usage");
                    break;
                }
            }
        }
        // A new month gives a capped account its cap again.
        match credits::lift_caps(&self.db, now).await {
            Ok(lifted) => {
                for (user, product) in &lifted {
                    tracing::info!(user, product, "a new month lifted a cap's limit");
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot lift the limits of caps"),
        }
        match bills::issue_due(&self.db, &self.products, self.due_days, now, PER_PASS).await {
            Ok(issued) => {
                if !issued.is_empty() {
                    tracing::info!(bills = issued.len(), "issued bills");
                }
                for bill in &issued {
                    self.collect(bill, now).await;
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot issue bills"),
        }
        // Bills whose collection never started, as a failure above leaves them.
        match bills::uncollected(&self.db, PER_PASS).await {
            Ok(uncollected) => {
                for bill in &uncollected {
                    self.collect(bill, now).await;
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot read the bills to collect"),
        }
        match bills::mark_overdue(&self.db, &self.products, now, PER_PASS).await {
            Ok(overdue) if !overdue.is_empty() => {
                tracing::info!(bills = overdue.len(), "bills overdue");
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(error = %err, "cannot mark bills overdue"),
        }
        self.notify(now).await;
    }

    /// Mails the notices of credits and bills that are due, and records them. Without mail,
    /// or for an account without an address, they are only recorded: the account sees its
    /// state on the billing page.
    async fn notify(&self, now: i64) {
        match credits::due_notices(&self.db, PER_PASS).await {
            Ok(due) => {
                for due in due {
                    let account = &due.account;
                    let balance = money(account.balance, &account.currency);
                    let cap = money(account.cap.unwrap_or(0), &account.currency);
                    let sent = self
                        .send(account.user_id, |username| {
                            mail::credits_notice(
                                &self.base_url,
                                username,
                                (&self.products, &account.product),
                                &due.notice,
                                &balance,
                                &cap,
                            )
                        })
                        .await;
                    if sent
                        && let Err(err) = credits::noticed(
                            &self.db,
                            account.user_id,
                            &account.product,
                            &due.notice,
                            now,
                        )
                        .await
                    {
                        tracing::warn!(error = %err, "cannot record a notice of credits");
                    }
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot read the notices of credits"),
        }
        match bills::due_notices(&self.db, now, PER_PASS).await {
            Ok(due) => {
                for (bill, notice) in due {
                    let amount = money(bill.amount, &bill.currency);
                    let collection = match notice {
                        bills::Notice::Issued => mandates::collection_of(&self.db, bill.id)
                            .await
                            .ok()
                            .flatten(),
                        _ => None,
                    };
                    let sent = self
                        .send(bill.user_id, |username| {
                            mail::bill_notice(
                                &self.base_url,
                                username,
                                &self.products,
                                &bill,
                                notice,
                                &amount,
                                |lang| collection_note(lang, collection.as_ref()),
                            )
                        })
                        .await;
                    if sent && let Err(err) = bills::noticed(&self.db, bill.id, notice, now).await {
                        tracing::warn!(error = %err, "cannot record a notice of a bill");
                    }
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot read the notices of bills"),
        }
    }

    /// Mails what `compose` makes of the username to account `user_id`, if it has an address
    /// and mail is on. Returns whether the notice is done: sent, or nobody to send it to; not
    /// when sending failed, for the next pass to try again.
    async fn send(&self, user_id: i64, compose: impl FnOnce(&str) -> Composed) -> bool {
        let addressee = match users::addressee(&self.db, user_id).await {
            Ok(addressee) => addressee,
            Err(err) => {
                tracing::warn!(error = %err, "cannot read the address of a notice");
                return false;
            }
        };
        let (Some(mailer), Some((username, Some(email)))) = (&self.mailer, addressee) else {
            return true;
        };
        let message = compose(&username);
        match mailer.send(&email, &message.subject, &message.text).await {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(user = %username, error = %err, "cannot mail a notice of metered usage");
                false
            }
        }
    }

    /// Collects issued `bill` through its account's mandate of bills (D42), where it has an
    /// active one signed before the bill was issued, in its currency: the renewal job charges
    /// it ([`crate::renewals`]). A bill above the mandate's cap, or of an account without one,
    /// waits for its account to pay it (`/account/billing`, the mini program).
    async fn collect(&self, bill: &bills::Bill, now: i64) {
        match mandates::collect_bill(&self.db, bill, now).await {
            Ok(Collected::Collecting(mandate)) => tracing::info!(
                bill = %bill.number,
                mandate = mandate.id,
                "a bill is collected through its mandate"
            ),
            Ok(Collected::OverCap(mandate)) => tracing::info!(
                bill = %bill.number,
                mandate = mandate.id,
                "a bill is above its mandate's cap; it is paid on its page"
            ),
            Ok(Collected::Paying) => tracing::info!(
                bill = %bill.number,
                "a bill is being paid on its page; it is collected only if that payment fails"
            ),
            Ok(Collected::NoMandate) => {}
            Err(err) => tracing::warn!(
                bill = %bill.number,
                error = %err,
                "cannot collect a bill through its mandate"
            ),
        }
    }

    /// Starts the background task, which runs until it is aborted, at the start of each minute.
    pub fn spawn(self) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                let into_minute = now.as_millis() % INTERVAL.as_millis();
                let wait = INTERVAL.as_millis() - into_minute + 500;
                tokio::time::sleep(Duration::from_millis(u64::try_from(wait).unwrap_or(1000)))
                    .await;
                self.run_once().await;
            }
        })
    }
}

/// What the notice of an issued bill adds about its collection through automatic payment
/// (D42), if it has one.
fn collection_note(lang: Lang, collection: Option<&(Collection, i64, String)>) -> Option<String> {
    let t = lang.t();
    match collection? {
        (Collection::Collecting, ..) => Some(t.mail_bill_collecting_note.to_owned()),
        (Collection::OverCap, cap, currency) => {
            Some(fill(t.mail_bill_over_cap_note, &[&money(*cap, currency)]))
        }
        _ => None,
    }
}
