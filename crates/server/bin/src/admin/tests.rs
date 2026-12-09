//! The admin UI through the router, with a small cookie-keeping client.

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{HeaderMap, Request, StatusCode},
};
use gono_server_core::{
    RelPath, Username,
    app_passwords::{self, Scope},
    config::RelayConfig,
    db,
    meta::MetaStore,
    password,
    storage::DataLayout,
    users::{self, NewUser},
    web_sessions::{self, SessionUser},
};
use gono_server_nextcloud::chunking::ChunkedUploads;
use gono_server_relay::Relay;
use http_body_util::BodyExt as _;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;
use url::Url;

use super::{Admin, ServerInfo, format_bytes};
use crate::{
    app::{self, AppState},
    auth::Authenticator,
    i18n::EN,
    ratelimit::RateLimiter,
    web::{self, Web},
};

const PREFIX: &str = "/manage";
const ROOT_PASSWORD: &str = "root password";
const ALICE_PASSWORD: &str = "alice password";

struct Fixture {
    _dir: tempfile::TempDir,
    state: AppState,
    layout: DataLayout,
    root: i64,
    alice: i64,
    /// A full-scope app password of `root`.
    root_device: String,
}

async fn add_user(pool: &db::Pool, layout: &DataLayout, name: &str, pw: &str, admin: bool) -> i64 {
    let username = Username::new(name).unwrap();
    let hash = password::hash(&SecretString::from(pw.to_owned())).unwrap();
    users::create(
        pool,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: &hash,
            is_admin: admin,
            services: gono_server_core::services::Services::ALL,
        },
        |id| layout.create_user(id),
    )
    .await
    .unwrap()
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let layout = DataLayout::new(dir.path().join("data"));
    layout.create().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::testing::open(&config).await;
    let root = add_user(&pool, &layout, "root", ROOT_PASSWORD, true).await;
    let alice = add_user(&pool, &layout, "alice", ALICE_PASSWORD, false).await;
    let (_, device) = app_passwords::create(&pool, root, "laptop", Vec::new(), None)
        .await
        .unwrap();

    let dav = crate::commands::serve::dav_service(
        Duration::from_secs(600),
        layout.clone(),
        MetaStore::new(pool.clone()),
        Some(gono_server_core::quota::Quotas::new(
            pool.clone(),
            Arc::new(gono_server_core::products::testing()),
            gono_server_core::config::QuotaConfig::default(),
        )),
    )
    .await
    .unwrap();
    let uploads = ChunkedUploads::new(
        dav.fs().clone(),
        gono_server_core::locks::LockStore::new(pool.clone()),
    );
    let limiter = Arc::new(RateLimiter::new());
    let base_url = Url::parse("https://cloud.example.com").unwrap();
    let info = ServerInfo {
        started_at: db::unix_now() - 3600,
        instance_id: dav.fs().instance_id().to_owned(),
        bind: "127.0.0.1:16102".parse().unwrap(),
        trusted_proxies: vec!["127.0.0.1/32".parse().unwrap()],
        config_path: dir.path().join("config.toml"),
        log: "info → stdout".into(),
        data_dir: layout.root().to_path_buf(),
        db_path: (config.backend == db::Backend::Sqlite).then(|| config.path.clone()),
        database: config.describe(),
        case_insensitive: Some(false),
        lock_timeout_secs: 3600,
        push: None,
        relay: None,
        warnings: vec!["a <b>warning</b>".into()],
    };
    let state = AppState {
        db: pool.clone(),
        plugins: Default::default(),
        auth: Arc::new(Authenticator::new(pool.clone(), limiter.clone())),
        dav,
        uploads,
        web: Arc::new(Web::new(pool, limiter, &base_url)),
        base_url: Arc::new(base_url),
        flow_starts: Arc::new(RateLimiter::new()),
        trusted_proxies: Arc::new(Vec::new()),
        push: None,
        admin: Some(Arc::new(Admin::new(PREFIX, info))),
        files: None,
        connect: None,
        s3: None,
        mailer: None,
        wechat: None,
        oauth: None,
        terms_url: None,
        restores: Default::default(),
        code_sign_in: None,
        code_attempts: Default::default(),
        products: Arc::new(gono_server_core::products::testing()),
        pages: None,
        billing_retention_years: 10,
        metering: None,
        licences: None,
    };
    Fixture {
        _dir: dir,
        state,
        layout,
        root,
        alice,
        root_device: device.expose_secret().to_owned(),
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn location(&self) -> &str {
        self.headers
            .get("location")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }

    fn has_password_input(&self) -> bool {
        self.body.contains("type=\"password\"")
    }

    /// The first CSRF field of the page.
    fn csrf(&self) -> String {
        let start = self
            .body
            .find("name=\"csrf\" value=\"")
            .expect("csrf field")
            + 19;
        let rest = &self.body[start..];
        rest[..rest.find('"').unwrap()].to_owned()
    }
}

/// The session cookie of the fixture's `https` origin.
const SESSION_COOKIE: &str = "__Host-gono_session";

/// A browser: keeps cookies, sends forms.
struct Browser {
    router: Router,
    cookies: HashMap<String, String>,
}

impl Browser {
    fn new(state: &AppState) -> Self {
        Self {
            router: app::router(state.clone()),
            cookies: HashMap::new(),
        }
    }

    async fn send(
        &mut self,
        method: &str,
        uri: &str,
        extra: &[(&str, &str)],
        body: String,
    ) -> Reply {
        let mut request = Request::builder().method(method).uri(uri);
        if !self.cookies.is_empty() {
            let cookies: Vec<String> = self
                .cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            request = request.header("Cookie", cookies.join("; "));
        }
        if method == "POST" {
            request = request.header("Content-Type", "application/x-www-form-urlencoded");
        }
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        let mut request = request.body(Body::from(body)).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 7], 4000))));
        let response = self.router.clone().oneshot(request).await.unwrap();
        for value in response.headers().get_all("set-cookie") {
            let value = value.to_str().unwrap();
            let pair = value.split(';').next().unwrap();
            let (name, content) = pair.split_once('=').unwrap();
            if value.contains("Max-Age=0") {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_owned(), content.to_owned());
            }
        }
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }

    async fn get(&mut self, uri: &str) -> Reply {
        self.send("GET", uri, &[], String::new()).await
    }

    async fn post(&mut self, uri: &str, fields: &[(&str, &str)]) -> Reply {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        self.send("POST", uri, &[], body).await
    }

    async fn sign_in(&mut self, user: &str, password: &str) -> Reply {
        let form = self.get(&format!("{PREFIX}/login")).await;
        let csrf = form.csrf();
        self.post(
            &format!("{PREFIX}/login"),
            &[("csrf", &csrf), ("user", user), ("password", password)],
        )
        .await
    }

    /// Signs in as `root` and returns the session's CSRF token.
    async fn root(&mut self) -> String {
        let reply = self.sign_in("root", ROOT_PASSWORD).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        self.get(&format!("{PREFIX}/")).await.csrf()
    }
}

fn path(rest: &str) -> String {
    format!("{PREFIX}{rest}")
}

#[tokio::test]
async fn only_admins_sign_in_and_only_with_the_web_password() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);

    let anonymous = browser.get(&path("/")).await;
    assert_eq!(anonymous.status, StatusCode::SEE_OTHER);
    assert_eq!(anonymous.location(), path("/login"));
    assert_eq!(
        browser.get(PREFIX).await.location(),
        path("/"),
        "the bare prefix redirects"
    );

    // App passwords are ignored as Basic credentials and refused at the form.
    let basic = format!(
        "Basic {}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("root:{}", f.root_device)
        )
    );
    let with_basic = browser
        .send(
            "GET",
            &path("/"),
            &[("Authorization", &basic)],
            String::new(),
        )
        .await;
    assert_eq!(with_basic.location(), path("/login"));
    let device = browser.sign_in("root", &f.root_device).await;
    assert_eq!(device.status, StatusCode::FORBIDDEN);
    assert!(device.body.contains("Wrong username or password"));
    assert!(!browser.cookies.contains_key(SESSION_COOKIE));

    // A non-admin's correct password does not open the admin UI.
    let alice = browser.sign_in("alice", ALICE_PASSWORD).await;
    assert_eq!(alice.status, StatusCode::FORBIDDEN);
    assert!(
        alice.body.contains("not an administrator"),
        "{}",
        alice.body
    );
    assert!(!browser.cookies.contains_key(SESSION_COOKIE));

    let root = browser.sign_in("root", ROOT_PASSWORD).await;
    assert_eq!(root.status, StatusCode::SEE_OTHER);
    assert_eq!(root.location(), path("/"));
    let overview = browser.get(&path("/")).await;
    assert_eq!(overview.status, StatusCode::OK);
    assert!(!overview.has_password_input());
    assert!(overview.body.contains("cloud.example.com"));
    assert!(
        overview.body.contains("a &#60;b&#62;warning&#60;/b&#62;"),
        "escaped"
    );

    let csrf = overview.csrf();
    let out = browser.post(&path("/logout"), &[("csrf", &csrf)]).await;
    assert_eq!(out.location(), path("/login"));
    assert_eq!(browser.get(&path("/")).await.location(), path("/login"));
}

#[tokio::test]
async fn a_failing_database_is_not_a_wrong_password() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let form = browser.get(&path("/login")).await;
    let csrf = form.csrf();
    f.state.db.close().await;

    let reply = browser
        .post(
            &path("/login"),
            &[
                ("csrf", &csrf),
                ("user", "root"),
                ("password", ROOT_PASSWORD),
            ],
        )
        .await;
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        reply.body
    );
    assert!(
        reply.body.contains("cannot check your password"),
        "{}",
        reply.body
    );
    assert!(!reply.body.contains("Wrong username or password"));
}

#[tokio::test]
async fn non_admin_sessions_are_refused() {
    let f = fixture().await;
    let token = web_sessions::create(&f.state.db, f.alice, db::unix_now())
        .await
        .unwrap();
    let mut browser = Browser::new(&f.state);
    browser
        .cookies
        .insert(SESSION_COOKIE.into(), token.expose_secret().to_owned());
    let page = browser.get(&path("/users")).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(page.body.contains("Not an administrator"));
    let csrf = page.csrf();
    let out = browser.post(&path("/logout"), &[("csrf", &csrf)]).await;
    assert_eq!(out.status, StatusCode::SEE_OTHER);
    assert!(
        web_sessions::lookup(&f.state.db, token.expose_secret(), db::unix_now())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn pages_have_unique_ids_and_the_security_headers() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let login = browser.get(&path("/login")).await;
    let mut pages = vec![("/login".to_owned(), login)];
    browser.root().await;
    for page in [
        "/",
        "/users",
        "/new-user",
        "/users/root",
        "/users/alice",
        "/users/alice/delete",
        "/users/nobody",
        "/created",
        "/codes",
        "/orders",
        "/orders/1",
        "/coupons",
        "/coupons/nothing",
    ] {
        pages.push((page.to_owned(), browser.get(&path(page)).await));
    }
    for (page, reply) in &pages {
        assert!(
            reply.status.is_success() || reply.status.is_client_error(),
            "{page}: {}",
            reply.status
        );
        let ids = web::element_ids(&reply.body);
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(ids.len(), unique.len(), "{page}: duplicate ids in {ids:?}");
        let csp = reply.header("content-security-policy");
        assert!(csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"));
        assert!(!csp.contains("unsafe-inline"), "{page}: {csp}");
        assert_eq!(reply.header("x-frame-options"), "DENY", "{page}");
        assert_eq!(reply.header("cache-control"), "no-store", "{page}");
        // The one script and its text carry the nonce of this response's policy.
        let nonce = csp
            .split("'nonce-")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .unwrap_or_else(|| panic!("{page}: no script nonce in {csp}"));
        let scripts = reply.body.matches("<script").count();
        let with_nonce = reply.body.matches(&format!("nonce=\"{nonce}\"")).count();
        assert_eq!(scripts, 2, "{page}");
        assert_eq!(with_nonce, scripts, "{page}");
    }
}

#[tokio::test]
async fn forms_need_the_session_csrf_token_and_this_origin() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let fields = [
        ("username", "mallory"),
        ("password", "long enough"),
        ("password_repeat", "long enough"),
    ];
    let missing = browser.post(&path("/users"), &fields).await;
    assert_eq!(missing.status, StatusCode::FORBIDDEN);
    let mut with_token = fields.to_vec();
    with_token.push(("csrf", &csrf));
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&with_token)
        .finish();
    let foreign = browser
        .send(
            "POST",
            &path("/users"),
            &[("Origin", "https://evil.example")],
            body,
        )
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    let username = Username::new("mallory").unwrap();
    assert!(users::find(&f.state.db, &username).await.unwrap().is_none());
}

