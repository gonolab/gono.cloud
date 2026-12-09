//! Monthly bills of postpaid metered usage (D15, D45, design 6.2).
//!
//! - **Who.** Only billing accounts (an account and a product with meters) an admin lets pay
//!   afterwards ([`crate::credits::set_postpaid`]): their hourly charges
//!   ([`crate::metering::charge`]) go on the product's bill of the month of the hours they
//!   charge (months in the product's sale's `utc_offset`) instead of their credits. Each product
//!   has its own bills, cap and due dates. Usage counted after its month's bill was issued goes
//!   on the next one.
//! - **The cap.** With a cap, a bill never comes to more: usage beyond it is forgiven, not
//!   billed, and the account's metered services are at their free tier until the month ends
//!   or an admin raises the cap.
//! - **Life.** `open` during its month; `issued` once the month and its last charges are over
//!   ([`issue_due`]), or `void` when it comes to nothing; due `[billing] due_days` later;
//!   `overdue` when not paid by then ([`mark_overdue`]): the services the product's metering
//!   grants the account fall to their free tier at once, until it is paid. `paid` with an order ([`order_in`]), through any
//!   payment channel, like a plan; a full refund of that order reopens it.
//! - **Deletion.** An issued or overdue bill blocks deleting the account; the usage of the open
//!   bill is not billed (an ending). Bills are kept like orders (D25).

use serde::Serialize;
use sqlx::{AnyConnection, FromRow};

use crate::{
    credits::{self, Account},
    db::{self, Pool, Text, Tx},
    error::Result,
    events::{self, Event},
    metering::{self, HOUR, SETTLE_SECS},
    orders::{self, Kind, Order},
    products::Products,
};

/// The first letter of bill numbers.
pub const NUMBER_PREFIX: char = 'B';

/// How long after its month a bill is issued: the last hour's charge runs within this.
pub const ISSUE_AFTER_SECS: i64 = HOUR + SETTLE_SECS + 600;

/// How long before its due date a bill is recalled to its account.
pub const DUE_NOTICE_SECS: i64 = 86_400;

/// Where a bill stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Its month runs: usage is added to it.
    Open,
    /// Issued, to be paid by its due date.
    Issued,
    /// Not paid by its due date.
    Overdue,
    /// Paid.
    Paid,
    /// It came to nothing, or its account went away before it was issued.
    Void,
}

impl State {
    /// The stored form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Issued => "issued",
            Self::Overdue => "overdue",
            Self::Paid => "paid",
            Self::Void => "void",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "open" => Some(Self::Open),
            "issued" => Some(Self::Issued),
            "overdue" => Some(Self::Overdue),
            "paid" => Some(Self::Paid),
            "void" => Some(Self::Void),
            _ => None,
        }
    }

    /// Whether it is to be paid.
    pub const fn unpaid(self) -> bool {
        matches!(self, Self::Issued | Self::Overdue)
    }
}

/// A bill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bill {
    pub id: i64,
    /// Its number for people and payment channels: `B`, the id and eight random letters.
    pub number: String,
    pub user_id: i64,
    /// The product whose usage it bills.
    pub product: String,
    pub currency: String,
    /// Its month: from `period_start` to `period_end`.
    pub period_start: i64,
    pub period_end: i64,
    /// What it comes to, in minor units.
    pub amount: i64,
    /// Usage beyond the cap, not billed.
    pub forgiven: i64,
    pub state: State,
    pub issued_at: Option<i64>,
    pub due_at: Option<i64>,
    pub overdue_at: Option<i64>,
    pub paid_at: Option<i64>,
    /// The order that paid it.
    pub order_id: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(FromRow)]
