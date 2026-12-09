//! Sales of licence-only products (`[products.<slug>.sale]`, [`Sale`]): price lists, offers,
//! the prices accounts keep, and the reminders before a subscription ends.
//!
//! - **Price lists.** A sale has one price list per currency (`prices.<CURRENCY>`), nothing is
//!   converted: an order, a lock and a quote are in one currency. The currency is the payment
//!   channel's; until channels exist, the purchase page shows the first list ([`Sale::currency`]).
//!   Add-on seats have prices per tier and month (`seat_prices.<CURRENCY>`).
//! - **What an account pays** is worked out in [`crate::quotes`]: the lowest of the list price,
//!   the offer price while the offer runs, the price the account kept and the coupon's.
//! - **Locks.** Paying an order at an offer price keeps that price for the account, the plan
//!   and the currency, for good, after a lapse too ([`crate::orders::fulfil`], table
//!   `price_locks`); a lock is never changed afterwards, and goes only with a full refund of
//!   the order that set it.
//! - **Reminders.** An account is told [`REMIND_SECS`] before its subscription of a product on
//!   sale ends, once per end, a free trial's end and a perpetual licence's end of updates too:
//!   [`due_reminders`] finds the entitlements to tell, [`reminded`] records that the end was
//!   told (`entitlements.reminded_until`). A grant moves the end, and the new end is told in its
//!   turn.

use std::collections::BTreeMap;

use serde::{
    Deserialize, Deserializer,
    de::{Error as _, MapAccess, Visitor},
};
use sqlx::FromRow;
use url::Url;

use crate::{
    db::{self, Pool},
    error::Result,
    orders::Order,
    products::{self, Class, Product, Products},
};

/// How long before its paid-up date an account is reminded that a subscription ends: 5 days,
/// as China's rules on automatic renewal ask before each renewal.
pub const REMIND_SECS: i64 = 5 * 86_400;

/// `[products.<slug>.sale]`: a licence-only product the account pages sell: a price list per
/// currency, and a launch offer. A product without one is not sold: its purchase page answers
/// 404.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sale {
    /// `[products.<slug>.sale.prices.<CURRENCY>]`: the list price of each plan sold in the
    /// currency, in the order of the configuration. A plan without a price is not sold in it.
    #[serde(deserialize_with = "price_lists")]
    pub prices: Vec<PriceList>,
    /// `[products.<slug>.sale.offer]`: a launch offer. Optional.
    #[serde(default)]
    pub offer: Option<Offer>,
    /// The terms of sale the purchase page links to, an `http(s)` URL. Optional.
    #[serde(default, deserialize_with = "crate::config::empty_url_is_none")]
    pub terms_url: Option<Url>,
    /// The offset from UTC of the times in the reminders mailed before a subscription ends,
    /// `+08:00` for China: mail has no browser to show times in its time zone. `+00:00` (UTC)
    /// by default; as seconds.
    #[serde(default, deserialize_with = "utc_offset")]
    pub utc_offset: i64,
    /// The payment channels (`[payments.<id>]`) the purchase page offers, in this order.
    #[serde(default)]
    pub channels: Vec<String>,
    /// `[products.<slug>.sale.seat_prices.<CURRENCY>]`: the price of an add-on seat per month,
    /// by tier. A tier without one sells no add-on seats in the currency.
    #[serde(default, deserialize_with = "price_lists")]
    pub seat_prices: Vec<PriceList>,
    /// `[products.<slug>.sale.renewal_prices.<CURRENCY>]`: the price of a perpetual plan for an
    /// account that holds its licence already, which renewing buys more update time with (T2).
    /// A perpetual plan without one costs its list price again.
    #[serde(default, deserialize_with = "price_lists")]
    pub renewal_prices: Vec<PriceList>,
}

/// The prices of one currency, in minor units (fen, cents): `"28.80"` in the configuration is
/// 2880.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceList {
    /// ISO 4217 code, three upper-case letters. Prices have two decimals.
    pub currency: String,
    /// The price of each plan, by plan ID.
    pub prices: BTreeMap<String, i64>,
}

