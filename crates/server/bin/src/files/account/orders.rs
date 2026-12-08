//! The account's orders (`docs/account-api.md`, "Pages the products link to"): the list on the
//! products tab ([`rows`]) and the page of one, `/account/orders/<id>` ([`page`]), with its
//! refunds and, for codes bought to give, the codes. An order of another account, or none,
//! answers `404`.
//!
//! Also what deleting the account ends ([`ending_line`]), which the overview shows above its
//! deletion form and the admin UI on its deletion page.

use askama::Template;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use gono_server_core::{
    codes, db,
    deletion::{Blocker, Ending},
    orders::{self, Kind, Order, Status},
    refunds::{self, Effect},
};

use super::{AccountFrame, Tab, products, purchase::money};
use crate::{
    app::AppState,
    files::{Visitor, internal, not_found, view::when},
    i18n::{Lang, Text, fill},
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
}

page!(OrderPage);

/// What `order` bought, in words: "Example App · Yearly".
pub(crate) fn what(state: &AppState, t: &Text, lang: Lang, order: &Order) -> String {
    let product = state
        .products
        .find(&order.product)
        .map_or(order.product.as_str(), |product| {
            product.name(lang == Lang::Zh)
        });
    let plan = products::plan_name_of(state, t, lang, &order.product, &order.plan);
    let count = order.quantity.to_string();
    let item = match order.kind {
        Kind::Plan => plan,
        Kind::Upgrade => fill(t.order_kind_upgrade, &[&plan]),
        Kind::Seats if order.quantity == 1 => t.order_kind_seat.to_owned(),
        Kind::Seats => fill(t.order_kind_seats, &[&count]),
        Kind::Codes if order.quantity == 1 => fill(t.order_kind_code, &[&plan]),
        Kind::Codes => fill(t.order_kind_codes, &[&count, &plan]),
    };
    format!("{product} · {item}")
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
    let t = visitor.t();
    let lang = visitor.lang();
    let orders = orders::of_user(&state.db, visitor.user.user_id).await?;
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

/// `GET /account/orders/<id>`: one order of the visitor's account.
pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let visitor = match super::account_visitor(&state, &headers, &uri).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let Ok(id) = id.parse::<i64>() else {
        return not_found(&visitor);
    };
    let found = async {
        let Some(order) = orders::get(&state.db, id).await? else {
            return Ok(None);
        };
        if order.user_id != visitor.user.user_id {
            return Ok(None);
        }
        let refunds = refunds::of_order(&state.db, id).await?;
        let codes = codes::of_order(&state.db, id).await?;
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
    let page = OrderPage {
        chrome: visitor.chrome(Nav::Account),
        frame: AccountFrame::new(&state, &visitor, Tab::Products, None, None),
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
    };
    web::render(StatusCode::OK, &page)
}

/// What deleting the account ends, in words.
pub(crate) fn ending_line(state: &AppState, t: &Text, lang: Lang, ending: &Ending) -> String {
    let name = |product: &str| {
        state.products.find(product).map_or_else(
            || product.to_owned(),
            |found| found.name(lang == Lang::Zh).to_owned(),
        )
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
        _ => String::new(),
    }
}

/// What refuses the account's own deletion, in words: its code until the blockers later
/// features add have words of their own here.
pub(crate) fn blocker_line(blocker: &Blocker) -> String {
    blocker.as_str().to_owned()
}
