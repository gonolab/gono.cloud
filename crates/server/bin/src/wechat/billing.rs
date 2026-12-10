//! What the mini program shows of metered usage (`docs/wechat-miniprogram.md`, "Billing"):
//! the account's credits or postpaid terms, this month's usage by meter, its bills and its
//! ledger, and paying a bill through a payment channel (`crate::payments`), of one product with
//! meters: each is paid for on its own (D45). Credits are bought as the plans of the product
//! (`prices` and `orders` of [`super::commerce`]).
//!
//! | Request | What it does |
//! |---|---|
//! | `GET /gono/v1/wechat/billing?product=&before=` | `{product, products, account, month, usage, bills, entries, more}`; `404 not_found` while the server meters nothing, or for a `product` without meters. |
//! | `GET /gono/v1/wechat/bills/<number>` | One bill with its `lines` and the `methods` to pay it with. |
//! | `POST /gono/v1/wechat/bills/<number>/pay` `{pay}` | Places the order that pays it and starts paying it: `201 {order, payment}` as an order of a plan. |
//!
//! A bill collected through automatic payment ([`super::autopay`]) says how in `collection`
//! of its answer, and offers no methods while it is being charged.

use std::net::SocketAddr;

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, Query, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    bills::{self, Bill},
    credits, db,
    deletion::Blocker,
    mandates::{self, Collection},
    metering::{self, Meter},
    orders::Kind,
    organizations,
    quotes::Ask,
};
use gono_server_plugins::payment_types::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    commerce::{checkout_error, openid, order_json, payment_json},
    database, error, json, parse, session_account, wechat_of,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    i18n::Lang,
    payments::{Checkout, Engine, Pay, Purchase},
};

/// How many ledger entries one answer holds.
const ENTRIES: i64 = 50;

/// How many bills one answer holds.
const BILLS: i64 = 24;

/// A blocker of the account's deletion with its details.
pub fn blocker_json(blocker: &Blocker) -> Value {
    let mut value = match blocker {
        Blocker::UnpaidBill {
            number,
            amount,
            currency,
        } => json!({ "number": number, "amount": amount, "currency": currency }),
        Blocker::PaysForOrganization { name } => json!({ "organization": name }),
        #[allow(unreachable_patterns)]
        _ => json!({}),
    };
    value["kind"] = blocker.as_str().into();
    value
}

/// A bill, as the answers hold it.
pub(super) fn bill_json(bill: &Bill) -> Value {
    json!({
        "number": bill.number,
        "product": bill.product,
        "period_start": bill.period_start,
        "period_end": bill.period_end,
        "amount": bill.amount,
        "forgiven": bill.forgiven,
        "currency": bill.currency,
        "state": bill.state.as_str(),
        "issued_at": bill.issued_at,
        "due_at": bill.due_at,
        "paid_at": bill.paid_at,
        "order": bill.order_id,
    })
}

/// The query of `page`.
#[derive(Debug, Default, Deserialize)]
pub struct BillingQuery {
    /// The product with meters; the first by default.
    #[serde(default)]
    product: Option<String>,
    /// The ledger before this entry.
    #[serde(default)]
    before: Option<i64>,
}

