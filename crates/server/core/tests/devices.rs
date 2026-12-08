//! The device directory against a real SQLite database: registration through a device flow,
//! revocation, signing out, the event log and relay admission.

use gono_server_core::{
    Username, app_passwords, audit,
    db::{self, Pool},
    devices::{self, EndpointId, NewDevice, Registration, RevokedBy, Settings},
    login_flows::{self, DevicePoll},
    products, two_factor,
    users::{self, NewUser},
    wechat::{self, Message},
};
use secrecy::ExposeSecret as _;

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

/// Two-step verification as part 2c will store it; the secret does not matter here.
async fn enroll(pool: &Pool, user_id: i64) {
    sqlx::query("INSERT INTO two_factor (user_id, secret, enabled_at) VALUES (?, x'00', 0)")
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
}

fn key(seed: u8) -> EndpointId {
    EndpointId([seed; 32])
}

fn new_device(seed: u8, name: &str) -> NewDevice {
    NewDevice {
        endpoint_id: key(seed),
        product: "example-remote".to_owned(),
        platform: "windows".to_owned(),
        name: name.to_owned(),
        version: "1.0.0".to_owned(),
    }
}

/// Runs a device flow for `device` to completion as `user_id`.
async fn register(pool: &Pool, user_id: i64, device: &NewDevice, now: i64) -> Registration {
    let (flow, challenge) = login_flows::create_device(pool, device, now)
        .await
        .unwrap()
        .unwrap();
    let poll = flow.poll_token.expose_secret();
    assert_eq!(
        login_flows::device_poll(pool, poll, now).await.unwrap(),
        DevicePoll::Pending
    );
    let found = login_flows::find(pool, flow.login_token.expose_secret(), now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.device.as_ref().unwrap().endpoint_id,
        device.endpoint_id
    );
    assert!(
        login_flows::grant(
            pool,
            found.id,
            user_id,
            Some("192.0.2.1".parse().unwrap()),
            now
        )
        .await
        .unwrap()
    );
    assert_eq!(
        login_flows::device_poll(pool, poll, now).await.unwrap(),
        DevicePoll::Granted {
            endpoint_id: device.endpoint_id,
            challenge
        }
    );
    // A Nextcloud poll never consumes a device flow.
    assert!(
        login_flows::complete(pool, poll, now)
            .await
            .unwrap()
            .is_none()
    );
    let (_, registration) = login_flows::complete_device(pool, &products::testing(), poll, now)
        .await
        .unwrap()
        .done()
        .unwrap();
    assert_eq!(
        login_flows::device_poll(pool, poll, now).await.unwrap(),
        DevicePoll::Gone,
        "used once"
    );
    registration
}

/// The accounts of a `remote_access_accounts` answer, all with every service (relay included).
fn account_ids(accounts: Vec<(i64, bool)>) -> Vec<i64> {
    assert!(accounts.iter().all(|(_, relay)| *relay));
    accounts.into_iter().map(|(id, _)| id).collect()
}

/// The keys of an `admissible` answer, all of accounts with every service (relay included).
fn admitted_keys(admitted: Vec<(EndpointId, bool, i64)>) -> Vec<EndpointId> {
    assert!(admitted.iter().all(|(_, relay, _)| *relay));
    admitted.into_iter().map(|(key, _, _)| key).collect()
}

#[tokio::test]
async fn a_device_flow_registers_the_device_with_an_app_password_without_files() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let Registration::Registered {
        device,
        app_password,
        new: true,
    } = register(&pool, alice, &new_device(1, "Home PC"), 100).await
    else {
        panic!("expected a new registration");
    };
    assert_eq!(device.name, "Home PC");
    assert_eq!(
        device.pairing_open_until,
        Some(100 + devices::PAIRING_WINDOW_SECS)
    );
    assert!(device.pairing_open(100));

    let authenticated = app_passwords::authenticate(&pool, "alice", &app_password, 100)
        .await
        .unwrap()
        .unwrap();
    assert!(authenticated.scopes.is_empty(), "no file access");
    assert_eq!(
        devices::find_by_app_password(&pool, authenticated.app_password_id)
            .await
            .unwrap()
            .unwrap()
            .id,
        device.id
    );
    // The credential is the device's, not an app password of the account.
    assert!(app_passwords::list(&pool, alice).await.unwrap().is_empty());
    assert!(
        !app_passwords::delete(&pool, alice, authenticated.app_password_id)
            .await
            .unwrap()
    );

    let (events, truncated) = devices::events_since(&pool, alice, "example-remote", 0, 100)
        .await
        .unwrap();
    assert!(!truncated);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "device.added");
    let audit = audit::list(&pool, Some(alice), None, 10).await.unwrap();
    assert_eq!(audit[0].kind, "device.registered");
    assert_eq!(audit[0].client_ip.as_deref(), Some("192.0.2.1"));
}

