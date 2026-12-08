//! Coupons: codes typed at checkout that take an amount or a percentage off the list price.
//!
//! - **Where they come from.** The configuration declares named coupons of a product
//!   (`[products.<slug>.coupons.<id>]`, [`CouponConfig`]), typed as their ID; the command line
//!   and the admin UI make them in bulk ([`create`], table `coupons`): random codes of
//!   [`CODE_LEN`] characters, in batches that can be disabled.
//! - **Terms** ([`Terms`]): a percentage (1 to 100) or an amount (in one currency) off the list
//!   price; optionally only some plans, currencies, a window of time, a number of uses in all
//!   and per account. A coupon applies to plans bought for oneself, upgrades and codes bought to
//!   give, never to add-on seats.
//! - **Never combined.** The buyer pays the lowest of the coupon price, the offer price and the
//!   kept price ([`crate::quotes`]); a coupon that does not give the lowest is not used.
//! - **Uses.** Placing an order with a coupon holds a use (`coupon_uses`, `held`), which counts
//!   against the limits so that orders waiting for their payment cannot overrun them; paying
//!   the order takes it (`used`), closing the order unpaid releases it, and a payment reported
//!   after the closing holds it again ([`crate::orders::reopen`]). Typing is forgiving:
//!   case, spaces, hyphens and full-width characters do not matter ([`canonical`]).

use std::collections::BTreeMap;

use rand::RngExt as _;
use serde::{Deserialize, Deserializer, de::Error as _};
use sqlx::{AnyConnection, FromRow};

use crate::{
    audit::Actor,
    db::{self, Pool, Tx},
    error::{Error, Result},
    products::{self, Product, Products},
    quotes::Kind,
    sales,
};

/// Characters of a coupon made in bulk.
pub const CODE_LEN: usize = 12;

/// The most coupons one batch may have.
pub const MAX_BATCH_SIZE: u32 = 10_000;

/// Crockford's base32, as activation codes use it.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// What a coupon takes off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Off {
    /// A percentage of the list price, 1 to 100.
    Percent(i64),
    /// An amount in minor units of one currency, never below a price of 0.
    Amount(i64),
}

/// What a coupon does and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terms {
    /// What it takes off.
    pub off: Off,
    /// The plans it applies to, by ID; empty for every plan.
    pub plans: Vec<String>,
    /// The currencies it applies to; empty for every currency. An amount off names one.
    pub currencies: Vec<String>,
    /// How many orders may use it in all.
    pub uses: Option<i64>,
    /// How many orders of one account may use it.
    pub per_account: Option<i64>,
    /// When it starts to apply, UNIX seconds.
    pub starts: Option<i64>,
    /// When it stops.
    pub ends: Option<i64>,
}

impl Terms {
    /// The price of something listed at `list` with this coupon: never below 0. A percentage's
    /// discount is rounded down to the minor unit.
    pub fn price(&self, list: i64) -> i64 {
        match self.off {
            Off::Percent(percent) => list - list * percent.clamp(0, 100) / 100,
            Off::Amount(amount) => (list - amount).max(0),
        }
    }
}

/// `[products.<slug>.coupons.<id>]`: a coupon of the configuration, typed as its ID.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CouponConfig {
    /// Its ID, the key of its table: `[a-z0-9-]{1,32}`, typed in any case.
    #[serde(skip)]
    pub id: String,
    /// A percentage off, 1 to 100; exactly one of `percent_off` and `amount_off`.
    #[serde(default)]
    pub percent_off: Option<i64>,
    /// An amount off, `"5.00"`, in the one currency of `currencies`.
    #[serde(default, deserialize_with = "price")]
    pub amount_off: Option<i64>,
    /// The plans it applies to; every plan when empty.
    #[serde(default)]
    pub plans: Vec<String>,
    /// The currencies it applies to; every currency when empty.
    #[serde(default)]
    pub currencies: Vec<String>,
    /// How many orders may use it in all.
    #[serde(default)]
    pub uses: Option<i64>,
    /// How many orders of one account may use it.
    #[serde(default)]
    pub per_account: Option<i64>,
    /// When it starts, a date and time with its offset.
    #[serde(default, deserialize_with = "moment")]
    pub starts: Option<i64>,
    /// When it ends.
    #[serde(default, deserialize_with = "moment")]
    pub ends: Option<i64>,
}

