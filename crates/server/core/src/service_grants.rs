//! Service grants (template T3, design 5.4): while a period of an entitlement runs, its account
//! has the services of the period's tier and of its product (`services = ["relay"]` on
//! `[products.<slug>.tiers.<id>]` or `[products.<slug>]`), as if an admin had switched them on.
//!
//! - **Kept, not computed per request.** The services each entitlement grants now are rows of
//!   `service_grants` (account, service, product), so that every service check reads them in
//!   SQL next to the account's own switches, without the current time
//!   ([`crate::services::effective_user_columns`]). A grant of the relay grants direct
//!   connections with it, as the switches do.
//! - **When they change.** The rows of an entitlement are rewritten with its time line, in the
//!   transaction of every grant, refund and upgrade ([`refresh_in`], from
//!   `entitlements::relayout_in`), and when the time line reaches the next moment they change
//!   (`entitlements.services_at`): the server's job `service-grants` rewrites those every
//!   [`crate::service_grants::JOB_SECS`] ([`refresh_due`]), so a lapse takes effect within that
//!   time. The server rewrites every entitlement's rows when it starts ([`refresh_all`]), for
//!   a configuration whose tiers' services changed.
//! - **What runs.** Service grants follow the time line only: a period that runs. A perpetual
//!   licence (template T2) grants its tier's services during its update period, not for good,
//!   and the grace period of licence tokens does not extend them.
//! - **A lapse** closes the services at once, unless the account's own switches have them; the
//!   files of a lapsed file service are kept for the grace period of quotas (D18,
//!   [`crate::quota::review`]).

use std::collections::BTreeMap;

use sqlx::FromRow;

use crate::{
    db::{self, Pool, Text, Tx},
    entitlements,
    error::Result,
    products::{Product, Products},
    services::{Service, Services},
    timeline::{self, Period},
};

/// How often the server looks for entitlements whose service grants change, in seconds: the
/// longest a lapsed service stays open.
pub const JOB_SECS: u64 = 30;

/// The services `product` grants while a period of `tier` runs: the tier's and the product's,
/// normalized (the relay brings direct connections).
pub fn granted_by(product: &Product, tier: &str) -> Services {
    let mut services = Services::NONE;
    let tier_services = product
        .tier(tier)
        .map_or(&[][..], |tier| tier.services.as_slice());
    for name in product.services.iter().chain(tier_services) {
        if let Ok(service) = name.parse::<Service>() {
            services = services.with(service, true);
        }
    }
    services
}

/// Whether `product` grants any service through any of its tiers.
pub fn grants_any(product: &Product) -> bool {
    product
        .tiers
        .iter()
        .any(|tier| !granted_by(product, &tier.id).is_none())
}

/// A service an entitlement grants an account now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceGrant {
    /// The service.
    pub service: Service,
    /// The product whose entitlement grants it.
    pub product: String,
    /// The tier that runs.
    pub tier: String,
    /// When the stretch of the time line that grants it ends, UNIX seconds.
    pub ends_at: i64,
    /// The organization whose entitlement grants it through a seat the account holds
    /// ([`crate::organizations`]); `None` for the account's own.
    pub organization: Option<String>,
}

#[derive(FromRow)]
struct Row {
    service: Text,
    product: Text,
    tier: Text,
    ends_at: i64,
    organization: Option<Text>,
}

/// The services entitlements grant account `user_id` now, its own and those of seats of its
/// organization's ([`crate::services`]), in the order of [`Service::ALL`], then by product.
pub async fn of_user(pool: &Pool, user_id: i64) -> Result<Vec<ServiceGrant>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT service, product, tier, ends_at, NULL AS organization FROM service_grants \
         WHERE user_id = ? \
         UNION ALL SELECT g.service, g.product, g.tier, g.ends_at, o.name AS organization \
         FROM organization_seats s JOIN organizations o ON o.id = s.org_id \
         JOIN service_grants g ON g.user_id = o.holder_id AND g.product = s.product \
         WHERE s.user_id = ?",
    )
    .bind(user_id)
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let mut grants: Vec<ServiceGrant> = rows
        .into_iter()
        .filter_map(|row| {
            Some(ServiceGrant {
                service: row.service.0.parse().ok()?,
                product: row.product.0,
                tier: row.tier.0,
                ends_at: row.ends_at,
                organization: row.organization.map(|name| name.0),
            })
        })
        .collect();
    grants.sort_by(|a, b| a.service.cmp(&b.service).then(a.product.cmp(&b.product)));
    Ok(grants)
}

