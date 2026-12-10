//! The events of product plugins (`plugin_events`, design 4.5): what changed for an account in
//! a product, delivered to the product's plugin (`on-event` of `wit/product.wit`).
//!
//! - **The outbox.** A change queues its event in the write transaction that makes it
//!   ([`queue_in`]), so an event is queued exactly when its change is made. Only products whose
//!   plugin takes events get any ([`event_listeners`](set_listeners), which the server writes
//!   when it loads its plugins); for the others nothing is written.
//! - **Delivery.** The janitor claims due events ([`due`], [`claim`]) and hands them to the
//!   plugin: in the order of their ids per product and account (an event waits while an
//!   earlier one of the same account is pending), at least once (a delivered event is deleted
//!   only after the plugin took it). A failure is tried again with backoff, from
//!   [`FIRST_RETRY_SECS`] doubling up to a day ([`failed`]); after [`DEAD_AFTER_SECS`] the
//!   event is dead, shown in the admin UI until an admin tries it again ([`retry`]) or drops
//!   it ([`discard`]). Dead events do not hold back the account's later ones.
//! - **Payloads** carry ids and the facts of the change, no personal data beyond the account's
//!   id; plugins ask `accounts.get` for more.

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    db::{self, Pool, Text, Tx},
    error::Result,
};

/// The first retry of a failed delivery, in seconds; each further one waits twice as long.
pub const FIRST_RETRY_SECS: i64 = 30;

/// The longest wait between two tries.
pub const MAX_RETRY_SECS: i64 = 24 * 60 * 60;

/// How long an event is tried before it is dead: 7 days after it happened.
pub const DEAD_AFTER_SECS: i64 = 7 * 24 * 60 * 60;

/// How long a delivery may hold an event: longer than the 30 s a plugin call may take.
pub const CLAIM_SECS: i64 = 120;

/// The longest error kept with an event, in bytes.
const MAX_ERROR_BYTES: usize = 1024;

