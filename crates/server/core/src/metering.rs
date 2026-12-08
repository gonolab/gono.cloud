//! Metered usage (D15, D45, design 6.2): what accounts use of the server's services, counted
//! per account, product and hour, and charged hourly against prepaid credits
//! ([`crate::credits`]) or onto postpaid bills ([`crate::bills`]).
//!
//! - **Meters** ([`Meter`]): `relay_bytes`, the bytes a device relays at the full rate (the
//!   limited tier's traffic is free); `download_bytes`, the bytes of files sent to clients by S3,
//!   WebDAV, direct links and the web file UI, counted for the account whose files they are;
//!   `storage_gb_days`, the bytes stored, sampled hourly from `storage_usage` and charged in
//!   GB-days; `requests`, the requests of the S3 API (for the bucket's owner), of WebDAV and the
//!   rest of the Nextcloud protocol, and of the web file UI.
//! - **Several metered products** (D45). Each product with meters meters the usage of the
//!   services it grants (`[products.<slug>] services`, [`Meter::services`]): the relay's traffic,
//!   and the downloads and requests of the web files, WebDAV and S3, each by the service it went
//!   through. No two products with meters grant the same metered service, and one product at
//!   most meters storage, which is one amount over the file services
//!   ([`crate::products::Products::validate`]): so every unit of usage has one product
//!   ([`crate::products::Products::metering`]) and is charged once. Usage of a service no product
//!   with meters grants is not counted.
//! - **Counting.** The relay and the HTTP layers add to in-memory [`Counters`], by account,
//!   service and meter; every minute each instance adds what it counted to `usage_counters`
//!   under the product that meters it and its own instance name ([`flush`]), so that several
//!   instances never write one row (D33). A crash loses the minute not yet flushed, in the
//!   account's favour.
//! - **Prices** (`[products.<slug>.meters.<meter>]`, [`MeterConfig`]): a price per `unit` in
//!   each currency of the product's sale, and an amount `included` each month while the account
//!   has an active entitlement of the product: bytes, requests, or for storage GB-days. Months
//!   run in the sale's `utc_offset`.
//! - **Charging** ([`charge`]): a job of one instance at a time (its lease) sums the counts of
//!   the hours that ended, per product, prices them per meter, keeps the fraction of a minor unit
//!   for the next run, and charges the account's billing account of that product: its credit
//!   balance, or the month's bill when an admin let it pay afterwards. Accounts without a billing
//!   account of the product are not charged: their counts are only kept, for the admin UI.
//! - **Organizations** ([`crate::organizations`]): while an admin lets an organization pay a
//!   product's usage afterwards, its members' usage of that product is charged on the
//!   organization's billing account of the product (its holder's) instead of their own: onto
//!   its monthly bills, with the allowance of its own entitlement, shared by the members, and its
//!   cap.
//! - **Services** ([`keep_services`], [`crate::services::metering_grant!`]): while its credits
//!   or postpaid terms of a product pay for it, an account may use that product's services
//!   without an admin's switch. When they stop paying (no credits left, the cap reached, a bill
//!   of the product overdue) the product's services fall to the free tier: direct connections
//!   with the relay at the limited rate, and the file services closed with the quota's grace
//!   period ([`crate::quota::Reason::Unfunded`]). Another product's grant is not touched.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use sqlx::AnyConnection;

use crate::{
    bills,
    credits::{self, Account},
    db::{self, Pool, Text, Tx},
    entitlements,
    error::Result,
    events::{self, Event},
    products::{self, Product, Products},
    sales,
    services::Service,
};

/// Seconds of an hour: counters and charges are per hour.
pub const HOUR: i64 = 3600;

/// How long after its end an hour is charged: the instances flush their counts of the hour
/// within a minute of its end.
pub const SETTLE_SECS: i64 = 120;

/// The instance name of the hourly samples of storage.
pub const SAMPLE_INSTANCE: &str = "sample";

/// Billionths of a minor unit: the fraction a charge keeps for the next one.
const NANO: i128 = 1_000_000_000;

/// How long counts are kept, in seconds (400 days): the admin UI shows them.
pub const COUNTER_RETENTION_SECS: i64 = 400 * 86_400;

/// What is metered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Meter {
    /// Bytes relayed at the full rate, counted for the device's account.
    RelayBytes,
    /// Bytes of files sent to clients, counted for the account whose files they are.
    DownloadBytes,
    /// Bytes stored, sampled each hour: byte-hours, priced and included in GB-days.
    StorageGbDays,
    /// Requests of S3 (counted for the bucket's owner, the caller's account without a bucket),
    /// of WebDAV and the rest of the Nextcloud protocol, and of the web file UI.
    Requests,
}

impl Meter {
    /// Every meter, in the order they are shown.
    pub const ALL: [Self; 4] = [
        Self::RelayBytes,
        Self::DownloadBytes,
        Self::StorageGbDays,
        Self::Requests,
    ];

