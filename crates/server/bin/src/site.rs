//! Site-wide pages and endpoints of the browser UI.
//!
//! | Request | Answer |
//! |---|---|
//! | `GET /` | Redirects to the file UI, or to the admin UI when the file UI is off. |
//! | `GET /login`, `POST /login` | Sign in with the web login password (file UI only). `?next=` names a local page to return to. |
//! | `POST /logout` | Sign out (file UI only). |
//! | `POST /login/oauth/<provider>` and the pages after it | Sign in with Google or GitHub (with `[oauth.*]`): see [`crate::oauth`]. |
//! | `GET /login/two-step`, `POST /login/two-step` | The second step of every web sign-in of an account with two-step verification: a TOTP code or a recovery code. A recovery code is followed by a page that says how many are left. |
//! | `GET /login/forgot`, `POST /login/forgot`, `GET /login/reset`, `POST /login/reset` | Resetting a forgotten password with a code mailed to the account's address (file UI and `[smtp]` only): see [`crate::recovery`]. |
//! | `POST /apps/theme` | Switches the theme (system, light, dark) and returns to the page; a script asking for JSON gets the new theme instead. |
//! | `GET /apps/assets/<name>` | The stylesheet and the script, under content-hashed names, cached for a year. |
//!
//! Sign-in uses [`Web::verify_password`](crate::web::Web::verify_password): Argon2, the
//! failed-attempt limiter of the HTML pages, and app passwords never accepted. Forms carry
//! the CSRF token of [`crate::web`] and must come from this origin.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    Form,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use gono_server_core::services::{Service, Services};
use secrecy::SecretString;
use serde::Deserialize;

use crate::{
    app::AppState,
    client_ip::client_ip,
    i18n::{Text, count},
    web::{
        self, ASSETS_PATH, CSRF_COOKIE, Chrome, Message, SESSION_COOKIE, SecondStep, Started,
        Theme, Verified, page,
    },
};

/// Where the file UI lives.
pub const FILES_HOME: &str = "/apps/files/";

