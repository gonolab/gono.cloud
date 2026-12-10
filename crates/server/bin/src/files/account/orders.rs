//! The account's orders (`docs/account-api.md`, "8. Buying, and the pages products link to"):
//! the list on the products tab ([`rows`]) and the page of one, `/account/orders/<id>`
//! ([`page`]), with its refunds and, for codes bought to give, the codes. An order of another
//! account, or none, answers `404`; the payer of an organization sees and pays the
//! organization's orders too.
//!
//! An order waiting for its payment shows how to pay it (`crate::payments`): the channel's QR
//! code again, or a button back to the channel's page ([`pay`]), until when it waits, "I have
//! paid", which asks the channel at once ([`check`]), and a button that cancels it
//! ([`cancel`]). The page's script polls [`status`] and reloads once the order is paid or
//! closed. The channel sends the buyer back to the page with `?check=1`, which asks the
//! channel before the page is shown.
//!
//! Also what deleting the account ends ([`ending_line`]), which the overview shows above its
//! deletion form and the admin UI on its deletion page.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Form, Json,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use gono_server_core::{
    codes, db,
    deletion::{Blocker, Ending},
    orders::{self, Kind, Order, Status},
    organizations,
    refunds::{self, Effect},
};
use gono_server_plugins::payment_types::Action;
use serde::Deserialize;

use super::{AccountFrame, Tab, purchase::money};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::{Visitor, internal, not_found, view::when},
    i18n::{Lang, Text, fill},
    payments::{self, Engine},
    web::{self, Chrome, Nav, page},
};

/// How many orders the products tab lists; the rest are on their pages only.
pub const LISTED: usize = 50;

/// One order in a list.
#[derive(Debug, Clone)]
pub struct OrderRow {
    /// Its page.
    pub href: String,
    /// "#12".
    pub number: String,
    /// When it was placed.
    pub when: String,
    pub when_iso: String,
    /// "Example App · Yearly", "Example App · 2 add-on seats".
    pub what: String,
    /// "¥99.00".
    pub amount: String,
    /// "Paid", "Refunded", ...
    pub status: &'static str,
    /// The status is a settled one (paid), for the style.
    pub paid: bool,
}

/// One refund on an order's page.
#[derive(Debug, Clone)]
pub struct RefundRow {
    pub when: String,
    pub amount: String,
    /// "Time taken back", ...
    pub effect: &'static str,
    pub reason: String,
}

/// One code bought to give.
#[derive(Debug, Clone)]
pub struct CodeRow {
    pub code: String,
    /// "Redeemed …" or "Not redeemed".
    pub state: String,
    pub redeemed: bool,
}

/// `account/order.html`.
#[derive(Template)]
#[template(path = "account/order.html")]
struct OrderPage {
    chrome: Chrome,
    frame: AccountFrame,
    title: String,
    /// The facts, label and value.
    facts: Vec<(&'static str, String)>,
    refunds: Vec<RefundRow>,
    codes: Vec<CodeRow>,
    /// The codes were disabled by a refund.
    codes_disabled: bool,
    /// The order bought codes to give and was paid.
    gift: bool,
    /// How to pay it, while it waits for its payment.
    payment: Option<PaymentPanel>,
}

/// How to pay an order that waits for its payment.
#[derive(Debug, Clone)]
pub struct PaymentPanel {
    /// The channel's QR code, as SVG.
    pub qr: Option<String>,
    /// "Scan the QR code with WeChat to pay ¥98.00."
    pub scan: Option<String>,
    /// "Pay by …".
    pub by: String,
    pub by_iso: String,
    /// The method leads to the channel's page: the button goes there again.
    pub resume: bool,
    /// Where the forms post: `/account/orders/<id>`.
    pub base: String,
}

/// The query of an order's page.
#[derive(Debug, Default, Deserialize)]
pub struct OrderQuery {
    /// The channel sent the buyer back: ask it first.
    #[serde(default)]
    check: String,
    /// What was done: `paid`, `cancelled`.
    #[serde(default)]
    done: String,
    /// What failed: `not-yet`, `cancel`, `expired`, `channel`.
    #[serde(default)]
    failed: String,
}

/// The forms of an order's page.
#[derive(Debug, Deserialize)]
pub struct OrderForm {
    #[serde(default)]
    csrf: String,
}

page!(OrderPage);

/// What `order` bought, in words: "Example App · Yearly".
pub(crate) fn what(state: &AppState, _t: &Text, lang: Lang, order: &Order) -> String {
    payments::describe(&state.products, order, lang)
}

/// The status of an order, in words.
pub(crate) fn status(t: &Text, status: Status) -> &'static str {
    match status {
        Status::Pending => t.order_pending,
        Status::Paid => t.order_paid,
        Status::Refunded => t.order_refunded,
        Status::Closed => t.order_closed,
    }
}

