//! Quotes: what an account pays now for what it buys, the one place prices are worked out.
//! The purchase page shows quotes, [`crate::orders::create`] places an order at one, and the
//! checkout of payment channels charges it.
//!
//! - **What is bought** ([`Kind`]): a plan for oneself; an upgrade to a plan of a higher tier,
//!   paid with the credit of the lower tier's time left; add-on seats until the current tier
//!   ends; codes of a plan to give away.
//! - **The price** of a plan is the lowest of its list price, its offer price while the offer
//!   runs, the price the account kept from an offer it paid before, and its price with the
//!   coupon the buyer typed ([`lowest`]): never two of them combined. Codes to give have no
//!   kept price; add-on seats have only their list price.
//! - **Upgrades.** The time a lower tier has left is credit: paid time in the order's currency
//!   counts for what was paid for it, in proportion to the time left ([`credit`]); other time
//!   (free, or paid in another currency) turns into time of the new tier at the ratio of the
//!   two tiers' prices per second, never more than one to one. The buyer pays the price less
//!   the credit, never below 0; credit beyond the price buys more time of the new plan at its
//!   list price, never at an offer's or a coupon's ([`upgrade_secs`]).
//! - **Add-on seats** cost their price per seat and month (`sale.seat_prices`), to the day:
//!   from now until the current tier ends, and the seats held before are lengthened to the
//!   same end ([`seats_price`]).
//! - **Perpetual licences** (template T2) are bought at their list price; an account that
//!   holds the licence of the plan's tier renews it ([`Quote::renewal`]): it pays the sale's
//!   renewal price (`sale.renewal_prices`, else the list price again) for more update time,
//!   without the offer or a kept price, which are the licence's.
//! - **Perpetual upgrades** (D44): the holder of a licence of a lower tier buys a perpetual plan
//!   of a higher tier as an upgrade for the difference of the two plans' list prices now, in
//!   the quote's currency, never below 0 ([`Quote::licence_list`]). The difference is the
//!   upgrade's list price: the higher plan's offer, less the lower plan's list price, is its
//!   offer, and a coupon takes its share of the difference; it keeps no price. The licence
//!   moves to the higher tier at once, and the update period starts again with the higher
//!   plan's: the update time the lower tiers' perpetual plans have left is cut, not credited
//!   ([`licence_upgrade_in`]). A licence gives no credit toward a subscription (an upgrade to a
//!   plan of months or days never takes a perpetual plan's update time), and a subscription
//!   gives none toward a perpetual plan (an upgrade to one needs a licence of a lower tier:
//!   [`Refusal::Perpetual`]). Update time that is not cut waits behind the higher tier's and
//!   runs on after it.

use sqlx::AnyConnection;

use crate::{
    coupons::{self, Coupon},
    db::Pool,
    entitlements::{self, Grant, MAX_SEATS},
    error::Result,
    products::{Product, Products},
    sales::Sale,
    timeline::{self, Bucket},
};

/// The most codes one order may buy.
pub const MAX_CODES: i64 = 100;

/// Seconds of a day, for the price of add-on seats.
const DAY: i64 = 86_400;

/// What an order buys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A plan for the buyer.
    Plan,
    /// A plan of a higher tier, paid in part with the time of lower tiers.
    Upgrade,
    /// Add-on seats until the current tier ends.
    Seats,
    /// Activation codes of a plan, to give away.
    Codes,
}

impl Kind {
    /// Every kind.
    pub const ALL: [Self; 4] = [Self::Plan, Self::Upgrade, Self::Seats, Self::Codes];

    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Upgrade => "upgrade",
            Self::Seats => "seats",
            Self::Codes => "codes",
        }
    }

    /// The kind of a stored form.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// Which price a quote takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// The list price.
    List,
    /// The offer price, which paying keeps for the account.
    Offer,
    /// The price the account kept from an offer it paid.
    Kept,
    /// The price with the coupon.
    Coupon,
}

impl Basis {
    /// Its name in APIs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Offer => "offer",
            Self::Kept => "kept",
            Self::Coupon => "coupon",
        }
    }
}

/// What a buyer asks the price of.
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    /// The product.
    pub product: &'a str,
    /// What is bought.
    pub kind: Kind,
    /// The plan bought; for add-on seats, ignored (the current plan's tier counts).
    pub plan: &'a str,
    /// How many: seats or codes; 1 for plans and upgrades.
    pub quantity: i64,
    /// The currency, one of the sale's.
    pub currency: &'a str,
    /// The coupon the buyer typed, if any.
    pub coupon: Option<&'a str>,
}

