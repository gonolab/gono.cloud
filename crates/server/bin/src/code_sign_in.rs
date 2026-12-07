//! Signing in on the web with a code mailed to the account's email address, and signing up with
//! an address no account has (`[sign_in] email_code`, `email_signup`;
//! `gono_server_core::sign_in_codes`).
//!
//! | Request | Answer |
//! |---|---|
//! | `GET /login/code` | The address form. `?next=` names the local page to go on to. |
//! | `POST /login/code` | Mails a code to the address, bound to this browser, and answers with the code form. |
//! | `POST /login/code/verify` | Checks the code: signs in to the account of the address, leads to the page that undoes its deletion, or keeps the address for the sign-up form. |
//! | `GET /login/code/signup`, `POST /login/code/signup` | Creates an account with the address the code proved, while `email_signup` is on. |
//!
//! The pages exist while `email_code` is on, the web file UI is, and mail can be sent with the
//! key the codes are keyed with ([`AppState::email`]); otherwise they answer `404` and the
//! sign-in pages offer no button for them. The sign-in pages of the file UI and of Login Flow
//! (the consent page of a device that signs in) offer it; the admin UI's does not.
//!
//! - **Nothing to enumerate.** Whoever asks gets the same page, "if this address can sign in
//!   here, a code was sent", and the lookup, the code and the mail happen on a task of their
//!   own after the page is answered. With `email_signup` every valid address gets a code; without
//!   it only an address an enabled account has, or one that waits for its deletion. Requests are
//!   limited per client ([`Web::allow_code_request`](crate::web::Web::allow_code_request)) and,
//!   through the limits of codes, per address, client network and server.
//! - **Bound to the browser that asked**, by the [`CODE_COOKIE`]: only a form that brings it
//!   reaches the code, so a stranger who asks for codes for someone's address can neither try
//!   nor end the owner's. Every failed try counts in the failed-attempt limiter of the sign-in
//!   pages, and a code takes a few tries at most.
//! - **What a right code does**: an enabled account of the address signs in as after its
//!   password, so two-step verification still asks for its second step; without one, the new
//!   session is confirmed as after a fresh third-party sign-in. An account that waits for its
//!   deletion gets the page that undoes it ([`crate::signup::deletion_pending`]); a disabled
//!   one is told so. An address no account has leads to the sign-up form while `email_signup`
//!   is on: the address waits [`PROVEN_TTL_SECS`] in memory for the browser of the cookie, and
//!   the account is made with it (`created_via = 'email'`) as the other sign-ups are made
//!   ([`crate::signup`]): a username to choose, the terms, the daily caps.
//! - **Audit.** A sign-in records `signed_in` with `method: "email_code"`; a sign-up
//!   `account.created` with `via: "email"`. Both carry the client address, never the email
//!   address, and log lines name the account, never the address.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
};

use askama::Template;
use axum::{
    Form,
    extract::{ConnectInfo, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use gono_server_core::{
    Username, db,
    email::{self, Key},
    secret,
    sign_in_codes::{self, Binding, Channel, NewCode, Requester, Used},
    users::{self, CreatedVia, EmailSignedUp, User},
};
use serde::Deserialize;

use crate::{
    app::AppState,
    client_ip::client_ip,
    i18n::{Lang, fill},
    mail::{self, Mailer},
    oauth,
    signup::{self, Fields, SignedInWith, after_signup, local_next},
    site,
    web::{self, CODE_COOKIE, CSRF_COOKIE, Chrome, FirstStep, Message, Started, page},
};

/// Where the pages live.
pub const PATH: &str = "/login/code";

/// How long an address a code proved waits for its sign-up, in seconds.
pub const PROVEN_TTL_SECS: i64 = 10 * 60;

/// Addresses waiting for their sign-up at most.
const MAX_PROVEN: usize = 1000;

/// An address a code proved, waiting for its sign-up.
#[derive(Debug, Clone)]
struct Proven {
    address: String,
    until: i64,
}

/// Email code sign-in, while `[sign_in] email_code` is on.
#[derive(Debug, Default)]
pub struct CodeSignIn {
    /// `[sign_in] email_signup`: an address no account has may sign up.
    signup: bool,
    /// The addresses codes proved that no account has, by the digest of the browser's
    /// [`CODE_COOKIE`].
    proven: Mutex<HashMap<[u8; 32], Proven>>,
}

impl CodeSignIn {
    /// Sign-in with codes; sign-up with them too if `signup`.
    pub fn new(signup: bool) -> Self {
        Self {
            signup,
            proven: Mutex::default(),
        }
    }

    fn keep(&self, cookie: &str, address: String, now: i64) {
        let mut proven = self.proven.lock().unwrap_or_else(PoisonError::into_inner);
        proven.retain(|_, entry| entry.until > now);
        if proven.len() >= MAX_PROVEN {
            proven.clear();
        }
        proven.insert(
            secret::digest(cookie),
            Proven {
                address,
                until: now + PROVEN_TTL_SECS,
            },
        );
    }

    fn proven(&self, cookie: &str, now: i64) -> Option<String> {
        self.proven
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&secret::digest(cookie))
            .filter(|entry| entry.until > now)
            .map(|entry| entry.address.clone())
    }

    fn forget(&self, cookie: &str) {
        self.proven
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&secret::digest(cookie));
    }
}

