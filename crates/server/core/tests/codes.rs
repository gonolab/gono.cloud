//! Activation codes against a real database (SQLite, or MySQL with `GONO_TEST_MYSQL_URL`):
//! batches, redemption once per code, disabled batches, and codes of deleted accounts.

use gono_server_core::{
    Error, Username,
    audit::{self, Actor},
    codes::{self, Code, NewBatch, Redeemed},
    db::{self, Pool},
    entitlements,
    products::{self, Products},
    users::{self, NewUser},
};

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

fn registry() -> Products {
    products::testing()
}

fn batch<'a>(name: &'a str, plan: &'a str, size: u32) -> NewBatch<'a> {
    NewBatch {
        name,
        product: "example-app",
        plan,
        size,
        actor: Actor::Cli,
    }
}

#[tokio::test]
async fn a_code_grants_its_plan_once() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let (made, codes) = codes::create(&pool, &registry(), &batch("launch", "year", 3), NOW)
        .await
        .unwrap();
    assert_eq!(codes.len(), 3);
    assert_eq!(
        (
            made.name.as_str(),
            made.product.as_str(),
            made.plan.as_str(),
            made.size
        ),
        ("launch", "example-app", "year", 3)
    );
    assert_eq!((made.redeemed, made.created_by.as_str()), (0, "cli"));
    assert_eq!((made.created_at, made.disabled_at), (NOW, None));

    // Typed loosely, the first code grants a year from now.
    let typed = Code::parse(&codes[0].as_str().to_lowercase()).unwrap();
    let client = Some("192.0.2.7".parse().unwrap());
    let Redeemed::Granted {
        batch,
        entitlement,
        grant,
    } = codes::redeem(
        &pool,
        &registry(),
        alice,
        &typed,
        Actor::User,
        client,
        NOW + 10,
    )
    .await
    .unwrap()
    else {
        panic!("not granted");
    };
    assert_eq!(batch, "launch");
    assert_eq!(entitlement.product, "example-app");
    assert_eq!(entitlement.plan, "year");
    assert_eq!(entitlement.tier, products::DEFAULT_TIER);
    assert_eq!(grant.starts_at, NOW + 10);
    assert_eq!(grant.ends_at, entitlements::add_months(NOW + 10, 12));
    assert_eq!(entitlement.paid_until, grant.ends_at);
    assert_eq!(
        (grant.source.as_str(), grant.source_ref.as_str()),
        ("code", "launch")
    );
    assert_eq!(grant.actor, "user");

    // Once only, whoever asks.
    for (who, mine) in [(alice, true), (bob, false)] {
        assert_eq!(
            codes::redeem(
                &pool,
                &registry(),
                who,
                &codes[0],
                Actor::User,
                None,
                NOW + 20
            )
            .await
            .unwrap(),
            Redeemed::Used {
                by_this_account: mine
            }
        );
    }
    // A second code adds a year after the first.
    let Redeemed::Granted { entitlement, .. } = codes::redeem(
        &pool,
        &registry(),
        alice,
        &codes[1],
        Actor::MiniProgram,
        None,
        NOW + 30,
    )
    .await
    .unwrap() else {
        panic!("not granted");
    };
    assert_eq!(
        entitlement.paid_until,
        entitlements::add_months(entitlements::add_months(NOW + 10, 12), 12)
    );
    assert_eq!(
        codes::redeem(
            &pool,
            &registry(),
            alice,
            &Code::generate(),
            Actor::User,
            None,
            NOW
        )
        .await
        .unwrap(),
        Redeemed::Unknown
    );

    let listed = codes::list(&pool).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].redeemed, 2);
    let status = codes::look_up(&pool, &codes[0]).await.unwrap().unwrap();
    assert_eq!(
        (status.redeemed_at, status.redeemed_by),
        (Some(NOW + 10), Some(alice))
    );
    let unused = codes::look_up(&pool, &codes[2]).await.unwrap().unwrap();
    assert_eq!((unused.redeemed_at, unused.redeemed_by), (None, None));
    assert_eq!(unused.batch.name, "launch");

    // Each redemption is audited as the grant it made.
    let records = audit::list(&pool, Some(alice), None, 10).await.unwrap();
    let granted: Vec<_> = records
        .iter()
        .filter(|record| record.kind == "entitlement.granted")
        .collect();
    assert_eq!(granted.len(), 2);
    // Newest first: the first redemption is the last.
    let first: serde_json::Value = serde_json::from_str(&granted[1].details).unwrap();
    assert_eq!(
        (first["source"].as_str(), first["source_ref"].as_str()),
        (Some("code"), Some("launch"))
    );
    assert_eq!(granted[1].client_ip.as_deref(), Some("192.0.2.7"));
}

