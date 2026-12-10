//! Store purchases (`payment_receipts` table, D6): a store-style payment channel (an app
//! store, the mini program's virtual payment) sells the store's own products; the account's
//! device or mini program sends the store's receipt to `/gono/v1/payments/<channel>/receipts`,
//! the channel's plugin verifies it (`receipts` export) and the store's notifications report
//! renewals and revocations later. `[payments.<id>.skus]` maps the store's product ids to a
//! product and plan of the server.
//!
//! - **Each transaction once.** A purchase is known by the store's id of its transaction,
//!   unique in the channel; a receipt sent twice changes nothing.
//! - **A new purchase** is an order of the channel at the store's amount, paid at once and
//!   fulfilled like any other ([`crate::orders::fulfil`]): the plan's time is granted, the
//!   product's plugin hears `order.paid`. A store subscription is extended by each renewal it
//!   reports (a transaction of its own that shares the first one's `original_ref`).
//! - **The account.** A receipt is the account's that sent it. A store notification's purchase
//!   is the account's whose receipt started the subscription (`original_ref`); for a
//!   subscription nobody sent a receipt for, the account the purchase names, if the plugin read
//!   one from the store's data (an id the app set when the buyer paid) and it exists. Without
//!   either it is ignored until somebody sends the receipt.
//! - **The length.** The grant is the SKU's plan's, as for any paid order: the store's end of
//!   the period (`expires`) is kept with the purchase, not followed. An offer of another length
//!   (a store's free trial, an introductory price) is a SKU of its own that the plugin reports
//!   and `[payments.<id>.skus]` maps to a plan of that length.
//! - **Units.** A purchase of several units (`quantity`, such as three months bought at once)
//!   is an order of that many: a plan's time is granted as many times over, at the store's
//!   amount for all of them.
//! - **Family sharing.** A purchase a family member shares is granted like any other, but its
//!   order and receipt are booked at 0: it is no revenue.
//! - **Revocation.** A purchase the store refunded or revoked is taken back: its order is
//!   refunded in full ([`crate::refunds`]), which revokes its grant. A partial refund of the
//!   store's is noted in the account's audit log; the purchase stays in force.
//! - **Reinstatement.** A revoked purchase the store gives back (a refund reversed) is booked
//!   again: a new order of its plan, paid and granted, which the receipt now points to.
//! - **Retention.** Like orders: anonymized when the account is deleted, purged with them.

use std::{collections::BTreeMap, net::IpAddr};

use sqlx::FromRow;

use crate::{
    audit::Actor,
    db::{self, Pool, Tx},
    error::{Error, Result},
    orders::{self, Fulfilment, Kind, Order, Status},
    payments::SkuConfig,
    products::Products,
    refunds::{self, Effect, NewRefund},
};

/// A store purchase the server took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Row id.
    pub id: i64,
    /// The payment channel.
    pub channel: String,
    /// The store's id of the transaction, unique in the channel.
    pub channel_ref: String,
    /// The first transaction of its subscription; its own id for a single purchase.
    pub original_ref: String,
    /// The account; negative once it was deleted.
    pub user_id: i64,
    /// The store's product id.
    pub sku: String,
    /// The product it bought.
    pub product: String,
    /// The plan it bought.
    pub plan: String,
    /// What was paid, in minor units.
    pub amount: i64,
    /// Its currency.
    pub currency: String,
    /// When the store says it was bought.
    pub purchased_at: i64,
    /// Subscriptions: the end of the period paid, as the store says.
    pub expires_at: Option<i64>,
    /// Its order.
    pub order_id: Option<i64>,
    /// When the store revoked or refunded it.
    pub revoked_at: Option<i64>,
    /// When the server took it.
    pub created_at: i64,
    /// Its last change.
    pub updated_at: i64,
}

const COLUMNS: &str = "id, channel, channel_ref, original_ref, user_id, sku, product, plan, \
     amount, currency, purchased_at, expires_at, order_id, revoked_at, created_at, updated_at";

