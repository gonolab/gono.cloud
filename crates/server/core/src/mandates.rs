//! Auto-renewal (`payment_mandates` table): an account lets a payment channel charge the price
//! of a plan for each period, on the server's request, until either side cancels it (a mandate,
//! WeChat Pay's 委托代扣). The channels are plugins (the `mandates` export of the payment world);
//! the server's payment engine drives them (`crates/server/bin/src/payments.rs`), this module
//! keeps what the engine decided.
//!
//! - **Signing.** A mandate starts [`State::Pending`] when the buyer chooses auto-renewal
//!   ([`create`]): with the first period paid at once (an order of the mandate,
//!   `first_order_id`), or alone to start a free trial that converts to a paid plan at its end
//!   (`trial`, D36). The channel reports it signed ([`signed`]): it is [`State::Active`] and
//!   `mandate.created` is queued. One that is not signed within [`SIGN_SECS`] ends
//!   ([`EndReason::Unsigned`]). An account has at most one live mandate per product.
//! - **Renewing.** The price is the one the account consented to (`price`): what it pays for
//!   the plan without a coupon when it signs (an offer price it pays keeps, [`crate::sales`]).
//!   [`RENEW_LEAD_SECS`] before the time paid ends, the renewal job of the server places the
//!   order of the next period at what the account pays then ([`renewal_price`]), tells the
//!   buyer where the channel needs a notice before each charge (WeChat Pay's 预扣费通知), and
//!   charges it no earlier than [`CHARGE_LEAD_SECS`] before the end. The order is paid and
//!   fulfilled like any other ([`crate::orders::fulfil`]). A charge that fails is tried again
//!   [`RETRY_SECS`] later, then twice as long each time; after [`MAX_FAILURES`] the mandate ends
//!   ([`EndReason::ChargeFailed`]) and the time paid runs out. Each failure queues
//!   `mandate.charge_failed`.
//! - **A higher price** (D28) of the plan needs the account's consent: the mandate waits in
//!   [`State::AwaitingConsent`] with the new price, charges nothing, and ends at the end of the
//!   time paid unless the account accepts ([`accept`]) before. A lower price is simply charged.
//! - **Cancelling** ([`end`]): the account (account page, mini program) at any time, the
//!   channel (the buyer cancelled there), the deletion of the account ([`end_all_in`]), an admin.
//!   The time paid stays; a trial that signing started ends with it. The channel is asked to
//!   cancel a signed mandate until it did (`cancel_at`). `mandate.cancelled` is queued for every
//!   signed mandate that ends.
//! - **Retention.** Like orders, mandates of a deleted account are anonymized
//!   ([`crate::orders::anonymize_in`]) and purged with them.
//! - **Bills** (D42, [`Pays::Bills`]): a mandate may pay the account's postpaid bills of a
//!   metered product (its `product`, D45) instead of a plan ([`crate::bills`]). It is signed
//!   alone, for a cap (`price`: the product's postpaid cap or a lower one the signer chose) and
//!   in the currency of the product's bills. Each bill of the product issued after it was
//!   signed, in its currency and at most its cap, is collected through it ([`collect_bill`],
//!   [`place_bill`]): an order pays the bill, noticed and charged like a renewal. A charge that
//!   fails leaves the bill to its page and the overdue rules (`collection` `failed`);
//!   [`MAX_BILL_FAILURES`] bills in a row that fail end the mandate. An account has at most one
//!   live mandate of bills per metered product.
//! - **Organizations** (D43, [`crate::organizations`]): the payer signs for the organization,
//!   whose holder account is the mandate's. A renewal of a plan renews the add-on seats the
//!   holder has with it, at the tier's seat price for the plan's months
//!   ([`renewal_price`]); more seats are a higher price, which needs consent. Handing the
//!   organization to another payer ends its mandates ([`EndReason::PayerChanged`]); dissolving it
//!   deletes the holder, which cancels them.
//! - **Upgrades** (D50, [`follow_upgrade_in`]): when an upgrade order of the product is paid
//!   while a mandate renews a plan of a lower tier (both perpetual, or neither), the mandate
//!   renews the upgrade's plan from then on. At what the account pays for it now, if that is
//!   not above the consented price (which becomes it); above, it waits for the account's
//!   consent to that price ([`State::AwaitingConsent`], D28) and ends with the time paid without
//!   it; a plan not sold in the mandate's currency ends it. The plan and price before are kept
//!   for each upgrade: a full refund of the upgrade moves the mandate back to them
//!   ([`move_back_in`]), one upgrade at a time, the latest first.
//! - **A charge under way** is never closed here: when a mandate ends or moves while the
//!   channel was asked to charge its order, the order stays pending and the payment watcher
//!   asks the channel about it; a bill it pays stays `collecting` until the channel answers.

use std::net::IpAddr;

use sqlx::FromRow;

use crate::{
    audit::{self, Actor, Record},
    db::{self, Pool, Tx},
    error::{Error, Result},
    events::{self, Event},
    orders::{self, Kind},
    products::Products,
    quotes::{self, Ask},
};

/// How long a buyer has to sign a mandate at the channel, in seconds.
pub const SIGN_SECS: i64 = 86_400;

/// When the renewal job first asks the channel about a mandate that is not signed yet, in
/// seconds after it was made (the channel's notification usually comes first).
pub const FIRST_QUERY_SECS: i64 = 10 * 60;

/// How long before the time paid ends the order of the next period is placed and the buyer
/// told of the charge (the channel's notice), in seconds.
pub const RENEW_LEAD_SECS: i64 = 3 * 86_400;

/// How long before the time paid ends the next period is charged at the earliest, in seconds.
pub const CHARGE_LEAD_SECS: i64 = 86_400;

/// How long the order of a renewal stays open for its charge, in seconds.
pub const RENEWAL_ORDER_SECS: i64 = 7 * 86_400;

/// The wait after the first failed charge of a period, in seconds; it doubles with each.
pub const RETRY_SECS: i64 = 6 * 3600;

/// After this many failed charges of a period, the mandate ends.
pub const MAX_FAILURES: i64 = 4;

/// After this many bills in a row that could not be collected, a mandate of bills ends.
pub const MAX_BILL_FAILURES: i64 = 2;

/// The `plan` of a mandate of bills, which pays no plan.
pub const BILLS_PLAN: &str = "bills";

/// What a mandate pays (`kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pays {
    /// Each period of a plan, at the consented price.
    Plan,
    /// The account's postpaid bills, each at most the consented cap (D42).
    Bills,
}

impl Pays {
    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Bills => "bills",
        }
    }

    /// The kind of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "plan" => Some(Self::Plan),
            "bills" => Some(Self::Bills),
            _ => None,
        }
    }
}

/// Where a mandate stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Waiting to be signed at the channel.
    Pending,
    /// Signed: the server charges each period.
    Active,
    /// The price went up: charges wait for the account's consent.
    AwaitingConsent,
    /// Cancelled by the account, the channel, an admin or the account's deletion.
    Cancelled,
    /// Ended by the server: unsigned, charges that failed, a price not accepted, a plan no
    /// longer sold.
    Ended,
}

impl State {
    /// Every state.
    pub const ALL: [Self; 5] = [
        Self::Pending,
        Self::Active,
        Self::AwaitingConsent,
        Self::Cancelled,
        Self::Ended,
    ];

    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::AwaitingConsent => "awaiting_consent",
            Self::Cancelled => "cancelled",
            Self::Ended => "ended",
        }
    }

    /// The state of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }

    /// Whether the mandate is not over: pending, active or awaiting consent.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Pending | Self::Active | Self::AwaitingConsent)
    }
}

/// Why a mandate is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// It was not signed in time.
    Unsigned,
    /// The account cancelled it.
    Account,
    /// The buyer cancelled it at the channel.
    Channel,
    /// The account was deleted.
    AccountDeleted,
    /// An admin cancelled it.
    Admin,
    /// Its charges failed [`MAX_FAILURES`] times.
    ChargeFailed,
    /// The account did not accept a higher price before the time paid ended.
    PriceNotAccepted,
    /// The plan is no longer sold in its currency.
    NotSold,
    /// It was signed while its first period was not paid.
    Unpaid,
    /// It was to start a trial the account had had already.
    TrialUsed,
    /// The organization it paid for was handed to another payer, who signs again.
    PayerChanged,
}