/// Email code sign-in, the mailer and the key of the codes, while the pages exist.
fn offered(state: &AppState) -> Option<(&CodeSignIn, Arc<dyn Mailer>, Key)> {
    state.files.as_ref()?;
    let codes = state.code_sign_in.as_deref()?;
    let (mailer, key) = state.email()?;
    Some((codes, mailer, key))
}

/// The button of the sign-in pages that goes on to `next`, while the pages exist and `next`
/// is not a page of the admin UI.
pub fn sign_in_button(
    state: &AppState,
    t: &crate::i18n::Text,
    next: &str,
) -> Option<oauth::Button> {
    offered(state)?;
    if oauth::is_admin_page(state, next) {
        return None;
    }
    Some(oauth::Button {
        action: format!("{PATH}?next={}", crate::files::view::encode_query(next)),
        label: t.code_button.to_owned(),
        link: true,
    })
}

/// `templates/code_sign_in.html`.
#[derive(Template)]
#[template(path = "code_sign_in.html")]
struct CodePage {
    chrome: Chrome,
    csrf: String,
    lead: &'static str,
    next: String,
    /// The sign-in page to go back to.
    back: String,
    /// The address form again, going on to the same page.
    restart: String,
    address: String,
    /// The code form (a code was asked for `address`), rather than the address form.
    code_step: bool,
    notice: Option<String>,
    error: Option<String>,
}

page!(CodePage);

/// What [`code_page`] shows.
struct Shown<'a> {
    address: &'a str,
    next: &'a str,
    code_step: bool,
    notice: Option<String>,
    error: Option<String>,
}

fn code_page(
    state: &AppState,
    codes: &CodeSignIn,
    headers: &HeaderMap,
    status: StatusCode,
    shown: Shown<'_>,
) -> Response {
    let (csrf, cookie) = state.web.login_csrf(headers);
    let chrome = Chrome::for_request(headers);
    let t = chrome.t;
    let page = CodePage {
        csrf,
        lead: if codes.signup {
            t.code_lead_signup
        } else {
            t.code_lead
        },
        next: shown.next.to_owned(),
        back: oauth::sign_in_page(state, shown.next),
        restart: format!(
            "{PATH}?next={}",
            crate::files::view::encode_query(shown.next)
        ),
        address: shown.address.to_owned(),
        code_step: shown.code_step,
        notice: shown.notice,
        error: shown.error,
        chrome,
    };
    let mut response = web::render(status, &page);
    response.headers_mut().append(header::SET_COOKIE, cookie);
    response
}

#[derive(Deserialize)]
pub struct NextQuery {
    #[serde(default)]
    next: String,
}

/// `GET /login/code`.
pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<NextQuery>,
) -> Response {
    let Some((codes, _, _)) = offered(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let next = local_next(&query.next);
    if let Some((user, _)) = state.web.session(&headers).await {
        return web::see_other(&site::landing(Some(&next), user.services), &[]);
    }
    let shown = Shown {
        address: "",
        next: &next,
        code_step: false,
        notice: None,
        error: None,
    };
    code_page(&state, codes, &headers, StatusCode::OK, shown)
}

#[derive(Deserialize)]
pub struct SendForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    address: String,
    #[serde(default)]
    next: String,
}

