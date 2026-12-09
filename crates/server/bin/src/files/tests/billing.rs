//! Metered usage on the account page (`/account/billing`): credits bought on the purchase page,
//! the services they grant, usage charged to them, the ledger, and a postpaid bill paid on its
//! page through a payment channel.

use std::sync::Arc;

use axum::http::StatusCode;
use base64::Engine as _;
use gono_server_core::{
    audit::Actor,
    bills::{self, ISSUE_AFTER_SECS},
    credits, db,
    metering::{self, Count, HOUR, Meter},
    orders::{self, Status},
    products::Products,
    services::{Service, Services},
    users,
};
use gono_server_plugins::{Payment, Plugins, Set};

use super::{
    Browser, Fixture, Username, commerce::REGISTRY, fixture, offer_products, payments::Fake,
};

const GB: u64 = 1_000_000_000;

/// [`REGISTRY`] with meters that grant the web files and the relay, a credits plan, which
/// names no tier of the product's tiers (a top-up grants no time), and the channel `fake-pay`.
pub(super) fn registry() -> String {
    format!(
        "{}
[products.example-app.plans.credits-50]
credits = true
name = \"Credits ¥50\"

[products.example-app.sale]
channels = [\"fake-pay\"]
utc_offset = \"+08:00\"

[products.example-app.meters.relay_bytes]
unit = \"1 GB\"
included = \"10 GB\"
prices.CNY = \"0.80\"

[products.example-app.meters.requests]
unit = 10000
prices.CNY = \"0.01\"
",
        REGISTRY
            .replace(
                "[products.example-app.sale.prices.CNY]\n",
                "[products.example-app.sale.prices.CNY]\ncredits-50 = \"50\"\n",
            )
            .replace(
                "seats = 2\n",
                "seats = 2\nservices = [\"files\", \"relay\"]\n",
            )
    )
}

/// The products of [`registry`], sold through a fake channel.
pub(super) async fn metered(f: &mut Fixture) -> Arc<Fake> {
    f.state.products = Arc::new(Products::from_toml(&registry()).unwrap());
    metering::keep_services(&f.state.db, &f.state.products)
        .await
        .unwrap();
    let fake = Fake::new();
    let mut set = Set::default();
    set.payments
        .insert("fake-pay".to_owned(), Arc::clone(&fake) as Arc<dyn Payment>);
    set.currencies
        .insert("fake-pay".to_owned(), vec!["CNY".to_owned()]);
    f.state.plugins = Arc::new(Plugins::new(set));
    fake
}

/// The product with meters of [`registry`].
pub(super) const METERED: &str = "example-app";

/// Writes `amount` of `meter` for `user` in the hour starting at `hour`: of the relay for
/// relayed bytes, else of the web files.
pub(super) async fn count(f: &Fixture, user: i64, meter: Meter, hour: i64, amount: u64) {
    let service = match meter {
        Meter::RelayBytes => Service::Relay,
        _ => Service::Files,
    };
    metering::flush(
        &f.state.db,
        "test",
        hour,
        &[Count {
            user_id: user,
            service,
            product: METERED.into(),
            meter,
            amount,
        }],
    )
    .await
    .unwrap();
}

/// Two products with meters: `drive` meters the requests and downloads of WebDAV, `relay-pack`
/// the relay's traffic. Nothing meters the web file UI.
pub(super) const TWO_METERED: &str = r#"
[products.drive]
name = "Drive"
class = "licence-only"
services = ["webdav"]

[products.drive.plans.credits-10]
credits = true

[products.drive.sale.prices.CNY]
credits-10 = "10"

[products.drive.meters.requests]
unit = 10000
prices.CNY = "0.01"

[products.drive.meters.download_bytes]
unit = "1 GB"
prices.CNY = "0.50"

[products.relay-pack]
name = "Relay pack"
class = "licence-only"
services = ["relay"]

[products.relay-pack.plans.credits-10]
credits = true

[products.relay-pack.sale.prices.CNY]
credits-10 = "10"

[products.relay-pack.meters.relay_bytes]
unit = "1 GB"
prices.CNY = "0.80"
"#;

/// D45: each request of WebDAV (direct links and the API of the Nextcloud apps included) and of
/// the web file UI, and the bytes they send, count under the product with meters that grants
/// the service; a service no product meters counts nothing.
#[tokio::test]
async fn requests_and_downloads_count_for_the_product_that_meters_the_service() {
    let mut f = fixture().await;
    f.state.products = Arc::new(Products::from_toml(TWO_METERED).unwrap());
    let counters = metering::Counters::new(&f.state.products);
    f.state.metering = Some(counters.clone());
    let mut browser = Browser::new(&f.state);
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("alice:{}", f.device))
    );
    let put = browser
        .send(
            "PUT",
            "/remote.php/dav/files/alice/hello.txt",
            &[("Authorization", &basic)],
            axum::body::Body::from("hello, world"),
        )
        .await;
    assert!(put.status.is_success(), "{}", put.status);
    let got = browser
        .send(
            "GET",
            "/remote.php/dav/files/alice/hello.txt",
            &[("Authorization", &basic)],
            axum::body::Body::empty(),
        )
        .await;
    assert_eq!(got.status, StatusCode::OK);
    let user = browser
        .send(
            "GET",
            "/ocs/v2.php/cloud/user?format=json",
            &[("Authorization", &basic), ("OCS-APIRequest", "true")],
            axum::body::Body::empty(),
        )
        .await;
    assert_eq!(user.status, StatusCode::OK, "{}", user.text());
    // The web file UI is no product's: not counted.
    browser.sign_in().await;
    assert_eq!(
        browser.get("/apps/files/hello.txt?download").await.status,
        StatusCode::OK
    );

    let alice = super::commerce::alice_id(&f).await;
    let mut counts = counters.take();
    counts.sort_by_key(|count| count.meter.as_str());
    assert_eq!(
        counts,
        [
            Count {
                user_id: alice,
                service: Service::Webdav,
                product: "drive".into(),
                meter: Meter::DownloadBytes,
                amount: 12,
            },
            Count {
                user_id: alice,
                service: Service::Webdav,
                product: "drive".into(),
                meter: Meter::Requests,
                amount: 3,
            },
        ]
    );
}