/// What happened (`event-kind` of `wit/product.wit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// An order was paid and what it bought given.
    #[serde(rename = "order.paid")]
    OrderPaid {
        /// The order's id.
        order: i64,
        /// Its number for people and channels.
        number: String,
        /// What it bought: `plan`, `upgrade`, `seats`, `codes`, `credits` or `bill`
        /// ([`crate::hooks::OrderKind`]); not `kind`, which names the event's kind. `plan` for
        /// an event queued before events said it.
        #[serde(default = "plan_kind")]
        order_kind: String,
        /// The plan it bought; of add-on seats, the plan that ran; of a bill, its number.
        plan: String,
        /// Add-on seats or codes: how many; 1 otherwise, and for an event queued before events
        /// said it.
        #[serde(default = "one")]
        quantity: i64,
        /// What was paid, in minor units.
        amount: i64,
        /// Its currency.
        currency: String,
        /// The payment channel.
        channel: String,
    },
    /// A paid order was refunded, in full or in part.
    #[serde(rename = "order.refunded")]
    OrderRefunded {
        /// The order's id.
        order: i64,
        /// Its number.
        number: String,
        /// The amount of this refund, in minor units.
        amount: i64,
        /// Its currency.
        currency: String,
        /// The whole price is refunded now.
        full: bool,
        /// The refund's id.
        #[serde(default)]
        refund_id: i64,
        /// What it did to what the order gave: `full`, `keep` or `shrink`.
        #[serde(default)]
        effect: String,
        /// Who refunded it ([`crate::refunds::Origin`]).
        #[serde(default)]
        origin: String,
    },
    /// The account was granted time of the product.
    #[serde(rename = "entitlement.granted")]
    EntitlementGranted {
        /// The plan.
        plan: String,
        /// Its tier.
        tier: String,
        /// Where the grant came from (`admin`, `code`, `order`, `store`, `plugin`, `trial`).
        source: String,
        /// What it came from.
        reference: String,
        /// The entitlement's `paid_until` afterwards.
        paid_until: i64,
        /// Its seats afterwards.
        seats: i64,
    },
    /// The time paid ends soon (the renewal reminder's window).
    #[serde(rename = "entitlement.ending")]
    EntitlementEnding {
        /// When it ends.
        paid_until: i64,
    },
    /// The time paid ended.
    #[serde(rename = "entitlement.lapsed")]
    EntitlementLapsed {
        /// When it ended.
        paid_until: i64,
    },
    /// The account signed a mandate: the product renews automatically.
    #[serde(rename = "mandate.created")]
    MandateCreated {
        /// The mandate's id.
        mandate: i64,
        /// Its payment channel.
        channel: String,
        /// The plan each period buys.
        plan: String,
    },
    /// A signed mandate was cancelled or ended: the product no longer renews.
    #[serde(rename = "mandate.cancelled")]
    MandateCancelled {
        /// The mandate's id.
        mandate: i64,
        /// Its payment channel.
        channel: String,
        /// The plan each period bought.
        plan: String,
    },
    /// Charging a period of a mandate failed; it is tried again, or the mandate ends.
    #[serde(rename = "mandate.charge_failed")]
    MandateChargeFailed {
        /// The mandate's id.
        mandate: i64,
        /// Its payment channel.
        channel: String,
        /// The plan the period buys.
        plan: String,
        /// The channel's reason.
        reason: String,
    },
    /// A device of the product was registered to the account.
    #[serde(rename = "device.registered")]
    DeviceRegistered {
        /// The device's id.
        device: i64,
    },
    /// A device of the product left the account (signed out or revoked).
    #[serde(rename = "device.removed")]
    DeviceRemoved {
        /// The device's id.
        device: i64,
    },
    /// The account asked to be deleted; it can still undo it.
    #[serde(rename = "account.deleting")]
    AccountDeleting,
    /// The account is gone.
    #[serde(rename = "account.deleted")]
    AccountDeleted,
    /// The account's prepaid credits ran low: below a fifth of its last top-up
    /// ([`crate::credits`]).
    #[serde(rename = "credits.low")]
    CreditsLow {
        /// The balance, in minor units.
        balance: i64,
        /// Its currency.
        currency: String,
    },
    /// A monthly bill of postpaid usage was issued ([`crate::bills`]).
    #[serde(rename = "bill.issued")]
    BillIssued {
        /// The bill's number.
        number: String,
        /// What it comes to, in minor units.
        amount: i64,
        /// Its currency.
        currency: String,
        /// When it is due.
        due_at: i64,
    },
    /// A bill was not paid by its due date: the account's metered services fell to their free
    /// tier.
    #[serde(rename = "bill.overdue")]
    BillOverdue {
        /// The bill's number.
        number: String,
        /// What it comes to, in minor units.
        amount: i64,
        /// Its currency.
        currency: String,
    },
    /// The account joined an organization that holds the product ([`crate::organizations`]).
    #[serde(rename = "member.joined")]
    MemberJoined {
        /// The organization's id.
        organization: i64,
        /// Its name.
        name: String,
        /// How: `invited` (it accepted an invitation) or `payer` (an admin made it the payer).
        reason: String,
    },
    /// The account left an organization that holds the product.
    #[serde(rename = "member.left")]
    MemberLeft {
        /// The organization's id.
        organization: i64,
        /// Its name.
        name: String,
        /// Why: `left`, `removed` (by the payer or an admin) or `dissolved`.
        reason: String,
    },
    /// The account uses its organization's entitlement to the product through a seat from now
    /// on.
    #[serde(rename = "seat.assigned")]
    SeatAssigned {
        /// The organization's id.
        organization: i64,
        /// Its name.
        name: String,
        /// The product.
        product: String,
        /// The tier the seat gives.
        tier: String,
        /// Why: `assigned` (by the payer or an admin) or `renewed` (the organization's
        /// entitlement is active again, and the seat was still assigned).
        reason: String,
    },
    /// The account's seat of the product ended
    /// ([`SeatEnd`](crate::organizations::SeatEnd)).
    #[serde(rename = "seat.removed")]
    SeatRemoved {
        /// The organization's id.
        organization: i64,
        /// Its name.
        name: String,
        /// The product.
        product: String,
        /// The tier the seat gave.
        tier: String,
        /// Why: `taken_back`, `left`, `removed`, `reduced`, `lapsed` or `dissolved`.
        reason: String,
    },
}

