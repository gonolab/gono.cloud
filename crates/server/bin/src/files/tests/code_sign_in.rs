//! Signing in and signing up with a mailed code (`[sign_in] email_code`, `email_signup`),
//! through the router, with the in-memory mailer.

use std::sync::Arc;

use axum::http::StatusCode;
use gono_server_core::{
    Username, audit, db,
    devices::{EndpointId, NewDevice},
    login_flows, users,
};
use secrecy::ExposeSecret as _;

use super::{Browser, Fixture, enrolled_alice, fixture};
use crate::{
    code_sign_in::CodeSignIn,
    i18n::{Lang, Text},
    mail::{Mailer, MemoryMailer},
};

/// The name of the code cookie on the fixture's HTTPS origin.
const CODE_COOKIE: &str = "__Host-gono_code";

fn t() -> &'static Text {
    Lang::En.t()
}

/// The fixture with the in-memory mailer and code sign-in (with sign-up if `signup`); alice's
/// address is `alice@example.com`.
async fn with_codes(signup: bool) -> (Fixture, Arc<MemoryMailer>) {
    let mut f = fixture().await;
    let mailer = Arc::new(MemoryMailer::default());
    f.state.mailer = Some(mailer.clone() as Arc<dyn Mailer>);
    f.state.code_sign_in = Some(Arc::new(CodeSignIn::new(signup)));
    sqlx::query("UPDATE users SET email = 'alice@example.com' WHERE username = 'alice'")
        .execute(&f.state.db)
        .await
        .unwrap();
    (f, mailer)
}

async fn alice(f: &Fixture) -> users::User {
    users::get(&f.state.db, &Username::new("alice").unwrap())
        .await
        .unwrap()
}

/// Asks for a code for `address` in `browser`, going on to `next`; returns the answer.
async fn ask(browser: &mut Browser, address: &str, next: &str) -> super::Reply {
    let form = browser
        .get(&format!(
            "/login/code?next={}",
            super::super::view::encode_query(next)
        ))
        .await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.text());
    let csrf = form.field("name=\"csrf\" value=\"");
    browser
        .post(
            "/login/code",
            &[("csrf", &csrf), ("address", address), ("next", next)],
        )
        .await
}

/// Enters `code` for `address` in `browser` on the code form `form`.
async fn enter(
    browser: &mut Browser,
    form: &super::Reply,
    address: &str,
    code: &str,
    next: &str,
) -> super::Reply {
    let csrf = form.field("name=\"csrf\" value=\"");
    browser
        .post(
            "/login/code/verify",
            &[
                ("csrf", &csrf),
                ("address", address),
                ("code", code),
                ("next", next),
            ],
        )
        .await
}

/// A code that is not `code`.
fn other_than(code: &str) -> String {
    let value: u32 = code.parse().unwrap();
    format!("{:06}", (value + 1) % 1_000_000)
}

#[tokio::test]
async fn a_mailed_code_signs_in_and_goes_on() {
    let (f, mailer) = with_codes(false).await;
    let mut browser = Browser::new(&f.state);
    // The sign-in page offers it.
    let sign_in = browser.get("/login?next=/account/products").await.text();
    assert!(
        sign_in.contains("href=\"/login/code?next=%2Faccount%2Fproducts\""),
        "{sign_in}"
    );
    let next = "/account/products";
    let sent = ask(&mut browser, "Alice@Example.com", next).await;
    assert_eq!(sent.status, StatusCode::OK, "{}", sent.text());
    let page = sent.text();
    assert!(page.contains("action=\"/login/code/verify\""), "{page}");
    assert!(page.contains("alice@example.com"), "{page}");
    assert!(
        sent.headers.get_all("set-cookie").iter().any(|value| value
            .to_str()
            .unwrap()
            .starts_with(&format!("{CODE_COOKIE}="))),
        "{:?}",
        sent.headers
    );
    let mail = mailer.wait_for(1).await.remove(0);
    assert_eq!(mail.to, "alice@example.com");
    assert_eq!(mail.subject, t().mail_code_subject);
    assert!(
        mail.text.contains("https://cloud.example.com"),
        "{}",
        mail.text
    );
    assert!(!mail.text.contains("alice\n"), "the mail names no account");
    let code = mail.code();

    let wrong = enter(
        &mut browser,
        &sent,
        "alice@example.com",
        &other_than(&code),
        next,
    )
    .await;
    assert_eq!(wrong.status, StatusCode::FORBIDDEN);
    assert!(wrong.text().contains(t().code_wrong), "{}", wrong.text());
    let done = enter(&mut browser, &wrong, "alice@example.com", &code, next).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.text());
    assert_eq!(done.location(), next);
    assert_eq!(browser.get("/account/").await.status, StatusCode::OK);
    // The code worked once.
    let mut other = Browser::new(&f.state);
    let again = ask(&mut other, "alice@example.com", next).await;
    let reused = enter(&mut other, &again, "alice@example.com", &code, next).await;
    assert_eq!(reused.status, StatusCode::FORBIDDEN);
    // The sign-in is audited with the client address, never the email address.
    let alice = alice(&f).await;
    let records = audit::list(&f.state.db, Some(alice.id), None, 50)
        .await
        .unwrap();
    let signed_in: Vec<_> = records
        .iter()
        .filter(|entry| entry.kind == "signed_in")
        .collect();
    assert_eq!(signed_in.len(), 1);
    assert_eq!(signed_in[0].client_ip.as_deref(), Some("192.0.2.7"));
    assert!(!signed_in[0].details.contains("example.com"));
}

