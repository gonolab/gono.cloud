//! Payments through payment channels: the engine's side of the `payment` world
//! (`wit/payment.wit`, `docs/plugins.md`). The channels are plugins (`[payments.<id>]`,
//! [`crate::plugins`]); this module decides what they are asked and what their answers change.
//!
//! - **Methods** ([`Engine::offers`]): the purchase page offers each method of each channel of
//!   the sale (`sale.channels`, in that order) that charges the page's currency and fits the
//!   buyer's client ([`client_of`]): a computer's browser, a phone's, WeChat's own browser, the
//!   mini program.
//! - **Checkout** ([`Engine::checkout`]): the order is placed at its quote
//!   ([`orders::create`]); one that costs nothing (a coupon or an upgrade's credit covers it) is
//!   fulfilled at once without a channel ([`orders::FREE_CHANNEL`]); otherwise the channel's
//!   `create` says what the buyer does next: scan a QR code (rendered by the server), go to the
//!   channel's page, or hand parameters to the client (the mini program's `requestPayment`).
//!   The channel charges the order's amount as it was placed.
//! - **Reports** ([`Engine::apply`]): what a channel reports, in a notification
//!   (`/gono/v1/payments/<channel>/notify`, [`notify`]) or the answer to a query, is checked
//!   by the engine before anything changes: the order exists and is the channel's, the amount
//!   and currency are the order's, and the channel's transaction ID paid no other order. Then
//!   the order is fulfilled once ([`orders::fulfil`], with the audit log); a report that comes
//!   again changes nothing. A payment for an order closed meanwhile fulfils it after all (the
//!   money is taken).
//! - **Checks** ([`Watcher`]): every [`WATCH_INTERVAL`] the server asks the channel about
//!   pending orders from [`orders::FIRST_CHECK_SECS`] after they were placed, backing off, and
//!   closes them at the channel when their time to be paid is over; it asks again about refunds
//!   the channel has not confirmed. One instance at a time runs it, the one that holds the job's
//!   lease (`payments`). The buyer's "I have paid" asks at once ([`Engine::check`]).
//! - **Refunds** ([`Engine::refund`]): a refund of an order paid through a channel is asked of
//!   the channel first, under a refund number of its own ([`payment_refunds`]); once the
//!   channel confirms it (its answer, a notification or a check), it is recorded
//!   ([`refunds::refund`]) with the channel's ID of the refund, once; the audit log records
//!   who asked at once (`order.refund_asked`). A refund the channel reports that nobody asked
//!   for here is recorded as reported.

use std::{net::IpAddr, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use gono_server_core::{
    Error,
    audit::{self, Actor, Record},
    bills,
    db::{self, Pool},
    orders::{self, Fulfilment, Kind, NewOrder, Order, Status},
    payment_refunds::{
        self, Completion, Confirmation, NewPaymentRefund, PaymentRefund, ReportedRefund,
    },
    products::Products,
    quotes::{self, Ask},
    refunds::{self, Effect, NewRefund, Refund},
    sales::Sale,
};
use gono_server_plugins::{
    Payment, Plugins,
    payment_types::{
        Action, Client, Error as ChannelError, Method, MethodKind, MethodRequest, Money,
        NotificationRequest, Order as ChannelOrder, Payer, Purpose, RefundRequest, Report,
        ReportKind,
    },
};
use tokio::task::JoinHandle;
use url::Url;

use crate::{
    app::AppState,
    client_ip::client_ip,
    i18n::{Lang, fill},
};

/// The path channels send their notifications to.
pub const NOTIFY_PATH: &str = "/gono/v1/payments/{channel}/notify";

/// The largest notification a channel may send.
pub const MAX_NOTIFICATION_BYTES: usize = 64 * 1024;

/// Time between two passes of the [`Watcher`].
pub const WATCH_INTERVAL: Duration = Duration::from_secs(30);

/// The most orders and refunds one pass of the [`Watcher`] asks about; the rest wait.
pub const WATCH_BATCH: i64 = 50;

/// How long an instance holds the [`Watcher`]'s job (`payments` in `job_leases`): longer than
/// [`WATCH_INTERVAL`], so that one instance keeps asking the channels while others wait (D33).
const WATCH_LEASE_SECS: i64 = WATCH_INTERVAL.as_secs() as i64 + 60;

/// The longest the watcher waits between two checks of a pending order, in seconds.
const MAX_BACKOFF_SECS: i64 = 30 * 60;

/// How long the watcher waits after a channel failed to answer, in seconds.
const RETRY_SECS: i64 = 5 * 60;

/// The client a request comes from, as a payment channel needs to know it: WeChat's own
/// browser (its user agent says `MicroMessenger`), a phone's or tablet's browser, or a
/// computer's.
pub fn client_of(headers: &HeaderMap) -> Client {
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if agent.contains("MicroMessenger") {
        Client::WechatBrowser
    } else if [
        "Mobile",
        "Android",
        "iPhone",
        "iPad",
        "iPod",
        "HarmonyOS",
        "OpenHarmony",
    ]
    .iter()
    .any(|mark| agent.contains(mark))
    {
        Client::MobileBrowser
    } else {
        Client::Browser
    }
}

/// The language code channels get: `en` or `zh`.
pub fn language(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "en",
        Lang::Zh => "zh",
    }
}

/// A method of a channel that the purchase page offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The channel (`[payments.<id>]`).
    pub channel: String,
    /// The channel's method.
    pub method: Method,
}

impl Offer {
    /// The value a form posts for it: `<channel>:<method>`.
    pub fn value(&self) -> String {
        format!("{}:{}", self.channel, self.method.id)
    }
}

/// How the buyer pays: through a method of a channel, or not at all (it costs nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pay<'a> {
    /// Nothing to pay.
    Free,
    /// A method of a channel.
    Channel { channel: &'a str, method: &'a str },
}

impl<'a> Pay<'a> {
    /// What a form posted: `free` or `<channel>:<method>`.
    pub fn parse(text: &'a str) -> Option<Self> {
        if text == "free" {
            return Some(Self::Free);
        }
        let (channel, method) = text.split_once(':')?;
        (!channel.is_empty() && !method.is_empty()).then_some(Self::Channel { channel, method })
    }
}

/// A purchase to check out.
#[derive(Debug, Clone)]
pub struct Purchase<'a> {
    /// The buyer's account.
    pub user_id: i64,
    /// What is bought, at what currency, with which coupon.
    pub ask: Ask<'a>,
    /// How it is paid.
    pub pay: Pay<'a>,
    /// The buyer's client.
    pub client: Client,
    /// The buyer's address.
    pub ip: IpAddr,
    /// The buyer's WeChat openid, in the mini program.
    pub openid: Option<&'a str>,
    /// The language of the request.
    pub lang: Lang,
}

/// What a checkout did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checkout {
    /// The order cost nothing and is paid already.
    Free(Order),
    /// The order waits for its payment: the buyer does `action` next.
    Pay {
        /// The order, pending.
        order: Order,
        action: Action,
    },
}

/// Why a checkout placed no order, or placed one and closed it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutError {
    /// The quote refused (not sold, a coupon that does not apply, ...).
    Refused(quotes::Refusal),
    /// The product's plugin refused the purchase (`may-buy`), with its message for the buyer.
    Plugin(gono_server_core::hooks::Refusal),
    /// The buyer chose to pay nothing, but the order costs money now.
    NotFree,
    /// The channel or its method is not offered here (for this currency or client).
    NoMethod,
    /// The channel refused to start the payment, for the buyer to read.
    Channel(String),
    /// The channel could not be reached or failed: try again later.
    Unavailable,
}

