//! Entitlements, their grants, and the licences devices hold (`docs/account-api.md`).
//!
//! - **An entitlement** says that an account may use a product's paid features of a tier
//!   until `paid_until`. It is generic: any product of the configuration ([`crate::products`])
//!   can have one.
//! - **A grant** adds a plan of the product ([`crate::products::Plan`]): a bucket of time of
//!   the plan's tier, calendar months ([`add_months`]) or days long. Grants are kept,
//!   append-only, with where they came from ([`Source`]) and who made them; each writes the
//!   audit record `entitlement.granted`.
//! - **The time line** ([`crate::timeline`]) is laid out from the grants: the highest tier with
//!   time left runs first, and grants of one tier run in the order they were made. A grant of
//!   the tier that runs extends it; a grant of a lower tier starts when the higher tier's time
//!   ends (a downgrade at the end of the period); a grant of a higher tier starts at once, and
//!   the time it interrupts resumes after it. An upgrade order instead consumes the lower tiers'
//!   time as its credit ([`cut_in`], [`crate::quotes`]). The layout is kept in
//!   `entitlement_periods` and rewritten whenever a grant is made, cut or revoked
//!   ([`relayout_in`]); the entitlement's tier and plan at a moment are those of the period
//!   around it, and `paid_until` is the end of the last period.
//! - **Perpetual licences** (template T2, a plan of `kind = "perpetual"`): the first grant of
//!   such a plan makes a licence of its tier (`entitlement_grants.perpetual`, kept on the
//!   entitlement as `perpetual_tier`); its time on the time line is the licence's update
//!   period, and later grants of the plan (renewals) add update time like any grant. The
//!   entitlement never lapses ([`Entitlement::is_active`]): when no time of the licence's tier
//!   or a higher one runs, its tier and plan are the licence's. Its update period
//!   ([`Entitlement::updates_until`]) ends with the last time of its tier or a higher one, which
//!   is `paid_until` unless time of a lower tier runs after it: a subscription of a lower tier
//!   gives no update time (D44). A full refund of the grant that made the licence takes it
//!   back.
//! - **Seats.** An entitlement has the base seats of the tier that runs (an admin may set them;
//!   they count while that tier runs, [`set_seats`]) and the add-on seats bought for the rest
//!   of a period ([`crate::quotes`], until `extra_seats_until`). At most [`MAX_SEATS`] in all.
//! - **A licence** is a token signed with the server's licence key ([`crate::licence`]) that a
//!   device of the account checks offline. [`issue`] gives one to a device of an active
//!   entitlement: it renews the token of a device that holds a seat, and seats a device
//!   without one while fewer than its seats hold an unexpired token. A token expires no later
//!   than the end of its tier's run, so that devices learn of a downgrade. Seating writes
//!   `licence.issued`; a renewal writes nothing. Counting and seating happen in one write
//!   transaction ([`db::begin_immediate`]), so two devices never take the last seat together.
//!   A perpetual licence's token expires after the token lifetime only, and carries
//!   `perpetual` and `updates_until`.
//! - **Seats of organizations** ([`crate::organizations`]): a member with a seat of an
//!   organization's entitlement uses it as if it held it ([`effective_in`]): its devices get
//!   the organization's tier, plan and end (at most the product's `member_devices` of them), and
//!   its tokens name the member's own account. A member that holds an entitlement of the same
//!   product itself uses whichever is better at the moment: the higher tier, at equal tiers the
//!   one that runs longer. The seat makes the member an entitlement row without time
//!   ([`ensure_in`], `paid_until` 0), for its account ID and its licences; [`get`] and [`list`]
//!   leave such a row out.
//! - **Releasing.** Signing a device out, revoking it, or moving it to another product deletes
//!   its licence row ([`release_in`]), which frees its seat at once. The token it holds stays
//!   valid until it expires: tokens are checked offline, so the token lifetime bounds how long
//!   a removed device stays licensed.

use std::{collections::HashMap, net::IpAddr};

use gono_protocol::connect::DeviceId;
use serde_json::json;
use sqlx::{AnyConnection, FromRow};

use crate::{
    audit::{self, Actor, Record},
    config::LicenceConfig,
    db::{self, Flag, Pool, Text, Tx},
    devices::{self, Device},
    error::{Error, Result},
    events::{self, Event},
    hooks::{self, Adjust},
    licence::{self, Licence, LicenceKey},
    products::{Plan, Product, Products},
    services::Services,
    timeline::{self, Bucket, Period},
};

/// Seats of a new entitlement when neither its tier nor its product sets them: devices that may
/// hold a licence at once.
pub const DEFAULT_SEATS: i64 = 5;

/// The most seats an entitlement may have, add-on seats included (the cap of a licence-only
/// product's devices).
pub const MAX_SEATS: i64 = 50;

/// Where a grant came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// An admin, in the admin UI or with the command line.
    Admin,
    /// A redeemed activation code.
    Code,
    /// A paid order.
    Order,
    /// A free trial ([`crate::trials`]).
    Trial,
    /// The product's plugin: `commerce.grant`, or text `redeem-foreign` accepted (D10).
    Plugin,
}

impl Source {
    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Code => "code",
            Self::Order => "order",
            Self::Trial => "trial",
            Self::Plugin => "plugin",
        }
    }
}

/// An account's entitlement to a product, as it stands at a moment (the `now` it was read at).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entitlement {
    /// The account.
    pub user_id: i64,
    /// The product.
    pub product: String,
    /// The opaque ID licence tokens name the account by (`a_` and 16 characters).
    pub account_ref: String,
    /// The plan of the period that runs; of the last one that ran once lapsed.
    pub plan: String,
    /// That period's tier.
    pub tier: String,
    /// Paid up until then, UNIX seconds: the end of the last period.
    pub paid_until: i64,
    /// When the run of `tier` ends: `paid_until`, unless another tier follows (`next_tier`).
    pub tier_until: i64,
    /// The tier that follows `tier` at `tier_until`, if another one does.
    pub next_tier: Option<String>,
    /// The period that runs is a free trial's.
    pub trial: bool,
    /// Devices that may hold a licence at once: `base_seats` and `extra_seats`.
    pub seats: i64,
    /// The seats of the tier (or what an admin set for it).
    pub base_seats: i64,
    /// Add-on seats that run (bought for the rest of a period); 0 once they ended.
    pub extra_seats: i64,
    /// Until when the add-on seats run, if any were bought.
    pub extra_seats_until: Option<i64>,
    /// When the first grant made it.
    pub created_at: i64,
    /// When it last changed.
    pub updated_at: i64,
    /// It holds a perpetual licence (template T2): it never lapses, and while no time of a
    /// higher tier runs, its tier and plan are the licence's.
    pub perpetual: bool,
    /// Of a perpetual licence: the end of its update period, before which the product's
    /// releases are covered: the end of the last time of its tier or a higher one, which is
    /// `paid_until` unless time of a lower tier (a subscription) runs after it.
    pub updates_until: Option<i64>,
    /// Of a perpetual licence: its own tier, which `tier` names only while no time of that tier
    /// or a higher one runs (such as a higher tier's trial).
    pub licence_tier: Option<String>,
    /// The services of the server it grants now (template T3): those of the tier whose period
    /// runs and of the product ([`crate::service_grants`]); none while no period runs.
    pub services: Services,
}