#[tokio::test]
async fn registering_again_replaces_the_credential_and_keys_stay_with_their_account() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let Registration::Registered {
        device: first,
        app_password: old,
        ..
    } = register(&pool, alice, &new_device(1, "Home PC"), 100).await
    else {
        panic!()
    };
    let Registration::Registered {
        device: again,
        app_password: new,
        new: false,
    } = register(&pool, alice, &new_device(1, "Study PC"), 200).await
    else {
        panic!("expected a registration of the same entry")
    };
    assert_eq!(again.id, first.id);
    assert_eq!(again.name, "Study PC");
    assert!(
        app_passwords::authenticate(&pool, "alice", &old, 200)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        app_passwords::authenticate(&pool, "alice", &new, 200)
            .await
            .unwrap()
            .is_some()
    );
    let (events, _) = devices::events_since(&pool, alice, "example-remote", 0, 100)
        .await
        .unwrap();
    assert_eq!(events.len(), 1, "no second device.added");

    assert!(matches!(
        register(&pool, bob, &new_device(1, "Bob's"), 300).await,
        Registration::Taken
    ));
}

#[tokio::test]
async fn revocation_is_final_and_keeps_a_tombstone() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let Registration::Registered {
        device,
        app_password,
        ..
    } = register(&pool, alice, &new_device(1, "Laptop"), 100).await
    else {
        panic!()
    };
    let revoked = devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(1), key(9)],
        RevokedBy::AccountPage,
        None,
        150,
    )
    .await
    .unwrap();
    assert_eq!(revoked.len(), 1, "unknown keys are skipped");
    assert_eq!(revoked[0].revoked_at, Some(150));
    assert_eq!(revoked[0].app_password_id, None);
    assert!(
        app_passwords::authenticate(&pool, "alice", &app_password, 150)
            .await
            .unwrap()
            .is_none()
    );
    // Revoking again changes nothing.
    assert!(
        devices::revoke(
            &pool,
            &products::testing(),
            alice,
            &[key(1)],
            RevokedBy::Cli,
            None,
            160
        )
        .await
        .unwrap()
        .is_empty()
    );
    let listed = devices::list(&pool, alice).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].is_revoked());
    assert!(matches!(
        register(&pool, alice, &new_device(1, "Laptop"), 200).await,
        Registration::Revoked
    ));
    let (events, _) = devices::events_since(&pool, alice, "example-remote", 0, 100)
        .await
        .unwrap();
    assert_eq!(
        events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        ["device.added", "device.revoked"]
    );
    assert!(events[1].body.contains("\"by\":\"account_page\""));
    assert_eq!(
        devices::get(&pool, device.id)
            .await
            .unwrap()
            .unwrap()
            .revoked_at,
        Some(150)
    );
}