impl products::Keyed for CouponConfig {
    fn set_id(&mut self, id: String) {
        self.id = id;
    }
}

impl CouponConfig {
    /// Its terms.
    pub fn terms(&self) -> Terms {
        Terms {
            off: match (self.percent_off, self.amount_off) {
                (Some(percent), _) => Off::Percent(percent),
                (None, amount) => Off::Amount(amount.unwrap_or(0)),
            },
            plans: self.plans.clone(),
            currencies: self.currencies.clone(),
            uses: self.uses,
            per_account: self.per_account,
            starts: self.starts,
            ends: self.ends,
        }
    }
}

fn price<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Option<i64>, D::Error> {
    let text = String::deserialize(deserializer)?;
    sales::parse_price(&text)
        .map(Some)
        .map_err(D::Error::custom)
}

fn moment<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<i64>, D::Error> {
    sales::offset_datetime(deserializer).map(Some)
}

/// Checks the coupons of `product` ([`crate::products::Products::validate`]).
pub(crate) fn validate(product: &Product, fail: &mut impl FnMut(String)) {
    for coupon in &product.coupons {
        let table = format!("[products.{}.coupons.{}]", product.slug, coupon.id);
        if !products::is_id(&coupon.id) {
            fail(format!(
                "{table}: a coupon ID is 1 to 32 lower-case letters, digits and '-'"
            ));
        }
        match (coupon.percent_off, coupon.amount_off) {
            (Some(_), Some(_)) | (None, None) => {
                fail(format!(
                    "{table}: give percent_off or amount_off, one of them"
                ));
            }
            (Some(percent), None) if !(1..=100).contains(&percent) => {
                fail(format!("{table}: percent_off must be 1 to 100"));
            }
            (None, Some(_)) if coupon.currencies.len() != 1 => fail(format!(
                "{table}: amount_off needs the one currency it is in, currencies = [\"CNY\"]"
            )),
            _ => {}
        }
        for plan in &coupon.plans {
            match product.plan(plan) {
                None => fail(format!("{table}: {plan} is not a plan of the product")),
                Some(plan) if plan.trial => {
                    fail(format!(
                        "{table}: {} is a trial, which costs nothing",
                        plan.id
                    ));
                }
                Some(_) => {}
            }
        }
        for currency in &coupon.currencies {
            if !sales::is_currency(currency) {
                fail(format!(
                    "{table}: currency must be an ISO 4217 code, got {currency:?}"
                ));
            }
        }
        if coupon.uses.is_some_and(|uses| uses < 1)
            || coupon.per_account.is_some_and(|uses| uses < 1)
        {
            fail(format!("{table}: uses and per_account must be at least 1"));
        }
        if let (Some(starts), Some(ends)) = (coupon.starts, coupon.ends)
            && ends <= starts
        {
            fail(format!("{table}: the coupon must end after it starts"));
        }
    }
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for coupon in &product.coupons {
        if let Some(code) = canonical(&coupon.id)
            && let Some(other) = seen.insert(code, &coupon.id)
        {
            fail(format!(
                "[products.{}.coupons]: {other} and {} are typed alike",
                product.slug, coupon.id
            ));
        }
    }
}