impl Entitlement {
    /// Whether it entitles the account at `now`, `grace` seconds after `paid_until` included;
    /// always for a perpetual licence.
    pub fn is_active(&self, now: i64, grace: i64) -> bool {
        self.perpetual || now < self.paid_until.saturating_add(grace)
    }

    /// Whether a period of its time line runs at `now` (`paid_until` has not passed): what
    /// service grants and quotas follow, a perpetual licence's update period included.
    pub fn runs(&self, now: i64) -> bool {
        now < self.paid_until
    }

    /// When the update period of its perpetual licence ends: [`Self::updates_until`], or
    /// `paid_until` without a licence.
    pub fn updates_end(&self) -> i64 {
        self.updates_until.unwrap_or(self.paid_until)
    }
}

#[derive(Debug, Clone, FromRow)]
struct EntitlementRow {
    user_id: i64,
    product: String,
    account_ref: String,
    plan: String,
    tier: String,
    paid_until: i64,
    seats: i64,
    seats_tier: String,
    extra_seats: i64,
    extra_seats_until: Option<i64>,
    created_at: i64,
    updated_at: i64,
    perpetual_tier: Option<String>,
    perpetual_plan: Option<String>,
}

const ENTITLEMENT_COLUMNS: &str = "user_id, product, account_ref, plan, tier, paid_until, seats, \
     seats_tier, extra_seats, extra_seats_until, created_at, updated_at, perpetual_tier, \
     perpetual_plan";

impl EntitlementRow {
    /// Whether it is the row a seat of an organization made ([`ensure_in`]): no time was ever
    /// laid out on it.
    fn is_seat_row(&self, periods: &[Period]) -> bool {
        self.paid_until == 0 && periods.is_empty()
    }

    /// The entitlement at `now`, laid out as `periods`; `product` gives the seats of tiers.
    fn resolve(self, periods: &[Period], product: Option<&Product>, now: i64) -> Entitlement {
        let paid_until = timeline::end(periods).unwrap_or(self.paid_until);
        let current = timeline::period_at(periods, now);
        let shown = current.or_else(|| {
            periods
                .iter()
                .rev()
                .find(|period| period.starts_at <= now)
                .or(periods.first())
        });
        let (mut plan, mut tier) = shown.map_or((self.plan.clone(), self.tier.clone()), |period| {
            (period.plan.clone(), period.tier.clone())
        });
        let mut tier_until = timeline::tier_until(periods, now).unwrap_or(paid_until);
        let mut next_tier = timeline::next_tier(periods, now).map(str::to_owned);
        let mut trial = current.is_some_and(|period| period.source == Source::Trial.as_str());
        let services = match (product, current) {
            (Some(product), Some(period)) => {
                crate::service_grants::granted_by(product, &period.tier)
            }
            _ => Services::NONE,
        };
        let licence = self.perpetual_tier.clone().zip(self.perpetual_plan.clone());
        let rank = |tier: &str| {
            product
                .and_then(|product| product.tier(tier))
                .map_or(0, |tier| tier.rank)
        };
        // The licence's updates run while time of its tier or a higher one does: renewals of
        // the updates and subscriptions of such a tier, not time of a lower tier (D44: a
        // subscription gives nothing toward a perpetual plan), which runs after them.
        let updates_until = licence.as_ref().map(|(licence_tier, _)| {
            let floor = rank(licence_tier);
            periods
                .iter()
                .filter(|period| rank(&period.tier) >= floor)
                .map(|period| period.ends_at)
                .max()
                .unwrap_or(paid_until)
        });
        if let Some((licence_tier, licence_plan)) = &licence {
            if current.is_none_or(|period| rank(&period.tier) < rank(licence_tier)) {
                // No time of the licence's tier or a higher one runs: the licence holds.
                plan.clone_from(licence_plan);
                tier.clone_from(licence_tier);
                tier_until = paid_until;
                next_tier = None;
                trial = false;
            } else if next_tier.is_none() && tier != *licence_tier {
                // A higher tier runs until its time ends; the licence's tier follows.
                next_tier = Some(licence_tier.clone());
            }
        }
        let base_seats = if tier == self.seats_tier {
            self.seats
        } else {
            product.map_or(self.seats, |product| product.seats_of(&tier))
        };
        let extra_seats = match self.extra_seats_until {
            Some(until) if until > now => self.extra_seats,
            _ => 0,
        };
        Entitlement {
            user_id: self.user_id,
            product: self.product,
            account_ref: self.account_ref,
            plan,
            tier_until,
            next_tier,
            trial,
            tier,
            paid_until,
            seats: (base_seats + extra_seats).min(MAX_SEATS),
            base_seats,
            extra_seats,
            extra_seats_until: self.extra_seats_until,
            created_at: self.created_at,
            updated_at: self.updated_at,
            perpetual: licence.is_some(),
            updates_until,
            licence_tier: licence.map(|(licence_tier, _)| licence_tier),
            services,
        }
    }
}

#[derive(FromRow)]
struct PeriodRow {
    grant_id: i64,
    tier: String,
    plan: String,
    source: String,
    starts_at: i64,
    ends_at: i64,
}

impl From<PeriodRow> for Period {
    fn from(row: PeriodRow) -> Self {
        Self {
            grant_id: row.grant_id,
            tier: row.tier,
            plan: row.plan,
            source: row.source,
            starts_at: row.starts_at,
            ends_at: row.ends_at,
        }
    }
}

/// The time line of the entitlement of `user_id` to `product`, oldest period first.
pub(crate) async fn periods_in(
    conn: &mut AnyConnection,
    user_id: i64,
    product: &str,
) -> Result<Vec<Period>> {
    let rows: Vec<PeriodRow> = sqlx::query_as(
        "SELECT grant_id, tier, plan, source, starts_at, ends_at FROM entitlement_periods \
         WHERE user_id = ? AND product = ? ORDER BY starts_at",
    )
    .bind(user_id)
    .bind(product)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(Period::from).collect())
}

/// The entitlement of `user_id` to the product `slug` at `now` inside a transaction or on a
/// connection; `product` is its configuration, if it has one (for the seats of its tiers).
pub(crate) async fn get_in(
    conn: &mut AnyConnection,
    product: Option<&Product>,
    user_id: i64,
    slug: &str,
    now: i64,
) -> Result<Option<Entitlement>> {
    let row: Option<EntitlementRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? AND product = ?"
    )))
    .bind(user_id)
    .bind(slug)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let periods = periods_in(conn, user_id, slug).await?;
    if row.is_seat_row(&periods) {
        return Ok(None);
    }
    Ok(Some(row.resolve(&periods, product, now)))
}

/// The entitlement of `user_id` to `product` as it stands at `now`, lapsed or not.
pub async fn get(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    now: i64,
) -> Result<Option<Entitlement>> {
    let mut conn = pool.acquire().await?;
    get_in(&mut conn, products.find(product), user_id, product, now).await
}