/// The client of the product world's hooks (`may-buy`) for a payment's `client`. The server
/// makes no other client; one would count as a browser.
pub(crate) fn hook_client(client: &Client) -> gono_server_core::hooks::Client {
    use gono_server_core::hooks::Client as Hook;
    match client {
        Client::Browser | Client::Other(_) => Hook::Browser,
        Client::MobileBrowser => Hook::MobileBrowser,
        Client::WechatBrowser => Hook::WechatBrowser,
        Client::WechatMiniProgram => Hook::WechatMiniProgram,
        Client::App => Hook::App,
    }
}

/// What a report changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The order is paid now.
    Paid,
    /// The order was paid before by the same transaction: nothing changed.
    AlreadyPaid,
    /// Still pending.
    Pending,
    /// The order is closed now (the channel closed it).
    Closed,
    /// A refund is recorded now.
    Refunded,
    /// A refund was recorded before: nothing changed.
    AlreadyRefunded,
    /// A refund is under way.
    RefundPending,
    /// The channel refused a refund.
    RefundFailed,
    /// A dispute was opened or won: noted in the audit log, nothing else changed.
    Disputed,
    /// The report was not acted on, for this reason (logged).
    Ignored(&'static str),
}

/// What [`Engine::refund`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefundDone {
    /// Recorded: given back through the channel (which confirmed it) or recorded only.
    Recorded(Refund),
    /// Asked of the channel, which has not confirmed it yet: it is recorded once it does.
    Pending(PaymentRefund),
}

/// Why [`Engine::refund`] did not refund.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefundError {
    /// The engine refuses the refund (see [`refunds::Refusal`]).
    Refused(refunds::Refusal),
    /// The order was paid through channel `.0`, which this server does not run: refund outside
    /// and record it only.
    NoChannel(String),
    /// A refund of the order is under way at the channel already.
    UnderWay,
    /// The channel refused, for this reason.
    Channel(String),
}

/// A refund to make.
#[derive(Debug, Clone, Copy)]
pub struct RefundAsk<'a> {
    pub order_id: i64,
    /// The money to give back; `None`: all that the payment has left.
    pub amount: Option<i64>,
    pub effect: Effect,
    pub reason: &'a str,
    pub actor: Actor,
    /// The admin who asks, by name, for the audit log.
    pub admin: Option<&'a str>,
    pub client_ip: Option<IpAddr>,
    /// Only record it: the money was given back outside the channel.
    pub record_only: bool,
}

/// What payments need of the server: the database, the products, the channels and the
/// server's address (for the pages channels send buyers back to).
#[derive(Clone)]
pub struct Engine {
    pub db: Pool,
    pub products: Arc<Products>,
    pub plugins: Arc<Plugins>,
    pub base_url: Arc<Url>,
    /// The mailer of auto-renewal's mails, if mail is set up.
    pub mailer: Option<Arc<dyn crate::mail::Mailer>>,
}

/// The refunds of a product plugin's `revoke`: the account is told as after an admin's
/// refund.
#[async_trait::async_trait]
impl gono_server_plugins::engine::Refunded for Engine {
    async fn refunded(&self, refund: &Refund) {
        self.tell_refunded(refund).await;
    }
}

impl Engine {
    /// The engine of the server.
    pub fn of(state: &AppState) -> Self {
        Self {
            db: state.db.clone(),
            products: Arc::clone(&state.products),
            plugins: Arc::clone(&state.plugins),
            base_url: Arc::clone(&state.base_url),
            mailer: state.mailer.clone(),
        }
    }

