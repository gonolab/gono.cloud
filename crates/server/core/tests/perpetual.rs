//! Perpetual licences (template T2) against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): the licence that never lapses, renewals that add update time at the
//! renewal price, the subscription above a licence, upgrades by the difference of the list
//! prices (D44), refunds, the tokens, and the template's sample configuration.

use std::sync::LazyLock;

use gono_protocol::account::licence::split;
use gono_server_core::{
    Username,
    audit::Actor,
    db::{self, Pool},
    devices::{Device, EndpointId, NewDevice, Registration},
    entitlements::{self, Entitlement, Issued, LicenceSettings, NewGrant, Source, add_months},
    licence::LicenceKey,
    login_flows::{self, DevicePoll},
    mandates,
    orders::{self, Fulfilment, Kind, NewOrder, Order},
    products::{PlanKind, Products},
    quotes::{self, Ask, Basis, Quote, Refusal},
    refunds::{self, Effect, NewRefund},
    sales,
    users::{self, NewUser},
};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use secrecy::ExposeSecret as _;

const DAY: i64 = 86_400;
/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const PRODUCT: &str = "tool";

/// A product sold as perpetual licences of two tiers with 12 months of updates, monthly
/// subscriptions of both tiers, a trial, a launch offer and a coupon of half the price.
static REGISTRY: LazyLock<Products> = LazyLock::new(|| {
    Products::from_toml(
        r#"
[products.tool]
name = "Tool"
class = "licence-only"
seats = 2

[products.tool.tiers.standard]
rank = 1

[products.tool.tiers.pro]
rank = 2
seats = 4
features = ["batch"]

[products.tool.plans.standard]
kind = "perpetual"
tier = "standard"
updates_months = 12

[products.tool.plans.pro]
kind = "perpetual"
tier = "pro"
updates_months = 12

[products.tool.plans.standard-month]
tier = "standard"
months = 1

[products.tool.plans.pro-month]
tier = "pro"
months = 1

[products.tool.plans.trial]
tier = "pro"
days = 14
trial = true

[products.tool.sale.prices.CNY]
standard = "198"
pro = "398"
standard-month = "12"
pro-month = "30"

[products.tool.sale.renewal_prices.CNY]
standard = "68"

[products.tool.sale.offer]
starts = 2026-12-05T00:00:00Z
ends = 2027-01-04T00:00:00Z

[products.tool.sale.offer.prices.CNY]
standard = "158"
pro = "348"

[products.tool.coupons.half]
percent_off = 50
plans = ["pro"]
"#,
    )
    .unwrap()
});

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

fn ask(kind: Kind, plan: &str) -> Ask<'_> {
    Ask {
        product: PRODUCT,
        kind,
        plan,
        quantity: 1,
        currency: "CNY",
        coupon: None,
    }
}

async fn quote(
    pool: &Pool,
    user_id: Option<i64>,
    ask: &Ask<'_>,
    at: i64,
) -> Result<Quote, Refusal> {
    quotes::quote(pool, &REGISTRY, user_id, ask, at)
        .await
        .unwrap()
}

/// Buys plan `plan` for `user_id` at `at`, paid at once.
async fn buy(pool: &Pool, user_id: i64, plan: &str, at: i64) -> Order {
    pay(pool, user_id, Kind::Plan, plan, None, at).await
}

