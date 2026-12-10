//! The WeChat mini program through the router: the panel of the account page, the mini
//! program's API with the fake WeChat API, the page of the QR links and the verification file.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{HeaderMap, Request, StatusCode},
};
use gono_server_core::{
    Username, audit, db, devices,
    users::{self, NewUser},
    wechat::{self as store, NewTicket},
};
use http_body_util::BodyExt as _;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use url::Url;

use super::{ALICE_PASSWORD, Browser, Fixture, fixture};
use crate::{
    app,
    i18n::{EN, Lang, Text, ZH, fill},
    wechat::{
        MAX_BODY_BYTES, VerifyFile, WeChat,
        api::{ApiError, FakeApi, Login},
        messages::{self, FakeMessages, Pass, SendError},
    },
};

const APP_ID: &str = "wxd930ea5d5a258f4f";
const PREFIX: &str = "https://mp.example.cn/q/";
const ALICE_OPENID: &str = "oGZUI0egBJY1zhBYw2KhdUfwVJJE";
const BOB_OPENID: &str = "o6_bmasdasdsad6_2sgVt7hMZOPfL";

fn t() -> &'static Text {
    Lang::En.t()
}

/// Turns the mini program on in `f`, as `serve` does with `[wechat]`, with a fake WeChat API
/// and `verify`.
pub(super) fn wechat_on(
    f: &mut Fixture,
    verify: Option<VerifyFile>,
) -> (Arc<FakeApi>, Arc<WeChat>) {
    let api = Arc::new(FakeApi::default());
    let wechat = Arc::new(WeChat::new(
        APP_ID,
        Url::parse(PREFIX).unwrap(),
        api.clone(),
        verify,
    ));
    f.state.wechat = Some(wechat.clone());
    (api, wechat)
}

/// The fixture with the mini program, its fake WeChat API and `verify`.
async fn with_wechat(verify: Option<VerifyFile>) -> (Fixture, Arc<FakeApi>, Arc<WeChat>) {
    let mut f = fixture().await;
    let (api, wechat) = wechat_on(&mut f, verify);
    (f, api, wechat)
}

/// An answer of the mini program's API.
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("JSON: {}", String::from_utf8_lossy(&self.body)))
    }

    /// The `error` of the answer, with its status.
    fn error(&self) -> (StatusCode, String) {
        let error = self.json()["error"]
            .as_str()
            .unwrap_or_else(|| panic!("no error in {}", self.json()))
            .to_owned();
        (self.status, error)
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }
}

/// The mini program: requests without cookies, from `peer`.
struct Mini {
    router: Router,
    peer: SocketAddr,
}

impl Mini {
    fn new(f: &Fixture) -> Self {
        Self {
            router: app::router(f.state.clone()),
            peer: SocketAddr::from(([198, 51, 100, 1], 5000)),
        }
    }

    /// The same mini program from the address `198.51.100.<last>`: every address has a token
    /// bucket of its own.
    fn at(&self, last: u8) -> Self {
        Self {
            router: self.router.clone(),
            peer: SocketAddr::from(([198, 51, 100, last], 5000)),
        }
    }

    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Body) -> Answer {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(body).unwrap();
        request.extensions_mut().insert(ConnectInfo(self.peer));
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Answer {
            status,
            headers,
            body: body.to_vec(),
        }
    }

    async fn post(&self, path: &str, body: &Value) -> Answer {
        self.send(
            "POST",
            path,
            &[("Content-Type", "application/json")],
            Body::from(body.to_string()),
        )
        .await
    }

    async fn session(&self, code: &str) -> Answer {
        self.post(
            "/gono/v1/wechat/session",
            &json!({ "code": code, "scene": 1011, "platform": "ios" }),
        )
        .await
    }

    async fn bind(&self, signup_token: &str, ticket: &str) -> Answer {
        self.post(
            "/gono/v1/wechat/bind",
            &json!({
                "signup_token": signup_token,
                "ticket": ticket,
                "scene": 1047,
                "platform": "android",
            }),
        )
        .await
    }

    async fn with_bearer(&self, method: &str, path: &str, session: &str) -> Answer {
        let bearer = format!("Bearer {session}");
        self.send(method, path, &[("Authorization", &bearer)], Body::empty())
            .await
    }

    /// `method` `path` with the session and a JSON body, as an action of a signed-in mini
    /// program.
    async fn act(&self, method: &str, path: &str, session: &str, body: &Value) -> Answer {
        let bearer = format!("Bearer {session}");
        self.send(
            method,
            path,
            &[
                ("Authorization", &bearer),
                ("Content-Type", "application/json"),
            ],
            Body::from(body.to_string()),
        )
        .await
    }

    async fn account(&self, session: &str) -> Answer {
        self.with_bearer("GET", "/gono/v1/wechat/account", session)
            .await
    }

    /// The signup token of the unbound user of `code`.
    async fn signup(&self, api: &FakeApi, code: &str, openid: &str) -> String {
        api.accept(code, openid);
        let answer = self.session(code).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let body = answer.json();
        assert!(body.get("session").is_none(), "{body}");
        body["signup_token"].as_str().unwrap().to_owned()
    }
}

/// Shows a QR code on the overview of signed-in alice (with the session's CSRF token `csrf`);
/// returns its ticket.
async fn show_qr(browser: &mut Browser, csrf: &str, wechat: &WeChat) -> String {
    let before = wechat.shown_tickets();
    let shown = browser
        .post(
            "/account/identities/wechat/bind",
            &[("csrf", csrf), ("password", ALICE_PASSWORD)],
        )
        .await;
    assert_eq!(shown.status, StatusCode::SEE_OTHER, "{}", shown.text());
    assert_eq!(shown.location(), "/account/?done=wechat-ticket");
    let mut new: Vec<String> = wechat
        .shown_tickets()
        .into_iter()
        .filter(|ticket| !before.contains(ticket))
        .collect();
    assert_eq!(new.len(), 1);
    new.remove(0)
}

/// Binds alice's WeChat through the page of signed-in `browser` and the mini program; returns
/// the session.
async fn bind_alice(
    browser: &mut Browser,
    csrf: &str,
    mini: &Mini,
    api: &FakeApi,
    wechat: &WeChat,
) -> String {
    let ticket = show_qr(browser, csrf, wechat).await;
    let token = mini.signup(api, "code-alice", ALICE_OPENID).await;
    let bound = mini.bind(&token, &ticket).await;
    assert_eq!(bound.status, StatusCode::OK, "{}", bound.json());
    bound.json()["session"].as_str().unwrap().to_owned()
}