#[tokio::test]
async fn a_disabled_batch_refuses_its_unused_codes() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let (_, codes) = codes::create(&pool, &registry(), &batch("promo", "month", 2), NOW)
        .await
        .unwrap();
    assert!(matches!(
        codes::redeem(&pool, &registry(), alice, &codes[0], Actor::User, None, NOW)
            .await
            .unwrap(),
        Redeemed::Granted { .. }
    ));

    let disabled = codes::set_disabled(&pool, "promo", true, NOW + 5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(disabled.disabled_at, Some(NOW + 5));
    // Disabling again keeps the time it was disabled.
    let again = codes::set_disabled(&pool, "promo", true, NOW + 9)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.disabled_at, Some(NOW + 5));
    assert_eq!(
        codes::redeem(
            &pool,
            &registry(),
            alice,
            &codes[1],
            Actor::User,
            None,
            NOW + 10
        )
        .await
        .unwrap(),
        Redeemed::Disabled
    );
    // A used code stays used.
    assert_eq!(
        codes::redeem(
            &pool,
            &registry(),
            alice,
            &codes[0],
            Actor::User,
            None,
            NOW + 10
        )
        .await
        .unwrap(),
        Redeemed::Used {
            by_this_account: true
        }
    );

    let enabled = codes::set_disabled(&pool, "promo", false, NOW + 20)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(enabled.disabled_at, None);
    assert!(matches!(
        codes::redeem(
            &pool,
            &registry(),
            alice,
            &codes[1],
            Actor::User,
            None,
            NOW + 30
        )
        .await
        .unwrap(),
        Redeemed::Granted { .. }
    ));
    assert!(
        codes::set_disabled(&pool, "nothing", true, NOW)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn batches_are_checked() {
    let (_dir, pool) = fixture().await;
    codes::create(&pool, &registry(), &batch("taken", "year", 1), NOW)
        .await
        .unwrap();
    let refused = [
        batch("taken", "year", 1),
        batch("Bad Name", "year", 1),
        batch("empty", "year", 0),
        batch("huge", "year", codes::MAX_BATCH_SIZE + 1),
        NewBatch {
            product: "example-remote",
            ..batch("remote", "year", 1)
        },
        batch("weekly", "week", 1),
        NewBatch {
            product: "unknown",
            ..batch("unknown", "year", 1)
        },
    ];
    for new in refused {
        let err = codes::create(&pool, &registry(), &new, NOW)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidBatch(_)), "{}: {err}", new.name);
    }
    assert_eq!(codes::list(&pool).await.unwrap().len(), 1);

    // A large batch is inserted in several statements.
    let (made, codes) = codes::create(&pool, &registry(), &batch("large", "quarter", 1000), NOW)
        .await
        .unwrap();
    assert_eq!((made.size, codes.len()), (1000, 1000));
    let distinct: std::collections::HashSet<_> = codes.iter().collect();
    assert_eq!(distinct.len(), 1000);
    assert!(codes::look_up(&pool, &codes[999]).await.unwrap().is_some());
}

#[tokio::test]
async fn codes_stay_used_after_their_account_is_deleted() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let (_, codes) = codes::create(&pool, &registry(), &batch("gift", "year", 1), NOW)
        .await
        .unwrap();
    codes::redeem(&pool, &registry(), alice, &codes[0], Actor::User, None, NOW)
        .await
        .unwrap();
    users::delete(&pool, &Username::new("alice").unwrap(), Actor::Admin, None)
        .await
        .unwrap();
    let status = codes::look_up(&pool, &codes[0]).await.unwrap().unwrap();
    assert_eq!((status.redeemed_at, status.redeemed_by), (Some(NOW), None));
    assert_eq!(
        codes::redeem(
            &pool,
            &registry(),
            bob,
            &codes[0],
            Actor::User,
            None,
            NOW + 1
        )
        .await
        .unwrap(),
        Redeemed::Used {
            by_this_account: false
        }
    );
    assert_eq!(codes::list(&pool).await.unwrap()[0].redeemed, 1);
}

#[tokio::test]
async fn a_code_of_a_plan_gone_from_the_configuration_waits_for_it() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let (_, codes) = codes::create(&pool, &registry(), &batch("gone", "month", 1), NOW)
        .await
        .unwrap();
    let without = Products::from_toml(&products::TESTING.replace(
        "[products.example-app.plans.month]\nmonths = 1\nname = \"Monthly\"\nname_zh = \"按月\"\n",
        "",
    ))
    .unwrap();
    assert!(without.plan("example-app", "month").is_none());
    assert_eq!(
        codes::redeem(&pool, &without, alice, &codes[0], Actor::User, None, NOW)
            .await
            .unwrap(),
        Redeemed::Disabled
    );
    // Still unused: once the plan is back, the code grants it.
    assert!(matches!(
        codes::redeem(&pool, &registry(), alice, &codes[0], Actor::User, None, NOW)
            .await
            .unwrap(),
        Redeemed::Granted { .. }
    ));
}
