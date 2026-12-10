//! The endpoints of product plugins (`/products/<product>/x/...`,
//! `/gono/v1/products/<product>/x/...`) through the router, with a fake plugin: pages rendered
//! by the server, forms behind the CSRF check, JSON, redirects, failures.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{body::Body, http::StatusCode};
use gono_server_plugins::{
    CallError, Hooks, Product, Set,
    events::Event,
    product_types::{
        Block, Button, ButtonAction, ButtonStyle, Claim, CodeInfo, Field, FieldKind, ForeignCode,
        Form, Grant, JsonResponse, Licence, Notice, NoticeKind, Page, Poll, Principal, Purchase,
        Request, Response, Surface, Table,
    },
    types::{Method, Refusal},
};

use super::{Browser, fixture};

/// A plugin of `example-app` that only serves `handle`, and keeps what it was asked.
#[derive(Default)]
struct Shop {
    asked: Mutex<Vec<Request>>,
}

impl Shop {
    fn last(&self) -> Request {
        self.asked.lock().unwrap().last().cloned().expect("asked")
    }
}

fn page(blocks: Vec<Block>) -> Response {
    Response::Page(Page {
        title: "Shop".into(),
        status: 200,
        blocks,
        extra: String::new(),
    })
}

#[async_trait]
impl Product for Shop {
    fn id(&self) -> &str {
        "example-app"
    }

    fn hooks(&self) -> Hooks {
        Hooks {
            handle: true,
            ..Hooks::default()
        }
    }

    async fn may_buy(&self, _: &Purchase) -> Result<Result<(), Refusal>, CallError> {
        unreachable!()
    }

    async fn adjust_grant(&self, _: &Grant) -> Result<Grant, CallError> {
        unreachable!()
    }

    async fn licence_claims(&self, _: &Licence) -> Result<Vec<Claim>, CallError> {
        unreachable!()
    }

    async fn redeem(&self, _: &CodeInfo, _: &Grant) -> Result<Result<Grant, Refusal>, CallError> {
        unreachable!()
    }

    async fn redeem_foreign(
        &self,
        _: &ForeignCode,
    ) -> Result<Result<Option<Grant>, Refusal>, CallError> {
        unreachable!()
    }

    async fn on_event(&self, _: &Event) -> Result<Result<(), String>, CallError> {
        unreachable!()
    }

    async fn handle(&self, request: &Request) -> Result<Response, CallError> {
        self.asked.lock().unwrap().push(request.clone());
        let json = |body: &str| {
            Response::Json(JsonResponse {
                status: 200,
                body: body.into(),
                extra: String::new(),
            })
        };
        let link = |to: &str| {
            Block::Button(Button {
                label: format!("Go {to}"),
                action: ButtonAction::Link(to.into()),
                style: ButtonStyle::Secondary,
            })
        };
        Ok(
            match (&request.surface, &request.method, request.path.as_str()) {
                (Surface::Web, Method::Get, "") => page(vec![
                    Block::Markdown("Hello **you** <script>alert(1)</script>".into()),
                    link("x/next"),
                    link("/account/products"),
                    link("https://example.com/help"),
                    link("javascript:alert(1)"),
                    link("//evil.example/"),
                    Block::Button(Button {
                        label: "Buy".into(),
                        action: ButtonAction::Post("x/buy".into()),
                        style: ButtonStyle::Primary,
                    }),
                    Block::Button(Button {
                        label: "Elsewhere".into(),
                        action: ButtonAction::Post("/account/delete".into()),
                        style: ButtonStyle::Danger,
                    }),
                    Block::Form(Form {
                        action: "x/save".into(),
                        fields: vec![Field {
                            name: "note".into(),
                            label: "Note".into(),
                            kind: FieldKind::Text,
                            value: "\"quoted\"".into(),
                            required: true,
                            error: Some("Too short.".into()),
                            help: None,
                        }],
                        submit: "Save".into(),
                    }),
                    Block::Notice(Notice {
                        kind: NoticeKind::Warning,
                        text: "<b>careful</b>".into(),
                    }),
                    Block::Table(Table {
                        head: vec!["Order".into()],
                        rows: vec![vec!["A1".into()]],
                    }),
                    Block::Poll(Poll {
                        path: "x/state".into(),
                        seconds: 0,
                    }),
                ]),
                (Surface::Web, Method::Post, "save") => Response::Redirect("x/done".into()),
                (Surface::Web, Method::Get, "json") => json("{\"ok\":true}"),
                (Surface::Web, Method::Get, "not-json") => json("<html>"),
                (Surface::Web, Method::Get, "away") => Response::Redirect("//evil.example/".into()),
                (Surface::Web, Method::Get, "trap") => {
                    return Err(CallError::Trap("unreachable".into()));
                }
                (Surface::Api, _, "status") => json("{\"active\":true}"),
                (Surface::Api, _, "page") => page(Vec::new()),
                _ => Response::NotFound,
            },
        )
    }
}

fn install(state: &crate::app::AppState) -> Arc<Shop> {
    let shop = Arc::new(Shop::default());
    let mut set = Set::default();
    set.products.insert("example-app".into(), shop.clone());
    state.plugins.replace(set);
    shop
}

