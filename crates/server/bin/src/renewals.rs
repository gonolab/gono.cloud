//! Auto-renewal through payment channels (mandates, 委托代扣; D28, D36) and store purchases
//! (D6): the engine's side of the `mandates` and `receipts` exports of `wit/payment.wit`.
//! [`gono_server_core::mandates`] and [`gono_server_core::receipts`] keep what is decided here.
//!
//! - **Signing** ([`Engine::sign`]): the buyer chooses auto-renewal of a plan on the checkout
//!   page or in the mini program, through a channel whose `supports` says `mandates`. The first
//!   period is ordered and paid while signing (an order of the mandate), or, for a trial that
//!   needs a mandate (`trial_mandate`), nothing is paid and the trial starts once the channel
//!   reports the signature. The mandate's price is what the account pays for the plan without a
//!   coupon; the channel's `mandate-create` says what the buyer does next.
//! - **Reports** ([`Engine::mandate_report`]): a channel reports a mandate signed or cancelled,
//!   in a notification or the answer to `mandate-query`.
//! - **Renewing** ([`Renewer`]): every [`RENEW_INTERVAL`] the instance that holds the job's
//!   lease (`mandates`) looks at the due mandates: it asks the channel about unsigned ones, ends
//!   those not signed in time, places the order of the next period
//!   [`mandates::RENEW_LEAD_SECS`] before the time paid ends, tells the buyer through the
//!   channel where it needs a notice (`mandate-notice`), charges it from
//!   [`mandates::CHARGE_LEAD_SECS`] before the end (`mandate-charge`), and tries a failed
//!   charge again with backoff until the mandate ends. A higher price waits for the account's
//!   consent (a mail asks for it), and ends the mandate at the end of the time paid without it;
//!   the reminder before the end ([`reminder`]) checks the price first, so it never quotes an
//!   old one.
//!   Mandates cancelled here are cancelled at their channel, again until it worked.
//! - **Cancelling** ([`Engine::cancel_mandate`]): the account page and the mini program, at any
//!   time; the time paid stays.
//! - **Store purchases** ([`Engine::take_purchases`], [`receipts`]): what a device or the mini
//!   program sends to `/gono/v1/payments/<channel>/receipts` and what store notifications report.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use gono_server_core::{
    Error,
    audit::Actor,
    bills, credits, db,
    db::Pool,
    hooks,
    mandates::{
        self, EndReason, Followed, Mandate, MovedBack, NewMandate, Pays, Placed, PlacedBill,
        Signed, State as MandateState,
    },
    orders::{self, Kind, NewOrder, Order, Status},
    organizations::{self, HandedOver},
    products::{Length, Product, Products},
    quotes,
    receipts::{self, Applied},
    sales::Sale,
    trials, users,
    wechat::{self, Message},
};
use gono_server_plugins::{
    Plugins,
    payment_types::{
        Action, Client, Environment, Error as ChannelError, Failure, Mandate as ChannelMandate,
        MandateKind, MandateReport, MandateReportKind, MethodRequest, Money, Ownership, Payer,
        Period, PurchaseState, ReceiptRequest, ReportKind, RevocationReason, StorePurchase,
        Support,
    },
};
use tokio::task::JoinHandle;

use crate::{
    app::AppState,
    files::account::purchase::money,
    i18n::{Lang, Text, fill},
    mail::{self, Mailer},
    payments::{self, CheckoutError, Engine, Outcome, language},
};

/// Time between two passes of the [`Renewer`].
pub const RENEW_INTERVAL: Duration = Duration::from_secs(60);

/// The most mandates one pass looks at; the rest wait.
const RENEW_BATCH: i64 = 50;

/// How long an instance holds the [`Renewer`]'s job (`mandates`).
const RENEW_LEASE_SECS: i64 = RENEW_INTERVAL.as_secs() as i64 + 60;

/// When an unsigned mandate is asked about again, in seconds.
const QUERY_SECS: i64 = 10 * 60;

/// When a charge under way is looked at again, in seconds.
const CHARGE_WAIT_SECS: i64 = 30 * 60;

/// When a channel that failed to answer is asked again, in seconds.
const RETRY_SECS: i64 = 30 * 60;

/// When a channel that did not cancel a mandate is asked again, in seconds.
const CANCEL_RETRY_SECS: i64 = 3600;

/// When an active mandate of bills that has no bill to collect is looked at again, in seconds:
/// an issued bill wakes it at once.
const BILL_IDLE_SECS: i64 = 86_400;

/// When an account that waits for its deletion is looked at again, in seconds.
const LEAVING_SECS: i64 = 86_400;

/// The largest store receipt a device may send.
pub const MAX_RECEIPT_BYTES: usize = 64 * 1024;

/// The path devices and the mini program send store receipts to.
pub const RECEIPTS_PATH: &str = "/gono/v1/payments/{channel}/receipts";

/// What starting auto-renewal needs.
#[derive(Debug, Clone)]
pub struct Sign<'a> {
    /// The buyer's account.
    pub user_id: i64,
    pub product: &'a str,
    /// The plan each period buys: for a trial, the plan it converts to.
    pub plan: &'a str,
    pub currency: &'a str,
    /// A coupon for the first period only.
    pub coupon: Option<&'a str>,
    /// The channel (`[payments.<id>]`), which signs mandates.
    pub channel: &'a str,
    /// The channel's method the buyer chose for the first payment, if any.
    pub method: Option<&'a str>,
    /// The trial plan (`trial_mandate`) that signing starts, instead of a first payment.
    pub trial: Option<&'a str>,
    pub client: Client,
    pub ip: IpAddr,
    /// The buyer's WeChat openid, in the mini program.
    pub openid: Option<&'a str>,
    pub lang: Lang,
}

/// A signing under way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signing {
    /// The mandate, pending until the channel reports it signed.
    pub mandate: Mandate,
    /// The order of its first period, pending, unless it signs for a trial.
    pub order: Option<Order>,
    /// What the buyer does next.
    pub action: Action,
}

/// What starting automatic payment of bills needs (D42).
#[derive(Debug, Clone)]
pub struct SignBills<'a> {
    /// The account whose bills it pays: the signer's own, or the holder of the organization it
    /// pays for.
    pub user_id: i64,
    /// The metered product whose bills it pays (D45): each has its own.
    pub product: &'a str,
    /// The most one bill may come to, in the currency of the account's bills of the product:
    /// at most its postpaid cap for the product, which it is when `None`. Bills above it are
    /// paid on their page.
    pub cap: Option<i64>,
    /// The channel (`[payments.<id>]`), which signs mandates of bills.
    pub channel: &'a str,
    pub client: Client,
    pub ip: IpAddr,
    /// The signer's WeChat openid, in the mini program.
    pub openid: Option<&'a str>,
    pub lang: Lang,
}

/// Why auto-renewal did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignError {
    /// As a checkout fails: refused, no such channel, the channel refused or failed.
    Checkout(CheckoutError),
    /// The account renews the product automatically already.
    Renewing,
    /// The first period costs nothing (a coupon): buy it once instead.
    FreeFirst,
    /// No such trial with auto-renewal.
    NoTrial,
    /// The account had its trial of the product.
    TrialUsed,
    /// Bills are paid automatically only by a postpaid account (D42).
    NotPostpaid,
    /// The cap of automatic payment of bills is missing, not positive or above the account's
    /// postpaid cap.
    Cap,
}

impl SignError {
    /// The code APIs answer with.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Checkout(CheckoutError::Refused(refusal)) => refusal.as_str(),
            Self::Checkout(CheckoutError::Plugin(_)) => "refused",
            Self::Checkout(CheckoutError::NotFree) => "not_free",
            Self::Checkout(CheckoutError::NoMethod) => "no_method",
            Self::Checkout(CheckoutError::Channel(_)) => "channel_refused",
            Self::Checkout(CheckoutError::Unavailable) => "channel_unavailable",
            Self::Renewing => "renewing",
            Self::FreeFirst => "free_first",
            Self::NoTrial => "no_trial",
            Self::TrialUsed => "trial_used",
            Self::NotPostpaid => "not_postpaid",
            Self::Cap => "cap",
        }
    }
}

/// What a channel's refusal or failure to start signing mandate `mandate` makes of the
/// checkout (logged).
fn sign_failure(channel: &str, mandate: i64, err: ChannelError) -> CheckoutError {
    match err {
        ChannelError::Refused(refusal) => CheckoutError::Channel(refusal.message),
        ChannelError::Unsupported => CheckoutError::NoMethod,
        err @ (ChannelError::Failed(_) | ChannelError::Other(_)) => {
            tracing::warn!(
                channel,
                mandate,
                error = %err,
                "a payment channel failed to start signing a mandate"
            );
            CheckoutError::Unavailable
        }
    }
}

/// What the engine takes of a store purchase's state and ownership.
struct Held<'a> {
    state: receipts::State<'a>,
    family_shared: bool,
}

