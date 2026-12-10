//! Automatic payment of postpaid bills on the website (D42; [`crate::renewals`]): its panel on
//! the billing tab, and on the organization tab for the organization the visitor pays for.
//!
//! | Request | What it does |
//! |---|---|
//! | `POST /account/billing/autopay` | Starts signing ([`sign`]): `product` (the product with meters, the first by default), `channel`, `cap` (empty for the postpaid cap), the ticked `agree`, and `org=1` for the organization. On to the channel's page, or its QR code. |
//! | `GET /account/billing/autopay/<id>` | Asks the channel whether it was signed ([`check`]), where channels send the signer back to; then the tab. |
//! | `POST /account/billing/autopay/<id>/cancel` | Cancels it ([`cancel`]); bills already paid stay paid. |
//!
//! Each product with meters has its own bills (D45), and its own panel: on the billing tab of
//! the product shown, on the organization tab one for each. A panel shows only to an account
//! postpaid for the product, when the product's sale has a channel that charges a different
//! amount each time (`supports.bills`), or when the product's bills have a live mandate. Its
//! consent text is above an unticked box; the cap is at most the account's postpaid cap for the
//! product. Refusals come back to the tab of the product as `?failed=autopay-<code>`, notices as
//! `?done=autopay-<what>`.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Form,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    credits,
    mandates::{self, EndReason, Mandate, Pays, State as MandateState},
    organizations,
    products::Product,
    sales,
};
use gono_server_plugins::payment_types::Action;
use serde::Deserialize;

use super::{AccountFrame, Tab, checkout::Choice, purchase::money};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::{Visitor, internal, not_found},
    i18n::{Lang, Text, fill},
    payments::{self, Engine},
    renewals::{SignBills, SignError, Signing},
    web::{self, Nav, page},
};

/// Where the forms post.
pub const PATH: &str = "/account/billing/autopay";

/// The panel of automatic payment.
#[derive(Debug, Clone)]
pub struct AutopayPanel {
    /// The bills are the organization's.
    pub org: bool,
    /// The slug of the product with meters whose bills it pays.
    pub product: String,
    /// The panel's id: `autopay` for the first product with meters, `autopay-<slug>` for the
    /// others.
    pub anchor: String,
    /// The product's name, while several products have meters.
    pub name: Option<String>,
    /// Its live mandate, in words: active, or waiting for the signature.
    pub state: Option<String>,
    /// It waits for the signature: "I have signed".
    pub check: Option<String>,
    /// Where cancelling it posts.
    pub cancel: Option<String>,
    /// No live mandate: the signing form.
    pub form: Option<AutopayForm>,
}

/// The form that signs.
#[derive(Debug, Clone)]
pub struct AutopayForm {
    pub action: String,
    /// The consent text, above the unticked box.
    pub consent: &'static str,
    pub channels: Vec<Choice>,
    /// "Cap per bill (CNY)".
    pub cap_label: String,
    /// The postpaid cap, as typed: "500.00".
    pub cap: String,
    /// "At most ¥500.00, the postpaid cap.", when there is one.
    pub cap_most: Option<String>,
}

/// `account/autopay_sign.html`: the channel's QR code to sign with.
#[derive(Template)]
#[template(path = "account/autopay_sign.html")]
struct SignPage {
    chrome: web::Chrome,
    frame: AccountFrame,
    svg: String,
    check: String,
    back: String,
}

page!(SignPage);

/// The tab of the bills of account `account_id`: the billing tab, or the organization tab.
fn tab_path(org: bool) -> &'static str {
    if org {
        super::organization::PATH
    } else {
        "/account/billing"
    }
}

/// The id of the panel of `product`'s bills on its tab.
fn anchor(state: &AppState, product: &str) -> String {
    match state.products.metered().next() {
        Some(first) if first.slug != product => format!("autopay-{product}"),
        _ => "autopay".to_owned(),
    }
}

/// Back to the panel of `product`'s bills on its tab, with `query`.
fn back(state: &AppState, org: bool, product: &str, query: &str) -> Response {
    web::see_other(
        &format!(
            "{}?product={product}&{query}#{}",
            tab_path(org),
            anchor(state, product)
        ),
        &[],
    )
}