    /// Its name in the configuration, the database and APIs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RelayBytes => "relay_bytes",
            Self::DownloadBytes => "download_bytes",
            Self::StorageGbDays => "storage_gb_days",
            Self::Requests => "requests",
        }
    }

    /// The meter of a name.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|meter| meter.as_str() == name)
    }

    /// Whether its `unit` and `included` are sizes (`"1 GB"`, `"30 GB-days"`) rather than
    /// counts.
    pub const fn sized(self) -> bool {
        !matches!(self, Self::Requests)
    }

    /// The services whose usage it counts: the relay's traffic for `relay_bytes`, the file
    /// services' (the web files, WebDAV, S3) for the others. A product meters it only for the
    /// services it grants; storage is one amount over all three.
    pub const fn services(self) -> &'static [Service] {
        match self {
            Self::RelayBytes => &[Service::Relay],
            Self::DownloadBytes | Self::StorageGbDays | Self::Requests => {
                &[Service::Files, Service::Webdav, Service::S3]
            }
        }
    }
}

/// Byte-hours of a GB stored for a day: the counter's unit of storage is the byte-hour.
pub const GB_DAY: u64 = 1_000_000_000 * 24;

/// `[products.<slug>.meters.<meter>]`: the price of a meter.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeterConfig {
    /// The meter's name, the key of its table.
    #[serde(skip)]
    pub id: String,
    /// What a price is for: a size (`"1 GB"`), for `storage_gb_days` a size stored for a day
    /// (`"1 GB-day"`), or for `requests` a number of requests (`"10000"`).
    #[serde(deserialize_with = "quantity")]
    pub unit: String,
    /// What an account with an active entitlement of the product does not pay for each month:
    /// a size, a number of requests, or for `storage_gb_days` GB-days (`"300 GB-days"`: 10 GB
    /// for a month of 30 days). None by default.
    #[serde(default, deserialize_with = "optional_quantity")]
    pub included: Option<String>,
    /// The price of a unit in each currency, in minor units (`CNY = "0.80"`).
    #[serde(deserialize_with = "prices")]
    pub prices: BTreeMap<String, i64>,
}

impl MeterConfig {
    /// The meter, if its name is one.
    pub fn meter(&self) -> Option<Meter> {
        Meter::parse(&self.id)
    }

    /// A unit in the counter's own unit: bytes, byte-hours of storage, requests.
    pub fn unit_amount(&self) -> Option<u64> {
        let amount = parse_quantity(self.meter()?, &self.unit).ok()?;
        (amount > 0).then_some(amount)
    }

    /// What is included a month, in the counter's own unit: bytes, byte-hours of storage,
    /// requests.
    pub fn included_amount(&self) -> u64 {
        match (self.meter(), &self.included) {
            (Some(meter), Some(text)) => parse_quantity(meter, text).unwrap_or(0),
            _ => 0,
        }
    }

    /// The price of a unit in `currency`, in minor units.
    pub fn price(&self, currency: &str) -> Option<i64> {
        self.prices.get(currency).copied()
    }
}

/// A unit or an included amount of `meter`, in the counter's unit: a size in bytes, GB-days
/// (`"30 GB-days"`, `"1 GB-day"`) in byte-hours for storage, else a whole number of requests.
pub fn parse_quantity(meter: Meter, text: &str) -> std::result::Result<u64, String> {
    match meter {
        Meter::StorageGbDays => {
            let trimmed = text.trim();
            let size = trimmed
                .strip_suffix("-days")
                .or_else(|| trimmed.strip_suffix("-day"))
                .ok_or_else(|| {
                    format!(
                        "must be a size stored for days, like \"1 GB-day\" or \"300 GB-days\", \
                         got {text:?}"
                    )
                })?;
            products::parse_size(size)?
                .checked_mul(24)
                .ok_or_else(|| format!("is too large, got {text:?}"))
        }
        Meter::RelayBytes | Meter::DownloadBytes => products::parse_size(text),
        Meter::Requests => text
            .trim()
            .parse()
            .map_err(|_| format!("must be a number of requests like \"10000\", got {text:?}")),
    }
}

/// A quantity written as a string (`"1 GB"`) or a number (`10000`), kept as text.
fn quantity<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Written {
        Text(String),
        Number(u64),
    }
    Ok(match Written::deserialize(deserializer)? {
        Written::Text(text) => text,
        Written::Number(number) => number.to_string(),
    })
}

fn optional_quantity<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    quantity(deserializer).map(Some)
}

fn prices<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, i64>, D::Error> {
    BTreeMap::<String, String>::deserialize(deserializer)?
        .into_iter()
        .map(|(currency, text)| {
            sales::parse_price(&text)
                .map(|price| (currency, price))
                .map_err(D::Error::custom)
        })
        .collect()
}

