//! The product pages, `/products/<product>` and `/products/<product>/<page>` (`[pages]`,
//! `docs/deployment.md`, "Product pages"): public pages of a product the server knows, written
//! by the operator as Markdown files `<dir>/<product>/index.md` and `<dir>/<product>/<page>.md`.
//!
//! - **Names.** A page name is 1 to 64 characters of `a-z`, `0-9` and `-`, not starting with
//!   `-`; `index` is the product's home and has no other address. A file whose name starts with
//!   `_` is no page of its own but a part of another: `_purchase.md` is shown on the product's
//!   purchase page ([`super::account::purchase`]), and `_footer.md` below every page of the
//!   product and its purchase page (the seller, its address and its ICP filing, say).
//! - **Languages.** `<page>.en.md` or `<page>.zh.md` is taken before `<page>.md` for a visitor
//!   of that language.
//! - **Markdown** with tables and strikethrough. Raw HTML is shown as text and links go only to
//!   `http`, `https`, `mailto` and paths of this server, so a page carries no script, style or
//!   form. The first level-1 heading is the page's title.
//! - **Reading.** Files are read on every request, at most 256 KiB each: a changed file shows at
//!   once. A missing page, product or directory answers `404`.
//! - Anyone may read them; a signed-in visitor keeps their masthead. The masthead and the tab
//!   title show the product's `site_name`, if it has one, instead of the server's.

use std::path::Path as FsPath;

use askama::Template;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use pulldown_cmark::{CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::visitor;
use crate::{
    app::AppState,
    i18n::Lang,
    web::{self, Chrome, Nav, page},
};

/// Where the product pages are.
pub const PREFIX: &str = "/products";

/// The largest page file read.
const MAX_BYTES: u64 = 256 * 1024;

/// The part of a product's purchase page that comes from its page directory.
pub const PURCHASE_PART: &str = "_purchase";

/// The part below every page of a product and below its purchase page.
pub const FOOTER_PART: &str = "_footer";

/// `products/page.html`.
#[derive(Template)]
#[template(path = "products/page.html")]
struct ProductPage {
    chrome: Chrome,
    /// The first level-1 heading, or the product's name.
    title: String,
    /// The rendered Markdown.
    body: String,
    /// The product's footer part ([`FOOTER_PART`]).
    footer: Option<String>,
}

page!(ProductPage);

/// `GET /products/<product>`: the product's home, `index.md`.
pub async fn home(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path(product): Path<String>,
) -> Response {
    show(&state, &headers, &uri, &product, "index").await
}

/// `GET /products/<product>/<page>`.
pub async fn page(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Path((product, name)): Path<(String, String)>,
) -> Response {
    if name == "index" || !is_page_name(&name) {
        return StatusCode::NOT_FOUND.into_response();
    }
    show(&state, &headers, &uri, &product, &name).await
}

async fn show(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    product: &str,
    name: &str,
) -> Response {
    let Some(known) = state.products.find(product) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut chrome = match visitor(state, headers, uri).await {
        Some(visitor) => visitor.chrome(Nav::None),
        None => Chrome::for_request(headers),
    }
    .of_product(known);
    chrome.here = uri.path().to_owned();
    let Some(markdown) = read(state, product, name, chrome.lang).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (title, body) = render(&markdown);
    let title = title.unwrap_or_else(|| known.name(chrome.lang == Lang::Zh).to_owned());
    let footer = part(state, product, FOOTER_PART, chrome.lang).await;
    web::render(
        StatusCode::OK,
        &ProductPage {
            chrome,
            title,
            body,
            footer,
        },
    )
}

/// The rendered part `name` (such as [`PURCHASE_PART`]) of `product`'s pages, if there is one.
pub async fn part(state: &AppState, product: &str, name: &str, lang: Lang) -> Option<String> {
    read(state, product, name, lang)
        .await
        .map(|markdown| render(&markdown).1)
}

/// Whether `name` may name a page.
fn is_page_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The Markdown of `name` (a page name, `index`, or a part starting with `_`) of `product`,
/// in `lang` if there is a file for it.
async fn read(state: &AppState, product: &str, name: &str, lang: Lang) -> Option<String> {
    let dir = state.pages.as_deref()?;
    state.products.find(product)?;
    let folder = dir.join(product);
    let tag = match lang {
        Lang::En => "en",
        Lang::Zh => "zh",
    };
    for file in [format!("{name}.{tag}.md"), format!("{name}.md")] {
        let path = folder.join(file);
        if let Some(text) = read_file(&path).await {
            return Some(text);
        }
    }
    None
}

/// The text of the page file `path`, if it is a file of at most [`MAX_BYTES`] in UTF-8.
async fn read_file(path: &FsPath) -> Option<String> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() > MAX_BYTES {
        tracing::warn!(file = %path.display(), "a product page is larger than 256 KiB: not shown");
        return None;
    }
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Some(text),
        Err(err) => {
            tracing::warn!(file = %path.display(), error = %err, "cannot read a product page");
            None
        }
    }
}

