//! Auto-renewal in the mini program (`docs/wechat-miniprogram.md`, "Auto-renewal";
//! `crate::renewals`): signing it, the trial that needs it, cancelling it and accepting a
//! higher price.
//!
//! | Request | What it does |
//! |---|---|
//! | `GET /gono/v1/wechat/products/<product>/renewal?currency=&organization=` | The account's auto-renewal of the product, the channels that sign it, and the trial that needs it. |
//! | `POST /gono/v1/wechat/products/<product>/renewal` `{plan, currency, coupon, channel, trial, organization, agree}` | Starts signing, once the user agreed to the terms: the first period's order (none for a trial) and the call the mini program makes. |
//! | `POST /gono/v1/wechat/products/<product>/renewal/check` `{mandate}` | Asks the channel whether it was signed (after the call). |
//! | `POST /gono/v1/wechat/products/<product>/renewal/cancel` `{mandate}` | Cancels it; the time paid stays. |
//! | `POST /gono/v1/wechat/products/<product>/renewal/accept` `{mandate}` | Accepts its higher price. |
//!
//! With `organization=true` (`"organization": true`) the payer reads and signs the
//! auto-renewal of the organization it pays for (D43); check, cancel and accept take the
//! organization's mandates as the payer's own.

use std::net::{IpAddr, SocketAddr};

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, Query, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    db,
    mandates::{self, EndReason, Mandate, Pays},
    organizations, trials,
    wechat::Account,
};
use gono_server_plugins::payment_types::{Action, Client};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    commerce::{buyer, checkout_error, openid, order_json, payment_json},
    database, error, json, parse, session_account, wechat_of,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    i18n::Lang,
    payments::Engine,
    renewals::{Sign, SignError, Signing},
};

/// The wire form of a mandate, with the end of the time paid of its product.
pub fn mandate_json(mandate: &Mandate, paid_until: Option<i64>) -> Value {
    json!({
        "id": mandate.id,
        "number": mandate.number,
        "product": mandate.product,
        "plan": mandate.plan,
        "channel": mandate.channel,
        "state": mandate.state.as_str(),
        "price": mandate.price,
        "new_price": mandate.new_price,
        "currency": mandate.currency,
        "trial": mandate.trial,
        "kind": mandate.pays.as_str(),
        "paid_until": paid_until,
        "created_at": mandate.created_at,
        "signed_at": mandate.signed_at,
        "ended_at": mandate.ended_at,
        "end_reason": mandate.end_reason.map(EndReason::as_str),
    })
}

