//! The plugins page of the admin UI: the plugins the server runs now (their world, hash,
//! version and exports), the events waiting for product plugins and the dead letters
//! ([`gono_server_core::events`]), and which instance holds each periodic job
//! ([`gono_server_core::leases`]).
//!
//! An admin tries a waiting or dead event again (it goes out within seconds) or drops it; both
//! are recorded in the audit log of the event's account.

use axum::{
    Form,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::{self, Actor, Record},
    db,
    events::{self, Queued},
    leases,
};
use gono_server_plugins::World;

use super::{
    Admin, CsrfForm, Done, Session, admin, form_session, internal_error,
    pages::{self, PluginsPage},
    see_other, session,
};
use crate::{
    app::AppState,
    i18n::{Lang, Text, fill},
    web,
};

/// The most events of each list shown.
const SHOWN: i64 = 100;

/// A loaded plugin.
#[derive(Debug, Clone)]
pub struct PluginRow {
    /// The channel's id or the product's slug.
    pub id: String,
    /// "Payment" or "Product".
    pub world: &'static str,
    /// `1.0.0`.
    pub version: String,
    pub sha256: String,
    /// "may-buy, handle", or empty for a payment plugin.
    pub exports: String,
}

/// An event in the queue.
#[derive(Debug, Clone)]
pub struct EventRow {
    pub id: i64,
    /// "Example App" (`example-app`).
    pub product: String,
    /// `order.paid`.
    pub kind: String,
    /// The account's name and admin page, while it exists.
    pub account: Option<(String, String)>,
    /// When it happened.
    pub at: String,
    pub tries: i64,
    /// "Next try …", for a pending event.
    pub next: Option<String>,
    pub last_error: Option<String>,
}

/// A periodic job's lease.
#[derive(Debug, Clone)]
pub struct JobRow {
    pub job: String,
    pub holder: String,
    pub this: bool,
    pub until: String,
    /// The lease ran out: the next instance to run the job takes it.
    pub free: bool,
}

async fn event_rows(
    state: &AppState,
    admin: &Admin,
    t: &Text,
    list: Vec<Queued>,
) -> gono_server_core::Result<Vec<EventRow>> {
    let mut rows = Vec::with_capacity(list.len());
    for queued in list {
        let account = gono_server_core::users::by_id(&state.db, queued.user_id)
            .await?
            .map(|user| {
                let name = user.username.to_string();
                let href = admin.user_url(&name);
                (name, href)
            });
        rows.push(EventRow {
            id: queued.id,
            product: format!(
                "{} ({})",
                state.products.name(&queued.product, t.lang() == Lang::Zh),
                queued.product
            ),
            kind: queued.kind,
            account,
            at: pages::time(queued.at),
            tries: queued.attempts,
            next: (!queued.dead).then(|| fill(t.a_event_next, &[&pages::time(queued.next_at)])),
            last_error: queued.last_error,
        });
    }
    Ok(rows)
}

