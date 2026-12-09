//! Schema migration tests: the migrations apply to an empty database, the resulting schema
//! enforces its constraints, and released migrations stay byte-for-byte unchanged.
//!
//! The tests run on the backend `GONO_TEST_MYSQL_URL` chooses (see `db::testing`); the ones
//! about SQLite's file, pragmas and CHECK constraints (which MySQL 5.7 does not enforce) run on
//! SQLite only, and the ones about MySQL's session and databases on MySQL only.

use std::path::Path;

use gono_server_core::{
    Error, Username, audit,
    config::DbConfig,
    db::{self, Backend, Flag, MYSQL_MIGRATOR, OpenMode, Pool, SQLITE_MIGRATOR, Text},
    devices, meta, password, users,
};
use secrecy::SecretString;
use sqlx::Row as _;

/// SHA-384 checksums (as computed by sqlx, equal to `shasum -a 384 <file>`) of the migrations,
/// per backend.
///
/// Until the next release the schema is edited in place (see the header of
/// `migrations/sqlite/0001_initial.sql`): update the checksums here with it. Once a migration
/// is released (merged into `main` with a release), sqlx refuses to open databases whose
/// applied migrations changed; if this test fails because you edited a released one, revert
/// the edit and add a new migration instead.
const SQLITE_MIGRATIONS: &[(i64, &str)] = &[
    (
        1,
        "125b02652d4b67ff1e27ea8ea73e39c7ece5ed4777d6d83e9f12ff01bfa56a5418f6d67e2ffd96af8fa2d24e3e7696ef",
    ),
    (
        2,
        "c217d39ddcbbffbab390ceea69b41fe63b84632fe9e18813586af3ab0e7bdcbe93818cac8f9dad375ec3e447ef1a1c3f",
    ),
    (
        3,
        "455085f00b753af390e83ae0a2d84b339d1f76e41c8f00f39ffc745bfe1d7519236f88dbab18dd111559ebe7b8203e29",
    ),
    (
        4,
        "0e97c8abe827e16ed9697ca4c9bcf3490772e08f7f5bd435b24e67efdb95882567d87c4e230246078ba35414ca0fa7e5",
    ),
    (
        5,
        "f93e294cd29aaae714ba0d123ba3061cd031b4e547e2f24075b1908b48930657da4ad4bc3b8d43e1eec2b538bed514e2",
    ),
    (
        6,
        "594b18fad6d3273fc3c21b3aaca9235f3dc7025c3f7bf460b2179fb5830d7c7ee993c54573ed4b1bbc6b0b7c86108c04",
    ),
    (
        7,
        "cea56e701aa68876dcb7479b4e9cf15e8710444b7b03db3532ea79fe32b7feb4597d994c80a7e5581ed010aea43d3a35",
    ),
    (
        8,
        "490440f09800514d3175818badf724bd72b92052fe0ac389afd8c00d4a1e908606175ff3d5b581514bd9ed2e466ff534",
    ),
    (
        9,
        "bf8a2fe9d1fb5ab938db9ab21b5a11668bf7ec0e4dbf141bb26259a322c2586296808bc24eeb4ff63dfcc9d1ef9e47d1",
    ),
    (
        15,
        "7383da7525fc77b558faad576d9f0f2027ae086b91c0a2f96b9f181d3ec2960daae11615c8e277174084ab022a038817",
    ),
    (
        20,
        "31fa9decbd87b29ba23b5e749d6db35bc169e44264ff7fdcf9f84c5e75e922c73f651037d6477bcd8e67facc9032a18f",
    ),
    (
        25,
        "893ddaf65a4a27f48670514e0041c207ea628fcca0210d31f242cbb1fff1c99f1e5d605123aed29cef72092222c214eb",
    ),
    (
        30,
        "a0870e09a14ff91de2c1eb0d82e2d912256b2f8eee2684e5ac29ce5c617b2b221dc3344fec09d6eba1a3bc5680541dee",
    ),
    (
        35,
        "0d69e0b53fdcbadb89e7c9d83a00f287a39ac816229f4f57a595b59749c1c999d7bbd7358e8284cb4ab4dba0e7b5e540",
    ),
    (
        40,
        "6b2a3426a05b0df2394be197fac2c31ae1186a7b5a6014916b754ef02aea55223b08dedbd6a4f8bf3dbd7ec6fe96c617",
    ),
    (
        45,
        "662a61922fa2325cc89f8f3bc0faca142245833f878ab7617a91c493dc9b30a951e414955a1514544aff35bd03367439",
    ),
    (
        50,
        "6d291e89c99ab23f91270f895b9df17cbc4da0f26d28f52cfe2952312e83a2221772a3073b73723b6c2e2f965d287b6e",
    ),
    (
        55,
        "723da06459dab583515edff2287aefd36f8ad16b3e64176d65bb1d7654d76554efc417c11fd532baba9759958da51a0c",
    ),
    (
        60,
        "c02fafe36d901e3caa23f2bdb8cdc8694bfa2cd4203672ef5144f625a38e7f21d56d63f620828ab906908eaf834beb89",
    ),
    (
        75,
        "6b63acd3c3a07e0ace568be438aa39765f3cf4eb9d2fa593613bfe69b62427e34e9e2f12d6e8da212ac29d123b1a6f29",
    ),
    (
        80,
        "73a374d52cab4d5b7187aa7d83c60cc0ae5f23e93ed8f5b72b9e5408fa4efe8b96f5f35a707d475f807043099ca10ac1",
    ),
    (
        85,
        "7a068c4dd68c76f6c5e517781929c95d8bc3f3d8d08f3d7c6146ffcc8a04e0ae271e5f7d8285dda5d174bb52c6916cf7",
    ),
    (
        86,
        "00c4398f86ab52e88a8f94e812143575c45dd624957979ab746d4120d74f4303c868f0040519b659fda56a97bac348b5",
    ),
    (
        100,
        "3b74eb1047887bb885f16c71ad0e697647b149465f167a4fb08fb80a9fc750927f70ee47945bdf571cbecd17476418e3",
    ),
    (
        101,
        "56c969485b72a2f7dd55f09395e6ae228cb688e22126cd1b8de07cd0b1ddcf6a54e6202af00316fdaa7bde6c2ec52623",
    ),
    (
        102,
        "27782e6ad389f81777b8460852e0eb4f891b8ba2231f3bfeea922ca9ff038036f46a9c0ef3e63b9296c983f2efa057f4",
    ),
];
const MYSQL_MIGRATIONS: &[(i64, &str)] = &[
    (
        1,
        "5702bb0fc02f759eba8853e31d210cd7279c53c1e6ba5df533e8968e4593af46de947a51408895c9074ced308188b4b1",
    ),
    (
        2,
        "5994370cbcab94af2cbdc6b132866d79a3bf60980a44ef604dc52f9711321bf8a8d61d952c29bdcf67d18de681a4e8c4",
    ),
    (
        3,
        "6c7647f86aef8d1641a046012519d1bbd70f7a741cb6d8994da53a437301c8fd0ff61d34f8d26038ebd3355f887af920",
    ),
    (
        4,
        "a513e06befaf752063ce6346a01bcc9a36e114beeb063dd705353411b6a66f8b5f980fda5561c6214eb432d6152b0831",
    ),
    (
        5,
        "f3740be3c3b07d98be762a8a4015606691b8d259fda05196e03aa3fc8998319ac7fff0ba1f740f688d26586208de21c2",
    ),
    (
        6,
        // Changed after its release (3.2.0: fef5b8a3…), which failed on MySQL 8.0.16 and
        // later; `db::migrate` repairs databases that met the released file (see
        // `mysql_databases_that_met_migration_6_as_released_go_on`).
        "dee48f439e80122a9a09bd6df25fbda1a3a9284da181453bdf79f4fc043d604ca01f43f6993ff3601834f842b74f99d1",
    ),
    (
        7,
        "5dd7ad8c9a9e94e6846d9388d6268e8d58fc821e60fcc4e99b1099c32d75fa0f2b56f1d86a6821d309073098a19539fb",
    ),
    (
        8,
        "c1fe79cde7fce201c3a029e5cf582245f893dc4d225dcefad107eb7d15b7091defd50cc198f1c006d9d7075a0016e915",
    ),
    (
        9,
        "db024dc27b342d5e718cd6b40d1b94b418130a73e0ede4663f3e70accd8b58e50d29ceffc7a3144cb6bac9110118d005",
    ),
    (
        15,
        "220b9fa77b42d8459d3b850e35a3ba02a3e2f7b060e1f88bb6abdd40602eb51aca8155e34a8ea187f6ec860faf7a2669",
    ),
    (
        20,
        "1faf912f4a97028d6cced5ced328f0b5db1dffcbdf2b1ced2155e0f2cde0de7ab982ff3aeef944785b1509d516fae526",
    ),
    (
        25,
        "86fa0bb53412b5df3777d41f08172b1a4d741eb29ba52fb7c8bcd2465375344a0309749fcd3f0030a30ad6c3090497c3",
    ),
    (
        30,
        "5cc0412016c4ada5e36f2ccf1e620a92ab3d71c15eb415d8d34e3b83e1e2dcdc96a773ad7d0db8bbcbd4ca5e6f02cf3f",
    ),
    (
        35,
        "59c3d13e9ecec33f86e2163c9e3fadadf1dfa2098f34c9da614607fda6ae3c31baa84bf2fbd7fe0d3cc7f72d73f05d44",
    ),
    (
        40,
        "f941511e8bc98a1e1b7976d734e4d4131524a212768f4dfcd8d3486afde3550ad7b92334d4238647dd0820870c26028f",
    ),
    (
        45,
        "0e8c453b89e8f0692c07b323d3e71a463067ed2d91af9694063c60549eb50f5ca370c5b565d0da1fca06481b7649eff5",
    ),
    (
        50,
        "534cc3c8f4d1b0b256aad1e1ba5d8471e63ed35b8370211f7fa1bb893bea7361e51cc4215d162cbb598d59873081fc30",
    ),
    (
        55,
        "0326298dc3a7898bf99b8ba3b22f17a2c21f9b60909e0f0c51035b195da29bc103ac0f510ddee0a9b0312d2876f48a03",
    ),
    (
        60,
        "22c96758abbf1ba8ec31d3fe4c388270f5a8512741951a17ca10a9e0af8d44f0f36fd0057de8e7507070432da47a0952",
    ),
    (
        75,
        "5d5b1331580250dda884f0375c1d43c63427cec92100ceec2f5bf646727a92551de02a2ba5a8faea6b46605dc7861f7f",
    ),
    (
        80,
        "92eec02914883162bc10042b9e4d52c9f672be50cee79dec968e83f9cfaf5315c28a9135eb9f1eb5908e2163ab333a31",
    ),
    (
        85,
        "5bd186da39a63a6b68d85eaaabde2cc2ca9d3918004db9507346fddf35c94f019a70e413a7aaebe17b063e0085eefc4c",
    ),
    (
        86,
        "46dcd272793ce887de313a8aee1c3039531be4333c3d1d4ad94a02b206c7d01670b75374f4a38bf0134961545de94f33",
    ),
    (
        100,
        "3f03d7566880a36ccb341d9807a710e37157f31a4975f270704974752214d9c2d7a8b33b580efb04e04745ae5639f025",
    ),
    (
        101,
        "b8b1aa5f660dbcf73d32173fdda89965698350ef8302304e13775f50fc2c8959596af5b545117025755566d4866f7d7c",
    ),
    (
        102,
        "e611104146c8a759864620a87ea981b27b583914493115e08c89d8a88e9fc6eb45d3641f32056b28368cd0b0a39b92ed",
    ),
];