/// Checks the meters of `product` ([`crate::products::Products::validate`], which checks that
/// no two products meter the same usage).
pub(crate) fn validate(product: &Product, fail: &mut impl FnMut(String)) {
    if product.meters.is_empty() {
        return;
    }
    let slug = &product.slug;
    let Some(sale) = &product.sale else {
        fail(format!(
            "[products.{slug}.meters]: meters need a sale, [products.{slug}.sale], whose \
             currencies price them"
        ));
        return;
    };
    for config in &product.meters {
        let table = format!("[products.{slug}.meters.{}]", config.id);
        let Some(meter) = config.meter() else {
            fail(format!(
                "{table}: the meters are relay_bytes, download_bytes, storage_gb_days and \
                 requests"
            ));
            continue;
        };
        if !meter
            .services()
            .iter()
            .any(|service| product.grants_service(*service))
        {
            let services = meter
                .services()
                .iter()
                .map(|service| service.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            fail(format!(
                "{table}: a product meters the usage of the services it grants; {} counts that \
                 of {services}, and [products.{slug}] services names none of them",
                config.id
            ));
        }
        match parse_quantity(meter, &config.unit) {
            Ok(0) => fail(format!("{table}: unit must be more than 0")),
            Ok(_) => {}
            Err(message) => fail(format!("{table}: unit {message}")),
        }
        if let Some(included) = &config.included
            && let Err(message) = parse_quantity(meter, included)
        {
            fail(format!("{table}: included {message}"));
        }
        if config.prices.is_empty() {
            fail(format!(
                "{table}: give a price in a currency of the sale, prices.<CURRENCY> = \"0.80\""
            ));
        }
        for currency in config.prices.keys() {
            if sale.price_list(currency).is_none() {
                fail(format!(
                    "{table}: prices.{currency}: the sale has no price list in {currency}"
                ));
            }
        }
    }
}

/// The counters of [`Counters`], by account, service and meter.
type Slots = HashMap<(i64, Service, Meter), Arc<AtomicU64>>;

/// What [`Counters`] counts: the product that meters each meter of each service.
type Routes = BTreeMap<(Service, Meter), Arc<str>>;

/// Counts in memory, per account, service and meter, until [`flush`] writes them under the
/// product that meters them: cheap to clone and to add to from any thread. It counts only the
/// meters a product with meters prices for a service it grants ([`Counters::new`]).
#[derive(Debug, Clone, Default)]
pub struct Counters {
    slots: Arc<Mutex<Slots>>,
    routes: Arc<Routes>,
}

/// The counter of one account, service and meter, for a hot path that adds often (a relay
/// connection).
#[derive(Debug, Clone)]
pub struct Slot(Arc<AtomicU64>);

impl Slot {
    /// Adds `amount`.
    pub fn add(&self, amount: u64) {
        self.0.fetch_add(amount, Ordering::Relaxed);
    }
}

/// What [`Counters::take`] took of one account, service and meter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Count {
    pub user_id: i64,
    /// The service the usage went through.
    pub service: Service,
    /// The product that meters it.
    pub product: Arc<str>,
    pub meter: Meter,
    pub amount: u64,
}

impl Counters {
    /// Counters of the meters `products` price: each meter of a product with meters, for each
    /// service of the meter the product grants. Storage is sampled ([`sample_storage`]), never
    /// counted.
    pub fn new(products: &Products) -> Self {
        let mut routes = Routes::new();
        for product in products.metered() {
            let slug: Arc<str> = Arc::from(product.slug.as_str());
            for config in &product.meters {
                let Some(meter) = config
                    .meter()
                    .filter(|meter| *meter != Meter::StorageGbDays)
                else {
                    continue;
                };
                for service in meter.services() {
                    if product.grants_service(*service) {
                        routes
                            .entry((*service, meter))
                            .or_insert_with(|| Arc::clone(&slug));
                    }
                }
            }
        }
        Self {
            slots: Arc::default(),
            routes: Arc::new(routes),
        }
    }

    /// Whether `meter` of `service` is counted.
    pub fn counts(&self, service: Service, meter: Meter) -> bool {
        self.routes.contains_key(&(service, meter))
    }

    /// Whether these counters count anything.
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// The counter of `user_id`'s `meter` of `service`, if it is counted.
    pub fn slot(&self, user_id: i64, service: Service, meter: Meter) -> Option<Slot> {
        if !self.counts(service, meter) {
            return None;
        }
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        Some(Slot(Arc::clone(
            slots
                .entry((user_id, service, meter))
                .or_insert_with(|| Arc::new(AtomicU64::new(0))),
        )))
    }

    /// Adds `amount` to `user_id`'s `meter` of `service`, if it is counted.
    pub fn add(&self, user_id: i64, service: Service, meter: Meter, amount: u64) {
        if amount > 0
            && let Some(slot) = self.slot(user_id, service, meter)
        {
            slot.add(amount);
        }
    }

