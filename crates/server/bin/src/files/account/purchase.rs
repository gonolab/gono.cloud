//! The purchase page of a licence-only product, `/account/purchase/<product>`
//! (`docs/account-api.md`, "Pages the products link to"), and the short link `/account/redeem`.
//!
//! - **The purchase page** lists the plans `[sales.<product>]` sells with what the account pays
//!   for each now ([`sales::quotes`]): the list price, the launch offer's price while it runs,
//!   or the offer price the account keeps for the plan. A lower price shows the list price
//!   struck through beside it. Each plan says until when the subscription is paid if bought
//!   now. A product the server does not sell (no `[sales.<product>]`, a product that is not
//!   licence-only, or a server without licences) answers `404`.
//! - **Paying.** Payment channels come with their own changes; until one is configured the
//!   page says that payment is not open and links to the redeem form. Inside WeChat's own
//!   browser, which takes no payment the website can offer, the page asks the user to open it
//!   in their browser instead.
//! - **`/account/redeem`** leads to the redeem form at the top of `/account/products`, which
//!   signs the visitor in first if need be.

use askama::Template;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use gono_server_core::{
    config::SaleConfig,
    db, entitlements,
    sales::{self, Quote},
};

use super::{AccountFrame, Tab, account_visitor, products};
use crate::{
    app::AppState,
    files::{Visitor, internal, view::when},
    i18n::{Text, fill},
    web::{self, Chrome, Nav, page},
};

/// Where the redeem form is: the first panel of the products tab.
pub const REDEEM_FORM: &str = "/account/products#redeem-code";

/// One plan on the purchase page.
#[derive(Debug, Clone)]
pub struct PlanRow {
    /// "Yearly".
    pub name: &'static str,
    /// "12 months".
    pub months: &'static str,
    /// What the account pays: "¥98.80".
    pub price: String,
    /// The list price, struck through, when the price is below it.
    pub list: Option<String>,
    /// "Launch offer" or "Your price", for a price below the list price.
    pub badge: Option<&'static str>,
    /// Until when the subscription is paid if the plan is bought now, and as an ISO 8601
    /// UTC time, which the page's script shows in the browser's time zone.
    pub until: String,
    pub until_iso: String,
}

/// The launch offer's note, around its end: the end is a `<time>` that the page's script shows
/// in the browser's time zone.
#[derive(Debug, Clone)]
pub struct OfferNote {
    pub before: &'static str,
    pub ends: String,
    pub ends_iso: String,
    pub after: &'static str,
}

/// `account/purchase.html`.
#[derive(Template)]
#[template(path = "account/purchase.html")]
struct PurchasePage {
    chrome: Chrome,
    frame: AccountFrame,
    /// "Buy Input Show".
    title: String,
    /// The subscription as it is: "Yearly, paid until …" or "No subscription".
    current: String,
    /// The notice that the subscription ends soon.
    ending: Option<String>,
    /// The launch offer while it runs.
    offer: Option<OfferNote>,
    /// Otherwise the note on the prices the account keeps, if any.
    note: Option<String>,
    plans: Vec<PlanRow>,
    /// The page is open in WeChat's own browser.
    in_wechat: bool,
    terms_url: Option<String>,
}

page!(PurchasePage);

/// The sale of `product`, if the server sells it: `[sales.<product>]` of a licence-only
/// product, on a server that issues licences.
pub(super) fn sale<'a>(state: &'a AppState, product: &str) -> Option<&'a SaleConfig> {
    if !products::offered(state)
        || !gono_server_core::products::licence_only().any(|p| p == product)
    {
        return None;
    }
    state.sales.get(product)
}

/// Whether the request comes from WeChat's own browser (its in-app browser, the desktop
/// client's, or a mini program's web view), which pays only with a WeChat 服务号's JSAPI.
pub fn in_wechat(headers: &HeaderMap) -> bool {
    headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|agent| agent.contains("MicroMessenger"))
}

/// A price for people: `¥28.80`, `US$4.99`, or `28.80 EUR` for other currencies.
pub fn money(amount: i64, currency: &str) -> String {
    let number = sales::decimal(amount);
    match currency {
        "CNY" => format!("¥{number}"),
        "USD" => format!("US${number}"),
        other => format!("{number} {other}"),
    }
}

