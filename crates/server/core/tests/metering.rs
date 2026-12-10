//! Metered usage, prepaid credits and postpaid bills against a real database (SQLite, or MySQL
//! with `GONO_TEST_MYSQL_URL`): counting and charging, included amounts, the fraction carried,
//! the services funded usage grants and the free tier, top-ups and their refunds, bills from
//! open to paid, several metered products side by side, and deleting an account.

use std::sync::{Arc, LazyLock};

use gono_server_core::{
    Username,
    audit::Actor,
    bills::{self, State},
    config::QuotaConfig,
    credits::{self, EntryKind, Limit},
    db::{self, Pool},
    deletion::{self, Blocker, Ending},
    devices,
    entitlements::{self, NewGrant, Source},
    events::{self, Event},
    mandates,
    metering::{self, Count, Counters, Meter},
    orders::{self, Fulfilment, Kind, NewOrder, Order},
    products::Products,
    quota::{self, Quotas, Reason},
    quotes::{self, Ask, Refusal},
    refunds::{self, Effect, NewRefund},
    services::{Service, Services},
    users::{self, NewUser},
};

const GB: u64 = 1_000_000_000;
const HOUR: i64 = 3600;
/// 2027-01-10 00:00 UTC, 08:00 in China.
const NOW: i64 = 1_799_539_200;
const PRODUCT: &str = "metered";

static PRODUCTS: LazyLock<Products> = LazyLock::new(|| Products::from_toml(METERED).unwrap());

/// The metered product and a membership (template T3) whose entitlement opens the web files.
static WITH_MEMBERSHIP: LazyLock<Products> = LazyLock::new(|| {
    Products::from_toml(&format!(
        r#"{METERED}
[products.membership]
name = "Membership"
class = "licence-only"
services = ["files"]

[products.membership.plans.year]
months = 12
"#
    ))
    .unwrap()
});

const METERED: &str = r#"
[products.metered]
name = "Metered"
class = "licence-only"
services = ["files", "webdav", "s3", "relay"]

[products.metered.plans.month]
months = 1

[products.metered.plans.credits-50]
credits = true

[products.metered.plans.credits-100]
credits = true

[products.metered.sale]
utc_offset = "+08:00"

[products.metered.sale.prices.CNY]
month = "10"
credits-50 = "50"
credits-100 = "100"

[products.metered.sale.prices.USD]
credits-50 = "8"

[products.metered.meters.relay_bytes]
unit = "1 GB"
included = "10 GB"
prices.CNY = "0.80"

[products.metered.meters.download_bytes]
unit = "1 GB"
prices.CNY = "0.50"

[products.metered.meters.storage_gb_days]
unit = "1 GB-day"
included = "1 GB-day"
prices.CNY = "0.24"

[products.metered.meters.requests]
unit = 10000
prices.CNY = "0.01"
"#;

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    metering::keep_services(&pool, &PRODUCTS).await.unwrap();
    (dir, pool)
}

/// A new account with every switch on.
async fn user(pool: &Pool, name: &str) -> i64 {
    user_with(pool, name, Services::ALL).await
}