/// Orders `plan` as `kind` with `coupon` for `user_id` at `at`, paid at once.
async fn pay(
    pool: &Pool,
    user_id: i64,
    kind: Kind,
    plan: &str,
    coupon: Option<&str>,
    at: i64,
) -> Order {
    let order = orders::create(
        pool,
        &REGISTRY,
        &NewOrder {
            user_id,
            product: PRODUCT,
            kind,
            plan,
            quantity: 1,
            currency: "CNY",
            coupon,
            channel: "example-pay",
        },
        at,
    )
    .await
    .unwrap()
    .unwrap();
    match orders::fulfil(
        pool,
        &REGISTRY,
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

async fn grant(
    pool: &Pool,
    user_id: i64,
    plan: &str,
    at: i64,
) -> (Entitlement, entitlements::Grant) {
    let (product, plan) = REGISTRY.plan(PRODUCT, plan).unwrap();
    entitlements::grant(
        pool,
        &REGISTRY,
        user_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        at,
    )
    .await
    .unwrap()
}

/// Refunds all of `order` with `effect` at `at`.
async fn refund(
    pool: &Pool,
    order: &Order,
    effect: Effect,
    at: i64,
) -> Result<refunds::Refund, refunds::Refusal> {
    refunds::refund(
        pool,
        &REGISTRY,
        &NewRefund {
            order_id: order.id,
            amount: order.amount,
            effect,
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
}

async fn current(pool: &Pool, user_id: i64, at: i64) -> Entitlement {
    entitlements::get(pool, &REGISTRY, user_id, PRODUCT, at)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_perpetual_licence_never_lapses_and_renewals_add_update_time() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;

    let (first, licence) = grant(&pool, alice, "standard", NOW).await;
    let updates = add_months(NOW, 12);
    assert!(licence.perpetual);
    assert!(first.perpetual);
    assert_eq!(
        (first.updates_until, first.paid_until),
        (Some(updates), updates)
    );
    assert_eq!(
        (first.tier.as_str(), first.plan.as_str()),
        ("standard", "standard")
    );

    // Two years on: the update period ended, the licence did not.
    let later = NOW + 2 * 365 * DAY;
    let held = current(&pool, alice, later).await;
    assert!(held.perpetual && held.is_active(later, 0) && !held.runs(later));
    assert_eq!(
        (held.tier.as_str(), held.plan.as_str()),
        ("standard", "standard")
    );
    assert_eq!(held.updates_until, Some(updates));

    // Buying it again renews the updates from now; that grant makes no second licence.
    let (renewed, renewal) = grant(&pool, alice, "standard", later).await;
    assert!(!renewal.perpetual);
    assert_eq!(renewed.updates_until, Some(add_months(later, 12)));
    // While updates still run, a renewal adds to their end.
    let (again, _) = grant(&pool, alice, "standard", later + DAY).await;
    assert_eq!(
        again.updates_until,
        Some(add_months(add_months(later, 12), 12))
    );
    let mut grants = entitlements::grants(&pool, alice, PRODUCT).await.unwrap();
    grants.sort_by_key(|grant| grant.id);
    let flags: Vec<bool> = grants.iter().map(|grant| grant.perpetual).collect();
    assert_eq!(flags, [true, false, false]);
}

#[tokio::test]
async fn a_subscription_above_the_licence_falls_back_to_it() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    grant(&pool, alice, "standard", NOW).await;
    let (pro, _) = grant(&pool, alice, "pro-month", NOW).await;
    assert_eq!((pro.tier.as_str(), pro.plan.as_str()), ("pro", "pro-month"));
    assert!(pro.perpetual);

    // After the month and the update period, the licence's tier stays.
    let later = NOW + 400 * DAY;
    let after = current(&pool, alice, later).await;
    assert_eq!(
        (after.tier.as_str(), after.plan.as_str()),
        ("standard", "standard")
    );
    assert_eq!(after.seats, 2);
    assert!(after.is_active(later, 0));

    // A licence of the higher tier is a licence of its own, and the higher one counts.
    let (both, pro_licence) = grant(&pool, alice, "pro", later).await;
    assert!(pro_licence.perpetual);
    assert_eq!(both.tier, "pro");
    let much_later = later + 1000 * DAY;
    let held = current(&pool, alice, much_later).await;
    assert_eq!((held.tier.as_str(), held.plan.as_str()), ("pro", "pro"));
    assert_eq!(held.seats, 4);
}

#[tokio::test]
async fn a_licence_is_reminded_of_the_end_of_its_updates_then_of_the_lower_time() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    grant(&pool, alice, "pro", NOW).await;
    let (both, _) = grant(&pool, alice, "standard-month", NOW).await;
    grant(&pool, bob, "standard", NOW).await;
    let updates = add_months(NOW, 12);
    assert_eq!(both.updates_end(), updates);
    let due = |at: i64| {
        let pool = pool.clone();
        async move {
            sales::due_reminders(&pool, &REGISTRY, &[PRODUCT], at, 10)
                .await
                .unwrap()
        }
    };

    // Each licence's update period ends after a year: told as such, not as a lapse.
    let found = due(updates - DAY).await;
    let told: Vec<_> = found
        .iter()
        .map(|due| (due.user_id, due.paid_until, due.perpetual, due.trial))
        .collect();
    assert_eq!(
        told,
        [(alice, updates, true, false), (bob, updates, true, false)]
    );
    for due in &found {
        assert!(sales::reminded(&pool, due).await.unwrap());
    }
    assert!(due(updates - DAY).await.is_empty());

    // Alice's month of the lower tier ends a month later: told as a subscription's end.
    let month = add_months(updates, 1);
    let found = due(month - DAY).await;
    let told: Vec<_> = found
        .iter()
        .map(|due| (due.user_id, due.paid_until, due.perpetual))
        .collect();
    assert_eq!(told, [(alice, month, false)]);
    assert!(sales::reminded(&pool, &found[0]).await.unwrap());
    assert!(due(month - DAY).await.is_empty());
}

#[tokio::test]
async fn licences_whose_updates_run_on_do_not_hold_back_an_update_end() {
    let (_dir, pool) = fixture().await;
    // Renewed updates: the first period ends in a year, the updates a year later.
    let mut renewed = Vec::new();
    for name in ["carol", "dave", "erin"] {
        let id = user(&pool, name).await;
        grant(&pool, id, "standard", NOW).await;
        grant(&pool, id, "standard", NOW + DAY).await;
        renewed.push(id);
    }
    // Alice's updates end in a year, before her month of the lower tier.
    let alice = user(&pool, "alice").await;
    grant(&pool, alice, "pro", NOW).await;
    grant(&pool, alice, "standard-month", NOW).await;
    assert!(renewed.iter().all(|id| *id < alice));

    let updates = add_months(NOW, 12);
    let found = sales::due_reminders(&pool, &REGISTRY, &[PRODUCT], updates - DAY, 2)
        .await
        .unwrap();
    let told: Vec<_> = found
        .iter()
        .map(|due| (due.user_id, due.paid_until, due.perpetual))
        .collect();
    assert_eq!(told, [(alice, updates, true)]);
}

#[tokio::test]
async fn a_lower_subscription_beside_a_licence_gives_no_update_time() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    grant(&pool, alice, "pro", NOW).await;
    let updates = add_months(NOW, 12);

    // A month of the lower tier runs after the licence's update time: it is paid time, not
    // update time (D44: a subscription gives nothing toward a perpetual plan).
    let (both, _) = grant(&pool, alice, "standard-month", NOW).await;
    assert_eq!(both.paid_until, add_months(updates, 1));
    assert_eq!(both.updates_until, Some(updates));
    assert_eq!(both.updates_end(), updates);
    // While the month runs, the licence holds and its updates have ended.
    let during = updates + DAY;
    let held = current(&pool, alice, during).await;
    assert_eq!((held.tier.as_str(), held.plan.as_str()), ("pro", "pro"));
    assert_eq!(held.updates_until, Some(updates));

    // Renewing the updates adds to the licence's tier, before the lower month.
    let (renewed, _) = grant(&pool, alice, "pro", NOW + DAY).await;
    let renewed_until = add_months(updates, 12);
    assert_eq!(renewed.updates_until, Some(renewed_until));
    assert_eq!(renewed.paid_until, add_months(renewed_until, 1));

    // Time of the licence's tier or a higher one is update time: a month of a higher tier
    // interrupts the updates, which resume after it.
    let bob = user(&pool, "bob").await;
    grant(&pool, bob, "standard", NOW).await;
    let (higher, _) = grant(&pool, bob, "pro-month", NOW).await;
    assert_eq!(higher.updates_until, Some(higher.paid_until));
    assert!(higher.paid_until > add_months(NOW, 12));
}

#[tokio::test]
async fn holders_renew_at_the_renewal_price() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;

    // Not held yet: the list price, or the offer while it runs.
    let first = quote(&pool, Some(alice), &ask(Kind::Plan, "standard"), NOW)
        .await
        .unwrap();
    assert!(first.perpetual && !first.renewal);
    assert_eq!(
        (first.list, first.basis, first.price),
        (19_800, Basis::Offer, 15_800)
    );
    let order = buy(&pool, alice, "standard", NOW).await;
    assert_eq!(order.amount, 15_800);

    // Held: the renewal price, without the offer or the price kept from the offer.
    let renewal = quote(&pool, Some(alice), &ask(Kind::Plan, "standard"), NOW + DAY)
        .await
        .unwrap();
    assert!(renewal.perpetual && renewal.renewal);
    assert_eq!(
        (renewal.list, renewal.offer, renewal.kept, renewal.price),
        (6_800, None, None, 6_800)
    );
    // A plan without a renewal price costs its list price again.
    grant(&pool, alice, "pro", NOW + DAY).await;
    let pro = quote(&pool, Some(alice), &ask(Kind::Plan, "pro"), NOW + 2 * DAY)
        .await
        .unwrap();
    assert!(pro.renewal);
    assert_eq!(pro.price, 39_800);
    // Signed out, nobody holds anything.
    let anonymous = quote(&pool, None, &ask(Kind::Plan, "standard"), NOW + DAY)
        .await
        .unwrap();
    assert!(!anonymous.renewal);

    // Auto-renewal of a perpetual plan charges the renewal price too.
    assert_eq!(
        mandates::renewal_price(
            &pool,
            &REGISTRY,
            alice,
            PRODUCT,
            "standard",
            "CNY",
            NOW + DAY
        )
        .await
        .unwrap(),
        Some(6_800)
    );

    // A higher tier's licence bought as a plan costs its price, the offer's while it runs.
    let bob = user(&pool, "bob").await;
    grant(&pool, bob, "standard", NOW).await;
    let pro = quote(&pool, Some(bob), &ask(Kind::Plan, "pro"), NOW + DAY)
        .await
        .unwrap();
    assert!(!pro.renewal && pro.licence_list.is_none());
    assert_eq!((pro.basis, pro.price), (Basis::Offer, 34_800));
}

