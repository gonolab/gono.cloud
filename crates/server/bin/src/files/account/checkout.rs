//! Checking out on the website: `/account/purchase/<product>/checkout` (`docs/account-api.md`,
//! "Paying"), between the purchase page's Buy buttons and the order's page.
//!
//! - **`GET`** shows what is bought at what price now ([`quotes::quote`]), the disclosures of a
//!   one-time payment above the pay button (the amount, until when it runs, how long the order
//!   waits for its payment, the refund sentence, and an unticked box to agree to the terms of
//!   sale when `sale.terms_url` is set), and the methods of the sale's channels that charge the
//!   currency and fit the browser ([`Engine::offers`]). An order that costs nothing gets a
//!   button that places it. Every line is generated from the configuration: the page never
//!   speaks of auto-renewal, which payment channels do not offer yet.
//! - **`POST`** places the order ([`Engine::checkout`]) and sends the buyer on: to the order's
//!   page, which shows the channel's QR code, or to the channel's page through a short page
//!   whose script follows the link (a redirect after a form would have to pass the page's
//!   `form-action`, which names this origin only).
//!
//! The query and the form carry what is bought: `kind` (`plan`, `upgrade`, `seats`, `codes`),
//! `plan`, `quantity`, `currency` and `coupon`.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Form,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use gono_server_core::{
    coupons, db, entitlements,
    orders::{self, Order},
    quotes::{self, Ask, Kind, Quote},
};
use gono_server_plugins::payment_types::Action;
use serde::Deserialize;

use super::{AccountFrame, Tab, purchase::money};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::{Visitor, internal, not_found, view::encode_query, view::when},
    i18n::{Lang, Text, fill},
    payments::{self, Checkout, CheckoutError, Engine, Offer, Pay, Purchase},
    web::{self, Nav, page},
};

/// What is bought, as the query and the form carry it.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct Item {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    plan: String,
    #[serde(default)]
    quantity: String,
    #[serde(default)]
    currency: String,
    #[serde(default)]
    coupon: String,
}

impl Item {
    /// The item for the purchase page's links and forms.
    pub fn query(kind: Kind, plan: &str, quantity: i64, currency: &str, coupon: &str) -> String {
        let mut query = format!(
            "kind={}&plan={}&currency={}",
            kind.as_str(),
            encode_query(plan),
            encode_query(currency)
        );
        if quantity != 1 {
            query.push_str(&format!("&quantity={quantity}"));
        }
        if !coupon.is_empty() {
            query.push_str(&format!("&coupon={}", encode_query(coupon)));
        }
        query
    }

    /// What to ask the price of, or `None` for a kind or quantity that is not one.
    fn ask<'a>(&'a self, product: &'a str) -> Option<Ask<'a>> {
        let kind = Kind::parse(&self.kind)?;
        let quantity = match self.quantity.trim() {
            "" => 1,
            text => text.parse().ok()?,
        };
        let coupon = self.coupon.trim();
        Some(Ask {
            product,
            kind,
            plan: &self.plan,
            quantity,
            currency: &self.currency,
            coupon: (!coupon.is_empty()).then_some(coupon),
        })
    }

    /// The hidden fields of the pay form.
    fn hidden(&self) -> Vec<(&'static str, String)> {
        vec![
            ("kind", self.kind.clone()),
            ("plan", self.plan.clone()),
            ("quantity", self.quantity.clone()),
            ("currency", self.currency.clone()),
            ("coupon", self.coupon.clone()),
        ]
    }
}

/// The pay form.
#[derive(Debug, Deserialize)]
pub struct PayForm {
    #[serde(default)]
    csrf: String,
    #[serde(flatten)]
    item: Item,
    /// `free` or `<channel>:<method>`.
    #[serde(default)]
    pay: String,
    /// The box agreeing to the terms of sale.
    #[serde(default)]
    agree: String,
}