/// `POST /login/code`.
pub async fn send(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<SendForm>,
) -> Response {
    let Some((codes, mailer, key)) = offered(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !state.web.same_origin(&headers) {
        return site::blocked(&headers, |t| t.from_other_site);
    }
    let chrome = Chrome::for_request(&headers);
    let t = chrome.t;
    let next = local_next(&form.next);
    let typed = form.address.trim();
    let again = |status: StatusCode, error: &str| {
        let shown = Shown {
            address: typed,
            next: &next,
            code_step: false,
            notice: None,
            error: Some(error.to_owned()),
        };
        code_page(&state, codes, &headers, status, shown)
    };
    if !state.web.check_login_csrf(&headers, &form.csrf) {
        return again(StatusCode::FORBIDDEN, t.form_expired_sign_in);
    }
    let Some(address) = email::normalize_address(typed) else {
        return again(StatusCode::UNPROCESSABLE_ENTITY, t.err_code_address);
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    if let Err(wait) = state.web.allow_code_request(client) {
        return crate::recovery::too_many_requests(chrome, wait);
    }
    // The code is bound to this browser; the cookie goes out whether or not a code is made.
    let (value, cookie) = state.web.code_cookie(&headers);
    let requester = Requester::new(&key, &value, client);
    let task = Send {
        pool: state.db.clone(),
        key,
        mailer,
        base_url: state.base_url.clone(),
        lang: chrome.lang,
        client,
        signup: codes.signup,
    };
    let to = address.clone();
    tokio::spawn(async move { task.run(&requester, &to).await });
    let shown = Shown {
        address: &address,
        next: &next,
        code_step: true,
        notice: Some(fill(t.code_sent, &[&address])),
        error: None,
    };
    let mut response = code_page(&state, codes, &headers, StatusCode::OK, shown);
    response.headers_mut().append(header::SET_COOKIE, cookie);
    response
}

/// What mailing a code needs, on a task of its own.
struct Send {
    pool: db::Pool,
    key: Key,
    mailer: Arc<dyn Mailer>,
    base_url: Arc<url::Url>,
    lang: Lang,
    client: IpAddr,
    signup: bool,
}

impl Send {
    /// Mails a code bound to `requester` to `address`, if it may sign in or sign up. Nothing
    /// of it reaches the page.
    async fn run(self, requester: &Requester, address: &str) {
        let client = self.client;
        let account = match sign_in_codes::account(&self.pool, Channel::Email, address).await {
            Ok(account) => account,
            Err(err) => {
                tracing::error!(error = %err, "sign-in code lookup failed");
                return;
            }
        };
        let now = db::unix_now();
        match &account {
            Some(user) if !user.enabled && !waits_for_deletion(user, now) => {
                tracing::info!(%client, user = %user.username, "no sign-in code sent: the account is disabled");
                return;
            }
            None if !self.signup => {
                tracing::info!(%client, "no sign-in code sent: no account has the address");
                return;
            }
            _ => {}
        }
        let code = match sign_in_codes::send_code(
            &self.pool,
            &self.key,
            Channel::Email,
            address,
            requester,
            now,
        )
        .await
        {
            Ok(NewCode::Code(code)) => code,
            Ok(NewCode::TooSoon(_) | NewCode::DailyLimit) => {
                tracing::info!(%client, "no sign-in code sent: a limit of the address, the client network or the server is reached");
                return;
            }
            Err(err) => {
                tracing::error!(error = %err, "cannot make a sign-in code");
                return;
            }
        };
        let message = mail::sign_in_code(self.lang, &self.base_url, &code.code);
        match self
            .mailer
            .send(address, &message.subject, &message.text)
            .await
        {
            Ok(()) => match &account {
                Some(user) => {
                    tracing::info!(%client, user = %user.username, "sign-in code sent");
                }
                None => tracing::info!(%client, "sign-up code sent"),
            },
            Err(err) => {
                tracing::warn!(error = %err, "cannot send a sign-in code");
                if let Err(err) = sign_in_codes::discard(&self.pool, code.id, db::unix_now()).await
                {
                    tracing::warn!(error = %err, "cannot end an unsent code");
                }
            }
        }
    }
}

/// Whether `user` is disabled until its deletion, which it may still undo.
fn waits_for_deletion(user: &User, now: i64) -> bool {
    user.deleting_at.is_some_and(|until| until > now)
}

#[derive(Deserialize)]
pub struct VerifyForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    address: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    next: String,
}

/// `POST /login/code/verify`.
pub async fn verify(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<VerifyForm>,
) -> Response {
    let Some((codes, _, key)) = offered(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !state.web.same_origin(&headers) {
        return site::blocked(&headers, |t| t.from_other_site);
    }
    let chrome = Chrome::for_request(&headers);
    let t = chrome.t;
    let next = local_next(&form.next);
    let typed = form.address.trim();
    let again = |status: StatusCode, error: &str| {
        let shown = Shown {
            address: typed,
            next: &next,
            code_step: true,
            notice: None,
            error: Some(error.to_owned()),
        };
        code_page(&state, codes, &headers, status, shown)
    };
    if !state.web.check_login_csrf(&headers, &form.csrf) {
        return again(StatusCode::FORBIDDEN, t.form_expired_sign_in);
    }
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    if let Some(wait) = state.web.rate_limited(client) {
        return web::too_many_attempts(chrome, wait);
    }
    let cookie = state.web.code_cookie_value(&headers);
    let address = email::normalize_address(typed);
    let code = email::parse_code(&form.code);
    let (Some(cookie), Some(address), Some(code)) = (cookie, address, code) else {
        state.web.record_failure(client);
        return again(StatusCode::FORBIDDEN, t.code_expired);
    };
    let now = db::unix_now();
    let used = sign_in_codes::use_code(
        &state.db,
        &key,
        Channel::Email,
        &address,
        &Binding::new(&key, &cookie),
        &code,
        Some(client),
        now,
    )
    .await;
    let removal = state.web.removal_cookie(CODE_COOKIE);
    match used {
        Ok(Used::Account(user)) if user.enabled => {
            let to = site::landing(Some(&next), user.services);
            match state
                .web
                .start_session_after(client, &user, &to, FirstStep::EmailCode)
                .await
            {
                Started::Session(token) => web::see_other(
                    &oauth::after_password(&state, &headers, &to),
                    &[
                        state.web.session_cookie(&token),
                        state.web.removal_cookie(CSRF_COOKIE),
                        removal,
                    ],
                ),
                Started::SecondStep(cookie) => {
                    web::see_other(web::TWO_STEP_PATH, &[cookie, removal])
                }
                Started::Unavailable => web::unavailable(chrome),
            }
        }
        Ok(Used::Account(user)) if waits_for_deletion(&user, now) => {
            tracing::info!(%client, user = %user.username, "code sign-in of an account waiting for its deletion");
            let mut response = signup::deletion_pending(
                &state,
                &headers,
                user.id,
                user.deleting_at.unwrap_or_default(),
                SignedInWith::EmailCode,
            );
            response.headers_mut().append(header::SET_COOKIE, removal);
            response
        }
        Ok(Used::Account(user)) => {
            tracing::info!(%client, user = %user.username, "code sign-in of a disabled account refused");
            let mut page = Message::new(chrome, t.code_title, t.code_title, t.code_disabled);
            page.link = Some(("/login".to_owned(), t.oauth_back.to_owned()));
            with_cookie(page.respond(StatusCode::FORBIDDEN), removal)
        }
        Ok(Used::NoAccount) if codes.signup => {
            codes.keep(&cookie, address, now);
            // The cookie lives on for the sign-up form.
            let (_, kept) = state.web.code_cookie(&headers);
            web::see_other(&signup_path(&next), &[kept])
        }
        Ok(Used::NoAccount) => {
            tracing::info!(%client, "code sign-in of an address no account has");
            let mut page = Message::new(
                chrome,
                t.code_no_account,
                t.code_no_account,
                t.code_no_account_lead,
            );
            page.link = Some((oauth::sign_in_page(&state, &next), t.oauth_back.to_owned()));
            with_cookie(page.respond(StatusCode::NOT_FOUND), removal)
        }
        Ok(Used::Wrong(left)) => {
            state.web.record_failure(client);
            tracing::info!(%client, "rejected sign-in code");
            let error = if left > 0 {
                t.code_wrong
            } else {
                t.code_expired
            };
            again(StatusCode::FORBIDDEN, error)
        }
        Ok(Used::Expired) => {
            state.web.record_failure(client);
            tracing::info!(%client, "sign-in code tried with none waiting");
            again(StatusCode::FORBIDDEN, t.code_expired)
        }
        Err(err) => {
            tracing::error!(error = %err, "cannot check a sign-in code");
            web::unavailable(chrome)
        }
    }
}

fn with_cookie(mut response: Response, cookie: HeaderValue) -> Response {
    response.headers_mut().append(header::SET_COOKIE, cookie);
    response
}

/// The sign-up form that goes on to `next`.
fn signup_path(next: &str) -> String {
    format!(
        "{PATH}/signup?next={}",
        crate::files::view::encode_query(next)
    )
}

/// The page that says the proven address is gone: ask for a new code.
fn signup_expired(
    state: &AppState,
    codes: &CodeSignIn,
    headers: &HeaderMap,
    next: &str,
    error: &str,
) -> Response {
    let shown = Shown {
        address: "",
        next,
        code_step: false,
        notice: None,
        error: Some(error.to_owned()),
    };
    code_page(state, codes, headers, StatusCode::NOT_FOUND, shown)
}

/// The address this browser proved, waiting for its sign-up, and the browser's cookie.
fn waiting(state: &AppState, codes: &CodeSignIn, headers: &HeaderMap) -> Option<(String, String)> {
    let cookie = state.web.code_cookie_value(headers)?;
    let address = codes.proven(&cookie, db::unix_now())?;
    Some((address, cookie))
}

/// `GET /login/code/signup`.
pub async fn signup_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<NextQuery>,
) -> Response {
    let Some((codes, _, _)) = offered(&state).filter(|(codes, ..)| codes.signup) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let next = local_next(&query.next);
    let t = Chrome::for_request(&headers).t;
    let Some((address, _)) = waiting(&state, codes, &headers) else {
        return signup_expired(&state, codes, &headers, &next, t.code_signup_expired);
    };
    let username = users::generated_username(CreatedVia::Email);
    let fields = Fields {
        action: SIGNUP_ACTION,
        lead: fill(t.signup_lead_email, &[&address]),
        username: username.as_str(),
        display_name: username.as_str(),
        next: &next,
    };
    signup::signup_form(&state, &headers, &fields, StatusCode::OK, None)
}

/// Where the sign-up form posts.
const SIGNUP_ACTION: &str = "/login/code/signup";

#[derive(Deserialize)]
pub struct SignupForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    terms: Option<String>,
    #[serde(default)]
    next: String,
}

