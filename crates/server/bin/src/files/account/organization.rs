//! The organization tab (`/account/organization`, `gono_server_core::organizations`): the
//! organization the account belongs to. A member sees its name, its payer and the seats the
//! member holds, and may leave; an account in no organization joins one with an invitation's
//! code (the invitation's link opens the tab with the code filled in). Every account with a seat
//! history sees it, also of organizations it left; the payer sees the organization's. The payer
//! manages it:
//!
//! | Request | Page or action |
//! |---|---|
//! | `GET /account/organization` | The tab ([`page`]); `?code=` fills in the code to join with. |
//! | `POST /account/organization/join` | Accept an invitation ([`join`]). |
//! | `POST /account/organization/leave` | A member leaves ([`leave`]). |
//! | `POST /account/organization/name` | The payer renames it ([`rename`]). |
//! | `POST /account/organization/invitations` | The payer makes an invitation ([`invite`]). |
//! | `POST /account/organization/invitations/<id>/withdraw` | The payer withdraws one ([`withdraw`]). |
//! | `POST /account/organization/members/<user id>/remove` | The payer removes a member ([`remove`]). |
//! | `POST /account/organization/payer` | The payer hands the organization to another member ([`hand_over`]). |
//! | `POST /account/organization/seats` | The payer assigns a seat of a product to a member ([`assign`]). |
//! | `POST /account/organization/seats/remove` | The payer takes it back ([`unassign`]). |
//! | `POST /account/organization/dissolve` | The payer dissolves it ([`dissolve`]). |
//!
//! The payer also buys for the organization here: each product sold to organizations lists its
//! plans, upgrades and add-on seats at the organization's prices, which lead to the checkout
//! with `org=1` ([`super::checkout`]); the orders and bills of the organization are listed with
//! links to their pages, where the payer pays them. Every change is audited (`organization.*`).
//! A form answers `303` back to the tab with `?done=<what>` or `?failed=<refusal>`.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Form,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    bills, credits, db,
    entitlements::Entitlement,
    mandates::{self, Pays, State as MandateState},
    organizations::{self, Membership, Organization, Refusal, SeatEnd, SeatPeriod},
    products::Product,
    quotes::{self, Ask, Kind},
    trials,
};
use serde::Deserialize;

use super::{
    AccountFrame, Tab,
    billing::{Balance, BillRow, bill_month, bill_state, limit_text},
    checkout::Item,
    orders::OrderRow,
    products::plan_name_of,
    purchase::money,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::{Visitor, internal, not_found, view::encode_query, view::when},
    i18n::{Lang, Text, fill},
    payments::Engine,
    web::{self, Chrome, Nav, page},
};

/// Where the tab lives.
pub const PATH: &str = "/account/organization";

/// How many bills and orders of the organization the tab lists.
const LISTED: i64 = 24;

/// One member in the payer's list.
#[derive(Debug, Clone)]
pub struct MemberRow {
    pub user_id: i64,
    pub username: String,
    pub display_name: String,
    pub joined: String,
    pub payer: bool,
    /// The products of its seats: "Team, Pro".
    pub seats: String,
}

/// One invitation waiting to be accepted.
#[derive(Debug, Clone)]
pub struct InvitationRow {
    pub id: i64,
    /// "ABCD-EFGH-JKMN".
    pub code: String,
    /// The link that opens the tab with the code.
    pub link: String,
    /// "Expires …", or "Expired …".
    pub expires: String,
    pub expired: bool,
}

/// One assigned seat.
#[derive(Debug, Clone)]
pub struct SeatRow {
    pub user_id: i64,
    pub username: String,
    pub since: String,
}

/// One period of a seat in the seat history.
#[derive(Debug, Clone)]
pub struct HistoryRow {
    /// The member.
    pub username: String,
    /// The organization's name.
    pub org: String,
    /// The product's name and the tier: "Team · business".
    pub product: String,
    pub from: String,
    /// When it ended, or "Held now".
    pub until: String,
    /// Why it ended; empty while it runs.
    pub why: &'static str,
}