/// How the engine holds `purchase` of `channel`: `None` (logged) for a purchase of the store's
/// sandbox when `[payments.<id>] sandbox` is off, and for a state, ownership or environment of
/// a later server.
fn held<'a>(channel: &str, purchase: &'a StorePurchase, sandbox: bool) -> Option<Held<'a>> {
    let unknown = |what: &str, name: &str| {
        tracing::warn!(
            channel,
            sku = purchase.sku,
            what,
            name,
            "a store purchase says what this server does not know; it is not taken"
        );
    };
    match &purchase.environment {
        Environment::Production => {}
        Environment::Sandbox if sandbox => {}
        Environment::Sandbox => {
            tracing::warn!(
                channel,
                sku = purchase.sku,
                "a purchase of the store's sandbox is not taken: `sandbox` is off for the channel"
            );
            return None;
        }
        Environment::Other(other) => {
            unknown("environment", &other.name);
            return None;
        }
    }
    let family_shared = match &purchase.ownership {
        Ownership::Purchased => false,
        Ownership::FamilyShared => true,
        Ownership::Other(other) => {
            unknown("ownership", &other.name);
            return None;
        }
    };
    let state = match &purchase.state {
        PurchaseState::Active => receipts::State::Active,
        PurchaseState::Reinstated => receipts::State::Reinstated,
        PurchaseState::Revoked(revocation) => receipts::State::Revoked {
            at: revocation.at,
            reason: match &revocation.reason {
                RevocationReason::Refunded => "refunded",
                RevocationReason::Chargeback => "chargeback",
                RevocationReason::SharingEnded => "sharing-ended",
                RevocationReason::Other(other) => &other.name,
            },
            // A partial refund in the purchase's currency, less than all of it.
            partial: revocation
                .amount
                .as_ref()
                .filter(|money| {
                    money.currency == purchase.amount.currency
                        && money.amount < purchase.amount.amount
                })
                .map(|money| money.amount),
        },
        PurchaseState::Other(other) => {
            unknown("state", &other.name);
            return None;
        }
    };
    Some(Held {
        state,
        family_shared,
    })
}

/// How long to wait before asking a channel again after `err`: its `retry-after`, at least
/// [`RETRY_SECS`], at most a day.
fn retry_secs(err: &ChannelError) -> i64 {
    match err {
        ChannelError::Failed(Failure {
            retry_after: Some(seconds),
            ..
        }) => i64::from(*seconds).clamp(RETRY_SECS, 86_400),
        _ => RETRY_SECS,
    }
}

/// `anchor` plus one `period`.
fn after_period(anchor: i64, period: &Period) -> i64 {
    match period {
        Period::Months(months) => gono_server_core::entitlements::add_months(anchor, *months),
        Period::Days(days) => anchor + i64::from(*days) * 86_400,
        Period::Other(_) => anchor,
    }
}

/// Why an end reason is told in a mail.
fn end_words(reason: EndReason) -> fn(&Text) -> &'static str {
    match reason {
        EndReason::ChargeFailed => |t| t.renew_end_charge_failed,
        EndReason::PriceNotAccepted => |t| t.renew_end_price,
        EndReason::NotSold => |t| t.renew_end_not_sold,
        EndReason::Admin => |t| t.renew_end_admin,
        _ => |t| t.renew_end_other,
    }
}

/// Why the end of automatic payment of bills is told in a mail.
fn bill_end_words(reason: EndReason) -> fn(&Text) -> &'static str {
    match reason {
        EndReason::ChargeFailed => |t| t.autopay_end_failed,
        EndReason::Admin => |t| t.renew_end_admin,
        _ => |t| t.renew_end_other,
    }
}

/// Whether the end of a signed mandate for `reason` is told to its account (a mail and the
/// mini program's message): not when the account cancelled it, was deleted, or the mandate
/// never started.
pub fn end_is_told(reason: EndReason) -> bool {
    matches!(
        reason,
        EndReason::ChargeFailed
            | EndReason::PriceNotAccepted
            | EndReason::NotSold
            | EndReason::Channel
            | EndReason::Admin
    )
}

impl Engine {
    /// The channels of `sale` that charge `currency` and sign mandates, in the sale's order. A
    /// channel whose plugin fails offers none (logged).
    pub async fn mandate_channels(&self, sale: &Sale, currency: &str) -> Vec<String> {
        self.channels_that(sale, currency, |support| support.mandates)
            .await
    }

    /// The channels of `sale` that charge `currency` and sign mandates of bills, which charge
    /// a different amount each time (D42), in the sale's order.
    pub async fn bill_channels(&self, sale: &Sale, currency: &str) -> Vec<String> {
        self.channels_that(sale, currency, |support| support.mandates && support.bills)
            .await
    }

