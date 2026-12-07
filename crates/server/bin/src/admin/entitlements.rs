//! The subscriptions of one account to the licence-only products in the admin UI
//! ([`gono_server_core::entitlements`]), while the server issues licences.
//!
//! The user page shows each licence-only product with the account's subscription, its seats
//! and its grants, latest first. An admin grants a plan, which starts when the subscription
//! ends (or now, if it has), and sets the seats. Both are written to the audit log of the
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
    entitlements::{self, Grant, MAX_SEATS, NewGrant, Plan, Source},
    products,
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
    files::account::products::{offered, plan_name},
    i18n::{Text, fill},
    login_flow::product_name,
};

/// One licence-only product on the user page.
#[derive(Debug, Clone)]
pub struct ProductPanel {
    /// Its slug, for the URLs of its forms and element IDs.
    pub slug: &'static str,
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
    pub plans: Vec<(&'static str, &'static str)>,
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
    fn new(t: &Text, grant: &Grant) -> Self {
        let source = match grant.source.as_str() {
            "admin" => t.a_grant_by_admin.to_owned(),
            "code" => fill(t.a_grant_by_code, &[&grant.source_ref]),
            "order" => fill(t.a_grant_by_order, &[&grant.source_ref]),
            other => other.to_owned(),
        };
        Self {
            plan: Plan::parse(&grant.plan)
                .map_or_else(|| grant.plan.clone(), |plan| plan_name(t, plan).to_owned()),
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

/// The plans an admin can grant: `(value, name)`.
fn plan_choices(t: &Text) -> Vec<(&'static str, &'static str)> {
    Plan::ALL
        .into_iter()
        .map(|plan| (plan.as_str(), plan_name(t, plan)))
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
    for product in products::licence_only() {
        let view = entitlements::product_view(&state.db, user_id, product, now).await?;
        let grants = entitlements::grants(&state.db, user_id, product).await?;
        let plan = match &view.entitlement {
            Some(entitlement) if entitlement.is_active(now, grace) => fill(
                t.product_paid_until,
                &[
                    plan_name(t, entitlement.plan),
                    &pages::date(entitlement.paid_until),
                ],
            ),
            Some(entitlement) => fill(t.product_lapsed, &[&pages::date(entitlement.paid_until)]),
            None => t.product_none.to_owned(),
        };
        panels.push(ProductPanel {
            slug: product,
            name: product_name(product, t.lang()),
            plan,
            seats: fill(
                t.product_seats,
                &[&view.seats_taken.to_string(), &view.seats_limit.to_string()],
            ),
            seats_limit: view.seats_limit,
            subscribed: view.entitlement.is_some(),
            grants: grants.iter().map(|grant| GrantRow::new(t, grant)).collect(),
            plans: plan_choices(t),
        });
    }
    Ok(Some(panels))
}

/// The admin, the session, the account and the licence-only product of a form post, or the
/// response to send instead (404 while the server issues no licences, or for another product).
async fn guard(
    state: &AppState,
    headers: &HeaderMap,
    name: &str,
    product: &str,
    csrf: &str,
) -> Result<(std::sync::Arc<Admin>, Session, User, &'static str), Halt> {
    let admin = admin(state)?;
    if !offered(state) {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    }
    let session = form_session(state, &admin, headers, csrf).await?;
    let user = find_user(state, &admin, &session, name).await?;
    let Some(product) = products::licence_only().find(|slug| *slug == product) else {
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
    let Some(plan) = Plan::parse(&form.plan) else {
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
        product,
        plan,
        source: Source::Admin,
        source_ref: "",
        actor: Actor::Admin,
        client_ip: Some(client),
    };
    match entitlements::grant(&state.db, user.id, &new, db::unix_now()).await {
        Ok((entitlement, _)) => {
            tracing::info!(
                by = %session.user.username,
                user = %user.username,
                product,
                plan = plan.as_str(),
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
        user.id,
        product,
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
                product,
                seats,
                "admin set the seats of a subscription"
            );
            see_other(&format!(
                "{}?done=seats",
                admin.user_url(user.username.as_str())
            ))
        }
        Ok(None) => {
            let error = fill(t.a_err_not_subscribed, &[&product_name(product, t.lang())]);
            user_error(&state, &admin, &session, &user, StatusCode::CONFLICT, error).await
        }
        Err(err) => internal_error(&session.chrome, &err),
    }
}