/// After the launch offer (it ends 30 days after `NOW`).
const AFTER_OFFER: i64 = NOW + 40 * DAY;

#[tokio::test]
async fn a_licence_is_upgraded_for_the_difference_and_its_updates_start_again() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let licence = buy(&pool, alice, "standard", AFTER_OFFER).await;
    let renewal = buy(&pool, alice, "standard", AFTER_OFFER + DAY).await;
    let updates = add_months(add_months(AFTER_OFFER, 12), 12);
    assert_eq!((licence.amount, renewal.amount), (19_800, 6_800));
    assert_eq!(
        current(&pool, alice, AFTER_OFFER + DAY).await.updates_until,
        Some(updates)
    );

    // Pro costs the difference of the two licences' list prices, whatever is left of the
    // updates; nothing is credited, and the update period starts again with pro's.
    let at = AFTER_OFFER + 100 * DAY;
    let upgrade = quote(&pool, Some(alice), &ask(Kind::Upgrade, "pro"), at)
        .await
        .unwrap();
    assert!(upgrade.perpetual && !upgrade.renewal);
    assert_eq!(
        (
            upgrade.list,
            upgrade.licence_list,
            upgrade.offer,
            upgrade.kept,
            upgrade.credit,
            upgrade.amount
        ),
        (20_000, Some(19_800), None, None, 0, 20_000)
    );
    assert_eq!(upgrade.replaces.as_deref(), Some("standard"));
    assert_eq!(upgrade.until, Some(add_months(at, 12)));
    let order = pay(&pool, alice, Kind::Upgrade, "pro", None, at).await;
    assert_eq!((order.amount, order.credit), (20_000, 0));
    assert_eq!(order.ends_at, Some(add_months(at, 12)));
    assert_eq!(order.replaces.as_deref(), Some("standard"));

    // The licence is pro's at once, with pro's update period alone.
    let held = current(&pool, alice, at).await;
    assert!(held.perpetual);
    assert_eq!((held.tier.as_str(), held.plan.as_str()), ("pro", "pro"));
    assert_eq!(held.updates_until, Some(add_months(at, 12)));
    assert_eq!(held.seats, 4);
    let later = add_months(at, 12) + DAY;
    let after = current(&pool, alice, later).await;
    assert_eq!((after.tier.as_str(), after.plan.as_str()), ("pro", "pro"));
    assert!(!after.runs(later) && after.is_active(later, 0));
    // Pro is held now: no second upgrade, and buying pro renews its updates.
    assert_eq!(
        quote(&pool, Some(alice), &ask(Kind::Upgrade, "pro"), at + DAY).await,
        Err(Refusal::Perpetual)
    );
    assert!(
        quote(&pool, Some(alice), &ask(Kind::Plan, "pro"), at + DAY)
            .await
            .unwrap()
            .renewal
    );

    // The standard orders are refunded only after the upgrade, which took them over.
    for lower in [&licence, &renewal] {
        for effect in [Effect::Full, Effect::Keep] {
            assert_eq!(
                refund(&pool, lower, effect, at + DAY).await,
                Err(refunds::Refusal::UpgradeFirst(order.id))
            );
        }
    }

    // Refunding the upgrade gives the standard licence back, with its old update period.
    refund(&pool, &order, Effect::Full, at + DAY).await.unwrap();
    let back = current(&pool, alice, at + DAY).await;
    assert!(back.perpetual);
    assert_eq!(
        (back.tier.as_str(), back.plan.as_str()),
        ("standard", "standard")
    );
    assert_eq!(back.updates_until, Some(updates));
    assert_eq!(back.seats, 2);
    refund(&pool, &renewal, Effect::Full, at + 2 * DAY)
        .await
        .unwrap();
    assert_eq!(
        current(&pool, alice, at + 2 * DAY).await.updates_until,
        Some(add_months(AFTER_OFFER, 12))
    );
}

