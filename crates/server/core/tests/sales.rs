//! Paid orders against a real database (SQLite, or MySQL with `GONO_TEST_MYSQL_URL`): what
//! fulfilling an order grants, the offer prices it locks, and what stays after the account.

use gono_server_core::{
    Error, Username,
    audit::Actor,
    db::{self, Pool},
    entitlements::{self, add_months},
    orders::{self, Fulfilment, Kind, NewOrder, Status},
    products::{self, Product, Products},
    quotes::{self, Basis, Refusal},
    sales,
    users::{self, NewUser},
};

const DAY: i64 = 86_400;
/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    (dir, pool)
}

async fn user(pool: &Pool, name: &str) -> i64 {
    let username = Username::new(name).unwrap();
    users::create(
        pool,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: "x",
            is_admin: false,
            services: gono_server_core::services::Services::ALL,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

/// The test products, `example-app` on sale in CNY and USD, with the launch offer running in
/// CNY for 90 days from `NOW`.
fn registry() -> Products {
    Products::from_toml(&format!(
        "{}\n[products.example-app.sale.prices.CNY]\n\
         month = \"28.80\"\nquarter = \"68.80\"\nyear = \"198.80\"\n\
         [products.example-app.sale.prices.USD]\nyear = \"29.99\"\n\
         [products.example-app.sale.offer]\n\
         starts = 2026-12-05T00:00:00Z\nends = 2027-03-05T00:00:00Z\n\
         [products.example-app.sale.offer.prices.CNY]\nquarter = \"58.80\"\nyear = \"98.80\"\n\
         [products.example-app.sale.offer.prices.USD]\nyear = \"19.99\"\n",
        products::TESTING
    ))
    .unwrap()
}

fn app(registry: &Products) -> &Product {
    registry.find("example-app").unwrap()
}

/// An order of `plan` in `currency` for `user_id`.
fn new_order<'a>(user_id: i64, plan: &'a str, currency: &'a str) -> NewOrder<'a> {
    NewOrder {
        user_id,
        product: "example-app",
        kind: Kind::Plan,
        plan,
        quantity: 1,
        currency,
        coupon: None,
        channel: "example-pay",
    }
}

/// Places an order of `plan` in `currency` for `user_id` at its quote at `at`.
async fn place_in(pool: &Pool, user_id: i64, plan: &str, currency: &str, at: i64) -> orders::Order {
    orders::create(pool, &registry(), &new_order(user_id, plan, currency), at)
        .await
        .unwrap()
        .unwrap()
}

/// Places an order of `plan` in CNY.
async fn place(pool: &Pool, user_id: i64, plan: &str, at: i64) -> orders::Order {
    place_in(pool, user_id, plan, "CNY", at).await
}

/// Fulfils order `id` as its channel reported it.
async fn fulfil(
    pool: &Pool,
    id: i64,
    channel_ref: &str,
    ip: Option<std::net::IpAddr>,
    at: i64,
) -> gono_server_core::Result<Fulfilment> {
    orders::fulfil(pool, &registry(), id, channel_ref, ip, at).await
}

#[tokio::test]
async fn a_paid_order_grants_its_plan_and_locks_its_offer_price() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;

    let order = place(&pool, alice, "year", NOW + DAY).await;
    assert_eq!((order.amount, order.offer), (9880, true));
    let ip = Some("192.0.2.7".parse().unwrap());
    let Fulfilment::Paid {
        order: paid,
        entitlement,
        locked,
        ..
    } = fulfil(&pool, order.id, "4200001", ip, NOW + DAY + 60)
        .await
        .unwrap()
    else {
        panic!("the order is not paid");
    };
    assert!(locked);
    assert_eq!(paid.status, Status::Paid);
    assert_eq!(paid.channel_ref.as_deref(), Some("4200001"));
    let entitlement = entitlement.unwrap();
    assert_eq!(entitlement.plan, "year");
    assert_eq!(entitlement.tier, products::DEFAULT_TIER);
    assert_eq!(entitlement.paid_until, add_months(NOW + DAY + 60, 12));
    assert_eq!(paid.kind, Kind::Plan);
    assert_eq!((paid.list_amount, paid.price), (19_880, 9880));
    let grants = entitlements::grants(&pool, alice, "example-app")
        .await
        .unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].source_ref, order.id.to_string());
    assert_eq!(grants[0].order_id, Some(order.id));
    assert_eq!(orders::get(&pool, order.id).await.unwrap(), Some(paid));

    // The price stays the account's after the offer, for the year only.
    let after = NOW + 400 * DAY;
    let (quotes, refused) = quotes::plans(
        &pool,
        &registry(),
        "example-app",
        "CNY",
        Some(alice),
        None,
        after,
    )
    .await
    .unwrap();
    assert_eq!(refused, None);
    let amounts: Vec<(i64, Basis)> = quotes.iter().map(|q| (q.amount, q.basis)).collect();
    assert_eq!(
        amounts,
        [
            (2880, Basis::List),
            (6880, Basis::List),
            (9880, Basis::Kept)
        ]
    );

    // A second year at the locked price keeps the lock as it was.
    let again = place(&pool, alice, "year", after).await;
    assert_eq!((again.amount, again.offer), (9880, true));
    let Fulfilment::Paid { locked, .. } = fulfil(&pool, again.id, "4200002", None, after)
        .await
        .unwrap()
    else {
        panic!("the second order is not paid");
    };
    assert!(!locked);
    let locks = sales::locks(&pool, alice, "example-app").await.unwrap();
    assert_eq!(locks.len(), 1);
    assert_eq!(
        (locks[0].order_id, locks[0].locked_at),
        (order.id, NOW + DAY + 60)
    );

    // A lock is of its currency: the year in USD is the list price after the offer, and its
    // offer price locks apart.
    let usd = place_in(&pool, alice, "year", "USD", after).await;
    assert_eq!((usd.amount, usd.offer), (2999, false));
    let usd = place_in(&pool, alice, "year", "USD", NOW + 2 * DAY).await;
    assert_eq!(
        (usd.amount, usd.currency.as_str(), usd.offer),
        (1999, "USD", true)
    );
    let Fulfilment::Paid { locked, .. } =
        fulfil(&pool, usd.id, "4200009", None, after).await.unwrap()
    else {
        panic!("the order in USD is not paid");
    };
    assert!(locked);
    let locks = sales::locks(&pool, alice, "example-app").await.unwrap();
    let locks: Vec<(&str, &str, i64)> = locks
        .iter()
        .map(|lock| (lock.plan.as_str(), lock.currency.as_str(), lock.amount))
        .collect();
    assert_eq!(locks, [("year", "CNY", 9880), ("year", "USD", 1999)]);

    // A list-price order locks nothing.
    let month = place(&pool, alice, "month", after).await;
    assert!(!month.offer);
    let Fulfilment::Paid { locked, .. } = fulfil(&pool, month.id, "4200003", None, after)
        .await
        .unwrap()
    else {
        panic!("the month is not paid");
    };
    assert!(!locked);
    assert_eq!(
        sales::locks(&pool, alice, "example-app")
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn orders_are_of_plans_of_the_configuration() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let registry = registry();
    let new = |product, plan, channel| NewOrder {
        product,
        channel,
        ..new_order(alice, plan, "CNY")
    };
    for (product, plan, refusal) in [
        ("example-app", "week", Refusal::NotSold),
        ("unknown", "month", Refusal::NotOnSale),
        ("example-remote", "month", Refusal::NotOnSale),
    ] {
        assert_eq!(
            orders::create(&pool, &registry, &new(product, plan, "pay"), NOW)
                .await
                .unwrap(),
            Err(refusal),
            "{product} {plan}"
        );
    }
    // Not sold in that currency, or not in a currency of the sale at all.
    for (plan, currency) in [("month", "USD"), ("month", "EUR"), ("month", "cny")] {
        assert_eq!(
            orders::create(&pool, &registry, &new_order(alice, plan, currency), NOW)
                .await
                .unwrap(),
            Err(Refusal::NotSold),
            "{plan} {currency}"
        );
    }
    // Plans are bought one at a time.
    assert_eq!(
        orders::create(
            &pool,
            &registry,
            &NewOrder {
                quantity: 2,
                ..new_order(alice, "month", "CNY")
            },
            NOW
        )
        .await
        .unwrap(),
        Err(Refusal::Quantity)
    );
    for channel in ["Pay", "", "WeChat Pay"] {
        assert!(
            matches!(
                orders::create(&pool, &registry, &new("example-app", "month", channel), NOW).await,
                Err(Error::InvalidOrder(_))
            ),
            "{channel:?}"
        );
    }
    let order = orders::create(
        &pool,
        &registry,
        &new("example-app", "month", "example_pay-2"),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    // The plan left the configuration before the payment came: the order is not fulfilled and
    // stays pending, to be fulfilled once the plan is back.
    let without = Products::from_toml(&products::TESTING.replace(
        "[products.example-app.plans.month]\nmonths = 1\nname = \"Monthly\"\nname_zh = \"按月\"\n",
        "",
    ))
    .unwrap();
    assert!(without.plan("example-app", "month").is_none());
    assert!(matches!(
        orders::fulfil(&pool, &without, order.id, "T-1", None, NOW).await,
        Err(Error::InvalidOrder(_))
    ));
    assert_eq!(
        orders::get(&pool, order.id).await.unwrap().unwrap().status,
        Status::Pending
    );
    assert!(matches!(
        orders::fulfil(&pool, &registry, order.id, "T-1", None, NOW).await,
        Ok(Fulfilment::Paid { .. })
    ));
}

#[tokio::test]
async fn only_a_pending_order_is_fulfilled_once() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let order = place(&pool, alice, "quarter", NOW).await;
    assert!(matches!(
        fulfil(&pool, order.id, "T-1", None, NOW + 1).await.unwrap(),
        Fulfilment::Paid { .. }
    ));
    // The channel reports twice: nothing more is granted.
    assert_eq!(
        fulfil(&pool, order.id, "T-1", None, NOW + 2).await.unwrap(),
        Fulfilment::NotPending(Status::Paid)
    );
    assert_eq!(
        entitlements::grants(&pool, alice, "example-app")
            .await
            .unwrap()
            .len(),
        1
    );

    let closed = place(&pool, alice, "quarter", NOW + 3).await;
    assert!(orders::close(&pool, closed.id, NOW + 4).await.unwrap());
    assert!(!orders::close(&pool, closed.id, NOW + 4).await.unwrap());
    assert!(
        !orders::close(&pool, order.id, NOW + 4).await.unwrap(),
        "paid"
    );
    assert_eq!(
        fulfil(&pool, closed.id, "T-2", None, NOW + 5)
            .await
            .unwrap(),
        Fulfilment::NotPending(Status::Closed)
    );
    assert_eq!(
        fulfil(&pool, 999_999, "T-3", None, NOW).await.unwrap(),
        Fulfilment::NotFound
    );
    for wrong in ["", &"x".repeat(129)] {
        assert!(matches!(
            fulfil(&pool, closed.id, wrong, None, NOW).await,
            Err(Error::InvalidOrder(_))
        ));
    }
}