/// Why something cannot be bought.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The product is not on sale.
    NotOnSale,
    /// The plan is not sold in the currency (or is a free trial).
    NotSold,
    /// The quantity is out of range: 1 for plans, 1 to [`MAX_CODES`] codes, seats up to the
    /// most an entitlement has.
    Quantity,
    /// Upgrades and add-on seats are bought by an account, signed in.
    SignIn,
    /// No time of a lower tier is left to upgrade from.
    NothingToUpgrade,
    /// Add-on seats need a running subscription whose tier sells them in the currency.
    NoSeats,
    /// A perpetual plan is sold as an upgrade only to the holder of a perpetual licence of a
    /// lower tier: a subscription gives no credit toward it.
    Perpetual,
    /// The coupon does not apply.
    Coupon(coupons::Refusal),
    /// Credits are bought by an account in its own currency (D32): the account's credits are
    /// in another one.
    Currency,
    /// An organization ([`crate::organizations`]) buys plans, upgrades and seats of products
    /// sold to organizations, not codes or credits.
    Organization,
}

impl Refusal {
    /// The code APIs answer with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotOnSale => "not_on_sale",
            Self::NotSold => "not_sold",
            Self::Quantity => "bad_quantity",
            Self::SignIn => "sign_in",
            Self::NothingToUpgrade => "nothing_to_upgrade",
            Self::NoSeats => "no_seats",
            Self::Perpetual => "perpetual",
            Self::Coupon(refusal) => refusal.as_str(),
            Self::Currency => "other_currency",
            Self::Organization => "not_for_organizations",
        }
    }
}

/// What an account pays now, and how that comes about. Prices are in minor units of
/// `currency`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// What is bought.
    pub kind: Kind,
    /// The product.
    pub product: String,
    /// The plan: bought, or for add-on seats the plan that runs.
    pub plan: String,
    /// The plan's tier.
    pub tier: String,
    /// The currency.
    pub currency: String,
    /// Seats or codes; 1 otherwise.
    pub quantity: i64,
    /// The list price of one (a plan, a code; the seats together).
    pub list: i64,
    /// The offer price of one, while the offer runs.
    pub offer: Option<i64>,
    /// The price the account kept, for plans and upgrades.
    pub kept: Option<i64>,
    /// The price of one with the coupon, if one was typed and applies.
    pub coupon_price: Option<i64>,
    /// The coupon typed, canonical, if it applies.
    pub coupon: Option<String>,
    /// Which price is taken.
    pub basis: Basis,
    /// The price of one taken: the lowest.
    pub price: i64,
    /// The price of all: `price` times the codes.
    pub subtotal: i64,
    /// The credit of an upgrade.
    pub credit: i64,
    /// What is paid: the subtotal less the credit, never below 0.
    pub amount: i64,
    /// An upgrade: the seconds of the new tier it gives.
    pub secs: Option<i64>,
    /// An upgrade: when the new tier's time ends; add-on seats: when they end.
    pub until: Option<i64>,
    /// An upgrade: the tier it replaces (of a perpetual upgrade, the licence's). Add-on seats:
    /// the extra seats and their end before, `<seats>@<until>`.
    pub replaces: Option<String>,
    /// A perpetual upgrade: the list price now of the plan of the licence it replaces, which
    /// `list` (the higher plan's list price less it, never below 0) takes off.
    pub licence_list: Option<i64>,
    /// A perpetual plan bought by an account that holds its licence: it renews the licence's
    /// update period, at the renewal price.
    pub renewal: bool,
    /// The plan is perpetual: a licence for good with its months of updates.
    pub perpetual: bool,
}

impl Quote {
    /// The quote is below the list price: an offer or kept price, which paying keeps. A
    /// perpetual upgrade keeps none: its price is a difference, not the plan's.
    pub fn keeps_price(&self) -> bool {
        matches!(self.basis, Basis::Offer | Basis::Kept)
            && matches!(self.kind, Kind::Plan | Kind::Upgrade)
            && self.licence_list.is_none()
    }

    /// What the coupon takes off, for its use.
    pub fn discount(&self) -> i64 {
        if self.basis == Basis::Coupon {
            (self.list - self.price) * self.quantity_priced()
        } else {
            0
        }
    }

    fn quantity_priced(&self) -> i64 {
        if self.kind == Kind::Codes {
            self.quantity
        } else {
            1
        }
    }
}

