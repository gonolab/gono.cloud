//! The engine's side of the `accounts` and `commerce` imports against a real database
//! (SQLite): the organization an account holds, an account's storage and quota, and the
//! times of an entitlement a plugin reads.

use std::sync::Arc;

use gono_server_core::{
    Username,
    audit::Actor,
    config::QuotaConfig,
    db::{self, Pool},
    entitlements::{self, NewGrant, Source, add_months},
    organizations,
    products::Products,
    quota::Quotas,
    services::Services,
    users::{self, NewUser},
};
use gono_server_plugins::{
    engine::{EngineAccounts, EngineCommerce},
    services::{Accounts as _, Commerce as _, Entitlement, Organization, QuotaSource},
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