impl HistoryRow {
    /// `period` as a row, its times written by `time`.
    pub fn of(
        state: &AppState,
        lang: Lang,
        period: &SeatPeriod,
        time: impl Fn(i64) -> String,
    ) -> Self {
        let t = lang.t();
        let (until, why) = match period.ended {
            Some((at, end)) => (time(at), seat_end_text(t, end)),
            None => (t.org_history_running.to_owned(), ""),
        };
        HistoryRow {
            username: period.username.clone(),
            org: period.org_name.clone(),
            product: format!(
                "{} · {}",
                product_name(state, lang, &period.product),
                period.tier
            ),
            from: time(period.started_at),
            until,
            why,
        }
    }
}

/// Why a seat ended, in words.
pub fn seat_end_text(t: &Text, end: SeatEnd) -> &'static str {
    match end {
        SeatEnd::TakenBack => t.org_end_taken_back,
        SeatEnd::Left => t.org_end_left,
        SeatEnd::Removed => t.org_end_removed,
        SeatEnd::Reduced => t.org_end_reduced,
        SeatEnd::Lapsed => t.org_end_lapsed,
        SeatEnd::Dissolved => t.org_end_dissolved,
    }
}

/// A way to buy for the organization.
#[derive(Debug, Clone)]
pub struct BuyLink {
    pub href: String,
    pub label: String,
    pub price: String,
}

/// One product the organization may hold.
#[derive(Debug, Clone)]
pub struct ProductBlock {
    pub slug: String,
    pub name: String,
    /// "Team, monthly, paid until …", "Lapsed …" or "No subscription".
    pub plan: String,
    pub active: bool,
    /// "2 of 5 seats assigned".
    pub seats: String,
    pub assigned: Vec<SeatRow>,
    /// The members without a seat of it, while a seat is free.
    pub candidates: Vec<(i64, String)>,
    pub buy: Vec<BuyLink>,
    /// Add-on seats are sold now: the checkout, its plan and currency.
    pub add_seats: Option<(String, String, String)>,
    /// The organization's auto-renewal of the product (D43).
    pub renewal: Option<super::purchase::RenewPanel>,
    /// The trial that needs auto-renewal, while the organization may have it (D43).
    pub trial: Option<BuyLink>,
    /// The free trial without auto-renewal, while the organization may have it: its plan and
    /// what the button says.
    pub free_trial: Option<(String, String)>,
}

/// What the payer sees.
#[derive(Debug, Clone)]
pub struct PayerView {
    pub members: Vec<MemberRow>,
    pub invitations: Vec<InvitationRow>,
    pub products: Vec<ProductBlock>,
    /// The organization's billing accounts, one per product with meters: the product's name
    /// (empty while one product has meters) and its terms.
    pub balances: Vec<(String, Balance)>,
    pub bills: Vec<BillRow>,
    /// Automatic payment of the organization's bills (D42), one panel per product with meters
    /// that offers it (D45).
    pub autopays: Vec<super::autopay::AutopayPanel>,
    pub orders: Vec<OrderRow>,
    /// The organization's seat history, latest first.
    pub history: Vec<HistoryRow>,
}

/// The organization the visitor belongs to.
#[derive(Debug, Clone)]
pub struct OrgView {
    pub name: String,
    /// The visitor pays for it.
    pub payer: bool,
    /// "Alice (alice)".
    pub payer_name: String,
    pub joined: String,
    /// The visitor's seats: product names.
    pub seats: Vec<String>,
    pub manage: Option<PayerView>,
}

/// `account/organization.html`.
#[derive(Template)]
#[template(path = "account/organization.html")]
struct OrganizationPage {
    chrome: Chrome,
    frame: AccountFrame,
    /// The code to join with, from an invitation's link.
    code: String,
    org: Option<OrgView>,
    /// The seats organizations gave the visitor, latest first.
    history: Vec<HistoryRow>,
}

page!(OrganizationPage);

/// The query of the tab.
#[derive(Debug, Default, Deserialize)]
pub struct OrgQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    done: String,
    #[serde(default)]
    failed: String,
    /// The organization's auto-renewal to ask its channel about: where channels send the payer
    /// back to after signing for a trial.
    #[serde(default)]
    renewal: String,
}

/// A form with only its token.
#[derive(Debug, Deserialize)]
pub struct TokenForm {
    #[serde(default)]
    csrf: String,
}

/// The form that joins.
#[derive(Debug, Deserialize)]
pub struct JoinForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    code: String,
}

