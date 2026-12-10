//! Auto-renewal and store purchases against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): mandates signed once per product, renewal orders noticed, charged,
//! failed and renewed, higher prices waiting for consent, cancelling (by the account, the
//! channel, the deletion of the account), trials that a mandate starts, and store receipts
//! taken once, for the account that sent them or the one the store names.

use std::collections::BTreeMap;

use gono_server_core::{
    Username,
    audit::Actor,
    db::{self, Pool},
    deletion::{self, Ending},
    entitlements, events,
    mandates::{self, EndReason, Mandate, NewMandate, Pays, Placed, Refusal, Signed, State},
    orders::{self, Fulfilment, Status},
    payments::SkuConfig,
    products::{self, Products},
    receipts::{self, Applied, Purchase, State as Held},
    trials,
    users::{self, NewUser},
};

/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const DAY: i64 = 86_400;
const PRODUCT: &str = "example-app";
const CHANNEL: &str = "example-pay";

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    events::set_listeners(&pool, &[PRODUCT.to_owned()], NOW)
        .await
        .unwrap();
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

/// The test products, with monthly and yearly prices in CNY (10 and 100 yuan) and a week's
/// trial that needs a mandate for the yearly plan.
fn registry() -> Products {
    Products::from_toml(&format!(
        "{}\n[products.example-app.plans.try]\ndays = 7\ntrial = true\ntrial_mandate = true\n\
         converts_to = \"year\"\nname = \"Try\"\n\
         [products.example-app.sale.prices.CNY]\nmonth = \"10\"\nyear = \"100\"\n",
        products::TESTING
    ))
    .unwrap()
}

async fn create(pool: &Pool, user_id: i64, plan: &str, price: i64, at: i64) -> Mandate {
    create_trial(pool, user_id, plan, price, None, at).await
}

async fn create_trial(
    pool: &Pool,
    user_id: i64,
    plan: &str,
    price: i64,
    trial: Option<&str>,
    at: i64,
) -> Mandate {
    mandates::create(
        pool,
        &NewMandate {
            user_id,
            product: PRODUCT,
            plan,
            currency: "CNY",
            price,
            channel: CHANNEL,
            method: Some("native"),
            trial,
            pays: Pays::Plan,
        },
        at,
    )
    .await
    .unwrap()
    .unwrap()
}

/// A mandate of `user_id` signed with the channel's id `channel_ref`.
async fn active(pool: &Pool, user_id: i64, plan: &str, price: i64, channel_ref: &str) -> Mandate {
    let mandate = create(pool, user_id, plan, price, NOW).await;
    match mandates::signed(pool, mandate.id, channel_ref, NOW)
        .await
        .unwrap()
    {
        Signed::Active(mandate) => mandate,
        other => panic!("{other:?}"),
    }
}

async fn get(pool: &Pool, id: i64) -> Mandate {
    mandates::get(pool, id).await.unwrap().unwrap()
}

/// The kinds of the events queued for `user_id`, oldest first.
async fn queued(pool: &Pool, user_id: i64) -> Vec<String> {
    events::list(pool, false, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.user_id == user_id)
        .map(|event| event.kind)
        .collect()
}