    /// Takes what was counted since the last take, and forgets counters nobody holds that
    /// counted nothing.
    pub fn take(&self) -> Vec<Count> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let mut counts = Vec::new();
        slots.retain(|(user_id, service, meter), counter| {
            let amount = counter.swap(0, Ordering::Relaxed);
            if amount > 0
                && let Some(product) = self.routes.get(&(*service, *meter))
            {
                counts.push(Count {
                    user_id: *user_id,
                    service: *service,
                    product: Arc::clone(product),
                    meter: *meter,
                    amount,
                });
            }
            amount > 0 || Arc::strong_count(counter) > 1
        });
        counts.sort_by_key(|count| (count.user_id, count.service, count.meter));
        counts
    }

    /// Gives `counts` back, after they could not be written.
    pub fn give_back(&self, counts: &[Count]) {
        for count in counts {
            self.add(count.user_id, count.service, count.meter, count.amount);
        }
    }
}

/// The start of the hour of `at`.
pub fn hour_of(at: i64) -> i64 {
    at.div_euclid(HOUR) * HOUR
}

/// The month of `at` in the time zone `offset` seconds east of UTC: its start and end, as UNIX
/// seconds.
pub fn month_of(at: i64, offset: i64) -> (i64, i64) {
    const DAY: i64 = 86_400;
    let local = at + offset;
    let (year, month, _) = entitlements::civil_from_days(local.div_euclid(DAY));
    let start = entitlements::days_from_civil(year, month, 1) * DAY;
    (start - offset, entitlements::add_months(start, 1) - offset)
}

/// The offset of the months of `product`'s meters: its sale's `utc_offset`.
pub fn offset_of(product: &Product) -> i64 {
    product.sale.as_ref().map_or(0, |sale| sale.utc_offset)
}

/// Writes the services metered usage grants ([`crate::services::metering_grant!`]) to
/// `metered_services`: each product with meters and its own `services`, with direct connections
/// when they include the relay. The server does it when it starts, after the migrations, so that
/// every check reads the configuration it runs with.
///
/// The books of metered usage written before several products could meter it (migration 0080)
/// name no product; the first product with meters, by slug, takes them over here.
pub async fn keep_services(pool: &Pool, products: &Products) -> Result<()> {
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query("DELETE FROM metered_services")
        .execute(&mut *tx)
        .await?;
    for product in products.metered() {
        for service in Service::ALL {
            if !product.grants_service(service) {
                continue;
            }
            sqlx::query("INSERT INTO metered_services (product, service) VALUES (?, ?)")
                .bind(&product.slug)
                .bind(service.as_str())
                .execute(&mut *tx)
                .await?;
        }
    }
    if let Some(product) = products.metered().next() {
        for table in [
            "billing_accounts",
            "credit_entries",
            "bills",
            "usage_charges",
            "usage_counters",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET product = ? WHERE product = ''"
            )))
            .bind(&product.slug)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Adds `counts` to the counters of `instance` for the hour starting at `hour`, each under the
