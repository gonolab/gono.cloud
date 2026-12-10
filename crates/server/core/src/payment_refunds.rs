//! Refunds through payment channels (`payment_refunds` table), from the request until the
//! channel confirms them.
//!
//! An admin's refund of an order paid through a channel asks the channel first: the request is
//! kept here, pending, with the number the channel sees ([`create`]) and what the admin asked
//! for (the amount, the effect on the order's grant, the reason). When the channel confirms the
//! refund (its answer, a notification, or a later check), [`complete`] records it in `refunds`
//! as [`crate::refunds::refund`] does, with the channel's id of the refund, in the same write
//! transaction that marks the request done, so a refund the channel reports twice is recorded
//! once. A refund the channel refuses is marked failed ([`fail`]). A refund the channel reports
//! that nobody asked for here (made in the channel's own console) is recorded as it is
//! reported ([`record_reported`]).

use std::net::IpAddr;

use sqlx::FromRow;

use crate::{
    audit::Actor,
    db::{self, Pool},
    error::Result,
    orders::{self, Order},
    products::Products,
    refunds::{self, Effect, NewRefund, Origin, Refund, Refusal},
};

/// Where a refund through a channel stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Asked for; the channel has not confirmed it yet.
    Pending,
    /// Confirmed and recorded.
    Done,
    /// The channel refused it.
    Failed,
}

impl Status {
    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    /// The status of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Pending, Self::Done, Self::Failed]
            .into_iter()
            .find(|status| status.as_str() == text)
    }
}

/// A refund through a payment channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentRefund {
    /// Row id.
    pub id: i64,
    /// The merchant's refund number the channel sees.
    pub number: String,
    /// The order refunded.
    pub order_id: i64,
    /// The payment channel.
    pub channel: String,
    /// The money given back, in the order's currency.
    pub amount: i64,
    pub currency: String,
    /// What the refund does to what the order gave.
    pub effect: Effect,
    /// Why, for the books.
    pub reason: String,
    /// Who asked for it ([`Actor::as_str`]).
    pub actor: String,
    pub status: Status,
    /// The channel's id of the refund, once it said.
    pub channel_ref: Option<String>,
    /// The refund recorded, once done.
    pub refund_id: Option<i64>,
    /// Why the channel refused it, or why it could not be recorded as asked.
    pub message: Option<String>,
    /// How often the watcher asked the channel about it.
    pub checks: i64,
    /// When the watcher asks the channel next, while it is pending.
    pub next_check_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(FromRow)]
struct Row {
    id: i64,
    number: db::Text,
    order_id: i64,
    channel: db::Text,
    amount: i64,
    currency: db::Text,
    effect: db::Text,
    reason: db::Text,
    actor: db::Text,
    status: db::Text,
    channel_ref: Option<db::Text>,
    refund_id: Option<i64>,
    message: Option<db::Text>,
    checks: i64,
    next_check_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

impl From<Row> for PaymentRefund {
    fn from(row: Row) -> Self {
        Self {
            id: row.id,
            number: row.number.0,
            order_id: row.order_id,
            channel: row.channel.0,
            amount: row.amount,
            currency: row.currency.0,
            effect: Effect::parse(&row.effect).unwrap_or(Effect::Keep),
            reason: row.reason.0,
            actor: row.actor.0,
            status: Status::parse(&row.status).unwrap_or(Status::Failed),
            channel_ref: row.channel_ref.map(|text| text.0),
            refund_id: row.refund_id,
            message: row.message.map(|text| text.0),
            checks: row.checks,
            next_check_at: row.next_check_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

const COLUMNS: &str = "id, number, order_id, channel, amount, currency, effect, reason, actor, \
     status, channel_ref, refund_id, message, checks, next_check_at, created_at, updated_at";

/// When the watcher first asks the channel about a pending refund, in seconds after it was
/// asked for.
pub const FIRST_CHECK_SECS: i64 = 300;

/// A refund to ask a channel for.
#[derive(Debug, Clone, Copy)]
pub struct NewPaymentRefund<'a> {
    /// The order, paid through `channel`.
    pub order_id: i64,
    pub channel: &'a str,
    /// The money to give back, in the order's currency.
    pub amount: i64,
    pub currency: &'a str,
    pub effect: Effect,
    /// Why, at most 255 bytes.
    pub reason: &'a str,
    pub actor: Actor,
}

/// Keeps the request of refund `new`, pending, with a new number for the channel. The caller
/// checked it first ([`refunds::check`]).
pub async fn create(pool: &Pool, new: &NewPaymentRefund<'_>, now: i64) -> Result<PaymentRefund> {
    let mut tx = db::begin_immediate(pool).await?;
    let id = db::next_id(&mut tx, "payment_refunds").await?;
    let refund = PaymentRefund {
        id,
        number: orders::new_number('R', id),
        order_id: new.order_id,
        channel: new.channel.to_owned(),
        amount: new.amount,
        currency: new.currency.to_owned(),
        effect: new.effect,
        reason: new.reason.to_owned(),
        actor: new.actor.as_str().to_owned(),
        status: Status::Pending,
        channel_ref: None,
        refund_id: None,
        message: None,
        checks: 0,
        next_check_at: Some(now + FIRST_CHECK_SECS),
        created_at: now,
        updated_at: now,
    };
    sqlx::query(
        "INSERT INTO payment_refunds (id, number, order_id, channel, amount, currency, effect, \
         reason, actor, status, checks, next_check_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', 0, ?, ?, ?)",
    )
    .bind(refund.id)
    .bind(&refund.number)
    .bind(refund.order_id)
    .bind(&refund.channel)
    .bind(refund.amount)
    .bind(&refund.currency)
    .bind(refund.effect.as_str())
    .bind(&refund.reason)
    .bind(&refund.actor)
    .bind(refund.next_check_at)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(refund)
}

/// The refund of `channel` with number `number`, if there is one.
pub async fn by_number(pool: &Pool, channel: &str, number: &str) -> Result<Option<PaymentRefund>> {
    let sql = format!("SELECT {COLUMNS} FROM payment_refunds WHERE channel = ? AND number = ?");
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(channel)
        .bind(number)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(PaymentRefund::from))
}

/// Refund `id`, if it exists.
pub async fn get(pool: &Pool, id: i64) -> Result<Option<PaymentRefund>> {
    let sql = format!("SELECT {COLUMNS} FROM payment_refunds WHERE id = ?");
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(PaymentRefund::from))
}

/// The refunds through a channel of order `order_id`, oldest first.
pub async fn of_order(pool: &Pool, order_id: i64) -> Result<Vec<PaymentRefund>> {
    let sql = format!("SELECT {COLUMNS} FROM payment_refunds WHERE order_id = ? ORDER BY id");
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(order_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(PaymentRefund::from).collect())
}

/// The pending refunds whose check is due at `now`, the longest waiting first: at most `limit`.
pub async fn due(pool: &Pool, now: i64, limit: i64) -> Result<Vec<PaymentRefund>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM payment_refunds WHERE status = 'pending' AND next_check_at <= ? \
         ORDER BY next_check_at, id LIMIT ?"
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(now)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(PaymentRefund::from).collect())
}