#[tokio::test]
async fn an_account_signs_one_mandate_per_product() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;

    let first = create(&pool, alice, "month", 1000, NOW).await;
    assert_eq!(first.state, State::Pending);
    assert!(first.number.starts_with('M'), "{}", first.number);
    assert_eq!(first.next_at, Some(NOW + mandates::FIRST_QUERY_SECS));
    assert_eq!(first.expires_at, NOW + mandates::SIGN_SECS);
    assert_eq!(first.method.as_deref(), Some("native"));
    assert_eq!(
        mandates::by_number(&pool, &first.number).await.unwrap(),
        Some(first.clone())
    );

    // A second try ends the first, never signed.
    let second = create(&pool, alice, "month", 1000, NOW + 60).await;
    let first = get(&pool, first.id).await;
    assert_eq!(first.state, State::Ended);
    assert_eq!(first.end_reason, Some(EndReason::Unsigned));
    assert_eq!(first.next_at, None);

    let refused = mandates::create(
        &pool,
        &NewMandate {
            user_id: alice,
            product: PRODUCT,
            plan: "month",
            currency: "CNY",
            price: 0,
            channel: CHANNEL,
            method: None,
            trial: None,
            pays: Pays::Plan,
        },
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(refused, Err(Refusal::Price));

    let Signed::Active(second) = mandates::signed(&pool, second.id, "C1", NOW + 120)
        .await
        .unwrap()
    else {
        panic!("not signed");
    };
    assert_eq!(second.state, State::Active);
    assert_eq!(second.channel_ref.as_deref(), Some("C1"));
    assert_eq!(second.signed_at, Some(NOW + 120));
    assert_eq!(second.next_at, Some(NOW + 120));
    assert_eq!(
        mandates::signed(&pool, second.id, "C1", NOW + 180)
            .await
            .unwrap(),
        Signed::Already
    );
    assert_eq!(
        mandates::signed(&pool, second.id, "C2", NOW + 180)
            .await
            .unwrap(),
        Signed::Taken
    );
    assert!(mandates::signed(&pool, second.id, "", NOW).await.is_err());
    assert_eq!(queued(&pool, alice).await, ["mandate.created"]);

    // One live mandate per account and product.
    let renewing = mandates::create(
        &pool,
        &NewMandate {
            user_id: alice,
            product: PRODUCT,
            plan: "year",
            currency: "CNY",
            price: 10_000,
            channel: CHANNEL,
            method: None,
            trial: None,
            pays: Pays::Plan,
        },
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(renewing, Err(Refusal::Renewing));
    assert_eq!(
        mandates::current(&pool, alice, PRODUCT).await.unwrap(),
        Some(second.clone())
    );
    assert_eq!(mandates::of_user(&pool, alice).await.unwrap().len(), 2);

    // The channel's id of a mandate is one mandate's.
    let other = create(&pool, bob, "month", 1000, NOW).await;
    assert_eq!(
        mandates::signed(&pool, other.id, "C1", NOW).await.unwrap(),
        Signed::Taken
    );
    assert_eq!(get(&pool, other.id).await.state, State::Pending);
    assert_eq!(mandates::current(&pool, bob, PRODUCT).await.unwrap(), None);
}

#[tokio::test]
async fn first_orders_belong_to_their_mandate() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let mandate = create(&pool, alice, "month", 1000, NOW).await;
    let order = orders::create(
        &pool,
        &registry(),
        &orders::NewOrder {
            user_id: alice,
            product: PRODUCT,
            kind: orders::Kind::Plan,
            plan: "month",
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: CHANNEL,
        },
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    mandates::set_first_order(&pool, mandate.id, order.id)
        .await
        .unwrap();
    assert_eq!(get(&pool, mandate.id).await.first_order_id, Some(order.id));
    assert_eq!(
        orders::get(&pool, order.id)
            .await
            .unwrap()
            .unwrap()
            .mandate_id,
        Some(mandate.id)
    );
}

#[tokio::test]
async fn renewals_are_noticed_charged_retried_and_renewed() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let mandate = active(&pool, alice, "month", 1000, "C1").await;

    let Placed::Order(order) = mandates::place_renewal(&pool, &registry, mandate.id, NOW)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!(order.amount, 1000);
    assert_eq!(order.mandate_id, Some(mandate.id));
    assert_eq!(order.channel, CHANNEL);
    assert_eq!(order.expires_at, Some(NOW + mandates::RENEWAL_ORDER_SECS));
    let stored = orders::get(&pool, order.id).await.unwrap().unwrap();
    assert_eq!(stored.mandate_id, Some(mandate.id));
    assert_eq!(stored.next_check_at, None);
    assert_eq!(
        get(&pool, mandate.id).await.renewal_order_id,
        Some(order.id)
    );
    // One period at a time.
    assert_eq!(
        mandates::place_renewal(&pool, &registry, mandate.id, NOW)
            .await
            .unwrap(),
        Placed::Charging
    );

    // The notice is of this order only.
    mandates::noticed(&pool, mandate.id, order.id + 1, NOW + 5, NOW)
        .await
        .unwrap();
    assert_eq!(get(&pool, mandate.id).await.notice_order_id, None);
    mandates::noticed(&pool, mandate.id, order.id, NOW + DAY, NOW)
        .await
        .unwrap();
    let noticed = get(&pool, mandate.id).await;
    assert_eq!(noticed.notice_order_id, Some(order.id));
    assert_eq!(noticed.next_at, Some(NOW + DAY));

    // A failed charge closes the order and counts.
    let failures = mandates::failed(&pool, mandate.id, "NOTENOUGH", NOW + DAY + 6 * 3600, NOW)
        .await
        .unwrap();
    assert_eq!(failures, 1);
    let failed = get(&pool, mandate.id).await;
    assert_eq!(failed.failures, 1);
    assert_eq!(failed.renewal_order_id, None);
    assert_eq!(failed.state, State::Active);
    assert_eq!(failed.next_at, Some(NOW + DAY + 6 * 3600));
    assert_eq!(
        orders::get(&pool, order.id).await.unwrap().unwrap().status,
        Status::Closed
    );
    assert_eq!(
        queued(&pool, alice).await,
        ["mandate.created", "mandate.charge_failed"]
    );

    // The next try is paid: the period is granted and the failures forgotten.
    let Placed::Order(order) = mandates::place_renewal(&pool, &registry, mandate.id, NOW + 10)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    let before = mandates::paid_until(&pool, &registry, alice, PRODUCT, NOW)
        .await
        .unwrap();
    assert_eq!(before, NOW);
    match orders::fulfil(&pool, &registry, order.id, "T2", None, NOW + 20)
        .await
        .unwrap()
    {
        Fulfilment::Paid { .. } => {}
        other => panic!("{other:?}"),
    }
    assert!(
        !mandates::renewed(&pool, mandate.id, order.id + 1, NOW + 20)
            .await
            .unwrap()
    );
    assert_eq!(
        get(&pool, mandate.id).await.renewal_order_id,
        Some(order.id)
    );
    assert!(
        mandates::renewed(&pool, mandate.id, order.id, NOW + 20)
            .await
            .unwrap()
    );
    // Once only: the next report of the same payment changes nothing.
    assert!(
        !mandates::renewed(&pool, mandate.id, order.id, NOW + 21)
            .await
            .unwrap()
    );
    let renewed = get(&pool, mandate.id).await;
    assert_eq!(renewed.renewal_order_id, None);
    assert_eq!(renewed.failures, 0);
    assert_eq!(renewed.next_at, Some(NOW + 20));
    assert!(
        mandates::paid_until(&pool, &registry, alice, PRODUCT, NOW)
            .await
            .unwrap()
            > NOW + 27 * DAY
    );
}