/// The panel for the bills of metered `product` of account `account_id` (`org`: the
/// organization's holder), with its billing account of the product, if it is shown.
pub(super) async fn panel(
    state: &AppState,
    visitor: &Visitor,
    account_id: i64,
    product: &Product,
    account: Option<&credits::Account>,
    org: bool,
) -> gono_server_core::Result<Option<AutopayPanel>> {
    let t = visitor.t();
    let lang = visitor.lang();
    let engine = Engine::of(state);
    let name = state
        .products
        .metered()
        .nth(1)
        .map(|_| product.name(lang == Lang::Zh).to_owned());
    if let Some(mandate) = mandates::of_bills(&state.db, account_id, &product.slug).await? {
        let channel = engine.channel_label(&mandate.channel, lang).await;
        let pending = mandate.state == MandateState::Pending;
        return Ok(Some(AutopayPanel {
            org,
            product: product.slug.clone(),
            anchor: anchor(state, &product.slug),
            name,
            state: Some(if pending {
                fill(t.autopay_pending, &[&channel])
            } else {
                fill(
                    t.autopay_active,
                    &[&channel, &money(mandate.price, &mandate.currency)],
                )
            }),
            check: pending.then(|| format!("{PATH}/{}", mandate.id)),
            cancel: Some(format!("{PATH}/{}/cancel", mandate.id)),
            form: None,
        }));
    }
    let (Some(account), Some(sale)) = (
        account.filter(|account| account.postpaid),
        product.sale.as_ref(),
    ) else {
        return Ok(None);
    };
    if account.cap.is_some_and(|cap| cap <= 0) {
        return Ok(None);
    }
    let channels = engine.bill_channels(sale, &account.currency).await;
    if channels.is_empty() {
        return Ok(None);
    }
    let mut choices = Vec::with_capacity(channels.len());
    for (index, channel) in channels.iter().enumerate() {
        choices.push(Choice {
            value: channel.clone(),
            label: engine.channel_label(channel, lang).await,
            checked: index == 0,
        });
    }
    Ok(Some(AutopayPanel {
        org,
        product: product.slug.clone(),
        anchor: anchor(state, &product.slug),
        name,
        state: None,
        check: None,
        cancel: None,
        form: Some(AutopayForm {
            action: PATH.to_owned(),
            consent: if org {
                t.autopay_consent_org
            } else {
                t.autopay_consent
            },
            channels: choices,
            cap_label: fill(t.autopay_cap, &[&account.currency]),
            cap: account.cap.map(sales::decimal).unwrap_or_default(),
            cap_most: account
                .cap
                .map(|cap| fill(t.autopay_cap_most, &[&money(cap, &account.currency)])),
        }),
    }))
}

/// What a refusal of `?failed=autopay-<code>` says.
pub fn error_text(t: &Text, failed: &str) -> Option<String> {
    let code = failed.strip_prefix("autopay-")?;
    Some(
        match code {
            "agree" => t.autopay_err_agree,
            "cap" => t.autopay_err_cap,
            "not_postpaid" => t.autopay_err_postpaid,
            "renewing" => t.autopay_err_on,
            "no_method" => t.pay_err_method,
            "not_on_sale" | "not_sold" => t.pay_err_not_sold,
            _ => t.pay_err_unavailable,
        }
        .to_owned(),
    )
}

/// What a notice of `?done=autopay-<what>` says.
pub fn notice_text(t: &Text, done: &str) -> Option<String> {
    Some(
        match done {
            "autopay-signed" => t.notice_autopay_signed,
            "autopay-waiting" => t.notice_renew_waiting,
            "autopay-cancelled" => t.notice_autopay_cancelled,
            _ => return None,
        }
        .to_owned(),
    )
}

/// The form that signs.
#[derive(Debug, Deserialize)]
pub struct SignForm {
    #[serde(default)]
    csrf: String,
    /// `1` for the organization the visitor pays for.
    #[serde(default)]
    org: String,
    /// The product with meters whose bills it pays; the first by default.
    #[serde(default)]
    product: String,
    #[serde(default)]
    channel: String,
    /// "500.00", or empty for the postpaid cap.
    #[serde(default)]
    cap: String,
    /// The box agreeing to automatic payment.
    #[serde(default)]
    agree: String,
}

/// The account whose bills the visitor pays: its own, or with `org` the holder of the
/// organization it pays for (`None` when it pays for none).
async fn account_of(
    state: &AppState,
    visitor: &Visitor,
    org: bool,
) -> gono_server_core::Result<Option<i64>> {
    if !org {
        return Ok(Some(visitor.user.user_id));
    }
    Ok(organizations::paid_by(&state.db, visitor.user.user_id)
        .await?
        .map(|organization| organization.holder_id))
}

