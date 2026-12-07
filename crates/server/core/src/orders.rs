//! Orders (`orders` table): what an account bought, through which payment channel, and for how
//! much.
//!
//! - **An order** starts [`Status::Pending`] when the account asks to pay, and the payment
//!   channel's answer settles it ([`settle`]): paid, or closed unpaid; a paid order may be
//!   refunded later. The grant of a paid order names it (`source = order`, `source_ref` its
//!   id, [`crate::entitlements`]).
//! - **Fulfilment.** [`fulfil`] marks a pending order paid and gives what it bought in the same
//!   write transaction: a grant of its plan and, for an order below the list price, the lock of
//!   that price ([`crate::sales`]).
//! - **Retention.** Transaction records must be kept for three years at least from the
//!   transaction's completion, so an order does not go with its account: `user_id` has no
//!   foreign key (ids are never reused), and [`purge`], which the janitor runs, deletes the
//!   orders of deleted accounts [`RETENTION_SECS`] after their last change. The orders of a
//!   live account stay.

use std::net::IpAddr;

use sqlx::FromRow;

use crate::{
    audit::Actor,
    db::{self, Pool},
    entitlements::{self, Entitlement, NewGrant, Source},
    error::{Error, Result},
    products::Products,
    sales,
};

/// How long the orders of a deleted account are kept after their last change, in seconds
/// (1096 days: three years, a leap day included).
pub const RETENTION_SECS: i64 = 1096 * 24 * 60 * 60;

/// Where an order stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Waiting for its payment.
    Pending,
    /// Paid.
    Paid,
    /// Paid, then refunded.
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

    /// The status an order must have to move to this one: a pending order is paid or closed,
    /// a paid one refunded. `None` for [`Status::Pending`], which no order moves to.
    fn before(self) -> Option<Self> {
        match self {
            Self::Pending => None,
            Self::Paid | Self::Closed => Some(Self::Pending),
            Self::Refunded => Some(Self::Paid),
        }
    }
}

/// An order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    /// Row id.
    pub id: i64,
    /// The account that placed it, which may be deleted.
    pub user_id: i64,
    /// The product.
    pub product: String,
    /// The plan bought, by its ID.
    pub plan: String,
    /// Where it is paid: the payment channel's ID, `wechat-pay`, ...
    pub channel: String,
    /// The channel's id of the transaction, once it has one.
    pub channel_ref: Option<String>,
    /// The price in the currency's minor unit (fen, cents).
    pub amount: i64,
    /// ISO 4217 currency code, `CNY`.
    pub currency: String,
    /// The amount is below the list price (a launch offer, or the account's locked price):
    /// paying the order locks it for the account and the plan ([`crate::sales`]).
    pub offer: bool,
    /// Where it stands.
    pub status: Status,
    /// When it was placed, UNIX seconds.
    pub created_at: i64,
    /// The last change of its status, UNIX seconds.
    pub updated_at: i64,
}

/// Input of [`create`].
#[derive(Debug, Clone, Copy)]
pub struct NewOrder<'a> {
    /// The account that places it.
    pub user_id: i64,
    /// A product of the configuration.
    pub product: &'a str,
    /// The plan bought: one of the product's.
    pub plan: &'a str,
    /// Where it is paid: 1 to 32 lower-case letters, digits, `-` and `_`.
    pub channel: &'a str,
    /// The price in the currency's minor unit, 0 or more.
    pub amount: i64,
    /// ISO 4217 currency code: three upper-case letters.
    pub currency: &'a str,
    /// The amount is below the list price ([`crate::sales::Quote::is_offer`]).
    pub offer: bool,
}

const COLUMNS: &str = "id, user_id, product, plan, channel, channel_ref, amount, currency, offer, \
                       status, created_at, updated_at";

#[derive(FromRow)]
struct OrderRow {
    id: i64,
    user_id: i64,
    product: db::Text,
    plan: db::Text,
    channel: db::Text,
    channel_ref: Option<db::Text>,
    amount: i64,
    currency: db::Text,
    offer: i64,
    status: db::Text,
    created_at: i64,
    updated_at: i64,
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
        Ok(Self {
            id: row.id,
            user_id: row.user_id,
            product: row.product.0,
            plan: row.plan.0,
            channel: row.channel.0,
            channel_ref: row.channel_ref.map(|text| text.0),
            amount: row.amount,
            currency: row.currency.0,
            offer: row.offer != 0,
            status,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

/// Places a pending order of a plan of `products`.
pub async fn create(
    pool: &Pool,
    products: &Products,
    new: &NewOrder<'_>,
    now: i64,
) -> Result<Order> {
    if products.plan(new.product, new.plan).is_none() {
        return Err(Error::InvalidOrder(
            "the plan is not one of a product of the configuration",
        ));
    }
    if new.channel.is_empty()
        || new.channel.len() > 32
        || !new
            .channel
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(Error::InvalidOrder(
            "the channel must be 1 to 32 lower-case letters, digits, '-' and '_'",
        ));
    }
    if new.amount < 0 {
        return Err(Error::InvalidOrder("the amount must not be negative"));
    }
    if new.currency.len() != 3 || !new.currency.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(Error::InvalidOrder(
            "the currency must be an ISO 4217 code, three upper-case letters",
        ));
    }
    let mut tx = db::begin_immediate(pool).await?;
    let id = db::next_id(&mut tx, "orders").await?;
    sqlx::query(
        "INSERT INTO orders (id, user_id, product, plan, channel, channel_ref, amount, currency, \
         offer, status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?, 'pending', ?, ?)",
    )
    .bind(id)
    .bind(new.user_id)
    .bind(new.product)
    .bind(new.plan)
    .bind(new.channel)
    .bind(new.amount)
    .bind(new.currency)
    .bind(i64::from(new.offer))
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Order {
        id,
        user_id: new.user_id,
        product: new.product.to_owned(),
        plan: new.plan.to_owned(),
        channel: new.channel.to_owned(),
        channel_ref: None,
        amount: new.amount,
        currency: new.currency.to_owned(),
        offer: new.offer,
        status: Status::Pending,
        created_at: now,
        updated_at: now,
    })
}

