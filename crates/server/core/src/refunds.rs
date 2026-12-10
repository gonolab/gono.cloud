//! Refunds (`refunds` table): money given back for a paid order, and what the account keeps.
//!
//! An admin records a refund in the admin UI or with the command line; refunding through a
//! payment channel calls the same function with the channel's transaction id. Each refund says
//! what happens to what the order gave ([`Effect`]):
//!
//! - **Full**: the order is refunded and everything it gave is taken back: its grant is
//!   revoked (the time line is laid out without it), the price it kept for the account goes,
//!   add-on seats lose the order's (and their end goes back if no seats were bought since),
//!   unredeemed codes it bought are disabled. Refunding an upgrade gives the time of the lower
//!   tier it took over back, so the account is where it was before the upgrade.
//! - **Keep**: money only; the account keeps what it got.
//! - **Shrink** (plans and upgrades): the grant keeps the part of its time that what is left
//!   paid for, in proportion, rounded down to whole seconds.
//!
//! A refund of a top-up of credits ([`crate::credits`]) takes back the credits it bought: all
//! of them in full, or in proportion with Shrink; the balance may go below zero when they were
//! spent. A full refund of a bill's payment ([`crate::bills`]) reopens the bill.
//!
//! A refund is at most what the order's payment has left after its refunds; refunds stay with
//! their order, anonymized with it when the account is deleted. The audit log records each
//! (`order.refunded`, with the admin's name when an admin made it), a refund of an anonymized
//! order as a record of no account. An order whose time a later paid upgrade took over as
//! credit is refunded, with any effect, only after that upgrade ([`Refusal::UpgradeFirst`]):
//! the upgrade's refund gives the time back, and the credit would otherwise be paid out twice.

use std::net::IpAddr;

use sqlx::{AnyConnection, FromRow};

use crate::{
    audit::{self, Actor, Record},
    bills, codes, credits,
    db::{self, Pool, Tx},
    entitlements::{self, Grant},
    error::Result,
    orders::{self, Kind, Order, Status},
    products::Products,
};

/// What a refund does to what its order gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Takes everything back.
    Full,
    /// Takes nothing back.
    Keep,
    /// Shortens the grant in proportion to the money given back.
    Shrink,
}

/// Who refunds an order, as the `order-refunded` event of the product's plugin tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// An admin, in the admin UI or with the CLI.
    Admin,
    /// The payment channel reported it, such as a refund made in its dashboard.
    Channel,
    /// An app store revoked the purchase.
    Store,
    /// The buyer won a dispute (a chargeback) with the channel.
    Dispute,
    /// The product's plugin (`commerce.revoke`).
    Plugin,
}

impl Origin {
    /// Its name in the event: `admin`, `channel`, `store`, `dispute` or `plugin`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Channel => "channel",
            Self::Store => "store",
            Self::Dispute => "dispute",
            Self::Plugin => "plugin",
        }
    }
}

impl Effect {
    /// Every effect.
    pub const ALL: [Self; 3] = [Self::Full, Self::Keep, Self::Shrink];

    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Keep => "keep",
            Self::Shrink => "shrink",
        }
    }

    /// The effect of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|effect| effect.as_str() == text)
    }
}

/// A refund, as kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refund {
    /// Row id.
    pub id: i64,
    /// The order.
    pub order_id: i64,
    /// The account; negative once it was deleted.
    pub user_id: i64,
    /// The money given back, in the order's currency.
    pub amount: i64,
    /// The order's currency.
    pub currency: String,
    /// What it did.
    pub effect: Effect,
    /// The seconds of the account's time it took back.
    pub secs: i64,
    /// Why, for the books.
    pub reason: String,
    /// Who recorded it ([`Actor::as_str`]).
    pub actor: String,
    /// The channel's id of the refund, if a channel made it.
    pub channel_ref: Option<String>,
    /// When.
    pub created_at: i64,
    /// The mandate this full refund of an upgrade moved back to the plan before (D50), for the
    /// account to be told; only on the refund just recorded, never on one read back.
    pub moved_back: Option<Box<crate::mandates::MovedBack>>,
}

