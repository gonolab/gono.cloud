//! Free trials: a plan with `trial = true` costs nothing and is given once per account and
//! product (`trials_used`), as a grant with `source = trial`. A trial that needs a signed
//! auto-renewal first (`trial_mandate = true`, D36) starts when the buyer signed a mandate for
//! the plan it converts to (`converts_to`, [`crate::mandates`]): its grant's reference is the
//! mandate's number, its end is the mandate's first charge, and cancelling the mandate ends it.
//! An organization tries a product sold to organizations once, like an account (D43): its
//! holder account has the trial, which the payer starts.
//! The reminder mailed before a subscription ends tells of a trial's end too
//! ([`crate::sales::due_reminders`]). The product's plugin is asked whether the account may have
//! it (`may-buy`, free and without a channel) and may adjust its grant.

use std::net::IpAddr;

use crate::{
    audit::Actor,
    db::{self, Pool},
    entitlements::{self, Entitlement, NewGrant, Source},
    error::Result,
    hooks::{self, Purchase},
    products::{Plan, Product, Products},
};

/// Why a trial cannot start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The product has no such trial on offer.
    NoTrial,
    /// The account had a trial of the product.
    Used,
    /// The product's plugin refused it (`may-buy`).
    Plugin(hooks::Refusal),
}

impl Refusal {
    /// The code APIs answer with.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoTrial => "no_trial",
            Self::Used => "trial_used",
            Self::Plugin(_) => "refused",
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

/// The trials of `product` that need a signed auto-renewal, with the plan each converts to.
pub fn offered_with_mandate(product: &Product) -> impl Iterator<Item = (&Plan, &Plan)> {
    product
        .plans
        .iter()
        .filter(|plan| plan.trial && plan.trial_mandate)
        .filter_map(|plan| Some((plan, product.plan(plan.converts_to.as_deref()?)?)))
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
    asking: impl Into<hooks::Asking>,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<std::result::Result<Entitlement, Refusal>> {
    let asking = asking.into();
    let Some(config) = products.find(product) else {
        return Ok(Err(Refusal::NoTrial));
    };
    let Some(plan) = offered(config).find(|candidate| candidate.id == plan) else {
        return Ok(Err(Refusal::NoTrial));
    };
    if !may_try(pool, config, user_id).await? {
        return Ok(Err(Refusal::NoTrial));
    }
    let (organization, acting) = hooks::buyer_of(pool, user_id).await?;
    let purchase = Purchase {
        user_id,
        kind: hooks::OrderKind::Plan,
        plan: plan.id.clone(),
        tier: plan.tier.clone(),
        quantity: 1,
        channel: String::new(),
        amount: 0,
        currency: String::new(),
        client: asking.client,
        organization,
        acting,
        auto_renew: asking.auto_renew,
        coupon: None,
        language: asking.language,
    };
    if let Err(refusal) = hooks::may_buy(products, product, &purchase).await? {
        return Ok(Err(Refusal::Plugin(refusal)));
    }
    give(
        pool, products, user_id, config, plan, "", actor, client_ip, now,
    )
    .await
}

/// Whether account `user_id` may try `product`: any account, and an organization's holder
/// ([`crate::organizations`], D43) for a product sold to organizations, once per organization
/// and product like an account.
pub async fn may_try(pool: &Pool, product: &Product, user_id: i64) -> Result<bool> {
    if product.organizations {
        return Ok(true);
    }
    let mut conn = pool.acquire().await?;
    Ok(!crate::organizations::is_holder_in(&mut conn, user_id).await?)
}

/// Starts the trial `plan` of `product` that signing mandate `number` asked for, as
/// [`start`] does; the product's plugin was asked when the mandate was made.
pub async fn start_signed(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    product: &str,
    plan: &str,
    number: &str,
    now: i64,
) -> Result<std::result::Result<Entitlement, Refusal>> {
    let Some(config) = products.find(product) else {
        return Ok(Err(Refusal::NoTrial));
    };
    let Some((plan, _)) = offered_with_mandate(config).find(|(candidate, _)| candidate.id == plan)
    else {
        return Ok(Err(Refusal::NoTrial));
    };
    give(
        pool,
        products,
        user_id,
        config,
        plan,
        number,
        Actor::Server,
        None,
        now,
    )
    .await
}

/// Grants trial `plan` of `config` to `user_id` once, with reference `source_ref`.
#[allow(clippy::too_many_arguments)]
async fn give(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    config: &Product,
    plan: &Plan,
    source_ref: &str,
    actor: Actor,
    client_ip: Option<IpAddr>,
    now: i64,
) -> Result<std::result::Result<Entitlement, Refusal>> {
    let product = config.slug.as_str();
    let new = NewGrant {
        client_ip,
        source_ref,
        ..NewGrant::of(config, plan, Source::Trial, actor)
    };
    // The product's plugin adjusts the grant before the transaction.
    let adjust = entitlements::adjust_for(pool, products, user_id, &new, now).await?;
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
            adjust: adjust.as_ref(),
            ..new
        },
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Ok(entitlement))
}
