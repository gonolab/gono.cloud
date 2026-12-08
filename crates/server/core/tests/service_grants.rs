//! Service grants (template T3) against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): what an entitlement grants opens the services wherever the server
//! checks them, beside the admin's switches, follows the time line and closes on a lapse, and
//! the template's sample configuration.

use std::sync::LazyLock;

use gono_server_core::{
    Username, app_passwords,
    audit::Actor,
    db::{self, Pool},
    devices::{self, EndpointId, NewDevice, Registration},
    entitlements::{self, NewGrant, Source, add_months},
    login_flows::{self, DevicePoll},
    products::Products,
    service_grants,
    services::{Service, Services},
    users::{self, NewUser},
    web_sessions,
};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use secrecy::ExposeSecret as _;

/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const PRODUCT: &str = "plus";

/// A membership whose every tier opens the web files and WebDAV, and whose higher tier adds
/// S3, direct connections and the relay; and a remote product for devices.
static REGISTRY: LazyLock<Products> = LazyLock::new(|| registry(MEMBERSHIP));

const MEMBERSHIP: &str = r#"
[products.plus]
name = "Plus"
class = "licence-only"
services = ["files", "webdav"]

[products.plus.tiers.member]
rank = 1

[products.plus.tiers.plus]
rank = 2
services = ["s3", "direct", "relay"]

[products.plus.plans.member-month]
tier = "member"
months = 1

[products.plus.plans.plus-month]
tier = "plus"
months = 1
"#;

fn registry(membership: &str) -> Products {
    Products::from_toml(&format!(
        "{membership}\n[products.example-remote]\nname = \"Example Remote\"\n"
    ))
    .unwrap()
}

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    (dir, pool)
}

