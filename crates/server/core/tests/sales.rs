//! Paid orders against a real database (SQLite, or MySQL with `GONO_TEST_MYSQL_URL`): what
//! fulfilling an order grants, the offer prices it locks, and what stays after the account.

use gono_server_core::{
    Error, Username,
    audit::Actor,
    config::{OfferConfig, PlanPrices, SaleConfig},
    db::{self, Pool},
    entitlements::{self, Plan, add_months},
    orders::{self, Fulfilment, NewOrder, Status},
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

/// Input Show's prices, with the launch offer running for 90 days from `NOW`.
fn sale() -> SaleConfig {
    SaleConfig {
        currency: "CNY".to_owned(),
        prices: PlanPrices {
            month: Some(2880),
            quarter: Some(6880),
            year: Some(19_880),
        },
        offer: Some(OfferConfig {
            starts: NOW,
            ends: NOW + 90 * DAY,
            month: None,
            quarter: Some(5880),
            year: Some(9880),
        }),
        terms_url: None,
        utc_offset: 0,
    }
}

/// Places a WeChat Pay order of `plan` for `user_id` at its quote at `at`.
async fn place(pool: &Pool, user_id: i64, plan: Plan, at: i64) -> orders::Order {
    let quotes = sales::quotes(pool, &sale(), user_id, "input-show", at)
        .await
        .unwrap();
    let quote = quotes.iter().find(|quote| quote.plan == plan).unwrap();
    orders::create(
        pool,
        &NewOrder {
            user_id,
            product: "input-show",
            plan,
            channel: "wechat_pay",
            amount: quote.amount,
            currency: &quote.currency,
            offer: quote.is_offer(),
        },
        at,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_paid_order_grants_its_plan_and_locks_its_offer_price() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;

    let order = place(&pool, alice, Plan::Year, NOW + DAY).await;
    assert_eq!((order.amount, order.offer), (9880, true));
    let ip = Some("192.0.2.7".parse().unwrap());
    let Fulfilment::Paid {
        order: paid,
        entitlement,
        locked,
    } = orders::fulfil(&pool, order.id, "4200001", ip, NOW + DAY + 60)
        .await
        .unwrap()
    else {
        panic!("the order is not paid");
    };
    assert!(locked);
    assert_eq!(paid.status, Status::Paid);
    assert_eq!(paid.channel_ref.as_deref(), Some("4200001"));
    assert_eq!(entitlement.plan, Plan::Year);
    assert_eq!(entitlement.paid_until, add_months(NOW + DAY + 60, 12));
    let grants = entitlements::grants(&pool, alice, "input-show")
        .await
        .unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].source_ref, order.id.to_string());
    assert_eq!(orders::get(&pool, order.id).await.unwrap(), Some(paid));

    // The price stays the account's after the offer, for the year only.
    let after = NOW + 400 * DAY;
    let quotes = sales::quotes(&pool, &sale(), alice, "input-show", after)
        .await
        .unwrap();
    let amounts: Vec<(i64, bool)> = quotes.iter().map(|q| (q.amount, q.locked)).collect();
    assert_eq!(amounts, [(2880, false), (6880, false), (9880, true)]);

    // A second year at the locked price keeps the lock as it was.
    let again = place(&pool, alice, Plan::Year, after).await;
    assert_eq!((again.amount, again.offer), (9880, true));
    let Fulfilment::Paid { locked, .. } = orders::fulfil(&pool, again.id, "4200002", None, after)
        .await
        .unwrap()
    else {
        panic!("the second order is not paid");
    };
    assert!(!locked);
    let locks = sales::locks(&pool, alice, "input-show").await.unwrap();
    assert_eq!(locks.len(), 1);
    assert_eq!(
        (locks[0].order_id, locks[0].locked_at),
        (order.id, NOW + DAY + 60)
    );

    // A list-price order locks nothing.
    let month = place(&pool, alice, Plan::Month, after).await;
    assert!(!month.offer);
    let Fulfilment::Paid { locked, .. } = orders::fulfil(&pool, month.id, "4200003", None, after)
        .await
        .unwrap()
    else {
        panic!("the month is not paid");
    };
    assert!(!locked);
    assert_eq!(
        sales::locks(&pool, alice, "input-show")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn only_a_pending_order_is_fulfilled_once() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let order = place(&pool, alice, Plan::Quarter, NOW).await;
    assert!(matches!(
        orders::fulfil(&pool, order.id, "T-1", None, NOW + 1)
            .await
            .unwrap(),
        Fulfilment::Paid { .. }
    ));
    // The channel reports twice: nothing more is granted.
    assert_eq!(
        orders::fulfil(&pool, order.id, "T-1", None, NOW + 2)
            .await
            .unwrap(),
        Fulfilment::NotPending(Status::Paid)
    );
    assert_eq!(
        entitlements::grants(&pool, alice, "input-show")
            .await
            .unwrap()
            .len(),
        1
    );

    let closed = place(&pool, alice, Plan::Quarter, NOW + 3).await;
    assert!(
        orders::settle(&pool, closed.id, Status::Closed, None, NOW + 4)
            .await
            .unwrap()
    );
    assert_eq!(
        orders::fulfil(&pool, closed.id, "T-2", None, NOW + 5)
            .await
            .unwrap(),
        Fulfilment::NotPending(Status::Closed)
    );
    assert_eq!(
        orders::fulfil(&pool, 999_999, "T-3", None, NOW)
            .await
            .unwrap(),
        Fulfilment::NotFound
    );
    for wrong in ["", &"x".repeat(129)] {
        assert!(matches!(
            orders::fulfil(&pool, closed.id, wrong, None, NOW).await,
            Err(Error::InvalidOrder(_))
        ));
    }
}

#[tokio::test]
async fn an_order_outlives_its_account_and_its_lock_does_not() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let paid = place(&pool, alice, Plan::Year, NOW).await;
    orders::fulfil(&pool, paid.id, "T-1", None, NOW)
        .await
        .unwrap();
    let pending = place(&pool, bob, Plan::Year, NOW).await;

    for name in ["alice", "bob"] {
        users::delete(&pool, &Username::new(name).unwrap(), Actor::Admin, None)
            .await
            .unwrap();
    }
    assert!(
        sales::locks(&pool, alice, "input-show")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        orders::get(&pool, paid.id).await.unwrap().unwrap().status,
        Status::Paid
    );

    // Bob's payment lands after his account went: the order is paid, and nothing granted.
    let Fulfilment::PaidWithoutAccount(order) =
        orders::fulfil(&pool, pending.id, "T-2", None, NOW + 60)
            .await
            .unwrap()
    else {
        panic!("the order of a deleted account was not told apart");
    };
    assert_eq!(order.status, Status::Paid);
    assert!(
        entitlements::get(&pool, bob, "input-show")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        sales::locks(&pool, bob, "input-show")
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
    let grant = |plan| NewGrant {
        product: "input-show",
        plan,
        source: Source::Admin,
        source_ref: "",
        actor: Actor::Cli,
        client_ip: None,
    };
    // 2026-11-09 plus a month ends 4 days after NOW; 2026-11-15 plus a month 10 days after.
    entitlements::grant(&pool, alice, &grant(Plan::Month), NOW - 26 * DAY)
        .await
        .unwrap();
    entitlements::grant(&pool, bob, &grant(Plan::Month), NOW - 20 * DAY)
        .await
        .unwrap();
    assert!(
        sales::due_reminders(&pool, &[], NOW, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let due = sales::due_reminders(&pool, &["input-show"], NOW, 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(
        (due[0].user_id, due[0].username.as_str(), due[0].paid_until),
        (alice, "alice", NOW + 4 * DAY)
    );
    assert_eq!(due[0].email, None);
    assert!(sales::ends_soon(due[0].paid_until, NOW));
    assert!(!sales::ends_soon(due[0].paid_until, NOW + 4 * DAY));

    assert!(sales::reminded(&pool, &due[0]).await.unwrap());
    assert!(
        sales::due_reminders(&pool, &["input-show"], NOW, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // A grant moves the end: the old one is not recorded again, the new one is told in turn.
    entitlements::grant(&pool, alice, &grant(Plan::Month), NOW)
        .await
        .unwrap();
    assert!(!sales::reminded(&pool, &due[0]).await.unwrap());
    let later = add_months(NOW + 4 * DAY, 1) - 3 * DAY;
    let due = sales::due_reminders(&pool, &["input-show"], later, 10)
        .await
        .unwrap();
    let users: Vec<i64> = due.iter().map(|due| due.user_id).collect();
    assert_eq!(users, [alice]);
    // Bob's end, 10 days after NOW, is due from 5 days before it; not once it passed.
    let due = sales::due_reminders(&pool, &["input-show"], NOW + 5 * DAY, 10)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].user_id, bob);
    assert!(
        sales::due_reminders(&pool, &["input-show"], NOW + 10 * DAY, 10)
            .await
            .unwrap()
            .is_empty()
    );
}
