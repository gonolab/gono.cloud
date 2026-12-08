//! What the mini program shows of organizations (`docs/wechat-miniprogram.md`,
//! "Organizations"): the account's organization, seats and seat history, joining with an
//! invitation code, leaving, and for the payer its members, invitations, products, seats, seat
//! history, bills and orders ([`gono_server_core::organizations`]).
//!
//! | Request | What it does |
//! |---|---|
//! | `GET /gono/v1/wechat/organization` | The organization of the session's account (`null` without one), its seats, and for the payer what it manages. |
//! | `POST /gono/v1/wechat/organization/join` `{code}` | Joins the organization of an invitation code. |
//! | `POST /gono/v1/wechat/organization/leave` | Leaves it (not the payer): the seats return to the organization. |
//! | `POST /gono/v1/wechat/organization/invitations` | The payer invites: a new code, valid 7 days, for one account. |
//! | `POST /gono/v1/wechat/organization/invitations/<id>/withdraw` | The payer withdraws an open invitation. |
//! | `POST /gono/v1/wechat/organization/members/<user id>/remove` | The payer removes a member. |
//! | `POST /gono/v1/wechat/organization/seats` `{product, user_id}` | The payer assigns a seat of a product to a member. |
//! | `POST /gono/v1/wechat/organization/seats/remove` `{product, user_id}` | The payer frees it. |
//!
//! The organization buys with `organization` on the prices, quote and order requests
//! ([`super::commerce`]); its bills are paid as the account's own ([`super::billing`]). Renaming
//! it, handing it over and dissolving it stay on the account page. Every change is audited with
//! the actor `mini_program`, and each counts as an action of the account (`MAX_ACTIONS` a
//! minute); a code that joins nothing takes a token of the client's bucket.

use std::net::SocketAddr;

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    bills, credits, db,
    organizations::{self, Membership, Organization, Refusal, SeatPeriod},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Account, WeChat, billing::bill_json, commerce::order_json, database, error, json, parse,
    session_account, wechat_of,
};
use crate::{app::AppState, client_ip::client_ip, i18n::Lang};

/// The bills, orders and periods of seats the answer lists, latest first.
const LISTED: i64 = 20;