/// The form that renames.
#[derive(Debug, Deserialize)]
pub struct NameForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    name: String,
}

/// The forms that name a member: handing over, assigning and taking back a seat.
#[derive(Debug, Deserialize)]
pub struct MemberForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    product: String,
    /// The box that confirms handing over or dissolving.
    #[serde(default)]
    confirm: String,
}

/// Whether the tab is listed: a product is sold to organizations, or the server meters usage,
/// which organizations may be billed for.
pub fn offered(state: &AppState) -> bool {
    organizations::offered(&state.products).next().is_some()
        || state.products.metered().next().is_some()
}

/// What a refusal says.
fn refusal_text(t: &Text, failed: &str) -> Option<&'static str> {
    Some(match failed {
        "in_organization" => t.org_err_in_organization,
        "not_member" => t.org_err_not_member,
        "payer" => t.org_err_payer,
        "unknown_code" => t.org_err_unknown_code,
        "expired" => t.org_err_expired,
        "used" => t.org_err_used,
        "too_many_invitations" => t.org_err_too_many,
        "not_for_organizations" => t.org_err_not_for_organizations,
        "not_held" => t.org_err_not_held,
        "no_seat" => t.org_err_no_seat,
        "assigned" => t.org_err_assigned,
        "unpaid_bill" => t.org_err_unpaid_bill,
        "holder" | "name" => t.org_err_name,
        "confirm" => t.org_err_confirm,
        "not_payer" => t.org_err_not_payer,
        "trial-used" => t.err_trial_used,
        _ => return None,
    })
}

/// What a notice says.
fn notice_text(t: &Text, done: &str) -> Option<&'static str> {
    Some(match done {
        "joined" => t.org_done_joined,
        "left" => t.org_done_left,
        "renamed" => t.org_done_renamed,
        "invited" => t.org_done_invited,
        "withdrawn" => t.org_done_withdrawn,
        "removed" => t.org_done_removed,
        "handed-over" => t.org_done_handed_over,
        "assigned" => t.org_done_assigned,
        "unassigned" => t.org_done_unassigned,
        "dissolved" => t.org_done_dissolved,
        "trial-started" => t.notice_trial_started,
        "renew-cancelled" => t.notice_renew_cancelled,
        "renew-accepted" => t.notice_renew_accepted,
        "renew-signed" => t.notice_renew_signed,
        "renew-waiting" => t.notice_renew_waiting,
        _ => return None,
    })
}

fn done(what: &str) -> Response {
    web::see_other(&format!("{PATH}?done={what}"), &[])
}

fn failed(refusal: Refusal) -> Response {
    failed_with(refusal.as_str())
}

fn failed_with(code: &str) -> Response {
    web::see_other(&format!("{PATH}?failed={code}"), &[])
}

/// `GET /account/organization`: the tab.
pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Query(query): Query<OrgQuery>,
) -> Response {
    let visitor = match super::account_visitor(&state, &headers, &uri).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let t = visitor.t();
    let mut done = query.done.clone();
    if let Ok(id) = query.renewal.parse::<i64>() {
        match check_renewal(&state, &visitor, id).await {
            Ok(Some(checked)) => done = checked.to_owned(),
            Ok(None) => {}
            Err(err) => return internal(&visitor, "organization", &err),
        }
    }
    let notice = notice_text(t, &done)
        .map(str::to_owned)
        .or_else(|| super::autopay::notice_text(t, &done));
    let error = refusal_text(t, &query.failed)
        .map(str::to_owned)
        .or_else(|| super::autopay::error_text(t, &query.failed));
    let now = db::unix_now();
    let org = match view(&state, &visitor, now).await {
        Ok(org) => org,
        Err(err) => return internal(&visitor, "organization", &err),
    };
    let lang = visitor.lang();
    let history =
        match organizations::seat_history_of(&state.db, visitor.user.user_id, LISTED).await {
            Ok(periods) => periods
                .iter()
                .map(|period| HistoryRow::of(&state, lang, period, |at| when(lang, now, at).0))
                .collect(),
            Err(err) => return internal(&visitor, "organization", &err),
        };
    let page = OrganizationPage {
        chrome: visitor.chrome(Nav::Account),
        frame: AccountFrame::new(&state, &visitor, Tab::Organization, notice, error),
        code: query
            .code
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(20)
            .collect(),
        org,
        history,
    };
    web::render(StatusCode::OK, &page)
}

