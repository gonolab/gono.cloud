//! The billing tab (`/account/billing`), listed while the server meters usage
//! (`gono_server_core::metering`): the account's credits or postpaid terms, what it used this
//! month by meter, its bills and its ledger, of one product with meters. Each product with
//! meters is paid for on its own (D45); with several, the tab switches between them.
//!
//! | Request | Page or action |
//! |---|---|
//! | `GET /account/billing` | The tab ([`page`]); `?product=<slug>` picks the product with meters (the first by default), `?before=<entry id>` pages the ledger back. |
//! | `GET /account/billing/bills/<number>` | One bill: its lines and, while it is to be paid, how to pay it ([`bill_page`]). |
//! | `POST /account/billing/bills/<number>/pay` | Places the order that pays it and starts paying it ([`pay`]); on to the channel or the order's page. |
//!
//! A postpaid account may have its bills paid automatically (D42, [`super::autopay`]): the tab
//! shows that panel, and a bill's page says how its collection stands and offers no payment
//! while it is being charged.
//!
//! The payer of an organization sees and pays the organization's bills on the same pages; the
//! organization tab lists them.
//!
//! Credits are topped up on the purchase page of the product, whose credits plans are listed
//! there with its other plans.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Form,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use gono_server_core::{
    bills::{self, Bill},
    credits::{self, EntryKind, Limit},
    db,
    metering::{self, Meter},
    orders::Kind,
    organizations,
    products::{Product, Products},
    quotes::Ask,
};
use gono_server_plugins::payment_types::Action;
use serde::Deserialize;

use super::{
    AccountFrame, Tab,
    checkout::{Choice, checkout_error},
    purchase::money,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::{Visitor, internal, not_found, view::when},
    i18n::{Text, fill},
    payments::{self, Checkout, Engine, Pay, Purchase},
    web::{self, Chrome, Nav, page},
};

/// How many entries of the ledger a page lists.
const ENTRIES: i64 = 50;

/// How many bills the tab lists.
const BILLS: i64 = 24;

/// The account's credits or postpaid terms.
#[derive(Debug, Clone)]
pub struct Balance {
    /// "¥12.30".
    pub balance: String,
    pub currency: String,
    /// "Prepaid credits" or "Postpaid, billed monthly".
    pub mode: &'static str,
    /// "Up to ¥500.00 a month", for a postpaid account with a cap.
    pub cap: Option<String>,
    /// Why the metered services are at their free tier, if they are.
    pub limited: Option<&'static str>,
    /// The credits run low.
    pub low: bool,
}

/// One meter this month.
#[derive(Debug, Clone)]
pub struct UsageRow {
    /// "Relayed traffic".
    pub meter: &'static str,
    /// "12.5 GB".
    pub used: String,
    /// "10.0 GB a month", or empty.
    pub included: String,
    /// "¥2.00".
    pub charged: String,
    /// "¥0.80 per 1 GB", in the account's currency.
    pub price: String,
}

/// One bill in the list.
#[derive(Debug, Clone)]
pub struct BillRow {
    pub href: String,
    pub number: String,
    /// "2027-01".
    pub month: String,
    pub amount: String,
    /// "To pay", "Paid", ...
    pub state: &'static str,
    /// It is to be paid.
    pub unpaid: bool,
    /// "Due 3 Feb", for a bill to be paid.
    pub due: String,
}

/// One entry of the ledger.
#[derive(Debug, Clone)]
pub struct EntryRow {
    pub when: String,
    pub when_iso: String,
    /// "Top-up", "Usage", ...
    pub kind: &'static str,
    /// The order's page, for a top-up and its refund.
    pub order: Option<String>,
    /// The admin's note, for an adjustment.
    pub note: String,
    /// "+¥50.00", "-¥0.12".
    pub amount: String,
    pub negative: bool,
    /// The balance after it.
    pub balance: String,
}

/// A product with meters in the switch of the tab.
#[derive(Debug, Clone)]
pub struct ProductLink {
    pub name: String,
    pub href: String,
    pub current: bool,
}

/// `account/billing.html`.
#[derive(Template)]
#[template(path = "account/billing.html")]
struct BillingPage {
    chrome: Chrome,
    frame: AccountFrame,
    /// The products with meters, when there are several.
    products: Vec<ProductLink>,
    /// None until a top-up or an admin opens a billing account.
    balance: Option<Balance>,
    /// The purchase page of the metered product, where credits are bought.
    top_up: Option<String>,
    usage: Vec<UsageRow>,
    /// "January 2027" in the sale's time zone: "2027-01".
    month: String,
    bills: Vec<BillRow>,
    entries: Vec<EntryRow>,
    /// The next page of the ledger.
    older: Option<String>,
    /// Automatic payment of bills, when it is offered or on.
    autopay: Option<super::autopay::AutopayPanel>,
}