/// `[products.<slug>.sale.offer]`: lower prices for plans bought from `starts` until `ends`, per
/// currency. An account that pays a plan at its offer price keeps that price for the plan and
/// the currency for good (`price_locks`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    /// When it starts, a TOML date and time with its offset (`2027-01-15T00:00:00+08:00`), as
    /// UNIX seconds.
    #[serde(deserialize_with = "offset_datetime")]
    pub starts: i64,
    /// When it ends, the same way; after `starts`.
    #[serde(deserialize_with = "offset_datetime")]
    pub ends: i64,
    /// `[products.<slug>.sale.offer.prices.<CURRENCY>]`: the offer prices, each below the list
    /// price of its plan in its currency.
    #[serde(deserialize_with = "price_lists")]
    pub prices: Vec<PriceList>,
}

impl Offer {
    /// Whether it runs at `now`.
    pub fn runs(&self, now: i64) -> bool {
        self.starts <= now && now < self.ends
    }
}

/// The price of `plan` in the list of `currency` among `lists`.
fn price_in(lists: &[PriceList], plan: &str, currency: &str) -> Option<i64> {
    lists
        .iter()
        .find(|list| list.currency == currency)?
        .prices
        .get(plan)
        .copied()
}

impl Sale {
    /// The currencies it has prices in, in the order of the configuration.
    pub fn currencies(&self) -> impl Iterator<Item = &str> {
        self.prices.iter().map(|list| list.currency.as_str())
    }

    /// The price list of `currency`.
    pub fn price_list(&self, currency: &str) -> Option<&PriceList> {
        self.prices.iter().find(|list| list.currency == currency)
    }

    /// The currency the purchase page shows: the first of the configuration. Payment channels
    /// will choose among [`Sale::currencies`].
    pub fn currency(&self) -> Option<&str> {
        self.currencies().next()
    }

    /// The list price of `plan` in `currency`, in minor units, if it is sold in it.
    pub fn price(&self, plan: &str, currency: &str) -> Option<i64> {
        price_in(&self.prices, plan, currency)
    }

    /// The offer price of `plan` in `currency`, if an offer runs at `now` and has one for it.
    pub fn offer_price(&self, plan: &str, currency: &str, now: i64) -> Option<i64> {
        let offer = self.offer.as_ref().filter(|offer| offer.runs(now))?;
        price_in(&offer.prices, plan, currency)
    }

    /// The renewal price of the perpetual plan `plan` in `currency`, if the sale has one.
    pub fn renewal_price(&self, plan: &str, currency: &str) -> Option<i64> {
        price_in(&self.renewal_prices, plan, currency)
    }

    /// The price of an add-on seat of `tier` per month in `currency`, if it sells them.
    pub fn seat_price(&self, tier: &str, currency: &str) -> Option<i64> {
        price_in(&self.seat_prices, tier, currency)
    }

    /// The plans of `product` that have an offer price in `currency` while the offer runs at
    /// `now`, in the product's order.
    pub fn offered<'a>(&self, product: &'a Product, currency: &str, now: i64) -> Vec<&'a str> {
        product
            .plans
            .iter()
            .filter(|plan| {
                self.offer_price(&plan.id, currency, now).is_some()
                    && self.price(&plan.id, currency).is_some()
            })
            .map(|plan| plan.id.as_str())
            .collect()
    }
}

/// Price lists by currency, in the order of the configuration.
fn price_lists<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<PriceList>, D::Error> {
    struct Lists;

    impl<'de> Visitor<'de> for Lists {
        type Value = Vec<PriceList>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a table of price lists by currency")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut lists = Vec::new();
            while let Some((currency, prices)) =
                map.next_entry::<String, BTreeMap<String, Price>>()?
            {
                lists.push(PriceList {
                    currency,
                    prices: prices
                        .into_iter()
                        .map(|(plan, Price(price))| (plan, price))
                        .collect(),
                });
            }
            Ok(lists)
        }
    }

    deserializer.deserialize_map(Lists)
}

/// A price written as a decimal string ([`parse_price`]).
struct Price(i64);

impl<'de> Deserialize<'de> for Price {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_price(&text).map(Price).map_err(D::Error::custom)
    }
}

/// The minor units of a price written as a decimal string with at most two decimals
/// (`"28.80"`, `"28.8"`, `"28"`): more than 0, at most 1 000 000.00. Strings, not TOML floats,
/// so that no price is rounded.
pub fn parse_price(text: &str) -> std::result::Result<i64, String> {
    let wrong = || format!("must be a price like \"28.80\" (at most two decimals), got {text:?}");
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || whole.len() > 7
        || fraction.len() > 2
        || (text.contains('.') && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(wrong());
    }
    let whole: i64 = whole.parse().map_err(|_| wrong())?;
    let cents: i64 = format!("{fraction:0<2}").parse().map_err(|_| wrong())?;
    let amount = whole * 100 + cents;
    if amount <= 0 || amount > 100_000_000 {
        return Err(format!(
            "must be more than 0 and at most 1000000.00, got {text:?}"
        ));
    }
    Ok(amount)
}

