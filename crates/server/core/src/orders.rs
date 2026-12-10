//! Orders (`orders` table): what an account bought, through which payment channel, and for how
//! much.
//!
//! - **An order** starts [`Status::Pending`] when the account asks to pay, at the price of its
//!   quote ([`create`], [`crate::quotes`]): a plan, an upgrade, add-on seats or codes to give
//!   ([`Kind`]). The payment channel's answer settles it: paid ([`fulfil`]) or closed unpaid
//!   ([`close`]); a paid order may be refunded later ([`crate::refunds`]). The grant of a paid
//!   order names it (`source = order`, `order_id`, [`crate::entitlements`]).
//! - **Fulfilment.** [`fulfil`] marks a pending order paid and gives what it bought in the same
//!   write transaction: a grant of its plan; for an upgrade, the grant of the new tier and the
//!   cut of the lower tier's time, its credit worked out again for the moment of payment (for
//!   an upgrade of a perpetual licence, the higher plan's licence and the cut of the lower
//!   tiers' update time, D44); more add-on seats; a batch of codes owned by the buyer. An order
//!   at an offer price keeps that price for the account ([`crate::sales`]); its coupon's use is
//!   taken. The product's plugin adjusts the grant first (`adjust-grant`, [`crate::hooks`]),
//!   outside the transaction, and `order.paid` is queued for it in the transaction
//!   ([`crate::events`]).
//! - **Paying.** An order has a number of its own, which its payment channel and the buyer see
//!   (unique, ASCII letters and digits), and [`PAY_SECS`] to be paid in: then it is closed, at
//!   the channel too. The payment watcher of the server asks the channel about a pending order
//!   from [`FIRST_CHECK_SECS`] after it was placed, backing off ([`due`], [`checked`]). An order
//!   that costs nothing is fulfilled at once through no channel ([`FREE_CHANNEL`]).
//! - **Checkout** asks the product's plugin whether the account may buy (`may-buy`,
//!   [`create_checked`]) before it places the order.
//! - **Retention.** Transaction records are kept for the books, so an order does not go with
//!   its account: deleting the account anonymizes its orders, refunds and coupon uses
//!   ([`anonymize_in`]: a random negative number replaces the account), and [`purge`], which the
//!   janitor runs, deletes them `[billing] retention_years` after their last change. The orders
//!   of a live account stay.

use std::net::IpAddr;

use rand::RngExt as _;
use sqlx::FromRow;

use crate::{
    audit::Actor,
    bills,
    codes::{self, Gift},
    coupons, credits,
    db::{self, Pool, Tx},
    entitlements::{self, Entitlement, NewGrant, Source},
    error::{Error, Result},
    events::{self, Event},
    hooks::{self, Adjust},
    products::Products,
    quotes::{self, Ask, Quote, Refusal},
    sales,
};

pub use crate::quotes::Kind;

/// Seconds of a year of retention (365.25 days).
pub const YEAR_SECS: i64 = 31_557_600;

/// How long a buyer has to pay an order, in seconds: then it is closed unpaid, at its payment
/// channel too.
pub const PAY_SECS: i64 = 30 * 60;

/// When the payment watcher first asks the channel about a pending order, in seconds after it
/// was placed (notifications usually come first).
pub const FIRST_CHECK_SECS: i64 = 120;

/// The channel of an order that costs nothing (a coupon or an upgrade's credit covers it): it
/// is fulfilled at once, through no payment channel. No `[payments.<id>]` can have this ID (they
/// have no `_`).
pub const FREE_CHANNEL: &str = "_free";

/// The letters of the random part of order and refund numbers.
const NUMBER_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// A new number for row `id` of orders (`G`) or channel refunds (`R`): the prefix, the id and
/// eight random letters and digits, at most 28 characters. The random part keeps numbers
/// unique at a channel that two servers (or a server and a restored copy) share.
pub(crate) fn new_number(prefix: char, id: i64) -> String {
    let mut rng = rand::rng();
    let mut number = format!("{prefix}{id}");
    for _ in 0..8 {
        number.push(char::from(
            NUMBER_ALPHABET[rng.random_range(0..NUMBER_ALPHABET.len())],
        ));
    }
    number
}

/// Where an order stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Waiting for its payment.
    Pending,
    /// Paid.
    Paid,
    /// Paid, then refunded in full.
    Refunded,
    /// Closed without a payment (cancelled or expired).
    Closed,
}

impl Status {
    /// Every status.
    pub const ALL: [Self; 4] = [Self::Pending, Self::Paid, Self::Refunded, Self::Closed];

    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Paid => "paid",
            Self::Refunded => "refunded",
            Self::Closed => "closed",
        }
    }

    /// The status of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|status| status.as_str() == text)
    }
}