/// The session's account with its WeChat and the client's address, or the response that ends
/// the request.
async fn caller(
    state: &AppState,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Result<(std::sync::Arc<WeChat>, Account, std::net::IpAddr), Box<Response>> {
    let wechat = wechat_of(state)?;
    let client = client_ip(peer.ip(), headers, &state.trusted_proxies);
    let account = session_account(state, &wechat, client, headers).await?;
    Ok((wechat, account, client))
}

/// The answer to a refusal: `404` for an unknown code, `403` for an account that may not, `409`
/// otherwise, with the refusal's code.
fn refused(refusal: Refusal) -> Response {
    let status = match refusal {
        Refusal::UnknownCode => StatusCode::NOT_FOUND,
        Refusal::Holder => StatusCode::FORBIDDEN,
        _ => StatusCode::CONFLICT,
    };
    error(status, refusal.as_str())
}

/// The organization account `user_id` pays for, or `403 not_payer`.
async fn paying(state: &AppState, user_id: i64) -> Result<Organization, Box<Response>> {
    match organizations::paid_by(&state.db, user_id).await {
        Ok(Some(organization)) => Ok(organization),
        Ok(None) => Err(Box::new(error(StatusCode::FORBIDDEN, "not_payer"))),
        Err(err) => Err(Box::new(database(&err, "find the organization of a payer"))),
    }
}

/// The name of `slug` for people, or the slug once the configuration lost it.
fn product_name(state: &AppState, slug: &str) -> String {
    state
        .products
        .find(slug)
        .map_or_else(|| slug.to_owned(), |product| product.name(true).to_owned())
}

/// A period of a seat: `{organization, organization_name, product, name, tier, user_id,
/// username, started_at, ended_at, reason}`, `ended_at` and `reason` `null` while it runs.
fn period_json(state: &AppState, period: &SeatPeriod) -> Value {
    json!({
        "organization": period.org_id,
        "organization_name": period.org_name,
        "product": period.product,
        "name": product_name(state, &period.product),
        "tier": period.tier,
        "user_id": period.user_id,
        "username": period.username,
        "started_at": period.started_at,
        "ended_at": period.ended.map(|(at, _)| at),
        "reason": period.ended.map(|(_, end)| end.as_str()),
    })
}

/// The answer of `GET organization` for account `user_id`.
async fn view(state: &AppState, user_id: i64) -> gono_server_core::Result<Value> {
    let now = db::unix_now();
    let offered = organizations::offered(&state.products).next().is_some();
    let history: Vec<Value> = organizations::seat_history_of(&state.db, user_id, LISTED)
        .await?
        .iter()
        .map(|period| period_json(state, period))
        .collect();
    let Some(Membership {
        organization,
        payer,
        joined_at,
    }) = organizations::of_user(&state.db, user_id).await?
    else {
        return Ok(json!({
            "organization": null,
            "seats": [],
            "seat_history": history,
            "offered": offered,
        }));
    };
    let members = organizations::members(&state.db, organization.id).await?;
    let payer_member = members
        .iter()
        .find(|member| member.user_id == organization.payer_id);
    let seats: Vec<Value> = organizations::seats_of(&state.db, user_id)
        .await?
        .iter()
        .map(|seat| {
            json!({
                "product": seat.product,
                "name": product_name(state, &seat.product),
                "assigned_at": seat.assigned_at,
            })
        })
        .collect();
    let mut body = json!({
        "organization": {
            "id": organization.id,
            "name": organization.name,
            "payer": payer,
            "payer_username": payer_member.map(|member| member.username.as_str()),
            "payer_display_name": payer_member.map(|member| member.display_name.as_str()),
            "joined_at": joined_at,
        },
        "seats": seats,
        "seat_history": history,
        "offered": offered,
    });
    if payer {
        managed(state, &organization, &members, &mut body, now).await?;
    }
    Ok(body)
}

/// What the payer manages, added to `body`: `members`, `invitations`, `products`, `history`,
/// `account`, `bills` and `orders`.
async fn managed(
    state: &AppState,
    organization: &Organization,
    members: &[organizations::Member],
    body: &mut Value,
    now: i64,
) -> gono_server_core::Result<()> {
    let assignments = organizations::assignments(&state.db, organization.id).await?;
    let holdings = organizations::holdings(&state.db, &state.products, organization, now).await?;
    let base = state.base_url.as_str().trim_end_matches('/');
    let page = crate::files::account::organization::PATH;
    body["members"] = members
        .iter()
        .map(|member| {
            json!({
                "user_id": member.user_id,
                "username": member.username,
                "display_name": member.display_name,
                "joined_at": member.joined_at,
                "payer": member.user_id == organization.payer_id,
                "seats": assignments
                    .iter()
                    .filter(|assignment| assignment.user_id == member.user_id)
                    .map(|assignment| assignment.product.as_str())
                    .collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>()
        .into();
    body["invitations"] = organizations::invitations(&state.db, organization.id)
        .await?
        .iter()
        .map(|invitation| {
            let code = organizations::format_code(&invitation.code);
            json!({
                "id": invitation.id,
                "link": format!("{base}{page}?code={code}"),
                "code": code,
                "created_at": invitation.created_at,
                "expires_at": invitation.expires_at,
                "open": invitation.is_open(now),
            })
        })
        .collect::<Vec<_>>()
        .into();
    let grace = crate::account_api::grace(state);
    let t = Lang::Zh.t();
    body["products"] = organizations::offered(&state.products)
        .map(|product| {
            let entitlement = holdings
                .iter()
                .find(|holding| holding.entitlement.product == product.slug)
                .map(|holding| &holding.entitlement);
            let assigned: Vec<Value> = assignments
                .iter()
                .filter(|assignment| assignment.product == product.slug)
                .map(|assignment| {
                    json!({
                        "user_id": assignment.user_id,
                        "username": assignment.username,
                        "assigned_at": assignment.assigned_at,
                    })
                })
                .collect();
            json!({
                "product": product.slug,
                "name": product.name(true),
                "entitlement": entitlement.map(|e| {
                    let mut json =
                        serde_json::to_value(crate::account_api::entitlement(e, grace, now))
                            .unwrap_or_default();
                    json["plan_name"] = crate::files::account::products::plan_name_of(
                        state, t, Lang::Zh, &product.slug, &e.plan,
                    )
                    .into();
                    json
                }),
                "active": entitlement.is_some_and(|e| e.is_active(now, 0)),
                "seats": entitlement.map_or(0, |e| e.seats),
                "member_devices": product.member_devices,
                "assigned": assigned,
            })
        })
        .collect::<Vec<_>>()
        .into();
    body["history"] = organizations::seat_history(&state.db, organization.id, LISTED)
        .await?
        .iter()
        .map(|period| period_json(state, period))
        .collect::<Vec<_>>()
        .into();
    // The organization's billing accounts, one per product with meters (D45); `account` is the
    // one of the first product with meters, as before several products could meter usage.
    let accounts: Vec<Value> = credits::of_user(&state.db, organization.holder_id)
        .await?
        .iter()
        .map(|account| {
            json!({
                "product": account.product,
                "currency": account.currency,
                "balance": account.balance,
                "postpaid": account.postpaid,
                "cap": account.cap,
                "limited": account.limited.map(|(_, limit)| limit.as_str()),
            })
        })
        .collect();
    let first = state.products.metered().next().map(|product| &product.slug);
    body["account"] = accounts
        .iter()
        .find(|account| first.is_some_and(|slug| account["product"] == slug.as_str()))
        .cloned()
        .into();
    body["accounts"] = accounts.into();
    body["bills"] = bills::of_user(&state.db, organization.holder_id, None, LISTED)
        .await?
        .iter()
        .filter(|bill| bill.state != bills::State::Void)
        .map(bill_json)
        .collect::<Vec<_>>()
        .into();
    let mut orders = gono_server_core::orders::of_user(&state.db, organization.holder_id).await?;
    orders.truncate(usize::try_from(LISTED).unwrap_or(usize::MAX));
    body["orders"] = orders.iter().map(order_json).collect::<Vec<_>>().into();
    Ok(())
}

/// The answer after a change: `200` with [`view`] of account `user_id`.
async fn answer(state: &AppState, user_id: i64) -> Response {
    match view(state, user_id).await {
        Ok(body) => json(StatusCode::OK, &body),
        Err(err) => database(&err, "read the organization of an account"),
    }
}

/// `GET /gono/v1/wechat/organization`: `organization` (`null` without one, else `{id, name,
/// payer, payer_username, payer_display_name, joined_at}`: `payer` says whether the session's
/// account pays), `seats` (`{product, name, assigned_at}` of each seat the account holds),
/// `seat_history` (the latest periods of seats organizations gave the account, also of
/// organizations it left, as [`period_json`] writes them), `offered` (some product is sold to
/// organizations). For the payer also `members` (`{user_id, username, display_name, joined_at,
/// payer, seats}`), `invitations` (`{id, code, link, created_at, expires_at, open}`), `products`
/// (each product sold to organizations: `{product, name, entitlement, active, seats,
/// member_devices, assigned}`, `entitlement` as in `products` of `GET account`, `assigned` the
/// `{user_id, username, assigned_at}` of its seats), `history` (the latest periods of the
/// organization's seats), `account` (the billing account of the organization, `null` without
/// one: `{currency, balance, postpaid, cap, limited}`), `bills` and `orders` (the latest, as
/// `GET billing` and `GET orders` list them).
pub async fn page(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let (_, account, _) = match caller(&state, &headers, peer).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    answer(&state, account.user_id).await
}

/// The body of `join`.
#[derive(Deserialize)]
struct JoinRequest {
    code: String,
}

/// `POST /gono/v1/wechat/organization/join` `{code}`: joins the organization of the invitation
/// code (dashes and case do not matter) and answers as `GET organization`. `404 unknown_code`
/// (which takes a token of the client's bucket), `409 expired`, `used`, `in_organization`.
pub async fn join(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (wechat, account, client) = match caller(&state, &headers, peer).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    if let Err(response) = wechat.admit_action(client, account.user_id) {
        return *response;
    }
    let request: JoinRequest = match parse(body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let by = organizations::by_account(Actor::MiniProgram, Some(client));
    let joined = organizations::accept(
        &state.db,
        &request.code,
        account.user_id,
        &by,
        db::unix_now(),
    )
    .await;
    let response = match joined {
        Ok(Ok(_)) => answer(&state, account.user_id).await,
        Ok(Err(refusal)) => refused(refusal),
        Err(err) => database(&err, "join an organization"),
    };
    wechat.charge(client, response)
}

/// `POST /gono/v1/wechat/organization/leave`: the account leaves its organization (its seats
/// return to the organization; the licence tokens issued run out) and answers as `GET
/// organization`. `409 not_member`, `409 payer` (the payer hands it over or dissolves it on
/// the account page).
pub async fn leave(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (wechat, account, client) = match caller(&state, &headers, peer).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    if body.is_err() {
        return error(StatusCode::BAD_REQUEST, "bad_request");
    }
    if let Err(response) = wechat.admit_action(client, account.user_id) {
        return *response;
    }
    let left = async {
        let Some(membership) = organizations::of_user(&state.db, account.user_id).await? else {
            return Ok(Err(Refusal::NotMember));
        };
        organizations::leave(
            &state.db,
            membership.organization.id,
            account.user_id,
            &organizations::by_account(Actor::MiniProgram, Some(client)),
            false,
            db::unix_now(),
        )
        .await
    }
    .await;
    match left {
        Ok(Ok(_)) => answer(&state, account.user_id).await,
        Ok(Err(refusal)) => refused(refusal),
        Err(err) => database(&err, "leave an organization"),
    }
}

/// The payer's organization for a change, after the action limit, or the response that ends
/// the request.
async fn payer_action(
    state: &AppState,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Result<(Account, Organization, std::net::IpAddr), Box<Response>> {
    let (wechat, account, client) = caller(state, headers, peer).await?;
    wechat.admit_action(client, account.user_id)?;
    let organization = paying(state, account.user_id).await?;
    Ok((account, organization, client))
}

/// `POST /gono/v1/wechat/organization/invitations`: the payer invites. `201 {invitation}`
/// (`{id, code, link, created_at, expires_at, open}`); `409 too_many_invitations` while 100
/// wait; `403 not_payer`.
pub async fn invite(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if body.is_err() {
        return error(StatusCode::BAD_REQUEST, "bad_request");
    }
    let (_, organization, client) = match payer_action(&state, &headers, peer).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let now = db::unix_now();
    let by = organizations::by_account(Actor::MiniProgram, Some(client));
    match organizations::invite(&state.db, organization.id, &by, now).await {
        Ok(Ok(invitation)) => {
            let code = organizations::format_code(&invitation.code);
            let base = state.base_url.as_str().trim_end_matches('/');
            let page = crate::files::account::organization::PATH;
            json(
                StatusCode::CREATED,
                &json!({ "invitation": {
                    "id": invitation.id,
                    "link": format!("{base}{page}?code={code}"),
                    "code": code,
                    "created_at": invitation.created_at,
                    "expires_at": invitation.expires_at,
                    "open": invitation.is_open(now),
                } }),
            )
        }
        Ok(Err(refusal)) => refused(refusal),
        Err(err) => database(&err, "invite to an organization"),
    }
}

/// `POST /gono/v1/wechat/organization/invitations/<id>/withdraw`: the payer withdraws an
/// invitation nobody accepted, and the answer is `GET organization`'s. `404 not_found` for
/// another one.
pub async fn withdraw(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if body.is_err() {
        return error(StatusCode::BAD_REQUEST, "bad_request");
    }
    let (account, organization, _) = match payer_action(&state, &headers, peer).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    match organizations::withdraw(&state.db, organization.id, id).await {
        Ok(true) => answer(&state, account.user_id).await,
        Ok(false) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(err) => database(&err, "withdraw an invitation"),
    }
}

/// `POST /gono/v1/wechat/organization/members/<user id>/remove`: the payer removes a member
/// (its seats return to the organization), and the answer is `GET organization`'s. `409
/// not_member`, `409 payer` (the payer cannot remove itself).
pub async fn remove(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(user_id): Path<i64>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if body.is_err() {
        return error(StatusCode::BAD_REQUEST, "bad_request");
    }
    let (account, organization, client) = match payer_action(&state, &headers, peer).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let by = organizations::by_account(Actor::MiniProgram, Some(client));
    match organizations::leave(
        &state.db,
        organization.id,
        user_id,
        &by,
        true,
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(_)) => answer(&state, account.user_id).await,
        Ok(Err(refusal)) => refused(refusal),
        Err(err) => database(&err, "remove a member of an organization"),
    }
}

/// The body of `assign` and `unassign`.
#[derive(Deserialize)]
struct SeatRequest {
    product: String,
    user_id: i64,
}

/// `POST /gono/v1/wechat/organization/seats` `{product, user_id}`: the payer assigns a seat of
/// `product` to a member, and the answer is `GET organization`'s. `409` with `not_member`,
/// `not_for_organizations`, `not_held` (the organization holds no entitlement of the product
/// that runs), `no_seat` (every seat is assigned), `assigned`.
pub async fn assign(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (account, organization, client) = match payer_action(&state, &headers, peer).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let request: SeatRequest = match parse(body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let by = organizations::by_account(Actor::MiniProgram, Some(client));
    match organizations::assign(
        &state.db,
        &state.products,
        organization.id,
        &request.product,
        request.user_id,
        &by,
        db::unix_now(),
    )
    .await
    {
        Ok(Ok(())) => answer(&state, account.user_id).await,
        Ok(Err(refusal)) => refused(refusal),
        Err(err) => database(&err, "assign a seat"),
    }
}

/// `POST /gono/v1/wechat/organization/seats/remove` `{product, user_id}`: the payer frees the
/// seat (the member keeps the product until its licence tokens run out), and the answer is `GET
/// organization`'s. `404 not_found` when the member holds no such seat.
pub async fn unassign(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (account, organization, client) = match payer_action(&state, &headers, peer).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let request: SeatRequest = match parse(body) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    let by = organizations::by_account(Actor::MiniProgram, Some(client));
    match organizations::unassign(
        &state.db,
        organization.id,
        &request.product,
        request.user_id,
        &by,
        db::unix_now(),
    )
    .await
    {
        Ok(true) => answer(&state, account.user_id).await,
        Ok(false) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(err) => database(&err, "free a seat"),
    }
}