/// The services entitlements grant account `user_id` now, together.
pub async fn granted(pool: &Pool, user_id: i64) -> Result<Services> {
    Ok(of_user(pool, user_id)
        .await?
        .into_iter()
        .fold(Services::NONE, |services, grant| {
            services.with(grant.service, true)
        }))
}

/// What the time line `periods` of an entitlement to `product` grants at `now`: each service
/// with the end of the stretch of periods that grants it, the tier that runs, and the next
/// moment after `now` at which what it grants changes.
fn grants_at(
    product: &Product,
    periods: &[Period],
    now: i64,
) -> (BTreeMap<Service, i64>, Option<String>, Option<i64>) {
    let at = |moment: i64| {
        timeline::period_at(periods, moment)
            .map_or(Services::NONE, |period| granted_by(product, &period.tier))
    };
    let current = timeline::period_at(periods, now);
    let services = at(now);
    let mut ends = BTreeMap::new();
    for service in services.enabled() {
        // The stretch of adjoining periods from the current one on that grant the service.
        let mut end = now;
        for period in periods.iter().filter(|period| period.ends_at > now) {
            if period.starts_at > end || !granted_by(product, &period.tier).has(service) {
                break;
            }
            end = period.ends_at;
        }
        ends.insert(service, end);
    }
    let mut moments: Vec<i64> = periods
        .iter()
        .flat_map(|period| [period.starts_at, period.ends_at])
        .filter(|moment| *moment > now)
        .collect();
    moments.sort_unstable();
    moments.dedup();
    let next = moments.into_iter().find(|moment| at(*moment) != services);
    (ends, current.map(|period| period.tier.clone()), next)
}