#[tokio::test]
async fn an_address_without_an_account_gets_the_same_page_and_no_mail() {
    let (f, mailer) = with_codes(false).await;
    let mut browser = Browser::new(&f.state);
    let known = ask(&mut browser, "alice@example.com", "/apps/files/").await;
    let mut stranger = Browser::at(&f.state, "198.51.100.1".parse().unwrap());
    let unknown = ask(&mut stranger, "nobody@example.com", "/apps/files/").await;
    assert_eq!(known.status, unknown.status);
    let strip = |text: String, address: &str| {
        let text = text.replace(address, "ADDRESS");
        // The CSRF tokens and nonces differ.
        text.lines()
            .filter(|line| !line.contains("csrf") && !line.contains("nonce"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        strip(known.text(), "alice@example.com"),
        strip(unknown.text(), "nobody@example.com")
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].to, "alice@example.com");
    // Whatever the stranger enters, no code waits.
    let tried = enter(&mut stranger, &unknown, "nobody@example.com", "123456", "/").await;
    assert_eq!(tried.status, StatusCode::FORBIDDEN);
    assert!(tried.text().contains(t().code_expired), "{}", tried.text());
    // Nor does alice's code work in the stranger's browser.
    let code = sent[0].code();
    let foreign = enter(&mut stranger, &unknown, "alice@example.com", &code, "/").await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    // An invalid address is refused at once.
    let invalid = ask(&mut browser, "not an address", "/").await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn two_step_verification_still_asks_for_its_second_step() {
    let (f, mailer) = with_codes(false).await;
    enrolled_alice(&f).await;
    let mut browser = Browser::new(&f.state);
    let sent = ask(&mut browser, "alice@example.com", "/apps/files/").await;
    let code = mailer.wait_for(1).await.remove(0).code();
    let done = enter(
        &mut browser,
        &sent,
        "alice@example.com",
        &code,
        "/apps/files/",
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.text());
    assert_eq!(done.location(), "/login/two-step");
    assert_eq!(browser.get("/account/").await.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn without_sign_up_an_unknown_address_that_proves_itself_is_told_so() {
    // With sign-up on, the code comes; then sign-up is turned off.
    let (f, mailer) = with_codes(true).await;
    let mut browser = Browser::new(&f.state);
    let sent = ask(&mut browser, "new@example.com", "/apps/files/").await;
    let code = mailer.wait_for(1).await.remove(0).code();
    let mut state = f.state.clone();
    state.code_sign_in = Some(Arc::new(CodeSignIn::new(false)));
    let mut off = Browser::new(&state);
    off.cookies = browser.cookies.clone();
    let told = enter(&mut off, &sent, "new@example.com", &code, "/apps/files/").await;
    assert_eq!(told.status, StatusCode::NOT_FOUND, "{}", told.text());
    assert!(told.text().contains(t().code_no_account), "{}", told.text());
}

#[tokio::test]
async fn an_unknown_address_signs_up_and_comes_back_to_the_device_it_signs_in() {
    let (f, mailer) = with_codes(true).await;
    let new = NewDevice {
        endpoint_id: EndpointId([8; 32]),
        product: "example-app".to_owned(),
        platform: "windows".to_owned(),
        name: "Desk".to_owned(),
        version: String::new(),
    };
    let (flow, _) = login_flows::create_device(&f.state.db, &new, db::unix_now())
        .await
        .unwrap()
        .unwrap();
    let page = format!("/login/v2/flow/{}", flow.login_token.expose_secret());
    let mut browser = Browser::new(&f.state);
    // The flow's sign-in page offers the code.
    let flow_page = browser.get(&page).await.text();
    let button = format!(
        "href=\"/login/code?next={}\"",
        super::super::view::encode_query(&page)
    );
    assert!(flow_page.contains(&button), "{flow_page}");

    let sent = ask(&mut browser, "New.User@Example.com", &page).await;
    let code = mailer.wait_for(1).await.remove(0).code();
    let proven = enter(&mut browser, &sent, "new.user@example.com", &code, &page).await;
    assert_eq!(proven.status, StatusCode::SEE_OTHER, "{}", proven.text());
    let signup = proven.location().to_owned();
    assert!(signup.starts_with("/login/code/signup?next="), "{signup}");
    let form = browser.get(&signup).await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.text());
    let text = form.text();
    assert!(text.contains("new.user@example.com"), "{text}");
    assert!(text.contains("action=\"/login/code/signup\""), "{text}");
    let username = form.field("name=\"username\" value=\"");
    assert!(username.starts_with("em"), "{username}");
    let csrf = form.field("name=\"csrf\" value=\"");
    let created = browser
        .post(
            "/login/code/signup",
            &[
                ("csrf", &csrf),
                ("username", "newuser"),
                ("display_name", "New User"),
                ("next", &page),
            ],
        )
        .await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.text());
    assert_eq!(created.location(), page);
    // The consent page of the device, signed in as the new account.
    let consent = browser.get(&page).await.text();
    assert!(consent.contains("newuser"), "{consent}");
    let user = users::get(&f.state.db, &Username::new("newuser").unwrap())
        .await
        .unwrap();
    assert_eq!(user.created_via, users::CreatedVia::Email);
    assert_eq!(
        gono_server_core::email::address(&f.state.db, user.id)
            .await
            .unwrap()
            .as_deref(),
        Some("new.user@example.com")
    );
    // The proven address was used up.
    assert_eq!(
        browser.get("/login/code/signup").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_pages_exist_only_while_the_server_offers_them() {
    // Off: no button, no pages.
    let f = fixture().await;
    let mut browser = Browser::new(&f.state);
    assert!(!browser.get("/login").await.text().contains("/login/code"));
    assert_eq!(
        browser.get("/login/code").await.status,
        StatusCode::NOT_FOUND
    );
    // On, but without a mailer: still none.
    let mut f = fixture().await;
    f.state.code_sign_in = Some(Arc::new(CodeSignIn::new(true)));
    let mut browser = Browser::new(&f.state);
    assert!(!browser.get("/login").await.text().contains("/login/code"));
    assert_eq!(
        browser.get("/login/code").await.status,
        StatusCode::NOT_FOUND
    );
    // Without sign-up there is no sign-up form.
    let (f, _) = with_codes(false).await;
    let mut browser = Browser::new(&f.state);
    assert_eq!(
        browser.get("/login/code/signup").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_last_way_in_of_an_account_made_with_a_code_stays() {
    let (f, mailer) = with_codes(true).await;
    let mut browser = Browser::new(&f.state);
    let sent = ask(&mut browser, "only@example.com", "/apps/files/").await;
    let code = mailer.wait_for(1).await.remove(0).code();
    let proven = enter(
        &mut browser,
        &sent,
        "only@example.com",
        &code,
        "/apps/files/",
    )
    .await;
    let form = browser.get(proven.location()).await;
    let csrf = form.field("name=\"csrf\" value=\"");
    let username = form.field("name=\"username\" value=\"");
    let created = browser
        .post(
            "/login/code/signup",
            &[
                ("csrf", &csrf),
                ("username", &username),
                ("display_name", "Only"),
                ("next", "/apps/files/"),
            ],
        )
        .await;
    assert_eq!(
        created.location(),
        "/account/?done=signed-up",
        "{}",
        created.text()
    );
    // The fresh sign-in confirmed the session: removing the address needs no password, and is
    // refused as the account's last way in.
    let overview = browser.get("/account/").await;
    let csrf = overview.csrf();
    let refused = browser
        .post("/account/email/remove", &[("csrf", &csrf)])
        .await;
    assert_eq!(
        refused.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        refused.text()
    );
    assert!(
        refused.text().contains(t().err_last_sign_in),
        "{}",
        refused.text()
    );
}