#[tokio::test]
async fn a_higher_price_waits_for_consent_and_a_lower_one_is_charged() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;

    // Consented to 9 yuan, the plan costs 10 now.
    let mandate = active(&pool, alice, "month", 900, "C1").await;
    assert_eq!(
        mandates::renewal_price(&pool, &registry, alice, PRODUCT, "month", "CNY", NOW)
            .await
            .unwrap(),
        Some(1000)
    );
    assert_eq!(
        mandates::place_renewal(&pool, &registry, mandate.id, NOW)
            .await
            .unwrap(),
        Placed::Higher(1000)
    );
    assert!(
        mandates::ask_consent(&pool, mandate.id, 1000, NOW + 3 * DAY, NOW)
            .await
            .unwrap()
    );
    let waiting = get(&pool, mandate.id).await;
    assert_eq!(waiting.state, State::AwaitingConsent);
    assert_eq!(waiting.new_price, Some(1000));
    assert_eq!(waiting.next_price(), 1000);
    assert_eq!(waiting.price, 900);
    assert_eq!(waiting.next_at, Some(NOW + 3 * DAY));
    // It waits: nothing is charged, and it is asked once.
    assert_eq!(
        mandates::place_renewal(&pool, &registry, mandate.id, NOW)
            .await
            .unwrap(),
        Placed::NotActive
    );
    assert!(
        !mandates::ask_consent(&pool, mandate.id, 1100, NOW, NOW)
            .await
            .unwrap()
    );
    assert!(
        mandates::ask_consent(&pool, mandate.id, 0, NOW, NOW)
            .await
            .is_err()
    );

    // Only its account accepts.
    assert_eq!(
        mandates::accept(&pool, mandate.id, bob, Actor::User, None, NOW)
            .await
            .unwrap(),
        None
    );
    let accepted = mandates::accept(&pool, mandate.id, alice, Actor::User, None, NOW + 60)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(accepted.state, State::Active);
    assert_eq!(accepted.price, 1000);
    assert_eq!(accepted.new_price, None);
    assert_eq!(accepted.next_at, Some(NOW + 60));
    assert_eq!(
        mandates::accept(&pool, mandate.id, alice, Actor::User, None, NOW + 60)
            .await
            .unwrap(),
        None
    );
    let Placed::Order(order) = mandates::place_renewal(&pool, &registry, mandate.id, NOW + 60)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!(order.amount, 1000);

    // Consented to 12 yuan: the 10 it costs now is charged.
    let bobs = active(&pool, bob, "month", 1200, "C2").await;
    let Placed::Order(order) = mandates::place_renewal(&pool, &registry, bobs.id, NOW)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!(order.amount, 1000);
}

