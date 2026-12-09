//! The subscriptions of one account to the licence-only products in the admin UI
//! ([`gono_server_core::entitlements`]), while the server issues licences.
//!
//! The user page shows each licence-only product with the account's subscription, its seats
//! and its grants, latest first. An admin grants a plan of the product's configuration
//! (`[products.<slug>.plans.<id>]`), which starts when the subscription ends (or now, if it
//! has), and sets the seats. Both are written to the audit log of the
//! account with [`Actor::Admin`]; a grant also with the client address.

use std::net::SocketAddr;

use axum::{
    Form,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse as _, Response},
};
use gono_server_core::{
    audit::Actor,
    db,
    entitlements::{self, Grant, MAX_SEATS, NewGrant, Source},
    products::Product,
    users::User,
};
use serde::Deserialize;

use super::{
    Admin, Halt, Session, admin, find_user, form_session, internal_error, pages, see_other,
    user_error,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::account::products::{offered, plan_name, plan_name_of},
    i18n::{Lang, Text, fill},
};

/// One licence-only product on the user page.
#[derive(Debug, Clone)]
pub struct ProductPanel {
    /// Its slug, for the URLs of its forms and element IDs.
    pub slug: String,
    pub name: String,
    /// "Yearly, paid until …", "Lapsed: paid until …" or "No subscription".
    pub plan: String,
    /// "1 of 5 devices".
    pub seats: String,
    /// The seats of the subscription, for the form.
    pub seats_limit: i64,
    /// The account has a subscription, so that its seats can be set.
    pub subscribed: bool,
    pub grants: Vec<GrantRow>,
    /// The plans an admin can grant: `(value, name)`.
    pub plans: Vec<(String, String)>,
}

/// One grant of a subscription.
#[derive(Debug, Clone)]
pub struct GrantRow {
    pub plan: String,
    /// "2026-12-07 → 2027-12-07".
    pub period: String,
    /// "Admin", "Code of batch launch", "Order …".
    pub source: String,
    /// "Granted 2026-12-07 (admin)".
    pub granted: String,
}

impl GrantRow {
    fn new(state: &AppState, t: &Text, product: &str, grant: &Grant) -> Self {
        let source = match grant.source.as_str() {
            "admin" => t.a_grant_by_admin.to_owned(),
            "code" => fill(t.a_grant_by_code, &[&grant.source_ref]),
            "order" => fill(t.a_grant_by_order, &[&grant.source_ref]),
            other => other.to_owned(),
        };
        Self {
            plan: plan_name_of(state, t, t.lang(), product, &grant.plan),
            period: format!(
                "{} → {}",
                pages::date(grant.starts_at),
                pages::date(grant.ends_at)
            ),
            source,
            granted: fill(
                t.a_grant_granted,
                &[&pages::date(grant.granted_at), &grant.actor],
            ),
        }
    }
}

/// The plans of `product` an admin can grant: `(value, name)`, the name with the tier's ID
/// when the product has several tiers. Trials are not granted.
fn plan_choices(t: &Text, product: &Product) -> Vec<(String, String)> {
    let tiers = product.tiers.len() > 1;
    product
        .plans
        .iter()
        // Trials are started, and credits bought: neither is granted as time here.
        .filter(|plan| !plan.trial && !plan.credits)
        .map(|plan| {
            let name = plan_name(t, t.lang(), plan);
            let name = if tiers {
                format!("{name} · {}", plan.tier)
            } else {
                name
            };
            (plan.id.clone(), name)
        })
        .collect()
}

/// The products part of the page of account `user_id`; `None` while the server issues no
/// licences.
pub(super) async fn user_view(
    state: &AppState,
    t: &Text,
    user_id: i64,
    now: i64,
) -> gono_server_core::Result<Option<Vec<ProductPanel>>> {
    if !offered(state) {
        return Ok(None);
    }
    let grace = crate::account_api::grace(state);
    let mut panels = Vec::new();
    for product in state.products.licence_only() {
        let slug = product.slug.as_str();
        let view =
            entitlements::product_view(&state.db, &state.products, user_id, slug, now).await?;
        let grants = entitlements::grants(&state.db, user_id, slug).await?;
        let plan = match &view.entitlement {
            Some(entitlement) if entitlement.perpetual => {
                let text = match now < entitlement.updates_end() {
                    true => t.prod_perpetual,
                    false => t.prod_perpetual_ended,
                };
                fill(text, &[&pages::date(entitlement.updates_end())])
            }
            Some(entitlement) if entitlement.is_active(now, grace) => fill(
                t.product_paid_until,
                &[
                    &plan_name_of(state, t, t.lang(), slug, &entitlement.plan),
                    &pages::date(entitlement.paid_until),
                ],
            ),
            Some(entitlement) => fill(t.product_lapsed, &[&pages::date(entitlement.paid_until)]),
            None => t.product_none.to_owned(),
        };
        let plan = match view
            .entitlement
            .as_ref()
            .filter(|entitlement| !entitlement.services.is_none())
        {
            Some(entitlement) => format!(
                "{plan} · {}",
                fill(
                    t.prod_services,
                    &[&crate::service_view::summary(t, entitlement.services)]
                )
            ),
            None => plan,
        };
        panels.push(ProductPanel {
            slug: slug.to_owned(),
            name: product.name(t.lang() == Lang::Zh).to_owned(),
            plan,
            seats: fill(
                t.product_seats,
                &[&view.seats_taken.to_string(), &view.seats_limit.to_string()],
            ),
            seats_limit: view.seats_limit,
            subscribed: view.entitlement.is_some(),
            grants: grants
                .iter()
                .map(|grant| GrantRow::new(state, t, slug, grant))
                .collect(),
            plans: plan_choices(t, product),
        });
    }
    Ok(Some(panels))
}

