//! Automatic payment of postpaid bills in the mini program (`docs/wechat-miniprogram.md`,
//! "Automatic payment of bills"; D42, [`crate::renewals`]).
//!
//! | Request | What it does |
//! |---|---|
//! | `GET /gono/v1/wechat/billing/autopay?product=&organization=` | The live mandate of the product's bills, the channels that sign one, the postpaid cap and the consent text. |
//! | `POST /gono/v1/wechat/billing/autopay` `{product, channel, cap, organization}` | Starts signing: the mandate and the call the mini program makes. |
//! | `POST /gono/v1/wechat/billing/autopay/check` `{mandate}` | Asks the channel whether it was signed (after the call). |
//! | `POST /gono/v1/wechat/billing/autopay/cancel` `{mandate}` | Cancels it. |
//!
//! Each product with meters has its own bills, and its own automatic payment (D45): `product`
//! is its slug, the first product with meters by default, as on `billing`. With
//! `organization=true` the payer reads and signs automatic payment of the bills of the
//! organization it pays for; check and cancel take the organization's mandates as its own.

use std::net::{IpAddr, SocketAddr};

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Query, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    credits,
    mandates::{self, EndReason, Mandate, Pays},
    organizations,
};
use gono_server_plugins::payment_types::{Action, Client};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    commerce::{buyer, checkout_error, openid, payment_json},
    database, error, json, parse,
    renewal::mandate_json,
    session_account, wechat_of,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    i18n::Lang,
    payments::Engine,
    renewals::{SignBills, SignError, Signing},
};