/// Asks the channel of the auto-renewal `id` of the organization the visitor pays for whether
/// it was signed: the notice's code, or `None` when it is not one of its.
async fn check_renewal(
    state: &AppState,
    visitor: &Visitor,
    id: i64,
) -> gono_server_core::Result<Option<&'static str>> {
    let Some(organization) = organizations::paid_by(&state.db, visitor.user.user_id).await? else {
        return Ok(None);
    };
    let Some(mandate) = mandates::get(&state.db, id)
        .await?
        .filter(|mandate| mandate.user_id == organization.holder_id && mandate.pays == Pays::Plan)
    else {
        return Ok(None);
    };
    Ok(
        match Engine::of(state).check_mandate(&mandate).await?.state {
            MandateState::Pending => Some("renew-waiting"),
            MandateState::Active | MandateState::AwaitingConsent => Some("renew-signed"),
            MandateState::Cancelled | MandateState::Ended => None,
        },
    )
}

/// The organization of the visitor, as the tab shows it.
async fn view(
    state: &AppState,
    visitor: &Visitor,
    now: i64,
) -> gono_server_core::Result<Option<OrgView>> {
    let lang = visitor.lang();
    let Some(Membership {
        organization,
        payer,
        joined_at,
    }) = organizations::of_user(&state.db, visitor.user.user_id).await?
    else {
        return Ok(None);
    };
    let members = organizations::members(&state.db, organization.id).await?;
    let payer_name = members
        .iter()
        .find(|member| member.user_id == organization.payer_id)
        .map(|member| format!("{} ({})", member.display_name, member.username))
        .unwrap_or_default();
    let seats = organizations::seats_of(&state.db, visitor.user.user_id)
        .await?
        .iter()
        .map(|seat| product_name(state, lang, &seat.product))
        .collect();
    let manage = match payer {
        true => Some(payer_view(state, visitor, &organization, members, now).await?),
        false => None,
    };
    Ok(Some(OrgView {
        name: organization.name,
        payer,
        payer_name,
        joined: when(lang, now, joined_at).0,
        seats,
        manage,
    }))
}

/// The name of `slug` for people, or the slug once the configuration lost it.
fn product_name(state: &AppState, lang: Lang, slug: &str) -> String {
    state.products.find(slug).map_or_else(
        || slug.to_owned(),
        |product| product.name(lang == Lang::Zh).to_owned(),
    )
}