/// `account/bill.html`.
#[derive(Template)]
#[template(path = "account/bill.html")]
struct BillPage {
    chrome: Chrome,
    frame: AccountFrame,
    title: String,
    facts: Vec<(&'static str, String)>,
    lines: Vec<UsageRow>,
    /// The bill is to be paid: the form's action, the ways to pay and the button's label.
    pay: Option<String>,
    choices: Vec<Choice>,
    pay_label: String,
    /// The bill is to be paid, but no way to pay it is open here.
    closed: Option<&'static str>,
    error: Option<String>,
}

page!(BillingPage, BillPage);

/// The query of the tab.
#[derive(Debug, Default, Deserialize)]
pub struct BillingQuery {
    /// The product with meters; the first by default.
    #[serde(default)]
    product: Option<String>,
    /// The ledger before this entry.
    #[serde(default)]
    before: Option<i64>,
    /// A notice of automatic payment ([`super::autopay::notice_text`]).
    #[serde(default)]
    done: String,
    /// A refusal of automatic payment ([`super::autopay::error_text`]).
    #[serde(default)]
    failed: String,
}

/// The form that pays a bill.
#[derive(Debug, Deserialize)]
pub struct PayForm {
    #[serde(default)]
    csrf: String,
    /// `<channel>:<method>`.
    #[serde(default)]
    pay: String,
}

/// Whether the tab is listed: the server meters usage.
pub fn offered(state: &AppState) -> bool {
    state.products.metered().next().is_some()
}

/// The product with meters `slug` names, or the first one without a name.
pub(crate) fn metered_product<'a>(
    products: &'a Products,
    slug: Option<&str>,
) -> Option<&'a Product> {
    match slug.filter(|slug| !slug.is_empty()) {
        Some(slug) => products.metered().find(|product| product.slug == slug),
        None => products.metered().next(),
    }
}

/// A meter's name for people.
pub(crate) fn meter_name(t: &Text, meter: Meter) -> &'static str {
    match meter {
        Meter::RelayBytes => t.meter_relay_bytes,
        Meter::DownloadBytes => t.meter_download_bytes,
        Meter::StorageGbDays => t.meter_storage_gb_days,
        Meter::Requests => t.meter_requests,
    }
}

/// An amount of a meter for people: "1.5 GB", "3.20 GB-days", "12000 requests".
pub(crate) fn usage_text(t: &Text, meter: Meter, amount: i64) -> String {
    match meter {
        Meter::Requests => fill(t.meter_requests_amount, &[&amount.max(0).to_string()]),
        Meter::StorageGbDays => {
            let hundredths = i128::from(amount.max(0)) * 100 / (1_000_000_000 * 24);
            fill(
                t.meter_gb_days_amount,
                &[&format!("{}.{:02}", hundredths / 100, hundredths % 100)],
            )
        }
        Meter::RelayBytes | Meter::DownloadBytes => metering::format_bytes(amount),
    }
}

/// Why the metered services are at their free tier, in words.
pub(crate) fn limit_text(t: &Text, limit: Limit) -> &'static str {
    match limit {
        Limit::Credits => t.billing_limited_credits,
        Limit::Overdue => t.billing_limited_overdue,
        Limit::Cap => t.billing_limited_cap,
    }
}

/// What a ledger entry records, in words.
pub(crate) fn entry_kind(t: &Text, kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::TopUp => t.credits_top_up,
        EntryKind::Usage => t.credits_usage,
        EntryKind::Adjustment => t.credits_adjustment,
        EntryKind::Refund => t.credits_refund,
        EntryKind::Forfeit => t.credits_forfeit,
    }
}

/// Where a bill stands, in words.
pub(crate) fn bill_state(t: &Text, state: bills::State) -> &'static str {
    match state {
        bills::State::Open => t.bill_open,
        bills::State::Issued => t.bill_issued,
        bills::State::Overdue => t.bill_overdue,
        bills::State::Paid => t.bill_paid,
        bills::State::Void => t.bill_void,
    }
}

