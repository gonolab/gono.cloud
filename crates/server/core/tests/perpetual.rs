//! Perpetual licences (template T2) against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): the licence that never lapses, renewals that add update time at the
//! renewal price, the subscription above a licence, upgrades refused, refunds, the tokens, and
//! the template's sample configuration.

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
    users::{self, NewUser},
};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use secrecy::ExposeSecret as _;

const DAY: i64 = 86_400;
/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const PRODUCT: &str = "tool";

/// A product sold as perpetual licences of two tiers with 12 months of updates, a monthly
/// subscription of the higher tier and a trial.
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
pro-month = "30"

[products.tool.sale.renewal_prices.CNY]
standard = "68"

[products.tool.sale.offer]
starts = 2026-12-05T00:00:00Z
ends = 2027-01-04T00:00:00Z

[products.tool.sale.offer.prices.CNY]
standard = "158"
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
    let order = orders::create(
        pool,
        &REGISTRY,
        &NewOrder {
            user_id,
            product: PRODUCT,
            kind: Kind::Plan,
            plan,
            quantity: 1,
            currency: "CNY",
            coupon: None,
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
async fn holders_renew_at_the_renewal_price_and_cannot_upgrade() {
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

    // Perpetual licences are not upgrades.
    let bob = user(&pool, "bob").await;
    grant(&pool, bob, "standard", NOW).await;
    assert_eq!(
        quote(&pool, Some(bob), &ask(Kind::Upgrade, "pro"), NOW + DAY).await,
        Err(Refusal::Perpetual)
    );
    let pro = quote(&pool, Some(bob), &ask(Kind::Plan, "pro"), NOW + DAY)
        .await
        .unwrap();
    assert!(!pro.renewal);
    assert_eq!(pro.price, 39_800);
}

#[tokio::test]
async fn a_full_refund_of_the_licence_takes_it_back() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let licence = buy(&pool, alice, "standard", NOW + 31 * DAY).await;
    let renewal = buy(&pool, alice, "standard", NOW + 32 * DAY).await;
    let refund = |order: Order, at: i64| {
        let pool = pool.clone();
        async move {
            refunds::refund(
                &pool,
                &REGISTRY,
                &NewRefund {
                    order_id: order.id,
                    amount: order.amount,
                    effect: Effect::Full,
                    reason: "test",
                    actor: Actor::Admin,
                    admin: None,
                    channel_ref: None,
                    client_ip: None,
                },
                at,
            )
            .await
            .unwrap()
            .unwrap()
        }
    };

    // Refunding the renewal takes back its update time only.
    refund(renewal, NOW + 33 * DAY).await;
    let held = current(&pool, alice, NOW + 33 * DAY).await;
    assert!(held.perpetual);
    assert_eq!(held.updates_until, Some(add_months(NOW + 31 * DAY, 12)));

    // Refunding the order that made the licence takes it back.
    refund(licence, NOW + 34 * DAY).await;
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