/// An order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    /// Row id.
    pub id: i64,
    /// The number the payment channel and the buyer see: unique, ASCII letters and digits, at
    /// most 32.
    pub number: String,
    /// The account that placed it; negative once the account was deleted ([`anonymize_in`]).
    pub user_id: i64,
    /// The product.
    pub product: String,
    /// What it buys.
    pub kind: Kind,
    /// The plan bought, by its ID; for add-on seats, the plan that ran.
    pub plan: String,
    /// Seats or codes; 1 otherwise.
    pub quantity: i64,
    /// Where it is paid: the payment channel's ID, `wechat-pay`, ...
    pub channel: String,
    /// The channel's id of the transaction, once it has one.
    pub channel_ref: Option<String>,
    /// What is paid, in the currency's minor unit (fen, cents).
    pub amount: i64,
    /// The list price of all it buys.
    pub list_amount: i64,
    /// The price of all it buys, before credit: the lowest allowed.
    pub price: i64,
    /// The credit of an upgrade: what the lower tier's time left was worth when it was paid.
    pub credit: i64,
    /// ISO 4217 currency code, `CNY`.
    pub currency: String,
    /// Its price is an offer price or one the account kept: paying keeps it for the account
    /// and the plan ([`crate::sales`]).
    pub offer: bool,
    /// The coupon it used, canonical.
    pub coupon: Option<String>,
    /// An upgrade: the tier it replaced. Add-on seats: the extra seats and their end before,
    /// `<seats>@<until>`, for a refund.
    pub replaces: Option<String>,
    /// An upgrade: when the new tier's time ends; add-on seats: when they end.
    pub ends_at: Option<i64>,
    /// Where it stands.
    pub status: Status,
    /// When it was placed, UNIX seconds.
    pub created_at: i64,
    /// Its last change (payment, closing, refund), UNIX seconds.
    pub updated_at: i64,
    /// When it was paid, UNIX seconds; `None` while pending or once closed unpaid.
    pub paid_at: Option<i64>,
    /// When it is closed unless paid; `None` for orders placed before payment channels.
    pub expires_at: Option<i64>,
    /// The channel's method the buyer chose, once paying started.
    pub pay_method: Option<String>,
    /// The QR code's payload of a method that shows one, to show it again while the order is
    /// open.
    pub pay_qr: Option<String>,
    /// When the payment watcher asks the channel about it next, while it is pending.
    pub next_check_at: Option<i64>,
    /// How often the watcher asked the channel.
    pub checks: i64,
    /// The mandate (auto-renewal) whose period it pays, if any ([`crate::mandates`]).
    pub mandate_id: Option<i64>,
    /// A renewal of an organization's plan: the add-on seats it renews with the plan until the
    /// end of the period (`replaces` then holds the seats and their end before); 0 otherwise.
    pub seats: i64,
}

impl Order {
    /// Whether the order is pending and its time to be paid is over at `now`.
    pub fn expired(&self, now: i64) -> bool {
        self.status == Status::Pending && self.expires_at.is_some_and(|at| at <= now)
    }

    /// Whether it costs nothing and needs no payment channel.
    pub fn is_free(&self) -> bool {
        self.channel == FREE_CHANNEL
    }

    /// The price of one: of the plan, of each code; the seats together.
    pub fn unit_price(&self) -> i64 {
        if self.kind == Kind::Codes && self.quantity > 0 {
            self.price / self.quantity
        } else {
            self.price
        }
    }
}

/// Input of [`create`].
#[derive(Debug, Clone, Copy)]
pub struct NewOrder<'a> {
    /// The account that places it.
    pub user_id: i64,
    /// A product on sale.
    pub product: &'a str,
    /// What it buys.
    pub kind: Kind,
    /// The plan bought; ignored for add-on seats.
    pub plan: &'a str,
    /// Seats or codes; 1 otherwise.
    pub quantity: i64,
    /// The currency, one of the sale's.
    pub currency: &'a str,
    /// The coupon the buyer typed, if any.
    pub coupon: Option<&'a str>,
    /// Where it is paid: 1 to 32 lower-case letters, digits, `-` and `_`.
    pub channel: &'a str,
}

const COLUMNS: &str = "id, number, user_id, product, kind, plan, quantity, channel, channel_ref, \
     amount, list_amount, price, credit, currency, offer, coupon, replaces, ends_at, status, \
     created_at, updated_at, expires_at, pay_method, pay_qr, next_check_at, checks, mandate_id, \
     seats, paid_at";

#[derive(FromRow)]
struct OrderRow {
    id: i64,
    number: Option<db::Text>,
    user_id: i64,
    product: db::Text,
    kind: db::Text,
    plan: db::Text,
    quantity: i64,
    channel: db::Text,
    channel_ref: Option<db::Text>,
    amount: i64,
    list_amount: i64,
    price: i64,
    credit: i64,
    currency: db::Text,
    offer: i64,
    coupon: Option<db::Text>,
    replaces: Option<db::Text>,
    ends_at: Option<i64>,
    status: db::Text,
    created_at: i64,
    updated_at: i64,
    expires_at: Option<i64>,
    pay_method: Option<db::Text>,
    pay_qr: Option<db::Text>,
    next_check_at: Option<i64>,
    checks: i64,
    mandate_id: Option<i64>,
    seats: i64,
    paid_at: Option<i64>,
}

impl TryFrom<OrderRow> for Order {
    type Error = Error;

    fn try_from(row: OrderRow) -> Result<Self> {
        let damaged = |what: &str| {
            Error::Database(sqlx::Error::Decode(
                format!("order {} has an unknown {what}", row.id).into(),
            ))
        };
        let status = Status::parse(&row.status).ok_or_else(|| damaged("status"))?;
        let kind = Kind::parse(&row.kind).ok_or_else(|| damaged("kind"))?;
        Ok(Self {
            id: row.id,
            number: row
                .number
                .map_or_else(|| format!("G{}", row.id), |text| text.0),
            user_id: row.user_id,
            product: row.product.0,
            kind,
            plan: row.plan.0,
            quantity: row.quantity,
            channel: row.channel.0,
            channel_ref: row.channel_ref.map(|text| text.0),
            amount: row.amount,
            list_amount: row.list_amount,
            price: row.price,
            credit: row.credit,
            currency: row.currency.0,
            offer: row.offer != 0,
            coupon: row.coupon.map(|text| text.0),
            replaces: row.replaces.map(|text| text.0),
            ends_at: row.ends_at,
            status,
            created_at: row.created_at,
            updated_at: row.updated_at,
            paid_at: row.paid_at,
            expires_at: row.expires_at,
            pay_method: row.pay_method.map(|text| text.0),
            pay_qr: row.pay_qr.map(|text| text.0),
            next_check_at: row.next_check_at,
            checks: row.checks,
            mandate_id: row.mandate_id,
            seats: row.seats,
        })
    }
}