/// What a refund did, in words.
pub(crate) fn effect(t: &Text, effect: Effect) -> &'static str {
    match effect {
        Effect::Full => t.refund_full,
        Effect::Keep => t.refund_keep,
        Effect::Shrink => t.refund_shrink,
    }
}

/// The orders of the visitor's account, newest first: at most [`LISTED`].
pub(super) async fn rows(
    state: &AppState,
    visitor: &Visitor,
    now: i64,
) -> gono_server_core::Result<Vec<OrderRow>> {
    rows_of(state, visitor, visitor.user.user_id, now).await
}

/// The orders of account `user_id` (the visitor's, or the organization's it pays for), newest
/// first: at most [`LISTED`].
pub(super) async fn rows_of(
    state: &AppState,
    visitor: &Visitor,
    user_id: i64,
    now: i64,
) -> gono_server_core::Result<Vec<OrderRow>> {
    let t = visitor.t();
    let lang = visitor.lang();
    let orders = orders::of_user(&state.db, user_id).await?;
    Ok(orders
        .iter()
        .filter(|order| order.status != Status::Closed)
        .take(LISTED)
        .map(|order| {
            let (when, when_iso) = when(lang, now, order.created_at);
            OrderRow {
                href: format!("{}/orders/{}", super::ACCOUNT, order.id),
                number: format!("#{}", order.id),
                when,
                when_iso,
                what: what(state, t, lang, order),
                amount: money(order.amount, &order.currency),
                status: status(t, order.status),
                paid: order.status == Status::Paid,
            }
        })
        .collect())
}

/// The order `id` (as the path has it) of the visitor's account, or of the organization it pays
/// for ([`organizations::acts_for`]).
async fn own_order(
    state: &AppState,
    visitor: &Visitor,
    id: &str,
) -> Result<Option<Order>, gono_server_core::Error> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    let Some(order) = orders::get(&state.db, id).await? else {
        return Ok(None);
    };
    Ok(
        organizations::acts_for(&state.db, visitor.user.user_id, order.user_id)
            .await?
            .then_some(order),
    )
}