/// The lowest of the prices allowed, and which it is. On a tie the kept price wins, then the
/// offer, then the list price: a coupon is used (and used up) only when it is below them all.
pub fn lowest(
    list: i64,
    offer: Option<i64>,
    kept: Option<i64>,
    coupon: Option<i64>,
) -> (Basis, i64) {
    let mut best = (Basis::List, list);
    if let Some(price) = coupon
        && price < best.1
    {
        best = (Basis::Coupon, price.max(0));
    }
    for (basis, price) in [(Basis::Offer, offer), (Basis::Kept, kept)] {
        if let Some(price) = price
            && price <= best.1
        {
            best = (basis, price.max(0));
        }
    }
    best
}

/// The price per second of `tier` in `currency`: the list price and length of its plan that
/// costs least per second, if `sale` sells one.
pub fn tier_rate(product: &Product, sale: &Sale, tier: &str, currency: &str) -> Option<(i64, i64)> {
    product
        .plans
        .iter()
        .filter(|plan| plan.tier == tier && !plan.trial)
        .filter_map(|plan| {
            let price = sale.price(&plan.id, currency)?;
            let secs = plan.length().approx_secs();
            (secs > 0).then_some((price, secs))
        })
        .min_by(|a, b| {
            (i128::from(a.0) * i128::from(b.1)).cmp(&(i128::from(b.0) * i128::from(a.1)))
        })
}

/// Time of a lower tier an upgrade takes over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The grant.
    pub grant_id: i64,
    /// Its tier.
    pub tier: String,
    /// Its seconds left.
    pub left: i64,
    /// Its seconds on the time line ([`Grant::effective_secs`]).
    pub secs: i64,
    /// What was paid for it and kept (refunds taken off), and the currency: its order's
    /// amount and credit. `None` for free time.
    pub paid: Option<(i64, String)>,
}

/// The credit of `held` for an upgrade to `tier` paid in `currency`: what was paid for time
/// in that currency, in proportion to the time left, and the seconds of the new tier the
/// other time converts to.
pub fn credit(
    held: &[Held],
    product: &Product,
    sale: &Sale,
    tier: &str,
    currency: &str,
) -> (i64, i64) {
    let new_rate = tier_rate(product, sale, tier, currency);
    let mut credit = 0_i64;
    let mut converted = 0_i64;
    for held in held {
        let left = held.left.clamp(0, held.secs.max(0));
        if left == 0 {
            continue;
        }
        match &held.paid {
            Some((value, paid_in)) if paid_in == currency && held.secs > 0 => {
                let value = i128::from((*value).max(0));
                let share = value * i128::from(left) / i128::from(held.secs);
                credit += i64::try_from(share).unwrap_or(0);
            }
            _ => {
                let old_rate = tier_rate(product, sale, &held.tier, currency);
                let secs = match (old_rate, new_rate) {
                    (Some((old_price, old_secs)), Some((new_price, new_secs))) => {
                        let num = i128::from(left) * i128::from(old_price) * i128::from(new_secs);
                        let den = i128::from(old_secs) * i128::from(new_price);
                        i64::try_from(num / den.max(1)).unwrap_or(left).min(left)
                    }
                    _ => left,
                };
                converted += secs;
            }
        }
    }
    (credit, converted)
}

/// The seconds an upgrade's money buys: the plan's `plan_secs` in proportion to what the
/// money and the credit pay of `price` (the plan, when they pay all of it), and what they pay
/// beyond the price buys more at the `list` price, never at an offer's or a coupon's. A price
/// of 0 (a coupon of 100%) gives the plan and the credit's worth at the list price.
pub fn upgrade_secs(plan_secs: i64, list: i64, price: i64, amount: i64, credit: i64) -> i64 {
    let plan_secs = i128::from(plan_secs.max(0));
    let paid = i128::from(amount.max(0)) + i128::from(credit.max(0));
    let price = i128::from(price.max(0));
    let plan = if price > 0 {
        plan_secs * paid.min(price) / price
    } else {
        plan_secs
    };
    let beyond = (paid - price).max(0);
    let secs = plan + plan_secs * beyond / i128::from(list.max(1));
    i64::try_from(secs).unwrap_or(i64::MAX)
}

/// Days from `from` to `to`, a started day counting whole; 0 if `to` is not later.
fn days(from: i64, to: i64) -> i64 {
    if to <= from {
        0
    } else {
        (to - from + DAY - 1) / DAY
    }
}

