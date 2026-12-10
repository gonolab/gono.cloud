//! A mandate follows the upgrade (D50) against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): an upgrade paid while a mandate renews a plan of a lower tier moves
//! the mandate to the upgrade's plan, at its price when that is not above the consented one,
//! waiting for consent when it is, ending when the plan is not sold in the mandate's currency;
//! a renewal of the lower plan waiting for its charge is closed, one whose charge is under way
//! waits for its channel's answer, and the next period waits for it too; a full refund of the
//! upgrade moves the mandate back, two upgrades refunded latest first each to the plan before
//! it; an organization's price includes its add-on seats; a perpetual upgrade moves a mandate
//! of the lower perpetual plan.

use gono_server_core::{
    Username,
    audit::Actor,
    db::{self, Pool},
    entitlements::{self, Entitlement, NewGrant, Source},
    mandates::{self, EndReason, Followed, Mandate, NewMandate, Pays, Placed, Signed, State},
    orders::{self, Fulfilment, Kind, NewOrder, Order, Status},
    organizations,
    products::Products,
    refunds::{self, Effect, NewRefund},
    users::{self, NewUser},
};

/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const DAY: i64 = 86_400;
const CHANNEL: &str = "example-pay";

/// An app with three tiers (`pro-year` sold in USD only), a team product sold to organizations
/// with add-on seats in two tiers, and a tool sold as perpetual licences with a subscription of
/// a lower tier.
fn registry() -> Products {
    Products::from_toml(
        r#"
[products.app]
name = "App"
class = "licence-only"

[products.app.tiers.basic]
rank = 1

[products.app.tiers.pro]
rank = 2

[products.app.tiers.max]
rank = 3

[products.app.plans.month]
tier = "basic"
months = 1

[products.app.plans.year]
tier = "basic"
months = 12

[products.app.plans.pro-month]
tier = "pro"
months = 1

[products.app.plans.pro-year]
tier = "pro"
months = 12

[products.app.plans.max-month]
tier = "max"
months = 1

[products.app.sale.prices.CNY]
month = "10"
year = "100"
pro-month = "30"
max-month = "50"

[products.app.sale.prices.USD]
month = "2"
pro-year = "50"

[products.team]
name = "Team"
class = "licence-only"
organizations = true
seats = 3

[products.team.tiers.team]
rank = 1

[products.team.tiers.business]
rank = 2

[products.team.plans.team-month]
tier = "team"
months = 1

[products.team.plans.business-month]
tier = "business"
months = 1

[products.team.sale.prices.CNY]
team-month = "100"
business-month = "200"

[products.team.sale.seat_prices.CNY]
team = "30"
business = "50"

[products.tool]
name = "Tool"
class = "licence-only"

[products.tool.tiers.lite]
rank = 1

[products.tool.tiers.standard]
rank = 2

[products.tool.tiers.pro]
rank = 3

[products.tool.plans.lite-year]
tier = "lite"
months = 12

[products.tool.plans.standard]
kind = "perpetual"
tier = "standard"
updates_months = 12

[products.tool.plans.pro]
kind = "perpetual"
tier = "pro"
updates_months = 12

[products.tool.sale.prices.CNY]
lite-year = "40"
standard = "300"
pro = "500"

[products.tool.sale.renewal_prices.CNY]
standard = "68"
pro = "128"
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

/// Buys `kind` of `plan` of `product` for `user_id` in `currency` at `at`, paid at once: the
/// order, the entitlement afterwards and what it did to a mandate.
async fn buy(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    (product, kind, plan): (&str, Kind, &str),
    currency: &str,
    at: i64,
) -> (Order, Entitlement, Option<Followed>) {
    let order = orders::create(
        pool,
        products,
        &NewOrder {
            user_id,
            product,
            kind,
            plan,
            quantity: 1,
            currency,
            coupon: None,
            channel: CHANNEL,
        },
        at,
    )
    .await
    .unwrap()
    .unwrap();
    match orders::fulfil(
        pool,
        products,
        order.id,
        &format!("T-{}", order.id),
        None,
        at,
    )
    .await
    .unwrap()
    {
        Fulfilment::Paid {
            order,
            entitlement,
            mandate,
            ..
        } => (order, *entitlement.unwrap(), mandate),
        other => panic!("not paid: {other:?}"),
    }
}

/// A signed mandate of `user_id` renewing `plan` of `product` at `price`, signed at `at`.
async fn signed(
    pool: &Pool,
    user_id: i64,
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
            pays: Pays::Plan,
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

async fn get(pool: &Pool, id: i64) -> Mandate {
    mandates::get(pool, id).await.unwrap().unwrap()
}

async fn refund_in_full(pool: &Pool, products: &Products, order: &Order, at: i64) {
    refunds::refund(
        pool,
        products,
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
}

#[tokio::test]
async fn an_upgrade_moves_auto_renewal_to_the_higher_plan_and_a_refund_moves_it_back() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    let (_, basic, none) = buy(
        &pool,
        &products,
        alice,
        ("app", Kind::Plan, "month"),
        "CNY",
        NOW,
    )
    .await;
    assert_eq!(none, None);
    let mandate = signed(&pool, alice, "app", "month", 1_000, NOW).await;

    // The renewal job placed the next month's order; the upgrade closes it.
    let renew_at = basic.paid_until - mandates::RENEW_LEAD_SECS;
    let Placed::Order(renewal) = mandates::place_renewal(&pool, &products, mandate.id, renew_at)
        .await
        .unwrap()
    else {
        panic!("no renewal order");
    };

    // Pro costs 30 yuan a month: above the 10 consented, it waits for consent.
    let at = renew_at + 60;
    let (upgrade, pro, followed) = buy(
        &pool,
        &products,
        alice,
        ("app", Kind::Upgrade, "pro-month"),
        "CNY",
        at,
    )
    .await;
    let Some(Followed::Consent {
        mandate: moved,
        from,
    }) = followed
    else {
        panic!("{followed:?}");
    };
    assert_eq!(from, "month");
    assert_eq!(moved.plan, "pro-month");
    assert_eq!(moved.state, State::AwaitingConsent);
    assert_eq!((moved.price, moved.new_price), (1_000, Some(3_000)));
    assert_eq!(moved.renewal_order_id, None);
    assert_eq!(moved.next_at, Some(pro.paid_until));
    let closed = orders::get(&pool, renewal.id).await.unwrap().unwrap();
    assert_eq!(closed.status, Status::Closed);
    let accepted = mandates::accept(&pool, mandate.id, alice, Actor::User, None, at + 60)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((accepted.state, accepted.price), (State::Active, 3_000));

    // Refunded in full: the account holds basic again, and the mandate renews it again at the
    // price consented to before.
    refund_in_full(&pool, &products, &upgrade, at + 120).await;
    let back = get(&pool, mandate.id).await;
    assert_eq!(back.plan, "month");
    assert_eq!(
        (back.state, back.price, back.new_price),
        (State::Active, 1_000, None)
    );
    assert_eq!(back.next_at, Some(at + 120));
    let entitlement = entitlements::get(&pool, &products, alice, "app", at + 120)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entitlement.tier, "basic");
}

#[tokio::test]
async fn a_cheaper_higher_plan_is_simply_renewed_and_one_not_sold_ends_the_mandate() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let bob = user(&pool, "bob").await;
    buy(
        &pool,
        &products,
        bob,
        ("app", Kind::Plan, "year"),
        "CNY",
        NOW,
    )
    .await;
    let mandate = signed(&pool, bob, "app", "year", 10_000, NOW).await;
    // Pro monthly costs less than the year consented to: renewed at its price from now on.
    let at = NOW + 30 * DAY;
    let (_, _, followed) = buy(
        &pool,
        &products,
        bob,
        ("app", Kind::Upgrade, "pro-month"),
        "CNY",
        at,
    )
    .await;
    let Some(Followed::Moved {
        mandate: moved,
        from,
    }) = followed
    else {
        panic!("{followed:?}");
    };
    assert_eq!(from, "year");
    assert_eq!(moved.plan, "pro-month");
    assert_eq!(
        (moved.state, moved.price, moved.new_price),
        (State::Active, 3_000, None)
    );
    assert_eq!(moved.next_at, Some(at));

    let carol = user(&pool, "carol").await;
    buy(
        &pool,
        &products,
        carol,
        ("app", Kind::Plan, "month"),
        "USD",
        NOW,
    )
    .await;
    let kept = signed(&pool, carol, "app", "month", 1_000, NOW).await;
    // Pro yearly is not sold in yuan, the mandate's currency: it ends.
    let (_, _, followed) = buy(
        &pool,
        &products,
        carol,
        ("app", Kind::Upgrade, "pro-year"),
        "USD",
        NOW + DAY,
    )
    .await;
    let Some(Followed::Ended {
        mandate: ended,
        from,
    }) = followed
    else {
        panic!("{followed:?}");
    };
    assert_eq!(from, "month");
    assert_eq!(ended.id, kept.id);
    assert_eq!(ended.state, State::Ended);
    assert_eq!(ended.end_reason, Some(EndReason::NotSold));
    assert_eq!(
        mandates::get(&pool, mandate.id)
            .await
            .unwrap()
            .unwrap()
            .plan,
        "pro-month"
    );
}

#[tokio::test]
async fn an_organizations_mandate_follows_its_upgrade_with_its_add_on_seats() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let dave = user(&pool, "dave").await;
    let org = organizations::create(&pool, "Acme", dave, &Actor::Cli.into(), NOW)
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
    // 100 yuan a month and two seats at 30.
    let mandate = signed(&pool, holder, "team", "team-month", 16_000, NOW).await;

    let at = NOW + 10 * DAY;
    let (_, _, followed) = buy(
        &pool,
        &products,
        holder,
        ("team", Kind::Upgrade, "business-month"),
        "CNY",
        at,
    )
    .await;
    let Some(Followed::Consent { mandate: moved, .. }) = followed else {
        panic!("{followed:?}");
    };
    assert_eq!(moved.id, mandate.id);
    assert_eq!(moved.plan, "business-month");
    let price = mandates::renewal_price(
        &pool,
        &products,
        holder,
        "team",
        "business-month",
        "CNY",
        at,
    )
    .await
    .unwrap()
    .unwrap();
    let seats = mandates::renewal_seats(
        &pool,
        &products,
        holder,
        "team",
        "business-month",
        "CNY",
        at,
    )
    .await
    .unwrap();
    assert_eq!(seats, 2);
    assert_eq!(price, 20_000 + 2 * 5_000);
    assert_eq!(moved.new_price, Some(price));
}