/// A new account with the switches `services`.
async fn user_with(pool: &Pool, name: &str, services: Services) -> i64 {
    let username = Username::new(name).unwrap();
    users::create(
        pool,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: "x",
            is_admin: false,
            services,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

/// The services account `user_id` may use now.
async fn services(pool: &Pool, user_id: i64) -> Services {
    users::by_id(pool, user_id).await.unwrap().unwrap().services
}

/// Direct connections alone: the free tier of metered usage.
const FREE_TIER: Services = Services::NONE.with(Service::Direct, true);

/// Buys `plan` for `user_id` in `currency` at `at`, paid at once.
async fn buy(pool: &Pool, user_id: i64, plan: &str, currency: &str, at: i64) -> Order {
    let order = orders::create(
        pool,
        &PRODUCTS,
        &NewOrder {
            user_id,
            product: PRODUCT,
            kind: Kind::Plan,
            plan,
            quantity: 1,
            currency,
            coupon: None,
            channel: "example-pay",
        },
        at,
    )
    .await
    .unwrap()
    .unwrap();
    pay(pool, &order, at).await
}

async fn pay(pool: &Pool, order: &Order, at: i64) -> Order {
    match orders::fulfil(
        pool,
        &PRODUCTS,
        order.id,
        &format!("T-{}", order.id),
        None,
        at,
    )
    .await
    .unwrap()
    {
        Fulfilment::Paid { order, .. } => order,
        other => panic!("order {} not paid: {other:?}", order.id),
    }
}

/// Counts `amount` of `meter` of the metered product for `user_id` in the hour starting at
/// `hour`, by `instance`.
async fn count(pool: &Pool, instance: &str, hour: i64, user_id: i64, meter: Meter, amount: u64) {
    count_of(pool, PRODUCT, instance, hour, user_id, meter, amount).await;
}

/// Counts `amount` of `meter` of `product` for `user_id` in the hour starting at `hour`.
async fn count_of(
    pool: &Pool,
    product: &str,
    instance: &str,
    hour: i64,
    user_id: i64,
    meter: Meter,
    amount: u64,
) {
    let service = match meter {
        Meter::RelayBytes => Service::Relay,
        _ => Service::S3,
    };
    metering::flush(
        pool,
        instance,
        hour,
        &[Count {
            user_id,
            service,
            product: Arc::from(product),
            meter,
            amount,
        }],
    )
    .await
    .unwrap();
}

/// Charges what ended by `at`.
async fn charge(pool: &Pool, at: i64) -> metering::Charged {
    metering::charge(pool, &PRODUCTS, at, 100).await.unwrap()
}

/// When the hour starting at `hour` is charged.
fn after(hour: i64) -> i64 {
    hour + HOUR + metering::SETTLE_SECS
}

async fn balance(pool: &Pool, user_id: i64) -> i64 {
    credits::get(pool, user_id, PRODUCT)
        .await
        .unwrap()
        .unwrap()
        .balance
}

async fn limit(pool: &Pool, user_id: i64) -> Option<Limit> {
    credits::get(pool, user_id, PRODUCT)
        .await
        .unwrap()
        .and_then(|account| account.limit())
}

#[test]
fn meters_are_checked_with_their_sale() {
    let problems = |toml: &str| match Products::from_toml(toml) {
        Ok(_) => String::new(),
        Err(problems) => problems,
    };
    let base = "[products.m]\nname = \"M\"\nservices = [\"s3\", \"relay\"]\n\
                [products.m.plans.month]\nmonths = 1\n";
    assert!(
        problems(&format!(
            "{base}[products.m.meters.relay_bytes]\nunit = \"1 GB\"\nprices.CNY = \"1\"\n"
        ))
        .contains("meters need a sale")
    );
    let sale = "[products.m.sale.prices.CNY]\nmonth = \"1\"\n";
    assert!(
        problems(&format!(
            "{base}{sale}[products.m.meters.relay_bytes]\nunit = \"1 GB\"\nprices.USD = \"1\"\n"
        ))
        .contains("no price list in USD")
    );
    assert!(
        problems(&format!(
            "{base}{sale}[products.m.meters.bytes]\nunit = \"1 GB\"\nprices.CNY = \"1\"\n"
        ))
        .contains("the meters are")
    );
    assert!(
        problems(&format!(
            "{base}{sale}[products.m.meters.requests]\nunit = \"1 GB\"\nprices.CNY = \"1\"\n"
        ))
        .contains("number of requests")
    );
    assert!(
        problems(&format!(
            "{base}{sale}[products.m.plans.top-up]\ncredits = true\nmonths = 1\n"
        ))
        .contains("a credits plan gives credits")
    );
    assert!(
        problems(&format!(
            "{base}{sale}[products.m.plans.top-up]\ncredits = true\n"
        ))
        .contains("the product has no meters")
    );
    // Storage is priced and included in GB-days.
    assert!(
        problems(&format!(
            "{base}{sale}[products.m.meters.storage_gb_days]\nunit = \"1 GB\"\n\
             prices.CNY = \"1\"\n"
        ))
        .contains("GB-days")
    );
    let product = PRODUCTS.metered().next().unwrap();
    assert_eq!(product.meters.len(), 4);
    let relay = product.meter(Meter::RelayBytes).unwrap();
    assert_eq!(relay.unit_amount(), Some(GB));
    assert_eq!(relay.included_amount(), 10 * GB);
    assert_eq!(relay.price("CNY"), Some(80));
    let storage = product.meter(Meter::StorageGbDays).unwrap();
    assert_eq!(
        storage.unit_amount(),
        Some(24 * GB),
        "a GB stored for a day, in byte-hours"
    );
    assert_eq!(storage.included_amount(), 24 * GB);
}

#[tokio::test]
async fn credits_are_bought_not_granted_by_codes() {
    let (_dir, pool) = fixture().await;
    let refused = gono_server_core::codes::create(
        &pool,
        &PRODUCTS,
        &gono_server_core::codes::NewBatch {
            name: "top-ups",
            product: "metered",
            plan: "credits-50",
            size: 1,
            actor: Actor::Cli,
        },
        0,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refused, gono_server_core::Error::InvalidBatch(_)),
        "{refused}"
    );
}

#[tokio::test]
async fn credits_are_bought_in_one_currency_and_spent_on_usage() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    // Credits are bought by an account, one at a time, at the list price.
    let ask = |kind, currency| Ask {
        product: PRODUCT,
        kind,
        plan: "credits-50",
        quantity: 1,
        currency,
        coupon: None,
    };
    let quote = |user, ask| {
        let pool = pool.clone();
        async move {
            quotes::quote(&pool, &PRODUCTS, user, &ask, NOW)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        quote(None, ask(Kind::Plan, "CNY")).await,
        Err(Refusal::SignIn)
    );
    assert_eq!(
        quote(Some(alice), ask(Kind::Codes, "CNY")).await,
        Err(Refusal::NotSold)
    );
    let order = buy(&pool, alice, "credits-50", "CNY", NOW).await;
    assert!(!order.offer);
    assert_eq!(balance(&pool, alice).await, 5000);
    let account = credits::get(&pool, alice, PRODUCT).await.unwrap().unwrap();
    assert_eq!(account.currency, "CNY");
    assert!(!account.postpaid);
    // No time was granted.
    assert!(
        entitlements::list(&pool, &PRODUCTS, alice, NOW)
            .await
            .unwrap()
            .iter()
            .all(|entitlement| entitlement.paid_until <= NOW)
    );
    // The account's credits stay in CNY (D32).
    assert_eq!(
        quote(Some(alice), ask(Kind::Plan, "USD")).await,
        Err(Refusal::Currency)
    );

    // 3 GB relayed in an hour without a subscription: 3 × ¥0.80, all billable.
    let hour = metering::hour_of(NOW);
    count(&pool, "a", hour, alice, Meter::RelayBytes, GB).await;
    count(&pool, "b", hour, alice, Meter::RelayBytes, 2 * GB).await;
    // Not charged before the hour ended and settled.
    assert_eq!(charge(&pool, hour + HOUR).await.accounts, 0);
    let charged = charge(&pool, after(hour)).await;
    assert_eq!(charged.accounts, 1);
    assert!(charged.limited.is_empty());
    assert_eq!(balance(&pool, alice).await, 5000 - 240);
    // Charged once.
    assert_eq!(charge(&pool, after(hour) + HOUR).await.accounts, 0);
    assert_eq!(balance(&pool, alice).await, 4760);
    // Late counts of the hour are charged in the next run, the rest of the row stays charged.
    count(&pool, "a", hour, alice, Meter::RelayBytes, GB / 2).await;
    charge(&pool, after(hour) + HOUR).await;
    assert_eq!(balance(&pool, alice).await, 4760 - 40);

    let entries = credits::entries(&pool, alice, PRODUCT, None, 10)
        .await
        .unwrap();
    assert_eq!(
        entries.iter().map(|entry| entry.kind).collect::<Vec<_>>(),
        [EntryKind::Usage, EntryKind::Usage, EntryKind::TopUp]
    );
    assert_eq!(entries[1].amount, -240);
    assert_eq!(entries[1].hours, Some((hour, hour + HOUR)));
    assert_eq!(entries[0].balance, 4720);
    let totals = metering::totals(&pool, alice, PRODUCT, hour, hour + HOUR)
        .await
        .unwrap();
    assert_eq!(totals.len(), 1);
    assert_eq!(totals[0].used, 3_500_000_000);
    assert_eq!(totals[0].amount, 280);
    let hourly = metering::hourly(&pool, alice, PRODUCT, hour, 10)
        .await
        .unwrap();
    assert_eq!(hourly[0].amount, 3_500_000_000);
    assert_eq!(hourly[0].charged, 3_500_000_000);
}

#[tokio::test]
async fn credits_plans_never_renew_automatically() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    // Credits are bought once (D15): no auto-renewal charges a top-up.
    assert_eq!(
        mandates::renewal_price(&pool, &PRODUCTS, alice, PRODUCT, "credits-50", "CNY", NOW)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        mandates::renewal_price(&pool, &PRODUCTS, alice, PRODUCT, "month", "CNY", NOW)
            .await
            .unwrap(),
        Some(1000)
    );
}