/// The month a bill covers: "2027-01" in the sale's time zone.
pub(crate) fn bill_month(product: Option<&Product>, bill: &Bill) -> String {
    let offset = product.map_or(0, metering::offset_of);
    let (year, month, ..) = crate::files::view::civil(bill.period_start + offset);
    format!("{year:04}-{month:02}")
}

/// What `product` charges for its meters in `currency`, and includes, by meter.
pub(crate) fn price_text(t: &Text, product: &Product, meter: Meter, currency: &str) -> String {
    product
        .meter(meter)
        .and_then(|config| {
            let price = config.price(currency)?;
            Some(fill(
                t.meter_price,
                &[&money(price, currency), config.unit.trim()],
            ))
        })
        .unwrap_or_default()
}

/// What `product` includes of `meter` a month, in words, or empty.
fn included_text(t: &Text, product: &Product, meter: Meter) -> String {
    let Some(config) = product.meter(meter) else {
        return String::new();
    };
    let included = config.included_amount();
    if included == 0 {
        return String::new();
    }
    let amount = i64::try_from(included).unwrap_or(i64::MAX);
    fill(t.meter_included_month, &[&usage_text(t, meter, amount)])
}

/// A bill of the visitor's account, or of the organization it pays for
/// ([`organizations::acts_for`]).
async fn own_bill(
    state: &AppState,
    visitor: &Visitor,
    number: &str,
) -> Result<Option<Bill>, gono_server_core::Error> {
    let Some(bill) = bills::by_number(&state.db, number).await? else {
        return Ok(None);
    };
    Ok(
        organizations::acts_for(&state.db, visitor.user.user_id, bill.user_id)
            .await?
            .then_some(bill),
    )
}