/// Makes account `user_id` an entitlement row of `product` inside `tx` if it has none, for a
/// seat of an organization whose entitlement is `of`: no time (`paid_until` 0, which [`get`]
/// leaves out), its own account ID for its tokens, and room for its licences.
pub(crate) async fn ensure_in(
    tx: &mut Tx,
    product: &Product,
    user_id: i64,
    of: &Entitlement,
    now: i64,
) -> Result<()> {
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM entitlements WHERE user_id = ? AND product = ?")
            .bind(user_id)
            .bind(&product.slug)
            .fetch_optional(&mut **tx)
            .await?;
    if exists.is_none() {
        sqlx::query(
            "INSERT INTO entitlements (user_id, product, account_ref, plan, tier, paid_until, \
             seats, seats_tier, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?, ?)",
        )
        .bind(user_id)
        .bind(&product.slug)
        .bind(licence::random_id("a_"))
        .bind(&of.plan)
        .bind(&of.tier)
        .bind(product.seats_of(&of.tier))
        .bind(&of.tier)
        .bind(now)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Where the entitlement an account uses comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Via {
    /// It holds it.
    Own,
    /// A seat of an organization's entitlement ([`crate::organizations`]).
    Seat {
        /// The organization.
        organization: i64,
        /// Its name.
        name: String,
    },
}

/// The entitlement an account uses for a product at a moment ([`effective_in`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
    /// Its own, or the organization's as the member sees it: the member's account and account
    /// ID, and as many seats (devices) as the product gives a member (`member_devices`).
    pub entitlement: Entitlement,
    /// Where it comes from.
    pub via: Via,
}

/// The entitlement account `user_id` uses for the product `slug` at `now`, lapsed or not: its
/// own, or the one of its organization's whose seat it holds ([`crate::organizations`]),
/// whichever is better: active (`grace` seconds after its end included) before lapsed, then the
/// higher tier, then the later end (a perpetual licence never ends); its own on a tie.
pub(crate) async fn effective_in(
    conn: &mut AnyConnection,
    products: &Products,
    user_id: i64,
    slug: &str,
    grace: i64,
    now: i64,
) -> Result<Option<Effective>> {
    let product = products.find(slug);
    let own = get_in(conn, product, user_id, slug, now).await?;
    let seat = match product.filter(|product| product.organizations) {
        Some(_) => crate::organizations::seat_in(conn, user_id, slug).await?,
        None => None,
    };
    let held = match seat {
        Some(seat) => get_in(conn, product, seat.holder_id, slug, now)
            .await?
            .map(|held| (seat, held)),
        None => None,
    };
    let Some((seat, held)) = held else {
        return Ok(own.map(|entitlement| Effective {
            entitlement,
            via: Via::Own,
        }));
    };
    let score = |entitlement: &Entitlement| {
        let active = entitlement.is_active(now, grace);
        let rank = product
            .and_then(|product| product.tier(&entitlement.tier))
            .map_or(0, |tier| tier.rank);
        let until = if entitlement.perpetual {
            i64::MAX
        } else {
            entitlement.paid_until
        };
        (active, rank, until)
    };
    if let Some(own) = own
        && score(&own) >= score(&held)
    {
        return Ok(Some(Effective {
            entitlement: own,
            via: Via::Own,
        }));
    }
    let account_ref: Option<Text> = sqlx::query_scalar(
        "SELECT account_ref FROM entitlements WHERE user_id = ? AND product = ?",
    )
    .bind(user_id)
    .bind(slug)
    .fetch_optional(&mut *conn)
    .await?;
    let devices = product.map_or(DEFAULT_SEATS, |product| product.member_devices);
    Ok(Some(Effective {
        entitlement: Entitlement {
            user_id,
            account_ref: account_ref.map_or(held.account_ref, |text| text.0),
            seats: devices,
            base_seats: devices,
            extra_seats: 0,
            extra_seats_until: None,
            ..held
        },
        via: Via::Seat {
            organization: seat.org_id,
            name: seat.org_name,
        },
    }))
}

/// [`effective_in`] on a connection of `pool`.
pub async fn effective(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    slug: &str,
    grace: i64,
    now: i64,
) -> Result<Option<Effective>> {
    let mut conn = pool.acquire().await?;
    effective_in(&mut conn, products, user_id, slug, grace, now).await
}

/// The time line of the entitlement of `user_id` to `product`: which grant, tier and plan runs
/// when, oldest first. Empty without an entitlement.
pub async fn periods(pool: &Pool, user_id: i64, product: &str) -> Result<Vec<Period>> {
    let mut conn = pool.acquire().await?;
    periods_in(&mut conn, user_id, product).await
}

/// The entitlements of `user_id` as they stand at `now`, by product.
pub async fn list(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    now: i64,
) -> Result<Vec<Entitlement>> {
    let rows: Vec<EntitlementRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? ORDER BY product"
    )))
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let periods: Vec<(String, PeriodRow)> = {
        #[derive(FromRow)]
        struct Row {
            product: String,
            #[sqlx(flatten)]
            period: PeriodRow,
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT product, grant_id, tier, plan, source, starts_at, ends_at \
             FROM entitlement_periods WHERE user_id = ? ORDER BY product, starts_at",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await?;
        rows.into_iter()
            .map(|row| (row.product, row.period))
            .collect()
    };
    let mut by_product: HashMap<String, Vec<Period>> = HashMap::new();
    for (product, period) in periods {
        by_product.entry(product).or_default().push(period.into());
    }
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let periods = by_product.remove(&row.product).unwrap_or_default();
            if row.is_seat_row(&periods) {
                return None;
            }
            let product = products.find(&row.product);
            Some(row.resolve(&periods, product, now))
        })
        .collect())
}

/// A grant, as kept.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Grant {
    /// Row id; later grants have larger ids.
    pub id: i64,
    /// The plan, by its ID.
    pub plan: String,
    /// The plan's tier when it was granted.
    pub tier: String,
    /// That tier's rank then: the layout's order.
    pub tier_rank: i64,
    /// Where its time starts on the time line, or started when it was laid out last.
    pub starts_at: i64,
    /// Where its time ends.
    pub ends_at: i64,
    /// Its length in seconds.
    pub secs: i64,
    /// The seconds partial refunds took off it.
    pub shrunk_secs: i64,
    /// What an upgrade left of it (the part used before), if one cut it.
    pub cut_secs: Option<i64>,
    /// The upgrade order that cut it.
    pub cut_by: Option<i64>,
    /// When a full refund took it back, if one did.
    pub revoked_at: Option<i64>,
    /// That refund.
    pub revoked_by: Option<i64>,
    /// The order it came from, for a grant of an order.
    pub order_id: Option<i64>,
    /// Where it came from ([`Source::as_str`]).
    pub source: String,
    /// What it came from: a code batch, an order; empty for an admin's grant.
    pub source_ref: String,
    /// Who made it ([`Actor::as_str`]).
    pub actor: String,
    /// When it was made.
    pub granted_at: i64,
    /// It made a perpetual licence ([`crate::products::PlanKind::Perpetual`]): a grant of a
    /// perpetual plan to an account without the licence of its tier. Its time is the licence's
    /// update period; a grant that renews the licence adds update time and is not one.
    #[sqlx(try_from = "Flag")]
    pub perpetual: bool,
}