async fn add_user(f: &Fixture, name: &str) -> i64 {
    let username = Username::new(name).unwrap();
    users::create(
        &f.state.db,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: "x",
            is_admin: false,
            services: gono_server_core::services::Services::NONE,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

/// Inserts an identity directly, as a binding elsewhere would leave it.
async fn insert_identity(f: &Fixture, user: i64, openid: &str) {
    insert_identity_at(f, user, openid, 0).await;
}

/// The same, bound at `bound_at`.
async fn insert_identity_at(f: &Fixture, user: i64, openid: &str, bound_at: i64) {
    let mut tx = db::begin_immediate(&f.state.db).await.unwrap();
    let id = db::next_id(&mut tx, "external_identities").await.unwrap();
    sqlx::query(
        "INSERT INTO external_identities (id, user_id, provider, realm, subject, label, \
         created_at, last_seen_at) VALUES (?, ?, 'wechat', ?, ?, '', ?, ?)",
    )
    .bind(id)
    .bind(user)
    .bind(APP_ID)
    .bind(openid)
    .bind(bound_at)
    .bind(bound_at)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// Turns remote connectivity on in `f`, as `serve` does with `[connect]`. Make the [`Mini`]
/// after this: its router holds the state.
async fn connect_on(f: &mut Fixture) {
    let connect = gono_server_connect::Connect::new(
        f.state.db.clone(),
        gono_server_connect::ConnectConfig {
            base_url: super::ORIGIN.parse().unwrap(),
            relay_url: Some("https://relay.example.com".parse().unwrap()),
            require_two_factor: false,
            products: Arc::new(gono_server_core::products::testing()),
        },
    )
    .await
    .unwrap();
    f.state.connect = Some(connect);
}

/// A new account with direct connections, so that devices can register into it.
async fn add_user_with_direct(f: &Fixture, name: &str) -> i64 {
    let id = add_user(f, name).await;
    users::set_services(
        &f.state.db,
        &Username::new(name).unwrap(),
        gono_server_core::services::Services::NONE
            .with(gono_server_core::services::Service::Direct, true),
    )
    .await
    .unwrap();
    id
}

/// A session of alice's WeChat, bound to her account directly.
async fn alice_session(f: &Fixture, mini: &Mini, api: &FakeApi) -> String {
    insert_identity_at(f, alice(f).await.id, ALICE_OPENID, 1_700_000_000).await;
    api.accept("code-alice-session", ALICE_OPENID);
    let signed = mini.session("code-alice-session").await;
    assert_eq!(signed.status, StatusCode::OK, "{}", signed.json());
    signed.json()["session"].as_str().unwrap().to_owned()
}

async fn alice(f: &Fixture) -> users::User {
    users::get(&f.state.db, &Username::new("alice").unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn without_wechat_the_panel_says_so_and_nothing_answers() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let page = browser.get("/account/").await.text();
    assert!(page.contains(t().wechat_unavailable), "{page}");
    assert!(!page.contains("/account/identities/wechat/bind"), "{page}");
    let posted = browser
        .post(
            "/account/identities/wechat/bind",
            &[("csrf", &csrf), ("password", ALICE_PASSWORD)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::NOT_FOUND);

    let mini = Mini::new(&f);
    for path in [
        "/gono/v1/wechat",
        "/gono/v1/wechat/session",
        "/gono/v1/wechat/bind",
        "/gono/v1/wechat/account",
    ] {
        let answer = mini.post(path, &json!({})).await;
        assert_eq!(
            answer.error(),
            (StatusCode::NOT_FOUND, "not_found".to_owned()),
            "{path}"
        );
    }
    assert_eq!(
        browser.get("/q/bind/AbCdEfGhIjKlMnOpQrStUv").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_qr_code_on_the_account_page_binds_the_mini_program() {
    let (f, api, wechat) = with_wechat(None).await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let page = browser.get("/account/").await.text();
    assert!(
        page.contains("href=\"/account/identities/wechat/bind\""),
        "{page}"
    );
    assert!(page.contains(t().methods_not_bound), "{page}");
    assert!(!page.contains("class=\"qr\""), "{page}");

    // The password is needed.
    let wrong = browser
        .post(
            "/account/identities/wechat/bind",
            &[("csrf", &csrf), ("password", "wrong")],
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(wrong.text().contains(t().err_current_password));
    let forged = browser
        .post(
            "/account/identities/wechat/bind",
            &[("csrf", "forged"), ("password", ALICE_PASSWORD)],
        )
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    assert!(wechat.shown_tickets().is_empty());

    let ticket = show_qr(&mut browser, &csrf, &wechat).await;
    assert!(store::is_ticket(&ticket));
    let page = browser.get("/account/?done=wechat-ticket").await.text();
    assert!(page.contains(t().notice_wechat_ticket), "{page}");
    let qr = crate::qr::svg(&format!("{PREFIX}bind/{ticket}")).unwrap();
    assert!(page.contains(&qr), "the QR code carries the link: {page}");
    // With its expiry and the hint to scan it with WeChat.
    let hint = t().wechat_scan.split("{}").next().unwrap();
    assert!(page.contains(hint), "{page}");
    assert!(
        page.contains("href=\"/account/identities/wechat/bind\""),
        "a new one can be made: {page}"
    );
    assert!(!page.contains(&ticket), "the ticket is in the QR code only");
    // Reloading shows it again; another browser of the account sees none.
    assert!(browser.get("/account/").await.text().contains(&qr));
    let mut other = Browser::new(&f.state);
    other.sign_in().await;
    assert!(!other.get("/account/").await.text().contains("class=\"qr\""));

    let mini = Mini::new(&f);
    let token = mini.signup(&api, "code-1", ALICE_OPENID).await;
    let unbound = mini.signup(&api, "code-1b", ALICE_OPENID).await;
    assert!(store::is_token(&unbound));
    // The newer token replaced the first.
    assert_eq!(
        mini.bind(&token, &ticket).await.error(),
        (StatusCode::UNAUTHORIZED, "session_expired".to_owned())
    );
    let bound = mini.bind(&unbound, &ticket).await;
    assert_eq!(bound.status, StatusCode::OK);
    assert_eq!(bound.header("cache-control"), "no-store");
    let body = bound.json();
    let session = body["session"].as_str().unwrap().to_owned();
    assert!(store::is_token(&session));
    assert!(body["expires_at"].as_i64().unwrap() > db::unix_now());
    let bound_at = body["account"]["wechat"]["bound_at"].as_i64().unwrap();
    assert!((db::unix_now() - bound_at).abs() < 60, "{bound_at}");
    // The switches, and what this server offers: the web file UI and WebDAV, no S3 and no
    // remote access.
    let account = json!({
        "username": "alice",
        "display_name": "Alice Example",
        "services": { "files": true, "webdav": true, "s3": true, "direct": true, "relay": true },
        "offered": { "files": true, "webdav": true, "s3": false, "direct": false, "relay": false },
        "wechat": { "bound_at": bound_at },
        // Alice signs in with a password, and her account was not made by a sign-up: an
        // administrator deletes it.
        "has_password": true,
        "can_delete": false,
        "can_change_username": false,
    });
    assert_eq!(body["account"], account);
    assert_eq!(api.asked(), ["code-1", "code-1b"]);

    // The account page shows the binding, and the session reads the account.
    let page = browser.get("/account/").await.text();
    assert!(page.contains("bound since"), "{page}");
    assert!(
        page.contains("href=\"/account/identities/wechat/unbind\""),
        "{page}"
    );
    assert!(!page.contains("class=\"qr\""), "{page}");
    let read = mini.account(&session).await;
    assert_eq!(read.status, StatusCode::OK);
    // `account` adds the products, which the answers that hand over a session leave out.
    let mut read = read.json();
    assert_eq!(read["products"][0]["product"], "example-app");
    read.as_object_mut().unwrap().remove("products");
    // And what the account stores.
    assert_eq!(read["storage"]["read_only"], false);
    assert_eq!(read["storage"]["quota"], Value::Null);
    read.as_object_mut().unwrap().remove("storage");
    // And the services entitlements grant: none.
    assert_eq!(read["granted"], json!([]));
    read.as_object_mut().unwrap().remove("granted");
    assert_eq!(read, account);
    let entries = audit::list(&f.state.db, Some(alice(&f).await.id), None, 10)
        .await
        .unwrap();
    assert_eq!(entries[0].kind, "identity.bound");
    assert_eq!(entries[0].client_ip.as_deref(), Some("198.51.100.1"));
    assert_eq!(
        serde_json::from_str::<Value>(&entries[0].details).unwrap(),
        json!({ "provider": "wechat", "how": "mini_program", "app_id": APP_ID })
    );
    assert!(!entries[0].details.contains(ALICE_OPENID));

    // The ticket is used up.
    let bobs = mini.signup(&api, "code-bob", BOB_OPENID).await;
    assert_eq!(
        mini.bind(&bobs, &ticket).await.error(),
        (StatusCode::GONE, "ticket_expired".to_owned())
    );
    // The bound WeChat signs in again with a new code.
    api.accept("code-2", ALICE_OPENID);
    let again = mini.session("code-2").await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["account"], account);
    let second = again.json()["session"].as_str().unwrap().to_owned();
    assert_ne!(second, session);

    // A session reads nothing else: no page, no WebDAV.
    let bearer = format!("Bearer {session}");
    let dav = mini
        .send(
            "PROPFIND",
            "/remote.php/dav/files/alice/",
            &[("Authorization", &bearer), ("Depth", "0")],
            Body::empty(),
        )
        .await;
    assert_eq!(dav.status, StatusCode::UNAUTHORIZED);
    let files = mini
        .send(
            "GET",
            "/apps/files/",
            &[("Authorization", &bearer)],
            Body::empty(),
        )
        .await;
    assert_eq!(files.status, StatusCode::SEE_OTHER);

    // Logging out ends that session only.
    let out = mini
        .with_bearer("POST", "/gono/v1/wechat/logout", &session)
        .await;
    assert_eq!(out.status, StatusCode::NO_CONTENT);
    assert_eq!(
        mini.account(&session).await.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
    assert_eq!(
        mini.with_bearer("POST", "/gono/v1/wechat/logout", &session)
            .await
            .error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
    assert_eq!(mini.account(&second).await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_account_says_what_the_server_offers_and_since_when_it_is_bound() {
    // Without the web file UI the server does not offer `files`, whatever the switch says.
    let mut f = super::fixture_with(false).await;
    let (api, _) = wechat_on(&mut f, None);
    let mini = Mini::new(&f);
    insert_identity_at(&f, alice(&f).await.id, ALICE_OPENID, 1_700_000_000).await;
    api.accept("code-1", ALICE_OPENID);
    let signed = mini.session("code-1").await;
    assert_eq!(signed.status, StatusCode::OK, "{}", signed.json());
    let account = signed.json()["account"].clone();
    assert_eq!(account["services"]["files"], true);
    assert_eq!(
        account["offered"],
        json!({ "files": false, "webdav": true, "s3": false, "direct": false, "relay": false })
    );
    assert_eq!(account["wechat"], json!({ "bound_at": 1_700_000_000 }));
    // `account` answers the same, and the products, the storage and the granted services.
    let session = signed.json()["session"].as_str().unwrap().to_owned();
    let mut read = mini.account(&session).await.json();
    assert!(read.as_object_mut().unwrap().remove("products").is_some());
    assert!(read.as_object_mut().unwrap().remove("storage").is_some());
    assert!(read.as_object_mut().unwrap().remove("granted").is_some());
    assert_eq!(read, account);
}

#[tokio::test]
async fn a_new_qr_code_ends_the_previous_one() {
    let (f, api, wechat) = with_wechat(None).await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let first = show_qr(&mut browser, &csrf, &wechat).await;
    let again = browser
        .post(
            "/account/identities/wechat/bind",
            &[("csrf", &csrf), ("password", ALICE_PASSWORD)],
        )
        .await;
    assert_eq!(again.status, StatusCode::SEE_OTHER);
    let second = wechat.shown_tickets();
    assert_eq!(second.len(), 1);
    assert_ne!(second[0], first);
    let mini = Mini::new(&f);
    let token = mini.signup(&api, "code", ALICE_OPENID).await;
    assert_eq!(
        mini.bind(&token, &first).await.error(),
        (StatusCode::GONE, "ticket_expired".to_owned())
    );
    assert_eq!(mini.bind(&token, &second[0]).await.status, StatusCode::OK);
    // Bound, no QR code is made.
    let refused = browser
        .post(
            "/account/identities/wechat/bind",
            &[("csrf", &csrf), ("password", ALICE_PASSWORD)],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text().contains(t().err_wechat_bound));
}

#[tokio::test]
async fn signing_in_needs_a_phone_and_binding_a_scan_too() {
    let (f, api, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    let ticket = match store::create_ticket(&f.state.db, alice(&f).await.id, APP_ID, db::unix_now())
        .await
        .unwrap()
    {
        NewTicket::Ticket(ticket) => ticket.ticket.expose_secret().to_owned(),
        NewTicket::Bound => panic!("bound"),
    };
    let token = mini.signup(&api, "code-0", BOB_OPENID).await;
    let mut address = 10;
    // Refuses `path` with `body` from a new address with `expected`.
    let mut refuse = |path: &'static str, body: Value, expected: &'static str| {
        address += 1;
        let mini = mini.at(address);
        async move {
            assert_eq!(
                mini.post(path, &body).await.error(),
                (StatusCode::FORBIDDEN, expected.to_owned()),
                "{path} {body}"
            );
        }
    };
    let bind = |scene: Value, platform: &str| {
        json!({
            "signup_token": token,
            "ticket": ticket,
            "scene": scene,
            "platform": platform,
        })
    };
    let session = |scene: Value, platform: &str| {
        json!({
            "code": "code-x",
            "scene": scene,
            "platform": platform,
        })
    };
    // Not on a phone: refused whatever the scene, before WeChat is asked.
    for platform in ["windows", "mac", "ohos_pc", "devtools", "linux", "iOS", ""] {
        for scene in [1011, 1001] {
            refuse(
                "/gono/v1/wechat/session",
                session(json!(scene), platform),
                "desktop_client",
            )
            .await;
            refuse(
                "/gono/v1/wechat/bind",
                bind(json!(scene), platform),
                "desktop_client",
            )
            .await;
        }
    }
    // Binding takes only the scenes of scanning with the camera.
    for scene in [1012, 1013, 1048, 1049, 1007, 1008, 1001, 1089, 1036, 0] {
        refuse(
            "/gono/v1/wechat/bind",
            bind(json!(scene), "ios"),
            "wrong_scene",
        )
        .await;
    }
    // A desktop client is told so whatever its scene.
    refuse(
        "/gono/v1/wechat/bind",
        bind(json!(1013), "windows"),
        "desktop_client",
    )
    .await;
    // WeChat was never asked.
    assert_eq!(api.asked(), ["code-0"]);

    // Signing in takes every scene on a phone: the chat list (1001), a code in an image
    // (1012), a shared card (1007), ... An unbound WeChat gets a signup token.
    for (index, (scene, platform)) in [
        (1001, "ios"),
        (1012, "android"),
        (1007, "ohos"),
        (1089, "ios"),
        (1011, "android"),
        (1047, "ohos"),
    ]
    .into_iter()
    .enumerate()
    {
        let code = format!("code-{scene}-{platform}");
        api.accept(&code, &format!("oPhone{index}"));
        let answer = mini
            .at(100)
            .post(
                "/gono/v1/wechat/session",
                &json!({ "code": code, "scene": scene, "platform": platform }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{scene} {platform}");
        assert!(store::is_token(
            answer.json()["signup_token"].as_str().unwrap()
        ));
    }
    // A bound WeChat gets a session from the chat list, and its token still binds nothing
    // without a scan.
    let bound = mini.bind(&token, &ticket).await;
    assert_eq!(bound.status, StatusCode::OK, "{}", bound.json());
    api.accept("code-again", BOB_OPENID);
    let again = mini
        .post(
            "/gono/v1/wechat/session",
            &json!({ "code": "code-again", "scene": 1001, "platform": "ios" }),
        )
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.json());
    assert_eq!(again.json()["account"]["username"], "alice");
    assert!(store::is_token(again.json()["session"].as_str().unwrap()));
}

#[tokio::test]
async fn the_mini_program_names_the_account_before_it_binds() {
    let (f, api, wechat) = with_wechat(None).await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let ticket = show_qr(&mut browser, &csrf, &wechat).await;
    let mini = Mini::new(&f);
    let token = mini.signup(&api, "code-1", BOB_OPENID).await;
    let body = |scene: u32, platform: &str, source: &str| {
        json!({
            "signup_token": token,
            "ticket": ticket,
            "scene": scene,
            "platform": platform,
            "source": source,
        })
    };
    let preview = mini
        .post("/gono/v1/wechat/bind/preview", &body(1011, "ios", "enter"))
        .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.json());
    assert_eq!(preview.header("cache-control"), "no-store");
    let expires_at = preview.json()["expires_at"].as_i64().unwrap();
    assert!(expires_at > db::unix_now() && expires_at <= db::unix_now() + 600);
    assert_eq!(
        preview.json(),
        json!({
            "account": { "username": "alice", "display_name": "Alice Example" },
            "expires_at": expires_at,
        })
    );
    // The in-app scanner works for it as for `bind`.
    let scanned = mini
        .post(
            "/gono/v1/wechat/bind/preview",
            &body(1001, "android", "scan_code"),
        )
        .await;
    assert_eq!(scanned.json(), preview.json());
    // And so do `bind`'s rules and errors.
    let mut address = 10;
    for (body, status, code) in [
        (
            body(1001, "ios", "enter"),
            StatusCode::FORBIDDEN,
            "wrong_scene",
        ),
        (
            body(1011, "windows", "enter"),
            StatusCode::FORBIDDEN,
            "desktop_client",
        ),
        (
            body(1011, "ios", "album"),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            json!({ "signup_token": "short", "ticket": ticket, "scene": 1011, "platform": "ios" }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            json!({
                "signup_token": "a".repeat(43),
                "ticket": ticket,
                "scene": 1011,
                "platform": "ios",
            }),
            StatusCode::UNAUTHORIZED,
            "session_expired",
        ),
        (
            json!({
                "signup_token": token,
                "ticket": "b".repeat(22),
                "scene": 1011,
                "platform": "ios",
            }),
            StatusCode::GONE,
            "ticket_expired",
        ),
    ] {
        address += 1;
        let answer = mini
            .at(address)
            .post("/gono/v1/wechat/bind/preview", &body)
            .await;
        assert_eq!(answer.error(), (status, code.to_owned()), "{body}");
    }
    let get = mini
        .send("GET", "/gono/v1/wechat/bind/preview", &[], Body::empty())
        .await;
    assert_eq!(get.error(), (StatusCode::NOT_FOUND, "not_found".to_owned()));
    // Nothing was used up: the QR code is still on the page, and the same token binds.
    assert!(wechat.shown_tickets().contains(&ticket));
    let bound = mini.bind(&token, &ticket).await;
    assert_eq!(bound.status, StatusCode::OK, "{}", bound.json());
    assert_eq!(bound.json()["account"]["username"], "alice");
    // Now both are used up.
    assert_eq!(
        mini.post("/gono/v1/wechat/bind/preview", &body(1011, "ios", "enter"))
            .await
            .error(),
        (StatusCode::UNAUTHORIZED, "session_expired".to_owned())
    );
}

#[tokio::test]
async fn the_in_app_scanner_counts_as_a_scan() {
    let (f, api, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    let ticket = match store::create_ticket(&f.state.db, alice(&f).await.id, APP_ID, db::unix_now())
        .await
        .unwrap()
    {
        NewTicket::Ticket(ticket) => ticket.ticket.expose_secret().to_owned(),
        NewTicket::Bound => panic!("bound"),
    };
    let token = mini.signup(&api, "code-0", BOB_OPENID).await;
    let bind = |platform: &str, source: Value| {
        json!({
            "signup_token": token,
            "ticket": ticket,
            // Opened from the chat list, then the in-app scanner read the code.
            "scene": 1001,
            "platform": platform,
            "source": source,
        })
    };
    let mut address = 10;
    let mut refused = |body: Value| {
        address += 1;
        let mini = mini.at(address);
        async move { mini.post("/gono/v1/wechat/bind", &body).await.error() }
    };
    // `enter`, the default, checks the scene.
    for source in [json!("enter"), Value::Null] {
        assert_eq!(
            refused(bind("ios", source)).await,
            (StatusCode::FORBIDDEN, "wrong_scene".to_owned())
        );
    }
    // Only the two sources are known.
    for source in [json!("album"), json!(""), json!("SCAN_CODE"), json!(1)] {
        assert_eq!(
            refused(bind("ios", source.clone())).await,
            (StatusCode::BAD_REQUEST, "bad_request".to_owned()),
            "{source}"
        );
    }
    // The platform rule stays.
    assert_eq!(
        refused(bind("windows", json!("scan_code"))).await,
        (StatusCode::FORBIDDEN, "desktop_client".to_owned())
    );
    // The in-app scanner binds whatever the scene.
    let bound = mini
        .post("/gono/v1/wechat/bind", &bind("ios", json!("scan_code")))
        .await;
    assert_eq!(bound.status, StatusCode::OK, "{}", bound.json());
    assert_eq!(bound.json()["account"]["username"], "alice");
}

#[tokio::test]
async fn requests_are_bounded_and_validated() {
    let (f, api, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    let token = "a".repeat(43);
    let ticket = "b".repeat(22);
    let mut address = 10;
    for (path, body) in [
        ("/gono/v1/wechat/session", "{}".to_owned()),
        ("/gono/v1/wechat/session", "not json".to_owned()),
        ("/gono/v1/wechat/session", String::new()),
        (
            "/gono/v1/wechat/session",
            json!({ "code": "c", "scene": "1011", "platform": "ios" }).to_string(),
        ),
        (
            "/gono/v1/wechat/session",
            json!({ "code": "c", "scene": -1, "platform": "ios" }).to_string(),
        ),
        (
            "/gono/v1/wechat/session",
            json!({ "code": "c", "scene": 1011 }).to_string(),
        ),
        (
            "/gono/v1/wechat/session",
            json!({ "code": "", "scene": 1011, "platform": "ios" }).to_string(),
        ),
        (
            "/gono/v1/wechat/session",
            json!({ "code": "a b", "scene": 1011, "platform": "ios" }).to_string(),
        ),
        (
            "/gono/v1/wechat/session",
            json!({ "code": "c".repeat(257), "scene": 1011, "platform": "ios" }).to_string(),
        ),
        (
            "/gono/v1/wechat/session",
            json!({ "code": "c", "scene": 1011, "platform": "ios", "pad": "x".repeat(MAX_BODY_BYTES) })
                .to_string(),
        ),
        (
            "/gono/v1/wechat/bind",
            json!({ "signup_token": "short", "ticket": ticket, "scene": 1011, "platform": "ios" })
                .to_string(),
        ),
        (
            "/gono/v1/wechat/bind",
            json!({ "signup_token": token, "ticket": "b".repeat(23), "scene": 1011, "platform": "ios" })
                .to_string(),
        ),
        (
            "/gono/v1/wechat/bind",
            json!({ "signup_token": token, "scene": 1011, "platform": "ios" }).to_string(),
        ),
    ] {
        address += 1;
        let answer = mini
            .at(address)
            .send(
                "POST",
                path,
                &[("Content-Type", "application/json")],
                Body::from(body.clone()),
            )
            .await;
        assert_eq!(
            answer.error(),
            (StatusCode::BAD_REQUEST, "bad_request".to_owned()),
            "{path} {body}"
        );
    }
    assert!(api.asked().is_empty());
    // Unknown endpoints and methods.
    for (method, path) in [
        ("GET", "/gono/v1/wechat/session"),
        ("PATCH", "/gono/v1/wechat/account"),
        ("GET", "/gono/v1/wechat/logout"),
        ("POST", "/gono/v1/wechat/nope"),
        ("GET", "/gono/v1/wechat/"),
    ] {
        let answer = mini.send(method, path, &[], Body::empty()).await;
        assert_eq!(
            answer.error(),
            (StatusCode::NOT_FOUND, "not_found".to_owned()),
            "{method} {path}"
        );
    }
    // A logout body is bounded too.
    let large = mini
        .send(
            "POST",
            "/gono/v1/wechat/logout",
            &[("Authorization", &format!("Bearer {token}"))],
            Body::from(vec![b'x'; MAX_BODY_BYTES + 1]),
        )
        .await;
    assert_eq!(
        large.error(),
        (StatusCode::BAD_REQUEST, "bad_request".to_owned())
    );
    // Bearer tokens that are none, or no Authorization header at all.
    for authorization in [
        None,
        Some("Basic YWxpY2U6eA==".to_owned()),
        Some("Bearer short".to_owned()),
        Some(format!("Bearer {token}")),
    ] {
        let headers: Vec<(&str, &str)> = authorization
            .iter()
            .map(|value| ("Authorization", value.as_str()))
            .collect();
        let answer = mini
            .send("GET", "/gono/v1/wechat/account", &headers, Body::empty())
            .await;
        assert_eq!(
            answer.error(),
            (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned()),
            "{authorization:?}"
        );
        assert_eq!(answer.header("www-authenticate"), "Bearer realm=\"gono\"");
    }
}

#[tokio::test]
async fn errors_of_wechat_have_codes_of_their_own() {
    let (f, api, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    api.answer("invalid", Err(ApiError::InvalidCode));
    api.answer("risky", Err(ApiError::RiskyUser));
    api.answer("limited", Err(ApiError::RateLimited));
    api.answer("failed", Err(ApiError::Failed("errcode -1".to_owned())));
    for (code, status, error) in [
        ("invalid", StatusCode::BAD_REQUEST, "code_invalid"),
        ("unknown", StatusCode::BAD_REQUEST, "code_invalid"),
        ("risky", StatusCode::FORBIDDEN, "risky_user"),
        ("limited", StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
        ("failed", StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    ] {
        let answer = mini.session(code).await;
        assert_eq!(answer.error(), (status, error.to_owned()), "{code}");
        match error {
            "rate_limited" => assert_eq!(answer.header("retry-after"), "60"),
            "unavailable" => assert_eq!(answer.header("retry-after"), "30"),
            _ => {}
        }
    }
    // A unionid WeChat reports is kept with the binding.
    api.answer(
        "with-union",
        Ok(Login {
            openid: ALICE_OPENID.to_owned(),
            unionid: Some("oUnion".to_owned()),
            session_key: None,
        }),
    );
    let answer = mini.session("with-union").await;
    let token = answer.json()["signup_token"].as_str().unwrap().to_owned();
    let user = alice(&f).await.id;
    let NewTicket::Ticket(ticket) = store::create_ticket(&f.state.db, user, APP_ID, db::unix_now())
        .await
        .unwrap()
    else {
        panic!("bound");
    };
    let bound = mini.bind(&token, ticket.ticket.expose_secret()).await;
    assert_eq!(bound.status, StatusCode::OK);
    let unionid: Option<db::Text> =
        sqlx::query_scalar("SELECT unionid FROM external_identities WHERE user_id = ?")
            .bind(user)
            .fetch_one(&f.state.db)
            .await
            .unwrap();
    assert_eq!(unionid.as_deref(), Some("oUnion"));
}

#[tokio::test]
async fn binding_is_refused_with_the_reason() {
    let (f, api, wechat) = with_wechat(None).await;
    let mini = Mini::new(&f);
    let alice_id = alice(&f).await.id;
    let bob = add_user(&f, "bob").await;
    let now = db::unix_now();
    let ticket_of = |user: i64, at: i64| {
        let pool = f.state.db.clone();
        async move {
            match store::create_ticket(&pool, user, APP_ID, at).await.unwrap() {
                NewTicket::Ticket(ticket) => ticket.ticket.expose_secret().to_owned(),
                NewTicket::Bound => panic!("bound"),
            }
        }
    };

    // An unknown signup token, an unknown or expired ticket.
    let ticket = ticket_of(alice_id, now).await;
    assert_eq!(
        mini.bind(&"a".repeat(43), &ticket).await.error(),
        (StatusCode::UNAUTHORIZED, "session_expired".to_owned())
    );
    let token = mini.signup(&api, "code-1", ALICE_OPENID).await;
    assert_eq!(
        mini.bind(&token, &"b".repeat(22)).await.error(),
        (StatusCode::GONE, "ticket_expired".to_owned())
    );
    let expired = ticket_of(bob, now - 3600).await;
    assert_eq!(
        mini.bind(&token, &expired).await.error(),
        (StatusCode::GONE, "ticket_expired".to_owned())
    );

    // The openid was bound to another account meanwhile.
    insert_identity(&f, bob, ALICE_OPENID).await;
    assert_eq!(
        mini.bind(&token, &ticket).await.error(),
        (StatusCode::CONFLICT, "account_exists".to_owned())
    );

    // The ticket's account got another openid meanwhile.
    let token = mini.signup(&api, "code-2", "oCarol").await;
    insert_identity(&f, alice_id, "oAliceElsewhere").await;
    assert_eq!(
        mini.bind(&token, &ticket).await.error(),
        (StatusCode::CONFLICT, "bind_failed".to_owned())
    );

    // A disabled account binds nothing, and its bound WeChat signs in to nothing.
    let carol = add_user(&f, "carol").await;
    let carols = ticket_of(carol, db::unix_now()).await;
    users::set_enabled(&f.state.db, &Username::new("carol").unwrap(), false)
        .await
        .unwrap();
    assert_eq!(
        mini.bind(&token, &carols).await.error(),
        (StatusCode::FORBIDDEN, "account_disabled".to_owned())
    );
    users::set_enabled(&f.state.db, &Username::new("bob").unwrap(), false)
        .await
        .unwrap();
    api.accept("code-3", ALICE_OPENID);
    assert_eq!(
        mini.at(2).session("code-3").await.error(),
        (StatusCode::FORBIDDEN, "account_disabled".to_owned())
    );
    assert!(wechat.shown_tickets().is_empty());
}

#[tokio::test]
async fn sessions_end_when_unbound_disabled_deleted_or_unused() {
    let (f, api, wechat) = with_wechat(None).await;
    let mut browser = Browser::new(&f.state);
    let mini = Mini::new(&f);
    let csrf = browser.sign_in().await;
    let session = bind_alice(&mut browser, &csrf, &mini, &api, &wechat).await;

    // Unbinding needs the password.
    let wrong = browser
        .post(
            "/account/identities/wechat/unbind",
            &[("csrf", &csrf), ("password", "wrong")],
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(mini.account(&session).await.status, StatusCode::OK);
    let unbound = browser
        .post(
            "/account/identities/wechat/unbind",
            &[("csrf", &csrf), ("password", ALICE_PASSWORD)],
        )
        .await;
    assert_eq!(unbound.status, StatusCode::SEE_OTHER);
    assert_eq!(unbound.location(), "/account/?done=unbound-wechat");
    let page = browser.get("/account/?done=unbound-wechat").await.text();
    assert!(page.contains(t().notice_wechat_unbound), "{page}");
    assert!(page.contains(t().methods_not_bound), "{page}");
    assert_eq!(
        mini.account(&session).await.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
    let user = alice(&f).await;
    let kinds: Vec<String> = audit::list(&f.state.db, Some(user.id), None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.kind)
        .collect();
    assert_eq!(kinds[..2], ["identity.unbound", "identity.bound"]);
    // Unbinding does not touch the web login.
    assert_eq!(alice(&f).await.updated_at, user.updated_at);

    // Bound again, disabling the account ends the session.
    let mut second = Browser::new(&f.state);
    let second_csrf = second.sign_in().await;
    let ticket = show_qr(&mut second, &second_csrf, &wechat).await;
    let token = mini.signup(&api, "code-again", ALICE_OPENID).await;
    let bound = mini.bind(&token, &ticket).await;
    let session = bound.json()["session"].as_str().unwrap().to_owned();
    assert_eq!(mini.account(&session).await.status, StatusCode::OK);
    users::set_enabled(&f.state.db, &user.username, false)
        .await
        .unwrap();
    assert_eq!(
        mini.account(&session).await.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
    users::set_enabled(&f.state.db, &user.username, true)
        .await
        .unwrap();
    assert_eq!(
        mini.account(&session).await.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );

    // A session unused for 30 days has ended.
    let long_ago = db::unix_now() - store::SESSION_TTL_SECS - 60;
    let old = match store::sign_in(&f.state.db, APP_ID, ALICE_OPENID, None, long_ago)
        .await
        .unwrap()
    {
        store::SignIn::Session { session, .. } => session.token,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        mini.account(old.expose_secret()).await.error(),
        (StatusCode::UNAUTHORIZED, "session_expired".to_owned())
    );

    // Deleting the account ends what is left.
    api.accept("code-last", ALICE_OPENID);
    let last = mini.session("code-last").await.json()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(mini.account(&last).await.status, StatusCode::OK);
    users::delete(&f.state.db, &user.username, audit::Actor::Cli, None)
        .await
        .unwrap();
    assert_eq!(
        mini.account(&last).await.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
}

#[tokio::test]
async fn clients_are_limited_per_address() {
    use crate::ratelimit::BURST;

    let (f, api, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    // Successful sign-ins cost nothing: the users of the mini program behind one address do not
    // lock each other out.
    for step in 0..BURST + 5 {
        let code = format!("code-ok-{step}");
        api.accept(&code, &format!("oUser{step}"));
        assert_eq!(mini.session(&code).await.status, StatusCode::OK, "{step}");
    }
    // Every one that fails costs a token, whatever the reason: sign-ins, bindings and their
    // previews alike.
    let preview = json!({
        "signup_token": "a".repeat(43),
        "ticket": "b".repeat(22),
        "scene": 1011,
        "platform": "ios",
    });
    for _ in 0..BURST / 2 {
        assert_eq!(mini.session("unknown").await.error().1, "code_invalid");
    }
    for step in BURST / 2..BURST {
        let refused = if step % 2 == 0 {
            mini.bind(&"a".repeat(43), &"b".repeat(22)).await
        } else {
            mini.post("/gono/v1/wechat/bind/preview", &preview).await
        };
        assert_eq!(refused.error().1, "session_expired");
    }
    // Then nothing gets through, not even a valid code, and WeChat is not asked.
    let asked = api.asked().len();
    api.accept("code-valid", ALICE_OPENID);
    let limited = mini.session("code-valid").await;
    assert_eq!(limited.error().0, StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.header("retry-after").parse::<u64>().unwrap() >= 1);
    assert_eq!(
        mini.bind(&"a".repeat(43), &"b".repeat(22)).await.error().0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        mini.post("/gono/v1/wechat/bind/preview", &preview)
            .await
            .error()
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(api.asked().len(), asked);
    // Other addresses are not affected.
    let other = mini.at(2);
    assert_eq!(other.session("unknown").await.error().1, "code_invalid");
    assert_eq!(other.session("code-valid").await.status, StatusCode::OK);

    // Bearer tokens that are no session cost a token; live sessions get through all the same.
    let token = other.signup(&api, "code-1", ALICE_OPENID).await;
    let ticket = match store::create_ticket(&f.state.db, alice(&f).await.id, APP_ID, db::unix_now())
        .await
        .unwrap()
    {
        NewTicket::Ticket(ticket) => ticket.ticket.expose_secret().to_owned(),
        NewTicket::Bound => panic!("bound"),
    };
    let session = other.bind(&token, &ticket).await.json()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let guesser = mini.at(3);
    for _ in 0..BURST - 1 {
        assert_eq!(
            guesser.account(&"c".repeat(43)).await.error().1,
            "not_signed_in"
        );
    }
    assert_eq!(
        guesser.account(&"c".repeat(43)).await.error().0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(guesser.account(&session).await.status, StatusCode::OK);
}

#[tokio::test]
async fn qr_links_open_a_page_that_says_to_scan_them() {
    let (f, _, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    for (language, first, second) in [("en", &EN, &ZH), ("zh-CN,zh", &ZH, &EN)] {
        let page = mini
            .send(
                "GET",
                "/q/bind/AbCdEfGhIjKlMnOpQrStUv",
                &[("Accept-Language", language)],
                Body::empty(),
            )
            .await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.header("content-type").starts_with("text/html"));
        assert!(page.headers.get("set-cookie").is_none());
        let text = String::from_utf8(page.body).unwrap();
        assert!(
            text.contains(&format!("<h1>{}</h1>", first.scan_title)),
            "{text}"
        );
        assert!(text.contains(second.scan_title), "both languages: {text}");
    }
    for path in ["/q/", "/q/AbCdEfGhIjKlMnOpQrStUv", "/q/a/b/c?x=1"] {
        assert_eq!(
            mini.send("GET", path, &[], Body::empty()).await.status,
            StatusCode::OK,
            "{path}"
        );
    }
    assert_eq!(
        mini.send("HEAD", "/q/bind/x", &[], Body::empty())
            .await
            .status,
        StatusCode::OK
    );
    // It starts nothing.
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM wechat_bind_tickets) + \
         (SELECT COUNT(*) FROM pending_identities) + (SELECT COUNT(*) FROM mp_sessions)",
    )
    .fetch_one(&f.state.db)
    .await
    .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn the_verification_file_is_served_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("AbC123xyz.txt");
    std::fs::write(&path, b"0f1e2d3c4b5a\n").unwrap();
    let verify = VerifyFile::read(&path).unwrap();
    assert_eq!(verify.name, "AbC123xyz.txt");
    let (f, _, _) = with_wechat(Some(verify)).await;
    let mini = Mini::new(&f);
    let file = mini.send("GET", "/AbC123xyz.txt", &[], Body::empty()).await;
    assert_eq!(file.status, StatusCode::OK);
    assert_eq!(file.header("content-type"), "text/plain");
    assert_eq!(file.body, b"0f1e2d3c4b5a\n");
    // At the root only: below /q/ its name is a QR link like any other.
    let below = mini
        .send("GET", "/q/AbC123xyz.txt", &[], Body::empty())
        .await;
    assert_eq!(below.status, StatusCode::OK);
    assert!(below.header("content-type").starts_with("text/html"));
    let below = String::from_utf8(below.body).unwrap();
    assert!(below.contains(t().scan_title) && !below.contains("0f1e2d3c4b5a"));
    for path in ["/abc123xyz.txt", "/Other.txt", "/AbC123xyz.txt/"] {
        assert_eq!(
            mini.send("GET", path, &[], Body::empty()).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    // Without the file, nothing is served under its name.
    let (f, _, _) = with_wechat(None).await;
    assert_eq!(
        Mini::new(&f)
            .send("GET", "/AbC123xyz.txt", &[], Body::empty())
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // Too large or misnamed files stop the start.
    let large = dir.path().join("large.txt");
    std::fs::write(&large, vec![b'a'; 5000]).unwrap();
    assert!(VerifyFile::read(&large).is_err());
    assert!(VerifyFile::read(&dir.path().join("missing.txt")).is_err());
    let html = dir.path().join("verify.html");
    std::fs::write(&html, b"x").unwrap();
    assert!(VerifyFile::read(&html).is_err());
}

/// The id of the browser session that signed alice in last.
async fn session_of(f: &Fixture, user: i64) -> i64 {
    sqlx::query_scalar("SELECT id FROM web_sessions WHERE user_id = ? ORDER BY id DESC LIMIT 1")
        .bind(user)
        .fetch_one(&f.state.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn confirming_it_is_you_lasts_five_minutes_for_the_browser() {
    let (f, _api, wechat) = with_wechat(None).await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;

    // Not confirmed: the forms ask for the password, and a form without it is refused.
    let page = browser.get("/account/").await.text();
    assert!(page.contains("id=\"tf-on-password\""), "{page}");
    let bind_page = browser.get("/account/identities/wechat/bind").await;
    assert_eq!(bind_page.status, StatusCode::OK);
    assert!(bind_page.text().contains("id=\"confirm-password\""));
    let refused = browser
        .post("/account/identities/wechat/bind", &[("csrf", &csrf)])
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text().contains(t().confirm_needed));
    assert!(wechat.shown_tickets().is_empty());

    // The confirmation page confirms and goes on to a page of the account only.
    let wrong = browser
        .post(
            "/account/confirm",
            &[
                ("csrf", &csrf),
                ("password", "wrong"),
                ("next", "/account/s3"),
            ],
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(wrong.text().contains(t().err_current_password));
    let confirmed = browser
        .post(
            "/account/confirm",
            &[
                ("csrf", &csrf),
                ("password", ALICE_PASSWORD),
                ("next", "/account/s3"),
            ],
        )
        .await;
    assert_eq!(confirmed.status, StatusCode::SEE_OTHER);
    assert_eq!(confirmed.location(), "/account/s3");

    // Confirmed: no password field, and the forms pass without one; a wrong one still fails.
    let page = browser.get("/account/").await.text();
    assert!(!page.contains("id=\"tf-on-password\""), "{page}");
    assert!(!page.contains("id=\"email-password\""), "{page}");
    assert!(
        !browser
            .get("/account/identities/wechat/bind")
            .await
            .text()
            .contains("id=\"confirm-password\"")
    );
    let wrong = browser
        .post(
            "/account/identities/wechat/bind",
            &[("csrf", &csrf), ("password", "wrong")],
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    let shown = browser
        .post("/account/identities/wechat/bind", &[("csrf", &csrf)])
        .await;
    assert_eq!(shown.status, StatusCode::SEE_OTHER, "{}", shown.text());
    assert_eq!(wechat.shown_tickets().len(), 1);

    // Another browser of the account is not confirmed.
    let mut other = Browser::new(&f.state);
    let other_csrf = other.sign_in().await;
    let refused = other
        .post("/account/identities/wechat/bind", &[("csrf", &other_csrf)])
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);

    // A confirmation of another account's session with the same id counts for nothing.
    let user = alice(&f).await;
    let session = session_of(&f, user.id).await;
    f.state.web.confirm_session(session, user.id + 1);
    let refused = other
        .post("/account/identities/wechat/bind", &[("csrf", &other_csrf)])
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn unbinding_says_what_it_does_and_keeps_the_last_way_in() {
    let (f, api, wechat) = with_wechat(None).await;
    let mut browser = Browser::new(&f.state);
    let mini = Mini::new(&f);
    let csrf = browser.sign_in().await;
    let session = bind_alice(&mut browser, &csrf, &mini, &api, &wechat).await;

    let page = browser.get("/account/identities/wechat/unbind").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.text().contains(t().unbind_wechat_lead),
        "{}",
        page.text()
    );
    assert!(
        page.text()
            .contains("action=\"/account/identities/wechat/unbind\"")
    );
    // Providers this server does not offer have no page.
    for path in [
        "/account/identities/google/bind",
        "/account/identities/facebook/unbind",
    ] {
        assert_eq!(
            browser.get(path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

    // Without a password, WeChat is the last way in: it stays.
    let user = alice(&f).await;
    sqlx::query("UPDATE users SET password_hash = NULL WHERE id = ?")
        .bind(user.id)
        .execute(&f.state.db)
        .await
        .unwrap();
    let page = browser.get("/account/").await.text();
    assert!(page.contains(t().methods_password_none), "{page}");
    // The session confirmed with the password when the QR code was shown.
    let refused = browser
        .post("/account/identities/wechat/unbind", &[("csrf", &csrf)])
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert!(refused.text().contains(t().err_last_sign_in));
    assert_eq!(mini.account(&session).await.status, StatusCode::OK);
    assert!(
        store::lookup(&f.state.db, APP_ID, &session, db::unix_now())
            .await
            .unwrap()
            != store::Lookup::Unknown
    );
}

#[tokio::test]
async fn an_account_without_a_password_fails_a_password_sign_in_as_a_wrong_password_does() {
    let f = fixture().await;
    let user = alice(&f).await;
    sqlx::query("UPDATE users SET password_hash = NULL WHERE id = ?")
        .bind(user.id)
        .execute(&f.state.db)
        .await
        .unwrap();
    let mut browser = Browser::new(&f.state);
    let form = browser.get("/login").await;
    let csrf = form.field("name=\"csrf\" value=\"");
    for password in [ALICE_PASSWORD, "", "anything"] {
        let reply = browser
            .post(
                "/login",
                &[("csrf", &csrf), ("user", "alice"), ("password", password)],
            )
            .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{password:?}");
        assert!(reply.text().contains(t().wrong_password));
    }
}

/// The fixture with the mini program and its sign-in on the web.
async fn with_web_sign_in() -> (Fixture, Arc<FakeApi>, Arc<WeChat>) {
    let mut f = fixture().await;
    let api = Arc::new(FakeApi::default());
    let wechat = Arc::new(
        WeChat::new(APP_ID, Url::parse(PREFIX).unwrap(), api.clone(), None).with_web_sign_in(true),
    );
    f.state.wechat = Some(wechat.clone());
    (f, api, wechat)
}

/// Opens the WeChat sign-in page of `browser` at `path`: its ticket.
async fn sign_in_ticket(browser: &mut Browser, wechat: &WeChat, path: &str) -> String {
    let before = wechat.shown_sign_ins().tickets();
    let page = browser.get(path).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    let new: Vec<String> = wechat
        .shown_sign_ins()
        .tickets()
        .into_iter()
        .filter(|ticket| !before.contains(ticket))
        .collect();
    assert_eq!(new.len(), 1, "{}", page.text());
    new[0].clone()
}

impl Mini {
    async fn scan(&self, ticket: &str, code: &str) -> Answer {
        self.post(
            "/gono/v1/wechat/scan",
            &json!({ "ticket": ticket, "code": code, "scene": 1011, "platform": "ios" }),
        )
        .await
    }

    async fn confirm(&self, ticket: &str, code: &str) -> Answer {
        self.post(
            "/gono/v1/wechat/confirm",
            &json!({ "ticket": ticket, "code": code, "scene": 1011, "platform": "ios" }),
        )
        .await
    }

    async fn flow(&self, ticket: &str) -> Answer {
        self.send(
            "GET",
            &format!("/gono/v1/wechat/flow?ticket={ticket}"),
            &[],
            Body::empty(),
        )
        .await
    }
}

/// Enters `code` on the WeChat sign-in page of `browser`.
async fn enter(browser: &mut Browser, code: &str, next: &str) -> super::Reply {
    let page = browser.get("/login").await;
    let csrf = page.field("name=\"csrf\" value=\"");
    browser
        .post(
            "/login/wechat",
            &[("csrf", &csrf), ("code", code), ("next", next)],
        )
        .await
}

#[tokio::test]
async fn a_scan_and_the_digits_sign_a_browser_in() {
    let (f, api, wechat) = with_web_sign_in().await;
    let mini = Mini::new(&f);
    let mut owner = Browser::new(&f.state);
    let csrf = owner.sign_in().await;
    bind_alice(&mut owner, &csrf, &mini, &api, &wechat).await;

    let mut browser = Browser::new(&f.state);
    let login = browser.get("/login").await.text();
    assert!(
        login.contains("href=\"/login/wechat?next=%2Fapps%2Ffiles%2F\""),
        "{login}"
    );
    let ticket = sign_in_ticket(
        &mut browser,
        &wechat,
        "/login/wechat?next=%2Fapps%2Ffiles%2F",
    )
    .await;
    let page = browser
        .get("/login/wechat?next=%2Fapps%2Ffiles%2F")
        .await
        .text();
    let qr = crate::qr::svg(&format!("{PREFIX}{ticket}")).unwrap();
    assert!(page.contains(&qr), "the QR code carries the link: {page}");
    assert!(page.contains("<noscript><meta http-equiv=\"refresh\" content=\"3\"></noscript>"));
    assert!(!page.contains(&ticket), "only in the QR code");
    let status = browser.get("/login/wechat/status").await;
    assert_eq!(status.text(), r#"{"stage":"waiting"}"#);
    // The page shows the same ticket again while it has time left.
    assert_eq!(
        wechat.shown_sign_ins().tickets(),
        std::slice::from_ref(&ticket)
    );

    // The mini program scans: the account and the browser, and the sign-in is locked.
    api.accept("scan-1", ALICE_OPENID);
    let scanned = mini.scan(&ticket, "scan-1").await;
    assert_eq!(scanned.status, StatusCode::OK, "{}", scanned.json());
    let body = scanned.json();
    assert_eq!(body["kind"], "web_sign_in");
    assert_eq!(body["admin"], false);
    assert_eq!(body["account"]["username"], "alice");
    assert_eq!(body["account"]["display_name"], "Alice Example");
    assert_eq!(body["browser"]["same_network"], false);
    assert_eq!(mini.flow(&ticket).await.json()["stage"], "scanned");
    // Another WeChat finds it taken; the same one again finds it locked to itself.
    api.accept("scan-bob", BOB_OPENID);
    assert_eq!(
        mini.at(9).scan(&ticket, "scan-bob").await.json()["account"],
        Value::Null,
        "a WeChat without an account locks nothing"
    );
    api.accept("scan-1b", ALICE_OPENID);
    assert_eq!(mini.scan(&ticket, "scan-1b").await.status, StatusCode::OK);

    // The browser now asks for the digits and stops reloading.
    let page = browser
        .get("/login/wechat?next=%2Fapps%2Ffiles%2F")
        .await
        .text();
    assert!(page.contains(t().wechat_sign_in_enter), "{page}");
    assert!(!page.contains("http-equiv=\"refresh\""), "{page}");
    assert_eq!(
        browser.get("/login/wechat/status").await.text(),
        r#"{"stage":"code"}"#
    );

    // Confirmed on the phone: the digits.
    api.accept("confirm-1", ALICE_OPENID);
    let confirmed = mini.confirm(&ticket, "confirm-1").await;
    assert_eq!(confirmed.status, StatusCode::OK, "{}", confirmed.json());
    let code = confirmed.json()["enter_code"].as_str().unwrap().to_owned();
    assert!(code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()));
    // Only digests are stored.
    let stored: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT code_hash FROM wechat_sign_in_tickets WHERE code_hash IS NOT NULL",
    )
    .fetch_all(&f.state.db)
    .await
    .unwrap();
    assert!(stored.len() == 1 && stored[0].len() == 32);

    // Another browser cannot enter them: the sign-in belongs to the browser that shows it.
    let mut stranger = Browser::new(&f.state);
    let foreign = enter(&mut stranger, &code, "%2Fapps%2Ffiles%2F").await;
    assert_ne!(foreign.status, StatusCode::SEE_OTHER);
    // A wrong try counts; the right digits sign in, without a second step.
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let refused = enter(&mut browser, wrong, "%2Fapps%2Ffiles%2F").await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused
            .text()
            .contains(&fill(t().wechat_sign_in_wrong, &["2"]))
    );
    let signed = enter(&mut browser, &code, "/apps/files/").await;
    assert_eq!(signed.status, StatusCode::SEE_OTHER, "{}", signed.text());
    assert_eq!(signed.location(), "/apps/files/");
    let account = browser.get("/account/").await;
    assert_eq!(account.status, StatusCode::OK);
    assert!(
        !account.text().contains("id=\"tf-on-password\""),
        "a fresh sign-in confirms"
    );
    assert_eq!(mini.flow(&ticket).await.json()["stage"], "done");
    // Done is done: the digits do not sign in twice.
    let mut again = Browser::new(&f.state);
    assert_ne!(
        enter(&mut again, &code, "/apps/files/").await.status,
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn web_sign_ins_are_refused_with_the_reason() {
    let (f, api, wechat) = with_web_sign_in().await;
    let mini = Mini::new(&f);
    let mut owner = Browser::new(&f.state);
    let csrf = owner.sign_in().await;
    bind_alice(&mut owner, &csrf, &mini, &api, &wechat).await;
    let mut browser = Browser::new(&f.state);
    let ticket = sign_in_ticket(&mut browser, &wechat, "/login/wechat").await;

    // The phone rule and the scene rule; the in-app scanner counts as a scan.
    api.accept("desk", ALICE_OPENID);
    let desktop = mini
        .post(
            "/gono/v1/wechat/scan",
            &json!({ "ticket": ticket, "code": "desk", "scene": 1011, "platform": "windows" }),
        )
        .await;
    assert_eq!(
        desktop.error(),
        (StatusCode::FORBIDDEN, "desktop_client".to_owned())
    );
    let forwarded = mini
        .post(
            "/gono/v1/wechat/scan",
            &json!({ "ticket": ticket, "code": "desk", "scene": 1007, "platform": "ios" }),
        )
        .await;
    assert_eq!(
        forwarded.error(),
        (StatusCode::FORBIDDEN, "wrong_scene".to_owned())
    );
    api.accept("in-app", ALICE_OPENID);
    let scanner = mini
        .post(
            "/gono/v1/wechat/scan",
            &json!({
                "ticket": ticket, "code": "in-app", "scene": 1001, "platform": "android",
                "source": "scan_code",
            }),
        )
        .await;
    assert_eq!(scanner.status, StatusCode::OK, "{}", scanner.json());

    // Another WeChat with an account finds it taken, and cannot confirm or deny it.
    let carol = add_user(&f, "carol").await;
    insert_identity(&f, carol, "oCarol").await;
    api.accept("carol-scan", "oCarol");
    assert_eq!(
        mini.at(3).scan(&ticket, "carol-scan").await.error(),
        (StatusCode::CONFLICT, "ticket_taken".to_owned())
    );
    api.accept("carol-confirm", "oCarol");
    assert_eq!(
        mini.at(3).confirm(&ticket, "carol-confirm").await.error(),
        (StatusCode::FORBIDDEN, "not_permitted".to_owned())
    );

    // Denied on the phone: the browser says so and starts over on request.
    api.accept("deny", ALICE_OPENID);
    let denied = mini
        .post(
            "/gono/v1/wechat/deny",
            &json!({ "ticket": ticket, "code": "deny", "scene": 1011, "platform": "ios" }),
        )
        .await;
    assert_eq!(denied.status, StatusCode::NO_CONTENT);
    assert_eq!(mini.flow(&ticket).await.json()["stage"], "denied");
    let page = browser.get("/login/wechat").await;
    assert!(
        page.text().contains(t().wechat_sign_in_denied),
        "{}",
        page.text()
    );
    let csrf = page.field("name=\"csrf\" value=\"");
    let restarted = browser
        .post("/login/wechat/restart", &[("csrf", &csrf), ("next", "")])
        .await;
    assert_eq!(restarted.status, StatusCode::SEE_OTHER);
    let second = sign_in_ticket(&mut browser, &wechat, "/login/wechat").await;
    assert_ne!(second, ticket);
    api.accept("late", ALICE_OPENID);
    assert_eq!(
        mini.scan(&ticket, "late").await.error(),
        (StatusCode::GONE, "ticket_expired".to_owned())
    );

    // Three wrong tries end it.
    api.accept("s2", ALICE_OPENID);
    mini.scan(&second, "s2").await;
    api.accept("c2", ALICE_OPENID);
    let code = mini.confirm(&second, "c2").await.json()["enter_code"]
        .as_str()
        .unwrap()
        .to_owned();
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..2 {
        assert_eq!(
            enter(&mut browser, wrong, "").await.status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let ended = enter(&mut browser, wrong, "").await;
    assert_eq!(ended.status, StatusCode::FORBIDDEN);
    assert!(ended.text().contains(t().wechat_sign_in_tries_out));
    let after = enter(&mut browser, &code, "").await;
    assert_eq!(after.status, StatusCode::OK, "nothing to enter any more");
    assert!(after.text().contains(t().wechat_sign_in_tries_out));
    assert_eq!(mini.flow(&second).await.json()["stage"], "tries");

    // A disabled account's WeChat signs in nowhere.
    let third = {
        let mut fresh = Browser::new(&f.state);
        sign_in_ticket(&mut fresh, &wechat, "/login/wechat").await
    };
    users::set_enabled(&f.state.db, &Username::new("alice").unwrap(), false)
        .await
        .unwrap();
    api.accept("s3", ALICE_OPENID);
    assert_eq!(
        mini.at(4).scan(&third, "s3").await.error(),
        (StatusCode::FORBIDDEN, "account_disabled".to_owned())
    );
    // Unknown tickets.
    assert_eq!(
        mini.at(5).flow(&"x".repeat(22)).await.error(),
        (StatusCode::GONE, "ticket_expired".to_owned())
    );
}

#[tokio::test]
async fn without_web_sign_in_nothing_answers() {
    let (f, api, _) = with_wechat(None).await;
    let mut browser = Browser::new(&f.state);
    assert!(!browser.get("/login").await.text().contains("/login/wechat"));
    assert_eq!(
        browser.get("/login/wechat").await.status,
        StatusCode::NOT_FOUND
    );
    let mini = Mini::new(&f);
    api.accept("x", ALICE_OPENID);
    assert_eq!(
        mini.scan(&"a".repeat(22), "x").await.error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );
}

#[tokio::test]
async fn an_account_confirms_it_is_you_with_a_scan() {
    let (f, api, wechat) = with_web_sign_in().await;
    let mini = Mini::new(&f);
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    bind_alice(&mut browser, &csrf, &mini, &api, &wechat).await;
    // Another browser session, not confirmed, of an account without a password.
    let mut other = Browser::new(&f.state);
    other.sign_in().await;
    sqlx::query("UPDATE users SET password_hash = NULL WHERE username = 'alice'")
        .execute(&f.state.db)
        .await
        .unwrap();
    let confirm = other.get("/account/identities/wechat/unbind").await.text();
    let link =
        "href=\"/login/wechat?purpose=reauth&#38;next=%2Faccount%2Fidentities%2Fwechat%2Funbind\"";
    assert!(confirm.contains(link), "{confirm}");
    let path = "/login/wechat?purpose=reauth&next=%2Faccount%2Fidentities%2Fwechat%2Funbind";
    let ticket = sign_in_ticket(&mut other, &wechat, path).await;
    // Another account's WeChat may not confirm it.
    let carol = add_user(&f, "carol").await;
    insert_identity(&f, carol, "oCarol").await;
    api.accept("carol", "oCarol");
    assert_eq!(
        mini.at(3).scan(&ticket, "carol").await.error(),
        (StatusCode::FORBIDDEN, "not_permitted".to_owned())
    );
    api.accept("scan", ALICE_OPENID);
    assert_eq!(mini.scan(&ticket, "scan").await.json()["kind"], "reauth");
    api.accept("confirm", ALICE_OPENID);
    let code = mini.confirm(&ticket, "confirm").await.json()["enter_code"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = other.get(path).await;
    let csrf = page.field("name=\"csrf\" value=\"");
    let confirmed = other
        .post(
            "/login/wechat",
            &[
                ("csrf", &csrf),
                ("code", &code),
                ("next", "/account/identities/wechat/unbind"),
                ("purpose", "reauth"),
            ],
        )
        .await;
    assert_eq!(confirmed.location(), "/account/identities/wechat/unbind");
    // Confirmed now, the unbind page asks for nothing more (and refuses the last way in).
    let page = other.get("/account/identities/wechat/unbind").await.text();
    assert!(!page.contains("/login/wechat?purpose=reauth"), "{page}");
}

#[tokio::test]
async fn the_mini_program_signs_up_renames_and_deletes_an_account() {
    let mut f = fixture().await;
    let api = Arc::new(FakeApi::default());
    let closed = Arc::new(WeChat::new(
        APP_ID,
        Url::parse(PREFIX).unwrap(),
        api.clone(),
        None,
    ));
    f.state.wechat = Some(closed);
    let mini = Mini::new(&f);
    api.accept("s0", "oNew");
    let answer = mini.session("s0").await.json();
    assert_eq!(answer["signup"], false);
    let token = answer["signup_token"].as_str().unwrap().to_owned();
    let refused = mini
        .post(
            "/gono/v1/wechat/signup",
            &json!({ "signup_token": token, "scene": 1011, "platform": "ios" }),
        )
        .await;
    assert_eq!(
        refused.error(),
        (StatusCode::FORBIDDEN, "signup_closed".to_owned())
    );

    let open = Arc::new(
        WeChat::new(APP_ID, Url::parse(PREFIX).unwrap(), api.clone(), None).with_signup(true),
    );
    f.state.wechat = Some(open);
    let mini = Mini::new(&f);
    let token = mini.signup(&api, "s1", "oNew").await;
    // Only on a phone, but from any scene, as `session`.
    let desktop = mini
        .post(
            "/gono/v1/wechat/signup",
            &json!({ "signup_token": token, "scene": 1001, "platform": "windows" }),
        )
        .await;
    assert_eq!(
        desktop.error(),
        (StatusCode::FORBIDDEN, "desktop_client".to_owned())
    );
    let created = mini
        .post(
            "/gono/v1/wechat/signup",
            &json!({ "signup_token": token, "scene": 1001, "platform": "ios" }),
        )
        .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    let body = created.json();
    let session = body["session"].as_str().unwrap().to_owned();
    let username = body["account"]["username"].as_str().unwrap().to_owned();
    assert!(
        username.starts_with("wx") && username.len() == 10,
        "{username}"
    );
    assert_eq!(body["account"]["display_name"], "新用户");
    assert_eq!(body["account"]["services"]["files"], false);
    assert_eq!(body["account"]["services"]["direct"], false);
    // No web password, and the username can still change.
    assert_eq!(body["account"]["has_password"], false);
    assert_eq!(body["account"]["can_delete"], true);
    assert_eq!(body["account"]["can_change_username"], true);
    // Bound since the account was made.
    let made_at = body["account"]["wechat"]["bound_at"].as_i64().unwrap();
    assert!((db::unix_now() - made_at).abs() < 60, "{made_at}");
    let user = users::get(&f.state.db, &Username::new(username.clone()).unwrap())
        .await
        .unwrap();
    assert!(!user.has_password);
    assert_eq!(user.created_via, users::CreatedVia::WeChat);
    // The token is used up.
    let again = mini
        .post(
            "/gono/v1/wechat/signup",
            &json!({ "signup_token": token, "scene": 1011, "platform": "ios" }),
        )
        .await;
    assert_eq!(
        again.error(),
        (StatusCode::UNAUTHORIZED, "session_expired".to_owned())
    );

    // Renaming, with the session.
    let rename = |name: &str| {
        let body = json!({ "username": name }).to_string();
        let bearer = format!("Bearer {session}");
        let mini = &mini;
        async move {
            mini.send(
                "POST",
                "/gono/v1/wechat/account",
                &[
                    ("Authorization", &bearer),
                    ("Content-Type", "application/json"),
                ],
                Body::from(body),
            )
            .await
        }
    };
    assert_eq!(
        rename("alice").await.error(),
        (StatusCode::CONFLICT, "username_taken".to_owned())
    );
    // Both at once.
    let renamed = mini
        .act(
            "POST",
            "/gono/v1/wechat/account",
            &session,
            &json!({ "username": "wanda", "display_name": "Wanda W" }),
        )
        .await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.json());
    assert_eq!(renamed.json()["username"], "wanda");
    assert_eq!(renamed.json()["display_name"], "Wanda W");
    assert_eq!(renamed.json()["wechat"]["bound_at"], made_at);
    assert_eq!(renamed.json()["offered"]["webdav"], true);
    assert_eq!(rename("wanda2").await.status, StatusCode::TOO_MANY_REQUESTS);
    // Once an app password exists, the username is in use: the answer says so, as `rename` does.
    gono_server_core::app_passwords::create(
        &f.state.db,
        user.id,
        "phone",
        vec![gono_server_core::app_passwords::Scope::full_access()],
        None,
    )
    .await
    .unwrap();
    let read = mini.account(&session).await.json();
    assert_eq!(read["can_change_username"], false);
    assert_eq!(read["has_password"], false);
    // A web login password does not keep an account made by a sign-up from deleting itself.
    sqlx::query("UPDATE users SET password_hash = 'x' WHERE id = ?")
        .bind(user.id)
        .execute(&f.state.db)
        .await
        .unwrap();
    let read = mini.account(&session).await.json();
    assert_eq!(read["has_password"], true);
    assert_eq!(read["can_delete"], true);

    // Deleting needs a fresh code of the same WeChat and the username.
    let delete = |code: &str, confirm: &str| {
        let body = json!({ "code": code, "platform": "ios", "confirm": confirm }).to_string();
        let bearer = format!("Bearer {session}");
        let mini = &mini;
        async move {
            mini.send(
                "POST",
                "/gono/v1/wechat/account/delete",
                &[
                    ("Authorization", &bearer),
                    ("Content-Type", "application/json"),
                ],
                Body::from(body),
            )
            .await
        }
    };
    api.accept("d0", "oNew");
    assert_eq!(
        delete("d0", "wrong").await.error(),
        (StatusCode::BAD_REQUEST, "bad_request".to_owned())
    );
    api.accept("d1", BOB_OPENID);
    insert_identity(&f, add_user(&f, "bob").await, BOB_OPENID).await;
    assert_eq!(
        delete("d1", "wanda").await.error(),
        (StatusCode::FORBIDDEN, "not_permitted".to_owned())
    );
    api.accept("d2", "oNew");
    assert_eq!(delete("d2", "wanda").await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        mini.account(&session).await.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned()),
        "its sessions ended"
    );
    api.accept("s2", "oNew");
    let pending = mini.session("s2").await;
    assert_eq!(pending.status, StatusCode::CONFLICT);
    assert_eq!(pending.json()["error"], "deletion_pending");
    assert!(pending.json()["until"].as_i64().unwrap() > db::unix_now());
    // Undone within the 7 days: a session again.
    api.accept("r1", "oNew");
    let restored = mini
        .post(
            "/gono/v1/wechat/account/restore",
            &json!({ "code": "r1", "platform": "ios" }),
        )
        .await;
    assert_eq!(restored.status, StatusCode::OK, "{}", restored.json());
    assert_eq!(restored.json()["account"]["username"], "wanda");
    assert_eq!(restored.json()["account"]["wechat"]["bound_at"], made_at);
    let entries = audit::list(&f.state.db, Some(user.id), None, 10)
        .await
        .unwrap();
    let kinds: Vec<&str> = entries.iter().map(|entry| entry.kind.as_str()).collect();
    assert_eq!(
        kinds[..5],
        [
            "account.deletion_cancelled",
            "account.deletion_requested",
            "account.renamed",
            "identity.bound",
            "account.created"
        ]
    );
}

#[tokio::test]
async fn the_account_page_renames_a_self_service_account_until_it_is_used() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    assert!(
        !browser
            .get("/account/")
            .await
            .text()
            .contains("action=\"/account/username\""),
        "made by an admin"
    );
    sqlx::query("UPDATE users SET created_via = 'google' WHERE username = 'alice'")
        .execute(&f.state.db)
        .await
        .unwrap();
    // alice has an app password: her username is in use.
    assert!(
        !browser
            .get("/account/")
            .await
            .text()
            .contains("action=\"/account/username\"")
    );
    sqlx::query("DELETE FROM app_passwords")
        .execute(&f.state.db)
        .await
        .unwrap();
    let page = browser.get("/account/").await;
    assert!(
        page.text().contains("action=\"/account/username\""),
        "{}",
        page.text()
    );
    let csrf = page.csrf();
    let renamed = browser
        .post(
            "/account/username",
            &[("csrf", &csrf), ("username", "alicia")],
        )
        .await;
    assert_eq!(renamed.location(), "/account/?done=username");
    let page = browser.get("/account/?done=username").await.text();
    assert!(page.contains(t().notice_username_changed), "{page}");
    let soon = browser
        .post(
            "/account/username",
            &[("csrf", &csrf), ("username", "alicia2")],
        )
        .await;
    assert_eq!(soon.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(soon.text().contains(t().err_username_soon));
}

#[tokio::test]
async fn the_session_lists_the_devices_of_its_account() {
    let (mut f, api, _) = with_wechat(None).await;
    let session = alice_session(&f, &Mini::new(&f), &api).await;
    // Without remote connectivity the server has no devices to show.
    let listed = Mini::new(&f)
        .with_bearer("GET", "/gono/v1/wechat/devices", &session)
        .await;
    assert_eq!(listed.json(), json!({ "devices": [], "limit": 50 }));

    connect_on(&mut f).await;
    let mini = Mini::new(&f);
    let alice_id = alice(&f).await.id;
    let home = super::register_device(&f.state, alice_id, 1, "Home PC").await;
    let laptop = super::register_device(&f.state, alice_id, 2, "Laptop").await;
    let old = super::register_device(&f.state, alice_id, 3, "Old PC").await;
    // A licence-only device has a page of its own, not a place in the list.
    let app = super::register_device_as(&f.state, alice_id, 5, "App Mac", "example-app").await;
    let bob = add_user_with_direct(&f, "bob").await;
    super::register_device(&f.state, bob, 4, "Bob's PC").await;
    let now = db::unix_now();
    devices::leave(&f.state.db, laptop.id, audit::Actor::User, now)
        .await
        .unwrap();
    devices::revoke(
        &f.state.db,
        &f.state.products,
        alice_id,
        &[old.endpoint_id],
        devices::RevokedBy::AccountPage,
        None,
        now,
    )
    .await
    .unwrap();

    let listed = mini
        .with_bearer("GET", "/gono/v1/wechat/devices", &session)
        .await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.json());
    assert_eq!(listed.header("cache-control"), "no-store");
    let body = listed.json();
    assert_eq!(body["limit"], 50);
    let entries = body["devices"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "the account's own devices only: {body}");
    let entry = |name: &str| {
        entries
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("no {name}: {body}"))
            .clone()
    };
    // An active device that never connected.
    assert_eq!(
        entry("Home PC"),
        json!({
            "endpoint_id": home.endpoint_id.to_hex(),
            "short_id": home.endpoint_id.short(),
            "name": "Home PC",
            "product": "example-remote",
            "product_name": "示例远程",
            "platform": "windows",
            "platform_name": "Windows",
            "version": "",
            "registered_at": home.registered_at,
            "online": false,
            "last_seen_at": null,
            "accept_remote": home.accept_remote,
            "unattended": false,
            "state": "active",
            "signed_out_at": null,
            "revoked_at": null,
        })
    );
    let signed_out = entry("Laptop");
    assert_eq!(signed_out["state"], "signed_out");
    assert_eq!(signed_out["signed_out_at"], now);
    assert_eq!(signed_out["revoked_at"], Value::Null);
    let revoked = entry("Old PC");
    assert_eq!(revoked["state"], "revoked");
    assert_eq!(revoked["revoked_at"], now);
    assert_eq!(revoked["signed_out_at"], Value::Null);
    // Never the services or an address.
    for entry in entries {
        let keys: Vec<&String> = entry.as_object().unwrap().keys().collect();
        assert!(
            keys.iter()
                .all(|key| *key != "services" && !key.contains("addr")),
            "{keys:?}"
        );
    }

    let hidden = mini
        .with_bearer(
            "GET",
            &format!("/gono/v1/wechat/devices/{}", app.endpoint_id.to_hex()),
            &session,
        )
        .await;
    assert_eq!(
        hidden.error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );

    // Without a session, nothing.
    let anonymous = mini
        .send("GET", "/gono/v1/wechat/devices", &[], Body::empty())
        .await;
    assert_eq!(
        anonymous.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
}

#[tokio::test]
async fn the_session_shows_a_device_with_the_devices_it_introduced() {
    let (mut f, api, _) = with_wechat(None).await;
    let session = alice_session(&f, &Mini::new(&f), &api).await;
    let alice_id = alice(&f).await.id;
    connect_on(&mut f).await;
    let mini = Mini::new(&f);
    let phone = super::register_device(&f.state, alice_id, 1, "Phone").await;
    let work = super::register_device(&f.state, alice_id, 2, "Work PC").await;
    let laptop = super::register_device(&f.state, alice_id, 3, "Laptop").await;
    for subject in [&work, &laptop] {
        devices::record_approval(&f.state.db, alice_id, phone.id, subject.id, &json!({}), 1)
            .await
            .unwrap();
    }
    let path = |hex: &str| format!("/gono/v1/wechat/devices/{hex}");

    let shown = mini
        .with_bearer("GET", &path(&phone.endpoint_id.to_hex()), &session)
        .await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.json());
    let body = shown.json();
    assert_eq!(body["name"], "Phone");
    assert_eq!(body["short_id"], phone.endpoint_id.short());
    assert_eq!(body["state"], "active");
    let introduced: Vec<&str> = body["introduced"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(introduced, ["Work PC", "Laptop"]);
    assert_eq!(body["introduced"][0]["short_id"], work.endpoint_id.short());
    assert_eq!(body["introduced"][0]["platform_name"], "Windows");
    // A device that introduced nothing.
    let shown = mini
        .with_bearer("GET", &path(&laptop.endpoint_id.to_hex()), &session)
        .await;
    assert_eq!(shown.json()["introduced"], json!([]));

    // A revoked device is still shown, as on the account page, with when it was revoked; the
    // devices it introduced leave the list once revoked themselves.
    let now = db::unix_now();
    devices::revoke(
        &f.state.db,
        &f.state.products,
        alice_id,
        &[work.endpoint_id],
        devices::RevokedBy::AccountPage,
        None,
        now,
    )
    .await
    .unwrap();
    let shown = mini
        .with_bearer("GET", &path(&work.endpoint_id.to_hex()), &session)
        .await
        .json();
    assert_eq!(
        (shown["state"].clone(), shown["revoked_at"].clone()),
        (json!("revoked"), json!(now))
    );
    let shown = mini
        .with_bearer("GET", &path(&phone.endpoint_id.to_hex()), &session)
        .await
        .json();
    assert_eq!(shown["introduced"].as_array().unwrap().len(), 1);

    // Another account's device, an unknown one and a malformed ID look the same.
    let bob = add_user_with_direct(&f, "bob").await;
    let bobs = super::register_device(&f.state, bob, 4, "Bob's PC").await;
    for hex in [
        bobs.endpoint_id.to_hex(),
        "5".repeat(64),
        "not-an-id".to_owned(),
        "AB".repeat(32),
    ] {
        assert_eq!(
            mini.with_bearer("GET", &path(&hex), &session).await.error(),
            (StatusCode::NOT_FOUND, "not_found".to_owned()),
            "{hex}"
        );
    }
    // Without a session, nothing.
    assert_eq!(
        mini.send(
            "GET",
            &path(&phone.endpoint_id.to_hex()),
            &[],
            Body::empty()
        )
        .await
        .error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
}

#[tokio::test]
async fn the_mini_program_stops_remote_access_for_a_device_with_a_fresh_code() {
    let (mut f, api, _) = with_wechat(None).await;
    let session = alice_session(&f, &Mini::new(&f), &api).await;
    let alice_id = alice(&f).await.id;
    connect_on(&mut f).await;
    let mini = Mini::new(&f);
    let home = super::register_device(&f.state, alice_id, 1, "Home PC").await;
    let lost = super::register_device(&f.state, alice_id, 2, "Lost PC").await;
    let bob = add_user_with_direct(&f, "bob").await;
    let bobs = super::register_device(&f.state, bob, 3, "Bob's PC").await;
    insert_identity(&f, bob, BOB_OPENID).await;
    let path = |device: &devices::Device| {
        format!(
            "/gono/v1/wechat/devices/{}/sign-out",
            device.endpoint_id.to_hex()
        )
    };
    let sign_out = |device: &devices::Device, body: Value| {
        let path = path(device);
        let mini = &mini;
        let session = session.clone();
        async move { mini.act("POST", &path, &session, &body).await }
    };
    let signed_out = |id: i64| {
        let db = f.state.db.clone();
        async move {
            devices::get(&db, id)
                .await
                .unwrap()
                .unwrap()
                .is_signed_out()
        }
    };

    // Each of these is refused, and counts as one of the account's actions.
    api.accept("bobs-code", BOB_OPENID);
    api.accept("strangers-code", "oStranger");
    for (body, status, code) in [
        (
            json!({ "platform": "ios" }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            json!({ "code": "c1", "platform": "windows" }),
            StatusCode::FORBIDDEN,
            "desktop_client",
        ),
        (
            json!({ "code": "unknown", "platform": "ios" }),
            StatusCode::BAD_REQUEST,
            "code_invalid",
        ),
        // The fresh code must be of alice's WeChat: not of another account's, nor of a WeChat
        // bound to nothing.
        (
            json!({ "code": "bobs-code", "platform": "ios" }),
            StatusCode::FORBIDDEN,
            "not_permitted",
        ),
        (
            json!({ "code": "strangers-code", "platform": "android" }),
            StatusCode::FORBIDDEN,
            "not_permitted",
        ),
    ] {
        assert_eq!(
            sign_out(&home, body.clone()).await.error(),
            (status, code.to_owned()),
            "{body}"
        );
    }
    assert!(!signed_out(home.id).await);

    // With it, and even without direct connections (decided on 2026-11-24): the credential is
    // gone, the entry stays, and the audit log names the mini program.
    users::set_services(
        &f.state.db,
        &Username::new("alice").unwrap(),
        gono_server_core::services::Services::NONE,
    )
    .await
    .unwrap();
    api.accept("alice-1", ALICE_OPENID);
    let done = sign_out(&home, json!({ "code": "alice-1", "platform": "ios" })).await;
    assert_eq!(done.status, StatusCode::NO_CONTENT, "{:?}", done.body);
    assert!(signed_out(home.id).await);
    let entries = audit::list(&f.state.db, Some(alice_id), None, 10)
        .await
        .unwrap();
    assert_eq!(
        (entries[0].kind.as_str(), entries[0].actor.as_str()),
        ("device.removed", "mini_program")
    );
    // Signed out already: done all the same.
    api.accept("alice-2", ALICE_OPENID);
    assert_eq!(
        sign_out(&home, json!({ "code": "alice-2", "platform": "ios" }))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    // A revoked device, and another account's.
    devices::revoke(
        &f.state.db,
        &f.state.products,
        alice_id,
        &[lost.endpoint_id],
        devices::RevokedBy::AccountPage,
        None,
        db::unix_now(),
    )
    .await
    .unwrap();
    api.accept("alice-3", ALICE_OPENID);
    assert_eq!(
        sign_out(&lost, json!({ "code": "alice-3", "platform": "ios" }))
            .await
            .error(),
        (StatusCode::CONFLICT, "device_revoked".to_owned())
    );
    assert_eq!(
        sign_out(&bobs, json!({ "code": "alice-3", "platform": "ios" }))
            .await
            .error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );
    assert!(!signed_out(bobs.id).await);

    // That made ten actions this minute: the eleventh waits, from any address.
    api.accept("alice-4", ALICE_OPENID);
    assert_eq!(
        sign_out(&home, json!({ "code": "alice-4", "platform": "ios" }))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let limited = mini
        .at(9)
        .act(
            "POST",
            &path(&home),
            &session,
            &json!({ "code": "alice-4", "platform": "ios" }),
        )
        .await;
    assert_eq!(limited.error().0, StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.header("retry-after").parse::<u64>().unwrap() >= 1);

    // Without a session, nothing.
    assert_eq!(
        mini.send("POST", &path(&home), &[], Body::empty())
            .await
            .error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
}

#[tokio::test]
async fn the_mini_program_shows_what_entitlements_grant() {
    use gono_server_core::entitlements::{self, NewGrant, Source};

    let (mut f, api, _) = with_wechat(None).await;
    f.state.products = Arc::new(super::grants::products());
    let session = alice_session(&f, &Mini::new(&f), &api).await;
    let alice_id = alice(&f).await.id;
    connect_on(&mut f).await;
    let mini = Mini::new(&f);
    assert_eq!(mini.account(&session).await.json()["granted"], json!([]));

    let now = db::unix_now();
    for (product, plan) in [("plus", "month"), ("tool", "licence")] {
        let (found, plan) = f.state.products.plan(product, plan).unwrap();
        entitlements::grant(
            &f.state.db,
            &f.state.products,
            alice_id,
            &NewGrant::of(found, plan, Source::Admin, audit::Actor::Cli),
            now,
        )
        .await
        .unwrap();
    }
    let account = mini.account(&session).await.json();
    let granted = account["granted"].as_array().unwrap();
    assert_eq!(granted.len(), 2, "{granted:?}");
    assert_eq!(granted[0]["service"], "files");
    assert_eq!(granted[1]["service"], "webdav");
    assert_eq!(granted[0]["product"], "plus");
    assert_eq!(granted[0]["name"], "Plus");
    assert!(granted[0]["ends_at"].as_i64().unwrap() > now);
    let products = account["products"].as_array().unwrap();
    let plus = products.iter().find(|p| p["product"] == "plus").unwrap();
    assert_eq!(plus["entitlement"]["services"], json!(["files", "webdav"]));
    let tool = products.iter().find(|p| p["product"] == "tool").unwrap();
    assert_eq!(tool["entitlement"]["perpetual"], true);
    assert!(tool["entitlement"]["updates_until"].as_i64().unwrap() > now);
    assert_eq!(tool["entitlement"]["plan_name"], "永久许可");
}

#[tokio::test]
async fn the_mini_program_quotes_when_the_updates_of_a_perpetual_licence_end() {
    use gono_server_core::entitlements::{self, NewGrant, Source};

    const PRICES: &str = "/gono/v1/wechat/products/tool/prices";
    const QUOTE: &str = "/gono/v1/wechat/products/tool/quote?kind=plan&plan=licence";
    const DAY: i64 = 86_400;
    let (mut f, api, _) = with_wechat(None).await;
    super::offer_products(&mut f).await;
    f.state.products = Arc::new(super::grants::products());
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;

    // Bought now: 12 months of updates from now.
    let now = db::unix_now();
    let prices = mini.with_bearer("GET", PRICES, &session).await.json();
    let licence = &prices["plans"][0];
    assert_eq!(licence["perpetual"], true, "{prices}");
    assert_eq!(licence["renewal"], false, "{prices}");
    let first = licence["updates_until"].as_i64().unwrap();
    assert!(
        (now + 360 * DAY..now + 370 * DAY).contains(&first),
        "{prices}"
    );

    // Held: renewing adds 12 months to the updates left.
    let (found, plan) = f.state.products.plan("tool", "licence").unwrap();
    entitlements::grant(
        &f.state.db,
        &f.state.products,
        alice(&f).await.id,
        &NewGrant::of(found, plan, Source::Admin, audit::Actor::Cli),
        now,
    )
    .await
    .unwrap();
    let prices = mini.with_bearer("GET", PRICES, &session).await.json();
    let licence = &prices["plans"][0];
    assert_eq!(licence["renewal"], true, "{prices}");
    let renewed = licence["updates_until"].as_i64().unwrap();
    assert!(renewed >= first + 360 * DAY, "{prices}");
    let quote = mini.with_bearer("GET", QUOTE, &session).await.json();
    assert_eq!(quote["updates_until"], renewed, "{quote}");
    assert_eq!(quote["amount"], 6800, "{quote}");
}

#[tokio::test]
async fn the_mini_program_quotes_the_upgrade_of_a_perpetual_licence() {
    use gono_server_core::entitlements::{self, NewGrant, Source};

    const QUOTE: &str = "/gono/v1/wechat/products/suite/quote?kind=upgrade&plan=pro";
    let (mut f, api, _) = with_wechat(None).await;
    super::offer_products(&mut f).await;
    f.state.products = Arc::new(super::grants::products());
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;

    // Without a licence of a lower tier, a perpetual plan is no upgrade.
    let refused = mini.with_bearer("GET", QUOTE, &session).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(refused.json()["error"], "perpetual");

    let now = db::unix_now();
    let (found, plan) = f.state.products.plan("suite", "standard").unwrap();
    entitlements::grant(
        &f.state.db,
        &f.state.products,
        alice(&f).await.id,
        &NewGrant::of(found, plan, Source::Admin, audit::Actor::Cli),
        now,
    )
    .await
    .unwrap();
    let quote = mini.with_bearer("GET", QUOTE, &session).await.json();
    assert_eq!(quote["kind"], "upgrade", "{quote}");
    assert_eq!(quote["perpetual"], true, "{quote}");
    assert_eq!(quote["list"], 20_000, "{quote}");
    assert_eq!(quote["licence_list"], 19_800, "{quote}");
    assert_eq!(quote["credit"], 0, "{quote}");
    assert_eq!(quote["amount"], 20_000, "{quote}");
    assert_eq!(quote["replaces"], "standard", "{quote}");
    assert_eq!(quote["updates_until"], quote["until"], "{quote}");
    let prices = mini
        .with_bearer("GET", "/gono/v1/wechat/products/suite/prices", &session)
        .await
        .json();
    assert_eq!(prices["upgrades"][0]["plan"], "pro", "{prices}");
    assert_eq!(prices["upgrades"][0]["amount"], 20_000, "{prices}");
}

#[tokio::test]
async fn the_mini_program_shows_a_licence_only_product_and_removes_its_devices_with_a_fresh_code() {
    use gono_server_core::entitlements::{self, NewGrant, Source};

    let (mut f, api, _) = with_wechat(None).await;
    let session = alice_session(&f, &Mini::new(&f), &api).await;
    let alice_id = alice(&f).await.id;
    connect_on(&mut f).await;
    let mini = Mini::new(&f);
    let laptop = super::register_device_as(&f.state, alice_id, 1, "Laptop", "example-app").await;
    let desk = super::register_device_as(&f.state, alice_id, 2, "Desk", "example-app").await;
    // A device of a remote product is not one of Example App's.
    super::register_device(&f.state, alice_id, 3, "Home PC").await;
    let bob = add_user_with_direct(&f, "bob").await;
    let bobs = super::register_device_as(&f.state, bob, 4, "Bob's", "example-app").await;
    insert_identity(&f, bob, BOB_OPENID).await;

    // Without an entitlement: the product is listed all the same, with no seat taken.
    let account = mini.account(&session).await;
    assert_eq!(account.status, StatusCode::OK);
    let account = account.json();
    let products = account["products"].as_array().unwrap();
    assert_eq!(products.len(), 1, "{products:?}");
    assert_eq!(products[0]["product"], "example-app");
    assert!(products[0]["entitlement"].is_null());
    assert_eq!(products[0]["seats"], json!({ "taken": 0, "limit": 5 }));

    // A year, and a seat taken by the laptop.
    let now = db::unix_now();
    entitlements::grant(
        &f.state.db,
        &f.state.products,
        alice_id,
        &NewGrant::of(
            f.state.products.find("example-app").unwrap(),
            f.state.products.plan("example-app", "year").unwrap().1,
            Source::Admin,
            audit::Actor::Cli,
        ),
        now,
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO licences (device_id, user_id, product, token_id, kid, token, seated_at, \
         issued_at, expires_at) VALUES (?, ?, 'example-app', 'l_0000000000000001', 'k', 't', ?, ?, ?)",
    )
    .bind(laptop.id)
    .bind(alice_id)
    .bind(now)
    .bind(now)
    .bind(now + 86_400)
    .execute(&f.state.db)
    .await
    .unwrap();
    let account = mini.account(&session).await.json();
    let summary = &account["products"][0];
    assert_eq!(summary["entitlement"]["plan"], "year");
    assert_eq!(summary["entitlement"]["active"], true);
    assert_eq!(summary["seats"], json!({ "taken": 1, "limit": 5 }));

    // The product's page lists alice's two devices, the laptop with its seat.
    let page = mini
        .with_bearer("GET", "/gono/v1/wechat/products/example-app", &session)
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let page = page.json();
    assert_eq!(page["product"], "example-app");
    assert_eq!(page["seats"], json!({ "taken": 1, "limit": 5 }));
    assert_eq!(page["licences_offered"], false);
    let listed = page["devices"].as_array().unwrap();
    let mut names: Vec<&str> = listed.iter().map(|d| d["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(names, ["Desk", "Laptop"]);
    let entry = listed.iter().find(|d| d["name"] == "Laptop").unwrap();
    assert_eq!(entry["endpoint_id"], laptop.endpoint_id.to_hex());
    assert_eq!(entry["licensed_until"], now + 86_400);
    assert_eq!(entry["platform_name"], "Windows");
    let entry = listed.iter().find(|d| d["name"] == "Desk").unwrap();
    assert_eq!(entry["endpoint_id"], desk.endpoint_id.to_hex());
    assert!(entry["licensed_until"].is_null());
    // Only licence-only products have a page.
    for slug in ["example-remote", "nothing"] {
        assert_eq!(
            mini.with_bearer("GET", &format!("/gono/v1/wechat/products/{slug}"), &session)
                .await
                .error(),
            (StatusCode::NOT_FOUND, "not_found".to_owned()),
            "{slug}"
        );
    }

    let path = |device: &devices::Device| {
        format!(
            "/gono/v1/wechat/products/example-app/devices/{}/remove",
            device.endpoint_id.to_hex()
        )
    };
    let remove = |device: &devices::Device, body: Value| {
        let path = path(device);
        let mini = &mini;
        let session = session.clone();
        async move { mini.act("POST", &path, &session, &body).await }
    };
    let signed_out = |id: i64| {
        let db = f.state.db.clone();
        async move {
            devices::get(&db, id)
                .await
                .unwrap()
                .unwrap()
                .is_signed_out()
        }
    };

    // Refused: no code, another account's WeChat, another account's device.
    api.accept("bobs-code", BOB_OPENID);
    assert_eq!(
        remove(&laptop, json!({ "platform": "ios" })).await.error(),
        (StatusCode::BAD_REQUEST, "bad_request".to_owned())
    );
    assert_eq!(
        remove(&laptop, json!({ "code": "bobs-code", "platform": "ios" }))
            .await
            .error(),
        (StatusCode::FORBIDDEN, "not_permitted".to_owned())
    );
    api.accept("alice-1", ALICE_OPENID);
    assert_eq!(
        remove(&bobs, json!({ "code": "alice-1", "platform": "ios" }))
            .await
            .error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );
    assert!(!signed_out(laptop.id).await);
    assert!(!signed_out(bobs.id).await);

    // With alice's fresh code: the laptop is signed out and its seat is free.
    api.accept("alice-2", ALICE_OPENID);
    let done = remove(&laptop, json!({ "code": "alice-2", "platform": "ios" })).await;
    assert_eq!(done.status, StatusCode::NO_CONTENT);
    assert!(signed_out(laptop.id).await);
    let entries = audit::list(&f.state.db, Some(alice_id), None, 10)
        .await
        .unwrap();
    assert_eq!(
        (entries[0].kind.as_str(), entries[0].actor.as_str()),
        ("device.removed", "mini_program")
    );
    let page = mini
        .with_bearer("GET", "/gono/v1/wechat/products/example-app", &session)
        .await
        .json();
    assert_eq!(page["seats"], json!({ "taken": 0, "limit": 5 }));
    assert_eq!(page["devices"].as_array().unwrap().len(), 1);
    // Signed out already: there is nothing to remove.
    api.accept("alice-3", ALICE_OPENID);
    assert_eq!(
        remove(&laptop, json!({ "code": "alice-3", "platform": "ios" }))
            .await
            .error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );

    // Without a session, nothing.
    assert_eq!(
        mini.send(
            "GET",
            "/gono/v1/wechat/products/example-app",
            &[],
            Body::empty()
        )
        .await
        .error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
}

#[tokio::test]
async fn the_mini_program_revokes_a_device_and_the_devices_ticked_with_it() {
    let (mut f, api, _) = with_wechat(None).await;
    let session = alice_session(&f, &Mini::new(&f), &api).await;
    let alice_id = alice(&f).await.id;
    connect_on(&mut f).await;
    let mini = Mini::new(&f);
    let phone = super::register_device(&f.state, alice_id, 1, "Phone").await;
    let work = super::register_device(&f.state, alice_id, 2, "Work PC").await;
    let laptop = super::register_device(&f.state, alice_id, 3, "Laptop").await;
    let tablet = super::register_device(&f.state, alice_id, 4, "Tablet").await;
    for subject in [&work, &laptop] {
        devices::record_approval(&f.state.db, alice_id, phone.id, subject.id, &json!({}), 1)
            .await
            .unwrap();
    }
    let bob = add_user_with_direct(&f, "bob").await;
    let bobs = super::register_device(&f.state, bob, 5, "Bob's PC").await;
    insert_identity(&f, bob, BOB_OPENID).await;
    let hex = |device: &devices::Device| device.endpoint_id.to_hex();
    let revoke = |device: &devices::Device, body: Value| {
        let path = format!("/gono/v1/wechat/devices/{}/revoke", hex(device));
        let mini = &mini;
        let session = session.clone();
        async move { mini.act("POST", &path, &session, &body).await }
    };
    let revoked = |id: i64| {
        let db = f.state.db.clone();
        async move { devices::get(&db, id).await.unwrap().unwrap().is_revoked() }
    };
    for code in ["a1", "a2", "a3", "a4", "a5"] {
        api.accept(code, ALICE_OPENID);
    }
    api.accept("bobs-code", BOB_OPENID);

    // The second confirmation must repeat the full ID, and only introduced devices go along.
    for (body, status, code) in [
        (
            json!({ "code": "a1", "platform": "ios" }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            json!({ "code": "a1", "platform": "ios", "confirm": phone.endpoint_id.short() }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            json!({
                "code": "a1",
                "platform": "ios",
                "confirm": hex(&phone),
                "also": [hex(&tablet)],
            }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            json!({
                "code": "a1",
                "platform": "ios",
                "confirm": hex(&phone),
                "also": [hex(&bobs)],
            }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            json!({ "code": "bobs-code", "platform": "ios", "confirm": hex(&phone) }),
            StatusCode::FORBIDDEN,
            "not_permitted",
        ),
    ] {
        assert_eq!(
            revoke(&phone, body.clone()).await.error(),
            (status, code.to_owned()),
            "{body}"
        );
    }
    for device in [&phone, &work, &laptop, &tablet, &bobs] {
        assert!(!revoked(device.id).await, "{}", device.name);
    }

    // Revoked with the ticked device; the other one it introduced stays trusted.
    let done = revoke(
        &phone,
        json!({ "code": "a2", "platform": "ios", "confirm": hex(&phone), "also": [hex(&work)] }),
    )
    .await;
    assert_eq!(done.status, StatusCode::NO_CONTENT, "{:?}", done.body);
    assert!(revoked(phone.id).await && revoked(work.id).await);
    assert!(!revoked(laptop.id).await);
    let records: Vec<(String, String, Value)> = audit::list(&f.state.db, Some(alice_id), None, 10)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind == "device.revoked")
        .map(|entry| {
            let details: Value = serde_json::from_str(&entry.details).unwrap();
            (entry.kind, entry.actor, details["by"].clone())
        })
        .collect();
    assert_eq!(records.len(), 2);
    for record in &records {
        assert_eq!(
            (record.1.as_str(), &record.2),
            ("mini_program", &json!("mini_program"))
        );
    }
    // The other devices learn who revoked it.
    let (events, _) = devices::events_since(&f.state.db, alice_id, "example-remote", 0, 100)
        .await
        .unwrap();
    let by: Vec<Value> = events
        .iter()
        .filter(|event| event.kind == "device.revoked")
        .map(|event| serde_json::from_str::<Value>(&event.body).unwrap()["by"].clone())
        .collect();
    assert_eq!(by, [json!("mini_program"), json!("mini_program")]);

    // Once revoked, there is nothing left to revoke; another account's device is not found.
    assert_eq!(
        revoke(
            &phone,
            json!({ "code": "a3", "platform": "ios", "confirm": hex(&phone) })
        )
        .await
        .error(),
        (StatusCode::CONFLICT, "device_revoked".to_owned())
    );
    assert_eq!(
        revoke(
            &bobs,
            json!({ "code": "a3", "platform": "ios", "confirm": hex(&bobs) })
        )
        .await
        .error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );
    assert!(!revoked(bobs.id).await);

    // Revoking needs no service, as on the account page.
    users::set_services(
        &f.state.db,
        &Username::new("alice").unwrap(),
        gono_server_core::services::Services::NONE,
    )
    .await
    .unwrap();
    let done = revoke(
        &tablet,
        json!({ "code": "a4", "platform": "android", "confirm": hex(&tablet) }),
    )
    .await;
    assert_eq!(done.status, StatusCode::NO_CONTENT, "{:?}", done.body);
    assert!(revoked(tablet.id).await);

    // Without a session, nothing.
    let path = format!("/gono/v1/wechat/devices/{}/revoke", hex(&laptop));
    assert_eq!(
        mini.send("POST", &path, &[], Body::empty()).await.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
}

#[tokio::test]
async fn the_mini_program_changes_the_display_name_with_the_session_alone() {
    let (f, api, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;
    let patch = |body: Value| {
        let mini = &mini;
        let session = session.clone();
        async move {
            mini.act("POST", "/gono/v1/wechat/account", &session, &body)
                .await
        }
    };
    let stored = || {
        let db = f.state.db.clone();
        async move { alice_by(&db).await.display_name }
    };
    async fn alice_by(db: &db::Pool) -> users::User {
        users::get(db, &Username::new("alice").unwrap())
            .await
            .unwrap()
    }

    // No fresh code (decided on 2026-11-24); trimmed, as on the account page.
    let changed = patch(json!({ "display_name": "  爱丽丝  " })).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.json());
    assert_eq!(changed.json()["display_name"], "爱丽丝");
    assert_eq!(changed.json()["username"], "alice");
    assert_eq!(stored().await, "爱丽丝");
    assert_eq!(
        mini.account(&session).await.json()["display_name"],
        "爱丽丝"
    );

    // The account page's rules, and something to change.
    for body in [
        json!({ "display_name": "" }),
        json!({ "display_name": "   " }),
        json!({ "display_name": "a\u{7}b" }),
        json!({ "display_name": "x".repeat(256) }),
        json!({ "display_name": 5 }),
        json!({}),
    ] {
        assert_eq!(
            patch(body.clone()).await.error(),
            (StatusCode::BAD_REQUEST, "bad_request".to_owned()),
            "{body}"
        );
    }
    // A refused username leaves the display name as it was: alice was not made by a sign-up.
    assert_eq!(
        patch(json!({ "username": "alice2", "display_name": "Other" }))
            .await
            .error(),
        (StatusCode::CONFLICT, "username_locked".to_owned())
    );
    assert_eq!(stored().await, "爱丽丝");

    // Eight changes so far: two more, then the account waits.
    for name in ["A", "B"] {
        assert_eq!(
            patch(json!({ "display_name": name })).await.status,
            StatusCode::OK
        );
    }
    let limited = patch(json!({ "display_name": "C" })).await;
    assert_eq!(limited.error().0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(stored().await, "B");
}

#[tokio::test]
async fn the_mini_program_unbinds_its_wechat_but_never_the_last_way_in() {
    let (f, api, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;
    api.accept("alice-again", ALICE_OPENID);
    let other_phone = mini.session("alice-again").await.json()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let bob = add_user(&f, "bob").await;
    insert_identity(&f, bob, BOB_OPENID).await;
    api.accept("bobs-code", BOB_OPENID);
    api.accept("alice-1", ALICE_OPENID);
    let unbind = |session: &str, body: Value| {
        let mini = &mini;
        let session = session.to_owned();
        async move {
            mini.act("POST", "/gono/v1/wechat/unbind", &session, &body)
                .await
        }
    };

    for (body, status, code) in [
        (
            json!({ "code": "bobs-code", "platform": "ios" }),
            StatusCode::FORBIDDEN,
            "not_permitted",
        ),
        (
            json!({ "code": "alice-1", "platform": "mac" }),
            StatusCode::FORBIDDEN,
            "desktop_client",
        ),
        (
            json!({ "code": "alice-1" }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
    ] {
        assert_eq!(
            unbind(&session, body.clone()).await.error(),
            (status, code.to_owned()),
            "{body}"
        );
    }
    let alice_id = alice(&f).await.id;
    assert_eq!(identities_of(&f, alice_id).await, 1);

    // Alice has a web password: the WeChat goes, with every session of it, on every phone.
    let done = unbind(&session, json!({ "code": "alice-1", "platform": "ios" })).await;
    assert_eq!(done.status, StatusCode::NO_CONTENT, "{:?}", done.body);
    assert_eq!(identities_of(&f, alice_id).await, 0);
    for session in [&session, &other_phone] {
        assert_eq!(
            mini.account(session).await.error(),
            (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
        );
    }
    let entry = &audit::list(&f.state.db, Some(alice_id), None, 10)
        .await
        .unwrap()[0];
    assert_eq!(
        (entry.kind.as_str(), entry.actor.as_str()),
        ("identity.unbound", "mini_program")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&entry.details).unwrap(),
        json!({ "provider": "wechat", "how": "mini_program", "app_id": APP_ID })
    );
    // The WeChat is bound to nothing now.
    api.accept("alice-2", ALICE_OPENID);
    assert!(mini.session("alice-2").await.json()["signup_token"].is_string());

    // Bob has no web password and no other identity: his WeChat is his last way in.
    sqlx::query("UPDATE users SET password_hash = NULL WHERE id = ?")
        .bind(bob)
        .execute(&f.state.db)
        .await
        .unwrap();
    api.accept("bob-session", BOB_OPENID);
    let bobs = mini.session("bob-session").await.json()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    api.accept("bob-1", BOB_OPENID);
    assert_eq!(
        unbind(&bobs, json!({ "code": "bob-1", "platform": "android" }))
            .await
            .error(),
        (StatusCode::CONFLICT, "last_sign_in".to_owned())
    );
    assert_eq!(identities_of(&f, bob).await, 1);
    assert_eq!(mini.account(&bobs).await.status, StatusCode::OK);
}

/// How many identities account `user_id` has.
async fn identities_of(f: &Fixture, user_id: i64) -> usize {
    gono_server_core::identities::list(&f.state.db, user_id)
        .await
        .unwrap()
        .len()
}

/// `[wechat.templates]` with templates for a device added and for services turned on, but none
/// for devices revoked.
fn templates(added: &str, enabled: &str) -> gono_server_core::config::WeChatTemplates {
    let template = |id: &str, keywords: &[(&str, &str)]| gono_server_core::config::WeChatTemplate {
        id: id.to_owned(),
        keywords: keywords
            .iter()
            .map(|(value, keyword)| ((*value).to_owned(), (*keyword).to_owned()))
            .collect(),
    };
    gono_server_core::config::WeChatTemplates {
        device_added: Some(template(added, &[("device", "thing1"), ("time", "time2")])),
        device_revoked: None,
        services_enabled: Some(template(
            enabled,
            &[("services", "thing1"), ("time", "time2")],
        )),
        ..Default::default()
    }
}

/// The fixture with the mini program sending the messages of [`templates`] through a fake API.
async fn with_messages() -> (Fixture, Arc<FakeApi>, Arc<WeChat>, Arc<FakeMessages>) {
    let mut f = fixture().await;
    let api = Arc::new(FakeApi::default());
    let sender = Arc::new(FakeMessages::default());
    let wechat = Arc::new(
        WeChat::new(APP_ID, Url::parse(PREFIX).unwrap(), api.clone(), None).with_messages(
            templates("tplAdded", "tplEnabled"),
            gono_server_core::config::MessageState::Trial,
            sender.clone(),
        ),
    );
    f.state.wechat = Some(wechat.clone());
    (f, api, wechat, sender)
}

#[tokio::test]
async fn the_mini_program_counts_the_subscriptions_it_was_given() {
    let (f, api, _, _) = with_messages().await;
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;
    let subscriptions = || mini.with_bearer("GET", "/gono/v1/wechat/subscriptions", &session);
    let accept = |accepted: Value| {
        let mini = &mini;
        let session = session.clone();
        async move {
            mini.act(
                "POST",
                "/gono/v1/wechat/subscriptions",
                &session,
                &json!({ "accepted": accepted }),
            )
            .await
        }
    };

    // Only the messages with a template, with the sends left.
    let listed = subscriptions().await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.header("cache-control"), "no-store");
    assert_eq!(
        listed.json(),
        json!({ "messages": {
            "device_added": { "template_id": "tplAdded", "remaining": 0 },
            "services_enabled": { "template_id": "tplEnabled", "remaining": 0 },
        }})
    );
    // An id of no template is ignored, one named twice counts once.
    let counted = accept(json!(["tplAdded", "tplEnabled", "tplOld", "tplAdded"])).await;
    assert_eq!(counted.status, StatusCode::OK, "{}", counted.json());
    assert_eq!(
        counted.json(),
        json!({ "messages": {
            "device_added": { "template_id": "tplAdded", "remaining": 1 },
            "services_enabled": { "template_id": "tplEnabled", "remaining": 1 },
        }})
    );
    accept(json!(["tplAdded"])).await;
    assert_eq!(
        subscriptions().await.json()["messages"]["device_added"]["remaining"],
        2
    );
    // Nothing accepted changes nothing.
    assert_eq!(accept(json!([])).await.json(), subscriptions().await.json());

    for body in [
        json!({ "accepted": ["a b"] }),
        json!({ "accepted": [""] }),
        json!({ "accepted": [5] }),
        json!({ "accepted": vec!["tplAdded"; messages_limit() + 1] }),
        json!({ "accepted": "tplAdded" }),
        json!({}),
    ] {
        assert_eq!(
            mini.act("POST", "/gono/v1/wechat/subscriptions", &session, &body)
                .await
                .error(),
            (StatusCode::BAD_REQUEST, "bad_request".to_owned()),
            "{body}"
        );
    }
    // A session is needed for both.
    assert_eq!(
        mini.send("GET", "/gono/v1/wechat/subscriptions", &[], Body::empty())
            .await
            .error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
    assert_eq!(
        mini.post("/gono/v1/wechat/subscriptions", &json!({ "accepted": [] }))
            .await
            .error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
    // Without templates there is nothing to subscribe to.
    let (plain, plain_api, _) = with_wechat(None).await;
    let plain_mini = Mini::new(&plain);
    let plain_session = alice_session(&plain, &plain_mini, &plain_api).await;
    assert_eq!(
        plain_mini
            .with_bearer("GET", "/gono/v1/wechat/subscriptions", &plain_session)
            .await
            .json(),
        json!({ "messages": {} })
    );
}

fn messages_limit() -> usize {
    crate::wechat::MAX_ACCEPTED
}

#[tokio::test]
async fn the_server_sends_what_the_wechat_subscribed_to() {
    let (f, api, wechat, sender) = with_messages().await;
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;
    let accept = |accepted: Value| {
        let mini = &mini;
        let session = session.clone();
        async move {
            let answer = mini
                .act(
                    "POST",
                    "/gono/v1/wechat/subscriptions",
                    &session,
                    &json!({ "accepted": accepted }),
                )
                .await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        }
    };
    use gono_server_core::services::{Service, Services};
    let alice_name = Username::new("alice").unwrap();
    let set = |services: Services| {
        let db = f.state.db.clone();
        let alice_name = alice_name.clone();
        async move {
            users::set_services(&db, &alice_name, services)
                .await
                .unwrap();
        }
    };
    let pass = |now: i64| messages::send_queued(&f.state.db, &wechat, sender.as_ref(), now);
    let queued = || {
        let db = f.state.db.clone();
        async move { store::queued(&db, 100).await.unwrap() }
    };
    let now = db::unix_now();

    // Nothing to send before the WeChat subscribed.
    set(Services::NONE.with(Service::Files, true)).await;
    assert_eq!(pass(now).await, Pass::Done);
    assert!(sender.sent().is_empty());

    // An administrator turns services on: the message goes to alice's WeChat, from the one
    // instance that holds the queue (D33).
    accept(json!(["tplEnabled", "tplEnabled"])).await;
    accept(json!(["tplEnabled"])).await;
    set(Services::NONE
        .with(Service::Files, true)
        .with(Service::Webdav, true))
    .await;
    assert!(
        gono_server_core::leases::claim(
            &f.state.db,
            messages::LEASE_JOB,
            "another-instance",
            messages::LEASE_SECS,
            now
        )
        .await
        .unwrap()
    );
    assert_eq!(
        messages::pass(&f.state.db, &wechat, sender.as_ref(), now).await,
        None
    );
    assert!(sender.sent().is_empty());
    assert_eq!(
        messages::pass(
            &f.state.db,
            &wechat,
            sender.as_ref(),
            now + messages::LEASE_SECS
        )
        .await,
        Some(Pass::Done)
    );
    let sent = sender.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].openid, ALICE_OPENID);
    assert_eq!(sent[0].template_id, "tplEnabled");
    assert_eq!(sent[0].page, "pages/home/home");
    assert_eq!(sent[0].state, gono_server_core::config::MessageState::Trial);
    assert_eq!(sent[0].data["thing1"]["value"], "WebDAV");
    assert!(
        sent[0].data["time2"]["value"]
            .as_str()
            .unwrap()
            .contains('年')
    );
    assert!(queued().await.is_empty());

    // WeChat out of reach: the message waits for the next pass.
    set(Services::NONE).await;
    set(Services::NONE.with(Service::S3, true)).await;
    sender.answer(Err(SendError::Failed("cannot reach WeChat".to_owned())));
    assert_eq!(pass(now).await, Pass::Failed);
    assert_eq!(queued().await.len(), 1);
    assert_eq!(pass(now).await, Pass::Done);
    assert_eq!(sender.sent().len(), 3);
    assert_eq!(sender.sent()[2].data["thing1"]["value"], "S3");
    assert!(queued().await.is_empty());

    // That took both sends; two more, and WeChat says there are none: the count is forgotten.
    accept(json!(["tplEnabled"])).await;
    accept(json!(["tplEnabled"])).await;
    set(Services::NONE).await;
    set(Services::NONE.with(Service::Files, true)).await;
    sender.answer(Err(SendError::NoSubscription));
    assert_eq!(pass(now).await, Pass::Done);
    assert!(queued().await.is_empty());
    assert_eq!(
        mini.with_bearer("GET", "/gono/v1/wechat/subscriptions", &session)
            .await
            .json()["messages"]["services_enabled"]["remaining"],
        0
    );

    // A refused message is dropped as well.
    accept(json!(["tplEnabled"])).await;
    set(Services::NONE).await;
    set(Services::ALL).await;
    sender.answer(Err(SendError::Refused("47003".to_owned())));
    assert_eq!(pass(now).await, Pass::Done);
    assert!(queued().await.is_empty());
    let attempts = sender.sent().len();

    // Messages older than an hour, or of a template no longer configured, are dropped unsent.
    accept(json!(["tplEnabled"])).await;
    accept(json!(["tplEnabled"])).await;
    set(Services::NONE).await;
    set(Services::ALL).await;
    let queued_at = queued().await[0].created_at;
    assert_eq!(pass(queued_at + store::MESSAGE_TTL_SECS).await, Pass::Done);
    set(Services::NONE).await;
    set(Services::ALL).await;
    let changed = WeChat::new(APP_ID, Url::parse(PREFIX).unwrap(), api.clone(), None)
        .with_messages(
            templates("tplAdded", "tplNew"),
            gono_server_core::config::MessageState::Formal,
            sender.clone(),
        );
    assert_eq!(
        messages::send_queued(&f.state.db, &changed, sender.as_ref(), now).await,
        Pass::Done
    );
    assert!(queued().await.is_empty());
    assert_eq!(sender.sent().len(), attempts);
}

#[tokio::test]
async fn the_mini_program_redeems_a_code_with_the_session_alone() {
    use gono_server_core::codes::{self, Code, NewBatch};

    const REDEEM: &str = "/gono/v1/wechat/codes/redeem";
    let (f, api, _) = with_wechat(None).await;
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;
    let (_, made) = codes::create(
        &f.state.db,
        &f.state.products,
        &NewBatch {
            name: "launch",
            product: "example-app",
            plan: "quarter",
            size: 2,
            actor: audit::Actor::Cli,
        },
        db::unix_now(),
    )
    .await
    .unwrap();
    let code = |code: &str| json!({ "code": code });

    // The session is needed, and a JSON body of at most 4 KiB.
    let anonymous = mini.post(REDEEM, &code(&made[0].grouped())).await;
    assert_eq!(
        anonymous.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
    for body in [json!({}), code(&"A".repeat(MAX_BODY_BYTES))] {
        let answer = mini.act("POST", REDEEM, &session, &body).await;
        assert_eq!(
            answer.error(),
            (StatusCode::BAD_REQUEST, "bad_request".to_owned())
        );
    }

    // The answer is the product as `account` lists it, and the plan the code granted.
    let redeemed = mini
        .act("POST", REDEEM, &session, &code(&made[0].grouped()))
        .await;
    assert_eq!(redeemed.status, StatusCode::OK, "{}", redeemed.json());
    let mut body = redeemed.json();
    assert_eq!(body["plan"], "quarter");
    assert_eq!(body["entitlement"]["plan"], "quarter");
    assert_eq!(body["entitlement"]["active"], true);
    body.as_object_mut().unwrap().remove("plan");
    let account = mini.account(&session).await.json();
    let listed = account["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|product| product["product"] == "example-app")
        .unwrap();
    assert_eq!(&body, listed);

    // Again: used, by this account.
    let again = mini
        .act("POST", REDEEM, &session, &code(made[0].as_str()))
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(
        again.json(),
        json!({ "error": "code_used", "by_this_account": true })
    );

    // Ten wrong codes; then even a good one waits.
    for _ in 0..10 {
        let wrong = mini
            .act("POST", REDEEM, &session, &code(&Code::generate().grouped()))
            .await;
        assert_eq!(
            wrong.error(),
            (StatusCode::NOT_FOUND, "code_invalid".to_owned())
        );
    }
    let limited = mini
        .act("POST", REDEEM, &session, &code(&made[1].grouped()))
        .await;
    assert_eq!(
        limited.error(),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited".to_owned())
    );
    let wait: u64 = limited.header("retry-after").parse().unwrap();
    assert!((1..=300).contains(&wait), "{wait}");
    // The session itself still works.
    assert_eq!(mini.account(&session).await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_mini_program_quotes_starts_the_trial_and_shows_orders() {
    use gono_server_core::{orders::Kind, products::Products};

    const PRICES: &str = "/gono/v1/wechat/products/example-app/prices";
    const QUOTE: &str = "/gono/v1/wechat/products/example-app/quote";
    const TRIAL: &str = "/gono/v1/wechat/products/example-app/trial";
    let (mut f, api, _) = with_wechat(None).await;
    super::offer_products(&mut f).await;
    f.state.products = Arc::new(Products::from_toml(super::commerce::REGISTRY).unwrap());
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;

    // The session is needed; a product that is not on sale is not found.
    assert_eq!(
        mini.send("GET", PRICES, &[], Body::empty()).await.error(),
        (StatusCode::UNAUTHORIZED, "not_signed_in".to_owned())
    );
    assert_eq!(
        mini.with_bearer(
            "GET",
            "/gono/v1/wechat/products/example-remote/prices",
            &session
        )
        .await
        .error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );

    // Prices with a coupon: each plan, the trial on offer, no upgrade or seat without time.
    let prices = mini
        .with_bearer("GET", &format!("{PRICES}?coupon=spring"), &session)
        .await;
    assert_eq!(prices.status, StatusCode::OK, "{}", prices.json());
    let body = prices.json();
    assert_eq!(body["currency"], "CNY");
    let month = body["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|quote| quote["plan"] == "month")
        .unwrap();
    assert_eq!(month["list"], 1000);
    assert_eq!(month["price"], 800);
    assert_eq!(month["basis"], "coupon");
    assert_eq!(month["coupon"], "SPRING");
    assert_eq!(body["trial"], json!({ "plan": "trial", "days": 7 }));
    assert_eq!(body["upgrades"], json!([]));
    assert_eq!(body["seat"], Value::Null);
    assert_eq!(body["coupon_refused"], Value::Null);
    let unknown = mini
        .with_bearer("GET", &format!("{PRICES}?coupon=nope"), &session)
        .await
        .json();
    assert_eq!(unknown["coupon_refused"], "coupon_unknown");

    // One quote, or why not.
    let year = mini
        .with_bearer("GET", &format!("{QUOTE}?kind=plan&plan=year"), &session)
        .await;
    assert_eq!(year.status, StatusCode::OK);
    assert_eq!(year.json()["amount"], 10_000);
    let codes = mini
        .with_bearer(
            "GET",
            &format!("{QUOTE}?kind=codes&plan=month&quantity=3&coupon=spring"),
            &session,
        )
        .await;
    assert_eq!(codes.json()["amount"], 2400);
    for (query, refusal) in [
        ("kind=upgrade&plan=pro-month", "nothing_to_upgrade"),
        ("kind=seats&quantity=1", "no_seats"),
        ("kind=plan&plan=trial", "not_sold"),
    ] {
        let refused = mini
            .with_bearer("GET", &format!("{QUOTE}?{query}"), &session)
            .await;
        assert_eq!(refused.error(), (StatusCode::CONFLICT, refusal.to_owned()));
    }
    assert_eq!(
        mini.with_bearer("GET", &format!("{QUOTE}?kind=gift"), &session)
            .await
            .error(),
        (StatusCode::BAD_REQUEST, "bad_kind".to_owned())
    );

    // The trial starts once; then the pro tier sells add-on seats.
    let plan = |plan: &str| json!({ "plan": plan });
    assert_eq!(
        mini.act("POST", TRIAL, &session, &plan("month"))
            .await
            .error(),
        (StatusCode::NOT_FOUND, "no_trial".to_owned())
    );
    let started = mini.act("POST", TRIAL, &session, &plan("trial")).await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.json());
    assert_eq!(started.json()["entitlement"]["plan"], "trial");
    assert_eq!(started.json()["entitlement"]["trial"], true);
    assert_eq!(
        mini.act("POST", TRIAL, &session, &plan("trial"))
            .await
            .error(),
        (StatusCode::CONFLICT, "trial_used".to_owned())
    );
    let body = mini.with_bearer("GET", PRICES, &session).await.json();
    assert_eq!(body["trial"], Value::Null);
    assert_eq!(body["seat_month"], 600);
    assert_eq!(body["seat"]["kind"], "seats");

    // Orders, and one of them with the codes it bought.
    let gift = super::commerce::paid(&f, Kind::Codes, "month", 2).await;
    let orders = mini
        .with_bearer("GET", "/gono/v1/wechat/orders", &session)
        .await
        .json();
    assert_eq!(orders["orders"][0]["id"], gift.id);
    assert_eq!(orders["orders"][0]["kind"], "codes");
    assert_eq!(orders["orders"][0]["status"], "paid");
    let order = mini
        .with_bearer(
            "GET",
            &format!("/gono/v1/wechat/orders/{}", gift.id),
            &session,
        )
        .await;
    assert_eq!(order.status, StatusCode::OK);
    let order = order.json();
    assert_eq!(order["codes"].as_array().unwrap().len(), 2);
    assert_eq!(order["codes"][0]["redeemed_at"], Value::Null);
    assert_eq!(order["codes_disabled"], false);
    assert_eq!(order["refunds"], json!([]));
    assert_eq!(
        mini.with_bearer("GET", "/gono/v1/wechat/orders/999999", &session)
            .await
            .error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );

    // What deleting the account would end.
    let review = mini
        .with_bearer("GET", "/gono/v1/wechat/account/deletion", &session)
        .await;
    assert_eq!(review.status, StatusCode::OK);
    let review = review.json();
    assert_eq!(review["blockers"], json!([]));
    let kinds: Vec<&str> = review["endings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ending| ending["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["subscription", "unredeemed_codes", "records"]);
    assert_eq!(review["endings"][1]["count"], 2);
    assert_eq!(
        review["endings"][2],
        json!({ "kind": "records", "orders": 1, "years": 10 })
    );
}

#[tokio::test]
async fn the_mini_program_places_orders_and_pays_them_through_a_channel() {
    const PRICES: &str = "/gono/v1/wechat/products/example-app/prices";
    const ORDERS: &str = "/gono/v1/wechat/products/example-app/orders";
    let (mut f, api, _) = with_wechat(None).await;
    super::offer_products(&mut f).await;
    let fake = super::payments::sell_through_fake(&mut f);
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;

    // The mini program's methods only.
    let prices = mini.with_bearer("GET", PRICES, &session).await.json();
    assert_eq!(
        prices["methods"],
        json!([{ "pay": "fake-pay:app", "channel": "fake-pay", "method": "app", "label": "Fake Pay" }])
    );

    // A web method is not the mini program's; nothing to pay needs `free`.
    let order = |plan: &str, coupon: Option<&str>, pay: &str| json!({ "kind": "plan", "plan": plan, "currency": "CNY", "coupon": coupon, "pay": pay });
    assert_eq!(
        mini.act(
            "POST",
            ORDERS,
            &session,
            &order("year", None, "fake-pay:qr")
        )
        .await
        .error(),
        (StatusCode::CONFLICT, "no_method".to_owned())
    );
    assert_eq!(
        mini.act("POST", ORDERS, &session, &order("year", None, "free"))
            .await
            .error(),
        (StatusCode::CONFLICT, "not_free".to_owned())
    );
    assert_eq!(
        mini.act("POST", ORDERS, &session, &order("year", None, "nonsense"))
            .await
            .error(),
        (StatusCode::BAD_REQUEST, "bad_pay".to_owned())
    );

    // The parameters of `wx.requestPayment`, for the session's openid.
    let placed = mini
        .act(
            "POST",
            ORDERS,
            &session,
            &order("year", None, "fake-pay:app"),
        )
        .await;
    assert_eq!(placed.status, StatusCode::CREATED, "{}", placed.json());
    let body = placed.json();
    let number = body["order"]["number"].as_str().unwrap().to_owned();
    let id = body["order"]["id"].as_i64().unwrap();
    assert_eq!(body["order"]["status"], "pending");
    assert_eq!(body["order"]["amount"], 10_000);
    assert_eq!(body["order"]["pay_method"], "app");
    assert_eq!(
        body["payment"],
        json!({ "package": format!("prepay_id={number}"), "openid": ALICE_OPENID })
    );
    let again = mini
        .act(
            "POST",
            &format!("/gono/v1/wechat/orders/{id}/pay"),
            &session,
            &json!({}),
        )
        .await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["payment"], body["payment"]);

    // Checked: pending, then paid.
    let check = format!("/gono/v1/wechat/orders/{id}/check");
    let pending = mini.act("POST", &check, &session, &json!({})).await;
    assert_eq!(pending.json()["status"], "pending");
    fake.pay("tx-mini");
    let paid = mini.act("POST", &check, &session, &json!({})).await;
    assert_eq!(paid.json()["status"], "paid");
    assert_eq!(
        mini.act(
            "POST",
            &format!("/gono/v1/wechat/orders/{id}/pay"),
            &session,
            &json!({})
        )
        .await
        .error(),
        (StatusCode::CONFLICT, "not_pending".to_owned())
    );

    // Cancelled before paying; free with the coupon that covers it all.
    let placed = mini
        .act(
            "POST",
            ORDERS,
            &session,
            &order("month", None, "fake-pay:app"),
        )
        .await
        .json();
    let id = placed["order"]["id"].as_i64().unwrap();
    let cancelled = mini
        .act(
            "POST",
            &format!("/gono/v1/wechat/orders/{id}/cancel"),
            &session,
            &json!({}),
        )
        .await;
    // The fake channel still reports the earlier payment for any order: not closed.
    assert_eq!(
        cancelled.error(),
        (StatusCode::CONFLICT, "not_closed".to_owned())
    );
    fake.unpay();
    let cancelled = mini
        .act(
            "POST",
            &format!("/gono/v1/wechat/orders/{id}/cancel"),
            &session,
            &json!({}),
        )
        .await;
    assert_eq!(cancelled.status, StatusCode::OK);
    assert_eq!(cancelled.json()["status"], "closed");
    let free = mini
        .act(
            "POST",
            ORDERS,
            &session,
            &order("month", Some("gift"), "free"),
        )
        .await;
    assert_eq!(free.status, StatusCode::CREATED, "{}", free.json());
    assert_eq!(free.json()["order"]["status"], "paid");
    assert_eq!(free.json()["payment"], Value::Null);
}

#[tokio::test]
async fn the_mini_program_signs_checks_and_cancels_auto_renewal() {
    use gono_server_core::{mandates, orders, receipts};

    const RENEWAL: &str = "/gono/v1/wechat/products/example-app/renewal";
    let (mut f, api, _) = with_wechat(None).await;
    super::offer_products(&mut f).await;
    let signer = super::renewals::sell_with_mandates(&mut f);
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;

    let shown = mini.with_bearer("GET", RENEWAL, &session).await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.json());
    let shown = shown.json();
    assert_eq!(shown["renewal"], Value::Null);
    assert_eq!(
        shown["channels"],
        json!([{ "channel": "sign-pay", "label": "Sign Pay" }])
    );
    assert_eq!(shown["currency"], "CNY");
    assert_eq!(
        shown["trial"],
        json!({ "plan": "try-pro", "converts_to": "pro-month", "days": 14, "price": 3000 })
    );

    // Nothing is signed before the user agreed to the terms.
    let unagreed = mini
        .act(
            "POST",
            RENEWAL,
            &session,
            &json!({ "plan": "month", "channel": "sign-pay" }),
        )
        .await;
    assert_eq!(unagreed.status, StatusCode::CONFLICT, "{}", unagreed.json());
    assert_eq!(unagreed.json()["error"], "agree");
    assert!(
        mandates::live(&f.state.db, alice(&f).await.id, "example-app")
            .await
            .unwrap()
            .is_none()
    );

    // Pay the first month and sign at once.
    let signing = mini
        .act(
            "POST",
            RENEWAL,
            &session,
            &json!({ "plan": "month", "channel": "sign-pay", "agree": true }),
        )
        .await;
    assert_eq!(signing.status, StatusCode::CREATED, "{}", signing.json());
    let signing = signing.json();
    let mandate = signing["renewal"]["id"].as_i64().unwrap();
    let number = signing["renewal"]["number"].as_str().unwrap().to_owned();
    let order = signing["order"]["number"].as_str().unwrap().to_owned();
    assert_eq!(signing["renewal"]["state"], "pending");
    assert_eq!(signing["renewal"]["price"], 1000);
    assert_eq!(signing["order"]["amount"], 1000);
    assert_eq!(
        signing["call"],
        json!({ "requestPayment": { "package": order, "contract": number } })
    );
    let again = mini
        .act(
            "POST",
            RENEWAL,
            &session,
            &json!({ "plan": "nothing", "channel": "sign-pay", "agree": true }),
        )
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.json());

    // Checked: pending until the channel reports the contract; the order is checked as usual.
    let check = format!("{RENEWAL}/check");
    let pending = mini
        .act("POST", &check, &session, &json!({ "mandate": mandate }))
        .await
        .json();
    assert_eq!(pending["renewal"]["state"], "pending");
    signer.sign(&number);
    signer.pay(&order);
    let active = mini
        .act("POST", &check, &session, &json!({ "mandate": mandate }))
        .await
        .json();
    assert_eq!(active["renewal"]["state"], "active");
    let order_id = signing["order"]["id"].as_i64().unwrap();
    let paid = mini
        .act(
            "POST",
            &format!("/gono/v1/wechat/orders/{order_id}/check"),
            &session,
            &json!({}),
        )
        .await
        .json();
    assert_eq!(paid["status"], "paid");
    let paid_until =
        mini.with_bearer("GET", RENEWAL, &session).await.json()["renewal"]["paid_until"]
            .as_i64()
            .unwrap();
    assert!(paid_until > db::unix_now() + 27 * 86_400, "{paid_until}");
    assert_eq!(
        mini.act(
            "POST",
            &format!("{RENEWAL}/accept"),
            &session,
            &json!({ "mandate": mandate })
        )
        .await
        .error(),
        (StatusCode::CONFLICT, "not_awaiting".to_owned())
    );
    // Not someone else's, nor one that does not exist.
    assert_eq!(
        mini.act("POST", &check, &session, &json!({ "mandate": 999 }))
            .await
            .error()
            .0,
        StatusCode::NOT_FOUND
    );

    // Cancelled from the mini program: at the channel too; the time paid stays.
    let cancelled = mini
        .act(
            "POST",
            &format!("{RENEWAL}/cancel"),
            &session,
            &json!({ "mandate": mandate }),
        )
        .await;
    assert_eq!(cancelled.status, StatusCode::OK);
    assert_eq!(cancelled.json()["renewal"], Value::Null);
    assert_eq!(signer.cancelled(), std::slice::from_ref(&number));
    let ended = mandates::get(&f.state.db, mandate).await.unwrap().unwrap();
    assert_eq!(ended.end_reason, Some(mandates::EndReason::Account));
    assert_eq!(
        orders::get(&f.state.db, order_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        orders::Status::Paid
    );

    // A trial with auto-renewal signs without paying.
    let trial = mini
        .act(
            "POST",
            RENEWAL,
            &session,
            &json!({ "plan": "pro-month", "channel": "sign-pay", "trial": "try-pro", "agree": true }),
        )
        .await;
    assert_eq!(trial.status, StatusCode::CREATED, "{}", trial.json());
    let trial = trial.json();
    assert_eq!(trial["order"], Value::Null);
    assert_eq!(trial["renewal"]["trial"], "try-pro");
    assert_eq!(
        trial["call"]["navigateToMiniProgram"]["extraData"]["contract"],
        trial["renewal"]["number"]
    );

    // Store receipts with the session.
    let receipts_path = "/gono/v1/payments/sign-pay/receipts";
    let purchase = json!([{
        "sku": "app.month",
        "channel-ref": "wx-T1",
        "original-ref": null,
        "amount": { "amount": 600, "currency": "CNY" },
        "at": db::unix_now(),
        "expires": null,
        "state": "active",
    }]);
    let taken = mini.act("POST", receipts_path, &session, &purchase).await;
    assert_eq!(taken.status, StatusCode::OK, "{}", taken.json());
    assert_eq!(taken.json()["purchases"][0]["outcome"], "granted");
    let alice_id = alice(&f).await.id;
    assert_eq!(
        receipts::of_user(&f.state.db, alice_id)
            .await
            .unwrap()
            .len(),
        1
    );
    let stranger = mini
        .act("POST", receipts_path, &"x".repeat(43), &purchase)
        .await;
    assert_eq!(stranger.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_mini_program_shows_credits_usage_and_bills_and_pays_a_bill() {
    use gono_server_core::{
        audit::Actor,
        bills::{self, ISSUE_AFTER_SECS},
        credits,
        metering::{self, HOUR, Meter},
    };

    let (mut f, api, _) = with_wechat(None).await;
    super::offer_products(&mut f).await;
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;
    // Not found while the server meters nothing.
    assert_eq!(
        mini.with_bearer("GET", "/gono/v1/wechat/billing", &session)
            .await
            .error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );

    super::billing::metered(&mut f).await;
    let mini = Mini::new(&f);
    let alice = alice(&f).await.id;
    let body = mini
        .with_bearer("GET", "/gono/v1/wechat/billing", &session)
        .await
        .json();
    assert_eq!(body["product"], "example-app");
    assert_eq!(body["products"][0]["slug"], "example-app");
    assert_eq!(body["account"], Value::Null);
    assert_eq!(body["usage"][0]["meter"], "relay_bytes");
    assert_eq!(body["usage"][0]["price"], 80);
    assert_eq!(body["usage"][0]["unit"], "1 GB");
    assert_eq!(body["bills"], json!([]));
    assert_eq!(body["more"], false);

    // A postpaid account with a bill issued for 12 GB relayed 40 days ago.
    let metered = super::billing::METERED;
    credits::set_currency(&f.state.db, alice, metered, "CNY", Actor::Admin.into(), 0)
        .await
        .unwrap()
        .unwrap();
    credits::set_postpaid(
        &f.state.db,
        alice,
        metered,
        true,
        None,
        Actor::Admin.into(),
        0,
    )
    .await
    .unwrap()
    .unwrap();
    let hour = metering::hour_of(db::unix_now() - 40 * 86_400);
    super::billing::count(&f, alice, Meter::RelayBytes, hour, 12_000_000_000).await;
    metering::charge(&f.state.db, &f.state.products, hour + 3 * HOUR, 100)
        .await
        .unwrap();
    let month = metering::month_of(hour, 8 * HOUR);
    let issued = bills::issue_due(
        &f.state.db,
        &f.state.products,
        7,
        month.1 + ISSUE_AFTER_SECS,
        100,
    )
    .await
    .unwrap();
    let number = issued[0].number.clone();

    let body = mini
        .with_bearer("GET", "/gono/v1/wechat/billing", &session)
        .await
        .json();
    assert_eq!(body["account"]["postpaid"], true);
    assert_eq!(body["account"]["limited"], Value::Null);
    assert_eq!(body["bills"][0]["number"], number.as_str());
    assert_eq!(body["bills"][0]["state"], "issued");
    assert_eq!(body["bills"][0]["amount"], 960);
    let bill = mini
        .with_bearer("GET", &format!("/gono/v1/wechat/bills/{number}"), &session)
        .await
        .json();
    assert_eq!(bill["lines"][0]["meter"], "relay_bytes");
    assert_eq!(bill["lines"][0]["amount"], 960);
    assert_eq!(bill["methods"][0]["pay"], "fake-pay:app");

    // An unpaid bill stops the deletion.
    let review = mini
        .with_bearer("GET", "/gono/v1/wechat/account/deletion", &session)
        .await
        .json();
    assert_eq!(review["blockers"], json!(["unpaid_bill"]));
    assert_eq!(review["blocking"][0]["number"], number.as_str());

    let pay = format!("/gono/v1/wechat/bills/{number}/pay");
    assert_eq!(
        mini.act("POST", &pay, &session, &json!({ "pay": "fake-pay:qr" }))
            .await
            .error(),
        (StatusCode::CONFLICT, "no_method".to_owned())
    );
    let placed = mini
        .act("POST", &pay, &session, &json!({ "pay": "fake-pay:app" }))
        .await;
    assert_eq!(placed.status, StatusCode::CREATED, "{}", placed.json());
    let placed = placed.json();
    assert_eq!(placed["order"]["amount"], 960);
    assert_eq!(
        placed["payment"]["package"],
        format!("prepay_id={}", placed["order"]["number"].as_str().unwrap())
    );
    assert_eq!(
        mini.with_bearer("GET", "/gono/v1/wechat/bills/B1NOSUCH", &session)
            .await
            .error(),
        (StatusCode::NOT_FOUND, "not_found".to_owned())
    );
}

/// A product sold to organizations, for [`the_mini_program_joins_organizations_and_manages_seats`].
const TEAM: &str = r#"
[products.team]
name = "Team App"
class = "licence-only"
organizations = true
seats = 3

[products.team.plans.team-month]
months = 1
"#;

#[tokio::test]
async fn the_mini_program_joins_organizations_and_manages_seats() {
    use gono_server_core::{
        audit::Actor,
        credits::By,
        entitlements::{self, NewGrant, Source},
        organizations,
        products::Products,
    };

    let (mut f, api, _) = with_wechat(None).await;
    f.state.products = Arc::new(Products::from_toml(TEAM).unwrap());
    let mini = Mini::new(&f);
    let alice_id = alice(&f).await.id;
    let alice = alice_session(&f, &mini, &api).await;
    let bob_id = add_user(&f, "bob").await;
    insert_identity(&f, bob_id, BOB_OPENID).await;
    api.accept("code-bob", BOB_OPENID);
    let signed = mini.session("code-bob").await;
    assert_eq!(signed.status, StatusCode::OK, "{}", signed.json());
    let bob = signed.json()["session"].as_str().unwrap().to_owned();
    let acme = organizations::create(&f.state.db, "Acme", alice_id, &By::from(Actor::Cli), 0)
        .await
        .unwrap()
        .unwrap();
    let path = "/gono/v1/wechat/organization";

    // Bob belongs to none.
    let none = mini.with_bearer("GET", path, &bob).await.json();
    assert_eq!(none["organization"], Value::Null, "{none}");
    assert_eq!(none["offered"], true, "{none}");
    assert_eq!(none["seat_history"], json!([]), "{none}");
    // Only the payer invites.
    assert_eq!(
        mini.act("POST", &format!("{path}/invitations"), &bob, &json!({}))
            .await
            .error(),
        (StatusCode::FORBIDDEN, "not_payer".to_owned())
    );
    let invited = mini
        .act("POST", &format!("{path}/invitations"), &alice, &json!({}))
        .await;
    assert_eq!(invited.status, StatusCode::CREATED, "{}", invited.json());
    let code = invited.json()["invitation"]["code"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        invited.json()["invitation"]["link"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/account/organization?code={code}")),
        "{}",
        invited.json()
    );

    // Bob joins with the code.
    assert_eq!(
        mini.act(
            "POST",
            &format!("{path}/join"),
            &bob,
            &json!({ "code": "AAAA-AAAA-AAAA" })
        )
        .await
        .error(),
        (StatusCode::NOT_FOUND, "unknown_code".to_owned())
    );
    let joined = mini
        .act(
            "POST",
            &format!("{path}/join"),
            &bob,
            &json!({ "code": code }),
        )
        .await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.json());
    let body = joined.json();
    assert_eq!(body["organization"]["name"], "Acme", "{body}");
    assert_eq!(body["organization"]["payer"], false, "{body}");
    assert_eq!(body["organization"]["payer_username"], "alice", "{body}");
    assert!(body.get("members").is_none(), "{body}");
    assert_eq!(
        mini.act(
            "POST",
            &format!("{path}/join"),
            &bob,
            &json!({ "code": code })
        )
        .await
        .error(),
        (StatusCode::CONFLICT, "in_organization".to_owned())
    );

    // The payer sees the members and assigns a seat once the organization holds the product.
    let seat = json!({ "product": "team", "user_id": bob_id });
    assert_eq!(
        mini.act("POST", &format!("{path}/seats"), &alice, &seat)
            .await
            .error(),
        (StatusCode::CONFLICT, "not_held".to_owned())
    );
    let (product, plan) = f.state.products.plan("team", "team-month").unwrap();
    entitlements::grant(
        &f.state.db,
        &f.state.products,
        acme.holder_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        db::unix_now(),
    )
    .await
    .unwrap();
    let assigned = mini
        .act("POST", &format!("{path}/seats"), &alice, &seat)
        .await;
    assert_eq!(assigned.status, StatusCode::OK, "{}", assigned.json());
    let body = assigned.json();
    assert_eq!(body["members"].as_array().unwrap().len(), 2, "{body}");
    assert_eq!(body["products"][0]["product"], "team", "{body}");
    assert_eq!(body["products"][0]["seats"], 3, "{body}");
    assert_eq!(body["products"][0]["active"], true, "{body}");
    assert_eq!(
        body["products"][0]["assigned"][0]["username"], "bob",
        "{body}"
    );
    // The accepted invitation is gone.
    assert_eq!(body["invitations"], json!([]), "{body}");
    assert_eq!(body["bills"], json!([]), "{body}");

    assert_eq!(body["history"][0]["username"], "bob", "{body}");
    assert_eq!(body["history"][0]["ended_at"], Value::Null, "{body}");

    // Bob holds it through the organization.
    let body = mini.with_bearer("GET", path, &bob).await.json();
    assert_eq!(body["seats"][0]["product"], "team", "{body}");
    assert_eq!(body["seat_history"][0]["product"], "team", "{body}");
    assert_eq!(body["seat_history"][0]["reason"], Value::Null, "{body}");
    assert!(body.get("history").is_none(), "{body}");
    let account = mini.account(&bob).await.json();
    let team = account["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|summary| summary["product"] == "team")
        .unwrap();
    assert_eq!(team["entitlement"]["organization"], "Acme", "{account}");

    // The payer cannot leave; bob can, and his seat returns.
    assert_eq!(
        mini.act("POST", &format!("{path}/leave"), &alice, &json!({}))
            .await
            .error(),
        (StatusCode::CONFLICT, "payer".to_owned())
    );
    let left = mini
        .act("POST", &format!("{path}/leave"), &bob, &json!({}))
        .await;
    assert_eq!(left.status, StatusCode::OK, "{}", left.json());
    assert_eq!(left.json()["organization"], Value::Null);
    // The seat stays in his history.
    let history = &left.json()["seat_history"][0];
    assert_eq!(history["organization_name"], "Acme", "{history}");
    assert_eq!(history["reason"], "left", "{history}");
    assert!(history["ended_at"].is_i64(), "{history}");
    assert!(
        organizations::assignments(&f.state.db, acme.id)
            .await
            .unwrap()
            .is_empty()
    );
    let audited = audit::list(&f.state.db, Some(bob_id), None, 100)
        .await
        .unwrap();
    assert!(
        audited
            .iter()
            .any(|entry| entry.kind == "organization.left" && entry.actor == "mini_program"),
        "{audited:?}"
    );
}

#[tokio::test]
async fn the_mini_program_signs_checks_and_cancels_automatic_payment_of_bills() {
    use gono_server_core::mandates::{self, EndReason};

    const AUTOPAY: &str = "/gono/v1/wechat/billing/autopay";
    let (mut f, api, _) = with_wechat(None).await;
    super::offer_products(&mut f).await;
    let signer = super::autopay::sell_bills(&mut f).await;
    let mini = Mini::new(&f);
    let session = alice_session(&f, &mini, &api).await;
    let alice = alice(&f).await.id;

    // Not offered before the account is postpaid.
    let shown = mini.with_bearer("GET", AUTOPAY, &session).await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.json());
    let shown = shown.json();
    assert_eq!(shown["autopay"], Value::Null);
    assert_eq!(shown["postpaid"], false);
    assert_eq!(shown["channels"], json!([]));
    let refused = mini
        .act(
            "POST",
            AUTOPAY,
            &session,
            &json!({ "channel": "sign-pay", "agree": true }),
        )
        .await;
    assert_eq!(
        refused.error(),
        (StatusCode::CONFLICT, "not_postpaid".to_owned())
    );

    super::autopay::postpaid(&f.state.db, alice, Some(50_000)).await;
    let shown = mini.with_bearer("GET", AUTOPAY, &session).await.json();
    assert_eq!(shown["postpaid"], true);
    assert_eq!(shown["currency"], "CNY");
    assert_eq!(shown["cap"], 50_000);
    assert_eq!(
        shown["channels"],
        json!([{ "channel": "sign-pay", "label": "Sign Pay" }])
    );
    assert!(
        shown["consent"]
            .as_str()
            .unwrap()
            .starts_with("我同意：本账号的每张月度账单出具后"),
        "{}",
        shown["consent"]
    );
    // Not without agreeing to it.
    let unagreed = mini
        .act("POST", AUTOPAY, &session, &json!({ "channel": "sign-pay" }))
        .await;
    assert_eq!(unagreed.error(), (StatusCode::CONFLICT, "agree".to_owned()));
    let above = mini
        .act(
            "POST",
            AUTOPAY,
            &session,
            &json!({ "channel": "sign-pay", "cap": 60_000, "agree": true }),
        )
        .await;
    assert_eq!(above.error(), (StatusCode::CONFLICT, "cap".to_owned()));

    // A first try abandoned, then one up to ¥200 a bill.
    let abandoned = mini
        .act(
            "POST",
            AUTOPAY,
            &session,
            &json!({ "channel": "sign-pay", "agree": true }),
        )
        .await;
    assert_eq!(
        abandoned.status,
        StatusCode::CREATED,
        "{}",
        abandoned.json()
    );
    let abandoned = abandoned.json()["autopay"].clone();
    assert_eq!(abandoned["price"], 50_000);
    let signing = mini
        .act(
            "POST",
            AUTOPAY,
            &session,
            &json!({ "channel": "sign-pay", "cap": 20_000, "agree": true }),
        )
        .await;
    assert_eq!(signing.status, StatusCode::CREATED, "{}", signing.json());
    let signing = signing.json();
    let mandate = signing["autopay"]["id"].as_i64().unwrap();
    let number = signing["autopay"]["number"].as_str().unwrap().to_owned();
    assert_eq!(signing["autopay"]["state"], "pending");
    assert_eq!(signing["autopay"]["kind"], "bills");
    assert_eq!(signing["autopay"]["price"], 20_000);
    assert_eq!(
        signing["call"]["navigateToMiniProgram"]["extraData"]["contract"],
        number.as_str()
    );
    let ended = mandates::get(&f.state.db, abandoned["id"].as_i64().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.end_reason, Some(EndReason::Unsigned));

    let check = format!("{AUTOPAY}/check");
    let pending = mini
        .act("POST", &check, &session, &json!({ "mandate": mandate }))
        .await
        .json();
    assert_eq!(pending["autopay"]["state"], "pending");
    signer.sign(&number);
    let active = mini
        .act("POST", &check, &session, &json!({ "mandate": mandate }))
        .await
        .json();
    assert_eq!(active["autopay"]["state"], "active");
    let again = mini
        .act(
            "POST",
            AUTOPAY,
            &session,
            &json!({ "channel": "sign-pay", "agree": true }),
        )
        .await;
    assert_eq!(again.error(), (StatusCode::CONFLICT, "renewing".to_owned()));
    // Not a mandate of a plan, nor someone else's.
    assert_eq!(
        mini.act("POST", &check, &session, &json!({ "mandate": 999 }))
            .await
            .error()
            .0,
        StatusCode::NOT_FOUND
    );

    // A bill being charged offers no payment.
    let bill = super::autopay::issue(&f.state.db, alice, 960, 0).await;
    let shown = mini
        .with_bearer(
            "GET",
            &format!("/gono/v1/wechat/bills/{}", bill.number),
            &session,
        )
        .await
        .json();
    assert_eq!(shown["collection"], "collecting");
    assert_eq!(shown["methods"], json!([]));
    assert_eq!(
        mini.act(
            "POST",
            &format!("/gono/v1/wechat/bills/{}/pay", bill.number),
            &session,
            &json!({ "pay": "sign-pay:app" }),
        )
        .await
        .error(),
        (StatusCode::CONFLICT, "collecting".to_owned())
    );

    let cancelled = mini
        .act(
            "POST",
            &format!("{AUTOPAY}/cancel"),
            &session,
            &json!({ "mandate": mandate }),
        )
        .await;
    assert_eq!(cancelled.status, StatusCode::OK);
    assert_eq!(cancelled.json()["autopay"], Value::Null);
    assert_eq!(signer.cancelled(), std::slice::from_ref(&number));
    let ended = mandates::get(&f.state.db, mandate).await.unwrap().unwrap();
    assert_eq!(ended.end_reason, Some(EndReason::Account));
}