#[tokio::test]
async fn signing_out_keeps_the_key_bound_to_the_account() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let Registration::Registered { device, .. } =
        register(&pool, alice, &new_device(1, "Phone"), 100).await
    else {
        panic!()
    };
    let left = devices::leave(&pool, device.id, audit::Actor::Device, 110)
        .await
        .unwrap()
        .unwrap();
    assert!(left.is_signed_out() && !left.is_active());
    assert!(
        devices::leave(&pool, device.id, audit::Actor::Device, 111)
            .await
            .unwrap()
            .is_none(),
        "signed out already"
    );
    // The entry stays: not counted, and not another account's to take.
    assert_eq!(devices::list(&pool, alice).await.unwrap().len(), 1);
    assert_eq!(
        devices::count_active(&pool, &products::testing(), alice, "example-remote")
            .await
            .unwrap(),
        0
    );
    assert!(matches!(
        register(&pool, bob, &new_device(1, "Not Bob's"), 115).await,
        Registration::Taken
    ));
    // It comes back into its own account, as a new directory entry for the other devices.
    let Registration::Registered { device, new, .. } =
        register(&pool, alice, &new_device(1, "Phone"), 120).await
    else {
        panic!()
    };
    assert!(new && device.is_active() && device.left_at.is_none());
    assert_eq!(
        devices::count_active(&pool, &products::testing(), alice, "example-remote")
            .await
            .unwrap(),
        1
    );
    let (events, _) = devices::events_since(&pool, alice, "example-remote", 0, 10)
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "device.added")
            .count(),
        2
    );
}

#[tokio::test]
async fn a_signed_out_device_can_be_revoked() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let Registration::Registered { device, .. } =
        register(&pool, alice, &new_device(1, "Phone"), 100).await
    else {
        panic!()
    };
    devices::leave(&pool, device.id, audit::Actor::Device, 110)
        .await
        .unwrap();
    let revoked = devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[device.endpoint_id],
        RevokedBy::AccountPage,
        None,
        120,
    )
    .await
    .unwrap();
    assert_eq!(revoked.len(), 1);
    assert!(revoked[0].is_revoked() && !revoked[0].is_signed_out());
    assert!(matches!(
        register(&pool, alice, &new_device(1, "Phone"), 130).await,
        Registration::Revoked
    ));
}

#[tokio::test]
async fn a_welcome_over_the_event_limit_gets_the_newest_events() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    for seed in 1..=5 {
        register(&pool, alice, &new_device(seed, "x"), 100).await;
    }
    let (all, truncated) = devices::events_since(&pool, alice, "example-remote", 0, 10)
        .await
        .unwrap();
    assert!(!truncated);
    let (newest, truncated) = devices::events_since(&pool, alice, "example-remote", 0, 3)
        .await
        .unwrap();
    assert!(truncated);
    let seqs: Vec<i64> = newest.iter().map(|event| event.seq).collect();
    let expected: Vec<i64> = all[2..].iter().map(|event| event.seq).collect();
    assert_eq!(seqs, expected, "the newest three, oldest first");
}

/// The devices and their events go with the account; the audit records stay for their
/// retention (`audit::RETENTION_SECS`), the last naming the account.
#[tokio::test]
async fn deleting_an_account_removes_its_devices() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    register(&pool, alice, &new_device(1, "Home PC"), 100).await;
    register(&pool, alice, &new_device(2, "Laptop"), 100).await;
    devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(2)],
        RevokedBy::Admin,
        None,
        110,
    )
    .await
    .unwrap();
    users::delete(
        &pool,
        &Username::new("alice").unwrap(),
        audit::Actor::Cli,
        None,
    )
    .await
    .unwrap();
    for table in ["devices", "app_passwords", "device_events"] {
        let remaining: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(remaining, 0, "{table}");
    }
    let kinds: Vec<String> = audit::list(&pool, Some(alice), None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "account.deleted",
            "device.revoked",
            "device.registered",
            "device.registered"
        ]
    );
}

#[tokio::test]
async fn a_revoked_key_stays_revoked_after_its_account_is_deleted() {
    // Review F-18: the tombstone goes with the account, the revoked key does not.
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    register(&pool, alice, &new_device(1, "Laptop"), 100).await;
    devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(1)],
        RevokedBy::Admin,
        None,
        110,
    )
    .await
    .unwrap();
    users::delete(
        &pool,
        &Username::new("alice").unwrap(),
        audit::Actor::Cli,
        None,
    )
    .await
    .unwrap();
    let kept: Vec<(Vec<u8>, i64)> =
        sqlx::query_as("SELECT endpoint_id, revoked_at FROM revoked_keys")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        kept,
        vec![(key(1).0.to_vec(), 110)],
        "keys only, no account data"
    );
    let bob = user(&pool, "bob").await;
    assert!(matches!(
        register(&pool, bob, &new_device(1, "Laptop"), 200).await,
        Registration::Revoked
    ));
    // An unrevoked key of the deleted account is free again.
    assert!(matches!(
        register(&pool, bob, &new_device(2, "Phone"), 200).await,
        Registration::Registered { .. }
    ));
}