    async fn channels_that(
        &self,
        sale: &Sale,
        currency: &str,
        wanted: impl Fn(&Support) -> bool,
    ) -> Vec<String> {
        let set = self.plugins.current();
        let mut found = Vec::new();
        for channel in &sale.channels {
            if !set.charges(channel, currency) {
                continue;
            }
            let Some(plugin) = set.payments.get(channel) else {
                continue;
            };
            match plugin.supports().await {
                Ok(support) if wanted(&support) => found.push(channel.clone()),
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(channel, error = %err, "a payment channel cannot say what it supports");
                }
            }
        }
        found
    }

    /// `mandate` as a channel sees it, described in `lang`, its periods starting at the end
    /// of the time paid now ([`mandates::renews_from`]); of bills, at the start of the next
    /// month in the sale's time zone.
    pub async fn wire_mandate(
        &self,
        mandate: &Mandate,
        lang: Lang,
    ) -> Result<ChannelMandate, Error> {
        let now = db::unix_now();
        let anchor = match mandate.pays {
            Pays::Plan => mandates::renews_from(&self.db, &self.products, mandate, now).await?,
            Pays::Bills => {
                let offset = self
                    .products
                    .find(&mandate.product)
                    .map_or(0, gono_server_core::metering::offset_of);
                gono_server_core::metering::month_of(now, offset).1
            }
        };
        Ok(self.wire_mandate_at(mandate, lang, anchor))
    }

    /// `mandate` as a channel sees it, described in `lang`, its periods starting at `anchor`.
    fn wire_mandate_at(&self, mandate: &Mandate, lang: Lang, anchor: i64) -> ChannelMandate {
        ChannelMandate {
            id: mandate.id,
            number: mandate.number.clone(),
            account: mandate.user_id,
            product: mandate.product.clone(),
            plan: mandate.plan.clone(),
            description: match mandate.pays {
                Pays::Plan => payments::describe_item(
                    &self.products,
                    &mandate.product,
                    Kind::Plan,
                    &mandate.plan,
                    1,
                    lang,
                ),
                Pays::Bills => fill(
                    lang.t().autopay_description,
                    &[&self.products.name(&mandate.product, lang == Lang::Zh)],
                ),
            },
            price: Money {
                amount: mandate.price,
                currency: mandate.currency.clone(),
            },
            channel_ref: mandate.channel_ref.clone(),
            kind: match mandate.pays {
                Pays::Plan => MandateKind::Renewal,
                Pays::Bills => MandateKind::Bills,
            },
            anchor,
            extra: String::new(),
            // The plan's length; bills come monthly.
            period: match (
                mandate.pays,
                self.products.plan(&mandate.product, &mandate.plan),
            ) {
                (Pays::Plan, Some((_, plan))) => match plan.length() {
                    Length::Months(months) => Period::Months(months),
                    Length::Days(days) => Period::Days(days),
                },
                _ => Period::Months(1),
            },
        }
    }

    /// Where the channel sends the buyer back to after signing without a first payment, to
    /// the page that then asks the channel: the product's purchase page, or the organization
    /// tab for an organization's (`holder`); for a mandate of bills, the page that asks and
    /// goes on to its tab.
    pub fn mandate_return_url(&self, mandate: &Mandate, holder: bool) -> String {
        let base = self.base_url.as_str().trim_end_matches('/');
        match (mandate.pays, holder) {
            (Pays::Plan, false) => format!(
                "{base}/account/purchase/{}?renewal={}",
                mandate.product, mandate.id
            ),
            (Pays::Plan, true) => format!("{base}/account/organization?renewal={}", mandate.id),
            (Pays::Bills, _) => format!("{base}/account/billing/autopay/{}", mandate.id),
        }
    }

    /// The name of `channel` for people: see [`channel_label`].
    pub async fn channel_label(&self, channel: &str, lang: Lang) -> String {
        channel_label(&self.plugins, channel, lang).await
    }

    /// Starts auto-renewal (see the module's documentation).
    pub async fn sign(&self, sign: &Sign<'_>) -> Result<Result<Signing, SignError>, Error> {
        let refused = |refusal| Ok(Err(SignError::Checkout(CheckoutError::Refused(refusal))));
        let Some(product) = self.products.find(sign.product) else {
            return refused(quotes::Refusal::NotOnSale);
        };
        let Some(sale) = &product.sale else {
            return refused(quotes::Refusal::NotOnSale);
        };
        let offered = self.mandate_channels(sale, sign.currency).await;
        let Some(plugin) = offered
            .iter()
            .any(|channel| channel == sign.channel)
            .then(|| self.plugins.payment(sign.channel))
            .flatten()
        else {
            return Ok(Err(SignError::Checkout(CheckoutError::NoMethod)));
        };
        let now = db::unix_now();
        if mandates::current(&self.db, sign.user_id, sign.product)
            .await?
            .is_some()
        {
            return Ok(Err(SignError::Renewing));
        }
        if let Some(trial) = sign.trial {
            if !trials::offered_with_mandate(product)
                .any(|(plan, converts)| plan.id == trial && converts.id == sign.plan)
                || !trials::may_try(&self.db, product, sign.user_id).await?
            {
                return Ok(Err(SignError::NoTrial));
            }
            if trials::used(&self.db, sign.user_id, sign.product)
                .await?
                .is_some()
            {
                return Ok(Err(SignError::TrialUsed));
            }
            let (organization, acting) = hooks::buyer_of(&self.db, sign.user_id).await?;
            let purchase = hooks::Purchase {
                user_id: sign.user_id,
                kind: hooks::OrderKind::Plan,
                plan: trial.to_owned(),
                tier: product
                    .plan(trial)
                    .map(|plan| plan.tier.clone())
                    .unwrap_or_default(),
                quantity: 1,
                channel: sign.channel.to_owned(),
                amount: 0,
                currency: String::new(),
                client: payments::hook_client(&sign.client),
                organization,
                acting,
                auto_renew: true,
                coupon: None,
                language: language(sign.lang).to_owned(),
            };
            if let Err(refusal) = hooks::may_buy(&self.products, sign.product, &purchase).await? {
                return Ok(Err(SignError::Checkout(CheckoutError::Plugin(refusal))));
            }
        }
        let Some(price) = mandates::renewal_price(
            &self.db,
            &self.products,
            sign.user_id,
            sign.product,
            sign.plan,
            sign.currency,
            now,
        )
        .await?
        else {
            return refused(quotes::Refusal::NotSold);
        };
        let first = match sign.trial {
            Some(_) => None,
            None => {
                let new = NewOrder {
                    user_id: sign.user_id,
                    product: sign.product,
                    kind: Kind::Plan,
                    plan: sign.plan,
                    quantity: 1,
                    currency: sign.currency,
                    coupon: sign.coupon,
                    channel: sign.channel,
                };
                let asking = hooks::Asking {
                    client: payments::hook_client(&sign.client),
                    language: language(sign.lang).to_owned(),
                    auto_renew: true,
                };
                match orders::create_checked(&self.db, &self.products, &new, asking, now).await? {
                    Ok(order) => Some(order),
                    Err(orders::Refused::Quote(refusal)) => return refused(refusal),
                    Err(orders::Refused::Plugin(refusal)) => {
                        return Ok(Err(SignError::Checkout(CheckoutError::Plugin(refusal))));
                    }
                }
            }
        };
        if let Some(order) = first.as_ref().filter(|order| order.amount == 0) {
            orders::close(&self.db, order.id, now).await?;
            return Ok(Err(SignError::FreeFirst));
        }
        let new = NewMandate {
            user_id: sign.user_id,
            product: sign.product,
            plan: sign.plan,
            currency: sign.currency,
            price,
            channel: sign.channel,
            method: sign.method,
            trial: sign.trial,
            pays: Pays::Plan,
        };
        let mandate = match mandates::create(&self.db, &new, now).await? {
            Ok(mandate) => mandate,
            Err(refusal) => {
                if let Some(order) = &first {
                    orders::close(&self.db, order.id, now).await?;
                }
                return Ok(Err(match refusal {
                    mandates::Refusal::Renewing => SignError::Renewing,
                    mandates::Refusal::Price => {
                        SignError::Checkout(CheckoutError::Refused(quotes::Refusal::NotSold))
                    }
                }));
            }
        };
        if let Some(order) = &first {
            mandates::set_first_order(&self.db, mandate.id, order.id).await?;
        }
        let payer = Payer {
            client: sign.client.clone(),
            ip: sign.ip.to_string(),
            platform_id: sign.openid.map(str::to_owned),
            language: language(sign.lang).to_owned(),
            extra: String::new(),
        };
        let first_wire = match &first {
            Some(order) => Some(self.wire(order, sign.lang).await?),
            None => None,
        };
        let mut wired = self.wire_mandate(&mandate, sign.lang).await?;
        if first.is_some() {
            // Its periods start after the one the first payment pays.
            wired.anchor = after_period(wired.anchor, &wired.period);
        }
        let return_url = match &first {
            Some(order) => self.return_url(order),
            None => {
                let holder = organizations::of_holder(&self.db, sign.user_id)
                    .await?
                    .is_some();
                self.mandate_return_url(&mandate, holder)
            }
        };
        let started = plugin
            .mandate_create(
                &wired,
                first_wire.as_ref(),
                sign.method,
                &return_url,
                &payer,
            )
            .await;
        let failure = match started {
            Ok(Ok(action)) => {
                let usable = match &first {
                    Some(order) => {
                        self.started(order, sign.method.unwrap_or("mandate"), &action)
                            .await?
                    }
                    None => payments::usable(&action),
                };
                if usable {
                    let order = match first {
                        Some(order) => {
                            Some(orders::get(&self.db, order.id).await?.unwrap_or(order))
                        }
                        None => None,
                    };
                    let mandate = mandates::get(&self.db, mandate.id)
                        .await?
                        .unwrap_or(mandate);
                    return Ok(Ok(Signing {
                        mandate,
                        order,
                        action,
                    }));
                }
                CheckoutError::Unavailable
            }
            Ok(Err(err)) => sign_failure(sign.channel, mandate.id, err),
            Err(err) => {
                tracing::warn!(channel = sign.channel, mandate = mandate.id, error = %err, "a payment channel failed to start signing a mandate");
                CheckoutError::Unavailable
            }
        };
        let now = db::unix_now();
        mandates::end(
            &self.db,
            &self.products,
            mandate.id,
            EndReason::Unsigned,
            Actor::Server,
            None,
            now,
        )
        .await?;
        if let Some(order) = first {
            orders::close(&self.db, order.id, now).await?;
        }
        Ok(Err(SignError::Checkout(failure)))
    }

    /// Starts automatic payment of the bills of a metered product of an account postpaid for
    /// it (D42): a mandate of bills, whose price is the cap, signed through a channel of the
    /// product's sale that charges a different amount each time ([`Self::bill_channels`]).
    /// Nothing is paid while signing; each bill of the product issued after the channel reports
    /// it signed is charged through it, if it is not above the cap.
    pub async fn sign_bills(
        &self,
        sign: &SignBills<'_>,
    ) -> Result<Result<Signing, SignError>, Error> {
        let refused = |refusal| Ok(Err(SignError::Checkout(CheckoutError::Refused(refusal))));
        let Some(product) = self
            .products
            .metered()
            .find(|product| product.slug == sign.product)
        else {
            return refused(quotes::Refusal::NotOnSale);
        };
        let Some(sale) = &product.sale else {
            return refused(quotes::Refusal::NotOnSale);
        };
        let Some(account) = credits::get(&self.db, sign.user_id, &product.slug)
            .await?
            .filter(|account| account.postpaid)
        else {
            return Ok(Err(SignError::NotPostpaid));
        };
        let cap = match (sign.cap, account.cap) {
            (Some(cap), Some(limit)) if cap > 0 && cap <= limit => cap,
            (Some(cap), None) if cap > 0 => cap,
            (None, Some(limit)) if limit > 0 => limit,
            _ => return Ok(Err(SignError::Cap)),
        };
        let offered = self.bill_channels(sale, &account.currency).await;
        let Some(plugin) = offered
            .iter()
            .any(|channel| channel == sign.channel)
            .then(|| self.plugins.payment(sign.channel))
            .flatten()
        else {
            return Ok(Err(SignError::Checkout(CheckoutError::NoMethod)));
        };
        let now = db::unix_now();
        let new = NewMandate {
            user_id: sign.user_id,
            product: &product.slug,
            pays: Pays::Bills,
            plan: mandates::BILLS_PLAN,
            currency: &account.currency,
            price: cap,
            channel: sign.channel,
            method: None,
            trial: None,
        };
        let mandate = match mandates::create(&self.db, &new, now).await? {
            Ok(mandate) => mandate,
            Err(mandates::Refusal::Renewing) => return Ok(Err(SignError::Renewing)),
            Err(mandates::Refusal::Price) => return Ok(Err(SignError::Cap)),
        };
        let payer = Payer {
            client: sign.client.clone(),
            ip: sign.ip.to_string(),
            platform_id: sign.openid.map(str::to_owned),
            language: language(sign.lang).to_owned(),
            extra: String::new(),
        };
        let holder = organizations::of_holder(&self.db, sign.user_id)
            .await?
            .is_some();
        let started = plugin
            .mandate_create(
                &self.wire_mandate(&mandate, sign.lang).await?,
                None,
                None,
                &self.mandate_return_url(&mandate, holder),
                &payer,
            )
            .await;
        let failure = match started {
            Ok(Ok(action)) if payments::usable(&action) => {
                let mandate = mandates::get(&self.db, mandate.id)
                    .await?
                    .unwrap_or(mandate);
                return Ok(Ok(Signing {
                    mandate,
                    order: None,
                    action,
                }));
            }
            Ok(Ok(_)) => CheckoutError::Unavailable,
            Ok(Err(err)) => sign_failure(sign.channel, mandate.id, err),
            Err(err) => {
                tracing::warn!(channel = sign.channel, mandate = mandate.id, error = %err, "a payment channel failed to start signing a mandate");
                CheckoutError::Unavailable
            }
        };
        mandates::end(
            &self.db,
            &self.products,
            mandate.id,
            EndReason::Unsigned,
            Actor::Server,
            None,
            db::unix_now(),
        )
        .await?;
        Ok(Err(SignError::Checkout(failure)))
    }

    /// Acts on `report` of `channel` about a mandate: signed (a trial it asked for starts) or
    /// cancelled at the channel.
    pub async fn mandate_report(
        &self,
        channel: &str,
        report: &MandateReport,
        client_ip: Option<IpAddr>,
    ) -> Result<(), Error> {
        let Some(mandate) = mandates::by_number(&self.db, &report.mandate).await? else {
            tracing::warn!(
                channel,
                mandate = report.mandate,
                "a payment channel reports a mandate this server does not have"
            );
            return Ok(());
        };
        if mandate.channel != channel {
            tracing::warn!(
                channel,
                mandate = mandate.id,
                "a payment channel reports another channel's mandate"
            );
            return Ok(());
        }
        let now = db::unix_now();
        match &report.kind {
            MandateReportKind::Signed => {
                let Some(reference) = report
                    .channel_ref
                    .as_deref()
                    .filter(|reference| !reference.is_empty() && reference.len() <= 128)
                else {
                    tracing::warn!(
                        channel,
                        mandate = mandate.id,
                        "a payment channel reports a mandate signed without its ID"
                    );
                    return Ok(());
                };
                match mandates::signed(&self.db, mandate.id, reference, now).await? {
                    Signed::Active(mandate) => {
                        tracing::info!(channel, mandate = mandate.id, "mandate signed");
                        if let Some(trial) = &mandate.trial
                            && let Err(refusal) = trials::start_signed(
                                &self.db,
                                &self.products,
                                mandate.user_id,
                                &mandate.product,
                                trial,
                                &mandate.number,
                                now,
                            )
                            .await?
                        {
                            tracing::warn!(
                                mandate = mandate.id,
                                refusal = refusal.as_str(),
                                "the trial of a signed mandate cannot start; the mandate ends"
                            );
                            self.cancel_mandate(
                                &mandate,
                                EndReason::TrialUsed,
                                Actor::Server,
                                None,
                            )
                            .await?;
                        }
                    }
                    Signed::Over(mandate) => {
                        tracing::info!(
                            channel,
                            mandate = mandate.id,
                            "a mandate was signed after it ended; it is cancelled at the channel"
                        );
                        self.cancel_at_channel(&mandate).await?;
                    }
                    Signed::Already => {}
                    Signed::Taken => tracing::warn!(
                        channel,
                        mandate = mandate.id,
                        "a payment channel reports a mandate signed with another one's ID"
                    ),
                }
            }
            MandateReportKind::Cancelled => {
                if mandate.state.is_live() {
                    let ended = mandates::end(
                        &self.db,
                        &self.products,
                        mandate.id,
                        EndReason::Channel,
                        Actor::Server,
                        client_ip,
                        now,
                    )
                    .await?;
                    tracing::info!(
                        channel,
                        mandate = mandate.id,
                        "a mandate was cancelled at the payment channel"
                    );
                    if let Some(ended) = ended
                        && ended.signed_at.is_some()
                    {
                        self.tell_ended(&ended).await;
                    }
                } else if mandate.cancel_at.is_some() {
                    mandates::cancel_at(&self.db, mandate.id, None).await?;
                }
            }
            // Kept: its charges fail meanwhile, and the channel reports it signed or cancelled.
            MandateReportKind::Suspended => tracing::warn!(
                channel,
                mandate = mandate.id,
                "a payment channel suspended a mandate; it charges nothing until resumed"
            ),
            MandateReportKind::Other(other) => tracing::warn!(
                channel,
                mandate = mandate.id,
                report = other.name,
                "a payment channel reports what this server does not know of a mandate; ignored"
            ),
        }
        Ok(())
    }

    /// Asks the channel of pending `mandate` whether it was signed and acts on the answer:
    /// the buyer's "I have signed", and the renewal job. The mandate afterwards.
    pub async fn check_mandate(&self, mandate: &Mandate) -> Result<Mandate, Error> {
        if mandate.state != MandateState::Pending {
            return Ok(mandate.clone());
        }
        let Some(plugin) = self.plugins.payment(&mandate.channel) else {
            return Ok(mandate.clone());
        };
        match plugin
            .mandate_query(&self.wire_mandate(mandate, Lang::En).await?)
            .await
        {
            Ok(Ok(Some(report))) if report.mandate == mandate.number => {
                self.mandate_report(&mandate.channel, &report, None).await?;
            }
            Ok(Ok(Some(_))) => tracing::warn!(
                channel = mandate.channel,
                mandate = mandate.id,
                "a payment channel answered a query about another mandate"
            ),
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                tracing::debug!(channel = mandate.channel, mandate = mandate.id, error = %err, "a payment channel cannot say where a mandate stands");
            }
            Err(err) => {
                tracing::warn!(channel = mandate.channel, mandate = mandate.id, error = %err, "a payment channel cannot say where a mandate stands");
            }
        }
        Ok(mandates::get(&self.db, mandate.id)
            .await?
            .unwrap_or_else(|| mandate.clone()))
    }

    /// Ends live `mandate` for `reason` and cancels it at its channel at once (again later if
    /// the channel fails). The mandate afterwards, or `None` if it was not live.
    pub async fn cancel_mandate(
        &self,
        mandate: &Mandate,
        reason: EndReason,
        actor: Actor,
        client_ip: Option<IpAddr>,
    ) -> Result<Option<Mandate>, Error> {
        let ended = mandates::end(
            &self.db,
            &self.products,
            mandate.id,
            reason,
            actor,
            client_ip,
            db::unix_now(),
        )
        .await?;
        if let Some(ended) = &ended
            && ended.cancel_at.is_some()
        {
            self.cancel_at_channel(ended).await?;
        }
        Ok(match &ended {
            Some(ended) => mandates::get(&self.db, ended.id)
                .await?
                .or(Some(ended.clone())),
            None => None,
        })
    }

    /// Asks the channel to cancel `mandate`; when it fails, it is asked again later
    /// (`cancel_at`). Whether the channel cancelled it.
    async fn cancel_at_channel(&self, mandate: &Mandate) -> Result<bool, Error> {
        let now = db::unix_now();
        let Some(plugin) = self.plugins.payment(&mandate.channel) else {
            tracing::error!(
                channel = mandate.channel,
                mandate = mandate.id,
                "a mandate's channel is gone; cancel it at the channel by hand"
            );
            mandates::cancel_at(&self.db, mandate.id, Some(now + 86_400)).await?;
            return Ok(false);
        };
        match plugin
            .mandate_cancel(&self.wire_mandate(mandate, Lang::En).await?)
            .await
        {
            Ok(Ok(())) => {
                mandates::cancel_at(&self.db, mandate.id, None).await?;
                tracing::info!(
                    channel = mandate.channel,
                    mandate = mandate.id,
                    "mandate cancelled at the payment channel"
                );
                Ok(true)
            }
            Ok(Err(ChannelError::Unsupported)) => {
                tracing::error!(
                    channel = mandate.channel,
                    mandate = mandate.id,
                    "a payment channel cannot cancel mandates; cancel it at the channel by hand"
                );
                mandates::cancel_at(&self.db, mandate.id, None).await?;
                Ok(false)
            }
            Ok(Err(err)) => {
                tracing::warn!(channel = mandate.channel, mandate = mandate.id, error = %err, "a payment channel did not cancel a mandate; asking again later");
                mandates::cancel_at(&self.db, mandate.id, Some(now + CANCEL_RETRY_SECS)).await?;
                Ok(false)
            }
            Err(err) => {
                tracing::warn!(channel = mandate.channel, mandate = mandate.id, error = %err, "a payment channel did not cancel a mandate; asking again later");
                mandates::cancel_at(&self.db, mandate.id, Some(now + CANCEL_RETRY_SECS)).await?;
                Ok(false)
            }
        }
    }

    /// Takes the store purchases `purchases` of `channel`: of account `user_id` (a receipt it
    /// sent) or, without one, of whoever started their subscriptions (a notification).
    pub async fn take_purchases(
        &self,
        channel: &str,
        user_id: Option<i64>,
        purchases: &[StorePurchase],
        client_ip: Option<IpAddr>,
    ) -> Result<Vec<Applied>, Error> {
        let skus = self
            .plugins
            .current()
            .skus
            .get(channel)
            .cloned()
            .unwrap_or_default();
        let now = db::unix_now();
        let mut applied = Vec::with_capacity(purchases.len());
        let sandbox = self.plugins.current().sandbox.contains(channel);
        for purchase in purchases {
            let Some(held) = held(channel, purchase, sandbox) else {
                applied.push(Applied::Unsupported);
                continue;
            };
            let taken = receipts::apply(
                &self.db,
                &self.products,
                channel,
                &skus,
                user_id,
                &receipts::Purchase {
                    sku: &purchase.sku,
                    channel_ref: &purchase.channel_ref,
                    original_ref: purchase.original_ref.as_deref(),
                    amount: purchase.amount.amount,
                    currency: &purchase.amount.currency,
                    at: purchase.at,
                    quantity: i64::from(purchase.quantity),
                    expires: purchase.expires,
                    state: held.state,
                    family_shared: held.family_shared,
                    account: purchase.account,
                },
                client_ip,
                now,
            )
            .await?;
            match &taken {
                Applied::Granted(_, order) => {
                    tracing::info!(channel, order = order.id, "store purchase granted");
                }
                Applied::Revoked(receipt) => {
                    tracing::info!(channel, receipt = receipt.id, "store purchase revoked");
                }
                Applied::Known(_) => {}
                other => tracing::warn!(
                    channel,
                    sku = purchase.sku,
                    outcome = other.as_str(),
                    "a store purchase was not taken"
                ),
            }
            applied.push(taken);
        }
        Ok(applied)
    }

    /// Notes that paid `order` paid the next period of its mandate, if it did.
    pub(crate) async fn renewal_paid(&self, order: &Order) -> Result<(), Error> {
        if let Some(mandate) = order.mandate_id {
            self.renewed(mandate, order, db::unix_now()).await?;
        }
        Ok(())
    }

    /// Notes that renewal `order` of mandate `mandate_id` is paid ([`mandates::renewed`]) and,
    /// the first time, tells the mini program of the account that subscribed to it.
    async fn renewed(&self, mandate_id: i64, order: &Order, now: i64) -> Result<(), Error> {
        if !mandates::renewed(&self.db, mandate_id, order.id, now).await? {
            return Ok(());
        }
        if let Some(mandate) = mandates::get(&self.db, mandate_id)
            .await?
            .filter(|mandate| mandate.pays == Pays::Plan)
        {
            let until = mandates::renews_from(&self.db, &self.products, &mandate, now).await?;
            self.tell_mini_program(
                &mandate,
                Message::RenewalCharged,
                serde_json::json!({
                    "amount": order.amount,
                    "currency": order.currency,
                    "until": until,
                }),
                now,
            )
            .await;
        }
        Ok(())
    }

    /// Tells the account (an organization's payer) that a paid upgrade moved its auto-renewal
    /// to the higher plan (D50): a mail, and the mini program's message of a price to accept
    /// when the new plan's is higher, else of the plan it renews now; an end
    /// ([`Followed::Ended`]) as any end. Failures are logged.
    pub(crate) async fn tell_followed(&self, followed: &Followed) {
        let mandate = followed.mandate();
        tracing::info!(
            mandate = mandate.id,
            from = followed.from(),
            plan = %mandate.plan,
            "a mandate followed an upgrade"
        );
        if let Followed::Ended { mandate, .. } = followed {
            self.tell_ended(mandate).await;
            return;
        }
        let now = db::unix_now();
        if let Some((mailer, to, parts)) = self.renewal_mail(mandate, now).await {
            let name = |lang: Lang, id: &str| {
                self.products.plan(&mandate.product, id).map_or_else(
                    || id.to_owned(),
                    |(_, plan)| crate::files::account::products::plan_name(lang.t(), lang, plan),
                )
            };
            let price = money(mandate.price, &mandate.currency);
            let new_price = mandate
                .new_price
                .map(|price| money(price, &mandate.currency));
            let message = parts.renewal().upgraded(
                |lang| (name(lang, followed.from()), name(lang, &mandate.plan)),
                &price,
                new_price.as_deref(),
            );
            mail::send_later(&mailer, to, message, "a mandate that followed an upgrade");
        }
        if let Some(new_price) = mandate.new_price {
            let until = mandates::renews_from(&self.db, &self.products, mandate, now)
                .await
                .unwrap_or(now);
            self.tell_mini_program(
                mandate,
                Message::RenewalPrice,
                serde_json::json!({
                    "amount": mandate.price,
                    "new_amount": new_price,
                    "until": until,
                }),
                now,
            )
            .await;
        } else {
            self.tell_plan_changed(mandate, now).await;
        }
    }

    /// Queues the mini program's message that `mandate` renews another plan now, at its price
    /// (`renewal_changed`): after an upgrade moved it without a price to accept, or a refund of
    /// the upgrade moved it back. Nothing for a mandate never signed, which renews nothing yet.
    async fn tell_plan_changed(&self, mandate: &Mandate, now: i64) {
        if mandate.signed_at.is_none() {
            return;
        }
        let zh = Lang::Zh;
        let plan = self
            .products
            .plan(&mandate.product, &mandate.plan)
            .map_or_else(
                || mandate.plan.clone(),
                |(_, plan)| crate::files::account::products::plan_name(zh.t(), zh, plan),
            );
        let until = mandates::renews_from(&self.db, &self.products, mandate, now)
            .await
            .unwrap_or(now);
        self.tell_mini_program(
            mandate,
            Message::RenewalChanged,
            serde_json::json!({ "plan": plan, "amount": mandate.price, "until": until }),
            now,
        )
        .await;
    }

    /// Tells the account (an organization's payer) that a full refund of the upgrade moved its
    /// auto-renewal back to the plan before (D50), by mail and with the mini program's message
    /// of the plan it renews now. Failures are logged.
    pub(crate) async fn tell_moved_back(&self, moved: &MovedBack) {
        let mandate = &moved.mandate;
        tracing::info!(
            mandate = mandate.id,
            from = moved.from,
            plan = %mandate.plan,
            "a mandate moved back from a refunded upgrade"
        );
        let now = db::unix_now();
        self.tell_plan_changed(mandate, now).await;
        let Some((mailer, to, parts)) = self.renewal_mail(mandate, now).await else {
            return;
        };
        let name = |lang: Lang, id: &str| {
            self.products.plan(&mandate.product, id).map_or_else(
                || id.to_owned(),
                |(_, plan)| crate::files::account::products::plan_name(lang.t(), lang, plan),
            )
        };
        let price = money(mandate.price, &mandate.currency);
        let message = parts.renewal().moved_back(
            |lang| (name(lang, &moved.from), name(lang, &mandate.plan)),
            &price,
        );
        mail::send_later(&mailer, to, message, "a mandate that moved back");
    }

    /// Tells the payer before of an organization that was handed over that the mandates it
    /// signed for it ended (D43), by mail: the new payer signs again. Mandates never signed are
    /// not told. With `wait`, each mail is sent before it returns (the command line). Failures
    /// are logged.
    pub(crate) async fn tell_handed_over(&self, handed: &HandedOver, wait: bool) {
        let now = db::unix_now();
        for mandate in handed
            .ended
            .iter()
            .filter(|mandate| mandate.signed_at.is_some())
        {
            let found = if mandate.pays == Pays::Bills {
                self.autopay_mail_to(mandate, handed.before)
                    .await
                    .map(|(mailer, to, autopay)| {
                        (mailer, to, autopay.autopay().ended(|t| t.autopay_end_payer))
                    })
            } else {
                self.renewal_mail_to(mandate, handed.before, now).await.map(
                    |(mailer, to, parts)| {
                        (mailer, to, parts.renewal().ended(|t| t.renew_end_payer))
                    },
                )
            };
            let Some((mailer, to, message)) = found else {
                continue;
            };
            if wait {
                if let Err(err) = mailer.send(&to, &message.subject, &message.text).await {
                    tracing::warn!(error = %err, "cannot send the mail of a mandate the hand-over ended");
                }
            } else {
                mail::send_later(&mailer, to, message, "a mandate the hand-over ended");
            }
        }
    }

    /// Tells the account of `mandate` that it ended, for the reasons [`end_is_told`]: a mail,
    /// if a mailer is set, and the mini program's message. Failures are logged.
    pub(crate) async fn tell_ended(&self, mandate: &Mandate) {
        self.tell_end(mandate, false).await;
    }

    /// [`Self::tell_ended`], sending the mail before it returns: for the command line, which
    /// exits afterwards.
    pub(crate) async fn tell_ended_now(&self, mandate: &Mandate) {
        self.tell_end(mandate, true).await;
    }

    async fn tell_end(&self, mandate: &Mandate, wait: bool) {
        let Some(reason) = mandate.end_reason.filter(|reason| end_is_told(*reason)) else {
            return;
        };
        let now = db::unix_now();
        if mandate.pays == Pays::Bills {
            // The mini program's messages are about plans; its billing page shows this.
            if let Some((mailer, to, autopay)) = self.autopay_mail(mandate).await {
                let message = autopay.autopay().ended(bill_end_words(reason));
                if wait {
                    if let Err(err) = mailer.send(&to, &message.subject, &message.text).await {
                        tracing::warn!(error = %err, "cannot send the mail of an automatic payment's end");
                    }
                } else {
                    mail::send_later(&mailer, to, message, "an automatic payment's end");
                }
            }
            return;
        }
        if let Some((mailer, to, parts)) = self.renewal_mail(mandate, now).await {
            let message = parts.renewal().ended(end_words(reason));
            if wait {
                if let Err(err) = mailer.send(&to, &message.subject, &message.text).await {
                    tracing::warn!(error = %err, "cannot send the mail of an auto-renewal's end");
                }
            } else {
                mail::send_later(&mailer, to, message, "an auto-renewal's end");
            }
        }
        let until = mandates::renews_from(&self.db, &self.products, mandate, now)
            .await
            .unwrap_or(now);
        self.tell_mini_program(
            mandate,
            Message::RenewalEnded,
            serde_json::json!({
                "reason": end_words(reason)(Lang::Zh.t()),
                "until": until,
            }),
            now,
        )
        .await;
    }

    /// Queues the mini program's renewal message `message` about `mandate` for the WeChat of
    /// its account that subscribed to it, saying `values` besides the product and the time.
    /// Failures are logged: the message is news, not a record.
    pub(crate) async fn tell_mini_program(
        &self,
        mandate: &Mandate,
        message: Message,
        values: serde_json::Value,
        now: i64,
    ) {
        let mut body = serde_json::json!({
            "product": mandate.product,
            "name": self.products.name(&mandate.product, true),
            "currency": mandate.currency,
            "at": now,
        });
        if let (Some(body), serde_json::Value::Object(values)) = (body.as_object_mut(), values) {
            body.extend(values);
        }
        // An organization's messages go to its payer.
        let to = match organizations::of_holder(&self.db, mandate.user_id).await {
            Ok(Some(organization)) => organization.payer_id,
            _ => mandate.user_id,
        };
        match wechat::queue(&self.db, to, message, &body, now).await {
            Ok(0) => {}
            Ok(_) => tracing::debug!(
                mandate = mandate.id,
                message = message.as_str(),
                "queued a mini program message"
            ),
            Err(err) => tracing::warn!(
                mandate = mandate.id,
                message = message.as_str(),
                error = %err,
                "cannot queue a mini program message"
            ),
        }
    }

    /// The mailer, the address and the shared parts of the mails of `mandate`'s account, if a
    /// mailer is set and the account has an address.
    async fn renewal_mail(
        &self,
        mandate: &Mandate,
        now: i64,
    ) -> Option<(Arc<dyn Mailer>, String, MailParts)> {
        // An organization's mails go to its payer.
        self.renewal_mail_to(mandate, mandate.user_id, now).await
    }

    /// [`Self::renewal_mail`], addressed to account `to` (an organization's holder: its payer).
    async fn renewal_mail_to(
        &self,
        mandate: &Mandate,
        to: i64,
        now: i64,
    ) -> Option<(Arc<dyn Mailer>, String, MailParts)> {
        let mailer = self.mailer.clone()?;
        let (username, to) = users::addressee(&self.db, to).await.ok()??;
        let to = to?;
        let product = self.products.find(&mandate.product)?.clone();
        let paid_until = mandates::renews_from(&self.db, &self.products, mandate, now)
            .await
            .ok()?;
        let organization = organizations::of_holder(&self.db, mandate.user_id)
            .await
            .ok()?
            .is_some();
        Some((
            mailer,
            to,
            MailParts {
                base_url: Arc::clone(&self.base_url),
                username,
                product,
                paid_until,
                organization,
            },
        ))
    }

    /// The mailer, the address and the shared parts of the mails about the automatic payment
    /// of bills of `mandate`'s account (its payer's, for an organization), if a mailer is set
    /// and the account has an address.
    async fn autopay_mail(
        &self,
        mandate: &Mandate,
    ) -> Option<(Arc<dyn Mailer>, String, AutopayParts)> {
        self.autopay_mail_to(mandate, mandate.user_id).await
    }

    /// [`Self::autopay_mail`], addressed to account `to` (an organization's holder: its payer).
    async fn autopay_mail_to(
        &self,
        mandate: &Mandate,
        to: i64,
    ) -> Option<(Arc<dyn Mailer>, String, AutopayParts)> {
        let mailer = self.mailer.clone()?;
        let (username, to) = users::addressee(&self.db, to).await.ok()??;
        let to = to?;
        let holder = organizations::of_holder(&self.db, mandate.user_id)
            .await
            .ok()?
            .is_some();
        let utc_offset = self
            .products
            .find(&mandate.product)
            .and_then(|product| product.sale.as_ref())
            .map_or(0, |sale| sale.utc_offset);
        Some((
            mailer,
            to,
            AutopayParts {
                base_url: Arc::clone(&self.base_url),
                username,
                products: Arc::clone(&self.products),
                product: mandate.product.clone(),
                holder,
                channel: (
                    self.channel_label(&mandate.channel, Lang::Zh).await,
                    self.channel_label(&mandate.channel, Lang::En).await,
                ),
                utc_offset,
            },
        ))
    }
}