/// What the payer manages.
async fn payer_view(
    state: &AppState,
    visitor: &Visitor,
    organization: &Organization,
    members: Vec<organizations::Member>,
    now: i64,
) -> gono_server_core::Result<PayerView> {
    let t = visitor.t();
    let lang = visitor.lang();
    let assignments = organizations::assignments(&state.db, organization.id).await?;
    let holdings = organizations::holdings(&state.db, &state.products, organization, now).await?;
    let engine = Engine::of(state);
    let base = state.base_url.as_str().trim_end_matches('/');
    let invitations = organizations::invitations(&state.db, organization.id)
        .await?
        .into_iter()
        .map(|invitation| {
            let code = organizations::format_code(&invitation.code);
            let expired = !invitation.is_open(now);
            let at = when(lang, now, invitation.expires_at).0;
            InvitationRow {
                id: invitation.id,
                link: format!("{base}{PATH}?code={code}"),
                code,
                expires: fill(
                    if expired {
                        t.org_invitation_expired
                    } else {
                        t.org_invitation_expires
                    },
                    &[&at],
                ),
                expired,
            }
        })
        .collect();
    let mut products = Vec::new();
    for product in organizations::offered(&state.products) {
        let holding = holdings
            .iter()
            .find(|holding| holding.entitlement.product == product.slug);
        let assigned: Vec<SeatRow> = assignments
            .iter()
            .filter(|assignment| assignment.product == product.slug)
            .map(|assignment| SeatRow {
                user_id: assignment.user_id,
                username: assignment.username.clone(),
                since: when(lang, now, assignment.assigned_at).0,
            })
            .collect();
        let entitlement = holding.map(|holding| &holding.entitlement);
        let active = entitlement.is_some_and(|entitlement| entitlement.is_active(now, 0));
        let total = entitlement.map_or(0, |entitlement| entitlement.seats);
        let candidates = match active && (assigned.len() as i64) < total {
            true => members
                .iter()
                .filter(|member| !assigned.iter().any(|seat| seat.user_id == member.user_id))
                .map(|member| (member.user_id, member.username.clone()))
                .collect(),
            false => Vec::new(),
        };
        let (buy, add_seats) = buy_links(
            state,
            t,
            lang,
            product,
            organization.holder_id,
            entitlement,
            now,
        )
        .await?;
        let renewal = match mandates::live(&state.db, organization.holder_id, &product.slug).await?
        {
            Some(mandate) => {
                let paid_until = mandates::paid_until(
                    &state.db,
                    &state.products,
                    organization.holder_id,
                    &product.slug,
                    now,
                )
                .await?;
                let mut panel = super::purchase::renew_panel(
                    &engine, t, lang, product, &mandate, paid_until, now,
                )
                .await;
                panel.check = panel
                    .check
                    .map(|_| format!("{PATH}?renewal={}", mandate.id));
                Some(panel)
            }
            None => None,
        };
        let trial = match renewal {
            Some(_) => None,
            None => trial_link(state, t, lang, product, organization.holder_id, now).await?,
        };
        let free_trial = match trials::offered(product).next() {
            Some(plan)
                if entitlement.is_none()
                    && trials::may_try(&state.db, product, organization.holder_id).await?
                    && trials::used(&state.db, organization.holder_id, &product.slug)
                        .await?
                        .is_none() =>
            {
                Some((
                    plan.id.clone(),
                    fill(
                        t.org_free_trial,
                        &[&super::products::plan_name(t, lang, plan)],
                    ),
                ))
            }
            _ => None,
        };
        products.push(ProductBlock {
            slug: product.slug.clone(),
            name: product.name(lang == Lang::Zh).to_owned(),
            plan: plan_text(state, t, lang, entitlement, now),
            active,
            seats: fill(
                t.org_seats_assigned,
                &[&assigned.len().to_string(), &total.to_string()],
            ),
            assigned,
            candidates,
            buy,
            add_seats,
            renewal,
            trial,
            free_trial,
        });
    }
    // Automatic payment of the bills of each product with meters the organization is
    // postpaid for (D42, D45).
    let mut autopays = Vec::new();
    for product in state.products.metered() {
        let account = credits::get(&state.db, organization.holder_id, &product.slug).await?;
        if let Some(panel) = super::autopay::panel(
            state,
            visitor,
            organization.holder_id,
            product,
            account.as_ref(),
            true,
        )
        .await?
        {
            autopays.push(panel);
        }
    }
    let several = state.products.metered().nth(1).is_some();
    let named = |product: &str| {
        if several {
            state.products.name(product, lang == Lang::Zh)
        } else {
            String::new()
        }
    };
    let balances = credits::of_user(&state.db, organization.holder_id)
        .await?
        .iter()
        .map(|account| {
            let balance = Balance {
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
                low: false,
            };
            (named(&account.product), balance)
        })
        .collect();
    let bills = bills::of_user(&state.db, organization.holder_id, None, LISTED)
        .await?
        .iter()
        .filter(|bill| bill.state != bills::State::Void)
        .map(|bill| BillRow {
            href: format!("{}/billing/bills/{}", super::ACCOUNT, bill.number),
            number: bill.number.clone(),
            month: match named(&bill.product) {
                name if name.is_empty() => bill_month(state.products.find(&bill.product), bill),
                name => format!(
                    "{name} · {}",
                    bill_month(state.products.find(&bill.product), bill)
                ),
            },
            amount: money(bill.amount, &bill.currency),
            state: bill_state(t, bill.state),
            unpaid: bill.state.unpaid(),
            due: match (bill.state.unpaid(), bill.due_at) {
                (true, Some(due)) => fill(t.bill_due, &[&when(lang, now, due).0]),
                _ => String::new(),
            },
        })
        .collect();
    let orders = super::orders::rows_of(state, visitor, organization.holder_id, now)
        .await?
        .into_iter()
        .take(LISTED as usize)
        .collect();
    let history = organizations::seat_history(&state.db, organization.id, LISTED)
        .await?
        .iter()
        .map(|period| HistoryRow::of(state, lang, period, |at| when(lang, now, at).0))
        .collect();
    let seats_by_member = |user_id: i64| {
        assignments
            .iter()
            .filter(|assignment| assignment.user_id == user_id)
            .map(|assignment| product_name(state, lang, &assignment.product))
            .collect::<Vec<_>>()
            .join(", ")
    };
    Ok(PayerView {
        members: members
            .iter()
            .map(|member| MemberRow {
                user_id: member.user_id,
                username: member.username.clone(),
                display_name: member.display_name.clone(),
                joined: when(lang, now, member.joined_at).0,
                payer: member.user_id == organization.payer_id,
                seats: seats_by_member(member.user_id),
            })
            .collect(),
        invitations,
        products,
        balances,
        bills,
        autopays,
        orders,
        history,
    })
}

