//! Mandates of postpaid bills (D42) and organizations' auto-renewal and trials (D43) against a
//! real database (SQLite, or MySQL with `GONO_TEST_MYSQL_URL`): a bill issued after the
//! mandate was signed is collected through it up to its cap, paid by the order the mandate
//! charges, or left to its page when the charge fails or the mandate ends; a bill whose
//! collection never started is found again; two failures in a
//! row are counted for the mandate's end; each metered product's bills have a mandate of their
//! own (D45); an organization's renewal renews its add-on seats at a price that
//! includes them, and a refund of the renewal gives the seats their end back; handing an
//! organization over ends its mandates; an organization tries a
//! product sold to organizations once.

use gono_server_core::{
    Username,
    audit::Actor,
    bills::{self, Bill},
    credits::{self, By},
    db::{self, Pool},
    deletion::{self, Ending},
    entitlements::{self, NewGrant, Source},
    hooks::Client,
    mandates::{
        self, Collected, Collection, EndReason, Mandate, NewMandate, Pays, Placed, PlacedBill,
        Refusal, Signed, State,
    },
    orders::{self, Fulfilment, Status},
    organizations,
    products::Products,
    refunds::{self, Effect, NewRefund},
    trials,
    users::{self, NewUser},
};

/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const DAY: i64 = 86_400;
const CHANNEL: &str = "example-pay";

/// Two metered products (D45), a team product sold to organizations with add-on seats and a
/// trial, and a solo product with a trial that is not.
fn registry() -> Products {
    Products::from_toml(
        r#"
[products.metered]
name = "Metered"
class = "licence-only"
services = ["files", "relay"]

[products.metered.plans.month]
months = 1

[products.metered.sale]
utc_offset = "+08:00"

[products.metered.sale.prices.CNY]
month = "10"

[products.metered.meters.relay_bytes]
unit = "1 GB"
prices.CNY = "0.80"

[products.storage]
name = "Storage"
class = "licence-only"
services = ["webdav"]

[products.storage.plans.month]
months = 1

[products.storage.sale.prices.CNY]
month = "5"

[products.storage.meters.requests]
unit = 10000
prices.CNY = "0.01"

[products.team]
name = "Team"
class = "licence-only"
organizations = true
seats = 3
services = ["files"]

[products.team.tiers.team]
rank = 1

[products.team.plans.team-month]
tier = "team"
months = 1

[products.team.plans.try]
tier = "team"
days = 7
trial = true

[products.team.sale.prices.CNY]
team-month = "100"

[products.team.sale.seat_prices.CNY]
team = "30"

[products.solo]
name = "Solo"
class = "licence-only"

[products.solo.plans.month]
months = 1

[products.solo.plans.try]
days = 7
trial = true

[products.solo.sale.prices.CNY]
month = "10"
"#,
    )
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

fn by() -> By<'static> {
    Actor::Cli.into()
}

/// Makes `user_id` postpaid in CNY for the `metered` product, up to `cap` a month.
async fn postpaid(pool: &Pool, user_id: i64, cap: Option<i64>) {
    postpaid_for(pool, user_id, "metered", cap).await;
}

/// Makes `user_id` postpaid in CNY for metered `product`, up to `cap` a month.
async fn postpaid_for(pool: &Pool, user_id: i64, product: &str, cap: Option<i64>) {
    credits::set_currency(pool, user_id, product, "CNY", Actor::Admin.into(), NOW)
        .await
        .unwrap()
        .unwrap();
    credits::set_postpaid(pool, user_id, product, true, cap, Actor::Admin.into(), NOW)
        .await
        .unwrap()
        .unwrap();
}

/// A signed mandate of `user_id` paying `pays` of `product` at `price`, signed at `at`.
async fn signed(
    pool: &Pool,
    user_id: i64,
    pays: Pays,
    product: &str,
    plan: &str,
    price: i64,
    at: i64,
) -> Mandate {
    let mandate = mandates::create(
        pool,
        &NewMandate {
            user_id,
            product,
            pays,
            plan,
            currency: "CNY",
            price,
            channel: CHANNEL,
            method: None,
            trial: None,
        },
        at,
    )
    .await
    .unwrap()
    .unwrap();
    match mandates::signed(pool, mandate.id, &format!("C-{}", mandate.number), at)
        .await
        .unwrap()
    {
        Signed::Active(mandate) => mandate,
        other => panic!("{other:?}"),
    }
}

/// An issued bill of `user_id` for the `metered` product of `amount` for the month from
/// `start`, issued at `issued_at`.
async fn bill(pool: &Pool, user_id: i64, amount: i64, start: i64, issued_at: i64) -> Bill {
    bill_of(pool, user_id, "metered", amount, start, issued_at).await
}

