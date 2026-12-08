//! Quotas against a real database (SQLite, or MySQL with `GONO_TEST_MYSQL_URL`, see
//! `db::testing`): usage kept with the metadata, unfinished uploads, where a quota comes from,
//! grace periods and their notices, the lapse of file services (D18), and cleanup plans.

use std::sync::{Arc, LazyLock};

use gono_server_core::{
    RelPath, Username,
    audit::Actor,
    config::QuotaConfig,
    db::{self, Pool, Text},
    entitlements::{self, NewGrant, Source as GrantSource},
    meta::{DiskStat, MetaStore},
    products::Products,
    quota::{self, DAY_SECS, Quotas, Reason, Source, Upload},
    s3::{self, BucketName, UploadPart},
    services::Services,
    uploads,
    users::{self, NewUser},
};

const NOW: i64 = 1_800_000_000;
const GB: u64 = 1_000_000_000;

static REGISTRY: LazyLock<Arc<Products>> = LazyLock::new(|| {
    Arc::new(
        Products::from_toml(
            r#"
[products.drive]
name = "Drive"
class = "licence-only"
services = ["files", "webdav"]

[products.drive.tiers.small]
rank = 1
quota = "50 GB"

[products.drive.tiers.large]
rank = 2
quota = "200 GB"

[products.drive.plans.small-month]
tier = "small"
months = 1

[products.drive.plans.large-month]
tier = "large"
months = 1

[products.app]
name = "App"
class = "licence-only"

[products.app.plans.month]
months = 1
"#,
        )
        .unwrap(),
    )
});

struct Fixture {
    _dir: tempfile::TempDir,
    pool: Pool,
    store: MetaStore,
    alice: i64,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    let alice = add_user(&pool, "alice").await;
    let store = MetaStore::new(pool.clone());
    store
        .adopt(alice, &[(RelPath::root(), dir_stat())])
        .await
        .unwrap();
    Fixture {
        _dir: dir,
        pool,
        store,
        alice,
    }
}

fn quotas(pool: &Pool, default: Option<u64>) -> Quotas {
    Quotas::new(
        pool.clone(),
        Arc::clone(&REGISTRY),
        QuotaConfig {
            default,
            grace_days: 365,
        },
    )
}

