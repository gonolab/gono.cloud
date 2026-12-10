//! What the database holds that the configuration must declare (design 3), checked before the
//! database is migrated: `serve` does not start, and the management commands do not migrate,
//! while the check finds a reason to refuse. `gono-cloud config check --database` runs it alone,
//! which the installer does with a new release before it stops the old one.
//!
//! A product with licences, entitlements, codes or orders must be declared
//! (`[products.<slug>]`). Left out, it would be a remote one, the default of unknown slugs: the
//! devices of a licence-only product would lose their licences and turn into devices for remote
//! access without a word.
//!
//! The queries read only tables and columns that every release since 4.0.0 has, and only the
//! tables the database has, so that they work on a database that is not migrated yet.

use std::collections::BTreeMap;

use crate::{
    Result,
    db::{self, Pool, Text},
    products::Products,
};

/// The records the database holds of a product.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Records {
    /// The product's slug.
    pub product: String,
    /// Devices that hold one of its licences.
    pub licences: i64,
    /// Entitlements to it, of accounts and organizations.
    pub entitlements: i64,
    /// Batches of its activation codes.
    pub code_batches: i64,
    /// Orders of it by accounts that exist (those of deleted accounts are only kept for the
    /// books).
    pub orders: i64,
}

impl Records {
    /// Its counts for people: `2 devices with a licence, 3 entitlements`.
    fn counts(&self) -> String {
        let counts: Vec<String> = [
            (self.licences, "devices with a licence"),
            (self.entitlements, "entitlements"),
            (self.code_batches, "batches of codes"),
            (self.orders, "orders"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
        counts.join(", ")
    }
}

/// What [`check`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Findings {
    /// Products with records that the configuration does not declare.
    pub undeclared: Vec<Records>,
}

impl Findings {
    /// Why the server must not start, nor the database be migrated, one reason per entry:
    /// empty when nothing stops them.
    pub fn refusals(&self) -> Vec<String> {
        let mut refusals = Vec::new();
        if !self.undeclared.is_empty() {
            let products: Vec<String> = self
                .undeclared
                .iter()
                .map(|records| format!("{} ({})", records.product, records.counts()))
                .collect();
            refusals.push(format!(
                "the database holds records of products that the configuration does not \
                 declare: {}. Without [products.<slug>] a product is a remote one, and the \
                 devices of a licence-only product would lose their licences. Declare each \
                 again (a product need not be on sale), then try again.",
                products.join("; ")
            ));
        }
        refusals
    }
}

/// Checks what the database of `pool` holds against `products`: see the module documentation.
/// Reads only; works on the schema of any release since 4.0.0, migrated or not.
pub async fn check(pool: &Pool, products: &Products) -> Result<Findings> {
    let mut findings = Findings::default();
    if db::latest_migration(pool).await?.is_none() {
        // A database without the schema holds nothing yet.
        return Ok(findings);
    }

    let mut records: BTreeMap<String, Records> = BTreeMap::new();
    for (table, filter) in [
        ("licences", ""),
        ("entitlements", ""),
        ("code_batches", ""),
        ("orders", " WHERE user_id > 0"),
    ] {
        if !db::has_table(pool, table).await? {
            continue;
        }
        let sql = format!("SELECT product, COUNT(*) FROM {table}{filter} GROUP BY product");
        let rows: Vec<(Text, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_all(pool)
            .await?;
        for (product, count) in rows {
            let entry = records.entry(product.0.clone()).or_insert_with(|| Records {
                product: product.0,
                ..Records::default()
            });
            match table {
                "licences" => entry.licences = count,
                "entitlements" => entry.entitlements = count,
                "code_batches" => entry.code_batches = count,
                _ => entry.orders = count,
            }
        }
    }
    findings.undeclared = records
        .into_values()
        .filter(|records| products.find(&records.product).is_none())
        .collect();
    Ok(findings)
}
