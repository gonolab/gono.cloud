//! The auto-renewal mandates of one account in the admin UI ([`gono_server_core::mandates`],
//! design 5.7).
//!
//! The user page lists the account's mandates, newest first: the product and plan, the payment
//! channel, the price of a period (and a higher one waiting for the account's consent), where
//! it stands, when it charges next, and its history: when it was made, signed and ended (and
//! why), the failed charges of the period, and the orders it paid. An admin cancels a live one
//! ([`cancel`]): it ends as [`EndReason::Admin`], is cancelled at its channel at once (again
//! later if the channel fails, by the renewal job), is audited as `mandate.cancelled` with
//! [`Actor::Admin`] and the admin's address, and the account is told by mail and in the mini
//! program. The time already paid stays. A mandate of bills (D42) is listed and cancelled the
//! same way, with its cap for a price and the bills it paid for orders.

use std::net::SocketAddr;

use axum::{
    Form,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    mandates::{self, EndReason, Mandate, Pays, State as MandateState},
    orders::{self, Order},
};
use serde::Deserialize;

use super::{Admin, admin, find_user, form_session, internal_error, pages, see_other, user_error};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::account::{orders as account_orders, purchase::money},
    i18n::{Lang, Text, fill},
    payments::Engine,
};

/// One mandate on the user page.
#[derive(Debug, Clone)]
pub struct MandateRow {
    pub id: i64,
    /// The number the channel knows it by.
    pub number: String,
    /// "Example App · Monthly".
    pub what: String,
    /// The payment channel's name.
    pub channel: String,
    /// The price of a period, with a higher one that waits for consent.
    pub price: String,
    /// Where it stands.
    pub state: &'static str,
    /// Pending, active or awaiting consent: it can be cancelled.
    pub live: bool,
    /// What happens next: the next charge, the consent it waits for, the signing deadline.
    pub next: Option<String>,
    /// Made, signed, ended and why, failed charges, the trial it started.
    pub history: Vec<String>,
    /// The orders it paid or tried to, newest first.
    pub orders: Vec<MandateOrder>,
}

/// An order of a mandate.
#[derive(Debug, Clone)]
pub struct MandateOrder {
    /// The admin page of the order.
    pub href: String,
    pub number: String,
    pub when: String,
    pub amount: String,
    pub status: &'static str,
}

/// The name of `state`.
pub(crate) fn state_name(t: &Text, state: MandateState) -> &'static str {
    match state {
        MandateState::Pending => t.a_mandate_pending,
        MandateState::Active => t.a_mandate_active,
        MandateState::AwaitingConsent => t.a_mandate_awaiting,
        MandateState::Cancelled => t.a_mandate_cancelled,
        MandateState::Ended => t.a_mandate_ended,
    }
}

/// Why a mandate ended, in words.
pub(crate) fn reason_words(t: &Text, reason: EndReason) -> &'static str {
    match reason {
        EndReason::Unsigned => t.a_mandate_end_unsigned,
        EndReason::Account => t.a_mandate_end_account,
        EndReason::Channel => t.a_mandate_end_channel,
        EndReason::AccountDeleted => t.a_mandate_end_deleted,
        EndReason::Admin => t.a_mandate_end_admin,
        EndReason::ChargeFailed => t.renew_end_charge_failed,
        EndReason::PriceNotAccepted => t.renew_end_price,
        EndReason::NotSold => t.renew_end_not_sold,
        EndReason::Unpaid => t.a_mandate_end_unpaid,
        EndReason::TrialUsed => t.a_mandate_end_trial_used,
        EndReason::PayerChanged => t.a_mandate_end_payer,
    }
}

/// Whether `order` belongs to `mandate`: one of its renewals, or the first period it was signed
/// with.
fn of_mandate(order: &Order, mandate: &Mandate) -> bool {
    order.mandate_id == Some(mandate.id) || mandate.first_order_id == Some(order.id)
}

/// The mandates of account `user_id`, newest first, at `now`.
pub(super) async fn rows(
    state: &AppState,
    admin: &Admin,
    t: &Text,
    user_id: i64,
    now: i64,
) -> gono_server_core::Result<Vec<MandateRow>> {
    let mandates = mandates::of_user(&state.db, user_id).await?;
    if mandates.is_empty() {
        return Ok(Vec::new());
    }
    let orders = orders::of_user(&state.db, user_id).await?;
    let engine = Engine::of(state);
    let lang = t.lang();
    let mut rows = Vec::with_capacity(mandates.len());
    for mandate in &mandates {
        let paid_until = if mandate.state.is_live() {
            mandates::paid_until(&state.db, &state.products, user_id, &mandate.product, now).await?
        } else {
            now
        };
        let mut charged: Vec<&Order> = orders
            .iter()
            .filter(|order| of_mandate(order, mandate))
            .collect();
        charged.sort_by_key(|order| std::cmp::Reverse(order.id));
        rows.push(row(&engine, admin, t, lang, mandate, &charged, paid_until).await);
    }
    Ok(rows)
}

