//! The purchase page (`/account/purchase/<product>`, `[products.<product>.sale]`) and the
//! redeem link, through the router.

use std::sync::Arc;

use axum::{body::Body, http::StatusCode};
use gono_server_core::{
    Username, db,
    orders::{self, Fulfilment, Kind, NewOrder},
    products::{self, Products},
    users,
};

use super::{Browser, Fixture, fixture, offer_products};

const DAY: i64 = 86_400;

/// The test products with `example-app` on sale: in CNY, then USD, with a launch offer from
/// `starts` to `ends`, its times given in `utc_offset`.
fn on_sale(starts: i64, ends: i64, utc_offset: &str) -> Products {
    let at = |secs| crate::files::view::when(crate::i18n::Lang::En, 0, secs).1;
    Products::from_toml(&format!(
        r#"{}
[products.example-app.sale]
terms_url = "https://app.example.com/terms"
utc_offset = "{utc_offset}"

[products.example-app.sale.prices.CNY]
month = "28.80"
quarter = "68.80"
year = "198.80"

[products.example-app.sale.prices.USD]
year = "29.99"

[products.example-app.sale.offer]
starts = {}
ends = {}

[products.example-app.sale.offer.prices.CNY]
quarter = "58.80"
year = "98.80"

[products.example-app.sale.offer.prices.USD]
year = "19.99"
"#,
        products::TESTING,
        at(starts),
        at(ends)
    ))
    .unwrap()
}

fn sell(f: &mut Fixture, products: Products) {
    f.state.products = Arc::new(products);
}

