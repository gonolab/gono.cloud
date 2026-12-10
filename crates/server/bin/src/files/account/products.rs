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
    entitlements,
    products::{Length, Plan},
    sales,
};
use serde::Deserialize;

use super::{CsrfForm, Tab, form_visitor};
use crate::{
    app::AppState,
    client_ip::client_ip,
    codes::Outcome,
    files::{Visitor, internal, view::when},
    i18n::{Lang, Text, fill},
    web,
};

/// One licence-only product on the tab.
#[derive(Debug, Clone)]
pub struct ProductBlock {
    /// Its slug, for element IDs.
    pub slug: String,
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
    /// The services of this server the entitlement grants now: "Includes: Files, WebDAV".
    pub services: Option<String>,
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

/// The name of `plan` for people: its configured name, else one made from its length:
/// "Monthly", "Quarterly", "Yearly", or how long it runs ([`plan_length`]).
pub(crate) fn plan_name(t: &Text, lang: Lang, plan: &Plan) -> String {
    if let Some(name) = plan.configured_name(lang == Lang::Zh) {
        return name.to_owned();
    }
    if plan.is_perpetual() {
        return t.plan_perpetual.to_owned();
    }
    if plan.credits {
        return t.plan_credits.to_owned();
    }
    match plan.length() {
        Length::Months(1) => t.plan_month.to_owned(),
        Length::Months(3) => t.plan_quarter.to_owned(),
        Length::Months(12) => t.plan_year.to_owned(),
        length => plan_length(t, length),
    }
}

/// The name of plan `id` of `product`, which an entitlement, a grant or a batch of codes
/// names: as [`plan_name`], or its ID once the configuration no longer has it.
pub(crate) fn plan_name_of(
    state: &AppState,
    t: &Text,
    lang: Lang,
    product: &str,
    id: &str,
) -> String {
    state
        .products
        .plan(product, id)
        .map_or_else(|| id.to_owned(), |(_, plan)| plan_name(t, lang, plan))
}

/// How long a plan runs: "1 month", "12 months", "7 days".
pub(crate) fn plan_length(t: &Text, length: Length) -> String {
    match length {
        Length::Months(1) => t.buy_months_1.to_owned(),
        Length::Months(months) => fill(t.buy_months, &[&months.to_string()]),
        Length::Days(1) => t.buy_days_1.to_owned(),
        Length::Days(days) => fill(t.buy_days, &[&days.to_string()]),
    }
}

/// What a plan gives: how long it runs, or for a perpetual plan the licence and its months of
/// updates.
pub(crate) fn plan_term(t: &Text, plan: &Plan) -> String {
    match plan.is_perpetual() {
        true => fill(t.buy_perpetual, &[&plan_length(t, plan.length())]),
        false => plan_length(t, plan.length()),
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
    for product in state.products.licence_only() {
        let slug = product.slug.as_str();
        let view =
            entitlements::product_view(&state.db, &state.products, visitor.user.user_id, slug, now)
                .await?;
        let (plan, active) = match &view.entitlement {
            // A perpetual licence never lapses; its update period does.
            Some(entitlement) if entitlement.perpetual => {
                let until = when(lang, now, entitlement.updates_end()).0;
                let text = match now < entitlement.updates_end() {
                    true => t.prod_perpetual,
                    false => t.prod_perpetual_ended,
                };
                (fill(text, &[&until]), true)
            }
            Some(entitlement) if entitlement.is_active(now, grace) => {
                let name = plan_name_of(state, t, lang, slug, &entitlement.plan);
                let name = if entitlement.trial {
                    fill(t.product_trial, &[&name])
                } else {
                    name
                };
                // A seat of an organization's entitlement.
                let name = match &view.organization {
                    Some(organization) => {
                        format!("{name} · {}", fill(t.product_through_org, &[organization]))
                    }
                    None => name,
                };
                (
                    fill(
                        t.product_paid_until,
                        &[&name, &when(lang, now, entitlement.paid_until).0],
                    ),
                    true,
                )
            }
            Some(entitlement) => (
                fill(
                    t.product_lapsed,
                    &[&when(lang, now, entitlement.paid_until).0],
                ),
                false,
            ),
            None => (t.product_none.to_owned(), false),
        };
        let seats = fill(
            t.product_seats,
            &[&view.seats_taken.to_string(), &view.seats_limit.to_string()],
        );
        let devices = view
            .devices
            .iter()
            .map(|entry| device_row(t, visitor, &entry.device, entry.licensed_until, now))
            .collect();
        blocks.push(ProductBlock {
            slug: slug.to_owned(),
            name: product.name(lang == Lang::Zh).to_owned(),
            plan,
            active,
            seats: extra_seats(t, lang, view.entitlement.as_ref(), now)
                .map_or_else(|| seats.clone(), |extra| format!("{seats} · {extra}")),
            devices,
            purchase: super::purchase::on_sale(state, slug)
                .map(|_| format!("{}/purchase/{slug}", super::ACCOUNT)),
            ending: view
                .entitlement
                .as_ref()
                .filter(|entitlement| !entitlement.perpetual)
                .and_then(|entitlement| ending(t, entitlement.paid_until, now)),
            services: view
                .entitlement
                .as_ref()
                .filter(|entitlement| !entitlement.services.is_none())
                .map(|entitlement| {
                    fill(
                        t.prod_services,
                        &[&crate::service_view::summary(t, entitlement.services)],
                    )
                }),
        });
    }
    Ok(Some(blocks))
}

/// The add-on seats of an entitlement, while it has any: "2 add-on seats until …".
fn extra_seats(
    t: &Text,
    lang: Lang,
    entitlement: Option<&entitlements::Entitlement>,
    now: i64,
) -> Option<String> {
    let entitlement = entitlement?;
    let until = entitlement.extra_seats_until?;
    (entitlement.extra_seats > 0 && until > now).then(|| {
        fill(
            t.product_extra_seats,
            &[
                &entitlement.extra_seats.to_string(),
                &when(lang, now, until).0,
            ],
        )
    })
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
                && !state.products.is_remote(&device.product)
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
        None,
        gono_server_core::codes::Redeemer {
            actor: Actor::User,
            language: crate::payments::language(visitor.lang()).to_owned(),
        },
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
        // The plugin's own words: shown at once, never carried in the address.
        Outcome::Refused { message, .. } => {
            return super::show_error(&state, &visitor, Tab::Products, message).await;
        }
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

#[cfg(test)]
mod tests {
    use gono_server_core::products::Products;

    use super::*;

    #[test]
    fn plans_are_named_by_the_configuration_or_their_length() {
        let products = Products::from_toml(
            r#"
            [products.example-app]
            name = "Example App"
            class = "licence-only"
            [products.example-app.plans.month]
            months = 1
            [products.example-app.plans.half]
            months = 6
            [products.example-app.plans.week]
            days = 7
            [products.example-app.plans.day]
            days = 1
            [products.example-app.plans.year]
            months = 12
            name = "Annual"
            name_zh = "年付"
            "#,
        )
        .unwrap();
        let app = products.find("example-app").unwrap();
        let named = |lang: Lang, id: &str| plan_name(lang.t(), lang, app.plan(id).unwrap());
        let long = |lang: Lang, id: &str| plan_length(lang.t(), app.plan(id).unwrap().length());
        assert_eq!(named(Lang::En, "month"), "Monthly");
        assert_eq!(named(Lang::Zh, "month"), "按月");
        assert_eq!(named(Lang::En, "half"), "6 months");
        assert_eq!(named(Lang::En, "week"), "7 days");
        assert_eq!(named(Lang::Zh, "week"), "7 天");
        assert_eq!(named(Lang::En, "year"), "Annual");
        assert_eq!(named(Lang::Zh, "year"), "年付");
        assert_eq!(long(Lang::En, "month"), "1 month");
        assert_eq!(long(Lang::En, "year"), "12 months");
        assert_eq!(long(Lang::En, "day"), "1 day");
    }
}