#[derive(FromRow)]
struct Row {
    id: i64,
    channel: db::Text,
    channel_ref: db::Text,
    original_ref: db::Text,
    user_id: i64,
    sku: db::Text,
    product: db::Text,
    plan: db::Text,
    amount: i64,
    currency: db::Text,
    purchased_at: i64,
    expires_at: Option<i64>,
    order_id: Option<i64>,
    revoked_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

impl From<Row> for Receipt {
    fn from(row: Row) -> Self {
        Self {
            id: row.id,
            channel: row.channel.0,
            channel_ref: row.channel_ref.0,
            original_ref: row.original_ref.0,
            user_id: row.user_id,
            sku: row.sku.0,
            product: row.product.0,
            plan: row.plan.0,
            amount: row.amount,
            currency: row.currency.0,
            purchased_at: row.purchased_at,
            expires_at: row.expires_at,
            order_id: row.order_id,
            revoked_at: row.revoked_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

/// Where a store purchase stands, as its store says (`purchase-state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State<'a> {
    /// In force.
    Active,
    /// Revoked or refunded by the store, at `at` for `reason` (`refunded`, `chargeback`,
    /// `sharing-ended`, ...): in full, or only `partial` of its amount (minor units), which
    /// leaves it in force.
    Revoked {
        /// When.
        at: i64,
        /// Why, as the store says.
        reason: &'a str,
        /// The amount of a partial refund.
        partial: Option<i64>,
    },
    /// Given back after a revocation (a refund reversed).
    Reinstated,
}

impl State<'_> {
    /// Revoked in full.
    pub fn revoked(&self) -> bool {
        matches!(self, Self::Revoked { partial: None, .. })
    }
}

/// A purchase as the channel's plugin verified it (`store-purchase`).
#[derive(Debug, Clone, Copy)]
pub struct Purchase<'a> {
    /// The store's product id.
    pub sku: &'a str,
    /// The store's id of the transaction.
    pub channel_ref: &'a str,
    /// The first transaction of its subscription.
    pub original_ref: Option<&'a str>,
    /// What was paid for all its units, in minor units.
    pub amount: i64,
    /// Its currency.
    pub currency: &'a str,
    /// When it was bought.
    pub at: i64,
    /// How many units: 1 to [`MAX_UNITS`].
    pub quantity: i64,
    /// Subscriptions: the end of the period paid.
    pub expires: Option<i64>,
    /// Where it stands.
    pub state: State<'a>,
    /// A member of the buyer's family shares it: granted, booked at 0.
    pub family_shared: bool,
    /// The account the store's data names, as the plugin read it: used only for a
    /// notification's purchase of a subscription that no receipt gave an account.
    pub account: Option<i64>,
}

/// What [`apply`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// A new purchase: its order is paid and the plan's time granted.
    Granted(Receipt, Box<Order>),
    /// Known already: nothing changed but the end the store reports.
    Known(Receipt),
    /// The store revoked it: what it gave is taken back (nothing, for one never granted).
    Revoked(Receipt),
    /// `[payments.<id>.skus]` has not the store's product id, or the product or plan it names
    /// is not configured.
    UnknownSku,
    /// No account: a notification of a subscription nobody sent a receipt for.
    UnknownAccount,
    /// Another account's receipt.
    Taken,
    /// The purchase is malformed (empty or too long ids, a negative amount, no currency).
    Invalid,
    /// Not taken: of the store's sandbox while the channel takes none, or of a state,
    /// ownership or environment this server does not know (the engine decides, logged).
    Unsupported,
}

impl Applied {
    /// The code APIs answer with.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Granted(..) => "granted",
            Self::Known(_) => "known",
            Self::Revoked(_) => "revoked",
            Self::UnknownSku => "unknown_sku",
            Self::UnknownAccount => "unknown_account",
            Self::Taken => "taken",
            Self::Invalid => "invalid",
            Self::Unsupported => "unsupported",
        }
    }
}

/// The most units one store purchase may have.
pub const MAX_UNITS: i64 = 1000;

fn valid_ref(text: &str) -> bool {
    !text.is_empty() && text.len() <= 128
}

/// The store purchase of `channel` with the store's transaction id `channel_ref`, if taken.
pub async fn by_channel_ref(
    pool: &Pool,
    channel: &str,
    channel_ref: &str,
) -> Result<Option<Receipt>> {
    let sql =
        format!("SELECT {COLUMNS} FROM payment_receipts WHERE channel = ? AND channel_ref = ?");
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(channel)
        .bind(channel_ref)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(Receipt::from))
}

/// The store purchases of account `user_id`, newest first.
pub async fn of_user(pool: &Pool, user_id: i64) -> Result<Vec<Receipt>> {
    let sql = format!("SELECT {COLUMNS} FROM payment_receipts WHERE user_id = ? ORDER BY id DESC");
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Receipt::from).collect())
}