/// `GET /gono/v1/wechat/billing?product=&before=`: `product` (the slug of the product with
/// meters asked for, the first by default, whose credits plans `prices` lists), `products`
/// (`{slug, name}` of every product with meters, to switch between), `account` (`null` until a top-up or an admin opens one, else
/// `{currency, balance, postpaid, cap, limited, low}`: `limited` is `credits`, `overdue` or
/// `cap` while the metered services are at their free tier), `month` (`{start, end}` in the
/// sale's time zone), `usage` (`{meter, used, included, amount, currency, unit, price}` of
/// each meter this month: `used` in bytes, byte-hours or requests, `amount` charged),
/// `bills` (the latest, open ones included), `entries` (the ledger, latest first: `{id, kind,
/// amount, currency, balance, order, note, at}`) and `more` (older entries exist: ask again
/// with `before` the last `id`).
pub async fn page(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<BillingQuery>,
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
    let Some(product) =
        crate::files::account::billing::metered_product(&state.products, query.product.as_deref())
    else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let slug = product.slug.as_str();
    let user_id = account.user_id;
    let now = db::unix_now();
    let month = metering::month_of(now, metering::offset_of(product));
    let found = async {
        let billing = credits::get(&state.db, user_id, slug).await?;
        let totals = metering::totals(&state.db, user_id, slug, month.0, month.1).await?;
        let bills = bills::of_user(&state.db, user_id, Some(slug), BILLS).await?;
        let entries = credits::entries(&state.db, user_id, slug, query.before, ENTRIES + 1).await?;
        Ok::<_, gono_server_core::Error>((billing, totals, bills, entries))
    }
    .await;
    let (billing, totals, bills, mut entries) = match found {
        Ok(found) => found,
        Err(err) => return database(&err, "read the billing of an account"),
    };
    let currency = billing
        .as_ref()
        .map(|billing| billing.currency.clone())
        .or_else(|| {
            product
                .sale
                .as_ref()
                .and_then(|sale| sale.currency())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let more = entries.len() > usize::try_from(ENTRIES).unwrap_or(usize::MAX);
    entries.truncate(usize::try_from(ENTRIES).unwrap_or(usize::MAX));
    let usage: Vec<Value> = Meter::ALL
        .into_iter()
        .filter_map(|meter| product.meter(meter).map(|config| (meter, config)))
        .map(|(meter, config)| {
            let total = totals.iter().find(|total| total.meter == meter);
            json!({
                "meter": meter.as_str(),
                "used": total.map_or(0, |total| total.used),
                "included": total.map_or(0, |total| total.included),
                "amount": total.map_or(0, |total| total.amount),
                "currency": currency,
                "unit": config.unit,
                "price": config.price(&currency),
            })
        })
        .collect();
    json(
        StatusCode::OK,
        &json!({
            "product": product.slug,
            "products": state
                .products
                .metered()
                .map(|each| json!({ "slug": each.slug, "name": each.name(true) }))
                .collect::<Vec<_>>(),
            "account": billing.map(|billing| json!({
                "currency": billing.currency,
                "balance": billing.balance,
                "postpaid": billing.postpaid,
                "cap": billing.cap,
                "limited": billing.limited.map(|(_, limit)| limit.as_str()),
                "low": billing.low_since.is_some() && !billing.postpaid,
            })),
            "month": { "start": month.0, "end": month.1 },
            "usage": usage,
            "bills": bills
                .iter()
                .filter(|bill| bill.state != bills::State::Void)
                .map(bill_json)
                .collect::<Vec<_>>(),
            "entries": entries
                .iter()
                .map(|entry| json!({
                    "id": entry.id,
                    "kind": entry.kind.as_str(),
                    "amount": entry.amount,
                    "currency": entry.currency,
                    "balance": entry.balance,
                    "order": entry.order_id,
                    "note": entry.note,
                    "at": entry.at,
                }))
                .collect::<Vec<_>>(),
            "more": more,
        }),
    )
}

/// The bill `number` of the session's account, or of the organization it pays for
/// ([`organizations::acts_for`]), with the client's address and the session's identity, or the
/// response that ends the request.
async fn own_bill(
    state: &AppState,
    headers: &HeaderMap,
    peer: SocketAddr,
    number: &str,
) -> Result<(Bill, std::net::IpAddr, i64), Box<Response>> {
    let wechat = wechat_of(state)?;
    let client = client_ip(peer.ip(), headers, &state.trusted_proxies);
    let account = session_account(state, &wechat, client, headers).await?;
    let found = async {
        let Some(bill) = bills::by_number(&state.db, number).await? else {
            return Ok(None);
        };
        Ok::<_, gono_server_core::Error>(
            organizations::acts_for(&state.db, account.user_id, bill.user_id)
                .await?
                .then_some(bill),
        )
    }
    .await;
    match found {
        Ok(Some(bill)) => Ok((bill, client, account.identity_id)),
        Ok(None) => Err(Box::new(error(StatusCode::NOT_FOUND, "not_found"))),
        Err(err) => Err(Box::new(database(&err, "read a bill"))),
    }
}

/// `GET /gono/v1/wechat/bills/<number>`: `{bill, lines, methods, collection}`: `lines`
/// (`{meter, used, included, amount}`), and while the bill is to be paid, `methods` (`{pay,
/// channel, method, label}`, the methods of the mini program in the bill's currency; empty:
/// payment is not open, or automatic payment charges it); `collection` is how automatic
/// payment collects it (`collecting`, `collected`, `failed`, `over_cap`) or `null`.
pub async fn bill(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(number): Path<String>,
) -> Response {
    let (bill, _, _) = match own_bill(&state, &headers, peer, &number).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let lines = match bills::lines(&state.db, bill.id).await {
        Ok(lines) => lines,
        Err(err) => return database(&err, "read the lines of a bill"),
    };
    let sale = state
        .products
        .find(&bill.product)
        .and_then(|product| product.sale.as_ref());
    let collection = mandates::collection_of(&state.db, bill.id)
        .await
        .ok()
        .flatten()
        .map(|(collection, ..)| collection);
    let methods: Vec<Value> = match sale {
        Some(sale) if bill.state.unpaid() && collection != Some(Collection::Collecting) => {
            Engine::of(&state)
                .offers(
                    sale,
                    &bill.currency,
                    Some(bill.amount),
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
                .collect()
        }
        _ => Vec::new(),
    };
    json(
        StatusCode::OK,
        &json!({
            "bill": bill_json(&bill),
            "lines": lines
                .iter()
                .map(|line| json!({
                    "meter": line.meter.as_str(),
                    "used": line.used,
                    "included": line.included,
                    "amount": line.amount,
                }))
                .collect::<Vec<_>>(),
            "methods": methods,
            "collection": collection.map(Collection::as_str),
        }),
    )
}

/// The body of `pay`.
#[derive(Debug, Deserialize)]
struct PayRequest {
    /// `<channel>:<method>` of the bill's `methods`.
    pay: String,
}

/// `POST /gono/v1/wechat/bills/<number>/pay` `{pay}`: places the order that pays the bill and
/// starts paying it through `pay`. `201 {order, payment}` as `products/<product>/orders`;
/// `409 not_unpaid` for a bill that is not to be paid, `409 no_method` for a method not
/// offered.
pub async fn pay(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(number): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (bill, client, identity_id) = match own_bill(&state, &headers, peer, &number).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let request: PayRequest = match parse(body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let Some(pay) = Pay::parse(&request.pay) else {
        return error(StatusCode::BAD_REQUEST, "bad_pay");
    };
    let (Some(product), true) = (state.products.find(&bill.product), bill.state.unpaid()) else {
        return error(StatusCode::CONFLICT, "not_unpaid");
    };
    // Not while automatic payment charges it, which would pay it twice.
    if let Ok(Some((Collection::Collecting, ..))) =
        mandates::collection_of(&state.db, bill.id).await
    {
        return error(StatusCode::CONFLICT, "collecting");
    }
    let openid = match openid(&state, identity_id).await {
        Ok(openid) => openid,
        Err(response) => return *response,
    };
    let purchase = Purchase {
        user_id: bill.user_id,
        ask: Ask {
            product: &product.slug,
            kind: Kind::Plan,
            plan: &bill.number,
            quantity: 1,
            currency: &bill.currency,
            coupon: None,
        },
        pay,
        client: Client::WechatMiniProgram,
        ip: client,
        openid: openid.as_deref(),
        lang: Lang::Zh,
    };
    match Engine::of(&state).pay_bill(&bill.number, &purchase).await {
        Ok(Ok(Checkout::Free(order))) => json(
            StatusCode::CREATED,
            &json!({ "order": order_json(&order), "payment": null }),
        ),
        Ok(Ok(Checkout::Pay { order, action })) => json(
            StatusCode::CREATED,
            &json!({ "order": order_json(&order), "payment": payment_json(&action) }),
        ),
        Ok(Err(err)) => checkout_error(&err),
        Err(err) => database(&err, "pay a bill"),
    }
}
