//! Metered usage (D15, design 6.2): what accounts use of the server's services, counted per
//! account and hour, and charged hourly against prepaid credits ([`crate::credits`]) or onto
//! postpaid bills ([`crate::bills`]).
//!
//! - **Meters** ([`Meter`]): `relay_bytes`, the bytes a device relays at the full rate (the
//!   limited tier's traffic is free); `download_bytes`, the bytes of files sent to clients by S3,
//!   public links, WebDAV and the file UI, counted for the account whose files they are;
//!   `storage_gb_days`, the bytes stored, sampled hourly from `storage_usage`; `requests`, the
//!   requests of the S3 API, counted for the bucket's owner.
//! - **Counting.** The relay and the HTTP layers add to in-memory [`Counters`]; every minute
//!   each instance adds what it counted to `usage_counters` under its own name ([`flush`]), so
//!   that several instances never write one row (D33). A crash loses the minute not yet
//!   flushed, in the account's favour. Only a server whose configuration prices a meter counts.
//! - **Prices** (`[products.<slug>.meters.<meter>]`, [`MeterConfig`]): a price per `unit` in
//!   each currency of the product's sale, and an amount `included` while the account has an
//!   active entitlement of the product: a monthly allowance of bytes or requests, or for
//!   storage a size stored at no charge. Months run in the sale's `utc_offset`. One product of a
//!   server has meters: the account's usage is priced by it.
//! - **Charging** ([`charge`]): a job of one instance at a time (its lease) sums the counts of
//!   the hours that ended, prices them per meter, keeps the fraction of a minor unit for the
//!   next run, and charges the account: its credit balance, or the month's bill when an admin
//!   let it pay afterwards. Accounts without credits or postpaid are not charged: their counts
//!   are only kept, for the admin UI.
//! - **Organizations** ([`crate::organizations`]): while an admin lets an organization pay
//!   afterwards, its members' usage is charged on the organization's account (its holder's)
//!   instead of their own: onto its monthly bills, with the allowance of its own entitlement of
//!   the metered product, shared by the members, and its cap.
//! - **Services** ([`keep_services`], [`crate::services::metering_grant!`]): while its credits
//!   or postpaid terms pay for it, an account may use the metered product's services
//!   (`[products.<slug>] services`) without an admin's switch. When they stop paying (no
//!   credits left, the cap reached, a bill overdue) it falls to the free tier: direct
//!   connections with the relay at the limited rate, and its file services closed with the
//!   quota's grace period ([`crate::quota::Reason::Unfunded`]).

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
    services::{Service, Services},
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
    /// Bytes stored, sampled each hour: byte-hours, priced by the GB and day.
    StorageGbDays,
    /// Requests of the S3 API, counted for the bucket's owner (the caller's account without a
    /// bucket).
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

    /// Whether its `unit` and `included` are sizes (`"1 GB"`) rather than counts.
    pub const fn sized(self) -> bool {
        !matches!(self, Self::Requests)
    }
}

/// `[products.<slug>.meters.<meter>]`: the price of a meter.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeterConfig {
    /// The meter's name, the key of its table.
    #[serde(skip)]
    pub id: String,
    /// What a price is for: a size (`"1 GB"`; for `storage_gb_days`, a size stored for a day)
    /// or, for `requests`, a number of requests (`"10000"`).
    #[serde(deserialize_with = "quantity")]
    pub unit: String,
    /// What an account with an active entitlement of the product does not pay for: a size or
    /// number each month, or for `storage_gb_days` a size stored. None by default.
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
        let meter = self.meter()?;
        let amount = parse_quantity(meter, &self.unit).ok()?;
        let amount = if meter == Meter::StorageGbDays {
            amount.checked_mul(24)?
        } else {
            amount
        };
        (amount > 0).then_some(amount)
    }

    /// What is included: bytes or requests a month; bytes stored for storage.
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