/// The canonical form of a coupon as a person types it: upper case, without white space and
/// hyphens, full-width characters read as ASCII. `None` unless 1 to 64 letters and digits
/// remain.
pub fn canonical(input: &str) -> Option<String> {
    let mut code = String::new();
    for c in input.chars() {
        let c = match u32::from(c) {
            full @ 0xFF01..=0xFF5E => char::from_u32(full - 0xFEE0)?,
            0x3000 => ' ',
            _ => c,
        };
        if c.is_whitespace() || c == '-' {
            continue;
        }
        if !c.is_ascii_alphanumeric() {
            return None;
        }
        code.push(c.to_ascii_uppercase());
    }
    (1..=64).contains(&code.len()).then_some(code)
}

/// A coupon in bulk form for people: groups of four joined by hyphens.
pub fn grouped(code: &str) -> String {
    let mut grouped = String::with_capacity(code.len() + code.len() / 4);
    for (index, c) in code.chars().enumerate() {
        if index > 0 && index % 4 == 0 {
            grouped.push('-');
        }
        grouped.push(c);
    }
    grouped
}

/// Where a coupon comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// `[products.<slug>.coupons.<id>]`.
    Config(String),
    /// A batch made in bulk, by name.
    Batch(String),
}

/// A coupon a buyer typed, found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coupon {
    /// Its canonical code ([`canonical`]).
    pub code: String,
    /// Its product.
    pub product: String,
    /// Where it comes from.
    pub origin: Origin,
    /// Its terms.
    pub terms: Terms,
    /// Its batch was disabled.
    pub disabled: bool,
}

/// Why a coupon does not apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No coupon of the product has this code.
    Unknown,
    /// Its batch was disabled.
    Disabled,
    /// It does not apply yet.
    NotYet,
    /// It no longer applies.
    Ended,
    /// Not for this plan.
    NotForPlan,
    /// Not for this currency.
    NotForCurrency,
    /// Not for what is bought (add-on seats).
    NotForKind,
    /// It was used as often as it may be.
    UsedUp,
    /// This account used it as often as it may.
    UsedByAccount,
}

impl Refusal {
    /// The code APIs answer with: `coupon_unknown`, ...
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "coupon_unknown",
            Self::Disabled => "coupon_disabled",
            Self::NotYet => "coupon_not_yet",
            Self::Ended => "coupon_ended",
            Self::NotForPlan => "coupon_not_for_plan",
            Self::NotForCurrency => "coupon_not_for_currency",
            Self::NotForKind => "coupon_not_for_kind",
            Self::UsedUp => "coupon_used_up",
            Self::UsedByAccount => "coupon_used_by_account",
        }
    }
}

/// How often a coupon was used: held and taken uses, in all and by one account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// In all.
    pub total: i64,
    /// By the account that asks.
    pub by_account: i64,
}

/// Whether `coupon`, used `usage` times, applies to a purchase of `kind` of `plan` in
/// `currency` at `now`.
pub fn check(
    coupon: &Coupon,
    usage: Usage,
    kind: Kind,
    plan: &str,
    currency: &str,
    now: i64,
) -> std::result::Result<(), Refusal> {
    let terms = &coupon.terms;
    if coupon.disabled {
        return Err(Refusal::Disabled);
    }
    if terms.starts.is_some_and(|starts| now < starts) {
        return Err(Refusal::NotYet);
    }
    if terms.ends.is_some_and(|ends| now >= ends) {
        return Err(Refusal::Ended);
    }
    if kind == Kind::Seats {
        return Err(Refusal::NotForKind);
    }
    if !terms.plans.is_empty() && !terms.plans.iter().any(|id| id == plan) {
        return Err(Refusal::NotForPlan);
    }
    if !terms.currencies.is_empty() && !terms.currencies.iter().any(|c| c == currency) {
        return Err(Refusal::NotForCurrency);
    }
    if terms.uses.is_some_and(|uses| usage.total >= uses) {
        return Err(Refusal::UsedUp);
    }
    if terms
        .per_account
        .is_some_and(|uses| usage.by_account >= uses)
    {
        return Err(Refusal::UsedByAccount);
    }
    Ok(())
}

