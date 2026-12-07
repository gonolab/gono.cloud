//! The products tab of the account page: the licence-only products (`docs/account-api.md`),
//! each with the account's entitlement, its seats and the devices registered for it. A device
//! the user no longer uses is removed here: it is signed out, which frees its seat at once;
//! the token it holds stays valid until it expires, as with any sign-out.
//!
//! The tab is listed while this server issues licences (`[licence]`, which needs the account
//! service); otherwise it shows that the server does not offer it. It needs no service of the
//! account: an entitlement is granted, not turned on, and a device of a licence-only product
//! registers without direct connections.
//!
//! The tab also redeems activation codes ([`redeem_code`], [`crate::codes`]): a code adds its
//! plan to its product's subscription.

use std::net::SocketAddr;

use axum::{
    Form,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use gono_server_core::{
    audit::Actor,
    devices::{self, Device, EndpointId},
    entitlements::{self, Plan},
    products, sales,
};
use serde::Deserialize;

use super::{CsrfForm, Tab, form_visitor};
use crate::{
    app::AppState,
    client_ip::client_ip,
    codes::Outcome,
    files::{Visitor, internal, view::when},
    i18n::{Text, fill},
    web,
};

/// One licence-only product on the tab.
#[derive(Debug, Clone)]
pub struct ProductBlock {
    /// Its slug, for element IDs.
    pub slug: &'static str,
    pub name: String,
    /// "Yearly, paid until …", "Lapsed …" or "No subscription".
    pub plan: String,
    /// The entitlement is active (paid, or within the grace period).
    pub active: bool,
    /// "2 of 5 devices".
    pub seats: String,
    pub devices: Vec<ProductDeviceRow>,
    /// The purchase page, when the server sells the product ([`super::purchase`]).
    pub purchase: Option<String>,
    /// The notice that the subscription ends soon ([`ending`]).
    pub ending: Option<String>,
}

/// One registered device of a licence-only product.
#[derive(Debug, Clone)]
pub struct ProductDeviceRow {
    /// Endpoint ID, 64 hex digits (the URL of its removal).
    pub hex: String,
    pub name: String,
    /// "Windows · 1.2.0".
    pub what: String,
    pub short: String,
    /// "Licensed until …" while it holds a seat, else "No seat".
    pub licence: String,
    pub seated: bool,
    /// "Last seen …" or "Never connected".
    pub last_seen: String,
}

/// The server issues licences, so that the tab has something to show.
pub fn offered(state: &AppState) -> bool {
    state.connect.is_some() && state.licences.is_some()
}

/// The name of a plan.
pub(crate) fn plan_name(t: &Text, plan: Plan) -> &'static str {
    match plan {
        Plan::Month => t.plan_month,
        Plan::Quarter => t.plan_quarter,
        Plan::Year => t.plan_year,
    }
}

/// The blocks of the tab, or `None` while the server does not offer it ([`offered`]).
pub(super) async fn view(
    state: &AppState,
    visitor: &Visitor,
    now: i64,
) -> gono_server_core::Result<Option<Vec<ProductBlock>>> {
    if !offered(state) {
        return Ok(None);
    }
    let t = visitor.t();
    let lang = visitor.lang();
    let grace = crate::account_api::grace(state);
    let mut blocks = Vec::new();
    for product in products::licence_only() {
        let view =
            entitlements::product_view(&state.db, visitor.user.user_id, product, now).await?;
        let (plan, active) = match &view.entitlement {
            Some(entitlement) if entitlement.is_active(now, grace) => (
                fill(
                    t.product_paid_until,
                    &[
                        plan_name(t, entitlement.plan),
                        &when(lang, now, entitlement.paid_until).0,
                    ],
                ),
                true,
            ),
            Some(entitlement) => (
                fill(
                    t.product_lapsed,
                    &[&when(lang, now, entitlement.paid_until).0],
                ),
                false,
            ),
            None => (t.product_none.to_owned(), false),
        };
        let devices = view
            .devices
            .iter()
            .map(|entry| device_row(t, visitor, &entry.device, entry.licensed_until, now))
            .collect();
        blocks.push(ProductBlock {
            slug: product,
            name: crate::login_flow::product_name(product, lang),
            plan,
            active,
            seats: fill(
                t.product_seats,
                &[&view.seats_taken.to_string(), &view.seats_limit.to_string()],
            ),
            devices,
            purchase: super::purchase::sale(state, product)
                .map(|_| format!("{}/purchase/{product}", super::ACCOUNT)),
            ending: view
                .entitlement
                .as_ref()
                .and_then(|entitlement| ending(t, entitlement.paid_until, now)),
        });
    }
    Ok(Some(blocks))
}