/// Moves order `id` to `status`, as its payment channel reported: a pending order is paid or
/// closed, a paid one refunded. `channel_ref`, the channel's id of the transaction, is kept if
/// given. Returns `false` if the order does not exist or cannot move to `status` (nothing
/// changed); a channel that reports twice gets `false` the second time.
pub async fn settle(
    pool: &Pool,
    id: i64,
    status: Status,
    channel_ref: Option<&str>,
    now: i64,
) -> Result<bool> {
    let Some(before) = status.before() else {
        return Ok(false);
    };
    if channel_ref.is_some_and(|text| text.is_empty() || text.len() > 128) {
        return Err(Error::InvalidOrder(
            "the channel's transaction id must be 1 to 128 bytes",
        ));
    }
    let mut tx = db::begin_immediate(pool).await?;
    let settled = sqlx::query(
        "UPDATE orders SET status = ?, channel_ref = COALESCE(?, channel_ref), updated_at = ? \
         WHERE id = ? AND status = ?",
    )
    .bind(status.as_str())
    .bind(channel_ref)
    .bind(now)
    .bind(id)
    .bind(before.as_str())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(settled)
}

/// What [`fulfil`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fulfilment {
    /// The order is paid now and its plan granted: the order and the entitlement afterwards.
    Paid {
        /// The order, paid.
        order: Order,
        /// The account's entitlement, with the order's plan added.
        entitlement: Entitlement,
        /// Paying it locked its price for the account and the plan.
        locked: bool,
    },
    /// The order is paid now, but its account was deleted while the payment was under way:
    /// nothing was granted, and the payment is to be refunded.
    PaidWithoutAccount(Order),
    /// The order was not pending (a channel that reports twice, or an order closed before):
    /// nothing changed.
    NotPending(Status),
    /// No such order.
    NotFound,
}

/// Marks pending order `id` paid, as its payment channel reported (`channel_ref`, the
/// channel's id of the transaction), and gives what it bought in the same write transaction:
/// a grant of its plan (`source = order`, `source_ref` the order id, written to the audit log
/// with `client_ip`) and, for an order below the list price, the lock of its price
/// ([`crate::sales`]) unless the account holds one for the plan and currency. The plan is
/// looked up in `products`: an order whose plan the configuration no longer has is refused
/// ([`Error::InvalidOrder`]) and stays pending. The caller checks first that the channel's
/// report is genuine and that its amount is the order's.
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
    let mut tx = db::begin_immediate(pool).await?;
    let sql = format!("SELECT {COLUMNS} FROM orders WHERE id = ?");
    let row: Option<OrderRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(mut order) = row.map(Order::try_from).transpose()? else {
        return Ok(Fulfilment::NotFound);
    };
    if order.status != Status::Pending {
        return Ok(Fulfilment::NotPending(order.status));
    }
    let Some((product, plan)) = products.plan(&order.product, &order.plan) else {
        return Err(Error::InvalidOrder(
            "the order's plan is not in the configuration",
        ));
    };
    sqlx::query(
        "UPDATE orders SET status = 'paid', channel_ref = ?, updated_at = ? \
         WHERE id = ? AND status = 'pending'",
    )
    .bind(channel_ref)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    order.status = Status::Paid;
    order.channel_ref = Some(channel_ref.to_owned());
    order.updated_at = now;
    let account: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE id = ?")
        .bind(order.user_id)
        .fetch_optional(&mut *tx)
        .await?;
    if account.is_none() {
        tx.commit().await?;
        return Ok(Fulfilment::PaidWithoutAccount(order));
    }
    let source_ref = order.id.to_string();
    let (entitlement, _) = entitlements::grant_in(
        &mut tx,
        order.user_id,
        &NewGrant {
            product,
            plan,
            source: Source::Order,
            source_ref: &source_ref,
            actor: Actor::Server,
            client_ip,
        },
        now,
    )
    .await?;
    let locked = order.offer && sales::lock_in(&mut tx, &order, now).await?;
    tx.commit().await?;
    Ok(Fulfilment::Paid {
        order,
        entitlement,
        locked,
    })
}

/// Order `id`, if it exists.
pub async fn get(pool: &Pool, id: i64) -> Result<Option<Order>> {
    let sql = format!("SELECT {COLUMNS} FROM orders WHERE id = ?");
    let row: Option<OrderRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.map(Order::try_from).transpose()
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

/// Deletes the orders of deleted accounts whose last change is [`RETENTION_SECS`] before `now`
/// or earlier. Returns how many there were.
pub async fn purge(pool: &Pool, now: i64) -> Result<u64> {
    let mut tx = db::begin_immediate(pool).await?;
    let purged = sqlx::query(
        "DELETE FROM orders WHERE updated_at <= ? \
         AND NOT EXISTS (SELECT 1 FROM users WHERE users.id = orders.user_id)",
    )
    .bind(now.saturating_sub(RETENTION_SECS))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(purged)
}
