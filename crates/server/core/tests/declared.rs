//! What the database holds that the configuration must declare (`declared`), on the schema of
//! 3.3.0 (migrations 1 to 7) before 4.0 migrates it, and after. Runs on SQLite, or on MySQL with
//! `GONO_TEST_MYSQL_URL`.

use gono_server_core::{
    db::{self, Backend, OpenMode, Pool},
    declared::{self, LAST_3X_MIGRATION, NamedPlan, Records},
    products::Products,
};

/// A database with the schema of 3.3.0 and what a 3.3.0 server sold: Input Show (licence-only)
/// with an entitlement of `quarter`, a device with its licence, a batch of `year` codes with
/// two unredeemed and one redeemed, a disabled batch of `month` codes and an order; and an
/// entitlement to `old-app`, which the configurations below leave out.
async fn database_of_3_3_0(dir: &std::path::Path) -> Pool {
    let config = db::testing::config(dir).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db::migrator(Backend::of(&pool))
        .run_to(LAST_3X_MIGRATION, &pool)
        .await
        .unwrap();
    for sql in [
        "INSERT INTO users (id, username, display_name, password_hash, created_at, updated_at, \
         created_via) VALUES (1, 'alice', 'alice', 'x', 0, 0, 'cli')",
        "INSERT INTO devices (id, user_id, endpoint_id, product, platform, name, \
         registered_at, left_at) VALUES (1, 1, ?, 'input-show', 'windows', 'PC', 0, 0)",
        "INSERT INTO entitlements (user_id, product, account_ref, plan, paid_until, seats, \
         created_at, updated_at) VALUES (1, 'input-show', 'a_0123456789abcdef', 'quarter', \
         2000, 5, 10, 20)",
        "INSERT INTO entitlements (user_id, product, account_ref, plan, paid_until, seats, \
         created_at, updated_at) VALUES (1, 'old-app', 'a_0123456789abcdeg', 'month', \
         2000, 5, 10, 20)",
        "INSERT INTO licences (device_id, user_id, product, token_id, kid, token, seated_at, \
         issued_at, expires_at) VALUES (1, 1, 'input-show', 'l_0123456789abcdef', 'k', 't', \
         1000, 1000, 1500)",
        "INSERT INTO code_batches (id, name, product, plan, size, created_by, created_at) \
         VALUES (2, 'launch', 'input-show', 'year', 3, 'cli', 0)",
        "INSERT INTO code_batches (id, name, product, plan, size, created_by, created_at, \
         disabled_at) VALUES (3, 'old', 'input-show', 'month', 1, 'cli', 0, 5)",
        "INSERT INTO orders (id, user_id, product, plan, channel, amount, currency, status, \
         created_at, updated_at) VALUES (5, 1, 'input-show', 'year', 'pay', 9880, 'CNY', \
         'paid', 900, 1000)",
    ] {
        let mut query = sqlx::query(sql);
        if sql.contains("devices") {
            query = query.bind(vec![1_u8; 32]);
        }
        query.execute(&pool).await.unwrap();
    }
    for (digest, batch, redeemed) in [(1_u8, 2, false), (2, 2, false), (3, 2, true), (4, 3, false)]
    {
        sqlx::query(
            "INSERT INTO codes (digest, batch_id, redeemed_by, redeemed_at) VALUES (?, ?, ?, ?)",
        )
        .bind(vec![digest; 32])
        .bind(batch)
        .bind(redeemed.then_some(1_i64))
        .bind(redeemed.then_some(100_i64))
        .execute(&pool)
        .await
        .unwrap();
    }
    pool
}

fn products(toml: &str) -> Products {
    Products::from_toml(toml).unwrap()
}

/// Input Show as 4.0 wants it declared after 3.3.0: licence-only, with 3.x's three plans.
const INPUT_SHOW: &str = r#"
[products.input-show]
name = "Input Show"
class = "licence-only"
[products.input-show.plans.month]
months = 1
[products.input-show.plans.quarter]
months = 3
[products.input-show.plans.year]
months = 12
"#;

const OLD_APP: &str = r#"
[products.old-app]
name = "Old App"
class = "licence-only"
[products.old-app.plans.month]
months = 1
"#;

