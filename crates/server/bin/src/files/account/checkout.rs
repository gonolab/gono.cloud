//! Checking out on the website: `/account/purchase/<product>/checkout` (`docs/account-api.md`,
//! "Paying"), between the purchase page's Buy buttons and the order's page.
//!
//! - **`GET`** shows what is bought at what price now ([`quotes::quote`]), the disclosures of a
//!   one-time payment above the pay button (the amount, until when it runs, how long the order
//!   waits for its payment, the refund sentence, and an unticked box to agree to the terms of
//!   sale when `sale.terms_url` is set), and the methods of the sale's channels that charge the
//!   currency and fit the browser ([`Engine::offers`]). An order that costs nothing gets a
//!   button that places it. Every line is generated from the configuration.
//! - **Auto-renewal.** A plan that costs something, of an account that does not renew the
//!   product automatically yet, also gets a second form while a channel of the sale that
//!   charges the currency signs mandates ([`Engine::mandate_channels`]): its disclosures above
//!   its button say the period, the price of each period (without the coupon, which counts for
//!   the first only), that it renews automatically through which channel, the first charge
//!   (now) and the next (around the end of the first period), that a higher price needs consent,
//!   how to cancel, and the refund sentence, with an unticked box to agree to auto-renewal.
//!   A trial that needs auto-renewal (`trial_mandate`; `trial=<plan>` in the query, `plan` the
//!   plan it converts to) has that form only: nothing is charged now, the first charge is
//!   around the trial's end, and cancelling during the trial ends it.
//! - **`POST`** places the order ([`Engine::checkout`]) or starts signing
//!   ([`Engine::sign`], with `renew=<channel>`) and sends the buyer on: to the order's page,
//!   which shows the channel's QR code, or to the channel's page through a short page whose
//!   script follows the link (a redirect after a form would have to pass the page's
//!   `form-action`, which names this origin only). Signing for a trial shows the channel's QR
//!   code itself, with a link to the purchase page that asks the channel.
//!
//! The query and the form carry what is bought: `kind` (`plan`, `upgrade`, `seats`, `codes`),
//! `plan`, `quantity`, `currency`, `coupon` and `trial`.
//!
//! **For an organization** (`org=1`, from the organization tab): the payer buys for the
//! organization it pays for, whose holder account is the buyer ([`buyer`]): its prices, its
//! time line, its order, which the payer sees and pays. The payer may sign auto-renewal for it
//! (D43): each period's price includes the add-on seats it then holds, so more seats wait for
//! the payer's consent to the higher price, and handing the organization over or dissolving it
//! ends the mandate. A trial that needs auto-renewal is tried once per organization and
//! product, on a product sold to organizations.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Form,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use gono_server_core::{
    coupons, db, entitlements, mandates,
    orders::{self, Order},
    organizations,
    products::Plan,
    quotes::{self, Ask, Kind, Quote},
    trials,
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
    renewals::{Sign, SignError, Signing},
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
    /// The trial (`trial_mandate`) that auto-renewal of `plan` starts.
    #[serde(default)]
    trial: String,
    /// Not empty: bought for the organization the buyer pays for
    /// ([`super::organization`]), one-time only.
    #[serde(default)]
    org: String,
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
            ("trial", self.trial.clone()),
            ("org", self.org.clone()),
        ]
    }

    /// It is bought for the buyer's organization.
    fn for_org(&self) -> bool {
        !self.org.trim().is_empty()
    }

    /// The trial plan asked for, if any.
    fn trial(&self) -> Option<&str> {
        Some(self.trial.trim()).filter(|trial| !trial.is_empty())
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
    /// The channel to renew automatically through, instead of paying once.
    #[serde(default)]
    renew: String,
    /// The box agreeing to auto-renewal.
    #[serde(default)]
    renew_agree: String,
}

/// The auto-renewal form of the page.
#[derive(Debug, Clone)]
pub struct RenewForm {
    /// The channels that sign mandates, the first chosen.
    pub channels: Vec<Choice>,
    /// Its disclosures above its button.
    pub disclosures: Vec<String>,
    /// "Pay ¥98.00 and renew automatically", or the trial's.
    pub button: String,
}

/// A QR code to sign a mandate with, for a trial.
#[derive(Debug, Clone)]
pub struct SignQr {
    /// The QR code, as SVG.
    pub svg: String,
    /// The purchase page, which asks the channel.
    pub check: String,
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
    /// Auto-renewal, while it is offered.
    renew: Option<RenewForm>,
    /// Signing for a trial: the channel's QR code.
    signing: Option<SignQr>,
}