/// The trial of `product` that needs auto-renewal, while the organization (holder `holder_id`)
/// may still have it: once per organization and product (D43), through a channel that signs
/// mandates.
async fn trial_link(
    state: &AppState,
    t: &Text,
    lang: Lang,
    product: &Product,
    holder_id: i64,
    now: i64,
) -> gono_server_core::Result<Option<BuyLink>> {
    let Some(on_sale) = super::purchase::on_sale(state, &product.slug) else {
        return Ok(None);
    };
    let Some((trial, plan)) = trials::offered_with_mandate(product).next() else {
        return Ok(None);
    };
    if !trials::may_try(&state.db, product, holder_id).await?
        || trials::used(&state.db, holder_id, &product.slug)
            .await?
            .is_some()
        || Engine::of(state)
            .mandate_channels(on_sale.sale, on_sale.currency)
            .await
            .is_empty()
    {
        return Ok(None);
    }
    let Some(price) = mandates::renewal_price(
        &state.db,
        &state.products,
        holder_id,
        &product.slug,
        &plan.id,
        on_sale.currency,
        now,
    )
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(BuyLink {
        href: format!(
            "{}/purchase/{}/checkout?{}&trial={}&org=1",
            super::ACCOUNT,
            product.slug,
            Item::query(Kind::Plan, &plan.id, 1, on_sale.currency, ""),
            encode_query(&trial.id)
        ),
        label: fill(t.org_trial, &[&super::products::plan_name(t, lang, trial)]),
        price: fill(
            t.org_trial_then,
            &[
                &super::products::plan_name(t, lang, plan),
                &money(price, on_sale.currency),
            ],
        ),
    }))
}

