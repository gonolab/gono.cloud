//! What outlives an account against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): its audit records for 180 days, its orders anonymized for
//! `[billing] retention_years`; and who may ask for their own deletion.

use gono_server_core::{
    Error, Username,
    audit::{self, Actor, Record},
    db::{self, Pool},
    orders::{self, Fulfilment, Kind, NewOrder, Status},
    products::{self, Products},
    refunds::{self, Effect, NewRefund},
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
        kind: Kind::Plan,
        plan: "year",
        quantity: 1,
        currency: "CNY",
        coupon: None,
        channel: "wechat_pay",
    }
}

/// The test products with `example-app` on sale.
fn registry() -> Products {
    Products::from_toml(&format!(
        "{}\n[products.example-app.sale.prices.CNY]\nyear = \"99\"\n",
        products::TESTING
    ))
    .unwrap()
}

#[tokio::test]
async fn deleted_accounts_keep_their_audit_records_and_anonymized_orders() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    audit::record(
        &pool,
        &Record::new(alice, "password.set", Actor::User),
        NOW - 10,
    )
    .await
    .unwrap();
    let paid = orders::create(&pool, &registry, &order(alice), NOW - 5)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        orders::fulfil(&pool, &registry, paid.id, "4200001", None, NOW)
            .await
            .unwrap(),
        Fulfilment::Paid { .. }
    ));
    let refund = refunds::refund(
        &pool,
        &registry,
        &NewRefund {
            order_id: paid.id,
            amount: 100,
            effect: Effect::Keep,
            reason: "goodwill",
            actor: Actor::Admin,
            origin: refunds::Origin::Admin,
            admin: None,
            channel_ref: None,
            client_ip: None,
        },
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    let kept = orders::create(&pool, &registry, &order(bob), NOW - 5)
        .await
        .unwrap()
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
    assert_eq!(
        kinds,
        [
            "account.deleted",
            "order.refunded",
            "entitlement.granted",
            "order.paid",
            "password.set"
        ]
    );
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

    // The order and its refund stay, anonymized alike: amounts, times and the channel's id
    // kept, the account replaced by a random negative number.
    assert!(orders::of_user(&pool, alice).await.unwrap().is_empty());
    let order = orders::get(&pool, paid.id).await.unwrap().unwrap();
    assert!(order.user_id < 0);
    assert_eq!(order.status, Status::Paid);
    assert_eq!(order.channel_ref.as_deref(), Some("4200001"));
    assert_eq!((order.amount, order.updated_at), (9900, NOW));
    let refunds = refunds::of_order(&pool, paid.id).await.unwrap();
    assert_eq!(refunds.len(), 1);
    assert_eq!(refunds[0].user_id, order.user_id);
    assert_eq!((refunds[0].id, refunds[0].amount), (refund.id, 100));

    // They go `retention_years` after their last change; a live account's stay.
    let years = 10;
    let end = NOW + i64::from(years) * orders::YEAR_SECS;
    assert_eq!(orders::purge(&pool, years, end - 1).await.unwrap(), 0);
    assert_eq!(orders::purge(&pool, years, end).await.unwrap(), 1);
    assert_eq!(orders::get(&pool, paid.id).await.unwrap(), None);
    assert!(refunds::of_order(&pool, paid.id).await.unwrap().is_empty());
    assert_eq!(orders::purge(&pool, years, end * 2).await.unwrap(), 0);
    assert_eq!(orders::get(&pool, kept.id).await.unwrap(), Some(kept));
}

#[tokio::test]
async fn orders_move_from_pending_to_paid_closed_or_refunded() {
    let (_dir, pool) = fixture().await;
    let registry = registry();
    let alice = user(&pool, "alice").await;
    let placed = orders::create(&pool, &registry, &order(alice), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(placed.status, Status::Pending);
    assert_eq!(
        orders::get(&pool, placed.id).await.unwrap().as_ref(),
        Some(&placed)
    );
    let refund = |order_id, effect| NewRefund {
        order_id,
        amount: 9900,
        effect,
        reason: "",
        actor: Actor::Admin,
        origin: refunds::Origin::Admin,
        admin: None,
        channel_ref: None,
        client_ip: None,
    };

    // Pending moves to paid or closed only; paid to refunded only; a report twice is no-op.
    assert_eq!(
        refunds::refund(&pool, &registry, &refund(placed.id, Effect::Full), NOW + 1)
            .await
            .unwrap(),
        Err(refunds::Refusal::NotPaid)
    );
    assert!(matches!(
        orders::fulfil(&pool, &registry, placed.id, "T-1", None, NOW + 2)
            .await
            .unwrap(),
        Fulfilment::Paid { .. }
    ));
    assert_eq!(
        orders::fulfil(&pool, &registry, placed.id, "T-1", None, NOW + 3)
            .await
            .unwrap(),
        Fulfilment::NotPending(Status::Paid)
    );
    assert!(!orders::close(&pool, placed.id, NOW + 3).await.unwrap());
    refunds::refund(&pool, &registry, &refund(placed.id, Effect::Full), NOW + 4)
        .await
        .unwrap()
        .unwrap();
    let refunded = orders::get(&pool, placed.id).await.unwrap().unwrap();
    assert_eq!(refunded.status, Status::Refunded);
    assert_eq!(refunded.channel_ref.as_deref(), Some("T-1"), "kept");
    assert_eq!((refunded.created_at, refunded.updated_at), (NOW, NOW + 4));
    assert_eq!(
        refunds::refund(&pool, &registry, &refund(placed.id, Effect::Full), NOW + 5)
            .await
            .unwrap(),
        Err(refunds::Refusal::NotPaid)
    );

    let unpaid = orders::create(&pool, &registry, &order(alice), NOW + 5)
        .await
        .unwrap()
        .unwrap();
    assert!(orders::close(&pool, unpaid.id, NOW + 6).await.unwrap());
    assert!(!orders::close(&pool, 999, NOW).await.unwrap());
    let ids: Vec<i64> = orders::of_user(&pool, alice)
        .await
        .unwrap()
        .into_iter()
        .map(|order| order.id)
        .collect();
    assert_eq!(ids, [unpaid.id, placed.id], "newest first");

    // A channel's transaction id belongs to one order.
    let other = orders::create(&pool, &registry, &order(alice), NOW + 7)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        orders::fulfil(&pool, &registry, other.id, "T-1", None, NOW + 8).await,
        Err(Error::Database(_))
    ));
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