    /// The currencies of `sale` that a channel of the sale charges, in the sale's order.
    pub fn payable_currencies<'s>(&self, sale: &'s Sale) -> Vec<&'s str> {
        let set = self.plugins.current();
        sale.currencies()
            .filter(|currency| {
                sale.channels
                    .iter()
                    .any(|channel| set.charges(channel, currency))
            })
            .collect()
    }

    /// The currency a page of `sale` shows: `wanted` if the sale sells in it, otherwise the
    /// first that a channel charges, otherwise the sale's first.
    pub fn currency_for<'s>(&self, sale: &'s Sale, wanted: Option<&str>) -> Option<&'s str> {
        if let Some(found) = wanted.and_then(|wanted| sale.currencies().find(|c| *c == wanted)) {
            return Some(found);
        }
        self.payable_currencies(sale)
            .first()
            .copied()
            .or_else(|| sale.currency())
    }

    /// The methods to offer for `sale` in `currency` to `client`, channel by channel in the
    /// sale's order, for paying `amount` when one amount is known. A channel whose plugin fails
    /// offers none (logged).
    pub async fn offers(
        &self,
        sale: &Sale,
        currency: &str,
        amount: Option<i64>,
        client: Client,
        lang: Lang,
    ) -> Vec<Offer> {
        let set = self.plugins.current();
        let mut offers = Vec::new();
        let request = MethodRequest {
            currency: currency.to_owned(),
            amount,
            purpose: Purpose::Purchase,
            ..MethodRequest::new(client.clone(), language(lang))
        };
        for channel in &sale.channels {
            if !set.charges(channel, currency) {
                continue;
            }
            let Some(plugin) = set.payments.get(channel) else {
                continue;
            };
            match plugin.methods(&request).await {
                Ok(methods) => {
                    for method in methods {
                        if is_method_id(&method.id)
                            && fits(&client, &method.kind)
                            && !offers.iter().any(|offer: &Offer| {
                                offer.channel == *channel && offer.method.id == method.id
                            })
                        {
                            offers.push(Offer {
                                channel: channel.clone(),
                                method,
                            });
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(channel, error = %err, "a payment channel offers no methods");
                }
            }
        }
        offers
    }

    /// The label of method `method` of `channel` as `client` sees it ("WeChat Pay"), if the
    /// channel still offers it.
    pub async fn method_label(
        &self,
        channel: &str,
        method: &str,
        client: Client,
        lang: Lang,
    ) -> Option<String> {
        let plugin = self.plugins.payment(channel)?;
        let methods = plugin
            .methods(&MethodRequest::new(client, language(lang)))
            .await
            .ok()?;
        methods
            .into_iter()
            .find(|each| each.id == method)
            .map(|each| each.label)
            .filter(|label| !label.is_empty())
    }

    /// Places the order of `purchase` and starts paying it (see the module's documentation).
    pub async fn checkout(
        &self,
        purchase: &Purchase<'_>,
    ) -> Result<Result<Checkout, CheckoutError>, Error> {
        let ask = &purchase.ask;
        let channel = match purchase.pay {
            Pay::Free => orders::FREE_CHANNEL,
            Pay::Channel { channel, method } => {
                let Some(sale) = self
                    .products
                    .find(ask.product)
                    .and_then(|p| p.sale.as_ref())
                else {
                    return Ok(Err(CheckoutError::Refused(quotes::Refusal::NotOnSale)));
                };
                // Any amount: `create` gets the order with its price.
                let offered = self
                    .offers(
                        sale,
                        ask.currency,
                        None,
                        purchase.client.clone(),
                        purchase.lang,
                    )
                    .await
                    .into_iter()
                    .any(|offer| offer.channel == channel && offer.method.id == method);
                if !offered {
                    return Ok(Err(CheckoutError::NoMethod));
                }
                channel
            }
        };
        let new = NewOrder {
            user_id: purchase.user_id,
            product: ask.product,
            kind: ask.kind,
            plan: ask.plan,
            quantity: ask.quantity,
            currency: ask.currency,
            coupon: ask.coupon,
            channel,
        };
        let now = db::unix_now();
        // The product's plugin may refuse the purchase first (`may-buy`).
        let order = match orders::create_checked(
            &self.db,
            &self.products,
            &new,
            hook_client(&purchase.client),
            now,
        )
        .await?
        {
            Ok(order) => order,
            Err(orders::Refused::Quote(refusal)) => {
                return Ok(Err(CheckoutError::Refused(refusal)));
            }
            Err(orders::Refused::Plugin(refusal)) => {
                return Ok(Err(CheckoutError::Plugin(refusal)));
            }
        };
        self.start(order, purchase).await
    }

    /// Starts paying pending `order`, placed a moment ago for `purchase` (its `ask` is not
    /// read): fulfils it at once when it costs nothing, else starts the payment at the chosen
    /// channel and closes the order when that fails.
    async fn start(
        &self,
        order: Order,
        purchase: &Purchase<'_>,
    ) -> Result<Result<Checkout, CheckoutError>, Error> {
        let now = db::unix_now();
        if order.amount == 0 {
            let reference = format!("free:{}", order.number);
            return match orders::fulfil(
                &self.db,
                &self.products,
                order.id,
                &reference,
                Some(purchase.ip),
                now,
            )
            .await?
            {
                Fulfilment::Paid { order, mandate, .. } => {
                    if let Some(followed) = mandate {
                        self.tell_followed(&followed).await;
                    }
                    Ok(Ok(Checkout::Free(order)))
                }
                other => {
                    tracing::error!(
                        order = order.id,
                        ?other,
                        "an order that costs nothing was not fulfilled"
                    );
                    Ok(Err(CheckoutError::Unavailable))
                }
            };
        }
        let Pay::Channel { channel, method } = purchase.pay else {
            orders::close(&self.db, order.id, now).await?;
            return Ok(Err(CheckoutError::NotFree));
        };
        let Some(plugin) = self.plugins.payment(channel) else {
            orders::close(&self.db, order.id, now).await?;
            return Ok(Err(CheckoutError::NoMethod));
        };
        let payer = Payer {
            client: purchase.client.clone(),
            ip: purchase.ip.to_string(),
            platform_id: purchase.openid.map(str::to_owned),
            language: language(purchase.lang).to_owned(),
            extra: String::new(),
        };
        let wire = self.wire(&order, purchase.lang).await?;
        let started = plugin
            .create(&wire, method, &self.return_url(&order), &payer)
            .await;
        let failure = match started {
            Ok(Ok(action)) => match self.started(&order, method, &action).await? {
                true => {
                    // As stored, with its method of payment.
                    let order = orders::get(&self.db, order.id).await?.unwrap_or(order);
                    return Ok(Ok(Checkout::Pay { order, action }));
                }
                false => CheckoutError::Unavailable,
            },
            Ok(Err(ChannelError::Refused(refusal))) => CheckoutError::Channel(refusal.message),
            Ok(Err(ChannelError::Unsupported)) => CheckoutError::NoMethod,
            Ok(Err(ChannelError::Failed(failure))) => {
                tracing::warn!(
                    channel,
                    order = order.id,
                    failure = %failure,
                    "a payment channel failed to start a payment"
                );
                CheckoutError::Unavailable
            }
            Ok(Err(other @ ChannelError::Other(_))) => {
                tracing::warn!(
                    channel,
                    order = order.id,
                    error = %other,
                    "a payment channel failed to start a payment"
                );
                CheckoutError::Unavailable
            }
            Err(err) => {
                tracing::warn!(channel, order = order.id, error = %err, "a payment channel failed to start a payment");
                CheckoutError::Unavailable
            }
        };
        // Nothing to pay at the channel: a payment that turns up anyway reopens it.
        orders::close(&self.db, order.id, db::unix_now()).await?;
        Ok(Err(failure))
    }

    /// Places the order that pays bill `number` of `purchase.user_id` and starts paying it
    /// through `purchase.pay`, as [`Engine::checkout`] does for a plan ([`bills::order`]); the
    /// purchase's `ask` names the bill's product and currency.
    pub async fn pay_bill(
        &self,
        number: &str,
        purchase: &Purchase<'_>,
    ) -> Result<Result<Checkout, CheckoutError>, Error> {
        let Pay::Channel { channel, method } = purchase.pay else {
            return Ok(Err(CheckoutError::NoMethod));
        };
        let Some(sale) = self
            .products
            .find(purchase.ask.product)
            .and_then(|p| p.sale.as_ref())
        else {
            return Ok(Err(CheckoutError::Refused(quotes::Refusal::NotOnSale)));
        };
        let offered = self
            .offers(
                sale,
                purchase.ask.currency,
                None,
                purchase.client.clone(),
                purchase.lang,
            )
            .await
            .into_iter()
            .any(|offer| offer.channel == channel && offer.method.id == method);
        if !offered {
            return Ok(Err(CheckoutError::NoMethod));
        }
        // The pages refuse a bill a mandate collects already; this refuses it under the lock.
        let order = match bills::order(
            &self.db,
            &self.products,
            purchase.user_id,
            number,
            channel,
            None,
            db::unix_now(),
        )
        .await?
        {
            Ok(order) => order,
            Err(refused) => {
                tracing::info!(
                    bill = number,
                    refused = refused.as_str(),
                    "a bill cannot be paid"
                );
                return Ok(Err(CheckoutError::Refused(quotes::Refusal::NotSold)));
            }
        };
        self.start(order, purchase).await
    }

    /// Starts paying pending `order` again with the method it started with: the channel's
    /// page of a redirect method expires, for one. `None` when the order is not pending, its
    /// channel is gone or refuses.
    pub async fn resume(
        &self,
        order: &Order,
        client: Client,
        ip: IpAddr,
        openid: Option<&str>,
        lang: Lang,
    ) -> Result<Result<Action, CheckoutError>, Error> {
        let (Some(method), Some(plugin)) = (
            order.pay_method.as_deref(),
            self.plugins.payment(&order.channel),
        ) else {
            return Ok(Err(CheckoutError::NoMethod));
        };
        if order.status != Status::Pending || order.expired(db::unix_now()) {
            return Ok(Err(CheckoutError::NoMethod));
        }
        let payer = Payer {
            client,
            ip: ip.to_string(),
            platform_id: openid.map(str::to_owned),
            language: language(lang).to_owned(),
            extra: String::new(),
        };
        let wire = self.wire(order, lang).await?;
        match plugin
            .create(&wire, method, &self.return_url(order), &payer)
            .await
        {
            Ok(Ok(action)) => match self.started(order, method, &action).await? {
                true => Ok(Ok(action)),
                false => Ok(Err(CheckoutError::Unavailable)),
            },
            Ok(Err(ChannelError::Refused(refusal))) => {
                Ok(Err(CheckoutError::Channel(refusal.message)))
            }
            Ok(Err(ChannelError::Unsupported)) => Ok(Err(CheckoutError::NoMethod)),
            Ok(Err(ChannelError::Failed(_) | ChannelError::Other(_))) | Err(_) => {
                Ok(Err(CheckoutError::Unavailable))
            }
        }
    }

    /// Notes what a channel's `create` answered for `order`; `false` for an answer that cannot
    /// be used (a QR payload too long, a redirect that is not HTTPS).
    pub(crate) async fn started(
        &self,
        order: &Order,
        method: &str,
        action: &Action,
    ) -> Result<bool, Error> {
        if !usable(action) {
            return Ok(false);
        }
        let qr = match action {
            Action::Qr(payload) => Some(payload.as_str()),
            _ => None,
        };
        let method = if is_method_id(method) { method } else { "?" };
        orders::set_payment(&self.db, order.id, method, qr, db::unix_now()).await?;
        Ok(true)
    }

    /// Where the channel sends the buyer back to: the order's page, which then asks the channel.
    pub fn return_url(&self, order: &Order) -> String {
        format!(
            "{}/account/orders/{}?check=1",
            self.base_url.as_str().trim_end_matches('/'),
            order.id
        )
    }

    /// `order` as a channel sees it, described in `lang`, without a mandate: see
    /// [`Engine::wire_of`].
    pub async fn wire(&self, order: &Order, lang: Lang) -> Result<ChannelOrder, Error> {
        self.wire_with(order, lang, None).await
    }

    /// `order` as a channel sees it, described in `lang`: a period of a mandate carries the
    /// channel's ID of the mandate.
    pub async fn wire_of(&self, order: &Order, lang: Lang) -> Result<ChannelOrder, Error> {
        let mandate = match order.mandate_id {
            Some(id) => gono_server_core::mandates::get(&self.db, id)
                .await?
                // The first period is paid as any order, while signing.
                .filter(|mandate| mandate.first_order_id != Some(order.id))
                .and_then(|mandate| mandate.channel_ref),
            None => None,
        };
        self.wire_with(order, lang, mandate).await
    }

    /// `order` as a channel sees it, described in `lang`, paid by the mandate the channel
    /// knows as `mandate`, if any.
    pub async fn wire_with(
        &self,
        order: &Order,
        lang: Lang,
        mandate: Option<String>,
    ) -> Result<ChannelOrder, Error> {
        let (organization, _) = gono_server_core::hooks::buyer_of(&self.db, order.user_id).await?;
        Ok(ChannelOrder {
            id: order.id,
            number: order.number.clone(),
            account: order.user_id,
            product: order.product.clone(),
            plan: order.plan.clone(),
            kind: gono_server_plugins::engine::order_kind(gono_server_core::hooks::OrderKind::of(
                order,
                &self.products,
            )),
            quantity: u32::try_from(order.quantity.max(1)).unwrap_or(u32::MAX),
            organization: organization.map(|organization| {
                gono_server_plugins::types::Organization {
                    id: organization.id,
                    name: organization.name,
                }
            }),
            description: describe(&self.products, order, lang),
            price: Money {
                amount: order.amount,
                currency: order.currency.clone(),
            },
            created: order.created_at,
            expires: order
                .expires_at
                .unwrap_or(order.created_at + orders::PAY_SECS),
            channel_ref: order.channel_ref.clone(),
            mandate,
            extra: String::new(),
        })
    }

    /// Asks the channel of pending `order` where it stands and acts on the answer: the buyer's
    /// "I have paid", and the watcher. The order afterwards.
    pub async fn check(&self, order: &Order, client_ip: Option<IpAddr>) -> Result<Order, Error> {
        if order.status != Status::Pending || order.is_free() {
            return Ok(order.clone());
        }
        let Some(plugin) = self.plugins.payment(&order.channel) else {
            return Ok(order.clone());
        };
        match plugin.query(&self.wire_of(order, Lang::En).await?).await {
            Ok(Ok(report)) if report.order == order.number => {
                self.apply(&order.channel, &report, client_ip).await?;
            }
            Ok(Ok(report)) => tracing::warn!(
                channel = order.channel,
                order = order.id,
                reported = report.order,
                "a payment channel answered a query about another order"
            ),
            Ok(Err(err)) => {
                tracing::warn!(channel = order.channel, order = order.id, error = %err, "a payment channel cannot say where an order stands");
            }
            Err(err) => {
                tracing::warn!(channel = order.channel, order = order.id, error = %err, "a payment channel cannot say where an order stands");
            }
        }
        Ok(orders::get(&self.db, order.id)
            .await?
            .unwrap_or_else(|| order.clone()))
    }

    /// Closes pending `order` at its channel and here: the buyer's cancel, and the watcher once
    /// it expired. `Ok(false)` when the channel did not close it (it may be paid: it is asked
    /// again) or could not be reached.
    pub async fn close(&self, order: &Order, client_ip: Option<IpAddr>) -> Result<bool, Error> {
        if order.status != Status::Pending {
            return Ok(false);
        }
        let now = db::unix_now();
        let at_channel = match self.plugins.payment(&order.channel) {
            // Paying never started, or the channel is gone: nothing to close there.
            _ if order.pay_method.is_none() || order.is_free() => true,
            None => true,
            Some(plugin) => match plugin.close(&self.wire_of(order, Lang::En).await?).await {
                Ok(Ok(())) => true,
                Ok(Err(err)) => {
                    tracing::info!(channel = order.channel, order = order.id, error = %err, "a payment channel did not close an order; asking where it stands");
                    self.check(order, client_ip).await?;
                    false
                }
                Err(err) => {
                    tracing::warn!(channel = order.channel, order = order.id, error = %err, "a payment channel cannot close an order");
                    false
                }
            },
        };
        if !at_channel {
            return Ok(false);
        }
        orders::close(&self.db, order.id, now).await
    }

    /// Acts on `report` of `channel` once the engine's checks pass (see the module's
    /// documentation). `client_ip` is where it came from, for the audit log.
    pub async fn apply(
        &self,
        channel: &str,
        report: &Report,
        client_ip: Option<IpAddr>,
    ) -> Result<Outcome, Error> {
        let Some(order) = orders::by_number(&self.db, &report.order).await? else {
            return Ok(ignored(channel, report, "no order of that number"));
        };
        if order.channel != channel {
            return Ok(ignored(channel, report, "the order is another channel's"));
        }
        match &report.kind {
            ReportKind::Pending => Ok(Outcome::Pending),
            ReportKind::ActionNeeded(_) => {
                tracing::info!(
                    channel,
                    order = order.id,
                    "a payment waits for the buyer to confirm it at the payment channel"
                );
                Ok(Outcome::Pending)
            }
            ReportKind::Paid => self.paid(&order, report, client_ip).await,
            ReportKind::Closed => {
                if order.status == Status::Pending
                    && orders::close(&self.db, order.id, db::unix_now()).await?
                {
                    Ok(Outcome::Closed)
                } else {
                    Ok(Outcome::Ignored("the order is not pending"))
                }
            }
            ReportKind::RefundPending => Ok(Outcome::RefundPending),
            ReportKind::Refunded => self.refunded(&order, report, client_ip).await,
            ReportKind::RefundFailed => {
                let request = match &report.refund {
                    Some(number) => payment_refunds::by_number(&self.db, channel, number).await?,
                    None => None,
                };
                match request {
                    Some(request)
                        if payment_refunds::fail(
                            &self.db,
                            request.id,
                            "the payment channel reported the refund failed",
                            db::unix_now(),
                        )
                        .await? =>
                    {
                        tracing::warn!(
                            channel,
                            order = order.id,
                            refund = request.number,
                            "a refund failed at the payment channel"
                        );
                        Ok(Outcome::RefundFailed)
                    }
                    _ => Ok(Outcome::Ignored("no pending refund of that number")),
                }
            }
            ReportKind::DisputeOpened | ReportKind::DisputeWon => {
                self.disputed(&order, report, client_ip).await
            }
            ReportKind::DisputeLost => self.dispute_lost(&order, report, client_ip).await,
            ReportKind::Other(_) => Ok(ignored(
                channel,
                report,
                "a kind of report this server does not know",
            )),
        }
    }

    /// A `dispute-opened` or `dispute-won` report of `order`: noted for the admin.
    async fn disputed(
        &self,
        order: &Order,
        report: &Report,
        client_ip: Option<IpAddr>,
    ) -> Result<Outcome, Error> {
        let channel = order.channel.as_str();
        let (kind, message) = match report.kind {
            ReportKind::DisputeWon => (
                "payment.dispute_won",
                "the buyer's dispute of a payment was decided for the merchant",
            ),
            _ => (
                "payment.dispute",
                "the buyer disputes a payment with their bank; answer it at the payment channel",
            ),
        };
        self.audit(
            order,
            kind,
            client_ip,
            serde_json::json!({
                "order": order.id,
                "channel": channel,
                "channel_ref": report.channel_ref,
                "amount": report.amount.as_ref().map(|money| money.amount),
                "currency": report.amount.as_ref().map(|money| money.currency.as_str()),
            }),
        )
        .await;
        tracing::warn!(
            channel,
            order = order.id,
            dispute = report.channel_ref,
            "{message}"
        );
        Ok(Outcome::Disputed)
    }

    /// A `dispute-lost` report of `order`: recorded once per dispute as a refund of what the
    /// payment has left that takes back everything the order gave.
    async fn dispute_lost(
        &self,
        order: &Order,
        report: &Report,
        client_ip: Option<IpAddr>,
    ) -> Result<Outcome, Error> {
        let channel = order.channel.as_str();
        let Some(reference) = report
            .channel_ref
            .as_deref()
            .filter(|reference| !reference.is_empty() && reference.len() <= 128)
        else {
            return Ok(ignored(channel, report, "no dispute ID"));
        };
        if !matches!(order.status, Status::Paid | Status::Refunded) {
            return Ok(ignored(channel, report, "the order is not paid"));
        }
        let refunded: i64 = refunds::of_order(&self.db, order.id)
            .await?
            .iter()
            .map(|refund| refund.amount)
            .sum();
        let left = order.amount - refunded;
        let amount = match &report.amount {
            Some(money) if money.currency != order.currency => {
                return Ok(ignored(
                    channel,
                    report,
                    "the dispute's currency is not the order's",
                ));
            }
            Some(money) => money.amount.min(left),
            None => left,
        };
        let reported = ReportedRefund {
            number: None,
            channel_ref: reference,
            amount,
            effect: Effect::Full,
            reason: "the buyer won a dispute of the payment",
            origin: refunds::Origin::Dispute,
        };
        match payment_refunds::record_reported(
            &self.db,
            &self.products,
            order,
            &reported,
            db::unix_now(),
        )
        .await?
        {
            Completion::Recorded(refund) => {
                tracing::warn!(
                    channel,
                    order = order.id,
                    dispute = reference,
                    "a lost dispute is recorded as a refund"
                );
                self.audit(
                    order,
                    "payment.dispute_lost",
                    client_ip,
                    serde_json::json!({
                        "order": order.id,
                        "channel": channel,
                        "channel_ref": reference,
                        "amount": refund.amount,
                        "currency": order.currency,
                    }),
                )
                .await;
                self.tell_refunded(&refund).await;
                Ok(Outcome::Refunded)
            }
            Completion::Already => Ok(Outcome::AlreadyRefunded),
            Completion::Refused(refusal) => {
                tracing::error!(
                    channel,
                    order = order.id,
                    dispute = reference,
                    refusal = refusal.as_str(),
                    "a lost dispute cannot be recorded as a refund; record it by hand"
                );
                Ok(Outcome::Ignored("the lost dispute cannot be recorded"))
            }
        }
    }

    /// A `paid` report of `order`.
    async fn paid(
        &self,
        order: &Order,
        report: &Report,
        client_ip: Option<IpAddr>,
    ) -> Result<Outcome, Error> {
        let channel = order.channel.as_str();
        let Some(reference) = report
            .channel_ref
            .as_deref()
            .filter(|reference| !reference.is_empty() && reference.len() <= 128)
        else {
            return Ok(ignored(channel, report, "no transaction ID"));
        };
        let Some(amount) = &report.amount else {
            return Ok(ignored(channel, report, "no amount"));
        };
        if amount.amount != order.amount || amount.currency != order.currency {
            self.audit(
                order,
                "payment.mismatch",
                client_ip,
                serde_json::json!({
                    "order": order.id,
                    "channel": channel,
                    "channel_ref": reference,
                    "amount": amount.amount,
                    "currency": amount.currency,
                    "expected": order.amount,
                    "expected_currency": order.currency,
                }),
            )
            .await;
            return Ok(ignored(channel, report, "the amount is not the order's"));
        }
        if let Some(other) = orders::by_channel_ref(&self.db, channel, reference).await? {
            if other.id == order.id {
                return Ok(Outcome::AlreadyPaid);
            }
            return Ok(ignored(
                channel,
                report,
                "the transaction paid another order",
            ));
        }
        match order.status {
            Status::Paid | Status::Refunded => {
                // A second payment of one order: the buyer paid twice. The admin refunds it.
                self.audit(
                    order,
                    "payment.duplicate",
                    client_ip,
                    serde_json::json!({
                        "order": order.id,
                        "channel": channel,
                        "channel_ref": reference,
                        "amount": amount.amount,
                        "currency": amount.currency,
                    }),
                )
                .await;
                tracing::error!(
                    channel,
                    order = order.id,
                    "an order was paid twice; refund the second payment at the channel"
                );
                return Ok(Outcome::Ignored("the order was paid before"));
            }
            Status::Closed => {
                tracing::warn!(
                    channel,
                    order = order.id,
                    "a payment came for a closed order; it is fulfilled after all"
                );
                orders::reopen(&self.db, order.id, db::unix_now()).await?;
            }
            Status::Pending => {}
        }
        let at = db::unix_now();
        match orders::fulfil(&self.db, &self.products, order.id, reference, client_ip, at).await {
            Ok(Fulfilment::Paid { mandate, .. }) => {
                tracing::info!(channel, order = order.id, "order paid");
                if report.fee.is_some() || report.tax.is_some() {
                    let money = |money: &Option<Money>| {
                        money.as_ref().map(|money| {
                            serde_json::json!({"amount": money.amount, "currency": money.currency})
                        })
                    };
                    self.audit(
                        order,
                        "payment.fees",
                        client_ip,
                        serde_json::json!({
                            "order": order.id,
                            "channel": channel,
                            "channel_ref": reference,
                            "fee": money(&report.fee),
                            "tax": money(&report.tax),
                        }),
                    )
                    .await;
                }
                self.renewal_paid(order).await?;
                if let Some(followed) = mandate {
                    self.tell_followed(&followed).await;
                }
                Ok(Outcome::Paid)
            }
            Ok(Fulfilment::PaidWithoutAccount(_)) => {
                tracing::error!(
                    channel,
                    order = order.id,
                    "an order was paid after its account was deleted; refund it"
                );
                Ok(Outcome::Paid)
            }
            Ok(Fulfilment::NotPending(Status::Paid)) => Ok(Outcome::AlreadyPaid),
            Ok(Fulfilment::NotPending(_) | Fulfilment::NotFound) => {
                Ok(Outcome::Ignored("the order is not pending"))
            }
            Err(Error::InvalidOrder(why)) => {
                tracing::error!(
                    channel,
                    order = order.id,
                    why,
                    "a paid order cannot be fulfilled; it stays pending"
                );
                Ok(Outcome::Ignored("the order cannot be fulfilled"))
            }
            Err(err) => Err(err),
        }
    }

    /// A `refunded` report of `order`.
    async fn refunded(
        &self,
        order: &Order,
        report: &Report,
        client_ip: Option<IpAddr>,
    ) -> Result<Outcome, Error> {
        let channel = order.channel.as_str();
        let Some(reference) = report
            .channel_ref
            .as_deref()
            .filter(|reference| !reference.is_empty() && reference.len() <= 128)
        else {
            return Ok(ignored(channel, report, "no refund ID"));
        };
        let amount = match &report.amount {
            Some(money) if money.currency != order.currency => {
                return Ok(ignored(
                    channel,
                    report,
                    "the refund's currency is not the order's",
                ));
            }
            Some(money) => Some(money.amount),
            None => None,
        };
        let request = match &report.refund {
            Some(number) => payment_refunds::by_number(&self.db, channel, number).await?,
            None => None,
        };
        let now = db::unix_now();
        let Some(request) = request else {
            // Made in the channel's own console: recorded as the channel reports it.
            let Some(amount) = amount else {
                return Ok(ignored(
                    channel,
                    report,
                    "a refund nobody asked for, without an amount",
                ));
            };
            let refunded: i64 = refunds::of_order(&self.db, order.id)
                .await?
                .iter()
                .map(|refund| refund.amount)
                .sum();
            let effect = if amount >= order.amount - refunded {
                Effect::Full
            } else {
                Effect::Keep
            };
            let reported = ReportedRefund {
                number: report.refund.as_deref(),
                channel_ref: reference,
                amount,
                effect,
                reason: "refunded at the payment channel",
                origin: refunds::Origin::Channel,
            };
            return match payment_refunds::record_reported(
                &self.db,
                &self.products,
                order,
                &reported,
                now,
            )
            .await?
            {
                Completion::Recorded(refund) => {
                    tracing::info!(
                        channel,
                        order = order.id,
                        "a refund made at the payment channel is recorded"
                    );
                    self.tell_refunded(&refund).await;
                    Ok(Outcome::Refunded)
                }
                Completion::Already => Ok(Outcome::AlreadyRefunded),
                Completion::Refused(refusal) => {
                    tracing::error!(
                        channel,
                        order = order.id,
                        refusal = refusal.as_str(),
                        "a refund made at the payment channel cannot be recorded; record it by hand"
                    );
                    Ok(Outcome::Ignored("the refund cannot be recorded"))
                }
            };
        };
        self.confirm(&request, reference, amount, client_ip).await
    }

    /// Tells the account what recorded `refund` changed beyond the order: a mandate that moved
    /// back from the refunded upgrade.
    async fn tell_refunded(&self, refund: &Refund) {
        if let Some(moved) = &refund.moved_back {
            self.tell_moved_back(moved).await;
        }
    }

    /// Records refund request `request` as its channel confirmed it: with the effect asked
    /// for, or, when the order changed since so that the engine refuses that, as money only.
    async fn confirm(
        &self,
        request: &PaymentRefund,
        reference: &str,
        amount: Option<i64>,
        client_ip: Option<IpAddr>,
    ) -> Result<Outcome, Error> {
        let now = db::unix_now();
        let mut confirmation = Confirmation {
            channel_ref: reference,
            amount,
            effect: None,
            client_ip,
        };
        let mut completion =
            payment_refunds::complete(&self.db, &self.products, request.id, &confirmation, now)
                .await?;
        if matches!(completion, Completion::Refused(_)) && request.effect != Effect::Keep {
            confirmation.effect = Some(Effect::Keep);
            completion =
                payment_refunds::complete(&self.db, &self.products, request.id, &confirmation, now)
                    .await?;
        }
        match completion {
            Completion::Recorded(refund) => {
                self.tell_refunded(&refund).await;
                Ok(Outcome::Refunded)
            }
            Completion::Already => Ok(Outcome::AlreadyRefunded),
            Completion::Refused(refusal) => {
                tracing::error!(
                    channel = request.channel,
                    order = request.order_id,
                    refusal = refusal.as_str(),
                    "a refund the payment channel made cannot be recorded; settle it by hand"
                );
                payment_refunds::done_unrecorded(
                    &self.db,
                    request.id,
                    reference,
                    &format!(
                        "refunded at the channel, not recorded: {}",
                        refusal.as_str()
                    ),
                    now,
                )
                .await?;
                Ok(Outcome::Ignored("the refund cannot be recorded"))
            }
        }
    }

    /// Refunds an order (see the module's documentation): through its channel when it was paid
    /// through one, unless `ask.record_only`.
    pub async fn refund(
        &self,
        ask: &RefundAsk<'_>,
    ) -> Result<Result<RefundDone, RefundError>, Error> {
        let Some(order) = orders::get(&self.db, ask.order_id).await? else {
            return Ok(Err(RefundError::Refused(refunds::Refusal::NotFound)));
        };
        let requests = payment_refunds::of_order(&self.db, order.id).await?;
        if requests
            .iter()
            .any(|request| request.status == payment_refunds::Status::Pending)
        {
            return Ok(Err(RefundError::UnderWay));
        }
        let amount = match ask.amount {
            Some(amount) => amount,
            None => refunds::left(&self.db, &order).await?,
        };
        let new = NewRefund {
            order_id: order.id,
            amount,
            effect: ask.effect,
            reason: ask.reason,
            actor: ask.actor,
            origin: refunds::Origin::Admin,
            admin: ask.admin,
            channel_ref: None,
            client_ip: ask.client_ip,
        };
        if let Err(refusal) = refunds::check(&self.db, &new).await? {
            return Ok(Err(RefundError::Refused(refusal)));
        }
        let through_channel = !ask.record_only
            && !order.is_free()
            && new.amount > 0
            && order
                .channel_ref
                .as_deref()
                .is_some_and(|r| !r.starts_with("free:"));
        let now = db::unix_now();
        if !through_channel {
            return Ok(
                match refunds::refund(&self.db, &self.products, &new, now).await? {
                    Ok(refund) => {
                        self.tell_refunded(&refund).await;
                        Ok(RefundDone::Recorded(refund))
                    }
                    Err(refusal) => Err(RefundError::Refused(refusal)),
                },
            );
        }
        let Some(plugin) = self.plugins.payment(&order.channel) else {
            return Ok(Err(RefundError::NoChannel(order.channel.clone())));
        };
        let request = payment_refunds::create(
            &self.db,
            &NewPaymentRefund {
                order_id: order.id,
                channel: &order.channel,
                amount: new.amount,
                currency: &order.currency,
                effect: new.effect,
                reason: new.reason,
                actor: ask.actor,
            },
            now,
        )
        .await?;
        // The refund is recorded once the channel made it; who asked for it is recorded now.
        let mut record = Record::new(order.user_id, "order.refund_asked", ask.actor)
            .client_ip(ask.client_ip)
            .details(serde_json::json!({
                "order": order.id,
                "product": order.product,
                "refund": request.number,
                "amount": request.amount,
                "currency": request.currency,
                "effect": new.effect.as_str(),
                "admin": ask.admin,
            }));
        if order.user_id <= 0 {
            record.user_id = None;
        }
        audit::record(&self.db, &record, now).await?;
        let asked = self.ask_refund(plugin.as_ref(), &order, &request).await?;
        Ok(match asked {
            Asked::Done(outcome) => match payment_refunds::get(&self.db, request.id).await? {
                Some(PaymentRefund {
                    refund_id: Some(id),
                    ..
                }) => match refunds::of_order(&self.db, order.id)
                    .await?
                    .into_iter()
                    .find(|refund| refund.id == id)
                {
                    Some(refund) => Ok(RefundDone::Recorded(refund)),
                    None => Ok(RefundDone::Pending(request)),
                },
                Some(row) if row.status == payment_refunds::Status::Failed => Err(
                    RefundError::Channel(row.message.unwrap_or_else(|| format!("{outcome:?}"))),
                ),
                Some(row) => Ok(RefundDone::Pending(row)),
                None => Ok(RefundDone::Pending(request)),
            },
            Asked::Refused(message) => Err(RefundError::Channel(message)),
            Asked::Later => Ok(RefundDone::Pending(request)),
        })
    }

    /// Asks `plugin` for refund `request` of `order` (again, for a check: refunds are
    /// idempotent on their number) and acts on the answer.
    async fn ask_refund(
        &self,
        plugin: &dyn Payment,
        order: &Order,
        request: &PaymentRefund,
    ) -> Result<Asked, Error> {
        let refund = RefundRequest {
            number: request.number.clone(),
            amount: Money {
                amount: request.amount,
                currency: request.currency.clone(),
            },
            reason: request.reason.clone(),
            extra: String::new(),
        };
        let now = db::unix_now();
        match plugin
            .refund(&self.wire_of(order, Lang::En).await?, &refund)
            .await
        {
            Ok(Ok(report)) => match report.kind {
                ReportKind::Refunded => {
                    let Some(reference) = report.channel_ref.as_deref().filter(|r| !r.is_empty())
                    else {
                        tracing::warn!(
                            channel = order.channel,
                            order = order.id,
                            "a payment channel confirmed a refund without its ID"
                        );
                        return Ok(Asked::Later);
                    };
                    let amount = report
                        .amount
                        .as_ref()
                        .filter(|money| money.currency == order.currency)
                        .map(|money| money.amount);
                    Ok(Asked::Done(
                        self.confirm(request, reference, amount, None).await?,
                    ))
                }
                ReportKind::RefundFailed => {
                    payment_refunds::fail(
                        &self.db,
                        request.id,
                        "the payment channel refused the refund",
                        now,
                    )
                    .await?;
                    Ok(Asked::Refused(
                        "the payment channel refused the refund".to_owned(),
                    ))
                }
                _ => Ok(Asked::Later),
            },
            Ok(Err(ChannelError::Refused(refusal))) => {
                payment_refunds::fail(&self.db, request.id, &refusal.message, now).await?;
                Ok(Asked::Refused(refusal.message))
            }
            Ok(Err(ChannelError::Unsupported)) => {
                let message = "the payment channel does not refund";
                payment_refunds::fail(&self.db, request.id, message, now).await?;
                Ok(Asked::Refused(message.to_owned()))
            }
            // Maybe it went through: asked again later under the same number.
            Ok(Err(err @ (ChannelError::Failed(_) | ChannelError::Other(_)))) => {
                tracing::warn!(
                    channel = order.channel,
                    order = order.id,
                    error = %err,
                    "a payment channel failed to refund; asking again later"
                );
                Ok(Asked::Later)
            }
            Err(err) => {
                tracing::warn!(channel = order.channel, order = order.id, error = %err, "a payment channel failed to refund; asking again later");
                Ok(Asked::Later)
            }
        }
    }

    /// Writes an audit record of `order`'s account, if it still has one; a failure is logged.
    async fn audit(
        &self,
        order: &Order,
        kind: &'static str,
        client_ip: Option<IpAddr>,
        details: serde_json::Value,
    ) {
        if order.user_id <= 0 {
            return;
        }
        let record = Record::new(order.user_id, kind, Actor::Server)
            .client_ip(client_ip)
            .details(details);
        if let Err(err) = audit::record(&self.db, &record, db::unix_now()).await {
            tracing::warn!(error = %err, kind, "cannot write an audit record");
        }
    }
}

/// What asking a channel for a refund came to.
enum Asked {
    /// The channel answered and the answer was acted on.
    Done(Outcome),
    /// The channel refused, for this reason.
    Refused(String),
    /// No answer to act on yet: asked again later.
    Later,
}

/// Logs a report that is not acted on.
fn ignored(channel: &str, report: &Report, why: &'static str) -> Outcome {
    tracing::warn!(channel, order = report.order, kind = ?report.kind, why, "a payment channel's report is not acted on");
    Outcome::Ignored(why)
}

/// Whether a method of `kind` works in `client`: the mini program pays with parameters it
/// hands to `wx.requestPayment`, a web page with a QR code, the channel's page or
/// instructions. A kind of a later server works nowhere.
fn fits(client: &Client, kind: &MethodKind) -> bool {
    match client {
        Client::WechatMiniProgram => *kind == MethodKind::ClientCall,
        _ => matches!(
            kind,
            MethodKind::Qr | MethodKind::Redirect | MethodKind::Instructions
        ),
    }
}

/// Whether `id` is a method's ID the engine keeps: 1 to 32 letters, digits, `-` and `_`.
fn is_method_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The most fields of a form a channel's page is posted with.
const MAX_FORM_FIELDS: usize = 64;

/// The most bytes of a posted form's names and values together.
const MAX_FORM_BYTES: usize = 16 * 1024;

/// The most bytes of a channel's instructions.
const MAX_INSTRUCTIONS_BYTES: usize = 4096;

/// Whether a channel's `action` can be used: a QR code's payload of 1 to 1024 bytes, a
/// redirect or a form posted to HTTPS (at most 64 fields of 16 KiB in all, each named),
/// instructions of 1 to 4096 bytes. An action of a later server cannot.
pub(crate) fn usable(action: &Action) -> bool {
    match action {
        Action::Qr(payload) if payload.is_empty() || payload.len() > 1024 => {
            tracing::warn!("a payment channel's QR code is too long");
            false
        }
        Action::Redirect(url) if !is_https(url) => {
            tracing::warn!("a payment channel redirects elsewhere than HTTPS");
            false
        }
        Action::PostForm(form) if !is_https(&form.url) => {
            tracing::warn!("a payment channel posts a form elsewhere than HTTPS");
            false
        }
        Action::PostForm(form)
            if form.fields.len() > MAX_FORM_FIELDS
                || form.fields.iter().any(|(name, _)| name.is_empty())
                || form
                    .fields
                    .iter()
                    .map(|(name, value)| name.len() + value.len())
                    .sum::<usize>()
                    > MAX_FORM_BYTES =>
        {
            tracing::warn!("a payment channel's form is too large or has a field without a name");
            false
        }
        Action::Instructions(text)
            if text.trim().is_empty() || text.len() > MAX_INSTRUCTIONS_BYTES =>
        {
            tracing::warn!("a payment channel's instructions are empty or too long");
            false
        }
        Action::Other(other) => {
            tracing::warn!(
                action = other.name,
                "a payment channel answered with an action this server does not know"
            );
            false
        }
        Action::Qr(_)
        | Action::Redirect(_)
        | Action::PostForm(_)
        | Action::ClientCall(_)
        | Action::Instructions(_) => true,
    }
}

/// Whether `url` is an absolute HTTPS URL.
fn is_https(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| url.scheme() == "https" && url.host().is_some())
}