struct BillRow {
    id: i64,
    number: Text,
    user_id: i64,
    product: Text,
    currency: Text,
    period_start: i64,
    period_end: i64,
    amount: i64,
    forgiven: i64,
    state: Text,
    issued_at: Option<i64>,
    due_at: Option<i64>,
    overdue_at: Option<i64>,
    paid_at: Option<i64>,
    order_id: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

const BILL_COLUMNS: &str = "id, number, user_id, product, currency, period_start, period_end, \
                            amount, forgiven, state, issued_at, due_at, overdue_at, paid_at, \
                            order_id, created_at, updated_at";

fn bill_of(row: BillRow) -> Option<Bill> {
    Some(Bill {
        id: row.id,
        number: row.number.0,
        user_id: row.user_id,
        product: row.product.0,
        currency: row.currency.0,
        period_start: row.period_start,
        period_end: row.period_end,
        amount: row.amount,
        forgiven: row.forgiven,
        state: State::parse(&row.state.0)?,
        issued_at: row.issued_at,
        due_at: row.due_at,
        overdue_at: row.overdue_at,
        paid_at: row.paid_at,
        order_id: row.order_id,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

type BillQuery<'q> = sqlx::query::QueryAs<'q, sqlx::Any, BillRow, sqlx::any::AnyArguments>;

async fn select_in<'q>(
    conn: &mut AnyConnection,
    filter: &str,
    bind: impl FnOnce(BillQuery<'q>) -> BillQuery<'q>,
) -> Result<Vec<Bill>> {
    let sql = format!("SELECT {BILL_COLUMNS} FROM bills WHERE {filter}");
    let query = sqlx::query_as::<_, BillRow>(sqlx::AssertSqlSafe(sql));
    let rows = bind(query).fetch_all(&mut *conn).await?;
    Ok(rows.into_iter().filter_map(bill_of).collect())
}

/// Bills to be paid (issued or overdue) that no mandate collects though one would: their
/// account has an active mandate of their product's bills in their currency, signed before they
/// were issued, and no mandate ever marked them ([`crate::mandates::collect_bill`] failed for
/// them, or the instance stopped before it ran, or an order of the bill's page waited for its
/// payment then). Bills with a pending order are left to it. The oldest first, at most `limit`,
/// for the metered job to collect again.
pub async fn uncollected(pool: &Pool, limit: i64) -> Result<Vec<Bill>> {
    let mut conn = pool.acquire().await?;
    select_in(
        &mut conn,
        "state IN ('issued', 'overdue') AND collection IS NULL AND mandate_id IS NULL \
         AND issued_at IS NOT NULL \
         AND EXISTS (SELECT 1 FROM payment_mandates m WHERE m.user_id = bills.user_id \
         AND m.product = bills.product AND m.kind = 'bills' AND m.state = 'active' \
         AND m.currency = bills.currency AND m.signed_at <= bills.issued_at) \
         AND NOT EXISTS (SELECT 1 FROM orders o WHERE o.user_id = bills.user_id \
         AND o.plan = bills.number AND o.status = 'pending') \
         ORDER BY id LIMIT ?",
        |query| query.bind(limit),
    )
    .await
}

/// Bill `id`.
pub async fn get(pool: &Pool, id: i64) -> Result<Option<Bill>> {
    let mut conn = pool.acquire().await?;
    Ok(select_in(&mut conn, "id = ?", |query| query.bind(id))
        .await?
        .pop())
}

/// The bill numbered `number`.
pub async fn by_number(pool: &Pool, number: &str) -> Result<Option<Bill>> {
    let mut conn = pool.acquire().await?;
    Ok(
        select_in(&mut conn, "number = ?", |query| query.bind(number))
            .await?
            .pop(),
    )
}

/// The bills of `user_id`, of `product` or of every product, latest month first, at most
/// `limit`.
pub async fn of_user(
    pool: &Pool,
    user_id: i64,
    product: Option<&str>,
    limit: i64,
) -> Result<Vec<Bill>> {
    let mut conn = pool.acquire().await?;
    match product {
        Some(product) => {
            select_in(
                &mut conn,
                "user_id = ? AND product = ? ORDER BY period_start DESC, id DESC LIMIT ?",
                |query| query.bind(user_id).bind(product).bind(limit),
            )
            .await
        }
        None => {
            select_in(
                &mut conn,
                "user_id = ? ORDER BY period_start DESC, product LIMIT ?",
                |query| query.bind(user_id).bind(limit),
            )
            .await
        }
    }
}

/// The bills of `user_id` to be paid: issued or overdue, oldest first.
pub async fn unpaid(pool: &Pool, user_id: i64) -> Result<Vec<Bill>> {
    let mut conn = pool.acquire().await?;
    select_in(
        &mut conn,
        "user_id = ? AND state IN ('issued', 'overdue') ORDER BY period_start",
        |query| query.bind(user_id),
    )
    .await
}

/// The open bills of `user_id` that come to something: usage not billed yet.
pub async fn unbilled(pool: &Pool, user_id: i64) -> Result<Vec<Bill>> {
    let mut conn = pool.acquire().await?;
    select_in(
        &mut conn,
        "user_id = ? AND state = 'open' AND amount > 0 ORDER BY period_start",
        |query| query.bind(user_id),
    )
    .await
}

/// The open bill of `account` (an account and a product) for `month` inside `tx`, created if
/// it has none.
async fn open_in(tx: &mut Tx, account: &Account, month: (i64, i64), now: i64) -> Result<Bill> {
    let found = select_in(
        tx,
        "user_id = ? AND product = ? AND period_start = ?",
        |query| {
            query
                .bind(account.user_id)
                .bind(&account.product)
                .bind(month.0)
        },
    )
    .await?
    .pop();
    if let Some(bill) = found {
        return Ok(bill);
    }
    let id = db::next_id(tx, "bills").await?;
    let number = orders::new_number(NUMBER_PREFIX, id);
    sqlx::query(
        "INSERT INTO bills (id, number, user_id, product, currency, period_start, period_end, \
         created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&number)
    .bind(account.user_id)
    .bind(&account.product)
    .bind(&account.currency)
    .bind(month.0)
    .bind(month.1)
    .bind(now)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(Bill {
        id,
        number,
        user_id: account.user_id,
        product: account.product.clone(),
        currency: account.currency.clone(),
        period_start: month.0,
        period_end: month.1,
        amount: 0,
        forgiven: 0,
        state: State::Open,
        issued_at: None,
        due_at: None,
        overdue_at: None,
        paid_at: None,
        order_id: None,
        created_at: now,
        updated_at: now,
    })
}

/// Adds `amount` of usage of `month` to `account`'s bill inside `tx`: the month's bill while
/// it is open, else the open bill of the month of `now`. The account's cap forgives what goes
/// beyond it. Returns the bill's id.
pub(crate) async fn add_in(
    tx: &mut Tx,
    account: &Account,
    month: (i64, i64),
    amount: i64,
    offset: i64,
    now: i64,
) -> Result<i64> {
    let mut bill = open_in(tx, account, month, now).await?;
    if bill.state != State::Open {
        bill = open_in(tx, account, metering::month_of(now, offset), now).await?;
    }
    if bill.state != State::Open {
        // The month of `now` has no open bill (an admin's doing): bill nothing.
        return Ok(bill.id);
    }
    let billed = match account.cap {
        Some(cap) => amount.min((cap - bill.amount).max(0)),
        None => amount,
    };
    sqlx::query(
        "UPDATE bills SET amount = amount + ?, forgiven = forgiven + ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(billed)
    .bind(amount - billed)
    .bind(now)
    .bind(bill.id)
    .execute(&mut **tx)
    .await?;
    Ok(bill.id)
}

/// Whether `account` (an account and a product) reached its cap this month at `now`, inside
/// `tx`.
pub(crate) async fn capped_in(tx: &mut Tx, account: &Account, now: i64) -> Result<bool> {
    let Some(cap) = account.cap else {
        return Ok(false);
    };
    let amount: Option<i64> = sqlx::query_scalar(
        "SELECT amount FROM bills WHERE user_id = ? AND product = ? AND state = 'open' \
         AND period_start <= ? AND period_end > ? ORDER BY period_start DESC LIMIT 1",
    )
    .bind(account.user_id)
    .bind(&account.product)
    .bind(now)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(amount.is_some_and(|amount| amount >= cap))
}

/// Issues the open bills whose month ended ([`ISSUE_AFTER_SECS`] before `now`), at most
/// `limit`: due `due_days` later, or void when they come to nothing. Each is told to its
/// product's plugin (`bill.issued`). Returns those issued.
pub async fn issue_due(
    pool: &Pool,
    products: &Products,
    due_days: u32,
    now: i64,
    limit: i64,
) -> Result<Vec<Bill>> {
    let mut conn = pool.acquire().await?;
    let due = select_in(
        &mut conn,
        "state = 'open' AND period_end <= ? ORDER BY period_end, id LIMIT ?",
        |query| query.bind(now - ISSUE_AFTER_SECS).bind(limit),
    )
    .await?;
    drop(conn);
    let mut issued = Vec::new();
    for mut bill in due {
        let mut tx = db::begin_immediate(pool).await?;
        if bill.amount == 0 {
            sqlx::query(
                "UPDATE bills SET state = 'void', updated_at = ? WHERE id = ? AND state = 'open'",
            )
            .bind(now)
            .bind(bill.id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            continue;
        }
        let due_at = now + i64::from(due_days) * 86_400;
        let changed = sqlx::query(
            "UPDATE bills SET state = 'issued', issued_at = ?, due_at = ?, updated_at = ? \
             WHERE id = ? AND state = 'open'",
        )
        .bind(now)
        .bind(due_at)
        .bind(now)
        .bind(bill.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 1 {
            if products.find(&bill.product).is_some() {
                events::queue_in(
                    &mut tx,
                    bill.user_id,
                    &bill.product,
                    &Event::BillIssued {
                        number: bill.number.clone(),
                        amount: bill.amount,
                        currency: bill.currency.clone(),
                        due_at,
                    },
                    now,
                )
                .await?;
            }
            bill.state = State::Issued;
            bill.issued_at = Some(now);
            bill.due_at = Some(due_at);
            bill.updated_at = now;
            issued.push(bill);
        }
        tx.commit().await?;
    }
    Ok(issued)
}

/// Marks the issued bills past their due date at `now` overdue, at most `limit`: the services
/// their products' metering grants their accounts fall to their free tier. A bill that a
/// mandate is collecting (`collecting`, D42) is not: its page takes no payment meanwhile, and
/// it turns overdue once its collection failed. Returns them.
pub async fn mark_overdue(
    pool: &Pool,
    products: &Products,
    now: i64,
    limit: i64,
) -> Result<Vec<Bill>> {
    let mut conn = pool.acquire().await?;
    let due = select_in(
        &mut conn,
        // Bills of deleted accounts (a negative ID) are books only.
        "state = 'issued' AND user_id > 0 AND due_at <= ? \
         AND (collection IS NULL OR collection <> 'collecting') ORDER BY due_at, id LIMIT ?",
        |query| query.bind(now).bind(limit),
    )
    .await?;
    drop(conn);
    let mut overdue = Vec::new();
    for mut bill in due {
        let mut tx = db::begin_immediate(pool).await?;
        let changed = sqlx::query(
            "UPDATE bills SET state = 'overdue', overdue_at = ?, updated_at = ? \
             WHERE id = ? AND state = 'issued' \
             AND (collection IS NULL OR collection <> 'collecting')",
        )
        .bind(now)
        .bind(now)
        .bind(bill.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 1 {
            credits::refresh_in(&mut tx, bill.user_id, &bill.product, now).await?;
            if products.find(&bill.product).is_some() {
                events::queue_in(
                    &mut tx,
                    bill.user_id,
                    &bill.product,
                    &Event::BillOverdue {
                        number: bill.number.clone(),
                        amount: bill.amount,
                        currency: bill.currency.clone(),
                    },
                    now,
                )
                .await?;
            }
            bill.state = State::Overdue;
            bill.overdue_at = Some(now);
            bill.updated_at = now;
            overdue.push(bill);
        }
        tx.commit().await?;
    }
    Ok(overdue)
}

/// What a bill's account is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Notice {
    /// It was issued.
    Issued,
    /// It is due within [`DUE_NOTICE_SECS`].
    Due,
    /// It is overdue.
    Overdue,
}

impl Notice {
    /// The stored form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issued => "issued",
            Self::Due => "due",
            Self::Overdue => "overdue",
        }
    }
}

/// The notices due at `now`, at most `limit`: each bill is told once that it was issued, once
/// a day before its due date, and once that it is overdue.
pub async fn due_notices(pool: &Pool, now: i64, limit: i64) -> Result<Vec<(Bill, Notice)>> {
    let mut conn = pool.acquire().await?;
    let mut due = Vec::new();
    for notice in [Notice::Overdue, Notice::Issued, Notice::Due] {
        let filter = match notice {
            Notice::Overdue => {
                "state = 'overdue' AND user_id > 0 AND (noticed IS NULL OR noticed <> 'overdue') \
                 ORDER BY id LIMIT ?"
            }
            Notice::Issued => {
                "state = 'issued' AND user_id > 0 AND noticed IS NULL ORDER BY id LIMIT ?"
            }
            Notice::Due => {
                "state = 'issued' AND user_id > 0 AND noticed = 'issued' AND due_at <= ? \
                 ORDER BY id LIMIT ?"
            }
        };
        let bills = select_in(&mut conn, filter, |query| match notice {
            Notice::Due => query.bind(now + DUE_NOTICE_SECS).bind(limit),
            _ => query.bind(limit),
        })
        .await?;
        due.extend(bills.into_iter().map(|bill| (bill, notice)));
    }
    due.truncate(usize::try_from(limit).unwrap_or(0));
    Ok(due)
}

/// Records that `notice` of bill `id` was told at `now` (or that its account has no address).
/// A bill told it was issued within [`DUE_NOTICE_SECS`] of its due date is not recalled.
pub async fn noticed(pool: &Pool, id: i64, notice: Notice, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE bills SET noticed = CASE WHEN ? = 'issued' AND due_at <= ? THEN 'due' ELSE ? \
         END WHERE id = ?",
    )
    .bind(notice.as_str())
    .bind(now + DUE_NOTICE_SECS)
    .bind(notice.as_str())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The bill an order pays, inside `tx`: the bill of the order's account numbered as the
/// order's plan.
pub(crate) async fn of_order_in(tx: &mut Tx, order: &Order) -> Result<Option<Bill>> {
    if order.kind != Kind::Plan || !order.plan.starts_with(NUMBER_PREFIX) {
        return Ok(None);
    }
    Ok(select_in(tx, "number = ? AND user_id = ?", |query| {
        query.bind(&order.plan).bind(order.user_id)
    })
    .await?
    .pop())
}

/// Whether `order` pays a bill (its plan is a bill's number).
pub fn pays_bill(order: &Order) -> bool {
    order.kind == Kind::Plan && order.plan.starts_with(NUMBER_PREFIX)
}

/// Why a bill cannot be paid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No such bill of the account.
    NotFound,
    /// It is not to be paid: open, paid or void.
    NotUnpaid,
    /// The bill's product is no longer in the configuration to sell it under.
    NotSold,
    /// A mandate of bills collects it (D42): its page takes no payment until the collection
    /// failed or the mandate ended.
    Collecting,
}

impl Refused {
    /// The stored form, for the logs and the mini program.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NotUnpaid => "not_unpaid",
            Self::NotSold => "not_sold",
            Self::Collecting => "collecting",
        }
    }
}

/// Places a pending order paying bill `number` of `user_id` through `channel`: the bill's
/// amount in its currency, under the bill's product. Fulfilling it ([`orders::fulfil`]) marks
/// the bill paid. A bill a mandate collects is ordered only by that mandate (`mandate`,
/// [`crate::mandates::place_bill`]).
pub async fn order(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    number: &str,
    channel: &str,
    mandate: Option<i64>,
    now: i64,
) -> Result<std::result::Result<Order, Refused>> {
    let mut tx = db::begin_immediate(pool).await?;
    let Some(bill) = select_in(&mut tx, "number = ? AND user_id = ?", |query| {
        query.bind(number).bind(user_id)
    })
    .await?
    .pop() else {
        return Ok(Err(Refused::NotFound));
    };
    if !bill.state.unpaid() {
        return Ok(Err(Refused::NotUnpaid));
    }
    let collector: Option<i64> = sqlx::query_scalar(
        "SELECT mandate_id FROM bills WHERE id = ? AND collection = 'collecting'",
    )
    .bind(bill.id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    if collector.is_some() && collector != mandate {
        return Ok(Err(Refused::Collecting));
    }
    let Some(product) = products.find(&bill.product) else {
        return Ok(Err(Refused::NotSold));
    };
    let order = orders::insert_plain_in(
        &mut tx,
        &orders::Plain {
            user_id,
            product: &product.slug,
            plan: &bill.number,
            amount: bill.amount,
            currency: &bill.currency,
            channel,
        },
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(order))
}

/// Marks the bill `order` pays paid inside `tx`, when it is to be paid; lifts the free tier of
/// an overdue one. Returns the bill.
pub(crate) async fn paid_in(tx: &mut Tx, order: &Order, now: i64) -> Result<Option<Bill>> {
    let Some(mut bill) = of_order_in(tx, order).await? else {
        return Ok(None);
    };
    if !bill.state.unpaid() {
        // Paid twice: the order stays paid, for an admin to refund.
        return Ok(Some(bill));
    }
    sqlx::query(
        "UPDATE bills SET state = 'paid', paid_at = ?, order_id = ?, updated_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(order.id)
    .bind(now)
    .bind(bill.id)
    .execute(&mut **tx)
    .await?;
    // Collected through its mandate of bills, or paid otherwise while it was being collected.
    sqlx::query(
        "UPDATE bills SET collection = CASE WHEN mandate_id = ? THEN 'collected' ELSE NULL END \
         WHERE id = ? AND collection = 'collecting'",
    )
    .bind(order.mandate_id)
    .bind(bill.id)
    .execute(&mut **tx)
    .await?;
    credits::refresh_in(tx, bill.user_id, &bill.product, now).await?;
    bill.state = State::Paid;
    bill.paid_at = Some(now);
    bill.order_id = Some(order.id);
    Ok(Some(bill))
}

/// Reopens the bill a fully refunded `order` paid, inside `tx`: issued again, or overdue
/// when its due date passed.
pub(crate) async fn refunded_in(tx: &mut Tx, order: &Order, now: i64) -> Result<()> {
    let Some(bill) = of_order_in(tx, order).await? else {
        return Ok(());
    };
    if bill.state != State::Paid || bill.order_id != Some(order.id) {
        return Ok(());
    }
    let overdue = bill.due_at.is_some_and(|due| due <= now);
    sqlx::query(
        "UPDATE bills SET state = ?, paid_at = NULL, order_id = NULL, \
         overdue_at = CASE WHEN ? = 1 THEN COALESCE(overdue_at, ?) ELSE overdue_at END, \
         updated_at = ? WHERE id = ?",
    )
    .bind(if overdue { "overdue" } else { "issued" })
    .bind(i64::from(overdue))
    .bind(now)
    .bind(now)
    .bind(bill.id)
    .execute(&mut **tx)
    .await?;
    credits::refresh_in(tx, bill.user_id, &bill.product, now).await?;
    Ok(())
}

/// Voids the open bills of `user_id`, of every product, when it is deleted, inside `tx`: their
/// usage is not billed.
pub(crate) async fn void_open_in(tx: &mut Tx, user_id: i64, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE bills SET state = 'void', updated_at = ? WHERE user_id = ? AND state = 'open'",
    )
    .bind(now)
    .bind(user_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A bill's charges per meter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Line {
    pub meter: metering::Meter,
    /// Used, in the meter's unit.
    pub used: i64,
    /// Of which the included amount took.
    pub included: i64,
    /// Charged, in minor units, before the cap.
    pub amount: i64,
}

/// The lines of bill `id`.
pub async fn lines(pool: &Pool, id: i64) -> Result<Vec<Line>> {
    let rows: Vec<(Text, i64, i64, i64)> = sqlx::query_as(
        "SELECT meter, CAST(COALESCE(SUM(used), 0) AS SIGNED), \
         CAST(COALESCE(SUM(included), 0) AS SIGNED), CAST(COALESCE(SUM(amount), 0) AS SIGNED) \
         FROM usage_charges \
         WHERE bill_id = ? GROUP BY meter",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let mut lines: Vec<Line> = rows
        .into_iter()
        .filter_map(|(meter, used, included, amount)| {
            Some(Line {
                meter: metering::Meter::parse(&meter.0)?,
                used,
                included,
                amount,
            })
        })
        .collect();
    lines.sort_by_key(|line| line.meter);
    Ok(lines)
}