async fn add_user(pool: &Pool, name: &str) -> i64 {
    let username = Username::new(name).unwrap();
    users::create(
        pool,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: "x",
            is_admin: false,
            services: Services::ALL,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

fn p(path: &str) -> RelPath {
    RelPath::parse(path).unwrap()
}

fn dir_stat() -> DiskStat {
    DiskStat {
        is_dir: true,
        mtime_ns: 1,
        size: 0,
    }
}

fn file_stat(size: u64, mtime_ns: i64) -> DiskStat {
    DiskStat {
        is_dir: false,
        mtime_ns,
        size,
    }
}

async fn files(pool: &Pool, user: i64) -> u64 {
    quota::usage(pool, user).await.unwrap().files
}

async fn grant(pool: &Pool, user: i64, plan: &str, now: i64) {
    let (product, plan) = REGISTRY.plan("drive", plan).unwrap();
    entitlements::grant(
        pool,
        &REGISTRY,
        user,
        &NewGrant::of(product, plan, GrantSource::Admin, Actor::Cli),
        now,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn usage_follows_every_write_and_delete() {
    let f = fixture().await;
    let (store, alice) = (&f.store, f.alice);
    assert_eq!(files(&f.pool, alice).await, 0);

    store
        .record_write(alice, &p("a"), file_stat(100, 1), None)
        .await
        .unwrap();
    store.record_mkdir(alice, &p("d"), 1).await.unwrap();
    store
        .record_write(alice, &p("d/b"), file_stat(50, 2), None)
        .await
        .unwrap();
    assert_eq!(files(&f.pool, alice).await, 150);

    // Replacing a file counts the difference.
    store
        .record_write(alice, &p("a"), file_stat(30, 3), None)
        .await
        .unwrap();
    assert_eq!(files(&f.pool, alice).await, 80);

    // A copy adds its files, a move changes nothing.
    store
        .record_copy(
            alice,
            &p("d"),
            &p("e"),
            &[(RelPath::root(), dir_stat()), (p("b"), file_stat(50, 2))],
        )
        .await
        .unwrap();
    assert_eq!(files(&f.pool, alice).await, 130);
    store
        .record_move(alice, &p("e"), &p("f"), dir_stat())
        .await
        .unwrap();
    assert_eq!(files(&f.pool, alice).await, 130);

    // Deleting a folder frees its files.
    store.record_delete(alice, &p("f")).await.unwrap();
    assert_eq!(files(&f.pool, alice).await, 80);

    // Reconciling with the disk sets it exactly.
    store
        .reconcile(
            alice,
            &RelPath::root(),
            &[],
            &[
                (p("a"), file_stat(30, 3)),
                (p("d"), dir_stat()),
                (p("d/b"), file_stat(500, 9)),
            ],
            false,
        )
        .await
        .unwrap();
    assert_eq!(files(&f.pool, alice).await, 530);

    // A recount puts back what the rows say.
    sqlx::query("UPDATE storage_usage SET file_bytes = 7 WHERE user_id = ?")
        .bind(alice)
        .execute(&f.pool)
        .await
        .unwrap();
    let recounted = quota::recount(&f.pool, None).await.unwrap();
    assert_eq!(recounted.len(), 1);
    assert_eq!(
        (
            recounted[0].user_id,
            recounted[0].before,
            recounted[0].after
        ),
        (alice, 7, 530)
    );
    assert_eq!(files(&f.pool, alice).await, 530);
    assert!(
        quota::recount(&f.pool, Some(alice))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn unfinished_uploads_count() {
    let f = fixture().await;
    let alice = f.alice;
    assert!(
        uploads::create(&f.pool, alice, "web-1", None, Some(300), NOW)
            .await
            .unwrap()
    );
    assert!(
        uploads::add_bytes(&f.pool, alice, "web-1", 120)
            .await
            .unwrap()
    );
    assert!(
        uploads::add_bytes(&f.pool, alice, "web-1", -20)
            .await
            .unwrap()
    );
    assert_eq!(
        uploads::set_bytes(&f.pool, alice, "web-1", 100)
            .await
            .unwrap(),
        Some(100)
    );

    let folder = f.store.record_mkdir(alice, &p("bucket"), 1).await.unwrap();
    let bucket = s3::create_bucket(
        &f.pool,
        alice,
        &BucketName::new("photos").unwrap(),
        folder.id,
    )
    .await
    .unwrap();
    let upload = s3::create_upload(&f.pool, bucket.id, "big.bin", "{}", NOW, NOW + DAY_SECS)
        .await
        .unwrap();
    for (number, size) in [(1, 40), (2, 2)] {
        let part = UploadPart {
            part_number: number,
            file_name: format!("{number}.x"),
            etag: "0".repeat(32),
            size,
            uploaded_at: NOW,
            checksum: None,
        };
        s3::record_part(&f.pool, &upload, &part, NOW + DAY_SECS)
            .await
            .unwrap();
    }
    assert_eq!(quota::upload_bytes(&f.pool, alice).await.unwrap(), 142);
    let usage = quota::usage(&f.pool, alice).await.unwrap();
    assert_eq!((usage.files, usage.uploads, usage.total()), (0, 142, 142));

    // Uploads count towards a quota only.
    let unlimited = quotas(&f.pool, None);
    assert_eq!(unlimited.room(alice, NOW).await.unwrap().used, 0);
    let limited = quotas(&f.pool, Some(1_000));
    let room = limited.room(alice, NOW).await.unwrap();
    assert_eq!((room.used, room.limit), (142, Some(1_000)));
}

#[tokio::test]
async fn the_quota_is_the_largest_and_an_admins_wins() {
    let f = fixture().await;
    let alice = f.alice;
    assert_eq!(
        quotas(&f.pool, None).limit(alice, NOW).await.unwrap(),
        quota::Limit::UNLIMITED
    );
    let quotas = quotas(&f.pool, Some(100 * GB));
    let limit = quotas.limit(alice, NOW).await.unwrap();
    assert_eq!(
        (limit.bytes, limit.source),
        (Some(100 * GB), Source::Default)
    );

    // A tier's quota counts while its plan runs, and only when larger than the default.
    grant(&f.pool, alice, "small-month", NOW).await;
    let limit = quotas.limit(alice, NOW).await.unwrap();
    assert_eq!(limit.bytes, Some(100 * GB), "the default is larger");
    grant(&f.pool, alice, "large-month", NOW).await;
    let limit = quotas.limit(alice, NOW + DAY_SECS).await.unwrap();
    assert_eq!(
        (limit.bytes, limit.source),
        (
            Some(200 * GB),
            Source::Tier {
                product: "drive".to_owned(),
                tier: "large".to_owned()
            }
        )
    );
    // After every plan ended, the default again.
    let later = NOW + 100 * DAY_SECS;
    assert_eq!(
        quotas.limit(alice, later).await.unwrap().source,
        Source::Default
    );

    // An admin's quota wins, however small.
    quota::set_own(
        &f.pool,
        alice,
        Some(GB),
        Actor::Admin,
        None,
        Some("root"),
        NOW,
    )
    .await
    .unwrap();
    let status = quotas.status(alice, NOW + DAY_SECS).await.unwrap();
    assert_eq!(
        (status.limit.bytes, status.limit.source),
        (Some(GB), Source::Own)
    );
    assert_eq!(status.own, Some(GB));
    quota::set_own(&f.pool, alice, None, Actor::Cli, None, None, NOW)
        .await
        .unwrap();
    assert_eq!(
        quotas.limit(alice, NOW + DAY_SECS).await.unwrap().bytes,
        Some(200 * GB)
    );
    let kinds: Vec<Text> = sqlx::query_scalar(
        "SELECT kind FROM audit_log WHERE user_id = ? AND kind = 'quota.set' ORDER BY id",
    )
    .bind(alice)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(kinds.len(), 2);
}

#[tokio::test]
async fn grace_periods_start_tell_and_end() {
    let f = fixture().await;
    let alice = f.alice;
    let quotas = quotas(&f.pool, Some(1_000));
    f.store
        .record_write(alice, &p("a"), file_stat(900, 1), None)
        .await
        .unwrap();
    let reviewed = quota::review(&quotas, NOW, 100).await.unwrap();
    assert_eq!((reviewed.started, reviewed.notices.len()), (0, 0));

    // Over the quota: read-only, and told at once.
    f.store
        .record_write(alice, &p("b"), file_stat(300, 2), None)
        .await
        .unwrap();
    let room = quotas.room(alice, NOW).await.unwrap();
    assert!(room.over() && !room.admits(0, 0));
    let reviewed = quota::review(&quotas, NOW, 100).await.unwrap();
    assert_eq!(reviewed.started, 1);
    let notice = &reviewed.notices[0];
    assert_eq!((notice.user_id, notice.day), (alice, 0));
    assert_eq!(notice.username, "alice");
    assert_eq!(notice.grace.reason, Reason::Quota);
    assert_eq!(notice.grace.ends_at, NOW + 365 * DAY_SECS);
    assert_eq!(notice.room.used, 1_200);
    quota::noticed(&f.pool, alice, notice.grace.since, notice.day)
        .await
        .unwrap();

    // Nothing more until the next day of the schedule.
    let reviewed = quota::review(&quotas, NOW + 29 * DAY_SECS, 100)
        .await
        .unwrap();
    assert!(reviewed.notices.is_empty());
    let reviewed = quota::review(&quotas, NOW + 31 * DAY_SECS, 100)
        .await
        .unwrap();
    assert_eq!(reviewed.notices[0].day, 30);
    // A missed notice is not sent late: only the latest due one.
    let reviewed = quota::review(&quotas, NOW + 200 * DAY_SECS, 100)
        .await
        .unwrap();
    assert_eq!(reviewed.notices[0].day, 180);
    quota::noticed(&f.pool, alice, NOW, 180).await.unwrap();
    let status = quotas.status(alice, NOW + 200 * DAY_SECS).await.unwrap();
    assert!(status.read_only());
    assert_eq!(status.grace.unwrap().since, NOW);

    let over = quota::over(&f.pool, 365, false, NOW + 200 * DAY_SECS)
        .await
        .unwrap();
    assert_eq!((over.len(), over[0].file_bytes), (1, 1_200));
    assert!(
        quota::over(&f.pool, 365, true, NOW + 200 * DAY_SECS)
            .await
            .unwrap()
            .is_empty()
    );

    // Fitting again ends it.
    f.store.record_delete(alice, &p("b")).await.unwrap();
    let reviewed = quota::review(&quotas, NOW + 201 * DAY_SECS, 100)
        .await
        .unwrap();
    assert_eq!((reviewed.cleared, reviewed.notices.len()), (1, 0));
    assert!(
        quotas
            .status(alice, NOW + 201 * DAY_SECS)
            .await
            .unwrap()
            .grace
            .is_none()
    );
}

#[tokio::test]
async fn lapsed_file_services_start_a_grace_period() {
    let f = fixture().await;
    let alice = f.alice;
    let quotas = quotas(&f.pool, None);
    f.store
        .record_write(alice, &p("a"), file_stat(10, 1), None)
        .await
        .unwrap();
    grant(&f.pool, alice, "small-month", NOW).await;
    // While the plan runs, or while an admin keeps a file service on, nothing happens.
    let after = NOW + 40 * DAY_SECS;
    assert_eq!(quota::review(&quotas, NOW, 100).await.unwrap().started, 0);
    assert_eq!(quota::review(&quotas, after, 100).await.unwrap().started, 0);

    let username = Username::new("alice").unwrap();
    users::set_services(&f.pool, &username, Services::NONE)
        .await
        .unwrap();
    let reviewed = quota::review(&quotas, after, 100).await.unwrap();
    assert_eq!(reviewed.started, 1);
    assert_eq!(reviewed.notices[0].grace.reason, Reason::Service);

    // A cleanup after its end takes every file.
    let ended = after + 366 * DAY_SECS;
    let plan = quota::plan_cleanup(&quotas, alice, ended)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.target, 0);
    assert_eq!(plan.files.len(), 1);

    // A renewal ends it, before the janitor's next review: a cleanup reviews the account
    // first and finds nothing to delete.
    grant(&f.pool, alice, "small-month", ended).await;
    assert!(
        quota::plan_cleanup(&quotas, alice, ended + 1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        quotas
            .status(alice, ended + 1)
            .await
            .unwrap()
            .grace
            .is_none()
    );
    let reviewed = quota::review(&quotas, ended + 2, 100).await.unwrap();
    assert_eq!((reviewed.started, reviewed.cleared), (0, 0));
}

/// A cleanup plans from the account as it is, not from the reason the janitor stored: an
/// account whose file services lapsed and that renewed a smaller tier since keeps what fits.
#[tokio::test]
async fn cleanups_review_the_account_first() {
    let f = fixture().await;
    let alice = f.alice;
    let quotas = quotas(&f.pool, None);
    for (name, size, mtime) in [("old", 30 * GB, 10), ("new", 30 * GB, 20)] {
        f.store
            .record_write(alice, &p(name), file_stat(size, mtime), None)
            .await
            .unwrap();
    }
    let username = Username::new("alice").unwrap();
    users::set_services(&f.pool, &username, Services::NONE)
        .await
        .unwrap();
    grant(&f.pool, alice, "large-month", NOW).await;
    let after = NOW + 40 * DAY_SECS;
    let reviewed = quota::review(&quotas, after, 100).await.unwrap();
    assert_eq!(reviewed.notices[0].grace.reason, Reason::Service);
    // The small tier opens the files again, with 50 GB: the stored reason would take all.
    let ended = after + 366 * DAY_SECS;
    grant(&f.pool, alice, "small-month", ended).await;
    let plan = quota::plan_cleanup(&quotas, alice, ended + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((plan.grace.reason, plan.target), (Reason::Quota, 50 * GB));
    assert_eq!(plan.grace.since, after, "the grace period goes on");
    let names: Vec<String> = plan
        .files
        .iter()
        .map(|file| file.rel_path.to_string())
        .collect();
    assert_eq!(names, ["/old"]);
}

#[tokio::test]
async fn granted_file_services_close_with_their_plan() {
    let f = fixture().await;
    let alice = f.alice;
    let quotas = quotas(&f.pool, None);
    f.store
        .record_write(alice, &p("a"), file_stat(10, 1), None)
        .await
        .unwrap();
    // No switch of the admin: only the plan opens the file services.
    let username = Username::new("alice").unwrap();
    users::set_services(&f.pool, &username, Services::NONE)
        .await
        .unwrap();
    grant(&f.pool, alice, "small-month", NOW).await;
    assert!(users::get(&f.pool, &username).await.unwrap().services.files);
    assert_eq!(quota::review(&quotas, NOW, 100).await.unwrap().started, 0);

    // A review after the plan ended reads the grants as they are then, without the server's job.
    let after = NOW + 40 * DAY_SECS;
    let reviewed = quota::review(&quotas, after, 100).await.unwrap();
    assert_eq!(reviewed.started, 1);
    assert_eq!(reviewed.notices[0].grace.reason, Reason::Service);
    assert!(!users::get(&f.pool, &username).await.unwrap().services.files);
}

#[tokio::test]
async fn cleanups_take_uploads_then_the_oldest_files() {
    let f = fixture().await;
    let alice = f.alice;
    let quotas = quotas(&f.pool, Some(1_000));
    for (name, size, mtime) in [
        ("new", 400, 30),
        ("old", 300, 10),
        ("mid", 500, 20),
        ("empty", 0, 1),
    ] {
        f.store
            .record_write(alice, &p(name), file_stat(size, mtime), None)
            .await
            .unwrap();
    }
    uploads::create(&f.pool, alice, "web-1", None, None, NOW)
        .await
        .unwrap();
    uploads::add_bytes(&f.pool, alice, "web-1", 50)
        .await
        .unwrap();
    quota::review(&quotas, NOW, 100).await.unwrap();
    assert!(
        quota::plan_cleanup(&quotas, alice, NOW + DAY_SECS)
            .await
            .unwrap()
            .is_none()
    );

    let ended = NOW + 365 * DAY_SECS;
    let plan = quota::plan_cleanup(&quotas, alice, ended)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((plan.used, plan.target), (1_250, 1_000));
    assert_eq!(
        plan.uploads,
        [Upload::Session {
            upload_id: "web-1".to_owned(),
            bytes: 50
        }]
    );
    // 1 200 bytes of files: the oldest goes, the empty file stays.
    let names: Vec<String> = plan
        .files
        .iter()
        .map(|file| file.rel_path.to_string())
        .collect();
    assert_eq!(names, ["/old"]);
    assert_eq!(plan.freed(), 350);

    quota::record_cleanup(&f.pool, alice, 1, 1, 350, ended)
        .await
        .unwrap();
    let details: Vec<Text> = sqlx::query_scalar(
        "SELECT details FROM audit_log WHERE user_id = ? AND kind = 'quota.cleaned'",
    )
    .bind(alice)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(details.len(), 1);
    assert!(details[0].0.contains("\"bytes\":350"));
}

#[test]
fn the_storage_plans_template_is_valid() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../templates/storage-plans/gono-cloud.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let (quota_part, rest) = text.split_once("\n[products.").unwrap();
    let products = format!("[products.{}", rest.split("\n[pages]").next().unwrap());
    let registry = Products::from_toml(&products).unwrap();
    let product = registry.find("my-drive").unwrap();
    let sizes: Vec<Option<u64>> = product.tiers.iter().map(|tier| tier.quota).collect();
    assert_eq!(sizes, [Some(50 * GB), Some(200 * GB), Some(1_000 * GB)]);
    assert!(product.sale.is_some());
    // The plans sell room, not access: a lapse leaves the files read-only (D14), not closed.
    assert!(product.services.is_empty());

    #[derive(serde::Deserialize)]
    struct File {
        quota: QuotaConfig,
    }
    let quota_part = quota_part.split_once("[quota]").unwrap().1;
    let file: File = toml::from_str(&format!("[quota]{quota_part}")).unwrap();
    assert_eq!(
        (file.quota.default, file.quota.grace_days),
        (Some(5 * GB), 365)
    );
}
