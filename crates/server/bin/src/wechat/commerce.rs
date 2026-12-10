//! What the mini program shows of buying (`docs/wechat-miniprogram.md`, "Buying"): prices,
//! the free trial, orders, paying them through a payment channel (`crate::payments`), and
//! what deleting the account ends.
//!
//! | Request | What it does |
//! |---|---|
//! | `GET /gono/v1/wechat/products/<product>/prices?coupon=&currency=` | What the session's account pays now for each plan, each upgrade, an add-on seat; the trial; what became of the coupon; the `methods` to pay with. |
//! | `GET /gono/v1/wechat/products/<product>/quote?kind=&plan=&quantity=&coupon=` | One quote ([`gono_server_core::quotes`]): `409` with the refusal's code when it cannot be bought. |
//! | `POST /gono/v1/wechat/products/<product>/trial` `{plan}` | Starts the free trial, once per account and product. |
//! | `GET /gono/v1/wechat/orders` | The account's orders, newest first. |
//! | `POST /gono/v1/wechat/products/<product>/orders` `{kind, plan, quantity, currency, coupon, pay}` | Places an order at its quote and starts paying it: the parameters of `wx.requestPayment`. |
//! | `GET /gono/v1/wechat/orders/<id>` | One of them, with its refunds and the codes it bought to give. |
//! | `POST /gono/v1/wechat/orders/<id>/pay` | Parameters of `wx.requestPayment` again, for a pending order. |
//! | `POST /gono/v1/wechat/orders/<id>/check` | Asks the payment channel where a pending order stands (after `requestPayment` succeeded). |
//! | `POST /gono/v1/wechat/orders/<id>/cancel` | Closes a pending order at its channel and here. |
//! | `GET /gono/v1/wechat/account/deletion` | What deleting the account would end, and what stops it. |

use std::net::SocketAddr;

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, Query, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    codes, coupons, db,
    deletion::{self, Ending},
    entitlements,
    hooks::Client as HookClient,
    identities,
    orders::{self, Order, Status},
    organizations,
    products::Product,
    quotes::{self, Ask, Kind, Quote},
    refunds, trials,
};
use gono_server_plugins::payment_types::{Action, Client};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    database, error, json, licence_only_product, parse, product_summary, session_account, wechat_of,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    i18n::Lang,
    payments::{Checkout, CheckoutError, Engine, Pay, Purchase},
};

/// The wire form of a quote. A perpetual upgrade carries `updates_until`, its `until`.
pub fn quote_json(quote: &Quote) -> Value {
    let mut value = json!({
        "kind": quote.kind.as_str(),
        "plan": quote.plan,
        "tier": quote.tier,
        "currency": quote.currency,
        "quantity": quote.quantity,
        "list": quote.list,
        "offer": quote.offer,
        "kept": quote.kept,
        "coupon_price": quote.coupon_price,
        "coupon": quote.coupon,
        "basis": quote.basis.as_str(),
        "price": quote.price,
        "subtotal": quote.subtotal,
        "credit": quote.credit,
        "amount": quote.amount,
        "secs": quote.secs,
        "until": quote.until,
        "replaces": quote.replaces.as_ref().filter(|_| quote.kind == Kind::Upgrade),
        "licence_list": quote.licence_list,
        "perpetual": quote.perpetual,
        "renewal": quote.renewal,
    });
    if quote.perpetual && quote.kind == Kind::Upgrade {
        value["updates_until"] = json!(quote.until);
    }
    value
}

/// The wire form of an order.
pub fn order_json(order: &Order) -> Value {
    json!({
        "id": order.id,
        "product": order.product,
        "kind": order.kind.as_str(),
        "plan": order.plan,
        "quantity": order.quantity,
        "channel": order.channel,
        "amount": order.amount,
        "list_amount": order.list_amount,
        "price": order.price,
        "credit": order.credit,
        "currency": order.currency,
        "coupon": order.coupon,
        "ends_at": order.ends_at,
        "status": order.status.as_str(),
        "number": order.number,
        "pay_method": order.pay_method,
        "expires_at": order.expires_at,
        "created_at": order.created_at,
        "updated_at": order.updated_at,
    })
}

