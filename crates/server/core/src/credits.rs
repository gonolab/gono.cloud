//! Billing accounts and prepaid credits (D15, D32, D45, design 6.2): what an account pays its
//! metered usage ([`crate::metering`]) with.
//!
//! - **Billing accounts** (`billing_accounts`) are per account and product with meters (D45):
//!   each product's usage is paid for on its own. A billing account has one currency for good
//!   (D32): the currency of its first top-up, or what an admin set while it held nothing. It
//!   keeps the balance, whether an admin let the account pay the product's usage afterwards
//!   (postpaid, with an optional cap; [`crate::bills`]) and whether the product's metered
//!   services are at their free tier.
//! - **Credits** are bought with orders of a plan with `credits = true` of the product: paying
//!   one adds its amount to the product's balance ([`top_up_in`]). The hourly charge takes the
//!   product's usage from it ([`charge_in`]); the balance may go below zero by the usage of one
//!   hour. Admins adjust it (audited), a refund takes a top-up back, and deleting the account
//!   forfeits what is left (D19). Every change is an entry of the append-only ledger
//!   `credit_entries`, which names the product.
//! - **Services.** A postpaid billing account, or a prepaid one holding credits, lets the
//!   account use its product's services without an admin's switch
//!   ([`crate::services::metering_grant!`]).
//! - **The free tier.** A prepaid billing account whose usage took its balance to zero or
//!   below, a postpaid one over its cap, and any with an overdue bill are **limited**
//!   ([`refresh_in`]): the account loses what that product's metering grants. The relay serves
//!   its devices at the limited rate, and its file services (the web files, WebDAV, S3) are
//!   closed with the grace period of D18 ([`crate::quota::Reason::Unfunded`]). What
//!   entitlements and other products grant and an admin's switches stay (D15: an overdue bill
//!   downgrades its product's metered services only, [`crate::services::metering_funded!`]),
//!   and only for the accounts whose usage the limited billing account pays now (D52: an
//!   organization's postpaid members, or the account itself while it pays for itself). A
//!   top-up, a payment or an admin lifts it at once; a new month lifts a cap's ([`lift_caps`]).
//! - **Low credits.** A balance below a fifth of the last top-up is low: the account is told
//!   once (event `credits.low`, a mail) until the next top-up.

use std::net::IpAddr;

use serde::Serialize;
use sqlx::{AnyConnection, FromRow};

use crate::{
    audit::{self, Actor},
    db::{self, Pool, Text, Tx},
    error::Result,
    orders::YEAR_SECS,
};

/// Why an account's metered services are at their free tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    /// Its usage spent its prepaid credits.
    Credits,
    /// A bill is overdue.
    Overdue,
    /// Its postpaid usage this month reached its cap.
    Cap,
}

impl Limit {
    /// The stored form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Credits => "credits",
            Self::Overdue => "overdue",
            Self::Cap => "cap",
        }
    }

    /// The limit of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "credits" => Some(Self::Credits),
            "overdue" => Some(Self::Overdue),
            "cap" => Some(Self::Cap),
            _ => None,
        }
    }
}

