//! Entitlements, grants and licences against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): grants by calendar months or days, tiers and their seats and features,
//! seats taken, renewed and released, and the tokens the server signs.

use std::sync::LazyLock;

use gono_protocol::account::licence::{signed_bytes, split};
use gono_server_core::{
    Error, Username,
    audit::{self, Actor},
    db::{self, Pool},
    declared,
    devices::{self, Device, EndpointId, NewDevice, Registration, RevokedBy},
    entitlements::{self, DEFAULT_SEATS, Issued, LicenceSettings, NewGrant, Source, add_months},
    licence::LicenceKey,
    login_flows::{self, DevicePoll},
    products::{self, Products},
    users::{self, NewUser},
};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use secrecy::ExposeSecret as _;

const DAY: i64 = 86_400;
/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;

/// The test products, `example-remote` with a plan of its own, and `example-tiered` with two
/// tiers, a plan of months and one of days.
static REGISTRY: LazyLock<Products> = LazyLock::new(|| {
    Products::from_toml(&format!(
        r#"{}
[products.example-remote.plans.month]
months = 1

[products.example-tiered]
name = "Example Tiered"
name_zh = "示例分级"
class = "licence-only"
seats = 2

[products.example-tiered.tiers.basic]
rank = 1

[products.example-tiered.tiers.pro]
rank = 2
seats = 4
features = ["rich-clipboard", "macros"]

[products.example-tiered.plans.basic-month]
tier = "basic"
months = 1

[products.example-tiered.plans.pro-week]
tier = "pro"
days = 7
"#,
        products::TESTING
    ))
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

/// A real Ed25519 public key: licence tokens name devices by their key.
fn key(seed: u8) -> EndpointId {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    EndpointId::from_slice(pair.public_key().as_ref()).unwrap()
}

/// Registers a device of `product` with the key of `seed` for `user_id` through a device flow.
async fn register(pool: &Pool, user_id: i64, seed: u8, product: &str) -> Device {
    let new = NewDevice {
        endpoint_id: key(seed),
        product: product.to_owned(),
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

fn grant_of(product: &str, plan: &str) -> NewGrant<'static> {
    let (product, plan) = REGISTRY.plan(product, plan).unwrap();
    NewGrant::of(product, plan, Source::Admin, Actor::Cli)
}

fn settings() -> LicenceSettings {
    LicenceSettings {
        issuer: "https://cloud.example.com".to_owned(),
        lifetime: 30 * DAY,
        renew_after: 7 * DAY,
        grace: 0,
    }
}

fn licence_key() -> LicenceKey {
    LicenceKey::from_seed("test-1", &[42; 32])
}

async fn issue(pool: &Pool, device: &Device, now: i64) -> Issued {
    entitlements::issue(
        pool,
        &REGISTRY,
        &licence_key(),
        &settings(),
        device,
        None,
        now,
    )
    .await
    .unwrap()
}

/// The token of an issued licence, its renewal time and its seat.
fn issued(issued: Issued) -> (String, i64, i64, i64) {
    let Issued::Licence {
        licence,
        renew_after,
    } = issued
    else {
        panic!("no licence: {issued:?}");
    };
    (
        licence.token,
        licence.expires_at,
        renew_after,
        licence.seated_at,
    )
}

async fn audit_kinds(pool: &Pool, user_id: i64, kind: &str) -> usize {
    audit::list(pool, Some(user_id), None, 1000)
        .await
        .unwrap()
        .iter()
        .filter(|entry| entry.kind == kind)
        .count()
}

#[tokio::test]
async fn grants_add_calendar_months_from_the_paid_up_date() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    assert_eq!(
        entitlements::get(&pool, &REGISTRY, alice, "example-app", NOW)
            .await
            .unwrap(),
        None
    );

    let (first, grant) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-app", "month"),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(first.paid_until, add_months(NOW, 1));
    assert_eq!(first.plan, "month");
    assert_eq!(first.tier, products::DEFAULT_TIER);
    assert_eq!(first.seats, DEFAULT_SEATS);
    assert_eq!((grant.starts_at, grant.ends_at), (NOW, first.paid_until));
    assert!(first.account_ref.starts_with("a_") && first.account_ref.len() == 18);
    assert!(first.is_active(NOW, 0));
    assert!(!first.is_active(first.paid_until, 0));
    assert!(first.is_active(first.paid_until, 1));

    // Granted again while paid up: it starts where the first ends.
    let (second, grant) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-app", "year"),
        NOW + DAY,
    )
    .await
    .unwrap();
    assert_eq!(grant.starts_at, first.paid_until);
    assert_eq!(second.paid_until, add_months(first.paid_until, 12));
    // The month runs now, the year after it.
    assert_eq!(second.plan, "month");
    let periods = entitlements::periods(&pool, alice, "example-app")
        .await
        .unwrap();
    assert_eq!(
        periods
            .iter()
            .map(|period| (period.plan.as_str(), period.starts_at, period.ends_at))
            .collect::<Vec<_>>(),
        [
            ("month", NOW, first.paid_until),
            ("year", first.paid_until, second.paid_until)
        ]
    );
    assert_eq!(
        second.account_ref, first.account_ref,
        "one ID per account and product"
    );

    // After a lapse: it starts now.
    let later = second.paid_until + 40 * DAY;
    let (third, grant) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-app", "quarter"),
        later,
    )
    .await
    .unwrap();
    assert_eq!(grant.starts_at, later);
    assert_eq!(third.paid_until, add_months(later, 3));

    let grants = entitlements::grants(&pool, alice, "example-app")
        .await
        .unwrap();
    assert_eq!(
        grants.iter().map(|g| g.plan.as_str()).collect::<Vec<_>>(),
        ["quarter", "year", "month"],
        "latest first"
    );
    assert!(
        grants
            .iter()
            .all(|g| g.source == "admin" && g.actor == "cli")
    );
    assert_eq!(audit_kinds(&pool, alice, "entitlement.granted").await, 3);

    // Another account and product get IDs of their own.
    let bob = user(&pool, "bob").await;
    let (bobs, _) = entitlements::grant(
        &pool,
        &REGISTRY,
        bob,
        &grant_of("example-app", "month"),
        NOW,
    )
    .await
    .unwrap();
    assert_ne!(bobs.account_ref, first.account_ref);
    let (desk, _) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-remote", "month"),
        NOW,
    )
    .await
    .unwrap();
    assert_ne!(desk.account_ref, first.account_ref);
    assert_eq!(
        entitlements::list(&pool, &REGISTRY, alice, NOW)
            .await
            .unwrap()
            .iter()
            .map(|e| e.product.as_str())
            .collect::<Vec<_>>(),
        ["example-app", "example-remote"]
    );

    // A plan of another product grants nothing.
    let other = NewGrant {
        plan: REGISTRY.plan("example-app", "year").unwrap().1,
        ..grant_of("example-remote", "month")
    };
    assert!(matches!(
        entitlements::grant(&pool, &REGISTRY, alice, &other, NOW).await,
        Err(Error::InvalidEntitlement(_))
    ));

    // Seats.
    let changed =
        entitlements::set_seats(&pool, &REGISTRY, alice, "example-app", 3, Actor::Admin, NOW)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(changed.seats, 3);
    assert!(matches!(
        entitlements::set_seats(&pool, &REGISTRY, alice, "example-app", 0, Actor::Admin, NOW).await,
        Err(Error::InvalidEntitlement(_))
    ));
    assert!(matches!(
        entitlements::set_seats(
            &pool,
            &REGISTRY,
            alice,
            "example-app",
            51,
            Actor::Admin,
            NOW
        )
        .await,
        Err(Error::InvalidEntitlement(_))
    ));
    assert_eq!(
        entitlements::set_seats(
            &pool,
            &REGISTRY,
            bob,
            "example-remote",
            3,
            Actor::Admin,
            NOW
        )
        .await
        .unwrap(),
        None
    );
    assert_eq!(
        audit_kinds(&pool, alice, "entitlement.seats_changed").await,
        1
    );

    // Deleting the account takes everything along.
    users::delete(&pool, &Username::new("alice").unwrap(), Actor::Cli, None)
        .await
        .unwrap();
    assert!(
        entitlements::list(&pool, &REGISTRY, alice, NOW)
            .await
            .unwrap()
            .is_empty()
    );
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM entitlement_grants WHERE user_id = ?")
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn devices_take_renew_and_release_seats() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let mut macs = Vec::new();
    for seed in 1..=6 {
        macs.push(register(&pool, alice, seed, "example-app").await);
    }

    // Nothing without an entitlement.
    assert_eq!(issue(&pool, &macs[0], NOW).await, Issued::NotEntitled);
    let (entitlement, _) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-app", "year"),
        NOW,
    )
    .await
    .unwrap();

    // Five seats.
    let (token, expires_at, renew_after, seated_at) = issued(issue(&pool, &macs[0], NOW).await);
    assert_eq!(expires_at, NOW + 30 * DAY);
    assert_eq!(renew_after, NOW + 7 * DAY);
    assert_eq!(seated_at, NOW);
    for mac in &macs[1..5] {
        issued(issue(&pool, mac, NOW + 60).await);
    }
    let Issued::TooManyDevices(view) = issue(&pool, &macs[5], NOW + 120).await else {
        panic!("a sixth device took a seat");
    };
    assert_eq!((view.seats_taken, view.seats_limit), (5, 5));
    assert_eq!(view.devices.len(), 6);
    assert_eq!(
        view.devices
            .iter()
            .filter(|d| d.licensed_until.is_some())
            .count(),
        5
    );
    assert_eq!(audit_kinds(&pool, alice, "licence.issued").await, 5);

    // The token: signed by the key, for the device, naming the account by its opaque ID.
    let parts = split(&token).unwrap();
    UnparsedPublicKey::new(&ED25519, licence_key().public_key())
        .verify(&signed_bytes(&parts.payload), &parts.signature)
        .unwrap();
    let licence = parts.licence;
    assert_eq!(licence.kid, "test-1");
    assert_eq!(licence.issuer, "https://cloud.example.com");
    assert_eq!(licence.product, "example-app");
    assert_eq!(licence.account, entitlement.account_ref);
    assert_eq!(licence.device.as_bytes(), &macs[0].endpoint_id.0);
    assert_eq!(licence.plan, "year");
    assert_eq!(licence.tier, products::DEFAULT_TIER);
    assert!(licence.features.is_empty());
    assert_eq!(licence.paid_until, entitlement.paid_until);
    assert_eq!((licence.issued_at, licence.expires_at), (NOW, expires_at));
    let current = entitlements::current(&pool, macs[0].id, "example-app", NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.token, token);

    // A renewal keeps the seat and writes no audit record.
    let (renewed, _, _, seated_at) = issued(issue(&pool, &macs[0], NOW + 8 * DAY).await);
    assert_ne!(renewed, token);
    assert_eq!(seated_at, NOW);
    assert_eq!(audit_kinds(&pool, alice, "licence.issued").await, 5);
    assert_eq!(split(&renewed).unwrap().licence.expires_at, NOW + 38 * DAY);

    // Signing a device out frees its seat at once.
    devices::leave(&pool, macs[1].id, Actor::Device, NOW + DAY)
        .await
        .unwrap()
        .unwrap();
    issued(issue(&pool, &macs[5], NOW + DAY).await);
    assert_eq!(
        entitlements::current(&pool, macs[1].id, "example-app", NOW + DAY)
            .await
            .unwrap(),
        None
    );
    // The signed-out device gets none: its credential is gone (a stale handle still asks).
    assert_eq!(issue(&pool, &macs[1], NOW + DAY).await, Issued::NotEntitled);

    // Revoking does too.
    let view = entitlements::product_view(&pool, &REGISTRY, alice, "example-app", NOW + DAY)
        .await
        .unwrap();
    assert_eq!(view.seats_taken, 5);
    assert_eq!(view.devices.len(), 5, "signed-out devices are not listed");
    devices::revoke(
        &pool,
        &REGISTRY,
        alice,
        &[macs[2].endpoint_id],
        RevokedBy::AccountPage,
        None,
        NOW + DAY,
    )
    .await
    .unwrap();
    let view = entitlements::product_view(&pool, &REGISTRY, alice, "example-app", NOW + DAY)
        .await
        .unwrap();
    assert_eq!(view.seats_taken, 4);

    // A seat whose token expired is free: devices unused for a lifetime give it up.
    let much_later = NOW + 31 * DAY;
    let view = entitlements::product_view(&pool, &REGISTRY, alice, "example-app", much_later)
        .await
        .unwrap();
    assert_eq!(view.seats_taken, 1, "only the renewed device");
    let (_, _, _, seated_at) = issued(issue(&pool, &macs[3], much_later).await);
    assert_eq!(seated_at, much_later, "a new seat");
    assert_eq!(audit_kinds(&pool, alice, "licence.issued").await, 7);
}

