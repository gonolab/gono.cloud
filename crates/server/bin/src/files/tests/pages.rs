//! The product pages (`/products/<product>`, `[pages]`) and the part they add to the purchase
//! page, through the router.

use std::sync::Arc;

use axum::{body::Body, http::StatusCode};
use gono_server_core::products::{self, Products};

use super::{Browser, Fixture, fixture, offer_products};

/// Writes `files` (name, text) into `<pages>/example-app/` and points the server at `<pages>`.
fn pages(f: &mut Fixture, files: &[(&str, &str)]) {
    let dir = f._dir.path().join("pages");
    let product = dir.join("example-app");
    std::fs::create_dir_all(&product).unwrap();
    for (name, text) in files {
        std::fs::write(product.join(name), text).unwrap();
    }
    // A folder of a product the server does not know.
    std::fs::create_dir_all(dir.join("no-such-product")).unwrap();
    std::fs::write(dir.join("no-such-product/index.md"), "# Not a product\n").unwrap();
    f.state.pages = Some(Arc::new(dir));
}

#[tokio::test]
async fn product_pages_come_from_the_page_directory() {
    let mut f = fixture().await;
    // No `[pages]`: no pages.
    let mut browser = Browser::new(&f.state);
    let page = browser.get("/products/example-app").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);

    pages(
        &mut f,
        &[
            (
                "index.md",
                "# Example App\n\nAn app for your phone. <script>alert(1)</script>\n\n\
                 [Price list](/account/purchase/example-app) · [Bad](javascript:alert(1))\n",
            ),
            (
                "cancel.md",
                "# Cancel auto-renewal\n\nIn the app: Settings.\n",
            ),
            ("cancel.zh.md", "# 取消自动续费\n\n在应用的设置里。\n"),
            ("_purchase.md", "Questions? Write to support.\n"),
            (
                "_footer.md",
                "Example Ltd · [ICP 0000](https://beian.miit.gov.cn/)\n",
            ),
        ],
    );
    let mut browser = Browser::new(&f.state);
    let page = browser.get("/products/example-app").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    for shown in [
        // The product's site name, in the masthead and after the page's title.
        "<title>Example App – Example App Site</title>",
        "translate=\"no\">Example App Site</a>",
        "<h1>Example App</h1>",
        "An app for your phone. &lt;script&gt;alert(1)&lt;/script&gt;",
        "<a href=\"/account/purchase/example-app\">Price list</a>",
        "<a href=\"\">Bad</a>",
        // The footer part, below the page.
        "<footer class=\"product-footer prose small muted\">\n<p>Example Ltd · <a href=\"https://beian.miit.gov.cn/\">ICP 0000</a></p>",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains("<script>alert"), "{text}");
    // The usual headers: no inline script runs.
    assert!(
        page.header("content-security-policy")
            .contains("script-src 'nonce-"),
        "{}",
        page.header("content-security-policy")
    );

    // A page, and its Chinese version for a Chinese visitor.
    let text = browser.get("/products/example-app/cancel").await.text();
    assert!(text.contains("<h1>Cancel auto-renewal</h1>"), "{text}");
    let text = browser
        .send(
            "GET",
            "/products/example-app/cancel",
            &[("Accept-Language", "zh-CN,zh;q=0.9")],
            Body::empty(),
        )
        .await
        .text();
    assert!(text.contains("<h1>取消自动续费</h1>"), "{text}");
    // The English page is the fallback of a missing Chinese one.
    let text = browser
        .send(
            "GET",
            "/products/example-app",
            &[("Accept-Language", "zh-CN,zh;q=0.9")],
            Body::empty(),
        )
        .await
        .text();
    assert!(text.contains("<h1>Example App</h1>"), "{text}");

    // No other addresses: the home by name, parts, missing pages, odd names, unknown products.
    for missing in [
        "/products/example-app/index",
        "/products/example-app/_purchase",
        "/products/example-app/_footer",
        "/products/example-app/cancel.zh",
        "/products/example-app/missing",
        "/products/example-app/Cancel",
        "/products/example-app/-cancel",
        "/products/no-such-product",
        "/products/example-remote",
    ] {
        let page = browser.get(missing).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{missing}");
    }

    // A signed-in visitor keeps their masthead.
    assert!(!text.contains("Alice Example"), "{text}");
    browser.sign_in().await;
    let text = browser.get("/products/example-app").await.text();
    assert!(text.contains("Alice Example"), "{text}");
}

#[tokio::test]
async fn the_purchase_page_shows_the_purchase_part() {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    f.state.products = Arc::new(
        Products::from_toml(&format!(
            "{}\n[products.example-app.sale.prices.CNY]\nmonth = \"28.80\"\n",
            products::TESTING
        ))
        .unwrap(),
    );
    let mut browser = Browser::new(&f.state);
    let text = browser.get("/account/purchase/example-app").await.text();
    assert!(!text.contains("class=\"panel-body sep prose\""), "{text}");

    pages(
        &mut f,
        &[
            ("_purchase.md", "Questions? Write to **support**.\n"),
            ("_footer.md", "Example Ltd\n"),
        ],
    );
    let mut browser = Browser::new(&f.state);
    for signed_in in [false, true] {
        if signed_in {
            browser.sign_in().await;
        }
        let text = browser.get("/account/purchase/example-app").await.text();
        assert!(
            text.contains("<p>Questions? Write to <strong>support</strong>.</p>"),
            "{signed_in}: {text}"
        );
        assert!(
            text.contains(
                "<footer class=\"product-footer prose small muted\">\n<p>Example Ltd</p>"
            ),
            "{signed_in}: {text}"
        );
    }
}