/// The billing account of an account and a product with meters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    pub user_id: i64,
    /// The product whose usage it pays.
    pub product: String,
    /// Its currency, for good.
    pub currency: String,
    /// The prepaid balance, in minor units; below zero after usage it could not pay.
    pub balance: i64,
    /// Whether an admin let it pay its usage afterwards, on monthly bills.
    pub postpaid: bool,
    /// The most a month's bill may come to, in minor units: usage beyond it is not billed and
    /// the account is limited until the next month. None: no cap.
    pub cap: Option<i64>,
    /// Since when its metered services are at their free tier, and why.
    pub limited: Option<(i64, Limit)>,
    /// When it was told it is limited.
    pub limited_noticed: Option<i64>,
    /// Since when its balance is low.
    pub low_since: Option<i64>,
    /// When it was told its balance is low.
    pub low_noticed: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Account {
    /// A billing account not stored yet.
    pub fn new(user_id: i64, product: &str, currency: &str, now: i64) -> Self {
        Self {
            user_id,
            product: product.to_owned(),
            currency: currency.to_owned(),
            balance: 0,
            postpaid: false,
            cap: None,
            limited: None,
            limited_noticed: None,
            low_since: None,
            low_noticed: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Whether its balance is low.
    pub const fn low(&self) -> bool {
        self.low_since.is_some()
    }

    /// Why it is limited, if it is.
    pub fn limit(&self) -> Option<Limit> {
        self.limited.map(|(_, limit)| limit)
    }
}

#[derive(FromRow)]
struct AccountRow {
    user_id: i64,
    product: Text,
    currency: Text,
    balance: i64,
    #[sqlx(try_from = "db::Flag")]
    postpaid: bool,
    cap: Option<i64>,
    limited_since: Option<i64>,
    limited_reason: Option<Text>,
    limited_noticed: Option<i64>,
    low_since: Option<i64>,
    low_noticed: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

impl From<AccountRow> for Account {
    fn from(row: AccountRow) -> Self {
        let limited = row.limited_since.zip(
            row.limited_reason
                .and_then(|reason| Limit::parse(&reason.0)),
        );
        Self {
            user_id: row.user_id,
            product: row.product.0,
            currency: row.currency.0,
            balance: row.balance,
            postpaid: row.postpaid,
            cap: row.cap,
            limited,
            limited_noticed: row.limited_noticed,
            low_since: row.low_since,
            low_noticed: row.low_noticed,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

const ACCOUNT_COLUMNS: &str = "user_id, product, currency, balance, postpaid, cap, limited_since, \
                               limited_reason, limited_noticed, low_since, low_noticed, \
                               created_at, updated_at";

/// The billing account of `user_id` for `product`, if it has one.
pub async fn get(pool: &Pool, user_id: i64, product: &str) -> Result<Option<Account>> {
    let mut conn = pool.acquire().await?;
    get_in(&mut conn, user_id, product).await
}

/// [`get`] inside a transaction or on a connection.
pub async fn get_in(
    conn: &mut AnyConnection,
    user_id: i64,
    product: &str,
) -> Result<Option<Account>> {
    let sql =
        format!("SELECT {ACCOUNT_COLUMNS} FROM billing_accounts WHERE user_id = ? AND product = ?");
    let row: Option<AccountRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(product)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.map(Account::from))
}

/// The billing accounts of `user_id`, one per product, by product.
pub async fn of_user(pool: &Pool, user_id: i64) -> Result<Vec<Account>> {
    let sql = format!(
        "SELECT {ACCOUNT_COLUMNS} FROM billing_accounts WHERE user_id = ? ORDER BY product"
    );
    let rows: Vec<AccountRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Account::from).collect())
}

/// The billing account of `user_id` for `product`, created in `currency` when it has none.
pub async fn ensure_in(
    tx: &mut Tx,
    user_id: i64,
    product: &str,
    currency: &str,
    now: i64,
) -> Result<Account> {
    if let Some(account) = get_in(tx, user_id, product).await? {
        return Ok(account);
    }
    sqlx::query(
        "INSERT INTO billing_accounts (user_id, product, currency, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(product)
    .bind(currency)
    .bind(now)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(Account::new(user_id, product, currency, now))
}

/// The billing accounts that are limited, for the admin UI: at most `limit`, longest first.
pub async fn limited(pool: &Pool, limit: i64) -> Result<Vec<Account>> {
    let sql = format!(
        "SELECT {ACCOUNT_COLUMNS} FROM billing_accounts WHERE limited_since IS NOT NULL \
         ORDER BY limited_since, user_id, product LIMIT ?"
    );
    let rows: Vec<AccountRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Account::from).collect())
}

/// Of `users`, those whose file services lapsed for want of payment: a product with meters
/// grants a file service (the web files, WebDAV or S3), the billing account of that product
/// that pays for the account's usage now is limited (its credits ran out, its cap is reached or
/// a bill of it is overdue; D52: its own while it pays for itself, its postpaid organization's
/// otherwise), and no file service is open to it now, by the expression every check reads
/// ([`crate::services::effective!`]): an admin's switch, an entitlement's grant or another
/// product's metering keeps them (D15).
pub async fn unfunded_among(pool: &Pool, users: &[i64]) -> Result<Vec<i64>> {
    let mut unfunded = Vec::new();
    for chunk in users.chunks(db::MAX_LIST) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        // A product's metering gave file services, and the billing account of the product that
        // pays for it (its own, or its postpaid organization's) is limited.
        let sql = format!(
            "SELECT u.id FROM users u WHERE u.id IN ({placeholders}) \
             AND EXISTS (SELECT 1 FROM metered_services ms \
                         WHERE ms.service IN ('files', 'webdav', 's3') \
                         AND EXISTS (SELECT 1 FROM billing_accounts b \
                                     WHERE b.product = ms.product AND b.user_id = {} \
                                     AND b.limited_since IS NOT NULL)) \
             AND NOT {} AND NOT {} AND NOT {}",
            crate::services::billed_to!("ms.product"),
            crate::services::effective!("files"),
            crate::services::effective!("webdav"),
            crate::services::effective!("s3"),
        );
        let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
        for user in chunk {
            query = query.bind(user);
        }
        unfunded.extend(query.fetch_all(pool).await?);
    }
    Ok(unfunded)
}

/// What an entry of the ledger records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// A paid order of a credits plan.
    TopUp,
    /// The hourly charge of metered usage.
    Usage,
    /// An admin's adjustment.
    Adjustment,
    /// A refund of a top-up took its credits back.
    Refund,
    /// What was left when the account was deleted (D19).
    Forfeit,
}

