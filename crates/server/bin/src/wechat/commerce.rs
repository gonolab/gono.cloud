//! What the mini program shows of buying (`docs/wechat-miniprogram.md`, "Buying"): prices,
//! the free trial, orders, and what deleting the account ends. Paying goes through payment
//! channels, which come with their own changes.
//!
//! | Request | What it does |
//! |---|---|
//! | `GET /gono/v1/wechat/products/<product>/prices?coupon=` | What the session's account pays now for each plan, each upgrade, an add-on seat; the trial; what became of the coupon. |
//! | `GET /gono/v1/wechat/products/<product>/quote?kind=&plan=&quantity=&coupon=` | One quote ([`gono_server_core::quotes`]): `409` with the refusal's code when it cannot be bought. |
//! | `POST /gono/v1/wechat/products/<product>/trial` `{plan}` | Starts the free trial, once per account and product. |
//! | `GET /gono/v1/wechat/orders` | The account's orders, newest first. |
//! | `GET /gono/v1/wechat/orders/<id>` | One of them, with its refunds and the codes it bought to give. |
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
    hooks::Client,
    orders::{self, Order},
    quotes::{self, Ask, Kind, Quote},
    refunds, trials,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    database, error, json, licence_only_product, parse, product_summary, session_account, wechat_of,
};
use crate::{app::AppState, client_ip::client_ip};

/// The wire form of a quote.
pub fn quote_json(quote: &Quote) -> Value {
    json!({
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
    })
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
}

/// `GET /gono/v1/wechat/products/<product>/prices?coupon=`: in the sale's first currency,
/// `plans` (the quote of each plan sold), `upgrades` (of each plan of a higher tier the
/// account can upgrade to), `seat` (one add-on seat, if the current tier sells them),
/// `trial` (`{plan, days}` if the account had none), and `coupon_refused` (the refusal's
/// code, when the coupon typed applies to no plan). `not_found` for a product not on sale.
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
    let Some(on_sale) = crate::files::account::purchase::on_sale(&state, &slug) else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let coupon = Some(query.coupon.trim()).filter(|typed| !typed.is_empty());
    let now = db::unix_now();
    let user_id = Some(account.user_id);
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
        let trial = match trials::used(&state.db, account.user_id, &slug).await? {
            Some(_) => None,
            None => trials::offered(on_sale.product).next().map(
                |plan| json!({ "plan": plan.id, "days": plan.length().approx_secs() / 86_400 }),
            ),
        };
        Ok::<_, gono_server_core::Error>(json!({
            "product": slug,
            "currency": on_sale.currency,
            "plans": plans.iter().map(quote_json).collect::<Vec<_>>(),
            "upgrades": upgrades,
            "seat": seat.as_ref().map(quote_json),
            "seat_month": seat.as_ref().and_then(|quote| {
                on_sale.sale.seat_price(&quote.tier, on_sale.currency)
            }),
            "trial": trial,
            "coupon_refused": refused.map(coupons::Refusal::as_str),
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
}

/// `GET /gono/v1/wechat/products/<product>/quote?kind=&plan=&quantity=&currency=&coupon=`: one
/// quote (`kind` `plan`, `upgrade`, `seats` or `codes`; the sale's first currency unless
/// given), or `409 {"error": <refusal>}` (`not_sold`, `nothing_to_upgrade`, `coupon_used_up`,
/// ...).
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
    match quotes::quote(
        &state.db,
        &state.products,
        Some(account.user_id),
        &ask,
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(quote)) => json(StatusCode::OK, &quote_json(&quote)),
        Ok(Err(refusal)) => error(StatusCode::CONFLICT, refusal.as_str()),
        Err(err) => database(&err, "quote a purchase"),
    }
}

/// The body of `trial`.
#[derive(Deserialize)]
struct TrialRequest {
    plan: String,
}

/// `POST /gono/v1/wechat/products/<product>/trial` `{plan}`: starts the product's free trial
/// for the session's account: `200` with the product's summary afterwards, `409 trial_used`
/// once the account had one, `404 no_trial` for a plan that is not a trial on offer.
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
    let now = db::unix_now();
    match trials::start(
        &state.db,
        &state.products,
        account.user_id,
        product,
        &request.plan,
        Actor::MiniProgram,
        Client::MiniProgram,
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
    match entitlements::product_view(&state.db, &state.products, account.user_id, product, now)
        .await
    {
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
/// `codes_disabled`. Another account's order is `not_found`.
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
        let Some(order) = orders::get(&state.db, id)
            .await?
            .filter(|order| order.user_id == account.user_id)
        else {
            return Ok(None);
        };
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

/// `GET /gono/v1/wechat/account/deletion`: `{blockers: [...], endings: [...]}`, what deleting
/// the account would end (each with its `kind`: `subscription`, `kept_prices`,
/// `unredeemed_codes`, `records`) and what stops it.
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
                "endings": review.endings.iter().map(ending_json).collect::<Vec<_>>(),
            }),
        ),
        Err(err) => database(&err, "review a deletion"),
    }
}