/// `account/pay_go.html`: on to the channel's page, by a link or a form it posts, or the
/// channel's instructions.
#[derive(Template)]
#[template(path = "account/pay_go.html")]
struct GoPage {
    chrome: web::Chrome,
    frame: AccountFrame,
    url: String,
    /// The form is posted to `url` with these fields.
    post: bool,
    fields: Vec<(String, String)>,
    /// Instead of going on: what the channel says to do.
    instructions: Option<String>,
    /// The page to come back to: the order's, or the purchase page.
    back: String,
    back_label: &'static str,
}

page!(CheckoutPage, GoPage);

/// The account that buys `item`: the visitor's, or for an organization (`org=1`) its holder,
/// with its name. `None` when the visitor pays for no organization.
async fn buyer(
    state: &AppState,
    visitor: &Visitor,
    item: &Item,
) -> Result<Option<(i64, Option<String>)>, gono_server_core::Error> {
    if !item.for_org() {
        return Ok(Some((visitor.user.user_id, None)));
    }
    Ok(organizations::paid_by(&state.db, visitor.user.user_id)
        .await?
        .map(|organization| (organization.holder_id, Some(organization.name))))
}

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
    let buyer = match buyer(&state, &visitor, item).await {
        Ok(Some((buyer, _))) => buyer,
        Ok(None) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "check out", &err),
    };
    if on_sale.sale.terms_url.is_some() && form.agree.is_empty() {
        return again(t.pay_err_agree.to_owned()).await;
    }
    if !form.renew.is_empty() || item.trial().is_some() {
        return sign(&state, &visitor, buyer, peer, &headers, &product, &form).await;
    }
    let (Some(ask), Some(pay)) = (item.ask(&product), Pay::parse(&form.pay)) else {
        return again(t.pay_err_method.to_owned()).await;
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let purchase = Purchase {
        user_id: buyer,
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
        Ok(Ok(Checkout::Pay { order, action })) => {
            act(&state, &visitor, &order, action).unwrap_or_else(|_| order_page(&order, ""))
        }
        Ok(Err(err)) => again(checkout_error(t, &err)).await,
        Err(err) => internal(&visitor, "check out", &err),
    }
}

/// The `POST` that starts auto-renewal through `form.renew` for `buyer`: the visitor's account,
/// or the organization's holder it pays for (D43).
async fn sign(
    state: &AppState,
    visitor: &Visitor,
    buyer: i64,
    peer: SocketAddr,
    headers: &HeaderMap,
    product: &str,
    form: &PayForm,
) -> Response {
    let t = visitor.t();
    let item = &form.item;
    let again = |error: String| render(state, visitor, headers, product, item, Some(error));
    if form.renew_agree.is_empty() {
        return again(t.pay_err_renew_agree.to_owned()).await;
    }
    let Some(ask) = item.ask(product).filter(|ask| ask.kind == Kind::Plan) else {
        return again(t.pay_err_method.to_owned()).await;
    };
    if form.renew.is_empty() {
        return again(t.pay_err_method.to_owned()).await;
    }
    let trial = item.trial();
    let sign = Sign {
        user_id: buyer,
        product,
        plan: ask.plan,
        currency: ask.currency,
        coupon: if trial.is_some() { None } else { ask.coupon },
        channel: &form.renew,
        method: None,
        trial,
        client: payments::client_of(headers),
        ip: client_ip(peer.ip(), headers, &state.trusted_proxies),
        openid: None,
        lang: visitor.lang(),
    };
    match Engine::of(state).sign(&sign).await {
        Ok(Ok(Signing {
            order: Some(order),
            action,
            ..
        })) => act(state, visitor, &order, action).unwrap_or_else(|_| order_page(&order, "")),
        Ok(Ok(Signing {
            mandate,
            order: None,
            action,
        })) => {
            let check = if buyer == visitor.user.user_id {
                format!(
                    "{}/purchase/{product}?renewal={}",
                    super::ACCOUNT,
                    mandate.id
                )
            } else {
                format!("{}?renewal={}", super::organization::PATH, mandate.id)
            };
            match act_to(state, visitor, action, check.clone(), t.renew_title) {
                Ok(response) => response,
                Err(Action::Qr(payload)) => match crate::qr::svg(&payload) {
                    Some(svg) => {
                        render_signing(
                            state,
                            visitor,
                            headers,
                            product,
                            item,
                            SignQr { svg, check },
                        )
                        .await
                    }
                    None => again(t.pay_err_unavailable.to_owned()).await,
                },
                // A call of the mini program's: not in a browser.
                Err(_) => again(t.pay_err_unavailable.to_owned()).await,
            }
        }
        Ok(Err(err)) => again(sign_error(t, &err)).await,
        Err(err) => internal(visitor, "start auto-renewal", &err),
    }
}