/// `GET /account/billing`: the tab.
pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Query(query): Query<BillingQuery>,
) -> Response {
    let visitor = match super::account_visitor(&state, &headers, &uri).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let Some(product) = metered_product(&state.products, query.product.as_deref()) else {
        return not_found(&visitor);
    };
    let slug = product.slug.as_str();
    let user_id = visitor.user.user_id;
    let now = db::unix_now();
    let month = metering::month_of(now, metering::offset_of(product));
    let found = async {
        let account = credits::get(&state.db, user_id, slug).await?;
        let totals = metering::totals(&state.db, user_id, slug, month.0, month.1).await?;
        let bills = bills::of_user(&state.db, user_id, Some(slug), BILLS).await?;
        let entries = credits::entries(&state.db, user_id, slug, query.before, ENTRIES + 1).await?;
        Ok::<_, gono_server_core::Error>((account, totals, bills, entries))
    }
    .await;
    let (account, totals, bills, mut entries) = match found {
        Ok(found) => found,
        Err(err) => return internal(&visitor, "billing", &err),
    };
    let autopay =
        match super::autopay::panel(&state, &visitor, user_id, product, account.as_ref(), false)
            .await
        {
            Ok(autopay) => autopay,
            Err(err) => return internal(&visitor, "billing", &err),
        };
    let t = visitor.t();
    let lang = visitor.lang();
    let currency = account
        .as_ref()
        .map(|account| account.currency.clone())
        .or_else(|| {
            product
                .sale
                .as_ref()
                .and_then(|sale| sale.currency())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let balance = account.as_ref().map(|account| Balance {
        balance: money(account.balance, &account.currency),
        currency: account.currency.clone(),
        mode: if account.postpaid {
            t.billing_postpaid
        } else {
            t.billing_prepaid
        },
        cap: account
            .cap
            .filter(|_| account.postpaid)
            .map(|cap| fill(t.billing_cap, &[&money(cap, &account.currency)])),
        limited: account.limited.map(|(_, limit)| limit_text(t, limit)),
        low: account.low_since.is_some() && !account.postpaid,
    });
    let top_up = (product.credits_plans().next().is_some()
        && !account.as_ref().is_some_and(|account| account.postpaid))
    .then(|| {
        format!(
            "{}/purchase/{}?currency={currency}",
            super::ACCOUNT,
            product.slug
        )
    });
    let usage = Meter::ALL
        .into_iter()
        .filter(|meter| product.meter(*meter).is_some())
        .map(|meter| {
            let total = totals.iter().find(|total| total.meter == meter);
            UsageRow {
                meter: meter_name(t, meter),
                used: usage_text(t, meter, total.map_or(0, |total| total.used)),
                included: included_text(t, product, meter),
                charged: money(total.map_or(0, |total| total.amount), &currency),
                price: price_text(t, product, meter, &currency),
            }
        })
        .collect();
    let older = (entries.len() > usize::try_from(ENTRIES).unwrap_or(usize::MAX))
        .then(|| {
            entries.truncate(usize::try_from(ENTRIES).unwrap_or(usize::MAX));
            entries.last().map(|entry| {
                format!(
                    "{}/billing?product={slug}&before={}",
                    super::ACCOUNT,
                    entry.id
                )
            })
        })
        .flatten();
    let products: Vec<ProductLink> = state
        .products
        .metered()
        .map(|each| ProductLink {
            name: each.name(lang == crate::i18n::Lang::Zh).to_owned(),
            href: format!("{}/billing?product={}", super::ACCOUNT, each.slug),
            current: each.slug == slug,
        })
        .collect();
    let page = BillingPage {
        chrome: visitor.chrome(Nav::Account),
        frame: AccountFrame::new(
            &state,
            &visitor,
            Tab::Billing,
            super::autopay::notice_text(t, &query.done),
            super::autopay::error_text(t, &query.failed),
        ),
        products: if products.len() > 1 {
            products
        } else {
            Vec::new()
        },
        balance,
        top_up,
        usage,
        month: {
            let (year, month, ..) =
                crate::files::view::civil(month.0 + metering::offset_of(product));
            format!("{year:04}-{month:02}")
        },
        bills: bills
            .iter()
            .filter(|bill| bill.state != bills::State::Void)
            .map(|bill| BillRow {
                href: format!("{}/billing/bills/{}", super::ACCOUNT, bill.number),
                number: bill.number.clone(),
                month: bill_month(Some(product), bill),
                amount: money(bill.amount, &bill.currency),
                state: bill_state(t, bill.state),
                unpaid: bill.state.unpaid(),
                due: match (bill.state.unpaid(), bill.due_at) {
                    (true, Some(due)) => fill(t.bill_due, &[&when(lang, now, due).0]),
                    _ => String::new(),
                },
            })
            .collect(),
        entries: entries
            .iter()
            .map(|entry| {
                let (when, when_iso) = when(lang, now, entry.at);
                let sign = if entry.amount > 0 { "+" } else { "" };
                EntryRow {
                    when,
                    when_iso,
                    kind: entry_kind(t, entry.kind),
                    order: entry
                        .order_id
                        .map(|id| format!("{}/orders/{id}", super::ACCOUNT)),
                    note: entry.note.clone().unwrap_or_default(),
                    amount: format!("{sign}{}", money(entry.amount, &entry.currency)),
                    negative: entry.amount < 0,
                    balance: money(entry.balance, &entry.currency),
                }
            })
            .collect(),
        older,
        autopay,
    };
    web::render(StatusCode::OK, &page)
}

/// `GET /account/billing/bills/<number>`: one bill of the visitor's account.
pub async fn bill_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(number): Path<String>,
) -> Response {
    let visitor = match super::account_visitor(&state, &headers, &uri).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    render_bill(&state, &visitor, &headers, &number, None).await
}

/// The page of bill `number`, with `error` if paying it failed.
async fn render_bill(
    state: &AppState,
    visitor: &Visitor,
    headers: &HeaderMap,
    number: &str,
    error: Option<String>,
) -> Response {
    let found = async {
        let Some(bill) = own_bill(state, visitor, number).await? else {
            return Ok(None);
        };
        let lines = bills::lines(&state.db, bill.id).await?;
        Ok::<_, gono_server_core::Error>(Some((bill, lines)))
    }
    .await;
    let (bill, lines) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return not_found(visitor),
        Err(err) => return internal(visitor, "bill", &err),
    };
    let t = visitor.t();
    let lang = visitor.lang();
    let now = db::unix_now();
    let product = state.products.find(&bill.product);
    let mut facts = vec![
        (t.bill_number, bill.number.clone()),
        (t.bill_month, bill_month(product, &bill)),
        (t.order_status, bill_state(t, bill.state).to_owned()),
        (t.order_amount, money(bill.amount, &bill.currency)),
    ];
    if state.products.metered().nth(1).is_some() {
        facts.insert(
            1,
            (
                t.device_product,
                state
                    .products
                    .name(&bill.product, lang == crate::i18n::Lang::Zh),
            ),
        );
    }
    if bill.forgiven > 0 {
        facts.push((t.bill_forgiven, money(bill.forgiven, &bill.currency)));
    }
    if let Some(collection) = super::autopay::collection_text(state, t, bill.id).await {
        facts.push((t.autopay_title, collection.to_owned()));
    }
    for (label, at) in [
        (t.bill_issued_at, bill.issued_at),
        (t.bill_due_at, bill.due_at),
        (t.bill_paid_at, bill.paid_at),
    ] {
        if let Some(at) = at {
            facts.push((label, when(lang, now, at).0));
        }
    }
    let lines = lines
        .iter()
        .map(|line| UsageRow {
            meter: meter_name(t, line.meter),
            used: usage_text(t, line.meter, line.used),
            included: if line.included > 0 {
                usage_text(t, line.meter, line.included)
            } else {
                String::new()
            },
            charged: money(line.amount, &bill.currency),
            price: String::new(),
        })
        .collect();
    let mut page = BillPage {
        chrome: visitor.chrome(Nav::Account),
        frame: AccountFrame::new(state, visitor, Tab::Billing, None, None),
        title: fill(t.bill_title, &[&bill.number]),
        facts,
        lines,
        pay: None,
        choices: Vec::new(),
        pay_label: String::new(),
        closed: None,
        error,
    };
    if bill.state.unpaid()
        && !super::autopay::collecting(state, bill.id).await
        && let Some(sale) = product.and_then(|product| product.sale.as_ref())
    {
        let offers = Engine::of(state)
            .offers(sale, &bill.currency, payments::client_of(headers), lang)
            .await;
        if offers.is_empty() {
            page.closed = Some(if super::purchase::in_wechat(headers) {
                t.buy_in_wechat
            } else {
                t.buy_not_open
            });
        } else {
            page.choices = super::checkout::choices(&offers);
            page.pay = Some(format!(
                "{}/billing/bills/{}/pay",
                super::ACCOUNT,
                bill.number
            ));
            page.pay_label = fill(t.pay_button, &[&money(bill.amount, &bill.currency)]);
        }
    }
    web::render(StatusCode::OK, &page)
}