/// `GET /account/orders/<id>`: one order of the visitor's account.
pub async fn page(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
    Query(query): Query<OrderQuery>,
) -> Response {
    let visitor = match super::account_visitor(&state, &headers, &uri).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let engine = Engine::of(&state);
    let found = async {
        let Some(mut order) = own_order(&state, &visitor, &id).await? else {
            return Ok(None);
        };
        if !query.check.is_empty() && order.status == Status::Pending {
            let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
            order = engine.check(&order, Some(client)).await?;
        }
        let refunds = refunds::of_order(&state.db, order.id).await?;
        let codes = codes::of_order(&state.db, order.id).await?;
        Ok::<_, gono_server_core::Error>(Some((order, refunds, codes)))
    }
    .await;
    let (order, refunds, (codes, codes_disabled)) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "order", &err),
    };
    let t = visitor.t();
    let lang = visitor.lang();
    let now = db::unix_now();
    let mut facts = vec![
        (t.order_pay_number, order.number.clone()),
        (t.order_what, what(&state, t, lang, &order)),
        (t.order_status, status(t, order.status).to_owned()),
        (t.order_placed, when(lang, now, order.created_at).0),
    ];
    if order.list_amount > order.price {
        facts.push((t.order_list, money(order.list_amount, &order.currency)));
    }
    if let Some(coupon) = &order.coupon {
        facts.push((t.order_coupon, gono_server_core::coupons::grouped(coupon)));
    }
    if order.credit > 0 {
        facts.push((t.order_credit, money(order.credit, &order.currency)));
    }
    facts.push((t.order_amount, money(order.amount, &order.currency)));
    if let Some(ends_at) = order.ends_at {
        facts.push((t.order_ends, when(lang, now, ends_at).0));
    }
    let gift = order.kind == Kind::Codes && order.status != Status::Pending;
    let payment = match order.status {
        Status::Pending if !order.expired(now) => {
            Some(payment_panel(&engine, &headers, t, lang, &order, now).await)
        }
        _ => None,
    };
    let notice = match query.done.as_str() {
        "paid" if order.status == Status::Paid => Some(t.order_pay_done.to_owned()),
        "cancelled" => Some(t.order_pay_cancelled.to_owned()),
        _ => None,
    };
    let error = match query.failed.as_str() {
        "not-yet" if order.status == Status::Pending => Some(t.order_pay_not_yet.to_owned()),
        "cancel" => Some(t.order_pay_cancel_failed.to_owned()),
        "expired" => Some(t.order_pay_expired.to_owned()),
        "channel" => Some(t.pay_err_unavailable.to_owned()),
        _ if order.status == Status::Pending && payment.is_none() => {
            Some(t.order_pay_expired.to_owned())
        }
        _ => None,
    };
    let page = OrderPage {
        chrome: visitor.chrome(Nav::Account),
        frame: AccountFrame::new(&state, &visitor, Tab::Products, notice, error),
        title: fill(t.order_title, &[&order.id.to_string()]),
        facts,
        refunds: refunds
            .iter()
            .map(|refund| RefundRow {
                when: when(lang, now, refund.created_at).0,
                amount: money(refund.amount, &refund.currency),
                effect: effect(t, refund.effect),
                reason: refund.reason.clone(),
            })
            .collect(),
        codes: codes
            .iter()
            .map(|code| CodeRow {
                code: code.code.clone(),
                state: code.redeemed_at.map_or_else(
                    || t.order_code_open.to_owned(),
                    |at| fill(t.order_code_redeemed, &[&when(lang, now, at).0]),
                ),
                redeemed: code.redeemed_at.is_some(),
            })
            .collect(),
        codes_disabled,
        gift,
        payment,
    };
    web::render(StatusCode::OK, &page)
}

/// How to pay pending `order`.
async fn payment_panel(
    engine: &Engine,
    headers: &HeaderMap,
    t: &Text,
    lang: Lang,
    order: &Order,
    now: i64,
) -> PaymentPanel {
    let amount = money(order.amount, &order.currency);
    let qr = order.pay_qr.as_deref().and_then(crate::qr::svg);
    let scan = match (&qr, &order.pay_method) {
        (Some(_), Some(method)) => Some(
            match engine
                .method_label(&order.channel, method, payments::client_of(headers), lang)
                .await
            {
                Some(label) => fill(t.order_pay_scan, &[&label, &amount]),
                None => fill(t.order_pay_scan_any, &[&amount]),
            },
        ),
        _ => None,
    };
    let expires = order
        .expires_at
        .unwrap_or(order.created_at + orders::PAY_SECS);
    let (by, by_iso) = when(lang, now, expires);
    PaymentPanel {
        resume: qr.is_none() && order.pay_method.is_some(),
        qr,
        scan,
        by: fill(t.order_pay_by, &[&by]),
        by_iso,
        base: format!("{}/orders/{}", super::ACCOUNT, order.id),
    }
}

/// Back to the order's page, with `query`.
fn back(order: &Order, query: &str) -> Response {
    web::see_other(
        &format!("{}/orders/{}?{query}", super::ACCOUNT, order.id),
        &[],
    )
}