/// What a failed start of auto-renewal says.
pub(crate) fn sign_error(t: &Text, err: &SignError) -> String {
    match err {
        SignError::Checkout(err) => checkout_error(t, err),
        SignError::Renewing => t.pay_err_renewing.to_owned(),
        SignError::FreeFirst => t.pay_err_free_first.to_owned(),
        SignError::NoTrial => t.pay_err_not_sold.to_owned(),
        SignError::TrialUsed => t.err_trial_used.to_owned(),
        SignError::NotPostpaid => t.autopay_err_postpaid.to_owned(),
        SignError::Cap => t.autopay_err_cap.to_owned(),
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

/// The page that does `action` of pending `order`, with a link back to the order: on to the
/// channel's page, or its instructions. A QR code and a client call come back: the order's
/// page shows the QR code.
pub(super) fn act(
    state: &AppState,
    visitor: &Visitor,
    order: &Order,
    action: Action,
) -> Result<Response, Action> {
    let back = format!("{}/orders/{}", super::ACCOUNT, order.id);
    act_to(state, visitor, action, back, visitor.t().order_pay_number)
}

/// The page that does `action` with a link `back` labelled `back_label`: on to the channel's
/// page by a link or a form it posts (`form-action` lets that form through), or the
/// channel's instructions. Other actions come back.
pub(super) fn act_to(
    state: &AppState,
    visitor: &Visitor,
    action: Action,
    back: String,
    back_label: &'static str,
) -> Result<Response, Action> {
    let mut chrome = visitor.chrome(Nav::Account);
    let (url, post, fields, instructions) = match action {
        Action::Redirect(url) => return Ok(go_to(state, visitor, url, back, back_label)),
        Action::PostForm(form) => {
            if let Ok(url) = url::Url::parse(&form.url) {
                chrome.form_action = url.origin().ascii_serialization();
            }
            (form.url, true, form.fields, None)
        }
        Action::Instructions(text) => (String::new(), false, Vec::new(), Some(text)),
        other => return Err(other),
    };
    Ok(web::render(
        StatusCode::OK,
        &GoPage {
            chrome,
            frame: AccountFrame::new(state, visitor, Tab::Products, None, None),
            url,
            post,
            fields,
            instructions,
            back,
            back_label,
        },
    ))
}

/// The page that sends the buyer on to `url`, with a link `back` labelled `back_label`.
pub(super) fn go_to(
    state: &AppState,
    visitor: &Visitor,
    url: String,
    back: String,
    back_label: &'static str,
) -> Response {
    web::render(
        StatusCode::OK,
        &GoPage {
            chrome: visitor.chrome(Nav::Account),
            frame: AccountFrame::new(state, visitor, Tab::Products, None, None),
            url,
            post: false,
            fields: Vec::new(),
            instructions: None,
            back,
            back_label,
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
        quotes::Refusal::Perpetual => t.pay_err_perpetual,
        quotes::Refusal::Coupon(coupons::Refusal::Unknown) => t.buy_coupon_unknown,
        quotes::Refusal::Coupon(
            coupons::Refusal::Disabled | coupons::Refusal::NotYet | coupons::Refusal::Ended,
        ) => t.buy_coupon_unavailable,
        quotes::Refusal::Coupon(coupons::Refusal::UsedUp | coupons::Refusal::UsedByAccount) => {
            t.buy_coupon_used
        }
        quotes::Refusal::Coupon(_) => t.buy_coupon_not_for,
        quotes::Refusal::Currency => t.pay_err_currency,
        quotes::Refusal::Organization => t.pay_err_organization,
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
    render_with(state, visitor, headers, product, item, error, None).await
}

/// The checkout page of a trial whose signing shows `qr`.
async fn render_signing(
    state: &AppState,
    visitor: &Visitor,
    headers: &HeaderMap,
    product: &str,
    item: &Item,
    qr: SignQr,
) -> Response {
    render_with(state, visitor, headers, product, item, None, Some(qr)).await
}

async fn render_with(
    state: &AppState,
    visitor: &Visitor,
    headers: &HeaderMap,
    product: &str,
    item: &Item,
    error: Option<String>,
    signing: Option<SignQr>,
) -> Response {
    let Some(on_sale) = super::purchase::on_sale(state, product) else {
        return not_found(visitor);
    };
    let t = visitor.t();
    let lang = visitor.lang();
    let now = db::unix_now();
    let (buyer, organization) = match buyer(state, visitor, item).await {
        Ok(Some(buyer)) => buyer,
        Ok(None) => return not_found(visitor),
        Err(err) => return internal(visitor, "checkout", &err),
    };
    let back = match organization {
        Some(_) => super::organization::PATH.to_owned(),
        None => format!(
            "{}/purchase/{product}?currency={}",
            super::ACCOUNT,
            encode_query(&item.currency)
        ),
    };
    let tab = match organization {
        Some(_) => Tab::Organization,
        None => Tab::Products,
    };
    let engine = Engine::of(state);
    let mut page = CheckoutPage {
        chrome: visitor.chrome(Nav::Account),
        frame: AccountFrame::new(state, visitor, tab, None, None),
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
        renew: None,
        signing,
    };
    if let Some(trial) = item.trial() {
        return render_trial(state, visitor, buyer, on_sale, item, trial, page, now).await;
    }
    let Some(ask) = item.ask(product) else {
        page.error
            .get_or_insert_with(|| t.pay_err_not_sold.to_owned());
        return web::render(StatusCode::OK, &page);
    };
    let quote = match quotes::quote(&state.db, &state.products, Some(buyer), &ask, now).await {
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
                match entitlements::start_for(&state.db, buyer, on_sale.product, plan, now).await {
                    Ok(starts) => Some(plan.length().end(starts)),
                    Err(err) => return internal(visitor, "checkout", &err),
                }
            }
            None => None,
        },
        _ => quote.until,
    };
    page.facts = facts(state, t, lang, &quote);
    if let Some(name) = organization.as_ref() {
        page.facts.insert(1, (t.org_buy_for, name.clone()));
    }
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
            Some(quote.amount),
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
    if quote.kind == Kind::Plan
        && let (Some(plan), Some(until)) = (on_sale.product.plan(&quote.plan), until)
    {
        match renew_form(state, visitor, buyer, on_sale, plan, &quote.currency).await {
            Ok(Some((channels, price, labels))) => {
                let mut lines = vec![
                    fill(
                        t.pay_renew_first,
                        &[&money(quote.amount, &quote.currency), &page.facts[0].1],
                    ),
                    fill(
                        t.pay_renew_next,
                        &[
                            &money(price, &quote.currency),
                            &super::products::plan_length(t, plan.length()),
                            &when(lang, now, until).0,
                            &labels,
                        ],
                    ),
                    t.pay_renew_price.to_owned(),
                    t.pay_renew_cancel.to_owned(),
                ];
                if organization.is_some() {
                    lines.push(t.pay_renew_org.to_owned());
                }
                lines.push(refund_sentence(t, page.terms_url.is_some()).to_owned());
                page.renew = Some(RenewForm {
                    channels,
                    disclosures: lines,
                    button: fill(t.pay_renew_button, &[&money(quote.amount, &quote.currency)]),
                });
            }
            Ok(None) => {}
            Err(err) => return internal(visitor, "checkout", &err),
        }
    }
    web::render(StatusCode::OK, &page)
}

/// What auto-renewal of `plan` in `currency` offers the visitor for account `user_id` (its own,
/// or its organization's): the channels that sign mandates, the price of each period and the
/// channels' names in one phrase. `None` when it is not offered: no such channel, or the
/// account renews the product automatically already.
async fn renew_form(
    state: &AppState,
    visitor: &Visitor,
    user_id: i64,
    on_sale: super::purchase::OnSale<'_>,
    plan: &Plan,
    currency: &str,
) -> Result<Option<(Vec<Choice>, i64, String)>, gono_server_core::Error> {
    let engine = Engine::of(state);
    let channels = engine.mandate_channels(on_sale.sale, currency).await;
    if channels.is_empty() {
        return Ok(None);
    }
    let product = on_sale.product.slug.as_str();
    if mandates::current(&state.db, user_id, product)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let now = db::unix_now();
    let Some(price) = mandates::renewal_price(
        &state.db,
        &state.products,
        user_id,
        product,
        &plan.id,
        currency,
        now,
    )
    .await?
    else {
        return Ok(None);
    };
    let lang = visitor.lang();
    let t = visitor.t();
    let mut choices = Vec::with_capacity(channels.len());
    let mut labels: Vec<String> = Vec::new();
    for (index, channel) in channels.iter().enumerate() {
        let label = engine.channel_label(channel, lang).await;
        if !labels.contains(&label) {
            labels.push(label.clone());
        }
        choices.push(Choice {
            value: channel.clone(),
            label,
            checked: index == 0,
        });
    }
    let labels = match labels.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => {
            let comma = if lang == Lang::Zh { "、" } else { ", " };
            format!("{}{}{last}", rest.join(comma), t.buy_or)
        }
        None => String::new(),
    };
    Ok(Some((choices, price, labels)))
}

/// The checkout page of the trial `trial` that needs auto-renewal of `item.plan`, for `buyer`
/// (the visitor's account, or its organization's holder: once per organization, D43).
#[allow(clippy::too_many_arguments)]
async fn render_trial(
    state: &AppState,
    visitor: &Visitor,
    buyer: i64,
    on_sale: super::purchase::OnSale<'_>,
    item: &Item,
    trial: &str,
    mut page: CheckoutPage,
    now: i64,
) -> Response {
    let t = visitor.t();
    let lang = visitor.lang();
    let Some((trial_plan, plan)) = trials::offered_with_mandate(on_sale.product)
        .find(|(candidate, converts)| candidate.id == trial && converts.id == item.plan)
    else {
        page.error
            .get_or_insert_with(|| t.pay_err_not_sold.to_owned());
        return web::render(StatusCode::OK, &page);
    };
    match trials::may_try(&state.db, on_sale.product, buyer).await {
        Ok(true) => {}
        Ok(false) => {
            page.error
                .get_or_insert_with(|| t.pay_err_not_sold.to_owned());
            return web::render(StatusCode::OK, &page);
        }
        Err(err) => return internal(visitor, "checkout", &err),
    }
    match trials::used(&state.db, buyer, &on_sale.product.slug).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            page.error
                .get_or_insert_with(|| t.err_trial_used.to_owned());
            return web::render(StatusCode::OK, &page);
        }
        Err(err) => return internal(visitor, "checkout", &err),
    }
    page.title = t.buy_trial_title.to_owned();
    page.facts = vec![(
        t.order_what,
        super::products::plan_name(t, lang, trial_plan),
    )];
    let ends = trial_plan.length().end(now);
    match renew_form(state, visitor, buyer, on_sale, plan, &item.currency).await {
        Ok(Some((channels, price, labels))) => {
            page.renew = Some(RenewForm {
                channels,
                disclosures: vec![
                    fill(
                        t.pay_trial_renew_first,
                        &[
                            &super::products::plan_name(t, lang, trial_plan),
                            &when(lang, now, ends).0,
                        ],
                    ),
                    fill(
                        t.pay_renew_next,
                        &[
                            &money(price, &item.currency),
                            &super::products::plan_length(t, plan.length()),
                            &when(lang, now, ends).0,
                            &labels,
                        ],
                    ),
                    t.pay_renew_price.to_owned(),
                    t.pay_trial_renew_cancel.to_owned(),
                    refund_sentence(t, page.terms_url.is_some()).to_owned(),
                ],
                button: t.buy_trial_renew_button.to_owned(),
            });
        }
        Ok(None) => {
            page.closed = Some(t.buy_not_open);
        }
        Err(err) => return internal(visitor, "checkout", &err),
    }
    web::render(StatusCode::OK, &page)
}