#[tokio::test]
async fn a_perpetual_upgrade_moves_a_mandate_of_the_lower_licence() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let erin = user(&pool, "erin").await;
    buy(
        &pool,
        &products,
        erin,
        ("tool", Kind::Plan, "standard"),
        "CNY",
        NOW,
    )
    .await;
    // The updates of the standard licence renew at 68 yuan.
    let mandate = signed(&pool, erin, "tool", "standard", 6_800, NOW).await;
    let (_, _, followed) = buy(
        &pool,
        &products,
        erin,
        ("tool", Kind::Upgrade, "pro"),
        "CNY",
        NOW + DAY,
    )
    .await;
    let Some(Followed::Consent {
        mandate: moved,
        from,
    }) = followed
    else {
        panic!("{followed:?}");
    };
    assert_eq!((moved.id, from.as_str()), (mandate.id, "standard"));
    assert_eq!(moved.plan, "pro");
    assert_eq!((moved.price, moved.new_price), (6_800, Some(12_800)));
}

#[tokio::test]
async fn a_moved_mandate_of_a_licence_waits_for_consent_until_its_updates_end() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let erin = user(&pool, "erin").await;
    buy(
        &pool,
        &products,
        erin,
        ("tool", Kind::Plan, "standard"),
        "CNY",
        NOW,
    )
    .await;
    // A year of the lower tier runs after the licence's update period.
    let (_, lite, _) = buy(
        &pool,
        &products,
        erin,
        ("tool", Kind::Plan, "lite-year"),
        "CNY",
        NOW,
    )
    .await;
    assert!(lite.updates_end() < lite.paid_until, "{lite:?}");
    signed(&pool, erin, "tool", "standard", 6_800, NOW).await;
    let (_, pro, followed) = buy(
        &pool,
        &products,
        erin,
        ("tool", Kind::Upgrade, "pro"),
        "CNY",
        NOW + DAY,
    )
    .await;
    let Some(Followed::Consent { mandate: moved, .. }) = followed else {
        panic!("{followed:?}");
    };
    assert!(pro.updates_end() < pro.paid_until, "{pro:?}");
    assert_eq!(moved.next_at, Some(pro.updates_end()));
    assert_eq!(
        mandates::renews_from(&pool, &products, &moved, NOW + DAY)
            .await
            .unwrap(),
        pro.updates_end()
    );
}