/// An issued bill of `user_id` for metered `product` of `amount` for the month from `start`,
/// issued at `issued_at`.
async fn bill_of(
    pool: &Pool,
    user_id: i64,
    product: &str,
    amount: i64,
    start: i64,
    issued_at: i64,
) -> Bill {
    let mut tx = db::begin_immediate(pool).await.unwrap();
    let id = db::next_id(&mut tx, "bills").await.unwrap();
    let number = format!("{}{id:06}", bills::NUMBER_PREFIX);
    sqlx::query(
        "INSERT INTO bills (id, number, user_id, product, currency, period_start, period_end, \
         amount, state, issued_at, due_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'CNY', ?, ?, ?, 'issued', ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&number)
    .bind(user_id)
    .bind(product)
    .bind(start)
    .bind(start + 30 * DAY)
    .bind(amount)
    .bind(issued_at)
    .bind(issued_at + 7 * DAY)
    .bind(issued_at)
    .bind(issued_at)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    bills::by_number(pool, &number).await.unwrap().unwrap()
}

async fn collection(pool: &Pool, bill: &Bill) -> Option<Collection> {
    mandates::collection_of(pool, bill.id)
        .await
        .unwrap()
        .map(|(collection, ..)| collection)
}

async fn get(pool: &Pool, id: i64) -> Mandate {
    mandates::get(pool, id).await.unwrap().unwrap()
}

#[tokio::test]
async fn bills_are_collected_through_a_mandate_of_bills_up_to_its_cap() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    postpaid(&pool, alice, Some(50_000)).await;
    // A bill issued before the mandate was signed is not collected.
    let before = bill(&pool, alice, 1_000, NOW - 40 * DAY, NOW - DAY).await;

    let mandate = signed(
        &pool,
        alice,
        Pays::Bills,
        "metered",
        mandates::BILLS_PLAN,
        20_000,
        NOW,
    )
    .await;
    assert_eq!(mandate.pays, Pays::Bills);
    // One mandate of a product's bills per account, and it is not a plan's auto-renewal.
    let again = mandates::create(
        &pool,
        &NewMandate {
            user_id: alice,
            product: "metered",
            pays: Pays::Bills,
            plan: mandates::BILLS_PLAN,
            currency: "CNY",
            price: 10_000,
            channel: CHANNEL,
            method: None,
            trial: None,
        },
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(again, Err(Refusal::Renewing));
    assert_eq!(
        mandates::current(&pool, alice, "metered").await.unwrap(),
        None
    );
    assert_eq!(mandates::live(&pool, alice, "metered").await.unwrap(), None);
    assert_eq!(
        mandates::of_bills(&pool, alice, "metered")
            .await
            .unwrap()
            .map(|found| found.id),
        Some(mandate.id)
    );
    let plan = signed(&pool, alice, Pays::Plan, "metered", "month", 1_000, NOW).await;
    assert_eq!(
        mandates::current(&pool, alice, "metered")
            .await
            .unwrap()
            .map(|found| found.id),
        Some(plan.id)
    );

    assert_eq!(
        mandates::collect_bill(&pool, &before, NOW).await.unwrap(),
        Collected::NoMandate
    );
    assert_eq!(collection(&pool, &before).await, None);

    let issued_at = NOW + 2 * DAY;
    let first = bill(&pool, alice, 12_000, NOW - 10 * DAY, issued_at).await;
    match mandates::collect_bill(&pool, &first, issued_at)
        .await
        .unwrap()
    {
        Collected::Collecting(found) => assert_eq!(found.id, mandate.id),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        collection(&pool, &first).await,
        Some(Collection::Collecting)
    );
    // The renewal job looks at it now.
    assert!(
        get(&pool, mandate.id)
            .await
            .next_at
            .is_some_and(|at| at <= issued_at)
    );

    // Above the cap: not charged.
    let big = bill(&pool, alice, 30_000, NOW + 20 * DAY, issued_at).await;
    assert!(matches!(
        mandates::collect_bill(&pool, &big, issued_at)
            .await
            .unwrap(),
        Collected::OverCap(_)
    ));
    assert_eq!(
        mandates::collection_of(&pool, big.id).await.unwrap(),
        Some((Collection::OverCap, 20_000, "CNY".to_owned()))
    );

    // The renewal job places the order paying the bill; the mandate charges one at a time.
    let PlacedBill::Order(order) = mandates::place_bill(&pool, &products, mandate.id, issued_at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!(order.plan, first.number);
    assert_eq!(order.amount, 12_000);
    assert_eq!(order.mandate_id, Some(mandate.id));
    assert_eq!(
        get(&pool, mandate.id).await.renewal_order_id,
        Some(order.id)
    );
    assert_eq!(
        mandates::place_bill(&pool, &products, mandate.id, issued_at)
            .await
            .unwrap(),
        PlacedBill::NotActive
    );

    match orders::fulfil(&pool, &products, order.id, "T1", None, issued_at + 60)
        .await
        .unwrap()
    {
        Fulfilment::Paid { .. } => {}
        other => panic!("{other:?}"),
    }
    assert!(
        mandates::renewed(&pool, mandate.id, order.id, issued_at + 60)
            .await
            .unwrap()
    );
    let paid = bills::by_number(&pool, &first.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paid.state, bills::State::Paid);
    assert_eq!(collection(&pool, &first).await, Some(Collection::Collected));
    assert_eq!(
        mandates::place_bill(&pool, &products, mandate.id, issued_at + 60)
            .await
            .unwrap(),
        PlacedBill::Nothing
    );
    let mut collections = mandates::collections(&pool, alice).await.unwrap();
    collections.sort_unstable_by_key(|(id, _)| *id);
    assert_eq!(
        collections,
        vec![
            (first.id, Collection::Collected),
            (big.id, Collection::OverCap)
        ]
    );

    // Deleting the account cancels it, as any mandate.
    let review = deletion::review(&pool, &products, alice, 10, NOW)
        .await
        .unwrap();
    assert!(
        review.endings.contains(&Ending::AutomaticBills {
            product: "metered".to_owned(),
            channel: CHANNEL.to_owned()
        }),
        "{:?}",
        review.endings
    );
}

#[tokio::test]
async fn bills_whose_collection_never_started_are_found_again() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    postpaid(&pool, alice, Some(50_000)).await;
    postpaid(&pool, bob, Some(50_000)).await;
    let before = bill(&pool, alice, 1_000, NOW - 40 * DAY, NOW - DAY).await;
    signed(
        &pool,
        alice,
        Pays::Bills,
        "metered",
        mandates::BILLS_PLAN,
        20_000,
        NOW,
    )
    .await;
    // Bob renews a plan automatically, not his bills.
    signed(&pool, bob, Pays::Plan, "metered", "month", 1_000, NOW).await;
    let issued_at = NOW + 2 * DAY;
    let missed = bill(&pool, alice, 12_000, NOW - 10 * DAY, issued_at).await;
    bill(&pool, bob, 12_000, NOW - 10 * DAY, issued_at).await;

    // Only the bill a mandate signed before it would collect.
    let found = bills::uncollected(&pool, 10).await.unwrap();
    assert_eq!(
        found.iter().map(|bill| bill.id).collect::<Vec<_>>(),
        [missed.id]
    );
    mandates::collect_bill(&pool, &found[0], issued_at + 60)
        .await
        .unwrap();
    assert_eq!(
        collection(&pool, &missed).await,
        Some(Collection::Collecting)
    );
    assert!(bills::uncollected(&pool, 10).await.unwrap().is_empty());
    assert_eq!(collection(&pool, &before).await, None);
}

#[tokio::test]
async fn a_failed_collection_leaves_the_bill_to_its_page() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let bob = user(&pool, "bob").await;
    postpaid(&pool, bob, None).await;
    let mandate = signed(
        &pool,
        bob,
        Pays::Bills,
        "metered",
        mandates::BILLS_PLAN,
        20_000,
        NOW,
    )
    .await;

    for (month, failures) in [(0, 1), (1, 2)] {
        let issued_at = NOW + (30 * month + 2) * DAY;
        let issued = bill(&pool, bob, 5_000, NOW + 30 * month * DAY, issued_at).await;
        assert!(matches!(
            mandates::collect_bill(&pool, &issued, issued_at)
                .await
                .unwrap(),
            Collected::Collecting(_)
        ));
        let PlacedBill::Order(order) =
            mandates::place_bill(&pool, &products, mandate.id, issued_at)
                .await
                .unwrap()
        else {
            panic!("no order");
        };
        assert_eq!(
            mandates::failed(&pool, mandate.id, "declined", issued_at, issued_at)
                .await
                .unwrap(),
            failures
        );
        assert_eq!(collection(&pool, &issued).await, Some(Collection::Failed));
        let closed = orders::get(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(closed.status, Status::Closed);
        // The bill is paid on its page, by an order of its own.
        let open = bills::by_number(&pool, &issued.number)
            .await
            .unwrap()
            .unwrap();
        assert!(open.state.unpaid());
        let own = bills::order(
            &pool,
            &products,
            bob,
            &issued.number,
            CHANNEL,
            None,
            issued_at,
        )
        .await
        .unwrap()
        .unwrap();
        orders::fulfil(
            &pool,
            &products,
            own.id,
            &format!("T-own-{month}"),
            None,
            issued_at + 60,
        )
        .await
        .unwrap();
        // Paid otherwise: the failed collection stays as it was.
        assert_eq!(collection(&pool, &issued).await, Some(Collection::Failed));
    }
    assert!(get(&pool, mandate.id).await.failures >= mandates::MAX_BILL_FAILURES);

    // Ended while it charges a bill: the bill goes back to its page.
    let issued_at = NOW + 62 * DAY;
    let issued = bill(&pool, bob, 5_000, NOW + 60 * DAY, issued_at).await;
    mandates::collect_bill(&pool, &issued, issued_at)
        .await
        .unwrap();
    let PlacedBill::Order(order) = mandates::place_bill(&pool, &products, mandate.id, issued_at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    mandates::end(
        &pool,
        &products,
        mandate.id,
        EndReason::Account,
        Actor::User,
        None,
        issued_at + 60,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(collection(&pool, &issued).await, None);
    let closed = orders::get(&pool, order.id).await.unwrap().unwrap();
    assert_eq!(closed.status, Status::Closed);
}

#[tokio::test]
async fn organizations_renew_their_add_on_seats_and_a_new_payer_signs_again() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let carol = user(&pool, "carol").await;
    let dave = user(&pool, "dave").await;
    let org = organizations::create(&pool, "Acme", carol, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    let holder = org.holder_id;
    let (product, plan) = products.plan("team", "team-month").unwrap();
    let (entitlement, _) = entitlements::grant(
        &pool,
        &products,
        holder,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE entitlements SET extra_seats = 2, extra_seats_until = ? WHERE user_id = ? \
         AND product = 'team'",
    )
    .bind(entitlement.paid_until)
    .bind(holder)
    .execute(&pool)
    .await
    .unwrap();

    // A month of the plan and of two seats at 30 yuan each.
    assert_eq!(
        mandates::renewal_price(&pool, &products, holder, "team", "team-month", "CNY", NOW)
            .await
            .unwrap(),
        Some(10_000 + 2 * 3_000)
    );
    assert_eq!(
        mandates::renewal_seats(&pool, &products, holder, "team", "team-month", "CNY", NOW)
            .await
            .unwrap(),
        2
    );
    // Accounts renew without seats.
    assert_eq!(
        mandates::renewal_price(&pool, &products, carol, "solo", "month", "CNY", NOW)
            .await
            .unwrap(),
        Some(1_000)
    );

    // Signed at the plan's price alone, the seats make it higher: it waits for consent.
    let low = signed(&pool, holder, Pays::Plan, "team", "team-month", 10_000, NOW).await;
    let renew_at = entitlement.paid_until - mandates::RENEW_LEAD_SECS;
    assert_eq!(
        mandates::place_renewal(&pool, &products, low.id, renew_at)
            .await
            .unwrap(),
        Placed::Higher(16_000)
    );
    mandates::end(
        &pool,
        &products,
        low.id,
        EndReason::Account,
        Actor::User,
        None,
        renew_at,
    )
    .await
    .unwrap();

    let mandate = signed(&pool, holder, Pays::Plan, "team", "team-month", 16_000, NOW).await;
    let Placed::Order(order) = mandates::place_renewal(&pool, &products, mandate.id, renew_at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!(order.seats, 2);
    assert_eq!(order.amount, 16_000);
    orders::fulfil(&pool, &products, order.id, "T-renew", None, renew_at + 60)
        .await
        .unwrap();
    let renewed = entitlements::get(&pool, &products, holder, "team", renew_at + 60)
        .await
        .unwrap()
        .unwrap();
    assert!(renewed.paid_until > entitlement.paid_until);
    assert_eq!(renewed.extra_seats, 2);
    assert_eq!(renewed.extra_seats_until, Some(renewed.paid_until));

    // Refunded in full, the seats end when they did before the renewal.
    refunds::refund(
        &pool,
        &products,
        &NewRefund {
            order_id: order.id,
            amount: 16_000,
            effect: Effect::Full,
            reason: "test",
            actor: Actor::Admin,
            origin: refunds::Origin::Admin,
            admin: None,
            channel_ref: None,
            client_ip: None,
        },
        renew_at + 120,
    )
    .await
    .unwrap()
    .unwrap();
    let refunded = entitlements::get(&pool, &products, holder, "team", renew_at + 120)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refunded.paid_until, entitlement.paid_until);
    assert_eq!(refunded.extra_seats, 2);
    assert_eq!(refunded.extra_seats_until, Some(entitlement.paid_until));

    // Handing the organization over ends its mandates; the new payer signs again.
    let invitation = organizations::invite(&pool, org.id, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    organizations::accept(&pool, &invitation.code, dave, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    organizations::set_payer(&pool, org.id, dave, &by(), NOW + 60)
        .await
        .unwrap()
        .unwrap();
    let ended = get(&pool, mandate.id).await;
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(ended.end_reason, Some(EndReason::PayerChanged));
    assert!(ended.cancel_at.is_some(), "cancelled at the channel too");
    assert_eq!(mandates::live(&pool, holder, "team").await.unwrap(), None);
}

#[tokio::test]
async fn an_organization_tries_a_product_sold_to_organizations_once() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let erin = user(&pool, "erin").await;
    let org = organizations::create(&pool, "Initech", erin, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    let holder = org.holder_id;
    let team = products.find("team").unwrap();
    let solo = products.find("solo").unwrap();
    assert!(trials::may_try(&pool, team, holder).await.unwrap());
    assert!(!trials::may_try(&pool, solo, holder).await.unwrap());
    assert!(trials::may_try(&pool, solo, erin).await.unwrap());

    assert!(start(&pool, &products, "team", holder).await.is_ok());
    assert!(matches!(
        start(&pool, &products, "team", holder).await,
        Err(trials::Refusal::Used)
    ));
    assert!(matches!(
        start(&pool, &products, "solo", holder).await,
        Err(trials::Refusal::NoTrial)
    ));
    // The payer's own trial is its own.
    assert!(start(&pool, &products, "team", erin).await.is_ok());
}

/// Starts the trial `try` of `product` for `user_id`.
async fn start(
    pool: &Pool,
    products: &Products,
    product: &str,
    user_id: i64,
) -> Result<entitlements::Entitlement, trials::Refusal> {
    trials::start(
        pool,
        products,
        user_id,
        product,
        "try",
        Actor::User,
        Client::Browser,
        None,
        NOW,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn each_metered_product_has_its_own_mandate_of_bills() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    postpaid_for(&pool, alice, "metered", Some(50_000)).await;
    postpaid_for(&pool, alice, "storage", Some(5_000)).await;
    let metered = signed(
        &pool,
        alice,
        Pays::Bills,
        "metered",
        mandates::BILLS_PLAN,
        20_000,
        NOW,
    )
    .await;
    // The other product's bills take a mandate of their own; still one per product.
    let storage = signed(
        &pool,
        alice,
        Pays::Bills,
        "storage",
        mandates::BILLS_PLAN,
        3_000,
        NOW,
    )
    .await;
    assert_ne!(metered.id, storage.id);
    for (product, mandate) in [("metered", &metered), ("storage", &storage)] {
        assert_eq!(
            mandates::of_bills(&pool, alice, product)
                .await
                .unwrap()
                .map(|found| found.id),
            Some(mandate.id)
        );
    }
    let again = mandates::create(
        &pool,
        &NewMandate {
            user_id: alice,
            product: "storage",
            pays: Pays::Bills,
            plan: mandates::BILLS_PLAN,
            currency: "CNY",
            price: 1_000,
            channel: CHANNEL,
            method: None,
            trial: None,
        },
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(again, Err(Refusal::Renewing));

    // Each product's bill is collected through its own mandate, at its own cap.
    let issued_at = NOW + 2 * DAY;
    let relay = bill_of(&pool, alice, "metered", 12_000, NOW - 10 * DAY, issued_at).await;
    let requests = bill_of(&pool, alice, "storage", 2_000, NOW - 10 * DAY, issued_at).await;
    let storage_before = get(&pool, storage.id).await;
    match mandates::collect_bill(&pool, &relay, issued_at)
        .await
        .unwrap()
    {
        Collected::Collecting(found) => assert_eq!(found.id, metered.id),
        other => panic!("{other:?}"),
    }
    let PlacedBill::Order(order) = mandates::place_bill(&pool, &products, metered.id, issued_at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!((order.product.as_str(), order.amount), ("metered", 12_000));
    match orders::fulfil(&pool, &products, order.id, "T1", None, issued_at + 60)
        .await
        .unwrap()
    {
        Fulfilment::Paid { .. } => {}
        other => panic!("{other:?}"),
    }
    assert!(
        mandates::renewed(&pool, metered.id, order.id, issued_at + 60)
            .await
            .unwrap()
    );
    assert_eq!(collection(&pool, &relay).await, Some(Collection::Collected));

    // The other product's mandate and bill were not touched.
    assert_eq!(get(&pool, storage.id).await, storage_before);
    assert_eq!(collection(&pool, &requests).await, None);
    assert_eq!(
        mandates::place_bill(&pool, &products, storage.id, issued_at + 60)
            .await
            .unwrap(),
        PlacedBill::Nothing
    );
    let unpaid = bills::by_number(&pool, &requests.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unpaid.state, bills::State::Issued);

    // Its own bill goes through its own mandate, and over its cap it is not charged.
    match mandates::collect_bill(&pool, &requests, issued_at + 120)
        .await
        .unwrap()
    {
        Collected::Collecting(found) => assert_eq!(found.id, storage.id),
        other => panic!("{other:?}"),
    }
    let PlacedBill::Order(order) =
        mandates::place_bill(&pool, &products, storage.id, issued_at + 120)
            .await
            .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!((order.product.as_str(), order.amount), ("storage", 2_000));
    assert_eq!(
        mandates::place_bill(&pool, &products, metered.id, issued_at + 120)
            .await
            .unwrap(),
        PlacedBill::Nothing
    );
    let big = bill_of(&pool, alice, "storage", 4_000, NOW + 20 * DAY, issued_at).await;
    match mandates::collect_bill(&pool, &big, issued_at + 120)
        .await
        .unwrap()
    {
        Collected::OverCap(found) => assert_eq!(found.id, storage.id),
        other => panic!("{other:?}"),
    }

    // Deleting the account names both.
    let review = deletion::review(&pool, &products, alice, 10, NOW)
        .await
        .unwrap();
    for product in ["metered", "storage"] {
        assert!(
            review.endings.contains(&Ending::AutomaticBills {
                product: product.to_owned(),
                channel: CHANNEL.to_owned()
            }),
            "{product}: {:?}",
            review.endings
        );
    }
}

#[tokio::test]
async fn a_bill_being_collected_waits_for_the_answer_to_its_charge() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let bob = user(&pool, "bob").await;
    postpaid(&pool, bob, None).await;
    let mandate = signed(
        &pool,
        bob,
        Pays::Bills,
        "metered",
        mandates::BILLS_PLAN,
        20_000,
        NOW,
    )
    .await;
    let issued_at = NOW + 2 * DAY;
    let issued = bill(&pool, bob, 5_000, NOW, issued_at).await;
    assert!(matches!(
        mandates::collect_bill(&pool, &issued, issued_at)
            .await
            .unwrap(),
        Collected::Collecting(_)
    ));
    // Its page takes no payment while the mandate collects it.
    assert!(matches!(
        bills::order(
            &pool,
            &products,
            bob,
            &issued.number,
            CHANNEL,
            None,
            issued_at
        )
        .await
        .unwrap(),
        Err(bills::Refused::Collecting)
    ));
    let PlacedBill::Order(order) = mandates::place_bill(&pool, &products, mandate.id, issued_at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    // The channel reports the charge under way.
    assert!(
        orders::set_payment(&pool, order.id, "mandate", None, issued_at + 10)
            .await
            .unwrap()
    );
    // Past its due date it is not overdue: the charge may still succeed.
    let late = issued_at + 8 * DAY;
    assert!(
        bills::mark_overdue(&pool, &products, late, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Ending the mandate does not close the charge under way: its channel is asked first.
    mandates::end(
        &pool,
        &products,
        mandate.id,
        EndReason::Account,
        Actor::User,
        None,
        late,
    )
    .await
    .unwrap()
    .unwrap();
    let pending = orders::get(&pool, order.id).await.unwrap().unwrap();
    assert_eq!(pending.status, Status::Pending);
    assert!(
        orders::due(&pool, late, 10)
            .await
            .unwrap()
            .iter()
            .any(|due| due.id == order.id)
    );
    assert_eq!(
        collection(&pool, &issued).await,
        Some(Collection::Collecting)
    );
    assert!(
        bills::mark_overdue(&pool, &products, late, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // The channel says it was not paid: closed, the bill goes back to its page and turns
    // overdue, and the page takes its payment again.
    assert!(orders::close(&pool, order.id, late + 60).await.unwrap());
    assert_eq!(collection(&pool, &issued).await, None);
    let overdue = bills::mark_overdue(&pool, &products, late + 60, 10)
        .await
        .unwrap();
    assert_eq!(
        overdue.iter().map(|bill| bill.id).collect::<Vec<_>>(),
        [issued.id]
    );
    assert!(
        bills::order(
            &pool,
            &products,
            bob,
            &issued.number,
            CHANNEL,
            None,
            late + 60
        )
        .await
        .unwrap()
        .is_ok()
    );

    // A charge under way that succeeds after its mandate ended still collects the bill.
    let at = late + DAY;
    let second = signed(
        &pool,
        bob,
        Pays::Bills,
        "metered",
        mandates::BILLS_PLAN,
        20_000,
        at,
    )
    .await;
    let issued = bill(&pool, bob, 6_000, at, at + 60).await;
    mandates::collect_bill(&pool, &issued, at + 60)
        .await
        .unwrap();
    let PlacedBill::Order(order) = mandates::place_bill(&pool, &products, second.id, at + 60)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    orders::set_payment(&pool, order.id, "mandate", None, at + 70)
        .await
        .unwrap();
    mandates::end(
        &pool,
        &products,
        second.id,
        EndReason::Account,
        Actor::User,
        None,
        at + 80,
    )
    .await
    .unwrap()
    .unwrap();
    orders::fulfil(&pool, &products, order.id, "T-late", None, at + 90)
        .await
        .unwrap();
    let paid = bills::get(&pool, issued.id).await.unwrap().unwrap();
    assert_eq!(paid.state, bills::State::Paid);
    assert_eq!(
        collection(&pool, &issued).await,
        Some(Collection::Collected)
    );
}

#[tokio::test]
async fn a_bill_paid_on_its_page_is_not_collected_meanwhile() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let bob = user(&pool, "bob").await;
    postpaid(&pool, bob, None).await;
    signed(
        &pool,
        bob,
        Pays::Bills,
        "metered",
        mandates::BILLS_PLAN,
        20_000,
        NOW,
    )
    .await;
    // The bill's page placed an order before the mandate looked at the bill (the instance
    // stopped between issuing and collecting, say).
    let issued_at = NOW + 2 * DAY;
    let issued = bill(&pool, bob, 5_000, NOW, issued_at).await;
    let own = bills::order(
        &pool,
        &products,
        bob,
        &issued.number,
        CHANNEL,
        None,
        issued_at,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(bills::uncollected(&pool, 10).await.unwrap().is_empty());
    assert_eq!(
        mandates::collect_bill(&pool, &issued, issued_at + 60)
            .await
            .unwrap(),
        Collected::Paying
    );
    assert_eq!(collection(&pool, &issued).await, None);
    // Not paid there: the sweep finds the bill again.
    assert!(orders::close(&pool, own.id, issued_at + 120).await.unwrap());
    assert_eq!(
        bills::uncollected(&pool, 10)
            .await
            .unwrap()
            .iter()
            .map(|bill| bill.id)
            .collect::<Vec<_>>(),
        [issued.id]
    );
}

/// Buys `quantity` add-on seats of the `team` product for organization holder `holder` at
/// `at`, paid at once.
async fn buy_seats(
    pool: &Pool,
    products: &Products,
    holder: i64,
    quantity: i64,
    at: i64,
) -> orders::Order {
    let order = orders::create(
        pool,
        products,
        &orders::NewOrder {
            user_id: holder,
            product: "team",
            kind: orders::Kind::Seats,
            plan: "",
            quantity,
            currency: "CNY",
            coupon: None,
            channel: CHANNEL,
        },
        at,
    )
    .await
    .unwrap()
    .unwrap();
    orders::fulfil(
        pool,
        products,
        order.id,
        &format!("T-seats-{}", order.id),
        None,
        at,
    )
    .await
    .unwrap();
    orders::get(pool, order.id).await.unwrap().unwrap()
}

/// A `team-month` organization of `carol`, granted at `NOW`: its holder and when it ends.
async fn team(pool: &Pool, products: &Products, carol: i64) -> (i64, i64) {
    let org = organizations::create(pool, "Acme", carol, &by(), NOW)
        .await
        .unwrap()
        .unwrap();
    let (product, plan) = products.plan("team", "team-month").unwrap();
    let (entitlement, _) = entitlements::grant(
        pool,
        products,
        org.holder_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    (org.holder_id, entitlement.paid_until)
}

#[tokio::test]
async fn a_seat_change_places_an_organizations_waiting_renewal_again() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let carol = user(&pool, "carol").await;
    let (holder, ends) = team(&pool, &products, carol).await;
    let mandate = signed(&pool, holder, Pays::Plan, "team", "team-month", 16_000, NOW).await;
    let renew_at = ends - mandates::RENEW_LEAD_SECS;
    let Placed::Order(first) = mandates::place_renewal(&pool, &products, mandate.id, renew_at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!((first.seats, first.amount), (0, 10_000));

    // Two seats bought while the renewal waits for its charge: it is closed, and placed again
    // with them.
    let at = renew_at + 60;
    let two = buy_seats(&pool, &products, holder, 2, at).await;
    let closed = orders::get(&pool, first.id).await.unwrap().unwrap();
    assert_eq!(closed.status, Status::Closed);
    let waiting = get(&pool, mandate.id).await;
    assert_eq!(
        (waiting.renewal_order_id, waiting.next_at),
        (None, Some(at))
    );
    let Placed::Order(second) = mandates::place_renewal(&pool, &products, mandate.id, at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!((second.seats, second.amount), (2, 16_000));

    // A third seat makes it dearer than consented to: consent first (D28).
    let at = at + 60;
    let third = buy_seats(&pool, &products, holder, 1, at).await;
    let closed = orders::get(&pool, second.id).await.unwrap().unwrap();
    assert_eq!(closed.status, Status::Closed);
    assert_eq!(
        mandates::place_renewal(&pool, &products, mandate.id, at)
            .await
            .unwrap(),
        Placed::Higher(19_000)
    );

    // Refunding seats places it again too.
    let at = at + 60;
    for order in [&third, &two] {
        refunds::refund(
            &pool,
            &products,
            &NewRefund {
                order_id: order.id,
                amount: order.amount,
                effect: Effect::Full,
                reason: "test",
                actor: Actor::Admin,
                origin: refunds::Origin::Admin,
                admin: None,
                channel_ref: None,
                client_ip: None,
            },
            at,
        )
        .await
        .unwrap()
        .unwrap();
        if order.id == third.id {
            let Placed::Order(placed) = mandates::place_renewal(&pool, &products, mandate.id, at)
                .await
                .unwrap()
            else {
                panic!("no order");
            };
            assert_eq!((placed.seats, placed.amount), (2, 16_000));
        }
    }
    let Placed::Order(last) = mandates::place_renewal(&pool, &products, mandate.id, at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!((last.seats, last.amount), (0, 10_000));

    // A charge under way is left to its channel.
    orders::set_payment(&pool, last.id, "mandate", None, at + 10)
        .await
        .unwrap();
    buy_seats(&pool, &products, holder, 1, at + 60).await;
    let pending = orders::get(&pool, last.id).await.unwrap().unwrap();
    assert_eq!(pending.status, Status::Pending);
    assert_eq!(get(&pool, mandate.id).await.renewal_order_id, Some(last.id));
}

#[tokio::test]
async fn a_seat_refund_looks_at_the_orders_paid_after_it() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let carol = user(&pool, "carol").await;
    let (holder, ends) = team(&pool, &products, carol).await;
    buy_seats(&pool, &products, holder, 2, NOW).await;
    let mandate = signed(&pool, holder, Pays::Plan, "team", "team-month", 20_000, NOW).await;
    let renew_at = ends - mandates::RENEW_LEAD_SECS;
    let Placed::Order(renewal) = mandates::place_renewal(&pool, &products, mandate.id, renew_at)
        .await
        .unwrap()
    else {
        panic!("no order");
    };
    assert_eq!(renewal.seats, 2);
    orders::set_payment(&pool, renewal.id, "mandate", None, renew_at + 10)
        .await
        .unwrap();
    // A seat ordered after the renewal was placed and paid before it.
    let seat = buy_seats(&pool, &products, holder, 1, renew_at + 60).await;
    assert!(seat.id > renewal.id);
    orders::fulfil(
        &pool,
        &products,
        renewal.id,
        "T-renew",
        None,
        renew_at + 120,
    )
    .await
    .unwrap();
    let renewed = entitlements::get(&pool, &products, holder, "team", renew_at + 120)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renewed.extra_seats, 3);
    assert_eq!(renewed.extra_seats_until, Some(renewed.paid_until));

    // Refunding the seat keeps the end the renewal paid after it gave the seats.
    refunds::refund(
        &pool,
        &products,
        &NewRefund {
            order_id: seat.id,
            amount: seat.amount,
            effect: Effect::Full,
            reason: "test",
            actor: Actor::Admin,
            origin: refunds::Origin::Admin,
            admin: None,
            channel_ref: None,
            client_ip: None,
        },
        renew_at + 180,
    )
    .await
    .unwrap()
    .unwrap();
    let refunded = entitlements::get(&pool, &products, holder, "team", renew_at + 180)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refunded.extra_seats, 2);
    assert_eq!(refunded.extra_seats_until, Some(renewed.paid_until));
}