#[tokio::test]
async fn the_name_of_a_deleted_account_that_registered_devices_is_retired() {
    // Review F-31: statements name the account by its username.
    let (_dir, pool) = fixture().await;
    let carol = user(&pool, "carol").await;
    register(&pool, carol, &new_device(3, "Laptop"), 100).await;
    users::delete(
        &pool,
        &Username::new("carol").unwrap(),
        audit::Actor::Cli,
        None,
    )
    .await
    .unwrap();
    let again = users::create(
        &pool,
        &NewUser {
            username: &Username::new("carol").unwrap(),
            display_name: "Carol",
            password_hash: "x",
            is_admin: false,
            services: gono_server_core::services::Services::ALL,
        },
        |_| Ok(()),
    )
    .await;
    assert!(
        matches!(again, Err(gono_server_core::Error::UsernameRetired(_))),
        "{again:?}"
    );
    // An account that never registered a device leaves its name free.
    user(&pool, "dave").await;
    users::delete(
        &pool,
        &Username::new("dave").unwrap(),
        audit::Actor::Cli,
        None,
    )
    .await
    .unwrap();
    user(&pool, "dave").await;
}

#[tokio::test]
async fn an_app_password_in_use_by_a_device_cannot_be_deleted_directly() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let Registration::Registered { device, .. } =
        register(&pool, alice, &new_device(1, "Home PC"), 100).await
    else {
        panic!()
    };
    let result = sqlx::query("DELETE FROM app_passwords WHERE id = ?")
        .bind(device.app_password_id)
        .execute(&pool)
        .await;
    assert!(result.is_err(), "the foreign key keeps the credential");
}

#[tokio::test]
async fn an_account_holds_a_limited_number_of_devices() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    for seed in 0..devices::MAX_DEVICES_PER_ACCOUNT {
        let seed = u8::try_from(seed).unwrap();
        register(&pool, alice, &new_device(seed, "d"), 100).await;
    }
    assert!(matches!(
        register(&pool, alice, &new_device(200, "one more"), 100).await,
        Registration::TooMany
    ));
    devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(0)],
        RevokedBy::Cli,
        None,
        110,
    )
    .await
    .unwrap();
    assert!(matches!(
        register(&pool, alice, &new_device(200, "one more"), 120).await,
        Registration::Registered { new: true, .. }
    ));
}

#[tokio::test]
async fn settings_change_the_entry() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let Registration::Registered { device, .. } =
        register(&pool, alice, &new_device(1, "Home PC"), 100).await
    else {
        panic!()
    };
    let updated = devices::update_settings(
        &pool,
        device.id,
        &Settings {
            name: Some(" Study ".to_owned()),
            accept_remote: Some(true),
            services: Some(vec!["example/1".to_owned()]),
            ..Settings::default()
        },
        audit::Actor::Device,
        110,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(updated.name, "Study");
    assert!(updated.accept_remote && !updated.unattended);
    assert_eq!(updated.services, ["example/1"]);
    assert!(
        devices::update_settings(
            &pool,
            device.id,
            &Settings {
                name: Some(String::new()),
                ..Settings::default()
            },
            audit::Actor::Device,
            120,
        )
        .await
        .is_err()
    );
    let kinds: Vec<String> = audit::list(&pool, Some(alice), None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.kind)
        .collect();
    assert_eq!(
        kinds,
        ["device.settings", "device.renamed", "device.registered"]
    );
}

