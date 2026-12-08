//! Metered usage in the admin UI ([`gono_server_core::credits`], [`gono_server_core::bills`],
//! [`gono_server_core::metering`]), while the server meters usage.
//!
//! The user page shows, for each product with meters (each is paid for on its own, D45), the
//! account's billing account (its currency, credits, postpaid terms and whether the product's
//! metered services are at their free tier), its usage this month by meter and in the last
//! hours, its bills and the latest entries of its ledger, with forms that:
//!
//! - set its currency, which opens a billing account (`credits.currency`);
//! - add credits to it or take them (`credits.adjusted`), with a note the account sees;
//! - let it pay afterwards on monthly bills, with a cap a month (`credits.postpaid`).
//!
//! The forms name the product (`product`, the first with meters when empty). Each change is
//! audited with [`Actor::Admin`], the admin's username and address.

use std::net::SocketAddr;

use axum::{
    Form,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    bills, credits,
    metering::{self, Meter},
    products::Product,
    sales,
};
use serde::Deserialize;

use super::{admin, find_user, form_session, internal_error, pages, see_other, user_error};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::account::{
        billing::{
            bill_month, bill_state, entry_kind, limit_text, meter_name, metered_product, usage_text,
        },
        purchase::money,
    },
    i18n::{Text, fill},
};

/// How many ledger entries the page lists.
const ENTRIES: i64 = 20;

/// How many bills the page lists.
const BILLS: i64 = 12;

/// How many rows of hourly usage the page lists.
const HOURS: i64 = 48;

