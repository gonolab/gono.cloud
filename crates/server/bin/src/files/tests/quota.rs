//! Quotas in the web file UI, on the account page and in the janitor's notices.

use std::sync::Arc;

use axum::{body::Body, http::StatusCode};
use gono_server_core::{Username, audit::Actor, db, quota, users};

use super::{Browser, ORIGIN, fixture, multipart};
use crate::{
    janitor::{Janitor, QuotaReview},
    mail::MemoryMailer,
};

const DAY: i64 = 86_400;

async fn alice(state: &crate::app::AppState) -> i64 {
    users::get(&state.db, &Username::new("alice").unwrap())
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn the_file_ui_keeps_to_the_quota() {
    let f = fixture().await;
    let alice = alice(&f.state).await;
    quota::set_own(&f.state.db, alice, Some(10), Actor::Cli, None, None, 0)
        .await
        .unwrap();
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let headers = [("Origin", ORIGIN), ("X-Gono-CSRF", csrf.as_str())];
    let reply = browser
        .send("PUT", "/apps/files/a.txt", &headers, Body::from("123456"))
        .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let reply = browser
        .send("PUT", "/apps/files/b.txt", &headers, Body::from("12345"))
        .await;
    assert_eq!(reply.status, StatusCode::INSUFFICIENT_STORAGE);

    // A form upload that does not fit says why.
    let (kind, body) = multipart(&[("csrf", None, &csrf), ("file", Some("c.txt"), "12345")]);
    let uploaded = browser
        .send(
            "POST",
            "/apps/files/?upload",
            &[("Content-Type", &kind), ("Origin", ORIGIN)],
            Body::from(body),
        )
        .await;
    assert_eq!(uploaded.location(), "/apps/files/?error=storage");
    let page = browser.get(uploaded.location()).await.text();
    assert!(page.contains("quota or the server"), "{page}");
    assert!(page.contains("6 B of 10 B used"), "{page}");
    assert!(!page.contains("Over the quota"), "{page}");

    // Over the quota after a downgrade: the sidebar says what still works.
    quota::set_own(&f.state.db, alice, Some(5), Actor::Cli, None, None, 0)
        .await
        .unwrap();
    let page = browser.get("/apps/files/").await.text();
    assert!(page.contains("6 B of 5 B used"), "{page}");
    assert!(page.contains("Over the quota: files can be read"), "{page}");
}

#[tokio::test]
async fn the_account_page_and_the_janitor_tell_of_the_grace_period() {
    let f = fixture().await;
    let alice = alice(&f.state).await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let page = browser.get("/account/").await.text();
    assert!(page.contains("id=\"storage\""), "{page}");
    assert!(page.contains("No limit"), "{page}");

    let device = f.device.clone();
    browser.dav(&device, "PUT", "a.txt", "1234567890").await;
    sqlx::query("UPDATE users SET email = 'alice@example.com' WHERE id = ?")
        .bind(alice)
        .execute(&f.state.db)
        .await
        .unwrap();
    quota::set_own(&f.state.db, alice, Some(4), Actor::Cli, None, None, 0)
        .await
        .unwrap();

    let mailer = Arc::new(MemoryMailer::default());
    let quotas = f.state.dav.fs().quotas().unwrap().clone();
    let janitor = Janitor {
        db: f.state.db.clone(),
        uploads: f.state.uploads.clone(),
        s3: None,
        layout: f.state.dav.fs().layout().clone(),
        deleted_retention_secs: 7 * DAY,
        billing_retention_years: 10,
        reminders: None,
        quota: Some(QuotaReview {
            quotas,
            mailer: Some(mailer.clone()),
            base_url: ORIGIN.parse().unwrap(),
            utc_offset: 8 * 3600,
        }),
        deletions: None,
    };
    janitor.run_once().await;
    let sent = mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "alice@example.com");
    assert!(
        sent[0].subject.contains("over its storage quota"),
        "{}",
        sent[0].subject
    );
    assert!(
        sent[0]
            .text
            .contains("stores 10 B, more than its quota of 4 B"),
        "{}",
        sent[0].text
    );
    assert!(
        sent[0].text.contains("超出了 4 B 的配额"),
        "{}",
        sent[0].text
    );
    assert!(
        sent[0].text.contains("https://cloud.example.com/account/"),
        "{}",
        sent[0].text
    );
    // Told once.
    janitor.run_once().await;
    assert_eq!(mailer.sent().len(), 1);

    let page = browser.get("/account/").await.text();
    assert!(page.contains("10 B"), "{page}");
    assert!(page.contains("set by an administrator"), "{page}");
    assert!(
        page.contains("Your account stores more than its quota, so it is read-only"),
        "{page}"
    );

    // The account API of the mini program and of devices carry it too.
    let status = crate::files::account::storage::status(&f.state, alice, db::unix_now())
        .await
        .unwrap();
    let json = crate::files::account::storage::json(&status, db::unix_now());
    assert_eq!(json["used"], 10);
    assert_eq!(json["quota"], 4);
    assert_eq!(json["read_only"], true);
    assert_eq!(json["source"]["kind"], "admin");
    assert_eq!(json["grace"]["reason"], "quota");
    assert_eq!(json["grace"]["ended"], false);

    // Deleting enough ends it.
    browser.dav(&device, "DELETE", "a.txt", "").await;
    janitor.run_once().await;
    let page = browser.get("/account/").await.text();
    assert!(!page.contains("read-only"), "{page}");
}
