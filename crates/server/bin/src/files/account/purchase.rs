//! The purchase page of a licence-only product, `/account/purchase/<product>`
//! (`docs/account-api.md`, "Pages the products link to"), and the short link `/account/redeem`.
//!
//! - **The purchase page** lists the plans `[products.<product>.sale]` sells with what the
//!   account pays for each now ([`sales::quotes`]), in the first currency of the sale's price
//!   lists: the list price, the launch offer's price while it runs, or the offer price the
//!   account keeps for the plan. A lower price shows the list price struck through beside it.
//!   Each plan says until when the subscription is paid if bought now. A product the server
//!   does not sell (no sale, a product that is not licence-only, or a server without
//!   licences) answers `404`.
//! - **The product's site.** The masthead shows the product's `site_name`, if it has one, and
//!   the tab title is the page's title alone, "Buy Example App".
//! - **Signed out**, the page is public: it shows the list and offer prices, without the
//!   account's subscription or kept prices, and a button that signs in and comes back.
//! - **The product's own part.** The operator's `_purchase.md` of the product's pages
//!   ([`crate::files::pages`]) is shown under the plans: the terms, the refund rules, links.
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
    db, entitlements,
    products::{Length, Product},
    sales::{self, Quote, Sale},
};

use super::{AccountFrame, Tab, products};
use crate::{
    app::AppState,
    files::{
        internal, pages,
        view::{encode_query, when, zoned},
        visitor,
    },
    i18n::{Lang, Text, fill},
    web::{self, Chrome, Nav, page},
};

/// Where the redeem form is: the first panel of the products tab.
pub const REDEEM_FORM: &str = "/account/products#redeem-code";

/// One plan on the purchase page.
#[derive(Debug, Clone)]
pub struct PlanRow {
    /// "Yearly".
    pub name: String,
    /// "12 months".
    pub months: String,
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
    /// The rest, with the plans that have an offer price.
    pub after: String,
}

/// What the purchase page shows, signed in or out (`account/purchase_panel.html`).
struct PurchaseBody {
    /// "Buy Example App".
    title: String,
    /// The subscription as it is: "Yearly, paid until …" or "No subscription"; `None` signed
    /// out.
    current: Option<String>,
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
    /// Signed out: the sign-in page, which comes back here.
    sign_in: Option<String>,
    /// The rendered `_purchase.md` of the product's pages.
    part: Option<String>,
    /// The product's footer part (`_footer.md`), below the panel.
    footer: Option<String>,
}

/// `account/purchase.html`: signed in, in the account frame.
#[derive(Template)]
#[template(path = "account/purchase.html")]
struct PurchasePage {
    chrome: Chrome,
    frame: AccountFrame,
    body: PurchaseBody,
}

/// `products/purchase.html`: signed out.
#[derive(Template)]
#[template(path = "products/purchase.html")]
struct PublicPurchasePage {
    chrome: Chrome,
    body: PurchaseBody,
}

page!(PurchasePage, PublicPurchasePage);

/// A product the server sells, with its sale and the currency the page shows.
#[derive(Debug, Clone, Copy)]
pub(super) struct OnSale<'a> {
    pub product: &'a Product,
    pub sale: &'a Sale,
    /// The first currency of its price lists.
    pub currency: &'a str,
}

/// The sale of `product`, if the server sells it: `[products.<product>.sale]` of a
/// licence-only product, on a server that issues licences.
pub(super) fn on_sale<'a>(state: &'a AppState, product: &str) -> Option<OnSale<'a>> {
    if !products::offered(state) {
        return None;
    }
    let product = state.products.licence_only_product(product)?;
    let sale = product.sale.as_ref()?;
    Some(OnSale {
        product,
        sale,
        currency: sale.currency()?,
    })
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

