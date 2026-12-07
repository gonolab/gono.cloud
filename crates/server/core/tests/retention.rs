//! What outlives an account against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): its audit records for 180 days, its orders for three years; and who
//! may ask for their own deletion.

use gono_server_core::{
    Error, Username,
    audit::{self, Actor, Record},
    db::{self, Pool},
    orders::{self, NewOrder, Status},
    products,
    users::{self, NewUser},
};

/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    (dir, pool)
}

/// An account with a web login password, made by an admin.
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

fn order(user_id: i64) -> NewOrder<'static> {
    NewOrder {
        user_id,
        product: "example-app",
        plan: "year",
        channel: "wechat_pay",
        amount: 9_900,
        currency: "CNY",
        offer: false,
    }
}

#[tokio::test]
async fn deleted_accounts_keep_their_audit_records_and_orders() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    audit::record(
        &pool,
        &Record::new(alice, "password.set", Actor::User),
        NOW - 10,
    )
    .await
    .unwrap();
    let paid = orders::create(&pool, &products::testing(), &order(alice), NOW - 5)
        .await
        .unwrap();
    assert!(
        orders::settle(&pool, paid.id, Status::Paid, Some("4200001"), NOW)
            .await
            .unwrap()
    );
    let kept = orders::create(&pool, &products::testing(), &order(bob), NOW - 5)
        .await
        .unwrap();

    let deleted = users::delete(
        &pool,
        &Username::new("alice").unwrap(),
        Actor::Admin,
        Some("192.0.2.7".parse().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(deleted.id, alice);

    // The records stay, with the account's id; the last one names it.
    let records = audit::list(&pool, Some(alice), None, 10).await.unwrap();
    let kinds: Vec<&str> = records.iter().map(|entry| entry.kind.as_str()).collect();
    assert_eq!(kinds, ["account.deleted", "password.set"]);
    let details: serde_json::Value = serde_json::from_str(&records[0].details).unwrap();
    assert_eq!(
        details,
        serde_json::json!({ "username": "alice", "via": "admin" })
    );
    assert_eq!(records[0].actor, "admin");
    assert_eq!(records[0].client_ip.as_deref(), Some("192.0.2.7"));
    // Until the audit retention ends, deleted account or not.
    assert_eq!(
        audit::purge(&pool, NOW - audit::RETENTION_SECS)
            .await
            .unwrap(),
        0
    );

    // The orders stay three years after their last change, then go; a live account's stay.
    let left = orders::of_user(&pool, alice).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].status, Status::Paid);
    assert_eq!(left[0].channel_ref.as_deref(), Some("4200001"));
    assert_eq!(
        orders::purge(&pool, NOW + orders::RETENTION_SECS - 1)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        orders::purge(&pool, NOW + orders::RETENTION_SECS)
            .await
            .unwrap(),
        1
    );
    assert!(orders::of_user(&pool, alice).await.unwrap().is_empty());
    assert_eq!(
        orders::purge(&pool, NOW + 10 * orders::RETENTION_SECS)
            .await
            .unwrap(),
        0
    );
    assert_eq!(orders::get(&pool, kept.id).await.unwrap(), Some(kept));
}

