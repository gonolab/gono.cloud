//! What the database holds that the configuration must declare (`declared`), on a fresh
//! database. Runs on SQLite, or on MySQL with `GONO_TEST_MYSQL_URL`.

use gono_server_core::{
    db::{self, OpenMode},
    declared::{self, Records},
    products::Products,
};

/// Codes and orders count as records too; orders of deleted accounts (kept for the books) do
/// not.
#[tokio::test]
async fn codes_and_orders_of_existing_accounts_need_their_product() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let mut tx = db::begin_immediate(&pool).await.unwrap();
    let user = db::next_id(&mut tx, "users").await.unwrap();
    let batch = db::next_id(&mut tx, "code_batches").await.unwrap();
    tx.commit().await.unwrap();
    for (sql, id) in [
        (
            "INSERT INTO users (id, username, display_name, password_hash, created_at, \
             updated_at, created_via) VALUES (?, 'alice', 'alice', 'x', 0, 0, 'cli')",
            user,
        ),
        (
            "INSERT INTO code_batches (id, name, product, plan, size, created_by, created_at) \
             VALUES (?, 'launch', 'old-app', 'year', 1, 'cli', 0)",
            batch,
        ),
    ] {
        sqlx::query(sql).bind(id).execute(&pool).await.unwrap();
    }
    let products = Products::from_toml("[products.kept]\nname = \"Kept\"\n").unwrap();
    let findings = declared::check(&pool, &products).await.unwrap();
    assert_eq!(
        findings.undeclared,
        [Records {
            product: "old-app".to_owned(),
            code_batches: 1,
            ..Records::default()
        }]
    );
    let refusals = findings.refusals();
    assert_eq!(refusals.len(), 1);
    assert!(
        refusals[0].contains("old-app (1 batches of codes)"),
        "{refusals:?}"
    );
    let declared = Products::from_toml(
        "[products.old-app]\nname = \"Old\"\nclass = \"licence-only\"\n\
         [products.old-app.plans.year]\nmonths = 12\n",
    )
    .unwrap();
    assert!(
        declared::check(&pool, &declared)
            .await
            .unwrap()
            .refusals()
            .is_empty()
    );
}

#[tokio::test]
async fn a_database_without_the_schema_holds_nothing_to_declare() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    assert_eq!(db::latest_migration(&pool).await.unwrap(), None);
    assert!(db::has_pending_migrations(&pool).await.unwrap());
    db::check_migrations(&pool).await.unwrap();
    let findings = declared::check(&pool, &Products::default()).await.unwrap();
    assert_eq!(findings, declared::Findings::default());
}