impl EndReason {
    /// Every reason.
    pub const ALL: [Self; 11] = [
        Self::Unsigned,
        Self::Account,
        Self::Channel,
        Self::AccountDeleted,
        Self::Admin,
        Self::ChargeFailed,
        Self::PriceNotAccepted,
        Self::NotSold,
        Self::Unpaid,
        Self::TrialUsed,
        Self::PayerChanged,
    ];

    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unsigned => "unsigned",
            Self::Account => "account",
            Self::Channel => "channel",
            Self::AccountDeleted => "account_deleted",
            Self::Admin => "admin",
            Self::ChargeFailed => "charge_failed",
            Self::PriceNotAccepted => "price_not_accepted",
            Self::NotSold => "not_sold",
            Self::Unpaid => "unpaid",
            Self::TrialUsed => "trial_used",
            Self::PayerChanged => "payer_changed",
        }
    }

    /// The reason of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == text)
    }

    /// The state a mandate that ends for this reason is in: cancelled by someone, or ended by
    /// the server.
    pub fn state(self) -> State {
        match self {
            Self::Account
            | Self::Channel
            | Self::AccountDeleted
            | Self::Admin
            | Self::PayerChanged => State::Cancelled,
            _ => State::Ended,
        }
    }
}

/// A mandate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mandate {
    /// Row id.
    pub id: i64,
    /// The number the channel sees: unique, ASCII letters and digits, at most 32.
    pub number: String,
    /// The account; negative once it was deleted.
    pub user_id: i64,
    /// The product: of the plan, or the metered product of the bills.
    pub product: String,
    /// What it pays.
    pub pays: Pays,
    /// The plan each period buys; [`BILLS_PLAN`] for bills.
    pub plan: String,
    /// The currency of its charges.
    pub currency: String,
    /// The price of a period the account consented to, in minor units; for bills, the most
    /// one charge may be (the cap).
    pub price: i64,
    /// The payment channel.
    pub channel: String,
    /// The channel's method it was signed with.
    pub method: Option<String>,
    /// The channel's id of it, once signed.
    pub channel_ref: Option<String>,
    /// Where it stands.
    pub state: State,
    /// The trial plan that signing it started, if it was signed for a trial.
    pub trial: Option<String>,
    /// The order paid while signing, if any.
    pub first_order_id: Option<i64>,
    /// The higher price that waits for the account's consent.
    pub new_price: Option<i64>,
    /// The order of the period being charged.
    pub renewal_order_id: Option<i64>,
    /// That order, once the channel was told of its charge (`mandate-notice`).
    pub notice_order_id: Option<i64>,
    /// The failed charges of that period.
    pub failures: i64,
    /// When the renewal job looks at it next.
    pub next_at: Option<i64>,
    /// When the channel is asked (again) to cancel it.
    pub cancel_at: Option<i64>,
    /// Why it is over.
    pub end_reason: Option<EndReason>,
    /// When it was made, UNIX seconds.
    pub created_at: i64,
    /// Its last change.
    pub updated_at: i64,
    /// Until when it may be signed.
    pub expires_at: i64,
    /// When the channel reported it signed.
    pub signed_at: Option<i64>,
    /// When it was cancelled or ended.
    pub ended_at: Option<i64>,
}

impl Mandate {
    /// The price its next charge has: the higher one while it waits for consent.
    pub fn next_price(&self) -> i64 {
        self.new_price.unwrap_or(self.price)
    }
}

const COLUMNS: &str = "id, number, user_id, product, plan, currency, price, channel, method, \
     channel_ref, state, trial, first_order_id, new_price, renewal_order_id, notice_order_id, \
     failures, next_at, cancel_at, end_reason, created_at, updated_at, expires_at, signed_at, ended_at, \
     kind";

#[derive(FromRow)]
struct Row {
    id: i64,
    number: db::Text,
    user_id: i64,
    product: db::Text,
    plan: db::Text,
    currency: db::Text,
    price: i64,
    channel: db::Text,
    method: Option<db::Text>,
    channel_ref: Option<db::Text>,
    state: db::Text,
    trial: Option<db::Text>,
    first_order_id: Option<i64>,
    new_price: Option<i64>,
    renewal_order_id: Option<i64>,
    notice_order_id: Option<i64>,
    failures: i64,
    next_at: Option<i64>,
    cancel_at: Option<i64>,
    end_reason: Option<db::Text>,
    created_at: i64,
    updated_at: i64,
    expires_at: i64,
    signed_at: Option<i64>,
    ended_at: Option<i64>,
    kind: db::Text,
}

impl TryFrom<Row> for Mandate {
    type Error = Error;

    fn try_from(row: Row) -> Result<Self> {
        let state = State::parse(&row.state).ok_or_else(|| {
            Error::Database(sqlx::Error::Decode(
                format!("mandate {} has an unknown state", row.id).into(),
            ))
        })?;
        let pays = Pays::parse(&row.kind).ok_or_else(|| {
            Error::Database(sqlx::Error::Decode(
                format!("mandate {} pays an unknown kind", row.id).into(),
            ))
        })?;
        Ok(Self {
            id: row.id,
            number: row.number.0,
            user_id: row.user_id,
            product: row.product.0,
            pays,
            plan: row.plan.0,
            currency: row.currency.0,
            price: row.price,
            channel: row.channel.0,
            method: row.method.map(|text| text.0),
            channel_ref: row.channel_ref.map(|text| text.0),
            state,
            trial: row.trial.map(|text| text.0),
            first_order_id: row.first_order_id,
            new_price: row.new_price,
            renewal_order_id: row.renewal_order_id,
            notice_order_id: row.notice_order_id,
            failures: row.failures,
            next_at: row.next_at,
            cancel_at: row.cancel_at,
            end_reason: row.end_reason.and_then(|reason| EndReason::parse(&reason)),
            created_at: row.created_at,
            updated_at: row.updated_at,
            expires_at: row.expires_at,
            signed_at: row.signed_at,
            ended_at: row.ended_at,
        })
    }
}

async fn one(conn: &mut sqlx::AnyConnection, filter: &str, value: i64) -> Result<Option<Mandate>> {
    let sql = format!("SELECT {COLUMNS} FROM payment_mandates WHERE {filter}");
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(value)
        .fetch_optional(&mut *conn)
        .await?;
    row.map(Mandate::try_from).transpose()
}

async fn many(pool: &Pool, sql: String, binds: &[i64]) -> Result<Vec<Mandate>> {
    let mut query = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql));
    for bind in binds {
        query = query.bind(*bind);
    }
    query
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(Mandate::try_from)
        .collect()
}

/// Mandate `id`, inside a transaction or on a connection.
pub(crate) async fn get_in(conn: &mut sqlx::AnyConnection, id: i64) -> Result<Option<Mandate>> {
    one(conn, "id = ?", id).await
}

/// Mandate `id`, if it exists.
pub async fn get(pool: &Pool, id: i64) -> Result<Option<Mandate>> {
    let mut conn = pool.acquire().await?;
    get_in(&mut conn, id).await
}

/// The mandate of number `number`, if there is one.
pub async fn by_number(pool: &Pool, number: &str) -> Result<Option<Mandate>> {
    let sql = format!("SELECT {COLUMNS} FROM payment_mandates WHERE number = ?");
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(number)
        .fetch_optional(pool)
        .await?;
    row.map(Mandate::try_from).transpose()
}

/// The mandates of account `user_id`, newest first.
pub async fn of_user(pool: &Pool, user_id: i64) -> Result<Vec<Mandate>> {
    many(
        pool,
        format!("SELECT {COLUMNS} FROM payment_mandates WHERE user_id = ? ORDER BY id DESC"),
        &[user_id],
    )
    .await
}

/// The signed mandate of account `user_id` that renews a plan of `product` and is not over
/// (active or awaiting consent), if any.
pub async fn current(pool: &Pool, user_id: i64, product: &str) -> Result<Option<Mandate>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM payment_mandates WHERE user_id = ? AND product = ? \
         AND kind = 'plan' AND state IN ('active', 'awaiting_consent') ORDER BY id DESC LIMIT 1"
    );
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(product)
        .fetch_optional(pool)
        .await?;
    row.map(Mandate::try_from).transpose()
}

/// The live mandate of account `user_id` that pays the bills of metered product `product`
/// (pending or active), if any.
pub async fn of_bills(pool: &Pool, user_id: i64, product: &str) -> Result<Option<Mandate>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM payment_mandates WHERE user_id = ? AND product = ? \
         AND kind = 'bills' AND state IN ('pending', 'active') ORDER BY id DESC LIMIT 1"
    );
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(product)
        .fetch_optional(pool)
        .await?;
    row.map(Mandate::try_from).transpose()
}

