//! The batches of activation codes in the admin UI ([`gono_server_core::codes`]).
//!
//! The codes page lists every batch with how many of its codes were redeemed, and disables a
//! batch (its unused codes are refused from then on) or enables it again. It looks one code up
//! as well: its batch, and whether and by which account it was redeemed. The code is sent with
//! a POST, so that it stays out of URLs and logs; looking it up redeems nothing.
//!
//! Batches are made with the command line only (`gono-cloud codes create`), which prints their
//! codes once: the server keeps only their digests, so the admin UI never shows a code it was
//! not given.

use axum::{
    Form,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    codes::{self, Batch, Code},
    db, users,
};
use serde::Deserialize;

use super::{
    Admin, CsrfForm, Done, Session, admin, form_session, internal_error,
    pages::{self, CodesPage},
    see_other, session,
};
use crate::{
    app::AppState,
    files::account::products::{offered, plan_name_of},
    i18n::{Lang, Text, fill},
    web,
};

/// One batch on the codes page.
#[derive(Debug, Clone)]
pub struct BatchRow {
    /// Its name, which the URLs of its actions carry.
    pub name: String,
    /// "Example App · Yearly".
    pub what: String,
    /// "3 of 100".
    pub redeemed: String,
    /// "Made 2026-12-07 with the command line".
    pub made: String,
    /// "Disabled 2026-12-07", while it is.
    pub disabled: Option<String>,
}

impl BatchRow {
    fn new(state: &AppState, t: &Text, batch: &Batch) -> Self {
        Self {
            name: batch.name.clone(),
            what: format!(
                "{} · {}",
                state.products.name(&batch.product, t.lang() == Lang::Zh),
                plan_name_of(state, t, t.lang(), &batch.product, &batch.plan)
            ),
            redeemed: fill(
                t.a_batch_redeemed_of,
                &[&batch.redeemed.to_string(), &batch.size.to_string()],
            ),
            made: fill(
                t.a_batch_made,
                &[&pages::date(batch.created_at), &batch.created_by],
            ),
            disabled: batch
                .disabled_at
                .map(|at| fill(t.a_batch_disabled_on, &[&pages::date(at)])),
        }
    }
}

/// What the page says of the code an admin looked up.
#[derive(Debug, Clone)]
pub struct LookedUp {
    /// The code, in groups.
    pub code: String,
    /// Its batch; `None` if no batch has it.
    pub batch: Option<BatchRow>,
    /// "Not redeemed", "Redeemed …" or that no batch has it.
    pub status: String,
    /// The account that redeemed it: its name and page.
    pub account: Option<(String, String)>,
    /// It was redeemed by an account deleted since.
    pub account_deleted: bool,
}

/// The form of `POST <admin>/codes/look-up`.
#[derive(Deserialize)]
pub(super) struct LookUpForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    code: String,
}

/// What the codes page shows besides the batches.
#[derive(Default)]
struct Shown {
    notice: Option<String>,
    error: Option<String>,
    looked_up: Option<LookedUp>,
}

/// The codes page with `shown`, answered with `status`.
async fn render(
    state: &AppState,
    admin: &Admin,
    session: &Session,
    shown: Shown,
    status: StatusCode,
) -> Response {
    let batches = match codes::list(&state.db).await {
        Ok(batches) => batches,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let t = session.chrome.t;
    let mut frame = admin.frame(session, false, false);
    frame.on_codes = true;
    let page = CodesPage {
        chrome: session.chrome.clone(),
        frame,
        notice: shown.notice,
        error: shown.error,
        offered: offered(state),
        batches: batches
            .iter()
            .map(|batch| BatchRow::new(state, t, batch))
            .collect(),
        looked_up: shown.looked_up,
    };
    web::render(status, &page)
}

/// `GET <admin>/codes`.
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
        Some("disabled") => Some(t.a_notice_batch_disabled.to_owned()),
        Some("enabled") => Some(t.a_notice_batch_enabled.to_owned()),
        _ => None,
    };
    let shown = Shown {
        notice,
        ..Shown::default()
    };
    render(&state, &admin, &session, shown, StatusCode::OK).await
}

/// `POST <admin>/codes/look-up`: what became of the code typed. Changes nothing.
pub(super) async fn look_up(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<LookUpForm>,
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
    let Some(code) = Code::parse(&form.code) else {
        let shown = Shown {
            error: Some(t.a_code_malformed.to_owned()),
            ..Shown::default()
        };
        return render(&state, &admin, &session, shown, StatusCode::BAD_REQUEST).await;
    };
    let status = match codes::look_up(&state.db, &code).await {
        Ok(status) => status,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let looked_up = match status {
        None => LookedUp {
            code: code.grouped(),
            batch: None,
            status: t.a_code_unknown.to_owned(),
            account: None,
            account_deleted: false,
        },
        Some(status) => {
            let account = match status.redeemed_by {
                Some(id) => match users::by_id(&state.db, id).await {
                    Ok(user) => user.map(|user| {
                        let name = user.username.to_string();
                        let href = admin.user_url(&name);
                        (name, href)
                    }),
                    Err(err) => return internal_error(&session.chrome, &err),
                },
                None => None,
            };
            LookedUp {
                code: code.grouped(),
                batch: Some(BatchRow::new(&state, t, &status.batch)),
                status: status.redeemed_at.map_or_else(
                    || t.a_code_not_redeemed.to_owned(),
                    |at| fill(t.a_code_redeemed_on, &[&pages::time(at)]),
                ),
                account_deleted: status.redeemed_at.is_some() && account.is_none(),
                account,
            }
        }
    };
    let shown = Shown {
        looked_up: Some(looked_up),
        ..Shown::default()
    };
    render(&state, &admin, &session, shown, StatusCode::OK).await
}

/// `POST <admin>/codes/<batch>/disable`.
pub(super) async fn disable(
    state: State<AppState>,
    headers: HeaderMap,
    batch: Path<String>,
    form: Form<CsrfForm>,
) -> Response {
    set_disabled(state, headers, batch, form, true).await
}

/// `POST <admin>/codes/<batch>/enable`.
pub(super) async fn enable(
    state: State<AppState>,
    headers: HeaderMap,
    batch: Path<String>,
    form: Form<CsrfForm>,
) -> Response {
    set_disabled(state, headers, batch, form, false).await
}

async fn set_disabled(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(form): Form<CsrfForm>,
    disabled: bool,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match form_session(&state, &admin, &headers, &form.csrf).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    match codes::set_disabled(&state.db, &name, disabled, db::unix_now()).await {
        Ok(Some(batch)) => {
            tracing::info!(
                by = %session.user.username,
                batch = %batch.name,
                disabled,
                "admin changed a batch of activation codes"
            );
            let done = if disabled { "disabled" } else { "enabled" };
            see_other(&admin.url(&format!("/codes?done={done}")))
        }
        Ok(None) => {
            let shown = Shown {
                error: Some(session.chrome.t.a_no_such_batch.to_owned()),
                ..Shown::default()
            };
            render(&state, &admin, &session, shown, StatusCode::NOT_FOUND).await
        }
        Err(err) => internal_error(&session.chrome, &err),
    }
}
