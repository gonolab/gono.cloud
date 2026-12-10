//! What the account pages show of buying, through the router: coupons, upgrades and the free
//! trial on the purchase page, the account's orders and an order's page with its codes.

use std::sync::Arc;

use axum::http::StatusCode;
use gono_server_core::{
    Username, db,
    entitlements::{self, NewGrant, Source},
    orders::{self, Fulfilment, Kind, NewOrder},
    products::Products,
    refunds::{self, Effect, NewRefund},
    users,
};

use super::{Browser, Fixture, fixture, offer_products};

/// `example-app` in two tiers on sale in CNY, with a trial, add-on seats and a coupon.
pub(super) const REGISTRY: &str = r#"
[products.example-app]
name = "Example App"
name_zh = "示例应用"
class = "licence-only"
seats = 2

[products.example-app.tiers.basic]
rank = 1

[products.example-app.tiers.pro]
rank = 2
seats = 4

[products.example-app.plans.month]
tier = "basic"
months = 1
name = "Monthly"

[products.example-app.plans.year]
tier = "basic"
months = 12
name = "Yearly"

[products.example-app.plans.pro-month]
tier = "pro"
months = 1
name = "Pro monthly"

[products.example-app.plans.trial]
tier = "pro"
days = 7
trial = true
name = "Pro trial"

[products.example-app.sale.prices.CNY]
month = "10"
year = "100"
pro-month = "30"

[products.example-app.sale.seat_prices.CNY]
basic = "3"
pro = "6"

[products.example-app.coupons.spring]
percent_off = 20

[products.example-remote]
name = "Example Remote"
"#;

/// The fixture with licences on and [`REGISTRY`] on sale.
pub(super) async fn selling() -> Fixture {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    f.state.products = Arc::new(Products::from_toml(REGISTRY).unwrap());
    f
}

pub(super) async fn alice_id(f: &Fixture) -> i64 {
    users::get(&f.state.db, &Username::new("alice").unwrap())
        .await
        .unwrap()
        .id
}