#[tokio::test]
async fn a_plan_no_longer_sold_is_not_renewed() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    // The quarter has no price in CNY.
    let mandate = active(&pool, alice, "quarter", 2500, "C1").await;
    assert_eq!(
        mandates::place_renewal(&pool, &registry(), mandate.id, NOW)
            .await
            .unwrap(),
        Placed::NotSold
    );
    assert_eq!(
        mandates::renewal_price(&pool, &registry(), alice, PRODUCT, "quarter", "CNY", NOW)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn ending_a_mandate_cancels_it_at_the_channel() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;

    // The account cancels while a period is being charged.
    let mandate = active(&pool, alice, "month", 1000, "C1").await;
    let Placed::Order(order) = mandates::place_renewal(&pool, &registry, mandate.id, NOW)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    let ended = mandates::end(
        &pool,
        &registry,
        mandate.id,
        EndReason::Account,
        Actor::User,
        None,
        NOW + 60,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.end_reason, Some(EndReason::Account));
    assert_eq!(ended.ended_at, Some(NOW + 60));
    assert_eq!(ended.cancel_at, Some(NOW + 60));
    assert_eq!(ended.next_at, None);
    assert_eq!(ended.renewal_order_id, None);
    assert_eq!(
        orders::get(&pool, order.id).await.unwrap().unwrap().status,
        Status::Closed
    );
    assert_eq!(
        queued(&pool, alice).await,
        ["mandate.created", "mandate.cancelled"]
    );
    // Once.
    assert_eq!(
        mandates::end(
            &pool,
            &registry,
            mandate.id,
            EndReason::Account,
            Actor::User,
            None,
            NOW + 60,
        )
        .await
        .unwrap(),
        None
    );
    assert_eq!(
        mandates::current(&pool, alice, PRODUCT).await.unwrap(),
        None
    );

    // The channel cancelled it itself: nothing to ask it.
    let bobs = active(&pool, bob, "month", 1000, "C2").await;
    let ended = mandates::end(
        &pool,
        &registry,
        bobs.id,
        EndReason::Channel,
        Actor::Server,
        None,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.cancel_at, None);

    // Never signed: it simply ends, and no plugin hears of it.
    let pending = create(&pool, carol, "month", 1000, NOW).await;
    let ended = mandates::end(
        &pool,
        &registry,
        pending.id,
        EndReason::Unsigned,
        Actor::Server,
        None,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ended.state, State::Ended);
    assert_eq!(ended.cancel_at, None);
    assert!(queued(&pool, carol).await.is_empty());
    // Signed too late: the channel is to cancel it.
    let Signed::Over(over) = mandates::signed(&pool, pending.id, "C3", NOW + 90)
        .await
        .unwrap()
    else {
        panic!("not over");
    };
    assert_eq!(over.state, State::Ended);
    assert_eq!(over.cancel_at, Some(NOW + 90));
    assert_eq!(
        mandates::signed(&pool, pending.id, "C3", NOW + 91)
            .await
            .unwrap(),
        Signed::Already
    );

    let due: Vec<i64> = mandates::cancels_due(&pool, NOW + 100, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|mandate| mandate.id)
        .collect();
    assert_eq!(due, [mandate.id, pending.id]);
    mandates::cancel_at(&pool, mandate.id, None).await.unwrap();
    mandates::cancel_at(&pool, pending.id, Some(NOW + 3600))
        .await
        .unwrap();
    assert!(
        mandates::cancels_due(&pool, NOW + 100, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn the_renewal_job_sees_live_mandates_when_due() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let carol = user(&pool, "carol").await;
    let first = active(&pool, alice, "month", 1000, "C1").await;
    let second = active(&pool, bob, "month", 1000, "C2").await;
    let third = create(&pool, carol, "month", 1000, NOW).await;
    mandates::schedule(&pool, first.id, State::Active, NOW + 50, NOW)
        .await
        .unwrap();
    mandates::schedule(&pool, second.id, State::Active, NOW + 10, NOW)
        .await
        .unwrap();

    let ids = |list: Vec<Mandate>| list.into_iter().map(|m| m.id).collect::<Vec<_>>();
    assert!(mandates::due(&pool, NOW, 10).await.unwrap().is_empty());
    assert_eq!(
        ids(mandates::due(&pool, NOW + 10, 10).await.unwrap()),
        [second.id]
    );
    assert_eq!(
        ids(mandates::due(&pool, NOW + 3600, 10).await.unwrap()),
        [second.id, first.id, third.id]
    );
    assert_eq!(
        ids(mandates::due(&pool, NOW + 3600, 1).await.unwrap()),
        [second.id]
    );

    // Ended mandates are not looked at, nor scheduled again.
    mandates::end(
        &pool,
        &registry(),
        second.id,
        EndReason::Admin,
        Actor::Admin,
        None,
        NOW,
    )
    .await
    .unwrap();
    mandates::schedule(&pool, second.id, State::Active, NOW, NOW)
        .await
        .unwrap();
    assert_eq!(get(&pool, second.id).await.next_at, None);
    assert_eq!(
        ids(mandates::due(&pool, NOW + 3600, 10).await.unwrap()),
        [first.id, third.id]
    );
    // A mandate that moved on since the job looked at it keeps the time of its new state.
    mandates::ask_consent(&pool, first.id, 1200, NOW + 900, NOW)
        .await
        .unwrap();
    mandates::schedule(&pool, first.id, State::Active, NOW + 60, NOW)
        .await
        .unwrap();
    assert_eq!(get(&pool, first.id).await.next_at, Some(NOW + 900));
    assert!(!mandates::account_leaving(&pool, alice).await.unwrap());
    assert!(mandates::account_leaving(&pool, 999_999).await.unwrap());
}

#[tokio::test]
async fn a_trial_that_a_mandate_starts_ends_with_it() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let mandate = create_trial(&pool, alice, "year", 10_000, Some("try"), NOW).await;
    assert_eq!(mandate.trial.as_deref(), Some("try"));
    let Signed::Active(mandate) = mandates::signed(&pool, mandate.id, "C1", NOW)
        .await
        .unwrap()
    else {
        panic!("not signed");
    };

    // Only the trials that need a mandate, once.
    assert_eq!(
        trials::start_signed(
            &pool,
            &registry,
            alice,
            PRODUCT,
            "month",
            &mandate.number,
            NOW
        )
        .await
        .unwrap()
        .unwrap_err(),
        trials::Refusal::NoTrial
    );
    let entitlement = trials::start_signed(
        &pool,
        &registry,
        alice,
        PRODUCT,
        "try",
        &mandate.number,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(entitlement.paid_until, NOW + 7 * DAY);
    assert_eq!(
        trials::start_signed(
            &pool,
            &registry,
            alice,
            PRODUCT,
            "try",
            &mandate.number,
            NOW
        )
        .await
        .unwrap()
        .unwrap_err(),
        trials::Refusal::Used
    );
    assert_eq!(
        trials::used(&pool, alice, PRODUCT).await.unwrap(),
        Some(("try".to_owned(), NOW))
    );
    // The trial is not offered without a mandate.
    assert_eq!(
        trials::start(
            &pool,
            &registry,
            alice,
            PRODUCT,
            "try",
            Actor::User,
            gono_server_core::hooks::Client::Browser,
            None,
            NOW,
        )
        .await
        .unwrap()
        .unwrap_err(),
        trials::Refusal::NoTrial
    );

    // Cancelling the mandate a day in ends the trial then.
    mandates::end(
        &pool,
        &registry,
        mandate.id,
        EndReason::Account,
        Actor::User,
        None,
        NOW + DAY,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        mandates::paid_until(&pool, &registry, alice, PRODUCT, NOW)
            .await
            .unwrap(),
        NOW + DAY
    );
}

#[tokio::test]
async fn a_paid_period_keeps_the_trial_when_the_mandate_ends() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let mandate = create_trial(&pool, alice, "year", 10_000, Some("try"), NOW).await;
    let Signed::Active(mandate) = mandates::signed(&pool, mandate.id, "C1", NOW)
        .await
        .unwrap()
    else {
        panic!("not signed");
    };
    trials::start_signed(
        &pool,
        &registry,
        alice,
        PRODUCT,
        "try",
        &mandate.number,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    let Placed::Order(order) = mandates::place_renewal(&pool, &registry, mandate.id, NOW)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    orders::fulfil(&pool, &registry, order.id, "T1", None, NOW)
        .await
        .unwrap();
    mandates::renewed(&pool, mandate.id, order.id, NOW)
        .await
        .unwrap();
    mandates::end(
        &pool,
        &registry,
        mandate.id,
        EndReason::Account,
        Actor::User,
        None,
        NOW + DAY,
    )
    .await
    .unwrap()
    .unwrap();
    // The week's trial and the year paid.
    assert!(
        mandates::paid_until(&pool, &registry, alice, PRODUCT, NOW)
            .await
            .unwrap()
            > NOW + 365 * DAY
    );
}

#[tokio::test]
async fn deleting_an_account_cancels_its_mandates() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let mandate = active(&pool, alice, "month", 1000, "C1").await;
    let pending = {
        // Another product's mandate, never signed.
        mandates::create(
            &pool,
            &NewMandate {
                user_id: alice,
                product: "example-remote",
                plan: "month",
                currency: "CNY",
                price: 1000,
                channel: CHANNEL,
                method: None,
                trial: None,
                pays: Pays::Plan,
            },
            NOW,
        )
        .await
        .unwrap()
        .unwrap()
    };

    let review = deletion::review(&pool, &registry, alice, 10, NOW)
        .await
        .unwrap();
    assert!(
        review.endings.contains(&Ending::AutoRenewal {
            product: PRODUCT.to_owned(),
            channel: CHANNEL.to_owned(),
        }),
        "{:?}",
        review.endings
    );
    assert_eq!(
        review
            .endings
            .iter()
            .filter(|ending| ending.as_str() == "auto_renewal")
            .count(),
        1
    );

    users::delete(&pool, &Username::new("alice").unwrap(), Actor::Admin, None)
        .await
        .unwrap();
    let cancelled = get(&pool, mandate.id).await;
    assert_eq!(cancelled.state, State::Cancelled);
    assert_eq!(cancelled.end_reason, Some(EndReason::AccountDeleted));
    // Its channel is still asked to cancel it.
    assert!(cancelled.cancel_at.is_some());
    let pending = get(&pool, pending.id).await;
    assert_eq!(pending.state, State::Cancelled);
    assert_eq!(pending.cancel_at, None);
    assert!(mandates::due(&pool, i64::MAX, 10).await.unwrap().is_empty());
}

fn skus() -> BTreeMap<String, SkuConfig> {
    BTreeMap::from([
        (
            "app.month".to_owned(),
            SkuConfig {
                product: PRODUCT.to_owned(),
                plan: "month".to_owned(),
            },
        ),
        (
            "app.gone".to_owned(),
            SkuConfig {
                product: PRODUCT.to_owned(),
                plan: "weekly".to_owned(),
            },
        ),
    ])
}

fn purchase<'a>(channel_ref: &'a str, original_ref: Option<&'a str>) -> Purchase<'a> {
    Purchase {
        sku: "app.month",
        channel_ref,
        original_ref,
        amount: 600,
        currency: "CNY",
        at: NOW - 60,
        quantity: 1,
        expires: Some(NOW + 30 * DAY),
        state: Held::Active,
        family_shared: false,
        account: None,
    }
}

const REFUNDED: Held<'static> = Held::Revoked {
    at: NOW,
    reason: "refunded",
    partial: None,
};

