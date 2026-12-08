//! Storage quotas in the admin UI ([`gono_server_core::quota`]).
//!
//! The user page shows what the account stores, its quota and where that comes from, and its
//! grace period, with a form for a quota of its own, which wins over its plans' and
//! `[quota] default`. The users list filters the accounts in a grace period and shows when it
//! ends. Files are never deleted here: `gono-cloud quota cleanup` does that, and the page says
//! so once a grace period ended. A change is audited as `quota.set` with [`Actor::Admin`].

use std::{collections::HashMap, net::SocketAddr};

use axum::{
    Form,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    config::QuotaConfig,
    products::{format_size, parse_size},
    quota::{self, Grace, Reason, Source, Status},
};
use serde::Deserialize;

use super::{
    admin, find_user, form_session, format_bytes, internal_error, pages, see_other, user_error,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    i18n::{Text, fill},
};

/// What the user page shows of the account's storage.
#[derive(Debug, Clone)]
pub struct QuotaPanel {
    /// What it stores.
    pub used: String,
    /// Of that, what unfinished uploads hold, when they hold any.
    pub uploads: Option<String>,
    /// Its quota, or that it has none.
    pub quota: String,
    /// Where the quota comes from.
    pub source: Option<String>,
    /// The quota of its own, as the form shows it; empty without one.
    pub own: String,
    /// Its state: read-only, its grace period, and the cleanup once that ended.
    pub notes: Vec<String>,
    /// Its grace period ended: the note is a warning.
    pub ended: bool,
}

/// The grace period of the server's quotas, `[quota] grace_days`.
fn grace_days(state: &AppState) -> u32 {
    state.dav.fs().quotas().map_or_else(
        || QuotaConfig::default().grace_days,
        |quotas| quotas.config().grace_days,
    )
}

/// Why an account is in its grace period, and until when, as a badge of the users list.
fn badge(t: &Text, grace: &Grace, now: i64) -> String {
    if grace.ended(now) {
        fill(t.a_grace_ended_badge, &[&pages::date(grace.ends_at)])
    } else {
        fill(t.a_grace_badge, &[&pages::date(grace.ends_at)])
    }
}

/// The badges of the accounts in a grace period at `now`, by account.
pub(super) async fn badges(
    state: &AppState,
    t: &Text,
    now: i64,
) -> gono_server_core::Result<HashMap<i64, String>> {
    Ok(quota::over(&state.db, grace_days(state), false, now)
        .await?
        .into_iter()
        .map(|over| (over.user_id, badge(t, &over.grace, now)))
        .collect())
}

/// The storage panel of account `user` (`username`) at `now`.
pub(super) async fn panel(
    state: &AppState,
    t: &Text,
    chinese: bool,
    user: i64,
    username: &str,
    now: i64,
) -> gono_server_core::Result<QuotaPanel> {
    let status = crate::files::account::storage::status(state, user, now).await?;
    Ok(view(state, t, chinese, &status, username, now))
}

fn view(
    state: &AppState,
    t: &Text,
    chinese: bool,
    status: &Status,
    username: &str,
    now: i64,
) -> QuotaPanel {
    let source = match &status.limit.source {
        Source::Own => Some(t.a_quota_from_admin.to_owned()),
        Source::Tier { product, tier } => Some(fill(
            t.a_quota_from_tier,
            &[&state.products.name(product, chinese), tier],
        )),
        Source::Default => Some(t.a_quota_from_default.to_owned()),
        Source::Unlimited => None,
    };
    let mut notes = Vec::new();
    if status.read_only() {
        notes.push(t.a_read_only.to_owned());
    }
    let mut ended = false;
    if let Some(grace) = status.grace {
        let template = match grace.reason {
            Reason::Quota => t.a_grace_quota,
            Reason::Service => t.a_grace_service,
            Reason::Unfunded => t.a_grace_unfunded,
        };
        notes.push(fill(
            template,
            &[&pages::date(grace.since), &pages::date(grace.ends_at)],
        ));
        if grace.ended(now) {
            ended = true;
            notes.push(fill(t.a_grace_cleanup, &[username]));
        }
    }
    QuotaPanel {
        used: format_bytes(status.usage.total()),
        uploads: (status.usage.uploads > 0)
            .then(|| fill(t.storage_uploads, &[&format_bytes(status.usage.uploads)])),
        quota: status
            .limit
            .bytes
            .map_or_else(|| t.storage_unlimited.to_owned(), format_bytes),
        source,
        own: status.own.map(format_size).unwrap_or_default(),
        notes,
        ended,
    }
}

#[derive(Deserialize)]
pub(super) struct QuotaForm {
    #[serde(default)]
    csrf: String,
    /// A size like `500 GB`; empty takes the quota of its own away.
    #[serde(default)]
    quota: String,
}

/// `POST <admin>/users/<name>/quota`: sets or takes away the account's quota of its own.
pub(super) async fn set(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(form): Form<QuotaForm>,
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
    let text = form.quota.trim();
    let bytes = if text.is_empty() {
        None
    } else {
        match parse_size(text) {
            Ok(bytes) => Some(bytes),
            Err(_) => {
                let error = session.chrome.t.a_quota_invalid.to_owned();
                return user_error(
                    &state,
                    &admin,
                    &session,
                    &user,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    error,
                )
                .await;
            }
        }
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    if let Err(err) = quota::set_own(
        &state.db,
        user.id,
        bytes,
        Actor::Admin,
        Some(client),
        Some(session.user.username.as_str()),
        pages::now(),
    )
    .await
    {
        return internal_error(&session.chrome, &err);
    }
    tracing::info!(
        by = %session.user.username,
        user = %user.username,
        bytes = ?bytes,
        "admin set the quota of an account"
    );
    see_other(&format!(
        "{}?done=quota",
        admin.user_url(user.username.as_str())
    ))
}
