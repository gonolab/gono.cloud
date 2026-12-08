//! Organizations in the admin UI ([`gono_server_core::organizations`], design D16, D24, D26).
//!
//! | Request | Page or action |
//! |---|---|
//! | `GET  <p>/organizations` | Every organization, and the form that creates one ([`page`]). |
//! | `POST <p>/organizations` | Create one with its payer ([`create`]). |
//! | `GET  <p>/organizations/<id>` | One: its payer, members, seats, seat history, orders and bills ([`org_page`]). |
//! | `POST <p>/organizations/<id>/name` | Rename it. |
//! | `POST <p>/organizations/<id>/payer` | Make another account its payer: a member, or an account of no organization, which joins it. |
//! | `POST <p>/organizations/<id>/members/<user id>/remove` | Remove a member (not the payer). |
//! | `POST <p>/organizations/<id>/seats` | Assign a seat of a product to a member. |
//! | `POST <p>/organizations/<id>/seats/remove` | Take a seat back. |
//! | `POST <p>/organizations/<id>/dissolve` | Dissolve it, once its bills are paid. |
//!
//! What the organization buys and its billing account belong to its holder account, which the
//! list of accounts leaves out: the organization's page links to the holder's user page, whose
//! forms grant plans, set seats, set the currency, credits and postpaid terms with a cap, and
//! whose orders refund as any account's. Every change is audited with [`Actor::Admin`], the
//! admin's username and address.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Form,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    Username,
    audit::Actor,
    bills, credits,
    organizations::{self, Organization, Refusal},
    users,
};
use serde::Deserialize;

use super::{Admin, Session, admin, form_session, internal_error, pages, see_other, session};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::account::{
        billing::{bill_month, bill_state},
        orders as account_orders,
        organization::HistoryRow,
        purchase::money,
    },
    i18n::{Lang, Text, fill},
    web::{self, Chrome},
};

/// How many orders, bills and periods of seats the page lists.
const LISTED: usize = 24;

/// One organization in the list.
#[derive(Debug, Clone)]
pub struct OrgRow {
    pub href: String,
    pub name: String,
    pub payer: String,
    pub members: i64,
    pub created: String,
}

/// One member.
#[derive(Debug, Clone)]
pub struct MemberRow {
    pub user_id: i64,
    pub href: String,
    pub username: String,
    pub display_name: String,
    pub joined: String,
    pub payer: bool,
}

/// One product the organization holds or may hold.
#[derive(Debug, Clone)]
pub struct HoldingRow {
    pub slug: String,
    pub name: String,
    /// "pro until …", "lapsed …", "none".
    pub plan: String,
    /// "2 of 5 assigned".
    pub seats: String,
    /// The members with a seat: user id, username.
    pub assigned: Vec<(i64, String)>,
}

/// One order or bill.
#[derive(Debug, Clone)]
pub struct LineRow {
    pub href: Option<String>,
    pub number: String,
    pub what: String,
    pub amount: String,
    pub status: &'static str,
}

/// `admin/organizations.html`.
#[derive(Template)]
#[template(path = "admin/organizations.html")]
struct ListPage {
    chrome: Chrome,
    frame: pages::Frame,
    notice: Option<String>,
    error: Option<String>,
    rows: Vec<OrgRow>,
    name: String,
    payer: String,
}

/// `admin/organization.html`.
#[derive(Template)]
#[template(path = "admin/organization.html")]
struct OrgPage {
    chrome: Chrome,
    frame: pages::Frame,
    notice: Option<String>,
    error: Option<String>,
    id: i64,
    name: String,
    payer: String,
    /// The holder's user page: entitlements, seats and billing.
    holder: String,
    holder_name: String,
    created: String,
    /// "Postpaid in CNY, up to ¥500.00 a month", or none.
    billing: Option<String>,
    members: Vec<MemberRow>,
    invitations: usize,
    holdings: Vec<HoldingRow>,
    orders: Vec<LineRow>,
    bills: Vec<LineRow>,
    /// The seat history, latest first, with the members' user pages.
    history: Vec<(String, HistoryRow)>,
}