/// The tables of the schema on both backends.
const TABLES: &[&str] = &[
    "app_password_scopes",
    "app_passwords",
    "audit_log",
    "billing_accounts",
    "bills",
    "change_log",
    "code_batches",
    "codes",
    "coupon_uses",
    "coupons",
    "credit_entries",
    "dead_props",
    "device_approvals",
    "device_events",
    "devices",
    "direct_downloads",
    "email_codes",
    "entitlement_grants",
    "entitlement_periods",
    "entitlements",
    "event_listeners",
    "external_identities",
    "files",
    "id_sequences",
    "job_leases",
    "licences",
    "locks",
    "login_flows",
    "mandate_upgrades",
    "metered_services",
    "mp_messages",
    "mp_sessions",
    "mp_subscriptions",
    "object_meta",
    "object_parts",
    "orders",
    "organization_invitations",
    "organization_members",
    "organization_seat_history",
    "organization_seats",
    "organizations",
    "payment_mandates",
    "payment_receipts",
    "payment_refunds",
    "pending_identities",
    "plugin_events",
    "plugin_store",
    "postpaid_membership_ends",
    "price_locks",
    "recovery_codes",
    "refunds",
    "retired_usernames",
    "revocations_applied",
    "revoked_keys",
    "s3_buckets",
    "s3_key_grants",
    "s3_upload_parts",
    "s3_uploads",
    "service_grants",
    "settings",
    "sign_in_codes",
    "storage_usage",
    "trials_used",
    "two_factor",
    "upload_sessions",
    "usage_charges",
    "usage_counters",
    "users",
    "web_sessions",
    "wechat_bind_tickets",
    "wechat_sign_in_tickets",
];

fn sqlite_config(dir: &Path) -> DbConfig {
    let mut config = DbConfig::sqlite(dir.join("nested").join("gono-cloud.db"));
    config.max_connections = 4;
    config
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_sqlite() -> bool {
    db::testing::backend() == Backend::Sqlite
}

/// Inserts a user directly, with an id from `id_sequences` as the code allocates them.
async fn insert_user(pool: &Pool, username: &str) -> i64 {
    let mut tx = db::begin_immediate(pool).await.unwrap();
    let id = db::next_id(&mut tx, "users").await.unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, created_at, updated_at, \
         created_via) VALUES (?, ?, ?, 'x', 0, 0, 'cli')",
    )
    .bind(id)
    .bind(username)
    .bind(username)
    .execute(&mut *tx)
    .await
    .expect("insert user");
    tx.commit().await.unwrap();
    id
}