/// product that meters it. Counts of accounts deleted meanwhile are dropped.
pub async fn flush(pool: &Pool, instance: &str, hour: i64, counts: &[Count]) -> Result<()> {
    if counts.is_empty() {
        return Ok(());
    }
    let mut tx = db::begin_immediate(pool).await?;
    for count in counts {
        let amount = i64::try_from(count.amount).unwrap_or(i64::MAX);
        let updated = sqlx::query(
            "UPDATE usage_counters SET amount = amount + ?, open = 1 \
             WHERE user_id = ? AND product = ? AND meter = ? AND hour = ? AND instance = ?",
        )
        .bind(amount)
        .bind(count.user_id)
        .bind(&*count.product)
        .bind(count.meter.as_str())
        .bind(hour)
        .bind(instance)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated == 0 {
            sqlx::query(
                "INSERT INTO usage_counters (user_id, product, meter, hour, instance, amount) \
                 SELECT id, ?, ?, ?, ?, ? FROM users WHERE id = ?",
            )
            .bind(&*count.product)
            .bind(count.meter.as_str())
            .bind(hour)
            .bind(instance)
            .bind(amount)
            .bind(count.user_id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Samples the storage of the accounts that pay the product metering storage
/// ([`Products::metering_storage`]) and are not at its free tier, for the hour starting at
/// `hour`: the bytes of their files, as byte-hours. Once per hour and account; an hour missed
/// (the server was down) is not charged. Returns how many accounts were sampled.
pub async fn sample_storage(pool: &Pool, products: &Products, hour: i64) -> Result<u64> {
    let Some(product) = products.metering_storage() else {
        return Ok(0);
    };
    let mut tx = db::begin_immediate(pool).await?;
    // The billing account of the product that pays: its own, or its postpaid organization's
    // (`billed_to!`).
    let sql = tx.backend().pick(
        concat!(
            "INSERT OR IGNORE INTO usage_counters (user_id, product, meter, hour, instance, \
             amount) SELECT s.user_id, ?, 'storage_gb_days', ?, ?, s.file_bytes \
             FROM storage_usage s JOIN users u ON u.id = s.user_id WHERE s.file_bytes > 0 \
             AND EXISTS (SELECT 1 FROM billing_accounts b WHERE b.product = ? AND b.user_id = ",
            crate::services::billed_to!("b.product"),
            " AND b.limited_since IS NULL)"
        ),
        concat!(
            "INSERT IGNORE INTO usage_counters (user_id, product, meter, hour, instance, \
             amount) SELECT s.user_id, ?, 'storage_gb_days', ?, ?, s.file_bytes \
             FROM storage_usage s JOIN users u ON u.id = s.user_id WHERE s.file_bytes > 0 \
             AND EXISTS (SELECT 1 FROM billing_accounts b WHERE b.product = ? AND b.user_id = ",
            crate::services::billed_to!("b.product"),
            " AND b.limited_since IS NULL)"
        ),
    );
    let sampled = sqlx::query(sql)
        .bind(&product.slug)
        .bind(hour)
        .bind(SAMPLE_INSTANCE)
        .bind(&product.slug)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(sampled)
}

/// What one meter of an account used in one hour, not yet charged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Used {
    meter: Meter,
    hour: i64,
    amount: i64,
}

/// What [`charge`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Charged {
    /// Accounts whose usage was charged (or settled without a charge).
    pub accounts: usize,
    /// The billing accounts (account and product) whose metered services fell to their free
    /// tier in this run.
    pub limited: Vec<(i64, String)>,
}

/// Charges the usage of the hours that ended at `now` ([`SETTLE_SECS`] after their end), of at
/// most `limit` accounts; the caller runs it again while it returns `limit` accounts. Each
/// account is charged in a transaction of its own (see the module's documentation).
pub async fn charge(pool: &Pool, products: &Products, now: i64, limit: i64) -> Result<Charged> {
    let last_hour = hour_of(now - SETTLE_SECS) - HOUR;
    let users: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT user_id FROM usage_counters WHERE open = 1 AND hour <= ? \
         ORDER BY user_id LIMIT ?",
    )
    .bind(last_hour)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut charged = Charged::default();
    for user_id in users {
        charged
            .limited
            .extend(charge_account(pool, products, user_id, last_hour, now).await?);
        charged.accounts += 1;
    }
    Ok(charged)
}

/// Charges what `user_id` used up to the hour `last_hour`, product by product. Returns the
/// billing accounts whose metered services fell to their free tier.
async fn charge_account(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    last_hour: i64,
    now: i64,
) -> Result<Vec<(i64, String)>> {
    let mut tx = db::begin_immediate(pool).await?;
    let rows: Vec<(Text, Text, i64, Text, i64, i64)> = sqlx::query_as(
        "SELECT product, meter, hour, instance, amount, charged FROM usage_counters \
         WHERE user_id = ? AND open = 1 AND hour <= ? ORDER BY hour",
    )
    .bind(user_id)
    .bind(last_hour)
    .fetch_all(&mut *tx)
    .await?;
    let mut used: BTreeMap<String, Vec<Used>> = BTreeMap::new();
    for (product, meter, hour, instance, amount, charged) in &rows {
        sqlx::query(
            "UPDATE usage_counters SET charged = ?, open = CASE WHEN amount > ? THEN 1 ELSE 0 \
             END WHERE user_id = ? AND product = ? AND meter = ? AND hour = ? AND instance = ?",
        )
        .bind(amount)
        .bind(amount)
        .bind(user_id)
        .bind(&product.0)
        .bind(&meter.0)
        .bind(hour)
        .bind(&instance.0)
        .execute(&mut *tx)
        .await?;
        let Some(meter) = Meter::parse(&meter.0) else {
            continue;
        };
        let amount = amount - charged;
        if amount <= 0 {
            continue;
        }
        let used = used.entry(product.0.clone()).or_default();
        match used
            .iter_mut()
            .find(|each| each.meter == meter && each.hour == *hour)
        {
            Some(each) => each.amount += amount,
            None => used.push(Used {
                meter,
                hour: *hour,
                amount,
            }),
        }
    }
    let mut limited = Vec::new();
    for (slug, used) in used {
        // Counts of a product that no longer meters are settled without a charge.
        let Some(product) = products
            .find(&slug)
            .filter(|product| !product.meters.is_empty())
        else {
            continue;
        };
        // A member of an organization that pays the product afterwards is charged on the
        // organization's account.
        let payer = crate::organizations::billed_to_in(&mut tx, user_id, &slug).await?;
        let Some(account) = credits::get_in(&mut tx, payer, &slug).await? else {
            continue;
        };
        if charge_in(&mut tx, product, &account, &used, now).await? {
            limited.push((account.user_id, slug));
        }
    }
    tx.commit().await?;
    Ok(limited)
}

/// A charge of one meter for one month of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MeterCharge {
    meter: Meter,
    month: (i64, i64),
    hour_from: i64,
    hour_to: i64,
    used: i64,
    included: i64,
    amount: i64,
    carry: i64,
}