impl Event {
    /// The kind's name, as stored: `order.paid`, ...
    pub fn kind(&self) -> &'static str {
        match self {
            Self::OrderPaid { .. } => "order.paid",
            Self::OrderRefunded { .. } => "order.refunded",
            Self::EntitlementGranted { .. } => "entitlement.granted",
            Self::EntitlementEnding { .. } => "entitlement.ending",
            Self::EntitlementLapsed { .. } => "entitlement.lapsed",
            Self::MandateCreated { .. } => "mandate.created",
            Self::MandateCancelled { .. } => "mandate.cancelled",
            Self::MandateChargeFailed { .. } => "mandate.charge_failed",
            Self::DeviceRegistered { .. } => "device.registered",
            Self::DeviceRemoved { .. } => "device.removed",
            Self::AccountDeleting => "account.deleting",
            Self::AccountDeleted => "account.deleted",
            Self::CreditsLow { .. } => "credits.low",
            Self::BillIssued { .. } => "bill.issued",
            Self::BillOverdue { .. } => "bill.overdue",
            Self::MemberJoined { .. } => "member.joined",
            Self::MemberLeft { .. } => "member.left",
            Self::SeatAssigned { .. } => "seat.assigned",
            Self::SeatRemoved { .. } => "seat.removed",
        }
    }

    /// The facts of the event as stored: the JSON of the event without its kind.
    fn payload(&self) -> String {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        if let Some(object) = value.as_object_mut() {
            object.remove("kind");
        }
        value.to_string()
    }

    /// The event of `kind` with the facts `payload`, as stored.
    fn parse(kind: &str, payload: &str) -> Option<Self> {
        let mut value: serde_json::Value = serde_json::from_str(payload).ok()?;
        value
            .as_object_mut()?
            .insert("kind".to_owned(), json!(kind));
        serde_json::from_value(value).ok()
    }
}

/// The order kind of an `order.paid` queued before events named it.
fn plan_kind() -> String {
    "plan".to_owned()
}

/// The quantity of an `order.paid` queued before events named it.
fn one() -> i64 {
    1
}

/// An event in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    /// Its id: unique, and the same when it is delivered again.
    pub id: i64,
    /// The product whose plugin it goes to.
    pub product: String,
    /// The account.
    pub user_id: i64,
    /// What happened; `None` for an event this server cannot read (its kind is in
    /// [`Queued::kind`], its facts in [`Queued::payload`]).
    pub event: Option<Event>,
    /// The kind's name.
    pub kind: String,
    /// The facts as stored: a JSON object, the event's fields without its kind.
    pub payload: String,
    /// When it happened.
    pub at: i64,
    /// Whether it is dead (tried for [`DEAD_AFTER_SECS`] in vain).
    pub dead: bool,
    /// Tries so far.
    pub attempts: i64,
    /// When it is tried next.
    pub next_at: i64,
    /// The latest failure.
    pub last_error: Option<String>,
}

type Row = (
    i64,
    Text,
    i64,
    Text,
    String,
    i64,
    Text,
    i64,
    i64,
    Option<String>,
);

const COLUMNS: &str =
    "id, product, user_id, kind, payload, at, state, attempts, next_at, last_error";

fn queued(row: Row) -> Queued {
    let (id, product, user_id, kind, payload, at, state, attempts, next_at, last_error) = row;
    Queued {
        id,
        product: product.0,
        user_id,
        event: Event::parse(&kind, &payload),
        kind: kind.0,
        payload,
        at,
        dead: state.0 == "dead",
        attempts,
        next_at,
        last_error,
    }
}