impl EntryKind {
    /// The stored form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TopUp => "top_up",
            Self::Usage => "usage",
            Self::Adjustment => "adjustment",
            Self::Refund => "refund",
            Self::Forfeit => "forfeit",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "top_up" => Some(Self::TopUp),
            "usage" => Some(Self::Usage),
            "adjustment" => Some(Self::Adjustment),
            "refund" => Some(Self::Refund),
            "forfeit" => Some(Self::Forfeit),
            _ => None,
        }
    }
}

/// An entry of the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub id: i64,
    /// The product whose credits it changes.
    pub product: String,
    pub kind: EntryKind,
    /// What it changed the balance by, in minor units.
    pub amount: i64,
    pub currency: String,
    /// The balance after it.
    pub balance: i64,
    /// The order of a top-up or of a refund.
    pub order_id: Option<i64>,
    /// The hours a usage entry charges, from the start of the first to the end of the last.
    pub hours: Option<(i64, i64)>,
    /// An admin's note, or the note of a plugin's bonus on a top-up.
    pub note: Option<String>,
    pub at: i64,
}

type EntryRow = (
    i64,
    Text,
    Text,
    i64,
    Text,
    i64,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<Text>,
    i64,
);

fn entry_of(row: EntryRow) -> Option<Entry> {
    let (id, product, kind, amount, currency, balance, order_id, hour_from, hour_to, note, at) =
        row;
    Some(Entry {
        id,
        product: product.0,
        kind: EntryKind::parse(&kind.0)?,
        amount,
        currency: currency.0,
        balance,
        order_id,
        hours: hour_from.zip(hour_to),
        note: note.map(|note| note.0),
        at,
    })
}

/// The entries of the ledger of `user_id`'s credits of `product` before the entry `before`
/// (all with None), latest first, at most `limit`.
pub async fn entries(
    pool: &Pool,
    user_id: i64,
    product: &str,
    before: Option<i64>,
    limit: i64,
) -> Result<Vec<Entry>> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "SELECT id, product, kind, amount, currency, balance, order_id, hour_from, hour_to, \
         note, at FROM credit_entries WHERE user_id = ? AND product = ? AND id < ? \
         ORDER BY id DESC LIMIT ?",
    )
    .bind(user_id)
    .bind(product)
    .bind(before.unwrap_or(i64::MAX))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().filter_map(entry_of).collect())
}

/// An entry to add to the ledger ([`add_in`]).
struct NewEntry<'a> {
    kind: EntryKind,
    amount: i64,
    order_id: Option<i64>,
    hours: Option<(i64, i64)>,
    note: Option<&'a str>,
}