impl Grant {
    /// The seconds it holds on the time line: none once revoked; its length less what refunds
    /// took off; no more than an upgrade left of it.
    pub fn effective_secs(&self) -> i64 {
        if self.revoked_at.is_some() {
            return 0;
        }
        let secs = (self.secs - self.shrunk_secs).max(0);
        self.cut_secs.map_or(secs, |cut| secs.min(cut))
    }

    /// The grant as the layout sees it.
    pub fn bucket(&self) -> Bucket {
        Bucket {
            grant_id: self.id,
            granted_at: self.granted_at,
            rank: self.tier_rank,
            secs: self.effective_secs(),
            tier: self.tier.clone(),
            plan: self.plan.clone(),
            source: self.source.clone(),
        }
    }
}

const GRANT_COLUMNS: &str = "id, plan, tier, tier_rank, starts_at, ends_at, secs, shrunk_secs, \
     cut_secs, cut_by, revoked_at, revoked_by, order_id, source, source_ref, actor, granted_at, \
     perpetual";

/// The grants of `user_id` for `product` inside a transaction, oldest first.
pub(crate) async fn grants_in(
    conn: &mut AnyConnection,
    user_id: i64,
    product: &str,
) -> Result<Vec<Grant>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {GRANT_COLUMNS} FROM entitlement_grants WHERE user_id = ? AND product = ? \
         ORDER BY id"
    )))
    .bind(user_id)
    .bind(product)
    .fetch_all(&mut *conn)
    .await?)
}

/// The grants of `user_id` for `product`, latest first.
pub async fn grants(pool: &Pool, user_id: i64, product: &str) -> Result<Vec<Grant>> {
    let mut conn = pool.acquire().await?;
    let mut grants = grants_in(&mut conn, user_id, product).await?;
    grants.reverse();
    Ok(grants)
}

/// A grant to make.
#[derive(Debug, Clone)]
pub struct NewGrant<'a> {
    /// The product.
    pub product: &'a Product,
    /// The plan of the product it adds.
    pub plan: &'a Plan,
    /// Where it comes from.
    pub source: Source,
    /// What it comes from (at most 255 bytes); empty for an admin's grant.
    pub source_ref: &'a str,
    /// The order it comes from, for a grant of an order.
    pub order_id: Option<i64>,
    /// Its length in seconds; `None` for the plan's length from where it starts on the time
    /// line (calendar months count from there).
    pub secs: Option<i64>,
    /// Who makes it.
    pub actor: Actor,
    /// Where the request came from, for the audit record.
    pub client_ip: Option<IpAddr>,
    /// What the product's plugin made of it (`adjust-grant`, [`hooks::adjust`]): its length
    /// replaces the plan's (unless `secs` is set), its seats and note are taken.
    pub adjust: Option<&'a Adjust>,
}

impl<'a> NewGrant<'a> {
    /// A grant of `plan` of `product` of its plan's length.
    pub fn of(product: &'a Product, plan: &'a Plan, source: Source, actor: Actor) -> Self {
        Self {
            product,
            plan,
            source,
            source_ref: "",
            order_id: None,
            secs: None,
            actor,
            client_ip: None,
            adjust: None,
        }
    }
}

/// Grants `new` to `user_id` in a write transaction of its own: the entitlement afterwards and
/// the grant. See [`grant_in`]. Unless `new` carries an adjustment already, the product's
/// plugin is asked first (`adjust-grant`), outside the transaction.
pub async fn grant(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    new: &NewGrant<'_>,
    now: i64,
) -> Result<(Entitlement, Grant)> {
    let adjusted = match new.adjust {
        Some(_) => None,
        None => adjust_for(pool, products, user_id, new, now).await?,
    };
    let new = NewGrant {
        adjust: new.adjust.or(adjusted.as_ref()),
        ..new.clone()
    };
    let mut tx = db::begin_immediate(pool).await?;
    let granted = grant_in(&mut tx, user_id, &new, now).await?;
    tx.commit().await?;
    Ok(granted)
}

/// [`grant`] once per reference (`commerce.grant` of a product's plugin): when `user_id`
/// already has a grant of `new`'s product from `new`'s source with its `source_ref` (revoked or
/// not), grants nothing and returns the entitlement as it stands, with no grant. The check runs
/// inside the write transaction, so two calls at once grant once. An empty `source_ref` grants
/// every time.
pub async fn grant_once(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    new: &NewGrant<'_>,
    now: i64,
) -> Result<(Entitlement, Option<Grant>)> {
    if new.source_ref.is_empty() {
        let (entitlement, grant) = grant(pool, products, user_id, new, now).await?;
        return Ok((entitlement, Some(grant)));
    }
    // A repeated call is answered without asking the plugin to adjust a grant it never gets.
    {
        let mut conn = pool.acquire().await?;
        if let Some(before) = granted_before_in(&mut conn, user_id, new, now).await? {
            return Ok((before, None));
        }
    }
    let adjusted = match new.adjust {
        Some(_) => None,
        None => adjust_for(pool, products, user_id, new, now).await?,
    };
    let new = NewGrant {
        adjust: new.adjust.or(adjusted.as_ref()),
        ..new.clone()
    };
    let mut tx = db::begin_immediate(pool).await?;
    if let Some(before) = granted_before_in(&mut tx, user_id, &new, now).await? {
        tx.commit().await?;
        return Ok((before, None));
    }
    let (entitlement, grant) = grant_in(&mut tx, user_id, &new, now).await?;
    tx.commit().await?;
    Ok((entitlement, Some(grant)))
}

/// The entitlement of `user_id` to `new`'s product when it already has a grant from `new`'s
/// source with its `source_ref`.
async fn granted_before_in(
    conn: &mut AnyConnection,
    user_id: i64,
    new: &NewGrant<'_>,
    now: i64,
) -> Result<Option<Entitlement>> {
    let before: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM entitlement_grants \
         WHERE user_id = ? AND product = ? AND source = ? AND source_ref = ? LIMIT 1",
    )
    .bind(user_id)
    .bind(&new.product.slug)
    .bind(new.source.as_str())
    .bind(new.source_ref)
    .fetch_optional(&mut *conn)
    .await?;
    if before.is_none() {
        return Ok(None);
    }
    get_in(conn, Some(new.product), user_id, &new.product.slug, now).await
}

/// What the plugin of `new`'s product makes of `new` for `user_id` (`adjust-grant`), if it
/// exports the hook. Ask it outside any write transaction.
pub async fn adjust_for(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    new: &NewGrant<'_>,
    now: i64,
) -> Result<Option<Adjust>> {
    if !products.hooks().exports(&new.product.slug).adjust_grant {
        return Ok(None);
    }
    let draft = hooks::draft(
        pool,
        products,
        new.product,
        new.plan,
        user_id,
        new.source,
        new.source_ref,
        now,
    )
    .await?;
    hooks::adjust(products, &new.product.slug, &draft).await
}