#[tokio::test]
async fn an_upgrade_takes_the_licence_over_after_its_updates_ended() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let licence = buy(&pool, alice, "standard", AFTER_OFFER).await;
    let at = AFTER_OFFER + 500 * DAY;
    let order = pay(&pool, alice, Kind::Upgrade, "pro", None, at).await;
    assert_eq!(order.amount, 20_000);
    let held = current(&pool, alice, at).await;
    assert_eq!(held.tier, "pro");
    assert_eq!(held.updates_until, Some(add_months(at, 12)));
    // No update time was left to cut, but the licence was: its order waits for the upgrade's.
    assert_eq!(
        refund(&pool, &licence, Effect::Full, at + DAY).await,
        Err(refunds::Refusal::UpgradeFirst(order.id))
    );
    refund(&pool, &order, Effect::Full, at + DAY).await.unwrap();
    let back = current(&pool, alice, at + DAY).await;
    assert_eq!(back.tier, "standard");
    assert_eq!(back.updates_until, Some(add_months(AFTER_OFFER, 12)));
}

#[tokio::test]
async fn offers_and_coupons_apply_to_the_difference() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    // A licence given for nothing is worth its plan's list price all the same.
    grant(&pool, alice, "standard", NOW).await;

    // While the offer runs, pro's offer price less standard's list price.
    let offered = quote(&pool, Some(alice), &ask(Kind::Upgrade, "pro"), NOW + DAY)
        .await
        .unwrap();
    assert_eq!(
        (offered.list, offered.offer, offered.basis, offered.amount),
        (20_000, Some(15_000), Basis::Offer, 15_000)
    );
    // A coupon of half takes half the difference, below the offer.
    let half = Ask {
        coupon: Some("half"),
        ..ask(Kind::Upgrade, "pro")
    };
    let coupon = quote(&pool, Some(alice), &half, NOW + DAY).await.unwrap();
    assert_eq!(
        (coupon.coupon_price, coupon.basis, coupon.amount),
        (Some(10_000), Basis::Coupon, 10_000)
    );
    assert_eq!(coupon.discount(), 10_000);

    // Paid at the offer, the upgrade keeps no price: it is a difference, not pro's price.
    let order = pay(&pool, alice, Kind::Upgrade, "pro", None, NOW + DAY).await;
    assert_eq!(order.amount, 15_000);
    assert!(!order.offer);
    let locks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM price_locks WHERE user_id = ?")
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(locks, 0);
}