/// Notes a check of pending refund `id` at its channel: one more, and the next at `next`.
pub async fn checked(pool: &Pool, id: i64, next: i64, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE payment_refunds SET checks = checks + 1, next_check_at = ?, updated_at = ? \
         WHERE id = ? AND status = 'pending'",
    )
    .bind(next)
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Marks pending refund `id` failed: the channel refused it, for `message` (cut at 255
/// bytes). Returns `false` if it was not pending.
pub async fn fail(pool: &Pool, id: i64, message: &str, now: i64) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE payment_refunds SET status = 'failed', message = ?, next_check_at = NULL, \
         updated_at = ? WHERE id = ? AND status = 'pending'",
    )
    .bind(cut(message))
    .bind(now)
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// `text` cut at 255 bytes, on a character boundary.
fn cut(text: &str) -> &str {
    let mut end = text.len().min(255);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What [`complete`] and [`record_reported`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    /// Recorded now.
    Recorded(Refund),
    /// Recorded before (the channel reported it again): nothing changed.
    Already,
    /// The engine refuses to record it with the effect asked for (the order changed since the
    /// request): nothing changed. The caller may record it with another effect.
    Refused(Refusal),
}

/// What a channel confirmed of a refund.
#[derive(Debug, Clone, Copy)]
pub struct Confirmation<'a> {
    /// The channel's id of the refund.
    pub channel_ref: &'a str,
    /// What it gave back; the amount asked for when the channel does not say.
    pub amount: Option<i64>,
    /// The effect to record, when not the one asked for.
    pub effect: Option<Effect>,
    /// Where the request that confirmed it came from, for the audit record.
    pub client_ip: Option<IpAddr>,
}

/// Records pending (or failed) refund `id` as the channel confirmed it, in one write
/// transaction with marking the request done.
pub async fn complete(
    pool: &Pool,
    products: &Products,
    id: i64,
    confirmation: &Confirmation<'_>,
    now: i64,
) -> Result<Completion> {
    let Confirmation {
        channel_ref,
        amount,
        effect,
        client_ip,
    } = *confirmation;
    let Some(request) = get(pool, id).await? else {
        return Ok(Completion::Refused(Refusal::NotFound));
    };
    let mut tx = db::begin_immediate(pool).await?;
    // Claim the request first: a second confirmation waits for this one and finds it done.
    let claimed = sqlx::query(
        "UPDATE payment_refunds SET status = 'done', next_check_at = NULL, updated_at = ? \
         WHERE id = ? AND status <> 'done'",
    )
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !claimed {
        return Ok(Completion::Already);
    }
    if ref_taken(&mut tx, &request.channel, channel_ref, id).await? {
        // Another request has this refund of the channel: this one is the same refund.
        sqlx::query("UPDATE payment_refunds SET message = ? WHERE id = ?")
            .bind("the channel reported this refund for another request")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(Completion::Already);
    }
    let actor = match request.actor.as_str() {
        "admin" => Actor::Admin,
        "cli" => Actor::Cli,
        _ => Actor::Server,
    };
    let new = NewRefund {
        order_id: request.order_id,
        amount: amount.unwrap_or(request.amount),
        effect: effect.unwrap_or(request.effect),
        reason: &request.reason,
        actor,
        origin: if actor == Actor::Server {
            Origin::Channel
        } else {
            Origin::Admin
        },
        admin: None,
        channel_ref: Some(channel_ref),
        client_ip,
    };
    let refund = match refunds::refund_in(&mut tx, products, &new, now).await? {
        Ok(refund) => refund,
        Err(refusal) => return Ok(Completion::Refused(refusal)),
    };
    sqlx::query(
        "UPDATE payment_refunds SET channel_ref = ?, refund_id = ?, amount = ?, effect = ?, \
         message = NULL WHERE id = ?",
    )
    .bind(channel_ref)
    .bind(refund.id)
    .bind(refund.amount)
    .bind(refund.effect.as_str())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Completion::Recorded(refund))
}

