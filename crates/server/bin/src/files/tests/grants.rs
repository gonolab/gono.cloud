//! What entitlements give beyond a period of paid time: perpetual licences on the purchase page
//! and the products tab (template T2), and the services they grant on the account page
//! (template T3).

use std::sync::Arc;

use axum::http::StatusCode;
use gono_server_core::{
    Username,
    audit::Actor,
    db,
    entitlements::{self, NewGrant, Source},
    products::{self, Products},
    services::Services,
    users,
};

use super::{Browser, Fixture, fixture, offer_products};

/// The test products, a perpetual licence on sale and a membership that grants services.
pub(super) fn products() -> Products {
    Products::from_toml(&format!(
        r#"{}
[products.tool]
name = "Tool"
class = "licence-only"

[products.tool.plans.licence]
kind = "perpetual"
updates_months = 12

[products.tool.sale.prices.CNY]
licence = "198.00"

[products.tool.sale.renewal_prices.CNY]
licence = "68.00"

[products.plus]
name = "Plus"
class = "licence-only"
services = ["files", "webdav"]

[products.plus.plans.month]
months = 1
"#,
        products::TESTING
    ))
    .unwrap()
}

async fn grant(f: &Fixture, user_id: i64, product: &str, plan: &str) {
    let (found, plan) = f.state.products.plan(product, plan).unwrap();
    entitlements::grant(
        &f.state.db,
        &f.state.products,
        user_id,
        &NewGrant::of(found, plan, Source::Admin, Actor::Cli),
        db::unix_now(),
    )
    .await
    .unwrap();
}

async fn alice(f: &Fixture) -> i64 {
    users::get(&f.state.db, &Username::new("alice").unwrap())
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn perpetual_licences_are_bought_once_and_their_updates_renewed() {
    let mut f = fixture().await;
    f.state.products = Arc::new(products());
    offer_products(&mut f).await;
    let alice = alice(&f).await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;

    let page = browser.get("/account/purchase/tool").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    for shown in [
        "<b>Perpetual licence</b>",
        "Yours for good, with 12 months of updates",
        "¥198.00",
        // Its date is when the updates end, not when the licence does.
        "<th>Updates until, if bought now</th>",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains("Renew updates"), "{text}");
    assert!(!text.contains("Paid until, if bought now"), "{text}");

    grant(&f, alice, "tool", "licence").await;
    let text = browser.get("/account/purchase/tool").await.text();
    for shown in ["<b>Renew updates: Perpetual licence</b>", "¥68.00"] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains("¥198.00"), "{text}");

    let text = browser.get("/account/products").await.text();
    assert!(text.contains("Perpetual licence, updates until"), "{text}");
    // No "ends soon" notice for a licence that does not end.
    assert!(!text.contains("This subscription ends within"), "{text}");
}

#[tokio::test]
async fn the_account_page_says_which_entitlement_grants_a_service() {
    let mut f = fixture().await;
    f.state.products = Arc::new(products());
    let alice = alice(&f).await;
    users::set_services(
        &f.state.db,
        &Username::new("alice").unwrap(),
        Services::NONE,
    )
    .await
    .unwrap();
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let text = browser.get("/account/").await.text();
    assert!(!text.contains("Through Plus until"), "{text}");

    grant(&f, alice, "plus", "month").await;
    let text = browser.get("/account/").await.text();
    assert!(
        text.contains("<span class=\"muted small\">Through Plus until "),
        "{text}"
    );
    // The web file UI opens with the grant.
    let files = browser.get("/apps/files/").await;
    assert_eq!(files.status, StatusCode::OK);
}