/// Takes `purchase` of `channel`, whose store products `skus` maps: for account `user_id` (a
/// receipt it sent) or, without one (a store's notification), for the account whose receipt
/// started its subscription, else the one the purchase names. See the module's documentation.
#[allow(clippy::too_many_arguments)]
pub async fn apply(
    pool: &Pool,
    products: &Products,
    channel: &str,
    skus: &BTreeMap<String, SkuConfig>,
    user_id: Option<i64>,
    purchase: &Purchase<'_>,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Applied> {
    let original = purchase.original_ref.unwrap_or(purchase.channel_ref);
    if !valid_ref(purchase.channel_ref)
        || !valid_ref(original)
        || purchase.sku.is_empty()
        || purchase.sku.len() > 128
        || purchase.amount < 0
        || purchase.currency.len() != 3
        || !(1..=MAX_UNITS).contains(&purchase.quantity)
    {
        return Ok(Applied::Invalid);
    }
    if let Some(receipt) = by_channel_ref(pool, channel, purchase.channel_ref).await? {
        if user_id.is_some_and(|user| user != receipt.user_id) {
            return Ok(Applied::Taken);
        }
        return known(pool, products, receipt, purchase, client_ip, now).await;
    }
    let owner = match user_id {
        Some(user) => Some(user),
        None => {
            let started: Option<i64> = sqlx::query_scalar(
                "SELECT user_id FROM payment_receipts WHERE channel = ? \
                 AND (original_ref = ? OR channel_ref = ?) AND user_id > 0 \
                 ORDER BY id LIMIT 1",
            )
            .bind(channel)
            .bind(original)
            .bind(original)
            .fetch_optional(pool)
            .await?;
            match (started, purchase.account) {
                (Some(user), _) => Some(user),
                // The account the store's data names, if there is one of that id.
                (None, Some(named)) if named > 0 => {
                    sqlx::query_scalar("SELECT id FROM users WHERE id = ?")
                        .bind(named)
                        .fetch_optional(pool)
                        .await?
                }
                (None, _) => None,
            }
        }
    };
    let Some(owner) = owner else {
        return Ok(Applied::UnknownAccount);
    };
    if user_id.is_some() {
        // A subscription is the account's whose receipt started it.
        let other: Option<i64> = sqlx::query_scalar(
            "SELECT user_id FROM payment_receipts WHERE channel = ? AND original_ref = ? \
             AND user_id <> ? AND user_id > 0 LIMIT 1",
        )
        .bind(channel)
        .bind(original)
        .bind(owner)
        .fetch_optional(pool)
        .await?;
        if other.is_some() {
            return Ok(Applied::Taken);
        }
    }
    let Some(target) = skus.get(purchase.sku) else {
        return Ok(Applied::UnknownSku);
    };
    if products.plan(&target.product, &target.plan).is_none() {
        return Ok(Applied::UnknownSku);
    }
    let mut tx = db::begin_immediate(pool).await?;
    let order = if purchase.state.revoked() {
        None
    } else {
        Some(insert_order_in(&mut tx, owner, target, channel, purchase, now).await?)
    };
    let id = db::next_id(&mut tx, "payment_receipts").await?;
    sqlx::query(
        "INSERT INTO payment_receipts (id, channel, channel_ref, original_ref, user_id, sku, \
         product, plan, amount, currency, purchased_at, expires_at, order_id, revoked_at, \
         created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(channel)
    .bind(purchase.channel_ref)
    .bind(original)
    .bind(owner)
    .bind(purchase.sku)
    .bind(&target.product)
    .bind(&target.plan)
    .bind(booked(purchase))
    .bind(purchase.currency)
    .bind(purchase.at)
    .bind(purchase.expires)
    .bind(order.as_ref().map(|order| order.id))
    .bind(purchase.state.revoked().then_some(now))
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let receipt = by_channel_ref(pool, channel, purchase.channel_ref)
        .await?
        .ok_or(Error::InvalidOrder("the receipt went away"))?;
    if let State::Revoked {
        partial: Some(_), ..
    } = purchase.state
    {
        note_partial(pool, &receipt, purchase, client_ip, now).await?;
    }
    match order {
        None => Ok(Applied::Revoked(receipt)),
        Some(order) => grant(pool, products, receipt, order.id, client_ip, now).await,
    }
}

/// What a purchase is booked at: its amount, or 0 when a family member shares it.
fn booked(purchase: &Purchase<'_>) -> i64 {
    if purchase.family_shared {
        0
    } else {
        purchase.amount
    }
}

/// Notes a partial refund of the store's in the account's audit log: the purchase stays in
/// force.
async fn note_partial(
    pool: &Pool,
    receipt: &Receipt,
    purchase: &Purchase<'_>,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<()> {
    let State::Revoked {
        at,
        reason,
        partial: Some(amount),
    } = purchase.state
    else {
        return Ok(());
    };
    tracing::warn!(
        channel = %receipt.channel,
        receipt = receipt.id,
        amount,
        "a store refunded part of a purchase, which stays in force"
    );
    crate::audit::record(
        pool,
        &crate::audit::Record::new(receipt.user_id, "store.partial_refund", Actor::Server)
            .client_ip(client_ip)
            .details(serde_json::json!({
                "channel": receipt.channel,
                "channel_ref": receipt.channel_ref,
                "order": receipt.order_id,
                "amount": amount,
                "currency": purchase.currency,
                "reason": reason,
                "at": at,
            })),
        now,
    )
    .await
}

/// A purchase taken before, reported again.
async fn known(
    pool: &Pool,
    products: &Products,
    receipt: Receipt,
    purchase: &Purchase<'_>,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Applied> {
    if receipt.revoked_at.is_some() {
        if purchase.state == State::Reinstated {
            return reinstate(pool, products, receipt, client_ip, now).await;
        }
        return Ok(Applied::Revoked(receipt));
    }
    match purchase.state {
        State::Revoked { partial: None, .. } => {
            return revoke(pool, products, receipt, purchase, client_ip, now).await;
        }
        State::Revoked { .. } => note_partial(pool, &receipt, purchase, client_ip, now).await?,
        State::Active | State::Reinstated => {}
    }
    if purchase.expires.is_some() && purchase.expires != receipt.expires_at {
        sqlx::query("UPDATE payment_receipts SET expires_at = ?, updated_at = ? WHERE id = ?")
            .bind(purchase.expires)
            .bind(now)
            .bind(receipt.id)
            .execute(pool)
            .await?;
    }
    // An order whose fulfilment failed before (a configuration being changed) is tried again.
    if let Some(order_id) = receipt.order_id
        && orders::get(pool, order_id)
            .await?
            .is_some_and(|order| order.status == Status::Pending)
    {
        return grant(pool, products, receipt, order_id, client_ip, now).await;
    }
    let receipt = by_channel_ref(pool, &receipt.channel, &receipt.channel_ref)
        .await?
        .unwrap_or(receipt);
    Ok(Applied::Known(receipt))
}

/// Fulfils order `order_id` of new purchase `receipt`.
async fn grant(
    pool: &Pool,
    products: &Products,
    receipt: Receipt,
    order_id: i64,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Applied> {
    match orders::fulfil(
        pool,
        products,
        order_id,
        &receipt.channel_ref,
        client_ip,
        now,
    )
    .await?
    {
        Fulfilment::Paid { order, .. } | Fulfilment::PaidWithoutAccount(order) => {
            Ok(Applied::Granted(receipt, Box::new(order)))
        }
        Fulfilment::NotPending(_) | Fulfilment::NotFound => Ok(Applied::Known(receipt)),
    }
}

/// Books revoked `receipt` again, which its store gave back: a new order of its plan, paid
/// and granted as a new purchase's, which the receipt now points to.
async fn reinstate(
    pool: &Pool,
    products: &Products,
    receipt: Receipt,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Applied> {
    let target = SkuConfig {
        product: receipt.product.clone(),
        plan: receipt.plan.clone(),
    };
    if products.plan(&target.product, &target.plan).is_none() {
        return Ok(Applied::UnknownSku);
    }
    let quantity = match receipt.order_id {
        Some(order_id) => orders::get(pool, order_id)
            .await?
            .map_or(1, |order| order.quantity.max(1)),
        None => 1,
    };
    let again = Purchase {
        sku: &receipt.sku,
        channel_ref: &receipt.channel_ref,
        original_ref: Some(&receipt.original_ref),
        amount: receipt.amount,
        currency: &receipt.currency,
        at: receipt.purchased_at,
        quantity,
        expires: receipt.expires_at,
        state: State::Reinstated,
        family_shared: false,
        account: None,
    };
    let mut tx = db::begin_immediate(pool).await?;
    let order = insert_order_in(
        &mut tx,
        receipt.user_id,
        &target,
        &receipt.channel,
        &again,
        now,
    )
    .await?;
    sqlx::query(
        "UPDATE payment_receipts SET revoked_at = NULL, order_id = ?, updated_at = ? \
         WHERE id = ? AND revoked_at IS NOT NULL",
    )
    .bind(order.id)
    .bind(now)
    .bind(receipt.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let receipt = by_channel_ref(pool, &receipt.channel, &receipt.channel_ref)
        .await?
        .unwrap_or(receipt);
    // The order's transaction id differs from the first order's, which keeps the receipt's.
    let reference = format!("reinstated-{}-{}", receipt.id, order.id);
    match orders::fulfil(pool, products, order.id, &reference, client_ip, now).await? {
        Fulfilment::Paid { order, .. } | Fulfilment::PaidWithoutAccount(order) => {
            Ok(Applied::Granted(receipt, Box::new(order)))
        }
        Fulfilment::NotPending(_) | Fulfilment::NotFound => Ok(Applied::Known(receipt)),
    }
}

/// Takes back what `receipt` gave: its order is refunded in full.
async fn revoke(
    pool: &Pool,
    products: &Products,
    receipt: Receipt,
    purchase: &Purchase<'_>,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Applied> {
    let reason = match purchase.state {
        State::Revoked { reason, .. } if !reason.is_empty() => {
            format!("revoked by the store: {reason}")
        }
        _ => "revoked by the store".to_owned(),
    };
    if let Some(order_id) = receipt.order_id {
        let order = orders::get(pool, order_id).await?;
        match order {
            Some(order) if order.status == Status::Paid => {
                let refund = NewRefund {
                    order_id,
                    amount: refunds::left(pool, &order).await?,
                    effect: Effect::Full,
                    reason: &reason,
                    actor: Actor::Server,
                    origin: refunds::Origin::Store,
                    admin: None,
                    channel_ref: None,
                    client_ip,
                };
                // A refund refused (a later upgrade took the order's time over) leaves the
                // time; the receipt is marked revoked all the same.
                if let Err(refusal) = refunds::refund(pool, products, &refund, now).await? {
                    tracing::warn!(
                        order = order_id,
                        refusal = refusal.as_str(),
                        "a revoked store purchase could not be taken back"
                    );
                }
            }
            Some(order) if order.status == Status::Pending => {
                orders::close(pool, order_id, now).await?;
            }
            _ => {}
        }
    }
    sqlx::query("UPDATE payment_receipts SET revoked_at = ?, updated_at = ? WHERE id = ?")
        .bind(now)
        .bind(now)
        .bind(receipt.id)
        .execute(pool)
        .await?;
    let receipt = by_channel_ref(pool, &receipt.channel, &receipt.channel_ref)
        .await?
        .unwrap_or(receipt);
    Ok(Applied::Revoked(receipt))
}

/// Inserts the pending order of a new store purchase inside `tx`: as many of the plan as the
/// purchase has units, at the store's amount (0 when a family member shares it), closed if not
/// fulfilled within the usual time.
async fn insert_order_in(
    tx: &mut Tx,
    user_id: i64,
    target: &SkuConfig,
    channel: &str,
    purchase: &Purchase<'_>,
    now: i64,
) -> Result<Order> {
    let id = db::next_id(tx, "orders").await?;
    let number = orders::new_number('G', id);
    let expires_at = now + orders::PAY_SECS;
    sqlx::query(
        "INSERT INTO orders (id, number, user_id, product, kind, plan, quantity, channel, \
         channel_ref, amount, list_amount, price, credit, currency, offer, coupon, replaces, \
         ends_at, status, created_at, updated_at, expires_at, next_check_at, checks) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, 0, ?, 0, NULL, NULL, NULL, 'pending', \
         ?, ?, ?, NULL, 0)",
    )
    .bind(id)
    .bind(&number)
    .bind(user_id)
    .bind(&target.product)
    .bind(Kind::Plan.as_str())
    .bind(&target.plan)
    .bind(purchase.quantity)
    .bind(channel)
    .bind(booked(purchase))
    .bind(booked(purchase))
    .bind(booked(purchase))
    .bind(purchase.currency)
    .bind(now)
    .bind(now)
    .bind(expires_at)
    .execute(&mut **tx)
    .await?;
    orders::get_in(tx, id)
        .await?
        .ok_or(Error::InvalidOrder("the order went away"))
}