/// Rewrites what the entitlement of `user_id` to `slug` (laid out as `periods`) grants at
/// `now` inside `tx`: its rows of `service_grants` and `entitlements.services_at`. `product` is
/// its configuration; a product the configuration no longer declares grants nothing.
pub(crate) async fn refresh_in(
    tx: &mut Tx,
    product: Option<&Product>,
    user_id: i64,
    slug: &str,
    periods: &[Period],
    now: i64,
) -> Result<()> {
    let (ends, tier, next) = match product.filter(|product| grants_any(product)) {
        Some(product) => grants_at(product, periods, now),
        None => (BTreeMap::new(), None, None),
    };
    sqlx::query("DELETE FROM service_grants WHERE user_id = ? AND product = ?")
        .bind(user_id)
        .bind(slug)
        .execute(&mut **tx)
        .await?;
    if let Some(tier) = tier.filter(|_| !ends.is_empty()) {
        let values = vec!["(?, ?, ?, ?, ?)"; ends.len()].join(", ");
        let sql = format!(
            "INSERT INTO service_grants (user_id, service, product, tier, ends_at) VALUES {values}"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for (service, ends_at) in &ends {
            query = query
                .bind(user_id)
                .bind(service.as_str())
                .bind(slug)
                .bind(&tier)
                .bind(*ends_at);
        }
        query.execute(&mut **tx).await?;
    }
    sqlx::query("UPDATE entitlements SET services_at = ? WHERE user_id = ? AND product = ?")
        .bind(next)
        .bind(user_id)
        .bind(slug)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Rewrites the service grants of the entitlement of `user_id` to `slug` at `now` in a
/// transaction of its own.
async fn refresh_one(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    slug: &str,
    now: i64,
) -> Result<()> {
    let mut tx = db::begin_immediate(pool).await?;
    let periods = entitlements::periods_in(&mut tx, user_id, slug).await?;
    refresh_in(&mut tx, products.find(slug), user_id, slug, &periods, now).await?;
    tx.commit().await?;
    Ok(())
}

/// Rewrites the service grants of the entitlements whose grants changed by `now`
/// (`entitlements.services_at` passed, or a granting stretch ended): at most `limit` of them.
/// Returns how many it rewrote. The server runs it every [`JOB_SECS`] under the lease
/// `service-grants`.
pub async fn refresh_due(pool: &Pool, products: &Products, now: i64, limit: i64) -> Result<usize> {
    let mut due: Vec<(i64, Text)> = sqlx::query_as(
        "SELECT user_id, product FROM entitlements \
         WHERE services_at IS NOT NULL AND services_at <= ? ORDER BY services_at LIMIT ?",
    )
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let ended: Vec<(i64, Text)> = sqlx::query_as(
        "SELECT DISTINCT user_id, product FROM service_grants WHERE ends_at <= ? LIMIT ?",
    )
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    for row in ended {
        if !due.contains(&row) {
            due.push(row);
        }
    }
    for (user_id, product) in &due {
        refresh_one(pool, products, *user_id, &product.0, now).await?;
    }
    Ok(due.len())
}

/// Rewrites the service grants of every entitlement that may grant a service at `now` (its
/// product grants some and its time has not ended) or held a grant: when the server starts,
/// since the configuration of tiers may have changed. Returns how many it rewrote.
pub async fn refresh_all(pool: &Pool, products: &Products, now: i64) -> Result<usize> {
    let mut entitlements: Vec<(i64, Text)> =
        sqlx::query_as("SELECT DISTINCT user_id, product FROM service_grants")
            .fetch_all(pool)
            .await?;
    for product in products.iter().filter(|product| grants_any(product)) {
        let rows: Vec<(i64, Text)> = sqlx::query_as(
            "SELECT user_id, product FROM entitlements WHERE product = ? AND paid_until > ?",
        )
        .bind(&product.slug)
        .bind(now)
        .fetch_all(pool)
        .await?;
        for row in rows {
            if !entitlements.contains(&row) {
                entitlements.push(row);
            }
        }
    }
    for (user_id, product) in &entitlements {
        refresh_one(pool, products, *user_id, &product.0, now).await?;
    }
    Ok(entitlements.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn product() -> Products {
        Products::from_toml(
            r#"
            [products.drive]
            name = "Drive"
            class = "licence-only"
            services = ["files"]
            [products.drive.tiers.basic]
            rank = 1
            [products.drive.tiers.pro]
            rank = 2
            services = ["webdav", "relay"]
            [products.drive.plans.basic]
            tier = "basic"
            months = 1
            [products.drive.plans.pro]
            tier = "pro"
            months = 1
            "#,
        )
        .unwrap()
    }

    fn period(tier: &str, starts_at: i64, ends_at: i64) -> Period {
        Period {
            grant_id: starts_at,
            tier: tier.to_owned(),
            plan: tier.to_owned(),
            source: "admin".to_owned(),
            starts_at,
            ends_at,
        }
    }

    #[test]
    fn tiers_and_products_grant_services_normalized() {
        let products = product();
        let drive = products.find("drive").unwrap();
        assert_eq!(granted_by(drive, "basic").to_string(), "files");
        assert_eq!(
            granted_by(drive, "pro").to_string(),
            "files,webdav,direct,relay"
        );
        assert!(granted_by(drive, "gold").files);
        assert!(grants_any(drive));
    }

    #[test]
    fn grants_follow_the_time_line_and_name_their_next_change() {
        let products = product();
        let drive = products.find("drive").unwrap();
        // Pro until 200, basic until 300, then a gap, then pro again from 400 to 500.
        let periods = [
            period("pro", 100, 200),
            period("basic", 200, 300),
            period("pro", 400, 500),
        ];
        let (ends, tier, next) = grants_at(drive, &periods, 150);
        assert_eq!(tier.as_deref(), Some("pro"));
        assert_eq!(ends[&Service::Files], 300);
        assert_eq!(ends[&Service::Relay], 200);
        assert_eq!(ends[&Service::Direct], 200);
        assert_eq!(next, Some(200));
        let (ends, tier, next) = grants_at(drive, &periods, 250);
        assert_eq!(tier.as_deref(), Some("basic"));
        assert_eq!(ends.keys().copied().collect::<Vec<_>>(), [Service::Files]);
        assert_eq!(next, Some(300));
        let (ends, tier, next) = grants_at(drive, &periods, 350);
        assert!(ends.is_empty() && tier.is_none());
        assert_eq!(next, Some(400));
        let (ends, _, next) = grants_at(drive, &periods, 500);
        assert!(ends.is_empty());
        assert_eq!(next, None);
    }
}