#[tokio::test]
async fn tokens_never_outlive_the_paid_up_date_and_lapsed_accounts_get_none() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let mac = register(&pool, alice, 1, "example-app").await;
    let (entitlement, _) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-app", "month"),
        NOW,
    )
    .await
    .unwrap();
    let near_end = entitlement.paid_until - 2 * DAY;
    let (_, expires_at, renew_after, _) = issued(issue(&pool, &mac, near_end).await);
    assert_eq!(expires_at, entitlement.paid_until);
    assert_eq!(
        renew_after, entitlement.paid_until,
        "never after the expiry"
    );

    // With a grace period the token may run past the paid-up date.
    let grace = LicenceSettings {
        grace: 3 * DAY,
        ..settings()
    };
    let Issued::Licence { licence, .. } = entitlements::issue(
        &pool,
        &REGISTRY,
        &licence_key(),
        &grace,
        &mac,
        None,
        entitlement.paid_until,
    )
    .await
    .unwrap() else {
        panic!("no licence within the grace period");
    };
    assert_eq!(licence.expires_at, entitlement.paid_until + 3 * DAY);

    assert_eq!(
        issue(&pool, &mac, entitlement.paid_until).await,
        Issued::NotEntitled
    );

    // Fewer seats than devices that hold one: they keep theirs, nobody new gets one.
    let (entitlement, _) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-app", "month"),
        NOW,
    )
    .await
    .unwrap();
    let now = entitlement.paid_until - 10 * DAY;
    let other = register(&pool, alice, 2, "example-app").await;
    issued(issue(&pool, &mac, now).await);
    issued(issue(&pool, &other, now).await);
    entitlements::set_seats(&pool, &REGISTRY, alice, "example-app", 1, Actor::Admin, now)
        .await
        .unwrap();
    issued(issue(&pool, &other, now + 60).await);
    let third = register(&pool, alice, 3, "example-app").await;
    assert!(matches!(
        issue(&pool, &third, now + 60).await,
        Issued::TooManyDevices(_)
    ));
}