/// The wire form of what deleting an account ends.
pub fn ending_json(ending: &Ending) -> Value {
    let mut value = match ending {
        Ending::Subscription {
            product,
            paid_until,
        } => json!({ "product": product, "paid_until": paid_until }),
        Ending::KeptPrices { product, count } | Ending::UnredeemedCodes { product, count } => {
            json!({ "product": product, "count": count })
        }
        Ending::Records { orders, years } => json!({ "orders": orders, "years": years }),
        Ending::AutoRenewal { product, channel } => {
            json!({ "product": product, "channel": channel })
        }
        Ending::AutomaticBills { product, channel } => {
            json!({ "product": product, "channel": channel })
        }
        Ending::Credits {
            product,
            balance,
            currency,
        } => json!({ "product": product, "amount": balance, "currency": currency }),
        Ending::UnbilledUsage {
            product,
            amount,
            currency,
        } => json!({ "product": product, "amount": amount, "currency": currency }),
        _ => json!({}),
    };
    value["kind"] = ending.as_str().into();
    value
}

/// The query of `prices`.
#[derive(Debug, Default, Deserialize)]
pub struct PricesQuery {
    #[serde(default)]
    coupon: String,
    #[serde(default)]
    currency: String,
    /// For the organization the account pays for ([`buyer`]).
    #[serde(default)]
    organization: bool,
}