/// What `order` buys, in words of `lang`, as the channel's page shows it: "Example App ·
/// Yearly".
pub fn describe(products: &Products, order: &Order, lang: Lang) -> String {
    describe_item(
        products,
        &order.product,
        order.kind,
        &order.plan,
        order.quantity,
        lang,
    )
}

/// What `quantity` of `kind` of `plan` of `product` is, in words of `lang`: "Example App ·
/// 2 add-on seats".
pub fn describe_item(
    products: &Products,
    product: &str,
    kind: Kind,
    plan: &str,
    quantity: i64,
    lang: Lang,
) -> String {
    let t = lang.t();
    let name = products
        .find(product)
        .map_or(product, |found| found.name(lang == Lang::Zh));
    let plan = match products.plan(product, plan) {
        Some((_, plan)) => crate::files::account::products::plan_name(t, lang, plan),
        // The order of a bill of metered usage names the bill.
        None if kind == Kind::Plan && plan.starts_with(bills::NUMBER_PREFIX) => {
            fill(t.order_kind_bill, &[plan])
        }
        None => plan.to_owned(),
    };
    let count = quantity.to_string();
    let item = match kind {
        Kind::Plan => plan,
        Kind::Upgrade => fill(t.order_kind_upgrade, &[&plan]),
        Kind::Seats if quantity == 1 => t.order_kind_seat.to_owned(),
        Kind::Seats => fill(t.order_kind_seats, &[&count]),
        Kind::Codes if quantity == 1 => fill(t.order_kind_code, &[&plan]),
        Kind::Codes => fill(t.order_kind_codes, &[&count, &plan]),
    };
    format!("{name} · {item}")
}

