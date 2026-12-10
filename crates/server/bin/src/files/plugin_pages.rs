//! The endpoints of product plugins (`handle` of `wit/product.wit`, `docs/plugins.md`):
//!
//! | Request | Answer |
//! |---|---|
//! | `GET`, `POST /products/<product>/x/<path>` | A page of the plugin in the site's layout, JSON, a redirect, or `404`. |
//! | any method `/gono/v1/products/<product>/x/<path>` | JSON of the plugin for the product's apps, a redirect, or `404`. |
//!
//! - **Who asks.** The server authenticates the request as it does its own and tells the plugin
//!   only the result (`principal`): a signed-in visitor of the web pages, a device of the
//!   product with its app password on the API, or nobody. The plugin sees no cookie, password
//!   or token, and of the headers only `content-type`, `accept` and `user-agent`.
//! - **Forms.** A `POST` from a browser must come from this site and carry the CSRF token: the
//!   session's for a signed-in visitor, the pre-sign-in cookie's otherwise. The server puts the
//!   token in every form and post button it renders, and takes it out of the body it hands on.
//! - **Pages** are blocks the server renders: Markdown through the product pages' renderer
//!   (raw HTML shown as text, safe links only), and widgets in the site's own markup. Links go
//!   to paths of this server, below the plugin's (`x/...`), or to `https://` URLs; anything
//!   else becomes no link. A plugin never writes HTML, style or script.
//! - **Limits.** Bodies of at most 64 KiB, paths of 512 bytes and queries of 2 KiB; a page of
//!   at most 200 blocks. A plugin that fails answers `502` (a page or `{"error":
//!   "plugin_failed"}`), and the failure is logged.

use std::net::SocketAddr;