/// `GET /account/orders/<id>/status`: `{"status": "pending"}`, for the page's script.
pub async fn status_json(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let Some(visitor) = crate::files::visitor(&state, &headers, &uri).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match own_order(&state, &visitor, &id).await {
        Ok(Some(order)) => {
            Json(serde_json::json!({ "status": order.status.as_str() })).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "cannot read an order's status");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `POST /account/orders/<id>/check`: "I have paid": asks the channel at once.
pub async fn check(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
    Form(form): Form<OrderForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let order = match own_order(&state, &visitor, &id).await {
        Ok(Some(order)) => order,
        Ok(None) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "check an order", &err),
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    match Engine::of(&state).check(&order, Some(client)).await {
        Ok(order) if order.status == Status::Paid => back(&order, "done=paid"),
        Ok(order) if order.status == Status::Pending => back(&order, "failed=not-yet"),
        Ok(order) => back(&order, ""),
        Err(err) => internal(&visitor, "check an order", &err),
    }
}

/// `POST /account/orders/<id>/cancel`: closes the order at its channel and here.
pub async fn cancel(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
    Form(form): Form<OrderForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let order = match own_order(&state, &visitor, &id).await {
        Ok(Some(order)) => order,
        Ok(None) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "cancel an order", &err),
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    match Engine::of(&state).close(&order, Some(client)).await {
        Ok(true) => back(&order, "done=cancelled"),
        Ok(false) => back(&order, "failed=cancel"),
        Err(err) => internal(&visitor, "cancel an order", &err),
    }
}

/// `POST /account/orders/<id>/pay`: back to the channel's page of a pending order.
pub async fn pay(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
    Form(form): Form<OrderForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let order = match own_order(&state, &visitor, &id).await {
        Ok(Some(order)) => order,
        Ok(None) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "pay an order", &err),
    };
    if order.status != Status::Pending {
        return back(&order, "");
    }
    if order.expired(db::unix_now()) {
        return back(&order, "failed=expired");
    }
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    match Engine::of(&state)
        .resume(
            &order,
            payments::client_of(&headers),
            client,
            None,
            visitor.lang(),
        )
        .await
    {
        Ok(Ok(Action::Redirect(url))) => super::checkout::go(&state, &visitor, &order, url),
        Ok(Ok(_)) => back(&order, ""),
        Ok(Err(_)) => back(&order, "failed=channel"),
        Err(err) => internal(&visitor, "pay an order", &err),
    }
}

/// What deleting the account ends, in words.
pub(crate) fn ending_line(state: &AppState, t: &Text, lang: Lang, ending: &Ending) -> String {
    let name = |product: &str| {
        state.products.find(product).map_or_else(
            || product.to_owned(),
            |found| found.name(lang == Lang::Zh).to_owned(),
        )
    };
    let of_product = |amount: String, product: &str| {
        if state.products.metered().nth(1).is_some() {
            format!("{amount} · {}", name(product))
        } else {
            amount
        }
    };
    let now = db::unix_now();
    match ending {
        Ending::Subscription {
            product,
            paid_until,
        } => fill(
            t.ending_subscription,
            &[&name(product), &when(lang, now, *paid_until).0],
        ),
        Ending::KeptPrices { product, count } => {
            fill(t.ending_kept_prices, &[&name(product), &count.to_string()])
        }
        Ending::UnredeemedCodes { product, count } => fill(
            t.ending_unredeemed_codes,
            &[&name(product), &count.to_string()],
        ),
        Ending::Records { orders, years } => {
            fill(t.ending_records, &[&orders.to_string(), &years.to_string()])
        }
        Ending::AutoRenewal { product, channel } => {
            fill(t.ending_auto_renewal, &[&name(product), channel])
        }
        // The product is named when several have meters, each paid for on its own (D45).
        Ending::AutomaticBills { product, channel } => fill(
            t.ending_automatic_bills,
            &[&of_product(channel.clone(), product)],
        ),
        Ending::Credits {
            product,
            balance,
            currency,
        } => fill(
            t.ending_credits,
            &[&of_product(money(*balance, currency), product)],
        ),
        Ending::UnbilledUsage {
            product,
            amount,
            currency,
        } => fill(
            t.ending_unbilled_usage,
            &[&of_product(money(*amount, currency), product)],
        ),
        _ => String::new(),
    }
}

/// What refuses the account's own deletion, in words; its code for blockers later features
/// add until they have words of their own here.
pub(crate) fn blocker_line(t: &Text, blocker: &Blocker) -> String {
    match blocker {
        Blocker::UnpaidBill {
            number,
            amount,
            currency,
        } => fill(t.blocker_unpaid_bill, &[number, &money(*amount, currency)]),
        Blocker::PaysForOrganization { name } => fill(t.blocker_pays_for_organization, &[name]),
        #[allow(unreachable_patterns)]
        other => other.as_str().to_owned(),
    }
}