/// What the user page shows of the metered usage of one product.
#[derive(Debug, Clone)]
pub struct BillingPanel {
    /// The product's slug, which the forms send.
    pub slug: String,
    /// The product's name, when several products have meters.
    pub name: Option<String>,
    /// The panel's id on the page: `billing`, or `billing-<slug>` past the first product.
    pub anchor: String,
    /// None until a top-up or an admin opens a billing account.
    pub account: Option<AccountView>,
    /// The currencies the product sells in, for the currency form.
    pub currencies: Vec<(String, bool)>,
    /// This month, by meter: name, used, charged.
    pub month: Vec<(&'static str, String, String)>,
    /// The last hours, latest first: hour, meter, counted, charged so far.
    pub hours: Vec<(String, &'static str, String, String)>,
    pub bills: Vec<BillView>,
    pub entries: Vec<EntryView>,
}

/// The billing account.
#[derive(Debug, Clone)]
pub struct AccountView {
    pub currency: String,
    pub balance: String,
    pub postpaid: bool,
    /// The cap a month, as the form shows it: "500.00", or empty.
    pub cap: String,
    /// Why its metered services are at their free tier, if they are.
    pub limited: Option<String>,
    /// Its credits run low.
    pub low: bool,
}

/// One bill.
#[derive(Debug, Clone)]
pub struct BillView {
    pub number: String,
    pub month: String,
    pub amount: String,
    pub state: &'static str,
    pub unpaid: bool,
    /// Its order's page, once paid.
    pub order: Option<String>,
}

/// One entry of the ledger.
#[derive(Debug, Clone)]
pub struct EntryView {
    pub when: String,
    pub kind: &'static str,
    pub note: String,
    pub amount: String,
    pub balance: String,
}

/// The panel's id of `product` on the page: the first product with meters has `billing`.
fn anchor(state: &AppState, product: &Product) -> String {
    if state
        .products
        .metered()
        .next()
        .is_some_and(|first| first.slug == product.slug)
    {
        "billing".to_owned()
    } else {
        format!("billing-{}", product.slug)
    }
}

/// The panels of account `user` at `now`, one per product with meters; none while the server
/// meters nothing.
pub(super) async fn panels(
    state: &AppState,
    t: &Text,
    chinese: bool,
    orders_url: &str,
    user: i64,
    now: i64,
) -> gono_server_core::Result<Vec<BillingPanel>> {
    let several = state.products.metered().nth(1).is_some();
    let mut panels = Vec::new();
    for product in state.products.metered() {
        let mut panel = panel(state, t, orders_url, product, user, now).await?;
        if several {
            panel.name = Some(product.name(chinese).to_owned());
        }
        panels.push(panel);
    }
    Ok(panels)
}

/// The panel of `product` of account `user` at `now`.
async fn panel(
    state: &AppState,
    t: &Text,
    orders_url: &str,
    product: &Product,
    user: i64,
    now: i64,
) -> gono_server_core::Result<BillingPanel> {
    let slug = product.slug.as_str();
    let account = credits::get(&state.db, user, slug).await?;
    let month = metering::month_of(now, metering::offset_of(product));
    let totals = metering::totals(&state.db, user, slug, month.0, month.1).await?;
    let hourly = metering::hourly(&state.db, user, now - 7 * 86_400, HOURS).await?;
    let hourly: Vec<_> = hourly
        .into_iter()
        .filter(|row| row.product == slug)
        .collect();
    let bills = bills::of_user(&state.db, user, Some(slug), BILLS).await?;
    let entries = credits::entries(&state.db, user, slug, None, ENTRIES).await?;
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
    Ok(BillingPanel {
        slug: slug.to_owned(),
        name: None,
        anchor: anchor(state, product),
        currencies: product
            .sale
            .as_ref()
            .map(|sale| {
                sale.currencies()
                    .map(|code| (code.to_owned(), code == currency))
                    .collect()
            })
            .unwrap_or_default(),
        account: account.map(|account| AccountView {
            balance: money(account.balance, &account.currency),
            postpaid: account.postpaid,
            cap: account.cap.map(sales::decimal).unwrap_or_default(),
            limited: account.limited.map(|(since, limit)| {
                fill(
                    t.a_billing_limited,
                    &[limit_text(t, limit), &pages::time(since)],
                )
            }),
            low: account.low_since.is_some() && !account.postpaid,
            currency: account.currency,
        }),
        month: Meter::ALL
            .into_iter()
            .filter(|meter| product.meter(*meter).is_some())
            .map(|meter| {
                let total = totals.iter().find(|total| total.meter == meter);
                (
                    meter_name(t, meter),
                    usage_text(t, meter, total.map_or(0, |total| total.used)),
                    money(total.map_or(0, |total| total.amount), &currency),
                )
            })
            .collect(),
        hours: hourly
            .iter()
            .map(|row| {
                (
                    pages::time(row.hour),
                    meter_name(t, row.meter),
                    usage_text(t, row.meter, row.amount),
                    usage_text(t, row.meter, row.charged),
                )
            })
            .collect(),
        bills: bills
            .iter()
            .map(|bill| BillView {
                number: bill.number.clone(),
                month: bill_month(Some(product), bill),
                amount: money(bill.amount, &bill.currency),
                state: bill_state(t, bill.state),
                unpaid: bill.state.unpaid(),
                order: bill
                    .order_id
                    .filter(|_| bill.state == bills::State::Paid)
                    .map(|id| format!("{orders_url}/{id}")),
            })
            .collect(),
        entries: entries
            .iter()
            .map(|entry| EntryView {
                when: pages::time(entry.at),
                kind: entry_kind(t, entry.kind),
                note: entry.note.clone().unwrap_or_default(),
                amount: money(entry.amount, &entry.currency),
                balance: money(entry.balance, &entry.currency),
            })
            .collect(),
    })
}

/// An amount typed into a form: "12.50" or "-3", in minor units.
fn parse_amount(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest.trim()),
        None => (false, text.strip_prefix('+').unwrap_or(text).trim()),
    };
    let amount = sales::parse_price(digits).ok()?;
    Some(if negative { -amount } else { amount })
}

/// What a refused change says.
fn refused(t: &Text, refused: &credits::Refused) -> String {
    match refused {
        credits::Refused::NoAccount => t.a_billing_no_account,
        credits::Refused::InUse => t.a_billing_in_use,
        credits::Refused::Amount => t.a_billing_amount,
        credits::Refused::Note => t.a_billing_note_long,
    }
    .to_owned()
}

/// The forms of the panel.
#[derive(Deserialize)]
pub(super) struct BillingForm {
    #[serde(default)]
    csrf: String,
    /// The product with meters; the first when empty.
    #[serde(default)]
    product: String,
    /// The currency form.
    #[serde(default)]
    currency: String,
    /// The adjustment form: "12.50" or "-3".
    #[serde(default)]
    amount: String,
    #[serde(default)]
    note: String,
    /// The postpaid form: `on` when ticked.
    #[serde(default)]
    postpaid: String,
    /// "500.00", or empty for no cap.
    #[serde(default)]
    cap: String,
}