#[tokio::test]
async fn orders_move_from_pending_to_paid_closed_or_refunded() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    let placed = orders::create(&pool, &products::testing(), &order(alice), NOW)
        .await
        .unwrap();
    assert_eq!(placed.status, Status::Pending);
    assert_eq!(
        orders::get(&pool, placed.id).await.unwrap().as_ref(),
        Some(&placed)
    );

    // Pending moves to paid or closed only; paid to refunded only; a report twice is no-op.
    assert!(
        !orders::settle(&pool, placed.id, Status::Refunded, None, NOW + 1)
            .await
            .unwrap()
    );
    assert!(
        !orders::settle(&pool, placed.id, Status::Pending, None, NOW + 1)
            .await
            .unwrap()
    );
    assert!(
        orders::settle(&pool, placed.id, Status::Paid, Some("T-1"), NOW + 2)
            .await
            .unwrap()
    );
    assert!(
        !orders::settle(&pool, placed.id, Status::Paid, Some("T-1"), NOW + 3)
            .await
            .unwrap()
    );
    assert!(
        !orders::settle(&pool, placed.id, Status::Closed, None, NOW + 3)
            .await
            .unwrap()
    );
    assert!(
        orders::settle(&pool, placed.id, Status::Refunded, None, NOW + 4)
            .await
            .unwrap()
    );
    let refunded = orders::get(&pool, placed.id).await.unwrap().unwrap();
    assert_eq!(refunded.status, Status::Refunded);
    assert_eq!(refunded.channel_ref.as_deref(), Some("T-1"), "kept");
    assert_eq!((refunded.created_at, refunded.updated_at), (NOW, NOW + 4));

    let unpaid = orders::create(&pool, &products::testing(), &order(alice), NOW + 5)
        .await
        .unwrap();
    assert!(
        orders::settle(&pool, unpaid.id, Status::Closed, None, NOW + 6)
            .await
            .unwrap()
    );
    assert!(
        !orders::settle(&pool, 999, Status::Paid, None, NOW)
            .await
            .unwrap()
    );
    let ids: Vec<i64> = orders::of_user(&pool, alice)
        .await
        .unwrap()
        .into_iter()
        .map(|order| order.id)
        .collect();
    assert_eq!(ids, [unpaid.id, placed.id], "newest first");

    // A channel's transaction id belongs to one order.
    let other = orders::create(&pool, &products::testing(), &order(alice), NOW + 7)
        .await
        .unwrap();
    assert!(matches!(
        orders::settle(&pool, other.id, Status::Paid, Some("T-1"), NOW + 8).await,
        Err(Error::Database(_))
    ));
}

#[tokio::test]
async fn malformed_orders_are_refused() {
    let (_dir, pool) = fixture().await;
    let alice = user(&pool, "alice").await;
    for new in [
        NewOrder {
            product: "no-such-product",
            ..order(alice)
        },
        NewOrder {
            channel: "",
            ..order(alice)
        },
        NewOrder {
            channel: "WeChat Pay",
            ..order(alice)
        },
        NewOrder {
            amount: -1,
            ..order(alice)
        },
        NewOrder {
            currency: "cny",
            ..order(alice)
        },
        NewOrder {
            currency: "CNYX",
            ..order(alice)
        },
    ] {
        assert!(
            matches!(
                orders::create(&pool, &products::testing(), &new, NOW).await,
                Err(Error::InvalidOrder(_))
            ),
            "{new:?}"
        );
    }
    let placed = orders::create(&pool, &products::testing(), &order(alice), NOW)
        .await
        .unwrap();
    assert!(matches!(
        orders::settle(&pool, placed.id, Status::Paid, Some(""), NOW).await,
        Err(Error::InvalidOrder(_))
    ));
    assert!(matches!(
        orders::settle(&pool, placed.id, Status::Paid, Some(&"x".repeat(129)), NOW).await,
        Err(Error::InvalidOrder(_))
    ));
    assert!(orders::of_user(&pool, alice).await.unwrap().len() == 1);
}

#[tokio::test]
async fn sign_ups_with_a_password_may_delete_themselves() {
    let (_dir, pool) = fixture().await;
    // Made by an admin, with a password: an administrator deletes it.
    let alice = user(&pool, "alice").await;
    // Made by a sign-up, with a password set later.
    let gina = user(&pool, "gina").await;
    sqlx::query("UPDATE users SET created_via = 'google' WHERE id = ?")
        .bind(gina)
        .execute(&pool)
        .await
        .unwrap();
    // A sign-up that became an admin.
    let root = user(&pool, "root").await;
    sqlx::query("UPDATE users SET created_via = 'github', is_admin = 1 WHERE id = ?")
        .bind(root)
        .execute(&pool)
        .await
        .unwrap();

    for (id, deletable) in [(alice, false), (gina, true), (root, false)] {
        assert_eq!(
            users::may_delete_itself(&pool, id).await.unwrap(),
            deletable,
            "{id}"
        );
        assert_eq!(
            users::request_deletion(&pool, id, Actor::User, None, NOW)
                .await
                .unwrap()
                .is_some(),
            deletable,
            "{id}"
        );
    }
    let gina = users::by_id(&pool, gina).await.unwrap().unwrap();
    assert!(!gina.enabled);
    assert_eq!(gina.deleting_at, Some(NOW + users::DELETION_DELAY_SECS));
    assert!(!users::may_delete_itself(&pool, 999).await.unwrap());
}