/// Inserts a file row of `owner` directly, with a new id.
async fn insert_file(pool: &Pool, owner: i64, path: &str, is_dir: bool) -> i64 {
    let mut tx = db::begin_immediate(pool).await.unwrap();
    let id = db::next_id(&mut tx, "files").await.unwrap();
    sqlx::query(
        "INSERT INTO files (id, owner_id, rel_path, is_dir, etag, mtime_ns) \
         VALUES (?, ?, ?, ?, 'e', 0)",
    )
    .bind(id)
    .bind(owner)
    .bind(path)
    .bind(is_dir)
    .execute(&mut *tx)
    .await
    .expect("insert file");
    tx.commit().await.unwrap();
    id
}

#[tokio::test]
async fn migrations_apply_to_an_empty_database() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;

    let backend = Backend::of(&pool);
    let tables: Vec<Text> = sqlx::query_scalar(backend.pick(
        "SELECT name FROM sqlite_schema WHERE type = 'table' \
         AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND name <> '_sqlx_migrations' ORDER BY name",
        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() \
         AND TABLE_NAME <> '_sqlx_migrations' ORDER BY TABLE_NAME",
    ))
    .fetch_all(&pool)
    .await
    .unwrap();
    // information_schema orders by a case-insensitive collation; compare in byte order.
    let mut tables: Vec<&str> = tables.iter().map(|table| &**table).collect();
    tables.sort_unstable();
    let mut expected = TABLES.to_vec();
    if backend == Backend::MySql {
        // MySQL's stand-in for SQLite's single writer (`db::begin_immediate`).
        expected.push("write_lock");
        expected.sort_unstable();
    }
    assert_eq!(tables, expected);

    // `success` is a BOOLEAN, which MySQL stores as TINYINT (unreadable through `Any`).
    let applied: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT version, CAST(success AS SIGNED) FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let expected: Vec<(i64, i64)> = db::migrator(backend)
        .iter()
        .map(|m| (m.version, 1))
        .collect();
    assert_eq!(applied, expected);
}

/// Migration 3 (3.1.0): Desk Show's devices and registrations, which were `input-show`'s until
/// Input Show took the slug, become `desk-show`'s; events logged before it are heard by the
/// devices of every product.
#[tokio::test]
async fn migration_3_moves_desk_show_off_input_show() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db::migrator(Backend::of(&pool))
        .run_to(2, &pool)
        .await
        .unwrap();
    let alice = insert_user(&pool, "alice").await;
    for (id, product) in [(1_u8, "input-show"), (2, "gono-md")] {
        sqlx::query(
            // Signed out, which spares an app password.
            "INSERT INTO devices (id, user_id, endpoint_id, product, platform, name, \
             registered_at, left_at) VALUES (?, ?, ?, ?, 'windows', 'PC', 0, 0)",
        )
        .bind(i64::from(id))
        .bind(alice)
        .bind(vec![id; 32])
        .bind(product)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO login_flows (id, poll_token_hash, login_token_hash, client_name, \
         created_at, expires_at, device_endpoint_id, device_product, device_challenge) \
         VALUES (1, ?, ?, 'PC', 0, 600, ?, 'input-show', ?)",
    )
    .bind(vec![1_u8; 32])
    .bind(vec![2_u8; 32])
    .bind(vec![3_u8; 32])
    .bind(vec![4_u8; 32])
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO device_events (seq, user_id, kind, body, created_at) \
         VALUES (1, ?, 'device.added', '{}', 0)",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();

    db::migrate(&pool).await.unwrap();
    let products: Vec<Text> = sqlx::query_scalar("SELECT product FROM devices ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    let products: Vec<&str> = products.iter().map(|product| &**product).collect();
    assert_eq!(products, ["desk-show", "gono-md"]);
    let flow: Text = sqlx::query_scalar("SELECT device_product FROM login_flows")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(&*flow, "desk-show");
    for product in ["desk-show", "gono-md"] {
        let (events, _) = devices::events_since(&pool, alice, product, 0, 10)
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "{product}");
        assert_eq!(events[0].product, None);
    }
}

/// Migration 5 (3.1.0): the audit records written before it stay, and no longer go with their
/// account.
#[tokio::test]
async fn migration_5_keeps_audit_records_of_deleted_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db::migrator(Backend::of(&pool))
        .run_to(4, &pool)
        .await
        .unwrap();
    let alice = insert_user(&pool, "alice").await;
    sqlx::query(
        "INSERT INTO audit_log (id, user_id, at, kind, actor, device, peer, client_ip, details) \
         VALUES (7, ?, 100, 'password.set', 'user', ?, NULL, '192.0.2.1', '{\"a\":1}')",
    )
    .bind(alice)
    .bind(vec![9_u8; 32])
    .execute(&pool)
    .await
    .unwrap();

    db::migrate(&pool).await.unwrap();
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    let records = audit::list(&pool, Some(alice), None, 10).await.unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(
        (
            record.id,
            record.at,
            record.kind.as_str(),
            record.actor.as_str()
        ),
        (7, 100, "password.set", "user")
    );
    assert_eq!(record.device.map(|key| key.0), Some([9_u8; 32]));
    assert_eq!(record.client_ip.as_deref(), Some("192.0.2.1"));
    assert_eq!(record.details, "{\"a\":1}");
    // Its indexes are back.
    let indexes: Vec<Text> = sqlx::query_scalar(Backend::of(&pool).pick(
        "SELECT name FROM sqlite_schema WHERE type = 'index' AND tbl_name = 'audit_log' \
         AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        "SELECT DISTINCT INDEX_NAME FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'audit_log' \
         AND INDEX_NAME <> 'PRIMARY' ORDER BY INDEX_NAME",
    ))
    .fetch_all(&pool)
    .await
    .unwrap();
    let indexes: Vec<&str> = indexes.iter().map(|name| &**name).collect();
    assert_eq!(indexes, ["audit_log_at", "audit_log_user_id"]);
}