/// A paid order of alice for `quantity` of `kind` of `plan`.
pub(super) async fn paid(f: &Fixture, kind: Kind, plan: &str, quantity: i64) -> orders::Order {
    let now = db::unix_now();
    let order = orders::create(
        &f.state.db,
        &f.state.products,
        &NewOrder {
            user_id: alice_id(f).await,
            product: "example-app",
            kind,
            plan,
            quantity,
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
    let Fulfilment::Paid { order, .. } = paid else {
        panic!("not paid: {paid:?}");
    };
    order
}

#[tokio::test]
async fn the_purchase_page_takes_coupons_offers_upgrades_and_the_trial() {
    let f = selling().await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;

    // A coupon lowers every plan it gives the lowest price to.
    let text = browser
        .get("/account/purchase/example-app?coupon=Spring")
        .await
        .text();
    for shown in [
        "Coupon Spring applied",
        "<b>¥8.00</b> <s class=\"muted\"><span class=\"sr-only\">Standard price </span>¥10.00</s> <span class=\"badge ok\">Coupon</span>",
        "<b>¥24.00</b>",
        "value=\"Spring\"",
        // No time yet: no upgrades, no add-on seats; the trial is on offer.
        "Start the free trial",
        "Try Pro trial free for 7 days, once per account.",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains("Upgrade now"), "{text}");
    assert!(!text.contains("Add-on seats:"), "{text}");
    let text = browser
        .get("/account/purchase/example-app?coupon=nope")
        .await
        .text();
    assert!(text.contains("This coupon does not exist"), "{text}");
    assert!(text.contains("<b>¥10.00</b>"), "{text}");

    // The trial starts once.
    let page = browser.get("/account/purchase/example-app").await;
    let csrf = page.field("name=\"csrf\" value=\"");
    let started = browser
        .post(
            "/account/purchase/example-app/trial",
            &[("csrf", &csrf), ("plan", "trial")],
        )
        .await;
    assert_eq!(started.status, StatusCode::SEE_OTHER);
    assert_eq!(started.location(), "/account/products?done=trial-started");
    let tab = browser.get(started.location()).await.text();
    assert!(tab.contains("Your free trial started."), "{tab}");
    assert!(tab.contains("Pro trial (free trial), paid until"), "{tab}");
    let again = browser
        .post(
            "/account/purchase/example-app/trial",
            &[("csrf", &csrf), ("plan", "trial")],
        )
        .await;
    assert_eq!(
        again.location(),
        "/account/purchase/example-app?failed=trial-used"
    );
    let text = browser.get(again.location()).await.text();
    // The trial was had: the page no longer offers it. A seat of the pro tier is on sale.
    assert!(!text.contains("Start the free trial"), "{text}");
    assert!(
        text.contains("Add-on seats: ¥6.00 per seat and month"),
        "{text}"
    );
    let unknown = browser
        .post(
            "/account/purchase/example-app/trial",
            &[("csrf", &csrf), ("plan", "month")],
        )
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_account_with_basic_time_sees_its_upgrades() {
    let f = selling().await;
    let alice = alice_id(&f).await;
    // A month of basic granted, not paid for: it gives no credit.
    entitlements::grant(
        &f.state.db,
        &f.state.products,
        alice,
        &NewGrant::of(
            f.state.products.find("example-app").unwrap(),
            f.state.products.plan("example-app", "month").unwrap().1,
            Source::Admin,
            gono_server_core::audit::Actor::Cli,
        ),
        db::unix_now(),
    )
    .await
    .unwrap();
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let text = browser.get("/account/purchase/example-app").await.text();
    for shown in [
        "Upgrade now",
        "<b>Upgrade to Pro monthly</b>",
        "Add-on seats: ¥3.00 per seat and month",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains(" credit</div>"), "{text}");

    // A month of basic paid for: what is left of the ¥10.00 counts toward the upgrade.
    paid(&f, Kind::Plan, "month", 1).await;
    let text = browser.get("/account/purchase/example-app").await.text();
    assert!(text.contains(" credit</div>"), "{text}");
    assert!(
        text.contains(
            "<s class=\"muted\"><span class=\"sr-only\">Standard price </span>¥30.00</s>"
        ),
        "{text}"
    );
}

#[tokio::test]
async fn the_products_tab_lists_orders_and_an_order_shows_its_codes() {
    let f = selling().await;
    let year = paid(&f, Kind::Plan, "year", 1).await;
    let gift = paid(&f, Kind::Codes, "month", 2).await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let tab = browser.get("/account/products").await.text();
    for shown in [
        "id=\"orders\"",
        &format!("href=\"/account/orders/{}\">#{}</a>", year.id, year.id),
        "Example App · Yearly",
        "Example App · 2 codes to give, Monthly",
        "¥100.00",
        "¥20.00",
        "<span class=\"badge ok\">Paid</span>",
    ] {
        assert!(tab.contains(shown), "{shown} is missing: {tab}");
    }

    let page = browser.get(&format!("/account/orders/{}", gift.id)).await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    let (codes, _) = gono_server_core::codes::of_order(&f.state.db, gift.id)
        .await
        .unwrap();
    assert_eq!(codes.len(), 2);
    for shown in [
        &format!("Order #{}", gift.id),
        "Codes to give",
        codes[0].code.as_str(),
        codes[1].code.as_str(),
        "Not redeemed",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }

    // A refund shows on the order's page; a full one disables the codes.
    refunds::refund(
        &f.state.db,
        &f.state.products,
        &NewRefund {
            order_id: gift.id,
            amount: 2000,
            effect: Effect::Full,
            reason: "asked",
            actor: gono_server_core::audit::Actor::Cli,
            origin: refunds::Origin::Admin,
            admin: None,
            channel_ref: None,
            client_ip: None,
        },
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap();
    let text = browser
        .get(&format!("/account/orders/{}", gift.id))
        .await
        .text();
    for shown in [
        "Refunded",
        "Refunded in full, the time taken back",
        "A refund disabled the codes nobody redeemed.",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }

    // No such order, or another account's: not found.
    for missing in ["/account/orders/999999", "/account/orders/nope"] {
        assert_eq!(browser.get(missing).await.status, StatusCode::NOT_FOUND);
    }
    // An order of another account, here one deleted since.
    sqlx::query("UPDATE orders SET user_id = ? WHERE id = ?")
        .bind(-7_i64)
        .bind(year.id)
        .execute(&f.state.db)
        .await
        .unwrap();
    assert_eq!(
        browser
            .get(&format!("/account/orders/{}", year.id))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}