#[tokio::test]
async fn a_plugins_page_is_rendered_by_the_server() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    // No plugin: no endpoints.
    assert_eq!(
        browser.get("/products/example-app/x/").await.status,
        StatusCode::NOT_FOUND
    );
    let shop = install(&f.state);
    // A product the configuration does not name.
    assert_eq!(
        browser.get("/products/other/x/").await.status,
        StatusCode::NOT_FOUND
    );

    let reply = browser.get("/products/example-app/x/?from=mail").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let asked = shop.last();
    assert_eq!(
        (asked.surface, asked.path.as_str(), asked.query.as_str()),
        (Surface::Web, "", "from=mail")
    );
    assert_eq!(asked.principal, Principal::Nobody);
    assert_eq!(asked.language, "en");
    let text = reply.text();
    for shown in [
        "<title>Shop – Example App Site</title>",
        "<h1>Shop</h1>",
        "Hello <strong>you</strong> &lt;script&gt;alert(1)&lt;/script&gt;",
        "href=\"/products/example-app/x/next\"",
        "href=\"/account/products\"",
        "href=\"https://example.com/help\"",
        "action=\"/products/example-app/x/buy\"",
        "action=\"/products/example-app/x/save\"",
        "value=\"&#34;quoted&#34;\"",
        "<small class=\"field-error\" role=\"alert\">Too short.</small>",
        "<div class=\"flash warn\" role=\"status\">&#60;b&#62;careful&#60;/b&#62;</div>",
        "<td>A1</td>",
        "data-plugin-poll=\"/products/example-app/x/state\" data-plugin-poll-seconds=\"2\"",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    for hidden in ["javascript:", "evil.example", "/account/delete", "<script>"] {
        assert!(!text.contains(hidden), "{hidden} is shown: {text}");
    }
    // Forms shown to nobody carry the pre-sign-in token.
    assert!(text.contains("name=\"csrf\" value=\""), "{text}");

    // Signed in, the plugin sees the account.
    browser.sign_in().await;
    browser.get("/products/example-app/x/").await;
    assert!(matches!(shop.last().principal, Principal::Visitor(_)));
}

#[tokio::test]
async fn forms_need_the_csrf_token_and_answers_are_checked() {
    let f = fixture().await;
    let shop = install(&f.state);
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let form = browser.get("/products/example-app/x/").await;
    let csrf = form.field("name=\"csrf\" value=\"");
    let asked = shop.asked.lock().unwrap().len();

    // Without the token, or from another site: refused before the plugin is asked.
    let refused = browser
        .post("/products/example-app/x/save", &[("note", "hi")])
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let other_site = browser
        .send(
            "POST",
            "/products/example-app/x/save",
            &[
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Origin", "https://evil.example"),
            ],
            Body::from(format!("csrf={csrf}&note=hi")),
        )
        .await;
    assert_eq!(other_site.status, StatusCode::FORBIDDEN);
    assert_eq!(shop.asked.lock().unwrap().len(), asked);

    // With it: the plugin gets the form without the token, and its redirect goes below it.
    let saved = browser
        .post(
            "/products/example-app/x/save",
            &[("csrf", &csrf), ("note", "hi there")],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.text());
    assert_eq!(saved.location(), "/products/example-app/x/done");
    let asked = shop.last();
    assert_eq!(
        (asked.method, asked.body.as_slice()),
        (Method::Post, b"note=hi+there".as_slice())
    );
    assert!(asked.headers.iter().any(
        |(name, value)| name == "content-type" && value == "application/x-www-form-urlencoded"
    ));
    assert!(!asked.headers.iter().any(|(name, _)| name == "cookie"));

    let json = browser.get("/products/example-app/x/json").await;
    assert_eq!(json.status, StatusCode::OK);
    assert_eq!(json.header("content-type"), "application/json");
    assert_eq!(json.text(), "{\"ok\":true}");
    for (path, status) in [
        ("not-json", StatusCode::BAD_GATEWAY),
        ("away", StatusCode::NOT_FOUND),
        ("trap", StatusCode::BAD_GATEWAY),
        ("nothing", StatusCode::NOT_FOUND),
    ] {
        let reply = browser
            .get(&format!("/products/example-app/x/{path}"))
            .await;
        assert_eq!(reply.status, status, "{path}");
    }
    let put = browser
        .send("PUT", "/products/example-app/x/save", &[], Body::empty())
        .await;
    assert_eq!(put.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn the_api_endpoints_answer_json_only() {
    let f = fixture().await;
    let shop = install(&f.state);
    let mut app = Browser::new(&f.state);

    let status = app
        .send(
            "GET",
            "/gono/v1/products/example-app/x/status",
            &[("Accept-Language", "zh-CN")],
            Body::empty(),
        )
        .await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.text(), "{\"active\":true}");
    let asked = shop.last();
    assert_eq!(
        (
            asked.surface,
            asked.principal.clone(),
            asked.language.as_str()
        ),
        (Surface::Api, Principal::Nobody, "zh")
    );

    // A page is for browsers.
    let page = app.get("/gono/v1/products/example-app/x/page").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    assert!(page.text().contains("not_found"));
    // A credential that fails is refused before the plugin is asked.
    let asked = shop.asked.lock().unwrap().len();
    let refused = app
        .send(
            "GET",
            "/gono/v1/products/example-app/x/status",
            &[("Authorization", "Bearer nonsense")],
            Body::empty(),
        )
        .await;
    assert_ne!(refused.status, StatusCode::OK);
    assert_eq!(shop.asked.lock().unwrap().len(), asked);
    assert_eq!(
        app.get("/gono/v1/products/other/x/status").await.status,
        StatusCode::NOT_FOUND
    );
}
