//! Entitlements, their grants, and the licences devices hold (`docs/account-api.md`).
//!
//! - **An entitlement** says that an account may use a product's paid features of a tier
//!   until `paid_until`. It is generic: any product of the configuration ([`crate::products`])
//!   can have one.
//! - **A grant** adds a plan of the product ([`crate::products::Plan`]): calendar months
//!   ([`add_months`]) or days, from the later of now and `paid_until`. It sets the
//!   entitlement's plan and tier to the plan's; a new entitlement, or one whose tier changes,
//!   gets the seats of the tier. Grants are kept, append-only, with where they came from
//!   ([`Source`]) and who made them; each writes the audit record `entitlement.granted`.
//! - **A licence** is a token signed with the server's licence key ([`crate::licence`]) that a
//!   device of the account checks offline. [`issue`] gives one to a device of an active
//!   entitlement: it renews the token of a device that holds a seat, and seats a device
//!   without one while fewer than `seats` devices hold an unexpired token. Seating writes
//!   `licence.issued`; a renewal writes nothing. Counting and seating happen in one write
//!   transaction ([`db::begin_immediate`]), so two devices never take the last seat together.
//! - **Releasing.** Signing a device out, revoking it, or moving it to another product deletes
//!   its licence row ([`release_in`]), which frees its seat at once. The token it holds stays
//!   valid until it expires: tokens are checked offline, so the token lifetime bounds how long
//!   a removed device stays licensed.

use std::{collections::HashMap, net::IpAddr};

use gono_protocol::connect::DeviceId;
use serde_json::json;
use sqlx::FromRow;

use crate::{
    audit::{self, Actor, Record},
    config::LicenceConfig,
    db::{self, Pool, Tx},
    devices::{self, Device},
    error::{Error, Result},
    licence::{self, Licence, LicenceKey},
    products::{Plan, Product, Products},
};

/// Seats of a new entitlement when neither its tier nor its product sets them: devices that may
/// hold a licence at once.
pub const DEFAULT_SEATS: i64 = 5;

/// The most seats an entitlement may have (the cap of a licence-only product's devices).
pub const MAX_SEATS: i64 = 50;

/// Where a grant came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// An admin, in the admin UI or with the command line.
    Admin,
    /// A redeemed activation code (phase 4).
    Code,
    /// A paid order (phase 7).
    Order,
}

impl Source {
    /// The stored form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Code => "code",
            Self::Order => "order",
        }
    }
}

/// An account's entitlement to a product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entitlement {
    /// The account.
    pub user_id: i64,
    /// The product.
    pub product: String,
    /// The opaque ID licence tokens name the account by (`a_` and 16 characters).
    pub account_ref: String,
    /// The plan of the latest grant, by its ID.
    pub plan: String,
    /// The tier of the latest grant, by its ID.
    pub tier: String,
    /// Paid up until then, UNIX seconds.
    pub paid_until: i64,
    /// Devices that may hold a licence at once.
    pub seats: i64,
    /// When the first grant made it.
    pub created_at: i64,
    /// When it last changed.
    pub updated_at: i64,
}

impl Entitlement {
    /// Whether it entitles the account at `now`, `grace` seconds after `paid_until` included.
    pub fn is_active(&self, now: i64, grace: i64) -> bool {
        now < self.paid_until.saturating_add(grace)
    }
}

#[derive(FromRow)]
struct EntitlementRow {
    user_id: i64,
    product: String,
    account_ref: String,
    plan: String,
    tier: String,
    paid_until: i64,
    seats: i64,
    created_at: i64,
    updated_at: i64,
}