/// Charges `used` of `account` (a billing account of `product`) by the meters of `product`
/// inside `tx`. Returns whether its metered services fell to their free tier.
async fn charge_in(
    tx: &mut Tx,
    product: &Product,
    account: &Account,
    used: &[Used],
    now: i64,
) -> Result<bool> {
    let offset = offset_of(product);
    let periods: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT starts_at, ends_at FROM entitlement_periods WHERE user_id = ? AND product = ?",
    )
    .bind(account.user_id)
    .bind(&product.slug)
    .fetch_all(&mut **tx)
    .await?;
    let entitled = |hour: i64| {
        periods
            .iter()
            .any(|(starts, ends)| *starts <= hour && hour < *ends)
    };
    let mut charges: Vec<MeterCharge> = Vec::new();
    for meter in Meter::ALL {
        let mut hours: Vec<&Used> = used.iter().filter(|each| each.meter == meter).collect();
        if hours.is_empty() {
            continue;
        }
        hours.sort_by_key(|each| each.hour);
        let config = product.meter(meter);
        let included = config.map_or(0, MeterConfig::included_amount);
        let included = i64::try_from(included).unwrap_or(i64::MAX);
        let mut carry = last_carry_in(tx, account, meter).await?;
        let mut index = 0;
        while index < hours.len() {
            let month = month_of(hours[index].hour, offset);
            let mut charge = MeterCharge {
                meter,
                month,
                hour_from: hours[index].hour,
                hour_to: hours[index].hour + HOUR,
                used: 0,
                included: 0,
                amount: 0,
                carry,
            };
            // The month's allowance, storage's GB-days included, for the hours an
            // entitlement of the product covers.
            let mut allowance = (included - included_in(tx, account, meter, month).await?).max(0);
            let mut billable: i64 = 0;
            while index < hours.len() && hours[index].hour < month.1 {
                let hour = hours[index];
                let free = if entitled(hour.hour) {
                    allowance.min(hour.amount)
                } else {
                    0
                };
                allowance -= free;
                charge.used += hour.amount;
                charge.included += free;
                billable += hour.amount - free;
                charge.hour_to = hour.hour + HOUR;
                index += 1;
            }
            let price = config
                .and_then(|config| Some((config.price(&account.currency)?, config.unit_amount()?)));
            if let Some((price, unit)) = price {
                let nano = i128::from(billable) * i128::from(price) * NANO
                    / i128::from(unit.max(1))
                    + i128::from(carry);
                charge.amount = i64::try_from(nano / NANO).unwrap_or(i64::MAX);
                carry = i64::try_from(nano % NANO).unwrap_or(0);
                charge.carry = carry;
            }
            charges.push(charge);
        }
    }
    let total: i64 = charges.iter().map(|charge| charge.amount).sum();
    let hour_from = charges.iter().map(|c| c.hour_from).min().unwrap_or(now);
    let hour_to = charges.iter().map(|c| c.hour_to).max().unwrap_or(now);
    // Postpaid: each month's charges go on that month's bill of the product (or the open one,
    // once that month's bill is issued). Prepaid: one entry of the product's ledger.
    let mut entry_id = None;
    let mut bill_ids: HashMap<(i64, i64), i64> = HashMap::new();
    if account.postpaid {
        let mut months: Vec<(i64, i64)> = charges.iter().map(|charge| charge.month).collect();
        months.sort_unstable();
        months.dedup();
        for month in months {
            let amount: i64 = charges
                .iter()
                .filter(|charge| charge.month == month)
                .map(|charge| charge.amount)
                .sum();
            let bill = bills::add_in(tx, account, month, amount, offset, now).await?;
            bill_ids.insert(month, bill);
        }
    } else if total > 0 {
        let entry = credits::charge_in(tx, account, total, hour_from, hour_to, now).await?;
        entry_id = Some(entry.id);
        if entry.low && !account.low() {
            events::queue_in(
                tx,
                account.user_id,
                &product.slug,
                &Event::CreditsLow {
                    balance: entry.balance,
                    currency: account.currency.clone(),
                },
                now,
            )
            .await?;
        }
    }
    for charge in &charges {
        let id = db::next_id(tx, "usage_charges").await?;
        sqlx::query(
            "INSERT INTO usage_charges (id, user_id, product, meter, hour_from, hour_to, used, \
             included, amount, currency, carry, entry_id, bill_id, at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(account.user_id)
        .bind(&product.slug)
        .bind(charge.meter.as_str())
        .bind(charge.hour_from)
        .bind(charge.hour_to)
        .bind(charge.used)
        .bind(charge.included)
        .bind(charge.amount)
        .bind(&account.currency)
        .bind(charge.carry)
        .bind(entry_id)
        .bind(bill_ids.get(&charge.month).copied())
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    let change = credits::refresh_in(tx, account.user_id, &product.slug, now).await?;
    Ok(change.is_some_and(|change| change.limited))
}

/// The fraction of a minor unit the last charge of `meter` of `account` left.
async fn last_carry_in(conn: &mut AnyConnection, account: &Account, meter: Meter) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT carry FROM usage_charges WHERE user_id = ? AND product = ? AND meter = ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(account.user_id)
    .bind(&account.product)
    .bind(meter.as_str())
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(0))
}