web::page!(ListPage, OrgPage);

/// `?done=` and `?failed=` of the pages.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Shown {
    #[serde(default)]
    done: String,
    #[serde(default)]
    failed: String,
}

/// The forms of the pages.
#[derive(Debug, Deserialize)]
pub(super) struct OrgForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    name: String,
    /// A username: the payer, or the member a seat is assigned to.
    #[serde(default)]
    username: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    product: String,
    #[serde(default)]
    confirm: String,
}

/// What a refusal says.
fn refusal_text(t: &Text, failed: &str) -> Option<&'static str> {
    Some(match failed {
        "in_organization" => t.org_err_in_organization,
        "not_member" => t.org_err_not_member,
        "payer" => t.org_err_payer,
        "not_for_organizations" => t.org_err_not_for_organizations,
        "not_held" => t.org_err_not_held,
        "no_seat" => t.org_err_no_seat,
        "assigned" => t.org_err_assigned,
        "unpaid_bill" => t.org_err_unpaid_bill,
        "holder" => t.a_org_err_holder,
        "name" => t.org_err_name,
        "confirm" => t.org_err_confirm,
        "no_user" => t.a_org_err_no_user,
        _ => return None,
    })
}

/// What a notice says.
fn notice_text(t: &Text, done: &str) -> Option<&'static str> {
    Some(match done {
        "created" => t.a_org_done_created,
        "renamed" => t.org_done_renamed,
        "payer" => t.org_done_handed_over,
        "removed" => t.org_done_removed,
        "assigned" => t.org_done_assigned,
        "unassigned" => t.org_done_unassigned,
        "dissolved" => t.org_done_dissolved,
        _ => return None,
    })
}

fn frame(admin: &Admin, session: &Session) -> pages::Frame {
    let mut frame = admin.frame(session, false, false);
    frame.on_orgs = true;
    frame
}

/// The audit's view of the admin.
fn by<'a>(
    state: &AppState,
    session: &'a Session,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> credits::By<'a> {
    credits::By {
        actor: Actor::Admin,
        client_ip: Some(client_ip(peer.ip(), headers, &state.trusted_proxies)),
        admin: Some(session.user.username.as_str()),
    }
}

/// `GET <admin>/organizations`.
pub(super) async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(shown): Query<Shown>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match session(&state, &admin, &headers).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let t = session.chrome.t;
    let list = match organizations::list(&state.db).await {
        Ok(list) => list,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let mut rows = Vec::new();
    for (organization, members) in list {
        let payer = match users::by_id(&state.db, organization.payer_id).await {
            Ok(payer) => payer.map(|payer| payer.username.to_string()),
            Err(err) => return internal_error(&session.chrome, &err),
        };
        rows.push(OrgRow {
            href: admin.url(&format!("/organizations/{}", organization.id)),
            name: organization.name,
            payer: payer.unwrap_or_default(),
            members,
            created: pages::time(organization.created_at),
        });
    }
    let page = ListPage {
        chrome: session.chrome.clone(),
        frame: frame(&admin, &session),
        notice: notice_text(t, &shown.done).map(str::to_owned),
        error: refusal_text(t, &shown.failed).map(str::to_owned),
        rows,
        name: String::new(),
        payer: String::new(),
    };
    web::render(StatusCode::OK, &page)
}

/// `POST <admin>/organizations`.
pub(super) async fn create(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<OrgForm>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match form_session(&state, &admin, &headers, &form.csrf).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let list = admin.url("/organizations");
    let payer = match account(&state, &form.username).await {
        Ok(Some(payer)) => payer,
        Ok(None) => return see_other(&format!("{list}?failed=no_user")),
        Err(err) => return internal_error(&session.chrome, &err),
    };
    match organizations::create(
        &state.db,
        &form.name,
        payer,
        &by(&state, &session, peer, &headers),
        pages::now(),
    )
    .await
    {
        Ok(Ok(organization)) => {
            tracing::info!(by = %session.user.username, organization = organization.id, "admin created an organization");
            see_other(&format!("{list}/{}?done=created", organization.id))
        }
        Ok(Err(refusal)) => see_other(&format!("{list}?failed={}", refusal.as_str())),
        Err(err) => internal_error(&session.chrome, &err),
    }
}