/// `GET /account/purchase/<product>`.
pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(product): Path<String>,
) -> Response {
    let Some(on_sale) = on_sale(&state, &product) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = db::unix_now();
    let Some(visitor) = visitor(&state, &headers, &uri).await else {
        return public_page(&state, &headers, &uri, on_sale, now).await;
    };
    let user_id = visitor.user.user_id;
    let (entitlement, quotes) = match async {
        let entitlement = entitlements::get(&state.db, user_id, &product).await?;
        let quotes =
            sales::quotes(&state.db, on_sale.product, on_sale.currency, user_id, now).await?;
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
                &products::plan_name_of(&state, t, lang, &product, &entitlement.plan),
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
    let offer = offer_note(t, lang, on_sale, now);
    let note = offer
        .is_none()
        .then(|| quotes.iter().any(|quote| quote.locked))
        .filter(|locked| *locked)
        .map(|_| fill(t.buy_locked_note, &[t.buy_locked_badge]));
    let body = PurchaseBody {
        title: fill(t.buy_title, &[on_sale.product.name(lang == Lang::Zh)]),
        current: Some(current),
        ending,
        offer,
        note,
        plans: quotes
            .iter()
            .filter_map(|quote| plan_row(t, lang, on_sale.product, quote, starts, now))
            .collect(),
        in_wechat: in_wechat(&headers),
        terms_url: on_sale.sale.terms_url.as_ref().map(ToString::to_string),
        sign_in: None,
        part: pages::part(&state, &product, pages::PURCHASE_PART, lang).await,
        footer: pages::part(&state, &product, pages::FOOTER_PART, lang).await,
    };
    let mut chrome = visitor.chrome(Nav::Account).of_product(on_sale.product);
    chrome.bare_title = true;
    web::render(
        StatusCode::OK,
        &PurchasePage {
            chrome,
            frame: AccountFrame::new(&state, &visitor, Tab::Products, None, None),
            body,
        },
    )
}

/// The purchase page signed out: the prices anyone pays now.
async fn public_page(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    on_sale: OnSale<'_>,
    now: i64,
) -> Response {
    let mut chrome = Chrome::for_request(headers).of_product(on_sale.product);
    chrome.here = uri.path().to_owned();
    chrome.bare_title = true;
    let t = chrome.t;
    let lang = chrome.lang;
    let here = uri.path_and_query().map_or(uri.path(), |pq| pq.as_str());
    let product = on_sale.product.slug.as_str();
    let body = PurchaseBody {
        title: fill(t.buy_title, &[on_sale.product.name(lang == Lang::Zh)]),
        current: None,
        ending: None,
        offer: offer_note(t, lang, on_sale, now),
        note: None,
        plans: sales::list_quotes(on_sale.product, on_sale.sale, &[], on_sale.currency, now)
            .iter()
            .filter_map(|quote| plan_row(t, lang, on_sale.product, quote, now, now))
            .collect(),
        in_wechat: in_wechat(headers),
        terms_url: on_sale.sale.terms_url.as_ref().map(ToString::to_string),
        sign_in: Some(format!("/login?next={}", encode_query(here))),
        part: pages::part(state, product, pages::PURCHASE_PART, lang).await,
        footer: pages::part(state, product, pages::FOOTER_PART, lang).await,
    };
    web::render(StatusCode::OK, &PublicPurchasePage { chrome, body })
}

fn plan_row(
    t: &Text,
    lang: Lang,
    product: &Product,
    quote: &Quote,
    starts: i64,
    now: i64,
) -> Option<PlanRow> {
    let plan = product.plan(&quote.plan)?;
    let offer = quote.is_offer();
    let (until, until_iso) = when(lang, now, plan.length().end(starts));
    Some(PlanRow {
        name: products::plan_name(t, lang, plan),
        months: products::plan_length(t, plan.length()),
        price: money(quote.amount, &quote.currency),
        list: offer.then(|| money(quote.list, &quote.currency)),
        badge: match (offer, quote.locked) {
            (true, true) => Some(t.buy_locked_badge),
            (true, false) => Some(t.buy_offer_badge),
            (false, _) => None,
        },
        until,
        until_iso,
    })
}

/// How long a plan with an offer price runs, in the offer's note: "a quarter", "6 months".
fn period(t: &Text, length: Length) -> String {
    match length {
        Length::Months(1) => t.buy_period_month.to_owned(),
        Length::Months(3) => t.buy_period_quarter.to_owned(),
        Length::Months(12) => t.buy_period_year.to_owned(),
        length => products::plan_length(t, length),
    }
}

/// The note on the launch offer, while it runs.
fn offer_note(t: &Text, lang: Lang, on_sale: OnSale<'_>, now: i64) -> Option<OfferNote> {
    let sale = on_sale.sale;
    let offer = sale.offer.as_ref().filter(|offer| offer.runs(now))?;
    // The periods with an offer price in the page's currency, "a quarter or a year"; plans of
    // the same length in other tiers say it once.
    let mut periods: Vec<String> = Vec::new();
    for id in sale.offered(on_sale.product, on_sale.currency, now) {
        let Some(plan) = on_sale.product.plan(id) else {
            continue;
        };
        let period = period(t, plan.length());
        if !periods.contains(&period) {
            periods.push(period);
        }
    }
    let periods = match periods.split_last() {
        None => return None,
        Some((last, [])) => last.clone(),
        Some((last, rest)) => {
            let comma = if lang == Lang::Zh { "、" } else { ", " };
            format!("{}{}{last}", rest.join(comma), t.buy_or)
        }
    };
    let (before, rest) = t.buy_offer_note.split_once("{}")?;
    let after = fill(rest, &[&periods]);
    // `ends` is the first moment without the offer; people read "until" as the last one. In
    // the sale's time zone, which it names: the offer ends at the same moment for everyone.
    let last = offer.ends - 1;
    let ends = zoned(lang, last, sale.utc_offset);
    let ends_iso = when(lang, now, last).1;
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