async fn render(
    state: &AppState,
    admin: &Admin,
    session: &Session,
    notice: Option<String>,
    error: Option<String>,
    status: StatusCode,
) -> Response {
    let t = session.chrome.t;
    let set = state.plugins.current();
    let plugins = set
        .inspections
        .iter()
        .map(|((world, id), inspection)| PluginRow {
            id: id.clone(),
            world: match world {
                World::Payment => t.a_plugin_world_payment,
                World::Product => t.a_plugin_world_product,
            },
            version: inspection.version.clone(),
            sha256: inspection.sha256.clone(),
            exports: match world {
                World::Product => set
                    .products
                    .get(id)
                    .map(|plugin| crate::plugins::exports(plugin.hooks()))
                    .unwrap_or_default(),
                World::Payment => String::new(),
            },
        })
        .collect();
    let loaded = async {
        let (pending, dead) = events::counts(&state.db).await?;
        let pending_list = events::list(&state.db, false, SHOWN).await?;
        let dead_list = events::list(&state.db, true, SHOWN).await?;
        let jobs = leases::list(&state.db).await?;
        Ok::<_, gono_server_core::Error>((pending, dead, pending_list, dead_list, jobs))
    };
    let (pending, dead, pending_list, dead_list, jobs) = match loaded.await {
        Ok(loaded) => loaded,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let more_pending = pending - pending_list.len() as i64;
    let more_dead = dead - dead_list.len() as i64;
    let (pending_rows, dead_rows) = match async {
        Ok::<_, gono_server_core::Error>((
            event_rows(state, admin, t, pending_list).await?,
            event_rows(state, admin, t, dead_list).await?,
        ))
    }
    .await
    {
        Ok(rows) => rows,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let now = db::unix_now();
    let this = leases::instance();
    let mut frame = admin.frame(session, false, false);
    frame.on_plugins = true;
    let page = PluginsPage {
        chrome: session.chrome.clone(),
        frame,
        notice,
        error,
        plugins,
        pending: pending_rows,
        more_pending: more_pending.max(0),
        dead: dead_rows,
        more_dead: more_dead.max(0),
        jobs: jobs
            .into_iter()
            .map(|lease| JobRow {
                this: lease.holder == this,
                free: lease.until <= now,
                until: pages::time(lease.until),
                holder: lease.holder,
                job: lease.job,
            })
            .collect(),
    };
    web::render(status, &page)
}

/// `GET <admin>/plugins`.
pub(super) async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(done): Query<Done>,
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
    let notice = match done.done.as_deref() {
        Some("retried") => Some(t.a_notice_event_retried.to_owned()),
        Some("discarded") => Some(t.a_notice_event_discarded.to_owned()),
        _ => None,
    };
    render(&state, &admin, &session, notice, None, StatusCode::OK).await
}

/// `POST <admin>/plugins/events/<id>/retry`.
pub(super) async fn retry(
    state: State<AppState>,
    headers: HeaderMap,
    id: Path<i64>,
    form: Form<CsrfForm>,
) -> Response {
    act(state, headers, id, form, false).await
}

/// `POST <admin>/plugins/events/<id>/discard`.
pub(super) async fn discard(
    state: State<AppState>,
    headers: HeaderMap,
    id: Path<i64>,
    form: Form<CsrfForm>,
) -> Response {
    act(state, headers, id, form, true).await
}

async fn act(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(form): Form<CsrfForm>,
    drop: bool,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match form_session(&state, &admin, &headers, &form.csrf).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let t = session.chrome.t;
    let queued = match events::get(&state.db, id).await {
        Ok(Some(queued)) => queued,
        Ok(None) => {
            let error = Some(t.a_no_such_event.to_owned());
            return render(&state, &admin, &session, None, error, StatusCode::NOT_FOUND).await;
        }
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let now = db::unix_now();
    let done = if drop {
        events::discard(&state.db, id).await
    } else {
        events::retry(&state.db, id, now).await
    };
    match done {
        Ok(true) => {}
        Ok(false) => {
            let error = Some(t.a_no_such_event.to_owned());
            return render(&state, &admin, &session, None, error, StatusCode::NOT_FOUND).await;
        }
        Err(err) => return internal_error(&session.chrome, &err),
    }
    let (kind, done) = if drop {
        ("plugin_event.discarded", "discarded")
    } else {
        ("plugin_event.retried", "retried")
    };
    let record = Record::new(queued.user_id, kind, Actor::Admin).details(serde_json::json!({
        "event": queued.id,
        "product": queued.product,
        "kind": queued.kind,
        "by": session.user.username.as_str(),
    }));
    if let Err(err) = audit::record(&state.db, &record, now).await {
        tracing::warn!(error = %err, "cannot record an admin's action on a plugin event");
    }
    tracing::info!(
        by = %session.user.username,
        event = id,
        product = %queued.product,
        action = done,
        "plugin event"
    );
    see_other(&format!("{}?done={done}", admin.url("/plugins")))
}
