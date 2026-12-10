//! The engine's side of the `accounts` and `commerce` imports against a real database
//! (SQLite): the organization an account holds, an account's storage and quota, the times of
//! an entitlement a plugin reads, the kind, quantity and payment of its orders, a `grant` of a
//! credits plan refused, a `revoke` that tells the account of the mandate it moved back, and
//! the events the WIT has no case for.

use std::sync::{Arc, Mutex};

use gono_server_core::{
    Username,
    audit::Actor,
    config::QuotaConfig,
    db::{self, Pool},
    entitlements::{self, NewGrant, Source, add_months},
    events as outbox,
    mandates::{self, NewMandate, Pays, Signed},
    orders::{self, Fulfilment, Kind, NewOrder},
    organizations,
    products::Products,
    quota::Quotas,
    refunds::Refund,
    services::Services,
    users::{self, NewUser},
};
use gono_server_plugins::{
    engine::{EngineAccounts, EngineCommerce, Refunded, Refunds, event_of},
    events::{EventKind, MemberReason},
    services::{
        Accounts as _, Commerce as _, CommerceError, Entitlement, OrderKind, OrderStatus,
        Organization, QuotaSource,
    },
};

const GB: u64 = 1_000_000_000;
const PRODUCT: &str = "drive";

fn products() -> Arc<Products> {
    Arc::new(
        Products::from_toml(
            r#"
[products.drive]
name = "Drive"
class = "licence-only"
organizations = true
services = ["files", "webdav"]

[products.drive.tiers.small]
rank = 1
quota = "50 GB"

[products.drive.tiers.large]
rank = 2
quota = "200 GB"

[products.drive.plans.small-month]
tier = "small"
months = 1

[products.drive.plans.large-month]
tier = "large"
months = 1

[products.drive.plans.large-licence]
kind = "perpetual"
tier = "large"
updates_months = 12
"#,
        )
        .unwrap(),
    )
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
            services: Services::ALL,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

async fn grant(pool: &Pool, products: &Products, user_id: i64, plan: &str, now: i64) {
    let (product, plan) = products.plan(PRODUCT, plan).unwrap();
    entitlements::grant(
        pool,
        products,
        user_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        now,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn accounts_tell_the_organization_and_the_storage() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let products = products();
    let accounts = EngineAccounts {
        pool: pool.clone(),
        quotas: Quotas::new(
            pool.clone(),
            Arc::clone(&products),
            QuotaConfig {
                default: Some(5 * GB),
                grace_days: 365,
            },
        ),
    };
    let alice = user(&pool, "alice").await;
    let acme = organizations::create(&pool, "Acme", alice, &Actor::Cli.into(), db::unix_now())
        .await
        .unwrap()
        .unwrap();

    // The holder names its organization; the payer is a person's account.
    let holder = accounts.get(acme.holder_id).await.unwrap().unwrap();
    assert_eq!(
        holder.organization,
        Some(Organization {
            id: acme.id,
            name: "Acme".into(),
        })
    );
    assert_eq!(
        accounts.get(alice).await.unwrap().unwrap().organization,
        None
    );

    // The default quota, then the tier's.
    let storage = accounts.storage(alice).await.unwrap().unwrap();
    assert_eq!(
        (storage.files, storage.uploads, storage.quota),
        (0, 0, Some(5 * GB))
    );
    assert_eq!(storage.source, QuotaSource::Default);
    assert!(!storage.read_only);
    assert_eq!(storage.grace, None);
    grant(&pool, &products, alice, "small-month", db::unix_now()).await;
    let storage = accounts.storage(alice).await.unwrap().unwrap();
    assert_eq!(storage.quota, Some(50 * GB));
    assert_eq!(
        storage.source,
        QuotaSource::Tier {
            product: PRODUCT.into(),
            tier: "small".into(),
        }
    );
    assert_eq!(accounts.storage(alice + 1000).await.unwrap(), None);
}

#[tokio::test]
async fn commerce_tells_the_tiers_ahead_and_a_licences_update_time() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let products = products();
    let commerce = EngineCommerce {
        pool: pool.clone(),
        products: Arc::clone(&products),
        refunds: Arc::default(),
    };
    let now = db::unix_now();

    // One tier to its end: nothing follows it.
    let bob = user(&pool, "bob").await;
    grant(&pool, &products, bob, "large-month", now).await;
    let large = commerce.entitlement(PRODUCT, bob).await.unwrap().unwrap();
    assert_eq!(
        large,
        Entitlement {
            plan: "large-month".into(),
            tier: "large".into(),
            paid_until: add_months(now, 1),
            tier_until: None,
            next_tier: None,
            trial: false,
            seats: large.seats,
            perpetual: false,
            updates_until: None,
            licence_tier: None,
            extra: String::new(),
        }
    );
    // A lower tier waits for the higher one's end.
    grant(&pool, &products, bob, "small-month", now).await;
    let both = commerce.entitlement(PRODUCT, bob).await.unwrap().unwrap();
    assert_eq!(both.tier, "large");
    assert_eq!(both.next_tier.as_deref(), Some("small"));
    assert_eq!(both.tier_until, Some(add_months(now, 1)));
    assert!(both.paid_until > add_months(now, 1));

    // A perpetual licence and its update period.
    let carol = user(&pool, "carol").await;
    grant(&pool, &products, carol, "large-licence", now).await;
    let licence = commerce.entitlement(PRODUCT, carol).await.unwrap().unwrap();
    assert!(licence.perpetual);
    assert_eq!(licence.tier, "large");
    assert_eq!(licence.updates_until, Some(add_months(now, 12)));
    assert_eq!(licence.licence_tier.as_deref(), Some("large"));
}

/// An app sold in two tiers, with a credits plan.
fn shop() -> Arc<Products> {
    Arc::new(
        Products::from_toml(
            r#"
[products.app]
name = "App"
class = "licence-only"
services = ["s3"]

[products.app.tiers.basic]
rank = 1

[products.app.tiers.pro]
rank = 2

[products.app.plans.month]
tier = "basic"
months = 1

[products.app.plans.pro-month]
tier = "pro"
months = 1

[products.app.plans.credits-50]
credits = true

[products.app.meters.requests]
unit = 10000
prices.CNY = "0.01"

[products.app.sale.prices.CNY]
month = "10"
pro-month = "30"
credits-50 = "50"
"#,
        )
        .unwrap(),
    )
}

/// Pays an order of `kind` of `plan` of the app for `user_id` at `at`.
async fn pay(
    pool: &Pool,
    products: &Products,
    user_id: i64,
    kind: Kind,
    plan: &str,
    at: i64,
) -> orders::Order {
    let order = orders::create(
        pool,
        products,
        &NewOrder {
            user_id,
            product: "app",
            kind,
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
        products,
        order.id,
        &format!("T-{}", order.id),
        None,
        at,
    )
    .await
    .unwrap()
    {
        Fulfilment::Paid { order, .. } => order,
        other => panic!("not paid: {other:?}"),
    }
}

/// The refunds the server was told of.
#[derive(Default)]
struct Told(Mutex<Vec<Refund>>);

#[async_trait::async_trait]
impl Refunded for Told {
    async fn refunded(&self, refund: &Refund) {
        self.0.lock().unwrap().push(refund.clone());
    }
}

#[tokio::test]
async fn commerce_tells_an_orders_kind_quantity_and_payment() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let products = shop();
    let commerce = EngineCommerce {
        pool: pool.clone(),
        products: Arc::clone(&products),
        refunds: Arc::default(),
    };
    let now = db::unix_now();
    let alice = user(&pool, "alice").await;
    let month = pay(&pool, &products, alice, Kind::Plan, "month", now).await;
    let credits = pay(&pool, &products, alice, Kind::Plan, "credits-50", now).await;
    let upgrade = pay(&pool, &products, alice, Kind::Upgrade, "pro-month", now + 1).await;

    let listed = commerce.orders("app", alice).await.unwrap();
    let of = |id: i64| listed.iter().find(|order| order.id == id).unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0].id, upgrade.id, "the latest first");
    assert_eq!(of(month.id).kind, OrderKind::Plan);
    assert_eq!(of(credits.id).kind, OrderKind::Credits);
    assert_eq!(of(upgrade.id).kind, OrderKind::Upgrade);
    for order in &listed {
        assert_eq!(order.quantity, 1);
        assert_eq!(order.status, OrderStatus::Paid);
        assert_eq!(order.refunded.amount, 0);
        assert_eq!(order.refunded.currency, "CNY");
        assert!(order.paid_at.is_some_and(|at| at >= now));
    }
}