/// The live mandate of account `user_id` that renews a plan of `product` (pending, active or
/// awaiting consent), if any: what the account's pages show.
pub async fn live(pool: &Pool, user_id: i64, product: &str) -> Result<Option<Mandate>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM payment_mandates WHERE user_id = ? AND product = ? \
         AND kind = 'plan' AND state IN ('pending', 'active', 'awaiting_consent') \
         ORDER BY id DESC LIMIT 1"
    );
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(product)
        .fetch_optional(pool)
        .await?;
    row.map(Mandate::try_from).transpose()
}

/// The latest mandates of every account, newest first: at most `limit`, before mandate
/// `before` if given (for paging), those in `state` if given.
pub async fn latest(
    pool: &Pool,
    state: Option<State>,
    before: Option<i64>,
    limit: i64,
) -> Result<Vec<Mandate>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM payment_mandates WHERE (? IS NULL OR state = ?) \
         AND (? IS NULL OR id < ?) ORDER BY id DESC LIMIT ?"
    );
    let state = state.map(State::as_str);
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(state)
        .bind(state)
        .bind(before)
        .bind(before)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(Mandate::try_from).collect()
}

/// What makes a mandate.
#[derive(Debug, Clone, Copy)]
pub struct NewMandate<'a> {
    /// The account.
    pub user_id: i64,
    /// The product: of the plan, or the metered product of the bills.
    pub product: &'a str,
    /// What it pays.
    pub pays: Pays,
    /// The plan each period buys; [`BILLS_PLAN`] for bills.
    pub plan: &'a str,
    /// The currency of its charges.
    pub currency: &'a str,
    /// The price of a period the account consents to; for bills, the cap.
    pub price: i64,
    /// The payment channel.
    pub channel: &'a str,
    /// The channel's method it is signed with.
    pub method: Option<&'a str>,
    /// The trial plan that signing it starts, if any.
    pub trial: Option<&'a str>,
}

/// Why [`create`] made no mandate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The account renews the product automatically already.
    Renewing,
    /// The price is not a price.
    Price,
}

impl Refusal {
    /// The code APIs answer with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Renewing => "renewing",
            Self::Price => "invalid_price",
        }
    }
}

/// Makes a pending mandate of `new`, to be signed within [`SIGN_SECS`]. Mandates of the same
/// account that pay the same (a plan of the product, or bills) and were never signed end (an
/// earlier try abandoned).
pub async fn create(
    pool: &Pool,
    new: &NewMandate<'_>,
    now: i64,
) -> Result<std::result::Result<Mandate, Refusal>> {
    if new.price <= 0 {
        return Ok(Err(Refusal::Price));
    }
    // One mandate of an account renews a product's plan, one pays a metered product's bills.
    let same = match new.pays {
        Pays::Plan => "user_id = ? AND kind = 'plan' AND product = ?",
        Pays::Bills => "user_id = ? AND kind = 'bills' AND product = ?",
    };
    let mut tx = db::begin_immediate(pool).await?;
    let renewing: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM payment_mandates WHERE {same} \
         AND state IN ('active', 'awaiting_consent') LIMIT 1"
    )))
    .bind(new.user_id)
    .bind(new.product)
    .fetch_optional(&mut *tx)
    .await?;
    if renewing.is_some() {
        return Ok(Err(Refusal::Renewing));
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE payment_mandates SET state = 'ended', end_reason = 'unsigned', ended_at = ?, \
         updated_at = ?, next_at = NULL WHERE {same} AND state = 'pending'"
    )))
    .bind(now)
    .bind(now)
    .bind(new.user_id)
    .bind(new.product)
    .execute(&mut *tx)
    .await?;
    let id = db::next_id(&mut tx, "payment_mandates").await?;
    let number = orders::new_number('M', id);
    sqlx::query(
        "INSERT INTO payment_mandates (id, number, user_id, product, kind, plan, currency, \
         price, channel, method, state, trial, next_at, created_at, updated_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&number)
    .bind(new.user_id)
    .bind(new.product)
    .bind(new.pays.as_str())
    .bind(new.plan)
    .bind(new.currency)
    .bind(new.price)
    .bind(new.channel)
    .bind(new.method)
    .bind(new.trial)
    .bind(now + FIRST_QUERY_SECS)
    .bind(now)
    .bind(now)
    .bind(now + SIGN_SECS)
    .execute(&mut *tx)
    .await?;
    let mandate = get_in(&mut tx, id)
        .await?
        .ok_or(Error::InvalidOrder("the mandate went away"))?;
    tx.commit().await?;
    Ok(Ok(mandate))
}