#[tokio::test]
async fn migration_7_rebuilds_users_without_losing_what_refers_to_them() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db::migrator(Backend::of(&pool))
        .run_to(6, &pool)
        .await
        .unwrap();
    let alice = insert_user(&pool, "alice").await;
    let bob = insert_user(&pool, "bob").await;
    sqlx::query("UPDATE users SET email = 'alice@example.com', is_admin = 1 WHERE id = ?")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    let file = insert_file(&pool, alice, "Notes", true).await;
    insert_file(&pool, bob, "Other", true).await;

    db::migrate(&pool).await.unwrap();
    // The accounts and what refers to them are all there.
    let users: Vec<(i64, Text, Option<Text>, Flag)> =
        sqlx::query_as("SELECT id, username, email, is_admin FROM users ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let users: Vec<(i64, &str, Option<&str>, bool)> = users
        .iter()
        .map(|(id, name, email, admin)| (*id, &**name, email.as_deref(), admin.0))
        .collect();
    assert_eq!(
        users,
        [
            (alice, "alice", Some("alice@example.com"), true),
            (bob, "bob", None, false)
        ]
    );
    let owner: i64 = sqlx::query_scalar("SELECT owner_id FROM files WHERE id = ?")
        .bind(file)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(owner, alice);
    // Accounts made by every sign-in method of phase 5 fit.
    for (n, via) in ["email", "phone", "huawei", "apple"]
        .into_iter()
        .enumerate()
    {
        sqlx::query(
            "INSERT INTO users (id, username, display_name, created_at, updated_at, created_via) \
             VALUES (?, ?, 'x', 0, 0, ?)",
        )
        .bind(1000 + i64::try_from(n).unwrap())
        .bind(format!("new{n}"))
        .bind(via)
        .execute(&pool)
        .await
        .unwrap_or_else(|err| panic!("created_via {via}: {err}"));
    }
    if is_sqlite() {
        // The CHECK is still there, and foreign keys are enforced again.
        assert!(
            sqlx::query(
                "INSERT INTO users (id, username, display_name, created_at, updated_at, \
                 created_via) VALUES (2000, 'ldap', 'x', 0, 0, 'ldap')",
            )
            .execute(&pool)
            .await
            .is_err()
        );
        let on: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(on, 1);
        let broken: Vec<(Text,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(broken.is_empty(), "{broken:?}");
    }
    // Deleting an account still takes its files along.
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM files WHERE owner_id = ?")
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// Migration 9 (4.0.0): plans are IDs of the configuration and entitlements have tiers; what
/// was granted, coded, locked and ordered before stays, of the tier `default`.
#[tokio::test]
async fn migration_75_opens_the_history_of_assigned_seats() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db::migrator(Backend::of(&pool))
        .run_to(60, &pool)
        .await
        .unwrap();
    let alice = insert_user(&pool, "alice").await;
    let holder = insert_user(&pool, "org-1-abcdefgh").await;
    let bob = insert_user(&pool, "bob").await;
    sqlx::query(
        "INSERT INTO organizations (id, name, holder_id, payer_id, created_at, updated_at) \
         VALUES (1, 'Acme', ?, ?, 0, 0)",
    )
    .bind(holder)
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entitlements (user_id, product, account_ref, plan, tier, paid_until, seats, \
         created_at, updated_at) VALUES (?, 'team', 'a_0123456789abcdef', 'month', 'pro', 2000, \
         3, 10, 20)",
    )
    .bind(holder)
    .execute(&pool)
    .await
    .unwrap();
    for (user, at) in [(alice, 100), (bob, 200)] {
        sqlx::query(
            "INSERT INTO organization_members (org_id, user_id, joined_at) VALUES (1, ?, 50)",
        )
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO organization_seats (org_id, product, user_id, assigned_at) \
             VALUES (1, 'team', ?, ?)",
        )
        .bind(user)
        .bind(at)
        .execute(&pool)
        .await
        .unwrap();
    }

    db::migrate(&pool).await.unwrap();
    let rows: Vec<(i64, Text, Text, i64, i64, Option<i64>)> = sqlx::query_as(
        "SELECT id, org_name, tier, user_id, started_at, ended_at \
         FROM organization_seat_history ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    /// Id, organization's name, tier, member, start and end.
    type Period<'a> = (i64, &'a str, &'a str, i64, i64, Option<i64>);
    let rows: Vec<Period<'_>> = rows
        .iter()
        .map(|(id, name, tier, user, at, ended)| (*id, &*name.0, &*tier.0, *user, *at, *ended))
        .collect();
    let first = rows[0].0;
    assert_eq!(
        rows,
        [
            (first, "Acme", "pro", alice, 100, None),
            (first + 1, "Acme", "pro", bob, 200, None),
        ]
    );
    // The next id follows them.
    let mut tx = db::begin_immediate(&pool).await.unwrap();
    let next = db::next_id(&mut tx, "organization_seat_history")
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(next > first + 1, "{next}");
}

#[tokio::test]
async fn migration_80_keeps_the_books_of_metered_usage_for_the_metered_product() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db::migrator(Backend::of(&pool))
        .run_to(75, &pool)
        .await
        .unwrap();
    let alice = insert_user(&pool, "alice").await;
    for sql in [
        "INSERT INTO billing_accounts (user_id, currency, balance, postpaid, created_at, \
         updated_at) VALUES (?, 'CNY', 500, 1, 0, 0)",
        "INSERT INTO credit_entries (id, user_id, kind, amount, currency, balance, at) \
         VALUES (1, ?, 'top_up', 500, 'CNY', 500, 0)",
        "INSERT INTO bills (id, number, user_id, currency, period_start, period_end, amount, \
         state, created_at, updated_at) VALUES (1, 'B-1', ?, 'CNY', 0, 3600, 70, 'issued', 0, 0)",
        "INSERT INTO usage_charges (id, user_id, meter, hour_from, hour_to, used, amount, \
         currency, at) VALUES (1, ?, 'requests', 0, 3600, 7000, 70, 'CNY', 0)",
        "INSERT INTO usage_counters (user_id, meter, hour, instance, amount) \
         VALUES (?, 'requests', 3600, 'a', 3)",
    ] {
        sqlx::query(sql).bind(alice).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO metered_services (service) VALUES ('files')")
        .execute(&pool)
        .await
        .unwrap();

    db::migrate(&pool).await.unwrap();
    let tables = [
        "billing_accounts",
        "credit_entries",
        "bills",
        "usage_charges",
        "usage_counters",
    ];
    let products = async |pool: &Pool| {
        let mut all = Vec::new();
        for table in tables {
            let rows: Vec<Text> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT product FROM {table} WHERE user_id = ?"
            )))
            .bind(alice)
            .fetch_all(pool)
            .await
            .unwrap();
            all.push((table, rows.into_iter().map(|row| row.0).collect::<Vec<_>>()));
        }
        all
    };
    // The rows are kept, naming no product, and the services metered usage grants are
    // written anew when the server starts.
    let unnamed: Vec<_> = tables
        .iter()
        .map(|table| (*table, vec![String::new()]))
        .collect();
    assert_eq!(products(&pool).await, unnamed);
    let services: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metered_services")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(services, 0);
    let (balance, postpaid): (i64, Flag) =
        sqlx::query_as("SELECT balance, postpaid FROM billing_accounts WHERE user_id = ?")
            .bind(alice)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((balance, postpaid.0), (500, true));

    // When the server starts, the first product with meters takes them over.
    let products_config = gono_server_core::products::Products::from_toml(
        r#"
[products.zz-relay]
name = "Relay"
class = "licence-only"
services = ["relay"]
[products.zz-relay.plans.credits-10]
credits = true
[products.zz-relay.sale.prices.CNY]
credits-10 = "10"
[products.zz-relay.meters.relay_bytes]
unit = "1 GB"
prices.CNY = "1"

[products.drive]
name = "Drive"
class = "licence-only"
services = ["files"]
[products.drive.plans.credits-50]
credits = true
[products.drive.sale.prices.CNY]
credits-50 = "50"
[products.drive.meters.requests]
unit = 10000
prices.CNY = "0.10"
"#,
    )
    .unwrap();
    gono_server_core::metering::keep_services(&pool, &products_config)
        .await
        .unwrap();
    let named: Vec<_> = tables
        .iter()
        .map(|table| (*table, vec!["drive".to_owned()]))
        .collect();
    assert_eq!(products(&pool).await, named);
    let services: Vec<(Text, Text)> =
        sqlx::query_as("SELECT product, service FROM metered_services ORDER BY product, service")
            .fetch_all(&pool)
            .await
            .unwrap();
    let services: Vec<_> = services
        .iter()
        .map(|(product, service)| (&*product.0, &*service.0))
        .collect();
    assert_eq!(
        services,
        [
            ("drive", "files"),
            ("zz-relay", "direct"),
            ("zz-relay", "relay")
        ]
    );
}