/// The admin, the session, the account and the licence-only product of a form post, or the
/// response to send instead (404 while the server issues no licences, or for another product).
async fn guard<'a>(
    state: &'a AppState,
    headers: &HeaderMap,
    name: &str,
    product: &str,
    csrf: &str,
) -> Result<(std::sync::Arc<Admin>, Session, User, &'a Product), Halt> {
    let admin = admin(state)?;
    if !offered(state) {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    }
    let session = form_session(state, &admin, headers, csrf).await?;
    let user = find_user(state, &admin, &session, name).await?;
    let Some(product) = state.products.licence_only_product(product) else {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    };
    Ok((admin, session, user, product))
}

/// The form of `POST <admin>/users/<name>/entitlements/<product>/grant`.
#[derive(Deserialize)]
pub(super) struct GrantForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    plan: String,
}

/// `POST <admin>/users/<name>/entitlements/<product>/grant`.
pub(super) async fn grant(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((name, product)): Path<(String, String)>,
    Form(form): Form<GrantForm>,
) -> Response {
    let (admin, session, user, product) =
        match guard(&state, &headers, &name, &product, &form.csrf).await {
            Ok(found) => found,
            Err(halt) => return *halt,
        };
    let t = session.chrome.t;
    let Some(plan) = product
        .plan(form.plan.trim())
        .filter(|plan| !plan.trial && !plan.credits)
    else {
        return user_error(
            &state,
            &admin,
            &session,
            &user,
            StatusCode::BAD_REQUEST,
            t.a_err_plan.to_owned(),
        )
        .await;
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let new = NewGrant {
        client_ip: Some(client),
        ..NewGrant::of(product, plan, Source::Admin, Actor::Admin)
    };
    match entitlements::grant(&state.db, &state.products, user.id, &new, db::unix_now()).await {
        Ok((entitlement, _)) => {
            tracing::info!(
                by = %session.user.username,
                user = %user.username,
                product = %product.slug,
                plan = %plan.id,
                paid_until = entitlement.paid_until,
                "admin granted a plan"
            );
            see_other(&format!(
                "{}?done=granted",
                admin.user_url(user.username.as_str())
            ))
        }
        Err(err) => internal_error(&session.chrome, &err),
    }
}

/// The form of `POST <admin>/users/<name>/entitlements/<product>/seats`.
#[derive(Deserialize)]
pub(super) struct SeatsForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    seats: String,
}

/// `POST <admin>/users/<name>/entitlements/<product>/seats`: 1 to [`MAX_SEATS`]. Fewer seats
/// take none away: devices that hold one keep it.
pub(super) async fn set_seats(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((name, product)): Path<(String, String)>,
    Form(form): Form<SeatsForm>,
) -> Response {
    let (admin, session, user, product) =
        match guard(&state, &headers, &name, &product, &form.csrf).await {
            Ok(found) => found,
            Err(halt) => return *halt,
        };
    let t = session.chrome.t;
    let seats = match form.seats.trim().parse::<i64>() {
        Ok(seats) if (1..=MAX_SEATS).contains(&seats) => seats,
        _ => {
            let error = fill(t.a_err_seats, &[&MAX_SEATS.to_string()]);
            return user_error(
                &state,
                &admin,
                &session,
                &user,
                StatusCode::BAD_REQUEST,
                error,
            )
            .await;
        }
    };
    match entitlements::set_seats(
        &state.db,
        &state.products,
        user.id,
        &product.slug,
        seats,
        Actor::Admin,
        db::unix_now(),
    )
    .await
    {
        Ok(Some(_)) => {
            tracing::info!(
                by = %session.user.username,
                user = %user.username,
                product = %product.slug,
                seats,
                "admin set the seats of a subscription"
            );
            see_other(&format!(
                "{}?done=seats",
                admin.user_url(user.username.as_str())
            ))
        }
        Ok(None) => {
            let error = fill(
                t.a_err_not_subscribed,
                &[product.name(t.lang() == Lang::Zh)],
            );
            user_error(&state, &admin, &session, &user, StatusCode::CONFLICT, error).await
        }
        Err(err) => internal_error(&session.chrome, &err),
    }
}