#[tokio::test]
async fn commerce_grants_no_credits_plan() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let products = shop();
    let commerce = EngineCommerce {
        pool: pool.clone(),
        products: Arc::clone(&products),
        refunds: Arc::default(),
    };
    let alice = user(&pool, "alice").await;

    let refused = commerce
        .grant("app", alice, "credits-50", "gift")
        .await
        .unwrap();
    let Err(CommerceError::Invalid(message)) = refused else {
        panic!("{refused:?}");
    };
    assert!(message.contains("credits plan"), "{message}");
    assert_eq!(commerce.entitlement("app", alice).await.unwrap(), None);
    // A plan of time is granted as before.
    let granted = commerce
        .grant("app", alice, "month", "gift")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(granted.plan, "month");
}

#[tokio::test]
async fn commerce_grants_once_per_reference() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let products = shop();
    let commerce = EngineCommerce {
        pool: pool.clone(),
        products: Arc::clone(&products),
        refunds: Arc::default(),
    };
    let alice = user(&pool, "alice").await;
    let grant = |plan: &'static str, reference: &'static str| {
        let commerce = &commerce;
        async move {
            commerce
                .grant("app", alice, plan, reference)
                .await
                .unwrap()
                .unwrap()
        }
    };
    let first = grant("month", "partner-17").await;
    // Again with the same reference, even of another plan: nothing more is granted.
    let again = grant("pro-month", "partner-17").await;
    assert_eq!(again, first);
    let grants = || async {
        entitlements::grants(&pool, alice, "app")
            .await
            .unwrap()
            .len()
    };
    assert_eq!(grants().await, 1);
    // Another reference grants, and so does an empty one, each time.
    let other = grant("month", "partner-18").await;
    assert!(other.paid_until > first.paid_until, "{other:?}");
    grant("month", "").await;
    grant("month", "").await;
    assert_eq!(grants().await, 4);
}

