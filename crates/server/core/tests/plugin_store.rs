//! The key-value store of plugins against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`): owners kept apart, expiry, the limits, and listing by prefix.

use gono_server_core::{
    db::{self, Pool},
    plugin_store::{self, MAX_KEY_BYTES, MAX_VALUE_BYTES, Refused},
};

const NOW: i64 = 1_796_428_800;

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    (dir, pool)
}

#[tokio::test]
async fn values_are_kept_per_owner() {
    let (_dir, pool) = fixture().await;
    let pay = plugin_store::owner("payment", "example");
    let product = plugin_store::owner("product", "example");
    assert_eq!(pay, "payment:example");

    assert_eq!(
        plugin_store::get(&pool, &pay, "k", NOW).await.unwrap(),
        None
    );
    plugin_store::put(&pool, &pay, "k", b"one", None, NOW)
        .await
        .unwrap()
        .unwrap();
    plugin_store::put(&pool, &product, "k", b"two", None, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        plugin_store::get(&pool, &pay, "k", NOW).await.unwrap(),
        Some(b"one".to_vec())
    );
    assert_eq!(
        plugin_store::get(&pool, &product, "k", NOW).await.unwrap(),
        Some(b"two".to_vec())
    );

    // A put replaces; keys compare byte for byte (no trailing-space or case folding).
    plugin_store::put(&pool, &pay, "k", &[0, 255, 1], None, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        plugin_store::get(&pool, &pay, "k", NOW).await.unwrap(),
        Some(vec![0, 255, 1])
    );
    assert_eq!(
        plugin_store::get(&pool, &pay, "k ", NOW).await.unwrap(),
        None
    );
    assert_eq!(
        plugin_store::get(&pool, &pay, "K", NOW).await.unwrap(),
        None
    );

    assert!(plugin_store::delete(&pool, &pay, "k", NOW).await.unwrap());
    assert!(!plugin_store::delete(&pool, &pay, "k", NOW).await.unwrap());
    assert_eq!(
        plugin_store::get(&pool, &pay, "k", NOW).await.unwrap(),
        None
    );
    assert!(
        plugin_store::get(&pool, &product, "k", NOW)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn expired_keys_read_as_missing_and_are_purged() {
    let (_dir, pool) = fixture().await;
    let owner = plugin_store::owner("payment", "example");
    plugin_store::put(&pool, &owner, "short", b"x", Some(NOW + 10), NOW)
        .await
        .unwrap()
        .unwrap();
    plugin_store::put(&pool, &owner, "long", b"y", None, NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(
        plugin_store::get(&pool, &owner, "short", NOW + 9)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        plugin_store::get(&pool, &owner, "short", NOW + 10)
            .await
            .unwrap(),
        None
    );

    // `add` sets a key only while it is missing, and an expired key is missing.
    assert!(
        !plugin_store::add(&pool, &owner, "short", b"z", None, NOW + 9)
            .await
            .unwrap()
            .unwrap()
    );
    assert!(
        plugin_store::add(&pool, &owner, "short", b"z", None, NOW + 10)
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(
        plugin_store::get(&pool, &owner, "short", NOW + 100)
            .await
            .unwrap(),
        Some(b"z".to_vec())
    );

    plugin_store::put(&pool, &owner, "gone", b"g", Some(NOW + 5), NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !plugin_store::delete(&pool, &owner, "gone", NOW + 5)
            .await
            .unwrap()
    );
    plugin_store::put(&pool, &owner, "gone", b"g", Some(NOW + 5), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        plugin_store::purge_expired(&pool, NOW + 4).await.unwrap(),
        0
    );
    assert_eq!(
        plugin_store::purge_expired(&pool, NOW + 5).await.unwrap(),
        1
    );
    assert_eq!(
        plugin_store::list_keys(&pool, &owner, "", None, 100, 0)
            .await
            .unwrap(),
        ["long", "short"]
    );
}

#[tokio::test]
async fn limits_hold() {
    let (_dir, pool) = fixture().await;
    let owner = plugin_store::owner("payment", "example");
    let long_key = "k".repeat(MAX_KEY_BYTES);
    plugin_store::put(&pool, &owner, &long_key, b"", None, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        plugin_store::put(&pool, &owner, &format!("{long_key}k"), b"", None, NOW)
            .await
            .unwrap(),
        Err(Refused::InvalidKey)
    );
    assert_eq!(
        plugin_store::put(&pool, &owner, "", b"", None, NOW)
            .await
            .unwrap(),
        Err(Refused::InvalidKey)
    );
    let big = vec![7_u8; MAX_VALUE_BYTES];
    plugin_store::put(&pool, &owner, "big", &big, None, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        plugin_store::get(&pool, &owner, "big", NOW).await.unwrap(),
        Some(big)
    );
    assert_eq!(
        plugin_store::put(
            &pool,
            &owner,
            "big",
            &vec![0; MAX_VALUE_BYTES + 1],
            None,
            NOW
        )
        .await
        .unwrap(),
        Err(Refused::TooLarge)
    );
}

#[tokio::test]
async fn a_full_store_refuses_new_keys_but_not_changes() {
    let (_dir, pool) = fixture().await;
    let owner = plugin_store::owner("product", "example");
    // Fill the store directly: as many single puts would make the test slow.
    let mut tx = db::begin_immediate(&pool).await.unwrap();
    for chunk in (0..plugin_store::MAX_KEYS).collect::<Vec<_>>().chunks(500) {
        let mut sql = String::from(
            "INSERT INTO plugin_store (owner, name, value, expires_at, updated_at) VALUES ",
        );
        sql.push_str(&vec!["(?, ?, ?, NULL, 0)"; chunk.len()].join(", "));
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for i in chunk {
            query = query
                .bind(owner.clone())
                .bind(format!("k{i:05}"))
                .bind(vec![1_u8]);
        }
        query.execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();

    assert_eq!(
        plugin_store::put(&pool, &owner, "new", b"", None, NOW)
            .await
            .unwrap(),
        Err(Refused::Full)
    );
    assert_eq!(
        plugin_store::add(&pool, &owner, "new", b"", None, NOW)
            .await
            .unwrap(),
        Err(Refused::Full)
    );
    // Changing a key that is there needs no room, and other owners are not affected.
    plugin_store::put(&pool, &owner, "k00000", b"changed", None, NOW)
        .await
        .unwrap()
        .unwrap();
    plugin_store::put(&pool, "product:other", "new", b"", None, NOW)
        .await
        .unwrap()
        .unwrap();
    // A deleted key makes room.
    assert!(
        plugin_store::delete(&pool, &owner, "k00001", NOW)
            .await
            .unwrap()
    );
    plugin_store::put(&pool, &owner, "new", b"", None, NOW)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn keys_list_by_prefix_in_byte_order() {
    let (_dir, pool) = fixture().await;
    let owner = plugin_store::owner("payment", "example");
    for key in [
        "order/2",
        "order/10",
        "order/1",
        "orders",
        "event/1",
        "order/\u{e9}",
        "order",
    ] {
        plugin_store::put(&pool, &owner, key, b"", None, NOW)
            .await
            .unwrap()
            .unwrap();
    }
    plugin_store::put(&pool, &owner, "order/3", b"", Some(NOW), NOW - 1)
        .await
        .unwrap()
        .unwrap();
    plugin_store::put(&pool, "payment:other", "order/0", b"", None, NOW)
        .await
        .unwrap()
        .unwrap();

    let list = |prefix: &'static str, after: Option<&'static str>, limit| {
        let pool = pool.clone();
        let owner = owner.clone();
        async move {
            plugin_store::list_keys(&pool, &owner, prefix, after, limit, NOW)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        list("order/", None, 100).await,
        ["order/1", "order/10", "order/2", "order/\u{e9}"]
    );
    assert_eq!(list("order/", None, 2).await, ["order/1", "order/10"]);
    assert_eq!(
        list("order/", Some("order/10"), 2).await,
        ["order/2", "order/\u{e9}"]
    );
    assert_eq!(
        list("order/", Some("order/\u{e9}"), 2).await,
        Vec::<String>::new()
    );
    assert_eq!(list("order/", Some("a"), 1).await, ["order/1"]);
    assert_eq!(
        list("", None, 100).await,
        [
            "event/1",
            "order",
            "order/1",
            "order/10",
            "order/2",
            "order/\u{e9}",
            "orders"
        ]
    );
    assert_eq!(list("", None, 0).await, Vec::<String>::new());
    assert_eq!(list("x", None, 10).await, Vec::<String>::new());
}

#[tokio::test]
async fn reload_requests_count_up() {
    let (_dir, pool) = fixture().await;
    assert_eq!(plugin_store::reload_requests(&pool).await.unwrap(), 0);
    assert_eq!(plugin_store::request_reload(&pool).await.unwrap(), 1);
    assert_eq!(plugin_store::request_reload(&pool).await.unwrap(), 2);
    assert_eq!(plugin_store::reload_requests(&pool).await.unwrap(), 2);
}
