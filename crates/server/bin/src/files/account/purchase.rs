//! The purchase page of a licence-only product, `/account/purchase/<product>`
//! (`docs/account-api.md`, "8. Buying, and the pages products link to"), and the short link
//! `/account/redeem`.
//!
//! - **The purchase page** lists the plans `[products.<product>.sale]` sells with what the
//!   account pays for each now ([`quotes::plans`]), in the first currency of the sale's price
//!   lists: the lowest of the list price, the launch offer's price while it runs, the offer
//!   price the account keeps for the plan, and the price with the coupon typed in the page's
//!   coupon field (`?coupon=`). A lower price shows the list price struck through beside it.
//!   Each plan says until when it runs if bought now: a higher tier runs at once, a lower one
//!   after the higher time ends. A product the server does not sell (no sale, a product that
//!   is not licence-only, or a server without licences) answers `404`.
//! - **Upgrades.** An account with time of a lower tier sees what moving to each plan of a
//!   higher tier costs now, the credit of that time taken off ([`quotes::Kind::Upgrade`]); the
//!   holder of a perpetual licence of a lower tier sees each perpetual plan of a higher tier for
//!   the difference of the two plans' list prices, with when its updates end (D44).
//! - **A free trial** of the product, once per account, starts with a button
//!   (`POST /account/purchase/<product>/trial`, [`start_trial`]). A trial that needs
//!   auto-renewal (`trial_mandate`) links to the checkout page instead, which signs it.
//! - **Auto-renewal** (`crate::renewals`). An account that renews the product automatically
//!   sees through which channel, at what price and around when the next charge is, and can
//!   cancel it at any time (`POST /account/purchase/<product>/renewal`, [`renewal`]); after a
//!   higher price it is asked to accept it. A mandate that waits for its signature says so, and
//!   `?renewal=<id>` (where channels send the buyer back to) asks the channel first.
//! - **Add-on seats and codes to give.** The page says what an add-on seat costs per month
//!   until the current tier ends, and that codes to give cost what their plan costs.
//! - **The product's site.** The masthead shows the product's `site_name`, if it has one, and
//!   the tab title is the page's title alone, "Buy Example App".
//! - **Signed out**, the page is public: it shows the list, offer and coupon prices, without
//!   the account's subscription, kept prices, upgrades or trial, and a button that signs in and
//!   comes back.
//! - **The product's own part.** The operator's `_purchase.md` of the product's pages
//!   ([`crate::files::pages`]) is shown under the plans: the terms, the refund rules, links.
//! - **Paying** (`crate::payments`). Each plan, upgrade, add-on seats and codes to give has a
//!   Buy button to the checkout page ([`super::checkout`]) while a channel of the sale charges
//!   the page's currency with a method that fits the browser; a line generated from those
//!   methods names the ways to pay, and the channels that renew automatically. A sale in several currencies that
//!   channels charge offers a choice of currency (`?currency=`); the page shows the first by
//!   default. Without a channel the page says that payment is not open and links to the redeem
//!   form; inside WeChat's own browser, where no method fits, it asks the user to open it in
//!   their browser instead.
//! - **`/account/redeem`** leads to the redeem form at the top of `/account/products`, which
//!   signs the visitor in first if need be.

use askama::Template;
use std::net::SocketAddr;

use axum::{
    Form,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use gono_server_core::{
    audit::Actor,
    coupons, db,
    entitlements::{self, Entitlement},
    hooks::Client,
    mandates::{self, EndReason, Mandate, Pays, State as MandateState},
    organizations,
    products::{Length, Product},
    quotes::{self, Ask, Basis, Kind, Quote},
    sales::{self, Sale},
    trials,
};
use serde::Deserialize;

use super::{AccountFrame, Tab, checkout::Item, products};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::{
        internal, pages,
        view::{encode_query, when, zoned},
        visitor,
    },
    i18n::{Lang, Text, fill},
    payments::{self, Engine},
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
    /// "Launch offer", "Your price" or "Coupon", for a price below the list price.
    pub badge: Option<&'static str>,
    /// An upgrade's credit: "¥6.45 credit".
    pub credit: Option<String>,
    /// Until when the subscription is paid if the plan is bought now, and as an ISO 8601
    /// UTC time, which the page's script shows in the browser's time zone. For a perpetual
    /// plan: when its updates end; the licence stays.
    pub until: String,
    pub until_iso: String,
    /// A perpetual plan.
    pub perpetual: bool,
    /// Beside a perpetual plan's date in a column of other plans: that its updates end then.
    pub until_note: Option<&'static str>,
    /// The checkout page of the plan, while it can be paid.
    pub buy: Option<String>,
}