#[tokio::test]
async fn two_upgrades_refunded_latest_first_each_move_the_mandate_back() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    buy(
        &pool,
        &products,
        alice,
        ("app", Kind::Plan, "month"),
        "CNY",
        NOW,
    )
    .await;
    let mandate = signed(&pool, alice, "app", "month", 1_000, NOW).await;

    let mut upgrades = Vec::new();
    for (step, plan, price) in [(1, "pro-month", 3_000), (2, "max-month", 5_000)] {
        let at = NOW + step * DAY;
        let (upgrade, _, followed) = buy(
            &pool,
            &products,
            alice,
            ("app", Kind::Upgrade, plan),
            "CNY",
            at,
        )
        .await;
        assert!(
            matches!(followed, Some(Followed::Consent { .. })),
            "{followed:?}"
        );
        let accepted = mandates::accept(&pool, mandate.id, alice, Actor::User, None, at + 60)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((accepted.plan.as_str(), accepted.price), (plan, price));
        upgrades.push(upgrade);
    }

    // The earlier upgrade is refunded only after the later one.
    let refused = refunds::refund(
        &pool,
        &products,
        &NewRefund {
            order_id: upgrades[0].id,
            amount: upgrades[0].amount,
            effect: Effect::Full,
            reason: "test",
            actor: Actor::Admin,
            origin: refunds::Origin::Admin,
            admin: None,
            channel_ref: None,
            client_ip: None,
        },
        NOW + 3 * DAY,
    )
    .await
    .unwrap();
    assert_eq!(
        refused.err(),
        Some(refunds::Refusal::UpgradeFirst(upgrades[1].id))
    );

    // Each refund moves the mandate back to the plan and price before its own upgrade.
    refund_in_full(&pool, &products, &upgrades[1], NOW + 3 * DAY).await;
    let back = get(&pool, mandate.id).await;
    assert_eq!(
        (back.plan.as_str(), back.price, back.state),
        ("pro-month", 3_000, State::Active)
    );
    refund_in_full(&pool, &products, &upgrades[0], NOW + 4 * DAY).await;
    let back = get(&pool, mandate.id).await;
    assert_eq!(
        (back.plan.as_str(), back.price, back.state),
        ("month", 1_000, State::Active)
    );
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mandate_upgrades")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_renewal_whose_charge_is_under_way_waits_for_its_channel_when_the_mandate_moves() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    let (_, basic, _) = buy(
        &pool,
        &products,
        alice,
        ("app", Kind::Plan, "month"),
        "CNY",
        NOW,
    )
    .await;
    let mandate = signed(&pool, alice, "app", "month", 1_000, NOW).await;
    let renew_at = basic.paid_until - mandates::RENEW_LEAD_SECS;
    let Placed::Order(renewal) = mandates::place_renewal(&pool, &products, mandate.id, renew_at)
        .await
        .unwrap()
    else {
        panic!("no renewal order");
    };
    // The channel reports the charge under way.
    assert!(
        orders::set_payment(&pool, renewal.id, "mandate", None, renew_at + 10)
            .await
            .unwrap()
    );

    let at = renew_at + 60;
    let (_, _, followed) = buy(
        &pool,
        &products,
        alice,
        ("app", Kind::Upgrade, "pro-month"),
        "CNY",
        at,
    )
    .await;
    let Some(Followed::Consent { mandate: moved, .. }) = followed else {
        panic!("{followed:?}");
    };
    assert_eq!(moved.renewal_order_id, None);
    // Not closed: the channel may have taken the money. Its check is due now.
    let pending = orders::get(&pool, renewal.id).await.unwrap().unwrap();
    assert_eq!(pending.status, Status::Pending);
    assert!(
        orders::due(&pool, at, 10)
            .await
            .unwrap()
            .iter()
            .any(|due| due.id == renewal.id)
    );
}