/// An offset from UTC written `+08:00` or `-05:30`, as seconds: at most 14 hours.
fn utc_offset<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<i64, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_utc_offset(&text).map_err(D::Error::custom)
}

/// The seconds of an offset from UTC written `+08:00` or `-05:30` (see [`utc_offset`]).
pub fn parse_utc_offset(text: &str) -> std::result::Result<i64, String> {
    let wrong = || format!("must be an offset from UTC like \"+08:00\", got {text:?}");
    let bytes = text.as_bytes();
    if bytes.len() != 6
        || !matches!(bytes[0], b'+' | b'-')
        || bytes[3] != b':'
        || ![1, 2, 4, 5].iter().all(|&i| bytes[i].is_ascii_digit())
    {
        return Err(wrong());
    }
    let hours: i64 = text[1..3].parse().map_err(|_| wrong())?;
    let minutes: i64 = text[4..6].parse().map_err(|_| wrong())?;
    if hours > 14 || minutes > 59 || (hours == 14 && minutes > 0) {
        return Err(wrong());
    }
    let seconds = hours * 3600 + minutes * 60;
    Ok(if bytes[0] == b'-' { -seconds } else { seconds })
}

/// A TOML offset date-time (`2027-01-15T00:00:00+08:00`) as UNIX seconds. A local date or
/// time, without its offset, is refused: the moment it names would depend on the host.
pub(crate) fn offset_datetime<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<i64, D::Error> {
    let value = toml::value::Datetime::deserialize(deserializer)?;
    moment(&value).ok_or_else(|| {
        D::Error::custom(format!(
            "must be a date and time with its offset, like 2027-01-15T00:00:00+08:00, got {value}"
        ))
    })
}

/// A date and time with its offset (`2027-01-15T00:00:00+08:00`, RFC 3339) as UNIX seconds,
/// for the command line and forms; `None` for anything else, a local one included.
pub fn parse_moment(text: &str) -> Option<i64> {
    moment(&text.trim().parse().ok()?)
}

fn moment(value: &toml::value::Datetime) -> Option<i64> {
    let (Some(date), Some(time), Some(offset)) = (value.date, value.time, value.offset) else {
        return None;
    };
    let offset_minutes = match offset {
        toml::value::Offset::Z => 0,
        toml::value::Offset::Custom { minutes } => i64::from(minutes),
    };
    let days = crate::entitlements::days_from_civil(
        i64::from(date.year),
        u32::from(date.month),
        u32::from(date.day),
    );
    Some(
        days * 86_400
            + i64::from(time.hour) * 3600
            + i64::from(time.minute) * 60
            + i64::from(time.second.unwrap_or(0))
            - offset_minutes * 60,
    )
}

/// Whether `currency` is an ISO 4217 code: three upper-case letters.
pub fn is_currency(currency: &str) -> bool {
    currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_uppercase())
}