/// A currency the page can show.
#[derive(Debug, Clone)]
pub struct CurrencyLink {
    pub code: String,
    pub href: String,
    pub current: bool,
}

/// The forms that buy add-on seats and codes to give.
#[derive(Debug, Clone)]
pub struct BuyForms {
    /// The checkout page.
    pub action: String,
    pub currency: String,
    /// The coupon typed, for codes.
    pub coupon: String,
    /// Add-on seats can be bought: the most at once.
    pub seats: Option<i64>,
    /// The plans codes are sold of: ID and name.
    pub plans: Vec<(String, String)>,
    pub max_codes: i64,
}

/// The free trial the page offers.
#[derive(Debug, Clone)]
pub struct TrialOffer {
    /// The plan's ID, posted.
    pub plan: String,
    /// Where the form posts.
    pub action: String,
    /// "Try Pro free for 7 days, once per account."
    pub note: String,
    /// Why the last try failed.
    pub failed: Option<&'static str>,
}

/// The query of the purchase page.
#[derive(Debug, Default, Deserialize)]
pub struct PurchaseQuery {
    /// The coupon typed.
    #[serde(default)]
    coupon: String,
    /// What failed: `trial-used`.
    #[serde(default)]
    failed: String,
    /// The currency to show prices in.
    #[serde(default)]
    currency: String,
    /// The mandate a channel sends the buyer back with: asked about first.
    #[serde(default)]
    renewal: String,
    /// What was done: `renew-cancelled`, `renew-accepted`.
    #[serde(default)]
    done: String,
}

/// The account's auto-renewal of the product, on the page.
#[derive(Debug, Clone)]
pub struct RenewPanel {
    /// Where it stands, in words.
    pub text: String,
    /// The request to accept a higher price.
    pub consent: Option<String>,
    /// It waits for the signature: "I have signed".
    pub check: Option<String>,
    /// The mandate's ID, posted.
    pub mandate: i64,
    /// Where the form posts.
    pub action: String,
}

/// A trial that needs auto-renewal: to the checkout page, which signs it.
#[derive(Debug, Clone)]
pub struct RenewTrial {
    pub note: String,
    pub href: String,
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
    /// The head of the plans' date column: "Paid until, if bought now", or "Updates until, if
    /// bought now" when every plan is perpetual ([`until_head`]).
    until_head: &'static str,
    /// The coupon field's value.
    coupon: String,
    /// What became of the coupon typed: applied, or why not.
    coupon_note: Option<String>,
    /// Upgrades to the plans of higher tiers, signed in with time or a licence of a lower tier.
    upgrades: Vec<PlanRow>,
    /// What the upgrades take off: the time left, a licence's list price, or both.
    upgrade_note: String,
    /// The free trial on offer, if the account had none.
    trial: Option<TrialOffer>,
    /// The trial that needs auto-renewal, if the account had none.
    renew_trial: Option<RenewTrial>,
    /// The account's auto-renewal of the product.
    renewal: Option<RenewPanel>,
    /// What the last action did, or what the channel said.
    notice: Option<&'static str>,
    /// The note on add-on seats, if the current tier sells them.
    seats: Option<String>,
    /// The page is open in WeChat's own browser.
    in_wechat: bool,
    /// The ways to pay, while there are some: "One-time payment through WeChat Pay or
    /// Alipay."
    ways: Option<String>,
    /// The currencies to choose from, when channels charge more than one.
    currencies: Vec<CurrencyLink>,
    /// The forms for seats and codes, while the page's currency can be paid.
    forms: Option<BuyForms>,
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
pub(crate) struct OnSale<'a> {
    pub product: &'a Product,
    pub sale: &'a Sale,
    /// The first currency of its price lists.
    pub currency: &'a str,
}

/// The sale of `product`, if the server sells it: `[products.<product>.sale]` of a
/// licence-only product, on a server that issues licences.
pub(crate) fn on_sale<'a>(state: &'a AppState, product: &str) -> Option<OnSale<'a>> {
    on_sale_in(state, product, None)
}

/// [`on_sale`] with the prices in `wanted` if the sale sells in it, otherwise in the first
/// currency a payment channel of the sale charges.
pub(crate) fn on_sale_in<'a>(
    state: &'a AppState,
    product: &str,
    wanted: Option<&str>,
) -> Option<OnSale<'a>> {
    if !products::offered(state) {
        return None;
    }
    let product = state.products.licence_only_product(product)?;
    let sale = product.sale.as_ref()?;
    Some(OnSale {
        product,
        sale,
        currency: Engine::of(state).currency_for(sale, wanted)?,
    })
}

/// What the page offers to pay with in its currency: the ways-to-pay line, the currencies to
/// choose from and whether Buy buttons are shown.
struct Paying {
    ways: Option<String>,
    currencies: Vec<CurrencyLink>,
}