/// `GET /`: the file UI, or the account page for a signed-in account without the web file
/// service.
pub async fn root(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if state.files.is_some() {
        match state.web.session(&headers).await {
            Some((user, _)) if !user.services.has(Service::Files) => {
                web::see_other(crate::files::account::OVERVIEW, &[])
            }
            _ => web::see_other(FILES_HOME, &[]),
        }
    } else if let Some(admin) = &state.admin {
        web::see_other(&format!("{}/", admin.prefix()), &[])
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

/// `GET /apps/assets/<name>`.
pub async fn asset(Path(name): Path<String>) -> Response {
    let Some((content_type, body)) = web::asset(&format!("{ASSETS_PATH}{name}")) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// A local page to return to: a path on this server (not `//host`), else `None`.
pub fn local_path(value: &str) -> Option<&str> {
    let ok = value.starts_with('/')
        && !value.starts_with("//")
        && !value.starts_with("/\\")
        && !value.bytes().any(|b| b.is_ascii_control() || b == b'\\');
    ok.then_some(value)
}

/// The page a `Referer` header names, if it is on this server.
fn referer_path(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let referer = headers.get(header::REFERER)?.to_str().ok()?;
    let url = url::Url::parse(referer).ok()?;
    if url.origin() != state.base_url.origin() {
        return None;
    }
    let mut path = url.path().to_owned();
    if let Some(query) = url.query() {
        path.push('?');
        path.push_str(query);
    }
    local_path(&path).map(str::to_owned)
}

#[derive(Deserialize)]
pub struct ThemeForm {
    #[serde(default)]
    back: String,
}

/// `POST /apps/theme`: the next theme of the cycle. Not worth a CSRF token (another site could
/// only change a colour), but browsers must say it comes from this origin.
pub async fn theme(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<ThemeForm>,
) -> Response {
    if !state.web.same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let theme = Theme::from_headers(&headers).next();
    let cookie = state.web.theme_cookie(theme);
    let wants_json = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"));
    if wants_json {
        let mut response = axum::Json(serde_json::json!({ "theme": theme.name() })).into_response();
        response.headers_mut().append(header::SET_COOKIE, cookie);
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return response;
    }
    let back = referer_path(&state, &headers)
        .or_else(|| local_path(&form.back).map(str::to_owned))
        .unwrap_or_else(|| "/".to_owned());
    web::see_other(&back, &[cookie])
}

// ---------------------------------------------------------------------------------------------
// Sign-in (file UI)
// ---------------------------------------------------------------------------------------------

/// `templates/sign_in.html`.
#[derive(Template)]
#[template(path = "sign_in.html")]
struct SignInPage {
    chrome: Chrome,
    csrf: String,
    user: String,
    next: String,
    notice: Option<&'static str>,
    error: Option<&'static str>,
    /// Link to `/login/forgot`: only while mail can be sent.
    forgot: bool,
    /// The buttons of the third-party providers, which go on to `next`.
    providers: Vec<crate::oauth::Button>,
}

/// `two_step.html`: the second step of a sign-in.
#[derive(Template)]
#[template(path = "two_step.html")]
struct TwoStepPage {
    chrome: Chrome,
    csrf: String,
    username: String,
    error: Option<&'static str>,
}

page!(SignInPage, TwoStepPage);

fn two_step_form(
    state: &AppState,
    headers: &HeaderMap,
    status: StatusCode,
    username: String,
    error: Option<&'static str>,
) -> Response {
    let (csrf, cookie) = state.web.login_csrf(headers);
    let page = TwoStepPage {
        chrome: Chrome::for_request(headers),
        csrf,
        username,
        error,
    };
    let mut response = web::render(status, &page);
    response.headers_mut().append(header::SET_COOKIE, cookie);
    response
}

/// The page that says a sign-in waiting for its second step is gone.
fn two_step_expired(state: &AppState, headers: &HeaderMap) -> Response {
    let chrome = Chrome::for_request(headers);
    let t = chrome.t;
    let mut response = Message::new(
        chrome,
        t.two_step_expired,
        t.two_step_expired,
        t.two_step_expired_lead,
    )
    .respond(StatusCode::NOT_FOUND);
    response
        .headers_mut()
        .append(header::SET_COOKIE, state.web.two_step_removal());
    response
}

/// `GET /login/two-step`.
pub async fn two_step_page(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match state.web.pending_user(&headers) {
        Some(username) => two_step_form(&state, &headers, StatusCode::OK, username, None),
        None => two_step_expired(&state, &headers),
    }
}

#[derive(Deserialize)]
pub struct TwoStepForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    code: String,
}

/// `POST /login/two-step`.
pub async fn two_step(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<TwoStepForm>,
) -> Response {
    if !state.web.same_origin(&headers) {
        return blocked(&headers, |t| t.from_other_site);
    }
    let Some(username) = state.web.pending_user(&headers) else {
        return two_step_expired(&state, &headers);
    };
    let t = Chrome::for_request(&headers).t;
    if !state.web.check_login_csrf(&headers, &form.csrf) {
        return two_step_form(
            &state,
            &headers,
            StatusCode::FORBIDDEN,
            username,
            Some(t.form_expired_sign_in),
        );
    }
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    match state.web.second_step(client, &headers, &form.code).await {
        SecondStep::Ok {
            token,
            next,
            recovery_left,
        } => {
            let cookies = [
                state.web.session_cookie(&token),
                state.web.removal_cookie(CSRF_COOKIE),
                state.web.two_step_removal(),
            ];
            // An identity waiting in this browser is bound first, if the user wants it.
            let next = crate::oauth::after_password(&state, &headers, &next);
            let Some(left) = recovery_left else {
                return web::see_other(&next, &cookies);
            };
            // A recovery code: say so, and how many are left, before going on
            // (`docs/connect-protocol.md`, 13.4).
            tracing::info!(%client, user = %username, left, "signed in with a recovery code");
            let chrome = Chrome::for_request(&headers);
            let t = chrome.t;
            let lead = count(t.recovery_left_one, t.recovery_left_many, left, &[]);
            let mut page = Message::new(chrome, t.recovery_signed_in, t.recovery_signed_in, &lead);
            page.note = Some(t.recovery_left_note.to_owned());
            page.link = Some((next, t.continue_on.to_owned()));
            let mut response = page.respond(StatusCode::OK);
            for cookie in cookies {
                response.headers_mut().append(header::SET_COOKIE, cookie);
            }
            response
        }
        SecondStep::Wrong => two_step_form(
            &state,
            &headers,
            StatusCode::FORBIDDEN,
            username,
            Some(t.two_step_wrong),
        ),
        SecondStep::Locked => two_step_form(
            &state,
            &headers,
            StatusCode::TOO_MANY_REQUESTS,
            username,
            Some(t.two_step_locked),
        ),
        SecondStep::Expired => two_step_expired(&state, &headers),
        SecondStep::RateLimited(wait) => {
            web::too_many_attempts(Chrome::for_request(&headers), wait)
        }
        SecondStep::Unavailable => web::unavailable(Chrome::for_request(&headers)),
    }
}

#[derive(Deserialize)]
pub struct LoginQuery {
    next: Option<String>,
    done: Option<String>,
}

/// Where to go after signing in.
fn after_sign_in(next: Option<&str>) -> String {
    next.and_then(local_path)
        .filter(|path| *path != "/login")
        .unwrap_or(FILES_HOME)
        .to_owned()
}

/// Where a signed-in account goes from the sign-in page: `next` when it names a page of this
/// site, otherwise the file UI, or the account page for an account without the web file
/// service, rather than a page that only says the service is off. The sign-in form carries the
/// file UI as its default target, which counts as no page chosen.
pub(crate) fn landing(next: Option<&str>, services: Services) -> String {
    match next
        .and_then(local_path)
        .filter(|path| *path != "/login" && *path != FILES_HOME)
    {
        Some(path) => path.to_owned(),
        None if services.has(Service::Files) => FILES_HOME.to_owned(),
        None => format!("{}/", crate::files::account::ACCOUNT),
    }
}

fn sign_in_form(
    state: &AppState,
    headers: &HeaderMap,
    status: StatusCode,
    user: &str,
    next: &str,
    message: (Option<&'static str>, Option<&'static str>),
) -> Response {
    let (csrf, cookie) = state.web.login_csrf(headers);
    let mut chrome = Chrome::for_request(headers);
    chrome.files = true;
    chrome.here = "/login".to_owned();
    chrome.form_action = crate::oauth::form_origins(state);
    let page = SignInPage {
        providers: crate::oauth::sign_in_buttons(state, chrome.t, next),
        chrome,
        csrf,
        user: user.to_owned(),
        next: next.to_owned(),
        notice: message.0,
        error: message.1,
        forgot: state.email().is_some(),
    };
    let mut response = web::render(status, &page);
    response.headers_mut().append(header::SET_COOKIE, cookie);
    response
}

fn files_off() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// `GET /login`.
pub async fn login_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Response {
    if state.files.is_none() {
        return files_off();
    }
    if let Some((user, _)) = state.web.session(&headers).await {
        return web::see_other(&landing(query.next.as_deref(), user.services), &[]);
    }
    let t = Chrome::for_request(&headers).t;
    let notice = match query.done.as_deref() {
        Some("signed-out") => Some(t.signed_out),
        Some("password-reset") => Some(t.notice_password_reset),
        _ => None,
    };
    let next = after_sign_in(query.next.as_deref());
    sign_in_form(&state, &headers, StatusCode::OK, "", &next, (notice, None))
}

#[derive(Deserialize)]
pub struct LoginForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    next: String,
}

/// The refusal of a form sent from another site.
pub fn blocked(headers: &HeaderMap, lead: fn(&Text) -> &'static str) -> Response {
    let chrome = Chrome::for_request(headers);
    let t = chrome.t;
    Message::new(chrome, t.request_blocked, t.request_blocked, lead(t))
        .respond(StatusCode::FORBIDDEN)
}

/// `POST /login`.
pub async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    if state.files.is_none() {
        return files_off();
    }
    if !state.web.same_origin(&headers) {
        return blocked(&headers, |t| t.from_other_site);
    }
    let t = Chrome::for_request(&headers).t;
    let user = form.user.trim().to_owned();
    let next = after_sign_in(Some(&form.next));
    if !state.web.check_login_csrf(&headers, &form.csrf) {
        return sign_in_form(
            &state,
            &headers,
            StatusCode::FORBIDDEN,
            &user,
            &next,
            (None, Some(t.form_expired_sign_in)),
        );
    }
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    match state
        .web
        .verify_password(client, &user, SecretString::from(form.password))
        .await
    {
        Verified::Ok(account) => {
            let next = landing(Some(&form.next), account.services);
            match state.web.start_session(client, &account, &next).await {
                Started::Session(token) => web::see_other(
                    &crate::oauth::after_password(&state, &headers, &next),
                    &[
                        state.web.session_cookie(&token),
                        state.web.removal_cookie(CSRF_COOKIE),
                    ],
                ),
                Started::SecondStep(cookie) => web::see_other(web::TWO_STEP_PATH, &[cookie]),
                Started::Unavailable => web::unavailable(Chrome::for_request(&headers)),
            }
        }
        Verified::Invalid => sign_in_form(
            &state,
            &headers,
            StatusCode::FORBIDDEN,
            &user,
            &next,
            (None, Some(t.wrong_password)),
        ),
        Verified::DeletionPending { user_id, until } => {
            tracing::info!(%client, user = %user, "password sign-in of an account waiting for its deletion");
            crate::signup::deletion_pending(
                &state,
                &headers,
                user_id,
                until,
                crate::signup::SignedInWith::Password,
            )
        }
        Verified::RateLimited(wait) => web::too_many_attempts(Chrome::for_request(&headers), wait),
        Verified::Unavailable => web::unavailable(Chrome::for_request(&headers)),
    }
}