#[tokio::test]
async fn the_relay_admits_active_devices_of_accounts_with_two_step_verification() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    register(&pool, alice, &new_device(1, "a1"), 100).await;
    register(&pool, alice, &new_device(2, "a2"), 100).await;
    register(&pool, bob, &new_device(3, "b1"), 100).await;
    assert!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        )
        .is_empty()
    );
    assert!(!devices::remote_access(&pool, alice, true).await.unwrap());

    enroll(&pool, alice).await;
    assert!(two_factor::is_enrolled(&pool, alice).await.unwrap());
    assert!(devices::remote_access(&pool, alice, true).await.unwrap());
    let mut admitted = admitted_keys(
        devices::admissible(&pool, &products::testing(), true)
            .await
            .unwrap(),
    );
    admitted.sort();
    assert_eq!(admitted, [key(1), key(2)]);

    devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(2)],
        RevokedBy::Cli,
        None,
        110,
    )
    .await
    .unwrap();
    assert_eq!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        ),
        [key(1)]
    );
    // A signed-out device is not admitted either.
    let a1 = devices::find(&pool, key(1)).await.unwrap().unwrap();
    devices::leave(&pool, a1.id, audit::Actor::Device, 115)
        .await
        .unwrap();
    assert!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        )
        .is_empty()
    );
    register(&pool, alice, &new_device(1, "a1"), 116).await;
    assert_eq!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        ),
        [key(1)]
    );
    users::set_enabled(&pool, &Username::new("alice").unwrap(), false)
        .await
        .unwrap();
    assert!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        )
        .is_empty()
    );
    assert!(!devices::remote_access(&pool, alice, true).await.unwrap());
}

#[tokio::test]
async fn remote_access_needs_no_two_step_verification_unless_required() {
    // `connect.require_two_factor = false`, the development default (plan R10).
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    register(&pool, alice, &new_device(1, "a1"), 100).await;
    register(&pool, bob, &new_device(2, "b1"), 100).await;
    enroll(&pool, bob).await;

    assert!(devices::remote_access(&pool, alice, false).await.unwrap());
    assert!(devices::remote_access(&pool, bob, false).await.unwrap());
    let mut admitted = admitted_keys(
        devices::admissible(&pool, &products::testing(), false)
            .await
            .unwrap(),
    );
    admitted.sort();
    assert_eq!(admitted, [key(1), key(2)]);
    let mut accounts = account_ids(devices::remote_access_accounts(&pool, false).await.unwrap());
    accounts.sort_unstable();
    assert_eq!(accounts, [alice, bob]);

    // Required, only bob's account qualifies: the behaviour before the setting.
    assert!(!devices::remote_access(&pool, alice, true).await.unwrap());
    assert_eq!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        ),
        [key(2)]
    );
    assert_eq!(
        account_ids(devices::remote_access_accounts(&pool, true).await.unwrap()),
        [bob]
    );

    // Disabled accounts and signed-out devices stay out either way.
    let a1 = devices::find(&pool, key(1)).await.unwrap().unwrap();
    devices::leave(&pool, a1.id, audit::Actor::Device, 105)
        .await
        .unwrap();
    assert_eq!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), false)
                .await
                .unwrap()
        ),
        [key(2)]
    );
    users::set_enabled(&pool, &Username::new("bob").unwrap(), false)
        .await
        .unwrap();
    assert!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), false)
                .await
                .unwrap()
        )
        .is_empty()
    );
    assert!(!devices::remote_access(&pool, bob, false).await.unwrap());
    assert_eq!(
        account_ids(devices::remote_access_accounts(&pool, false).await.unwrap()),
        [alice]
    );
}

#[tokio::test]
async fn approvals_and_applied_revocations_are_recorded() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let mut ids = Vec::new();
    for seed in 1..=3 {
        let Registration::Registered { device, .. } =
            register(&pool, alice, &new_device(seed, "d"), 100).await
        else {
            panic!()
        };
        ids.push(device.id);
    }
    let Registration::Registered { device: bobs, .. } =
        register(&pool, bob, &new_device(9, "b"), 100).await
    else {
        panic!()
    };
    let seq = devices::record_approval(
        &pool,
        alice,
        ids[0],
        ids[1],
        &serde_json::json!({ "request_id": "r" }),
        120,
    )
    .await
    .unwrap();
    assert!(seq > 0);
    let introduced = devices::introduced_by(&pool, ids[0]).await.unwrap();
    assert_eq!(
        introduced.iter().map(|d| d.id).collect::<Vec<_>>(),
        [ids[1]]
    );

    devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(1)],
        RevokedBy::AccountPage,
        None,
        130,
    )
    .await
    .unwrap();
    // Only revoked devices of the same account count, and each only once.
    let recorded = devices::record_applied(&pool, ids[2], &[key(1), key(2), key(9)], 140)
        .await
        .unwrap();
    assert_eq!(recorded, [key(1)]);
    assert!(
        devices::record_applied(&pool, ids[2], &[key(1)], 150)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        devices::record_applied(&pool, bobs.id, &[key(1)], 150)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        devices::applied(&pool, alice).await.unwrap(),
        [(ids[0], ids[2])]
    );
}