#[tokio::test]
async fn migration_9_keeps_entitlements_codes_locks_and_orders() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db::migrator(Backend::of(&pool))
        .run_to(8, &pool)
        .await
        .unwrap();
    let alice = insert_user(&pool, "alice").await;
    sqlx::query(
        "INSERT INTO devices (id, user_id, endpoint_id, product, platform, name, \
         registered_at, left_at) VALUES (1, ?, ?, 'example-app', 'windows', 'PC', 0, 0)",
    )
    .bind(alice)
    .bind(vec![1_u8; 32])
    .execute(&pool)
    .await
    .unwrap();
    for sql in [
        "INSERT INTO entitlements (user_id, product, account_ref, plan, paid_until, seats, \
         created_at, updated_at, reminded_until) \
         VALUES (?, 'example-app', 'a_0123456789abcdef', 'year', 2000, 7, 10, 20, 2000)",
        "INSERT INTO entitlement_grants (id, user_id, product, plan, starts_at, ends_at, source, \
         source_ref, actor, granted_at) \
         VALUES (3, ?, 'example-app', 'year', 1000, 2000, 'code', 'batch', 'user', 1000)",
        "INSERT INTO licences (device_id, user_id, product, token_id, kid, token, seated_at, \
         issued_at, expires_at) \
         VALUES (1, ?, 'example-app', 'l_0123456789abcdef', 'k', 't', 1000, 1000, 1500)",
        "INSERT INTO price_locks (user_id, product, plan, amount, currency, order_id, locked_at) \
         VALUES (?, 'example-app', 'year', 9880, 'CNY', 5, 1000)",
        "INSERT INTO orders (id, user_id, product, plan, channel, amount, currency, status, \
         created_at, updated_at, offer) \
         VALUES (5, ?, 'example-app', 'year', 'pay', 9880, 'CNY', 'paid', 900, 1000, 1)",
    ] {
        sqlx::query(sql).bind(alice).execute(&pool).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO code_batches (id, name, product, plan, size, created_by, created_at) \
         VALUES (2, 'launch', 'example-app', 'quarter', 1, 'cli', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO codes (digest, batch_id) VALUES (?, 2)")
        .bind(vec![7_u8; 32])
        .execute(&pool)
        .await
        .unwrap();

    db::migrate(&pool).await.unwrap();
    let entitlement: (Text, Text, i64, i64, Option<i64>) = sqlx::query_as(
        "SELECT plan, tier, paid_until, seats, reminded_until FROM entitlements \
         WHERE user_id = ?",
    )
    .bind(alice)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (
            &*entitlement.0,
            &*entitlement.1,
            entitlement.2,
            entitlement.3,
            entitlement.4
        ),
        ("year", "default", 2000, 7, Some(2000))
    );
    let grant: (Text, Text, Text) =
        sqlx::query_as("SELECT plan, tier, source FROM entitlement_grants WHERE id = 3")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (&*grant.0, &*grant.1, &*grant.2),
        ("year", "default", "code")
    );
    let batch: Text = sqlx::query_scalar("SELECT plan FROM code_batches WHERE id = 2")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(&*batch, "quarter");
    let order: (Text, i64) = sqlx::query_as("SELECT plan, offer FROM orders WHERE id = 5")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((&*order.0, order.1), ("year", 1));
    // Plans are any ID of 32 characters now, and a lock is per currency.
    let plan = "pro-year-with-a-long-name-of-32c";
    assert_eq!(plan.len(), 32);
    sqlx::query(
        "INSERT INTO price_locks (user_id, product, plan, amount, currency, order_id, locked_at) \
         VALUES (?, 'example-app', 'year', 2999, 'USD', 6, 1000)",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO price_locks (user_id, product, plan, amount, currency, order_id, locked_at) \
         VALUES (?, 'example-app', ?, 100, 'CNY', 7, 1000)",
    )
    .bind(alice)
    .bind(plan)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE entitlements SET plan = ?, tier = 'pro' WHERE user_id = ?")
        .bind(plan)
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    for sql in [
        "INSERT INTO entitlement_grants (id, user_id, product, plan, tier, starts_at, ends_at, \
         source, actor, granted_at) \
         VALUES (4, ?, 'example-app', ?, 'pro', 2000, 3000, 'plugin', 'plugin', 2000)",
        "INSERT INTO orders (id, user_id, product, plan, channel, amount, currency, status, \
         created_at, updated_at) VALUES (6, ?, 'example-app', ?, 'pay', 1, 'CNY', 'pending', 0, 0)",
    ] {
        sqlx::query(sql)
            .bind(alice)
            .bind(plan)
            .execute(&pool)
            .await
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
    sqlx::query(
        "INSERT INTO code_batches (id, name, product, plan, size, created_by, created_at) \
         VALUES (8, 'pro', 'example-app', ?, 1, 'cli', 0)",
    )
    .bind(plan)
    .execute(&pool)
    .await
    .unwrap();
    if is_sqlite() {
        // Plans stay bounded, and foreign keys are enforced again and hold.
        assert!(
            sqlx::query("UPDATE entitlements SET plan = '' WHERE user_id = ?")
                .bind(alice)
                .execute(&pool)
                .await
                .is_err()
        );
        let on: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(on, 1);
        let broken: Vec<(Text,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(broken.is_empty(), "{broken:?}");
    }
    // A code refers to its batch still.
    assert!(
        sqlx::query("INSERT INTO codes (digest, batch_id) VALUES (?, 99)")
            .bind(vec![8_u8; 32])
            .execute(&pool)
            .await
            .is_err()
    );
    // Deleting the account takes its entitlement, grants, licences and locks along; its orders
    // stay.
    sqlx::query("DELETE FROM devices WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    for (table, left) in [
        ("entitlements", 0),
        ("entitlement_grants", 0),
        ("licences", 0),
        ("price_locks", 0),
        ("orders", 2),
    ] {
        let count: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, left, "{table}");
    }
}

#[tokio::test]
async fn sqlite_connections_use_wal_and_foreign_keys() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::open(&sqlite_config(dir.path())).await;

    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(journal_mode, "wal");

    for (pragma, value) in [
        ("PRAGMA foreign_keys", 1),
        // FULL
        ("PRAGMA synchronous", 2),
        ("PRAGMA busy_timeout", 5000),
    ] {
        let found: i64 = sqlx::query_scalar(pragma).fetch_one(&pool).await.unwrap();
        assert_eq!(found, value, "{pragma}");
    }
}

