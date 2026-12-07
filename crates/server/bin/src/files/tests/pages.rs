//! The product pages (`/products/<product>`, `[pages]`) and the part they add to the purchase
//! page, through the router.

use std::{collections::BTreeMap, sync::Arc};

use axum::{body::Body, http::StatusCode};
use gono_server_core::config::{PlanPrices, SaleConfig};

use super::{Browser, Fixture, fixture, offer_products};

/// Writes `files` (name, text) into `<pages>/input-show/` and points the server at `<pages>`.
fn pages(f: &mut Fixture, files: &[(&str, &str)]) {
    let dir = f._dir.path().join("pages");
    let product = dir.join("input-show");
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
    let page = browser.get("/products/input-show").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);

    pages(
        &mut f,
        &[
            (
                "index.md",
                "# Input Show\n\nA keyboard for your phone. <script>alert(1)</script>\n\n\
                 [Price list](/account/purchase/input-show) · [Bad](javascript:alert(1))\n",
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
    let page = browser.get("/products/input-show").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    for shown in [
        "<title>Input Show – Gono Cloud</title>",
        "<h1>Input Show</h1>",
        "A keyboard for your phone. &lt;script&gt;alert(1)&lt;/script&gt;",
        "<a href=\"/account/purchase/input-show\">Price list</a>",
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
    let text = browser.get("/products/input-show/cancel").await.text();
    assert!(text.contains("<h1>Cancel auto-renewal</h1>"), "{text}");
    let text = browser
        .send(
            "GET",
            "/products/input-show/cancel",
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
            "/products/input-show",
            &[("Accept-Language", "zh-CN,zh;q=0.9")],
            Body::empty(),
        )
        .await
        .text();
    assert!(text.contains("<h1>Input Show</h1>"), "{text}");

    // No other addresses: the home by name, parts, missing pages, odd names, unknown products.
    for missing in [
        "/products/input-show/index",
        "/products/input-show/_purchase",
        "/products/input-show/_footer",
        "/products/input-show/cancel.zh",
        "/products/input-show/missing",
        "/products/input-show/Cancel",
        "/products/input-show/-cancel",
        "/products/no-such-product",
        "/products/desk-show",
    ] {
        let page = browser.get(missing).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{missing}");
    }

    // A signed-in visitor keeps their masthead.
    assert!(!text.contains("Alice Example"), "{text}");
    browser.sign_in().await;
    let text = browser.get("/products/input-show").await.text();
    assert!(text.contains("Alice Example"), "{text}");
}

#[tokio::test]
async fn the_purchase_page_shows_the_purchase_part() {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    f.state.sales = Arc::new(BTreeMap::from([(
        "input-show".to_owned(),
        SaleConfig {
            currency: "CNY".to_owned(),
            prices: PlanPrices {
                month: Some(2880),
                quarter: None,
                year: None,
            },
            offer: None,
            terms_url: None,
            utc_offset: 0,
        },
    )]));
    let mut browser = Browser::new(&f.state);
    let text = browser.get("/account/purchase/input-show").await.text();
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
        let text = browser.get("/account/purchase/input-show").await.text();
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