/// A unit or an included amount of `meter`: a size for a sized meter, else a whole number.
pub fn parse_quantity(meter: Meter, text: &str) -> std::result::Result<u64, String> {
    if meter.sized() {
        products::parse_size(text)
    } else {
        text.trim()
            .parse()
            .map_err(|_| format!("must be a number of requests like \"10000\", got {text:?}"))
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

/// Checks the meters of `product` ([`crate::products::Products::validate`]).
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

/// The counters of [`Counters`], by account and meter.
type Slots = HashMap<(i64, Meter), Arc<AtomicU64>>;

/// Counts in memory, per account and meter, until [`flush`] writes them: cheap to clone and to
/// add to from any thread.
#[derive(Debug, Clone, Default)]
pub struct Counters(Arc<Mutex<Slots>>);

/// The counter of one account and meter, for a hot path that adds often (a relay connection).
#[derive(Debug, Clone)]
pub struct Slot(Arc<AtomicU64>);

impl Slot {
    /// Adds `amount`.
    pub fn add(&self, amount: u64) {
        self.0.fetch_add(amount, Ordering::Relaxed);
    }
}

/// What [`Counters::take`] took of one account and meter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Count {
    pub user_id: i64,
    pub meter: Meter,
    pub amount: u64,
}

impl Counters {
    /// The counter of `user_id` and `meter`.
    pub fn slot(&self, user_id: i64, meter: Meter) -> Slot {
        let mut slots = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Slot(Arc::clone(
            slots
                .entry((user_id, meter))
                .or_insert_with(|| Arc::new(AtomicU64::new(0))),
        ))
    }

    /// Adds `amount` to `user_id`'s `meter`.
    pub fn add(&self, user_id: i64, meter: Meter, amount: u64) {
        if amount > 0 {
            self.slot(user_id, meter).add(amount);
        }
    }

    /// Takes what was counted since the last take, and forgets counters nobody holds that
    /// counted nothing.
    pub fn take(&self) -> Vec<Count> {
        let mut slots = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut counts = Vec::new();
        slots.retain(|(user_id, meter), counter| {
            let amount = counter.swap(0, Ordering::Relaxed);
            if amount > 0 {
                counts.push(Count {
                    user_id: *user_id,
                    meter: *meter,
                    amount,
                });
            }
            amount > 0 || Arc::strong_count(counter) > 1
        });
        counts.sort_by_key(|count| (count.user_id, count.meter));
        counts
    }

    /// Gives `counts` back, after they could not be written.
    pub fn give_back(&self, counts: &[Count]) {
        for count in counts {
            self.add(count.user_id, count.meter, count.amount);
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
/// `metered_services`: the metered product's own `services`, with direct connections when they
/// include the relay; none without a metered product. The server does it when it starts, after
/// the migrations, so that every check reads the configuration it runs with.
pub async fn keep_services(pool: &Pool, products: &Products) -> Result<()> {
    let mut granted = Services::NONE;
    for name in products
        .metered()
        .map_or(&[][..], |product| &product.services[..])
    {
        if let Ok(service) = name.parse::<Service>() {
            granted = granted.with(service, true);
        }
    }
    let mut tx = db::begin_immediate(pool).await?;
    sqlx::query("DELETE FROM metered_services")
        .execute(&mut *tx)
        .await?;
    for service in granted.enabled() {
        sqlx::query("INSERT INTO metered_services (service) VALUES (?)")
            .bind(service.as_str())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Adds `counts` to the counters of `instance` for the hour starting at `hour`. Counts of
/// accounts deleted meanwhile are dropped.
pub async fn flush(pool: &Pool, instance: &str, hour: i64, counts: &[Count]) -> Result<()> {
    if counts.is_empty() {
        return Ok(());
    }
    let mut tx = db::begin_immediate(pool).await?;
    for count in counts {
        let amount = i64::try_from(count.amount).unwrap_or(i64::MAX);
        let updated = sqlx::query(
            "UPDATE usage_counters SET amount = amount + ?, open = 1 \
             WHERE user_id = ? AND meter = ? AND hour = ? AND instance = ?",
        )
        .bind(amount)
        .bind(count.user_id)
        .bind(count.meter.as_str())
        .bind(hour)
        .bind(instance)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated == 0 {
            sqlx::query(
                "INSERT INTO usage_counters (user_id, meter, hour, instance, amount) \
                 SELECT id, ?, ?, ?, ? FROM users WHERE id = ?",
            )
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

/// Samples the storage of the accounts that pay for metered usage and are not at their free
/// tier, for the hour starting at `hour`: the bytes of their files, as byte-hours. Once per
/// hour and account. Returns how many accounts were sampled.
pub async fn sample_storage(pool: &Pool, hour: i64) -> Result<u64> {
    let mut tx = db::begin_immediate(pool).await?;
    // The account that pays: its own, or its postpaid organization's (`billed_to!`).
    let sql = tx.backend().pick(
        concat!(
            "INSERT OR IGNORE INTO usage_counters (user_id, meter, hour, instance, amount) \
             SELECT s.user_id, 'storage_gb_days', ?, ?, s.file_bytes FROM storage_usage s \
             JOIN users u ON u.id = s.user_id JOIN billing_accounts b ON b.user_id = ",
            crate::services::billed_to!(),
            " WHERE s.file_bytes > 0 AND b.limited_since IS NULL"
        ),
        concat!(
            "INSERT IGNORE INTO usage_counters (user_id, meter, hour, instance, amount) \
             SELECT s.user_id, 'storage_gb_days', ?, ?, s.file_bytes FROM storage_usage s \
             JOIN users u ON u.id = s.user_id JOIN billing_accounts b ON b.user_id = ",
            crate::services::billed_to!(),
            " WHERE s.file_bytes > 0 AND b.limited_since IS NULL"
        ),
    );
    let sampled = sqlx::query(sql)
        .bind(hour)
        .bind(SAMPLE_INSTANCE)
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
    /// Accounts whose metered services fell to their free tier in this run.
    pub limited: Vec<i64>,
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
        if charge_account(pool, products, user_id, last_hour, now).await? {
            charged.limited.push(user_id);
        }
        charged.accounts += 1;
    }
    Ok(charged)
}

/// Charges what `user_id` used up to the hour `last_hour`. Returns whether its metered services
/// fell to their free tier.
async fn charge_account(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    last_hour: i64,
    now: i64,
) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let rows: Vec<(Text, i64, Text, i64, i64)> = sqlx::query_as(
        "SELECT meter, hour, instance, amount, charged FROM usage_counters \
         WHERE user_id = ? AND open = 1 AND hour <= ? ORDER BY hour",
    )
    .bind(user_id)
    .bind(last_hour)
    .fetch_all(&mut *tx)
    .await?;
    let mut used: Vec<Used> = Vec::new();
    for (meter, hour, instance, amount, charged) in &rows {
        sqlx::query(
            "UPDATE usage_counters SET charged = ?, open = CASE WHEN amount > ? THEN 1 ELSE 0 \
             END WHERE user_id = ? AND meter = ? AND hour = ? AND instance = ?",
        )
        .bind(amount)
        .bind(amount)
        .bind(user_id)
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
    // A member of a postpaid organization is charged on the organization's account.
    let payer = crate::organizations::billed_to_in(&mut tx, user_id).await?;
    let account = credits::get_in(&mut tx, payer).await?;
    let limited = match (account, products.metered()) {
        (Some(account), Some(product)) if !used.is_empty() => {
            charge_in(&mut tx, product, &account, &used, now).await?
        }
        _ => false,
    };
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

/// Charges `used` of `account` by the meters of `product` inside `tx`. Returns whether its
/// metered services fell to their free tier.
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
        let mut carry = last_carry_in(tx, account.user_id, meter).await?;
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
            let mut allowance = if meter == Meter::StorageGbDays {
                0
            } else {
                (included - included_in(tx, account.user_id, meter, month).await?).max(0)
            };
            let mut billable: i64 = 0;
            while index < hours.len() && hours[index].hour < month.1 {
                let hour = hours[index];
                let free = match (entitled(hour.hour), meter) {
                    (false, _) => 0,
                    (true, Meter::StorageGbDays) => included.min(hour.amount),
                    (true, _) => allowance.min(hour.amount),
                };
                if meter != Meter::StorageGbDays {
                    allowance -= free;
                }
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
    // Postpaid: each month's charges go on that month's bill (or the open one, once that month's
    // bill is issued). Prepaid: one entry of the ledger.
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
            "INSERT INTO usage_charges (id, user_id, meter, hour_from, hour_to, used, included, \
             amount, currency, carry, entry_id, bill_id, at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(account.user_id)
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
    let change = credits::refresh_in(tx, account.user_id, now).await?;
    Ok(change.is_some_and(|change| change.limited))
}

/// The fraction of a minor unit the last charge of `meter` of `user_id` left.
async fn last_carry_in(conn: &mut AnyConnection, user_id: i64, meter: Meter) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT carry FROM usage_charges WHERE user_id = ? AND meter = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(user_id)
    .bind(meter.as_str())
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(0))
}

/// How much of `meter`'s included amount `user_id` used in `month`.
async fn included_in(
    conn: &mut AnyConnection,
    user_id: i64,
    meter: Meter,
    month: (i64, i64),
) -> Result<i64> {
    let used: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(COALESCE(SUM(included), 0) AS SIGNED) FROM usage_charges \
         WHERE user_id = ? AND meter = ? \
         AND hour_from >= ? AND hour_from < ?",
    )
    .bind(user_id)
    .bind(meter.as_str())
    .bind(month.0)
    .bind(month.1)
    .fetch_one(&mut *conn)
    .await?;
    Ok(used.unwrap_or(0))
}

/// What an account used of one meter in one hour, as the counters have it.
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

/// What `user_id` used per meter and hour from `since` on, latest first, at most `limit` rows.
pub async fn hourly(pool: &Pool, user_id: i64, since: i64, limit: i64) -> Result<Vec<Hourly>> {
    let rows: Vec<(Text, i64, i64, i64)> = sqlx::query_as(
        "SELECT meter, hour, CAST(COALESCE(SUM(amount), 0) AS SIGNED), \
         CAST(COALESCE(SUM(charged), 0) AS SIGNED) FROM usage_counters \
         WHERE user_id = ? AND hour >= ? GROUP BY meter, hour ORDER BY hour DESC, meter LIMIT ?",
    )
    .bind(user_id)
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

/// What `user_id` was charged per meter for the hours from `from` to `to`.
pub async fn totals(pool: &Pool, user_id: i64, from: i64, to: i64) -> Result<Vec<Total>> {
    let rows: Vec<(Text, i64, i64, i64)> = sqlx::query_as(
        "SELECT meter, CAST(COALESCE(SUM(used), 0) AS SIGNED), \
         CAST(COALESCE(SUM(included), 0) AS SIGNED), CAST(COALESCE(SUM(amount), 0) AS SIGNED) \
         FROM usage_charges \
         WHERE user_id = ? AND hour_from >= ? AND hour_from < ? GROUP BY meter",
    )
    .bind(user_id)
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
            let hundredths = i128::from(amount) * 100 / (1_000_000_000 * 24);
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
        let counters = Counters::default();
        let slot = counters.slot(7, Meter::RelayBytes);
        slot.add(100);
        counters.add(7, Meter::RelayBytes, 20);
        counters.add(8, Meter::Requests, 1);
        counters.add(9, Meter::Requests, 0);
        let counts = counters.take();
        assert_eq!(
            counts,
            [
                Count {
                    user_id: 7,
                    meter: Meter::RelayBytes,
                    amount: 120
                },
                Count {
                    user_id: 8,
                    meter: Meter::Requests,
                    amount: 1
                },
            ]
        );
        assert!(counters.take().is_empty());
        // The slot still counts; idle counters nobody holds are forgotten.
        slot.add(5);
        assert_eq!(counters.take()[0].amount, 5);
        drop(slot);
        assert!(counters.take().is_empty());
        assert!(counters.0.lock().unwrap().is_empty());
        counters.give_back(&counts);
        assert_eq!(counters.take(), counts);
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
    }
}