/// Notes that pending mandate `id` is signed while paying order `order_id`, its first period.
pub async fn set_first_order(pool: &Pool, id: i64, order_id: i64) -> Result<()> {
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query("UPDATE payment_mandates SET first_order_id = ? WHERE id = ?")
        .bind(order_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE orders SET mandate_id = ? WHERE id = ?")
        .bind(id)
        .bind(order_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// What [`signed`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signed {
    /// The mandate is active now.
    Active(Mandate),
    /// It was signed before with the same id: nothing changed.
    Already,
    /// It was over when the signature came: the channel is to cancel it (`cancel_at`).
    Over(Mandate),
    /// The channel's id is another mandate's: nothing changed.
    Taken,
}

/// Marks mandate `id` signed at its channel, as the channel reported it (`channel_ref`, the
/// channel's id of it), and queues `mandate.created`, in one write transaction.
pub async fn signed(pool: &Pool, id: i64, channel_ref: &str, now: i64) -> Result<Signed> {
    if channel_ref.is_empty() || channel_ref.len() > 128 {
        return Err(Error::InvalidOrder(
            "the channel's id of a mandate must be 1 to 128 bytes",
        ));
    }
    let mut tx = db::begin_immediate(pool).await?;
    let Some(mandate) = get_in(&mut tx, id).await? else {
        return Err(Error::InvalidOrder("no such mandate"));
    };
    let other: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM payment_mandates WHERE channel = ? AND channel_ref = ? AND id <> ?",
    )
    .bind(&mandate.channel)
    .bind(channel_ref)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if other.is_some() {
        return Ok(Signed::Taken);
    }
    match mandate.state {
        State::Pending => {}
        State::Active | State::AwaitingConsent
            if mandate.channel_ref.as_deref() == Some(channel_ref) =>
        {
            return Ok(Signed::Already);
        }
        State::Active | State::AwaitingConsent => return Ok(Signed::Taken),
        State::Cancelled | State::Ended => {
            if mandate.channel_ref.is_some() {
                return Ok(Signed::Already);
            }
            // Signed too late: the channel cancels it again.
            sqlx::query(
                "UPDATE payment_mandates SET channel_ref = ?, signed_at = ?, cancel_at = ?, \
                 updated_at = ? WHERE id = ?",
            )
            .bind(channel_ref)
            .bind(now)
            .bind(now)
            .bind(now)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            let mandate = get_in(&mut tx, id).await?.unwrap_or(mandate);
            tx.commit().await?;
            return Ok(Signed::Over(mandate));
        }
    }
    sqlx::query(
        "UPDATE payment_mandates SET state = 'active', channel_ref = ?, signed_at = ?, \
         next_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(channel_ref)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if mandate.user_id > 0 {
        audit::record_in(
            &mut tx,
            &Record::new(mandate.user_id, "mandate.signed", Actor::Server).details(
                serde_json::json!({
                    "mandate": mandate.id,
                    "number": mandate.number,
                    "product": mandate.product,
                    "plan": mandate.plan,
                    "price": mandate.price,
                    "currency": mandate.currency,
                    "channel": mandate.channel,
                    "channel_ref": channel_ref,
                    "trial": mandate.trial,
                }),
            ),
            now,
        )
        .await?;
        events::queue_in(
            &mut tx,
            mandate.user_id,
            &mandate.product,
            &Event::MandateCreated {
                mandate: mandate.id,
                channel: mandate.channel.clone(),
                plan: mandate.plan.clone(),
            },
            now,
        )
        .await?;
    }
    let mandate = get_in(&mut tx, id)
        .await?
        .ok_or(Error::InvalidOrder("the mandate went away"))?;
    tx.commit().await?;
    Ok(Signed::Active(mandate))
}

/// Ends live mandate `id` for `reason` (cancelled or ended, [`EndReason::state`]): see the
/// module's documentation. The order of a period being charged is closed; a trial that signing
/// started ends now unless a period was paid since; a signed mandate is to be cancelled at its
/// channel (unless the channel itself cancelled it) and queues `mandate.cancelled`. Returns the
/// mandate afterwards, or `None` if it was not live.
pub async fn end(
    pool: &Pool,
    products: &Products,
    id: i64,
    reason: EndReason,
    actor: Actor,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Option<Mandate>> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(mandate) = get_in(&mut tx, id).await? else {
        return Ok(None);
    };
    if !mandate.state.is_live() {
        return Ok(None);
    }
    end_in(
        &mut tx,
        Some(products),
        &mandate,
        reason,
        actor,
        client_ip,
        now,
    )
    .await?;
    let mandate = get_in(&mut tx, id).await?;
    tx.commit().await?;
    Ok(mandate)
}

/// [`end`] of live `mandate` inside `tx`; without `products` (the account is deleted), its
/// trial is left as it is.
async fn end_in(
    tx: &mut Tx,
    products: Option<&Products>,
    mandate: &Mandate,
    reason: EndReason,
    actor: Actor,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<()> {
    let state = reason.state();
    let cancel_at = (mandate.channel_ref.is_some() && reason != EndReason::Channel).then_some(now);
    sqlx::query(
        "UPDATE payment_mandates SET state = ?, end_reason = ?, ended_at = ?, updated_at = ?, \
         next_at = NULL, renewal_order_id = NULL, cancel_at = ? WHERE id = ?",
    )
    .bind(state.as_str())
    .bind(reason.as_str())
    .bind(now)
    .bind(now)
    .bind(cancel_at)
    .bind(mandate.id)
    .execute(&mut **tx)
    .await?;
    if let Some(order) = mandate.renewal_order_id {
        let_go_in(tx, order, now).await?;
    }
    if mandate.pays == Pays::Bills {
        // The bills it was to charge go back to their pages, which take their payment again;
        // one whose charge is under way waits for the channel's answer (`let_go_in`).
        sqlx::query(
            "UPDATE bills SET collection = NULL, updated_at = ? WHERE mandate_id = ? \
             AND collection = 'collecting' AND NOT EXISTS (SELECT 1 FROM orders o \
             WHERE o.mandate_id = bills.mandate_id AND o.user_id = bills.user_id \
             AND o.plan = bills.number AND o.status = 'pending' AND o.pay_method IS NOT NULL)",
        )
        .bind(now)
        .bind(mandate.id)
        .execute(&mut **tx)
        .await?;
    }
    if let Some(products) = products.filter(|_| mandate.trial.is_some() && mandate.user_id > 0) {
        end_trial_in(tx, products, mandate, now).await?;
    }
    if mandate.user_id > 0 {
        let kind = match state {
            State::Cancelled => "mandate.cancelled",
            _ => "mandate.ended",
        };
        audit::record_in(
            tx,
            &Record::new(mandate.user_id, kind, actor)
                .client_ip(client_ip)
                .details(serde_json::json!({
                    "mandate": mandate.id,
                    "number": mandate.number,
                    "product": mandate.product,
                    "plan": mandate.plan,
                    "channel": mandate.channel,
                    "reason": reason.as_str(),
                })),
            now,
        )
        .await?;
        if mandate.channel_ref.is_some() {
            events::queue_in(
                tx,
                mandate.user_id,
                &mandate.product,
                &Event::MandateCancelled {
                    mandate: mandate.id,
                    channel: mandate.channel.clone(),
                    plan: mandate.plan.clone(),
                },
                now,
            )
            .await?;
        }
    }
    Ok(())
}

/// Lets go of order `order_id`, which a live mandate charged a period or a bill with, inside
/// `tx`, as the mandate ends or moves to another plan: an order whose charge never started is
/// closed; one the channel was asked to charge (`pay_method` set) stays pending, and the payment
/// watcher asks the channel about it now. The channel may have taken the charge: the order is
/// fulfilled if it says paid, and closed once it says not ([`crate::orders::close`] then lets the
/// bill it pays go back to its page). Returns whether the charge is under way.
async fn let_go_in(tx: &mut Tx, order_id: i64, now: i64) -> Result<bool> {
    sqlx::query(
        "UPDATE orders SET status = 'closed', updated_at = ?, next_check_at = NULL \
         WHERE id = ? AND status = 'pending' AND pay_method IS NULL",
    )
    .bind(now)
    .bind(order_id)
    .execute(&mut **tx)
    .await?;
    let charging = sqlx::query(
        "UPDATE orders SET next_check_at = ? WHERE id = ? AND status = 'pending' \
         AND pay_method IS NOT NULL",
    )
    .bind(now)
    .bind(order_id)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1;
    Ok(charging)
}

/// Ends the trial that signing `mandate` started, inside `tx`, unless a period of it was paid
/// since: the trial's grant keeps only the time it ran before `now`.
async fn end_trial_in(tx: &mut Tx, products: &Products, mandate: &Mandate, now: i64) -> Result<()> {
    let paid: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM orders WHERE mandate_id = ? AND status = 'paid' LIMIT 1",
    )
    .bind(mandate.id)
    .fetch_optional(&mut **tx)
    .await?;
    if paid.is_some() {
        return Ok(());
    }
    let grants: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT id, starts_at, secs, shrunk_secs FROM entitlement_grants \
         WHERE user_id = ? AND product = ? AND source = 'trial' AND source_ref = ? \
         AND revoked_at IS NULL",
    )
    .bind(mandate.user_id)
    .bind(&mandate.product)
    .bind(&mandate.number)
    .fetch_all(&mut **tx)
    .await?;
    if grants.is_empty() {
        return Ok(());
    }
    for (id, starts_at, secs, shrunk) in grants {
        let used = (now - starts_at).clamp(0, secs);
        let shrunk_secs = (secs - used).max(shrunk);
        sqlx::query("UPDATE entitlement_grants SET shrunk_secs = ? WHERE id = ?")
            .bind(shrunk_secs)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    crate::entitlements::relayout_in(
        tx,
        products.find(&mandate.product),
        mandate.user_id,
        &mandate.product,
        now,
    )
    .await
}

/// Cancels the live mandates of account `user_id`, which is deleted in `tx`
/// ([`EndReason::AccountDeleted`]); their channels are asked to cancel them afterwards.
pub(crate) async fn end_all_in(tx: &mut Tx, user_id: i64, now: i64) -> Result<()> {
    end_live_in(
        tx,
        user_id,
        EndReason::AccountDeleted,
        Actor::Server,
        None,
        now,
    )
    .await
    .map(drop)
}

/// Ends the live mandates of account `user_id` for `reason` inside `tx`, their trials left as
/// they are: those of an organization's holder when its payer changes
/// ([`EndReason::PayerChanged`]), of an account that is deleted. Their channels are asked to
/// cancel them afterwards (`cancel_at`, the renewal job). Returns those that ended, afterwards.
pub(crate) async fn end_live_in(
    tx: &mut Tx,
    user_id: i64,
    reason: EndReason,
    actor: Actor,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Vec<Mandate>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM payment_mandates WHERE user_id = ? \
         AND state IN ('pending', 'active', 'awaiting_consent')"
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await?;
    let mut ended = Vec::with_capacity(rows.len());
    for row in rows {
        let mandate = Mandate::try_from(row)?;
        end_in(tx, None, &mandate, reason, actor, client_ip, now).await?;
        ended.extend(get_in(tx, mandate.id).await?);
    }
    Ok(ended)
}

/// The live mandates the renewal job looks at by `now`, the longest waiting first: at most
/// `limit`.
pub async fn due(pool: &Pool, now: i64, limit: i64) -> Result<Vec<Mandate>> {
    many(
        pool,
        format!(
            "SELECT {COLUMNS} FROM payment_mandates WHERE state IN ('pending', 'active', \
             'awaiting_consent') AND next_at <= ? ORDER BY next_at, id LIMIT ?"
        ),
        &[now, limit],
    )
    .await
}

/// The mandates whose channel is to be asked to cancel them by `now`: at most `limit`.
pub async fn cancels_due(pool: &Pool, now: i64, limit: i64) -> Result<Vec<Mandate>> {
    many(
        pool,
        format!(
            "SELECT {COLUMNS} FROM payment_mandates WHERE cancel_at <= ? \
             ORDER BY cancel_at, id LIMIT ?"
        ),
        &[now, limit],
    )
    .await
}

/// Notes when the channel of mandate `id` is to be asked again to cancel it; `None`: it did.
pub async fn cancel_at(pool: &Pool, id: i64, at: Option<i64>) -> Result<()> {
    sqlx::query("UPDATE payment_mandates SET cancel_at = ? WHERE id = ?")
        .bind(at)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Notes when the renewal job looks at mandate `id` next, while it is still in `state`, the
/// state the job looked at it in. A mandate that moved on meanwhile (waiting for consent since,
/// with the deadline of its consent as its time; cancelled; ended) keeps the time of its new
/// state.
pub async fn schedule(pool: &Pool, id: i64, state: State, next_at: i64, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE payment_mandates SET next_at = ?, updated_at = ? WHERE id = ? AND state = ?",
    )
    .bind(next_at)
    .bind(now)
    .bind(id)
    .bind(state.as_str())
    .execute(pool)
    .await?;
    Ok(())
}

/// Notes that the order of the period mandate `id` was charging is paid: the next period is
/// looked at now. Returns `false` if the mandate charged another order (or none): it was noted
/// already.
pub async fn renewed(pool: &Pool, id: i64, order_id: i64, now: i64) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE payment_mandates SET renewal_order_id = NULL, failures = 0, next_at = ?, \
         updated_at = ? WHERE id = ? AND renewal_order_id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .bind(order_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Notes that the channel was told of the charge of renewal order `order_id` of mandate `id`
/// (`mandate-notice`), and looks at it again at `next_at`.
pub async fn noticed(pool: &Pool, id: i64, order_id: i64, next_at: i64, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE payment_mandates SET notice_order_id = ?, next_at = ?, updated_at = ? \
         WHERE id = ? AND renewal_order_id = ?",
    )
    .bind(order_id)
    .bind(next_at)
    .bind(now)
    .bind(id)
    .bind(order_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Notes a failed charge of active mandate `id` (`reason`, for the log and the plugin), closes
/// its order, queues `mandate.charge_failed` and looks at it again at `next_at`. Returns the
/// failures of the period so far; of a mandate of bills, the bills in a row it could not
/// collect, and the bill it charged is marked `failed`.
pub async fn failed(pool: &Pool, id: i64, reason: &str, next_at: i64, now: i64) -> Result<i64> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(mandate) = get_in(&mut tx, id).await? else {
        return Ok(0);
    };
    if let Some(order) = mandate.renewal_order_id {
        sqlx::query(
            "UPDATE orders SET status = 'closed', updated_at = ?, next_check_at = NULL \
             WHERE id = ? AND status = 'pending'",
        )
        .bind(now)
        .bind(order)
        .execute(&mut *tx)
        .await?;
    }
    if mandate.pays == Pays::Bills
        && let Some(order) = mandate.renewal_order_id
    {
        // The bill is left to its page and the overdue rules.
        sqlx::query(
            "UPDATE bills SET collection = 'failed', updated_at = ? WHERE mandate_id = ? \
             AND collection = 'collecting' AND number = (SELECT plan FROM orders WHERE id = ?)",
        )
        .bind(now)
        .bind(mandate.id)
        .bind(order)
        .execute(&mut *tx)
        .await?;
    }
    let failures = mandate.failures + 1;
    sqlx::query(
        "UPDATE payment_mandates SET failures = ?, renewal_order_id = NULL, next_at = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(failures)
    .bind(next_at)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let reason: String = reason.chars().take(200).collect();
    if mandate.user_id > 0 {
        audit::record_in(
            &mut tx,
            &Record::new(mandate.user_id, "mandate.charge_failed", Actor::Server).details(
                serde_json::json!({
                    "mandate": mandate.id,
                    "product": mandate.product,
                    "order": mandate.renewal_order_id,
                    "failures": failures,
                    "reason": reason,
                }),
            ),
            now,
        )
        .await?;
        events::queue_in(
            &mut tx,
            mandate.user_id,
            &mandate.product,
            &Event::MandateChargeFailed {
                mandate: mandate.id,
                channel: mandate.channel.clone(),
                plan: mandate.plan.clone(),
                reason,
            },
            now,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(failures)
}

/// Marks active mandate `id` waiting for the account's consent to `new_price` (D28): no charge
/// until it accepts, and the renewal job looks at it again at `next_at` (the end of the time
/// paid). Returns `false` if it was not active.
pub async fn ask_consent(
    pool: &Pool,
    id: i64,
    new_price: i64,
    next_at: i64,
    now: i64,
) -> Result<bool> {
    if new_price <= 0 {
        return Err(Error::InvalidOrder("a price must be more than 0"));
    }
    let mut tx = db::begin_immediate(pool).await?;
    let Some(mandate) = get_in(&mut tx, id).await? else {
        return Ok(false);
    };
    if mandate.state != State::Active {
        return Ok(false);
    }
    if let Some(order) = mandate.renewal_order_id {
        let_go_in(&mut tx, order, now).await?;
    }
    sqlx::query(
        "UPDATE payment_mandates SET state = 'awaiting_consent', new_price = ?, \
         renewal_order_id = NULL, failures = 0, next_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(new_price)
    .bind(next_at)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if mandate.user_id > 0 {
        audit::record_in(
            &mut tx,
            &Record::new(mandate.user_id, "mandate.price_changed", Actor::Server).details(
                serde_json::json!({
                    "mandate": mandate.id,
                    "product": mandate.product,
                    "plan": mandate.plan,
                    "price": mandate.price,
                    "new_price": new_price,
                    "currency": mandate.currency,
                }),
            ),
            now,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// The account `user_id` accepts the higher price of its mandate `id`, which waits for its
/// consent: the mandate is active again at that price. Returns the mandate afterwards, or
/// `None` if it is not the account's or does not wait.
pub async fn accept(
    pool: &Pool,
    id: i64,
    user_id: i64,
    actor: Actor,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Option<Mandate>> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(mandate) = get_in(&mut tx, id).await? else {
        return Ok(None);
    };
    let Some(new_price) = mandate.new_price else {
        return Ok(None);
    };
    if mandate.user_id != user_id || mandate.state != State::AwaitingConsent {
        return Ok(None);
    }
    sqlx::query(
        "UPDATE payment_mandates SET state = 'active', price = ?, new_price = NULL, next_at = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(new_price)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    audit::record_in(
        &mut tx,
        &Record::new(user_id, "mandate.price_accepted", actor)
            .client_ip(client_ip)
            .details(serde_json::json!({
                "mandate": mandate.id,
                "product": mandate.product,
                "plan": mandate.plan,
                "price": new_price,
                "before": mandate.price,
                "currency": mandate.currency,
            })),
        now,
    )
    .await?;
    let mandate = get_in(&mut tx, id).await?;
    tx.commit().await?;
    Ok(mandate)
}

/// What [`place_renewal`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placed {
    /// The pending order of the next period, at most the consented price.
    Order(Box<orders::Order>),
    /// The account pays more now than it consented to: this much.
    Higher(i64),
    /// The plan is no longer sold in the mandate's currency.
    NotSold,
    /// The mandate charges a period already: its renewal order, or one it let go whose charge
    /// the channel may still take ([`place_renewal`]). It is looked at again once that charge
    /// had time to settle.
    Charging,
    /// The mandate is not active (any more): nothing to place, and nothing to look at again.
    NotActive,
}

/// Places the order of the next period of active mandate `id` at what its account pays now
/// ([`renewal_price`]), open for [`RENEWAL_ORDER_SECS`]; the mandate charges it.
///
/// Nothing while an order of the mandate that the channel was asked to charge is still pending
/// ([`Placed::Charging`]): a renewal order it let go as it moved to another plan (an upgrade
/// it followed, or a full refund of one that moved it back) or waited for consent. The channel
/// may still take that charge, and a new order would charge the period twice; the payment
/// watcher settles it, and the next period is placed afterwards. A mandate that is not active
/// is [`Placed::NotActive`].
pub async fn place_renewal(pool: &Pool, products: &Products, id: i64, now: i64) -> Result<Placed> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(mandate) = get_in(&mut tx, id).await? else {
        return Ok(Placed::NotActive);
    };
    if mandate.state != State::Active {
        return Ok(Placed::NotActive);
    }
    if mandate.renewal_order_id.is_some() {
        return Ok(Placed::Charging);
    }
    let charging: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM orders WHERE mandate_id = ? AND status = 'pending' \
         AND pay_method IS NOT NULL LIMIT 1",
    )
    .bind(mandate.id)
    .fetch_optional(&mut *tx)
    .await?;
    if charging.is_some() {
        return Ok(Placed::Charging);
    }
    let ask = Ask {
        product: &mandate.product,
        kind: Kind::Plan,
        plan: &mandate.plan,
        quantity: 1,
        currency: &mandate.currency,
        coupon: None,
    };
    let quote = match quotes::quote_in(&mut tx, products, Some(mandate.user_id), &ask, now).await? {
        Ok(quote) => quote,
        Err(_) => return Ok(Placed::NotSold),
    };
    let (seats, seats_price) = if quote.perpetual {
        (0, 0)
    } else {
        renewal_seats_in(
            &mut tx,
            products,
            mandate.user_id,
            &mandate.product,
            &mandate.plan,
            &mandate.currency,
            now,
        )
        .await?
    };
    let amount = quote.amount + seats_price;
    if amount > mandate.price {
        return Ok(Placed::Higher(amount));
    }
    let mut order =
        orders::insert_in(&mut tx, mandate.user_id, &quote, &mandate.channel, now).await?;
    order.mandate_id = Some(mandate.id);
    order.expires_at = Some(now + RENEWAL_ORDER_SECS);
    order.next_check_at = None;
    order.seats = seats;
    order.amount = amount;
    order.list_amount += seats_price;
    sqlx::query(
        "UPDATE orders SET mandate_id = ?, expires_at = ?, next_check_at = NULL, seats = ?, \
         amount = ?, list_amount = ? WHERE id = ?",
    )
    .bind(mandate.id)
    .bind(order.expires_at)
    .bind(order.seats)
    .bind(order.amount)
    .bind(order.list_amount)
    .bind(order.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE payment_mandates SET renewal_order_id = ?, updated_at = ? WHERE id = ?")
        .bind(order.id)
        .bind(now)
        .bind(mandate.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Placed::Order(Box::new(order)))
}

/// The add-on seats a renewal of `plan` of `product` for account `user_id` renews with it, and
/// what they cost for the plan's length in `currency`, on a connection: an organization's
/// holder ([`crate::organizations`]) renews the extra seats it has now (D43, "seats
/// included"), at the seat price of the plan's tier for each month of the plan (a plan of days:
/// for each 30 days, rounded up). `(0, 0)` for an account, without seats, or when the tier sells
/// no seats in the currency.
pub(crate) async fn renewal_seats_in(
    conn: &mut sqlx::AnyConnection,
    products: &Products,
    user_id: i64,
    product: &str,
    plan: &str,
    currency: &str,
    now: i64,
) -> Result<(i64, i64)> {
    let Some((found, sold)) = products.plan(product, plan) else {
        return Ok((0, 0));
    };
    let Some(month) = found
        .sale
        .as_ref()
        .and_then(|sale| sale.seat_price(&sold.tier, currency))
    else {
        return Ok((0, 0));
    };
    if sold.is_perpetual() || !crate::organizations::is_holder_in(conn, user_id).await? {
        return Ok((0, 0));
    }
    let Some(entitlement) =
        crate::entitlements::get_in(conn, Some(found), user_id, product, now).await?
    else {
        return Ok((0, 0));
    };
    let seats = match entitlement.extra_seats_until {
        Some(until) if until > now => entitlement.extra_seats,
        _ => 0,
    };
    Ok((seats, seats_price(month, seats, sold.length())))
}

/// What `seats` add-on seats at `month` a seat and month cost for a plan of `length`: `month`
/// for each seat and month, or for each 30 days of a plan of days, rounded up.
pub fn seats_price(month: i64, seats: i64, length: crate::products::Length) -> i64 {
    let seats = i128::from(seats.max(0));
    let month = i128::from(month.max(0));
    let price = match length {
        crate::products::Length::Months(months) => month * seats * i128::from(months),
        crate::products::Length::Days(days) => (month * seats * i128::from(days) + 29) / 30,
    };
    i64::try_from(price).unwrap_or(i64::MAX)
}

/// What account `user_id` pays for a period of `plan` of `product` in `currency` at `now`,
/// without a coupon: the lowest of the list price, the offer price while it runs and the price
/// it keeps ([`quotes`]), and for an organization the add-on seats it renews
/// ([`renewal_seats_in`]). Each period of a perpetual plan renews its licence's updates: its
/// renewal price (`sale.renewal_prices`), even before the first period made the account a
/// holder. `None` when the plan is no longer sold in the currency, and for a credits plan:
/// credits are bought once (D15), never renewed.
pub async fn renewal_price(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    plan: &str,
    currency: &str,
    now: i64,
) -> Result<Option<i64>> {
    let mut conn = pool.acquire().await?;
    renewal_price_in(&mut conn, products, user_id, product, plan, currency, now).await
}

/// [`renewal_price`] on a connection or inside a transaction.
pub(crate) async fn renewal_price_in(
    conn: &mut sqlx::AnyConnection,
    products: &Products,
    user_id: i64,
    product: &str,
    plan: &str,
    currency: &str,
    now: i64,
) -> Result<Option<i64>> {
    if products
        .plan(product, plan)
        .is_some_and(|(_, sold)| sold.credits)
    {
        return Ok(None);
    }
    if let Some((found, sold)) = products.plan(product, plan)
        && sold.is_perpetual()
        && let Some(sale) = &found.sale
        && sale.price(plan, currency).is_some()
        && let Some(price) = sale.renewal_price(plan, currency)
    {
        return Ok(Some(price));
    }
    let ask = Ask {
        product,
        kind: Kind::Plan,
        plan,
        quantity: 1,
        currency,
        coupon: None,
    };
    let Ok(quote) = quotes::quote_in(conn, products, Some(user_id), &ask, now).await? else {
        return Ok(None);
    };
    let (_, seats) =
        renewal_seats_in(conn, products, user_id, product, plan, currency, now).await?;
    Ok(Some(quote.amount + seats))
}

/// What a paid upgrade did to the auto-renewal of its product (D50, [`follow_upgrade_in`]).
/// `from` is the plan the mandate renewed before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Followed {
    /// The mandate renews the upgrade's plan now, at its `price`: what the account pays for the
    /// plan now, which is not above the price it consented to (a mandate not signed yet keeps
    /// its price, checked at the renewal as always).
    Moved {
        /// The mandate afterwards.
        mandate: Box<Mandate>,
        /// The plan it renewed before.
        from: String,
    },
    /// The mandate renews the upgrade's plan, whose price is above the consented one: it waits
    /// for the account's consent to `new_price` ([`State::AwaitingConsent`], D28), until the
    /// end of the time paid.
    Consent {
        /// The mandate afterwards.
        mandate: Box<Mandate>,
        /// The plan it renewed before.
        from: String,
    },
    /// The upgrade's plan is not sold in the mandate's currency: the mandate ended
    /// ([`EndReason::NotSold`]).
    Ended {
        /// The mandate afterwards.
        mandate: Box<Mandate>,
        /// The plan it renewed before.
        from: String,
    },
}

impl Followed {
    /// The mandate afterwards.
    pub fn mandate(&self) -> &Mandate {
        match self {
            Self::Moved { mandate, .. }
            | Self::Consent { mandate, .. }
            | Self::Ended { mandate, .. } => mandate,
        }
    }

    /// The plan the mandate renewed before.
    pub fn from(&self) -> &str {
        match self {
            Self::Moved { from, .. } | Self::Consent { from, .. } | Self::Ended { from, .. } => {
                from
            }
        }
    }
}

/// Moves the live mandate of the product of upgrade `order`, paid in `tx`, to the upgrade's
/// plan (D50), if it renews a plan of a lower tier: both perpetual, or neither. `paid_until`
/// is the end of the time paid after the upgrade (of a perpetual licence, the end of its update
/// period): a consent the higher price asks for is waited for until then. A renewal order of
/// the lower plan is let go (closed unless its charge is under way), and the renewal job looks
/// at the mandate again; the plan and price before are kept, per upgrade order, for
/// [`move_back_in`]. Written to the audit log as `mandate.plan_changed`.
pub(crate) async fn follow_upgrade_in(
    tx: &mut Tx,
    products: &Products,
    order: &orders::Order,
    paid_until: i64,
    now: i64,
) -> Result<Option<Followed>> {
    if order.kind != Kind::Upgrade {
        return Ok(None);
    }
    let Some((product, higher)) = products.plan(&order.product, &order.plan) else {
        return Ok(None);
    };
    let id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM payment_mandates WHERE user_id = ? AND product = ? AND kind = 'plan' \
         AND state IN ('pending', 'active', 'awaiting_consent') ORDER BY id DESC LIMIT 1",
    )
    .bind(order.user_id)
    .bind(&order.product)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(mandate) = (match id {
        Some(id) => get_in(tx, id).await?,
        None => None,
    }) else {
        return Ok(None);
    };
    let rank = |tier: &str| product.tier(tier).map_or(0, |tier| tier.rank);
    let lower = match product.plan(&mandate.plan) {
        Some(lower) => lower,
        None => return Ok(None),
    };
    if lower.id == higher.id
        || lower.is_perpetual() != higher.is_perpetual()
        || rank(&lower.tier) >= rank(&higher.tier)
    {
        return Ok(None);
    }
    if let Some(renewal) = mandate.renewal_order_id {
        let_go_in(tx, renewal, now).await?;
    }
    let from = mandate.plan.clone();
    let price = renewal_price_in(
        tx,
        products,
        mandate.user_id,
        &mandate.product,
        &higher.id,
        &mandate.currency,
        now,
    )
    .await?;
    let Some(price) = price else {
        end_in(
            tx,
            None,
            &mandate,
            EndReason::NotSold,
            Actor::Server,
            None,
            now,
        )
        .await?;
        let mandate = get_in(tx, mandate.id)
            .await?
            .ok_or(Error::InvalidOrder("the mandate went away"))?;
        return Ok(Some(Followed::Ended {
            mandate: Box::new(mandate),
            from,
        }));
    };
    // Not signed yet: it cannot wait for consent; the renewal checks its price as always.
    let (state, consented, new_price, next_at) = match mandate.state {
        State::Pending => (
            State::Pending,
            price.min(mandate.price),
            None,
            mandate.next_at,
        ),
        _ if price <= mandate.price => (State::Active, price, None, Some(now)),
        _ => (
            State::AwaitingConsent,
            mandate.price,
            Some(price),
            Some(paid_until.max(now)),
        ),
    };
    sqlx::query(
        "UPDATE payment_mandates SET plan = ?, price = ?, new_price = ?, state = ?, \
         renewal_order_id = NULL, failures = 0, next_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&higher.id)
    .bind(consented)
    .bind(new_price)
    .bind(state.as_str())
    .bind(next_at)
    .bind(now)
    .bind(mandate.id)
    .execute(&mut **tx)
    .await?;
    // Kept per upgrade: a second upgrade keeps its own, and refunds, the latest first
    // (`refunds::Refusal::UpgradeFirst`), move the mandate back one step each.
    sqlx::query(
        "INSERT INTO mandate_upgrades (order_id, mandate_id, plan_before, price_before, \
         created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(order.id)
    .bind(mandate.id)
    .bind(&mandate.plan)
    .bind(mandate.price)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if mandate.user_id > 0 {
        audit::record_in(
            tx,
            &Record::new(mandate.user_id, "mandate.plan_changed", Actor::Server).details(
                serde_json::json!({
                    "mandate": mandate.id,
                    "product": mandate.product,
                    "plan": higher.id,
                    "before": mandate.plan,
                    "price": consented,
                    "price_before": mandate.price,
                    "new_price": new_price,
                    "currency": mandate.currency,
                    "order": order.id,
                }),
            ),
            now,
        )
        .await?;
    }
    let mandate = Box::new(
        get_in(tx, mandate.id)
            .await?
            .ok_or(Error::InvalidOrder("the mandate went away"))?,
    );
    Ok(Some(if new_price.is_some() {
        Followed::Consent { mandate, from }
    } else {
        Followed::Moved { mandate, from }
    }))
}

/// A mandate that a full refund of an upgrade moved back to the plan before ([`move_back_in`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedBack {
    /// The mandate afterwards, renewing the plan before at the price before.
    pub mandate: Mandate,
    /// The upgrade's plan, which it renewed until then.
    pub from: String,
}

/// Moves the live mandate that upgrade order `order_id` moved ([`follow_upgrade_in`]) back to
/// the plan and the price it had before that upgrade, inside `tx`: the upgrade was refunded in
/// full, and the account holds the tier before again. Each upgrade keeps its own
/// (`mandate_upgrades`): of two upgrades, refunded the latest first, each moves the mandate back
/// one step. Only a mandate that still renews the upgrade's plan moves. It is active again
/// (unless not signed yet) and the renewal job looks at it now; a higher price of that plan asks
/// for consent then, as always. A renewal order of the upgrade's plan is let go as when the
/// mandate ends. Written to the audit log as `mandate.plan_changed`. Returns the mandate
/// afterwards, if one moved back, for the account to be told.
pub(crate) async fn move_back_in(
    tx: &mut Tx,
    order_id: i64,
    now: i64,
) -> Result<Option<MovedBack>> {
    let row: Option<(i64, db::Text, i64)> = sqlx::query_as(
        "SELECT mandate_id, plan_before, price_before FROM mandate_upgrades WHERE order_id = ?",
    )
    .bind(order_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((id, plan, price)) = row else {
        return Ok(None);
    };
    sqlx::query("DELETE FROM mandate_upgrades WHERE order_id = ?")
        .bind(order_id)
        .execute(&mut **tx)
        .await?;
    let upgraded_to: Option<db::Text> = sqlx::query_scalar("SELECT plan FROM orders WHERE id = ?")
        .bind(order_id)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(mandate) = get_in(tx, id).await?.filter(|mandate| {
        mandate.state.is_live()
            && upgraded_to
                .as_ref()
                .is_some_and(|upgraded| upgraded.0 == mandate.plan)
    }) else {
        return Ok(None);
    };
    if let Some(renewal) = mandate.renewal_order_id {
        let_go_in(tx, renewal, now).await?;
    }
    let state = match mandate.state {
        State::Pending => State::Pending,
        _ => State::Active,
    };
    sqlx::query(
        "UPDATE payment_mandates SET plan = ?, price = ?, new_price = NULL, state = ?, \
         renewal_order_id = NULL, failures = 0, next_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&plan.0)
    .bind(price)
    .bind(state.as_str())
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    if mandate.user_id > 0 {
        audit::record_in(
            tx,
            &Record::new(mandate.user_id, "mandate.plan_changed", Actor::Server).details(
                serde_json::json!({
                    "mandate": mandate.id,
                    "product": mandate.product,
                    "plan": plan.0,
                    "before": mandate.plan,
                    "price": price,
                    "price_before": mandate.price,
                    "currency": mandate.currency,
                    "refunded": order_id,
                }),
            ),
            now,
        )
        .await?;
    }
    Ok(get_in(tx, id).await?.map(|moved| MovedBack {
        mandate: moved,
        from: mandate.plan,
    }))
}

/// Lets the renewal job price again the next period of an organization's plan mandate of
/// `product`, inside `tx`, after the add-on seats of its holder `user_id` changed (an order of
/// seats paid or refunded, D43): a renewal order placed before, priced with the seats held then,
/// whose charge has not started is closed, and the job places it again now with the seats held
/// now; a higher price asks for the payer's consent first (D28). A charge under way is left to
/// finish. Returns whether a renewal was placed again.
pub(crate) async fn seats_changed_in(
    tx: &mut Tx,
    user_id: i64,
    product: &str,
    now: i64,
) -> Result<bool> {
    if !crate::organizations::is_holder_in(tx, user_id).await? {
        return Ok(false);
    }
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT m.id, o.id FROM payment_mandates m JOIN orders o ON o.id = m.renewal_order_id \
         WHERE m.user_id = ? AND m.product = ? AND m.kind = 'plan' AND m.state = 'active' \
         AND o.status = 'pending' AND o.pay_method IS NULL",
    )
    .bind(user_id)
    .bind(product)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((id, order)) = row else {
        return Ok(false);
    };
    let_go_in(tx, order, now).await?;
    sqlx::query(
        "UPDATE payment_mandates SET renewal_order_id = NULL, next_at = ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    audit::record_in(
        tx,
        &Record::new(user_id, "mandate.renewal_replaced", Actor::Server)
            .details(serde_json::json!({ "mandate": id, "product": product, "order": order })),
        now,
    )
    .await?;
    Ok(true)
}

/// The add-on seats a renewal of `plan` of `product` renews for account `user_id` now: see
/// [`renewal_seats_in`].
pub async fn renewal_seats(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    plan: &str,
    currency: &str,
    now: i64,
) -> Result<i64> {
    let mut conn = pool.acquire().await?;
    Ok(
        renewal_seats_in(&mut conn, products, user_id, product, plan, currency, now)
            .await?
            .0,
    )
}

/// Where the collection of a bill through a mandate of bills stands (`bills.collection`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collection {
    /// Its charge is under way, from its issue.
    Collecting,
    /// The mandate paid it.
    Collected,
    /// Its charge failed: it is paid on its page.
    Failed,
    /// It is above the mandate's cap: not charged.
    OverCap,
}

impl Collection {
    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Collecting => "collecting",
            Self::Collected => "collected",
            Self::Failed => "failed",
            Self::OverCap => "over_cap",
        }
    }

    /// The collection of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Collecting,
            Self::Collected,
            Self::Failed,
            Self::OverCap,
        ]
        .into_iter()
        .find(|collection| collection.as_str() == text)
    }
}

/// What [`collect_bill`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Collected {
    /// The mandate collects it: the renewal job charges it.
    Collecting(Box<Mandate>),
    /// It is above the mandate's cap: its account pays it on its page.
    OverCap(Box<Mandate>),
    /// No mandate of bills that was signed before it was issued pays its currency.
    NoMandate,
    /// An order of its page waits for its payment: not collected, unless that order closes
    /// unpaid ([`crate::bills::uncollected`] finds it again then).
    Paying,
}

/// Marks issued `bill` to be collected through its account's mandate of the bills of its
/// product (D42), if the account has an active one that was signed before the bill was issued,
/// in the bill's currency: collecting, and the renewal job looks at the mandate now; or over the
/// cap, when the bill comes to more than the mandate's cap. A bill marked before is left as it
/// is, and one whose page placed an order that waits for its payment is left to that order.
pub async fn collect_bill(pool: &Pool, bill: &crate::bills::Bill, now: i64) -> Result<Collected> {
    let Some(issued_at) = bill.issued_at else {
        return Ok(Collected::NoMandate);
    };
    let mut tx = db::begin_immediate(pool).await?;
    let paying: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM orders WHERE user_id = ? AND plan = ? AND status = 'pending' LIMIT 1",
    )
    .bind(bill.user_id)
    .bind(&bill.number)
    .fetch_optional(&mut *tx)
    .await?;
    if paying.is_some() {
        return Ok(Collected::Paying);
    }
    let sql = format!(
        "SELECT {COLUMNS} FROM payment_mandates WHERE user_id = ? AND product = ? \
         AND kind = 'bills' AND state = 'active' AND currency = ? AND signed_at <= ? \
         ORDER BY id DESC LIMIT 1"
    );
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(bill.user_id)
        .bind(&bill.product)
        .bind(&bill.currency)
        .bind(issued_at)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(mandate) = row.map(Mandate::try_from).transpose()? else {
        return Ok(Collected::NoMandate);
    };
    let collection = if bill.amount > mandate.price {
        Collection::OverCap
    } else {
        Collection::Collecting
    };
    let marked = sqlx::query(
        "UPDATE bills SET mandate_id = ?, collection = ?, updated_at = ? WHERE id = ? \
         AND collection IS NULL AND state IN ('issued', 'overdue')",
    )
    .bind(mandate.id)
    .bind(collection.as_str())
    .bind(now)
    .bind(bill.id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if marked && collection == Collection::Collecting {
        sqlx::query(
            "UPDATE payment_mandates SET next_at = ?, updated_at = ? WHERE id = ? \
             AND (next_at IS NULL OR next_at > ?)",
        )
        .bind(now)
        .bind(now)
        .bind(mandate.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(match collection {
        Collection::Collecting => Collected::Collecting(Box::new(mandate)),
        _ => Collected::OverCap(Box::new(mandate)),
    })
}

/// The collections of the bills of account `user_id` through mandates of bills: bill id and
/// where it stands.
pub async fn collections(pool: &Pool, user_id: i64) -> Result<Vec<(i64, Collection)>> {
    let rows: Vec<(i64, db::Text)> = sqlx::query_as(
        "SELECT id, collection FROM bills WHERE user_id = ? AND collection IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, collection)| Some((id, Collection::parse(&collection)?)))
        .collect())
}

/// The collection of bill `bill_id` through a mandate of bills, if it has one, with the
/// mandate's cap and currency.
pub async fn collection_of(pool: &Pool, bill_id: i64) -> Result<Option<(Collection, i64, String)>> {
    let row: Option<(db::Text, i64, db::Text)> = sqlx::query_as(
        "SELECT b.collection, m.price, m.currency FROM bills b \
         JOIN payment_mandates m ON m.id = b.mandate_id \
         WHERE b.id = ? AND b.collection IS NOT NULL",
    )
    .bind(bill_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(collection, cap, currency)| {
        Some((Collection::parse(&collection)?, cap, currency.0))
    }))
}

/// What [`place_bill`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacedBill {
    /// The pending order paying the next bill it collects.
    Order(Box<orders::Order>),
    /// No bill waits to be collected.
    Nothing,
    /// The mandate is not an active mandate of bills, or charges a bill already.
    NotActive,
}

/// Places the order paying the next bill that active mandate of bills `id` collects: the
/// oldest marked collecting ([`collect_bill`]) that is still to be paid, open for
/// [`RENEWAL_ORDER_SECS`]; the mandate charges it. Bills paid otherwise meanwhile are let go.
pub async fn place_bill(pool: &Pool, products: &Products, id: i64, now: i64) -> Result<PlacedBill> {
    loop {
        let Some(mandate) = get(pool, id).await? else {
            return Ok(PlacedBill::NotActive);
        };
        if mandate.pays != Pays::Bills
            || mandate.state != State::Active
            || mandate.renewal_order_id.is_some()
        {
            return Ok(PlacedBill::NotActive);
        }
        let next: Option<(i64, db::Text)> = sqlx::query_as(
            "SELECT id, number FROM bills WHERE mandate_id = ? AND collection = 'collecting' \
             ORDER BY period_start, id LIMIT 1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        let Some((bill_id, number)) = next else {
            return Ok(PlacedBill::Nothing);
        };
        let order = match crate::bills::order(
            pool,
            products,
            mandate.user_id,
            &number,
            &mandate.channel,
            Some(mandate.id),
            now,
        )
        .await?
        {
            Ok(order) => order,
            Err(refused) => {
                // Paid otherwise, or nothing to sell it under: not collected.
                let collection = match refused {
                    crate::bills::Refused::NotSold => Some(Collection::Failed.as_str()),
                    _ => None,
                };
                sqlx::query(
                    "UPDATE bills SET collection = ?, updated_at = ? WHERE id = ? \
                     AND collection = 'collecting'",
                )
                .bind(collection)
                .bind(now)
                .bind(bill_id)
                .execute(pool)
                .await?;
                continue;
            }
        };
        let mut tx = db::begin_immediate(pool).await?;
        let linked = sqlx::query(
            "UPDATE payment_mandates SET renewal_order_id = ?, updated_at = ? WHERE id = ? \
             AND state = 'active' AND renewal_order_id IS NULL",
        )
        .bind(order.id)
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        let expires_at = now + RENEWAL_ORDER_SECS;
        if linked {
            sqlx::query(
                "UPDATE orders SET mandate_id = ?, expires_at = ?, next_check_at = NULL \
                 WHERE id = ?",
            )
            .bind(id)
            .bind(expires_at)
            .bind(order.id)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "UPDATE orders SET status = 'closed', updated_at = ?, next_check_at = NULL \
                 WHERE id = ? AND status = 'pending'",
            )
            .bind(now)
            .bind(order.id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if !linked {
            return Ok(PlacedBill::NotActive);
        }
        return Ok(PlacedBill::Order(Box::new(orders::Order {
            mandate_id: Some(id),
            expires_at: Some(expires_at),
            next_check_at: None,
            ..order
        })));
    }
}

/// When the time account `user_id` has of `product` ends (`paid_until`), or `now` if it has
/// none.
pub async fn paid_until(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    now: i64,
) -> Result<i64> {
    Ok(
        crate::entitlements::get(pool, products, user_id, product, now)
            .await?
            .map_or(now, |entitlement| entitlement.paid_until),
    )
}

/// When the time `mandate` renews ends, so that its next period follows: the end of the
/// update period of the licence for a mandate of a perpetual plan (a subscription of a lower
/// tier may run after it, D44), [`paid_until`] otherwise.
pub async fn renews_from(
    pool: &Pool,
    products: &Products,
    mandate: &Mandate,
    now: i64,
) -> Result<i64> {
    let perpetual = products
        .plan(&mandate.product, &mandate.plan)
        .is_some_and(|(_, plan)| plan.is_perpetual());
    if !perpetual {
        return paid_until(pool, products, mandate.user_id, &mandate.product, now).await;
    }
    Ok(
        crate::entitlements::get(pool, products, mandate.user_id, &mandate.product, now)
            .await?
            .map_or(now, |entitlement| entitlement.updates_end()),
    )
}

/// Whether account `user_id` asked to be deleted (its renewals wait meanwhile) or is gone.
pub async fn account_leaving(pool: &Pool, user_id: i64) -> Result<bool> {
    let deleting: Option<Option<i64>> =
        sqlx::query_scalar("SELECT deleting_at FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(!matches!(deleting, Some(None)))
}