#[tokio::test]
async fn the_purchase_page_shows_what_the_account_pays() {
    let now = db::unix_now();
    let mut f = fixture().await;
    sell(&mut f, on_sale(now - DAY, now + 30 * DAY, "+00:00"));
    // Not without licences.
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let page = browser.get("/account/purchase/example-app").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);

    offer_products(&mut f).await;
    let mut browser = Browser::new(&f.state);
    // Signed out, it shows the prices, with a button to sign in and come back.
    let page = browser.get("/account/purchase/example-app").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    for shown in [
        // The tab title is the page's alone; the masthead shows the product's site name.
        "<title>Buy Example App</title>",
        "translate=\"no\">Example App Site</a>",
        "Launch offer prices until",
        // In the sale's time zone, which the script leaves as it is.
        "data-zoned>",
        " (UTC)</time>, standard prices after that. An account that bought a quarter or a year at the launch offer price",
        "<b>¥58.80</b> <s class=\"muted\"><span class=\"sr-only\">Standard price </span>¥68.80</s> <span class=\"badge ok\">Launch offer</span>",
        "href=\"/login?next=%2Faccount%2Fpurchase%2Fexample-app\"",
        "Sign in to buy",
        "href=\"https://app.example.com/terms\"",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    // Neither the account's subscription nor the account tabs, nor the other currency.
    for hidden in [
        "No subscription",
        "href=\"/account/products\"",
        "29.99",
        "Gono Cloud",
    ] {
        assert!(!text.contains(hidden), "{hidden} is shown: {text}");
    }
    browser.sign_in().await;
    let page = browser.get("/account/purchase/example-app").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    for shown in [
        "<title>Buy Example App</title>",
        "translate=\"no\">Example App Site</a>",
        "No subscription",
        "Launch offer prices until",
        "¥28.80",
        "<b>¥58.80</b> <s class=\"muted\"><span class=\"sr-only\">Standard price </span>¥68.80</s> <span class=\"badge ok\">Launch offer</span>",
        "<b>¥98.80</b> <s class=\"muted\"><span class=\"sr-only\">Standard price </span>¥198.80</s>",
        "12 months",
        "Payment is not open on this server yet",
        "href=\"/account/redeem\"",
        "href=\"https://app.example.com/terms\"",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    // The month has no offer.
    assert!(!text.contains("</span>¥28.80</s>"), "{text}");
    // The products tab links to it.
    let products = browser.get("/account/products").await.text();
    assert!(
        products.contains("href=\"/account/purchase/example-app\""),
        "{products}"
    );
    // Account pages keep the server's name.
    assert!(
        products.contains("<title>Products – Gono Cloud</title>"),
        "{products}"
    );

    // Other products are not sold here.
    for other in ["example-remote", "no-such-product"] {
        let page = browser.get(&format!("/account/purchase/{other}")).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{other}");
    }

    // Inside WeChat's browser it asks for the user's own browser.
    let wechat = browser
        .send(
            "GET",
            "/account/purchase/example-app",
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
    sell(&mut f, on_sale(now - 60 * DAY, now - DAY, "+00:00"));
    let order = orders::create(
        &f.state.db,
        &f.state.products,
        &NewOrder {
            user_id: alice,
            product: "example-app",
            kind: Kind::Plan,
            plan: "year",
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: "example-pay",
        },
        now - 10 * DAY,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(order.amount, 9880);
    let paid = orders::fulfil(
        &f.state.db,
        &f.state.products,
        order.id,
        "4200001",
        None,
        now - 10 * DAY,
    )
    .await
    .unwrap();
    assert!(matches!(paid, Fulfilment::Paid { locked: true, .. }));

    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let text = browser.get("/account/purchase/example-app").await.text();
    for shown in [
        "Yearly, paid until",
        "<b>¥98.80</b> <s class=\"muted\"><span class=\"sr-only\">Standard price </span>¥198.80</s> <span class=\"badge ok\">Your price</span>",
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

/// A device flow of `example-app`, and its page with `continue` set to `next` (encoded).
async fn device_flow(f: &Fixture, next: &str) -> (String, String) {
    use gono_server_core::{
        devices::{EndpointId, NewDevice},
        login_flows,
    };
    use secrecy::ExposeSecret as _;
    let new = NewDevice {
        endpoint_id: EndpointId([8; 32]),
        product: "example-app".to_owned(),
        platform: "windows".to_owned(),
        name: "Desk".to_owned(),
        version: String::new(),
    };
    let (flow, _) = login_flows::create_device(&f.state.db, &new, db::unix_now())
        .await
        .unwrap()
        .unwrap();
    let page = format!("/login/v2/flow/{}", flow.login_token.expose_secret());
    let encoded: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
    let with_continue = format!("{page}?continue={encoded}");
    (page, with_continue)
}

#[tokio::test]
async fn a_device_sign_in_goes_on_to_its_continue_page() {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    let (_, page) = device_flow(&f, "/account/purchase/example-app").await;
    let mut browser = Browser::new(&f.state);
    // Signed out: the sign-in form of the flow page comes back to it, `continue` and all.
    let form = browser.get(&page).await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.text());
    let csrf = form.field("name=\"csrf\" value=\"");
    let signed_in = browser
        .post(
            &page,
            &[
                ("csrf", &csrf),
                ("action", "login"),
                ("user", "alice"),
                ("password", super::ALICE_PASSWORD),
            ],
        )
        .await;
    assert_eq!(
        signed_in.status,
        StatusCode::SEE_OTHER,
        "{}",
        signed_in.text()
    );
    assert_eq!(signed_in.location(), page);
    let consent = browser.get(&page).await;
    let csrf = consent.field("name=\"csrf\" value=\"");
    let granted = browser
        .post(&page, &[("csrf", &csrf), ("action", "grant")])
        .await;
    assert_eq!(granted.status, StatusCode::SEE_OTHER, "{}", granted.text());
    assert_eq!(granted.location(), "/account/purchase/example-app");
}

#[tokio::test]
async fn continue_is_a_local_path_and_used_after_grant_only() {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    for wrong in [
        "//evil.example/account",
        "https://evil.example/",
        "/\\evil.example",
        "/account/\r\nSet-Cookie: x=1",
        "account/products",
        &format!("/{}", "a".repeat(1024)),
    ] {
        let (bare, page) = device_flow(&f, wrong).await;
        let mut browser = Browser::new(&f.state);
        browser.sign_in().await;
        let consent = browser.get(&page).await;
        assert_eq!(consent.status, StatusCode::OK, "{wrong:?}");
        let csrf = consent.field("name=\"csrf\" value=\"");
        let granted = browser
            .post(&page, &[("csrf", &csrf), ("action", "grant")])
            .await;
        assert_eq!(granted.status, StatusCode::SEE_OTHER, "{wrong:?}");
        // The flow page itself, which says that access was granted.
        assert_eq!(granted.location(), bare, "{wrong:?}");
    }

    // Cancelling shows the usual page.
    let (_, page) = device_flow(&f, "/account/purchase/example-app").await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let consent = browser.get(&page).await;
    let csrf = consent.field("name=\"csrf\" value=\"");
    let denied = browser
        .post(&page, &[("csrf", &csrf), ("action", "deny")])
        .await;
    assert_eq!(denied.status, StatusCode::OK, "{}", denied.text());
}

#[tokio::test]
async fn accounts_are_told_once_that_their_subscription_ends_soon() {
    use gono_server_core::{
        audit::Actor,
        entitlements::{self, NewGrant, Source},
        sales,
    };

    use crate::{
        janitor::{Janitor, Reminders},
        mail::MemoryMailer,
    };

    let now = db::unix_now();
    let mut f = fixture().await;
    offer_products(&mut f).await;
    sell(&mut f, on_sale(now - DAY, now + 30 * DAY, "+08:00"));
    let alice = users::get(&f.state.db, &Username::new("alice").unwrap())
        .await
        .unwrap()
        .id;
    // A month granted 27 days ago ends 1 to 4 days from now.
    let (entitlement, _) = entitlements::grant(
        &f.state.db,
        &f.state.products,
        alice,
        &NewGrant::of(
            f.state.products.find("example-app").unwrap(),
            f.state.products.plan("example-app", "month").unwrap().1,
            Source::Admin,
            Actor::Cli,
        ),
        now - 27 * DAY,
    )
    .await
    .unwrap();
    assert!(sales::ends_soon(entitlement.paid_until, now));

    // The products tab and the purchase page say so.
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    for page in ["/account/products", "/account/purchase/example-app"] {
        let text = browser.get(page).await.text();
        assert!(
            text.contains("This subscription ends within 5 days"),
            "{page}: {text}"
        );
    }

    let mailer = Arc::new(MemoryMailer::default());
    let janitor = Janitor {
        db: f.state.db.clone(),
        uploads: f.state.uploads.clone(),
        s3: None,
        layout: f.state.dav.fs().layout().clone(),
        deleted_retention_secs: 7 * DAY,
        billing_retention_years: 10,
        reminders: Some(Reminders {
            mailer: Some(mailer.clone()),
            base_url: super::ORIGIN.parse().unwrap(),
            products: f.state.products.clone(),
            plugins: f.state.plugins.clone(),
        }),
        quota: None,
        deletions: None,
    };
    let reminded_until = || async {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT reminded_until FROM entitlements WHERE user_id = ? AND product = ?",
        )
        .bind(alice)
        .bind("example-app")
        .fetch_one(&f.state.db)
        .await
        .unwrap()
    };

    // Without an address, only the pages tell; the end counts as told.
    janitor.run_once().await;
    assert!(mailer.sent().is_empty());
    assert_eq!(reminded_until().await, Some(entitlement.paid_until));

    // With one, a message that cannot be sent is tried again in the next pass.
    sqlx::query("UPDATE entitlements SET reminded_until = NULL WHERE user_id = ?")
        .bind(alice)
        .execute(&f.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET email = 'alice@example.com' WHERE id = ?")
        .bind(alice)
        .execute(&f.state.db)
        .await
        .unwrap();
    mailer.fail(true);
    janitor.run_once().await;
    assert_eq!(reminded_until().await, None);
    mailer.fail(false);
    janitor.run_once().await;
    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].to, "alice@example.com");
    assert!(
        sent[0].subject.contains("Example App"),
        "{}",
        sent[0].subject
    );
    for part in [
        "account alice at",
        "(UTC+08:00)",
        "/account/purchase/example-app",
    ] {
        assert!(sent[0].text.contains(part), "{part}: {}", sent[0].text);
    }
    assert_eq!(reminded_until().await, Some(entitlement.paid_until));
    // Once per end.
    janitor.run_once().await;
    assert_eq!(mailer.sent().len(), 1);

    // No reminders for what is not on sale.
    f.state.products = Arc::new(products::testing());
    sqlx::query("UPDATE entitlements SET reminded_until = NULL WHERE user_id = ?")
        .bind(alice)
        .execute(&f.state.db)
        .await
        .unwrap();
    let unsold = Janitor {
        reminders: Some(Reminders {
            mailer: Some(mailer.clone()),
            base_url: super::ORIGIN.parse().unwrap(),
            products: f.state.products.clone(),
            plugins: f.state.plugins.clone(),
        }),
        ..janitor.clone()
    };
    unsold.run_once().await;
    assert_eq!(mailer.sent().len(), 1);
}