#[tokio::test]
async fn subscriptions_include_usage_each_month_and_fractions_carry() {
    let (_dir, pool) = fixture().await;
    let bob = user(&pool, "bob").await;
    buy(&pool, bob, "credits-100", "CNY", NOW).await;
    buy(&pool, bob, "month", "CNY", NOW).await;
    let hour = metering::hour_of(NOW);
    // 12 GB of the month's 10 GB included: 2 GB billed.
    count(&pool, "a", hour, bob, Meter::RelayBytes, 12 * GB).await;
    charge(&pool, after(hour)).await;
    assert_eq!(balance(&pool, bob).await, 10_000 - 160);
    // The month's allowance is spent: the next hour is billed in full.
    count(&pool, "a", hour + HOUR, bob, Meter::RelayBytes, GB).await;
    charge(&pool, after(hour + HOUR)).await;
    assert_eq!(balance(&pool, bob).await, 10_000 - 240);
    let totals = metering::totals(&pool, bob, PRODUCT, hour, hour + 2 * HOUR)
        .await
        .unwrap();
    assert_eq!(totals[0].included, 10 * GB as i64);

    // Storage: a GB-day a month is included while entitled, the rest is charged by the
    // GB-day. 7 GB stored for four hours are 28 GB-hours: 24 included, 4 over, 4/24 of ¥0.24
    // = 4 fen.
    sqlx::query("INSERT INTO storage_usage (user_id, file_bytes) VALUES (?, ?)")
        .bind(bob)
        .bind(7 * GB as i64)
        .execute(&pool)
        .await
        .unwrap();
    for step in 0..4 {
        let sample = hour + (2 + step) * HOUR;
        assert_eq!(
            metering::sample_storage(&pool, &PRODUCTS, sample)
                .await
                .unwrap(),
            1
        );
        // Sampled once per hour.
        assert_eq!(
            metering::sample_storage(&pool, &PRODUCTS, sample)
                .await
                .unwrap(),
            0
        );
    }
    let sample = hour + 5 * HOUR;
    charge(&pool, after(sample)).await;
    assert_eq!(balance(&pool, bob).await, 10_000 - 240 - 4);
    let totals = metering::totals(&pool, bob, PRODUCT, hour, hour + 6 * HOUR)
        .await
        .unwrap();
    let storage = totals
        .iter()
        .find(|total| total.meter == Meter::StorageGbDays)
        .unwrap();
    assert_eq!(
        (storage.used, storage.included, storage.amount),
        (28 * GB as i64, 24 * GB as i64, 4)
    );
    assert_eq!(
        metering::format_usage(Meter::StorageGbDays, storage.used),
        "1.16 GB-days"
    );

    // A request costs a millionth of ¥0.01... the fraction carries to the next charge.
    for step in 0..3 {
        count(
            &pool,
            "a",
            sample + (step + 1) * HOUR,
            bob,
            Meter::Requests,
            4000,
        )
        .await;
        charge(&pool, after(sample + (step + 1) * HOUR)).await;
    }
    // 12,000 requests are 1.2 fen: 1 fen charged, 0.2 carried.
    assert_eq!(balance(&pool, bob).await, 10_000 - 240 - 4 - 1);
}