#[tokio::test]
async fn a_device_that_moves_to_another_product_leaves_its_seat() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let mac = register(&pool, alice, 1, "example-app").await;
    entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-app", "month"),
        NOW,
    )
    .await
    .unwrap();
    issued(issue(&pool, &mac, NOW).await);
    // The same key registers again as another product.
    let moved = register(&pool, alice, 1, "example-remote").await;
    assert_eq!(moved.id, mac.id);
    let view = entitlements::product_view(&pool, &REGISTRY, alice, "example-app", NOW)
        .await
        .unwrap();
    assert_eq!(view.seats_taken, 0);
    assert!(view.devices.is_empty());
    assert_eq!(issue(&pool, &moved, NOW).await, Issued::NotEntitled);
}

#[tokio::test]
async fn tiers_set_seats_and_features_and_day_plans_add_days() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let mac = register(&pool, alice, 1, "example-tiered").await;

    // A basic month: the product's seats, no features.
    let (basic, grant) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-tiered", "basic-month"),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        (basic.plan.as_str(), basic.tier.as_str()),
        ("basic-month", "basic")
    );
    assert_eq!(
        (grant.plan.as_str(), grant.tier.as_str()),
        ("basic-month", "basic")
    );
    assert_eq!((basic.seats, basic.paid_until), (2, add_months(NOW, 1)));
    let Issued::Licence { licence, .. } = issue(&pool, &mac, NOW).await else {
        panic!("no licence");
    };
    let token = split(&licence.token).unwrap().licence;
    assert_eq!(
        (token.plan.as_str(), token.tier.as_str()),
        ("basic-month", "basic")
    );
    assert!(token.features.is_empty());

    // Seats an admin set stay while the tier does.
    entitlements::set_seats(
        &pool,
        &REGISTRY,
        alice,
        "example-tiered",
        3,
        Actor::Admin,
        NOW,
    )
    .await
    .unwrap();
    let (again, _) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-tiered", "basic-month"),
        NOW + DAY,
    )
    .await
    .unwrap();
    assert_eq!(again.seats, 3);

    // A week of pro runs at once, with the tier's seats and features; basic waits and runs
    // again after it, so the paid-up date moves by the week.
    let (pro, grant) = entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &grant_of("example-tiered", "pro-week"),
        NOW + 2 * DAY,
    )
    .await
    .unwrap();
    assert_eq!((pro.tier.as_str(), pro.seats), ("pro", 4));
    assert_eq!(grant.starts_at, NOW + 2 * DAY);
    assert_eq!(pro.tier_until, NOW + 9 * DAY);
    assert_eq!(pro.next_tier.as_deref(), Some("basic"));
    assert_eq!(pro.paid_until, again.paid_until + 7 * DAY);
    let Issued::Licence { licence, .. } = issue(&pool, &mac, NOW + 8 * DAY).await else {
        panic!("no licence");
    };
    // A token ends when its tier does.
    assert_eq!(licence.expires_at, NOW + 9 * DAY);
    let token = split(&licence.token).unwrap().licence;
    assert_eq!(
        (token.plan.as_str(), token.tier.as_str()),
        ("pro-week", "pro")
    );
    assert_eq!(token.features, ["rich-clipboard", "macros"]);
    assert!(token.has_feature("macros") && !token.has_feature("other"));
    // The seat was taken under basic, and the renewal wrote no record.
    let records = audit::list(&pool, Some(alice), None, 10).await.unwrap();
    let issued: Vec<_> = records
        .iter()
        .filter(|record| record.kind == "licence.issued")
        .collect();
    assert_eq!(issued.len(), 1);
    let details: serde_json::Value = serde_json::from_str(&issued[0].details).unwrap();
    assert_eq!(details["tier"].as_str(), Some("basic"));

    // Back to basic after the week: its seats again.
    let basic = entitlements::get(&pool, &REGISTRY, alice, "example-tiered", NOW + 10 * DAY)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((basic.tier.as_str(), basic.seats), ("basic", 2));
    assert_eq!(basic.next_tier, None);
    let Issued::Licence { licence, .. } = issue(&pool, &mac, NOW + 10 * DAY).await else {
        panic!("no licence");
    };
    let token = split(&licence.token).unwrap().licence;
    assert_eq!(token.tier, "basic");
    let view =
        entitlements::product_view(&pool, &REGISTRY, alice, "example-tiered", NOW + 10 * DAY)
            .await
            .unwrap();
    assert_eq!(view.seats_limit, 2);
    // Without an entitlement, a product shows the seats of its default.
    let view = entitlements::product_view(&pool, &REGISTRY, alice, "example-app", NOW)
        .await
        .unwrap();
    assert_eq!(view.seats_limit, DEFAULT_SEATS);
}