/// How much of `meter`'s included amount `account` used in `month`.
async fn included_in(
    conn: &mut AnyConnection,
    account: &Account,
    meter: Meter,
    month: (i64, i64),
) -> Result<i64> {
    let used: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(COALESCE(SUM(included), 0) AS SIGNED) FROM usage_charges \
         WHERE user_id = ? AND product = ? AND meter = ? \
         AND hour_from >= ? AND hour_from < ?",
    )
    .bind(account.user_id)
    .bind(&account.product)
    .bind(meter.as_str())
    .bind(month.0)
    .bind(month.1)
    .fetch_one(&mut *conn)
    .await?;
    Ok(used.unwrap_or(0))
}

/// What an account used of one meter of a product in one hour, as the counters have it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hourly {
    pub meter: Meter,
    /// The hour's start.
    pub hour: i64,
    /// Counted, in the meter's unit.
    pub amount: i64,
    /// Charged so far.
    pub charged: i64,
}

/// What `user_id` used of `product` per meter and hour from `since` on, latest first, at most
/// `limit` rows: each product's own, so another product's usage takes none of them.
pub async fn hourly(
    pool: &Pool,
    user_id: i64,
    product: &str,
    since: i64,
    limit: i64,
) -> Result<Vec<Hourly>> {
    let rows: Vec<(Text, i64, i64, i64)> = sqlx::query_as(
        "SELECT meter, hour, CAST(COALESCE(SUM(amount), 0) AS SIGNED), \
         CAST(COALESCE(SUM(charged), 0) AS SIGNED) FROM usage_counters \
         WHERE user_id = ? AND product = ? AND hour >= ? GROUP BY meter, hour \
         ORDER BY hour DESC, meter LIMIT ?",
    )
    .bind(user_id)
    .bind(product)
    .bind(since)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(meter, hour, amount, charged)| {
            Some(Hourly {
                meter: Meter::parse(&meter.0)?,
                hour,
                amount,
                charged,
            })
        })
        .collect())
}

/// What an account used and was charged of one meter over a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Total {
    pub meter: Meter,
    /// Used, in the meter's unit.
    pub used: i64,
    /// Of which the included amount took.
    pub included: i64,
    /// Charged, in minor units.
    pub amount: i64,
}

/// What the billing account of `user_id` and `product` was charged per meter for the hours
/// from `from` to `to`.
pub async fn totals(
    pool: &Pool,
    user_id: i64,
    product: &str,
    from: i64,
    to: i64,
) -> Result<Vec<Total>> {
    let rows: Vec<(Text, i64, i64, i64)> = sqlx::query_as(
        "SELECT meter, CAST(COALESCE(SUM(used), 0) AS SIGNED), \
         CAST(COALESCE(SUM(included), 0) AS SIGNED), CAST(COALESCE(SUM(amount), 0) AS SIGNED) \
         FROM usage_charges \
         WHERE user_id = ? AND product = ? AND hour_from >= ? AND hour_from < ? GROUP BY meter",
    )
    .bind(user_id)
    .bind(product)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    let mut totals: Vec<Total> = rows
        .into_iter()
        .filter_map(|(meter, used, included, amount)| {
            Some(Total {
                meter: Meter::parse(&meter.0)?,
                used,
                included,
                amount,
            })
        })
        .collect();
    totals.sort_by_key(|total| total.meter);
    Ok(totals)
}