/// Whether `channel` is a valid channel ID.
fn is_channel(channel: &str) -> bool {
    !channel.is_empty()
        && channel.len() <= 32
        && channel
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Places a pending order of `new` at its quote now ([`quotes`]), and holds the use of the
/// coupon its price takes. A refusal of the quote is returned as it is.
pub async fn create(
    pool: &Pool,
    products: &Products,
    new: &NewOrder<'_>,
    now: i64,
) -> Result<std::result::Result<Order, Refusal>> {
    if !is_channel(new.channel) {
        return Err(Error::InvalidOrder(
            "the channel must be 1 to 32 lower-case letters, digits, '-' and '_'",
        ));
    }
    let ask = Ask {
        product: new.product,
        kind: new.kind,
        plan: new.plan,
        quantity: new.quantity,
        currency: new.currency,
        coupon: new.coupon,
    };
    let mut tx = db::begin_immediate(pool).await?;
    let quote = match quotes::quote_in(&mut tx, products, Some(new.user_id), &ask, now).await? {
        Ok(quote) => quote,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let order = insert_in(&mut tx, new.user_id, &quote, new.channel, now).await?;
    tx.commit().await?;
    Ok(Ok(order))
}

/// Why [`create_checked`] placed no order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The quote refused: see [`Refusal`].
    Quote(Refusal),
    /// The product's plugin refused (`may-buy`), with its reason for the buyer.
    Plugin(hooks::Refusal),
}

/// Places a pending order of `new` as [`create`] does, after asking the product's plugin
/// whether the account may buy it at its quote now (`may-buy`, when the plugin exports it), as
/// `asking` says (a bare [`hooks::Client`] asks in English, without auto-renewal). Checkout uses this.
pub async fn create_checked(
    pool: &Pool,
    products: &Products,
    new: &NewOrder<'_>,
    asking: impl Into<hooks::Asking>,
    now: i64,
) -> Result<std::result::Result<Order, Refused>> {
    let asking = asking.into();
    if products.hooks().exports(new.product).may_buy {
        let ask = Ask {
            product: new.product,
            kind: new.kind,
            plan: new.plan,
            quantity: new.quantity,
            currency: new.currency,
            coupon: new.coupon,
        };
        let quote = match quotes::quote(pool, products, Some(new.user_id), &ask, now).await? {
            Ok(quote) => quote,
            Err(refusal) => return Ok(Err(Refused::Quote(refusal))),
        };
        let (organization, acting) = hooks::buyer_of(pool, new.user_id).await?;
        let purchase = hooks::Purchase {
            user_id: new.user_id,
            kind: hooks::OrderKind::of_kind(
                quote.kind,
                products
                    .plan(new.product, &quote.plan)
                    .map(|(_, plan)| plan),
            ),
            plan: quote.plan.clone(),
            tier: quote.tier.clone(),
            quantity: quote.quantity,
            channel: new.channel.to_owned(),
            amount: quote.amount,
            currency: quote.currency.clone(),
            client: asking.client,
            organization,
            acting,
            auto_renew: asking.auto_renew,
            coupon: new.coupon.map(str::to_owned),
            language: asking.language,
        };
        if let Err(refusal) = hooks::may_buy(products, new.product, &purchase).await? {
            return Ok(Err(Refused::Plugin(refusal)));
        }
    }
    Ok(create(pool, products, new, now)
        .await?
        .map_err(Refused::Quote))
}

/// Inserts a pending order of `quote` for `user_id` inside `tx`, holding its coupon's use.
pub(crate) async fn insert_in(
    tx: &mut Tx,
    user_id: i64,
    quote: &Quote,
    channel: &str,
    now: i64,
) -> Result<Order> {
    let id = db::next_id(tx, "orders").await?;
    let coupon = (quote.basis == quotes::Basis::Coupon)
        .then(|| quote.coupon.clone())
        .flatten();
    let units = if quote.kind == Kind::Codes {
        quote.quantity
    } else {
        1
    };
    let free = channel == FREE_CHANNEL;
    let order = Order {
        id,
        number: new_number('G', id),
        user_id,
        product: quote.product.clone(),
        kind: quote.kind,
        plan: quote.plan.clone(),
        quantity: quote.quantity,
        channel: channel.to_owned(),
        channel_ref: None,
        amount: quote.amount,
        list_amount: quote.list * units,
        price: quote.subtotal,
        credit: quote.credit,
        currency: quote.currency.clone(),
        offer: quote.keeps_price(),
        coupon,
        replaces: quote.replaces.clone(),
        ends_at: quote.until,
        status: Status::Pending,
        created_at: now,
        updated_at: now,
        paid_at: None,
        expires_at: Some(now + PAY_SECS),
        pay_method: None,
        pay_qr: None,
        next_check_at: (!free).then_some(now + FIRST_CHECK_SECS),
        checks: 0,
        mandate_id: None,
        seats: 0,
    };
    sqlx::query(
        "INSERT INTO orders (id, number, user_id, product, kind, plan, quantity, channel, \
         channel_ref, amount, list_amount, price, credit, currency, offer, coupon, replaces, \
         ends_at, status, created_at, updated_at, expires_at, next_check_at, checks) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, 0)",
    )
    .bind(order.id)
    .bind(&order.number)
    .bind(order.user_id)
    .bind(&order.product)
    .bind(order.kind.as_str())
    .bind(&order.plan)
    .bind(order.quantity)
    .bind(&order.channel)
    .bind(order.amount)
    .bind(order.list_amount)
    .bind(order.price)
    .bind(order.credit)
    .bind(&order.currency)
    .bind(i64::from(order.offer))
    .bind(order.coupon.as_deref())
    .bind(order.replaces.as_deref())
    .bind(order.ends_at)
    .bind(now)
    .bind(now)
    .bind(order.expires_at)
    .bind(order.next_check_at)
    .execute(&mut **tx)
    .await?;
    if let Some(code) = &order.coupon {
        coupons::hold_in(
            tx,
            &order.product,
            code,
            user_id,
            order.id,
            quote.discount(),
            &order.currency,
            now,
        )
        .await?;
    }
    Ok(order)
}

/// Input of [`insert_plain_in`]: an order at a set amount, of no plan's quote.
pub(crate) struct Plain<'a> {
    pub user_id: i64,
    pub product: &'a str,
    /// What it pays for: a bill's number ([`crate::bills`]).
    pub plan: &'a str,
    pub amount: i64,
    pub currency: &'a str,
    pub channel: &'a str,
}