/// What the mails about the automatic payment of bills share, owned.
struct AutopayParts {
    base_url: Arc<url::Url>,
    username: String,
    products: Arc<Products>,
    /// The product with meters whose bills the mandate pays.
    product: String,
    /// They are an organization's.
    holder: bool,
    /// The channel's name in Chinese and English.
    channel: (String, String),
    utc_offset: i64,
}

impl AutopayParts {
    fn autopay(&self) -> mail::Autopay<'_> {
        mail::Autopay {
            base_url: &self.base_url,
            username: &self.username,
            products: &self.products,
            product: &self.product,
            organization: self.holder,
            channel_zh: &self.channel.0,
            channel_en: &self.channel.1,
            utc_offset: self.utc_offset,
        }
    }
}

/// What the mails of an auto-renewal share, owned.
struct MailParts {
    base_url: Arc<url::Url>,
    username: String,
    product: Product,
    paid_until: i64,
    /// The mandate is an organization's.
    organization: bool,
}

impl MailParts {
    fn renewal(&self) -> mail::Renewal<'_> {
        mail::Renewal {
            base_url: &self.base_url,
            username: &self.username,
            product: &self.product,
            paid_until: self.paid_until,
            utc_offset: self.product.sale.as_ref().map_or(0, |sale| sale.utc_offset),
            organization: self.organization,
        }
    }
}