/// Checks the sale of `product` ([`crate::products::Products::validate`]). Every problem names
/// the table.
pub(crate) fn validate_sale(
    product: &Product,
    sale: &Sale,
    licences: bool,
    fail: &mut impl FnMut(String),
) {
    let table = format!("[products.{}.sale]", product.slug);
    if product.class != Class::LicenceOnly {
        fail(format!("{table}: only licence-only products are sold"));
    } else if !licences {
        fail(format!(
            "{table}: needs [licence]: what is sold is a licence"
        ));
    }
    if sale.prices.is_empty() {
        fail(format!(
            "{table}: give a price list, [products.{}.sale.prices.<CURRENCY>]",
            product.slug
        ));
    }
    check_lists(product, &sale.prices, &format!("{table}.prices"), fail);
    for list in &sale.prices {
        for plan in list.prices.keys() {
            if product.plan(plan).is_some_and(|plan| plan.trial) {
                fail(format!(
                    "{table}.prices.{}: {plan} is a free trial, which has no price",
                    list.currency
                ));
            }
        }
    }
    for (index, list) in sale.seat_prices.iter().enumerate() {
        let currency = &list.currency;
        let table = format!("{table}.seat_prices.{currency}");
        if sale.price_list(currency).is_none() {
            fail(format!("{table}: the sale has no price list in {currency}"));
        }
        if sale.seat_prices[..index]
            .iter()
            .any(|other| other.currency == *currency)
        {
            fail(format!("{table}: {currency} is listed twice"));
        }
        for tier in list.prices.keys() {
            if product.tier(tier).is_none() {
                fail(format!("{table}: {tier} is not a tier of the product"));
            }
        }
    }
    for (index, list) in sale.renewal_prices.iter().enumerate() {
        let currency = &list.currency;
        let table = format!("{table}.renewal_prices.{currency}");
        if sale.price_list(currency).is_none() {
            fail(format!("{table}: the sale has no price list in {currency}"));
        }
        if sale.renewal_prices[..index]
            .iter()
            .any(|other| other.currency == *currency)
        {
            fail(format!("{table}: {currency} is listed twice"));
        }
        for (plan, price) in &list.prices {
            match product.plan(plan) {
                None => fail(format!("{table}: {plan} is not a plan of the product")),
                Some(found) if !found.is_perpetual() => fail(format!(
                    "{table}: {plan} is not a perpetual plan; only those are renewed at a price \
                     of their own"
                )),
                Some(_) if sale.price(plan, currency).is_none() => {
                    fail(format!("{table}: {plan} has no list price in {currency}"));
                }
                Some(_) => {
                    if sale.price(plan, currency).is_some_and(|list| *price > list) {
                        fail(format!("{table}: {plan} costs more to renew than to buy"));
                    }
                }
            }
        }
    }
    if let Some(url) = &sale.terms_url
        && !matches!(url.scheme(), "http" | "https")
    {
        fail(format!(
            "{table}: terms_url must be an http or https URL, got {:?}",
            url.scheme()
        ));
    }
    for (index, channel) in sale.channels.iter().enumerate() {
        if !products::is_id(channel) {
            fail(format!(
                "{table}: channel {channel:?} must name a [payments.<id>] table, \
                 [a-z0-9-]{{1,32}}"
            ));
        }
        if sale.channels[..index].contains(channel) {
            fail(format!("{table}: channel {channel:?} is listed twice"));
        }
    }
    let Some(offer) = &sale.offer else {
        return;
    };
    let table = format!("{table}.offer");
    if offer.ends <= offer.starts {
        fail(format!("{table}: the offer must end after it starts"));
    }
    if offer.prices.iter().all(|list| list.prices.is_empty()) {
        fail(format!(
            "{table}: give an offer price of at least one plan, in [{table}.prices.<CURRENCY>]"
        ));
    }
    check_lists(product, &offer.prices, &format!("{table}.prices"), fail);
    for list in &offer.prices {
        for (plan, offered) in &list.prices {
            match sale.price(plan, &list.currency) {
                None => fail(format!(
                    "{table}: the offer prices {plan} in {} but the sale does not sell it in {}",
                    list.currency, list.currency
                )),
                Some(price) if *offered >= price => fail(format!(
                    "{table}: the offer price of {plan} in {} must be below its list price",
                    list.currency
                )),
                Some(_) => {}
            }
        }
    }
}

/// Settings of the sale of `product` that are valid but probably not what the operator wants
/// (`gono-cloud config check`).
pub(crate) fn warnings(product: &Product, sale: &Sale) -> Vec<String> {
    let mut warnings = Vec::new();
    for list in &sale.prices {
        // Upgrades convert the time left of a tier by its price: a tier without one converts
        // one to one.
        for tier in &product.tiers {
            let sold = product
                .plans
                .iter()
                .any(|plan| plan.tier == tier.id && list.prices.contains_key(&plan.id));
            let above = product.tiers.iter().any(|other| {
                other.rank > tier.rank
                    && product
                        .plans
                        .iter()
                        .any(|plan| plan.tier == other.id && list.prices.contains_key(&plan.id))
            });
            if !sold && above && product.tiers.len() > 1 {
                warnings.push(format!(
                    "[products.{}.sale.prices.{}]: tier {} has no price, so upgrades from it \
                     count its time one to one",
                    product.slug, list.currency, tier.id
                ));
            }
        }
    }
    warnings
}