/// The subscription of the organization in words.
fn plan_text(
    state: &AppState,
    t: &Text,
    lang: Lang,
    entitlement: Option<&Entitlement>,
    now: i64,
) -> String {
    match entitlement {
        Some(entitlement) if entitlement.perpetual => fill(
            t.prod_perpetual,
            &[&when(lang, now, entitlement.updates_end()).0],
        ),
        Some(entitlement) if entitlement.is_active(now, 0) => fill(
            t.product_paid_until,
            &[
                &plan_name_of(state, t, lang, &entitlement.product, &entitlement.plan),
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

/// What the organization may buy of `product` now: its plans and upgrades at its prices, and
/// add-on seats while its tier sells them.
async fn buy_links(
    state: &AppState,
    t: &Text,
    lang: Lang,
    product: &Product,
    holder_id: i64,
    entitlement: Option<&Entitlement>,
    now: i64,
) -> gono_server_core::Result<(Vec<BuyLink>, Option<(String, String, String)>)> {
    let Some(on_sale) = super::purchase::on_sale(state, &product.slug) else {
        return Ok((Vec::new(), None));
    };
    let currency = on_sale.currency;
    let checkout = format!("{}/purchase/{}/checkout", super::ACCOUNT, product.slug);
    let mut links = Vec::new();
    for plan in product
        .plans
        .iter()
        .filter(|plan| !plan.trial && !plan.credits)
    {
        for (kind, label) in [
            (Kind::Plan, t.org_buy_plan),
            (Kind::Upgrade, t.org_buy_upgrade),
        ] {
            let ask = Ask {
                product: &product.slug,
                kind,
                plan: &plan.id,
                quantity: 1,
                currency,
                coupon: None,
            };
            if let Ok(quote) =
                quotes::quote(&state.db, &state.products, Some(holder_id), &ask, now).await?
            {
                links.push(BuyLink {
                    href: format!(
                        "{checkout}?{}&org=1",
                        Item::query(kind, &plan.id, 1, currency, "")
                    ),
                    label: fill(
                        label,
                        &[&plan_name_of(state, t, lang, &product.slug, &plan.id)],
                    ),
                    price: money(quote.amount, &quote.currency),
                });
            }
        }
    }
    let seats = Ask {
        product: &product.slug,
        kind: Kind::Seats,
        plan: entitlement.map_or("", |entitlement| entitlement.plan.as_str()),
        quantity: 1,
        currency,
        coupon: None,
    };
    let add_seats =
        match quotes::quote(&state.db, &state.products, Some(holder_id), &seats, now).await? {
            Ok(quote) => Some((checkout, quote.plan, currency.to_owned())),
            Err(_) => None,
        };
    Ok((links, add_seats))
}

/// The organization the visitor pays for, or the answer that it pays for none.
async fn paying(state: &AppState, visitor: &Visitor) -> Result<Organization, Box<Response>> {
    match organizations::paid_by(&state.db, visitor.user.user_id).await {
        Ok(Some(organization)) => Ok(organization),
        Ok(None) => Err(Box::new(failed_with("not_payer"))),
        Err(err) => Err(Box::new(internal(visitor, "organization", &err))),
    }
}

/// The visitor's own request, for the audit log.
fn by(state: &AppState, peer: SocketAddr, headers: &HeaderMap) -> credits::By<'static> {
    organizations::by_account(
        Actor::User,
        Some(client_ip(peer.ip(), headers, &state.trusted_proxies)),
    )
}

/// `POST /account/organization/join`.
pub async fn join(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<JoinForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    match organizations::accept(
        &state.db,
        &form.code,
        visitor.user.user_id,
        &by(&state, peer, &headers),
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(_)) => done("joined"),
        Ok(Err(refusal)) => failed(refusal),
        Err(err) => internal(&visitor, "join an organization", &err),
    }
}

/// `POST /account/organization/leave`.
pub async fn leave(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<TokenForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let user_id = visitor.user.user_id;
    let left = async {
        let Some(membership) = organizations::of_user(&state.db, user_id).await? else {
            return Ok(Err(Refusal::NotMember));
        };
        organizations::leave(
            &state.db,
            membership.organization.id,
            user_id,
            &by(&state, peer, &headers),
            false,
            db::unix_now(),
        )
        .await
    }
    .await;
    match left {
        Ok(Ok(_)) => done("left"),
        Ok(Err(refusal)) => failed(refusal),
        Err(err) => internal(&visitor, "leave an organization", &err),
    }
}

/// `POST /account/organization/name`.
pub async fn rename(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<NameForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let organization = match paying(&state, &visitor).await {
        Ok(organization) => organization,
        Err(response) => return *response,
    };
    match organizations::rename(
        &state.db,
        organization.id,
        &form.name,
        &by(&state, peer, &headers),
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(_)) => done("renamed"),
        Ok(Err(refusal)) => failed(refusal),
        Err(err) => internal(&visitor, "rename an organization", &err),
    }
}

/// `POST /account/organization/invitations`.
pub async fn invite(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<TokenForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let organization = match paying(&state, &visitor).await {
        Ok(organization) => organization,
        Err(response) => return *response,
    };
    match organizations::invite(
        &state.db,
        organization.id,
        &by(&state, peer, &headers),
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(_)) => done("invited"),
        Ok(Err(refusal)) => failed(refusal),
        Err(err) => internal(&visitor, "invite to an organization", &err),
    }
}

/// `POST /account/organization/invitations/<id>/withdraw`.
pub async fn withdraw(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<String>,
    Form(form): Form<TokenForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let organization = match paying(&state, &visitor).await {
        Ok(organization) => organization,
        Err(response) => return *response,
    };
    let Ok(id) = id.parse::<i64>() else {
        return not_found(&visitor);
    };
    match organizations::withdraw(&state.db, organization.id, id).await {
        Ok(true) => done("withdrawn"),
        Ok(false) => not_found(&visitor),
        Err(err) => internal(&visitor, "withdraw an invitation", &err),
    }
}