/// How long a plan runs, for people.
fn months(t: &Text, plan: entitlements::Plan) -> &'static str {
    match plan {
        entitlements::Plan::Month => t.buy_months_1,
        entitlements::Plan::Quarter => t.buy_months_3,
        entitlements::Plan::Year => t.buy_months_12,
    }
}

/// `GET /account/purchase/<product>`.
pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(product): Path<String>,
) -> Response {
    let Some(sale) = sale(&state, &product) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let visitor = match account_visitor(&state, &headers, &uri).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let now = db::unix_now();
    let user_id = visitor.user.user_id;
    let (entitlement, quotes) = match async {
        let entitlement = entitlements::get(&state.db, user_id, &product).await?;
        let quotes = sales::quotes(&state.db, sale, user_id, &product, now).await?;
        Ok::<_, gono_server_core::Error>((entitlement, quotes))
    }
    .await
    {
        Ok(found) => found,
        Err(err) => return internal(&visitor, "purchase page", &err),
    };
    let t = visitor.t();
    let lang = visitor.lang();
    let grace = crate::account_api::grace(&state);
    let current = match &entitlement {
        Some(entitlement) if entitlement.is_active(now, grace) => fill(
            t.product_paid_until,
            &[
                products::plan_name(t, entitlement.plan),
                &when(lang, now, entitlement.paid_until).0,
            ],
        ),
        Some(entitlement) => fill(
            t.product_lapsed,
            &[&when(lang, now, entitlement.paid_until).0],
        ),
        None => t.product_none.to_owned(),
    };
    // A plan bought now starts at the later of now and the paid-up date.
    let starts = entitlement
        .as_ref()
        .map_or(now, |entitlement| entitlement.paid_until.max(now));
    let ending = entitlement
        .as_ref()
        .and_then(|entitlement| products::ending(t, entitlement.paid_until, now));
    let plans = quotes
        .iter()
        .map(|quote| plan_row(&visitor, quote, starts, now))
        .collect();
    let offer = offer_note(&visitor, sale, now);
    let note = offer
        .is_none()
        .then(|| quotes.iter().any(|quote| quote.locked))
        .filter(|locked| *locked)
        .map(|_| fill(t.buy_locked_note, &[t.buy_locked_badge]));
    let name = crate::login_flow::product_name(&product, lang);
    web::render(
        StatusCode::OK,
        &PurchasePage {
            chrome: visitor.chrome(Nav::Account),
            frame: AccountFrame::new(&state, &visitor, Tab::Products, None, None),
            title: fill(t.buy_title, &[&name]),
            current,
            ending,
            offer,
            note,
            plans,
            in_wechat: in_wechat(&headers),
            terms_url: sale.terms_url.as_ref().map(ToString::to_string),
        },
    )
}

fn plan_row(visitor: &Visitor, quote: &Quote, starts: i64, now: i64) -> PlanRow {
    let t = visitor.t();
    let offer = quote.is_offer();
    let (until, until_iso) = when(
        visitor.lang(),
        now,
        entitlements::add_months(starts, quote.plan.months()),
    );
    PlanRow {
        name: products::plan_name(t, quote.plan),
        months: months(t, quote.plan),
        price: money(quote.amount, &quote.currency),
        list: offer.then(|| money(quote.list, &quote.currency)),
        badge: match (offer, quote.locked) {
            (true, true) => Some(t.buy_locked_badge),
            (true, false) => Some(t.buy_offer_badge),
            (false, _) => None,
        },
        until,
        until_iso,
    }
}

/// The note on the launch offer, while it runs.
fn offer_note(visitor: &Visitor, sale: &SaleConfig, now: i64) -> Option<OfferNote> {
    let offer = sale
        .offer
        .as_ref()
        .filter(|offer| offer.starts <= now && now < offer.ends)?;
    let (before, after) = visitor.t().buy_offer_note.split_once("{}")?;
    // `ends` is the first moment without the offer; people read "until" as the last one.
    let (ends, ends_iso) = when(visitor.lang(), now, offer.ends - 1);
    Some(OfferNote {
        before,
        ends,
        ends_iso,
        after,
    })
}

/// `GET /account/redeem`: the redeem form.
pub async fn redeem() -> Response {
    web::see_other(REDEEM_FORM, &[])
}