/// Checks price lists: currencies, plans of the product, a price in each list.
fn check_lists(product: &Product, lists: &[PriceList], table: &str, fail: &mut impl FnMut(String)) {
    for (index, list) in lists.iter().enumerate() {
        let currency = &list.currency;
        if !is_currency(currency) {
            fail(format!(
                "{table}: currency must be an ISO 4217 code, three upper-case letters, got \
                 {currency:?}"
            ));
        }
        if lists[..index]
            .iter()
            .any(|other| other.currency == *currency)
        {
            fail(format!("{table}: {currency} is listed twice"));
        }
        if list.prices.is_empty() {
            fail(format!(
                "{table}.{currency}: give a price of at least one plan"
            ));
        }
        for plan in list.prices.keys() {
            if product.plan(plan).is_none() {
                fail(format!(
                    "{table}.{currency}: {plan} is not a plan of the product"
                ));
            }
        }
    }
}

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
    /// What ends is a free trial.
    pub trial: bool,
    /// What ends is the update period of a perpetual licence, which itself stays.
    pub perpetual: bool,
}

#[derive(FromRow)]
struct DueRow {
    user_id: i64,
    username: db::Text,
    email: Option<db::Text>,
    product: db::Text,
    paid_until: i64,
    trials: i64,
    perpetual: Option<db::Text>,
    reminded_until: Option<i64>,
}

/// The entitlements to the products `slugs` of `products` that end soon ([`ends_soon`]) and
/// whose account is enabled and was not reminded of that end: at most `limit`, the soonest
/// first. An organization's ([`crate::organizations`]) are told to its payer: `username` and
/// `email` are the payer's. A perpetual licence ends nothing but its update period
/// ([`crate::entitlements::Entitlement::updates_end`]), told as such; time of a lower tier that
/// runs after it ends at the entitlement's end, told as a subscription's.
pub async fn due_reminders(
    pool: &Pool,
    products: &Products,
    slugs: &[&str],
    now: i64,
    limit: i64,
) -> Result<Vec<Due>> {
    if slugs.is_empty() {
        return Ok(Vec::new());
    }
    let marks = vec!["?"; slugs.len()].join(", ");
    let select = "SELECT e.user_id, u.username, u.email, e.product, e.paid_until, \
         (SELECT COUNT(*) FROM entitlement_periods p WHERE p.user_id = e.user_id \
          AND p.product = e.product AND p.ends_at = e.paid_until AND p.source = 'trial') \
         AS trials, e.perpetual_tier AS perpetual, e.reminded_until \
         FROM entitlements e JOIN users u ON u.id = COALESCE((SELECT o.payer_id \
          FROM organizations o WHERE o.holder_id = e.user_id), e.user_id)";
    let window = now + REMIND_SECS;
    // The ends of entitlements.
    let ends = format!(
        "{select} WHERE e.product IN ({marks}) AND e.paid_until > ? AND e.paid_until <= ? \
         AND u.enabled = 1 AND (e.reminded_until IS NULL OR e.reminded_until <> e.paid_until) \
         ORDER BY e.paid_until, e.user_id LIMIT ?"
    );
    let mut query = sqlx::query_as::<_, DueRow>(sqlx::AssertSqlSafe(ends));
    for slug in slugs {
        query = query.bind(*slug);
    }
    let rows = query
        .bind(now)
        .bind(window)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    // Perpetual licences whose update period may end soon, before time of a lower tier does:
    // a period ends soon and before the entitlement's end, and nothing since was told. The query
    // also matches a period the updates run on past (a renewal), which only the entitlement
    // tells apart: the matches are paged through until `limit` are due, so that such false
    // matches cannot hold back the licences after them.
    let updates = format!(
        "{select} WHERE e.product IN ({marks}) AND e.perpetual_tier IS NOT NULL \
         AND u.enabled = 1 AND (e.user_id > ? OR (e.user_id = ? AND e.product > ?)) \
         AND EXISTS (SELECT 1 FROM entitlement_periods p \
          WHERE p.user_id = e.user_id AND p.product = e.product AND p.ends_at > ? \
          AND p.ends_at <= ? AND p.ends_at < e.paid_until \
          AND (e.reminded_until IS NULL OR e.reminded_until < p.ends_at)) \
         ORDER BY e.user_id, e.product LIMIT ?"
    );
    let mut licences = Vec::new();
    let mut after = (i64::MIN, String::new());
    while i64::try_from(licences.len()).unwrap_or(i64::MAX) < limit {
        let mut query = sqlx::query_as::<_, DueRow>(sqlx::AssertSqlSafe(updates.as_str()));
        for slug in slugs {
            query = query.bind(*slug);
        }
        let page = query
            .bind(after.0)
            .bind(after.0)
            .bind(after.1.as_str())
            .bind(now)
            .bind(window)
            .bind(limit)
            .fetch_all(pool)
            .await?;
        let last_page = i64::try_from(page.len()).unwrap_or(i64::MAX) < limit;
        for row in page {
            after = (row.user_id, row.product.0.clone());
            let Some(entitlement) =
                crate::entitlements::get(pool, products, row.user_id, &row.product, now).await?
            else {
                continue;
            };
            let end = entitlement.updates_end();
            if end < row.paid_until
                && ends_soon(end, now)
                && row.reminded_until.is_none_or(|told| told < end)
            {
                licences.push(Due {
                    user_id: row.user_id,
                    username: row.username.0,
                    email: row.email.map(|email| email.0),
                    product: row.product.0,
                    paid_until: end,
                    trial: false,
                    perpetual: true,
                });
            }
        }
        if last_page {
            break;
        }
    }

    let mut due = Vec::with_capacity(rows.len() + licences.len());
    for row in rows {
        // A licence's end is its update period's, unless time of a lower tier runs after it.
        let perpetual = match row.perpetual {
            Some(_) => crate::entitlements::get(pool, products, row.user_id, &row.product, now)
                .await?
                .is_none_or(|entitlement| entitlement.updates_end() >= row.paid_until),
            None => false,
        };
        due.push(Due {
            user_id: row.user_id,
            username: row.username.0,
            email: row.email.map(|email| email.0),
            product: row.product.0,
            paid_until: row.paid_until,
            trial: !perpetual && row.trials > 0,
            perpetual,
        });
    }
    due.extend(licences);
    due.sort_unstable_by_key(|due| (due.paid_until, due.user_id));
    due.truncate(usize::try_from(limit).unwrap_or(0));
    Ok(due)
}