#[derive(FromRow)]
struct RefundRow {
    id: i64,
    order_id: i64,
    user_id: i64,
    amount: i64,
    currency: db::Text,
    effect: db::Text,
    secs: i64,
    reason: db::Text,
    actor: db::Text,
    channel_ref: Option<db::Text>,
    created_at: i64,
}

impl From<RefundRow> for Refund {
    fn from(row: RefundRow) -> Self {
        Self {
            id: row.id,
            order_id: row.order_id,
            user_id: row.user_id,
            amount: row.amount,
            currency: row.currency.0,
            effect: Effect::parse(&row.effect).unwrap_or(Effect::Keep),
            secs: row.secs,
            reason: row.reason.0,
            actor: row.actor.0,
            channel_ref: row.channel_ref.map(|text| text.0),
            created_at: row.created_at,
            moved_back: None,
        }
    }
}

const COLUMNS: &str =
    "id, order_id, user_id, amount, currency, effect, secs, reason, actor, channel_ref, created_at";

/// A refund to record.
#[derive(Debug, Clone, Copy)]
pub struct NewRefund<'a> {
    /// The order, paid.
    pub order_id: i64,
    /// The money given back: 0 up to what the payment has left; more than 0 unless `Full`.
    pub amount: i64,
    /// What it does.
    pub effect: Effect,
    /// Why, at most 255 bytes.
    pub reason: &'a str,
    /// Who records it.
    pub actor: Actor,
    /// Who refunds it, for the event of the product's plugin.
    pub origin: Origin,
    /// The admin who records it, by name, for the audit record.
    pub admin: Option<&'a str>,
    /// The channel's id of the refund, 1 to 128 bytes, if a channel made it.
    pub channel_ref: Option<&'a str>,
    /// Where the request came from, for the audit record.
    pub client_ip: Option<IpAddr>,
}

/// Why a refund cannot be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No such order.
    NotFound,
    /// The order is not paid (pending, closed or refunded in full).
    NotPaid,
    /// The amount is out of range: more than the payment has left, or 0 for a refund that
    /// is not full.
    Amount,
    /// Add-on seats and codes cannot shrink: refund them in full or keep them.
    CannotShrink,
    /// A later upgrade took over this order's time: refund that order first.
    UpgradeFirst(i64),
    /// The reason or the channel's id is too long.
    TooLong,
}

impl Refusal {
    /// The code APIs answer with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "order_not_found",
            Self::NotPaid => "order_not_paid",
            Self::Amount => "bad_amount",
            Self::CannotShrink => "cannot_shrink",
            Self::UpgradeFirst(_) => "refund_upgrade_first",
            Self::TooLong => "too_long",
        }
    }
}