#[tokio::test]
async fn accounts_are_created_changed_and_deleted_with_redirects() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let create = |name: &'static str, repeat: &'static str| {
        vec![
            ("csrf", csrf.clone()),
            ("username", name.to_owned()),
            ("display_name", "Carol C.".to_owned()),
            ("password", "carol's password".to_owned()),
            ("password_repeat", repeat.to_owned()),
        ]
    };
    let as_refs = |fields: &[(&'static str, String)]| {
        fields
            .iter()
            .map(|(name, value)| (*name, value.clone()))
            .collect::<Vec<_>>()
    };

    let mismatch = create("carol", "something else");
    let reply = browser
        .post(&path("/users"), &pairs(&as_refs(&mismatch)))
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("do not match"));
    assert!(
        reply.body.contains("value=\"carol\""),
        "the form keeps its values"
    );

    let fields = create("carol", "carol's password");
    let created = browser
        .post(&path("/users"), &pairs(&as_refs(&fields)))
        .await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
    assert_eq!(created.location(), path("/users/carol?done=created"));
    let page = browser.get(created.location()).await;
    assert!(page.body.contains("User carol was created."));
    let again = browser
        .post(&path("/users"), &pairs(&as_refs(&fields)))
        .await;
    assert_eq!(again.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(again.body.contains("already exists"));
    let carol = users::find(&f.state.db, &Username::new("carol").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(carol.display_name, "Carol C.");
    assert!(!carol.is_admin);
    assert!(f.layout.user_files(carol.id).is_dir());

    // Disabling ends the account's browser sessions.
    let session = web_sessions::create(&f.state.db, carol.id, db::unix_now())
        .await
        .unwrap();
    let disabled = browser
        .post(&path("/users/carol/disable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(disabled.location(), path("/users/carol?done=disabled"));
    assert!(
        !users::get(&f.state.db, &carol.username)
            .await
            .unwrap()
            .enabled
    );
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM web_sessions WHERE user_id = ?")
            .bind(carol.id)
            .fetch_one(&f.state.db)
            .await
            .unwrap()
            == 0,
        "{:?}",
        session.expose_secret().len()
    );
    let enabled = browser
        .post(&path("/users/carol/enable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(enabled.location(), path("/users/carol?done=enabled"));

    // Setting the password signs the user out elsewhere.
    let session = web_sessions::create(&f.state.db, carol.id, db::unix_now())
        .await
        .unwrap();
    let short = browser
        .post(
            &path("/users/carol/password"),
            &[
                ("csrf", &csrf),
                ("password", "short"),
                ("password_repeat", "short"),
            ],
        )
        .await;
    assert_eq!(short.status, StatusCode::UNPROCESSABLE_ENTITY);
    let set = browser
        .post(
            &path("/users/carol/password"),
            &[
                ("csrf", &csrf),
                ("password", "a new password"),
                ("password_repeat", "a new password"),
            ],
        )
        .await;
    assert_eq!(set.location(), path("/users/carol?done=password"));
    assert!(
        web_sessions::lookup(&f.state.db, session.expose_secret(), db::unix_now())
            .await
            .unwrap()
            .is_none()
    );
    let (_, hash) = users::credentials(&f.state.db, &carol.username)
        .await
        .unwrap()
        .unwrap();
    assert!(
        password::verify(
            &SecretString::from("a new password".to_owned()),
            hash.as_deref().unwrap()
        )
        .unwrap()
    );

    // Deleting asks first and moves the files away.
    let confirm = browser.get(&path("/users/carol/delete")).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(confirm.body.contains("Delete carol?"));
    let deleted = browser
        .post(&path("/users/carol/delete"), &[("csrf", &csrf)])
        .await;
    assert_eq!(deleted.location(), path("/users?done=deleted"));
    assert!(
        users::find(&f.state.db, &carol.username)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!f.layout.user_files(carol.id).exists());
    assert_eq!(
        std::fs::read_dir(f.layout.deleted_root()).unwrap().count(),
        1
    );
    let list = browser.get(deleted.location()).await;
    assert!(list.body.contains("The user was deleted."));
}

fn pairs<'a>(fields: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    fields
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect()
}

#[tokio::test]
async fn admins_cannot_lock_themselves_out() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let disable = browser
        .post(&path("/users/root/disable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(disable.status, StatusCode::CONFLICT);
    assert!(disable.body.contains("signed in with"));
    let delete = browser
        .post(&path("/users/root/delete"), &[("csrf", &csrf)])
        .await;
    assert_eq!(delete.status, StatusCode::CONFLICT);
    let root = users::get(&f.state.db, &Username::new("root").unwrap())
        .await
        .unwrap();
    assert!(root.enabled);
    assert_eq!(root.id, f.root);

    // Two admins disabling each other at the same moment: one of them stays.
    let ops = add_user(&f.state.db, &f.layout, "ops", "ops password", true).await;
    let mut other = Browser::new(&f.state);
    let reply = other.sign_in("ops", "ops password").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let other_csrf = other.get(&path("/")).await.csrf();
    let (ops_url, root_url) = (path("/users/ops/disable"), path("/users/root/disable"));
    let (root_fields, ops_fields) = ([("csrf", csrf.as_str())], [("csrf", other_csrf.as_str())]);
    let (first, second) = tokio::join!(
        browser.post(&ops_url, &root_fields),
        other.post(&root_url, &ops_fields)
    );
    let enabled_admins: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE is_admin = 1 AND enabled = 1")
            .fetch_one(&f.state.db)
            .await
            .unwrap();
    assert_eq!(
        enabled_admins, 1,
        "{} / {} (ops = {ops})",
        first.status, second.status
    );
}

#[tokio::test]
async fn admins_switch_the_services_of_accounts_and_their_own() {
    use gono_server_core::services::Services;
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let carol = add_user(&f.state.db, &f.layout, "carol", "carol password", false).await;
    let page = browser.get(&path("/users/carol")).await;
    assert!(
        page.body.contains(r#"name="relay" value="on""#),
        "{}",
        page.body
    );
    // The relay brings direct connections along.
    let saved = browser
        .post(
            &path("/users/carol/services"),
            &[("csrf", &csrf), ("webdav", "on"), ("relay", "on")],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER);
    assert_eq!(saved.header("location"), path("/users/carol?done=services"));
    let stored = users::by_id(&f.state.db, carol).await.unwrap().unwrap();
    assert_eq!(
        stored.services,
        Services {
            webdav: true,
            direct: true,
            relay: true,
            ..Services::NONE
        }
    );
    let page = browser.get(&path("/users/carol?done=services")).await;
    assert!(page.body.contains("Services saved."), "{}", page.body);
    assert!(page.body.contains(r#"name="direct" value="on" checked>"#));
    let list = browser.get(&path("/users")).await;
    assert!(
        list.body.contains("WebDAV, Direct connections, Relay"),
        "{}",
        list.body
    );

    // An admin turns on their own services, which is how the first one gets any.
    let own = browser
        .post(
            &path("/users/root/services"),
            &[("csrf", &csrf), ("files", "on")],
        )
        .await;
    assert_eq!(own.status, StatusCode::SEE_OTHER);
    let root = users::by_id(&f.state.db, f.root).await.unwrap().unwrap();
    assert!(root.services.files && !root.services.webdav);

    // Like every form, it needs the session's token.
    let forged = browser
        .post(&path("/users/carol/services"), &[("csrf", "nope")])
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    let unchanged = users::by_id(&f.state.db, carol).await.unwrap().unwrap();
    assert_eq!(unchanged.services, stored.services);
}

#[tokio::test]
async fn granted_services_show_beside_the_switches_and_stay_out_of_them() {
    use gono_server_core::{
        audit::Actor,
        entitlements::{self, NewGrant, Source},
        products::{Products, TESTING},
        services::Services,
    };
    let mut f = fixture().await;
    let products = Products::from_toml(&format!(
        "{TESTING}\n[products.plus]\nname = \"Plus\"\nclass = \"licence-only\"\n\
         services = [\"files\", \"webdav\"]\n[products.plus.plans.month]\nmonths = 1\n"
    ))
    .unwrap();
    f.state.products = Arc::new(products);
    let carol = add_user(&f.state.db, &f.layout, "carol", "carol password", false).await;
    let name = Username::new("carol").unwrap();
    users::set_services(&f.state.db, &name, Services::NONE)
        .await
        .unwrap();
    let (product, plan) = f.state.products.plan("plus", "month").unwrap();
    entitlements::grant(
        &f.state.db,
        &f.state.products,
        carol,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        db::unix_now(),
    )
    .await
    .unwrap();

    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/users/carol")).await;
    // The switch stays off; the grant shows beside it.
    assert!(
        page.body.contains(r#"name="files" value="on"><span>"#),
        "{}",
        page.body
    );
    assert!(
        page.body
            .contains(r#"<span class="badge ok">Through Plus until "#),
        "{}",
        page.body
    );
    // Saving the switches keeps what is granted out of them.
    let saved = browser
        .post(
            &path("/users/carol/services"),
            &[("csrf", &csrf), ("s3", "on")],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER);
    assert_eq!(
        users::switches(&f.state.db, carol).await.unwrap(),
        Some(Services {
            s3: true,
            ..Services::NONE
        })
    );
    let effective = users::by_id(&f.state.db, carol).await.unwrap().unwrap();
    assert_eq!(
        effective.services,
        Services {
            files: true,
            webdav: true,
            s3: true,
            ..Services::NONE
        }
    );
}

#[tokio::test]
async fn the_masthead_of_the_admin_ui_follows_the_admins_own_services() {
    use gono_server_core::services::{Service, Services};
    let mut f = fixture().await;
    // Without the web file UI the masthead has only the admin UI.
    let mut browser = Browser::new(&f.state);
    browser.root().await;
    let page = browser.get(&path("/")).await.body;
    assert!(!page.contains(r#"href="/account/""#), "{page}");
    assert!(!page.contains(r#"id="site-search""#), "{page}");
    assert!(
        page.contains(&format!(r#"<a class="masthead__brand" href="{PREFIX}""#)),
        "{page}"
    );

    f.state.files = Some(Arc::new(crate::files::Files::new()));
    let mut browser = Browser::new(&f.state);
    browser.root().await;
    let page = browser.get(&path("/")).await.body;
    for link in [
        r#"<a class="masthead__link" href="/apps/files/">Files</a>"#,
        r#"<a class="masthead__link" href="/account/">Account</a>"#,
        r#"<a class="menu__item" href="/account/">Account</a>"#,
    ] {
        assert!(page.contains(link), "{link} in {page}");
    }
    assert!(
        page.contains(&format!(
            r#"<a class="masthead__link" href="{PREFIX}/" aria-current="page">Admin</a>"#
        )),
        "{page}"
    );
    assert!(page.contains(r#"id="site-search""#), "{page}");
    assert!(
        page.contains(r#"<a class="masthead__brand" href="/apps/files/""#),
        "{page}"
    );

    // An admin without the files service: no search, and the brand leads to the account page.
    let root = Username::new("root").unwrap();
    users::set_services(
        &f.state.db,
        &root,
        Services::ALL.with(Service::Files, false),
    )
    .await
    .unwrap();
    let page = browser.get(&path("/users")).await.body;
    assert!(!page.contains(r#"id="site-search""#), "{page}");
    assert!(
        page.contains(r#"<a class="masthead__brand" href="/account/""#),
        "{page}"
    );
    assert!(
        page.contains(r#"<a class="masthead__link" href="/account/">Account</a>"#),
        "{page}"
    );
}

#[tokio::test]
async fn admins_are_promoted_and_demoted_but_not_themselves() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let alice = Username::new("alice").unwrap();

    // The buttons match the account's role; the own account has none.
    let page = browser.get(&path("/users/alice")).await;
    assert!(page.body.contains("/users/alice/promote"));
    assert!(!page.body.contains("/users/alice/demote"));
    let own = browser.get(&path("/users/root")).await;
    assert!(!own.body.contains("/users/root/demote"));

    // Forms need the CSRF token and this origin, like every other change.
    let missing = browser.post(&path("/users/alice/promote"), &[]).await;
    assert_eq!(missing.status, StatusCode::FORBIDDEN);
    let body = format!("csrf={csrf}");
    let foreign = browser
        .send(
            "POST",
            &path("/users/alice/promote"),
            &[("Origin", "https://evil.example")],
            body,
        )
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    assert!(!users::get(&f.state.db, &alice).await.unwrap().is_admin);

    let promoted = browser
        .post(&path("/users/alice/promote"), &[("csrf", &csrf)])
        .await;
    assert_eq!(promoted.location(), path("/users/alice?done=promoted"));
    assert!(users::get(&f.state.db, &alice).await.unwrap().is_admin);
    let page = browser.get(promoted.location()).await;
    assert!(page.body.contains("alice is now an admin"));
    assert!(page.body.contains("/users/alice/demote"));

    // The new admin can sign in to the admin UI.
    let mut other = Browser::new(&f.state);
    let reply = other.sign_in("alice", ALICE_PASSWORD).await;
    assert_eq!(reply.location(), path("/"));
    let alice_csrf = other.get(&path("/")).await.csrf();

    // Nobody demotes themself, even with another admin left.
    let own = browser
        .post(&path("/users/root/demote"), &[("csrf", &csrf)])
        .await;
    assert_eq!(own.status, StatusCode::CONFLICT);
    assert!(
        own.body
            .contains("cannot demote the account you are signed in with")
    );
    let root = Username::new("root").unwrap();
    assert!(users::get(&f.state.db, &root).await.unwrap().is_admin);

    // Another admin may, and the demoted admin is locked out of the admin UI at once.
    let demoted = other
        .post(&path("/users/root/demote"), &[("csrf", &alice_csrf)])
        .await;
    assert_eq!(demoted.location(), path("/users/root?done=demoted"));
    assert!(!users::get(&f.state.db, &root).await.unwrap().is_admin);
    let refused = browser.get(&path("/users")).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn two_admins_demoting_each_other_leave_one_admin() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    add_user(&f.state.db, &f.layout, "ops", "ops password", true).await;
    let mut other = Browser::new(&f.state);
    let reply = other.sign_in("ops", "ops password").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let other_csrf = other.get(&path("/")).await.csrf();
    let (ops_url, root_url) = (path("/users/ops/demote"), path("/users/root/demote"));
    let (root_fields, ops_fields) = ([("csrf", csrf.as_str())], [("csrf", other_csrf.as_str())]);
    let (first, second) = tokio::join!(
        browser.post(&ops_url, &root_fields),
        other.post(&root_url, &ops_fields)
    );
    let enabled_admins: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE is_admin = 1 AND enabled = 1")
            .fetch_one(&f.state.db)
            .await
            .unwrap();
    assert_eq!(enabled_admins, 1, "{} / {}", first.status, second.status);
    // The refused side sees why, or no longer reaches the admin UI at all.
    let statuses = [first.status, second.status];
    assert!(statuses.contains(&StatusCode::SEE_OTHER), "{statuses:?}");
}

#[tokio::test]
async fn display_names_are_changed_and_validated() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let alice = Username::new("alice").unwrap();

    let page = browser.get(&path("/users/alice")).await;
    assert!(page.body.contains("/users/alice/display-name"));

    let missing = browser
        .post(
            &path("/users/alice/display-name"),
            &[("display_name", "Mallory")],
        )
        .await;
    assert_eq!(missing.status, StatusCode::FORBIDDEN);

    let renamed = browser
        .post(
            &path("/users/alice/display-name"),
            &[("csrf", &csrf), ("display_name", "  Alice <Example> ")],
        )
        .await;
    assert_eq!(renamed.location(), path("/users/alice?done=renamed"));
    assert_eq!(
        users::get(&f.state.db, &alice).await.unwrap().display_name,
        "Alice <Example>"
    );
    let page = browser.get(renamed.location()).await;
    assert!(page.body.contains("The display name was changed."));
    // Shown escaped.
    assert!(
        page.body.contains("Alice &#60;Example&#62;")
            || page.body.contains("Alice &lt;Example&gt;")
    );
    assert!(!page.body.contains("<Example>"));

    for bad in ["   ", "a\u{1}b"] {
        let reply = browser
            .post(
                &path("/users/alice/display-name"),
                &[("csrf", &csrf), ("display_name", bad)],
            )
            .await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad:?}");
        assert!(
            reply.body.contains("The display name must not be empty"),
            "{bad:?}"
        );
    }
    assert_eq!(
        users::get(&f.state.db, &alice).await.unwrap().display_name,
        "Alice <Example>"
    );

    // Admins may rename their own account.
    let own = browser
        .post(
            &path("/users/root/display-name"),
            &[("csrf", &csrf), ("display_name", "Root Admin")],
        )
        .await;
    assert_eq!(own.location(), path("/users/root?done=renamed"));
}

#[tokio::test]
async fn app_passwords_are_created_shown_once_and_revoked() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;

    let nested = browser
        .post(
            &path("/users/alice/app-passwords"),
            &[
                ("csrf", &csrf),
                ("label", "scanner"),
                ("access", "custom"),
                ("mount_1", "/a"),
                ("storage_1", "/x"),
                ("mount_2", "/a/b"),
                ("storage_2", "/y"),
            ],
        )
        .await;
    assert_eq!(nested.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(nested.body.contains("overlap"), "{}", nested.body);
    assert!(
        nested.body.contains("value=\"scanner\""),
        "the form keeps its values"
    );

    let created = browser
        .post(
            &path("/users/alice/app-passwords"),
            &[
                ("csrf", &csrf),
                ("label", "scanner"),
                ("expires_in_days", "30"),
                ("access", "custom"),
                ("mount_1", "/Inbox"),
                ("storage_1", "/Scans/Inbox"),
                ("perm_1", "full"),
                ("mount_2", "/Archive"),
                ("storage_2", "/Scans/Archive"),
                ("perm_2", "view"),
            ],
        )
        .await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
    assert_eq!(created.location(), path("/created"));
    assert!(!created.location().contains('?'), "no secret in the URL");

    let shown = browser.get(&path("/created")).await;
    assert_eq!(shown.status, StatusCode::OK);
    assert_eq!(shown.header("cache-control"), "no-store");
    let start = shown.body.find("<div class=\"secret\">").unwrap() + 20;
    let token = shown.body[start..start + 29].to_owned();
    let device = app_passwords::authenticate(
        &f.state.db,
        "alice",
        &SecretString::from(token.clone()),
        db::unix_now(),
    )
    .await
    .unwrap()
    .expect("the shown token authenticates alice");
    assert_eq!(
        device.scopes,
        [
            Scope {
                mount_path: RelPath::parse("Archive").unwrap(),
                storage_path: RelPath::parse("Scans/Archive").unwrap(),
                permission: gono_server_core::Permission::View,
            },
            Scope {
                mount_path: RelPath::parse("Inbox").unwrap(),
                storage_path: RelPath::parse("Scans/Inbox").unwrap(),
                permission: gono_server_core::Permission::Full,
            },
        ]
    );
    let again = browser.get(&path("/created")).await;
    assert_eq!(again.status, StatusCode::GONE);
    assert!(!again.body.contains(&token));

    // Another admin's session never sees it either.
    let listed = app_passwords::list(&f.state.db, f.alice).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].expires_at.is_some());
    let page = browser.get(&path("/users/alice")).await;
    assert!(page.body.contains("scanner"));
    assert!(!page.body.contains(&token));

    let revoke = browser
        .post(
            &path(&format!(
                "/users/alice/app-passwords/{}/delete",
                listed[0].id
            )),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(revoke.location(), path("/users/alice?done=revoked"));
    assert!(
        app_passwords::list(&f.state.db, f.alice)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn the_admin_ui_is_not_served_when_disabled() {
    let mut f = fixture().await;
    f.state.admin = None;
    let mut browser = Browser::new(&f.state);
    assert_eq!(browser.get(&path("/")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        browser.get(&path("/login")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn pages_follow_the_browser_language() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    browser.root().await;
    let zh = [("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")];
    let overview = browser.send("GET", &path("/"), &zh, String::new()).await;
    assert!(
        overview.body.contains("<html lang=\"zh-CN\""),
        "{}",
        overview.body
    );
    for text in ["概览", "管理用户", "实时推送连接", "网页文件界面"] {
        assert!(overview.body.contains(text), "{text}");
    }
    let users = browser
        .send("GET", &path("/users"), &zh, String::new())
        .await;
    assert!(users.body.contains("新建用户") && users.body.contains("个账号"));
    let alice = browser
        .send("GET", &path("/users/alice"), &zh, String::new())
        .await;
    assert!(alice.body.contains("删除 alice…"), "{}", alice.body);
    let english = browser.get(&path("/")).await;
    assert!(english.body.contains("Overview") && !english.body.contains("概览"));
}

#[tokio::test]
async fn the_overview_shows_the_relay() {
    let mut f = fixture().await;
    let mut browser = Browser::new(&f.state);
    browser.root().await;
    let off = browser.get(&path("/")).await;
    assert!(off.body.contains("Turned off in [relay]"), "{}", off.body);

    let relay = Relay::spawn(
        &RelayConfig {
            enabled: true,
            public_url: Some("https://relay.example.com".parse().unwrap()),
            bind: "127.0.0.1:0".parse().unwrap(),
            ..RelayConfig::default()
        },
        None,
    )
    .await
    .unwrap();
    let status = relay.status();
    let mut info = f.state.admin.as_ref().unwrap().info.clone();
    info.relay = Some(status.clone());
    f.state.admin = Some(Arc::new(Admin::new(PREFIX, info)));
    let mut browser = Browser::new(&f.state);
    browser.root().await;

    let on = browser.get(&path("/")).await;
    assert!(
        on.body
            .contains("relay.example.com · 0 of 0 devices connected · 0 B relayed · 0 refused"),
        "{}",
        on.body
    );
    assert!(on.body.contains("no address discovery"), "{}", on.body);
    let zh = [("Accept-Language", "zh-CN")];
    let chinese = browser.send("GET", &path("/"), &zh, String::new()).await;
    assert!(
        chinese.body.contains("已连接 0/0 台设备"),
        "{}",
        chinese.body
    );

    relay.run_until(async {}).await.unwrap();
    let stopped = browser.get(&path("/")).await;
    assert!(
        stopped.body.contains("Stopped after an error"),
        "{}",
        stopped.body
    );
}

#[tokio::test]
async fn the_relay_page_shows_settings_sessions_and_refusals() {
    use gono_server_core::{
        audit::{self, Actor, Record},
        devices::EndpointId,
    };

    let mut f = fixture().await;
    let mut browser = Browser::new(&f.state);
    browser.root().await;
    let off = browser.get(&path("/relay")).await;
    assert!(off.body.contains("The relay is off"), "{}", off.body);
    let overview = browser.get(&path("/")).await;
    assert!(
        !overview
            .body
            .contains(&format!("href=\"{}\"", path("/relay"))),
        "no tab while the relay is off"
    );

    let listed = EndpointId([9; 32]);
    let relay = Relay::spawn(
        &RelayConfig {
            enabled: true,
            public_url: Some("https://relay.example.com".parse().unwrap()),
            bind: "127.0.0.1:0".parse().unwrap(),
            allowed_endpoints: vec![listed.to_hex()],
            max_client_bytes_per_sec: Some(1_000_000),
            ..RelayConfig::default()
        },
        None,
    )
    .await
    .unwrap();
    let mut info = f.state.admin.as_ref().unwrap().info.clone();
    info.relay = Some(relay.status());
    f.state.admin = Some(Arc::new(Admin::new(PREFIX, info)));

    // Two reported sessions and a refused tombstone, as the control channel and the relay
    // record them.
    let (mac, phone) = (EndpointId([7; 32]), EndpointId([8; 32]));
    let now = db::unix_now();
    for (kind, details) in [
        (
            "session.started",
            serde_json::json!({ "service": "example/1", "path": "relayed" }),
        ),
        (
            "session.ended",
            serde_json::json!({
                "service": "example/1",
                "path": "direct",
                "bytes_direct": 1_048_576,
                "bytes_relayed": 2048,
            }),
        ),
    ] {
        audit::record(
            &f.state.db,
            &Record::new(f.alice, kind, Actor::Device)
                .device(mac)
                .peer(phone)
                .details(details),
            now,
        )
        .await
        .unwrap();
    }
    audit::record(
        &f.state.db,
        &Record::new(f.alice, "relay.refused_revoked", Actor::Server).device(phone),
        now,
    )
    .await
    .unwrap();

    let mut browser = Browser::new(&f.state);
    browser.root().await;
    let page = browser.get(&path("/relay")).await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    assert!(
        body.contains(&format!(
            "href=\"{}\" aria-current=\"page\">Relay",
            path("/relay")
        )),
        "{body}"
    );
    assert!(body.contains("<h1>relay.example.com</h1>"), "{body}");
    assert!(body.contains("Only relay.allowed_endpoints (1)"), "{body}");
    assert!(
        body.contains("No device is connected to the relay."),
        "{body}"
    );
    assert!(
        body.contains("Relayed") && body.contains("Direct"),
        "{body}"
    );
    assert!(body.contains("example/1"), "{body}");
    assert!(
        body.contains(&format!("{} / ", format_bytes(1_048_576))),
        "{body}"
    );
    assert!(body.contains(&phone.short()), "{body}");
    assert!(
        body.contains("Revoked devices that tried the relay"),
        "{body}"
    );
    let zh = [("Accept-Language", "zh-CN")];
    let chinese = browser
        .send("GET", &path("/relay"), &zh, String::new())
        .await;
    assert!(chinese.body.contains("已连接的设备"), "{}", chinese.body);
    relay.run_until(async {}).await.unwrap();
}

#[tokio::test]
async fn admins_revoke_devices_after_a_second_confirmation() {
    use gono_server_core::{
        devices::{self, EndpointId, NewDevice, Registration},
        login_flows,
    };

    let mut f = fixture().await;
    f.state.connect = Some(
        gono_server_connect::Connect::new(
            f.state.db.clone(),
            gono_server_connect::ConnectConfig {
                base_url: "https://cloud.example.com".parse().unwrap(),
                relay_url: Some("https://relay.example.com".parse().unwrap()),
                require_two_factor: true,
                products: Arc::new(gono_server_core::products::testing()),
            },
        )
        .await
        .unwrap(),
    );
    let now = db::unix_now();
    let new = NewDevice {
        endpoint_id: EndpointId([7; 32]),
        product: "example-remote".to_owned(),
        platform: "macos".to_owned(),
        name: "Alice's Mac".to_owned(),
        version: String::new(),
    };
    let (flow, _) = login_flows::create_device(&f.state.db, &new, now)
        .await
        .unwrap()
        .unwrap();
    let found = login_flows::find(&f.state.db, flow.login_token.expose_secret(), now)
        .await
        .unwrap()
        .unwrap();
    login_flows::grant(&f.state.db, found.id, f.alice, None, now)
        .await
        .unwrap();
    let (_, Registration::Registered { device, .. }) = login_flows::complete_device(
        &f.state.db,
        &f.state.products,
        flow.poll_token.expose_secret(),
        now,
    )
    .await
    .unwrap()
    .done()
    .unwrap() else {
        panic!("registered");
    };

    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/users/alice")).await;
    assert!(page.body.contains("Remote devices"), "{}", page.body);
    assert!(
        page.body.contains("Example Remote · macOS"),
        "{}",
        page.body
    );
    let hex = device.endpoint_id.to_hex();
    let confirm = browser
        .get(&path(&format!("/users/alice/devices/{hex}/revoke")))
        .await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(
        confirm.body.contains("This cannot be undone"),
        "{}",
        confirm.body
    );
    // Another account's path does not reach it.
    let elsewhere = browser
        .get(&path(&format!("/users/root/devices/{hex}/revoke")))
        .await;
    assert_eq!(elsewhere.status, StatusCode::NOT_FOUND);

    let revoked = browser
        .post(
            &path(&format!("/users/alice/devices/{hex}/revoke")),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(revoked.location(), path("/users/alice?done=device-revoked"));
    assert!(
        devices::get(&f.state.db, device.id)
            .await
            .unwrap()
            .unwrap()
            .is_revoked()
    );
    let records = gono_server_core::audit::list(&f.state.db, Some(f.alice), None, 5)
        .await
        .unwrap();
    assert_eq!(records[0].kind, "device.revoked");
    assert_eq!(records[0].actor, "admin");
}

#[tokio::test]
async fn admins_with_two_step_verification_pass_the_second_step_first() {
    let f = fixture().await;
    sqlx::query("INSERT INTO two_factor (user_id, secret, enabled_at) VALUES (?, x'00', 0)")
        .bind(f.root)
        .execute(&f.state.db)
        .await
        .unwrap();
    let mut browser = Browser::new(&f.state);
    let reply = browser.sign_in("root", ROOT_PASSWORD).await;
    assert_eq!(reply.location(), "/login/two-step");
    let overview = browser.get(&path("/")).await;
    assert_ne!(
        overview.status,
        StatusCode::OK,
        "no session before the second step"
    );
    let page = browser.get("/login/two-step").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Two-step verification"), "{}", page.body);

    // The admin page shows it and resets it.
    let mut admin = Browser::new(&f.state);
    sqlx::query("DELETE FROM two_factor WHERE user_id = ?")
        .bind(f.root)
        .execute(&f.state.db)
        .await
        .unwrap();
    let csrf = admin.root().await;
    sqlx::query("INSERT INTO two_factor (user_id, secret, enabled_at) VALUES (?, x'00', 0)")
        .bind(f.alice)
        .execute(&f.state.db)
        .await
        .unwrap();
    let page = admin.get(&path("/users/alice")).await;
    assert!(
        page.body.contains("Reset two-step verification"),
        "{}",
        page.body
    );
    let reset = admin
        .post(&path("/users/alice/two-factor/reset"), &[("csrf", &csrf)])
        .await;
    assert_eq!(reset.location(), path("/users/alice?done=two-factor-reset"));
    assert!(
        !gono_server_core::two_factor::is_enrolled(&f.state.db, f.alice)
            .await
            .unwrap()
    );
}

/// Turns two-step verification on for alice (if it is not) and starts a sign-in of hers
/// waiting for its second step.
async fn alice_waits_for_her_second_step(f: &Fixture) {
    sqlx::query(db::Backend::of(&f.state.db).pick(
        "INSERT INTO two_factor (user_id, secret, enabled_at) VALUES (?, x'00', 0) \
         ON CONFLICT (user_id) DO NOTHING",
        "INSERT INTO two_factor (user_id, secret, enabled_at) VALUES (?, x'00', 0) \
         ON DUPLICATE KEY UPDATE user_id = user_id",
    ))
    .bind(f.alice)
    .execute(&f.state.db)
    .await
    .unwrap();
    let alice = users::get(&f.state.db, &Username::new("alice").unwrap())
        .await
        .unwrap();
    let started = f
        .state
        .web
        .start_session("192.0.2.9".parse().unwrap(), &alice, "/")
        .await;
    assert!(
        matches!(started, web::Started::SecondStep(_)),
        "{started:?}"
    );
    assert_eq!(f.state.web.pending_sign_ins(f.alice), 1);
}

#[tokio::test]
async fn new_app_passwords_are_shown_only_to_the_admin_who_created_them() {
    let f = fixture().await;
    let admin = f.state.admin.as_ref().unwrap();
    // Two sessions with the same row id, as SQLite handed one out again after a sign-out
    // before the ids came from a sequence that never goes back.
    let session = |user_id, name: &str| SessionUser {
        session_id: 7,
        user_id,
        username: Username::new(name).unwrap(),
        display_name: name.to_owned(),
        is_admin: true,
        has_password: true,
        services: gono_server_core::services::Services::ALL,
    };
    admin.remember(
        7,
        super::Created {
            by: f.root,
            username: "alice".into(),
            label: "laptop".into(),
            token: SecretString::from("secret".to_owned()),
            scopes: Vec::new(),
            expires_at: None,
            until: std::time::Instant::now() + Duration::from_secs(60),
        },
    );
    assert!(admin.take(&session(f.alice, "alice")).is_none());
    assert!(admin.take(&session(f.root, "root")).is_some());
}

#[tokio::test]
async fn admin_changes_end_the_pending_sign_ins_of_the_account() {
    let f = fixture().await;
    let mut admin = Browser::new(&f.state);
    let csrf = admin.root().await;

    alice_waits_for_her_second_step(&f).await;
    let reset = admin
        .post(&path("/users/alice/two-factor/reset"), &[("csrf", &csrf)])
        .await;
    assert_eq!(reset.location(), path("/users/alice?done=two-factor-reset"));
    assert_eq!(f.state.web.pending_sign_ins(f.alice), 0, "reset");

    alice_waits_for_her_second_step(&f).await;
    let password = admin
        .post(
            &path("/users/alice/password"),
            &[
                ("csrf", &csrf),
                ("password", "a new password"),
                ("password_repeat", "a new password"),
            ],
        )
        .await;
    assert_eq!(password.location(), path("/users/alice?done=password"));
    assert_eq!(f.state.web.pending_sign_ins(f.alice), 0, "new password");

    alice_waits_for_her_second_step(&f).await;
    let disabled = admin
        .post(&path("/users/alice/disable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(disabled.location(), path("/users/alice?done=disabled"));
    assert_eq!(f.state.web.pending_sign_ins(f.alice), 0, "disabled");
    admin
        .post(&path("/users/alice/enable"), &[("csrf", &csrf)])
        .await;

    alice_waits_for_her_second_step(&f).await;
    let deleted = admin
        .post(&path("/users/alice/delete"), &[("csrf", &csrf)])
        .await;
    assert_eq!(deleted.location(), path("/users?done=deleted"));
    assert_eq!(f.state.web.pending_sign_ins(f.alice), 0, "deleted");
}

#[tokio::test]
async fn admins_see_revoke_and_remove_the_s3_keys_and_buckets_of_an_account() {
    use gono_server_core::s3::{self, Anonymous, BucketName, Grant};
    let mut f = fixture().await;

    // A bucket of alice's with anonymous reads, and one of her access keys.
    let identity = gono_server_dav::Identity::for_web_session(
        f.alice,
        Username::new("alice").unwrap(),
        "alice".to_owned(),
        gono_server_core::services::Services::ALL,
    );
    let folder = f
        .state
        .dav
        .fs()
        .put_folder(identity.clone(), &RelPath::parse("Buckets/photos").unwrap())
        .await
        .unwrap();
    let photos = s3::create_bucket(
        &f.state.db,
        f.alice,
        &BucketName::new("photos").unwrap(),
        folder.file_id.unwrap(),
    )
    .await
    .unwrap();
    s3::set_anonymous(&f.state.db, f.alice, photos.id, Anonymous::PublicRead, true)
        .await
        .unwrap();
    // Settings only the S3 API makes, stored as it stores them.
    s3::set_bucket_tags(&f.state.db, f.alice, photos.id, Some(r#"{"team":"web"}"#))
        .await
        .unwrap();
    s3::set_bucket_lifecycle(
        &f.state.db,
        f.alice,
        photos.id,
        Some(r#"[{"id":"cache","enabled":true,"prefix":"cache/","expiration_days":30}]"#),
    )
    .await
    .unwrap();
    s3::set_bucket_website(&f.state.db, f.alice, photos.id, Some("{}"))
        .await
        .unwrap();
    let sealing = gono_server_core::two_factor::Key::from_bytes(&[9; 32]);
    let (key, secret) = s3::create_key(
        &f.state.db,
        &sealing,
        f.alice,
        "rclone",
        vec![Grant {
            bucket_id: Some(photos.id),
            permission: gono_server_core::Permission::View,
        }],
        None,
    )
    .await
    .unwrap();

    // No S3 panel while the S3 API is off; its service switch says that it is not offered.
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/users/alice")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains(r#"id="s3""#), "{}", page.body);
    assert!(
        page.body.contains("Not offered by this server"),
        "{}",
        page.body
    );
    let off = browser
        .post(
            &path(&format!("/users/alice/s3/keys/{}/delete", key.id)),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(off.status, StatusCode::NOT_FOUND);
    assert_eq!(s3::list_keys(&f.state.db, f.alice).await.unwrap().len(), 1);

    f.state.s3 = Some(Arc::new(crate::s3::S3Ui {
        public_url: Some(Url::parse("https://s3.example.com").unwrap()),
        region: "us-east-1".to_owned(),
        bucket_folder: "Buckets".to_owned(),
        allow_anonymous: true,
        virtual_host_domain: None,
        website_domain: Some("web.example.com".to_owned()),
    }));
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/users/alice")).await;
    assert!(page.body.contains("S3 buckets"), "{}", page.body);
    assert!(page.body.contains("photos"));
    assert!(page.body.contains("/Buckets/photos"));
    assert!(page.body.contains("Every object · anonymous listing on"));
    assert!(page.body.contains("Tags: 1 (set through the S3 API)"));
    assert!(
        page.body
            .contains("Lifecycle: 1 rule (set through the S3 API)")
    );
    assert!(
        page.body
            .contains("Deletes objects written through S3, for good: cache/* after 30 days")
    );
    assert!(page.body.contains(
        "Website (set through the S3 API): <a href=\"https://photos.web.example.com/\">"
    ));
    assert!(page.body.contains(&key.access_key_id));
    assert!(page.body.contains("rclone"));
    assert!(!page.body.contains(secret.expose_secret()));
    let ids = web::element_ids(&page.body);
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(ids.len(), unique.len(), "duplicate ids in {ids:?}");

    // Every change needs the session's token.
    let refused = browser
        .post(
            &path(&format!("/users/alice/s3/buckets/{}/delete", photos.id)),
            &[],
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(s3::bucket(&f.state.db, "photos").await.unwrap().is_some());
    // A bucket of another account is not found under this one.
    let elsewhere = browser
        .post(
            &path(&format!("/users/root/s3/buckets/{}/delete", photos.id)),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(elsewhere.location(), path("/users/root"));
    assert!(s3::bucket(&f.state.db, "photos").await.unwrap().is_some());

    let private = browser
        .post(
            &path(&format!("/users/alice/s3/buckets/{}/private", photos.id)),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(
        private.location(),
        path("/users/alice?done=s3-bucket-private")
    );
    let stored = s3::bucket(&f.state.db, "photos").await.unwrap().unwrap();
    assert_eq!(
        (stored.anonymous, stored.anonymous_list),
        (Anonymous::Private, false)
    );

    let revoked = browser
        .post(
            &path(&format!("/users/alice/s3/keys/{}/delete", key.id)),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(revoked.location(), path("/users/alice?done=s3-key-revoked"));
    assert!(
        s3::list_keys(&f.state.db, f.alice)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        s3::signing_key(&f.state.db, &sealing, &key.access_key_id, db::unix_now())
            .await
            .unwrap()
            .is_none()
    );

    let removed = browser
        .post(
            &path(&format!("/users/alice/s3/buckets/{}/delete", photos.id)),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(
        removed.location(),
        path("/users/alice?done=s3-bucket-removed")
    );
    assert!(s3::bucket(&f.state.db, "photos").await.unwrap().is_none());
    assert!(
        f.state
            .dav
            .fs()
            .stat(identity, &RelPath::parse("Buckets/photos").unwrap())
            .await
            .is_ok(),
        "the folder stays"
    );
    let page = browser
        .get(&path("/users/alice?done=s3-bucket-removed"))
        .await;
    assert!(
        page.body
            .contains("The bucket was removed. Its folder and files stay.")
    );

    let records: Vec<(String, String)> =
        gono_server_core::audit::list(&f.state.db, Some(f.alice), None, 10)
            .await
            .unwrap()
            .into_iter()
            .rev()
            .map(|entry| (entry.kind, entry.actor))
            .collect();
    assert_eq!(
        records,
        [
            ("s3.bucket.anonymous", "admin"),
            ("s3.key.revoked", "admin"),
            ("s3.bucket.removed", "admin"),
        ]
        .map(|(kind, actor)| (kind.to_owned(), actor.to_owned()))
    );
}

#[tokio::test]
async fn the_page_of_an_account_shows_its_email_address() {
    use gono_server_core::email::{self, Bind, CodeFor, Key, NewCode};

    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in("root", ROOT_PASSWORD).await;
    let fact = |body: &str| {
        let start = body.find("<dt>Email</dt><dd>").expect("the email fact") + 18;
        body[start..start + body[start..].find("</dd>").unwrap()].to_owned()
    };
    let page = browser.get(&path("/users/alice")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(fact(&page.body), "None");

    let now = db::unix_now();
    let key = Key::from_bytes(&[1; 32]);
    let NewCode::Code(code) = email::send_code(
        &f.state.db,
        &key,
        f.alice,
        CodeFor::Bind,
        "alice@example.com",
        now,
    )
    .await
    .unwrap() else {
        panic!("no code");
    };
    let bound = email::bind(&f.state.db, &key, f.alice, &code.code, None, now)
        .await
        .unwrap();
    assert!(matches!(bound, Bind::Bound { .. }), "{bound:?}");
    let page = browser.get(&path("/users/alice")).await;
    assert_eq!(fact(&page.body), "alice@example.com");
}

#[tokio::test]
async fn the_page_of_an_account_lists_its_identities_and_unbinds_them() {
    use gono_server_core::wechat::{self, Bind, NewTicket, SignIn};
    use secrecy::ExposeSecret as _;

    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/users/alice")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(EN.a_identities_none), "{}", page.body);
    assert!(
        page.body.contains(&format!(
            "<dt>{}</dt><dd>{}</dd>",
            EN.web_password, EN.a_password_set
        )),
        "{}",
        page.body
    );

    // Bound on 2027-01-15, whether or not this server has `[wechat]` now.
    let at = 1_800_000_000;
    let NewTicket::Ticket(ticket) =
        wechat::create_ticket(&f.state.db, f.alice, "wxd930ea5d5a258f4f", at)
            .await
            .unwrap()
    else {
        panic!("bound");
    };
    let SignIn::Unbound { token, .. } =
        wechat::sign_in(&f.state.db, "wxd930ea5d5a258f4f", "oAlice", None, at)
            .await
            .unwrap()
    else {
        panic!("bound");
    };
    let bound = wechat::bind(
        &f.state.db,
        "wxd930ea5d5a258f4f",
        token.expose_secret(),
        ticket.ticket.expose_secret(),
        None,
        at,
    )
    .await
    .unwrap();
    assert!(matches!(bound, Bind::Bound { .. }), "{bound:?}");
    let page = browser.get(&path("/users/alice")).await;
    assert!(
        page.body
            .contains("<b>WeChat</b><span class=\"mono\">wxd930ea5d5a258f4f</span>"),
        "{}",
        page.body
    );
    let date = super::pages::date(at);
    assert!(
        page.body.contains(&format!("Bound {date}, last used ")),
        "{}",
        page.body
    );
    assert!(!page.body.contains("oAlice"), "the openid is not shown");
    let identity = gono_server_core::identities::list(&f.state.db, f.alice)
        .await
        .unwrap()
        .remove(0);
    let unbind = path(&format!("/users/alice/identities/{}/unbind", identity.id));
    assert!(
        page.body.contains(&format!("action=\"{unbind}\"")),
        "{}",
        page.body
    );

    // The last way in of an account without a password stays.
    sqlx::query("UPDATE users SET password_hash = NULL WHERE id = ?")
        .bind(f.alice)
        .execute(&f.state.db)
        .await
        .unwrap();
    let page = browser.get(&path("/users/alice")).await;
    assert!(page.body.contains(EN.a_password_none), "{}", page.body);
    let refused = browser.post(&unbind, &[("csrf", &csrf)]).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    let escaped = EN.a_err_last_sign_in.replace('\'', "&#39;");
    assert!(refused.body.contains(&escaped), "{}", refused.body);

    // With a password it goes, and the audit log says who did it.
    let set = browser
        .post(
            &path("/users/alice/password"),
            &[
                ("csrf", &csrf),
                ("password", "a new password"),
                ("password_repeat", "a new password"),
            ],
        )
        .await;
    assert_eq!(set.status, StatusCode::SEE_OTHER);
    let unbound = browser.post(&unbind, &[("csrf", &csrf)]).await;
    assert_eq!(unbound.status, StatusCode::SEE_OTHER);
    assert_eq!(
        unbound.location(),
        format!("{}?done=unbound", path("/users/alice"))
    );
    let location = unbound.location().to_owned();
    let page = browser.get(&location).await;
    assert!(page.body.contains(EN.a_notice_unbound), "{}", page.body);
    assert!(page.body.contains(EN.a_identities_none), "{}", page.body);
    let entries = gono_server_core::audit::list(&f.state.db, Some(f.alice), None, 10)
        .await
        .unwrap();
    let kinds: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| (entry.kind.as_str(), entry.actor.as_str()))
        .collect();
    assert_eq!(
        kinds[..3],
        [
            ("identity.unbound", "admin"),
            ("password.set", "admin"),
            ("identity.bound", "user")
        ]
    );
    assert!(
        entries[0].details.contains("\"how\":\"admin\""),
        "{}",
        entries[0].details
    );
}

#[tokio::test]
async fn the_admin_ui_takes_third_party_sign_ins_of_admins_only() {
    use crate::oauth::{
        OAuth,
        mock::{Mock, Person},
    };
    use gono_server_core::identities::{self, Claims, GOOGLE_REALM, Provider};

    let mut f = fixture().await;
    let mock = Mock::start().await;
    f.state.oauth = Some(Arc::new(
        OAuth::new(&f.state.base_url, Some(mock.google()), None).unwrap(),
    ));
    for (user, subject) in [(f.root, "1"), (f.alice, "2")] {
        let claims = Claims {
            provider: Provider::Google,
            realm: GOOGLE_REALM.to_owned(),
            subject: subject.to_owned(),
            unionid: None,
            label: format!("{subject}@gmail.com"),
            email: None,
            email_verified: false,
            name: None,
        };
        identities::bind(
            &f.state.db,
            user,
            &claims,
            identities::How::Cli,
            gono_server_core::audit::Actor::Cli,
            None,
            db::unix_now(),
        )
        .await
        .unwrap();
    }
    let sign_in = |subject: &'static str| {
        let state = f.state.clone();
        let mock = &mock;
        async move {
            let mut browser = Browser::new(&state);
            let form = browser.get(&path("/login")).await;
            assert!(
                form.body.contains("action=\"/login/oauth/google\""),
                "{}",
                form.body
            );
            assert!(
                form.body.contains("name=\"next\" value=\"/manage/\""),
                "{}",
                form.body
            );
            let started = browser
                .post(
                    "/login/oauth/google",
                    &[
                        ("csrf", &form.csrf()),
                        ("purpose", "sign_in"),
                        ("next", "/manage/"),
                    ],
                )
                .await;
            assert_eq!(started.status, StatusCode::SEE_OTHER, "{}", started.body);
            let person = Person::new(subject, &format!("{subject}@gmail.com"));
            let callback = browser
                .get(&mock.approve(started.location(), &person))
                .await;
            let overview = browser.get(&path("/")).await;
            (callback, overview)
        }
    };
    // alice is no admin: refused, and no session.
    let (callback, overview) = sign_in("2").await;
    assert_eq!(callback.status, StatusCode::FORBIDDEN);
    assert!(
        callback.body.contains(EN.a_not_admin_error),
        "{}",
        callback.body
    );
    assert_eq!(overview.location(), path("/login"));
    // root is.
    let (callback, overview) = sign_in("1").await;
    assert_eq!(callback.status, StatusCode::SEE_OTHER);
    assert_eq!(callback.location(), path("/"));
    assert_eq!(overview.status, StatusCode::OK);
}

#[tokio::test]
async fn self_service_accounts_are_marked_filtered_and_their_deletion_undone() {
    use gono_server_core::{
        identities::Claims,
        users::{SignedUp, sign_up},
    };
    let f = fixture().await;
    let SignedUp::Created(user, _) = sign_up(
        &f.state.db,
        &Claims::wechat("wxd930ea5d5a258f4f", "oNew", None),
        &Username::new("wxnewcomer").unwrap(),
        "新用户",
        None,
        None,
        db::unix_now(),
        |_| Ok(()),
    )
    .await
    .unwrap() else {
        panic!("not created");
    };
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let all = browser.get(&path("/users")).await;
    assert!(all.body.contains("Self-service: WeChat"), "{}", all.body);
    assert!(all.body.contains("alice"), "{}", all.body);
    let filtered = browser.get(&path("/users?filter=self-service")).await;
    assert!(filtered.body.contains("wxnewcomer"), "{}", filtered.body);
    assert!(
        !filtered.body.contains("<span class=\"mono\">alice</span>"),
        "{}",
        filtered.body
    );
    let page = browser.get(&path("/users/wxnewcomer")).await;
    assert!(
        page.body
            .contains("<dt>Created</dt><dd>Self-service: WeChat</dd>"),
        "{}",
        page.body
    );
    let alice = browser.get(&path("/users/alice")).await;
    assert!(
        alice.body.contains("<dt>Created</dt><dd>Admin UI</dd>"),
        "{}",
        alice.body
    );

    users::request_deletion(
        &f.state.db,
        user.id,
        gono_server_core::audit::Actor::User,
        None,
        db::unix_now(),
    )
    .await
    .unwrap();
    let page = browser.get(&path("/users/wxnewcomer")).await;
    assert!(
        page.body
            .contains(&path("/users/wxnewcomer/deletion/cancel")),
        "{}",
        page.body
    );
    assert!(page.body.contains(EN.a_delete_now), "{}", page.body);
    let undone = browser
        .post(
            &path("/users/wxnewcomer/deletion/cancel"),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(
        undone.location(),
        format!("{}?done=restored", path("/users/wxnewcomer"))
    );
    let back = users::by_id(&f.state.db, user.id).await.unwrap().unwrap();
    assert!(back.enabled && back.deleting_at.is_none());
}

/// Turns on the account service without the relay, and licences, as `serve` does with
/// `[connect]` and `[licence]`: the products of the user page and the codes tab.
async fn offer_products(f: &mut Fixture) {
    use gono_server_core::{entitlements::LicenceSettings, licence::LicenceKey};

    let connect = gono_server_connect::Connect::new(
        f.state.db.clone(),
        gono_server_connect::ConnectConfig {
            base_url: f.state.base_url.as_ref().clone(),
            relay_url: None,
            require_two_factor: false,
            products: Arc::new(gono_server_core::products::testing()),
        },
    )
    .await
    .unwrap();
    f.state.connect = Some(connect);
    f.state.licences = Some(Arc::new(crate::account_api::Licences {
        key: LicenceKey::from_seed("test-1", &[42; 32]),
        settings: LicenceSettings {
            issuer: f.state.base_url.to_string(),
            lifetime: 30 * 86_400,
            renew_after: 7 * 86_400,
            grace: 0,
        },
    }));
}

fn assert_unique_ids(page: &str, body: &str) {
    let ids = web::element_ids(body);
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(ids.len(), unique.len(), "{page}: duplicate ids in {ids:?}");
}

#[tokio::test]
async fn admins_grant_plans_and_set_seats_while_the_server_issues_licences() {
    use gono_server_core::{audit, entitlements};

    let mut f = fixture().await;
    let grant = path("/users/alice/entitlements/example-app/grant");
    let seats = path("/users/alice/entitlements/example-app/seats");

    // Without licences: no products on the user page, no codes tab, and the forms are 404.
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/users/alice")).await;
    assert!(!page.body.contains("/entitlements/"), "{}", page.body);
    assert!(!page.body.contains(&format!("href=\"{PREFIX}/codes\"")));
    let refused = browser
        .post(&grant, &[("csrf", &csrf), ("plan", "year")])
        .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);

    offer_products(&mut f).await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/users/alice")).await;
    assert_unique_ids("/users/alice", &page.body);
    assert!(page.body.contains(&format!("href=\"{PREFIX}/codes\"")));
    assert!(page.body.contains("Example App"), "{}", page.body);
    assert!(
        page.body.contains("No subscription · 0 of 5 devices"),
        "{}",
        page.body
    );
    assert!(page.body.contains("No grants yet."), "{}", page.body);
    assert!(page.body.contains(&grant), "{}", page.body);
    // No seats to set without a subscription.
    assert!(!page.body.contains(&seats), "{}", page.body);

    // Refused: a forged form, no plan, a remote product, seats without a subscription.
    let forged = browser
        .post(&grant, &[("csrf", "forged"), ("plan", "year")])
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    let no_plan = browser
        .post(&grant, &[("csrf", &csrf), ("plan", "week")])
        .await;
    assert_eq!(no_plan.status, StatusCode::BAD_REQUEST);
    assert!(no_plan.body.contains("Choose a plan"), "{}", no_plan.body);
    let remote = browser
        .post(
            &path("/users/alice/entitlements/example-remote/grant"),
            &[("csrf", &csrf), ("plan", "year")],
        )
        .await;
    assert_eq!(remote.status, StatusCode::NOT_FOUND);
    let early = browser
        .post(&seats, &[("csrf", &csrf), ("seats", "2")])
        .await;
    assert_eq!(early.status, StatusCode::CONFLICT);
    assert!(early.body.contains("grant a plan first"), "{}", early.body);
    assert!(
        entitlements::get(
            &f.state.db,
            &f.state.products,
            f.alice,
            "example-app",
            db::unix_now()
        )
        .await
        .unwrap()
        .is_none()
    );

    // A year, then two seats.
    let granted = browser
        .post(&grant, &[("csrf", &csrf), ("plan", "year")])
        .await;
    assert_eq!(granted.location(), path("/users/alice?done=granted"));
    let page = browser.get(granted.location()).await;
    assert!(page.body.contains("The plan was granted."), "{}", page.body);
    assert!(page.body.contains("Yearly, paid until"), "{}", page.body);
    assert!(page.body.contains("Granted "), "{}", page.body);
    assert!(page.body.contains(&seats), "{}", page.body);
    let entitlement = entitlements::get(
        &f.state.db,
        &f.state.products,
        f.alice,
        "example-app",
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(entitlement.plan, "year");
    let records = audit::list(&f.state.db, Some(f.alice), None, 10)
        .await
        .unwrap();
    let record = records
        .iter()
        .find(|record| record.kind == "entitlement.granted")
        .unwrap();
    assert_eq!(record.actor, "admin");
    assert_eq!(record.client_ip.as_deref(), Some("192.0.2.7"));

    for wrong in ["0", "51", "two"] {
        let refused = browser
            .post(&seats, &[("csrf", &csrf), ("seats", wrong)])
            .await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{wrong}");
        assert!(refused.body.contains("from 1 to 50"), "{}", refused.body);
    }
    let changed = browser
        .post(&seats, &[("csrf", &csrf), ("seats", "2")])
        .await;
    assert_eq!(changed.location(), path("/users/alice?done=seats"));
    let page = browser.get(changed.location()).await;
    assert!(
        page.body.contains("The seats were changed."),
        "{}",
        page.body
    );
    assert!(page.body.contains("0 of 2 devices"), "{}", page.body);
    assert_unique_ids("/users/alice", &page.body);
}

#[tokio::test]
async fn admins_look_codes_up_and_disable_their_batches() {
    use gono_server_core::{
        audit::Actor,
        codes::{self, Code, NewBatch, Redeemed},
    };

    let mut f = fixture().await;
    offer_products(&mut f).await;
    let (_, made) = codes::create(
        &f.state.db,
        &f.state.products,
        &NewBatch {
            name: "launch",
            product: "example-app",
            plan: "month",
            size: 3,
            actor: Actor::Cli,
        },
        db::unix_now(),
    )
    .await
    .unwrap();
    let redeemed = codes::redeem(
        &f.state.db,
        &f.state.products,
        f.alice,
        &made[0],
        Actor::User,
        None,
        db::unix_now(),
    )
    .await
    .unwrap();
    assert!(matches!(redeemed, Redeemed::Granted { .. }), "{redeemed:?}");

    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/codes")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("issues no licences"), "{}", page.body);
    assert!(page.body.contains("launch"), "{}", page.body);
    assert!(page.body.contains("Example App · Monthly"), "{}", page.body);
    assert!(page.body.contains("1 of 3"), "{}", page.body);
    assert!(page.body.contains("Active"), "{}", page.body);
    // The grant names its batch on the user page.
    let user = browser.get(&path("/users/alice")).await;
    assert!(user.body.contains("Code of batch launch"), "{}", user.body);

    // Looking up: redeemed (typed loosely), not redeemed, unknown, not a code.
    let look_up = path("/codes/look-up");
    let typed = made[0].as_str().to_ascii_lowercase();
    let found = browser
        .post(&look_up, &[("csrf", &csrf), ("code", &typed)])
        .await;
    assert_eq!(found.status, StatusCode::OK);
    assert!(found.body.contains(&made[0].grouped()), "{}", found.body);
    assert!(found.body.contains("Redeemed 20"), "{}", found.body);
    assert!(
        found
            .body
            .contains(&format!("href=\"{PREFIX}/users/alice\"")),
        "{}",
        found.body
    );
    assert_unique_ids("/codes/look-up", &found.body);
    let unused = browser
        .post(&look_up, &[("csrf", &csrf), ("code", &made[1].grouped())])
        .await;
    assert!(unused.body.contains("Not redeemed"), "{}", unused.body);
    let unknown = browser
        .post(
            &look_up,
            &[("csrf", &csrf), ("code", &Code::generate().grouped())],
        )
        .await;
    assert!(
        unknown.body.contains("No batch has this code."),
        "{}",
        unknown.body
    );
    let malformed = browser
        .post(&look_up, &[("csrf", &csrf), ("code", "nope")])
        .await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
    assert!(
        malformed.body.contains("That is not a code"),
        "{}",
        malformed.body
    );
    let forged = browser
        .post(&look_up, &[("csrf", "forged"), ("code", &typed)])
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);

    // Disabled, its unused codes are refused; enabled again, they are not.
    let disabled = browser
        .post(&path("/codes/launch/disable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(disabled.location(), path("/codes?done=disabled"));
    let page = browser.get(disabled.location()).await;
    assert!(page.body.contains("The batch is disabled"), "{}", page.body);
    assert!(page.body.contains("/codes/launch/enable"), "{}", page.body);
    let refused = codes::redeem(
        &f.state.db,
        &f.state.products,
        f.alice,
        &made[1],
        Actor::User,
        None,
        db::unix_now(),
    )
    .await
    .unwrap();
    assert_eq!(refused, Redeemed::Disabled);
    let missing = browser
        .post(&path("/codes/nothing/disable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(
        missing.body.contains("There is no such batch."),
        "{}",
        missing.body
    );
    let enabled = browser
        .post(&path("/codes/launch/enable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(enabled.location(), path("/codes?done=enabled"));
    assert!(
        codes::find(&f.state.db, "launch")
            .await
            .unwrap()
            .unwrap()
            .disabled_at
            .is_none()
    );
}

/// `example-app` in two tiers on sale in CNY, with a coupon in the configuration.
const SELLING: &str = r#"
[products.example-app]
name = "Example App"
class = "licence-only"

[products.example-app.tiers.basic]
rank = 1

[products.example-app.tiers.pro]
rank = 2

[products.example-app.plans.month]
tier = "basic"
months = 1
name = "Monthly"

[products.example-app.plans.pro-month]
tier = "pro"
months = 1
name = "Pro monthly"

[products.example-app.sale.prices.CNY]
month = "10"
pro-month = "30"

[products.example-app.coupons.spring]
percent_off = 20
"#;

/// A paid order of alice.
async fn paid_order(f: &Fixture, kind: gono_server_core::orders::Kind, plan: &str) -> i64 {
    use gono_server_core::orders::{self, Fulfilment, NewOrder};

    let now = db::unix_now();
    let order = orders::create(
        &f.state.db,
        &f.state.products,
        &NewOrder {
            user_id: f.alice,
            product: "example-app",
            kind,
            plan,
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: "example-pay",
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    let paid = orders::fulfil(
        &f.state.db,
        &f.state.products,
        order.id,
        &format!("tx-{}", order.id),
        None,
        now,
    )
    .await
    .unwrap();
    assert!(matches!(paid, Fulfilment::Paid { .. }), "{paid:?}");
    order.id
}

#[tokio::test]
async fn admins_list_orders_and_record_refunds() {
    use gono_server_core::{entitlements, orders::Kind};

    let mut f = fixture().await;
    offer_products(&mut f).await;
    // Nothing on sale: no sales tab.
    let mut browser = Browser::new(&f.state);
    browser.root().await;
    let page = browser.get(&path("/")).await;
    assert!(!page.body.contains(&format!("href=\"{PREFIX}/orders\"")));

    f.state.products = Arc::new(gono_server_core::products::Products::from_toml(SELLING).unwrap());
    let month = paid_order(&f, Kind::Plan, "month").await;
    let upgrade = paid_order(&f, Kind::Upgrade, "pro-month").await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/orders")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_unique_ids("/orders", &page.body);
    for shown in [
        format!("href=\"{PREFIX}/orders\" aria-current=\"page\""),
        format!("href=\"{PREFIX}/orders/{month}\""),
        format!("href=\"{PREFIX}/users/alice\""),
        "Example App · Monthly".to_owned(),
        "Example App · Upgrade to Pro monthly".to_owned(),
        "¥10.00".to_owned(),
    ] {
        assert!(
            page.body.contains(&shown),
            "{shown} is missing: {}",
            page.body
        );
    }
    let refunded = browser.get(&path("/orders?status=refunded")).await;
    assert!(refunded.body.contains("No orders."), "{}", refunded.body);

    // The month's time was taken over by the upgrade: refund the upgrade first.
    let order = path(&format!("/orders/{month}"));
    let refund = path(&format!("/orders/{month}/refund"));
    let page = browser.get(&order).await;
    assert_unique_ids("/orders/<id>", &page.body);
    assert!(page.body.contains("Record a refund"), "{}", page.body);
    let refused = browser
        .post(
            &refund,
            &[("csrf", &csrf), ("effect", "full"), ("reason", "asked")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert!(
        refused
            .body
            .contains(&format!("Order #{upgrade} upgraded the time of this one")),
        "{}",
        refused.body
    );
    // Wrong forms.
    for (fields, error) in [
        (vec![("effect", "full"), ("reason", "")], "Give a reason"),
        (
            vec![("effect", "all"), ("reason", "asked")],
            "Choose what happens",
        ),
        (
            vec![("effect", "keep"), ("reason", "asked"), ("amount", "99.00")],
            "The amount must be more than 0",
        ),
    ] {
        let mut form = vec![("csrf", csrf.as_str())];
        form.extend(fields);
        let wrong = browser.post(&refund, &form).await;
        assert!(wrong.status.is_client_error(), "{}", wrong.status);
        assert!(
            wrong.body.contains(error),
            "{error} is missing: {}",
            wrong.body
        );
    }

    // Paid through a channel this server does not run: only recorded, when the box says so.
    let page = browser.get(&path(&format!("/orders/{upgrade}"))).await;
    assert!(page.body.contains("name=\"record_only\""), "{}", page.body);
    let no_channel = browser
        .post(
            &path(&format!("/orders/{upgrade}/refund")),
            &[
                ("csrf", &csrf),
                ("effect", "full"),
                ("reason", "changed their mind"),
            ],
        )
        .await;
    assert!(no_channel.status.is_client_error(), "{}", no_channel.status);
    assert!(
        no_channel
            .body
            .contains("The order was paid through example-pay, which this server does not run now"),
        "{}",
        no_channel.body
    );

    // Refunding the upgrade in full gives the basic month back.
    let up = browser
        .post(
            &path(&format!("/orders/{upgrade}/refund")),
            &[
                ("csrf", &csrf),
                ("effect", "full"),
                ("reason", "changed their mind"),
                ("record_only", "1"),
            ],
        )
        .await;
    assert_eq!(up.status, StatusCode::SEE_OTHER, "{}", up.body);
    assert_eq!(
        up.location(),
        path(&format!("/orders/{upgrade}?done=refunded"))
    );
    let page = browser.get(up.location()).await;
    for shown in [
        "The refund is recorded.",
        "Refunded in full, the time taken back",
        "changed their mind",
        "admin",
    ] {
        assert!(
            page.body.contains(shown),
            "{shown} is missing: {}",
            page.body
        );
    }
    assert!(!page.body.contains("Record a refund"), "{}", page.body);
    let now = db::unix_now();
    let entitlement =
        entitlements::get(&f.state.db, &f.state.products, f.alice, "example-app", now)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(entitlement.tier, "basic");

    // Part of the month back, the time kept.
    let kept = browser
        .post(
            &refund,
            &[
                ("csrf", &csrf),
                ("effect", "keep"),
                ("amount", "2.50"),
                ("reason", "goodwill"),
                ("record_only", "1"),
            ],
        )
        .await;
    assert_eq!(kept.status, StatusCode::SEE_OTHER, "{}", kept.body);
    let page = browser.get(&order).await;
    assert!(page.body.contains("¥2.50"), "{}", page.body);
    assert!(
        page.body.contains("Money given back, the time kept"),
        "{}",
        page.body
    );
    assert!(page.body.contains("placeholder=\"¥7.50\""), "{}", page.body);
    assert_eq!(
        browser.get(&path("/orders/999999")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn admins_make_disable_and_list_coupons() {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    f.state.products = Arc::new(gono_server_core::products::Products::from_toml(SELLING).unwrap());
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/coupons")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_unique_ids("/coupons", &page.body);
    for shown in ["spring", "20% off", "No batches yet."] {
        assert!(
            page.body.contains(shown),
            "{shown} is missing: {}",
            page.body
        );
    }

    let made = browser
        .post(
            &path("/coupons"),
            &[
                ("csrf", &csrf),
                ("product", "example-app"),
                ("batch", "spring-mail"),
                ("count", "3"),
                ("off", "5.00"),
                ("currency", "cny"),
                ("plans", "pro-month"),
                ("uses", "1"),
                ("per_account", "1"),
                ("ends", "2099-01-01T00:00:00+08:00"),
            ],
        )
        .await;
    assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.body);
    assert_eq!(made.location(), path("/coupons/spring-mail?done=created"));
    let page = browser.get(made.location()).await;
    assert_unique_ids("/coupons/<batch>", &page.body);
    let codes = gono_server_core::coupons::codes_of(&f.state.db, "spring-mail")
        .await
        .unwrap();
    assert_eq!(codes.len(), 3);
    for shown in [
        "Made 3 coupons.".to_owned(),
        gono_server_core::coupons::grouped(&codes[0].0),
        "¥5.00 off · pro-month · CNY".to_owned(),
        "Uses: 0 · coupons: 3".to_owned(),
    ] {
        assert!(
            page.body.contains(&shown),
            "{shown} is missing: {}",
            page.body
        );
    }

    // Wrong forms say why.
    for (off, ends, error) in [
        ("five", "", "Write the discount"),
        ("20%", "2099-01-01", "Write the end as a date"),
        (
            "200%",
            "",
            "The batch was not made: a percentage is 1 to 100.",
        ),
    ] {
        let wrong = browser
            .post(
                &path("/coupons"),
                &[
                    ("csrf", &csrf),
                    ("product", "example-app"),
                    ("batch", "other"),
                    ("count", "1"),
                    ("off", off),
                    ("ends", ends),
                ],
            )
            .await;
        assert_eq!(wrong.status, StatusCode::BAD_REQUEST);
        assert!(
            wrong.body.contains(error),
            "{error} is missing: {}",
            wrong.body
        );
    }

    let disabled = browser
        .post(&path("/coupons/spring-mail/disable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(disabled.location(), path("/coupons?done=disabled"));
    let page = browser.get(disabled.location()).await;
    assert!(
        page.body.contains("/coupons/spring-mail/enable"),
        "{}",
        page.body
    );
    let enabled = browser
        .post(&path("/coupons/spring-mail/enable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(enabled.location(), path("/coupons?done=enabled"));
    let missing = browser
        .post(&path("/coupons/nothing/disable"), &[("csrf", &csrf)])
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

/// An active mandate of `user_id` for the monthly plan at ¥10.00 of a channel no plugin serves.
async fn active_mandate(f: &Fixture, user_id: i64) -> gono_server_core::mandates::Mandate {
    use gono_server_core::mandates::{self, NewMandate, Pays, Signed};

    let now = db::unix_now();
    let mandate = mandates::create(
        &f.state.db,
        &NewMandate {
            user_id,
            product: "example-app",
            plan: "month",
            currency: "CNY",
            price: 1000,
            channel: "gone-pay",
            method: None,
            trial: None,
            pays: Pays::Plan,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    let reference = format!("C-{}", mandate.number);
    match mandates::signed(&f.state.db, mandate.id, &reference, now)
        .await
        .unwrap()
    {
        Signed::Active(mandate) => mandate,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn admins_see_and_cancel_the_auto_renewals_of_an_account() {
    use gono_server_core::{
        audit,
        mandates::{self, EndReason, State},
    };

    let mut f = fixture().await;
    offer_products(&mut f).await;
    f.state.products = Arc::new(gono_server_core::products::Products::from_toml(SELLING).unwrap());
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    // No mandates: no panel.
    let page = browser.get(&path("/users/alice")).await;
    assert!(!page.body.contains("id=\"mandates\""), "{}", page.body);

    let mandate = active_mandate(&f, f.alice).await;
    let roots = active_mandate(&f, f.root).await;
    let cancel = path(&format!("/users/alice/mandates/{}/cancel", mandate.id));
    let page = browser.get(&path("/users/alice")).await;
    assert_unique_ids("/users/alice", &page.body);
    for shown in [
        "id=\"mandates\"".to_owned(),
        mandate.number.clone(),
        "Example App · Monthly".to_owned(),
        "gone-pay".to_owned(),
        "¥10.00".to_owned(),
        "Active".to_owned(),
        "Next charge around ".to_owned(),
        "Signed ".to_owned(),
        cancel.clone(),
    ] {
        assert!(
            page.body.contains(&shown),
            "{shown} is missing: {}",
            page.body
        );
    }
    // Only alice's own.
    assert!(!page.body.contains(&roots.number), "{}", page.body);

    // Refused: a forged form, another account's mandate, one that does not exist.
    let forged = browser.post(&cancel, &[("csrf", "forged")]).await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    for wrong in [roots.id, mandate.id + 1000] {
        let refused = browser
            .post(
                &path(&format!("/users/alice/mandates/{wrong}/cancel")),
                &[("csrf", &csrf)],
            )
            .await;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{wrong}");
        assert!(
            refused.body.contains("over or is not the account"),
            "{}",
            refused.body
        );
    }
    let live = mandates::get(&f.state.db, roots.id).await.unwrap().unwrap();
    assert_eq!(live.state, State::Active);

    // Cancelled: its channel is gone, so it is asked again later.
    let cancelled = browser.post(&cancel, &[("csrf", &csrf)]).await;
    assert_eq!(
        cancelled.location(),
        path("/users/alice?done=mandate-later#mandates")
    );
    let ended = mandates::get(&f.state.db, mandate.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.end_reason, Some(EndReason::Admin));
    assert!(ended.cancel_at.is_some());
    let records = audit::list(&f.state.db, Some(f.alice), None, 10)
        .await
        .unwrap();
    let record = records
        .iter()
        .find(|record| record.kind == "mandate.cancelled")
        .unwrap();
    assert_eq!(record.actor, "admin");
    assert_eq!(record.client_ip.as_deref(), Some("192.0.2.7"));

    let page = browser.get(cancelled.location()).await;
    for shown in [
        "The payment channel did not confirm yet",
        "Cancelled",
        "cancelled by an admin",
        "The payment channel is asked again to cancel it.",
    ] {
        assert!(
            page.body.contains(shown),
            "{shown} is missing: {}",
            page.body
        );
    }
    assert!(!page.body.contains(&cancel), "{}", page.body);
    assert_unique_ids("/users/alice", &page.body);

    // Once over, it cannot be cancelled again.
    let again = browser.post(&cancel, &[("csrf", &csrf)]).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_delete_page_says_what_deleting_ends() {
    use gono_server_core::orders::Kind;

    let mut f = fixture().await;
    offer_products(&mut f).await;
    f.state.products = Arc::new(gono_server_core::products::Products::from_toml(SELLING).unwrap());
    paid_order(&f, Kind::Plan, "month").await;
    let mut browser = Browser::new(&f.state);
    browser.root().await;
    let page = browser.get(&path("/users/alice/delete")).await;
    for shown in [
        "Example App: the time paid until",
        "ends with the account, without a refund.",
        "Its orders (1) are kept for the books, without the account, for 10 years, then deleted.",
    ] {
        assert!(
            page.body.contains(shown),
            "{shown} is missing: {}",
            page.body
        );
    }
}

#[tokio::test]
async fn the_plugins_page_shows_the_queue_and_admins_retry_or_drop_events() {
    use gono_server_core::{
        audit::Actor,
        entitlements::{self, NewGrant, Source},
        events,
    };
    use gono_server_plugins::{Inspection, Set, World};

    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    // No plugins: no tab.
    let overview = browser.get(&path("/")).await;
    assert!(
        !overview.body.contains(&path("/plugins")),
        "{}",
        overview.body
    );

    let mut set = Set::default();
    set.inspections.insert(
        (World::Payment, "example-pay".into()),
        Inspection {
            sha256: "ab".repeat(32),
            size: 1234,
            world: World::Payment,
            version: "1.0.0".into(),
            exports: Vec::new(),
            imports: Vec::new(),
            trapping_imports: Vec::new(),
        },
    );
    f.state.plugins.replace(set);

    // Two events of alice; the first one tried in vain for a week.
    let now = db::unix_now();
    events::set_listeners(&f.state.db, &["example-app".to_owned()], now)
        .await
        .unwrap();
    let (product, plan) = f.state.products.plan("example-app", "month").unwrap();
    for _ in 0..2 {
        entitlements::grant(
            &f.state.db,
            &f.state.products,
            f.alice,
            &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
            now,
        )
        .await
        .unwrap();
    }
    let queued = events::list(&f.state.db, false, 10).await.unwrap();
    let (first, second) = (queued[0].id, queued[1].id);
    let mut at = now;
    while !events::failed(&f.state.db, first, "the webhook answered <503>", at)
        .await
        .unwrap()
    {
        at = events::get(&f.state.db, first)
            .await
            .unwrap()
            .unwrap()
            .next_at;
    }

    let page = browser.get(&path("/plugins")).await;
    assert_eq!(page.status, StatusCode::OK);
    for shown in [
        "example-pay",
        &"ab".repeat(32),
        "Dead letters",
        "entitlement.granted",
        "Example App (example-app)",
        ">alice</a>",
        "the webhook answered &#60;503&#62;",
        &path(&format!("/plugins/events/{first}/retry")),
        &path(&format!("/plugins/events/{second}/discard")),
    ] {
        assert!(
            page.body.contains(shown),
            "{shown} is missing: {}",
            page.body
        );
    }

    // Tried again: pending, with a notice, and in the audit log of alice.
    let retried = browser
        .post(
            &path(&format!("/plugins/events/{first}/retry")),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(retried.status, StatusCode::SEE_OTHER, "{}", retried.body);
    assert_eq!(retried.location(), path("/plugins?done=retried"));
    assert!(!events::get(&f.state.db, first).await.unwrap().unwrap().dead);
    let notice = browser.get(retried.location()).await;
    assert!(
        notice
            .body
            .contains("The event goes out again within seconds.")
    );
    let audit = gono_server_core::audit::list(&f.state.db, Some(f.alice), None, 100)
        .await
        .unwrap();
    assert!(
        audit
            .iter()
            .any(|entry| entry.kind == "plugin_event.retried")
    );

    // Dropped; then there is no such event.
    let dropped = browser
        .post(
            &path(&format!("/plugins/events/{second}/discard")),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(dropped.location(), path("/plugins?done=discarded"));
    assert_eq!(events::get(&f.state.db, second).await.unwrap(), None);
    let missing = browser
        .post(
            &path(&format!("/plugins/events/{second}/retry")),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(missing.body.contains("There is no such event."));
    // Without the session's token: refused.
    let forged = browser
        .post(
            &path(&format!("/plugins/events/{first}/discard")),
            &[("csrf", "nope")],
        )
        .await;
    assert_ne!(forged.status, StatusCode::SEE_OTHER);
    assert!(events::get(&f.state.db, first).await.unwrap().is_some());
}

#[tokio::test]
async fn admins_set_quotas_and_list_the_accounts_over_them() {
    use gono_server_core::quota;

    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let page = browser.get(&path("/users/alice")).await;
    assert!(page.body.contains(r#"id="quota""#), "{}", page.body);
    assert!(page.body.contains("No limit"), "{}", page.body);

    let refused = browser
        .post(
            &path("/users/alice/quota"),
            &[("csrf", &csrf), ("quota", "lots")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused.body.contains("The quota must be a size"),
        "{}",
        refused.body
    );

    let saved = browser
        .post(
            &path("/users/alice/quota"),
            &[("csrf", &csrf), ("quota", "2 GiB")],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER);
    assert_eq!(saved.header("location"), path("/users/alice?done=quota"));
    let status = f
        .state
        .dav
        .fs()
        .quotas()
        .unwrap()
        .status(f.alice, db::unix_now())
        .await
        .unwrap();
    assert_eq!(status.own, Some(2 << 30));
    let page = browser.get(&path("/users/alice?done=quota")).await;
    assert!(page.body.contains("The quota was saved."), "{}", page.body);
    assert!(page.body.contains(r#"value="2 GiB""#), "{}", page.body);
    assert!(page.body.contains("of its own"), "{}", page.body);
    let audited: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE user_id = ? AND kind = 'quota.set'",
    )
    .bind(f.alice)
    .fetch_one(&f.state.db)
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // Over a quota of 1 byte, alice is listed with the end of her grace period.
    let pool = &f.state.db;
    // The row exists since the quota was set.
    sqlx::query("UPDATE storage_usage SET file_bytes = 5 WHERE user_id = ?")
        .bind(f.alice)
        .execute(pool)
        .await
        .unwrap();
    browser
        .post(
            &path("/users/alice/quota"),
            &[("csrf", &csrf), ("quota", "1 B")],
        )
        .await;
    let quotas = f.state.dav.fs().quotas().unwrap();
    assert_eq!(
        quota::review(quotas, db::unix_now(), 10)
            .await
            .unwrap()
            .started,
        1
    );
    let list = browser.get(&path("/users?filter=over-quota")).await;
    assert!(
        list.body.contains("Over quota: grace until"),
        "{}",
        list.body
    );
    assert!(
        list.body.contains(r#"<span class="mono">alice</span>"#),
        "{}",
        list.body
    );
    assert!(
        !list.body.contains(r#"<span class="mono">root</span>"#),
        "{}",
        list.body
    );
    let page = browser.get(&path("/users/alice")).await;
    assert!(
        page.body
            .contains("Read-only: it stores more than its quota."),
        "{}",
        page.body
    );
    assert!(page.body.contains("Its grace period ends"), "{}", page.body);

    // An empty field takes the quota away.
    browser
        .post(
            &path("/users/alice/quota"),
            &[("csrf", &csrf), ("quota", "")],
        )
        .await;
    let status = quotas.status(f.alice, db::unix_now()).await.unwrap();
    assert_eq!((status.own, status.limit.bytes), (None, None));
}

#[tokio::test]
async fn admins_set_the_currency_credits_and_postpaid_terms_of_an_account() {
    use gono_server_core::credits;

    let mut f = fixture().await;
    let mut browser = Browser::new(&f.state);
    browser.root().await;
    // No panel while the server meters nothing.
    let page = browser.get(&path("/users/alice")).await;
    assert!(!page.body.contains(r#"id="billing""#), "{}", page.body);

    f.state.products = Arc::new(
        gono_server_core::products::Products::from_toml(&format!(
            "{}
[products.example-app.meters.relay_bytes]
unit = \"1 GB\"
prices.CNY = \"0.80\"
",
            SELLING.replace(
                "class = \"licence-only\"\n",
                "class = \"licence-only\"\nservices = [\"relay\"]\n",
            )
        ))
        .unwrap(),
    );
    let mut browser = Browser::new(&f.state);
    let csrf_now = browser.root().await;
    let page = browser.get(&path("/users/alice")).await;
    for shown in [
        r#"id="billing""#,
        "No billing account yet",
        r#"<option value="CNY" selected>CNY</option>"#,
        "Relayed traffic",
    ] {
        assert!(page.body.contains(shown), "{shown}: {}", page.body);
    }
    let post = |what: &'static str| path(&format!("/users/alice/billing/{what}"));

    // Credits need a billing account first.
    let refused = browser
        .post(
            &post("adjust"),
            &[("csrf", &csrf_now), ("amount", "10.00"), ("note", "")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused.body.contains("set its currency first"),
        "{}",
        refused.body
    );
    let unknown = browser
        .post(
            &post("currency"),
            &[("csrf", &csrf_now), ("currency", "EUR")],
        )
        .await;
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    let saved = browser
        .post(
            &post("currency"),
            &[("csrf", &csrf_now), ("currency", "CNY")],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER);
    assert_eq!(
        saved.header("location"),
        path("/users/alice?done=billing#billing")
    );

    let bad = browser
        .post(
            &post("adjust"),
            &[("csrf", &csrf_now), ("amount", "lots"), ("note", "")],
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    for amount in ["10.00", "-2.50"] {
        let adjusted = browser
            .post(
                &post("adjust"),
                &[("csrf", &csrf_now), ("amount", amount), ("note", "welcome")],
            )
            .await;
        assert_eq!(adjusted.status, StatusCode::SEE_OTHER, "{}", adjusted.body);
    }
    let postpaid = browser
        .post(
            &post("postpaid"),
            &[("csrf", &csrf_now), ("postpaid", "on"), ("cap", "500")],
        )
        .await;
    assert_eq!(postpaid.status, StatusCode::SEE_OTHER);
    let account = credits::get(&f.state.db, f.alice, "example-app")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.balance, 750);
    assert!(account.postpaid);
    assert_eq!(account.cap, Some(50_000));
    // The same currency again changes nothing.
    let kept = browser
        .post(
            &post("currency"),
            &[("csrf", &csrf_now), ("currency", "CNY")],
        )
        .await;
    assert_eq!(kept.status, StatusCode::SEE_OTHER);

    let page = browser.get(&path("/users/alice?done=billing")).await;
    for shown in [
        "The billing account was changed.",
        "¥7.50",
        "Postpaid, billed monthly",
        r#"value="500.00""#,
        "welcome",
        "Adjustment",
    ] {
        assert!(page.body.contains(shown), "{shown}: {}", page.body);
    }
    // Every change is audited with the admin's name.
    let audited: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, details FROM audit_log WHERE user_id = ? AND kind LIKE 'credits.%' \
         ORDER BY id",
    )
    .bind(f.alice)
    .fetch_all(&f.state.db)
    .await
    .unwrap();
    let kinds: Vec<&str> = audited.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "credits.currency",
            "credits.adjusted",
            "credits.adjusted",
            "credits.postpaid",
        ]
    );
    assert!(
        audited
            .iter()
            .all(|(_, details)| details.contains("\"admin\":\"root\"")),
        "{audited:?}"
    );
}

#[tokio::test]
async fn admins_create_organizations_change_their_payer_and_dissolve_them() {
    use gono_server_core::{Error, organizations};

    let mut f = fixture().await;
    f.state.products = Arc::new(
        gono_server_core::products::Products::from_toml(
            r#"
[products.team]
name = "Team App"
class = "licence-only"
organizations = true

[products.team.plans.month]
months = 1
"#,
        )
        .unwrap(),
    );
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;
    let overview = browser.get(&path("/")).await;
    assert!(
        overview
            .body
            .contains(&format!("href=\"{PREFIX}/organizations\"")),
        "{}",
        overview.body
    );
    let list = browser.get(&path("/organizations")).await;
    assert_eq!(list.status, StatusCode::OK);
    assert!(list.body.contains("No organization yet."), "{}", list.body);

    let create = |name: &'static str, username: &'static str| {
        [
            ("csrf", csrf.clone()),
            ("name", name.to_owned()),
            ("username", username.to_owned()),
        ]
    };
    let unknown = browser
        .post(&path("/organizations"), &pairs(&create("Acme", "nobody")))
        .await;
    assert_eq!(unknown.location(), path("/organizations?failed=no_user"));
    let created = browser
        .post(&path("/organizations"), &pairs(&create("Acme", "alice")))
        .await;
    let acme = organizations::paid_by(&f.state.db, f.alice)
        .await
        .unwrap()
        .unwrap();
    let here = path(&format!("/organizations/{}", acme.id));
    assert_eq!(created.location(), format!("{here}?done=created"));
    let page = browser.get(created.location()).await;
    for shown in [
        "The organization was created.",
        "Acme",
        "alice",
        "Holder account",
    ] {
        assert!(page.body.contains(shown), "{shown}: {}", page.body);
    }
    // One organization per account.
    let again = browser
        .post(&path("/organizations"), &pairs(&create("Other", "alice")))
        .await;
    assert_eq!(
        again.location(),
        path("/organizations?failed=in_organization")
    );
    // Its holder stays disabled.
    let holder = users::by_id(&f.state.db, acme.holder_id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        users::set_enabled(&f.state.db, &holder.username, true).await,
        Err(Error::OrganizationHolder(..))
    ));

    // A new payer joins; alice stays a member.
    let payer = browser
        .post(
            &format!("{here}/payer"),
            &[("csrf", &csrf), ("username", "root")],
        )
        .await;
    assert_eq!(payer.location(), format!("{here}?done=payer"));
    let acme = organizations::get(&f.state.db, acme.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(acme.payer_id, f.root);
    let alice = organizations::of_user(&f.state.db, f.alice)
        .await
        .unwrap()
        .unwrap();
    assert!(!alice.payer);

    // A seat assigned and taken back stays in the seat history.
    let (product, plan) = f.state.products.plan("team", "month").unwrap();
    gono_server_core::entitlements::grant(
        &f.state.db,
        &f.state.products,
        acme.holder_id,
        &gono_server_core::entitlements::NewGrant::of(
            product,
            plan,
            gono_server_core::entitlements::Source::Admin,
            gono_server_core::audit::Actor::Cli,
        ),
        db::unix_now(),
    )
    .await
    .unwrap();
    let assigned = browser
        .post(
            &format!("{here}/seats"),
            &[("csrf", &csrf), ("product", "team"), ("username", "alice")],
        )
        .await;
    assert_eq!(assigned.location(), format!("{here}?done=assigned"));
    let held = browser.get(&here).await;
    for shown in ["Seat history", "Team App", "Held now"] {
        assert!(held.body.contains(shown), "{shown}: {}", held.body);
    }
    let alice_id = f.alice.to_string();
    let taken = browser
        .post(
            &format!("{here}/seats/remove"),
            &[("csrf", &csrf), ("product", "team"), ("user_id", &alice_id)],
        )
        .await;
    assert_eq!(taken.location(), format!("{here}?done=unassigned"));
    let history = browser.get(&here).await;
    for shown in [
        "Seat history",
        &format!("href=\"{PREFIX}/users/alice\""),
        "Taken back",
    ] {
        assert!(history.body.contains(shown), "{shown}: {}", history.body);
    }
    assert!(!history.body.contains("Held now"), "{}", history.body);

    // Dissolving needs the box.
    let unconfirmed = browser
        .post(&format!("{here}/dissolve"), &[("csrf", &csrf)])
        .await;
    assert_eq!(unconfirmed.location(), format!("{here}?failed=confirm"));
    let dissolved = browser
        .post(
            &format!("{here}/dissolve"),
            &[("csrf", &csrf), ("confirm", "1")],
        )
        .await;
    assert_eq!(dissolved.location(), path("/organizations?done=dissolved"));
    assert!(
        organizations::get(&f.state.db, acme.id)
            .await
            .unwrap()
            .is_none()
    );
    let audited = gono_server_core::audit::list(&f.state.db, Some(f.root), None, 50)
        .await
        .unwrap();
    assert!(
        audited
            .iter()
            .any(|entry| entry.kind == "organization.payer_changed" && entry.actor == "admin"),
        "{audited:?}"
    );
}

#[tokio::test]
async fn admins_grant_no_credits_plan_as_time() {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    f.state.products = Arc::new(
        gono_server_core::products::Products::from_toml(&format!(
            "{SELLING}
[products.example-app.plans.credits-50]
credits = true

[products.example-app.meters.relay_bytes]
unit = \"1 GB\"
prices.CNY = \"0.80\"
",
            SELLING = SELLING.replace(
                "class = \"licence-only\"\n",
                "class = \"licence-only\"\nservices = [\"relay\"]\n",
            )
        ))
        .unwrap(),
    );
    let grant = path("/users/alice/entitlements/example-app/grant");
    let mut browser = Browser::new(&f.state);
    let csrf = browser.root().await;

    // Credits are bought, not granted as time: the form offers the plans of time only.
    let page = browser.get(&path("/users/alice")).await;
    assert!(
        page.body.contains(r#"<option value="month">"#),
        "{}",
        page.body
    );
    assert!(
        !page.body.contains(r#"value="credits-50""#),
        "{}",
        page.body
    );
    let refused = browser
        .post(&grant, &[("csrf", &csrf), ("plan", "credits-50")])
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(refused.body.contains("Choose a plan"), "{}", refused.body);
    assert!(
        gono_server_core::entitlements::get(
            &f.state.db,
            &f.state.products,
            f.alice,
            "example-app",
            db::unix_now()
        )
        .await
        .unwrap()
        .is_none()
    );
}
