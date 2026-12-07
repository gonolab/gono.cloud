//! Sales of licence-only products (`[sales.<product>]`, [`SaleConfig`]): what an account pays
//! for a plan, and the offer prices accounts keep.
//!
//! - **A quote** ([`quotes`]) is what an account pays for a plan now: the lowest of the list
//!   price, the offer price while the offer runs, and the offer price the account locked for
//!   the plan. An order is placed at its quote ([`crate::orders::NewOrder::offer`] says whether
//!   the quote is below the list price).
//! - **Locks.** Paying an order below the list price locks its price for the account and the
//!   plan, for good, after a lapse too ([`crate::orders::fulfil`], table `price_locks`); a lock
//!   is never changed afterwards. A lock in another currency than the product's (the
//!   configuration changed) counts for nothing.
//! - **Reminders.** An account is told [`REMIND_SECS`] before its subscription of a product on
//!   sale ends, once per end: [`due_reminders`] finds the entitlements to tell, [`reminded`]
//!   records that the end was told (`entitlements.reminded_until`). A grant moves the end, and
//!   the new end is told in its turn.

use sqlx::FromRow;

use crate::{
    config::SaleConfig,
    db::{self, Pool},
    entitlements::Plan,
    error::{Error, Result},
    orders::Order,
};

/// How long before its paid-up date an account is reminded that a subscription ends: 5 days,
/// as China's rules on automatic renewal ask before each renewal.
pub const REMIND_SECS: i64 = 5 * 86_400;

/// Whether an entitlement paid until `paid_until` ends within [`REMIND_SECS`] after `now`,
/// and has not ended.
pub fn ends_soon(paid_until: i64, now: i64) -> bool {
    now < paid_until && paid_until <= now + REMIND_SECS
}

/// An entitlement whose end is near, to remind its account of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    /// The account.
    pub user_id: i64,
    /// Its username.
    pub username: String,
    /// Its email address, if it has one.
    pub email: Option<String>,
    /// The product.
    pub product: String,
    /// The end to tell of.
    pub paid_until: i64,
}

#[derive(FromRow)]
struct DueRow {
    user_id: i64,
    username: db::Text,
    email: Option<db::Text>,
    product: db::Text,
    paid_until: i64,
}

/// The entitlements to `products` that end soon ([`ends_soon`]) and whose account is enabled
/// and was not reminded of that end: at most `limit`, the soonest first.
pub async fn due_reminders(
    pool: &Pool,
    products: &[&str],
    now: i64,
    limit: i64,
) -> Result<Vec<Due>> {
    if products.is_empty() {
        return Ok(Vec::new());
    }
    let marks = vec!["?"; products.len()].join(", ");
    let sql = format!(
        "SELECT e.user_id, u.username, u.email, e.product, e.paid_until \
         FROM entitlements e JOIN users u ON u.id = e.user_id \
         WHERE e.product IN ({marks}) AND e.paid_until > ? AND e.paid_until <= ? \
         AND u.enabled = 1 AND (e.reminded_until IS NULL OR e.reminded_until <> e.paid_until) \
         ORDER BY e.paid_until, e.user_id LIMIT ?"
    );
    let mut query = sqlx::query_as::<_, DueRow>(sqlx::AssertSqlSafe(sql));
    for product in products {
        query = query.bind(*product);
    }
    let rows = query
        .bind(now)
        .bind(now + REMIND_SECS)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| Due {
            user_id: row.user_id,
            username: row.username.0,
            email: row.email.map(|email| email.0),
            product: row.product.0,
            paid_until: row.paid_until,
        })
        .collect())
}

/// Records that `due`'s account was told of its end. Returns `false` if the end moved
/// meanwhile (a grant): the new end is told in its turn.
pub async fn reminded(pool: &Pool, due: &Due) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let changed = sqlx::query(
        "UPDATE entitlements SET reminded_until = paid_until \
         WHERE user_id = ? AND product = ? AND paid_until = ?",
    )
    .bind(due.user_id)
    .bind(due.product.as_str())
    .bind(due.paid_until)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(changed)
}

/// What an account pays for a plan now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// The plan.
    pub plan: Plan,
    /// What the account pays, in the currency's minor unit.
    pub amount: i64,
    /// The list price.
    pub list: i64,
    /// ISO 4217 code.
    pub currency: String,
    /// The account locked this price for the plan before.
    pub locked: bool,
}

impl Quote {
    /// The price is below the list price: an offer price, which paying locks.
    pub fn is_offer(&self) -> bool {
        self.amount < self.list
    }
}

/// An offer price an account keeps for a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceLock {
    /// The plan.
    pub plan: Plan,
    /// The price, in the currency's minor unit.
    pub amount: i64,
    /// ISO 4217 code.
    pub currency: String,
    /// The paid order that set it.
    pub order_id: i64,
    /// When, UNIX seconds.
    pub locked_at: i64,
}

#[derive(FromRow)]
struct LockRow {
    plan: db::Text,
    amount: i64,
    currency: db::Text,
    order_id: i64,
    locked_at: i64,
}