/// `POST /account/organization/members/<user id>/remove`.
pub async fn remove(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Path(user_id): Path<String>,
    Form(form): Form<TokenForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let organization = match paying(&state, &visitor).await {
        Ok(organization) => organization,
        Err(response) => return *response,
    };
    let Ok(user_id) = user_id.parse::<i64>() else {
        return not_found(&visitor);
    };
    match organizations::leave(
        &state.db,
        organization.id,
        user_id,
        &by(&state, peer, &headers),
        true,
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(_)) => done("removed"),
        Ok(Err(refusal)) => failed(refusal),
        Err(err) => internal(&visitor, "remove a member", &err),
    }
}

/// `POST /account/organization/payer`: to a member, with the box ticked.
pub async fn hand_over(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<MemberForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let organization = match paying(&state, &visitor).await {
        Ok(organization) => organization,
        Err(response) => return *response,
    };
    if form.confirm.is_empty() {
        return failed_with("confirm");
    }
    let Ok(user_id) = form.user_id.parse::<i64>() else {
        return failed(Refusal::NotMember);
    };
    let handed = async {
        // Only to a member: the payer of the admin UI may be anybody.
        let member = organizations::of_user(&state.db, user_id)
            .await?
            .is_some_and(|membership| membership.organization.id == organization.id);
        if !member {
            return Ok(Err(Refusal::NotMember));
        }
        organizations::set_payer(
            &state.db,
            organization.id,
            user_id,
            &by(&state, peer, &headers),
            db::unix_now(),
        )
        .await
    }
    .await;
    match handed {
        Ok(Ok(handed)) => {
            // The payer before (this visitor) is told of the mandates that ended (D43).
            Engine::of(&state).tell_handed_over(&handed, false).await;
            done("handed-over")
        }
        Ok(Err(refusal)) => failed(refusal),
        Err(err) => internal(&visitor, "hand over an organization", &err),
    }
}

/// `POST /account/organization/seats`.
pub async fn assign(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<MemberForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let organization = match paying(&state, &visitor).await {
        Ok(organization) => organization,
        Err(response) => return *response,
    };
    let Ok(user_id) = form.user_id.parse::<i64>() else {
        return failed(Refusal::NotMember);
    };
    match organizations::assign(
        &state.db,
        &state.products,
        organization.id,
        &form.product,
        user_id,
        &by(&state, peer, &headers),
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(())) => done("assigned"),
        Ok(Err(refusal)) => failed(refusal),
        Err(err) => internal(&visitor, "assign a seat", &err),
    }
}

/// `POST /account/organization/seats/remove`.
pub async fn unassign(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<MemberForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let organization = match paying(&state, &visitor).await {
        Ok(organization) => organization,
        Err(response) => return *response,
    };
    let Ok(user_id) = form.user_id.parse::<i64>() else {
        return not_found(&visitor);
    };
    match organizations::unassign(
        &state.db,
        organization.id,
        &form.product,
        user_id,
        &by(&state, peer, &headers),
        db::unix_now(),
    )
    .await
    {
        Ok(true) => done("unassigned"),
        Ok(false) => not_found(&visitor),
        Err(err) => internal(&visitor, "take back a seat", &err),
    }
}

/// `POST /account/organization/dissolve`: with the box ticked.
pub async fn dissolve(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
    Form(form): Form<MemberForm>,
) -> Response {
    let visitor = match super::form_visitor(&state, &headers, &uri, &form.csrf).await {
        Ok(visitor) => visitor,
        Err(response) => return *response,
    };
    let organization = match paying(&state, &visitor).await {
        Ok(organization) => organization,
        Err(response) => return *response,
    };
    if form.confirm.is_empty() {
        return failed_with("confirm");
    }
    match organizations::dissolve(
        &state.db,
        organization.id,
        &by(&state, peer, &headers),
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(_)) => done("dissolved"),
        Ok(Err(refusal)) => failed(refusal),
        Err(err) => internal(&visitor, "dissolve an organization", &err),
    }
}
