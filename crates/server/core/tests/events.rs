//! The event outbox of product plugins and the leases of periodic jobs against a real database
//! (SQLite, or MySQL with `GONO_TEST_MYSQL_URL`): events queued with their changes for
//! listening products only, delivered in order per account, retried with backoff, dead after 7
//! days and tried again or dropped by an admin; the ends of entitlements told once; leases held
//! by one instance at a time.

use gono_server_core::{
    Username,
    audit::Actor,
    db::{self, Pool},
    entitlements::{self, NewGrant, Source},
    events::{self, CLAIM_SECS, DEAD_AFTER_SECS, Event, FIRST_RETRY_SECS},
    leases,
    orders::{self, Fulfilment, Kind, NewOrder},
    products::{self, Products},
    users::{self, NewUser},
};

const DAY: i64 = 86_400;
/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const PRODUCT: &str = "example-app";

fn registry() -> Products {
    Products::from_toml(&format!(
        "{}\n[products.example-app.plans.week]\ndays = 7\n\
         [products.example-app.sale.prices.CNY]\nmonth = \"28.80\"\n",
        products::TESTING
    ))
    .unwrap()
}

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

async fn grant(pool: &Pool, registry: &Products, user_id: i64, plan: &str, now: i64) {
    let (product, plan) = registry.plan(PRODUCT, plan).unwrap();
    entitlements::grant(
        pool,
        registry,
        user_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        now,
    )
    .await
    .unwrap();
}

async fn kinds(pool: &Pool) -> Vec<(i64, String)> {
    events::list(pool, false, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|queued| (queued.user_id, queued.kind))
        .collect()
}

#[tokio::test]
async fn events_are_queued_with_their_change_for_listening_products_only() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;

    // Nobody listens: nothing is written.
    grant(&pool, &registry, alice, "month", NOW).await;
    assert!(kinds(&pool).await.is_empty());

    events::set_listeners(&pool, &[PRODUCT.to_owned()], NOW)
        .await
        .unwrap();
    assert_eq!(events::listeners(&pool).await.unwrap(), [PRODUCT]);
    grant(&pool, &registry, alice, "month", NOW + 10).await;
    let queued = events::list(&pool, false, 10).await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].product, PRODUCT);
    assert_eq!(queued[0].at, NOW + 10);
    let Some(Event::EntitlementGranted {
        plan,
        source,
        paid_until,
        ..
    }) = &queued[0].event
    else {
        panic!("{queued:?}");
    };
    assert_eq!((plan.as_str(), source.as_str()), ("month", "admin"));
    assert_eq!(
        *paid_until,
        entitlements::add_months(entitlements::add_months(NOW, 1), 1)
    );

    // A paid order: the order's event, then the grant's, in one transaction.
    let placed = orders::create(
        &pool,
        &registry,
        &NewOrder {
            user_id: alice,
            product: PRODUCT,
            kind: Kind::Plan,
            plan: "month",
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: "example-pay",
        },
        NOW + 20,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        orders::fulfil(&pool, &registry, placed.id, "T-1", None, NOW + 30)
            .await
            .unwrap(),
        Fulfilment::Paid { .. }
    ));
    let queued = events::list(&pool, false, 10).await.unwrap();
    let paid = queued
        .iter()
        .find(|queued| queued.kind == "order.paid")
        .unwrap();
    assert!(matches!(
        &paid.event,
        Some(Event::OrderPaid { order, amount: 2880, currency, channel, .. })
            if *order == placed.id && currency == "CNY" && channel == "example-pay"
    ));
    assert_eq!(
        queued
            .iter()
            .filter(|queued| queued.kind == "entitlement.granted")
            .count(),
        2
    );

    // A deleted account: every listening product hears it.
    users::delete(&pool, &Username::new("alice").unwrap(), Actor::Cli, None)
        .await
        .unwrap();
    assert_eq!(
        kinds(&pool).await.last().unwrap(),
        &(alice, "account.deleted".to_owned())
    );

    // A product no longer listening gets nothing new; what it has waits.
    let bob = user(&pool, "bob").await;
    events::set_listeners(&pool, &[], NOW + 50).await.unwrap();
    let before = kinds(&pool).await.len();
    grant(&pool, &registry, bob, "month", NOW + 60).await;
    assert_eq!(kinds(&pool).await.len(), before);
}