#[tokio::test]
async fn an_order_outlives_its_account_and_its_lock_does_not() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let paid = place(&pool, alice, "year", NOW).await;
    fulfil(&pool, paid.id, "T-1", None, NOW).await.unwrap();
    let pending = place(&pool, bob, "year", NOW).await;

    for name in ["alice", "bob"] {
        users::delete(&pool, &Username::new(name).unwrap(), Actor::Admin, None)
            .await
            .unwrap();
    }
    assert!(
        sales::locks(&pool, alice, "example-app")
            .await
            .unwrap()
            .is_empty()
    );
    // The order stays for the books, anonymized: a random number in place of the account.
    let kept = orders::get(&pool, paid.id).await.unwrap().unwrap();
    assert_eq!(kept.status, Status::Paid);
    assert!(kept.user_id < 0);
    assert_eq!(kept.channel_ref.as_deref(), Some("T-1"));
    assert_eq!(kept.amount, paid.amount);
    assert!(orders::of_user(&pool, alice).await.unwrap().is_empty());

    // Bob's payment lands after his account went: the order is paid, and nothing granted.
    let Fulfilment::PaidWithoutAccount(order) = fulfil(&pool, pending.id, "T-2", None, NOW + 60)
        .await
        .unwrap()
    else {
        panic!("the order of a deleted account was not told apart");
    };
    assert_eq!(order.status, Status::Paid);
    assert!(order.user_id < 0);
    assert!(
        entitlements::get(&pool, &registry(), bob, "example-app", NOW)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        sales::locks(&pool, bob, "example-app")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn each_end_of_a_subscription_is_reminded_of_once() {
    use gono_server_core::entitlements::{NewGrant, Source};
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let registry = registry();
    let grant = |plan| {
        NewGrant::of(
            app(&registry),
            app(&registry).plan(plan).unwrap(),
            Source::Admin,
            Actor::Cli,
        )
    };
    // 2026-11-09 plus a month ends 4 days after NOW; 2026-11-15 plus a month 10 days after.
    entitlements::grant(&pool, &registry, alice, &grant("month"), NOW - 26 * DAY)
        .await
        .unwrap();
    entitlements::grant(&pool, &registry, bob, &grant("month"), NOW - 20 * DAY)
        .await
        .unwrap();
    assert!(
        sales::due_reminders(&pool, &registry, &[], NOW, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let due = sales::due_reminders(&pool, &registry, &["example-app"], NOW, 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(
        (due[0].user_id, due[0].username.as_str(), due[0].paid_until),
        (alice, "alice", NOW + 4 * DAY)
    );
    assert_eq!(due[0].email, None);
    assert!(!due[0].trial);
    assert!(sales::ends_soon(due[0].paid_until, NOW));
    assert!(!sales::ends_soon(due[0].paid_until, NOW + 4 * DAY));

    assert!(sales::reminded(&pool, &due[0]).await.unwrap());
    assert!(
        sales::due_reminders(&pool, &registry, &["example-app"], NOW, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // A grant moves the end: the old one is not recorded again, the new one is told in turn.
    entitlements::grant(&pool, &registry, alice, &grant("month"), NOW)
        .await
        .unwrap();
    assert!(!sales::reminded(&pool, &due[0]).await.unwrap());
    let later = add_months(NOW + 4 * DAY, 1) - 3 * DAY;
    let due = sales::due_reminders(&pool, &registry, &["example-app"], later, 10)
        .await
        .unwrap();
    let users: Vec<i64> = due.iter().map(|due| due.user_id).collect();
    assert_eq!(users, [alice]);
    // Bob's end, 10 days after NOW, is due from 5 days before it; not once it passed.
    let due = sales::due_reminders(&pool, &registry, &["example-app"], NOW + 5 * DAY, 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].user_id, bob);
    assert!(
        sales::due_reminders(&pool, &registry, &["example-app"], NOW + 10 * DAY, 10)
            .await
            .unwrap()
            .is_empty()
    );
}