#[tokio::test]
async fn credits_grant_the_metered_services_until_they_are_spent() {
    let (_dir, pool) = fixture().await;
    let carol = user_with(&pool, "carol", Services::NONE).await;
    events::set_listeners(&pool, &[PRODUCT.to_owned()], NOW)
        .await
        .unwrap();
    // No switch, no credits: no service.
    assert_eq!(services(&pool, carol).await, Services::NONE);
    assert_eq!(
        devices::account_access(&pool, carol, false)
            .await
            .unwrap()
            .refusal,
        Some(devices::RemoteAccessRefusal::ServiceOff)
    );
    // Credits grant the metered product's services, the relay at the full rate included.
    let order = buy(&pool, carol, "credits-50", "CNY", NOW).await;
    assert_eq!(services(&pool, carol).await, Services::ALL);
    assert!(
        devices::account_access(&pool, carol, false)
            .await
            .unwrap()
            .full_relay
    );
    let hour = metering::hour_of(NOW);
    // ¥45 of downloads: the balance is low (below a fifth of ¥50), not spent.
    count(&pool, "a", hour, carol, Meter::DownloadBytes, 90 * GB).await;
    charge(&pool, after(hour)).await;
    assert_eq!(balance(&pool, carol).await, 500);
    assert_eq!(limit(&pool, carol).await, None);
    let account = credits::get(&pool, carol, PRODUCT).await.unwrap().unwrap();
    assert!(account.low());
    let queued = events::list(&pool, false, 10).await.unwrap();
    assert!(queued.iter().any(|queued| queued.event
        == Some(Event::CreditsLow {
            balance: 500,
            currency: "CNY".to_owned()
        })));
    let due = credits::due_notices(&pool, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].notice, credits::Notice::Low);
    credits::noticed(&pool, carol, PRODUCT, &due[0].notice, NOW)
        .await
        .unwrap();
    assert!(credits::due_notices(&pool, 10).await.unwrap().is_empty());

    // ¥6 more: the balance goes below zero, and the account falls to its free tier.
    count(
        &pool,
        "a",
        hour + HOUR,
        carol,
        Meter::DownloadBytes,
        12 * GB,
    )
    .await;
    let charged = charge(&pool, after(hour + HOUR)).await;
    assert_eq!(charged.limited, [(carol, PRODUCT.to_owned())]);
    assert_eq!(balance(&pool, carol).await, -100);
    assert_eq!(limit(&pool, carol).await, Some(Limit::Credits));
    // The free tier: direct connections with the relay at the limited rate, no file service.
    assert_eq!(services(&pool, carol).await, FREE_TIER);
    let access = devices::account_access(&pool, carol, false).await.unwrap();
    assert_eq!(access.refusal, None);
    assert!(!access.full_relay);
    let due = credits::due_notices(&pool, 10).await.unwrap();
    assert_eq!(due[0].notice, credits::Notice::Limited(Limit::Credits));
    // Storage is not sampled while limited: its files are closed, with the quota's grace.
    sqlx::query("INSERT INTO storage_usage (user_id, file_bytes) VALUES (?, ?)")
        .bind(carol)
        .bind(GB as i64)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        metering::sample_storage(&pool, &PRODUCTS, hour + 2 * HOUR)
            .await
            .unwrap(),
        0
    );
    let quotas = Quotas::new(
        pool.clone(),
        Arc::new(PRODUCTS.clone()),
        QuotaConfig {
            default: None,
            grace_days: 30,
        },
    );
    let reviewed = quota::review(&quotas, NOW + 2 * HOUR, 10).await.unwrap();
    assert_eq!(reviewed.started, 1);
    assert_eq!(reviewed.notices[0].grace.reason, Reason::Unfunded);
    // An admin's switch wins over the free tier, and keeps the files open.
    let name = Username::new("carol").unwrap();
    let files = Services::NONE.with(Service::Files, true);
    users::set_services(&pool, &name, files).await.unwrap();
    assert_eq!(
        services(&pool, carol).await,
        files.with(Service::Direct, true)
    );
    assert!(
        credits::unfunded_among(&pool, &[carol])
            .await
            .unwrap()
            .is_empty()
    );
    users::set_services(&pool, &name, Services::NONE)
        .await
        .unwrap();
    assert_eq!(
        credits::unfunded_among(&pool, &[carol]).await.unwrap(),
        [carol]
    );

    // Refunding the top-up in full takes its credits back.
    refunds::refund(
        &pool,
        &PRODUCTS,
        &NewRefund {
            order_id: order.id,
            amount: 5000,
            effect: Effect::Full,
            reason: "test",
            actor: Actor::Admin,
            origin: refunds::Origin::Admin,
            admin: None,
            client_ip: None,
            channel_ref: None,
        },
        NOW + 3 * HOUR,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(balance(&pool, carol).await, -5100);

    // A top-up that covers the debt lifts the limit at once.
    buy(&pool, carol, "credits-100", "CNY", NOW + 4 * HOUR).await;
    assert_eq!(balance(&pool, carol).await, 4900);
    assert_eq!(limit(&pool, carol).await, None);
    assert_eq!(services(&pool, carol).await, Services::ALL);
    assert!(
        devices::account_access(&pool, carol, false)
            .await
            .unwrap()
            .full_relay
    );
    // The files are open again: the grace period ends.
    let reviewed = quota::review(&quotas, NOW + 4 * HOUR, 10).await.unwrap();
    assert_eq!(reviewed.cleared, 1);
    // Admins adjust, audited; a shrinking refund takes credits back in proportion.
    let entry = credits::adjust(
        &pool,
        carol,
        PRODUCT,
        -900,
        Some("goodwill"),
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(entry.balance, 4000);
    assert_eq!(
        credits::adjust(&pool, carol, PRODUCT, 0, None, Actor::Admin.into(), NOW)
            .await
            .unwrap(),
        Err(credits::Refused::Amount)
    );
}

#[tokio::test]
async fn postpaid_usage_is_billed_monthly_up_to_the_cap() {
    let (_dir, pool) = fixture().await;
    let dave = user_with(&pool, "dave", Services::NONE).await;
    let products = &*PRODUCTS;
    assert_eq!(
        credits::set_postpaid(
            &pool,
            dave,
            PRODUCT,
            true,
            Some(1000),
            Actor::Admin.into(),
            NOW
        )
        .await
        .unwrap(),
        Err(credits::Refused::NoAccount)
    );
    credits::set_currency(&pool, dave, PRODUCT, "CNY", Actor::Admin.into(), NOW)
        .await
        .unwrap()
        .unwrap();
    // A billing account without credits has the free tier only.
    assert_eq!(services(&pool, dave).await, FREE_TIER);
    credits::set_postpaid(
        &pool,
        dave,
        PRODUCT,
        true,
        Some(1000),
        Actor::Admin.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    // Paying afterwards grants the metered services.
    assert_eq!(services(&pool, dave).await, Services::ALL);
    let hour = metering::hour_of(NOW);
    // ¥8 of relaying: on the month's bill, not the credits.
    count(&pool, "a", hour, dave, Meter::RelayBytes, 10 * GB).await;
    charge(&pool, after(hour)).await;
    assert_eq!(balance(&pool, dave).await, 0);
    let bill = bills::of_user(&pool, dave, Some(PRODUCT), 10)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(bill.product, PRODUCT);
    assert_eq!(bill.state, State::Open);
    assert_eq!(bill.amount, 800);
    // The month runs in China's time: from 2027-01-01 00:00 +08:00.
    let (start, end) = metering::month_of(NOW, 8 * HOUR);
    assert_eq!((bill.period_start, bill.period_end), (start, end));
    assert_eq!(limit(&pool, dave).await, None);
    // ¥4 more: ¥2 is billed up to the cap, ¥2 forgiven, and the account is limited.
    count(&pool, "a", hour + HOUR, dave, Meter::RelayBytes, 5 * GB).await;
    let charged = charge(&pool, after(hour + HOUR)).await;
    assert_eq!(charged.limited, [(dave, PRODUCT.to_owned())]);
    let bill = bills::get(&pool, bill.id).await.unwrap().unwrap();
    assert_eq!((bill.amount, bill.forgiven), (1000, 200));
    assert_eq!(limit(&pool, dave).await, Some(Limit::Cap));
    assert_eq!(services(&pool, dave).await, FREE_TIER);
    // Raising the cap lifts it.
    credits::set_postpaid(
        &pool,
        dave,
        PRODUCT,
        true,
        Some(5000),
        Actor::Admin.into(),
        NOW + 2 * HOUR,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(limit(&pool, dave).await, None);
    assert_eq!(services(&pool, dave).await, Services::ALL);
    let lines = bills::lines(&pool, bill.id).await.unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].amount, 1200);

    // Unpaid bills block the account's own deletion; issued after the month and due later.
    assert!(
        bills::issue_due(&pool, products, 7, end, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let issued_at = end + bills::ISSUE_AFTER_SECS;
    let issued = bills::issue_due(&pool, products, 7, issued_at, 10)
        .await
        .unwrap();
    assert_eq!(issued.len(), 1);
    assert_eq!(issued[0].due_at, Some(issued_at + 7 * 86_400));
    let review = deletion::review(&pool, products, dave, 10, issued_at)
        .await
        .unwrap();
    assert_eq!(
        review.blockers,
        [Blocker::UnpaidBill {
            number: bill.number.clone(),
            amount: 1000,
            currency: "CNY".to_owned()
        }]
    );
    let notices = bills::due_notices(&pool, issued_at, 10).await.unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].1, bills::Notice::Issued);
    bills::noticed(&pool, bill.id, bills::Notice::Issued, issued_at)
        .await
        .unwrap();
    let reminded = issued_at + 6 * 86_400 + 1;
    assert_eq!(
        bills::due_notices(&pool, reminded, 10).await.unwrap()[0].1,
        bills::Notice::Due
    );
    // Late usage of the issued month goes on the next month's bill.
    count(&pool, "a", end - HOUR, dave, Meter::RelayBytes, GB).await;
    charge(&pool, issued_at + HOUR).await;
    let next = bills::of_user(&pool, dave, None, 10).await.unwrap();
    assert_eq!(next[0].period_start, end);
    assert_eq!(next[0].amount, 80);

    // Overdue: the account falls to its free tier until the bill is paid.
    let overdue_at = issued_at + 7 * 86_400;
    let overdue = bills::mark_overdue(&pool, products, overdue_at, 10)
        .await
        .unwrap();
    assert_eq!(overdue.len(), 1);
    assert_eq!(limit(&pool, dave).await, Some(Limit::Overdue));
    assert_eq!(services(&pool, dave).await, FREE_TIER);
    assert_eq!(
        bills::due_notices(&pool, overdue_at, 10).await.unwrap()[0].1,
        bills::Notice::Overdue
    );
    let order = bills::order(
        &pool,
        products,
        dave,
        &bill.number,
        "example-pay",
        None,
        overdue_at,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        (order.amount, order.plan.as_str()),
        (1000, bill.number.as_str())
    );
    assert_eq!(
        bills::order(
            &pool,
            products,
            dave,
            "B1NOPE",
            "example-pay",
            None,
            overdue_at
        )
        .await
        .unwrap(),
        Err(bills::Refused::NotFound)
    );
    pay(&pool, &order, overdue_at + 60).await;
    let paid = bills::get(&pool, bill.id).await.unwrap().unwrap();
    assert_eq!(paid.state, State::Paid);
    assert_eq!(paid.order_id, Some(order.id));
    assert_eq!(limit(&pool, dave).await, None);
    assert_eq!(services(&pool, dave).await, Services::ALL);
    assert!(
        bills::order(
            &pool,
            products,
            dave,
            &bill.number,
            "example-pay",
            None,
            overdue_at
        )
        .await
        .unwrap()
        .is_err()
    );
    // A full refund of the payment reopens the bill, overdue again.
    refunds::refund(
        &pool,
        products,
        &NewRefund {
            order_id: order.id,
            amount: 1000,
            effect: Effect::Full,
            reason: "test",
            actor: Actor::Admin,
            origin: refunds::Origin::Admin,
            admin: None,
            client_ip: None,
            channel_ref: None,
        },
        overdue_at + 120,
    )
    .await
    .unwrap()
    .unwrap();
    let reopened = bills::get(&pool, bill.id).await.unwrap().unwrap();
    assert_eq!(reopened.state, State::Overdue);
    assert_eq!(limit(&pool, dave).await, Some(Limit::Overdue));
    // An admin's switch keeps a service whatever is owed.
    let name = Username::new("dave").unwrap();
    users::set_services(&pool, &name, Services::NONE.with(Service::Relay, true))
        .await
        .unwrap();
    assert!(
        devices::account_access(&pool, dave, false)
            .await
            .unwrap()
            .full_relay
    );
    // The currency stays while a bill is owed.
    assert_eq!(
        credits::set_currency(&pool, dave, PRODUCT, "USD", Actor::Admin.into(), overdue_at)
            .await
            .unwrap(),
        Err(credits::Refused::InUse)
    );
}

/// An overdue bill downgrades what metered usage grants only (D15, design 6.2): what an
/// entitlement grants stays open, so the account keeps its files and no grace period starts.
#[tokio::test]
async fn a_cap_reached_in_one_month_is_lifted_in_the_next() {
    let (_dir, pool) = fixture().await;
    let dave = user_with(&pool, "dave", Services::NONE).await;
    let erin = user_with(&pool, "erin", Services::NONE).await;
    for user_id in [dave, erin] {
        credits::set_currency(&pool, user_id, PRODUCT, "CNY", Actor::Admin.into(), NOW)
            .await
            .unwrap()
            .unwrap();
        credits::set_postpaid(
            &pool,
            user_id,
            PRODUCT,
            true,
            Some(1000),
            Actor::Admin.into(),
            NOW,
        )
        .await
        .unwrap()
        .unwrap();
    }
    // Dave's ¥12 of relaying reaches his ¥10 cap: limited for the rest of the month.
    let hour = metering::hour_of(NOW);
    count(&pool, "a", hour, dave, Meter::RelayBytes, 15 * GB).await;
    count(&pool, "a", hour, erin, Meter::RelayBytes, GB).await;
    charge(&pool, after(hour)).await;
    assert_eq!(limit(&pool, dave).await, Some(Limit::Cap));
    assert_eq!(services(&pool, dave).await, FREE_TIER);
    let (_, end) = metering::month_of(NOW, 8 * HOUR);
    assert!(credits::lift_caps(&pool, end - 1).await.unwrap().is_empty());
    assert_eq!(limit(&pool, dave).await, Some(Limit::Cap));

    // The next month gives the cap back, though his closed services used nothing to charge.
    assert_eq!(
        credits::lift_caps(&pool, end).await.unwrap(),
        [(dave, PRODUCT.to_owned())]
    );
    assert_eq!(limit(&pool, dave).await, None);
    assert_eq!(services(&pool, dave).await, Services::ALL);
    assert!(credits::lift_caps(&pool, end).await.unwrap().is_empty());
}

#[tokio::test]
async fn overdue_bills_leave_what_entitlements_grant() {
    let (_dir, pool) = fixture().await;
    let products = &*WITH_MEMBERSHIP;
    let frank = user_with(&pool, "frank", Services::NONE).await;
    let (product, plan) = products.plan("membership", "year").unwrap();
    entitlements::grant(
        &pool,
        products,
        frank,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    let membership = Services::NONE.with(Service::Files, true);
    assert_eq!(services(&pool, frank).await, membership);
    credits::set_currency(&pool, frank, PRODUCT, "CNY", Actor::Admin.into(), NOW)
        .await
        .unwrap()
        .unwrap();
    credits::set_postpaid(&pool, frank, PRODUCT, true, None, Actor::Admin.into(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(services(&pool, frank).await, Services::ALL);
    let hour = metering::hour_of(NOW);
    count(&pool, "a", hour, frank, Meter::RelayBytes, 10 * GB).await;
    charge(&pool, after(hour)).await;
    let (_, end) = metering::month_of(NOW, 8 * HOUR);
    let issued_at = end + bills::ISSUE_AFTER_SECS;
    bills::issue_due(&pool, products, 7, issued_at, 10)
        .await
        .unwrap();
    let overdue_at = issued_at + 7 * 86_400;
    let overdue = bills::mark_overdue(&pool, products, overdue_at, 10)
        .await
        .unwrap();
    assert_eq!(overdue.len(), 1);
    assert_eq!(limit(&pool, frank).await, Some(Limit::Overdue));
    // The metered services fall to their free tier; the membership's files stay.
    assert_eq!(
        services(&pool, frank).await,
        membership.with(Service::Direct, true)
    );
    assert!(
        credits::unfunded_among(&pool, &[frank])
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("INSERT INTO storage_usage (user_id, file_bytes) VALUES (?, ?)")
        .bind(frank)
        .bind(GB as i64)
        .execute(&pool)
        .await
        .unwrap();
    let quotas = Quotas::new(
        pool.clone(),
        Arc::new(products.clone()),
        QuotaConfig {
            default: None,
            grace_days: 30,
        },
    );
    let reviewed = quota::review(&quotas, overdue_at + HOUR, 10).await.unwrap();
    assert_eq!(reviewed.started, 0, "{reviewed:?}");
}

/// Two products with meters (D45): a drive, which meters the file services' usage and storage,
/// and a relay pack, which meters the relay's traffic, each paid for on its own.
const TWO_METERED: &str = r#"
[products.drive]
name = "Drive"
class = "licence-only"
services = ["files", "webdav", "s3"]

[products.drive.plans.credits-50]
credits = true

[products.drive.sale.prices.CNY]
credits-50 = "50"

[products.drive.meters.download_bytes]
unit = "1 GB"
prices.CNY = "0.50"

[products.drive.meters.storage_gb_days]
unit = "1 GB-day"
prices.CNY = "0.24"

[products.relay-pack]
name = "Relay pack"
class = "licence-only"
services = ["relay"]

[products.relay-pack.plans.credits-10]
credits = true

[products.relay-pack.sale.prices.USD]
credits-10 = "10"

[products.relay-pack.meters.relay_bytes]
unit = "1 GB"
prices.USD = "1"
"#;

#[test]
fn usage_is_metered_by_one_product() {
    let products = Products::from_toml(TWO_METERED).unwrap();
    let slug = |service| {
        products
            .metering(service)
            .map(|product| product.slug.as_str())
    };
    assert_eq!(slug(Service::S3), Some("drive"));
    assert_eq!(slug(Service::Webdav), Some("drive"));
    assert_eq!(slug(Service::Relay), Some("relay-pack"));
    assert_eq!(slug(Service::Direct), None);
    assert_eq!(
        products
            .metering_storage()
            .map(|product| product.slug.as_str()),
        Some("drive")
    );
    let counters = Counters::new(&products);
    assert!(counters.counts(Service::Files, Meter::DownloadBytes));
    assert!(counters.counts(Service::Relay, Meter::RelayBytes));
    // The drive does not meter requests; the relay pack meters no download.
    assert!(!counters.counts(Service::S3, Meter::Requests));
    assert!(!counters.counts(Service::Relay, Meter::DownloadBytes));

    let problems = |toml: &str| match Products::from_toml(toml) {
        Ok(_) => String::new(),
        Err(problems) => problems,
    };
    // Two products with meters may not grant the same metered service, nor both meter storage.
    let third = "[products.s3-pack]\nname = \"S\"\nservices = [\"s3\"]\n\
                 [products.s3-pack.plans.month]\nmonths = 1\n\
                 [products.s3-pack.sale.prices.CNY]\nmonth = \"1\"\n";
    let overlap = problems(&format!(
        "{TWO_METERED}{third}[products.s3-pack.meters.requests]\nunit = 100\n\
         prices.CNY = \"1\"\n"
    ));
    assert!(overlap.contains("drive, s3-pack have meters and grant the service s3"));
    let relay_too = problems(&TWO_METERED.replace(
        "services = [\"files\", \"webdav\", \"s3\"]",
        "services = [\"files\", \"relay\"]",
    ));
    assert!(relay_too.contains("grant the service relay"));
    let storage = problems(&format!(
        "{TWO_METERED}[products.relay-pack.meters.storage_gb_days]\nunit = \"1 GB-day\"\n\
         prices.USD = \"1\"\n"
    ));
    assert!(
        storage.contains("only one product may meter it"),
        "{storage}"
    );
    // A meter counts the usage of services its product grants.
    let elsewhere = problems(&format!(
        "{TWO_METERED}[products.relay-pack.meters.download_bytes]\nunit = \"1 GB\"\n\
         prices.USD = \"1\"\n"
    ));
    assert!(
        elsewhere.contains("[products.relay-pack.meters.download_bytes]: a product meters"),
        "{elsewhere}"
    );
    // Direct connections are not metered: two products may grant them.
    assert!(
        problems(&TWO_METERED.replace(
            "services = [\"files\", \"webdav\", \"s3\"]",
            "services = [\"files\", \"direct\"]",
        ))
        .is_empty()
    );
}

#[tokio::test]
async fn several_products_charge_and_grant_on_their_own() {
    static TWO: LazyLock<Products> = LazyLock::new(|| Products::from_toml(TWO_METERED).unwrap());
    let products = &*TWO;
    let (_dir, pool) = fixture().await;
    metering::keep_services(&pool, products).await.unwrap();
    let buy = |user_id, product: &'static str, plan: &'static str, currency: &'static str| {
        let pool = pool.clone();
        async move {
            let order = orders::create(
                &pool,
                products,
                &NewOrder {
                    user_id,
                    product,
                    kind: Kind::Plan,
                    plan,
                    quantity: 1,
                    currency,
                    coupon: None,
                    channel: "example-pay",
                },
                NOW,
            )
            .await
            .unwrap()
            .unwrap();
            orders::fulfil(
                &pool,
                products,
                order.id,
                &format!("T-{}", order.id),
                None,
                NOW,
            )
            .await
            .unwrap();
        }
    };
    let account = |user_id, product: &'static str| {
        let pool = pool.clone();
        async move {
            credits::get(&pool, user_id, product)
                .await
                .unwrap()
                .unwrap()
        }
    };
    let carol = user_with(&pool, "carol", Services::NONE).await;
    // Each product's credits grant its own services, in its own currency.
    buy(carol, "drive", "credits-50", "CNY").await;
    let drive = of(&[Service::Files, Service::Webdav, Service::S3]);
    assert_eq!(services(&pool, carol).await, drive);
    buy(carol, "relay-pack", "credits-10", "USD").await;
    assert_eq!(services(&pool, carol).await, Services::ALL);
    assert_eq!(account(carol, "drive").await.currency, "CNY");
    assert_eq!(account(carol, "relay-pack").await.currency, "USD");

    // Each product charges what it meters on its own credits.
    let hour = metering::hour_of(NOW);
    count_of(
        &pool,
        "drive",
        "a",
        hour,
        carol,
        Meter::DownloadBytes,
        10 * GB,
    )
    .await;
    count_of(
        &pool,
        "relay-pack",
        "a",
        hour,
        carol,
        Meter::RelayBytes,
        2 * GB,
    )
    .await;
    sqlx::query("INSERT INTO storage_usage (user_id, file_bytes) VALUES (?, ?)")
        .bind(carol)
        .bind(GB as i64)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        metering::sample_storage(&pool, products, hour)
            .await
            .unwrap(),
        1
    );
    let charged = metering::charge(&pool, products, after(hour), 100)
        .await
        .unwrap();
    assert_eq!(charged.accounts, 1);
    // ¥5 of downloads and a GB stored for an hour (1 fen); $2 of relaying.
    assert_eq!(account(carol, "drive").await.balance, 5000 - 500 - 1);
    assert_eq!(account(carol, "relay-pack").await.balance, 1000 - 200);
    let totals = metering::totals(&pool, carol, "relay-pack", hour, hour + HOUR)
        .await
        .unwrap();
    assert_eq!(
        totals.iter().map(|total| total.meter).collect::<Vec<_>>(),
        [Meter::RelayBytes]
    );
    // Each product lists its own hours: the drive's rows of that hour take none of them.
    let hourly = metering::hourly(&pool, carol, "relay-pack", hour, 1)
        .await
        .unwrap();
    assert_eq!(
        hourly,
        [metering::Hourly {
            meter: Meter::RelayBytes,
            hour,
            amount: 2 * GB as i64,
            charged: 2 * GB as i64,
        }]
    );
    let entries = credits::entries(&pool, carol, "drive", None, 10)
        .await
        .unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|entry| entry.product == "drive"));

    // Spent relay credits take the relay to its limited rate; the drive's services stay.
    count_of(
        &pool,
        "relay-pack",
        "a",
        hour + HOUR,
        carol,
        Meter::RelayBytes,
        9 * GB,
    )
    .await;
    let charged = metering::charge(&pool, products, after(hour + HOUR), 100)
        .await
        .unwrap();
    assert_eq!(charged.limited, [(carol, "relay-pack".to_owned())]);
    assert_eq!(
        account(carol, "relay-pack").await.limit(),
        Some(Limit::Credits)
    );
    assert_eq!(account(carol, "drive").await.limit(), None);
    assert_eq!(
        services(&pool, carol).await,
        drive.with(Service::Direct, true)
    );
    assert!(
        credits::unfunded_among(&pool, &[carol])
            .await
            .unwrap()
            .is_empty()
    );

    // Postpaid terms, caps and overdue bills are per product too.
    let dave = user_with(&pool, "dave", Services::NONE).await;
    for (product, currency) in [("drive", "CNY"), ("relay-pack", "USD")] {
        credits::set_currency(&pool, dave, product, currency, Actor::Admin.into(), NOW)
            .await
            .unwrap()
            .unwrap();
        credits::set_postpaid(&pool, dave, product, true, None, Actor::Admin.into(), NOW)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(services(&pool, dave).await, Services::ALL);
    count_of(
        &pool,
        "relay-pack",
        "a",
        hour,
        dave,
        Meter::RelayBytes,
        3 * GB,
    )
    .await;
    metering::charge(&pool, products, after(hour + HOUR), 100)
        .await
        .unwrap();
    assert!(
        bills::of_user(&pool, dave, Some("drive"), 10)
            .await
            .unwrap()
            .is_empty()
    );
    let bill = bills::of_user(&pool, dave, Some("relay-pack"), 10)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        (bill.product.as_str(), bill.amount, bill.currency.as_str()),
        ("relay-pack", 300, "USD")
    );
    // The relay pack's month is in UTC: its sale has no offset.
    let (_, end) = metering::month_of(NOW, 0);
    let issued_at = end + bills::ISSUE_AFTER_SECS;
    let issued = bills::issue_due(&pool, products, 7, issued_at, 10)
        .await
        .unwrap();
    assert_eq!(issued.len(), 1);
    let overdue_at = issued_at + 7 * 86_400;
    bills::mark_overdue(&pool, products, overdue_at, 10)
        .await
        .unwrap();
    assert_eq!(
        account(dave, "relay-pack").await.limit(),
        Some(Limit::Overdue)
    );
    assert_eq!(account(dave, "drive").await.limit(), None);
    // The overdue relay bill takes the relay down; the drive's services stay.
    assert_eq!(
        services(&pool, dave).await,
        drive.with(Service::Direct, true)
    );
    let review = deletion::review(&pool, products, dave, 10, overdue_at)
        .await
        .unwrap();
    assert_eq!(review.blockers.len(), 1);
    // Deleting carol forfeits the drive's credits only: the relay pack's are spent.
    let review = deletion::review(&pool, products, carol, 10, NOW)
        .await
        .unwrap();
    let credits: Vec<&Ending> = review
        .endings
        .iter()
        .filter(|ending| matches!(ending, Ending::Credits { .. }))
        .collect();
    assert_eq!(
        credits,
        [&Ending::Credits {
            product: "drive".to_owned(),
            balance: 4499,
            currency: "CNY".to_owned()
        }]
    );
}

