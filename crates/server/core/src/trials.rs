//! Free trials: a plan with `trial = true` costs nothing and is given once per account and
//! product (`trials_used`), as a grant with `source = trial`. A trial that needs a signed
//! auto-renewal first (`trial_mandate = true`) is not offered until automatic renewal exists;
//! `gono-cloud config check` says so. The reminder mailed before a subscription ends tells of a
//! trial's end too ([`crate::sales::due_reminders`]).

use std::net::IpAddr;

use crate::{
    audit::Actor,
    db::{self, Pool},
    entitlements::{self, Entitlement, NewGrant, Source},
    error::Result,
    products::{Plan, Product, Products},
};

/// Why a trial cannot start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The product has no such trial on offer.
    NoTrial,
    /// The account had a trial of the product.
    Used,
}

impl Refusal {
    /// The code APIs answer with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoTrial => "no_trial",
            Self::Used => "trial_used",
        }
    }
}

/// The trials of `product` on offer: plans with `trial = true` that need no mandate.
pub fn offered(product: &Product) -> impl Iterator<Item = &Plan> {
    product
        .plans
        .iter()
        .filter(|plan| plan.trial && !plan.trial_mandate)
}

/// The trial of `product` that `user_id` had, if any: its plan and when it started.
pub async fn used(pool: &Pool, user_id: i64, product: &str) -> Result<Option<(String, i64)>> {
    Ok(
        sqlx::query_as("SELECT plan, used_at FROM trials_used WHERE user_id = ? AND product = ?")
            .bind(user_id)
            .bind(product)
            .fetch_optional(pool)
            .await?,
    )
}

/// Starts the trial `plan` of `product` for `user_id`: the grant and the record that the
/// account had its trial, in one write transaction. Returns the entitlement afterwards.
#[allow(clippy::too_many_arguments)]
pub async fn start(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    plan: &str,
    actor: Actor,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<std::result::Result<Entitlement, Refusal>> {
    let Some(config) = products.find(product) else {
        return Ok(Err(Refusal::NoTrial));
    };
    let Some(plan) = offered(config).find(|candidate| candidate.id == plan) else {
        return Ok(Err(Refusal::NoTrial));
    };
    let mut tx = db::begin_immediate(pool).await?;
    let used: Option<String> =
        sqlx::query_scalar("SELECT plan FROM trials_used WHERE user_id = ? AND product = ?")
            .bind(user_id)
            .bind(product)
            .fetch_optional(&mut *tx)
            .await?;
    if used.is_some() {
        return Ok(Err(Refusal::Used));
    }
    sqlx::query("INSERT INTO trials_used (user_id, product, plan, used_at) VALUES (?, ?, ?, ?)")
        .bind(user_id)
        .bind(product)
        .bind(&plan.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let (entitlement, _) = entitlements::grant_in(
        &mut tx,
        user_id,
        &NewGrant {
            client_ip,
            ..NewGrant::of(config, plan, Source::Trial, actor)
        },
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(entitlement))
}