#[tokio::test]
async fn mysql_sessions_are_strict_utc_and_read_committed() {
    if is_sqlite() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let (mode, zone, isolation, charset, collation, wait): (Text, Text, Text, Text, Text, i64) =
        sqlx::query_as(
            "SELECT @@SESSION.sql_mode, @@SESSION.time_zone, @@SESSION.transaction_isolation, \
             @@SESSION.character_set_connection, @@SESSION.collation_connection, \
             @@SESSION.innodb_lock_wait_timeout",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
    for flag in [
        "STRICT_TRANS_TABLES",
        "ONLY_FULL_GROUP_BY",
        "NO_ENGINE_SUBSTITUTION",
        "PIPES_AS_CONCAT",
        "NO_BACKSLASH_ESCAPES",
    ] {
        assert!(mode.split(',').any(|m| m == flag), "{flag} in {}", &*mode);
    }
    assert_eq!(&*zone, "+00:00");
    assert_eq!(&*isolation, "READ-COMMITTED");
    assert_eq!(&*charset, "utf8mb4");
    assert_eq!(&*collation, "utf8mb4_bin");
    assert_eq!(wait, 5);

    // Every table is InnoDB with the DYNAMIC row format and utf8mb4.
    let odd: Vec<Text> = sqlx::query_scalar(
        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() \
         AND TABLE_NAME <> '_sqlx_migrations' AND (ENGINE <> 'InnoDB' \
         OR ROW_FORMAT <> 'Dynamic' OR TABLE_COLLATION <> 'utf8mb4_bin')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(odd.is_empty(), "{odd:?}");
}

#[tokio::test]
async fn migrating_twice_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::testing::open(&config).await;
    db::migrate(&pool).await.expect("second run");
    pool.close().await;

    let reopened = db::connect(&config, OpenMode::MustExist)
        .await
        .expect("reopen");
    db::migrate(&reopened).await.expect("run after reopen");
}

#[tokio::test]
async fn sqlite_must_exist_never_creates_a_database() {
    let dir = tempfile::tempdir().unwrap();
    let config = sqlite_config(dir.path());
    let err = db::connect(&config, OpenMode::MustExist).await.unwrap_err();
    assert!(matches!(err, Error::DatabaseMissing { .. }), "{err:?}");
    assert!(!config.path.exists());
}

/// SHA-384 of MySQL migration 6 as released in 3.2.0, with a CHECK that MySQL 8.0.16 and later
/// refuse.
const MYSQL_6_AS_RELEASED: &str = "fef5b8a32f6ff5ad26276ffa9aa95caf3b4433e4b222ab7a36ce7cac3bc0a264aa936f8a69062b51eb86ab2ca6414dec";

/// The success flag and checksum sqlx recorded for migration `version`.
async fn recorded(pool: &Pool, version: i64) -> Option<(i64, String)> {
    sqlx::query_as::<_, (i64, Text)>(
        "SELECT CAST(success AS SIGNED), LOWER(HEX(checksum)) FROM _sqlx_migrations \
         WHERE version = ?",
    )
    .bind(version)
    .fetch_optional(pool)
    .await
    .unwrap()
    .map(|(success, checksum)| (success, checksum.0))
}

/// A MySQL database where migration 6 as released ran as far as it does on MySQL 8.0.16 and
/// later: sqlx recorded it as unfinished, `code_batches` was made and `codes` refused.
async fn half_migrated_to_6(dir: &Path) -> Pool {
    let config = db::testing::config(dir).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    MYSQL_MIGRATOR.run_to(5, &pool).await.unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (6, 'codes', FALSE, UNHEX(?), -1)",
    )
    .bind(MYSQL_6_AS_RELEASED)
    .execute(&pool)
    .await
    .unwrap();
    // The first statement of the file, as released and now.
    let sql = MYSQL_MIGRATOR
        .iter()
        .find(|m| m.version == 6)
        .unwrap()
        .sql
        .as_str();
    let start = sql.find("CREATE TABLE code_batches").unwrap();
    let end = start + sql[start..].find(';').unwrap();
    sqlx::query(sqlx::AssertSqlSafe(sql[start..end].to_owned()))
        .execute(&pool)
        .await
        .unwrap();
    pool
}

