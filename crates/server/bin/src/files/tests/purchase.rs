//! The purchase page (`/account/purchase/<product>`, `[sales.<product>]`) and the redeem link,
//! through the router.

use std::{collections::BTreeMap, sync::Arc};

use axum::{body::Body, http::StatusCode};
use gono_server_core::{
    Username,
    config::{OfferConfig, PlanPrices, SaleConfig},
    db,
    entitlements::Plan,
    orders::{self, Fulfilment, NewOrder},
    users,
};

use super::{Browser, Fixture, fixture, offer_products};

const DAY: i64 = 86_400;

/// Input Show's prices, with a launch offer from `starts` to `ends`.
fn sale(starts: i64, ends: i64) -> SaleConfig {
    SaleConfig {
        currency: "CNY".to_owned(),
        prices: PlanPrices {
            month: Some(2880),
            quarter: Some(6880),
            year: Some(19_880),
        },
        offer: Some(OfferConfig {
            starts,
            ends,
            month: None,
            quarter: Some(5880),
            year: Some(9880),
        }),
        terms_url: Some("https://input.show/terms".parse().unwrap()),
    }
}

fn sell(f: &mut Fixture, sale: SaleConfig) {
    f.state.sales = Arc::new(BTreeMap::from([("input-show".to_owned(), sale)]));
}

#[tokio::test]
async fn the_purchase_page_shows_what_the_account_pays() {
    let now = db::unix_now();
    let mut f = fixture().await;
    sell(&mut f, sale(now - DAY, now + 30 * DAY));
    // Not without licences.
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let page = browser.get("/account/purchase/input-show").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);

    offer_products(&mut f).await;
    let mut browser = Browser::new(&f.state);
    // Signed out, it signs in first and comes back.
    let page = browser.get("/account/purchase/input-show").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(
        page.location(),
        "/login?next=%2Faccount%2Fpurchase%2Finput-show"
    );
    browser.sign_in().await;
    let page = browser.get("/account/purchase/input-show").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    for shown in [
        "Buy Input Show",
        "No subscription",
        "Launch offer until",
        "¥28.80",
        "<b>¥58.80</b> <s class=\"muted\">¥68.80</s> <span class=\"badge ok\">Launch offer</span>",
        "<b>¥98.80</b> <s class=\"muted\">¥198.80</s>",
        "12 months",
        "Payment is not open on this server yet",
        "href=\"/account/redeem\"",
        "href=\"https://input.show/terms\"",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    // The month has no offer.
    assert!(!text.contains("<s class=\"muted\">¥28.80</s>"), "{text}");
    // The products tab links to it.
    let products = browser.get("/account/products").await.text();
    assert!(
        products.contains("href=\"/account/purchase/input-show\""),
        "{products}"
    );

    // Other products are not sold here.
    for other in ["desk-show", "no-such-product"] {
        let page = browser.get(&format!("/account/purchase/{other}")).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{other}");
    }

    // Inside WeChat's browser it asks for the user's own browser.
    let wechat = browser
        .send(
            "GET",
            "/account/purchase/input-show",
            &[(
                "User-Agent",
                "Mozilla/5.0 (iPhone) AppleWebKit/605.1.15 MicroMessenger/8.0.50",
            )],
            Body::empty(),
        )
        .await
        .text();
    assert!(
        wechat.contains("open this page in your browser"),
        "{wechat}"
    );
    assert!(!wechat.contains("Payment is not open"), "{wechat}");
}

#[tokio::test]
async fn an_account_keeps_the_offer_price_it_paid() {
    let now = db::unix_now();
    let mut f = fixture().await;
    offer_products(&mut f).await;
    let alice = users::get(&f.state.db, &Username::new("alice").unwrap())
        .await
        .unwrap()
        .id;
    // Alice bought a year at the offer price, which has ended since.
    let order = orders::create(
        &f.state.db,
        &NewOrder {
            user_id: alice,
            product: "input-show",
            plan: Plan::Year,
            channel: "wechat_pay",
            amount: 9880,
            currency: "CNY",
            offer: true,
        },
        now - 10 * DAY,
    )
    .await
    .unwrap();
    let paid = orders::fulfil(&f.state.db, order.id, "4200001", None, now - 10 * DAY)
        .await
        .unwrap();
    assert!(matches!(paid, Fulfilment::Paid { locked: true, .. }));
    sell(&mut f, sale(now - 60 * DAY, now - DAY));

    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let text = browser.get("/account/purchase/input-show").await.text();
    for shown in [
        "Yearly, paid until",
        "<b>¥98.80</b> <s class=\"muted\">¥198.80</s> <span class=\"badge ok\">Your price</span>",
        "Plans marked “Your price” keep the offer price",
        "<b>¥68.80</b>",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains("Launch offer"), "{text}");
}

#[tokio::test]
async fn the_redeem_link_leads_to_the_redeem_form() {
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    let reply = browser.get("/account/redeem").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location(), "/account/products#redeem-code");
}