/// Adds `entry` to the ledger and its amount to the balance of `account` inside `tx`. Returns
/// the entry.
async fn add_in(tx: &mut Tx, account: &Account, entry: NewEntry<'_>, now: i64) -> Result<Entry> {
    let NewEntry {
        kind,
        amount,
        order_id,
        hours,
        note,
    } = entry;
    // The balance as stored, not as `account` read it: entries of one account are written in
    // transactions that write its row first.
    sqlx::query(
        "UPDATE billing_accounts SET balance = balance + ?, updated_at = ? \
         WHERE user_id = ? AND product = ?",
    )
    .bind(amount)
    .bind(now)
    .bind(account.user_id)
    .bind(&account.product)
    .execute(&mut **tx)
    .await?;
    let balance: i64 = sqlx::query_scalar(
        "SELECT balance FROM billing_accounts WHERE user_id = ? AND product = ?",
    )
    .bind(account.user_id)
    .bind(&account.product)
    .fetch_one(&mut **tx)
    .await?;
    let id = db::next_id(tx, "credit_entries").await?;
    sqlx::query(
        "INSERT INTO credit_entries (id, user_id, product, kind, amount, currency, balance, \
         order_id, hour_from, hour_to, note, at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(account.user_id)
    .bind(&account.product)
    .bind(kind.as_str())
    .bind(amount)
    .bind(&account.currency)
    .bind(balance)
    .bind(order_id)
    .bind(hours.map(|hours| hours.0))
    .bind(hours.map(|hours| hours.1))
    .bind(note)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(Entry {
        id,
        product: account.product.clone(),
        kind,
        amount,
        currency: account.currency.clone(),
        balance,
        order_id,
        hours,
        note: note.map(str::to_owned),
        at: now,
    })
}

/// Why a top-up was not added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopUp {
    /// Added: the entry.
    Added(Entry),
    /// The account's credits are in another currency (D32).
    OtherCurrency(String),
}

/// Adds the credits of paid order `order_id` of `product` (`amount` in `currency`, a plugin's
/// bonus included, with its `note`) to `user_id`'s balance of the product inside `tx`, creating
/// its billing account in `currency` if it has none.
#[allow(clippy::too_many_arguments)]
pub async fn top_up_in(
    tx: &mut Tx,
    user_id: i64,
    product: &str,
    currency: &str,
    amount: i64,
    order_id: i64,
    note: Option<&str>,
    now: i64,
) -> Result<TopUp> {
    let account = ensure_in(tx, user_id, product, currency, now).await?;
    if account.currency != currency {
        return Ok(TopUp::OtherCurrency(account.currency));
    }
    let entry = add_in(
        tx,
        &account,
        NewEntry {
            kind: EntryKind::TopUp,
            amount,
            order_id: Some(order_id),
            hours: None,
            note,
        },
        now,
    )
    .await?;
    // A top-up ends a low balance; the next low one is told again.
    sqlx::query(
        "UPDATE billing_accounts SET low_since = NULL, low_noticed = NULL \
         WHERE user_id = ? AND product = ?",
    )
    .bind(user_id)
    .bind(product)
    .execute(&mut **tx)
    .await?;
    refresh_in(tx, user_id, product, now).await?;
    Ok(TopUp::Added(entry))
}

/// What [`charge_in`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Charged {
    pub id: i64,
    /// The balance after it.
    pub balance: i64,
    /// Whether the balance became low with it.
    pub low: bool,
}

/// Charges `amount` of usage of the hours from `hour_from` to `hour_to` to `account`'s prepaid
/// balance inside `tx`.
pub async fn charge_in(
    tx: &mut Tx,
    account: &Account,
    amount: i64,
    hour_from: i64,
    hour_to: i64,
    now: i64,
) -> Result<Charged> {
    let entry = add_in(
        tx,
        account,
        NewEntry {
            kind: EntryKind::Usage,
            amount: -amount,
            order_id: None,
            hours: Some((hour_from, hour_to)),
            note: None,
        },
        now,
    )
    .await?;
    let last_top_up: Option<i64> = sqlx::query_scalar(
        "SELECT amount FROM credit_entries WHERE user_id = ? AND product = ? \
         AND kind = 'top_up' ORDER BY id DESC LIMIT 1",
    )
    .bind(account.user_id)
    .bind(&account.product)
    .fetch_optional(&mut **tx)
    .await?;
    let low = !account.low()
        && last_top_up.is_some_and(|top_up| entry.balance.saturating_mul(5) < top_up);
    if low {
        sqlx::query("UPDATE billing_accounts SET low_since = ? WHERE user_id = ? AND product = ?")
            .bind(now)
            .bind(account.user_id)
            .bind(&account.product)
            .execute(&mut **tx)
            .await?;
    }
    Ok(Charged {
        id: entry.id,
        balance: entry.balance,
        low,
    })
}

/// A change of an account's free tier made by [`refresh_in`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    /// Whether it is limited now.
    pub limited: bool,
    /// Why, when it is.
    pub limit: Option<Limit>,
}