/// The notice that a subscription paid until `paid_until` ends within
/// [`sales::REMIND_SECS`] ([`sales::ends_soon`]), the time the renewal reminder is mailed.
pub(super) fn ending(t: &Text, paid_until: i64, now: i64) -> Option<String> {
    sales::ends_soon(paid_until, now).then(|| {
        fill(
            t.product_ending,
            &[&(sales::REMIND_SECS / 86_400).to_string()],
        )
    })
}

fn device_row(
    t: &Text,
    visitor: &Visitor,
    device: &Device,
    licensed_until: Option<i64>,
    now: i64,
) -> ProductDeviceRow {
    let lang = visitor.lang();
    let platform = crate::login_flow::platform_name(&device.platform);
    ProductDeviceRow {
        hex: device.endpoint_id.to_hex(),
        name: device.name.clone(),
        what: if device.version.is_empty() {
            platform
        } else {
            format!("{platform} · {}", device.version)
        },
        short: device.endpoint_id.short(),
        licence: licensed_until.map_or_else(
            || t.product_no_seat.to_owned(),
            |until| fill(t.product_licensed_until, &[&when(lang, now, until).0]),
        ),
        seated: licensed_until.is_some(),
        last_seen: device.last_seen_at.map_or_else(
            || t.never_connected.to_owned(),
            |at| fill(t.last_seen, &[&when(lang, now, at).0]),
        ),
    }
}

/// `POST /account/devices/<endpoint id>/remove`: signs out a registered device of the
/// visitor's licence-only products, freeing its seat. Devices of remote products stop remote
/// access or are revoked on the direct connections tab instead; anything else is `404`.
pub async fn remove_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(hex): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Response {
    let visitor = match form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let Some(connect) = &state.connect else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(key) = EndpointId::parse(&hex) else {
        return crate::files::not_found(&visitor);
    };
    let device = match devices::find(&state.db, key).await {
        Ok(Some(device))
            if device.user_id == visitor.user.user_id
                && !products::is_remote(&device.product)
                && device.is_active() =>
        {
            device
        }
        Ok(_) => return crate::files::not_found(&visitor),
        Err(err) => return internal(&visitor, "device", &err),
    };
    match connect.sign_out(&device, Actor::User).await {
        Ok(_) => {
            tracing::info!(
                user = %visitor.user.username,
                device = %device.endpoint_id.short(),
                product = %device.product,
                "user removed a device"
            );
            Tab::Products.done("device-removed")
        }
        Err(err) => internal(&visitor, "remove a device", &err),
    }
}

/// The form of [`redeem_code`].
#[derive(Debug, Deserialize)]
pub struct RedeemForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    code: String,
}

/// `POST /account/codes/redeem`: redeems an activation code for the visitor's account. Back to
/// the tab with `?done=code-redeemed`, or with `?failed=` and what went wrong ([`failure`]).
pub async fn redeem_code(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<RedeemForm>,
) -> Response {
    let visitor = match form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    if !offered(&state) {
        return crate::files::not_found(&visitor);
    }
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let outcome = match crate::codes::redeem(
        &state,
        visitor.user.user_id,
        visitor.user.username.as_str(),
        &form.code,
        Actor::User,
        client,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => return internal(&visitor, "redeem a code", &err),
    };
    let failed = match outcome {
        Outcome::Redeemed { .. } => return Tab::Products.done("code-redeemed"),
        Outcome::Invalid => "code-invalid",
        Outcome::Used {
            by_this_account: true,
        } => "code-used-yours",
        Outcome::Used {
            by_this_account: false,
        } => "code-used",
        Outcome::RateLimited(_) => "code-rate-limited",
    };
    web::see_other(&format!("{}?failed={failed}", Tab::Products.path()), &[])
}

/// The error of `?failed=<failed>` on the tab, after [`redeem_code`].
pub(super) fn failure(t: &'static Text, failed: &str) -> Option<String> {
    let text = match failed {
        "code-invalid" => t.err_code_invalid,
        "code-used" => t.err_code_used,
        "code-used-yours" => t.err_code_used_yours,
        "code-rate-limited" => t.err_code_rate_limited,
        _ => return None,
    };
    Some(text.to_owned())
}