/// Where a new bucket of rank `rank` starts on the time line of `grants` at `now`: after the
/// time left at `now` in the buckets of that rank or higher, which run before it.
pub(crate) fn start_of(grants: &[Grant], rank: i64, now: i64) -> i64 {
    let buckets: Vec<Bucket> = grants.iter().map(Grant::bucket).collect();
    let (_, left) = timeline::left_at(&buckets, now);
    let ahead: i64 = buckets
        .iter()
        .filter(|bucket| bucket.rank >= rank)
        .map(|bucket| left.of(bucket.grant_id))
        .sum();
    now.saturating_add(ahead)
}

/// When a grant of `plan` of `product` given to `user_id` at `now` would start: after the time
/// its tier and the tiers above it have left ([`start_of`]).
pub async fn start_for(
    pool: &Pool,
    user_id: i64,
    product: &Product,
    plan: &Plan,
    now: i64,
) -> Result<i64> {
    let rank = product.tier(&plan.tier).map_or(0, |tier| tier.rank);
    let mut conn = pool.acquire().await?;
    let grants = grants_in(&mut conn, user_id, &product.slug).await?;
    Ok(start_of(&grants, rank, now))
}

/// Grants `new` to `user_id` inside `tx`: a bucket of the plan's tier, as long as the plan from
/// where it starts on the time line ([`start_of`]) unless `new.secs` says otherwise, laid out
/// with the others ([`relayout_in`]). The entitlement is made with the seats of the tier
/// ([`Product::seats_of`]) if the account had none. Writes `entitlement.granted`.
pub async fn grant_in(
    tx: &mut Tx,
    user_id: i64,
    new: &NewGrant<'_>,
    now: i64,
) -> Result<(Entitlement, Grant)> {
    let Some(tier) = new
        .product
        .plan(&new.plan.id)
        .and_then(|plan| new.product.tier(&plan.tier))
    else {
        return Err(Error::InvalidEntitlement(
            "the plan is not one of the product's",
        ));
    };
    if new.source_ref.len() > 255 {
        return Err(Error::InvalidEntitlement(
            "the source reference is too long",
        ));
    }
    let slug = new.product.slug.as_str();
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM entitlements WHERE user_id = ? AND product = ?")
            .bind(user_id)
            .bind(slug)
            .fetch_optional(&mut **tx)
            .await?;
    if exists.is_none() {
        sqlx::query(
            "INSERT INTO entitlements (user_id, product, account_ref, plan, tier, paid_until, \
             seats, seats_tier, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(user_id)
        .bind(slug)
        .bind(licence::random_id("a_"))
        .bind(&new.plan.id)
        .bind(&tier.id)
        .bind(now)
        .bind(new.product.seats_of(&tier.id))
        .bind(&tier.id)
        .bind(now)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    // A perpetual plan makes a licence of its tier, or renews the one the account holds: then
    // its grant only adds update time.
    let licence = new.plan.is_perpetual()
        && !crate::quotes::holds_licence_in(tx, user_id, slug, &tier.id).await?;
    let existing = grants_in(tx, user_id, slug).await?;
    let starts_at = start_of(&existing, tier.rank, now);
    let secs = new
        .secs
        .unwrap_or_else(|| match new.adjust {
            Some(adjust) => adjust.end(starts_at) - starts_at,
            None => new.plan.length().end(starts_at) - starts_at,
        })
        .max(0);
    if secs == 0 {
        return Err(Error::InvalidEntitlement("a grant must add some time"));
    }
    let id = db::next_id(tx, "entitlement_grants").await?;
    sqlx::query(
        "INSERT INTO entitlement_grants (id, user_id, product, plan, tier, tier_rank, starts_at, \
         ends_at, secs, order_id, source, source_ref, actor, granted_at, perpetual) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(user_id)
    .bind(slug)
    .bind(&new.plan.id)
    .bind(&tier.id)
    .bind(tier.rank)
    .bind(starts_at)
    .bind(starts_at.saturating_add(secs))
    .bind(secs)
    .bind(new.order_id)
    .bind(new.source.as_str())
    .bind(new.source_ref)
    .bind(new.actor.as_str())
    .bind(now)
    .bind(licence)
    .execute(&mut **tx)
    .await?;
    relayout_in(tx, Some(new.product), user_id, slug, now).await?;
    // Seats the plugin chose: the base seats of the tier that runs now.
    let seats = new.adjust.and_then(|adjust| adjust.seats);
    if let Some(seats) = seats {
        sqlx::query(
            "UPDATE entitlements SET seats = ?, seats_tier = tier, updated_at = ? \
             WHERE user_id = ? AND product = ?",
        )
        .bind(seats)
        .bind(now)
        .bind(user_id)
        .bind(slug)
        .execute(&mut **tx)
        .await?;
    }
    let grant: Grant = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {GRANT_COLUMNS} FROM entitlement_grants WHERE id = ?"
    )))
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    let mut details = json!({
        "product": slug,
        "plan": new.plan.id,
        "tier": tier.id,
        "starts_at": grant.starts_at,
        "ends_at": grant.ends_at,
        "secs": secs,
        "source": new.source.as_str(),
        "source_ref": new.source_ref,
    });
    if grant.perpetual {
        details["perpetual"] = json!(true);
    } else if new.plan.is_perpetual() {
        details["updates"] = json!(true);
    }
    if let Some(adjust) = new.adjust {
        details["adjusted"] = json!({
            "months": adjust.months,
            "days": adjust.days,
            "seats": seats,
            "note": adjust.note,
        });
    }
    audit::record_in(
        tx,
        &Record::new(user_id, "entitlement.granted", new.actor)
            .client_ip(new.client_ip)
            .details(details),
        now,
    )
    .await?;
    let entitlement = get_in(tx, Some(new.product), user_id, slug, now)
        .await?
        .ok_or(Error::InvalidEntitlement(
            "the entitlement cannot be read back",
        ))?;
    events::queue_in(
        tx,
        user_id,
        slug,
        &Event::EntitlementGranted {
            plan: new.plan.id.clone(),
            tier: tier.id.clone(),
            source: new.source.as_str().to_owned(),
            reference: new.source_ref.to_owned(),
            paid_until: entitlement.paid_until,
            seats: entitlement.seats,
        },
        now,
    )
    .await?;
    Ok((entitlement, grant))
}