/// Records that `due`'s account was told of its end. Returns `false` if the end moved
/// meanwhile (a grant): the new end is told in its turn. The end of a licence's update period
/// before its entitlement's end is recorded unless a later end was told.
pub async fn reminded(pool: &Pool, due: &Due) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let changed = sqlx::query(
        "UPDATE entitlements SET reminded_until = ? WHERE user_id = ? AND product = ? \
         AND (paid_until = ? OR (perpetual_tier IS NOT NULL AND paid_until > ? \
         AND (reminded_until IS NULL OR reminded_until < ?)))",
    )
    .bind(due.paid_until)
    .bind(due.user_id)
    .bind(due.product.as_str())
    .bind(due.paid_until)
    .bind(due.paid_until)
    .bind(due.paid_until)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(changed)
}

/// An offer price an account keeps for a plan in a currency.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct PriceLock {
    /// The plan's ID.
    pub plan: String,
    /// The price, in the currency's minor unit.
    pub amount: i64,
    /// ISO 4217 code.
    pub currency: String,
    /// The paid order that set it.
    pub order_id: i64,
    /// When, UNIX seconds.
    pub locked_at: i64,
}

/// The offer prices account `user_id` keeps for the plans of `product`, by plan and currency.
pub async fn locks(pool: &Pool, user_id: i64, product: &str) -> Result<Vec<PriceLock>> {
    Ok(sqlx::query_as(
        "SELECT plan, amount, currency, order_id, locked_at FROM price_locks \
         WHERE user_id = ? AND product = ? ORDER BY plan, currency",
    )
    .bind(user_id)
    .bind(product)
    .fetch_all(pool)
    .await?)
}

/// A price in minor units as a decimal with two decimals: 2880 is `28.80`.
pub fn decimal(amount: i64) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    let amount = amount.unsigned_abs();
    format!("{sign}{}.{:02}", amount / 100, amount % 100)
}