#[tokio::test]
async fn the_event_log_tells_a_device_when_it_fell_behind() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    register(&pool, alice, &new_device(1, "a"), 100).await;
    register(&pool, alice, &new_device(2, "b"), 200).await;
    let (events, truncated) = devices::events_since(&pool, alice, "example-remote", 0, 100)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert!(!truncated);
    let first = events[0].seq;

    let (after, truncated) = devices::events_since(&pool, alice, "example-remote", first, 100)
        .await
        .unwrap();
    assert_eq!(after.len(), 1);
    assert!(!truncated);
    let (limited, truncated) = devices::events_since(&pool, alice, "example-remote", 0, 1)
        .await
        .unwrap();
    assert_eq!(limited.len(), 1);
    assert!(truncated, "more than the limit");

    assert_eq!(devices::purge_events(&pool, 150).await.unwrap(), 1);
    let (after, truncated) = devices::events_since(&pool, alice, "example-remote", first, 100)
        .await
        .unwrap();
    assert_eq!(after.len(), 1);
    assert!(truncated, "the event the device saw last was purged");
    assert!(devices::last_seq(&pool).await.unwrap() > first);
    assert_eq!(
        devices::events_after(&pool, first, 10).await.unwrap().len(),
        1
    );
}

/// Binds the mini program's WeChat `openid` to `user_id` directly and returns the identity's id.
async fn wechat_identity(pool: &Pool, user_id: i64, openid: &str) -> i64 {
    let mut tx = db::begin_immediate(pool).await.unwrap();
    let id = db::next_id(&mut tx, "external_identities").await.unwrap();
    sqlx::query(
        "INSERT INTO external_identities (id, user_id, provider, realm, subject, label, \
         created_at, last_seen_at) VALUES (?, ?, 'wechat', 'wxd930ea5d5a258f4f', ?, '', 0, 0)",
    )
    .bind(id)
    .bind(user_id)
    .bind(openid)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

/// The queued mini program messages as `(message, body)`, oldest first.
async fn queued(pool: &Pool) -> Vec<(Message, serde_json::Value)> {
    wechat::queued(pool, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|queued| (queued.message, serde_json::from_str(&queued.body).unwrap()))
        .collect()
}

#[tokio::test]
async fn devices_added_and_revoked_queue_the_mini_programs_messages() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let identity = wechat_identity(&pool, alice, "oAlice").await;
    wechat_identity(&pool, bob, "oBob").await;

    // Without a subscription a registration queues nothing.
    let Registration::Registered { device: phone, .. } =
        register(&pool, alice, &new_device(1, "Phone"), 100).await
    else {
        panic!()
    };
    assert!(queued(&pool).await.is_empty());

    wechat::subscribe(
        &pool,
        identity,
        &[(Message::DeviceAdded, "tA"), (Message::DeviceRevoked, "tR")],
        100,
    )
    .await
    .unwrap();
    wechat::subscribe(&pool, identity, &[(Message::DeviceAdded, "tA")], 100)
        .await
        .unwrap();
    // A new device.
    register(&pool, alice, &new_device(2, "Home PC"), 110).await;
    // Registering again with the same key adds nothing.
    register(&pool, alice, &new_device(2, "Home PC"), 111).await;
    // Bob's WeChat subscribed to nothing.
    register(&pool, bob, &new_device(9, "Bob's PC"), 112).await;
    // A device that signed out and registers again is added again: that takes the last send.
    devices::leave(&pool, phone.id, audit::Actor::Device, 120)
        .await
        .unwrap()
        .unwrap();
    register(&pool, alice, &new_device(1, "Phone"), 130).await;
    register(&pool, alice, &new_device(3, "Laptop"), 140).await;
    let added = queued(&pool).await;
    assert_eq!(added.len(), 2, "{added:?}");
    assert_eq!(
        added[0],
        (
            Message::DeviceAdded,
            serde_json::json!({
                "endpoint_id": key(2).to_hex(),
                "name": "Home PC",
                "product": "example-remote",
                "platform": "windows",
                "at": 110,
            })
        )
    );
    assert_eq!(added[1].1["name"], "Phone");
    assert_eq!(added[1].1["at"], 130);

    // Devices revoked together are one message.
    let revoked = devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(2), key(3), key(9)],
        RevokedBy::Admin,
        None,
        150,
    )
    .await
    .unwrap();
    assert_eq!(revoked.len(), 2);
    // Nothing revoked, nothing said.
    devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(2)],
        RevokedBy::Cli,
        None,
        160,
    )
    .await
    .unwrap();
    let all = queued(&pool).await;
    assert_eq!(all.len(), 3, "{all:?}");
    assert_eq!(
        all[2],
        (
            Message::DeviceRevoked,
            serde_json::json!({
                "devices": [
                    { "endpoint_id": key(2).to_hex(), "name": "Home PC" },
                    { "endpoint_id": key(3).to_hex(), "name": "Laptop" },
                ],
                "by": "admin",
                "at": 150,
            })
        )
    );
    // Every send was taken.
    assert!(
        wechat::subscriptions(&pool, identity)
            .await
            .unwrap()
            .is_empty()
    );
}