#[derive(Deserialize)]
pub struct CsrfForm {
    #[serde(default)]
    csrf: String,
}

/// `POST /logout`.
pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<CsrfForm>,
) -> Response {
    if state.files.is_none() {
        return files_off();
    }
    if !state.web.same_origin(&headers) {
        return blocked(&headers, |t| t.from_other_site);
    }
    if let Some((_, token)) = state.web.session(&headers).await {
        if !state.web.check_session_csrf(&token, &form.csrf) {
            return blocked(&headers, |t| t.form_expired);
        }
        state.web.sign_out(&token).await;
    }
    web::see_other(
        "/login?done=signed-out",
        &[state.web.removal_cookie(SESSION_COOKIE)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_paths_are_followed() {
        assert_eq!(local_path("/apps/files/a?x=1"), Some("/apps/files/a?x=1"));
        assert_eq!(local_path("//evil.example/"), None);
        assert_eq!(local_path("/\\evil.example"), None);
        assert_eq!(local_path("https://evil.example/"), None);
        assert_eq!(local_path("/a\nb"), None);
        assert_eq!(local_path(""), None);
        assert_eq!(after_sign_in(Some("//evil")), FILES_HOME);
        assert_eq!(after_sign_in(Some("/login")), FILES_HOME);
        assert_eq!(after_sign_in(None), FILES_HOME);
        assert_eq!(after_sign_in(Some("/account/")), "/account/");
    }

    #[test]
    fn accounts_without_the_file_ui_land_on_their_account_page() {
        use gono_server_core::services::{Service, Services};
        let all = Services::ALL;
        let no_files = Services::ALL.with(Service::Files, false);
        assert_eq!(landing(None, all), FILES_HOME);
        assert_eq!(landing(Some(FILES_HOME), all), FILES_HOME);
        // The form's default target counts as none chosen.
        assert_eq!(landing(None, no_files), "/account/");
        assert_eq!(landing(Some(FILES_HOME), no_files), "/account/");
        assert_eq!(landing(Some("//evil"), no_files), "/account/");
        // A page of its own is followed, whatever the services.
        assert_eq!(landing(Some("/account/s3"), no_files), "/account/s3");
        assert_eq!(
            landing(Some("/apps/files/Photos/"), all),
            "/apps/files/Photos/"
        );
    }
}