/// Locks the price of `order` (a plan or an upgrade) for its account, plan and currency inside
/// `tx`, unless the account has a lock for them already (which is never changed). Returns
/// whether it locked.
pub(crate) async fn lock_in(tx: &mut db::Tx, order: &Order, now: i64) -> Result<bool> {
    // The write transaction serializes writers, so looking first cannot race another lock.
    let held: Option<i64> = sqlx::query_scalar(
        "SELECT order_id FROM price_locks \
         WHERE user_id = ? AND product = ? AND plan = ? AND currency = ?",
    )
    .bind(order.user_id)
    .bind(order.product.as_str())
    .bind(order.plan.as_str())
    .bind(order.currency.as_str())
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
    .bind(order.unit_price())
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
    use crate::products::Products;

    const NOW: i64 = 1_800_000_000;

    /// `example-app` on sale in CNY and USD, with an offer from `NOW - 10` until `NOW + 10`.
    fn products(offer: bool) -> Products {
        let offer = if offer {
            "[products.example-app.sale.offer]\n\
             starts = 2027-01-15T07:59:50Z\nends = 2027-01-15T08:00:10Z\n\
             [products.example-app.sale.offer.prices.CNY]\nquarter = \"58.80\"\nyear = \"98.80\"\n"
        } else {
            ""
        };
        Products::from_toml(&format!(
            "{}\n[products.example-app.sale]\nutc_offset = \"+08:00\"\n\
             [products.example-app.sale.prices.USD]\nyear = \"29.99\"\n\
             [products.example-app.sale.prices.CNY]\nmonth = \"28.8\"\nquarter = \"68.80\"\n\
             year = \"198.80\"\n{offer}",
            products::TESTING
        ))
        .unwrap()
    }

    #[test]
    fn sales_read_price_lists_in_order_and_an_offer() {
        let products = products(true);
        let sale = products.find("example-app").unwrap().sale.as_ref().unwrap();
        // The order of the configuration, not of the alphabet.
        assert_eq!(sale.currencies().collect::<Vec<_>>(), ["USD", "CNY"]);
        assert_eq!(sale.currency(), Some("USD"));
        assert_eq!(sale.price("month", "CNY"), Some(2880));
        assert_eq!(sale.price("month", "USD"), None);
        assert_eq!(sale.price("year", "USD"), Some(2999));
        assert_eq!(sale.utc_offset, 8 * 3600);
        let offer = sale.offer.as_ref().unwrap();
        assert_eq!((offer.starts, offer.ends), (NOW - 10, NOW + 10));
        assert_eq!(sale.offer_price("year", "CNY", NOW), Some(9880));
        assert_eq!(sale.offer_price("year", "USD", NOW), None);
        assert_eq!(
            sale.offered(products.find("example-app").unwrap(), "CNY", NOW),
            ["quarter", "year"]
        );
    }

    #[test]
    fn sales_refuse_what_cannot_be_sold() {
        let refused = |sale: &str, expected: &str| {
            let toml = format!("{}\n{sale}", products::TESTING);
            let err = Products::from_toml(&toml).unwrap_err();
            assert!(err.contains(expected), "{sale}: {err}");
        };
        refused(
            "[products.example-remote.sale.prices.CNY]\nmonth = \"9\"\n",
            "only licence-only products are sold",
        );
        refused(
            "[products.example-app.sale]\nutc_offset = \"+08:00\"\n",
            "missing field `prices`",
        );
        refused(
            "[products.example-app.sale.prices.cny]\nyear = \"9\"\n",
            "ISO 4217",
        );
        refused(
            "[products.example-app.sale.prices.CNY]\nweek = \"9\"\n",
            "week is not a plan of the product",
        );
        refused(
            "[products.example-app.sale.prices.CNY]\n",
            "give a price of at least one plan",
        );
        refused(
            "[products.example-app.sale.prices.CNY]\nyear = 9\n",
            "invalid type",
        );
        refused(
            "[products.example-app.sale.prices.CNY]\nyear = \"9.999\"\n",
            "at most two decimals",
        );
        refused(
            "[products.example-app.sale]\nterms_url = \"ftp://example.com/terms\"\n\
             [products.example-app.sale.prices.CNY]\nyear = \"9\"\n",
            "terms_url must be an http or https URL",
        );
        refused(
            "[products.example-app.sale]\nchannels = [\"pay\", \"pay\"]\n\
             [products.example-app.sale.prices.CNY]\nyear = \"9\"\n",
            "listed twice",
        );
        refused(
            "[products.example-app.plans.try]\ndays = 7\ntrial = true\n\
             [products.example-app.sale.prices.CNY]\ntry = \"1\"\n",
            "try is a free trial, which has no price",
        );
        refused(
            "[products.example-app.sale.prices.CNY]\nyear = \"9\"\n\
             [products.example-app.sale.seat_prices.CNY]\ngold = \"1\"\n",
            "gold is not a tier of the product",
        );
        refused(
            "[products.example-app.sale.prices.CNY]\nyear = \"9\"\n\
             [products.example-app.sale.seat_prices.USD]\ndefault = \"1\"\n",
            "the sale has no price list in USD",
        );
        let coupon = |lines: &str| {
            format!(
                "[products.example-app.sale.prices.CNY]\nyear = \"9\"\n\
                 [products.example-app.coupons.spring]\n{lines}"
            )
        };
        refused(
            &coupon("percent_off = 10\namount_off = \"1\"\ncurrencies = [\"CNY\"]\n"),
            "give percent_off or amount_off, one of them",
        );
        refused(&coupon("percent_off = 0\n"), "percent_off must be 1 to 100");
        refused(
            &coupon("amount_off = \"1\"\n"),
            "amount_off needs the one currency",
        );
        refused(
            &coupon("percent_off = 10\nplans = [\"week\"]\n"),
            "week is not a plan of the product",
        );
        refused(
            &coupon("percent_off = 10\nuses = 0\n"),
            "uses and per_account must be at least 1",
        );
        refused(
            "[products.example-app.coupons.spring]\npercent_off = 10\n",
            "coupons need a sale",
        );
        refused(
            &coupon("percent_off = 10\n[products.example-app.coupons.SPRING]\npercent_off = 5\n"),
            "a coupon ID is",
        );
        refused(
            "[products.example-app.sale]\nutc_offset = \"+15:00\"\n\
             [products.example-app.sale.prices.CNY]\nyear = \"9\"\n",
            "offset from UTC",
        );
        let offer = |lines: &str| {
            format!(
                "[products.example-app.sale.prices.CNY]\nquarter = \"68.80\"\nyear = \"198.80\"\n\
                 [products.example-app.sale.offer]\nstarts = 2027-01-15T00:00:00Z\n{lines}"
            )
        };
        refused(
            &offer(
                "ends = 2027-01-14T00:00:00Z\n[products.example-app.sale.offer.prices.CNY]\nyear = \"9\"\n",
            ),
            "must end after it starts",
        );
        refused(
            &offer(
                "ends = 2027-02-15T00:00:00\n[products.example-app.sale.offer.prices.CNY]\nyear = \"9\"\n",
            ),
            "with its offset",
        );
        refused(
            &offer("ends = 2027-02-15T00:00:00Z\n[products.example-app.sale.offer.prices.CNY]\n"),
            "give an offer price",
        );
        refused(
            &offer(
                "ends = 2027-02-15T00:00:00Z\n[products.example-app.sale.offer.prices.CNY]\nmonth = \"9\"\n",
            ),
            "does not sell it in CNY",
        );
        refused(
            &offer(
                "ends = 2027-02-15T00:00:00Z\n[products.example-app.sale.offer.prices.USD]\nyear = \"9\"\n",
            ),
            "does not sell it in USD",
        );
        refused(
            &offer(
                "ends = 2027-02-15T00:00:00Z\n[products.example-app.sale.offer.prices.CNY]\nyear = \"198.80\"\n",
            ),
            "must be below its list price",
        );
    }

    #[test]
    fn prices_and_offsets_parse() {
        assert_eq!(parse_price("28.80"), Ok(2880));
        assert_eq!(parse_price("28.8"), Ok(2880));
        assert_eq!(parse_price("28"), Ok(2800));
        assert_eq!(parse_price("1000000.00"), Ok(100_000_000));
        for wrong in [
            "",
            "28.",
            ".5",
            "28.888",
            "0",
            "0.00",
            "-1",
            "1000000.01",
            "1e3",
        ] {
            assert!(parse_price(wrong).is_err(), "{wrong}");
        }
        assert_eq!(parse_utc_offset("+08:00"), Ok(8 * 3600));
        assert_eq!(parse_utc_offset("-05:30"), Ok(-(5 * 3600 + 30 * 60)));
        assert_eq!(parse_utc_offset("+14:00"), Ok(14 * 3600));
        for wrong in ["08:00", "+8:00", "+14:01", "+08:60", "+0800"] {
            assert!(parse_utc_offset(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn decimals_have_two_places() {
        assert_eq!(decimal(2880), "28.80");
        assert_eq!(decimal(5), "0.05");
        assert_eq!(decimal(19_880), "198.80");
        assert_eq!(decimal(0), "0.00");
    }
}