#[derive(FromRow)]
struct CouponRow {
    product: String,
    code: String,
    batch: String,
    percent_off: Option<i64>,
    amount_off: Option<i64>,
    currency: Option<String>,
    plans: String,
    uses: Option<i64>,
    per_account: Option<i64>,
    starts_at: Option<i64>,
    ends_at: Option<i64>,
    created_by: String,
    created_at: i64,
    disabled_at: Option<i64>,
}

const COUPON_COLUMNS: &str = "product, code, batch, percent_off, amount_off, currency, plans, \
     uses, per_account, starts_at, ends_at, created_by, created_at, disabled_at";

impl CouponRow {
    fn terms(&self) -> Terms {
        Terms {
            off: match (self.percent_off, self.amount_off) {
                (Some(percent), _) => Off::Percent(percent),
                (None, amount) => Off::Amount(amount.unwrap_or(0)),
            },
            plans: self.plans.split_whitespace().map(str::to_owned).collect(),
            currencies: self.currency.iter().cloned().collect(),
            uses: self.uses,
            per_account: self.per_account,
            starts: self.starts_at,
            ends: self.ends_at,
        }
    }
}

/// The coupon of `product` typed as `typed`, if there is one: the configuration's first, then
/// those made in bulk.
pub(crate) async fn find_in(
    conn: &mut AnyConnection,
    product: &Product,
    typed: &str,
) -> Result<Option<Coupon>> {
    let Some(code) = canonical(typed) else {
        return Ok(None);
    };
    if let Some(config) = product
        .coupons
        .iter()
        .find(|coupon| canonical(&coupon.id).as_deref() == Some(code.as_str()))
    {
        return Ok(Some(Coupon {
            code,
            product: product.slug.clone(),
            origin: Origin::Config(config.id.clone()),
            terms: config.terms(),
            disabled: false,
        }));
    }
    let row: Option<CouponRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COUPON_COLUMNS} FROM coupons WHERE product = ? AND code = ?"
    )))
    .bind(&product.slug)
    .bind(&code)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|row| Coupon {
        terms: row.terms(),
        code: row.code,
        product: row.product,
        origin: Origin::Batch(row.batch),
        disabled: row.disabled_at.is_some(),
    }))
}

/// How often the coupon `code` of `product` was used, in all and by `user_id`.
pub(crate) async fn usage_in(
    conn: &mut AnyConnection,
    product: &str,
    code: &str,
    user_id: Option<i64>,
) -> Result<Usage> {
    let (total, by_account): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COUNT(CASE WHEN user_id = ? THEN 1 END) \
         FROM coupon_uses WHERE product = ? AND code = ?",
    )
    .bind(user_id.unwrap_or(0))
    .bind(product)
    .bind(code)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Usage { total, by_account })
}