/// A way to pay on the page.
#[derive(Debug, Clone)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub checked: bool,
}

/// `account/checkout.html`.
#[derive(Template)]
#[template(path = "account/checkout.html")]
struct CheckoutPage {
    chrome: web::Chrome,
    frame: AccountFrame,
    title: String,
    /// The purchase page.
    back: String,
    /// Where the form posts.
    action: String,
    facts: Vec<(&'static str, String)>,
    /// The disclosures above the pay button.
    disclosures: Vec<String>,
    /// The terms of sale to agree to, when configured.
    terms_url: Option<String>,
    choices: Vec<Choice>,
    /// The order costs nothing.
    free: bool,
    /// "Pay ¥98.00".
    pay_label: String,
    hidden: Vec<(&'static str, String)>,
    /// Why nothing can be paid here: no channel, or WeChat's browser.
    closed: Option<&'static str>,
    /// What failed.
    error: Option<String>,
    /// The quote stands: the form is shown.
    payable: bool,
}

/// `account/pay_go.html`: on to the channel's page.
#[derive(Template)]
#[template(path = "account/pay_go.html")]
struct GoPage {
    chrome: web::Chrome,
    frame: AccountFrame,
    url: String,
    order: String,
}

page!(CheckoutPage, GoPage);

/// `GET /account/purchase/<product>/checkout`.
pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(product): Path<String>,
    Query(item): Query<Item>,
) -> Response {
    let visitor = match super::account_visitor(&state, &headers, &uri).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    render(&state, &visitor, &headers, &product, &item, None).await
}

/// `POST /account/purchase/<product>/checkout`.
pub async fn pay(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(product): Path<String>,
    Form(form): Form<PayForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let Some(on_sale) = super::purchase::on_sale(&state, &product) else {
        return not_found(&visitor);
    };
    let t = visitor.t();
    let item = &form.item;
    let again = |error: String| render(&state, &visitor, &headers, &product, item, Some(error));
    if on_sale.sale.terms_url.is_some() && form.agree.is_empty() {
        return again(t.pay_err_agree.to_owned()).await;
    }
    let (Some(ask), Some(pay)) = (item.ask(&product), Pay::parse(&form.pay)) else {
        return again(t.pay_err_method.to_owned()).await;
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let purchase = Purchase {
        user_id: visitor.user.user_id,
        ask,
        pay,
        client: payments::client_of(&headers),
        ip: client,
        openid: None,
        lang: visitor.lang(),
    };
    let engine = Engine::of(&state);
    match engine.checkout(&purchase).await {
        Ok(Ok(Checkout::Free(order))) => order_page(&order, "paid"),
        Ok(Ok(Checkout::Pay { order, action })) => match action {
            Action::Redirect(url) => go(&state, &visitor, &order, url),
            Action::Qr(_) | Action::ClientCall(_) => order_page(&order, ""),
        },
        Ok(Err(err)) => again(checkout_error(t, &err)).await,
        Err(err) => internal(&visitor, "check out", &err),
    }
}

/// To the order's page, with a notice.
fn order_page(order: &Order, done: &str) -> Response {
    let mut path = format!("{}/orders/{}", super::ACCOUNT, order.id);
    if !done.is_empty() {
        path.push_str(&format!("?done={done}"));
    }
    web::see_other(&path, &[])
}

/// The page that sends the buyer on to `url`, the channel's page.
pub(super) fn go(state: &AppState, visitor: &Visitor, order: &Order, url: String) -> Response {
    web::render(
        StatusCode::OK,
        &GoPage {
            chrome: visitor.chrome(Nav::Account),
            frame: AccountFrame::new(state, visitor, Tab::Products, None, None),
            url,
            order: format!("{}/orders/{}", super::ACCOUNT, order.id),
        },
    )
}

/// What a failed checkout says.
pub(super) fn checkout_error(t: &Text, err: &CheckoutError) -> String {
    match err {
        CheckoutError::Refused(refusal) => refusal_text(t, *refusal).to_owned(),
        CheckoutError::Plugin(refusal) => refusal.message.clone(),
        CheckoutError::NotFree => t.pay_err_not_free.to_owned(),
        CheckoutError::NoMethod => t.pay_err_method.to_owned(),
        CheckoutError::Channel(message) => fill(t.pay_err_channel, &[message]),
        CheckoutError::Unavailable => t.pay_err_unavailable.to_owned(),
    }
}

/// Why a quote refused, in words.
pub(crate) fn refusal_text(t: &Text, refusal: quotes::Refusal) -> &'static str {
    match refusal {
        quotes::Refusal::NotOnSale | quotes::Refusal::NotSold => t.pay_err_not_sold,
        quotes::Refusal::Quantity => t.pay_err_quantity,
        quotes::Refusal::SignIn => t.pay_err_sign_in,
        quotes::Refusal::NothingToUpgrade => t.pay_err_nothing_to_upgrade,
        quotes::Refusal::NoSeats => t.pay_err_no_seats,
        quotes::Refusal::Coupon(coupons::Refusal::Unknown) => t.buy_coupon_unknown,
        quotes::Refusal::Coupon(
            coupons::Refusal::Disabled | coupons::Refusal::NotYet | coupons::Refusal::Ended,
        ) => t.buy_coupon_unavailable,
        quotes::Refusal::Coupon(coupons::Refusal::UsedUp | coupons::Refusal::UsedByAccount) => {
            t.buy_coupon_used
        }
        quotes::Refusal::Coupon(_) => t.buy_coupon_not_for,
        quotes::Refusal::Currency => t.pay_err_currency,
    }
}

/// The checkout page of `item`, with `error` if the last try failed.
async fn render(
    state: &AppState,
    visitor: &Visitor,
    headers: &HeaderMap,
    product: &str,
    item: &Item,
    error: Option<String>,
) -> Response {
    let Some(on_sale) = super::purchase::on_sale(state, product) else {
        return not_found(visitor);
    };
    let t = visitor.t();
    let lang = visitor.lang();
    let now = db::unix_now();
    let back = format!(
        "{}/purchase/{product}?currency={}",
        super::ACCOUNT,
        encode_query(&item.currency)
    );
    let engine = Engine::of(state);
    let mut page = CheckoutPage {
        chrome: visitor.chrome(Nav::Account),
        frame: AccountFrame::new(state, visitor, Tab::Products, None, None),
        title: t.pay_title.to_owned(),
        back,
        action: format!("{}/purchase/{product}/checkout", super::ACCOUNT),
        facts: Vec::new(),
        disclosures: Vec::new(),
        terms_url: on_sale.sale.terms_url.as_ref().map(ToString::to_string),
        choices: Vec::new(),
        free: false,
        pay_label: String::new(),
        hidden: item.hidden(),
        closed: None,
        error,
        payable: false,
    };
    let Some(ask) = item.ask(product) else {
        page.error
            .get_or_insert_with(|| t.pay_err_not_sold.to_owned());
        return web::render(StatusCode::OK, &page);
    };
    let quote = match quotes::quote(
        &state.db,
        &state.products,
        Some(visitor.user.user_id),
        &ask,
        now,
    )
    .await
    {
        Ok(Ok(quote)) => quote,
        Ok(Err(refusal)) => {
            page.error = Some(refusal_text(t, refusal).to_owned());
            return web::render(StatusCode::OK, &page);
        }
        Err(err) => return internal(visitor, "checkout", &err),
    };
    // A plan runs from the end of the time it queues behind; an upgrade and seats say.
    let until = match quote.kind {
        Kind::Plan => match on_sale.product.plan(&quote.plan) {
            Some(plan) if plan.credits => None,
            Some(plan) => {
                match entitlements::start_for(
                    &state.db,
                    visitor.user.user_id,
                    on_sale.product,
                    plan,
                    now,
                )
                .await
                {
                    Ok(starts) => Some(plan.length().end(starts)),
                    Err(err) => return internal(visitor, "checkout", &err),
                }
            }
            None => None,
        },
        _ => quote.until,
    };
    page.facts = facts(state, t, lang, &quote);
    page.disclosures = disclosures(t, lang, &quote, until, page.terms_url.is_some(), now);
    if on_sale
        .product
        .plan(&quote.plan)
        .is_some_and(|plan| plan.credits && quote.kind == Kind::Plan)
    {
        page.disclosures.insert(
            1,
            fill(
                t.pay_credits,
                &[&money(quote.list, &quote.currency), &quote.currency],
            ),
        );
    }
    page.payable = true;
    if quote.amount == 0 {
        page.free = true;
        // Nothing is paid, so nothing waits for a payment.
        page.disclosures = vec![t.pay_free.to_owned()];
        return web::render(StatusCode::OK, &page);
    }
    let offers = engine
        .offers(
            on_sale.sale,
            &quote.currency,
            payments::client_of(headers),
            lang,
        )
        .await;
    if offers.is_empty() {
        page.payable = false;
        page.closed = Some(if super::purchase::in_wechat(headers) {
            t.buy_in_wechat
        } else {
            t.buy_not_open
        });
    }
    page.choices = choices(&offers);
    page.pay_label = fill(t.pay_button, &[&money(quote.amount, &quote.currency)]);
    web::render(StatusCode::OK, &page)
}

/// The ways to pay, the first chosen.
pub(super) fn choices(offers: &[Offer]) -> Vec<Choice> {
    offers
        .iter()
        .enumerate()
        .map(|(index, offer)| Choice {
            value: offer.value(),
            label: offer.method.label.clone(),
            checked: index == 0,
        })
        .collect()
}

/// What is bought and what it costs.
fn facts(state: &AppState, t: &Text, lang: Lang, quote: &Quote) -> Vec<(&'static str, String)> {
    let mut facts = vec![(
        t.order_what,
        payments::describe_item(
            &state.products,
            &quote.product,
            quote.kind,
            &quote.plan,
            quote.quantity,
            lang,
        ),
    )];
    // The list price is of one code, and of all the seats together.
    let list = match quote.kind {
        Kind::Codes => quote.list * quote.quantity,
        _ => quote.list,
    };
    if list > quote.subtotal {
        facts.push((t.order_list, money(list, &quote.currency)));
    }
    if let Some(coupon) = &quote.coupon {
        facts.push((t.order_coupon, coupons::grouped(coupon)));
    }
    if quote.credit > 0 {
        facts.push((t.order_credit, money(quote.credit, &quote.currency)));
    }
    facts.push((t.order_amount, money(quote.amount, &quote.currency)));
    facts
}

/// The disclosures of a one-time payment: its amount, until when it runs, how long the order
/// waits, and the refund sentence.
fn disclosures(
    t: &Text,
    lang: Lang,
    quote: &Quote,
    until: Option<i64>,
    terms: bool,
    now: i64,
) -> Vec<String> {
    let mut lines = vec![fill(t.pay_once, &[&money(quote.amount, &quote.currency)])];
    match (quote.kind, until) {
        (Kind::Codes, _) => lines.push(t.pay_codes.to_owned()),
        (Kind::Seats, Some(until)) => {
            lines.push(fill(t.pay_seats_until, &[&when(lang, now, until).0]));
        }
        (Kind::Plan | Kind::Upgrade, Some(until)) => {
            lines.push(fill(t.pay_until, &[&when(lang, now, until).0]));
        }
        _ => {}
    }
    lines.push(fill(t.pay_window, &[&(orders::PAY_SECS / 60).to_string()]));
    lines.push(
        if terms {
            t.pay_refunds_terms
        } else {
            t.pay_refunds_ask
        }
        .to_owned(),
    );
    lines
}