fn device_of(seed: u8, name: &str, product: &str) -> NewDevice {
    NewDevice {
        product: product.to_owned(),
        ..new_device(seed, name)
    }
}

/// The kinds and products of the events `user_id`'s devices of `product` get from the start.
async fn events_of(pool: &Pool, user_id: i64, product: &str) -> Vec<(String, Option<String>)> {
    let (events, _) = devices::events_since(pool, user_id, product, 0, 100)
        .await
        .unwrap();
    events
        .into_iter()
        .map(|event| (event.kind, event.product))
        .collect()
}

#[tokio::test]
async fn each_licence_only_product_has_a_cap_of_its_own() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    assert_eq!(
        devices::device_cap(&products::testing(), "example-app"),
        devices::MAX_LICENCE_DEVICES_PER_PRODUCT
    );
    assert_eq!(
        devices::device_cap(&products::testing(), "example-remote"),
        devices::MAX_DEVICES_PER_ACCOUNT
    );
    // Remote products share the remote cap, products the configuration does not name too.
    for seed in 0..devices::MAX_DEVICES_PER_ACCOUNT {
        let seed = u8::try_from(seed).unwrap();
        let product = if seed % 2 == 0 {
            "example-remote"
        } else {
            "example-unlisted"
        };
        register(&pool, alice, &device_of(seed, "d", product), 100).await;
    }
    assert!(matches!(
        register(
            &pool,
            alice,
            &device_of(200, "one more", "example-unlisted"),
            100
        )
        .await,
        Registration::TooMany
    ));
    // A licence-only product's devices count apart.
    for seed in 0..devices::MAX_LICENCE_DEVICES_PER_PRODUCT {
        let seed = 100 + u8::try_from(seed).unwrap();
        assert!(matches!(
            register(&pool, alice, &device_of(seed, "i", "example-app"), 100).await,
            Registration::Registered { new: true, .. }
        ));
    }
    assert!(matches!(
        register(
            &pool,
            alice,
            &device_of(201, "one more", "example-app"),
            100
        )
        .await,
        Registration::TooMany
    ));
    assert_eq!(
        devices::count_active(&pool, &products::testing(), alice, "example-remote")
            .await
            .unwrap(),
        devices::MAX_DEVICES_PER_ACCOUNT
    );
    assert_eq!(
        devices::count_active(&pool, &products::testing(), alice, "example-app")
            .await
            .unwrap(),
        devices::MAX_LICENCE_DEVICES_PER_PRODUCT
    );
    // A device moving into a full cap is refused, and stays what it was.
    assert!(matches!(
        register(&pool, alice, &device_of(0, "d", "example-app"), 110).await,
        Registration::TooMany
    ));
    assert_eq!(
        devices::find(&pool, key(0)).await.unwrap().unwrap().product,
        "example-remote"
    );
    // Within the remote cap a device moves freely.
    assert!(matches!(
        register(&pool, alice, &device_of(0, "d", "example-unlisted"), 110).await,
        Registration::Registered { new: false, .. }
    ));
}

