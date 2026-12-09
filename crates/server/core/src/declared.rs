//! What the database holds that the configuration must declare (design 3), checked before the
//! database is migrated: `serve` does not start, and the management commands do not migrate,
//! while the check finds a reason to refuse. `gono-cloud config check --database` runs it alone,
//! which the installer does with a new release before it stops the old one.
//!
//! - **Products**: a product with licences, entitlements, codes or orders must be declared
//!   (`[products.<slug>]`). Left out, it would be a remote one, the default of unknown slugs:
//!   the devices of a licence-only product would lose their licences and turn into devices for
//!   remote access without a word.
//! - **A 3.x database** (one that met migration [`LAST_3X_MIGRATION`] at most, which 4.0 takes
//!   to its schema): 3.x sold licence-only products only, so every product with licences,
//!   entitlements or codes must be declared with `class = "licence-only"` (the class defaults
//!   to remote). Its entitlements and unredeemed codes name 3.x's fixed plans, `month`,
//!   `quarter` and `year` ([`PLANS_3X`]), which the product must declare too: a code of a plan
//!   the configuration lacks waits unredeemed, and an entitlement of one cannot be renewed at
//!   it. A plan declared with another length than 3.x gave it is only worth a warning: its
//!   unredeemed codes grant what it is now.
//!
//! The queries read only tables and columns that every release since 3.1.0 has, and only the
//! tables the database has, so that they work on a database that is not migrated yet.

use std::collections::BTreeMap;

use crate::{
    Result,
    db::{self, Pool, Text},
    products::{Length, Products},
};

/// The latest migration of the 3.x releases: a database that met it at most is a 3.x one.
pub const LAST_3X_MIGRATION: i64 = 7;

/// The plans of 3.x, all of every product, with the calendar months each added.
pub const PLANS_3X: [(&str, u32); 3] = [("month", 1), ("quarter", 3), ("year", 12)];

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

/// A plan that a 3.x database names, of a declared product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedPlan {
    /// The product's slug.
    pub product: String,
    /// The plan's ID.
    pub plan: String,
    /// Entitlements whose latest grant was of it.
    pub entitlements: i64,
    /// Its codes not redeemed yet, of batches not disabled.
    pub codes: i64,
    /// The calendar months 3.x added for it; `None` for a plan 3.x did not have.
    pub months_3x: Option<u32>,
}