/// A licence-only product left out of the configuration is found with its records: `serve`
/// refuses to start rather than turn its devices into remote ones (design 3).
#[tokio::test]
async fn products_left_out_of_the_configuration_are_found() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let (product, plan) = REGISTRY.plan("example-app", "month").unwrap();
    entitlements::grant(
        &pool,
        &REGISTRY,
        alice,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    let device = register(&pool, alice, 1, "example-app").await;
    issued(issue(&pool, &device, NOW).await);
    // A remote product's devices need no declaration.
    register(&pool, alice, 2, "some-remote-app").await;
    let findings = declared::check(&pool, &REGISTRY).await.unwrap();
    assert!(!findings.from_3x);
    assert!(findings.refusals().is_empty(), "{findings:?}");

    let without = Products::from_toml(
        "[products.example-tiered]\nname = \"Tiered\"\nclass = \"licence-only\"\n\
         [products.example-tiered.plans.month]\nmonths = 1\n",
    )
    .unwrap();
    let findings = declared::check(&pool, &without).await.unwrap();
    assert_eq!(
        findings.undeclared,
        [declared::Records {
            product: "example-app".to_owned(),
            licences: 1,
            entitlements: 1,
            code_batches: 0,
            orders: 0,
        }]
    );
    let refusals = findings.refusals();
    assert_eq!(refusals.len(), 1);
    assert!(
        refusals[0].contains("example-app (1 devices with a licence, 1 entitlements)"),
        "{refusals:?}"
    );
    assert!(refusals[0].contains("Declare each again"), "{refusals:?}");
    // On a database of 4.0, a product's class is the configuration's to choose: remote
    // products hold entitlements and licences too.
    let remote =
        Products::from_toml(&products::TESTING.replace("class = \"licence-only\"\n", "")).unwrap();
    assert!(!remote.find("example-app").unwrap().is_licence_only());
    let findings = declared::check(&pool, &remote).await.unwrap();
    assert!(findings.refusals().is_empty(), "{findings:?}");
}