async fn apply(pool: &Pool, user_id: Option<i64>, purchase: &Purchase<'_>, now: i64) -> Applied {
    receipts::apply(
        pool,
        &registry(),
        "store",
        &skus(),
        user_id,
        purchase,
        None,
        now,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn store_receipts_are_taken_once_and_renewals_follow_them() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;

    // A notification of a subscription nobody sent a receipt for waits.
    assert_eq!(
        apply(&pool, None, &purchase("T1", None), NOW).await,
        Applied::UnknownAccount
    );

    let Applied::Granted(receipt, order) =
        apply(&pool, Some(alice), &purchase("T1", None), NOW).await
    else {
        panic!("not granted");
    };
    assert_eq!(receipt.user_id, alice);
    assert_eq!(receipt.original_ref, "T1");
    assert_eq!(receipt.product, PRODUCT);
    assert_eq!(receipt.plan, "month");
    assert_eq!(receipt.amount, 600);
    assert_eq!(receipt.expires_at, Some(NOW + 30 * DAY));
    assert_eq!(receipt.order_id, Some(order.id));
    assert_eq!(order.status, Status::Paid);
    assert_eq!(order.amount, 600);
    assert_eq!(order.channel, "store");
    assert_eq!(order.channel_ref.as_deref(), Some("T1"));
    let one_period = mandates::paid_until(&pool, &registry, alice, PRODUCT, NOW)
        .await
        .unwrap();
    assert!(one_period > NOW + 27 * DAY, "{one_period}");

    // Sent again, by the account or another.
    let Applied::Known(known) = apply(&pool, Some(alice), &purchase("T1", None), NOW + 5).await
    else {
        panic!("not known");
    };
    assert_eq!(known.id, receipt.id);
    assert_eq!(
        apply(&pool, Some(bob), &purchase("T1", None), NOW).await,
        Applied::Taken
    );
    // A renewal of alice's subscription is hers, sent by nobody or by her.
    assert_eq!(
        apply(&pool, Some(bob), &purchase("T2", Some("T1")), NOW).await,
        Applied::Taken
    );
    let Applied::Granted(renewal, _) = apply(&pool, None, &purchase("T2", Some("T1")), NOW).await
    else {
        panic!("not granted");
    };
    assert_eq!(renewal.user_id, alice);
    assert_eq!(renewal.original_ref, "T1");
    assert!(
        mandates::paid_until(&pool, &registry, alice, PRODUCT, NOW)
            .await
            .unwrap()
            > one_period + 27 * DAY
    );
    // The end the store reports is kept.
    let later = Purchase {
        expires: Some(NOW + 60 * DAY),
        ..purchase("T2", Some("T1"))
    };
    let Applied::Known(known) = apply(&pool, None, &later, NOW).await else {
        panic!("not known");
    };
    assert_eq!(known.expires_at, Some(NOW + 60 * DAY));

    // What the server does not sell, or cannot read.
    let unknown = Purchase {
        sku: "app.other",
        ..purchase("T3", None)
    };
    assert_eq!(
        apply(&pool, Some(bob), &unknown, NOW).await,
        Applied::UnknownSku
    );
    let gone = Purchase {
        sku: "app.gone",
        ..purchase("T3", None)
    };
    assert_eq!(
        apply(&pool, Some(bob), &gone, NOW).await,
        Applied::UnknownSku
    );
    for invalid in [
        purchase("", None),
        Purchase {
            amount: -1,
            ..purchase("T3", None)
        },
        Purchase {
            currency: "",
            ..purchase("T3", None)
        },
        Purchase {
            sku: "",
            ..purchase("T3", None)
        },
    ] {
        assert_eq!(
            apply(&pool, Some(bob), &invalid, NOW).await,
            Applied::Invalid
        );
    }
    assert!(
        receipts::by_channel_ref(&pool, "store", "T3")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(receipts::of_user(&pool, alice).await.unwrap().len(), 2);
    assert!(receipts::of_user(&pool, bob).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_notification_goes_to_the_account_the_store_names_until_a_receipt_does() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;

    // An id that is no account: it waits as before.
    let nobody = Purchase {
        account: Some(alice + bob + 100),
        ..purchase("T1", None)
    };
    assert_eq!(
        apply(&pool, None, &nobody, NOW).await,
        Applied::UnknownAccount
    );
    // The account the store's data names, when no receipt named one.
    let named = Purchase {
        account: Some(bob),
        ..purchase("T1", None)
    };
    let Applied::Granted(receipt, _) = apply(&pool, None, &named, NOW).await else {
        panic!("not granted");
    };
    assert_eq!(receipt.user_id, bob);
    // The subscription's account comes first: a renewal naming another is still bob's.
    let renewal = Purchase {
        account: Some(alice),
        ..purchase("T2", Some("T1"))
    };
    let Applied::Granted(renewal, _) = apply(&pool, None, &renewal, NOW).await else {
        panic!("not granted");
    };
    assert_eq!(renewal.user_id, bob);
    // And a receipt's account before anything the store names.
    let sent = Purchase {
        account: Some(bob),
        ..purchase("T3", None)
    };
    let Applied::Granted(sent, _) = apply(&pool, Some(alice), &sent, NOW).await else {
        panic!("not granted");
    };
    assert_eq!(sent.user_id, alice);
}

#[tokio::test]
async fn a_revoked_store_purchase_is_taken_back() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let Applied::Granted(_, order) = apply(&pool, Some(alice), &purchase("T1", None), NOW).await
    else {
        panic!("not granted");
    };
    let revoked = Purchase {
        state: REFUNDED,
        ..purchase("T1", None)
    };
    let Applied::Revoked(receipt) = apply(&pool, None, &revoked, NOW + 60).await else {
        panic!("not revoked");
    };
    assert_eq!(receipt.revoked_at, Some(NOW + 60));
    assert_eq!(
        orders::get(&pool, order.id).await.unwrap().unwrap().status,
        Status::Refunded
    );
    assert!(
        entitlements::get(&pool, &registry, alice, PRODUCT, NOW + 120)
            .await
            .unwrap()
            .is_none_or(|entitlement| entitlement.paid_until <= NOW + 120)
    );
    // Once; and a purchase reported again after it is still revoked.
    let Applied::Revoked(again) = apply(&pool, None, &revoked, NOW + 90).await else {
        panic!("not revoked");
    };
    assert_eq!(again.revoked_at, Some(NOW + 60));
    assert!(matches!(
        apply(&pool, Some(alice), &purchase("T1", None), NOW + 90).await,
        Applied::Revoked(_)
    ));

    // Revoked before the server heard of it: nothing is granted.
    let Applied::Revoked(receipt) = apply(
        &pool,
        Some(alice),
        &Purchase {
            state: REFUNDED,
            ..purchase("T5", None)
        },
        NOW,
    )
    .await
    else {
        panic!("not revoked");
    };
    assert_eq!(receipt.order_id, None);
    assert_eq!(receipt.revoked_at, Some(NOW));
}

#[tokio::test]
async fn store_purchases_count_units_sharing_partial_refunds_and_reinstatements() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    // Three units of a month: one order of three, granted three months.
    let Applied::Granted(_, order) = apply(
        &pool,
        Some(alice),
        &Purchase {
            quantity: 3,
            amount: 1800,
            ..purchase("U1", None)
        },
        NOW,
    )
    .await
    else {
        panic!("not granted");
    };
    assert_eq!((order.quantity, order.amount), (3, 1800));
    let entitlement = entitlements::get(&pool, &registry, alice, PRODUCT, NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(entitlement.paid_until >= NOW + 89 * DAY, "three months");
    // More than a thousand units is no purchase.
    assert_eq!(
        apply(
            &pool,
            Some(alice),
            &Purchase {
                quantity: 1001,
                ..purchase("U2", None)
            },
            NOW,
        )
        .await,
        Applied::Invalid
    );

    // Shared by a family member: granted, booked at 0.
    let bob = user(&pool, "bob").await;
    let Applied::Granted(receipt, order) = apply(
        &pool,
        Some(bob),
        &Purchase {
            family_shared: true,
            ..purchase("F1", None)
        },
        NOW,
    )
    .await
    else {
        panic!("not granted");
    };
    assert_eq!((receipt.amount, order.amount, order.price), (0, 0, 0));

    // A partial refund of the store's leaves the purchase in force.
    let partial = Purchase {
        state: Held::Revoked {
            at: NOW,
            reason: "refunded",
            partial: Some(200),
        },
        ..purchase("P1", None)
    };
    let Applied::Granted(_, order) = apply(&pool, Some(alice), &purchase("P1", None), NOW).await
    else {
        panic!("not granted");
    };
    assert!(matches!(
        apply(&pool, None, &partial, NOW + 60).await,
        Applied::Known(receipt) if receipt.revoked_at.is_none()
    ));
    assert_eq!(
        orders::get(&pool, order.id).await.unwrap().unwrap().status,
        Status::Paid
    );

    // Revoked, then given back: a new order of its plan is paid and granted.
    let revoked = Purchase {
        state: REFUNDED,
        ..purchase("P1", None)
    };
    assert!(matches!(
        apply(&pool, None, &revoked, NOW + 120).await,
        Applied::Revoked(_)
    ));
    let Applied::Granted(receipt, again) = apply(
        &pool,
        None,
        &Purchase {
            state: Held::Reinstated,
            ..purchase("P1", None)
        },
        NOW + 180,
    )
    .await
    else {
        panic!("not reinstated");
    };
    assert_ne!(again.id, order.id);
    assert_eq!(again.status, Status::Paid);
    assert_eq!(receipt.order_id, Some(again.id));
    assert_eq!(receipt.revoked_at, None);
    // Reported again, it changes nothing.
    assert!(matches!(
        apply(
            &pool,
            None,
            &Purchase {
                state: Held::Reinstated,
                ..purchase("P1", None)
            },
            NOW + 240,
        )
        .await,
        Applied::Known(_)
    ));
}