/// The price of `add` add-on seats at `month` per seat and month (30 days), bought at `now`
/// to run until `until`, when `before` seats run until `before_until`: the new seats from now,
/// and the old ones from their end to `until`, to the day, rounded up.
pub fn seats_price(
    month: i64,
    now: i64,
    until: i64,
    before: i64,
    before_until: Option<i64>,
    add: i64,
) -> i64 {
    let full = days(now, until);
    let held = before_until.map_or(0, |end| days(now, end.min(until)));
    let seat_days =
        i128::from(before + add) * i128::from(full) - i128::from(before) * i128::from(held);
    let price = (i128::from(month) * seat_days + 29) / 30;
    i64::try_from(price.max(0)).unwrap_or(i64::MAX)
}

/// What `user_id` (none when signed out) pays now for `ask`, on a connection or inside a
/// transaction.
pub(crate) async fn quote_in(
    conn: &mut AnyConnection,
    products: &Products,
    user_id: Option<i64>,
    ask: &Ask<'_>,
    now: i64,
) -> Result<std::result::Result<Quote, Refusal>> {
    let Some((product, sale)) = products
        .find(ask.product)
        .and_then(|product| Some((product, product.sale.as_ref()?)))
    else {
        return Ok(Err(Refusal::NotOnSale));
    };
    if sale.price_list(ask.currency).is_none() {
        return Ok(Err(Refusal::NotSold));
    }
    if let Some(user_id) = user_id
        && crate::organizations::is_holder_in(conn, user_id).await?
        && (!product.organizations
            || ask.kind == Kind::Codes
            || product.plan(ask.plan).is_some_and(|plan| plan.credits))
    {
        return Ok(Err(Refusal::Organization));
    }
    if ask.kind == Kind::Seats {
        return seats_quote(conn, product, sale, user_id, ask, now).await;
    }
    let Some(plan) = product.plan(ask.plan).filter(|plan| !plan.trial) else {
        return Ok(Err(Refusal::NotSold));
    };
    let Some(list) = sale.price(&plan.id, ask.currency) else {
        return Ok(Err(Refusal::NotSold));
    };
    let quantity_ok = match ask.kind {
        Kind::Codes => (1..=MAX_CODES).contains(&ask.quantity),
        _ => ask.quantity == 1,
    };
    if !quantity_ok {
        return Ok(Err(Refusal::Quantity));
    }
    if ask.kind == Kind::Upgrade && user_id.is_none() {
        return Ok(Err(Refusal::SignIn));
    }
    // A perpetual plan is an upgrade from the licence of a lower tier, for the difference of
    // the two plans' list prices.
    let licence = match (ask.kind, user_id) {
        (Kind::Upgrade, Some(user_id)) if plan.is_perpetual() => {
            let rank = product.tier(&plan.tier).map_or(0, |tier| tier.rank);
            let Some(licence) = licence_upgrade_in(conn, product, user_id, rank, now).await? else {
                return Ok(Err(Refusal::Perpetual));
            };
            let Some(held_list) = sale.price(&licence.plan, ask.currency) else {
                return Ok(Err(Refusal::NotSold));
            };
            Some((licence, held_list))
        }
        _ => None,
    };
    let held_list = licence.as_ref().map(|(_, held_list)| *held_list);
    if plan.credits {
        // Credits are bought one at a time by an account, in its currency, at no kept price.
        let Some(user_id) = user_id else {
            return Ok(Err(Refusal::SignIn));
        };
        if ask.kind != Kind::Plan {
            return Ok(Err(Refusal::NotSold));
        }
        if let Some(account) = crate::credits::get_in(conn, user_id, &product.slug).await?
            && account.currency != ask.currency
        {
            return Ok(Err(Refusal::Currency));
        }
    }
    let renewal = match (ask.kind, user_id) {
        (Kind::Plan, Some(user_id)) if plan.is_perpetual() => {
            holds_licence_in(conn, user_id, &product.slug, &plan.tier).await?
        }
        _ => false,
    };
    let less_held = |price: i64| held_list.map_or(price, |held| (price - held).max(0));
    let list = match renewal {
        true => sale.renewal_price(&plan.id, ask.currency).unwrap_or(list),
        false => less_held(list),
    };
    let offer = sale
        .offer_price(&plan.id, ask.currency, now)
        .filter(|_| !renewal && !plan.credits)
        .map(less_held);
    let kept = match (ask.kind, user_id) {
        _ if renewal || plan.credits || held_list.is_some() => None,
        (Kind::Plan | Kind::Upgrade, Some(user_id)) => {
            sqlx::query_scalar(
                "SELECT amount FROM price_locks \
                 WHERE user_id = ? AND product = ? AND plan = ? AND currency = ?",
            )
            .bind(user_id)
            .bind(&product.slug)
            .bind(&plan.id)
            .bind(ask.currency)
            .fetch_optional(&mut *conn)
            .await?
        }
        _ => None,
    };
    let coupon = match ask.coupon.filter(|typed| !typed.trim().is_empty()) {
        None => None,
        Some(typed) => {
            let Some(coupon) = coupons::find_in(conn, product, typed).await? else {
                return Ok(Err(Refusal::Coupon(coupons::Refusal::Unknown)));
            };
            let usage = coupons::usage_in(conn, &product.slug, &coupon.code, user_id).await?;
            if let Err(refusal) =
                coupons::check(&coupon, usage, ask.kind, &plan.id, ask.currency, now)
            {
                return Ok(Err(Refusal::Coupon(refusal)));
            }
            Some(coupon)
        }
    };
    let coupon_price = coupon
        .as_ref()
        .map(|coupon: &Coupon| coupon.terms.price(list));
    let (basis, price) = lowest(list, offer, kept, coupon_price);
    let units = if ask.kind == Kind::Codes {
        ask.quantity
    } else {
        1
    };
    let subtotal = price * units;
    let mut quote = Quote {
        kind: ask.kind,
        product: product.slug.clone(),
        plan: plan.id.clone(),
        tier: plan.tier.clone(),
        currency: ask.currency.to_owned(),
        quantity: ask.quantity,
        list,
        offer,
        kept,
        coupon_price,
        coupon: coupon.map(|coupon| coupon.code),
        basis,
        price,
        subtotal,
        credit: 0,
        amount: subtotal,
        secs: None,
        until: None,
        replaces: None,
        licence_list: held_list,
        renewal,
        perpetual: plan.is_perpetual(),
    };
    if let Some((licence, _)) = licence {
        // The higher plan's update period, from where its tier's time starts.
        let secs = plan.length().end(licence.start) - licence.start;
        quote.secs = Some(secs);
        quote.until = Some(licence.start.saturating_add(secs));
        quote.replaces = Some(licence.tier);
    } else if ask.kind == Kind::Upgrade {
        let user_id = user_id.unwrap_or(0);
        let rank = product.tier(&plan.tier).map_or(0, |tier| tier.rank);
        let upgrade = upgrade_in(
            conn,
            product,
            sale,
            user_id,
            rank,
            &plan.tier,
            ask.currency,
            now,
        )
        .await?;
        if upgrade.held.is_empty() {
            return Ok(Err(Refusal::NothingToUpgrade));
        }
        quote.credit = upgrade.credit;
        quote.amount = (subtotal - upgrade.credit).max(0);
        let plan_secs = plan.length().end(now) - now;
        let secs =
            upgrade_secs(plan_secs, list, price, quote.amount, upgrade.credit) + upgrade.converted;
        quote.secs = Some(secs);
        quote.until = Some(upgrade.start.saturating_add(secs));
        quote.replaces = upgrade.replaces;
    }
    Ok(Ok(quote))
}