#[tokio::test]
async fn delivery_is_in_order_per_account_with_backoff() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    events::set_listeners(&pool, &[PRODUCT.to_owned()], NOW)
        .await
        .unwrap();
    grant(&pool, &registry, alice, "month", NOW).await;
    grant(&pool, &registry, alice, "week", NOW + 1).await;
    grant(&pool, &registry, bob, "month", NOW + 2).await;

    // Alice's second waits for her first; Bob's is due beside it.
    let due = events::due(&pool, NOW + 5, 10).await.unwrap();
    let ids: Vec<(i64, i64)> = due.iter().map(|e| (e.user_id, e.at)).collect();
    assert_eq!(ids, [(alice, NOW), (bob, NOW + 2)]);
    let first = due[0].id;

    // One delivery holds an event at a time.
    assert!(events::claim(&pool, first, "a", NOW + 5).await.unwrap());
    assert!(!events::claim(&pool, first, "b", NOW + 6).await.unwrap());
    assert!(events::claim(&pool, first, "a", NOW + 6).await.unwrap());
    assert_eq!(
        events::due(&pool, NOW + 7, 10).await.unwrap().len(),
        1,
        "the claimed event is not due again"
    );
    assert!(
        events::claim(&pool, first, "b", NOW + 6 + CLAIM_SECS)
            .await
            .unwrap(),
        "a claim runs out"
    );

    // A failure is tried again after the backoff; the account's later event waits for it.
    assert!(
        !events::failed(&pool, first, "the webhook answered 503", NOW + 10)
            .await
            .unwrap()
    );
    let failed = events::get(&pool, first).await.unwrap().unwrap();
    assert_eq!(
        (failed.attempts, failed.next_at, failed.dead),
        (1, NOW + 10 + FIRST_RETRY_SECS, false)
    );
    assert_eq!(
        failed.last_error.as_deref(),
        Some("the webhook answered 503")
    );
    assert!(
        events::due(&pool, NOW + 11, 10)
            .await
            .unwrap()
            .iter()
            .all(|e| e.user_id == bob)
    );
    assert_eq!(
        events::due(&pool, NOW + 10 + FIRST_RETRY_SECS, 10)
            .await
            .unwrap()[0]
            .id,
        first
    );

    // Delivered: gone, and the next one of the account is due.
    events::delivered(&pool, first).await.unwrap();
    assert_eq!(events::get(&pool, first).await.unwrap(), None);
    let due = events::due(&pool, NOW + 100, 10).await.unwrap();
    assert_eq!(
        due.iter().map(|e| (e.user_id, e.at)).collect::<Vec<_>>(),
        [(alice, NOW + 1), (bob, NOW + 2)]
    );
    assert_eq!(events::counts(&pool).await.unwrap(), (2, 0));
}

#[tokio::test]
async fn events_die_after_7_days_and_admins_retry_or_drop_them() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    events::set_listeners(&pool, &[PRODUCT.to_owned()], NOW)
        .await
        .unwrap();
    grant(&pool, &registry, alice, "month", NOW).await;
    grant(&pool, &registry, alice, "week", NOW + 1).await;
    let first = events::due(&pool, NOW, 10).await.unwrap()[0].id;

    // Tried for a week in vain: dead.
    let mut now = NOW;
    let mut tries = 0;
    loop {
        tries += 1;
        if events::failed(&pool, first, "timeout", now).await.unwrap() {
            break;
        }
        now = events::get(&pool, first).await.unwrap().unwrap().next_at;
        assert!(tries < 40, "never dead");
    }
    assert!(now - NOW <= DEAD_AFTER_SECS);
    let dead = events::get(&pool, first).await.unwrap().unwrap();
    assert!(dead.dead);
    assert_eq!(dead.attempts, tries);
    assert_eq!(events::counts(&pool).await.unwrap(), (1, 1));
    assert_eq!(events::list(&pool, true, 10).await.unwrap()[0].id, first);

    // A dead event holds back nothing.
    let due = events::due(&pool, now, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_ne!(due[0].id, first);
    let second = due[0].id;

    // Tried again: pending at once, with another 7 days, before the later event again.
    assert!(events::retry(&pool, first, now + DAY).await.unwrap());
    let retried = events::get(&pool, first).await.unwrap().unwrap();
    assert_eq!(
        (retried.dead, retried.at, retried.next_at),
        (false, now + DAY, now + DAY)
    );
    assert_eq!(
        events::due(&pool, now + DAY, 10).await.unwrap()[0].id,
        first
    );
    assert!(
        !events::failed(&pool, first, "again", now + DAY)
            .await
            .unwrap(),
        "not dead again at once"
    );

    // Dropped.
    assert!(events::discard(&pool, first).await.unwrap());
    assert!(!events::discard(&pool, first).await.unwrap());
    assert!(!events::retry(&pool, first, now).await.unwrap());
    assert_eq!(
        events::due(&pool, now + 2 * DAY, 10).await.unwrap()[0].id,
        second
    );
}