/// Works out again whether the metered services of `user_id`'s billing account of `product` are
/// at their free tier, inside `tx`, after anything that may change it (a charge, a top-up, a
/// payment, an admin's change). Returns the change, if there was one.
pub async fn refresh_in(
    tx: &mut Tx,
    user_id: i64,
    product: &str,
    now: i64,
) -> Result<Option<Change>> {
    let Some(account) = get_in(tx, user_id, product).await? else {
        return Ok(None);
    };
    let overdue: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM bills WHERE user_id = ? AND product = ? AND state = 'overdue' LIMIT 1",
    )
    .bind(user_id)
    .bind(product)
    .fetch_optional(&mut **tx)
    .await?;
    let limit = if overdue.is_some() {
        Some(Limit::Overdue)
    } else if account.postpaid {
        // A cap raised or taken away gives the rest of the month back.
        crate::bills::capped_in(tx, &account, now)
            .await?
            .then_some(Limit::Cap)
    } else {
        let last: Option<Text> = sqlx::query_scalar(
            "SELECT kind FROM credit_entries WHERE user_id = ? AND product = ? \
             ORDER BY id DESC LIMIT 1",
        )
        .bind(user_id)
        .bind(product)
        .fetch_optional(&mut **tx)
        .await?;
        let spent = account.balance < 0
            || (account.balance == 0 && last.is_some_and(|kind| kind.0 == "usage"));
        spent.then_some(Limit::Credits)
    };
    if limit == account.limit() {
        return Ok(None);
    }
    match limit {
        Some(limit) => {
            // Limited for another reason: the time it started stays, and it is told again.
            sqlx::query(
                "UPDATE billing_accounts SET limited_since = COALESCE(limited_since, ?), \
                 limited_reason = ?, limited_noticed = NULL, updated_at = ? \
                 WHERE user_id = ? AND product = ?",
            )
            .bind(now)
            .bind(limit.as_str())
            .bind(now)
            .bind(user_id)
            .bind(product)
            .execute(&mut **tx)
            .await?;
        }
        None => {
            sqlx::query(
                "UPDATE billing_accounts SET limited_since = NULL, limited_reason = NULL, \
                 limited_noticed = NULL, updated_at = ? WHERE user_id = ? AND product = ?",
            )
            .bind(now)
            .bind(user_id)
            .bind(product)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(Some(Change {
        limited: limit.is_some() && account.limited.is_none(),
        limit,
    }))
}

/// Lifts the limit of the postpaid billing accounts that their cap limited ([`Limit::Cap`])
/// while the month whose bill reached it ran, once a new month gives them their cap again at
/// `now` (months of each product's sale): an account whose metered services are closed uses
/// nothing, so no charge would [`refresh_in`] it. The metered job runs it each pass. Returns the
/// accounts and products whose limit changed.
pub async fn lift_caps(pool: &Pool, now: i64) -> Result<Vec<(i64, String)>> {
    let due: Vec<(i64, Text)> = sqlx::query_as(
        "SELECT a.user_id, a.product FROM billing_accounts a WHERE a.limited_reason = 'cap' \
         AND NOT EXISTS (SELECT 1 FROM bills b WHERE b.user_id = a.user_id \
         AND b.product = a.product AND b.state = 'open' AND b.period_start <= ? \
         AND b.period_end > ? AND a.cap IS NOT NULL AND b.amount >= a.cap) \
         ORDER BY a.user_id, a.product",
    )
    .bind(now)
    .bind(now)
    .fetch_all(pool)
    .await?;
    let mut lifted = Vec::with_capacity(due.len());
    for (user_id, product) in due {
        let mut tx = db::begin_immediate(pool).await?;
        let changed = refresh_in(&mut tx, user_id, &product.0, now).await?;
        tx.commit().await?;
        if changed.is_some() {
            lifted.push((user_id, product.0));
        }
    }
    Ok(lifted)
}

/// Who changes a billing account, for the audit log.
#[derive(Debug, Clone, Copy)]
pub struct By<'a> {
    /// An admin or the command line.
    pub actor: Actor,
    /// The admin's address, in the admin UI.
    pub client_ip: Option<IpAddr>,
    /// The admin's username, in the admin UI.
    pub admin: Option<&'a str>,
}