/// The renewal job (see the module's documentation). One task for the whole server.
#[derive(Clone)]
pub struct Renewer {
    pub engine: Engine,
}

impl Renewer {
    /// One pass: the due mandates, then the cancellations due at channels, by the one instance
    /// that holds the job's lease.
    pub async fn run_once(&self) {
        let db = &self.engine.db;
        let now = db::unix_now();
        if !crate::janitor::holds(db, "mandates", RENEW_LEASE_SECS, now).await {
            return;
        }
        match mandates::due(db, now, RENEW_BATCH).await {
            Ok(due) => {
                for mandate in due {
                    if let Err(err) = self.look_at(&mandate, now).await {
                        tracing::warn!(mandate = mandate.id, error = %err, "cannot renew a mandate");
                        // Not again at once: the next pass waits for the channel.
                        let _ = mandates::schedule(
                            db,
                            mandate.id,
                            mandate.state,
                            now + RETRY_SECS,
                            now,
                        )
                        .await;
                    }
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot list the mandates to renew"),
        }
        match mandates::cancels_due(db, now, RENEW_BATCH).await {
            Ok(due) => {
                for mandate in due {
                    if let Err(err) = self.engine.cancel_at_channel(&mandate).await {
                        tracing::warn!(mandate = mandate.id, error = %err, "cannot cancel a mandate at its channel");
                    }
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot list the mandates to cancel"),
        }
    }

    /// Looks at due `mandate`.
    async fn look_at(&self, mandate: &Mandate, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        match mandate.state {
            MandateState::Pending => {
                if now >= mandate.expires_at {
                    mandates::end(
                        &engine.db,
                        &engine.products,
                        mandate.id,
                        EndReason::Unsigned,
                        Actor::Server,
                        None,
                        now,
                    )
                    .await?;
                    return Ok(());
                }
                let mandate = engine.check_mandate(mandate).await?;
                if mandate.state == MandateState::Pending {
                    mandates::schedule(
                        &engine.db,
                        mandate.id,
                        MandateState::Pending,
                        (now + QUERY_SECS).min(mandate.expires_at),
                        now,
                    )
                    .await?;
                }
                Ok(())
            }
            MandateState::AwaitingConsent => {
                // The time paid ended without the account's consent.
                if let Some(ended) = engine
                    .cancel_mandate(mandate, EndReason::PriceNotAccepted, Actor::Server, None)
                    .await?
                {
                    engine.tell_ended(&ended).await;
                }
                Ok(())
            }
            MandateState::Active => self.active(mandate, now).await,
            MandateState::Cancelled | MandateState::Ended => Ok(()),
        }
    }

    /// Looks at active `mandate`: its first period, the next one, a charge under way.
    async fn active(&self, mandate: &Mandate, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        let db = &engine.db;
        if mandates::account_leaving(db, mandate.user_id).await? {
            // Its deletion cancels the mandate; until then nothing is charged.
            return mandates::schedule(
                db,
                mandate.id,
                MandateState::Active,
                now + LEAVING_SECS,
                now,
            )
            .await;
        }
        if let Some(first) = mandate.first_order_id
            && mandate.renewal_order_id.is_none()
        {
            match orders::get(db, first).await?.map(|order| order.status) {
                Some(Status::Pending) => {
                    return mandates::schedule(
                        db,
                        mandate.id,
                        MandateState::Active,
                        now + QUERY_SECS,
                        now,
                    )
                    .await;
                }
                Some(Status::Closed) | None => {
                    // Signed, but its first period was never paid.
                    engine
                        .cancel_mandate(mandate, EndReason::Unpaid, Actor::Server, None)
                        .await?;
                    return Ok(());
                }
                Some(Status::Paid | Status::Refunded) => {}
            }
        }
        let Some(order_id) = mandate.renewal_order_id else {
            return match mandate.pays {
                Pays::Plan => self.next_period(mandate, now).await,
                Pays::Bills => self.next_bill(mandate, now).await,
            };
        };
        let Some(order) = orders::get(db, order_id).await? else {
            return self.failed(mandate, "the order went away", now).await;
        };
        match order.status {
            Status::Paid | Status::Refunded => engine.renewed(mandate.id, &order, now).await,
            Status::Closed => self.failed(mandate, "the charge was not paid", now).await,
            Status::Pending if order.pay_method.is_none() => {
                if mandate.notice_order_id == Some(order.id) {
                    self.charge(mandate, &order, now).await
                } else {
                    self.give_notice(mandate, &order, now).await
                }
            }
            // Charged, but the channel never answered (no check is due): charged again, as
            // channels charge an order once. Once it expired it is asked about instead.
            Status::Pending if order.next_check_at.is_none() && !order.expired(now) => {
                self.charge(mandate, &order, now).await
            }
            Status::Pending => {
                // A charge under way: ask, and give up once the order expired.
                let order = engine.check(&order, None).await?;
                match order.status {
                    Status::Paid | Status::Refunded => {
                        engine.renewed(mandate.id, &order, now).await
                    }
                    Status::Closed => self.failed(mandate, "the charge was not paid", now).await,
                    Status::Pending if order.expired(now) => {
                        if engine.close(&order, None).await? {
                            self.failed(mandate, "the charge was not paid in time", now)
                                .await
                        } else {
                            mandates::schedule(
                                db,
                                mandate.id,
                                MandateState::Active,
                                now + CHARGE_WAIT_SECS,
                                now,
                            )
                            .await
                        }
                    }
                    Status::Pending => {
                        mandates::schedule(
                            db,
                            mandate.id,
                            MandateState::Active,
                            now + CHARGE_WAIT_SECS,
                            now,
                        )
                        .await
                    }
                }
            }
        }
    }

    /// The next period of active `mandate`, which charges none yet: wait until the lead time,
    /// then place its order, ask for consent to a higher price, or end the mandate.
    pub(crate) async fn next_period(&self, mandate: &Mandate, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        let db = &engine.db;
        let paid_until = mandates::renews_from(db, &engine.products, mandate, now).await?;
        let renew_at = paid_until - mandates::RENEW_LEAD_SECS;
        if now < renew_at {
            return mandates::schedule(db, mandate.id, MandateState::Active, renew_at, now).await;
        }
        match mandates::place_renewal(db, &engine.products, mandate.id, now).await? {
            Placed::Order(order) => self.give_notice(mandate, &order, now).await,
            Placed::Higher(price) => {
                if mandates::ask_consent(db, mandate.id, price, paid_until.max(now), now).await? {
                    tracing::info!(
                        mandate = mandate.id,
                        price,
                        "a mandate's price went up; it waits for the account's consent"
                    );
                    self.mail_consent(mandate, price, now).await;
                }
                Ok(())
            }
            Placed::NotSold => {
                if let Some(ended) = engine
                    .cancel_mandate(mandate, EndReason::NotSold, Actor::Server, None)
                    .await?
                {
                    engine.tell_ended(&ended).await;
                }
                Ok(())
            }
            // A charge it let go may still be taken: looked at again as a charge under way,
            // once the payment watcher had time to settle it.
            Placed::Charging => {
                mandates::schedule(
                    db,
                    mandate.id,
                    MandateState::Active,
                    now + CHARGE_WAIT_SECS,
                    now,
                )
                .await
            }
            // No longer active since it was listed as due (cancelled, or waiting for consent to
            // a price): its time to be looked at again is its new state's, kept as it is.
            Placed::NotActive => Ok(()),
        }
    }

    /// The next bill that active mandate of bills `mandate` collects (D42), if one waits: its
    /// order is placed, and noticed and charged as a renewal's. Without one it is looked at
    /// again when a bill is issued ([`mandates::collect_bill`]), or after [`BILL_IDLE_SECS`].
    async fn next_bill(&self, mandate: &Mandate, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        match mandates::place_bill(&engine.db, &engine.products, mandate.id, now).await? {
            PlacedBill::Order(order) => self.give_notice(mandate, &order, now).await,
            PlacedBill::Nothing => {
                mandates::schedule(
                    &engine.db,
                    mandate.id,
                    MandateState::Active,
                    now + BILL_IDLE_SECS,
                    now,
                )
                .await
            }
            PlacedBill::NotActive => Ok(()),
        }
    }

    /// Tells the buyer of the charge of renewal `order` through the channel, where it needs
    /// that (WeChat Pay's 预扣费通知), then waits until the charge is due: from
    /// [`mandates::CHARGE_LEAD_SECS`] before the end of the time paid, and not before the channel
    /// allows. A channel that fails is asked again later; one that refuses fails the charge.
    async fn give_notice(&self, mandate: &Mandate, order: &Order, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        let db = &engine.db;
        if order.expired(now) {
            return self
                .failed(mandate, "the charge was not made in time", now)
                .await;
        }
        let Some(plugin) = engine.plugins.payment(&mandate.channel) else {
            return mandates::schedule(db, mandate.id, MandateState::Active, now + RETRY_SECS, now)
                .await;
        };
        // A bill is charged as soon as the channel allows; a period from the lead time.
        let due_at = match mandate.pays {
            Pays::Plan => {
                mandates::renews_from(db, &engine.products, mandate, now).await?
                    - mandates::CHARGE_LEAD_SECS
            }
            Pays::Bills => now,
        };
        let charge_at = |earliest: Option<i64>| due_at.max(earliest.unwrap_or(now)).max(now);
        let wire = engine
            .wire_with(order, Lang::Zh, mandate.channel_ref.clone())
            .await?;
        match plugin
            .mandate_notice(&engine.wire_mandate(mandate, Lang::Zh).await?, &wire)
            .await
        {
            Ok(Ok(earliest)) => {
                mandates::noticed(db, mandate.id, order.id, charge_at(earliest), now).await
            }
            Ok(Err(ChannelError::Unsupported)) => {
                mandates::noticed(db, mandate.id, order.id, charge_at(None), now).await
            }
            Ok(Err(ChannelError::Refused(refusal))) => {
                self.failed(mandate, &refusal.message, now).await
            }
            Ok(Err(ChannelError::Failed(failure))) if !failure.transient => {
                self.failed(mandate, &failure.message, now).await
            }
            Ok(Err(err @ (ChannelError::Failed(_) | ChannelError::Other(_)))) => {
                tracing::warn!(
                    channel = mandate.channel,
                    mandate = mandate.id,
                    error = %err,
                    "a payment channel did not take a charge's notice; asking again later"
                );
                mandates::schedule(
                    db,
                    mandate.id,
                    MandateState::Active,
                    now + retry_secs(&err),
                    now,
                )
                .await
            }
            Err(err) => {
                tracing::warn!(channel = mandate.channel, mandate = mandate.id, error = %err, "a payment channel did not take a charge's notice; asking again later");
                mandates::schedule(db, mandate.id, MandateState::Active, now + RETRY_SECS, now)
                    .await
            }
        }
    }

    /// Charges `order` of active `mandate`, again if the channel did not answer the last time.
    ///
    /// The order is marked charged by mandate (`pay_method`) before the channel is asked:
    /// whatever comes of the call, the channel may have taken the charge, so the order stays
    /// pending when the mandate lets it go (moving to another plan or ending closes only an
    /// order never charged), and no second order of the period is placed while it is pending
    /// ([`mandates::place_renewal`]).
    async fn charge(&self, mandate: &Mandate, order: &Order, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        let db = &engine.db;
        if order.expired(now) {
            orders::close(db, order.id, now).await?;
            return self
                .failed(mandate, "the charge was not made in time", now)
                .await;
        }
        let Some(plugin) = engine.plugins.payment(&mandate.channel) else {
            return mandates::schedule(db, mandate.id, MandateState::Active, now + RETRY_SECS, now)
                .await;
        };
        if order.pay_method.is_none()
            && !orders::set_payment(db, order.id, "mandate", None, now).await?
        {
            // Paid or closed meanwhile: looked at again in the next pass.
            return mandates::schedule(db, mandate.id, MandateState::Active, now, now).await;
        }
        let wire = engine
            .wire_with(order, Lang::Zh, mandate.channel_ref.clone())
            .await?;
        match plugin
            .mandate_charge(&engine.wire_mandate(mandate, Lang::Zh).await?, &wire)
            .await
        {
            Ok(Ok(report)) if report.order == order.number => {
                match report.kind {
                    ReportKind::Paid => {
                        match engine.apply(&mandate.channel, &report, None).await? {
                            Outcome::Paid | Outcome::AlreadyPaid => {
                                engine.renewed(mandate.id, order, now).await
                            }
                            outcome => {
                                tracing::warn!(
                                    mandate = mandate.id,
                                    ?outcome,
                                    "a renewal charge's report was not taken"
                                );
                                // Answered: asked about from now on, not charged again.
                                orders::checked(db, order.id, now + orders::FIRST_CHECK_SECS)
                                    .await?;
                                mandates::schedule(
                                    db,
                                    mandate.id,
                                    MandateState::Active,
                                    now + CHARGE_WAIT_SECS,
                                    now,
                                )
                                .await
                            }
                        }
                    }
                    ReportKind::Closed => {
                        orders::close(db, order.id, now).await?;
                        self.failed(mandate, "the payment channel declined the charge", now)
                            .await
                    }
                    _ => {
                        // Accepted: the result comes by notification or query.
                        orders::checked(db, order.id, now + orders::FIRST_CHECK_SECS).await?;
                        mandates::schedule(
                            db,
                            mandate.id,
                            MandateState::Active,
                            now + CHARGE_WAIT_SECS,
                            now,
                        )
                        .await
                    }
                }
            }
            Ok(Ok(report)) => {
                tracing::warn!(
                    mandate = mandate.id,
                    reported = report.order,
                    "a payment channel answered a charge with another order"
                );
                mandates::schedule(db, mandate.id, MandateState::Active, now + RETRY_SECS, now)
                    .await
            }
            Ok(Err(ChannelError::Refused(refusal))) => {
                orders::close(db, order.id, now).await?;
                self.failed(mandate, &refusal.message, now).await
            }
            Ok(Err(ChannelError::Unsupported)) => {
                orders::close(db, order.id, now).await?;
                if let Some(ended) = engine
                    .cancel_mandate(mandate, EndReason::ChargeFailed, Actor::Server, None)
                    .await?
                {
                    engine.tell_ended(&ended).await;
                }
                Ok(())
            }
            // The same request fails again: as a refusal.
            Ok(Err(ChannelError::Failed(failure))) if !failure.transient => {
                orders::close(db, order.id, now).await?;
                self.failed(mandate, &failure.message, now).await
            }
            // The channel may have taken it: the same order is charged again later (channels
            // charge an order once).
            Ok(Err(err @ (ChannelError::Failed(_) | ChannelError::Other(_)))) => {
                tracing::warn!(
                    mandate = mandate.id,
                    error = %err,
                    "a payment channel failed to charge a mandate; trying again later"
                );
                mandates::schedule(
                    db,
                    mandate.id,
                    MandateState::Active,
                    now + retry_secs(&err),
                    now,
                )
                .await
            }
            Err(err) => {
                tracing::warn!(mandate = mandate.id, error = %err, "a payment channel failed to charge a mandate; trying again later");
                mandates::schedule(db, mandate.id, MandateState::Active, now + RETRY_SECS, now)
                    .await
            }
        }
    }

    /// A failed charge of `mandate`: tried again with backoff, or the mandate ends.
    async fn failed(&self, mandate: &Mandate, reason: &str, now: i64) -> Result<(), Error> {
        if mandate.pays == Pays::Bills {
            return self.bill_failed(mandate, reason, now).await;
        }
        let engine = &self.engine;
        let wait = mandates::RETRY_SECS.saturating_mul(1 << mandate.failures.clamp(0, 6));
        let failures = mandates::failed(&engine.db, mandate.id, reason, now + wait, now).await?;
        tracing::info!(
            mandate = mandate.id,
            failures,
            reason,
            "a renewal charge failed"
        );
        if failures >= mandates::MAX_FAILURES {
            if let Some(ended) = engine
                .cancel_mandate(mandate, EndReason::ChargeFailed, Actor::Server, None)
                .await?
            {
                engine.tell_ended(&ended).await;
            }
            return Ok(());
        }
        if let Some((mailer, to, parts)) = engine.renewal_mail(mandate, now).await {
            let message = parts.renewal().charge_failed(reason);
            mail::send_later(&mailer, to, message, "a failed renewal charge");
        }
        engine
            .tell_mini_program(
                mandate,
                Message::RenewalFailed,
                serde_json::json!({ "amount": mandate.next_price(), "reason": reason }),
                now,
            )
            .await;
        Ok(())
    }

    /// A failed charge of a bill by mandate of bills `mandate`: the bill is left to its page
    /// and the overdue rules, its account is told, and after [`mandates::MAX_BILL_FAILURES`]
    /// bills in a row the mandate ends. The next bill it collects is looked at now.
    async fn bill_failed(&self, mandate: &Mandate, reason: &str, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        let db = &engine.db;
        let charging = mandates::get(db, mandate.id)
            .await?
            .and_then(|mandate| mandate.renewal_order_id);
        let bill = match charging {
            Some(order) => match orders::get(db, order).await? {
                Some(order) => bills::by_number(db, &order.plan).await?,
                None => None,
            },
            None => None,
        };
        let failures = mandates::failed(db, mandate.id, reason, now, now).await?;
        tracing::info!(
            mandate = mandate.id,
            bill = bill.as_ref().map(|bill| bill.number.as_str()),
            failures,
            reason,
            "a bill's charge failed"
        );
        if let Some(bill) = bill.filter(|bill| bill.state.unpaid())
            && let Some((mailer, to, autopay)) = engine.autopay_mail(mandate).await
        {
            let message = autopay.autopay().collection_failed(
                &bill.number,
                &money(bill.amount, &bill.currency),
                reason,
                bill.due_at.unwrap_or(bill.period_end),
            );
            mail::send_later(&mailer, to, message, "a failed charge of a bill");
        }
        if failures >= mandates::MAX_BILL_FAILURES
            && let Some(ended) = engine
                .cancel_mandate(mandate, EndReason::ChargeFailed, Actor::Server, None)
                .await?
        {
            engine.tell_ended(&ended).await;
        }
        Ok(())
    }

    /// The mail and the mini program's message that ask the account of `mandate` to accept
    /// `price`.
    async fn mail_consent(&self, mandate: &Mandate, price: i64, now: i64) {
        let engine = &self.engine;
        if let Some((mailer, to, parts)) = engine.renewal_mail(mandate, now).await {
            let message = parts.renewal().price_consent(
                &money(mandate.price, &mandate.currency),
                &money(price, &mandate.currency),
            );
            mail::send_later(&mailer, to, message, "a price to accept");
        }
        let until = mandates::renews_from(&engine.db, &engine.products, mandate, now)
            .await
            .unwrap_or(now);
        engine
            .tell_mini_program(
                mandate,
                Message::RenewalPrice,
                serde_json::json!({ "amount": mandate.price, "new_amount": price, "until": until }),
                now,
            )
            .await;
    }

    /// Runs a pass every [`RENEW_INTERVAL`], until aborted.
    pub fn spawn(self) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(RENEW_INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                self.run_once().await;
            }
        })
    }
}

/// The name of `channel` for people: the label of its first method in a browser, or its ID.
pub async fn channel_label(plugins: &Plugins, channel: &str, lang: Lang) -> String {
    if let Some(plugin) = plugins.payment(channel)
        && let Ok(methods) = plugin
            .methods(&MethodRequest::new(Client::Browser, language(lang)))
            .await
        && let Some(method) = methods.into_iter().find(|method| !method.label.is_empty())
    {
        return method.label;
    }
    channel.to_owned()
}

/// The mandate of account `user_id` for `product` at the reminder before an end: of a perpetual
/// licence's update period if `perpetual`, else of the time paid. A mandate renews one or the
/// other (D44): the updates of a perpetual licence when its plan is perpetual, the time paid
/// otherwise, so a mandate of the other kind has nothing to do with this end, and is left to
/// its own reminder. A price that went up since the account consented is noticed here, not only
/// when the renewal order is placed: the mandate waits for the account's consent from now on
/// (D28), until the end of the time it renews ([`mandates::renews_from`]), so the reminder asks
/// for it instead of quoting the old price.
async fn mandate_at_reminder(
    db: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    perpetual: bool,
    now: i64,
) -> Result<Option<Mandate>, Error> {
    let Some(mandate) = mandates::current(db, user_id, product).await? else {
        return Ok(None);
    };
    let renews_perpetual = products
        .plan(product, &mandate.plan)
        .is_some_and(|(_, plan)| plan.is_perpetual());
    if renews_perpetual != perpetual {
        return Ok(None);
    }
    if mandate.state != MandateState::Active || mandate.renewal_order_id.is_some() {
        return Ok(Some(mandate));
    }
    let Some(price) = mandates::renewal_price(
        db,
        products,
        user_id,
        product,
        &mandate.plan,
        &mandate.currency,
        now,
    )
    .await?
    else {
        return Ok(Some(mandate));
    };
    if price <= mandate.price {
        return Ok(Some(mandate));
    }
    let next_at = mandates::renews_from(db, products, &mandate, now)
        .await?
        .max(now);
    if mandates::ask_consent(db, mandate.id, price, next_at, now).await? {
        tracing::info!(
            mandate = mandate.id,
            price,
            "a mandate's price went up; it waits for the account's consent"
        );
        return mandates::current(db, user_id, product).await;
    }
    Ok(Some(mandate))
}

/// The reminder before the end of `renewal`'s time paid (of a perpetual licence's update
/// period if `perpetual`) when `user_id` renews it automatically: what is charged and through
/// which channel, or the request to accept a higher price ([`mandate_at_reminder`]). `None`
/// without a signed mandate that renews what ends: the usual reminder then.
pub async fn reminder(
    db: &Pool,
    products: &Products,
    plugins: &Plugins,
    renewal: &mail::Renewal<'_>,
    perpetual: bool,
    user_id: i64,
    now: i64,
) -> Result<Option<mail::Composed>, Error> {
    let Some(mandate) =
        mandate_at_reminder(db, products, user_id, &renewal.product.slug, perpetual, now).await?
    else {
        return Ok(None);
    };
    if let Some(new_price) = mandate.new_price {
        return Ok(Some(renewal.price_consent(
            &money(mandate.price, &mandate.currency),
            &money(new_price, &mandate.currency),
        )));
    }
    let zh = channel_label(plugins, &mandate.channel, Lang::Zh).await;
    let en = channel_label(plugins, &mandate.channel, Lang::En).await;
    let price = money(mandate.price, &mandate.currency);
    Ok(Some(renewal.renewing(&price, |lang| match lang {
        Lang::Zh => zh.clone(),
        Lang::En => en.clone(),
    })))
}

/// The mini program's reminder before the end of the time paid (`paid_until`) of `product`
/// (of a perpetual licence's update period if `perpetual`) when account `user_id` renews it
/// automatically: what is charged and through which channel, or the request to accept a
/// higher price ([`mandate_at_reminder`]). Nothing without a signed mandate that renews what
/// ends, or for a WeChat that did not subscribe to it.
pub async fn remind_mini_program(
    engine: &Engine,
    user_id: i64,
    product: &str,
    paid_until: i64,
    perpetual: bool,
    now: i64,
) -> Result<(), Error> {
    let Some(mandate) = mandate_at_reminder(
        &engine.db,
        &engine.products,
        user_id,
        product,
        perpetual,
        now,
    )
    .await?
    else {
        return Ok(());
    };
    let (message, values) = match mandate.new_price {
        Some(new_price) => (
            Message::RenewalPrice,
            serde_json::json!({
                "amount": mandate.price,
                "new_amount": new_price,
                "until": paid_until,
            }),
        ),
        None => (
            Message::RenewalReminder,
            serde_json::json!({
                "amount": mandate.price,
                "channel": engine.channel_label(&mandate.channel, Lang::Zh).await,
                "until": paid_until,
            }),
        ),
    };
    engine
        .tell_mini_program(&mandate, message, values, now)
        .await;
    Ok(())
}

/// `POST /gono/v1/payments/<channel>/receipts`: a store receipt that a device of the account
/// (with its app password) or the mini program (with its session) sends. The channel's plugin
/// verifies it (`receipts` export) and the purchases it proves are taken: `200 {purchases:
/// [{channel_ref, outcome, order}]}` (`outcome` `granted`, `known`, `revoked`, `unknown_sku`,
/// `taken`, `invalid`); `422 {error: "refused", reason, message}` when the plugin refuses the
/// receipt; `404` for a channel that takes no receipts.
pub async fn receipts(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(channel): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(plugin) = state.plugins.payment(&channel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match plugin.supports().await {
        Ok(support) if support.receipts => {}
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::error!(channel, error = %err, "a payment channel cannot say what it supports");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    if body.len() > MAX_RECEIPT_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let (user_id, client, ip) = match crate::wechat::receipt_caller(&state, peer, &headers).await {
        Some(Ok((user_id, ip))) => (user_id, Client::WechatMiniProgram, ip),
        Some(Err(response)) => return *response,
        None => match crate::account_api::caller(&state, peer, &headers).await {
            Ok((device, _, _, ip)) => (device.user_id, Client::App, ip),
            Err(response) => return *response,
        },
    };
    let request = ReceiptRequest {
        content_type: headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned(),
        body: body.to_vec(),
        client,
        language: language(Lang::from_headers(&headers)).to_owned(),
        extra: String::new(),
    };
    let purchases = match plugin.receipt(&request, user_id).await {
        Ok(Ok(purchases)) => purchases,
        Ok(Err(refusal)) => {
            return json(
                StatusCode::UNPROCESSABLE_ENTITY,
                &serde_json::json!({
                    "error": "refused",
                    "reason": refusal.code,
                    "message": refusal.message,
                }),
            );
        }
        Err(err) => {
            tracing::error!(channel, error = %err, "a payment channel's plugin cannot verify a receipt");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let engine = Engine::of(&state);
    match engine
        .take_purchases(&channel, Some(user_id), &purchases, Some(ip))
        .await
    {
        Ok(applied) => {
            let list: Vec<serde_json::Value> = purchases
                .iter()
                .zip(&applied)
                .map(|(purchase, applied)| {
                    let order = match applied {
                        Applied::Granted(_, order) => Some(order.id),
                        Applied::Known(receipt) | Applied::Revoked(receipt) => receipt.order_id,
                        _ => None,
                    };
                    serde_json::json!({
                        "channel_ref": purchase.channel_ref,
                        "sku": purchase.sku,
                        "outcome": applied.as_str(),
                        "order": order,
                    })
                })
                .collect();
            json(StatusCode::OK, &serde_json::json!({ "purchases": list }))
        }
        Err(err) => {
            tracing::error!(channel, error = %err, "cannot take store purchases");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

fn json(status: StatusCode, value: &serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}