/// Inserts a pending order of `plain` inside `tx`: one at its amount, no coupon, no offer.
pub(crate) async fn insert_plain_in(tx: &mut Tx, plain: &Plain<'_>, now: i64) -> Result<Order> {
    if !is_channel(plain.channel) {
        return Err(Error::InvalidOrder(
            "the channel must be 1 to 32 lower-case letters, digits, '-' and '_'",
        ));
    }
    let quote = Quote {
        kind: Kind::Plan,
        product: plain.product.to_owned(),
        plan: plain.plan.to_owned(),
        tier: String::new(),
        currency: plain.currency.to_owned(),
        quantity: 1,
        list: plain.amount,
        offer: None,
        kept: None,
        coupon_price: None,
        coupon: None,
        basis: quotes::Basis::List,
        price: plain.amount,
        subtotal: plain.amount,
        credit: 0,
        amount: plain.amount,
        secs: None,
        until: None,
        replaces: None,
        licence_list: None,
        renewal: false,
        perpetual: false,
    };
    insert_in(tx, plain.user_id, &quote, plain.channel, now).await
}

/// Closes pending order `id` unpaid (cancelled, or its payment expired) and releases its
/// coupon. A bill that a mandate of bills was collecting with it goes back to its page when the
/// mandate no longer charges it (it ended meanwhile, [`crate::mandates`]); while it does, the
/// renewal job marks the failed collection. Returns `false` if it does not exist or is not
/// pending.
pub async fn close(pool: &Pool, id: i64, now: i64) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let closed = sqlx::query(
        "UPDATE orders SET status = 'closed', updated_at = ?, next_check_at = NULL \
         WHERE id = ? AND status = 'pending'",
    )
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if closed {
        coupons::release_in(&mut tx, id).await?;
        let paying: Option<(i64, i64, db::Text)> = sqlx::query_as(
            "SELECT mandate_id, user_id, plan FROM orders WHERE id = ? AND mandate_id IS NOT NULL",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((mandate, user, number)) = paying {
            sqlx::query(
                "UPDATE bills SET collection = NULL, updated_at = ? WHERE mandate_id = ? \
                 AND user_id = ? AND number = ? AND collection = 'collecting' \
                 AND NOT EXISTS (SELECT 1 FROM payment_mandates m WHERE m.id = ? \
                 AND m.renewal_order_id = ?)",
            )
            .bind(now)
            .bind(mandate)
            .bind(user)
            .bind(&number.0)
            .bind(mandate)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(closed)
}

/// What [`fulfil`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fulfilment {
    /// The order is paid now and what it bought given.
    Paid {
        /// The order, paid.
        order: Order,
        /// The account's entitlement afterwards; none for codes bought by an account without
        /// one.
        entitlement: Option<Box<Entitlement>>,
        /// Paying it kept its price for the account and the plan.
        locked: bool,
        /// What an upgrade did to the account's auto-renewal of a lower plan (D50).
        mandate: Option<crate::mandates::Followed>,
    },
    /// The order is paid now, but its account was deleted while the payment was under way:
    /// nothing was given, and the payment is to be refunded.
    PaidWithoutAccount(Order),
    /// The order was not pending (a channel that reports twice, or an order closed before):
    /// nothing changed.
    NotPending(Status),
    /// No such order.
    NotFound,
}

/// Marks pending order `id` paid, as its payment channel reported (`channel_ref`, the
/// channel's id of the transaction), and gives what it bought in the same write transaction
/// (see the module's documentation), written to the audit log with `client_ip`. An order
/// whose product or plan the configuration no longer has is refused ([`Error::InvalidOrder`])
/// and stays pending. The caller checks first that the channel's report is genuine and that
/// its amount is the order's.
pub async fn fulfil(
    pool: &Pool,
    products: &Products,
    id: i64,
    channel_ref: &str,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Fulfilment> {
    if channel_ref.is_empty() || channel_ref.len() > 128 {
        return Err(Error::InvalidOrder(
            "the channel's transaction id must be 1 to 128 bytes",
        ));
    }
    let adjust = adjust_for(pool, products, id, now).await?;
    let bonus = bonus_for(pool, products, id).await?;
    let mut tx = db::begin_immediate(pool).await?;
    let Some(mut order) = get_in(&mut tx, id).await? else {
        return Ok(Fulfilment::NotFound);
    };
    if order.status != Status::Pending {
        return Ok(Fulfilment::NotPending(order.status));
    }
    let Some(product) = products.find(&order.product) else {
        return Err(Error::InvalidOrder(
            "the order's product is not in the configuration",
        ));
    };
    let plan = product.plan(&order.plan);
    let pays_bill = bills::pays_bill(&order);
    if plan.is_none() && order.kind != Kind::Seats && !pays_bill {
        return Err(Error::InvalidOrder(
            "the order's plan is not in the configuration",
        ));
    }
    sqlx::query(
        "UPDATE orders SET status = 'paid', channel_ref = ?, updated_at = ?, paid_at = ?, \
         next_check_at = NULL WHERE id = ? AND status = 'pending'",
    )
    .bind(channel_ref)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    order.status = Status::Paid;
    order.channel_ref = Some(channel_ref.to_owned());
    order.updated_at = now;
    order.paid_at = Some(now);
    order.next_check_at = None;
    coupons::take_in(&mut tx, id, now).await?;
    let account: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE id = ?")
        .bind(order.user_id)
        .fetch_optional(&mut *tx)
        .await?;
    if account.is_none() {
        tx.commit().await?;
        return Ok(Fulfilment::PaidWithoutAccount(order));
    }
    crate::audit::record_in(
        &mut tx,
        &crate::audit::Record::new(order.user_id, "order.paid", Actor::Server)
            .client_ip(client_ip)
            .details(serde_json::json!({
                "order": order.id,
                "number": order.number,
                "product": order.product,
                "kind": order.kind.as_str(),
                "plan": order.plan,
                "amount": order.amount,
                "currency": order.currency,
                "channel": order.channel,
                "channel_ref": channel_ref,
            })),
        now,
    )
    .await?;
    let order_id = order.id;
    let source_ref = order_id.to_string();
    // The plugin adjusted the grant of the order's plan, if it is still that plan.
    let adjust = adjust
        .as_ref()
        .filter(|(plan, _)| *plan == order.plan)
        .map(|(_, adjust)| adjust);
    let grant = |plan, secs| NewGrant {
        source_ref: &source_ref,
        order_id: Some(order_id),
        secs,
        client_ip,
        adjust,
        ..NewGrant::of(product, plan, Source::Order, Actor::Server)
    };
    let entitlement = match (order.kind, plan) {
        _ if pays_bill => {
            bills::paid_in(&mut tx, &order, now).await?;
            entitlements::get_in(&mut tx, Some(product), order.user_id, &product.slug, now).await?
        }
        (Kind::Plan, Some(plan)) if plan.credits => {
            // The list price buys as many credits, and the plugin may add some; the quote
            // refused another currency than the account's, so a top-up in one is kept off the
            // balance for an admin to see.
            let bonus = bonus.unwrap_or_default();
            let top_up = credits::top_up_in(
                &mut tx,
                order.user_id,
                &order.product,
                &order.currency,
                order.list_amount.saturating_add(bonus.amount),
                order.id,
                bonus.note.as_deref(),
                now,
            )
            .await?;
            if bonus.amount > 0 && matches!(top_up, credits::TopUp::Added(_)) {
                crate::audit::record_in(
                    &mut tx,
                    &crate::audit::Record::new(order.user_id, "credits.bonus", Actor::Plugin)
                        .details(serde_json::json!({
                            "order": order.id,
                            "product": order.product,
                            "amount": bonus.amount,
                            "currency": order.currency,
                            "note": bonus.note,
                        })),
                    now,
                )
                .await?;
            }
            if let credits::TopUp::OtherCurrency(currency) = top_up {
                crate::audit::record_in(
                    &mut tx,
                    &crate::audit::Record::new(
                        order.user_id,
                        "credits.other_currency",
                        Actor::Server,
                    )
                    .details(serde_json::json!({
                        "order": order.id,
                        "currency": order.currency,
                        "credits": currency,
                    })),
                    now,
                )
                .await?;
            }
            entitlements::get_in(&mut tx, Some(product), order.user_id, &product.slug, now).await?
        }
        (Kind::Plan, Some(plan)) => {
            // A store purchase of several units grants the plan's time as many times over.
            let units = u32::try_from(order.quantity).unwrap_or(1).max(1);
            let multiplied = (units > 1 && !plan.is_perpetual()).then(|| {
                let (months, days) = adjust.map_or_else(
                    || hooks::plan_length(plan),
                    |adjust| (adjust.months, adjust.days),
                );
                Adjust {
                    months: months.saturating_mul(units),
                    days: days.saturating_mul(units),
                    seats: adjust.and_then(|adjust| adjust.seats),
                    note: adjust.and_then(|adjust| adjust.note.clone()),
                }
            });
            let new = NewGrant {
                adjust: multiplied.as_ref().or(adjust),
                ..grant(plan, None)
            };
            let (entitlement, granted) =
                entitlements::grant_in(&mut tx, order.user_id, &new, now).await?;
            if order.seats > 0 {
                Some(
                    renew_seats_in(
                        &mut tx,
                        products,
                        &mut order,
                        &entitlement,
                        granted.ends_at,
                        now,
                    )
                    .await?,
                )
            } else {
                Some(entitlement)
            }
        }
        (Kind::Upgrade, Some(plan)) if plan.is_perpetual() => {
            // The licence moves to the higher tier, and the update period starts again with
            // the higher plan's: the lower tiers' update time is cut, not credited (D44).
            let rank = product.tier(&plan.tier).map_or(0, |tier| tier.rank);
            let licence =
                quotes::licence_upgrade_in(&mut tx, product, order.user_id, rank, now).await?;
            if let Some(licence) = &licence {
                entitlements::cut_in(&mut tx, &licence.cut, order.id).await?;
            }
            let (entitlement, granted) =
                entitlements::grant_in(&mut tx, order.user_id, &grant(plan, None), now).await?;
            order.ends_at = Some(granted.ends_at);
            order.replaces = licence.map(|licence| licence.tier).or(order.replaces);
            sqlx::query("UPDATE orders SET ends_at = ?, replaces = ? WHERE id = ?")
                .bind(order.ends_at)
                .bind(order.replaces.as_deref())
                .bind(order.id)
                .execute(&mut *tx)
                .await?;
            Some(entitlement)
        }
        (Kind::Upgrade, Some(plan)) => {
            let Some(sale) = &product.sale else {
                return Err(Error::InvalidOrder("the order's product is not on sale"));
            };
            let rank = product.tier(&plan.tier).map_or(0, |tier| tier.rank);
            let upgrade = quotes::upgrade_in(
                &mut tx,
                product,
                sale,
                order.user_id,
                rank,
                &plan.tier,
                &order.currency,
                now,
            )
            .await?;
            let list = sale
                .price(&plan.id, &order.currency)
                .unwrap_or(order.list_amount);
            let plan_secs = match adjust {
                Some(adjust) => adjust.end(now) - now,
                None => plan.length().end(now) - now,
            };
            let secs =
                quotes::upgrade_secs(plan_secs, list, order.price, order.amount, upgrade.credit)
                    + upgrade.converted;
            entitlements::cut_in(&mut tx, &upgrade.cut, order.id).await?;
            let entitlement =
                entitlements::grant_in(&mut tx, order.user_id, &grant(plan, Some(secs)), now)
                    .await?
                    .0;
            order.credit = upgrade.credit;
            order.ends_at = Some(upgrade.start.saturating_add(secs));
            order.replaces = upgrade.replaces.or(order.replaces);
            sqlx::query("UPDATE orders SET credit = ?, ends_at = ?, replaces = ? WHERE id = ?")
                .bind(order.credit)
                .bind(order.ends_at)
                .bind(order.replaces.as_deref())
                .bind(order.id)
                .execute(&mut *tx)
                .await?;
            Some(entitlement)
        }
        (Kind::Seats, _) => {
            let entitlement = add_seats_in(&mut tx, products, &mut order, now).await?;
            // A renewal placed before counts the seats held then (D43).
            crate::mandates::seats_changed_in(&mut tx, order.user_id, &order.product, now).await?;
            Some(entitlement)
        }
        (Kind::Codes, Some(plan)) => {
            let name = format!("order-{}", order.id);
            let size = u32::try_from(order.quantity)
                .map_err(|_| Error::InvalidOrder("the order buys too many codes"))?;
            codes::create_in(
                &mut tx,
                products,
                &codes::NewBatch {
                    name: &name,
                    product: &product.slug,
                    plan: &plan.id,
                    size,
                    actor: Actor::Server,
                },
                Some(Gift {
                    order_id: order.id,
                    owner_id: order.user_id,
                }),
                now,
            )
            .await?;
            entitlements::get_in(&mut tx, Some(product), order.user_id, &product.slug, now).await?
        }
        (_, None) => {
            return Err(Error::InvalidOrder(
                "the order's plan is not in the configuration",
            ));
        }
    };
    let locked = order.offer && sales::lock_in(&mut tx, &order, now).await?;
    // A mandate of a lower plan follows the upgrade, at the price kept just now (D50).
    let mandate = match (order.kind, &entitlement) {
        (Kind::Upgrade, Some(entitlement)) => {
            // A perpetual licence's time paid is its update period (D44), which a mandate of
            // its updates renews from.
            let until = if plan.is_some_and(|plan| plan.is_perpetual()) {
                entitlement.updates_end()
            } else {
                entitlement.paid_until
            };
            crate::mandates::follow_upgrade_in(&mut tx, products, &order, until, now).await?
        }
        _ => None,
    };
    events::queue_in(
        &mut tx,
        order.user_id,
        &order.product,
        &Event::OrderPaid {
            order: order.id,
            number: order.number.clone(),
            order_kind: hooks::OrderKind::of(&order, products).as_str().to_owned(),
            plan: order.plan.clone(),
            quantity: order.quantity,
            amount: order.amount,
            currency: order.currency.clone(),
            channel: order.channel.clone(),
        },
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Fulfilment::Paid {
        order,
        entitlement: entitlement.map(Box::new),
        locked,
        mandate,
    })
}

/// The credits the plugin of pending order `id`'s product adds to the top-up the order pays
/// for (`top-up-bonus`): for orders of a credits plan whose plugin exports the hook. Asked
/// before the order is fulfilled, outside its transaction.
async fn bonus_for(pool: &Pool, products: &Products, id: i64) -> Result<Option<hooks::Bonus>> {
    let Some(order) = get(pool, id).await? else {
        return Ok(None);
    };
    let credits = products
        .plan(&order.product, &order.plan)
        .is_some_and(|(_, plan)| plan.credits);
    if order.status != Status::Pending || order.kind != Kind::Plan || !credits {
        return Ok(None);
    }
    let top_up = hooks::TopUp {
        user_id: order.user_id,
        plan: order.plan.clone(),
        order_id: order.id,
        credits: order.list_amount,
        paid: order.amount,
        currency: order.currency.clone(),
    };
    hooks::top_up_bonus(products, &order.product, &top_up).await
}

/// What the plugin of pending order `id`'s product makes of the grant the order would give
/// (`adjust-grant`), with the plan it is for: for orders of a plan or an upgrade whose plugin
/// exports the hook. Asked before the order is fulfilled, outside its transaction.
async fn adjust_for(
    pool: &Pool,
    products: &Products,
    id: i64,
    now: i64,
) -> Result<Option<(String, Adjust)>> {
    let Some(order) = get(pool, id).await? else {
        return Ok(None);
    };
    if order.status != Status::Pending || !matches!(order.kind, Kind::Plan | Kind::Upgrade) {
        return Ok(None);
    }
    let Some((product, plan)) = products
        .plan(&order.product, &order.plan)
        .filter(|(_, plan)| !plan.credits)
    else {
        return Ok(None);
    };
    let new = NewGrant {
        source_ref: &order.id.to_string(),
        order_id: Some(order.id),
        ..NewGrant::of(product, plan, Source::Order, Actor::Server)
    };
    Ok(
        entitlements::adjust_for(pool, products, order.user_id, &new, now)
            .await?
            .map(|adjust| (order.plan.clone(), adjust)),
    )
}

/// Adds the seats of paid order `order` to its account's entitlement inside `tx`: as many
/// more extra seats, until the later of the order's end and theirs. Records the seats before
/// in the order, for a refund.
async fn add_seats_in(
    tx: &mut Tx,
    products: &Products,
    order: &mut Order,
    now: i64,
) -> Result<Entitlement> {
    let product = products.find(&order.product);
    let Some(before) =
        entitlements::get_in(tx, product, order.user_id, &order.product, now).await?
    else {
        return Err(Error::InvalidOrder(
            "the account has no entitlement to add seats to",
        ));
    };
    let until_before = before.extra_seats_until.filter(|until| *until > now);
    let held = if until_before.is_some() {
        before.extra_seats
    } else {
        0
    };
    let seats = (held + order.quantity).min(entitlements::MAX_SEATS - 1);
    let until = order.ends_at.unwrap_or(now).max(until_before.unwrap_or(0));
    sqlx::query(
        "UPDATE entitlements SET extra_seats = ?, extra_seats_until = ?, updated_at = ? \
         WHERE user_id = ? AND product = ?",
    )
    .bind(seats)
    .bind(until)
    .bind(now)
    .bind(order.user_id)
    .bind(&order.product)
    .execute(&mut **tx)
    .await?;
    order.replaces = Some(format!("{held}@{}", until_before.unwrap_or(0)));
    sqlx::query("UPDATE orders SET replaces = ? WHERE id = ?")
        .bind(order.replaces.as_deref())
        .bind(order.id)
        .execute(&mut **tx)
        .await?;
    crate::audit::record_in(
        tx,
        &crate::audit::Record::new(order.user_id, "entitlement.seats_added", Actor::Server)
            .details(serde_json::json!({
                "product": order.product,
                "order": order.id,
                "seats": order.quantity,
                "extra_seats": seats,
                "until": until,
            })),
        now,
    )
    .await?;
    entitlements::get_in(tx, product, order.user_id, &order.product, now)
        .await?
        .ok_or(Error::InvalidOrder("the entitlement went away"))
}

/// Renews the add-on seats of paid renewal `order` inside `tx`, after its plan was granted
/// (`entitlement`, the grant ending `ends_at`): the entitlement keeps at least the order's
/// seats until the later of that end and the end it had. Records the seats before in the
/// order, for a refund, as an order of seats does.
async fn renew_seats_in(
    tx: &mut Tx,
    products: &Products,
    order: &mut Order,
    entitlement: &Entitlement,
    ends_at: i64,
    now: i64,
) -> Result<Entitlement> {
    let until_before = entitlement.extra_seats_until.filter(|until| *until > now);
    let held = if until_before.is_some() {
        entitlement.extra_seats
    } else {
        0
    };
    let seats = held
        .max(order.seats)
        .min(entitlements::MAX_SEATS - entitlement.base_seats)
        .max(0);
    let until = ends_at
        .max(entitlement.tier_until)
        .max(until_before.unwrap_or(0));
    sqlx::query(
        "UPDATE entitlements SET extra_seats = ?, extra_seats_until = ?, updated_at = ? \
         WHERE user_id = ? AND product = ?",
    )
    .bind(seats)
    .bind(until)
    .bind(now)
    .bind(order.user_id)
    .bind(&order.product)
    .execute(&mut **tx)
    .await?;
    order.replaces = Some(format!("{held}@{}", until_before.unwrap_or(0)));
    sqlx::query("UPDATE orders SET replaces = ? WHERE id = ?")
        .bind(order.replaces.as_deref())
        .bind(order.id)
        .execute(&mut **tx)
        .await?;
    crate::audit::record_in(
        tx,
        &crate::audit::Record::new(order.user_id, "entitlement.seats_renewed", Actor::Server)
            .details(serde_json::json!({
                "product": order.product,
                "order": order.id,
                "seats": order.seats,
                "extra_seats": seats,
                "until": until,
            })),
        now,
    )
    .await?;
    let product = products.find(&order.product);
    entitlements::get_in(tx, product, order.user_id, &order.product, now)
        .await?
        .ok_or(Error::InvalidOrder("the entitlement went away"))
}

/// Order `id` inside a transaction or on a connection.
pub(crate) async fn get_in(conn: &mut sqlx::AnyConnection, id: i64) -> Result<Option<Order>> {
    let sql = format!("SELECT {COLUMNS} FROM orders WHERE id = ?");
    let row: Option<OrderRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    row.map(Order::try_from).transpose()
}

/// Order `id`, if it exists.
pub async fn get(pool: &Pool, id: i64) -> Result<Option<Order>> {
    let mut conn = pool.acquire().await?;
    get_in(&mut conn, id).await
}

/// The order of number `number`, if there is one.
pub async fn by_number(pool: &Pool, number: &str) -> Result<Option<Order>> {
    let sql = format!("SELECT {COLUMNS} FROM orders WHERE number = ?");
    let row: Option<OrderRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(number)
        .fetch_optional(pool)
        .await?;
    row.map(Order::try_from).transpose()
}

/// The order of `channel` that the channel's transaction `channel_ref` paid, if there is one.
pub async fn by_channel_ref(
    pool: &Pool,
    channel: &str,
    channel_ref: &str,
) -> Result<Option<Order>> {
    let sql = format!("SELECT {COLUMNS} FROM orders WHERE channel = ? AND channel_ref = ?");
    let row: Option<OrderRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(channel)
        .bind(channel_ref)
        .fetch_optional(pool)
        .await?;
    row.map(Order::try_from).transpose()
}

/// Notes that paying pending order `id` started with the channel's `method`, with the QR
/// code's payload `qr` of a method that shows one. Returns `false` if the order is not pending.
pub async fn set_payment(
    pool: &Pool,
    id: i64,
    method: &str,
    qr: Option<&str>,
    now: i64,
) -> Result<bool> {
    if method.is_empty()
        || method.len() > 32
        || qr.is_some_and(|qr| qr.is_empty() || qr.len() > 1024)
    {
        return Err(Error::InvalidOrder(
            "a method has 1 to 32 bytes and a QR code's payload 1 to 1024",
        ));
    }
    Ok(sqlx::query(
        "UPDATE orders SET pay_method = ?, pay_qr = ?, updated_at = ? \
         WHERE id = ? AND status = 'pending'",
    )
    .bind(method)
    .bind(qr)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// The pending orders of payment channels whose check is due at `now`, the longest waiting
/// first: at most `limit`.
pub async fn due(pool: &Pool, now: i64, limit: i64) -> Result<Vec<Order>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM orders WHERE status = 'pending' AND next_check_at <= ? \
         AND channel <> ? ORDER BY next_check_at, id LIMIT ?"
    );
    let rows: Vec<OrderRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(now)
        .bind(FREE_CHANNEL)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(Order::try_from).collect()
}

/// Notes a check of pending order `id` at its channel: one more, and the next at `next`.
pub async fn checked(pool: &Pool, id: i64, next: i64) -> Result<()> {
    sqlx::query(
        "UPDATE orders SET checks = checks + 1, next_check_at = ? \
         WHERE id = ? AND status = 'pending'",
    )
    .bind(next)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Opens closed order `id` again, pending, because its channel reports a payment that came
/// after it was closed: the money is taken, so the order is to be fulfilled after all. The use
/// of its coupon that closing released is held again, so that paying takes it. Returns `false`
/// if it was not closed.
pub async fn reopen(pool: &Pool, id: i64, now: i64) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(order) = get_in(&mut tx, id).await? else {
        return Ok(false);
    };
    let opened = sqlx::query(
        "UPDATE orders SET status = 'pending', updated_at = ? WHERE id = ? AND status = 'closed'",
    )
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !opened {
        return Ok(false);
    }
    if let Some(code) = &order.coupon {
        coupons::release_in(&mut tx, id).await?;
        coupons::hold_in(
            &mut tx,
            &order.product,
            code,
            order.user_id,
            id,
            order.list_amount - order.price,
            &order.currency,
            now,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// The orders of account `user_id`, newest first.
pub async fn of_user(pool: &Pool, user_id: i64) -> Result<Vec<Order>> {
    let sql = format!("SELECT {COLUMNS} FROM orders WHERE user_id = ? ORDER BY id DESC");
    let rows: Vec<OrderRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(Order::try_from).collect()
}

/// The latest orders of every account, newest first: at most `limit`, those of `status` if
/// given, before order `before` if given (for paging).
pub async fn latest(
    pool: &Pool,
    status: Option<Status>,
    before: Option<i64>,
    limit: i64,
) -> Result<Vec<Order>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM orders WHERE (? IS NULL OR status = ?) AND (? IS NULL OR id < ?) \
         ORDER BY id DESC LIMIT ?"
    );
    let status = status.map(Status::as_str);
    let rows: Vec<OrderRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(status)
        .bind(status)
        .bind(before)
        .bind(before)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(Order::try_from).collect()
}

/// Anonymizes the orders, refunds, coupon uses, mandates and store receipts of account
/// `user_id`, which is deleted in `tx`: one random negative number, the same in each, replaces
/// the account. Amounts, times and the channels' transaction ids stay.
pub(crate) async fn anonymize_in(tx: &mut Tx, user_id: i64) -> Result<()> {
    let anonymous = -rand::rng().random_range(1..i64::MAX);
    credits::anonymize_in(tx, user_id, anonymous).await?;
    for table in [
        "orders",
        "refunds",
        "coupon_uses",
        "payment_mandates",
        "payment_receipts",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET user_id = ? WHERE user_id = ?"
        )))
        .bind(anonymous)
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Deletes the orders of deleted accounts, with their refunds (those of payment channels too),
/// coupon uses and mandate moves, whose last change is `retention_years` before `now` or earlier, and their
/// mandates and store receipts as old. Returns how many orders there were.
pub async fn purge(pool: &Pool, retention_years: u32, now: i64) -> Result<u64> {
    let cutoff = now.saturating_sub(i64::from(retention_years).saturating_mul(YEAR_SECS));
    let gone = "updated_at <= ? AND (user_id < 0 \
                OR NOT EXISTS (SELECT 1 FROM users WHERE users.id = orders.user_id))";
    let mut tx = db::begin_immediate(pool).await?;
    for table in [
        "refunds",
        "coupon_uses",
        "payment_refunds",
        "mandate_upgrades",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE order_id IN (SELECT id FROM orders WHERE {gone})"
        )))
        .bind(cutoff)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "DELETE FROM payment_receipts WHERE updated_at <= ? AND (user_id < 0 \
         OR NOT EXISTS (SELECT 1 FROM users WHERE users.id = payment_receipts.user_id))",
    )
    .bind(cutoff)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM payment_mandates WHERE updated_at <= ? AND state IN ('cancelled', 'ended') \
         AND cancel_at IS NULL AND (user_id < 0 \
         OR NOT EXISTS (SELECT 1 FROM users WHERE users.id = payment_mandates.user_id))",
    )
    .bind(cutoff)
    .execute(&mut *tx)
    .await?;
    let purged = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM orders WHERE {gone}"
    )))
    .bind(cutoff)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(purged)
}