/// An account with every switch off.
async fn user(pool: &Pool, name: &str) -> i64 {
    let username = Username::new(name).unwrap();
    users::create(
        pool,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: "x",
            is_admin: false,
            services: Services::NONE,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

async fn grant(pool: &Pool, user_id: i64, plan: &str, at: i64) {
    let (product, plan) = REGISTRY.plan(PRODUCT, plan).unwrap();
    entitlements::grant(
        pool,
        &REGISTRY,
        user_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        at,
    )
    .await
    .unwrap();
}

async fn services(pool: &Pool, name: &str) -> Services {
    users::get(pool, &Username::new(name).unwrap())
        .await
        .unwrap()
        .services
}

fn of(list: &[Service]) -> Services {
    list.iter().fold(Services::NONE, |services, service| {
        services.with(*service, true)
    })
}

/// Registers a device of the remote product with the key of `seed` for `user_id`.
async fn register(pool: &Pool, user_id: i64, seed: u8) -> Option<EndpointId> {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    let key = EndpointId::from_slice(pair.public_key().as_ref()).unwrap();
    let new = NewDevice {
        endpoint_id: key,
        product: "example-remote".to_owned(),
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
        .done()?;
    match registration {
        Registration::Registered { device, .. } => Some(device.endpoint_id),
        _ => None,
    }
}

#[tokio::test]
async fn grants_open_services_wherever_they_are_checked_and_close_on_a_lapse() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    assert_eq!(services(&pool, "alice").await, Services::NONE);
    assert!(register(&pool, alice, 1).await.is_none());

    // The member month queues behind the plus month: plus first, then member.
    grant(&pool, alice, "member-month", NOW).await;
    grant(&pool, alice, "plus-month", NOW).await;
    let first = add_months(NOW, 1);
    let second = add_months(first, 1);
    assert_eq!(services(&pool, "alice").await, Services::ALL);
    // The admin's switches are untouched.
    assert_eq!(
        users::switches(&pool, alice).await.unwrap(),
        Some(Services::NONE)
    );
    let grants: Vec<(Service, String, i64)> = service_grants::of_user(&pool, alice)
        .await
        .unwrap()
        .into_iter()
        .map(|grant| (grant.service, grant.tier, grant.ends_at))
        .collect();
    assert_eq!(
        grants,
        [
            (Service::Files, "plus".to_owned(), second),
            (Service::Webdav, "plus".to_owned(), second),
            (Service::S3, "plus".to_owned(), first),
            (Service::Direct, "plus".to_owned(), first),
            (Service::Relay, "plus".to_owned(), first),
        ]
    );
    let entitlement = entitlements::get(&pool, &REGISTRY, alice, PRODUCT, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entitlement.services, Services::ALL);

    // Sessions, app passwords, device sign-in and the relay read the same.
    let session = web_sessions::create(&pool, alice, NOW).await.unwrap();
    let signed_in = web_sessions::lookup(&pool, session.expose_secret(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(signed_in.services, Services::ALL);
    let (password, _) = app_passwords::create(&pool, alice, "Laptop", Vec::new(), None)
        .await
        .unwrap();
    assert!(
        app_passwords::allows(&pool, password, NOW, Service::S3)
            .await
            .unwrap()
    );
    let key = register(&pool, alice, 2).await.unwrap();
    assert_eq!(
        devices::admissible(&pool, &REGISTRY, false).await.unwrap(),
        [(key, true, alice)]
    );

    // Nothing changes before the plus month ends.
    assert_eq!(
        service_grants::refresh_due(&pool, &REGISTRY, first - 1, 100)
            .await
            .unwrap(),
        0
    );
    // Then the member tier's services remain.
    assert_eq!(
        service_grants::refresh_due(&pool, &REGISTRY, first, 100)
            .await
            .unwrap(),
        1
    );
    let member = of(&[Service::Files, Service::Webdav]);
    assert_eq!(services(&pool, "alice").await, member);
    assert!(
        !app_passwords::allows(&pool, password, first, Service::S3)
            .await
            .unwrap()
    );
    assert!(
        app_passwords::allows(&pool, password, first, Service::Webdav)
            .await
            .unwrap()
    );
    assert!(
        devices::admissible(&pool, &REGISTRY, false)
            .await
            .unwrap()
            .is_empty()
    );

    // After the member month nothing is granted; an admin's switch still opens its service.
    service_grants::refresh_due(&pool, &REGISTRY, second, 100)
        .await
        .unwrap();
    assert_eq!(services(&pool, "alice").await, Services::NONE);
    assert!(
        service_grants::of_user(&pool, alice)
            .await
            .unwrap()
            .is_empty()
    );
    users::set_services(
        &pool,
        &Username::new("alice").unwrap(),
        of(&[Service::Webdav]),
    )
    .await
    .unwrap();
    assert!(
        app_passwords::allows(&pool, password, second, Service::Webdav)
            .await
            .unwrap()
    );
    assert!(
        !app_passwords::allows(&pool, password, second, Service::Files)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_restart_rewrites_the_grants_for_the_configuration() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    grant(&pool, alice, "member-month", NOW).await;
    grant(&pool, bob, "plus-month", NOW).await;
    assert_eq!(
        service_grants::granted(&pool, alice).await.unwrap(),
        of(&[Service::Files, Service::Webdav])
    );

    // The member tier opens S3 too now.
    let wider = registry(&MEMBERSHIP.replace(
        "[products.plus.tiers.member]\nrank = 1\n",
        "[products.plus.tiers.member]\nrank = 1\nservices = [\"s3\"]\n",
    ));
    assert_eq!(
        service_grants::refresh_all(&pool, &wider, NOW + 1)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        services(&pool, "alice").await,
        of(&[Service::Files, Service::Webdav, Service::S3])
    );

    // A product the configuration no longer declares grants nothing.
    let without = registry("");
    service_grants::refresh_all(&pool, &without, NOW + 2)
        .await
        .unwrap();
    assert_eq!(services(&pool, "alice").await, Services::NONE);
    assert_eq!(services(&pool, "bob").await, Services::NONE);
}

#[test]
fn the_service_membership_template_is_valid() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../templates/service-membership/gono-cloud.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let products = format!(
        "[products.{}",
        text.split_once("\n[products.")
            .unwrap()
            .1
            .split("\n[pages]")
            .next()
            .unwrap()
    );
    let registry = Products::from_toml(&products).unwrap();
    let product = registry.find("my-plus").unwrap();
    let granted: Vec<Services> = ["member", "plus"]
        .into_iter()
        .map(|tier| service_grants::granted_by(product, tier))
        .collect();
    assert_eq!(
        granted,
        [
            of(&[Service::Files, Service::Webdav]),
            of(&[Service::Files, Service::Webdav, Service::S3, Service::Relay]),
        ]
    );
    assert!(product.sale.is_some());
    assert!(product.plan("trial").unwrap().trial);
}