#[tokio::test]
async fn licence_only_devices_stay_out_of_directories_events_and_the_relay() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    enroll(&pool, alice).await;
    let identity = wechat_identity(&pool, alice, "oAlice").await;
    wechat::subscribe(
        &pool,
        identity,
        &[(Message::DeviceAdded, "tA"), (Message::DeviceRevoked, "tR")],
        100,
    )
    .await
    .unwrap();

    register(&pool, alice, &device_of(1, "App", "example-app"), 100).await;
    assert!(events_of(&pool, alice, "example-app").await.is_empty());
    assert!(events_of(&pool, alice, "example-remote").await.is_empty());
    assert!(queued(&pool).await.is_empty(), "no mini program message");
    assert!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        )
        .is_empty()
    );

    // A remote product's device is heard by that product's devices only.
    register(&pool, alice, &device_of(2, "Remote", "example-remote"), 110).await;
    assert_eq!(
        events_of(&pool, alice, "example-remote").await,
        [("device.added".to_owned(), Some("example-remote".to_owned()))]
    );
    assert!(events_of(&pool, alice, "example-unlisted").await.is_empty());
    assert_eq!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        ),
        [key(2)]
    );
    assert_eq!(queued(&pool).await.len(), 1);

    // Revoked together, only the remote device is an event and in the message.
    let revoked = devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(1), key(2)],
        RevokedBy::Admin,
        None,
        120,
    )
    .await
    .unwrap();
    assert_eq!(revoked.len(), 2);
    let kinds = events_of(&pool, alice, "example-remote").await;
    assert_eq!(kinds.len(), 2);
    assert_eq!(
        kinds[1],
        (
            "device.revoked".to_owned(),
            Some("example-remote".to_owned())
        )
    );
    assert!(events_of(&pool, alice, "example-app").await.is_empty());
    let all = queued(&pool).await;
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(
        all[1].1["devices"],
        serde_json::json!([{ "endpoint_id": key(2).to_hex(), "name": "Remote" }])
    );

    // Revoking licence-only devices alone sends no message, and takes no send.
    wechat::subscribe(&pool, identity, &[(Message::DeviceRevoked, "tR")], 125)
        .await
        .unwrap();
    register(&pool, alice, &device_of(3, "App 2", "example-app"), 130).await;
    devices::revoke(
        &pool,
        &products::testing(),
        alice,
        &[key(3)],
        RevokedBy::Cli,
        None,
        140,
    )
    .await
    .unwrap();
    assert_eq!(queued(&pool).await.len(), 2);
    assert_eq!(
        wechat::subscriptions(&pool, identity).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn a_device_registering_as_another_product_moves_to_its_directory() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    enroll(&pool, alice).await;
    register(&pool, alice, &device_of(1, "PC", "example-app"), 100).await;
    assert!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        )
        .is_empty()
    );

    // Into a remote product: its devices hear of it, and the relay admits it.
    assert!(matches!(
        register(&pool, alice, &device_of(1, "PC", "example-remote"), 110).await,
        Registration::Registered { new: false, .. }
    ));
    assert_eq!(
        events_of(&pool, alice, "example-remote").await,
        [("device.added".to_owned(), Some("example-remote".to_owned()))]
    );
    assert_eq!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        ),
        [key(1)]
    );
    // Registering again as the same product adds nothing.
    register(&pool, alice, &device_of(1, "PC", "example-remote"), 120).await;
    assert_eq!(events_of(&pool, alice, "example-remote").await.len(), 1);

    // Out of it: the relay no longer admits it.
    register(&pool, alice, &device_of(1, "PC", "example-app"), 130).await;
    assert!(
        admitted_keys(
            devices::admissible(&pool, &products::testing(), true)
                .await
                .unwrap()
        )
        .is_empty()
    );
    assert!(events_of(&pool, alice, "example-app").await.is_empty());
}