async fn row(
    engine: &Engine,
    admin: &Admin,
    t: &Text,
    lang: Lang,
    mandate: &Mandate,
    orders: &[&Order],
    paid_until: i64,
) -> MandateRow {
    let price = money(mandate.price, &mandate.currency);
    let next = match mandate.state {
        MandateState::Pending => Some(fill(
            t.a_mandate_sign_by,
            &[&pages::time(mandate.expires_at)],
        )),
        // A mandate of bills charges each bill once it is issued.
        MandateState::Active if mandate.pays == Pays::Bills => None,
        MandateState::Active => Some(fill(t.a_mandate_next, &[&pages::date(paid_until)])),
        MandateState::AwaitingConsent => mandate.new_price.map(|new_price| {
            fill(
                t.a_mandate_consent,
                &[
                    &money(new_price, &mandate.currency),
                    &pages::date(paid_until),
                ],
            )
        }),
        MandateState::Cancelled | MandateState::Ended => None,
    };
    let mut history = vec![fill(t.a_mandate_made, &[&pages::time(mandate.created_at)])];
    if let Some(signed) = mandate.signed_at {
        history.push(fill(t.a_mandate_signed, &[&pages::time(signed)]));
    }
    if let Some(trial) = &mandate.trial {
        history.push(fill(
            t.a_mandate_trial,
            &[&plan_name_of_engine(
                engine,
                t,
                lang,
                &mandate.product,
                trial,
            )],
        ));
    }
    if mandate.failures > 0 && mandate.state.is_live() {
        history.push(fill(t.a_mandate_failures, &[&mandate.failures.to_string()]));
    }
    if let Some(ended) = mandate.ended_at {
        let why = mandate
            .end_reason
            .map_or("", |reason| reason_words(t, reason));
        history.push(fill(t.a_mandate_ended_at, &[&pages::time(ended), why]));
    }
    if mandate.cancel_at.is_some() {
        history.push(t.a_mandate_cancel_pending.to_owned());
    }
    MandateRow {
        id: mandate.id,
        number: mandate.number.clone(),
        what: format!(
            "{} · {}",
            engine.products.name(&mandate.product, lang == Lang::Zh),
            match mandate.pays {
                Pays::Plan => plan_name_of_engine(engine, t, lang, &mandate.product, &mandate.plan),
                Pays::Bills => fill(
                    t.a_mandate_bills,
                    &[&money(mandate.price, &mandate.currency)]
                ),
            }
        ),
        channel: engine.channel_label(&mandate.channel, lang).await,
        price: match mandate.new_price {
            Some(new_price) if mandate.state == MandateState::AwaitingConsent => {
                format!("{price} → {}", money(new_price, &mandate.currency))
            }
            _ => price,
        },
        state: state_name(t, mandate.state),
        live: mandate.state.is_live(),
        next,
        history,
        orders: orders
            .iter()
            .map(|order| MandateOrder {
                href: admin.url(&format!("/orders/{}", order.id)),
                number: order.number.clone(),
                when: pages::time(order.created_at),
                amount: money(order.amount, &order.currency),
                status: account_orders::status(t, order.status),
            })
            .collect(),
    }
}

/// The name of plan `id` of `product`, or the ID of a plan no longer configured.
fn plan_name_of_engine(engine: &Engine, t: &Text, lang: Lang, product: &str, id: &str) -> String {
    match engine.products.plan(product, id) {
        Some((_, plan)) => crate::files::account::products::plan_name(t, lang, plan),
        None => id.to_owned(),
    }
}

#[derive(Deserialize)]
pub(super) struct CancelForm {
    #[serde(default)]
    csrf: String,
}

/// `POST <admin>/users/<name>/mandates/<id>/cancel`: cancels a live mandate of the account, at
/// its channel too.
pub(super) async fn cancel(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((name, id)): Path<(String, i64)>,
    Form(form): Form<CancelForm>,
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
    let mandate = match mandates::get(&state.db, id).await {
        Ok(Some(mandate)) if mandate.user_id == user.id && mandate.state.is_live() => mandate,
        Ok(_) => {
            return user_error(
                &state,
                &admin,
                &session,
                &user,
                StatusCode::NOT_FOUND,
                t.a_mandate_not_live.to_owned(),
            )
            .await;
        }
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let engine = Engine::of(&state);
    let ended = match engine
        .cancel_mandate(&mandate, EndReason::Admin, Actor::Admin, Some(client))
        .await
    {
        Ok(ended) => ended,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let Some(ended) = ended else {
        // Ended meanwhile.
        return see_other(&format!(
            "{}#mandates",
            admin.user_url(user.username.as_str())
        ));
    };
    tracing::info!(
        by = %session.user.username,
        user = %user.username,
        mandate = mandate.id,
        channel = mandate.channel,
        "admin cancelled an auto-renewal"
    );
    if ended.signed_at.is_some() {
        engine.tell_ended(&ended).await;
    }
    let done = if ended.cancel_at.is_some() {
        "mandate-later"
    } else {
        "mandate"
    };
    see_other(&format!(
        "{}?done={done}#mandates",
        admin.user_url(user.username.as_str())
    ))
}

/// The notice after `?done=` of [`cancel`], if it is one of its.
pub(super) fn notice(t: &Text, done: &str) -> Option<String> {
    match done {
        "mandate" => Some(t.a_notice_mandate.to_owned()),
        "mandate-later" => Some(t.a_notice_mandate_later.to_owned()),
        _ => None,
    }
}