/// Which form was sent.
#[derive(Debug, Clone, Copy)]
enum Change {
    Currency,
    Adjust,
    Postpaid,
}

/// `POST <admin>/users/<name>/billing/currency`.
pub(super) async fn set_currency(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    name: Path<String>,
    form: Form<BillingForm>,
) -> Response {
    change(state, peer, headers, name, form, Change::Currency).await
}

/// `POST <admin>/users/<name>/billing/adjust`.
pub(super) async fn adjust(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    name: Path<String>,
    form: Form<BillingForm>,
) -> Response {
    change(state, peer, headers, name, form, Change::Adjust).await
}

/// `POST <admin>/users/<name>/billing/postpaid`.
pub(super) async fn set_postpaid(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    name: Path<String>,
    form: Form<BillingForm>,
) -> Response {
    change(state, peer, headers, name, form, Change::Postpaid).await
}

async fn change(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(form): Form<BillingForm>,
    change: Change,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match form_session(&state, &admin, &headers, &form.csrf).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let user = match find_user(&state, &admin, &session, &name).await {
        Ok(user) => user,
        Err(halt) => return *halt,
    };
    let t = session.chrome.t;
    let fail = |error: String| {
        user_error(
            &state,
            &admin,
            &session,
            &user,
            StatusCode::UNPROCESSABLE_ENTITY,
            error,
        )
    };
    let Some(product) = metered_product(&state.products, Some(&form.product)) else {
        return fail(t.a_billing_off.to_owned()).await;
    };
    let slug = product.slug.as_str();
    let by = credits::By {
        actor: Actor::Admin,
        client_ip: Some(client_ip(peer.ip(), &headers, &state.trusted_proxies)),
        admin: Some(session.user.username.as_str()),
    };
    let now = pages::now();
    let done = match change {
        Change::Currency => {
            let sold = product
                .sale
                .as_ref()
                .is_some_and(|sale| sale.currencies().any(|code| code == form.currency));
            if !sold {
                return fail(t.a_billing_currency_unknown.to_owned()).await;
            }
            credits::set_currency(&state.db, user.id, slug, &form.currency, by, now)
                .await
                .map(|done| done.map(|_| ()))
        }
        Change::Adjust => {
            let Some(amount) = parse_amount(&form.amount) else {
                return fail(t.a_billing_amount.to_owned()).await;
            };
            credits::adjust(&state.db, user.id, slug, amount, Some(&form.note), by, now)
                .await
                .map(|done| done.map(|_| ()))
        }
        Change::Postpaid => {
            let cap = match form.cap.trim() {
                "" => None,
                text => match sales::parse_price(text) {
                    Ok(cap) => Some(cap),
                    Err(_) => return fail(t.a_billing_amount.to_owned()).await,
                },
            };
            credits::set_postpaid(
                &state.db,
                user.id,
                slug,
                form.postpaid == "on",
                cap,
                by,
                now,
            )
            .await
            .map(|done| done.map(|_| ()))
        }
    };
    match done {
        Ok(Ok(())) => {}
        Ok(Err(why)) => return fail(refused(t, &why)).await,
        Err(err) => return internal_error(&session.chrome, &err),
    }
    tracing::info!(
        by = %session.user.username,
        user = %user.username,
        product = slug,
        change = ?change,
        "admin changed the billing account of an account"
    );
    // The limits of its metered services may have changed: remote access looks again.
    if let Some(connect) = &state.connect {
        connect.poke();
    }
    see_other(&format!(
        "{}?done=billing#{}",
        admin.user_url(user.username.as_str()),
        anchor(&state, product)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_take_a_sign() {
        assert_eq!(parse_amount("12.50"), Some(1250));
        assert_eq!(parse_amount("-3"), Some(-300));
        assert_eq!(parse_amount(" +0.05 "), Some(5));
        assert_eq!(parse_amount("0"), None);
        assert_eq!(parse_amount("abc"), None);
    }
}