/// Whether account `user_id` holds a perpetual licence of `tier` of `product`
/// (`entitlements.perpetual_tier`).
pub(crate) async fn holds_licence_in(
    conn: &mut AnyConnection,
    user_id: i64,
    product: &str,
    tier: &str,
) -> Result<bool> {
    let held: Option<Option<crate::db::Text>> = sqlx::query_scalar(
        "SELECT perpetual_tier FROM entitlements WHERE user_id = ? AND product = ?",
    )
    .bind(user_id)
    .bind(product)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(held.flatten().is_some_and(|held| held.0 == tier))
}

/// An upgrade's take of the time line.
pub(crate) struct Upgrade {
    /// The lower-tier time it takes over, with its grants.
    pub held: Vec<Held>,
    /// The grants of `held` and their seconds left, to cut.
    pub cut: Vec<(Grant, i64)>,
    /// Its credit.
    pub credit: i64,
    /// The seconds of the new tier the other time converts to.
    pub converted: i64,
    /// Where the new tier's grant starts.
    pub start: i64,
    /// The tier with the most time left among `held`.
    pub replaces: Option<String>,
}

/// What an upgrade of `user_id` to `tier` (of rank `rank`) at `now` takes over.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn upgrade_in(
    conn: &mut AnyConnection,
    product: &Product,
    sale: &Sale,
    user_id: i64,
    rank: i64,
    tier: &str,
    currency: &str,
    now: i64,
) -> Result<Upgrade> {
    let grants = entitlements::grants_in(conn, user_id, &product.slug).await?;
    let buckets: Vec<Bucket> = grants.iter().map(Grant::bucket).collect();
    let (_, left) = timeline::left_at(&buckets, now);
    let start = entitlements::start_of(&grants, rank, now);
    // A perpetual licence's update time, renewals included, is never credited toward a
    // subscription: it runs on after the upgrade.
    let cut: Vec<(Grant, i64)> = grants
        .into_iter()
        .filter(|grant| grant.tier_rank < rank && !is_update_time(product, grant))
        .filter_map(|grant| {
            let secs = left.of(grant.id);
            (secs > 0).then_some((grant, secs))
        })
        .collect();
    let mut held = Vec::with_capacity(cut.len());
    for (grant, secs) in &cut {
        let paid = match grant.order_id {
            Some(order_id) => paid_value_in(conn, order_id).await?,
            None => None,
        };
        held.push(Held {
            grant_id: grant.id,
            tier: grant.tier.clone(),
            left: *secs,
            secs: grant.effective_secs(),
            paid,
        });
    }
    let (credit, converted) = credit(&held, product, sale, tier, currency);
    let replaces = held
        .iter()
        .max_by_key(|held| held.left)
        .map(|held| held.tier.clone());
    Ok(Upgrade {
        held,
        cut,
        credit,
        converted,
        start,
        replaces,
    })
}