/// A renewal order that a mandate let go while its charge was under way, as it followed an
/// upgrade or a full refund moved it back, may still be paid: the next period of the plan the
/// mandate renews now is not placed until the channel settled that charge, or it would charge
/// the period twice.
#[tokio::test]
async fn a_charge_let_go_holds_the_next_renewal_until_it_is_settled() {
    let (_dir, pool) = fixture().await;
    let products = registry();
    let alice = user(&pool, "alice").await;
    let (_, basic, _) = buy(
        &pool,
        &products,
        alice,
        ("app", Kind::Plan, "month"),
        "CNY",
        NOW,
    )
    .await;
    // Consented to 50 yuan: Pro's 30 needs no new consent.
    let mandate = signed(&pool, alice, "app", "month", 5_000, NOW).await;
    let renew_at = basic.paid_until - mandates::RENEW_LEAD_SECS;
    let Placed::Order(month) = mandates::place_renewal(&pool, &products, mandate.id, renew_at)
        .await
        .unwrap()
    else {
        panic!("no renewal order");
    };
    assert!(
        orders::set_payment(&pool, month.id, "mandate", None, renew_at + 10)
            .await
            .unwrap()
    );

    // The upgrade moves the mandate to Pro, and lets the month's charge go on.
    let at = renew_at + 60;
    let (upgrade, _, followed) = buy(
        &pool,
        &products,
        alice,
        ("app", Kind::Upgrade, "pro-month"),
        "CNY",
        at,
    )
    .await;
    let Some(Followed::Moved { mandate: moved, .. }) = followed else {
        panic!("{followed:?}");
    };
    assert_eq!((moved.state, moved.renewal_order_id), (State::Active, None));
    assert_eq!(
        mandates::place_renewal(&pool, &products, mandate.id, at + 60)
            .await
            .unwrap(),
        Placed::NotActive
    );
    // The channel did not take it: Pro's period is placed.
    assert!(orders::close(&pool, month.id, at + 120).await.unwrap());
    let Placed::Order(pro) = mandates::place_renewal(&pool, &products, mandate.id, at + 180)
        .await
        .unwrap()
    else {
        panic!("no renewal order of Pro");
    };
    assert_eq!(pro.plan, "pro-month");
    assert!(
        orders::set_payment(&pool, pro.id, "mandate", None, at + 190)
            .await
            .unwrap()
    );

    // A full refund of the upgrade moves the mandate back to the month while Pro's charge is
    // under way: the month waits for it too.
    refund_in_full(&pool, &products, &upgrade, at + 240).await;
    let back = get(&pool, mandate.id).await;
    assert_eq!(
        (back.plan.as_str(), back.state, back.renewal_order_id),
        ("month", State::Active, None)
    );
    let pending = orders::get(&pool, pro.id).await.unwrap().unwrap();
    assert_eq!(pending.status, Status::Pending);
    assert_eq!(
        mandates::place_renewal(&pool, &products, mandate.id, at + 300)
            .await
            .unwrap(),
        Placed::NotActive
    );
    assert!(orders::close(&pool, pro.id, at + 360).await.unwrap());
    let Placed::Order(again) = mandates::place_renewal(&pool, &products, mandate.id, at + 420)
        .await
        .unwrap()
    else {
        panic!("no renewal order of the month");
    };
    assert_eq!(again.plan, "month");
}
