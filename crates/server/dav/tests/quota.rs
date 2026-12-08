//! The quota of an account behind dav-server: writes that do not fit are refused with `507`
//! before their content is kept, an account over its quota may only read, move and delete, and
//! PROPFIND reports what is used and left.

mod common;

use common::{Harness, dav};
use gono_server_core::{audit::Actor, quota};

/// Gives the test user a quota of `bytes`.
async fn limit(h: &Harness, bytes: u64) {
    quota::set_own(&h.pool, h.owner, Some(bytes), Actor::Cli, None, None, 0)
        .await
        .unwrap();
}

async fn used(h: &Harness) -> u64 {
    quota::usage(&h.pool, h.owner).await.unwrap().files
}

#[tokio::test]
async fn writes_must_fit_the_quota() {
    let h = Harness::new().await;
    let full = h.full();
    limit(&h, 10).await;
    h.put(&full, "a.txt", "123456").await.expect(201);
    assert_eq!(used(&h).await, 6);

    // Five more bytes do not fit; nothing of them is kept.
    h.put(&full, "b.txt", "12345").await.expect(507);
    assert!(!h.disk("b.txt").exists());
    assert_eq!(used(&h).await, 6);

    // Replacing a file frees what it held: 9 bytes over 6 fit a quota of 10.
    h.put(&full, "a.txt", "123456789").await.expect(204);
    assert_eq!(used(&h).await, 9);
    h.put(&full, "c.txt", "1").await.expect(201);
    assert_eq!(used(&h).await, 10);

    // A copy is a write too.
    h.send(
        &full,
        "COPY",
        "c.txt",
        &[("Destination", &Harness::url("d.txt"))],
        "",
    )
    .await
    .expect(507);
    assert!(!h.disk("d.txt").exists());

    // An empty file and a folder still fit at the quota.
    h.put(&full, "empty.txt", "").await.expect(201);
    h.mkcol(&full, "folder").await.expect(201);

    // PROPFIND tells what is used and left.
    let response = h
        .send(
            &full,
            "PROPFIND",
            "",
            &[("Depth", "0")],
            r#"<?xml version="1.0"?><d:propfind xmlns:d="DAV:"><d:prop>
                <d:quota-used-bytes/><d:quota-available-bytes/></d:prop></d:propfind>"#,
        )
        .await;
    let mut all = response.multistatus();
    let props = all.remove(Harness::url("").trim_end_matches('/')).unwrap();
    assert_eq!(props[&dav("quota-used-bytes")], (200, "10".to_owned()));
    assert_eq!(props[&dav("quota-available-bytes")], (200, "0".to_owned()));
}

#[tokio::test]
async fn an_account_over_its_quota_only_reads_moves_and_deletes() {
    let h = Harness::new().await;
    let full = h.full();
    h.put(&full, "a.txt", "1234567890").await.expect(201);
    h.put(&full, "b.txt", "12345").await.expect(201);
    // A downgrade: 15 bytes stored, 10 allowed.
    limit(&h, 10).await;

    h.put(&full, "c.txt", "").await.expect(507);
    h.mkcol(&full, "folder").await.expect(507);
    h.put(&full, "b.txt", "1").await.expect(507);

    h.send(&full, "GET", "a.txt", &[], "").await.expect(200);
    h.send(
        &full,
        "MOVE",
        "a.txt",
        &[("Destination", &Harness::url("moved.txt"))],
        "",
    )
    .await
    .expect(201);
    h.send(&full, "DELETE", "b.txt", &[], "").await.expect(204);
    assert_eq!(used(&h).await, 10);

    // At the quota again, it may write what fits.
    h.put(&full, "c.txt", "").await.expect(201);
    h.put(&full, "d.txt", "1").await.expect(507);
}

#[tokio::test]
async fn without_a_quota_nothing_is_refused() {
    let h = Harness::new().await;
    let full = h.full();
    h.put(&full, "a.txt", "1234567890").await.expect(201);
    assert_eq!(used(&h).await, 10);
    let space = h.fs.usage(h.owner).await.unwrap();
    assert_eq!((space.used, space.quota), (10, None));
}