impl NamedPlan {
    /// Its counts for people: `3 entitlements, 10 unredeemed codes`.
    fn counts(&self) -> String {
        let counts: Vec<String> = [
            (self.entitlements, "entitlements"),
            (self.codes, "unredeemed codes"),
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
    /// Whether the database is a 3.x one, which the migrations take to 4.0's schema.
    pub from_3x: bool,
    /// Products with records that the configuration does not declare.
    pub undeclared: Vec<Records>,
    /// Products of a 3.x database with licences, entitlements or codes that the configuration
    /// declares other than licence-only.
    pub not_licence_only: Vec<Records>,
    /// Plans of declared products that a 3.x database names and the product does not declare.
    pub missing_plans: Vec<NamedPlan>,
    /// Plans of 3.x with unredeemed codes, declared with another length than 3.x gave them (or
    /// as a perpetual or credits plan).
    pub other_lengths: Vec<NamedPlan>,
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
        if !self.not_licence_only.is_empty() {
            let products: Vec<String> = self
                .not_licence_only
                .iter()
                .map(|records| format!("{} ({})", records.product, records.counts()))
                .collect();
            let first = &self.not_licence_only[0].product;
            refusals.push(format!(
                "the database, of a 3.x release, holds licences, entitlements or codes of \
                 products that the configuration declares as remote ones: {}. 3.x sold \
                 licence-only products only, and the class of a product defaults to remote, \
                 which would turn its devices into devices for remote access without their \
                 licences. Add class = \"licence-only\" to each ([products.{first}]), then try \
                 again.",
                products.join("; ")
            ));
        }
        if !self.missing_plans.is_empty() {
            let plans: Vec<String> = self
                .missing_plans
                .iter()
                .map(|plan| {
                    format!(
                        "[products.{}.plans.{}]{} ({})",
                        plan.product,
                        plan.plan,
                        plan.months_3x
                            .map(|months| format!(" with months = {months}"))
                            .unwrap_or_default(),
                        plan.counts()
                    )
                })
                .collect();
            refusals.push(format!(
                "the database, of a 3.x release, names plans that the products do not declare; \
                 declare {} (a plan need not be on sale), then try again. Codes of a plan the \
                 configuration lacks could not be redeemed, nor entitlements renewed at it.",
                plans.join(", ")
            ));
        }
        refusals
    }

    /// What is worth a warning but does not stop the start.
    pub fn warnings(&self) -> Vec<String> {
        self.other_lengths
            .iter()
            .map(|plan| {
                format!(
                    "plan {} of {} added {} months in 3.x and is declared otherwise now: its {} \
                     unredeemed codes will grant what it is now",
                    plan.plan,
                    plan.product,
                    plan.months_3x.unwrap_or_default(),
                    plan.codes
                )
            })
            .collect()
    }
}

/// Checks what the database of `pool` holds against `products`: see the module documentation.
/// Reads only; works on the schema of any release since 3.1.0, migrated or not.
pub async fn check(pool: &Pool, products: &Products) -> Result<Findings> {
    let Some(latest) = db::latest_migration(pool).await? else {
        // A database without the schema holds nothing yet.
        return Ok(Findings::default());
    };
    let mut findings = Findings {
        from_3x: latest <= LAST_3X_MIGRATION,
        ..Findings::default()
    };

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
    for (slug, records) in records {
        match products.find(&slug) {
            None => findings.undeclared.push(records),
            Some(product)
                if findings.from_3x
                    && !product.is_licence_only()
                    && records.licences + records.entitlements + records.code_batches > 0 =>
            {
                findings.not_licence_only.push(records);
            }
            Some(_) => {}
        }
    }
    if !findings.from_3x {
        return Ok(findings);
    }

    // The plans a 3.x database names: of its entitlements and of its codes still to redeem.
    let mut named: BTreeMap<(String, String), (i64, i64)> = BTreeMap::new();
    if db::has_table(pool, "entitlements").await? {
        let rows: Vec<(Text, Text, i64)> = sqlx::query_as(
            "SELECT product, plan, COUNT(*) FROM entitlements GROUP BY product, plan",
        )
        .fetch_all(pool)
        .await?;
        for (product, plan, count) in rows {
            named.entry((product.0, plan.0)).or_default().0 = count;
        }
    }
    if db::has_table(pool, "codes").await? {
        let rows: Vec<(Text, Text, i64)> = sqlx::query_as(
            "SELECT b.product, b.plan, COUNT(*) FROM codes c \
             JOIN code_batches b ON b.id = c.batch_id \
             WHERE c.redeemed_at IS NULL AND b.disabled_at IS NULL \
             GROUP BY b.product, b.plan",
        )
        .fetch_all(pool)
        .await?;
        for (product, plan, count) in rows {
            named.entry((product.0, plan.0)).or_default().1 = count;
        }
    }
    for ((slug, plan_id), (entitlements, codes)) in named {
        // An undeclared product is refused above already.
        let Some(product) = products.find(&slug) else {
            continue;
        };
        let months_3x = PLANS_3X
            .iter()
            .find(|(id, _)| *id == plan_id)
            .map(|(_, months)| *months);
        let named_plan = NamedPlan {
            product: slug,
            plan: plan_id,
            entitlements,
            codes,
            months_3x,
        };
        match (product.plan(&named_plan.plan), months_3x) {
            (None, _) => findings.missing_plans.push(named_plan),
            (Some(plan), Some(months))
                if codes > 0
                    && (plan.is_perpetual()
                        || plan.credits
                        || plan.length() != Length::Months(months)) =>
            {
                findings.other_lengths.push(named_plan);
            }
            (Some(_), _) => {}
        }
    }
    Ok(findings)
}