#[tokio::test]
async fn licences_and_subscriptions_give_no_credit_to_each_other() {
    let (_dir, pool) = fixture().await;
    // A licence, renewed, gives none toward a subscription.
    let alice = user(&pool, "alice").await;
    buy(&pool, alice, "standard", AFTER_OFFER).await;
    buy(&pool, alice, "standard", AFTER_OFFER + DAY).await;
    assert_eq!(
        quote(
            &pool,
            Some(alice),
            &ask(Kind::Upgrade, "pro-month"),
            AFTER_OFFER + 2 * DAY
        )
        .await,
        Err(Refusal::NothingToUpgrade)
    );
    // A subscription gives none toward a perpetual plan.
    let bob = user(&pool, "bob").await;
    buy(&pool, bob, "standard-month", AFTER_OFFER).await;
    assert_eq!(
        quote(
            &pool,
            Some(bob),
            &ask(Kind::Upgrade, "pro"),
            AFTER_OFFER + DAY
        )
        .await,
        Err(Refusal::Perpetual)
    );
    // Signed out, there is nothing to upgrade from.
    assert_eq!(
        quote(&pool, None, &ask(Kind::Upgrade, "pro"), AFTER_OFFER).await,
        Err(Refusal::SignIn)
    );

    // Beside a licence, the subscription's time is kept: the upgrade cuts the update time only,
    // and the month runs after pro's update period.
    let carol = user(&pool, "carol").await;
    buy(&pool, carol, "standard", AFTER_OFFER).await;
    buy(&pool, carol, "standard-month", AFTER_OFFER).await;
    let at = AFTER_OFFER + 10 * DAY;
    let order = pay(&pool, carol, Kind::Upgrade, "pro", None, at).await;
    assert_eq!(order.amount, 20_000);
    let grants = entitlements::grants(&pool, carol, PRODUCT).await.unwrap();
    let cut: Vec<(&str, Option<i64>)> = grants
        .iter()
        .rev()
        .map(|grant| (grant.plan.as_str(), grant.cut_by))
        .collect();
    assert_eq!(
        cut,
        [
            ("standard", Some(order.id)),
            ("standard-month", None),
            ("pro", None)
        ]
    );
}