impl From<EntitlementRow> for Entitlement {
    fn from(row: EntitlementRow) -> Self {
        Self {
            user_id: row.user_id,
            product: row.product,
            account_ref: row.account_ref,
            plan: row.plan,
            tier: row.tier,
            paid_until: row.paid_until,
            seats: row.seats,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

const ENTITLEMENT_COLUMNS: &str =
    "user_id, product, account_ref, plan, tier, paid_until, seats, created_at, updated_at";

/// A grant, as kept.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct Grant {
    /// Row id; later grants have larger ids.
    pub id: i64,
    /// The plan, by its ID.
    pub plan: String,
    /// The plan's tier when it was granted.
    pub tier: String,
    /// When it started counting.
    pub starts_at: i64,
    /// When it ends: the entitlement's `paid_until` right after it.
    pub ends_at: i64,
    /// Where it came from ([`Source::as_str`]).
    pub source: String,
    /// What it came from: a code batch, an order; empty for an admin's grant.
    pub source_ref: String,
    /// Who made it ([`Actor::as_str`]).
    pub actor: String,
    /// When it was made.
    pub granted_at: i64,
}

/// The entitlement of `user_id` to `product`, lapsed or not.
pub async fn get(pool: &Pool, user_id: i64, product: &str) -> Result<Option<Entitlement>> {
    let row: Option<EntitlementRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? AND product = ?"
    )))
    .bind(user_id)
    .bind(product)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Entitlement::from))
}

/// The entitlements of `user_id`, by product.
pub async fn list(pool: &Pool, user_id: i64) -> Result<Vec<Entitlement>> {
    let rows: Vec<EntitlementRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? ORDER BY product"
    )))
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Entitlement::from).collect())
}

/// The grants of `user_id` for `product`, latest first.
pub async fn grants(pool: &Pool, user_id: i64, product: &str) -> Result<Vec<Grant>> {
    Ok(sqlx::query_as(
        "SELECT id, plan, tier, starts_at, ends_at, source, source_ref, actor, granted_at \
         FROM entitlement_grants WHERE user_id = ? AND product = ? ORDER BY id DESC",
    )
    .bind(user_id)
    .bind(product)
    .fetch_all(pool)
    .await?)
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
    /// Who makes it.
    pub actor: Actor,
    /// Where the request came from, for the audit record.
    pub client_ip: Option<IpAddr>,
}

/// Grants `new` to `user_id` in a write transaction of its own: the entitlement afterwards and
/// the grant. See [`grant_in`].
pub async fn grant(
    pool: &Pool,
    user_id: i64,
    new: &NewGrant<'_>,
    now: i64,
) -> Result<(Entitlement, Grant)> {
    let mut tx = db::begin_immediate(pool).await?;
    let granted = grant_in(&mut tx, user_id, new, now).await?;
    tx.commit().await?;
    Ok(granted)
}