/// `GET /gono/v1/wechat/products/<product>/prices?coupon=&currency=`: in `currency` if the
/// sale sells in it, otherwise the first a payment channel charges, `plans` (the quote of
/// each plan sold), `upgrades` (of each plan of a higher tier the account can upgrade to),
/// `seat` (one add-on seat, if the current tier sells them), `trial` (`{plan, days}` if the
/// account had none), `coupon_refused` (the refusal's code, when the coupon typed applies to
/// no plan), and `methods` (`{pay, channel, method, label}`, the methods of the sale's
/// channels that the mini program pays with in the currency; empty: payment is not open).
/// `not_found` for a product not on sale. With `organization=true`, what the organization the
/// account pays for pays (no trial; `403 not_payer` for an account that pays for none).
pub async fn prices(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<PricesQuery>,
) -> Response {
    let wechat = match wechat_of(&state) {
        Ok(wechat) => wechat,
        Err(response) => return *response,
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let account = match session_account(&state, &wechat, client, &headers).await {
        Ok(account) => account,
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
    let coupon = Some(query.coupon.trim()).filter(|typed| !typed.is_empty());
    let methods: Vec<Value> = Engine::of(&state)
        .offers(
            on_sale.sale,
            on_sale.currency,
            None,
            Client::WechatMiniProgram,
            Lang::Zh,
        )
        .await
        .iter()
        .map(|offer| {
            json!({
                "pay": offer.value(),
                "channel": offer.channel,
                "method": offer.method.id,
                "label": offer.method.label,
            })
        })
        .collect();
    let now = db::unix_now();
    let user_id = Some(buyer_id);
    let found = async {
        let (plans, refused) = quotes::plans(
            &state.db,
            &state.products,
            &slug,
            on_sale.currency,
            user_id,
            coupon,
            now,
        )
        .await?;
        let mut upgrades = Vec::new();
        for plan in &on_sale.product.plans {
            let ask = Ask {
                product: &slug,
                kind: Kind::Upgrade,
                plan: &plan.id,
                quantity: 1,
                currency: on_sale.currency,
                coupon: None,
            };
            if let Ok(quote) = quotes::quote(&state.db, &state.products, user_id, &ask, now).await?
            {
                upgrades.push(quote_json(&quote));
            }
        }
        let seat = Ask {
            product: &slug,
            kind: Kind::Seats,
            plan: "",
            quantity: 1,
            currency: on_sale.currency,
            coupon: None,
        };
        let seat = quotes::quote(&state.db, &state.products, user_id, &seat, now)
            .await?
            .ok();
        // An organization tries once per product, on products sold to organizations (D43).
        let tried = !trials::may_try(&state.db, on_sale.product, buyer_id).await?
            || trials::used(&state.db, buyer_id, &slug).await?.is_some();
        let trial = match tried {
            true => None,
            false => trials::offered(on_sale.product).next().map(
                |plan| json!({ "plan": plan.id, "days": plan.length().approx_secs() / 86_400 }),
            ),
        };
        let mut listed = Vec::with_capacity(plans.len());
        for quote in &plans {
            listed.push(plan_quote_json(&state, buyer_id, on_sale.product, quote, now).await?);
        }
        Ok::<_, gono_server_core::Error>(json!({
            "product": slug,
            "currency": on_sale.currency,
            "plans": listed,
            "upgrades": upgrades,
            "seat": seat.as_ref().map(quote_json),
            "seat_month": seat.as_ref().and_then(|quote| {
                on_sale.sale.seat_price(&quote.tier, on_sale.currency)
            }),
            "trial": trial,
            "coupon_refused": refused.map(coupons::Refusal::as_str),
            "methods": methods,
        }))
    }
    .await;
    match found {
        Ok(body) => json(StatusCode::OK, &body),
        Err(err) => database(&err, "quote the prices of a product"),
    }
}

/// The query of `quote`.
#[derive(Debug, Deserialize)]
pub struct QuoteQuery {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    plan: String,
    #[serde(default)]
    quantity: Option<i64>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    coupon: String,
    /// For the organization the account pays for ([`buyer`]).
    #[serde(default)]
    organization: bool,
}

/// `GET /gono/v1/wechat/products/<product>/quote?kind=&plan=&quantity=&currency=&coupon=`: one
/// quote (`kind` `plan`, `upgrade`, `seats` or `codes`; unless given, the first currency a
/// payment channel of the sale charges), or `409 {"error": <refusal>}` (`not_sold`, `nothing_to_upgrade`, `coupon_used_up`,
/// ...). With `organization=true`, for the organization the account pays for.
pub async fn quote(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<QuoteQuery>,
) -> Response {
    let wechat = match wechat_of(&state) {
        Ok(wechat) => wechat,
        Err(response) => return *response,
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let account = match session_account(&state, &wechat, client, &headers).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    let buyer_id = match buyer(&state, account.user_id, query.organization).await {
        Ok(buyer_id) => buyer_id,
        Err(response) => return *response,
    };
    let Some(on_sale) = crate::files::account::purchase::on_sale(&state, &slug) else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let Some(kind) = Kind::parse(&query.kind) else {
        return error(StatusCode::BAD_REQUEST, "bad_kind");
    };
    let ask = Ask {
        product: &slug,
        kind,
        plan: &query.plan,
        quantity: query.quantity.unwrap_or(1),
        currency: query.currency.as_deref().unwrap_or(on_sale.currency),
        coupon: Some(query.coupon.trim()).filter(|typed| !typed.is_empty()),
    };
    let now = db::unix_now();
    let quoted = match quotes::quote(&state.db, &state.products, Some(buyer_id), &ask, now).await {
        Ok(Ok(quote)) => plan_quote_json(&state, buyer_id, on_sale.product, &quote, now)
            .await
            .map(Ok),
        Ok(Err(refusal)) => Ok(Err(refusal)),
        Err(err) => Err(err),
    };
    match quoted {
        Ok(Ok(body)) => json(StatusCode::OK, &body),
        Ok(Err(refusal)) => error(StatusCode::CONFLICT, refusal.as_str()),
        Err(err) => database(&err, "quote a purchase"),
    }
}

/// [`quote_json`] with, for a perpetual plan, `updates_until`: when its updates end if it is
/// bought now (a renewal of the licence the account holds adds to the update time left). The
/// licence is the account's for good, so the mini program shows "更新期至 …" there rather than
/// a date it is valid until.
async fn plan_quote_json(
    state: &AppState,
    user_id: i64,
    product: &Product,
    quote: &Quote,
    now: i64,
) -> gono_server_core::Result<Value> {
    let mut value = quote_json(quote);
    if quote.perpetual
        && quote.kind == Kind::Plan
        && let Some(plan) = product.plan(&quote.plan)
    {
        let starts = entitlements::start_for(&state.db, user_id, product, plan, now).await?;
        value["updates_until"] = json!(plan.length().end(starts));
    }
    Ok(value)
}

/// The body of `trial`.
#[derive(Deserialize)]
struct TrialRequest {
    plan: String,
    /// For the organization the account pays for ([`buyer`]).
    #[serde(default)]
    organization: bool,
}

/// `POST /gono/v1/wechat/products/<product>/trial` `{plan, organization}`: starts the
/// product's free trial for the session's account, or with `"organization": true` for the
/// organization it pays for (once per organization and product, D43): `200` with the product's
/// summary afterwards, `409 trial_used` once the account had one, `404 no_trial` for a plan
/// that is not a trial on offer.
pub async fn start_trial(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let wechat = match wechat_of(&state) {
        Ok(wechat) => wechat,
        Err(response) => return *response,
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let account = match session_account(&state, &wechat, client, &headers).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    let request: TrialRequest = match parse(body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let product = match licence_only_product(&state, &slug) {
        Ok(product) => product,
        Err(response) => return *response,
    };
    let buyer_id = match buyer(&state, account.user_id, request.organization).await {
        Ok(buyer_id) => buyer_id,
        Err(response) => return *response,
    };
    let now = db::unix_now();
    match trials::start(
        &state.db,
        &state.products,
        buyer_id,
        product,
        &request.plan,
        Actor::MiniProgram,
        HookClient::WechatMiniProgram,
        Some(client),
        now,
    )
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(trials::Refusal::Plugin(refusal))) => {
            return json(
                StatusCode::FORBIDDEN,
                &serde_json::json!({
                    "error": "refused",
                    "reason": refusal.code,
                    "message": refusal.message,
                }),
            );
        }
        Ok(Err(trials::Refusal::Used)) => return error(StatusCode::CONFLICT, "trial_used"),
        Ok(Err(trials::Refusal::NoTrial)) => return error(StatusCode::NOT_FOUND, "no_trial"),
        Err(err) => return database(&err, "start a trial"),
    }
    match entitlements::product_view(&state.db, &state.products, buyer_id, product, now).await {
        Ok(view) => json(
            StatusCode::OK,
            &product_summary(&state, product, &view, now),
        ),
        Err(err) => database(&err, "read a product of the account"),
    }
}

/// `GET /gono/v1/wechat/orders`: `{orders: [...]}`, the account's orders, newest first.
pub async fn list_orders(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let wechat = match wechat_of(&state) {
        Ok(wechat) => wechat,
        Err(response) => return *response,
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let account = match session_account(&state, &wechat, client, &headers).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    match orders::of_user(&state.db, account.user_id).await {
        Ok(orders) => json(
            StatusCode::OK,
            &json!({ "orders": orders.iter().map(order_json).collect::<Vec<_>>() }),
        ),
        Err(err) => database(&err, "list the orders of an account"),
    }
}

/// `GET /gono/v1/wechat/orders/<id>`: one order of the account, with `refunds` (`amount`,
/// `effect`, `created_at`) and, for codes bought to give, `codes` (`code`, `redeemed_at`) and
/// `codes_disabled`. Another account's order is `not_found`, but for the payer of an
/// organization, which sees the organization's orders.
pub async fn show_order(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let wechat = match wechat_of(&state) {
        Ok(wechat) => wechat,
        Err(response) => return *response,
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let account = match session_account(&state, &wechat, client, &headers).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    let found = async {
        let Some(order) = orders::get(&state.db, id).await? else {
            return Ok(None);
        };
        if !organizations::acts_for(&state.db, account.user_id, order.user_id).await? {
            return Ok(None);
        }
        let refunds = refunds::of_order(&state.db, order.id).await?;
        let (codes, disabled) = codes::of_order(&state.db, order.id).await?;
        let mut body = order_json(&order);
        body["refunds"] = refunds
            .iter()
            .map(|refund| {
                json!({
                    "amount": refund.amount,
                    "effect": refund.effect.as_str(),
                    "created_at": refund.created_at,
                })
            })
            .collect::<Vec<_>>()
            .into();
        if order.kind == Kind::Codes {
            body["codes"] = codes
                .iter()
                .map(|gift| json!({ "code": gift.code, "redeemed_at": gift.redeemed_at }))
                .collect::<Vec<_>>()
                .into();
            body["codes_disabled"] = disabled.into();
        }
        Ok::<_, gono_server_core::Error>(Some(body))
    }
    .await;
    match found {
        Ok(Some(body)) => json(StatusCode::OK, &body),
        Ok(None) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(err) => database(&err, "read an order"),
    }
}

/// The body of `create_order`.
#[derive(Deserialize)]
struct OrderRequest {
    kind: String,
    #[serde(default)]
    plan: String,
    #[serde(default)]
    quantity: Option<i64>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    coupon: Option<String>,
    /// `<channel>:<method>` of `prices.methods`, or `free` for an order that costs nothing.
    pay: String,
    /// For the organization the account pays for ([`buyer`]).
    #[serde(default)]
    organization: bool,
}

/// The parameters a channel returned for `wx.requestPayment`, as JSON.
pub(super) fn payment_json(action: &Action) -> Value {
    match action {
        Action::ClientCall(params) => serde_json::from_str(params).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

/// What a failed checkout answers.
pub(super) fn checkout_error(err: &CheckoutError) -> Response {
    match err {
        CheckoutError::Refused(refusal) => error(StatusCode::CONFLICT, refusal.as_str()),
        CheckoutError::Plugin(refusal) => json(
            StatusCode::FORBIDDEN,
            &json!({
                "error": "refused",
                "reason": refusal.code,
                "message": refusal.message,
            }),
        ),
        CheckoutError::NotFree => error(StatusCode::CONFLICT, "not_free"),
        CheckoutError::NoMethod => error(StatusCode::CONFLICT, "no_method"),
        CheckoutError::Channel(message) => json(
            StatusCode::CONFLICT,
            &json!({ "error": "channel_refused", "message": message }),
        ),
        CheckoutError::Unavailable => error(StatusCode::SERVICE_UNAVAILABLE, "channel_unavailable"),
    }
}

/// The openid of the session's WeChat identity, which pays.
pub(super) async fn openid(
    state: &AppState,
    identity_id: i64,
) -> Result<Option<String>, Box<Response>> {
    identities::subject(&state.db, identity_id)
        .await
        .map_err(|err| Box::new(database(&err, "read the identity of a session")))
}

/// `POST /gono/v1/wechat/products/<product>/orders` `{kind, plan, quantity, currency,
/// coupon, pay}`: places an order at its quote and starts paying it through `pay` (a method
/// of `prices.methods`). `201 {order, payment}`: `payment` holds the parameters of
/// `wx.requestPayment` (`timeStamp`, `nonceStr`, `package`, `signType`, `paySign`), or is
/// `null` for an order that cost nothing and is paid already. With `"organization": true` the
/// organization the account pays for buys (`403 not_payer` for an account that pays for none);
/// its orders are the payer's to pay and read. `409` with a quote's refusal,
/// `no_method`, `not_free` or `channel_refused` (with the channel's `message`); `403 refused`
/// when the product's plugin refuses the purchase (`reason`, `message`); `503
/// channel_unavailable`.
pub async fn create_order(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let wechat = match wechat_of(&state) {
        Ok(wechat) => wechat,
        Err(response) => return *response,
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let account = match session_account(&state, &wechat, client, &headers).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    let request: OrderRequest = match parse(body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let buyer_id = match buyer(&state, account.user_id, request.organization).await {
        Ok(buyer_id) => buyer_id,
        Err(response) => return *response,
    };
    let Some(on_sale) = crate::files::account::purchase::on_sale(&state, &slug) else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let Some(kind) = Kind::parse(&request.kind) else {
        return error(StatusCode::BAD_REQUEST, "bad_kind");
    };
    let Some(pay) = Pay::parse(&request.pay) else {
        return error(StatusCode::BAD_REQUEST, "bad_pay");
    };
    let openid = match openid(&state, account.identity_id).await {
        Ok(openid) => openid,
        Err(response) => return *response,
    };
    let purchase = Purchase {
        user_id: buyer_id,
        ask: Ask {
            product: &slug,
            kind,
            plan: &request.plan,
            quantity: request.quantity.unwrap_or(1),
            currency: request.currency.as_deref().unwrap_or(on_sale.currency),
            coupon: request
                .coupon
                .as_deref()
                .map(str::trim)
                .filter(|typed| !typed.is_empty()),
        },
        pay,
        client: Client::WechatMiniProgram,
        ip: client,
        openid: openid.as_deref(),
        lang: Lang::Zh,
    };
    match Engine::of(&state).checkout(&purchase).await {
        Ok(Ok(Checkout::Free(order))) => json(
            StatusCode::CREATED,
            &json!({ "order": order_json(&order), "payment": null }),
        ),
        Ok(Ok(Checkout::Pay { order, action })) => json(
            StatusCode::CREATED,
            &json!({ "order": order_json(&order), "payment": payment_json(&action) }),
        ),
        Ok(Err(err)) => checkout_error(&err),
        Err(err) => database(&err, "place an order"),
    }
}

/// The account that buys: the session's, or with `organization` the holder of the
/// organization it pays for (organizations buy one-time plans, upgrades and add-on seats of
/// the products sold to them: [`quotes::Refusal::Organization`] otherwise). `403 not_payer`
/// for an account that pays for no organization.
pub(super) async fn buyer(
    state: &AppState,
    user_id: i64,
    organization: bool,
) -> Result<i64, Box<Response>> {
    if !organization {
        return Ok(user_id);
    }
    match organizations::paid_by(&state.db, user_id).await {
        Ok(Some(organization)) => Ok(organization.holder_id),
        Ok(None) => Err(Box::new(error(StatusCode::FORBIDDEN, "not_payer"))),
        Err(err) => Err(Box::new(database(&err, "find the organization of a payer"))),
    }
}

/// The order `id` of the session's account, or of the organization it pays for
/// ([`organizations::acts_for`]), or the response that ends the request.
async fn own_order(
    state: &AppState,
    headers: &HeaderMap,
    peer: SocketAddr,
    id: i64,
) -> Result<(Order, std::net::IpAddr, i64), Box<Response>> {
    let wechat = wechat_of(state)?;
    let client = client_ip(peer.ip(), headers, &state.trusted_proxies);
    let account = session_account(state, &wechat, client, headers).await?;
    let found = async {
        let Some(order) = orders::get(&state.db, id).await? else {
            return Ok(None);
        };
        Ok::<_, gono_server_core::Error>(
            organizations::acts_for(&state.db, account.user_id, order.user_id)
                .await?
                .then_some(order),
        )
    }
    .await;
    match found {
        Ok(Some(order)) => Ok((order, client, account.identity_id)),
        Ok(None) => Err(Box::new(error(StatusCode::NOT_FOUND, "not_found"))),
        Err(err) => Err(Box::new(database(&err, "read an order"))),
    }
}

/// `POST /gono/v1/wechat/orders/<id>/pay`: `{order, payment}` with the parameters of
/// `wx.requestPayment` again, for a pending order paid with a method of the mini program.
/// `409 not_pending` for an order that is not waiting for its payment.
pub async fn pay_order(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let (order, client, identity_id) = match own_order(&state, &headers, peer, id).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    if order.status != Status::Pending || order.expired(db::unix_now()) {
        return error(StatusCode::CONFLICT, "not_pending");
    }
    let openid = match openid(&state, identity_id).await {
        Ok(openid) => openid,
        Err(response) => return *response,
    };
    match Engine::of(&state)
        .resume(
            &order,
            Client::WechatMiniProgram,
            client,
            openid.as_deref(),
            Lang::Zh,
        )
        .await
    {
        Ok(Ok(action @ Action::ClientCall(_))) => json(
            StatusCode::OK,
            &json!({ "order": order_json(&order), "payment": payment_json(&action) }),
        ),
        Ok(Ok(_)) => error(StatusCode::CONFLICT, "no_method"),
        Ok(Err(err)) => checkout_error(&err),
        Err(err) => database(&err, "pay an order"),
    }
}

/// `POST /gono/v1/wechat/orders/<id>/check`: asks the payment channel where a pending order
/// stands and answers the order afterwards, `paid` once the channel has the payment.
pub async fn check_order(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let (order, client, _) = match own_order(&state, &headers, peer, id).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    match Engine::of(&state).check(&order, Some(client)).await {
        Ok(order) => json(StatusCode::OK, &order_json(&order)),
        Err(err) => database(&err, "check an order"),
    }
}

/// `POST /gono/v1/wechat/orders/<id>/cancel`: closes a pending order at its channel and here,
/// answering the order afterwards; `409 not_closed` when the channel did not close it (it may
/// have the payment: check again).
pub async fn cancel_order(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let (order, client, _) = match own_order(&state, &headers, peer, id).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    if order.status != Status::Pending {
        return json(StatusCode::OK, &order_json(&order));
    }
    match Engine::of(&state).close(&order, Some(client)).await {
        Ok(true) => match orders::get(&state.db, id).await {
            Ok(Some(order)) => json(StatusCode::OK, &order_json(&order)),
            Ok(None) => error(StatusCode::NOT_FOUND, "not_found"),
            Err(err) => database(&err, "read an order"),
        },
        Ok(false) => error(StatusCode::CONFLICT, "not_closed"),
        Err(err) => database(&err, "cancel an order"),
    }
}

/// `GET /gono/v1/wechat/account/deletion`: `{blockers: [...], blocking: [...], endings:
/// [...]}`, what deleting the account would end (each with its `kind`: `subscription`,
/// `kept_prices`, `unredeemed_codes`, `records`, `credits`, `unbilled_usage`) and what stops
/// it: `blockers` the codes, `blocking` each with its details (`unpaid_bill`: `number`,
/// `amount`, `currency`).
pub async fn deletion_review(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let wechat = match wechat_of(&state) {
        Ok(wechat) => wechat,
        Err(response) => return *response,
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let account = match session_account(&state, &wechat, client, &headers).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    match deletion::review(
        &state.db,
        &state.products,
        account.user_id,
        state.billing_retention_years,
        db::unix_now(),
    )
    .await
    {
        Ok(review) => json(
            StatusCode::OK,
            &json!({
                "blockers": review.blockers.iter().map(|blocker| blocker.as_str()).collect::<Vec<_>>(),
                "blocking": review.blockers.iter().map(super::billing::blocker_json).collect::<Vec<_>>(),
                "endings": review.endings.iter().map(ending_json).collect::<Vec<_>>(),
            }),
        ),
        Err(err) => database(&err, "review a deletion"),
    }
}