/// D45: each product with meters is paid for on its own; the billing tab switches between them.
#[tokio::test]
async fn the_billing_tab_shows_each_product_with_meters() {
    let mut f = fixture().await;
    f.state.products = Arc::new(Products::from_toml(TWO_METERED).unwrap());
    metering::keep_services(&f.state.db, &f.state.products)
        .await
        .unwrap();
    let alice = super::commerce::alice_id(&f).await;
    credits::set_currency(
        &f.state.db,
        alice,
        "relay-pack",
        "CNY",
        Actor::Admin.into(),
        0,
    )
    .await
    .unwrap()
    .unwrap();
    credits::adjust(
        &f.state.db,
        alice,
        "relay-pack",
        700,
        Some("welcome"),
        Actor::Admin.into(),
        0,
    )
    .await
    .unwrap()
    .unwrap();
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;

    // The first product by default: no billing account of it yet.
    let text = browser.get("/account/billing").await.text();
    for shown in [
        "href=\"/account/billing?product=drive\" aria-current=\"page\">Drive</a>",
        "href=\"/account/billing?product=relay-pack\">Relay pack</a>",
        "No credits yet.",
        "Downloads",
        "Requests",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains("Relayed traffic"), "{text}");
    let text = browser
        .get("/account/billing?product=relay-pack")
        .await
        .text();
    for shown in [
        "href=\"/account/billing?product=relay-pack\" aria-current=\"page\">Relay pack</a>",
        "<b>¥7.00</b>",
        "welcome",
        "Relayed traffic",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains("Downloads"), "{text}");
    assert_eq!(
        browser.get("/account/billing?product=nope").await.status,
        StatusCode::NOT_FOUND
    );
}