/// The refund sentence: the terms of sale say, or ask the seller.
fn refund_sentence(t: &Text, terms: bool) -> &'static str {
    if terms {
        t.pay_refunds_terms
    } else {
        t.pay_refunds_ask
    }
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
    // The list price is of one code, and of all the seats together; of a perpetual upgrade,
    // the higher plan's, which the licence held is taken off.
    let higher = quote.licence_list.and_then(|_| {
        state
            .products
            .find(&quote.product)
            .and_then(|product| product.sale.as_ref())
            .and_then(|sale| sale.price(&quote.plan, &quote.currency))
    });
    let list = match quote.kind {
        Kind::Codes => quote.list * quote.quantity,
        _ => higher.unwrap_or(quote.list),
    };
    if list > quote.subtotal {
        facts.push((t.order_list, money(list, &quote.currency)));
    }
    if let Some(held) = quote.licence_list {
        facts.push((t.order_licence_list, money(held, &quote.currency)));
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
        // A perpetual licence stays: its date is when its updates end.
        (Kind::Plan | Kind::Upgrade, Some(until)) if quote.perpetual => {
            lines.push(fill(t.pay_updates_until, &[&when(lang, now, until).0]));
        }
        (Kind::Plan | Kind::Upgrade, Some(until)) => {
            lines.push(fill(t.pay_until, &[&when(lang, now, until).0]));
        }
        _ => {}
    }
    lines.push(fill(t.pay_window, &[&(orders::PAY_SECS / 60).to_string()]));
    lines.push(refund_sentence(t, terms).to_owned());
    lines
}