/// Whether `grant` is update time of a perpetual licence: the grant that made a licence, or a
/// grant of a perpetual plan that renewed one.
fn is_update_time(product: &Product, grant: &Grant) -> bool {
    grant.perpetual
        || product
            .plan(&grant.plan)
            .is_some_and(|plan| plan.is_perpetual())
}

/// A perpetual upgrade's take (D44): the licence of a lower tier it replaces.
pub(crate) struct LicenceUpgrade {
    /// The licence's tier.
    pub tier: String,
    /// The licence's plan, whose list price the upgrade takes off.
    pub plan: String,
    /// The grants of the lower tiers' update time and their seconds left, to cut: the update
    /// period starts again with the higher plan's. The grant that made the licence is among
    /// them even with no time left, so that its order is refunded only after the upgrade.
    pub cut: Vec<(Grant, i64)>,
    /// Where the higher plan's update time starts.
    pub start: i64,
}

/// What an upgrade of `user_id` to a perpetual plan of a tier of rank `rank` at `now` takes
/// over: the perpetual licence the account holds, if its tier is lower; `None` otherwise.
pub(crate) async fn licence_upgrade_in(
    conn: &mut AnyConnection,
    product: &Product,
    user_id: i64,
    rank: i64,
    now: i64,
) -> Result<Option<LicenceUpgrade>> {
    let grants = entitlements::grants_in(conn, user_id, &product.slug).await?;
    let Some(licence) =
        entitlements::perpetual_licence(&grants).filter(|held| held.tier_rank < rank)
    else {
        return Ok(None);
    };
    let (tier, plan, licence_id) = (licence.tier.clone(), licence.plan.clone(), licence.id);
    let buckets: Vec<Bucket> = grants.iter().map(Grant::bucket).collect();
    let (_, left) = timeline::left_at(&buckets, now);
    let start = entitlements::start_of(&grants, rank, now);
    let cut = grants
        .into_iter()
        .filter(|grant| grant.tier_rank < rank && is_update_time(product, grant))
        .filter_map(|grant| {
            let secs = left.of(grant.id);
            let made_it = grant.id == licence_id && grant.cut_by.is_none();
            (secs > 0 || made_it).then_some((grant, secs))
        })
        .collect();
    Ok(Some(LicenceUpgrade {
        tier,
        plan,
        cut,
        start,
    }))
}

/// What was paid for the grant of order `order_id` and kept: its amount and credit less its
/// refunds, and its currency. `None` for an order that is not paid.
pub(crate) async fn paid_value_in(
    conn: &mut AnyConnection,
    order_id: i64,
) -> Result<Option<(i64, String)>> {
    let row: Option<(i64, i64, String, String)> =
        sqlx::query_as("SELECT amount, credit, currency, status FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((amount, credit, currency, status)) = row else {
        return Ok(None);
    };
    if status != "paid" {
        return Ok(None);
    }
    let refunded = crate::refunds::refunded_in(conn, order_id).await?;
    Ok(Some(((amount + credit - refunded).max(0), currency)))
}