/// What the refunds of order `order_id` gave back.
pub(crate) async fn refunded_in(conn: &mut AnyConnection, order_id: i64) -> Result<i64> {
    let amounts: Vec<i64> = sqlx::query_scalar("SELECT amount FROM refunds WHERE order_id = ?")
        .bind(order_id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(amounts.into_iter().sum())
}

/// Records the refund `new` of a paid order of `products` and does what its effect says (see
/// the module's documentation), in one write transaction; writes `order.refunded`.
pub async fn refund(
    pool: &Pool,
    products: &Products,
    new: &NewRefund<'_>,
    now: i64,
) -> Result<std::result::Result<Refund, Refusal>> {
    let mut tx = db::begin_immediate(pool).await?;
    let refund = refund_in(&mut tx, products, new, now).await?;
    if refund.is_ok() {
        tx.commit().await?;
    }
    Ok(refund)
}

/// What the payment of `order` has left to give back: its amount less its refunds.
pub async fn left(pool: &Pool, order: &Order) -> Result<i64> {
    let mut conn = pool.acquire().await?;
    Ok(order.amount - refunded_in(&mut conn, order.id).await?)
}

/// What [`refund`] would refuse `new` for, without recording it: the checks a refund through a
/// payment channel makes before it asks the channel. `Ok` with what the payment has left.
pub async fn check(pool: &Pool, new: &NewRefund<'_>) -> Result<std::result::Result<i64, Refusal>> {
    let mut conn = pool.acquire().await?;
    let Some(order) = orders::get_in(&mut conn, new.order_id).await? else {
        return Ok(Err(Refusal::NotFound));
    };
    check_in(&mut conn, &order, new).await
}

/// The checks of `new` against its `order`: `Ok` with what the payment has left.
async fn check_in(
    conn: &mut AnyConnection,
    order: &Order,
    new: &NewRefund<'_>,
) -> Result<std::result::Result<i64, Refusal>> {
    if new.reason.len() > 255
        || new
            .channel_ref
            .is_some_and(|text| text.is_empty() || text.len() > 128)
    {
        return Ok(Err(Refusal::TooLong));
    }
    if order.status != Status::Paid {
        return Ok(Err(Refusal::NotPaid));
    }
    let left = order.amount - refunded_in(conn, order.id).await?;
    let least = if new.effect == Effect::Full { 0 } else { 1 };
    if new.amount < least || new.amount > left {
        return Ok(Err(Refusal::Amount));
    }
    if new.effect == Effect::Shrink && !matches!(order.kind, Kind::Plan | Kind::Upgrade) {
        return Ok(Err(Refusal::CannotShrink));
    }
    if matches!(order.kind, Kind::Plan | Kind::Upgrade) {
        // A paid upgrade took the order's time over as credit: taking it back would leave the
        // upgrade without it, and giving money back while keeping or shrinking it would pay
        // its value out a second time. The upgrade is refunded first.
        let upgrade: Option<i64> = sqlx::query_scalar(
            "SELECT orders.id FROM entitlement_grants JOIN orders ON orders.id = \
             entitlement_grants.cut_by WHERE entitlement_grants.order_id = ? \
             AND orders.status = 'paid' ORDER BY entitlement_grants.id LIMIT 1",
        )
        .bind(order.id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(upgrade) = upgrade {
            return Ok(Err(Refusal::UpgradeFirst(upgrade)));
        }
    }
    Ok(Ok(left))
}

/// [`refund`] inside `tx`, which the caller commits; a refusal may leave changes in `tx`, so the
/// caller rolls it back then.
pub(crate) async fn refund_in(
    tx: &mut Tx,
    products: &Products,
    new: &NewRefund<'_>,
    now: i64,
) -> Result<std::result::Result<Refund, Refusal>> {
    let Some(order) = orders::get_in(tx, new.order_id).await? else {
        return Ok(Err(Refusal::NotFound));
    };
    if let Err(refusal) = check_in(tx, &order, new).await? {
        return Ok(Err(refusal));
    }
    let refunded = refunded_in(tx, order.id).await?;
    let id = db::next_id(tx, "refunds").await?;
    let account: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE id = ?")
        .bind(order.user_id)
        .fetch_optional(&mut **tx)
        .await?;
    let (secs, moved_back) = match new.effect {
        Effect::Keep => (0, None),
        Effect::Full => match take_back_in(tx, products, &order, id, now).await? {
            Ok(taken) => taken,
            Err(refusal) => return Ok(Err(refusal)),
        },
        Effect::Shrink => (
            shrink_in(tx, products, &order, refunded + new.amount, now).await?,
            None,
        ),
    };
    if account.is_some() {
        metered_in(tx, products, &order, new.effect, refunded + new.amount, now).await?;
    }
    if new.effect == Effect::Full {
        sqlx::query("UPDATE orders SET status = 'refunded', updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(order.id)
            .execute(&mut **tx)
            .await?;
    } else {
        sqlx::query("UPDATE orders SET updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(order.id)
            .execute(&mut **tx)
            .await?;
    }
    let refund = Refund {
        id,
        order_id: order.id,
        user_id: order.user_id,
        amount: new.amount,
        currency: order.currency.clone(),
        effect: new.effect,
        secs,
        reason: new.reason.to_owned(),
        actor: new.actor.as_str().to_owned(),
        channel_ref: new.channel_ref.map(str::to_owned),
        created_at: now,
        moved_back: moved_back.map(Box::new),
    };
    sqlx::query(
        "INSERT INTO refunds (id, order_id, user_id, amount, currency, effect, secs, reason, \
         actor, channel_ref, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(refund.id)
    .bind(refund.order_id)
    .bind(refund.user_id)
    .bind(refund.amount)
    .bind(&refund.currency)
    .bind(refund.effect.as_str())
    .bind(refund.secs)
    .bind(&refund.reason)
    .bind(&refund.actor)
    .bind(refund.channel_ref.as_deref())
    .bind(now)
    .execute(&mut **tx)
    .await?;
    // Every refund is audited (D26), an anonymized order's as a record of no account.
    let mut details = serde_json::json!({
        "order": order.id,
        "product": order.product,
        "kind": order.kind.as_str(),
        "amount": refund.amount,
        "currency": refund.currency,
        "effect": refund.effect.as_str(),
        "secs": refund.secs,
    });
    if let Some(admin) = new.admin {
        details["admin"] = admin.into();
    }
    let mut record = Record::new(order.user_id, "order.refunded", new.actor)
        .client_ip(new.client_ip)
        .details(details);
    if account.is_none() {
        record.user_id = None;
    }
    audit::record_in(tx, &record, now).await?;
    if account.is_some() {
        crate::events::queue_in(
            tx,
            order.user_id,
            &order.product,
            &crate::events::Event::OrderRefunded {
                order: order.id,
                number: order.number.clone(),
                amount: refund.amount,
                currency: refund.currency.clone(),
                full: new.effect == Effect::Full || refunded + new.amount >= order.amount,
                refund_id: refund.id,
                effect: new.effect.as_str().to_owned(),
                origin: new.origin.as_str().to_owned(),
            },
            now,
        )
        .await?;
    }
    Ok(Ok(refund))
}

/// Takes back the credits a top-up `order` added (a plugin's bonus included), or reopens the
/// bill it paid, for refunds of `refunded` in all, the last with `effect`: all of them for a
/// full refund, their share of the price refunded for a shrinking one.
async fn metered_in(
    tx: &mut Tx,
    products: &Products,
    order: &Order,
    effect: Effect,
    refunded: i64,
    now: i64,
) -> Result<()> {
    if bills::pays_bill(order) {
        if effect == Effect::Full {
            bills::refunded_in(tx, order, now).await?;
        }
        return Ok(());
    }
    let credits = order.kind == Kind::Plan
        && products
            .plan(&order.product, &order.plan)
            .is_some_and(|(_, plan)| plan.credits);
    if !credits || effect == Effect::Keep {
        return Ok(());
    }
    let credited = credits::credited_in(tx, order.user_id, order.id).await?;
    let bought = match effect {
        Effect::Shrink => {
            let share =
                i128::from(credited) * i128::from(refunded) / i128::from(order.amount.max(1));
            i64::try_from(share.min(i128::from(credited))).unwrap_or(0)
        }
        _ => credited,
    };
    credits::take_back_in(tx, order.user_id, &order.product, order.id, bought, now).await?;
    Ok(())
}

/// The grants of order `order_id`.
async fn grants_of_in(tx: &mut Tx, order_id: i64) -> Result<Vec<(Grant, i64)>> {
    #[derive(FromRow)]
    struct Row {
        user_id: i64,
        #[sqlx(flatten)]
        grant: Grant,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT user_id, id, plan, tier, tier_rank, starts_at, ends_at, secs, shrunk_secs, \
         cut_secs, cut_by, revoked_at, revoked_by, order_id, source, source_ref, actor, \
         granted_at, perpetual FROM entitlement_grants WHERE order_id = ? ORDER BY id",
    )
    .bind(order_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.grant, row.user_id))
        .collect())
}

/// Takes back what `order` gave, for the full refund `refund_id`: the seconds taken back, and
/// the mandate that a refunded upgrade moved back.
async fn take_back_in(
    tx: &mut Tx,
    products: &Products,
    order: &Order,
    refund_id: i64,
    now: i64,
) -> Result<std::result::Result<(i64, Option<crate::mandates::MovedBack>), Refusal>> {
    let product = products.find(&order.product);
    match order.kind {
        Kind::Plan | Kind::Upgrade => {
            // `check_in` refused time that a paid upgrade took over.
            let grants = grants_of_in(tx, order.id).await?;
            let secs = grants.iter().map(|(grant, _)| grant.effective_secs()).sum();
            sqlx::query(
                "UPDATE entitlement_grants SET revoked_at = ?, revoked_by = ? \
                 WHERE order_id = ? AND revoked_at IS NULL",
            )
            .bind(now)
            .bind(refund_id)
            .bind(order.id)
            .execute(&mut **tx)
            .await?;
            // An upgrade gives back the time it took over.
            sqlx::query(
                "UPDATE entitlement_grants SET cut_secs = NULL, cut_by = NULL WHERE cut_by = ?",
            )
            .bind(order.id)
            .execute(&mut **tx)
            .await?;
            sqlx::query("DELETE FROM price_locks WHERE order_id = ?")
                .bind(order.id)
                .execute(&mut **tx)
                .await?;
            if let Some((_, user_id)) = grants.first() {
                entitlements::relayout_in(tx, product, *user_id, &order.product, now).await?;
            }
            if order.seats > 0 {
                restore_renewed_seats_in(tx, order, now).await?;
            }
            // A mandate that followed the upgrade renews the lower plan again (D50).
            let moved_back = if order.kind == Kind::Upgrade {
                crate::mandates::move_back_in(tx, order.id, now).await?
            } else {
                None
            };
            Ok(Ok((secs, moved_back)))
        }
        Kind::Seats => {
            restore_seats_in(tx, order, now).await?;
            crate::mandates::seats_changed_in(tx, order.user_id, &order.product, now).await?;
            Ok(Ok((0, None)))
        }
        Kind::Codes => {
            codes::disable_gift_in(tx, order.id, now).await?;
            Ok(Ok((0, None)))
        }
    }
}

/// Whether a paid order of `order`'s account and product changed its add-on seats (an order of
/// seats, a renewal that renewed them) after `order` was paid: by paid time, since a renewal is
/// placed days before it is paid.
async fn seats_changed_since_in(tx: &mut Tx, order: &Order) -> Result<bool> {
    let later: Option<i64> = sqlx::query_scalar(
        "SELECT o.id FROM orders o, orders r WHERE r.id = ? AND o.user_id = r.user_id \
         AND o.product = r.product AND o.id <> r.id AND o.status = 'paid' \
         AND (o.kind = 'seats' OR o.seats > 0) \
         AND (o.paid_at > r.paid_at OR (o.paid_at = r.paid_at AND o.id > r.id)) LIMIT 1",
    )
    .bind(order.id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(later.is_some())
}

/// Gives back the add-on seats of `order`: the entitlement loses as many extra seats as the
/// order added, and if no order paid since changed the seats, their end goes back to what it
/// was before the order.
async fn restore_seats_in(tx: &mut Tx, order: &Order, now: i64) -> Result<()> {
    let changed_since = seats_changed_since_in(tx, order).await?;
    let until_before = order
        .replaces
        .as_deref()
        .and_then(|text| text.split_once('@'))
        .and_then(|(_, until)| until.parse::<i64>().ok());
    sqlx::query(
        "UPDATE entitlements SET extra_seats = CASE WHEN extra_seats > ? \
         THEN extra_seats - ? ELSE 0 END, updated_at = ? WHERE user_id = ? AND product = ?",
    )
    .bind(order.quantity)
    .bind(order.quantity)
    .bind(now)
    .bind(order.user_id)
    .bind(&order.product)
    .execute(&mut **tx)
    .await?;
    if let Some(until) = until_before.filter(|_| !changed_since) {
        sqlx::query(
            "UPDATE entitlements SET extra_seats_until = ? WHERE user_id = ? AND product = ?",
        )
        .bind((until > 0).then_some(until))
        .bind(order.user_id)
        .bind(&order.product)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Gives back the add-on seats renewal `order` renewed with its plan: unless an order paid
/// since changed the seats, they are again what they were before the order, until their end
/// then.
async fn restore_renewed_seats_in(tx: &mut Tx, order: &Order, now: i64) -> Result<()> {
    let changed_since = seats_changed_since_in(tx, order).await?;
    let before = order
        .replaces
        .as_deref()
        .and_then(|text| text.split_once('@'))
        .and_then(|(seats, until)| Some((seats.parse::<i64>().ok()?, until.parse::<i64>().ok()?)));
    if let (false, Some((seats, until))) = (changed_since, before) {
        sqlx::query(
            "UPDATE entitlements SET extra_seats = ?, extra_seats_until = ?, updated_at = ? \
             WHERE user_id = ? AND product = ?",
        )
        .bind(seats)
        .bind((until > 0).then_some(until))
        .bind(now)
        .bind(order.user_id)
        .bind(&order.product)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// The seconds a grant of `secs` keeps when `refunded` of `value` (what was paid for it with
/// its credit) is given back: in proportion, rounded down.
pub fn kept_secs(secs: i64, value: i64, refunded: i64) -> i64 {
    if value <= 0 {
        return secs;
    }
    let kept = i128::from(secs) * i128::from((value - refunded).max(0)) / i128::from(value);
    i64::try_from(kept).unwrap_or(0)
}

/// Shrinks the grant of `order` to what is left paid after `refunded` in all; the seconds
/// taken back.
async fn shrink_in(
    tx: &mut Tx,
    products: &Products,
    order: &Order,
    refunded: i64,
    now: i64,
) -> Result<i64> {
    let grants = grants_of_in(tx, order.id).await?;
    let value = order.amount + order.credit;
    let mut taken = 0;
    for (grant, _) in &grants {
        let shrunk = (grant.secs - kept_secs(grant.secs, value, refunded)).max(grant.shrunk_secs);
        let before = grant.effective_secs();
        let after = Grant {
            shrunk_secs: shrunk,
            ..grant.clone()
        }
        .effective_secs();
        taken += before - after;
        sqlx::query("UPDATE entitlement_grants SET shrunk_secs = ? WHERE id = ?")
            .bind(shrunk)
            .bind(grant.id)
            .execute(&mut **tx)
            .await?;
    }
    if let Some((_, user_id)) = grants.first() {
        entitlements::relayout_in(
            tx,
            products.find(&order.product),
            *user_id,
            &order.product,
            now,
        )
        .await?;
    }
    Ok(taken)
}

/// The refunds of order `order_id`, oldest first.
pub async fn of_order(pool: &Pool, order_id: i64) -> Result<Vec<Refund>> {
    let rows: Vec<RefundRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM refunds WHERE order_id = ? ORDER BY id"
    )))
    .bind(order_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Refund::from).collect())
}

/// The refunds of account `user_id`, newest first.
pub async fn of_user(pool: &Pool, user_id: i64) -> Result<Vec<Refund>> {
    let rows: Vec<RefundRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM refunds WHERE user_id = ? ORDER BY id DESC"
    )))
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Refund::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinking_keeps_the_time_left_paid() {
        assert_eq!(kept_secs(1000, 3000, 1500), 500);
        // Rounded down to whole seconds.
        assert_eq!(kept_secs(1000, 3000, 1000), 666);
        assert_eq!(kept_secs(1000, 3000, 3000), 0);
        // Free time keeps all.
        assert_eq!(kept_secs(1000, 0, 0), 1000);
    }
}