/// Holds a use of coupon `code` for the pending order `order_id` inside `tx`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn hold_in(
    tx: &mut Tx,
    product: &str,
    code: &str,
    user_id: i64,
    order_id: i64,
    discount: i64,
    currency: &str,
    now: i64,
) -> Result<()> {
    let id = db::next_id(tx, "coupon_uses").await?;
    sqlx::query(
        "INSERT INTO coupon_uses (id, product, code, user_id, order_id, status, discount, \
         currency, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'held', ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(product)
    .bind(code)
    .bind(user_id)
    .bind(order_id)
    .bind(discount)
    .bind(currency)
    .bind(now)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Takes the use held for order `order_id`, which is paid now.
pub(crate) async fn take_in(tx: &mut Tx, order_id: i64, now: i64) -> Result<()> {
    sqlx::query(
        "UPDATE coupon_uses SET status = 'used', updated_at = ? \
         WHERE order_id = ? AND status = 'held'",
    )
    .bind(now)
    .bind(order_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Releases the use held for order `order_id`, which was closed unpaid.
pub(crate) async fn release_in(tx: &mut Tx, order_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM coupon_uses WHERE order_id = ? AND status = 'held'")
        .bind(order_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A batch of coupons to make.
#[derive(Debug, Clone)]
pub struct NewBatch<'a> {
    /// The product: one on sale.
    pub product: &'a str,
    /// Its name ([`crate::codes::is_batch_name`]), which must be new.
    pub batch: &'a str,
    /// How many coupons (1 to [`MAX_BATCH_SIZE`]).
    pub count: u32,
    /// What each does. An amount off names its one currency.
    pub terms: Terms,
    /// Who makes it.
    pub actor: Actor,
}

/// Makes the batch `new` of coupons, each a random code of [`CODE_LEN`] characters with the
/// batch's terms, and returns their codes.
pub async fn create(
    pool: &Pool,
    products: &Products,
    new: &NewBatch<'_>,
    now: i64,
) -> Result<Vec<String>> {
    if !crate::codes::is_batch_name(new.batch) {
        return Err(Error::InvalidCoupon(
            "the batch name must be 1 to 64 of a-z, 0-9, '.', '_' and '-', starting with a \
             letter or digit",
        ));
    }
    let Some(product) = products
        .find(new.product)
        .filter(|product| product.sale.is_some())
    else {
        return Err(Error::InvalidCoupon("coupons are for products on sale"));
    };
    if !(1..=MAX_BATCH_SIZE).contains(&new.count) {
        return Err(Error::InvalidCoupon("a batch has 1 to 10000 coupons"));
    }
    let terms = &new.terms;
    let currency = match terms.off {
        Off::Percent(percent) if (1..=100).contains(&percent) => None,
        Off::Percent(_) => return Err(Error::InvalidCoupon("a percentage is 1 to 100")),
        Off::Amount(amount) if amount > 0 && terms.currencies.len() == 1 => {
            Some(terms.currencies[0].as_str())
        }
        Off::Amount(_) => {
            return Err(Error::InvalidCoupon(
                "an amount off is more than 0, in one currency",
            ));
        }
    };
    if terms.currencies.len() > 1 {
        return Err(Error::InvalidCoupon(
            "a coupon of the command line is for one currency or all",
        ));
    }
    if terms
        .currencies
        .iter()
        .any(|currency| !sales::is_currency(currency))
    {
        return Err(Error::InvalidCoupon(
            "the currency must be an ISO 4217 code",
        ));
    }
    if terms
        .plans
        .iter()
        .any(|plan| product.plan(plan).is_none_or(|plan| plan.trial))
    {
        return Err(Error::InvalidCoupon(
            "the plans must be plans of the product that are no trials",
        ));
    }
    if terms.uses.is_some_and(|uses| uses < 1) || terms.per_account.is_some_and(|uses| uses < 1) {
        return Err(Error::InvalidCoupon("uses must be at least 1"));
    }
    if let (Some(starts), Some(ends)) = (terms.starts, terms.ends)
        && ends <= starts
    {
        return Err(Error::InvalidCoupon(
            "the coupons must end after they start",
        ));
    }
    let plans = terms.plans.join(" ");
    if plans.len() > 1024 {
        return Err(Error::InvalidCoupon("too many plans"));
    }
    let named: Vec<String> = product
        .coupons
        .iter()
        .filter_map(|coupon| canonical(&coupon.id))
        .collect();
    let mut codes: Vec<String> = Vec::with_capacity(new.count as usize);
    {
        let mut rng = rand::rng();
        while codes.len() < new.count as usize {
            let code: String = (0..CODE_LEN)
                .map(|_| char::from(ALPHABET[rng.random_range(0..ALPHABET.len())]))
                .collect();
            if !codes.contains(&code) && !named.contains(&code) {
                codes.push(code);
            }
        }
    }
    let mut tx = db::begin_immediate(pool).await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM coupons WHERE batch = ? LIMIT 1")
        .bind(new.batch)
        .fetch_optional(&mut *tx)
        .await?;
    if exists.is_some() {
        return Err(Error::InvalidCoupon("a batch of this name exists"));
    }
    let first = db::next_ids(&mut tx, "coupons", new.count).await?;
    for (chunk_index, chunk) in codes.chunks(200).enumerate() {
        let values = vec!["(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"; chunk.len()].join(", ");
        let sql = format!(
            "INSERT INTO coupons (id, product, code, batch, percent_off, amount_off, currency, \
             plans, uses, per_account, starts_at, ends_at, created_by, created_at) VALUES {values}"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for (index, code) in chunk.iter().enumerate() {
            let (percent, amount) = match terms.off {
                Off::Percent(percent) => (Some(percent), None),
                Off::Amount(amount) => (None, Some(amount)),
            };
            let offset = i64::try_from(chunk_index * 200 + index).unwrap_or(0);
            query = query
                .bind(first + offset)
                .bind(new.product)
                .bind(code.as_str())
                .bind(new.batch)
                .bind(percent)
                .bind(amount)
                .bind(currency)
                .bind(plans.as_str())
                .bind(terms.uses)
                .bind(terms.per_account)
                .bind(terms.starts)
                .bind(terms.ends)
                .bind(new.actor.as_str())
                .bind(now);
        }
        query.execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(codes)
}

/// A batch of coupons made in bulk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Its name.
    pub name: String,
    /// Its product.
    pub product: String,
    /// The terms of its coupons.
    pub terms: Terms,
    /// How many coupons it has.
    pub size: i64,
    /// How many uses its coupons have, held or taken.
    pub uses: i64,
    /// Who made it.
    pub created_by: String,
    /// When.
    pub created_at: i64,
    /// Since when it is disabled, if it is.
    pub disabled_at: Option<i64>,
}

/// Every batch of coupons, latest first.
pub async fn batches(pool: &Pool) -> Result<Vec<Batch>> {
    let rows: Vec<CouponRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COUPON_COLUMNS} FROM coupons WHERE id IN \
         (SELECT MIN(id) FROM coupons GROUP BY batch) ORDER BY id DESC"
    )))
    .fetch_all(pool)
    .await?;
    let mut batches = Vec::with_capacity(rows.len());
    for row in rows {
        let (size, uses): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM coupons WHERE batch = ?), \
             (SELECT COUNT(*) FROM coupon_uses u JOIN coupons c \
              ON c.product = u.product AND c.code = u.code WHERE c.batch = ?)",
        )
        .bind(&row.batch)
        .bind(&row.batch)
        .fetch_one(pool)
        .await?;
        batches.push(Batch {
            terms: row.terms(),
            name: row.batch,
            product: row.product,
            size,
            uses,
            created_by: row.created_by,
            created_at: row.created_at,
            disabled_at: row.disabled_at,
        });
    }
    Ok(batches)
}