async fn seats_quote(
    conn: &mut AnyConnection,
    product: &Product,
    sale: &Sale,
    user_id: Option<i64>,
    ask: &Ask<'_>,
    now: i64,
) -> Result<std::result::Result<Quote, Refusal>> {
    let Some(user_id) = user_id else {
        return Ok(Err(Refusal::SignIn));
    };
    if ask.coupon.is_some_and(|typed| !typed.trim().is_empty()) {
        return Ok(Err(Refusal::Coupon(coupons::Refusal::NotForKind)));
    }
    let Some(entitlement) =
        entitlements::get_in(conn, Some(product), user_id, &product.slug, now).await?
    else {
        return Ok(Err(Refusal::NoSeats));
    };
    if entitlement.paid_until <= now || entitlement.tier_until <= now {
        return Ok(Err(Refusal::NoSeats));
    }
    let Some(month) = sale.seat_price(&entitlement.tier, ask.currency) else {
        return Ok(Err(Refusal::NoSeats));
    };
    let before = entitlement.extra_seats;
    if ask.quantity < 1 || entitlement.base_seats + before + ask.quantity > MAX_SEATS {
        return Ok(Err(Refusal::Quantity));
    }
    let before_until = entitlement.extra_seats_until.filter(|until| *until > now);
    let until = before_until.map_or(entitlement.tier_until, |held| {
        held.max(entitlement.tier_until)
    });
    let list = seats_price(month, now, until, before, before_until, ask.quantity);
    Ok(Ok(Quote {
        kind: Kind::Seats,
        product: product.slug.clone(),
        plan: entitlement.plan.clone(),
        tier: entitlement.tier.clone(),
        currency: ask.currency.to_owned(),
        quantity: ask.quantity,
        list,
        offer: None,
        kept: None,
        coupon_price: None,
        coupon: None,
        basis: Basis::List,
        price: list,
        subtotal: list,
        credit: 0,
        amount: list,
        secs: None,
        until: Some(until),
        replaces: Some(format!("{before}@{}", before_until.unwrap_or(0))),
        licence_list: None,
        renewal: false,
        perpetual: false,
    }))
}

/// What `user_id` (none when signed out) pays now for `ask`.
pub async fn quote(
    pool: &Pool,
    products: &Products,
    user_id: Option<i64>,
    ask: &Ask<'_>,
    now: i64,
) -> Result<std::result::Result<Quote, Refusal>> {
    let mut conn = pool.acquire().await?;
    quote_in(&mut conn, products, user_id, ask, now).await
}