/// `POST /account/billing/autopay`: starts signing ([`crate::renewals::Engine::sign_bills`]).
pub async fn sign(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<SignForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let org = !form.org.is_empty();
    let Some(product) =
        super::billing::metered_product(&state.products, Some(form.product.as_str()))
    else {
        return not_found(&visitor);
    };
    let slug = product.slug.as_str();
    let account_id = match account_of(&state, &visitor, org).await {
        Ok(Some(account_id)) => account_id,
        Ok(None) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "start automatic payment", &err),
    };
    if form.agree.is_empty() {
        return back(&state, org, slug, "failed=autopay-agree");
    }
    let cap = match form.cap.trim() {
        "" => None,
        typed => match sales::parse_price(typed) {
            Ok(cap) => Some(cap),
            Err(_) => return back(&state, org, slug, "failed=autopay-cap"),
        },
    };
    let sign = SignBills {
        user_id: account_id,
        product: slug,
        cap,
        channel: &form.channel,
        client: payments::client_of(&headers),
        ip: client_ip(peer.ip(), &headers, &state.trusted_proxies),
        openid: None,
        lang: visitor.lang(),
    };
    match Engine::of(&state).sign_bills(&sign).await {
        Ok(Ok(Signing {
            mandate, action, ..
        })) => {
            let check = format!("{PATH}/{}", mandate.id);
            match super::checkout::act_to(
                &state,
                &visitor,
                action,
                check.clone(),
                visitor.t().autopay_title,
            ) {
                Ok(response) => response,
                Err(Action::Qr(payload)) => match crate::qr::svg(&payload) {
                    Some(svg) => web::render(
                        StatusCode::OK,
                        &SignPage {
                            chrome: visitor.chrome(Nav::Account),
                            frame: AccountFrame::new(&state, &visitor, tab(org), None, None),
                            svg,
                            check,
                            back: format!("{}?product={slug}", tab_path(org)),
                        },
                    ),
                    None => back(&state, org, slug, "failed=autopay-unavailable"),
                },
                // A call of the mini program's: not in a browser.
                Err(_) => back(&state, org, slug, "failed=autopay-unavailable"),
            }
        }
        Ok(Err(err)) => back(&state, org, slug, &format!("failed=autopay-{}", code(&err))),
        Err(err) => internal(&visitor, "start automatic payment", &err),
    }
}

fn tab(org: bool) -> Tab {
    if org { Tab::Organization } else { Tab::Billing }
}

/// The code of a refusal in the tab's query.
fn code(err: &SignError) -> &'static str {
    match err {
        SignError::Checkout(payments::CheckoutError::Refused(refusal)) => refusal.as_str(),
        other => other.as_str(),
    }
}

/// The live mandate of bills `id` that the visitor's account or its organization has, if any.
async fn own_mandate(
    state: &AppState,
    visitor: &Visitor,
    id: i64,
) -> gono_server_core::Result<Option<Mandate>> {
    let Some(mandate) = mandates::get(&state.db, id)
        .await?
        .filter(|mandate| mandate.pays == Pays::Bills)
    else {
        return Ok(None);
    };
    Ok(
        organizations::acts_for(&state.db, visitor.user.user_id, mandate.user_id)
            .await?
            .then_some(mandate),
    )
}

/// `GET /account/billing/autopay/<id>`: asks the channel whether the mandate was signed, then
/// back to its tab with a notice.
pub async fn check(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<i64>,
) -> Response {
    let visitor = match super::account_visitor(&state, &headers, &uri).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let mandate = match own_mandate(&state, &visitor, id).await {
        Ok(Some(mandate)) => mandate,
        Ok(None) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "check automatic payment", &err),
    };
    let org = mandate.user_id != visitor.user.user_id;
    let back = |query: &str| back(&state, org, &mandate.product, query);
    match Engine::of(&state).check_mandate(&mandate).await {
        Ok(checked) => match checked.state {
            MandateState::Pending => back("done=autopay-waiting"),
            MandateState::Active | MandateState::AwaitingConsent => back("done=autopay-signed"),
            MandateState::Cancelled | MandateState::Ended => back(""),
        },
        Err(err) => internal(&visitor, "check automatic payment", &err),
    }
}

/// A form with only its token.
#[derive(Debug, Deserialize)]
pub struct CancelForm {
    #[serde(default)]
    csrf: String,
}

/// `POST /account/billing/autopay/<id>/cancel`: cancels the mandate, at its channel too.
pub async fn cancel(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<i64>,
    Form(form): Form<CancelForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let mandate = match own_mandate(&state, &visitor, id).await {
        Ok(Some(mandate)) if mandate.state.is_live() => mandate,
        Ok(_) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "cancel automatic payment", &err),
    };
    let org = mandate.user_id != visitor.user.user_id;
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    match Engine::of(&state)
        .cancel_mandate(&mandate, EndReason::Account, Actor::User, Some(client))
        .await
    {
        Ok(_) => back(&state, org, &mandate.product, "done=autopay-cancelled"),
        Err(err) => internal(&visitor, "cancel automatic payment", &err),
    }
}

/// Whether the bill `bill_id` is being charged through a mandate of bills now: its page offers
/// no payment meanwhile, which would pay it twice.
pub async fn collecting(state: &AppState, bill_id: i64) -> bool {
    matches!(
        mandates::collection_of(&state.db, bill_id).await,
        Ok(Some((mandates::Collection::Collecting, ..)))
    )
}

/// The bill's collection through automatic payment, in words, for its page.
pub async fn collection_text(state: &AppState, t: &Text, bill_id: i64) -> Option<&'static str> {
    let (collection, ..) = mandates::collection_of(&state.db, bill_id)
        .await
        .ok()
        .flatten()?;
    Some(match collection {
        mandates::Collection::Collecting => t.autopay_collecting,
        mandates::Collection::Collected => t.autopay_collected,
        mandates::Collection::Failed => t.autopay_failed,
        mandates::Collection::OverCap => t.autopay_over_cap,
    })
}