use askama::Template;
use axum::{
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use gono_server_core::hooks;
use gono_server_plugins::{
    Product as Plugin,
    product_types::{
        self, Block, ButtonAction, ButtonStyle, DevicePrincipal, FieldKind, NoticeKind, Principal,
        Request, Surface,
    },
    types::Method as PluginMethod,
};

use super::{pages, visitor};
use crate::{
    app::AppState,
    files::account::purchase::money,
    i18n::Lang,
    web::{self, Chrome, Message, Nav, page},
};

/// The largest body handed to a plugin.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// The longest path below `x/`.
const MAX_PATH_BYTES: usize = 512;

/// The longest query.
const MAX_QUERY_BYTES: usize = 2048;

/// The most blocks of a page that are shown.
const MAX_BLOCKS: usize = 200;

/// The shortest interval of a poll, in seconds.
const MIN_POLL_SECS: u32 = 2;

/// The headers a plugin sees.
const PASSED_HEADERS: [header::HeaderName; 3] =
    [header::CONTENT_TYPE, header::ACCEPT, header::USER_AGENT];

/// `products/plugin.html`.
#[derive(Template)]
#[template(path = "products/plugin.html")]
struct PluginPage {
    chrome: Chrome,
    title: String,
    blocks: Vec<Shown>,
    /// The poll of the page: where to ask, and every how many seconds.
    poll: Option<(String, u32)>,
    /// The product's footer part.
    footer: Option<String>,
}

page!(PluginPage);

/// A block, ready for the template: text is escaped there, HTML comes from the renderer.
enum Shown {
    /// Rendered Markdown.
    Html(String),
    /// A link styled as a button.
    Link {
        label: String,
        href: String,
        class: &'static str,
    },
    /// A button that posts to the plugin.
    Post {
        label: String,
        action: String,
        class: &'static str,
    },
    Form {
        action: String,
        fields: Vec<ShownField>,
        submit: String,
    },
    Qr {
        svg: String,
        caption: Option<String>,
    },
    Notice {
        class: &'static str,
        role: &'static str,
        text: String,
    },
    Table {
        head: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Price {
        amount: String,
        list: Option<String>,
    },
}

/// A field of a form, ready for the template.
struct ShownField {
    id: String,
    name: String,
    label: String,
    /// `text`, `textarea`, `number`, `select` or `checkbox`.
    kind: &'static str,
    value: String,
    required: bool,
    error: Option<String>,
    help: Option<String>,
    min: Option<i64>,
    max: Option<i64>,
    /// Value, label, chosen.
    choices: Vec<(String, String, bool)>,
}

/// The product's plugin, if it serves `handle`.
fn endpoint(state: &AppState, product: &str) -> Option<std::sync::Arc<dyn Plugin>> {
    state.products.find(product)?;
    state
        .plugins
        .product(product)
        .filter(|plugin| plugin.hooks().handle)
}

/// The plugin's method of a request's.
fn method_of(method: &Method) -> Option<PluginMethod> {
    Some(match *method {
        Method::GET => PluginMethod::Get,
        Method::HEAD => PluginMethod::Head,
        Method::POST => PluginMethod::Post,
        Method::PUT => PluginMethod::Put,
        Method::PATCH => PluginMethod::Patch,
        Method::DELETE => PluginMethod::Delete,
        _ => return None,
    })
}

/// The path below `x/` of `uri` for `prefix` (`/products/<product>/x/`), as sent.
fn path_below(uri: &Uri, prefix: &str) -> Option<String> {
    let path = uri.path();
    let rest = path
        .strip_prefix(prefix)
        .or_else(|| (path == prefix.trim_end_matches('/')).then_some(""))?;
    (rest.len() <= MAX_PATH_BYTES).then(|| rest.to_owned())
}

fn passed_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    PASSED_HEADERS
        .iter()
        .filter_map(|name| {
            let value = headers.get(name)?.to_str().ok()?;
            Some((name.as_str().to_owned(), value.to_owned()))
        })
        .collect()
}

fn user_agent(headers: &HeaderMap) -> &str {
    headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

/// `body`, a form, without its `csrf` field; and the token it carried.
fn take_csrf(body: &[u8]) -> (Vec<u8>, String) {
    let mut token = String::new();
    let mut rest = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in url::form_urlencoded::parse(body) {
        if name == "csrf" {
            token = value.into_owned();
        } else {
            rest.append_pair(&name, &value);
        }
    }
    (rest.finish().into_bytes(), token)
}

/// `/products/<product>/x/` and `/products/<product>/x/<path>`.
pub async fn web(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let Some(product) = uri
        .path()
        .strip_prefix(pages::PREFIX)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.split('/').next())
        .map(str::to_owned)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(plugin) = endpoint(&state, &product) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let known = state.products.find(&product).expect("endpoint checked it");
    let prefix = format!("{}/{product}/x/", pages::PREFIX);
    let Some(path) = path_below(&uri, &prefix) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let plugin_method = match method {
        Method::GET => PluginMethod::Get,
        Method::HEAD => PluginMethod::Head,
        Method::POST => PluginMethod::Post,
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    let query = uri.query().unwrap_or("");
    if query.len() > MAX_QUERY_BYTES {
        return StatusCode::URI_TOO_LONG.into_response();
    }
    if body.len() > MAX_BODY_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let signed_in = visitor(&state, &headers, &uri).await;
    let mut chrome = match &signed_in {
        Some(visitor) => visitor.chrome(Nav::None),
        None => Chrome::for_request(&headers),
    }
    .of_product(known);
    chrome.here = uri
        .path_and_query()
        .map_or_else(|| prefix.clone(), |pq| pq.as_str().to_owned());
    // Forms shown to nobody carry the pre-sign-in token, set as a cookie with the page.
    let mut set_cookie: Option<HeaderValue> = None;
    if signed_in.is_none() {
        let (token, cookie) = state.web.login_csrf(&headers);
        chrome.csrf = token;
        set_cookie = Some(cookie);
    }
    let mut body = body.to_vec();
    if plugin_method == PluginMethod::Post {
        let (rest, token) = take_csrf(&body);
        let valid = match &signed_in {
            Some(visitor) => state.web.check_session_csrf(&visitor.token, &token),
            None => state.web.check_login_csrf(&headers, &token),
        };
        if !state.web.same_origin(&headers) || !valid {
            let t = chrome.t;
            let lead = if state.web.same_origin(&headers) {
                t.form_expired
            } else {
                t.from_other_site
            };
            return Message::new(chrome, t.request_blocked, t.request_blocked, lead)
                .respond(StatusCode::FORBIDDEN);
        }
        body = rest;
    }
    let request = Request {
        surface: Surface::Web,
        method: plugin_method,
        path,
        query: query.to_owned(),
        headers: passed_headers(&headers),
        body,
        principal: match &signed_in {
            Some(visitor) => Principal::Visitor(visitor.user.user_id),
            None => Principal::Nobody,
        },
        language: language(chrome.lang).to_owned(),
        client: gono_server_plugins::engine::client(hooks::Client::of_browser(user_agent(
            &headers,
        ))),
        extra: String::new(),
    };
    let answer = match plugin.handle(&request).await {
        Ok(product_types::Response::Other(other)) => {
            tracing::warn!(product = %product, answer = other.name, "a product plugin's page answered what this server does not know");
            let t = chrome.t;
            return Message::new(chrome, t.error, t.error, t.error_lead)
                .respond(StatusCode::BAD_GATEWAY);
        }
        Ok(answer) => answer,
        Err(err) => {
            tracing::warn!(product = %product, error = %err, "a product plugin's page failed");
            let t = chrome.t;
            return Message::new(chrome, t.error, t.error, t.error_lead)
                .respond(StatusCode::BAD_GATEWAY);
        }
    };
    let mut response = match answer {
        product_types::Response::Page(page) => {
            let footer = pages::part(&state, &product, pages::FOOTER_PART, chrome.lang).await;
            render_page(chrome, &product, page, footer)
        }
        product_types::Response::Json(json) => json_response(json.status, json.body),
        product_types::Response::Redirect(to) => redirect(&prefix, &to),
        product_types::Response::NotFound | product_types::Response::Other(_) => {
            StatusCode::NOT_FOUND.into_response()
        }
    };
    if let Some(cookie) = set_cookie {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

/// `/gono/v1/products/<product>/x/<path>`.
pub async fn api(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let not_found = || json_error(404, "not_found");
    let Some(product) = uri
        .path()
        .strip_prefix(API_PREFIX)
        .and_then(|rest| rest.split('/').next())
        .map(str::to_owned)
    else {
        return not_found();
    };
    let Some(plugin) = endpoint(&state, &product) else {
        return not_found();
    };
    let prefix = format!("{API_PREFIX}{product}/x/");
    let Some(path) = path_below(&uri, &prefix) else {
        return not_found();
    };
    let Some(plugin_method) = method_of(&method) else {
        return json_error(405, "method_not_allowed");
    };
    let query = uri.query().unwrap_or("");
    if query.len() > MAX_QUERY_BYTES {
        return json_error(414, "uri_too_long");
    }
    if body.len() > MAX_BODY_BYTES {
        return json_error(413, "too_large");
    }
    // A device of the product with its app password, or nobody; a credential that fails is
    // refused as on the rest of the account API.
    let principal = if headers.contains_key(header::AUTHORIZATION) {
        match crate::account_api::caller(&state, peer, &headers).await {
            Ok((device, ..)) if device.product == product => Principal::Device(DevicePrincipal {
                account: device.user_id,
                device: device.id,
            }),
            Ok(_) => return json_error(403, "wrong_product"),
            Err(response) => return *response,
        }
    } else {
        Principal::Nobody
    };
    let lang = Lang::from_headers(&headers);
    let request = Request {
        surface: Surface::Api,
        method: plugin_method,
        path,
        query: query.to_owned(),
        headers: passed_headers(&headers),
        body: body.to_vec(),
        principal,
        language: language(lang).to_owned(),
        client: gono_server_plugins::types::Client::App,
        extra: String::new(),
    };
    match plugin.handle(&request).await {
        Ok(product_types::Response::Json(json)) => json_response(json.status, json.body),
        // Pages are for browsers: an app gets their absence.
        Ok(product_types::Response::Page(_) | product_types::Response::NotFound) => not_found(),
        Ok(product_types::Response::Redirect(to)) => redirect(&prefix, &to),
        Ok(product_types::Response::Other(other)) => {
            tracing::warn!(product = %product, answer = other.name, "a product plugin's endpoint answered what this server does not know");
            json_error(502, "plugin_failed")
        }
        Err(err) => {
            tracing::warn!(product = %product, error = %err, "a product plugin's endpoint failed");
            json_error(502, "plugin_failed")
        }
    }
}

/// Where the API's endpoints of plugins are.
pub const API_PREFIX: &str = "/gono/v1/products/";

/// The language a plugin is told: `en` or `zh` (`request.language` of `wit/product.wit`).
fn language(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "en",
        Lang::Zh => "zh",
    }
}

fn json_error(status: u16, code: &str) -> Response {
    crate::connect::json(status, &serde_json::json!({ "error": code }))
}

/// The plugin's JSON as it is, if it is JSON: a plugin that answers something else failed.
fn json_response(status: u16, body: String) -> Response {
    if serde_json::from_str::<serde::de::IgnoredAny>(&body).is_err() {
        return json_error(502, "plugin_failed");
    }
    let status = StatusCode::from_u16(status)
        .ok()
        .filter(|status| !status.is_informational())
        .unwrap_or(StatusCode::OK);
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// `303 See Other` to `to`, if it may be followed ([`target`]); `404` otherwise.
fn redirect(prefix: &str, to: &str) -> Response {
    match target(prefix, to, false) {
        Some(location) => web::see_other(&location, &[]),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Where a link or a form of the plugin goes: `x/...` below `prefix`, a path of this server,
/// or (unless `plugin_only`) an `https://` URL. `None` for anything else.
fn target(prefix: &str, to: &str, plugin_only: bool) -> Option<String> {
    let to = to.trim();
    let clean = !to.is_empty()
        && to.len() <= 2048
        && !to
            .bytes()
            .any(|b| b.is_ascii_control() || b == b'\\' || b == b' ');
    if !clean {
        return None;
    }
    if let Some(rest) = to.strip_prefix("x/") {
        return Some(format!("{prefix}{rest}"));
    }
    if to == "x" {
        return Some(prefix.to_owned());
    }
    if plugin_only {
        return None;
    }
    if to.starts_with('/') && !to.starts_with("//") {
        return Some(to.to_owned());
    }
    let url = url::Url::parse(to).ok()?;
    (url.scheme() == "https" && url.host().is_some()).then(|| url.to_string())
}

fn button_class(style: &ButtonStyle) -> &'static str {
    match style {
        ButtonStyle::Primary => "btn primary",
        // A style of a later server is drawn as `secondary`.
        ButtonStyle::Secondary | ButtonStyle::Other(_) => "btn",
        ButtonStyle::Danger => "btn danger",
    }
}

/// The page `page` of `product`'s plugin.
fn render_page(
    chrome: Chrome,
    product: &str,
    page: product_types::Page,
    footer: Option<String>,
) -> Response {
    let prefix = format!("{}/{product}/x/", pages::PREFIX);
    let mut poll = None;
    let mut blocks = Vec::new();
    for (index, block) in page.blocks.into_iter().take(MAX_BLOCKS).enumerate() {
        let shown = match block {
            Block::Markdown(markdown) => Some(Shown::Html(pages::render(&markdown).1)),
            Block::Button(button) => match button.action {
                ButtonAction::Link(to) => target(&prefix, &to, false).map(|href| Shown::Link {
                    label: button.label,
                    href,
                    class: button_class(&button.style),
                }),
                ButtonAction::Post(to) => target(&prefix, &to, true).map(|action| Shown::Post {
                    label: button.label,
                    action,
                    class: button_class(&button.style),
                }),
                ButtonAction::Other(other) => {
                    tracing::warn!(
                        product,
                        action = other.name,
                        "a product plugin's button does what this server does not know; it is left out"
                    );
                    None
                }
            },
            Block::Form(form) => target(&prefix, &form.action, true).map(|action| Shown::Form {
                action,
                fields: form
                    .fields
                    .into_iter()
                    .enumerate()
                    .map(|(number, field)| shown_field(index, number, field))
                    .collect(),
                submit: form.submit,
            }),
            Block::Qr(qr) => crate::qr::svg(&qr.payload).map(|svg| Shown::Qr {
                svg,
                caption: qr.caption,
            }),
            Block::Notice(notice) => {
                let (class, role) = match notice.kind {
                    // A kind of a later server is drawn as `info`.
                    NoticeKind::Info | NoticeKind::Other(_) => ("flash info", "status"),
                    NoticeKind::Success => ("flash ok", "status"),
                    NoticeKind::Warning => ("flash warn", "status"),
                    NoticeKind::Error => ("flash bad", "alert"),
                };
                Some(Shown::Notice {
                    class,
                    role,
                    text: notice.text,
                })
            }
            Block::Table(table) => Some(Shown::Table {
                head: table.head,
                rows: table.rows,
            }),
            Block::Price(price) => Some(Shown::Price {
                amount: money(price.amount.amount, &price.amount.currency),
                list: price
                    .list_amount
                    .filter(|list| {
                        list.currency == price.amount.currency && list.amount > price.amount.amount
                    })
                    .map(|list| money(list.amount, &list.currency)),
            }),
            Block::Poll(asked) => {
                if let Some(url) = target(&prefix, &asked.path, true) {
                    poll = Some((url, asked.seconds.max(MIN_POLL_SECS)));
                }
                None
            }
            Block::Other(other) => {
                tracing::warn!(
                    product,
                    block = other.name,
                    "a product plugin's page has a block this server does not know; it is left out"
                );
                None
            }
        };
        blocks.extend(shown);
    }
    let status = StatusCode::from_u16(page.status)
        .ok()
        .filter(|status| !status.is_informational() && !status.is_redirection())
        .unwrap_or(StatusCode::OK);
    let title = if page.title.trim().is_empty() {
        chrome.site().to_owned()
    } else {
        page.title
    };
    web::render(
        status,
        &PluginPage {
            chrome,
            title,
            blocks,
            poll,
            footer,
        },
    )
}

fn shown_field(block: usize, number: usize, field: product_types::Field) -> ShownField {
    let mut shown = ShownField {
        id: format!("plugin-{block}-{number}"),
        name: field.name,
        label: field.label,
        kind: "text",
        value: field.value,
        required: field.required,
        error: field.error,
        help: field.help,
        min: None,
        max: None,
        choices: Vec::new(),
    };
    match field.kind {
        // A kind of a later server is drawn as `text`.
        FieldKind::Text | FieldKind::Other(_) => {}
        FieldKind::Textarea => shown.kind = "textarea",
        FieldKind::Number(range) => {
            shown.kind = "number";
            shown.min = range.min;
            shown.max = range.max;
        }
        FieldKind::Select(choices) => {
            shown.kind = "select";
            shown.choices = choices
                .into_iter()
                .map(|choice| {
                    let chosen = choice.value == shown.value;
                    (choice.value, choice.label, chosen)
                })
                .collect();
        }
        FieldKind::Checkbox => shown.kind = "checkbox",
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_go_to_the_plugin_this_server_or_https() {
        let prefix = "/products/app/x/";
        assert_eq!(
            target(prefix, "x/invoices?n=1", false).as_deref(),
            Some("/products/app/x/invoices?n=1")
        );
        assert_eq!(target(prefix, "x", true).as_deref(), Some(prefix));
        assert_eq!(
            target(prefix, "/account/products", false).as_deref(),
            Some("/account/products")
        );
        assert_eq!(
            target(prefix, "https://example.com/help", false).as_deref(),
            Some("https://example.com/help")
        );
        for refused in [
            "//evil.example/",
            "http://example.com/",
            "javascript:alert(1)",
            "data:text/html,x",
            "x/a b",
            "",
            "/\\evil.example",
        ] {
            assert_eq!(target(prefix, refused, false), None, "{refused}");
        }
        // Forms and post buttons go to the plugin only.
        assert_eq!(target(prefix, "/account/delete", true), None);
        assert_eq!(target(prefix, "https://example.com/", true), None);
    }

    #[test]
    fn forms_hand_on_everything_but_the_token() {
        let (rest, token) = take_csrf(b"name=Kim+Chen&csrf=abc&note=a%26b");
        assert_eq!(token, "abc");
        assert_eq!(rest, b"name=Kim+Chen&note=a%26b");
    }
}