/// `POST /account/billing/bills/<number>/pay`: places the order that pays the bill and starts
/// paying it, as the checkout of a plan does.
pub async fn pay(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(number): Path<String>,
    Form(form): Form<PayForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let bill = match own_bill(&state, &visitor, &number).await {
        Ok(Some(bill)) => bill,
        Ok(None) => return not_found(&visitor),
        Err(err) => return internal(&visitor, "pay a bill", &err),
    };
    // Not while automatic payment charges it, which would pay it twice.
    let payable = bill.state.unpaid() && !super::autopay::collecting(&state, bill.id).await;
    let (Some(product), true) = (state.products.find(&bill.product), payable) else {
        return web::see_other(
            &format!("{}/billing/bills/{}", super::ACCOUNT, bill.number),
            &[],
        );
    };
    let t = visitor.t();
    let Some(pay) = Pay::parse(&form.pay) else {
        return render_bill(
            &state,
            &visitor,
            &headers,
            &number,
            Some(t.pay_err_method.to_owned()),
        )
        .await;
    };
    // The bill's account buys: the visitor's own, or the organization's it pays for.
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
        client: payments::client_of(&headers),
        ip: client_ip(peer.ip(), &headers, &state.trusted_proxies),
        openid: None,
        lang: visitor.lang(),
    };
    match Engine::of(&state).pay_bill(&bill.number, &purchase).await {
        Ok(Ok(Checkout::Pay { order, action })) => match action {
            Action::Redirect(url) => super::checkout::go(&state, &visitor, &order, url),
            Action::Qr(_) | Action::ClientCall(_) => {
                web::see_other(&format!("{}/orders/{}", super::ACCOUNT, order.id), &[])
            }
        },
        Ok(Ok(Checkout::Free(order))) => web::see_other(
            &format!("{}/orders/{}?done=paid", super::ACCOUNT, order.id),
            &[],
        ),
        Ok(Err(err)) => {
            render_bill(
                &state,
                &visitor,
                &headers,
                &number,
                Some(checkout_error(t, &err)),
            )
            .await
        }
        Err(err) => internal(&visitor, "pay a bill", &err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;

    #[test]
    fn usage_reads_in_its_unit() {
        let t = Lang::En.t();
        assert_eq!(usage_text(t, Meter::RelayBytes, 1_500_000_000), "1.5 GB");
        assert_eq!(
            usage_text(t, Meter::StorageGbDays, 2 * 24 * 1_000_000_000),
            "2.00 GB-days"
        );
        assert_eq!(usage_text(t, Meter::Requests, 12), "12 requests");
    }
}