/// The id of the account named `name`, if there is one.
async fn account(state: &AppState, name: &str) -> gono_server_core::Result<Option<i64>> {
    let Ok(username) = Username::new(name.trim()) else {
        return Ok(None);
    };
    Ok(users::find(&state.db, &username).await?.map(|user| user.id))
}

/// `GET <admin>/organizations/<id>`.
pub(super) async fn org_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(shown): Query<Shown>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match session(&state, &admin, &headers).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let organization = match find(&state, &session, &id).await {
        Ok(organization) => organization,
        Err(halt) => return *halt,
    };
    match render(&state, &admin, &session, &organization, &shown).await {
        Ok(response) => response,
        Err(err) => internal_error(&session.chrome, &err),
    }
}

/// The organization of the path, or a "not found" page.
async fn find(
    state: &AppState,
    session: &Session,
    id: &str,
) -> Result<Organization, Box<Response>> {
    let found = match id.parse::<i64>() {
        Ok(id) => organizations::get(&state.db, id)
            .await
            .map_err(|err| Box::new(internal_error(&session.chrome, &err)))?,
        Err(_) => None,
    };
    found.ok_or_else(|| {
        let t = session.chrome.t;
        Box::new(
            web::Message::new(
                session.chrome.clone(),
                t.not_found,
                t.not_found,
                t.a_org_none,
            )
            .respond(StatusCode::NOT_FOUND),
        )
    })
}