/// `ANY /gono/v1/payments/<channel>/notify`: a notification of channel `<channel>`. The plugin
/// verifies and reads it; the engine acts on each report; the channel gets the plugin's answer
/// as it is, or `500` when a report could not be acted on (the channel sends it again).
pub async fn notify(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    Path(channel): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(plugin) = state.plugins.payment(&channel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if body.len() > MAX_NOTIFICATION_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let request = NotificationRequest {
        headers: headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        query: uri.query().unwrap_or_default().to_owned(),
        body: body.to_vec(),
        extra: String::new(),
    };
    let notified = match plugin.notification(&request).await {
        Ok(notified) => notified,
        Err(err) => {
            tracing::error!(channel, error = %err, "a payment channel's plugin cannot read a notification");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let engine = Engine::of(&state);
    for report in &notified.reports {
        match engine.apply(&channel, report, Some(client)).await {
            Ok(outcome) => tracing::debug!(
                channel,
                order = report.order,
                ?outcome,
                "payment notification"
            ),
            Err(err) => {
                tracing::error!(channel, order = report.order, error = %err, "cannot act on a payment notification; the channel sends it again");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    }
    for report in &notified.mandates {
        if let Err(err) = engine.mandate_report(&channel, report, Some(client)).await {
            tracing::error!(channel, mandate = report.mandate, error = %err, "cannot act on a mandate notification; the channel sends it again");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    if !notified.purchases.is_empty()
        && let Err(err) = engine
            .take_purchases(&channel, None, &notified.purchases, Some(client))
            .await
    {
        tracing::error!(channel, error = %err, "cannot take a store notification's purchases; the store sends it again");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let answer = notified.answer;
    let status = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::OK);
    let mut response = (status, answer.body).into_response();
    if let Ok(value) = HeaderValue::from_str(&answer.content_type)
        && !answer.content_type.is_empty()
    {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response
}

/// The payment watcher: asks channels about pending orders and refunds (see the module's
/// documentation). One task for the whole server.
#[derive(Clone)]
pub struct Watcher {
    pub engine: Engine,
}

impl Watcher {
    /// One pass: the due orders, then the due refunds, by the one instance that holds the
    /// job's lease.
    pub async fn run_once(&self) {
        let now = db::unix_now();
        if !crate::janitor::holds(&self.engine.db, "payments", WATCH_LEASE_SECS, now).await {
            return;
        }
        match orders::due(&self.engine.db, now, WATCH_BATCH).await {
            Ok(due) => {
                for order in due {
                    if let Err(err) = self.order(&order, now).await {
                        tracing::warn!(order = order.id, error = %err, "cannot check a pending order");
                    }
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot list the pending orders to check"),
        }
        match payment_refunds::due(&self.engine.db, now, WATCH_BATCH).await {
            Ok(due) => {
                for refund in due {
                    if let Err(err) = self.refund(&refund, now).await {
                        tracing::warn!(refund = refund.id, error = %err, "cannot check a pending refund");
                    }
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot list the pending refunds to check"),
        }
    }

    /// Checks pending `order`: asks its channel; closes it once it expired.
    async fn order(&self, order: &Order, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        let expires = order
            .expires_at
            .unwrap_or(order.created_at + orders::PAY_SECS);
        if engine.plugins.payment(&order.channel).is_none() {
            // The channel is gone: the order expires here (the channel closes it by itself).
            if now >= expires {
                orders::close(&engine.db, order.id, now).await?;
            } else {
                orders::checked(&engine.db, order.id, expires).await?;
            }
            return Ok(());
        }
        let order = engine.check(order, None).await?;
        if order.status != Status::Pending {
            return Ok(());
        }
        if now >= expires {
            if !engine.close(&order, None).await? {
                orders::checked(&engine.db, order.id, now + RETRY_SECS).await?;
            }
            return Ok(());
        }
        let backoff = orders::FIRST_CHECK_SECS
            .saturating_mul(1 << order.checks.clamp(0, 10))
            .min(MAX_BACKOFF_SECS);
        orders::checked(&engine.db, order.id, (now + backoff).min(expires)).await
    }

    /// Checks pending refund `request`: asks its channel again.
    async fn refund(&self, request: &PaymentRefund, now: i64) -> Result<(), Error> {
        let engine = &self.engine;
        let next = now
            + payment_refunds::FIRST_CHECK_SECS
                .saturating_mul(1 << request.checks.clamp(0, 8))
                .min(6 * 3600);
        let (Some(plugin), Some(order)) = (
            engine.plugins.payment(&request.channel),
            orders::get(&engine.db, request.order_id).await?,
        ) else {
            return payment_refunds::checked(&engine.db, request.id, next, now).await;
        };
        if let Asked::Later = engine.ask_refund(plugin.as_ref(), &order, request).await? {
            payment_refunds::checked(&engine.db, request.id, next, now).await?;
        }
        Ok(())
    }

    /// Runs a pass every [`WATCH_INTERVAL`], until aborted.
    pub fn spawn(self) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(WATCH_INTERVAL);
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
    use super::*;

    #[test]
    fn clients_are_told_by_their_user_agent() {
        let of = |agent: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::USER_AGENT, HeaderValue::from_str(agent).unwrap());
            client_of(&headers)
        };
        assert_eq!(
            of("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/130.0"),
            Client::Browser
        );
        assert_eq!(
            of("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Mobile/15E148"),
            Client::MobileBrowser
        );
        assert_eq!(
            of("Mozilla/5.0 (Linux; Android 14) Mobile MicroMessenger/8.0.50"),
            Client::WechatBrowser
        );
        assert_eq!(client_of(&HeaderMap::new()), Client::Browser);
    }

    #[test]
    fn pay_choices_parse() {
        assert_eq!(Pay::parse("free"), Some(Pay::Free));
        assert_eq!(
            Pay::parse("wechat-pay:native"),
            Some(Pay::Channel {
                channel: "wechat-pay",
                method: "native"
            })
        );
        assert_eq!(Pay::parse("wechat-pay"), None);
        assert_eq!(Pay::parse(":native"), None);
        assert!(is_https("https://pay.example.com/x?y=1"));
        assert!(!is_https("http://pay.example.com/"));
        assert!(!is_https("javascript:alert(1)"));
        assert!(is_method_id("native"));
        assert!(!is_method_id("a b"));
    }
}