impl From<Actor> for By<'_> {
    fn from(actor: Actor) -> Self {
        Self {
            actor,
            client_ip: None,
            admin: None,
        }
    }
}

impl By<'_> {
    /// The audit record of a change of `kind` to `user_id`'s billing account.
    fn record(
        &self,
        user_id: i64,
        kind: &'static str,
        mut details: serde_json::Value,
    ) -> audit::Record {
        if let Some(admin) = self.admin {
            details["admin"] = admin.into();
        }
        audit::Record::new(user_id, kind, self.actor)
            .client_ip(self.client_ip)
            .details(details)
    }
}

/// Why an admin's change was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The account has no billing account (adjust, postpaid without a currency).
    NoAccount,
    /// The account holds credits or owes a bill: its currency stays.
    InUse,
    /// The amount is zero or too large.
    Amount,
    /// The note is longer than 200 characters.
    Note,
}

/// Adds `amount` (below zero: takes it) to `user_id`'s credits of `product`, `by` an admin or
/// the command line, with `note`. Audited (`credits.adjusted`).
pub async fn adjust(
    pool: &Pool,
    user_id: i64,
    product: &str,
    amount: i64,
    note: Option<&str>,
    by: By<'_>,
    now: i64,
) -> Result<std::result::Result<Entry, Refused>> {
    if amount == 0 || amount.unsigned_abs() > 1_000_000_000_000 {
        return Ok(Err(Refused::Amount));
    }
    let note = note.map(str::trim).filter(|note| !note.is_empty());
    if note.is_some_and(|note| note.chars().count() > 200) {
        return Ok(Err(Refused::Note));
    }
    let mut tx = db::begin_immediate(pool).await?;
    let Some(account) = get_in(&mut tx, user_id, product).await? else {
        return Ok(Err(Refused::NoAccount));
    };
    let entry = add_in(
        &mut tx,
        &account,
        NewEntry {
            kind: EntryKind::Adjustment,
            amount,
            order_id: None,
            hours: None,
            note,
        },
        now,
    )
    .await?;
    if amount > 0 {
        sqlx::query(
            "UPDATE billing_accounts SET low_since = NULL, low_noticed = NULL \
             WHERE user_id = ? AND product = ?",
        )
        .bind(user_id)
        .bind(product)
        .execute(&mut *tx)
        .await?;
    }
    refresh_in(&mut tx, user_id, product, now).await?;
    audit::record_in(
        &mut tx,
        &by.record(
            user_id,
            "credits.adjusted",
            serde_json::json!({
                "product": product,
                "amount": amount,
                "currency": account.currency,
                "balance": entry.balance,
                "note": note,
            }),
        ),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(entry))
}

/// Sets the currency of `user_id`'s billing account of `product`, creating it, `by` an admin or
/// the command line. Refused while it holds or owes anything. Audited (`credits.currency`).
pub async fn set_currency(
    pool: &Pool,
    user_id: i64,
    product: &str,
    currency: &str,
    by: By<'_>,
    now: i64,
) -> Result<std::result::Result<Account, Refused>> {
    let mut tx = db::begin_immediate(pool).await?;
    let account = match get_in(&mut tx, user_id, product).await? {
        Some(account) if account.currency == currency => return Ok(Ok(account)),
        Some(account) => {
            let unpaid: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM bills WHERE user_id = ? AND product = ? AND state IN ('open', \
                 'issued', 'overdue') AND (amount > 0 OR state <> 'open') LIMIT 1",
            )
            .bind(user_id)
            .bind(product)
            .fetch_optional(&mut *tx)
            .await?;
            if account.balance != 0 || unpaid.is_some() {
                return Ok(Err(Refused::InUse));
            }
            // An empty open bill goes with the old currency.
            sqlx::query(
                "DELETE FROM bills WHERE user_id = ? AND product = ? AND state = 'open' \
                 AND amount = 0",
            )
            .bind(user_id)
            .bind(product)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE billing_accounts SET currency = ?, updated_at = ? \
                 WHERE user_id = ? AND product = ?",
            )
            .bind(currency)
            .bind(now)
            .bind(user_id)
            .bind(product)
            .execute(&mut *tx)
            .await?;
            Account {
                currency: currency.to_owned(),
                updated_at: now,
                ..account
            }
        }
        None => ensure_in(&mut tx, user_id, product, currency, now).await?,
    };
    audit::record_in(
        &mut tx,
        &by.record(
            user_id,
            "credits.currency",
            serde_json::json!({ "product": product, "currency": currency }),
        ),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(account))
}