/// Charges what ended by `at`.
async fn charge(f: &Fixture, at: i64) {
    metering::charge(&f.state.db, &f.state.products, at, 100)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_billing_tab_sells_credits_and_charges_usage_to_them() {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    // Not listed while the server meters nothing.
    let overview = browser.get("/account/").await.text();
    assert!(
        !overview.contains("href=\"/account/billing\""),
        "{overview}"
    );
    assert_eq!(
        browser.get("/account/billing").await.status,
        StatusCode::NOT_FOUND
    );

    let fake = metered(&mut f).await;
    // Without a switch, the web files wait for credits.
    let name = Username::new("alice").unwrap();
    users::set_services(&f.state.db, &name, Services::NONE)
        .await
        .unwrap();
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    assert_eq!(
        browser.get("/apps/files/").await.status,
        StatusCode::FORBIDDEN
    );
    let overview = browser.get("/account/").await.text();
    assert!(overview.contains("href=\"/account/billing\""), "{overview}");
    let page = browser.get("/account/billing").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    for shown in [
        "<title>Billing – Gono Cloud</title>",
        "No credits yet.",
        "href=\"/account/purchase/example-app?currency=CNY\"",
        "Relayed traffic",
        "¥0.80 per 1 GB",
        "10.0 GB a month included",
        "Requests",
        "¥0.01 per 10000",
        "No entries yet.",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    assert!(!text.contains("Download"), "{text}");

    // The purchase page lists the credits with the plans; the checkout says what they are.
    let purchase = browser.get("/account/purchase/example-app").await.text();
    assert!(
        purchase.contains("¥50.00 of credits for metered usage"),
        "{purchase}"
    );
    let checkout = browser
        .get("/account/purchase/example-app/checkout?kind=plan&plan=credits-50&currency=CNY")
        .await
        .text();
    assert!(
        checkout.contains("It adds ¥50.00 to this account&#39;s credits"),
        "{checkout}"
    );
    assert!(
        !checkout.contains("If paid now, it runs until"),
        "{checkout}"
    );
    let placed = browser
        .post(
            "/account/purchase/example-app/checkout",
            &[
                ("csrf", csrf.as_str()),
                ("kind", "plan"),
                ("plan", "credits-50"),
                ("currency", "CNY"),
                ("pay", "fake-pay:qr"),
            ],
        )
        .await;
    assert_eq!(placed.status, StatusCode::SEE_OTHER, "{}", placed.text());
    let order_page = placed.location().to_owned();
    fake.pay("tx-credits");
    let paid = browser
        .post(&format!("{order_page}/check"), &[("csrf", &csrf)])
        .await;
    assert_eq!(paid.location(), format!("{order_page}?done=paid"));
    // The credits grant the web files.
    assert_eq!(browser.get("/apps/files/").await.status, StatusCode::OK);

    // Usage before now is charged to them.
    let alice = super::commerce::alice_id(&f).await;
    let now = db::unix_now();
    let hour = metering::hour_of(now) - 2 * HOUR;
    count(&f, alice, Meter::RelayBytes, hour, 12 * GB).await;
    charge(&f, now).await;
    let account = credits::get(&f.state.db, alice, METERED)
        .await
        .unwrap()
        .unwrap();
    // 12 GB at ¥0.80, nothing included without a plan.
    assert_eq!(account.balance, 5000 - 960);

    let text = browser.get("/account/billing").await.text();
    for shown in [
        "Prepaid credits",
        "<b>¥40.40</b>",
        "Top-up",
        "+¥50.00",
        "Usage",
        "¥-9.60",
        &format!("href=\"{order_page}\""),
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    let month = metering::month_of(now, 8 * HOUR);
    if hour >= month.0 {
        assert!(text.contains("12.0 GB"), "{text}");
    }

    // Spent, the services fall to their free tier and the tab says so.
    count(&f, alice, Meter::RelayBytes, hour + HOUR, 60 * GB).await;
    charge(&f, now + HOUR).await;
    let text = browser.get("/account/billing").await.text();
    assert!(
        text.contains("Your credits are spent: metered services are at their free tier"),
        "{text}"
    );
    assert_eq!(
        browser.get("/apps/files/").await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_postpaid_bill_is_paid_on_its_page() {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    let fake = metered(&mut f).await;
    let alice = super::commerce::alice_id(&f).await;
    credits::set_currency(&f.state.db, alice, METERED, "CNY", Actor::Admin.into(), 0)
        .await
        .unwrap()
        .unwrap();
    credits::set_postpaid(
        &f.state.db,
        alice,
        METERED,
        true,
        None,
        Actor::Admin.into(),
        0,
    )
    .await
    .unwrap()
    .unwrap();
    // 12 GB relayed 40 days ago: last month's bill or the one before, issued since.
    let now = db::unix_now();
    let hour = metering::hour_of(now - 40 * 86_400);
    count(&f, alice, Meter::RelayBytes, hour, 12 * GB).await;
    charge(&f, hour + 3 * HOUR).await;
    let month = metering::month_of(hour, 8 * HOUR);
    let issued = bills::issue_due(
        &f.state.db,
        &f.state.products,
        7,
        month.1 + ISSUE_AFTER_SECS,
        100,
    )
    .await
    .unwrap();
    assert_eq!(issued.len(), 1);
    let bill = &issued[0];
    assert_eq!(bill.amount, 960);

    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let text = browser.get("/account/billing").await.text();
    let href = format!("/account/billing/bills/{}", bill.number);
    for shown in [
        "Postpaid, billed monthly",
        &format!("href=\"{href}\""),
        "<span class=\"badge warn\">To pay</span>",
        "¥9.60",
    ] {
        assert!(text.contains(shown), "{shown} is missing: {text}");
    }
    // No top-up for a postpaid account.
    assert!(!text.contains("/account/purchase/example-app"), "{text}");

    let page = browser.get(&href).await.text();
    for shown in [
        &format!("Bill {}", bill.number) as &str,
        "Relayed traffic",
        "12.0 GB",
        "value=\"fake-pay:qr\" checked",
        "Pay ¥9.60",
    ] {
        assert!(page.contains(shown), "{shown} is missing: {page}");
    }
    // Another account's bill is not found.
    assert_eq!(
        browser.get("/account/billing/bills/B1NOSUCH").await.status,
        StatusCode::NOT_FOUND
    );

    let pay = format!("{href}/pay");
    let refused = browser
        .post(&pay, &[("csrf", &csrf), ("pay", "nope")])
        .await;
    assert_eq!(refused.status, StatusCode::OK);
    assert!(refused.text().contains("flash bad"), "{}", refused.text());
    let placed = browser
        .post(&pay, &[("csrf", &csrf), ("pay", "fake-pay:qr")])
        .await;
    assert_eq!(placed.status, StatusCode::SEE_OTHER, "{}", placed.text());
    let order_page = placed.location().to_owned();
    let id: i64 = order_page.rsplit('/').next().unwrap().parse().unwrap();
    let order = orders::get(&f.state.db, id).await.unwrap().unwrap();
    assert_eq!(order.status, Status::Pending);
    assert_eq!(order.plan, bill.number);
    assert_eq!(order.amount, 960);
    let shown = browser.get(&order_page).await.text();
    assert!(shown.contains(&format!("Bill {}", bill.number)), "{shown}");

    fake.pay("tx-bill");
    let paid = browser
        .post(&format!("{order_page}/check"), &[("csrf", &csrf)])
        .await;
    assert_eq!(paid.location(), format!("{order_page}?done=paid"));
    let after = bills::by_number(&f.state.db, &bill.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.state, bills::State::Paid);
    assert_eq!(after.order_id, Some(id));
    let text = browser.get("/account/billing").await.text();
    assert!(
        text.contains("<span class=\"badge off\">Paid</span>"),
        "{text}"
    );
    // A paid bill has nothing to pay.
    let page = browser.get(&href).await.text();
    assert!(!page.contains("fake-pay:qr"), "{page}");
    let again = browser
        .post(&pay, &[("csrf", &csrf), ("pay", "fake-pay:qr")])
        .await;
    assert_eq!(again.location(), href);
}

/// D19: a deletion that comes due while a bill issued during the cooling-off period is unpaid
/// waits another cooling-off period, and the account is told; once the bill is paid, the
/// janitor deletes it.
#[tokio::test]
async fn a_due_deletion_waits_for_an_unpaid_bill() {
    use crate::{
        janitor::{DeletionNotices, Janitor},
        mail::MemoryMailer,
    };

    let f = fixture().await;
    let db = &f.state.db;
    let alice = users::get(db, &Username::new("alice").unwrap())
        .await
        .unwrap();
    sqlx::query("UPDATE users SET email = 'alice@example.com' WHERE id = ?")
        .bind(alice.id)
        .execute(db)
        .await
        .unwrap();
    let now = db::unix_now();
    let asked = now - users::DELETION_DELAY_SECS - 60;
    // Asked a week ago (an account an admin made cannot ask itself).
    let due = |at: i64| {
        sqlx::query("UPDATE users SET enabled = 0, deleting_at = ? WHERE id = ?")
            .bind(at)
            .bind(alice.id)
            .execute(db)
    };
    due(now - 60).await.unwrap();
    sqlx::query(
        "INSERT INTO bills (id, number, user_id, product, currency, period_start, period_end, \
         amount, state, issued_at, due_at, created_at, updated_at) \
         VALUES (1, 'B1ABCDEFGH', ?, 'example-app', 'CNY', ?, ?, 1000, 'issued', ?, ?, ?, ?)",
    )
    .bind(alice.id)
    .bind(asked)
    .bind(asked + HOUR)
    .bind(asked + HOUR)
    .bind(now + 86_400)
    .bind(asked)
    .bind(asked)
    .execute(db)
    .await
    .unwrap();
    let mailer = Arc::new(MemoryMailer::default());
    let janitor = Janitor {
        db: db.clone(),
        uploads: f.state.uploads.clone(),
        s3: None,
        layout: f.state.dav.fs().layout().clone(),
        deleted_retention_secs: 7 * 86_400,
        billing_retention_years: 10,
        reminders: None,
        quota: None,
        deletions: Some(DeletionNotices {
            mailer: mailer.clone(),
            base_url: super::ORIGIN.parse().unwrap(),
            utc_offset: 8 * 3600,
        }),
    };
    janitor.run_once().await;
    let waiting = users::by_id(db, alice.id).await.unwrap().unwrap();
    assert!(!waiting.enabled);
    let until = waiting.deleting_at.unwrap();
    assert!(until >= now + users::DELETION_DELAY_SECS, "{until}");
    let sent = mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "alice@example.com");
    assert!(sent[0].text.contains("B1ABCDEFGH"), "{}", sent[0].text);
    assert!(sent[0].text.contains("¥10.00"), "{}", sent[0].text);
    // It may still undo its request by signing in.
    assert!(
        users::cancel_deletion(db, alice.id, Actor::User, None, now)
            .await
            .unwrap()
    );
    // Paid, it asks again, and the deletion goes ahead when it is due.
    sqlx::query("UPDATE bills SET state = 'paid', paid_at = ? WHERE id = 1")
        .bind(now)
        .execute(db)
        .await
        .unwrap();
    due(now - 60).await.unwrap();
    janitor.run_once().await;
    assert!(users::by_id(db, alice.id).await.unwrap().is_none());
    assert_eq!(mailer.sent().len(), 1);
}