/// The session's account and the client's address, or the response that ends the request.
async fn caller(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(Account, IpAddr), Box<Response>> {
    let wechat = wechat_of(state)?;
    let client = client_ip(peer.ip(), headers, &state.trusted_proxies);
    let account = session_account(state, &wechat, client, headers).await?;
    Ok((account, client))
}

/// The live mandate of `user_id` for `product` (pending, active or awaiting consent) as JSON,
/// or `null`.
async fn live_json(
    engine: &Engine,
    user_id: i64,
    product: &str,
) -> Result<Value, gono_server_core::Error> {
    let Some(mandate) = mandates::live(&engine.db, user_id, product).await? else {
        return Ok(Value::Null);
    };
    let paid_until = mandates::paid_until(
        &engine.db,
        &engine.products,
        user_id,
        product,
        db::unix_now(),
    )
    .await?;
    Ok(mandate_json(&mandate, Some(paid_until)))
}

/// The query of [`show`].
#[derive(Debug, Default, Deserialize)]
pub struct RenewalQuery {
    #[serde(default)]
    currency: String,
    /// The organization the account pays for.
    #[serde(default)]
    organization: bool,
}

/// `GET /gono/v1/wechat/products/<product>/renewal?currency=`: `renewal` (the account's live
/// auto-renewal of the product, or `null`), `channels` (`{channel, label}`, the sale's channels
/// that sign mandates in the currency; empty: auto-renewal is not offered), `currency`, and
/// `trial` (`{plan, converts_to, days, price}`, the trial that needs auto-renewal, if the account
/// had none).
pub async fn show(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<RenewalQuery>,
) -> Response {
    let (account, _) = match caller(&state, peer, &headers).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let buyer_id = match buyer(&state, account.user_id, query.organization).await {
        Ok(buyer_id) => buyer_id,
        Err(response) => return *response,
    };
    let wanted = Some(query.currency.as_str()).filter(|wanted| !wanted.is_empty());
    let Some(on_sale) = crate::files::account::purchase::on_sale_in(&state, &slug, wanted) else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let engine = Engine::of(&state);
    let mut channels = Vec::new();
    for channel in engine
        .mandate_channels(on_sale.sale, on_sale.currency)
        .await
    {
        let label = engine.channel_label(&channel, Lang::Zh).await;
        channels.push(json!({ "channel": channel, "label": label }));
    }
    let found = async {
        let renewal = live_json(&engine, buyer_id, &slug).await?;
        let tried = !trials::may_try(&state.db, on_sale.product, buyer_id).await?
            || trials::used(&state.db, buyer_id, &slug).await?.is_some();
        let trial = match tried {
            true => None,
            false => match trials::offered_with_mandate(on_sale.product).next() {
                Some((trial, plan)) => Some(json!({
                    "plan": trial.id,
                    "converts_to": plan.id,
                    "days": trial.length().approx_secs() / 86_400,
                    "price": mandates::renewal_price(
                        &state.db,
                        &state.products,
                        buyer_id,
                        &slug,
                        &plan.id,
                        on_sale.currency,
                        db::unix_now(),
                    )
                    .await?,
                })),
                None => None,
            },
        };
        Ok::<_, gono_server_core::Error>(json!({
            "renewal": renewal,
            "channels": channels,
            "currency": on_sale.currency,
            "trial": trial,
        }))
    }
    .await;
    match found {
        Ok(body) => json(StatusCode::OK, &body),
        Err(err) => database(&err, "read an auto-renewal"),
    }
}

/// The body of [`sign`].
#[derive(Debug, Deserialize)]
struct SignRequest {
    plan: String,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    coupon: Option<String>,
    channel: String,
    #[serde(default)]
    trial: Option<String>,
    /// For the organization the account pays for.
    #[serde(default)]
    organization: bool,
    /// The user ticked the box under the terms of auto-renewal, as the web's checkout asks
    /// (`renew_agree`).
    #[serde(default)]
    agree: bool,
}

/// `POST /gono/v1/wechat/products/<product>/renewal` `{plan, currency, coupon, channel,
/// trial, organization, agree}`: once the user agreed to the terms (`agree: true`), starts
/// auto-renewal of `plan` through `channel` (one of `channels`). The first
/// period is ordered at its quote (`coupon` counts for it only) and paid while signing; with
/// `trial` (the trial that needs auto-renewal, `plan` the plan it converts to) nothing is paid
/// and signing starts the trial. `201 {renewal, order, call}`: `call` is what the channel asks
/// the mini program to do (for WeChat Pay `{"requestPayment": {...}}` to pay and sign at once,
/// or `{"navigateToMiniProgram": {...}}` to sign); then [`check`]. `409` with `agree` (not
/// agreed), `renewing`, `free_first`, `trial_used`, `no_trial` or a checkout's refusals, `403
/// refused`, `503 channel_unavailable`.
pub async fn sign(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (account, client) = match caller(&state, peer, &headers).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let request: SignRequest = match parse(body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    // D28: nothing is signed before the user agreed to the terms the mini program shows.
    if !request.agree {
        return error(StatusCode::CONFLICT, "agree");
    }
    let Some(on_sale) = crate::files::account::purchase::on_sale(&state, &slug) else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let buyer_id = match buyer(&state, account.user_id, request.organization).await {
        Ok(buyer_id) => buyer_id,
        Err(response) => return *response,
    };
    let openid = match openid(&state, account.identity_id).await {
        Ok(openid) => openid,
        Err(response) => return *response,
    };
    let trial = request
        .trial
        .as_deref()
        .map(str::trim)
        .filter(|trial| !trial.is_empty());
    let sign = Sign {
        user_id: buyer_id,
        product: &slug,
        plan: &request.plan,
        currency: request.currency.as_deref().unwrap_or(on_sale.currency),
        coupon: request
            .coupon
            .as_deref()
            .map(str::trim)
            .filter(|typed| !typed.is_empty() && trial.is_none()),
        channel: &request.channel,
        method: None,
        trial,
        client: Client::MiniProgram,
        ip: client,
        openid: openid.as_deref(),
        lang: Lang::Zh,
    };
    let engine = Engine::of(&state);
    match engine.sign(&sign).await {
        Ok(Ok(Signing {
            mandate,
            order,
            action,
        })) => {
            let call = match &action {
                Action::ClientCall(_) => payment_json(&action),
                // Not for the mini program: the channel answered for a browser.
                Action::Qr(_) | Action::Redirect(_) => Value::Null,
            };
            json(
                StatusCode::CREATED,
                &json!({
                    "renewal": mandate_json(&mandate, None),
                    "order": order.as_ref().map(order_json),
                    "call": call,
                }),
            )
        }
        Ok(Err(SignError::Checkout(err))) => checkout_error(&err),
        Ok(Err(err)) => error(StatusCode::CONFLICT, err.as_str()),
        Err(err) => database(&err, "start auto-renewal"),
    }
}

/// The body of [`check`], [`cancel`] and [`accept`].
#[derive(Debug, Deserialize)]
struct MandateRequest {
    mandate: i64,
}

/// The mandate of the request, the account's (or its organization's) for `slug` and live, with
/// the client's address, or the response that ends the request.
async fn own_mandate(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
    slug: &str,
    body: Result<Bytes, BytesRejection>,
) -> Result<(Mandate, IpAddr), Box<Response>> {
    let (account, client) = caller(state, peer, headers).await?;
    let request: MandateRequest = parse(body)?;
    let found = async {
        let Some(mandate) = mandates::get(&state.db, request.mandate)
            .await?
            .filter(|mandate| {
                mandate.pays == Pays::Plan && mandate.product == slug && mandate.state.is_live()
            })
        else {
            return Ok(None);
        };
        // The account's own, or the organization's it pays for.
        Ok::<_, gono_server_core::Error>(
            organizations::acts_for(&state.db, account.user_id, mandate.user_id)
                .await?
                .then_some(mandate),
        )
    }
    .await;
    match found {
        Ok(Some(mandate)) => Ok((mandate, client)),
        Ok(None) => Err(Box::new(error(StatusCode::NOT_FOUND, "not_found"))),
        Err(err) => Err(Box::new(database(&err, "read a mandate"))),
    }
}

/// `{renewal}` of the account (or the organization, `user_id`) afterwards.
async fn answer(state: &AppState, user_id: i64, slug: &str) -> Response {
    match live_json(&Engine::of(state), user_id, slug).await {
        Ok(renewal) => json(StatusCode::OK, &json!({ "renewal": renewal })),
        Err(err) => database(&err, "read an auto-renewal"),
    }
}

/// `POST /gono/v1/wechat/products/<product>/renewal/check` `{mandate}`: asks the channel
/// whether pending `mandate` was signed: `{renewal}` afterwards (`null` once it ended).
pub async fn check(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (mandate, _) = match own_mandate(&state, peer, &headers, &slug, body).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    if let Err(err) = Engine::of(&state).check_mandate(&mandate).await {
        return database(&err, "check a mandate");
    }
    answer(&state, mandate.user_id, &slug).await
}

/// `POST /gono/v1/wechat/products/<product>/renewal/cancel` `{mandate}`: cancels the account's
/// auto-renewal at once (at its channel too); the time paid stays, a trial it started ends.
/// `{renewal}` afterwards: `null`.
pub async fn cancel(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (mandate, client) = match own_mandate(&state, peer, &headers, &slug, body).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    if let Err(err) = Engine::of(&state)
        .cancel_mandate(
            &mandate,
            EndReason::Account,
            Actor::MiniProgram,
            Some(client),
        )
        .await
    {
        return database(&err, "cancel auto-renewal");
    }
    answer(&state, mandate.user_id, &slug).await
}

/// `POST /gono/v1/wechat/products/<product>/renewal/accept` `{mandate}`: accepts the higher
/// price `mandate` waits for (`new_price`): `{renewal}` afterwards, active at that price. `409
/// not_awaiting` for a mandate that does not wait for consent.
pub async fn accept(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (mandate, client) = match own_mandate(&state, peer, &headers, &slug, body).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    match mandates::accept(
        &state.db,
        mandate.id,
        mandate.user_id,
        Actor::MiniProgram,
        Some(client),
        db::unix_now(),
    )
    .await
    {
        Ok(Some(_)) => answer(&state, mandate.user_id, &slug).await,
        Ok(None) => error(StatusCode::CONFLICT, "not_awaiting"),
        Err(err) => database(&err, "accept a price"),
    }
}