/// Lets `user_id` pay its metered usage of `product` afterwards on monthly bills (`postpaid`),
/// with an optional `cap` per month in minor units, or takes that away, `by` an admin or the
/// command line. Usage already on an open bill stays there and is billed at the month's end.
/// Audited (`credits.postpaid`).
pub async fn set_postpaid(
    pool: &Pool,
    user_id: i64,
    product: &str,
    postpaid: bool,
    cap: Option<i64>,
    by: By<'_>,
    now: i64,
) -> Result<std::result::Result<Account, Refused>> {
    if cap.is_some_and(|cap| cap <= 0 || cap > 1_000_000_000_000) {
        return Ok(Err(Refused::Amount));
    }
    let mut tx = db::begin_immediate(pool).await?;
    let Some(account) = get_in(&mut tx, user_id, product).await? else {
        return Ok(Err(Refused::NoAccount));
    };
    let cap = cap.filter(|_| postpaid);
    sqlx::query(
        "UPDATE billing_accounts SET postpaid = ?, cap = ?, updated_at = ? \
         WHERE user_id = ? AND product = ?",
    )
    .bind(i64::from(postpaid))
    .bind(cap)
    .bind(now)
    .bind(user_id)
    .bind(product)
    .execute(&mut *tx)
    .await?;
    refresh_in(&mut tx, user_id, product, now).await?;
    if account.postpaid
        && !postpaid
        && let Some(organization) = crate::organizations::of_holder_in(&mut tx, user_id).await?
    {
        // Its members pay their usage of the product themselves from now.
        let members: Vec<i64> =
            sqlx::query_scalar("SELECT user_id FROM organization_members WHERE org_id = ?")
                .bind(organization.id)
                .fetch_all(&mut *tx)
                .await?;
        crate::organizations::postpaid_ended_in(
            &mut tx,
            &organization,
            &members,
            Some(product),
            now,
        )
        .await?;
    }
    audit::record_in(
        &mut tx,
        &by.record(
            user_id,
            "credits.postpaid",
            serde_json::json!({ "product": product, "postpaid": postpaid, "cap": cap }),
        ),
        now,
    )
    .await?;
    let account = get_in(&mut tx, user_id, product).await?.unwrap_or(account);
    tx.commit().await?;
    Ok(Ok(account))
}

/// The credits top-up order `order_id` of `user_id` added, inside `tx`: its list price and a
/// plugin's bonus; 0 when it added none (a top-up in another currency than the account's).
pub async fn credited_in(tx: &mut Tx, user_id: i64, order_id: i64) -> Result<i64> {
    let credited: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(COALESCE(SUM(amount), 0) AS SIGNED) FROM credit_entries \
         WHERE user_id = ? AND order_id = ? AND kind = 'top_up'",
    )
    .bind(user_id)
    .bind(order_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(credited.unwrap_or(0))
}

/// Takes back the credits of top-up order `order_id` of `product` that its refunds give back,
/// inside `tx`: `bought` of them in all, less what earlier refunds took. The balance may go
/// below zero when they were spent.
pub async fn take_back_in(
    tx: &mut Tx,
    user_id: i64,
    product: &str,
    order_id: i64,
    bought: i64,
    now: i64,
) -> Result<Option<Entry>> {
    let Some(account) = get_in(tx, user_id, product).await? else {
        return Ok(None);
    };
    let taken: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(COALESCE(SUM(amount), 0) AS SIGNED) FROM credit_entries \
         WHERE user_id = ? AND order_id = ? \
         AND kind = 'refund'",
    )
    .bind(user_id)
    .bind(order_id)
    .fetch_one(&mut **tx)
    .await?;
    let amount = bought + taken.unwrap_or(0);
    if amount <= 0 {
        return Ok(None);
    }
    let entry = add_in(
        tx,
        &account,
        NewEntry {
            kind: EntryKind::Refund,
            amount: -amount,
            order_id: Some(order_id),
            hours: None,
            note: None,
        },
        now,
    )
    .await?;
    refresh_in(tx, user_id, product, now).await?;
    Ok(Some(entry))
}