#[tokio::test]
async fn a_plugins_revoke_tells_the_account_of_the_mandate_it_moved_back() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let products = shop();
    let told = Arc::new(Told::default());
    let refunds = Arc::new(Refunds::default());
    refunds.install(Arc::clone(&told) as Arc<dyn Refunded>);
    let commerce = EngineCommerce {
        pool: pool.clone(),
        products: Arc::clone(&products),
        refunds,
    };
    let now = db::unix_now();
    let alice = user(&pool, "alice").await;
    pay(&pool, &products, alice, Kind::Plan, "month", now).await;
    let created = mandates::create(
        &pool,
        &NewMandate {
            user_id: alice,
            product: "app",
            pays: Pays::Plan,
            plan: "month",
            currency: "CNY",
            price: 1_000,
            channel: "example-pay",
            method: None,
            trial: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    let Signed::Active(mandate) =
        mandates::signed(&pool, created.id, &format!("C-{}", created.number), now)
            .await
            .unwrap()
    else {
        panic!("not signed");
    };
    // The upgrade moves auto-renewal to its plan.
    let upgrade = pay(&pool, &products, alice, Kind::Upgrade, "pro-month", now).await;
    let moved = mandates::get(&pool, mandate.id).await.unwrap().unwrap();
    assert_eq!(moved.plan, "pro-month");

    // The plugin revokes the upgrade: the mandate moves back, and the server is told so that
    // it tells the account, as after an admin's refund.
    commerce.revoke("app", upgrade.id).await.unwrap().unwrap();
    let told = told.0.lock().unwrap().clone();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].order_id, upgrade.id);
    let back = told[0].moved_back.as_ref().expect("the mandate moved back");
    assert_eq!(
        (
            back.mandate.id,
            back.mandate.plan.as_str(),
            back.from.as_str()
        ),
        (mandate.id, "month", "pro-month")
    );
    assert_eq!(
        mandates::get(&pool, mandate.id)
            .await
            .unwrap()
            .unwrap()
            .plan,
        "month"
    );

    // An order of another product is no order of the plugin's.
    assert_eq!(
        commerce.revoke("drive", upgrade.id).await.unwrap(),
        Err(CommerceError::UnknownOrder)
    );
}

/// An event of the outbox for account 3 of the app.
fn queued(kind: &str, payload: &str, event: Option<outbox::Event>) -> outbox::Queued {
    outbox::Queued {
        id: 9,
        product: "app".into(),
        user_id: 3,
        event,
        kind: kind.into(),
        payload: payload.into(),
        at: 1_800_000_000,
        dead: false,
        attempts: 0,
        next_at: 1_800_000_000,
        last_error: None,
    }
}

#[test]
fn events_the_wit_has_no_case_for_come_as_other() {
    use gono_server_plugins::types::Extension;

    // An order of add-on seats, and one of a kind a later server sells.
    let paid = |order_kind: &str, quantity| outbox::Event::OrderPaid {
        order: 7,
        number: "G7".into(),
        order_kind: order_kind.into(),
        plan: "team-month".into(),
        quantity,
        amount: 3000,
        currency: "CNY".into(),
        channel: "alipay".into(),
    };
    let EventKind::OrderPaid(seats) =
        event_of(&queued("order.paid", "{}", Some(paid("seats", 2)))).kind
    else {
        panic!("not order-paid");
    };
    assert_eq!((seats.kind, seats.quantity), (OrderKind::Seats, 2));
    let EventKind::OrderPaid(lease) =
        event_of(&queued("order.paid", "{}", Some(paid("lease", 1)))).kind
    else {
        panic!("not order-paid");
    };
    assert_eq!(lease.kind, OrderKind::Other(Extension::named("lease")));

    // A kind this server cannot read: its name and its facts as stored.
    let later = event_of(&queued("order.disputed", r#"{"order":7}"#, None));
    assert_eq!((later.id, later.account), (9, 3));
    assert_eq!(
        later.kind,
        EventKind::Other(Extension {
            name: "order.disputed".into(),
            data: r#"{"order":7}"#.into(),
        })
    );
    // A reason the WIT has no case for: the reason's `other`.
    let payload = r#"{"organization":4,"name":"Acme","reason":"merged"}"#;
    let joined = outbox::Event::MemberJoined {
        organization: 4,
        name: "Acme".into(),
        reason: "merged".into(),
    };
    let EventKind::MemberJoined(member) =
        event_of(&queued("member.joined", payload, Some(joined))).kind
    else {
        panic!("not member-joined");
    };
    assert_eq!(
        member.reason,
        MemberReason::Other(Extension::named("merged"))
    );
}