/// The title (the text of the first level-1 heading) and the HTML of `markdown`.
pub(crate) fn render(markdown: &str) -> (Option<String>, String) {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let mut title: Option<String> = None;
    let mut in_title = false;
    let events: Vec<Event<'_>> = Parser::new_ext(markdown, options)
        .map(|event| match event {
            // Raw HTML is text.
            Event::Html(html) | Event::InlineHtml(html) => Event::Text(html),
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => Event::Start(Tag::Link {
                link_type,
                dest_url: safe_url(dest_url),
                title,
                id,
            }),
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => Event::Start(Tag::Image {
                link_type,
                dest_url: safe_url(dest_url),
                title,
                id,
            }),
            other => other,
        })
        .inspect(|event| match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            }) if title.is_none() => in_title = true,
            Event::End(TagEnd::Heading(HeadingLevel::H1)) if in_title => {
                in_title = false;
                title.get_or_insert_with(String::new);
            }
            Event::Text(text) | Event::Code(text) if in_title => {
                title.get_or_insert_with(String::new).push_str(text);
            }
            _ => {}
        })
        .collect();
    let mut html = String::with_capacity(markdown.len() * 3 / 2);
    pulldown_cmark::html::push_html(&mut html, events.into_iter());
    let title = title
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty());
    (title, html)
}

/// `url` if a page may link to it: `http`, `https` and `mailto` URLs, and paths, queries and
/// fragments of this server. Anything else becomes an empty link.
fn safe_url(url: CowStr<'_>) -> CowStr<'_> {
    let lower = url.trim_start().to_ascii_lowercase();
    let scheme = lower.split_once(':').map(|(scheme, _)| scheme);
    let allowed = match scheme {
        // A colon after the first `/`, `?` or `#` belongs to a path, not a scheme.
        Some(scheme) if !scheme.contains(['/', '?', '#']) => {
            matches!(scheme, "http" | "https" | "mailto")
        }
        _ => !lower.starts_with("//"),
    };
    if allowed { url } else { CowStr::Borrowed("") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_renders_without_raw_html_or_unsafe_links() {
        let (title, html) = render(
            "# 示例应用 `Pro`\n\nOne **line**.\n\n<script>alert(1)</script>\n\n\
             | | Free |\n|---|---|\n| A | ✓ |\n\n~~¥68.8~~ [ok](/products/example-app/pro) \
             [mail](mailto:help@example.com) [bad](javascript:alert(1)) [far](//evil.example) \
             <b>inline</b>\n",
        );
        assert_eq!(title.as_deref(), Some("示例应用 Pro"));
        for part in [
            "<h1>示例应用 <code>Pro</code></h1>",
            "<strong>line</strong>",
            "&lt;script&gt;alert(1)&lt;/script&gt;",
            "<table>",
            "<del>¥68.8</del>",
            "<a href=\"/products/example-app/pro\">ok</a>",
            "<a href=\"mailto:help@example.com\">mail</a>",
            "<a href=\"\">bad</a>",
            "<a href=\"\">far</a>",
            "&lt;b&gt;inline&lt;/b&gt;",
        ] {
            assert!(html.contains(part), "{part} in {html}");
        }
        assert!(!html.contains("<script"), "{html}");
        assert_eq!(render("No heading\n").0, None);
    }

    #[test]
    fn page_names_are_plain() {
        for good in ["pro", "subscription-terms", "a1"] {
            assert!(is_page_name(good), "{good}");
        }
        for bad in [
            "",
            "-x",
            "Pro",
            "_purchase",
            "a.md",
            "../x",
            &"a".repeat(65),
        ] {
            assert!(!is_page_name(bad), "{bad}");
        }
    }
}