/// The session's account and the client's address, or the response that ends the request.
async fn caller(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(gono_server_core::wechat::Account, IpAddr), Box<Response>> {
    let wechat = wechat_of(state)?;
    let client = client_ip(peer.ip(), headers, &state.trusted_proxies);
    let account = session_account(state, &wechat, client, headers).await?;
    Ok((account, client))
}

/// The live mandate of the bills of `product` of `user_id` as JSON, or `null`.
async fn live_json(
    state: &AppState,
    user_id: i64,
    product: &str,
) -> Result<Value, gono_server_core::Error> {
    Ok(mandates::of_bills(&state.db, user_id, product)
        .await?
        .map_or(Value::Null, |mandate| mandate_json(&mandate, None)))
}

/// The query of [`show`].
#[derive(Debug, Default, Deserialize)]
pub struct AutopayQuery {
    /// The product with meters; the first by default.
    #[serde(default)]
    product: Option<String>,
    /// The organization the account pays for.
    #[serde(default)]
    organization: bool,
}

/// `GET /gono/v1/wechat/billing/autopay?product=&organization=`: `product` (the slug of the
/// product with meters asked for, the first by default), `autopay` (the live mandate of its
/// bills, pending or active, or `null`: its `price` is the cap per bill), `postpaid` (the
/// account is postpaid for the product: only then may it sign), `currency`, `cap` (the
/// postpaid cap, the most a cap may be, or `null` when there is none), `channels` (`{channel,
/// label}`, the channels of the product's sale that sign mandates of bills in the currency;
/// empty: automatic payment is not offered) and `consent` (the text to agree to, in Chinese).
/// `404 not_found` for a product without meters, or while the server meters nothing.
pub async fn show(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<AutopayQuery>,
) -> Response {
    let (account, _) = match caller(&state, peer, &headers).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let buyer_id = match buyer(&state, account.user_id, query.organization).await {
        Ok(buyer_id) => buyer_id,
        Err(response) => return *response,
    };
    let Some(product) =
        crate::files::account::billing::metered_product(&state.products, query.product.as_deref())
    else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let slug = product.slug.as_str();
    let found = async {
        let billing = credits::get(&state.db, buyer_id, slug).await?;
        let autopay = live_json(&state, buyer_id, slug).await?;
        Ok::<_, gono_server_core::Error>((billing, autopay))
    }
    .await;
    let (billing, autopay) = match found {
        Ok(found) => found,
        Err(err) => return database(&err, "read automatic payment"),
    };
    let postpaid = billing.as_ref().is_some_and(|billing| billing.postpaid);
    let engine = Engine::of(&state);
    let mut channels = Vec::new();
    if let (Some(billing), Some(sale)) = (
        billing.as_ref().filter(|billing| billing.postpaid),
        product.sale.as_ref(),
    ) {
        for channel in engine.bill_channels(sale, &billing.currency).await {
            let label = engine.channel_label(&channel, Lang::Zh).await;
            channels.push(json!({ "channel": channel, "label": label }));
        }
    }
    let t = Lang::Zh.t();
    json(
        StatusCode::OK,
        &json!({
            "product": slug,
            "autopay": autopay,
            "postpaid": postpaid,
            "currency": billing.as_ref().map(|billing| billing.currency.clone()),
            "cap": billing.as_ref().and_then(|billing| billing.cap),
            "channels": channels,
            "consent": if query.organization {
                t.autopay_consent_org
            } else {
                t.autopay_consent
            },
        }),
    )
}

/// The body of [`sign`].
#[derive(Debug, Deserialize)]
struct SignRequest {
    /// The product with meters whose bills it pays; the first by default.
    #[serde(default)]
    product: Option<String>,
    channel: String,
    /// The cap per bill in minor units; the postpaid cap when missing.
    #[serde(default)]
    cap: Option<i64>,
    #[serde(default)]
    organization: bool,
    /// The signer agreed to `consent`, as the web page's box asks.
    #[serde(default)]
    agree: bool,
}

/// `POST /gono/v1/wechat/billing/autopay` `{product, channel, cap, organization, agree}`:
/// starts automatic payment of the bills of `product` (the first product with meters by
/// default) through `channel` (one of `channels`) up to `cap` per bill, once the signer agreed
/// to `consent` (`agree: true`). `201 {autopay, call}`: `call` is what the channel asks the mini
/// program to do (for WeChat Pay `{"navigateToMiniProgram": {...}}` to sign); then [`check`].
/// `409` with `agree` (not agreed), `not_postpaid`, `cap`, `renewing` (it is on already) or a
/// checkout's refusals, `503 channel_unavailable`.
pub async fn sign(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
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
    if !request.agree {
        return error(StatusCode::CONFLICT, "agree");
    }
    let buyer_id = match buyer(&state, account.user_id, request.organization).await {
        Ok(buyer_id) => buyer_id,
        Err(response) => return *response,
    };
    let Some(product) = crate::files::account::billing::metered_product(
        &state.products,
        request.product.as_deref(),
    ) else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let openid = match openid(&state, account.identity_id).await {
        Ok(openid) => openid,
        Err(response) => return *response,
    };
    let sign = SignBills {
        user_id: buyer_id,
        product: &product.slug,
        cap: request.cap,
        channel: &request.channel,
        client: Client::MiniProgram,
        ip: client,
        openid: openid.as_deref(),
        lang: Lang::Zh,
    };
    match Engine::of(&state).sign_bills(&sign).await {
        Ok(Ok(Signing {
            mandate, action, ..
        })) => {
            let call = match &action {
                Action::ClientCall(_) => payment_json(&action),
                // Not for the mini program: the channel answered for a browser.
                Action::Qr(_) | Action::Redirect(_) => Value::Null,
            };
            json(
                StatusCode::CREATED,
                &json!({ "autopay": mandate_json(&mandate, None), "call": call }),
            )
        }
        Ok(Err(SignError::Checkout(err))) => checkout_error(&err),
        Ok(Err(err)) => error(StatusCode::CONFLICT, err.as_str()),
        Err(err) => database(&err, "start automatic payment"),
    }
}

/// The body of [`check`] and [`cancel`].
#[derive(Debug, Deserialize)]
struct MandateRequest {
    mandate: i64,
}

/// The live mandate of bills of the request, the account's or its organization's, with the
/// client's address, or the response that ends the request.
async fn own_mandate(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<(Mandate, IpAddr), Box<Response>> {
    let (account, client) = caller(state, peer, headers).await?;
    let request: MandateRequest = parse(body)?;
    let found = async {
        let Some(mandate) = mandates::get(&state.db, request.mandate)
            .await?
            .filter(|mandate| mandate.pays == Pays::Bills && mandate.state.is_live())
        else {
            return Ok(None);
        };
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

/// `{autopay}` of the bills of `mandate`'s product of its account afterwards.
async fn answer(state: &AppState, mandate: &Mandate) -> Response {
    match live_json(state, mandate.user_id, &mandate.product).await {
        Ok(autopay) => json(StatusCode::OK, &json!({ "autopay": autopay })),
        Err(err) => database(&err, "read automatic payment"),
    }
}

/// `POST /gono/v1/wechat/billing/autopay/check` `{mandate}`: asks the channel whether pending
/// `mandate` was signed: `{autopay}` afterwards (`null` once it ended).
pub async fn check(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (mandate, _) = match own_mandate(&state, peer, &headers, body).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    if let Err(err) = Engine::of(&state).check_mandate(&mandate).await {
        return database(&err, "check a mandate");
    }
    answer(&state, &mandate).await
}

/// `POST /gono/v1/wechat/billing/autopay/cancel` `{mandate}`: cancels automatic payment at
/// once, at its channel too; bills already paid stay paid. `{autopay}` afterwards: `null`.
pub async fn cancel(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (mandate, client) = match own_mandate(&state, peer, &headers, body).await {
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
        return database(&err, "cancel automatic payment");
    }
    answer(&state, &mandate).await
}