/// Lays out the time line of the entitlement of `user_id` to `product` again from its grants
/// ([`crate::timeline::layout`]) inside `tx`: rewrites its periods, where each grant's time
/// starts and ends, `paid_until`, and the plan and tier at `now`. When the tier at `now` is
/// another than the one its base seats were set for, the entitlement takes that tier's seats
/// (`product`, if the configuration still has it).
pub(crate) async fn relayout_in(
    tx: &mut Tx,
    product: Option<&Product>,
    user_id: i64,
    slug: &str,
    now: i64,
) -> Result<()> {
    let grants = grants_in(tx, user_id, slug).await?;
    let buckets: Vec<Bucket> = grants.iter().map(Grant::bucket).collect();
    let periods = timeline::layout(&buckets);
    sqlx::query("DELETE FROM entitlement_periods WHERE user_id = ? AND product = ?")
        .bind(user_id)
        .bind(slug)
        .execute(&mut **tx)
        .await?;
    for chunk in periods.chunks(100) {
        let values = vec!["(?, ?, ?, ?, ?, ?, ?, ?)"; chunk.len()].join(", ");
        let sql = format!(
            "INSERT INTO entitlement_periods (user_id, product, starts_at, ends_at, grant_id, \
             tier, plan, source) VALUES {values}"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for period in chunk {
            query = query
                .bind(user_id)
                .bind(slug)
                .bind(period.starts_at)
                .bind(period.ends_at)
                .bind(period.grant_id)
                .bind(period.tier.as_str())
                .bind(period.plan.as_str())
                .bind(period.source.as_str());
        }
        query.execute(&mut **tx).await?;
    }
    // Where each grant's time lies now.
    let mut spans: HashMap<i64, (i64, i64)> = HashMap::new();
    for period in &periods {
        let span = spans
            .entry(period.grant_id)
            .or_insert((period.starts_at, period.ends_at));
        span.1 = period.ends_at;
    }
    for grant in &grants {
        if let Some(&(starts_at, ends_at)) = spans.get(&grant.id)
            && (starts_at, ends_at) != (grant.starts_at, grant.ends_at)
        {
            sqlx::query("UPDATE entitlement_grants SET starts_at = ?, ends_at = ? WHERE id = ?")
                .bind(starts_at)
                .bind(ends_at)
                .bind(grant.id)
                .execute(&mut **tx)
                .await?;
        }
    }
    let row: EntitlementRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? AND product = ?"
    )))
    .bind(user_id)
    .bind(slug)
    .fetch_one(&mut **tx)
    .await?;
    // Without any time left, the entitlement ends now at the latest.
    let paid_until = timeline::end(&periods).unwrap_or(row.paid_until.min(now));
    let shown = timeline::period_at(&periods, now).or(periods.last());
    let (plan, tier) = shown.map_or((row.plan.clone(), row.tier.clone()), |period| {
        (period.plan.clone(), period.tier.clone())
    });
    let (seats, seats_tier) = match product {
        Some(product) if tier != row.seats_tier => (product.seats_of(&tier), tier.clone()),
        _ => (row.seats, row.seats_tier.clone()),
    };
    let licence = perpetual_licence(&grants);
    sqlx::query(
        "UPDATE entitlements SET plan = ?, tier = ?, paid_until = ?, seats = ?, seats_tier = ?, \
         perpetual_tier = ?, perpetual_plan = ?, updated_at = ? WHERE user_id = ? AND product = ?",
    )
    .bind(&plan)
    .bind(&tier)
    .bind(paid_until)
    .bind(seats)
    .bind(&seats_tier)
    .bind(licence.map(|grant| grant.tier.as_str()))
    .bind(licence.map(|grant| grant.plan.as_str()))
    .bind(now)
    .bind(user_id)
    .bind(slug)
    .execute(&mut **tx)
    .await?;
    crate::service_grants::refresh_in(tx, product, user_id, slug, &periods, now).await?;
    Ok(())
}

/// The perpetual licence `grants` hold: the perpetual grant of the highest rank that no full
/// refund took back, the latest among those of that rank.
pub(crate) fn perpetual_licence(grants: &[Grant]) -> Option<&Grant> {
    grants
        .iter()
        .filter(|grant| grant.perpetual && grant.revoked_at.is_none())
        .max_by_key(|grant| (grant.tier_rank, grant.id))
}

/// Cuts the grants of `left` (from [`crate::quotes::upgrade_in`]) for the upgrade order
/// `order_id` inside `tx`: each keeps only the time it used before `now`. Lay the time line
/// out again afterwards ([`relayout_in`], which granting the upgrade does).
pub(crate) async fn cut_in(tx: &mut Tx, left: &[(Grant, i64)], order_id: i64) -> Result<()> {
    for (grant, secs) in left {
        let kept = (grant.effective_secs() - secs).max(0);
        sqlx::query("UPDATE entitlement_grants SET cut_secs = ?, cut_by = ? WHERE id = ?")
            .bind(kept)
            .bind(order_id)
            .bind(grant.id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Sets the base seats of the entitlement of `user_id` to `product` (1 to [`MAX_SEATS`]) for
/// the tier that runs at `now`, and writes `entitlement.seats_changed`. They count while that
/// tier runs; a run of another tier has that tier's seats. Fewer seats take no seat away:
/// devices that hold one keep it while they renew ([`issue`]), and new devices get one once
/// fewer than the seats hold one. `None` if the account has no such entitlement.
pub async fn set_seats(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    seats: i64,
    actor: Actor,
    now: i64,
) -> Result<Option<Entitlement>> {
    if !(1..=MAX_SEATS).contains(&seats) {
        return Err(Error::InvalidEntitlement("seats must be 1 to 50"));
    }
    let mut tx = db::begin_immediate(pool).await?;
    let config = products.find(product);
    let Some(before) = get_in(&mut tx, config, user_id, product, now).await? else {
        return Ok(None);
    };
    sqlx::query(
        "UPDATE entitlements SET seats = ?, seats_tier = ?, updated_at = ? \
         WHERE user_id = ? AND product = ?",
    )
    .bind(seats)
    .bind(&before.tier)
    .bind(now)
    .bind(user_id)
    .bind(product)
    .execute(&mut *tx)
    .await?;
    audit::record_in(
        &mut tx,
        &Record::new(user_id, "entitlement.seats_changed", actor).details(json!({
            "product": product,
            "tier": before.tier,
            "seats": seats,
            "before": before.base_seats,
        })),
        now,
    )
    .await?;
    let after = get_in(&mut tx, config, user_id, product, now).await?;
    tx.commit().await?;
    Ok(after)
}

/// `at` (UNIX seconds) plus `months` calendar months in UTC, the time of day kept and the day
/// clamped at the end of the month: 31 January plus one month is 28 (or 29) February.
pub fn add_months(at: i64, months: u32) -> i64 {
    const DAY: i64 = 24 * 60 * 60;
    let days = at.div_euclid(DAY);
    let time = at.rem_euclid(DAY);
    let (year, month, day) = civil_from_days(days);
    let index = i64::from(month - 1) + i64::from(months);
    let year = year + index.div_euclid(12);
    let month = u32::try_from(index.rem_euclid(12)).unwrap_or(0) + 1;
    let day = day.min(days_in_month(year, month));
    days_from_civil(year, month, day) * DAY + time
}

/// The days of `month` (1 to 12) of `year`.
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a date of the proleptic Gregorian calendar (Howard Hinnant's
/// `days_from_civil`).
pub(crate) fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date of a day since 1970-01-01 (Howard Hinnant's `civil_from_days`).
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

/// How the server issues licences: `[licence]` with the issuer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LicenceSettings {
    /// The server origin tokens name (`issuer`).
    pub issuer: String,
    /// The longest a token is valid, in seconds.
    pub lifetime: i64,
    /// When a device should renew, in seconds after issuing.
    pub renew_after: i64,
    /// How long a token may outlive `paid_until`, in seconds.
    pub grace: i64,
}

impl LicenceSettings {
    /// The settings of `config` for the server origin `issuer`.
    pub fn new(issuer: &str, config: &LicenceConfig) -> Self {
        Self {
            issuer: issuer.to_owned(),
            lifetime: config.lifetime_secs(),
            renew_after: config.renew_after_secs(),
            grace: config.grace_secs(),
        }
    }
}

/// A device's latest licence.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct StoredLicence {
    /// The device.
    pub device_id: i64,
    /// The token.
    pub token: String,
    /// The token's ID.
    pub token_id: String,
    /// The ID of the key that signed it.
    pub kid: String,
    /// When the device took its seat.
    pub seated_at: i64,
    /// When the token was issued.
    pub issued_at: i64,
    /// When it expires.
    pub expires_at: i64,
}

const LICENCE_COLUMNS: &str = "device_id, token, token_id, kid, seated_at, issued_at, expires_at";

/// The live licence (not expired at `now`) of device `device_id` for `product`.
pub async fn current(
    pool: &Pool,
    device_id: i64,
    product: &str,
    now: i64,
) -> Result<Option<StoredLicence>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {LICENCE_COLUMNS} FROM licences \
         WHERE device_id = ? AND product = ? AND expires_at > ?"
    )))
    .bind(device_id)
    .bind(product)
    .bind(now)
    .fetch_optional(pool)
    .await?)
}