/// Queues `event` of `user_id` for the plugin of `product` inside `tx`, if that plugin takes
/// events; nothing otherwise. Returns whether it was queued.
pub async fn queue_in(
    tx: &mut Tx,
    user_id: i64,
    product: &str,
    event: &Event,
    now: i64,
) -> Result<bool> {
    let listens: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM event_listeners WHERE product = ?")
            .bind(product)
            .fetch_optional(&mut **tx)
            .await?;
    if listens.is_none() {
        return Ok(false);
    }
    insert_in(tx, user_id, product, event, now).await?;
    Ok(true)
}

/// Queues `event` of `user_id` for every product whose plugin takes events, inside `tx`: what
/// happened to the account as a whole.
pub async fn queue_all_in(tx: &mut Tx, user_id: i64, event: &Event, now: i64) -> Result<()> {
    let products: Vec<Text> = sqlx::query_scalar("SELECT product FROM event_listeners")
        .fetch_all(&mut **tx)
        .await?;
    for product in products {
        insert_in(tx, user_id, &product, event, now).await?;
    }
    Ok(())
}

async fn insert_in(
    tx: &mut Tx,
    user_id: i64,
    product: &str,
    event: &Event,
    now: i64,
) -> Result<()> {
    let id = db::next_id(tx, "plugin_events").await?;
    sqlx::query(
        "INSERT INTO plugin_events (id, product, user_id, kind, payload, at, next_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(product)
    .bind(user_id)
    .bind(event.kind())
    .bind(event.payload())
    .bind(now)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Makes `products` the products whose plugins take events, as the server that loaded its
/// plugins found them. Products no longer listed get no new events; their queued ones wait.
pub async fn set_listeners(pool: &Pool, products: &[String], now: i64) -> Result<()> {
    let mut tx = db::begin_immediate(pool).await?;
    let current: Vec<Text> = sqlx::query_scalar("SELECT product FROM event_listeners")
        .fetch_all(&mut *tx)
        .await?;
    for gone in current
        .iter()
        .filter(|listed| !products.iter().any(|product| product == &listed.0))
    {
        sqlx::query("DELETE FROM event_listeners WHERE product = ?")
            .bind(&gone.0)
            .execute(&mut *tx)
            .await?;
    }
    for product in products {
        if !current.iter().any(|listed| &listed.0 == product) {
            sqlx::query("INSERT INTO event_listeners (product, since) VALUES (?, ?)")
                .bind(product)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// The products whose plugins take events.
pub async fn listeners(pool: &Pool) -> Result<Vec<String>> {
    let rows: Vec<Text> =
        sqlx::query_scalar("SELECT product FROM event_listeners ORDER BY product")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(String::from).collect())
}

/// The events due at `now`, at most `limit`, oldest first: pending, past their `next_at`, not
/// claimed by another delivery, and the first pending one of their product and account.
pub async fn due(pool: &Pool, now: i64, limit: i64) -> Result<Vec<Queued>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM plugin_events e \
         WHERE e.state = 'pending' AND e.next_at <= ? \
         AND (e.claimed_until IS NULL OR e.claimed_until <= ?) \
         AND NOT EXISTS (SELECT 1 FROM plugin_events p WHERE p.product = e.product \
         AND p.user_id = e.user_id AND p.state = 'pending' AND p.id < e.id) \
         ORDER BY e.id LIMIT ?"
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(now)
        .bind(now)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(queued).collect())
}

/// Claims event `id` for `holder` for [`CLAIM_SECS`], unless another holder claimed it or it
/// is no longer pending. Returns whether `holder` has it.
pub async fn claim(pool: &Pool, id: i64, holder: &str, now: i64) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let claimed = sqlx::query(
        "UPDATE plugin_events SET holder = ?, claimed_until = ? \
         WHERE id = ? AND state = 'pending' \
         AND (claimed_until IS NULL OR claimed_until <= ? OR holder = ?)",
    )
    .bind(holder)
    .bind(now.saturating_add(CLAIM_SECS))
    .bind(id)
    .bind(now)
    .bind(holder)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(claimed)
}

/// Removes event `id`, which the plugin took.
pub async fn delivered(pool: &Pool, id: i64) -> Result<()> {
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query("DELETE FROM plugin_events WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// The wait before try `attempts + 1` of an event: [`FIRST_RETRY_SECS`] doubled per try, at
/// most [`MAX_RETRY_SECS`].
pub fn backoff(attempts: i64) -> i64 {
    let doublings = u32::try_from(attempts.clamp(1, 32) - 1).unwrap_or(31);
    FIRST_RETRY_SECS
        .saturating_mul(1_i64.checked_shl(doublings).unwrap_or(i64::MAX))
        .min(MAX_RETRY_SECS)
}

/// Records that delivering event `id` failed with `error` at `now`: it is tried again after
/// [`backoff`], or is dead once it happened [`DEAD_AFTER_SECS`] ago. Returns whether it is
/// dead now.
pub async fn failed(pool: &Pool, id: i64, error: &str, now: i64) -> Result<bool> {
    let mut error = error.to_owned();
    if error.len() > MAX_ERROR_BYTES {
        let mut end = MAX_ERROR_BYTES;
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        error.truncate(end);
    }
    let mut tx = db::begin_immediate(pool).await?;
    let row: Option<(i64, i64)> =
        sqlx::query_as("SELECT attempts, at FROM plugin_events WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((attempts, at)) = row else {
        return Ok(false);
    };
    let attempts = attempts + 1;
    let next_at = now.saturating_add(backoff(attempts));
    let dead = next_at.saturating_sub(at) > DEAD_AFTER_SECS;
    sqlx::query(
        "UPDATE plugin_events SET attempts = ?, next_at = ?, last_error = ?, state = ?, \
         holder = NULL, claimed_until = NULL WHERE id = ?",
    )
    .bind(attempts)
    .bind(if dead { now } else { next_at })
    .bind(&error)
    .bind(if dead { "dead" } else { "pending" })
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(dead)
}

/// Puts event `id` back in the queue to be delivered at once: a dead event (it gets another
/// [`DEAD_AFTER_SECS`] from `now`), or a pending one waiting for its next try. Returns whether
/// there was such an event.
pub async fn retry(pool: &Pool, id: i64, now: i64) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let retried = sqlx::query(
        // `at` first: MySQL assigns from left to right, and the later ones see the new values.
        "UPDATE plugin_events SET at = CASE WHEN state = 'dead' THEN ? ELSE at END, \
         state = 'pending', next_at = ?, holder = NULL, claimed_until = NULL WHERE id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(retried)
}

/// Deletes event `id` undelivered (an admin dropped it). Returns whether it existed.
pub async fn discard(pool: &Pool, id: i64) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let dropped = sqlx::query("DELETE FROM plugin_events WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(dropped)
}

/// Event `id`.
pub async fn get(pool: &Pool, id: i64) -> Result<Option<Queued>> {
    let sql = format!("SELECT {COLUMNS} FROM plugin_events WHERE id = ?");
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(queued))
}

/// The queue as the admin UI shows it: dead events (if `dead`) or pending ones, oldest first,
/// at most `limit`.
pub async fn list(pool: &Pool, dead: bool, limit: i64) -> Result<Vec<Queued>> {
    let sql = format!("SELECT {COLUMNS} FROM plugin_events WHERE state = ? ORDER BY id LIMIT ?");
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(if dead { "dead" } else { "pending" })
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(queued).collect())
}

/// How many events are pending and how many dead.
pub async fn counts(pool: &Pool) -> Result<(i64, i64)> {
    let rows: Vec<(Text, i64)> =
        sqlx::query_as("SELECT state, COUNT(*) FROM plugin_events GROUP BY state")
            .fetch_all(pool)
            .await?;
    let count = |state: &str| {
        rows.iter()
            .find(|(each, _)| each.0 == state)
            .map_or(0, |(_, count)| *count)
    };
    Ok((count("pending"), count("dead")))
}

/// The entitlements whose end comes within `window` seconds of `now` or passed (at most 7
/// days ago) and whose plugin takes events, and that were not told of it yet: queues
/// `entitlement.ending` and `entitlement.lapsed`, at most `limit` of each, and notes each end
/// so that it is told once. Returns how many were queued.
pub async fn queue_ends(pool: &Pool, window: i64, now: i64, limit: i64) -> Result<u64> {
    let ending: Vec<(i64, Text, i64)> = sqlx::query_as(
        "SELECT e.user_id, e.product, e.paid_until FROM entitlements e \
         JOIN event_listeners l ON l.product = e.product \
         WHERE e.paid_until > ? AND e.paid_until <= ? \
         AND (e.ending_noted IS NULL OR e.ending_noted <> e.paid_until) \
         ORDER BY e.paid_until LIMIT ?",
    )
    .bind(now)
    .bind(now.saturating_add(window))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let lapsed: Vec<(i64, Text, i64)> = sqlx::query_as(
        "SELECT e.user_id, e.product, e.paid_until FROM entitlements e \
         JOIN event_listeners l ON l.product = e.product \
         WHERE e.paid_until <= ? AND e.paid_until > ? \
         AND (e.lapse_noted IS NULL OR e.lapse_noted <> e.paid_until) \
         ORDER BY e.paid_until LIMIT ?",
    )
    .bind(now)
    .bind(now.saturating_sub(DEAD_AFTER_SECS))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut queued = 0;
    for (lapse, rows) in [(false, ending), (true, lapsed)] {
        for (user_id, product, paid_until) in rows {
            let mut tx = db::begin_immediate(pool).await?;
            // Noted only while the end is still the one read: a grant since moved it.
            let column = if lapse { "lapse_noted" } else { "ending_noted" };
            let sql = format!(
                "UPDATE entitlements SET {column} = paid_until \
                 WHERE user_id = ? AND product = ? AND paid_until = ?"
            );
            let noted = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(user_id)
                .bind(&product.0)
                .bind(paid_until)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                == 1;
            if noted {
                let event = if lapse {
                    Event::EntitlementLapsed { paid_until }
                } else {
                    Event::EntitlementEnding { paid_until }
                };
                if queue_in(&mut tx, user_id, &product, &event, now).await? {
                    queued += 1;
                }
            }
            tx.commit().await?;
        }
    }
    Ok(queued)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_store_their_kind_apart_from_their_facts() {
        let event = Event::OrderPaid {
            order: 7,
            number: "7".into(),
            order_kind: "plan".into(),
            plan: "month".into(),
            quantity: 1,
            amount: 2880,
            currency: "CNY".into(),
            channel: "example-pay".into(),
        };
        assert_eq!(event.kind(), "order.paid");
        let payload = event.payload();
        let facts: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert!(facts.get("kind").is_none(), "{payload}");
        assert_eq!(facts["order_kind"], "plan");
        assert_eq!(Event::parse("order.paid", &payload), Some(event.clone()));
        // Queued before events named the order's kind and quantity.
        let older = r#"{"order":7,"number":"7","plan":"month","amount":2880,"currency":"CNY","channel":"example-pay"}"#;
        assert_eq!(Event::parse("order.paid", older), Some(event));
        assert_eq!(
            Event::parse("account.deleted", "{}"),
            Some(Event::AccountDeleted)
        );
        assert_eq!(Event::parse("order.unknown", "{}"), None);
    }

    #[test]
    fn retries_back_off_to_a_day() {
        assert_eq!(backoff(1), 30);
        assert_eq!(backoff(2), 60);
        assert_eq!(backoff(3), 120);
        assert_eq!(backoff(12), 61_440);
        assert_eq!(backoff(13), MAX_RETRY_SECS);
        assert_eq!(backoff(1000), MAX_RETRY_SECS);
    }
}