#[tokio::test]
async fn the_end_of_an_entitlement_is_told_once() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    events::set_listeners(&pool, &[PRODUCT.to_owned()], NOW)
        .await
        .unwrap();
    grant(&pool, &registry, alice, "week", NOW).await;
    let ends = NOW + 7 * DAY;
    let window = 3 * DAY;
    let ending_kinds = |kinds: Vec<(i64, String)>| -> Vec<String> {
        kinds
            .into_iter()
            .map(|(_, kind)| kind)
            .filter(|kind| kind.starts_with("entitlement.") && kind != "entitlement.granted")
            .collect()
    };

    // Not near yet.
    assert_eq!(
        events::queue_ends(&pool, window, NOW, 100).await.unwrap(),
        0
    );
    // Within the window: ending, once.
    assert_eq!(
        events::queue_ends(&pool, window, ends - DAY, 100)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        events::queue_ends(&pool, window, ends - DAY + 60, 100)
            .await
            .unwrap(),
        0
    );
    // Past: lapsed, once.
    assert_eq!(
        events::queue_ends(&pool, window, ends + 60, 100)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        events::queue_ends(&pool, window, ends + 120, 100)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        ending_kinds(kinds(&pool).await),
        ["entitlement.ending", "entitlement.lapsed"]
    );
    let lapsed = events::list(&pool, false, 100)
        .await
        .unwrap()
        .into_iter()
        .find(|queued| queued.kind == "entitlement.lapsed")
        .unwrap();
    assert_eq!(
        lapsed.event,
        Some(Event::EntitlementLapsed { paid_until: ends })
    );

    // Renewed: the new end is told again.
    grant(&pool, &registry, alice, "week", ends + DAY).await;
    let new_end = ends + DAY + 7 * DAY;
    assert_eq!(
        events::queue_ends(&pool, window, new_end - DAY, 100)
            .await
            .unwrap(),
        1
    );
    // An end more than 7 days past is never told.
    let bob = user(&pool, "bob").await;
    grant(&pool, &registry, bob, "week", NOW).await;
    assert_eq!(
        events::queue_ends(&pool, window, NOW + 7 * DAY + DEAD_AFTER_SECS + 60, 100)
            .await
            .unwrap(),
        0,
        "bob's end is too old; alice's lapsed one was told"
    );
}

#[tokio::test]
async fn a_lease_has_one_holder_at_a_time() {
    let (_dir, pool) = fixture().await;
    assert!(leases::claim(&pool, "cleanup", "a", 60, NOW).await.unwrap());
    assert!(
        !leases::claim(&pool, "cleanup", "b", 60, NOW + 1)
            .await
            .unwrap()
    );
    // Other jobs are apart.
    assert!(
        leases::claim(&pool, "events", "b", 60, NOW + 1)
            .await
            .unwrap()
    );
    // The holder renews it.
    assert!(
        leases::claim(&pool, "cleanup", "a", 60, NOW + 30)
            .await
            .unwrap()
    );
    assert!(
        !leases::claim(&pool, "cleanup", "b", 60, NOW + 61)
            .await
            .unwrap()
    );
    // Run out: anyone's.
    assert!(
        leases::claim(&pool, "cleanup", "b", 60, NOW + 90)
            .await
            .unwrap()
    );
    let list = leases::list(&pool).await.unwrap();
    assert_eq!(
        list.iter()
            .map(|lease| (lease.job.as_str(), lease.holder.as_str(), lease.until))
            .collect::<Vec<_>>(),
        [("cleanup", "b", NOW + 150), ("events", "b", NOW + 61)]
    );
    // Released: free at once.
    assert!(!leases::release(&pool, "cleanup", "a").await.unwrap());
    assert!(leases::release(&pool, "cleanup", "b").await.unwrap());
    assert!(
        leases::claim(&pool, "cleanup", "a", 60, NOW + 91)
            .await
            .unwrap()
    );
    assert_eq!(leases::instance().len(), 16);
    assert_eq!(leases::instance(), leases::instance());
}