impl Paying {
    async fn of(
        state: &AppState,
        headers: &HeaderMap,
        on_sale: OnSale<'_>,
        lang: Lang,
        coupon: Option<&str>,
    ) -> Self {
        let engine = Engine::of(state);
        let offers = engine
            .offers(
                on_sale.sale,
                on_sale.currency,
                None,
                payments::client_of(headers),
                lang,
            )
            .await;
        let mut labels: Vec<&str> = Vec::new();
        for offer in &offers {
            if !labels.contains(&offer.method.label.as_str()) {
                labels.push(&offer.method.label);
            }
        }
        let t = lang.t();
        let ways = match labels.split_last() {
            None => None,
            Some((last, [])) => Some(fill(t.buy_ways, &[last])),
            Some((last, rest)) => {
                let comma = if lang == Lang::Zh { "、" } else { ", " };
                Some(fill(
                    t.buy_ways,
                    &[&format!("{}{}{last}", rest.join(comma), t.buy_or)],
                ))
            }
        };
        let mut renewing: Vec<String> = Vec::new();
        for channel in engine
            .mandate_channels(on_sale.sale, on_sale.currency)
            .await
        {
            let label = engine.channel_label(&channel, lang).await;
            if !renewing.contains(&label) {
                renewing.push(label);
            }
        }
        let ways = match (ways, renewing.split_last()) {
            (Some(ways), Some((last, rest))) => {
                let names = if rest.is_empty() {
                    last.clone()
                } else {
                    let comma = if lang == Lang::Zh { "、" } else { ", " };
                    format!("{}{}{last}", rest.join(comma), t.buy_or)
                };
                Some(format!("{ways}{}", fill(t.buy_ways_renew, &[&names])))
            }
            (ways, _) => ways,
        };
        let payable = engine.payable_currencies(on_sale.sale);
        let currencies = if payable.len() > 1 {
            payable
                .iter()
                .map(|code| {
                    let mut href =
                        format!("/account/purchase/{}?currency={code}", on_sale.product.slug);
                    if let Some(coupon) = coupon {
                        href.push_str(&format!("&coupon={}", encode_query(coupon)));
                    }
                    CurrencyLink {
                        code: (*code).to_owned(),
                        href,
                        current: *code == on_sale.currency,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        Self { ways, currencies }
    }

    fn open(&self) -> bool {
        self.ways.is_some()
    }
}

/// The checkout page of `quote`, with its coupon if it applies.
fn buy_link(product: &str, quote: &Quote) -> String {
    format!(
        "/account/purchase/{product}/checkout?{}",
        Item::query(
            quote.kind,
            &quote.plan,
            1,
            &quote.currency,
            quote.coupon.as_deref().unwrap_or_default()
        )
    )
}

/// The forms for seats and codes.
fn buy_forms(
    t: &Text,
    lang: Lang,
    on_sale: OnSale<'_>,
    plans: &[Quote],
    seats: Option<i64>,
    coupon: Option<&str>,
) -> BuyForms {
    BuyForms {
        action: format!("/account/purchase/{}/checkout", on_sale.product.slug),
        currency: on_sale.currency.to_owned(),
        coupon: coupon.unwrap_or_default().to_owned(),
        seats,
        plans: plans
            .iter()
            .filter_map(|quote| {
                let plan = on_sale.product.plan(&quote.plan)?;
                Some((quote.plan.clone(), products::plan_name(t, lang, plan)))
            })
            .collect(),
        max_codes: quotes::MAX_CODES,
    }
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
    Query(query): Query<PurchaseQuery>,
) -> Response {
    let wanted = (!query.currency.is_empty()).then_some(query.currency.as_str());
    let Some(on_sale) = on_sale_in(&state, &product, wanted) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = db::unix_now();
    let coupon = query.coupon.trim();
    let coupon = (!coupon.is_empty()).then_some(coupon);
    let Some(visitor) = visitor(&state, &headers, &uri).await else {
        return public_page(&state, &headers, &uri, on_sale, coupon, now).await;
    };
    let user_id = visitor.user.user_id;
    let found = async {
        let entitlement =
            entitlements::get(&state.db, &state.products, user_id, &product, now).await?;
        let (quotes, refused) = quotes::plans(
            &state.db,
            &state.products,
            &product,
            on_sale.currency,
            Some(user_id),
            coupon,
            now,
        )
        .await?;
        let mut rows = Vec::with_capacity(quotes.len());
        for quote in &quotes {
            let Some(plan) = on_sale.product.plan(&quote.plan) else {
                continue;
            };
            let starts =
                entitlements::start_for(&state.db, user_id, on_sale.product, plan, now).await?;
            rows.push((quote.clone(), starts));
        }
        let mut upgrades = Vec::new();
        for plan in &on_sale.product.plans {
            let ask = Ask {
                product: &product,
                kind: Kind::Upgrade,
                plan: &plan.id,
                quantity: 1,
                currency: on_sale.currency,
                coupon,
            };
            let mut quote =
                quotes::quote(&state.db, &state.products, Some(user_id), &ask, now).await?;
            if matches!(quote, Err(quotes::Refusal::Coupon(_))) {
                let ask = Ask {
                    coupon: None,
                    ..ask
                };
                quote = quotes::quote(&state.db, &state.products, Some(user_id), &ask, now).await?;
            }
            if let Ok(quote) = quote {
                upgrades.push(quote);
            }
        }
        let trial = trials::used(&state.db, user_id, &product).await?;
        let engine = Engine::of(&state);
        let mut notice = None;
        if let Ok(id) = query.renewal.parse::<i64>()
            && let Some(mandate) = mandates::get(&state.db, id).await?
            && mandate.user_id == user_id
            && mandate.product == product
        {
            notice = Some(match engine.check_mandate(&mandate).await?.state {
                MandateState::Pending => "waiting",
                MandateState::Active | MandateState::AwaitingConsent => "signed",
                MandateState::Cancelled | MandateState::Ended => "",
            });
        }
        let renewal = mandates::live(&state.db, user_id, &product).await?;
        let paid_until = match &renewal {
            Some(_) => Some(
                mandates::paid_until(&state.db, &state.products, user_id, &product, now).await?,
            ),
            None => None,
        };
        let seats = match &entitlement {
            Some(entitlement) => {
                let ask = Ask {
                    product: &product,
                    kind: Kind::Seats,
                    plan: "",
                    quantity: 1,
                    currency: on_sale.currency,
                    coupon: None,
                };
                quotes::quote(&state.db, &state.products, Some(user_id), &ask, now)
                    .await?
                    .ok()
                    .map(|quote| (quote, entitlement.tier.clone()))
            }
            None => None,
        };
        Ok::<_, gono_server_core::Error>((
            entitlement,
            rows,
            refused,
            upgrades,
            trial,
            seats,
            (renewal, paid_until, notice),
        ))
    }
    .await;
    let (entitlement, rows, refused, upgrades, trial_used, seats, (renewal, paid_until, checked)) =
        match found {
            Ok(found) => found,
            Err(err) => return internal(&visitor, "purchase page", &err),
        };
    let t = visitor.t();
    let lang = visitor.lang();
    let notice = match (checked, query.done.as_str()) {
        (Some("signed"), _) => Some(t.notice_renew_signed),
        (Some("waiting"), _) => Some(t.notice_renew_waiting),
        (_, "renew-cancelled") => Some(t.notice_renew_cancelled),
        (_, "renew-accepted") => Some(t.notice_renew_accepted),
        _ => None,
    };
    let engine = Engine::of(&state);
    let renewal = match &renewal {
        Some(mandate) => Some(
            renew_panel(
                &engine,
                t,
                lang,
                on_sale.product,
                mandate,
                paid_until.unwrap_or(now),
                now,
            )
            .await,
        ),
        None => None,
    };
    let grace = crate::account_api::grace(&state);
    let current = current(&state, t, lang, &product, entitlement.as_ref(), grace, now);
    let ending = entitlement
        .as_ref()
        .and_then(|entitlement| products::ending(t, entitlement.paid_until, now));
    let offer = offer_note(t, lang, on_sale, now);
    let note = offer
        .is_none()
        .then(|| rows.iter().any(|(quote, _)| quote.basis == Basis::Kept))
        .filter(|kept| *kept)
        .map(|_| fill(t.buy_locked_note, &[t.buy_locked_badge]));
    let coupon_note = coupon_note(t, coupon, refused, rows.iter().map(|(quote, _)| quote));
    let trial = trial_used
        .is_none()
        .then(|| trials::offered(on_sale.product).next())
        .flatten()
        .map(|plan| TrialOffer {
            plan: plan.id.clone(),
            action: format!("/account/purchase/{product}/trial"),
            note: fill(
                t.buy_trial_note,
                &[
                    &products::plan_name(t, lang, plan),
                    &products::plan_length(t, plan.length()),
                ],
            ),
            failed: (query.failed == "trial-used").then_some(t.err_trial_used),
        });
    let paying = Paying::of(&state, &headers, on_sale, lang, coupon).await;
    let renew_trial = if trial_used.is_none() && renewal.is_none() && paying.open() {
        renew_trial(&engine, t, lang, on_sale, &visitor, now).await
    } else {
        None
    };
    let most_seats = seats
        .as_ref()
        .map(|(_, _)| entitlements::MAX_SEATS - entitlement.as_ref().map_or(0, |e| e.seats));
    let forms = paying.open().then(|| {
        let quotes: Vec<Quote> = rows.iter().map(|(quote, _)| quote.clone()).collect();
        buy_forms(
            t,
            lang,
            on_sale,
            &quotes,
            most_seats.filter(|most| *most > 0),
            coupon,
        )
    });
    let seats = seats.map(|(quote, _tier)| {
        let month = on_sale
            .sale
            .seat_price(&quote.tier, on_sale.currency)
            .unwrap_or(quote.amount);
        fill(
            t.buy_seats,
            &[
                &money(month, on_sale.currency),
                &when(lang, now, quote.until.unwrap_or(now)).0,
            ],
        )
    });
    let mut plans: Vec<PlanRow> = rows
        .iter()
        .filter_map(|(quote, starts)| {
            let mut row = plan_row(t, lang, on_sale.product, quote, *starts, now)?;
            row.buy = paying.open().then(|| buy_link(&product, quote));
            Some(row)
        })
        .collect();
    let body = PurchaseBody {
        title: fill(t.buy_title, &[on_sale.product.name(lang == Lang::Zh)]),
        current: Some(current),
        ending,
        offer,
        note,
        until_head: until_head(t, &mut plans),
        plans,
        coupon: coupon.unwrap_or_default().to_owned(),
        coupon_note,
        upgrade_note: upgrade_note(t, lang, &upgrades),
        upgrades: upgrades
            .iter()
            .filter_map(|quote| {
                let mut row = upgrade_row(t, lang, on_sale.product, quote, now)?;
                row.buy = paying.open().then(|| buy_link(&product, quote));
                Some(row)
            })
            .collect(),
        trial,
        renew_trial,
        renewal,
        notice,
        seats,
        in_wechat: in_wechat(&headers),
        ways: paying.ways,
        currencies: paying.currencies,
        forms,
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

/// The panel of `mandate`, live, whose time is paid until `paid_until`.
pub(super) async fn renew_panel(
    engine: &Engine,
    t: &Text,
    lang: Lang,
    product: &Product,
    mandate: &Mandate,
    paid_until: i64,
    now: i64,
) -> RenewPanel {
    let channel = engine.channel_label(&mandate.channel, lang).await;
    let price = money(mandate.price, &mandate.currency);
    let ends = when(lang, now, paid_until).0;
    let text = match mandate.state {
        MandateState::Pending => fill(t.renew_pending, &[&channel]),
        _ => fill(
            t.renew_active,
            &[product.name(lang == Lang::Zh), &channel, &price, &ends],
        ),
    };
    RenewPanel {
        text,
        consent: mandate.new_price.map(|new_price| {
            fill(
                t.renew_consent,
                &[&price, &money(new_price, &mandate.currency), &ends],
            )
        }),
        check: (mandate.state == MandateState::Pending)
            .then(|| format!("/account/purchase/{}?renewal={}", product.slug, mandate.id)),
        mandate: mandate.id,
        action: format!("/account/purchase/{}/renewal", product.slug),
    }
}

/// The trial of the product that needs auto-renewal, while a channel signs mandates in the
/// page's currency.
async fn renew_trial(
    engine: &Engine,
    t: &Text,
    lang: Lang,
    on_sale: OnSale<'_>,
    visitor: &crate::files::Visitor,
    now: i64,
) -> Option<RenewTrial> {
    let (trial, plan) = trials::offered_with_mandate(on_sale.product).next()?;
    if engine
        .mandate_channels(on_sale.sale, on_sale.currency)
        .await
        .is_empty()
    {
        return None;
    }
    let price = mandates::renewal_price(
        &engine.db,
        &engine.products,
        visitor.user.user_id,
        &on_sale.product.slug,
        &plan.id,
        on_sale.currency,
        now,
    )
    .await
    .ok()??;
    Some(RenewTrial {
        note: fill(
            t.buy_trial_renew_note,
            &[
                &products::plan_name(t, lang, trial),
                &products::plan_length(t, trial.length()),
                &products::plan_name(t, lang, plan),
                &money(price, on_sale.currency),
            ],
        ),
        href: format!(
            "/account/purchase/{}/checkout?{}&trial={}",
            on_sale.product.slug,
            Item::query(Kind::Plan, &plan.id, 1, on_sale.currency, ""),
            encode_query(&trial.id)
        ),
    })
}

/// The form of [`renewal`].
#[derive(Debug, Deserialize)]
pub struct RenewalForm {
    #[serde(default)]
    csrf: String,
    /// `cancel` or `accept`.
    #[serde(default)]
    action: String,
    #[serde(default)]
    mandate: String,
}

/// `POST /account/purchase/<product>/renewal`: cancels the account's auto-renewal of the
/// product (`action=cancel`; the time paid stays) or accepts its higher price
/// (`action=accept`). Back to the purchase page with `?done=renew-cancelled` or
/// `renew-accepted`; for the auto-renewal of the organization the visitor pays for (D43), to
/// the organization tab.
pub async fn renewal(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(product): Path<String>,
    Form(form): Form<RenewalForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    if on_sale(&state, &product).is_none() {
        return crate::files::not_found(&visitor);
    }
    let user_id = visitor.user.user_id;
    let found = match form.mandate.parse::<i64>() {
        Ok(id) => mandates::get(&state.db, id).await,
        Err(_) => Ok(None),
    };
    let mandate = match found {
        Ok(Some(mandate))
            if mandate.pays == Pays::Plan
                && mandate.product == product
                && mandate.state.is_live() =>
        {
            mandate
        }
        Ok(_) => return crate::files::not_found(&visitor),
        Err(err) => return internal(&visitor, "find a mandate", &err),
    };
    // The visitor's own, or its organization's.
    match organizations::acts_for(&state.db, user_id, mandate.user_id).await {
        Ok(true) => {}
        Ok(false) => return crate::files::not_found(&visitor),
        Err(err) => return internal(&visitor, "find a mandate", &err),
    }
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let engine = Engine::of(&state);
    let organization = mandate.user_id != user_id;
    let back = |done: &str| {
        let page = if organization {
            super::organization::PATH.to_owned()
        } else {
            format!("/account/purchase/{product}")
        };
        web::see_other(&format!("{page}?done={done}"), &[])
    };
    match form.action.as_str() {
        "cancel" => match engine
            .cancel_mandate(&mandate, EndReason::Account, Actor::User, Some(client))
            .await
        {
            Ok(_) => back("renew-cancelled"),
            Err(err) => internal(&visitor, "cancel auto-renewal", &err),
        },
        "accept" => match mandates::accept(
            &state.db,
            mandate.id,
            mandate.user_id,
            Actor::User,
            Some(client),
            db::unix_now(),
        )
        .await
        {
            Ok(_) => back("renew-accepted"),
            Err(err) => internal(&visitor, "accept a price", &err),
        },
        _ => crate::files::not_found(&visitor),
    }
}

/// The subscription as it is, in words.
fn current(
    state: &AppState,
    t: &Text,
    lang: Lang,
    product: &str,
    entitlement: Option<&Entitlement>,
    grace: i64,
    now: i64,
) -> String {
    match entitlement {
        Some(entitlement) if entitlement.is_active(now, grace) => fill(
            t.product_paid_until,
            &[
                &products::plan_name_of(state, t, lang, product, &entitlement.plan),
                &when(lang, now, entitlement.paid_until).0,
            ],
        ),
        Some(entitlement) => fill(
            t.product_lapsed,
            &[&when(lang, now, entitlement.paid_until).0],
        ),
        None => t.product_none.to_owned(),
    }
}

/// What became of the coupon typed: applied to some plans, or why it applies to none.
fn coupon_note<'a>(
    t: &Text,
    coupon: Option<&str>,
    refused: Option<coupons::Refusal>,
    quotes: impl Iterator<Item = &'a Quote>,
) -> Option<String> {
    let typed = coupon?;
    let mut applied = false;
    for quote in quotes {
        applied |= quote.basis == Basis::Coupon;
    }
    if applied {
        return Some(fill(t.buy_coupon_applied, &[typed]));
    }
    Some(
        match refused {
            Some(coupons::Refusal::Unknown) => t.buy_coupon_unknown,
            Some(
                coupons::Refusal::Disabled | coupons::Refusal::NotYet | coupons::Refusal::Ended,
            ) => t.buy_coupon_unavailable,
            Some(coupons::Refusal::UsedUp | coupons::Refusal::UsedByAccount) => t.buy_coupon_used,
            Some(_) => t.buy_coupon_not_for,
            // It applies but gives no lower price than another.
            None => t.buy_coupon_no_better,
        }
        .to_owned(),
    )
}

/// The purchase page signed out: the prices anyone pays now.
async fn public_page(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    on_sale: OnSale<'_>,
    coupon: Option<&str>,
    now: i64,
) -> Response {
    let mut chrome = Chrome::for_request(headers).of_product(on_sale.product);
    chrome.here = uri.path().to_owned();
    chrome.bare_title = true;
    let t = chrome.t;
    let lang = chrome.lang;
    let here = uri.path_and_query().map_or(uri.path(), |pq| pq.as_str());
    let product = on_sale.product.slug.as_str();
    let (quotes, refused) = match quotes::plans(
        &state.db,
        &state.products,
        product,
        on_sale.currency,
        None,
        coupon,
        now,
    )
    .await
    {
        Ok(found) => found,
        Err(err) => {
            tracing::error!(error = %err, "cannot show the purchase page");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let paying = Paying::of(state, headers, on_sale, lang, coupon).await;
    let forms = paying
        .open()
        .then(|| buy_forms(t, lang, on_sale, &quotes, None, coupon));
    let mut plans: Vec<PlanRow> = quotes
        .iter()
        .filter_map(|quote| {
            let mut row = plan_row(t, lang, on_sale.product, quote, now, now)?;
            row.buy = paying.open().then(|| buy_link(product, quote));
            Some(row)
        })
        .collect();
    let body = PurchaseBody {
        title: fill(t.buy_title, &[on_sale.product.name(lang == Lang::Zh)]),
        current: None,
        ending: None,
        offer: offer_note(t, lang, on_sale, now),
        note: None,
        until_head: until_head(t, &mut plans),
        plans,
        coupon: coupon.unwrap_or_default().to_owned(),
        coupon_note: coupon_note(t, coupon, refused, quotes.iter()),
        upgrades: Vec::new(),
        upgrade_note: String::new(),
        trial: None,
        renew_trial: None,
        renewal: None,
        notice: None,
        seats: None,
        in_wechat: in_wechat(headers),
        ways: paying.ways,
        currencies: paying.currencies,
        forms,
        terms_url: on_sale.sale.terms_url.as_ref().map(ToString::to_string),
        sign_in: Some(format!("/login?next={}", encode_query(here))),
        part: pages::part(state, product, pages::PURCHASE_PART, lang).await,
        footer: pages::part(state, product, pages::FOOTER_PART, lang).await,
    };
    web::render(StatusCode::OK, &PublicPurchasePage { chrome, body })
}

/// The form of [`start_trial`].
#[derive(Debug, Deserialize)]
pub struct TrialForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    plan: String,
    /// `1` for the organization the visitor pays for (D43).
    #[serde(default)]
    org: String,
}

/// `POST /account/purchase/<product>/trial`: starts the product's free trial for the visitor's
/// account. Back to the products tab with `?done=trial-started`, or to the purchase page with
/// `?failed=trial-used`. With `org=1`, for the organization the visitor pays for, once per
/// organization and product (D43): back to the organization tab.
pub async fn start_trial(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(product): Path<String>,
    Form(form): Form<TrialForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    if on_sale(&state, &product).is_none() {
        return crate::files::not_found(&visitor);
    }
    let org = !form.org.is_empty();
    let buyer = if org {
        match organizations::paid_by(&state.db, visitor.user.user_id).await {
            Ok(Some(organization)) => organization.holder_id,
            Ok(None) => return crate::files::not_found(&visitor),
            Err(err) => return internal(&visitor, "start a trial", &err),
        }
    } else {
        visitor.user.user_id
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let org_tab =
        |query: &str| web::see_other(&format!("{}?{query}", super::organization::PATH), &[]);
    match trials::start(
        &state.db,
        &state.products,
        buyer,
        &product,
        &form.plan,
        Actor::User,
        Client::of_browser(
            headers
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
                .unwrap_or(""),
        ),
        Some(client),
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(_)) if org => org_tab("done=trial-started"),
        Ok(Ok(_)) => Tab::Products.done("trial-started"),
        // The plugin's own words: shown at once, never carried in the address.
        Ok(Err(trials::Refusal::Plugin(refusal))) => {
            super::show_error(&state, &visitor, Tab::Products, refusal.message).await
        }
        Ok(Err(trials::Refusal::Used)) if org => org_tab("failed=trial-used"),
        Ok(Err(trials::Refusal::Used)) => web::see_other(
            &format!("/account/purchase/{product}?failed=trial-used"),
            &[],
        ),
        Ok(Err(trials::Refusal::NoTrial)) => crate::files::not_found(&visitor),
        Err(err) => internal(&visitor, "start a trial", &err),
    }
}

/// A row of an upgrade: its price, what it is without the credit, and until when. A perpetual
/// upgrade says what its licence takes off, and that its date is when its updates end.
fn upgrade_row(
    t: &Text,
    lang: Lang,
    product: &Product,
    quote: &Quote,
    now: i64,
) -> Option<PlanRow> {
    let plan = product.plan(&quote.plan)?;
    let (until, until_iso) = when(lang, now, quote.until.unwrap_or(now));
    // A perpetual upgrade's list price is the difference, which an offer or a coupon lowers;
    // another upgrade's price is lowered by its credit.
    let (credit, struck) = match quote.licence_list {
        Some(held) => (
            Some(fill(t.buy_licence_list, &[&money(held, &quote.currency)])),
            quote.list,
        ),
        None => (
            (quote.credit > 0)
                .then(|| fill(t.buy_credit, &[&money(quote.credit, &quote.currency)])),
            quote.subtotal,
        ),
    };
    Some(PlanRow {
        name: fill(t.buy_upgrade_to, &[&products::plan_name(t, lang, plan)]),
        months: products::plan_term(t, plan),
        price: money(quote.amount, &quote.currency),
        list: (quote.amount < struck).then(|| money(struck, &quote.currency)),
        badge: badge(t, quote.basis),
        credit,
        until,
        until_iso,
        perpetual: quote.perpetual,
        until_note: quote.perpetual.then_some(t.buy_until_updates),
        buy: None,
    })
}

/// The note over the upgrades: how the time left counts, how a perpetual licence counts, or
/// both, as the rows need.
fn upgrade_note(t: &Text, lang: Lang, upgrades: &[Quote]) -> String {
    let licence = upgrades.iter().any(|quote| quote.licence_list.is_some());
    let time = upgrades.iter().any(|quote| quote.licence_list.is_none());
    let space = if lang == Lang::Zh { "" } else { " " };
    match (time, licence) {
        (true, true) => format!(
            "{}{space}{}",
            t.buy_upgrade_note, t.buy_upgrade_licence_note
        ),
        (false, true) => t.buy_upgrade_licence_note.to_owned(),
        _ => t.buy_upgrade_note.to_owned(),
    }
}

/// The badge of a price below the list price.
fn badge(t: &Text, basis: Basis) -> Option<&'static str> {
    match basis {
        Basis::List => None,
        Basis::Offer => Some(t.buy_offer_badge),
        Basis::Kept => Some(t.buy_locked_badge),
        Basis::Coupon => Some(t.buy_coupon_badge),
    }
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
    let lower = quote.price < quote.list;
    // Credits run until they are spent: the row says how much they come to instead.
    let (until, until_iso) = match plan.credits {
        true => (String::new(), String::new()),
        false => when(lang, now, plan.length().end(starts)),
    };
    let (name, months) = match (plan.credits, quote.renewal) {
        (true, _) => (
            products::plan_name(t, lang, plan),
            fill(t.buy_credits_amount, &[&money(quote.list, &quote.currency)]),
        ),
        // A renewal of a perpetual licence the account holds buys more update time.
        (false, true) => (
            fill(t.buy_renew_updates, &[&products::plan_name(t, lang, plan)]),
            products::plan_length(t, plan.length()),
        ),
        (false, false) => (
            products::plan_name(t, lang, plan),
            products::plan_term(t, plan),
        ),
    };
    Some(PlanRow {
        name,
        months,
        price: money(quote.amount, &quote.currency),
        list: lower.then(|| money(quote.list, &quote.currency)),
        badge: badge(t, quote.basis),
        credit: None,
        until,
        until_iso,
        perpetual: quote.perpetual,
        until_note: None,
        buy: None,
    })
}

/// The head of the date column of `plans`: when every one is perpetual, the end of the
/// updates; otherwise the end of the time paid, with a note beside the perpetual ones that their
/// date is when their updates end.
fn until_head(t: &Text, plans: &mut [PlanRow]) -> &'static str {
    if !plans.is_empty() && plans.iter().all(|plan| plan.perpetual) {
        return t.buy_updates_until;
    }
    for plan in plans.iter_mut().filter(|plan| plan.perpetual) {
        plan.until_note = Some(t.buy_until_updates);
    }
    t.buy_until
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row(perpetual: bool) -> PlanRow {
        PlanRow {
            name: String::new(),
            months: String::new(),
            price: String::new(),
            list: None,
            badge: None,
            credit: None,
            until: String::new(),
            until_iso: String::new(),
            perpetual,
            until_note: None,
            buy: None,
        }
    }

    #[test]
    fn the_date_of_a_perpetual_plan_is_when_its_updates_end() {
        let t = Lang::En.t();
        let mut perpetual = vec![row(true)];
        assert_eq!(until_head(t, &mut perpetual), t.buy_updates_until);
        assert_eq!(perpetual[0].until_note, None);

        let mut mixed = vec![row(false), row(true)];
        assert_eq!(until_head(t, &mut mixed), t.buy_until);
        assert_eq!(mixed[0].until_note, None);
        assert_eq!(mixed[1].until_note, Some(t.buy_until_updates));

        assert_eq!(until_head(t, &mut []), t.buy_until);
    }
}