/// Migration 6 as released in 3.2.0 applied on MySQL 5.7 (which ignores its CHECK) and failed
/// on MySQL 8.0.16 and later; the file was changed, and `db::migrate` takes both kinds of
/// database to it.
#[tokio::test]
async fn mysql_databases_that_met_migration_6_as_released_go_on() {
    if is_sqlite() {
        return;
    }
    let current = hex(&MYSQL_MIGRATOR
        .iter()
        .find(|m| m.version == 6)
        .unwrap()
        .checksum);

    // Applied: only the recorded checksum changes.
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    MYSQL_MIGRATOR.run_to(6, &pool).await.unwrap();
    sqlx::query("UPDATE _sqlx_migrations SET checksum = UNHEX(?) WHERE version = 6")
        .bind(MYSQL_6_AS_RELEASED)
        .execute(&pool)
        .await
        .unwrap();
    let alice = insert_user(&pool, "alice").await;
    db::migrate(&pool)
        .await
        .expect("migrate after 6 as released");
    assert_eq!(recorded(&pool, 6).await, Some((1, current.clone())));
    let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = ?")
        .bind(alice)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(users, 1);
    db::migrate(&pool).await.expect("and again");

    // Failed half-way: undone, and applied again.
    let dir = tempfile::tempdir().unwrap();
    let pool = half_migrated_to_6(dir.path()).await;
    db::migrate(&pool).await.expect("migrate after 6 failed");
    assert_eq!(recorded(&pool, 6).await, Some((1, current)));
    assert!(recorded(&pool, 7).await.is_some());
    let batches: i64 =
        sqlx::query_scalar("SELECT last_id FROM id_sequences WHERE name = 'code_batches'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(batches, 0);
    let codes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM codes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(codes, 0);

    // Failed half-way with something stored in what it made: left alone, and refused.
    let dir = tempfile::tempdir().unwrap();
    let pool = half_migrated_to_6(dir.path()).await;
    sqlx::query(
        "INSERT INTO code_batches (id, name, product, plan, size, created_by, created_at) \
         VALUES (1, 'b', 'p', 'year', 1, 'admin', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let err = db::migrate(&pool).await.unwrap_err();
    assert!(
        matches!(err, Error::Migration(sqlx::migrate::MigrateError::Dirty(6))),
        "{err:?}"
    );
    assert_eq!(
        recorded(&pool, 6).await,
        Some((0, MYSQL_6_AS_RELEASED.to_owned()))
    );
}

/// MySQL databases are never created: `init` needs an empty one (or one with the schema), and
/// `serve` one with the schema.
#[tokio::test]
async fn mysql_databases_must_be_empty_or_ours() {
    if is_sqlite() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let err = db::connect(&config, OpenMode::MustExist).await.unwrap_err();
    assert!(
        matches!(err, Error::DatabaseUninitialized { .. }),
        "{err:?}"
    );

    // A table of something else: not a database for `init`.
    let pool = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE wp_posts (id BIGINT PRIMARY KEY) ENGINE=InnoDB")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let err = db::connect(&config, OpenMode::CreateIfMissing)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::DatabaseForeign { .. }), "{err:?}");

    // A database that does not exist at all.
    let mut missing = config.clone();
    let mut url = missing.url.clone().unwrap();
    url.set_path("/gono_test_does_not_exist");
    missing.url = Some(url);
    assert!(
        db::connect(&missing, OpenMode::CreateIfMissing)
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sqlite_database_file_is_private() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let config = sqlite_config(dir.path());
    let _pool = db::testing::open(&config).await;
    let mode = std::fs::metadata(&config.path)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");
}

#[test]
fn released_migrations_are_unchanged() {
    for (migrator, released) in [
        (&SQLITE_MIGRATOR, SQLITE_MIGRATIONS),
        (&MYSQL_MIGRATOR, MYSQL_MIGRATIONS),
    ] {
        for &(version, checksum) in released {
            let migration = migrator
                .iter()
                .find(|m| m.version == version)
                .unwrap_or_else(|| panic!("released migration {version} was removed"));
            assert_eq!(
                hex(&migration.checksum),
                checksum,
                "released migration {version} ({}) was modified; add a new migration instead",
                migration.description
            );
        }
    }
}

#[test]
fn migration_versions_are_increasing_and_alike() {
    // Branches developed side by side take migration numbers from ranges of their own, so the
    // numbers may have gaps.
    let sqlite: Vec<i64> = SQLITE_MIGRATOR.iter().map(|m| m.version).collect();
    // The released migrations are contiguous; later ones take the ranges of the work streams
    // that add them (0010 to 0014, 0015 to 0019, 0020 to 0024, ...), with gaps between.
    let released: Vec<i64> = (1..=9).collect();
    assert_eq!(sqlite[..released.len()], released[..]);
    assert!(
        sqlite.windows(2).all(|pair| pair[0] < pair[1]),
        "{sqlite:?}"
    );
    // Every migration exists for both backends, with the same name.
    let describe = |migrator: &sqlx::migrate::Migrator| -> Vec<(i64, String)> {
        migrator
            .iter()
            .map(|m| (m.version, m.description.to_string()))
            .collect()
    };
    assert_eq!(describe(&SQLITE_MIGRATOR), describe(&MYSQL_MIGRATOR));
}

#[tokio::test]
async fn schema_enforces_constraints() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let alice = insert_user(&pool, "alice").await;
    let sqlite = is_sqlite();

    let rejects = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            let result = sqlx::query(sql).bind(alice).execute(&pool).await;
            assert!(result.is_err(), "should be rejected: {sql}");
        }
    };

    // Usernames are unique.
    rejects(
        "INSERT INTO users (id, username, display_name, password_hash, created_at, updated_at, \
         created_via) SELECT id + 1000, username, 'x', 'x', 0, 0, 'cli' FROM users WHERE id = ?",
    )
    .await;
    // Foreign keys are enforced.
    rejects(
        "INSERT INTO app_passwords (id, user_id, token_hash, label, created_at) \
         VALUES (1000, ? + 100, x'0000000000000000000000000000000000000000000000000000000000000000', \
         'orphan', 0)",
    )
    .await;
    // Locks always expire.
    rejects(
        "INSERT INTO locks (token, owner_id, rel_path, shared, deep, created_at, timeout_at) \
         VALUES ('t', ?, 'a', 0, 0, 0, NULL)",
    )
    .await;
    // Ids are named by the code: there is no AUTOINCREMENT to fall back on in MySQL. (SQLite
    // assigns a rowid, which the code never relies on.)
    if !sqlite {
        rejects(
            "INSERT INTO files (owner_id, rel_path, is_dir, etag, mtime_ns) \
             VALUES (?, 'no-id', 0, 'e', 0)",
        )
        .await;
    }

    if sqlite {
        // CHECK constraints and STRICT tables; MySQL 5.7 parses CHECK but does not enforce it,
        // and the code keeps these invariants on every backend.
        // Token hashes are 32-byte SHA-256 digests.
        rejects(
            "INSERT INTO app_passwords (id, user_id, token_hash, label, created_at) \
             VALUES (1000, ?, x'00', 'short', 0)",
        )
        .await;
        // An app password has a token hash, an S3 key an access key id and a sealed secret,
        // never the other's.
        rejects(
            "INSERT INTO app_passwords (id, user_id, kind, label, created_at) \
             VALUES (1000, ?, 'dav', 'x', 0)",
        )
        .await;
        rejects(
            "INSERT INTO app_passwords (id, user_id, kind, token_hash, access_key_id, \
             secret_sealed, label, created_at) \
             VALUES (1000, ?, 's3', zeroblob(32), 'GONOX', x'00', 'x', 0)",
        )
        .await;
        rejects(
            "INSERT INTO app_passwords (id, user_id, kind, access_key_id, label, created_at) \
             VALUES (1000, ?, 's3', 'GONOX', 'x', 0)",
        )
        .await;
        rejects(
            "INSERT INTO app_passwords (id, user_id, kind, token_hash, label, created_at) \
             VALUES (1000, ?, 'ftp', zeroblob(32), 'x', 0)",
        )
        .await;
        // STRICT tables reject values of the wrong type.
        rejects(
            "INSERT INTO files (id, owner_id, rel_path, is_dir, etag, mtime_ns) \
             VALUES (1000, ?, 'a', 0, 'e', 'yesterday')",
        )
        .await;
        // Accounts come from somewhere known, and one waiting for its deletion is disabled.
        rejects(
            "INSERT INTO users (id, username, display_name, password_hash, created_at, \
             updated_at, created_via) VALUES (1000 + ?, 'nobody', 'x', 'x', 0, 0, 'ldap')",
        )
        .await;
        rejects("UPDATE users SET deleting_at = 1 WHERE id = ?").await;
        // Only WeChat identities have a unionid.
        rejects(
            "INSERT INTO external_identities (id, user_id, provider, realm, subject, unionid, \
             label, created_at, last_seen_at) \
             VALUES (1000, ?, 'google', 'https://accounts.google.com', '1', 'u', '', 0, 0)",
        )
        .await;
        rejects(
            "INSERT INTO external_identities (id, user_id, provider, realm, subject, label, \
             created_at, last_seen_at) VALUES (1000, ?, 'facebook', 'x', '1', '', 0, 0)",
        )
        .await;
    } else {
        // Strict mode rejects values of the wrong type and values too long for their column.
        rejects(
            "INSERT INTO files (id, owner_id, rel_path, is_dir, etag, mtime_ns) \
             VALUES (1000, ?, 'a', 0, 'e', 'yesterday')",
        )
        .await;
        rejects(
            "INSERT INTO users (id, username, display_name, password_hash, created_at, \
             updated_at, created_via) VALUES (1000 + ?, REPEAT('a', 65), 'x', 'x', 0, 0, 'cli')",
        )
        .await;
    }

    // S3 metadata belongs to an existing file.
    let object = insert_file(&pool, alice, "object.bin", false).await;
    rejects("INSERT INTO object_meta (file_id, user_meta, tags) VALUES (? + 100, '{}', '{}')")
        .await;
    if sqlite {
        // A checksum has an algorithm and a value.
        rejects(
            "INSERT INTO object_meta (file_id, checksum_algorithm) \
             SELECT id, 'CRC32' FROM files WHERE owner_id = ?",
        )
        .await;
    }
    sqlx::query(
        "INSERT INTO object_meta (file_id, public_read, user_meta, tags) VALUES (?, 1, '{}', '{}')",
    )
    .bind(object)
    .execute(&pool)
    .await
    .unwrap();

    let mut tx = db::begin_immediate(&pool).await.unwrap();
    let app_password = db::next_id(&mut tx, "app_passwords").await.unwrap();
    sqlx::query(
        "INSERT INTO app_passwords (id, user_id, token_hash, label, created_at) \
         VALUES (?, ?, ?, 'laptop', 0)",
    )
    .bind(app_password)
    .bind(alice)
    .bind(vec![0u8; 32])
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Scope permissions are limited to 'view' and 'full' (by CHECK in SQLite, by the code's
    // `Permission` everywhere).
    let permissions: &[(&str, bool)] = if sqlite {
        &[
            ("view", true),
            ("full", true),
            ("admin", false),
            ("VIEW", false),
        ]
    } else {
        &[("view", true), ("full", true)]
    };
    for &(permission, ok) in permissions {
        let result = sqlx::query(
            "INSERT INTO app_password_scopes (app_password_id, mount_path, storage_path, \
             permission) VALUES (?, ?, '', ?)",
        )
        .bind(app_password)
        .bind(permission)
        .bind(permission)
        .execute(&pool)
        .await;
        assert_eq!(result.is_ok(), ok, "permission {permission:?}");
    }
    // Mount paths are unique per app password, also on MySQL, which keys them by digest.
    let duplicate = sqlx::query(
        "INSERT INTO app_password_scopes (app_password_id, mount_path, storage_path, permission) \
         VALUES (?, 'view', 'x', 'full')",
    )
    .bind(app_password)
    .execute(&pool)
    .await;
    assert!(duplicate.is_err());

    // Deleting a user removes everything that belongs to them.
    insert_file(&pool, alice, "", true).await;
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    for table in [
        "app_passwords",
        "app_password_scopes",
        "files",
        "object_meta",
    ] {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        let remaining: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            remaining, 0,
            "{table} should be empty after deleting the user"
        );
    }
}