/// `POST /login/code/signup`.
pub async fn signup(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<SignupForm>,
) -> Response {
    let Some((codes, _, _)) = offered(&state).filter(|(codes, ..)| codes.signup) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !state.web.same_origin(&headers) {
        return site::blocked(&headers, |t| t.from_other_site);
    }
    let next = local_next(&form.next);
    let t = Chrome::for_request(&headers).t;
    let Some((address, cookie)) = waiting(&state, codes, &headers) else {
        return signup_expired(&state, codes, &headers, &next, t.code_signup_expired);
    };
    let lead = fill(t.signup_lead_email, &[&address]);
    let again = |status: StatusCode, error: &str| {
        let fields = Fields {
            action: SIGNUP_ACTION,
            lead: lead.clone(),
            username: form.username.trim(),
            display_name: form.display_name.trim(),
            next: &next,
        };
        signup::signup_form(&state, &headers, &fields, status, Some(error.to_owned()))
    };
    if !state.web.check_login_csrf(&headers, &form.csrf) {
        return again(StatusCode::FORBIDDEN, t.form_expired_sign_in);
    }
    let Ok(username) = Username::new(form.username.trim()) else {
        return again(StatusCode::UNPROCESSABLE_ENTITY, t.err_username);
    };
    if users::validate_display_name(&form.display_name).is_err() {
        return again(StatusCode::UNPROCESSABLE_ENTITY, t.err_display_name);
    }
    let terms = state.terms_url.as_ref().map(ToString::to_string);
    if terms.is_some() && form.terms.is_none() {
        return again(StatusCode::UNPROCESSABLE_ENTITY, t.signup_terms_needed);
    }
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let layout = state.dav.fs().layout().clone();
    let created = users::sign_up_with_email(
        &state.db,
        &address,
        &username,
        &form.display_name,
        terms.as_deref(),
        Some(client),
        db::unix_now(),
        |id| layout.create_user(id),
    )
    .await;
    let user = match created {
        Ok(EmailSignedUp::Created(user)) => user,
        Ok(EmailSignedUp::UsernameTaken) => {
            return again(
                StatusCode::CONFLICT,
                &fill(t.err_user_exists, &[username.as_str()]),
            );
        }
        Ok(EmailSignedUp::AddressTaken) => {
            codes.forget(&cookie);
            return signup_expired(&state, codes, &headers, &next, t.signup_address_taken);
        }
        Ok(EmailSignedUp::Limited) => {
            tracing::warn!(%client, "sign-up refused: the daily cap is reached");
            return again(StatusCode::TOO_MANY_REQUESTS, t.signup_limited);
        }
        Err(err) => {
            tracing::error!(error = %err, "cannot create an account by sign-up");
            return web::unavailable(Chrome::for_request(&headers));
        }
    };
    codes.forget(&cookie);
    tracing::info!(%client, user = %user.username, via = user.created_via.as_str(), "account created by sign-up");
    let to = after_signup(&next);
    // A new account has no two-step verification: this opens its session.
    let Started::Session(session) = state
        .web
        .start_session_after(client, &user, &to, FirstStep::EmailCode)
        .await
    else {
        return web::unavailable(Chrome::for_request(&headers));
    };
    web::see_other(
        &to,
        &[
            state.web.session_cookie(&session),
            state.web.removal_cookie(CSRF_COOKIE),
            state.web.removal_cookie(CODE_COOKIE),
        ],
    )
}