async fn render(
    state: &AppState,
    admin: &Admin,
    session: &Session,
    organization: &Organization,
    shown: &Shown,
) -> gono_server_core::Result<Response> {
    let t = session.chrome.t;
    let lang = session.chrome.lang;
    let now = pages::now();
    let members = organizations::members(&state.db, organization.id).await?;
    let assignments = organizations::assignments(&state.db, organization.id).await?;
    let holdings = organizations::holdings(&state.db, &state.products, organization, now).await?;
    let holder = users::by_id(&state.db, organization.holder_id).await?;
    let holder_name = holder
        .map(|holder| holder.username.to_string())
        .unwrap_or_default();
    // The billing accounts of the organization, one per product with meters (D45).
    let several = state.products.metered().nth(1).is_some();
    let accounts = credits::of_user(&state.db, organization.holder_id).await?;
    let billing = (!accounts.is_empty()).then(|| {
        accounts
            .iter()
            .map(|account| {
                let mode = match account.postpaid {
                    true => t.billing_postpaid,
                    false => t.billing_prepaid,
                };
                let cap = account
                    .cap
                    .filter(|_| account.postpaid)
                    .map(|cap| fill(t.billing_cap, &[&money(cap, &account.currency)]));
                let terms = match cap {
                    Some(cap) => format!("{mode} · {} · {cap}", account.currency),
                    None => format!("{mode} · {}", account.currency),
                };
                if several {
                    let name = state.products.name(&account.product, lang == Lang::Zh);
                    format!("{name}: {terms}")
                } else {
                    terms
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    });
    let invitations = organizations::invitations(&state.db, organization.id)
        .await?
        .iter()
        .filter(|invitation| invitation.is_open(now))
        .count();
    let mut products: Vec<HoldingRow> = Vec::new();
    for product in organizations::offered(&state.products) {
        let holding = holdings
            .iter()
            .find(|holding| holding.entitlement.product == product.slug);
        let assigned: Vec<(i64, String)> = assignments
            .iter()
            .filter(|assignment| assignment.product == product.slug)
            .map(|assignment| (assignment.user_id, assignment.username.clone()))
            .collect();
        let plan = match holding.map(|holding| &holding.entitlement) {
            Some(entitlement) if entitlement.is_active(now, 0) => fill(
                t.a_org_plan_until,
                &[&entitlement.tier, &pages::time(entitlement.paid_until)],
            ),
            Some(entitlement) => fill(t.a_org_plan_lapsed, &[&pages::time(entitlement.paid_until)]),
            None => t.product_none.to_owned(),
        };
        products.push(HoldingRow {
            slug: product.slug.clone(),
            name: product.name(lang == Lang::Zh).to_owned(),
            plan,
            seats: fill(
                t.org_seats_assigned,
                &[
                    &assigned.len().to_string(),
                    &holding
                        .map_or(0, |holding| holding.entitlement.seats)
                        .to_string(),
                ],
            ),
            assigned,
        });
    }
    let orders = gono_server_core::orders::of_user(&state.db, organization.holder_id)
        .await?
        .iter()
        .take(LISTED)
        .map(|order| LineRow {
            href: Some(admin.url(&format!("/orders/{}", order.id))),
            number: order.number.clone(),
            what: account_orders::what(state, t, lang, order),
            amount: money(order.amount, &order.currency),
            status: account_orders::status(t, order.status),
        })
        .collect();
    let bills = bills::of_user(&state.db, organization.holder_id, None, LISTED as i64)
        .await?
        .iter()
        .map(|bill| LineRow {
            href: bill.order_id.map(|id| admin.url(&format!("/orders/{id}"))),
            number: bill.number.clone(),
            what: if several {
                format!(
                    "{} · {}",
                    state.products.name(&bill.product, lang == Lang::Zh),
                    bill_month(state.products.find(&bill.product), bill)
                )
            } else {
                bill_month(state.products.find(&bill.product), bill)
            },
            amount: money(bill.amount, &bill.currency),
            status: bill_state(t, bill.state),
        })
        .collect();
    let history = organizations::seat_history(&state.db, organization.id, LISTED as i64)
        .await?
        .iter()
        .map(|period| {
            (
                admin.user_url(&period.username),
                HistoryRow::of(state, lang, period, pages::time),
            )
        })
        .collect();
    let payer = members
        .iter()
        .find(|member| member.user_id == organization.payer_id)
        .map(|member| member.username.clone())
        .unwrap_or_default();
    let page = OrgPage {
        chrome: session.chrome.clone(),
        frame: frame(admin, session),
        notice: notice_text(t, &shown.done).map(str::to_owned),
        error: refusal_text(t, &shown.failed).map(str::to_owned),
        id: organization.id,
        name: organization.name.clone(),
        payer,
        holder: admin.user_url(&holder_name),
        holder_name,
        created: pages::time(organization.created_at),
        billing,
        members: members
            .iter()
            .map(|member| MemberRow {
                user_id: member.user_id,
                href: admin.user_url(&member.username),
                username: member.username.clone(),
                display_name: member.display_name.clone(),
                joined: pages::time(member.joined_at),
                payer: member.user_id == organization.payer_id,
            })
            .collect(),
        invitations,
        holdings: products,
        orders,
        bills,
        history,
    };
    Ok(web::render(StatusCode::OK, &page))
}

/// What a form changes.
#[derive(Debug, Clone, Copy)]
enum Change {
    Rename,
    Payer,
    Remove,
    Assign,
    Unassign,
    Dissolve,
}

/// `POST <admin>/organizations/<id>/name`.
pub(super) async fn rename(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<String>,
    form: Form<OrgForm>,
) -> Response {
    change(state, peer, headers, path.0, form, Change::Rename).await
}

/// `POST <admin>/organizations/<id>/payer`.
pub(super) async fn set_payer(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<String>,
    form: Form<OrgForm>,
) -> Response {
    change(state, peer, headers, path.0, form, Change::Payer).await
}

/// `POST <admin>/organizations/<id>/members/<user id>/remove`.
pub(super) async fn remove(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, user_id)): Path<(String, String)>,
    Form(mut form): Form<OrgForm>,
) -> Response {
    form.user_id = user_id;
    change(state, peer, headers, id, Form(form), Change::Remove).await
}

/// `POST <admin>/organizations/<id>/seats`.
pub(super) async fn assign(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<String>,
    form: Form<OrgForm>,
) -> Response {
    change(state, peer, headers, path.0, form, Change::Assign).await
}

/// `POST <admin>/organizations/<id>/seats/remove`.
pub(super) async fn unassign(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<String>,
    form: Form<OrgForm>,
) -> Response {
    change(state, peer, headers, path.0, form, Change::Unassign).await
}

/// `POST <admin>/organizations/<id>/dissolve`.
pub(super) async fn dissolve(
    state: State<AppState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<String>,
    form: Form<OrgForm>,
) -> Response {
    change(state, peer, headers, path.0, form, Change::Dissolve).await
}

async fn change(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    id: String,
    Form(form): Form<OrgForm>,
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
    let organization = match find(&state, &session, &id).await {
        Ok(organization) => organization,
        Err(halt) => return *halt,
    };
    let here = admin.url(&format!("/organizations/{}", organization.id));
    let by = by(&state, &session, peer, &headers);
    let now = pages::now();
    let named = match change {
        Change::Payer | Change::Assign => match account(&state, &form.username).await {
            Ok(Some(user_id)) => Some(user_id),
            Ok(None) => return see_other(&format!("{here}?failed=no_user")),
            Err(err) => return internal_error(&session.chrome, &err),
        },
        Change::Remove | Change::Unassign => match form.user_id.parse::<i64>() {
            Ok(user_id) => Some(user_id),
            Err(_) => return see_other(&format!("{here}?failed=not_member")),
        },
        Change::Rename | Change::Dissolve => None,
    };
    let user_id = named.unwrap_or_default();
    let done: gono_server_core::Result<Result<&str, Refusal>> = match change {
        Change::Rename => organizations::rename(&state.db, organization.id, &form.name, &by, now)
            .await
            .map(|done| done.map(|_| "renamed")),
        Change::Payer => {
            match organizations::set_payer(&state.db, organization.id, user_id, &by, now).await {
                Ok(Ok(handed)) => {
                    // The payer before is told of the mandates that ended (D43).
                    crate::payments::Engine::of(&state)
                        .tell_handed_over(&handed, false)
                        .await;
                    Ok(Ok("payer"))
                }
                Ok(Err(refusal)) => Ok(Err(refusal)),
                Err(err) => Err(err),
            }
        }
        Change::Remove => organizations::leave(&state.db, organization.id, user_id, &by, true, now)
            .await
            .map(|done| done.map(|_| "removed")),
        Change::Assign => organizations::assign(
            &state.db,
            &state.products,
            organization.id,
            &form.product,
            user_id,
            &by,
            now,
        )
        .await
        .map(|done| done.map(|()| "assigned")),
        Change::Unassign => {
            organizations::unassign(&state.db, organization.id, &form.product, user_id, &by, now)
                .await
                .map(|_| Ok("unassigned"))
        }
        Change::Dissolve if form.confirm.is_empty() => {
            return see_other(&format!("{here}?failed=confirm"));
        }
        Change::Dissolve => organizations::dissolve(&state.db, organization.id, &by, now)
            .await
            .map(|done| done.map(|_| "dissolved")),
    };
    match done {
        Ok(Ok(done)) => {
            tracing::info!(
                by = %session.user.username,
                organization = organization.id,
                change = ?change,
                "admin changed an organization"
            );
            match change {
                Change::Dissolve => {
                    see_other(&format!("{}?done={done}", admin.url("/organizations")))
                }
                _ => see_other(&format!("{here}?done={done}")),
            }
        }
        Ok(Err(refusal)) => see_other(&format!("{here}?failed={}", refusal.as_str())),
        Err(err) => internal_error(&session.chrome, &err),
    }
}