/// Grants `new` to `user_id` inside `tx`: the grant starts at the later of `now` and the
/// entitlement's `paid_until` and adds the plan's length ([`crate::products::Length`]); the
/// entitlement takes the plan's ID and tier. The entitlement is made with the seats of the
/// tier ([`Product::seats_of`]) if the account had none, and gets them when its tier changes.
/// Writes `entitlement.granted`.
pub async fn grant_in(
    tx: &mut Tx,
    user_id: i64,
    new: &NewGrant<'_>,
    now: i64,
) -> Result<(Entitlement, Grant)> {
    if new.product.plan(&new.plan.id).is_none() {
        return Err(Error::InvalidEntitlement(
            "the plan is not one of the product's",
        ));
    }
    if new.source_ref.len() > 255 {
        return Err(Error::InvalidEntitlement(
            "the source reference is too long",
        ));
    }
    let existing: Option<EntitlementRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? AND product = ?"
    )))
    .bind(user_id)
    .bind(&new.product.slug)
    .fetch_optional(&mut **tx)
    .await?;
    let starts_at = existing
        .as_ref()
        .map_or(now, |existing| existing.paid_until.max(now));
    let ends_at = new.plan.length().end(starts_at);
    let tier = new.plan.tier.as_str();
    let seats = new.product.seats_of(tier);
    match &existing {
        Some(existing) => {
            // The seats an admin set stay while the tier does.
            let seats = if existing.tier == tier {
                existing.seats
            } else {
                seats
            };
            sqlx::query(
                "UPDATE entitlements SET plan = ?, tier = ?, paid_until = ?, seats = ?, \
                 updated_at = ? WHERE user_id = ? AND product = ?",
            )
            .bind(&new.plan.id)
            .bind(tier)
            .bind(ends_at)
            .bind(seats)
            .bind(now)
            .bind(user_id)
            .bind(&new.product.slug)
            .execute(&mut **tx)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO entitlements (user_id, product, account_ref, plan, tier, \
                 paid_until, seats, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(user_id)
            .bind(&new.product.slug)
            .bind(licence::random_id("a_"))
            .bind(&new.plan.id)
            .bind(tier)
            .bind(ends_at)
            .bind(seats)
            .bind(now)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        }
    }
    let id = db::next_id(tx, "entitlement_grants").await?;
    sqlx::query(
        "INSERT INTO entitlement_grants (id, user_id, product, plan, tier, starts_at, ends_at, \
         source, source_ref, actor, granted_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(user_id)
    .bind(&new.product.slug)
    .bind(&new.plan.id)
    .bind(tier)
    .bind(starts_at)
    .bind(ends_at)
    .bind(new.source.as_str())
    .bind(new.source_ref)
    .bind(new.actor.as_str())
    .bind(now)
    .execute(&mut **tx)
    .await?;
    audit::record_in(
        tx,
        &Record::new(user_id, "entitlement.granted", new.actor)
            .client_ip(new.client_ip)
            .details(json!({
                "product": new.product.slug,
                "plan": new.plan.id,
                "tier": tier,
                "starts_at": starts_at,
                "ends_at": ends_at,
                "source": new.source.as_str(),
                "source_ref": new.source_ref,
            })),
        now,
    )
    .await?;
    let entitlement: EntitlementRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? AND product = ?"
    )))
    .bind(user_id)
    .bind(&new.product.slug)
    .fetch_one(&mut **tx)
    .await?;
    let grant = Grant {
        id,
        plan: new.plan.id.clone(),
        tier: tier.to_owned(),
        starts_at,
        ends_at,
        source: new.source.as_str().to_owned(),
        source_ref: new.source_ref.to_owned(),
        actor: new.actor.as_str().to_owned(),
        granted_at: now,
    };
    Ok((entitlement.into(), grant))
}

/// Sets the seats of the entitlement of `user_id` to `product` (1 to [`MAX_SEATS`]) and writes
/// `entitlement.seats_changed`. Fewer seats take no seat away: devices that hold one keep it
/// while they renew ([`issue`]), and new devices get one once fewer than `seats` hold one.
/// `None` if the account has no such entitlement.
pub async fn set_seats(
    pool: &Pool,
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
    let before: Option<i64> =
        sqlx::query_scalar("SELECT seats FROM entitlements WHERE user_id = ? AND product = ?")
            .bind(user_id)
            .bind(product)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(before) = before else {
        return Ok(None);
    };
    sqlx::query(
        "UPDATE entitlements SET seats = ?, updated_at = ? WHERE user_id = ? AND product = ?",
    )
    .bind(seats)
    .bind(now)
    .bind(user_id)
    .bind(product)
    .execute(&mut *tx)
    .await?;
    audit::record_in(
        &mut tx,
        &Record::new(user_id, "entitlement.seats_changed", actor).details(json!({
            "product": product,
            "seats": seats,
            "before": before,
        })),
        now,
    )
    .await?;
    let row: EntitlementRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? AND product = ?"
    )))
    .bind(user_id)
    .bind(product)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(row.into()))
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
fn civil_from_days(days: i64) -> (i64, u32, u32) {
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
    /// The entitlement, lapsed or not.
    pub entitlement: Option<Entitlement>,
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
    let entitlement = get(pool, user_id, product).await?;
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
/// at `now`: see the module documentation. The token carries the entitlement's tier and the
/// tier's features in `products`. `client_ip` goes into `licence.issued`.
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
    let mut tx = db::begin_immediate(pool).await?;
    let entitlement: Option<EntitlementRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTITLEMENT_COLUMNS} FROM entitlements WHERE user_id = ? AND product = ?"
    )))
    .bind(device.user_id)
    .bind(&device.product)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(entitlement) = entitlement
        .map(Entitlement::from)
        .filter(|entitlement| entitlement.is_active(now, settings.grace))
    else {
        return Ok(Issued::NotEntitled);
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
    let expires_at = now
        .saturating_add(settings.lifetime)
        .min(entitlement.paid_until.saturating_add(settings.grace));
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