#[tokio::test]
async fn a_database_of_3_3_0_is_checked_before_it_is_migrated() {
    let dir = tempfile::tempdir().unwrap();
    let pool = database_of_3_3_0(dir.path()).await;
    assert_eq!(
        db::latest_migration(&pool).await.unwrap(),
        Some(LAST_3X_MIGRATION)
    );
    assert!(db::has_pending_migrations(&pool).await.unwrap());

    // Nothing declared: both products are refused, with their records.
    let findings = declared::check(&pool, &Products::default()).await.unwrap();
    assert!(findings.from_3x);
    assert_eq!(
        findings.undeclared,
        [
            Records {
                product: "input-show".to_owned(),
                licences: 1,
                entitlements: 1,
                code_batches: 2,
                orders: 1,
            },
            Records {
                product: "old-app".to_owned(),
                licences: 0,
                entitlements: 1,
                code_batches: 0,
                orders: 0,
            },
        ]
    );
    assert!(findings.not_licence_only.is_empty());
    assert!(
        findings.missing_plans.is_empty(),
        "undeclared products only"
    );

    // Declared without `class`, Input Show would be a remote product.
    let findings = declared::check(
        &pool,
        &products(&format!(
            "{}{OLD_APP}",
            INPUT_SHOW.replace("class = \"licence-only\"\n", "")
        )),
    )
    .await
    .unwrap();
    assert!(findings.undeclared.is_empty());
    assert_eq!(
        findings
            .not_licence_only
            .iter()
            .map(|records| records.product.as_str())
            .collect::<Vec<_>>(),
        ["input-show"]
    );
    let refusals = findings.refusals();
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    assert!(
        refusals[0].contains("input-show (1 devices with a licence, 1 entitlements, 2 batches")
            && refusals[0].contains("class = \"licence-only\" to each ([products.input-show])"),
        "{refusals:?}"
    );

    // The plans its entitlement and unredeemed codes name must be declared; the disabled
    // batch's `month` need not be, and a `year` of another length is only worth a warning.
    let findings = declared::check(
        &pool,
        &products(&format!(
            "{}{OLD_APP}",
            INPUT_SHOW
                .replace("[products.input-show.plans.quarter]\nmonths = 3\n", "")
                .replace("[products.input-show.plans.month]\nmonths = 1\n", "")
                .replace("months = 12", "months = 6")
        )),
    )
    .await
    .unwrap();
    assert!(findings.undeclared.is_empty() && findings.not_licence_only.is_empty());
    assert_eq!(
        findings.missing_plans,
        [NamedPlan {
            product: "input-show".to_owned(),
            plan: "quarter".to_owned(),
            entitlements: 1,
            codes: 0,
            months_3x: Some(3),
        }]
    );
    let refusals = findings.refusals();
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    assert!(
        refusals[0].contains(
            "declare [products.input-show.plans.quarter] with months = 3 (1 entitlements)"
        ),
        "{refusals:?}"
    );
    assert_eq!(
        findings.other_lengths,
        [NamedPlan {
            product: "input-show".to_owned(),
            plan: "year".to_owned(),
            entitlements: 0,
            codes: 2,
            months_3x: Some(12),
        }]
    );
    assert_eq!(
        findings.warnings(),
        [
            "plan year of input-show added 12 months in 3.x and is declared otherwise now: its 2 \
          unredeemed codes will grant what it is now"
        ]
    );

    // Declared as 3.3.0 had them: nothing to refuse or warn about, and 4.0 migrates.
    let declared_all = products(&format!("{INPUT_SHOW}{OLD_APP}"));
    let findings = declared::check(&pool, &declared_all).await.unwrap();
    assert!(findings.from_3x);
    assert!(findings.refusals().is_empty(), "{findings:?}");
    assert!(findings.warnings().is_empty(), "{findings:?}");
    db::migrate(&pool).await.unwrap();
    assert!(!db::has_pending_migrations(&pool).await.unwrap());
    let findings = declared::check(&pool, &declared_all).await.unwrap();
    assert!(!findings.from_3x);
    assert!(findings.refusals().is_empty(), "{findings:?}");
    // Migrated, the database no longer says which products were licence-only, nor which plans
    // were 3.x's: only undeclared products are refused.
    let findings = declared::check(
        &pool,
        &products(&INPUT_SHOW.replace("class = \"licence-only\"\n", "")),
    )
    .await
    .unwrap();
    assert!(findings.not_licence_only.is_empty() && findings.missing_plans.is_empty());
    assert_eq!(
        findings
            .undeclared
            .iter()
            .map(|records| records.product.as_str())
            .collect::<Vec<_>>(),
        ["old-app"]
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
    let findings = declared::check(&pool, &Products::default()).await.unwrap();
    assert_eq!(findings, declared::Findings::default());
}