/// Services of `list`.
fn of(list: &[Service]) -> Services {
    list.iter().fold(Services::NONE, |services, service| {
        services.with(*service, true)
    })
}

#[tokio::test]
async fn deleting_an_account_forfeits_credits_and_keeps_its_books() {
    let (_dir, pool) = fixture().await;
    let erin = user(&pool, "erin").await;
    buy(&pool, erin, "credits-50", "CNY", NOW).await;
    let hour = metering::hour_of(NOW);
    count(&pool, "a", hour, erin, Meter::RelayBytes, GB).await;
    charge(&pool, after(hour)).await;
    let review = deletion::review(&pool, &PRODUCTS, erin, 10, NOW)
        .await
        .unwrap();
    assert!(review.blockers.is_empty());
    assert!(review.endings.contains(&Ending::Credits {
        product: PRODUCT.to_owned(),
        balance: 4920,
        currency: "CNY".to_owned()
    }));
    users::delete(&pool, &Username::new("erin").unwrap(), Actor::Admin, None)
        .await
        .unwrap();
    assert!(credits::get(&pool, erin, PRODUCT).await.unwrap().is_none());
    assert!(
        credits::entries(&pool, erin, PRODUCT, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // Kept anonymized: the top-up, the usage and the forfeit.
    let kept: Vec<(i64, String)> =
        sqlx::query_as("SELECT amount, kind FROM credit_entries WHERE user_id < 0 ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        kept,
        [
            (5000, "top_up".to_owned()),
            (-80, "usage".to_owned()),
            (-4920, "forfeit".to_owned())
        ]
    );
    // Counts of a deleted account are dropped.
    count(&pool, "a", hour + HOUR, erin, Meter::RelayBytes, GB).await;
    assert_eq!(charge(&pool, after(hour + HOUR)).await.accounts, 0);
    // Purged with the orders after the retention.
    let later = NOW + 11 * orders::YEAR_SECS;
    assert_eq!(credits::purge(&pool, 10, later).await.unwrap(), 3);
}

#[test]
fn counters_hand_out_what_was_added() {
    let counters = Counters::new(&PRODUCTS);
    counters.add(1, Service::Webdav, Meter::Requests, 3);
    counters
        .slot(1, Service::Webdav, Meter::Requests)
        .unwrap()
        .add(2);
    // Storage is sampled, direct connections are not metered.
    assert!(!counters.counts(Service::S3, Meter::StorageGbDays));
    assert!(!counters.counts(Service::Direct, Meter::RelayBytes));
    assert!(!counters.counts(Service::Webdav, Meter::RelayBytes));
    assert_eq!(
        counters.take(),
        [Count {
            user_id: 1,
            service: Service::Webdav,
            product: Arc::from(PRODUCT),
            meter: Meter::Requests,
            amount: 5
        }]
    );
    assert!(
        Counters::default()
            .slot(1, Service::S3, Meter::Requests)
            .is_none()
    );
}

#[test]
fn the_metered_usage_template_is_valid() {
    use gono_server_core::config::BillingConfig;

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../templates/metered-usage/gono-cloud.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let (billing_part, rest) = text.split_once("\n[products.").unwrap();
    let products = format!("[products.{}", rest.split("\n[pages]").next().unwrap());
    let registry = Products::from_toml(&products).unwrap();
    let product = registry.metered().next().unwrap();
    assert_eq!(product.slug, "my-cloud");
    for meter in Meter::ALL {
        assert!(product.meter(meter).is_some(), "{meter:?}");
    }
    assert_eq!(product.credits_plans().count(), 3);
    let sale = product.sale.as_ref().unwrap();
    assert_eq!(sale.price("credits-50", "CNY"), Some(5000));
    assert_eq!(
        product.meter(Meter::RelayBytes).unwrap().included_amount(),
        20_000_000_000
    );

    #[derive(serde::Deserialize)]
    struct File {
        billing: BillingConfig,
    }
    let billing_part = billing_part.split_once("[billing]").unwrap().1;
    let file: File = toml::from_str(&format!("[billing]{billing_part}")).unwrap();
    assert_eq!(
        (file.billing.due_days, file.billing.retention_years),
        (7, 10)
    );
}