/// A registered device of a product, and until when it holds a seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductDevice {
    /// The device.
    pub device: Device,
    /// When its licence expires, while it holds a seat.
    pub licensed_until: Option<i64>,
}

/// An account's view of one product: the entitlement, the seats and the devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductView {
    /// The entitlement it uses ([`effective_in`]), lapsed or not.
    pub entitlement: Option<Entitlement>,
    /// The organization whose seat it uses, when the entitlement is a seat's.
    pub organization: Option<String>,
    /// Devices holding a seat.
    pub seats_taken: i64,
    /// Seats of the entitlement; without one, those of the product
    /// ([`Products::default_seats`]).
    pub seats_limit: i64,
    /// The registered devices of the product, oldest first.
    pub devices: Vec<ProductDevice>,
}

/// The view of `product` for `user_id` at `now`.
pub async fn product_view(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    now: i64,
) -> Result<ProductView> {
    let (entitlement, organization) =
        match effective(pool, products, user_id, product, 0, now).await? {
            Some(Effective {
                entitlement,
                via: Via::Seat { name, .. },
            }) => (Some(entitlement), Some(name)),
            Some(Effective { entitlement, .. }) => (Some(entitlement), None),
            None => (None, None),
        };
    let live: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT device_id, expires_at FROM licences \
         WHERE user_id = ? AND product = ? AND expires_at > ?",
    )
    .bind(user_id)
    .bind(product)
    .bind(now)
    .fetch_all(pool)
    .await?;
    let live: HashMap<i64, i64> = live.into_iter().collect();
    let devices: Vec<ProductDevice> = devices::list_active(pool, user_id, product)
        .await?
        .into_iter()
        .map(|device| ProductDevice {
            licensed_until: live.get(&device.id).copied(),
            device,
        })
        .collect();
    let seats_taken = devices
        .iter()
        .filter(|device| device.licensed_until.is_some())
        .count();
    Ok(ProductView {
        seats_limit: entitlement
            .as_ref()
            .map_or_else(|| products.default_seats(product), |e| e.seats),
        entitlement,
        organization,
        seats_taken: i64::try_from(seats_taken).unwrap_or(i64::MAX),
        devices,
    })
}

/// What [`issue`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Issued {
    /// A new token for the device.
    Licence {
        /// The token as kept.
        licence: StoredLicence,
        /// When the device should ask for the next one: never after the token expires.
        renew_after: i64,
    },
    /// The account has no active entitlement to the device's product.
    NotEntitled,
    /// Other devices hold every seat; the view lists them.
    TooManyDevices(ProductView),
}