#[tokio::test]
async fn a_full_refund_of_the_licence_takes_it_back() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let licence = buy(&pool, alice, "standard", NOW + 31 * DAY).await;
    let renewal = buy(&pool, alice, "standard", NOW + 32 * DAY).await;

    // Refunding the renewal takes back its update time only.
    refund(&pool, &renewal, Effect::Full, NOW + 33 * DAY)
        .await
        .unwrap();
    let held = current(&pool, alice, NOW + 33 * DAY).await;
    assert!(held.perpetual);
    assert_eq!(held.updates_until, Some(add_months(NOW + 31 * DAY, 12)));

    // Refunding the order that made the licence takes it back.
    refund(&pool, &licence, Effect::Full, NOW + 34 * DAY)
        .await
        .unwrap();
    let gone = current(&pool, alice, NOW + 34 * DAY).await;
    assert!(!gone.perpetual);
    assert!(!gone.is_active(NOW + 34 * DAY, 0));
}

/// A real Ed25519 public key: licence tokens name devices by their key.
fn key(seed: u8) -> EndpointId {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    EndpointId::from_slice(pair.public_key().as_ref()).unwrap()
}

/// Registers a device of the product with the key of `seed` for `user_id`.
async fn register(pool: &Pool, user_id: i64, seed: u8) -> Device {
    let new = NewDevice {
        endpoint_id: key(seed),
        product: PRODUCT.to_owned(),
        platform: "macos".to_owned(),
        name: format!("Mac {seed}"),
        version: "1.0.0".to_owned(),
    };
    let (flow, _) = login_flows::create_device(pool, &new, NOW)
        .await
        .unwrap()
        .unwrap();
    let poll = flow.poll_token.expose_secret();
    let found = login_flows::find(pool, flow.login_token.expose_secret(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(
        login_flows::grant(pool, found.id, user_id, None, NOW)
            .await
            .unwrap()
    );
    assert!(matches!(
        login_flows::device_poll(pool, poll, NOW).await.unwrap(),
        DevicePoll::Granted { .. }
    ));
    let (_, registration) = login_flows::complete_device(pool, &REGISTRY, poll, NOW)
        .await
        .unwrap()
        .done()
        .unwrap();
    let Registration::Registered { device, .. } = registration else {
        panic!("not registered: {registration:?}");
    };
    *device
}

#[tokio::test]
async fn tokens_of_a_perpetual_licence_carry_the_update_period_and_outlive_it() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    grant(&pool, alice, "standard", NOW).await;
    let device = register(&pool, alice, 1).await;
    let settings = LicenceSettings {
        issuer: "https://cloud.example.com".to_owned(),
        lifetime: 30 * DAY,
        renew_after: 7 * DAY,
        grace: 0,
    };
    let key = LicenceKey::from_seed("test-1", &[42; 32]);
    // Long after the update period: still a licence, for the full lifetime.
    let later = NOW + 500 * DAY;
    let issued = entitlements::issue(&pool, &REGISTRY, &key, &settings, &device, None, later)
        .await
        .unwrap();
    let Issued::Licence { licence, .. } = issued else {
        panic!("no licence: {issued:?}");
    };
    assert_eq!(licence.expires_at, later + 30 * DAY);
    let token = split(&licence.token).unwrap().licence;
    assert!(token.perpetual);
    assert_eq!(token.updates_until, Some(add_months(NOW, 12)));
    assert_eq!(token.tier, "standard");
    assert!(token.covers_release(NOW + 100 * DAY));
    assert!(!token.covers_release(NOW + 400 * DAY));
}

#[test]
fn the_perpetual_licence_template_is_valid() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../templates/perpetual-licence/gono-cloud.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let products = text.split("\n[pages]").next().unwrap();
    let registry = Products::from_toml(products).unwrap();
    let product = registry.find("my-tool").unwrap();
    let perpetual: Vec<(&str, Option<u32>)> = product
        .plans
        .iter()
        .filter(|plan| plan.kind == PlanKind::Perpetual)
        .map(|plan| (plan.id.as_str(), plan.updates_months))
        .collect();
    assert_eq!(perpetual, [("standard", Some(12)), ("pro", Some(12))]);
    let sale = product.sale.as_ref().unwrap();
    assert_eq!(sale.renewal_price("standard", "CNY"), Some(6_800));
    assert_eq!(sale.renewal_price("pro", "CNY"), Some(12_800));
    assert!(product.plan("trial").unwrap().trial);
}