/// The coupons of batch `batch` with how often each was used, in the order they were made.
pub async fn codes_of(pool: &Pool, batch: &str) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as(
        "SELECT c.code, (SELECT COUNT(*) FROM coupon_uses u \
         WHERE u.product = c.product AND u.code = c.code) FROM coupons c \
         WHERE c.batch = ? ORDER BY c.id",
    )
    .bind(batch)
    .fetch_all(pool)
    .await?)
}

/// How often the configuration's coupon `id` of `product` was used, held or taken.
pub async fn uses_of(pool: &Pool, product: &str, id: &str) -> Result<i64> {
    let code = canonical(id).unwrap_or_default();
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM coupon_uses WHERE product = ? AND code = ?")
            .bind(product)
            .bind(code)
            .fetch_one(pool)
            .await?,
    )
}

/// Disables the batch `batch` (its coupons no longer apply) or enables it again. Returns
/// whether the batch exists.
pub async fn set_disabled(pool: &Pool, batch: &str, disabled: bool, now: i64) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM coupons WHERE batch = ? LIMIT 1")
        .bind(batch)
        .fetch_optional(&mut *tx)
        .await?;
    if exists.is_none() {
        return Ok(false);
    }
    if disabled {
        sqlx::query("UPDATE coupons SET disabled_at = ? WHERE batch = ? AND disabled_at IS NULL")
            .bind(now)
            .bind(batch)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query("UPDATE coupons SET disabled_at = NULL WHERE batch = ?")
            .bind(batch)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_is_forgiving() {
        assert_eq!(canonical("spring").as_deref(), Some("SPRING"));
        assert_eq!(
            canonical(" ab12-cd34 ef56 ").as_deref(),
            Some("AB12CD34EF56")
        );
        assert_eq!(canonical("ＳＰＲＩＮＧ").as_deref(), Some("SPRING"));
        assert_eq!(canonical("spring-2027").as_deref(), Some("SPRING2027"));
        for wrong in ["", " - ", "spring!", "春天", &"x".repeat(65)] {
            assert_eq!(canonical(wrong), None, "{wrong:?}");
        }
        assert_eq!(grouped("AB12CD34EF56"), "AB12-CD34-EF56");
    }

    #[test]
    fn coupons_take_a_percentage_or_an_amount_off() {
        let terms = |off| Terms {
            off,
            plans: Vec::new(),
            currencies: Vec::new(),
            uses: None,
            per_account: None,
            starts: None,
            ends: None,
        };
        assert_eq!(terms(Off::Percent(20)).price(2880), 2304);
        // The discount is rounded down: 33% of 999 is 329.67, so 670 is paid.
        assert_eq!(terms(Off::Percent(33)).price(999), 670);
        assert_eq!(terms(Off::Percent(100)).price(2880), 0);
        assert_eq!(terms(Off::Amount(500)).price(2880), 2380);
        assert_eq!(terms(Off::Amount(5000)).price(2880), 0);
    }

    #[test]
    fn coupons_apply_within_their_terms() {
        let coupon = Coupon {
            code: "SPRING".to_owned(),
            product: "example-app".to_owned(),
            origin: Origin::Config("spring".to_owned()),
            terms: Terms {
                off: Off::Percent(20),
                plans: vec!["month".to_owned()],
                currencies: vec!["CNY".to_owned()],
                uses: Some(2),
                per_account: Some(1),
                starts: Some(100),
                ends: Some(200),
            },
            disabled: false,
        };
        let usage = Usage::default();
        assert_eq!(
            check(&coupon, usage, Kind::Plan, "month", "CNY", 150),
            Ok(())
        );
        assert_eq!(
            check(&coupon, usage, Kind::Codes, "month", "CNY", 150),
            Ok(())
        );
        assert_eq!(
            check(&coupon, usage, Kind::Plan, "month", "CNY", 99),
            Err(Refusal::NotYet)
        );
        assert_eq!(
            check(&coupon, usage, Kind::Plan, "month", "CNY", 200),
            Err(Refusal::Ended)
        );
        assert_eq!(
            check(&coupon, usage, Kind::Plan, "year", "CNY", 150),
            Err(Refusal::NotForPlan)
        );
        assert_eq!(
            check(&coupon, usage, Kind::Plan, "month", "USD", 150),
            Err(Refusal::NotForCurrency)
        );
        assert_eq!(
            check(&coupon, usage, Kind::Seats, "month", "CNY", 150),
            Err(Refusal::NotForKind)
        );
        let used = Usage {
            total: 1,
            by_account: 1,
        };
        assert_eq!(
            check(&coupon, used, Kind::Plan, "month", "CNY", 150),
            Err(Refusal::UsedByAccount)
        );
        let used = Usage {
            total: 2,
            by_account: 0,
        };
        assert_eq!(
            check(&coupon, used, Kind::Plan, "month", "CNY", 150),
            Err(Refusal::UsedUp)
        );
        let disabled = Coupon {
            disabled: true,
            ..coupon
        };
        assert_eq!(
            check(&disabled, usage, Kind::Plan, "month", "CNY", 150),
            Err(Refusal::Disabled)
        );
    }
}