/// The offer prices account `user_id` keeps for the plans of `product`, shortest plan first.
pub async fn locks(pool: &Pool, user_id: i64, product: &str) -> Result<Vec<PriceLock>> {
    let rows: Vec<LockRow> = sqlx::query_as(
        "SELECT plan, amount, currency, order_id, locked_at FROM price_locks \
         WHERE user_id = ? AND product = ?",
    )
    .bind(user_id)
    .bind(product)
    .fetch_all(pool)
    .await?;
    let mut locks = rows
        .into_iter()
        .map(|row| {
            let plan = Plan::parse(&row.plan).ok_or_else(|| {
                Error::Database(sqlx::Error::Decode(
                    format!("a price lock of order {} has an unknown plan", row.order_id).into(),
                ))
            })?;
            Ok(PriceLock {
                plan,
                amount: row.amount,
                currency: row.currency.0,
                order_id: row.order_id,
                locked_at: row.locked_at,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    locks.sort_by_key(|lock| lock.plan.months());
    Ok(locks)
}

/// What account `user_id` pays now for each plan `sale` sells of `product`, shortest plan
/// first.
pub async fn quotes(
    pool: &Pool,
    sale: &SaleConfig,
    user_id: i64,
    product: &str,
    now: i64,
) -> Result<Vec<Quote>> {
    let locks = locks(pool, user_id, product).await?;
    Ok(Plan::ALL
        .into_iter()
        .filter_map(|plan| quote_with(sale, &locks, plan, now))
        .collect())
}

/// What an account with `locks` pays now for `plan`, if `sale` sells it.
pub fn quote_with(sale: &SaleConfig, locks: &[PriceLock], plan: Plan, now: i64) -> Option<Quote> {
    let list = sale.price(plan)?;
    let locked = locks
        .iter()
        .find(|lock| lock.plan == plan && lock.currency == sale.currency)
        .map(|lock| lock.amount);
    let amount = [Some(list), sale.offer_price(plan, now), locked]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(list);
    Some(Quote {
        plan,
        amount,
        list,
        currency: sale.currency.clone(),
        locked: locked == Some(amount) && amount < list,
    })
}

/// A price in minor units as a decimal with two decimals: 2880 is `28.80`.
pub fn decimal(amount: i64) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    let amount = amount.unsigned_abs();
    format!("{sign}{}.{:02}", amount / 100, amount % 100)
}

/// Locks the price of `order` for its account and plan inside `tx`, unless the account has a
/// lock for the plan already (which is never changed). Returns whether it locked.
pub(crate) async fn lock_in(tx: &mut db::Tx, order: &Order, now: i64) -> Result<bool> {
    // The write transaction serializes writers, so looking first cannot race another lock.
    let held: Option<i64> = sqlx::query_scalar(
        "SELECT order_id FROM price_locks WHERE user_id = ? AND product = ? AND plan = ?",
    )
    .bind(order.user_id)
    .bind(order.product.as_str())
    .bind(order.plan.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    if held.is_some() {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO price_locks (user_id, product, plan, amount, currency, order_id, locked_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(order.user_id)
    .bind(order.product.as_str())
    .bind(order.plan.as_str())
    .bind(order.amount)
    .bind(order.currency.as_str())
    .bind(order.id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{OfferConfig, PlanPrices};

    const NOW: i64 = 1_800_000_000;

    fn sale(offer: bool) -> SaleConfig {
        SaleConfig {
            currency: "CNY".to_owned(),
            prices: PlanPrices {
                month: Some(2880),
                quarter: Some(6880),
                year: Some(19_880),
            },
            offer: offer.then_some(OfferConfig {
                starts: NOW - 10,
                ends: NOW + 10,
                month: None,
                quarter: Some(5880),
                year: Some(9880),
            }),
            terms_url: None,
            utc_offset: 0,
        }
    }

    fn lock(plan: Plan, amount: i64, currency: &str) -> PriceLock {
        PriceLock {
            plan,
            amount,
            currency: currency.to_owned(),
            order_id: 1,
            locked_at: NOW - 100,
        }
    }

    #[test]
    fn quotes_take_the_lowest_of_list_offer_and_lock() {
        let quote = |sale: &SaleConfig, locks: &[PriceLock], plan, now| {
            let quote = quote_with(sale, locks, plan, now).unwrap();
            (quote.amount, quote.is_offer(), quote.locked)
        };
        let with_offer = sale(true);
        // The month has no offer; the others take it while it runs, and not before or after.
        assert_eq!(
            quote(&with_offer, &[], Plan::Month, NOW),
            (2880, false, false)
        );
        assert_eq!(
            quote(&with_offer, &[], Plan::Quarter, NOW),
            (5880, true, false)
        );
        assert_eq!(
            quote(&with_offer, &[], Plan::Year, NOW - 10),
            (9880, true, false)
        );
        assert_eq!(
            quote(&with_offer, &[], Plan::Year, NOW - 11),
            (19_880, false, false)
        );
        assert_eq!(
            quote(&with_offer, &[], Plan::Year, NOW + 10),
            (19_880, false, false)
        );
        // A lock outlives the offer, for its plan only.
        let locks = [lock(Plan::Year, 9880, "CNY")];
        assert_eq!(
            quote(&with_offer, &locks, Plan::Year, NOW + 1000),
            (9880, true, true)
        );
        assert_eq!(
            quote(&with_offer, &locks, Plan::Quarter, NOW + 1000),
            (6880, false, false)
        );
        // A lock above a lower price is not what the account pays.
        let locks = [lock(Plan::Year, 15_000, "CNY")];
        assert_eq!(
            quote(&with_offer, &locks, Plan::Year, NOW),
            (9880, true, false)
        );
        // A lock in another currency counts for nothing.
        let locks = [lock(Plan::Year, 100, "USD")];
        assert_eq!(
            quote(&sale(false), &locks, Plan::Year, NOW),
            (19_880, false, false)
        );
        // A plan without a price is not sold.
        let mut no_month = sale(false);
        no_month.prices.month = None;
        assert!(quote_with(&no_month, &[], Plan::Month, NOW).is_none());
    }

    #[test]
    fn decimals_have_two_places() {
        assert_eq!(decimal(2880), "28.80");
        assert_eq!(decimal(5), "0.05");
        assert_eq!(decimal(19_880), "198.80");
        assert_eq!(decimal(0), "0.00");
    }
}