/// What `user_id` (none when signed out) pays now in `currency` for each plan of `product` its
/// sale sells in it, as plans for oneself, in the product's order of plans. A coupon that does
/// not apply to a plan leaves that plan at its price without it; the refusal of the first plan
/// it does not apply to is returned too.
pub async fn plans(
    pool: &Pool,
    products: &Products,
    product: &str,
    currency: &str,
    user_id: Option<i64>,
    coupon: Option<&str>,
    now: i64,
) -> Result<(Vec<Quote>, Option<coupons::Refusal>)> {
    let Some(config) = products.find(product) else {
        return Ok((Vec::new(), None));
    };
    let mut conn = pool.acquire().await?;
    let mut quotes = Vec::new();
    let mut refused = None;
    for plan in &config.plans {
        let mut ask = Ask {
            product,
            kind: Kind::Plan,
            plan: &plan.id,
            quantity: 1,
            currency,
            coupon,
        };
        match quote_in(&mut conn, products, user_id, &ask, now).await? {
            Ok(quote) => quotes.push(quote),
            Err(Refusal::Coupon(refusal)) => {
                refused.get_or_insert(refusal);
                ask.coupon = None;
                if let Ok(quote) = quote_in(&mut conn, products, user_id, &ask, now).await? {
                    quotes.push(quote);
                }
            }
            Err(_) => {}
        }
    }
    Ok((quotes, refused))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::products::Products;

    const NOW: i64 = 1_800_000_000;

    const MONTH: i64 = 2_629_746;

    fn products() -> Products {
        Products::from_toml(
            "[products.example-app]\nname = \"Example App\"\nclass = \"licence-only\"\n\
             [products.example-app.tiers.basic]\nrank = 1\n\
             [products.example-app.tiers.pro]\nrank = 2\nseats = 3\n\
             [products.example-app.plans.basic-month]\ntier = \"basic\"\nmonths = 1\n\
             [products.example-app.plans.pro-month]\ntier = \"pro\"\nmonths = 1\n\
             [products.example-app.plans.pro-year]\ntier = \"pro\"\nmonths = 12\n\
             [products.example-app.sale.prices.CNY]\nbasic-month = \"10\"\n\
             pro-month = \"30\"\npro-year = \"240\"\n",
        )
        .unwrap()
    }

    #[test]
    fn the_lowest_price_wins_and_ties_keep_the_coupon() {
        assert_eq!(lowest(2880, None, None, None), (Basis::List, 2880));
        assert_eq!(lowest(2880, Some(1880), None, None), (Basis::Offer, 1880));
        assert_eq!(
            lowest(2880, Some(1880), Some(1500), None),
            (Basis::Kept, 1500)
        );
        assert_eq!(
            lowest(2880, Some(1880), None, Some(1000)),
            (Basis::Coupon, 1000)
        );
        // Never combined, and a coupon no better than the offer is not used.
        assert_eq!(
            lowest(2880, Some(1880), None, Some(1880)),
            (Basis::Offer, 1880)
        );
        assert_eq!(
            lowest(2880, None, Some(1000), Some(1000)),
            (Basis::Kept, 1000)
        );
        assert_eq!(lowest(2880, None, None, Some(2880)), (Basis::List, 2880));
        assert_eq!(lowest(2880, None, None, Some(0)), (Basis::Coupon, 0));
    }

    #[test]
    fn credit_counts_paid_time_and_converts_the_rest() {
        let products = products();
        let product = products.find("example-app").unwrap();
        let sale = product.sale.as_ref().unwrap();
        // Basic costs a third of pro per second.
        assert_eq!(
            tier_rate(product, sale, "basic", "CNY"),
            Some((1000, MONTH))
        );
        // Pro's year is cheaper per second than its month.
        assert_eq!(
            tier_rate(product, sale, "pro", "CNY"),
            Some((24_000, 12 * MONTH))
        );
        let held = |left, paid: Option<(i64, &str)>| Held {
            grant_id: 1,
            tier: "basic".to_owned(),
            left,
            secs: 30 * DAY,
            paid: paid.map(|(value, currency)| (value, currency.to_owned())),
        };
        // Half a paid month left is half its price.
        assert_eq!(
            credit(
                &[held(15 * DAY, Some((1000, "CNY")))],
                product,
                sale,
                "pro",
                "CNY"
            ),
            (500, 0)
        );
        // Free time converts at the ratio of the prices per second, never above one to one.
        let (credit_, converted) = credit(&[held(30 * DAY, None)], product, sale, "pro", "CNY");
        assert_eq!(credit_, 0);
        let expected = 30 * DAY * 1000 * 12 * MONTH / (MONTH * 24_000);
        assert_eq!(converted, expected);
        // Time paid in another currency converts too.
        let (credit_, converted) = credit(
            &[held(30 * DAY, Some((500, "USD")))],
            product,
            sale,
            "pro",
            "CNY",
        );
        assert_eq!((credit_, converted), (0, expected));
    }

    #[test]
    fn upgrades_buy_time_in_proportion() {
        // Credit pays part of the price.
        assert_eq!(upgrade_secs(1000, 3000, 3000, 2000, 1000), 1000);
        // Credit beyond the price buys more.
        assert_eq!(upgrade_secs(1000, 3000, 3000, 0, 4500), 1500);
        // A coupon of 100%: the plan, and the credit at the list price.
        assert_eq!(upgrade_secs(1000, 3000, 0, 0, 1500), 1500);
        // A coupon of 50%: credit up to the price covers the plan, the rest buys time at the
        // list price, not at the coupon's.
        assert_eq!(upgrade_secs(1000, 3000, 1500, 0, 4500), 2000);
        assert_eq!(upgrade_secs(1000, 3000, 1500, 500, 1000), 1000);
    }

    #[test]
    fn seats_cost_by_the_day() {
        // One seat for 30 days at 3.00 a month.
        assert_eq!(seats_price(300, NOW, NOW + 30 * DAY, 0, None, 1), 300);
        // A started day counts whole, and the price is rounded up.
        assert_eq!(seats_price(300, NOW, NOW + 1, 0, None, 1), 10);
        assert_eq!(seats_price(100, NOW, NOW + DAY, 0, None, 1), 4);
        // Seats held until day 10 are lengthened to day 30.
        assert_eq!(
            seats_price(300, NOW, NOW + 30 * DAY, 2, Some(NOW + 10 * DAY), 1),
            300 + 2 * 200
        );
    }
}