/// The credits of `user_id` that a deletion forfeits (D19): its positive balances, by product.
pub async fn forfeitable(pool: &Pool, user_id: i64) -> Result<Vec<Account>> {
    Ok(of_user(pool, user_id)
        .await?
        .into_iter()
        .filter(|account| account.balance > 0)
        .collect())
}

/// Forfeits what is left of `user_id`'s credits when it is deleted (D19), inside `tx`: an
/// entry takes each positive balance to zero.
pub async fn forfeit_in(tx: &mut Tx, user_id: i64, now: i64) -> Result<Vec<Entry>> {
    let sql = format!(
        "SELECT {ACCOUNT_COLUMNS} FROM billing_accounts WHERE user_id = ? AND balance > 0 \
         ORDER BY product"
    );
    let accounts: Vec<AccountRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await?;
    let mut entries = Vec::new();
    for account in accounts.into_iter().map(Account::from) {
        let entry = add_in(
            tx,
            &account,
            NewEntry {
                kind: EntryKind::Forfeit,
                amount: -account.balance,
                order_id: None,
                hours: None,
                note: None,
            },
            now,
        )
        .await?;
        entries.push(entry);
    }
    Ok(entries)
}

/// What an account is told about its credits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Its balance is low.
    Low,
    /// Its metered services fell to their free tier.
    Limited(Limit),
}

/// A notice due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub account: Account,
    pub notice: Notice,
}

/// The notices due: accounts limited or low and not told yet, at most `limit`.
pub async fn due_notices(pool: &Pool, limit: i64) -> Result<Vec<Due>> {
    let sql = format!(
        "SELECT {ACCOUNT_COLUMNS} FROM billing_accounts WHERE (limited_since IS NOT NULL \
         AND limited_noticed IS NULL) OR (low_since IS NOT NULL AND low_noticed IS NULL \
         AND limited_since IS NULL) ORDER BY user_id, product LIMIT ?"
    );
    let rows: Vec<AccountRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(Account::from)
        .map(|account| {
            let notice = match account.limit() {
                Some(limit) => Notice::Limited(limit),
                None => Notice::Low,
            };
            Due { account, notice }
        })
        .collect())
}

/// Records that `notice` of the billing account of `user_id` and `product` was told (or that
/// the account has no address to tell it at).
pub async fn noticed(
    pool: &Pool,
    user_id: i64,
    product: &str,
    notice: &Notice,
    now: i64,
) -> Result<()> {
    let sql = match notice {
        // Being limited supersedes being low.
        Notice::Limited(_) => {
            "UPDATE billing_accounts SET limited_noticed = ?, \
             low_noticed = CASE WHEN low_since IS NULL THEN NULL ELSE ? END \
             WHERE user_id = ? AND product = ? AND limited_since IS NOT NULL"
        }
        Notice::Low => {
            "UPDATE billing_accounts SET low_noticed = ? \
             WHERE user_id = ? AND product = ? AND low_since IS NOT NULL"
        }
    };
    let mut query = sqlx::query(sql).bind(now);
    if matches!(notice, Notice::Limited(_)) {
        query = query.bind(now);
    }
    query.bind(user_id).bind(product).execute(pool).await?;
    Ok(())
}

/// Deletes the ledgers, usage charges and bills of deleted accounts whose last entry is
/// `retention_years` before `now` or earlier (D25, as orders). Returns how many entries there
/// were.
pub async fn purge(pool: &Pool, retention_years: u32, now: i64) -> Result<u64> {
    let cutoff = now.saturating_sub(i64::from(retention_years).saturating_mul(YEAR_SECS));
    let mut tx = db::begin_immediate(pool).await?;
    let mut purged = 0;
    for (table, at) in [
        ("credit_entries", "at"),
        ("usage_charges", "at"),
        ("bills", "updated_at"),
    ] {
        let deleted = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE {at} <= ? AND (user_id < 0 \
             OR NOT EXISTS (SELECT 1 FROM users WHERE users.id = {table}.user_id))"
        )))
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if table == "credit_entries" {
            purged = deleted;
        }
    }
    tx.commit().await?;
    Ok(purged)
}

/// Names `user_id`'s ledger, usage charges and bills with `anonymous` when the account is
/// deleted (D25): they are kept like its orders.
pub(crate) async fn anonymize_in(tx: &mut Tx, user_id: i64, anonymous: i64) -> Result<()> {
    for table in ["credit_entries", "usage_charges", "bills"] {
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