/// Deletes counters older than [`COUNTER_RETENTION_SECS`] that were charged.
pub async fn purge(pool: &Pool, now: i64) -> Result<u64> {
    Ok(
        sqlx::query("DELETE FROM usage_counters WHERE hour < ? AND open = 0")
            .bind(now - COUNTER_RETENTION_SECS)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// A meter's usage in words: `"1.5 GB"`, `"3.2 GB-days"`, `"12000 requests"`.
pub fn format_usage(meter: Meter, amount: i64) -> String {
    let amount = amount.max(0);
    match meter {
        Meter::RelayBytes | Meter::DownloadBytes => format_bytes(amount),
        Meter::StorageGbDays => {
            // Byte-hours to GB-days, two decimals.
            let hundredths = i128::from(amount) * 100 / i128::from(GB_DAY);
            format!("{}.{:02} GB-days", hundredths / 100, hundredths % 100)
        }
        Meter::Requests => format!("{amount} requests"),
    }
}

/// Bytes in decimal units with one decimal: `"1.5 GB"`.
pub fn format_bytes(bytes: i64) -> String {
    let bytes = bytes.max(0);
    for (unit, size) in [
        ("TB", 1_000_000_000_000_i64),
        ("GB", 1_000_000_000),
        ("MB", 1_000_000),
        ("kB", 1_000),
    ] {
        if bytes >= size {
            let tenths = i128::from(bytes) * 10 / i128::from(size);
            return format!("{}.{} {unit}", tenths / 10, tenths % 10);
        }
    }
    format!("{bytes} B")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meters_have_names() {
        for meter in Meter::ALL {
            assert_eq!(Meter::parse(meter.as_str()), Some(meter));
        }
        assert_eq!(Meter::parse("bytes"), None);
    }

    #[test]
    fn months_follow_the_offset() {
        // 2027-01-31T20:00:00Z is 2027-02-01T04:00:00+08:00.
        let at = entitlements::days_from_civil(2027, 1, 31) * 86_400 + 20 * 3600;
        let (start, end) = month_of(at, 8 * 3600);
        assert_eq!(
            start,
            entitlements::days_from_civil(2027, 2, 1) * 86_400 - 8 * 3600
        );
        assert_eq!(
            end,
            entitlements::days_from_civil(2027, 3, 1) * 86_400 - 8 * 3600
        );
        let (start, _) = month_of(at, 0);
        assert_eq!(start, entitlements::days_from_civil(2027, 1, 1) * 86_400);
    }

    #[test]
    fn counters_take_what_was_added() {
        let relay: Arc<str> = Arc::from("relay-pack");
        let drive: Arc<str> = Arc::from("drive");
        let counters = Counters {
            slots: Arc::default(),
            routes: Arc::new(Routes::from([
                ((Service::Relay, Meter::RelayBytes), Arc::clone(&relay)),
                ((Service::S3, Meter::Requests), Arc::clone(&drive)),
                ((Service::Webdav, Meter::Requests), Arc::clone(&drive)),
            ])),
        };
        let slot = counters.slot(7, Service::Relay, Meter::RelayBytes).unwrap();
        slot.add(100);
        counters.add(7, Service::Relay, Meter::RelayBytes, 20);
        counters.add(8, Service::S3, Meter::Requests, 1);
        counters.add(8, Service::Webdav, Meter::Requests, 2);
        counters.add(9, Service::S3, Meter::Requests, 0);
        // Not counted: no product meters the web files' requests.
        assert!(counters.slot(8, Service::Files, Meter::Requests).is_none());
        counters.add(8, Service::Files, Meter::Requests, 5);
        let counts = counters.take();
        let count = |user_id, service, product: &Arc<str>, meter, amount| Count {
            user_id,
            service,
            product: Arc::clone(product),
            meter,
            amount,
        };
        assert_eq!(
            counts,
            [
                count(7, Service::Relay, &relay, Meter::RelayBytes, 120),
                count(8, Service::Webdav, &drive, Meter::Requests, 2),
                count(8, Service::S3, &drive, Meter::Requests, 1),
            ]
        );
        assert!(counters.take().is_empty());
        // The slot still counts; idle counters nobody holds are forgotten.
        slot.add(5);
        assert_eq!(counters.take()[0].amount, 5);
        drop(slot);
        assert!(counters.take().is_empty());
        assert!(counters.slots.lock().unwrap().is_empty());
        counters.give_back(&counts);
        assert_eq!(counters.take(), counts);
        assert!(Counters::default().is_empty());
    }

    #[test]
    fn usage_reads_in_units() {
        assert_eq!(format_bytes(1_500_000_000), "1.5 GB");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(
            format_usage(Meter::StorageGbDays, 3 * 1_000_000_000 * 24),
            "3.00 GB-days"
        );
        assert_eq!(format_usage(Meter::Requests, 12), "12 requests");
        assert_eq!(parse_quantity(Meter::Requests, "10000"), Ok(10_000));
        assert!(parse_quantity(Meter::Requests, "1 GB").is_err());
        assert_eq!(parse_quantity(Meter::RelayBytes, "1 GB"), Ok(1_000_000_000));
        assert_eq!(parse_quantity(Meter::StorageGbDays, "1 GB-day"), Ok(GB_DAY));
        assert_eq!(
            parse_quantity(Meter::StorageGbDays, "300 GB-days"),
            Ok(300 * GB_DAY)
        );
        assert!(parse_quantity(Meter::StorageGbDays, "10 GB").is_err());
    }
}