/// Marks refund `id` done without recording it in `refunds`, for `message`: the channel gave
/// the money back but the engine cannot record it with any effect (the order was refunded in
/// full here already, say). The admin settles the books by hand.
pub async fn done_unrecorded(
    pool: &Pool,
    id: i64,
    channel_ref: &str,
    message: &str,
    now: i64,
) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let request: Option<String> =
        sqlx::query_scalar("SELECT channel FROM payment_refunds WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(channel) = request else {
        return Ok(false);
    };
    let channel_ref = if ref_taken(&mut tx, &channel, channel_ref, id).await? {
        None
    } else {
        Some(channel_ref)
    };
    let done = sqlx::query(
        "UPDATE payment_refunds SET status = 'done', channel_ref = ?, message = ?, \
         next_check_at = NULL, updated_at = ? WHERE id = ? AND status <> 'done'",
    )
    .bind(channel_ref)
    .bind(cut(message))
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(done)
}

/// Whether another refund of `channel` than `id` has the channel's id `channel_ref`.
async fn ref_taken(tx: &mut db::Tx, channel: &str, channel_ref: &str, id: i64) -> Result<bool> {
    let other: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM payment_refunds WHERE channel = ? AND channel_ref = ? AND id <> ?",
    )
    .bind(channel)
    .bind(channel_ref)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(other.is_some())
}

/// A refund a channel reported that was not asked for here.
#[derive(Debug, Clone, Copy)]
pub struct ReportedRefund<'a> {
    /// The channel's refund number (the merchant's), if it gave one.
    pub number: Option<&'a str>,
    /// The channel's id of the refund.
    pub channel_ref: &'a str,
    /// What it gave back.
    pub amount: i64,
    /// What to record it as.
    pub effect: Effect,
    pub reason: &'a str,
    /// Who refunded it: the channel ([`Origin::Channel`]), or a dispute the buyer won
    /// ([`Origin::Dispute`]).
    pub origin: Origin,
}

/// Records refund `reported` of `order` that its channel reported but nobody asked for here,
/// once: a second report of it (by its number or the channel's id) changes nothing.
pub async fn record_reported(
    pool: &Pool,
    products: &Products,
    order: &Order,
    reported: &ReportedRefund<'_>,
    now: i64,
) -> Result<Completion> {
    let mut tx = db::begin_immediate(pool).await?;
    let known: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM payment_refunds WHERE (channel = ? AND channel_ref = ?) OR number = ?",
    )
    .bind(&order.channel)
    .bind(reported.channel_ref)
    .bind(reported.number.unwrap_or(reported.channel_ref))
    .fetch_optional(&mut *tx)
    .await?;
    if known.is_some() {
        return Ok(Completion::Already);
    }
    let id = db::next_id(&mut tx, "payment_refunds").await?;
    let number = match reported.number {
        Some(number) if !number.is_empty() && number.len() <= 64 => number.to_owned(),
        _ => format!("X{id}"),
    };
    let new = NewRefund {
        order_id: order.id,
        amount: reported.amount,
        effect: reported.effect,
        reason: reported.reason,
        actor: Actor::Server,
        origin: reported.origin,
        admin: None,
        channel_ref: Some(reported.channel_ref),
        client_ip: None,
    };
    let refund = match refunds::refund_in(&mut tx, products, &new, now).await? {
        Ok(refund) => refund,
        Err(refusal) => return Ok(Completion::Refused(refusal)),
    };
    sqlx::query(
        "INSERT INTO payment_refunds (id, number, order_id, channel, amount, currency, effect, \
         reason, actor, status, channel_ref, refund_id, checks, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'server', 'done', ?, ?, 0, ?, ?)",
    )
    .bind(id)
    .bind(&number)
    .bind(order.id)
    .bind(&order.channel)
    .bind(refund.amount)
    .bind(&order.currency)
    .bind(refund.effect.as_str())
    .bind(cut(reported.reason))
    .bind(reported.channel_ref)
    .bind(refund.id)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Completion::Recorded(refund))
}