/// Issues a licence token to `device` (registered, of a product its account is entitled to)
/// at `now`: see the module documentation. The token carries the tier that runs at `now` and
/// that tier's features in `products`, and expires at the end of the tier's run at the latest
/// when another tier follows. `client_ip` goes into `licence.issued`.
pub async fn issue(
    pool: &Pool,
    products: &Products,
    key: &LicenceKey,
    settings: &LicenceSettings,
    device: &Device,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<Issued> {
    let device_key =
        DeviceId::from_bytes(&device.endpoint_id.0).map_err(|_| Error::InvalidDevice {
            field: "endpoint_id",
            reason: "not an Ed25519 public key",
        })?;
    let claims = claims_for(pool, products, settings, device, now).await?;
    let mut tx = db::begin_immediate(pool).await?;
    let effective = effective_in(
        &mut tx,
        products,
        device.user_id,
        &device.product,
        settings.grace,
        now,
    )
    .await?;
    let Some(Effective { entitlement, via }) =
        effective.filter(|effective| effective.entitlement.is_active(now, settings.grace))
    else {
        return Ok(Issued::NotEntitled);
    };
    let organization = match &via {
        Via::Own => None,
        Via::Seat { organization, .. } => {
            // Its licences need a row of its own (the seat made it).
            if let Some(product) = products.find(&device.product) {
                ensure_in(&mut tx, product, device.user_id, &entitlement, now).await?;
            }
            Some(*organization)
        }
    };
    // Only a registered device takes or keeps a seat.
    let active: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM devices WHERE id = ? AND app_password_id IS NOT NULL")
            .bind(device.id)
            .fetch_optional(&mut *tx)
            .await?;
    if active.is_none() {
        return Ok(Issued::NotEntitled);
    }
    let seated_at: Option<i64> = sqlx::query_scalar(
        "SELECT seated_at FROM licences WHERE device_id = ? AND product = ? AND expires_at > ?",
    )
    .bind(device.id)
    .bind(&device.product)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    if seated_at.is_none() {
        let taken: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM licences JOIN devices ON devices.id = licences.device_id \
             WHERE licences.user_id = ? AND licences.product = ? AND licences.expires_at > ? \
             AND devices.app_password_id IS NOT NULL AND licences.device_id <> ?",
        )
        .bind(device.user_id)
        .bind(&device.product)
        .bind(now)
        .bind(device.id)
        .fetch_one(&mut *tx)
        .await?;
        if taken >= entitlement.seats {
            drop(tx);
            let view = product_view(pool, products, device.user_id, &device.product, now).await?;
            return Ok(Issued::TooManyDevices(view));
        }
    }
    // A perpetual licence never lapses: only the token's lifetime bounds it.
    let mut expires_at = now.saturating_add(settings.lifetime);
    if !entitlement.perpetual {
        expires_at = expires_at.min(entitlement.paid_until.saturating_add(settings.grace));
    }
    // Another tier follows: the device renews when it starts, and learns of it.
    if entitlement.next_tier.is_some() && entitlement.tier_until > now {
        expires_at = expires_at.min(entitlement.tier_until);
    }
    let payload = Licence {
        v: gono_protocol::account::licence::VERSION,
        kid: key.kid().to_owned(),
        issuer: settings.issuer.clone(),
        product: device.product.clone(),
        account: entitlement.account_ref.clone(),
        device: device_key,
        plan: entitlement.plan.clone(),
        tier: entitlement.tier.clone(),
        features: products
            .find(&device.product)
            .map(|product| product.features_of(&entitlement.tier).to_vec())
            .unwrap_or_default(),
        paid_until: entitlement.paid_until,
        issued_at: now,
        expires_at,
        id: licence::random_id("l_"),
        perpetual: entitlement.perpetual,
        updates_until: entitlement.updates_until,
        claims,
    };
    let stored = StoredLicence {
        device_id: device.id,
        token: key.sign(&payload),
        token_id: payload.id.clone(),
        kid: payload.kid.clone(),
        seated_at: seated_at.unwrap_or(now),
        issued_at: now,
        expires_at,
    };
    release_in(&mut tx, device.id).await?;
    sqlx::query(
        "INSERT INTO licences (device_id, user_id, product, token_id, kid, token, seated_at, \
         issued_at, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(device.id)
    .bind(device.user_id)
    .bind(&device.product)
    .bind(&stored.token_id)
    .bind(&stored.kid)
    .bind(&stored.token)
    .bind(stored.seated_at)
    .bind(now)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    if seated_at.is_none() {
        audit::record_in(
            &mut tx,
            &Record::new(device.user_id, "licence.issued", Actor::Device)
                .device(device.endpoint_id)
                .client_ip(client_ip)
                .details(json!({
                    "product": device.product,
                    "plan": entitlement.plan,
                    "tier": entitlement.tier,
                    "expires_at": expires_at,
                    "seats": entitlement.seats,
                    "organization": organization,
                })),
            now,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(Issued::Licence {
        renew_after: now.saturating_add(settings.renew_after).min(expires_at),
        licence: stored,
    })
}

/// The most fields a plugin may add to a licence token.
pub const MAX_CLAIMS: usize = 16;

/// The most bytes of the JSON of the fields a plugin adds to a token, together.
pub const MAX_CLAIMS_BYTES: usize = 2048;

/// The fields the plugin of `device`'s product adds to its tokens (`licence-claims`), when it
/// exports the hook and the account is entitled now (to its own entitlement or through a seat,
/// which the plugin is told); asked outside any write transaction.
/// Fields of an invalid name (not 1 to 32 of `a-z`, `0-9`, `_`), of one of the engine's
/// ([`Licence::is_engine_field`]), given twice, whose value is not JSON, or beyond
/// [`MAX_CLAIMS`] or [`MAX_CLAIMS_BYTES`] are refused: left out, and logged.
async fn claims_for(
    pool: &Pool,
    products: &Products,
    settings: &LicenceSettings,
    device: &Device,
    now: i64,
) -> Result<std::collections::BTreeMap<String, serde_json::Value>> {
    let mut taken = std::collections::BTreeMap::new();
    let hooks = products.hooks();
    if !hooks.exports(&device.product).licence_claims {
        return Ok(taken);
    }
    let Some(Effective { entitlement, via }) = effective(
        pool,
        products,
        device.user_id,
        &device.product,
        settings.grace,
        now,
    )
    .await?
    .filter(|effective| effective.entitlement.is_active(now, settings.grace)) else {
        return Ok(taken);
    };
    // The entitlement the token licenses: the account's own, or its organization's through a
    // seat.
    let asked = hooks::Licence {
        user_id: device.user_id,
        device: hooks::Device {
            id: device.id,
            name: device.name.clone(),
            platform: device.platform.clone(),
        },
        entitlement,
        organization: match via {
            Via::Own => None,
            Via::Seat { organization, name } => Some(hooks::Organization {
                id: organization,
                name,
            }),
        },
    };
    let claims = hooks
        .licence_claims(&device.product, &asked)
        .await
        .map_err(|message| hooks::plugin_error(&device.product, "licence-claims", message))?;
    let mut bytes = 0;
    for claim in claims {
        let valid_name = (1..=32).contains(&claim.name.len())
            && claim
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        let refused = if !valid_name {
            Some("its name is not 1 to 32 of a-z, 0-9 and _")
        } else if Licence::is_engine_field(&claim.name) {
            Some("its name is one of the engine's fields")
        } else if taken.contains_key(&claim.name) {
            Some("it is given twice")
        } else if taken.len() == MAX_CLAIMS {
            Some("a token takes at most 16 fields of a plugin")
        } else if bytes + claim.name.len() + claim.value.len() > MAX_CLAIMS_BYTES {
            Some("a token takes at most 2048 bytes of a plugin's fields")
        } else {
            None
        };
        let value = match refused {
            Some(_) => None,
            None => serde_json::from_str::<serde_json::Value>(&claim.value).ok(),
        };
        match (refused, value) {
            (None, Some(value)) => {
                bytes += claim.name.len() + claim.value.len();
                taken.insert(claim.name, value);
            }
            (refused, _) => tracing::warn!(
                product = %device.product,
                claim = %claim.name,
                why = refused.unwrap_or("its value is not JSON"),
                "a licence field of the product's plugin was refused"
            ),
        }
    }
    Ok(taken)
}

/// Deletes the licence of device `device_id` inside `tx`, freeing its seat.
pub(crate) async fn release_in(tx: &mut Tx, device_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM licences WHERE device_id = ?")
        .bind(device_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UNIX seconds of a UTC date and time.
    fn at(year: i64, month: u32, day: u32, hour: i64) -> i64 {
        days_from_civil(year, month, day) * 86_400 + hour * 3_600
    }

    #[test]
    fn dates_convert_both_ways() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        for days in [-800_000, -1, 0, 59, 11_016, 11_017, 20_000, 2_932_896] {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days, "{days}");
        }
        // The test vector's `issued_at`, and 2026-12-05.
        assert_eq!(at(2025, 12, 5, 0), 1_764_892_800);
        assert_eq!(at(2026, 12, 5, 0), 1_796_428_800);
    }

    #[test]
    fn months_are_calendar_months_clamped_at_the_end() {
        assert_eq!(add_months(at(2026, 1, 15, 9), 1), at(2026, 2, 15, 9));
        assert_eq!(add_months(at(2026, 1, 31, 9), 1), at(2026, 2, 28, 9));
        assert_eq!(add_months(at(2028, 1, 31, 9), 1), at(2028, 2, 29, 9));
        assert_eq!(add_months(at(2026, 11, 30, 23), 3), at(2027, 2, 28, 23));
        assert_eq!(add_months(at(2026, 12, 5, 0), 12), at(2027, 12, 5, 0));
        assert_eq!(add_months(at(2026, 3, 31, 0), 1), at(2026, 4, 30, 0));
        assert_eq!(add_months(at(2100, 1, 29, 0), 1), at(2100, 2, 28, 0));
        assert_eq!(add_months(at(2000, 1, 29, 0), 1), at(2000, 2, 29, 0));
        assert_eq!(add_months(at(2026, 5, 5, 0), 0), at(2026, 5, 5, 0));
        assert_eq!(add_months(at(2026, 5, 5, 0), 25), at(2028, 6, 5, 0));
    }
}