#[tokio::test]
async fn rel_path_ranges_select_exactly_the_subtree() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let alice = insert_user(&pool, "alice").await;

    let paths = [
        "", "a", "a/b", "a/b/c", "a/_", "a/%", "A", "A/b", "a_b", "a%", "a.b", "ab", "a0", "b",
        // Differ from "a" only by trailing spaces: MySQL's utf8mb4_bin would call them equal.
        "a ", "a  ", "a /b",
    ];
    for path in paths {
        insert_file(&pool, alice, path, false).await;
    }

    // Paths that differ only in case or trailing spaces are distinct rows (BINARY collation,
    // VARBINARY in MySQL).
    for (path, matches) in [("A", 1), ("a", 1), ("a ", 1), ("a  ", 1)] {
        let found: Vec<Text> =
            sqlx::query_scalar("SELECT rel_path FROM files WHERE owner_id = ? AND rel_path = ?")
                .bind(alice)
                .bind(path)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(found.len(), matches, "{path:?}");
        assert_eq!(&*found[0], path);
    }

    let (lower, upper) = meta::descendant_bounds("a").unwrap();
    let subtree: Vec<Text> = sqlx::query_scalar(
        "SELECT rel_path FROM files WHERE owner_id = ? AND rel_path >= ? AND rel_path < ? \
         ORDER BY rel_path",
    )
    .bind(alice)
    .bind(&lower)
    .bind(&upper)
    .fetch_all(&pool)
    .await
    .unwrap();
    let subtree: Vec<&str> = subtree.iter().map(|path| &**path).collect();
    assert_eq!(subtree, ["a/%", "a/_", "a/b", "a/b/c"]);

    // The range scan is served by the (owner_id, rel_path) index.
    match Backend::of(&pool) {
        Backend::Sqlite => {
            let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
                "EXPLAIN QUERY PLAN SELECT rel_path FROM files \
                 WHERE owner_id = ? AND rel_path >= ? AND rel_path < ?",
            )
            .bind(alice)
            .bind(&lower)
            .bind(&upper)
            .fetch_all(&pool)
            .await
            .unwrap();
            assert!(
                plan.iter()
                    .any(|(_, _, _, detail)| detail.contains("USING COVERING INDEX")
                        || detail.contains("USING INDEX")),
                "{plan:?}"
            );
        }
        Backend::MySql => {
            // With so few rows MySQL might prefer a scan; ask for the index's use.
            let plan = sqlx::query(
                "EXPLAIN SELECT rel_path FROM files FORCE INDEX (files_owner_rel_path) \
                 WHERE owner_id = ? AND rel_path >= ? AND rel_path < ?",
            )
            .bind(alice)
            .bind(&lower)
            .bind(&upper)
            .fetch_one(&pool)
            .await
            .unwrap();
            let kind: Text = plan.try_get("type").unwrap();
            let key: Option<Text> = plan.try_get("key").unwrap();
            assert_eq!(&*kind, "range");
            assert_eq!(key.as_deref(), Some("files_owner_rel_path"));
        }
    }
}

#[tokio::test]
async fn instance_id_is_generated_once() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let id = gono_server_core::settings::instance_id(&pool)
        .await
        .unwrap();
    assert_eq!(id.len(), 12, "{id}");
    assert!(id.starts_with("oc"), "{id}");
    assert!(
        id.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    );
    db::migrate(&pool).await.unwrap();
    assert_eq!(
        gono_server_core::settings::instance_id(&pool)
            .await
            .unwrap(),
        id
    );
}

#[tokio::test]
async fn initial_admin_is_created_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;

    let username = Username::new("admin").unwrap();
    let phc = password::hash(&SecretString::from("correct horse".to_owned())).unwrap();
    users::create_initial_admin(&pool, &username, "Admin", &phc)
        .await
        .expect("first admin");

    let (Flag(is_admin), Flag(enabled), stored_hash, via): (Flag, Flag, String, String) =
        sqlx::query_as(
            "SELECT is_admin, enabled, password_hash, created_via FROM users WHERE username = ?",
        )
        .bind("admin")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(is_admin && enabled);
    assert_eq!(stored_hash, phc);
    assert_eq!(via, "cli", "the first admin is made with the command line");

    let other = Username::new("mallory").unwrap();
    let err = users::create_initial_admin(&pool, &other, "Mallory", &phc)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::AlreadyInitialized), "{err:?}");
    assert_eq!(users::count(&pool).await.unwrap(), 1);
}

/// Ids come from `id_sequences`: deleting the newest rows and reopening the database (MySQL
/// 5.7 forgets an AUTO_INCREMENT counter on restart) never hands their ids out again.
#[tokio::test]
async fn ids_are_never_reused() {
    let dir = tempfile::tempdir().unwrap();
    let config = db::testing::config(dir.path()).await;
    let pool = db::testing::open(&config).await;
    let first = insert_user(&pool, "first").await;
    let second = insert_user(&pool, "second").await;
    let file = insert_file(&pool, first, "", true).await;
    assert!(second > first);
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(second)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM files WHERE id = ?")
        .bind(file)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let reopened = db::connect(&config, OpenMode::MustExist).await.unwrap();
    let third = insert_user(&reopened, "third").await;
    assert_eq!(third, second + 1);
    assert_eq!(insert_file(&reopened, first, "", true).await, file + 1);

    // A rolled back transaction gives its ids back: nobody saw them.
    let mut tx = db::begin_immediate(&reopened).await.unwrap();
    let unused = db::next_id(&mut tx, "users").await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(insert_user(&reopened, "fourth").await, unused);
}
