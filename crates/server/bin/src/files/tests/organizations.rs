//! Organizations on the account page (`/account/organization`, template T6): the payer invites,
//! a member joins with the code, the payer buys a plan for the organization through a payment
//! channel and assigns its seats, the member sees the seat on the products tab and leaves; both
//! see the seat in its history.

use std::sync::Arc;

use axum::http::StatusCode;
use gono_server_core::{
    audit::Actor,
    credits::By,
    db, entitlements,
    orders::{self, Status},
    organizations, password,
    products::Products,
    users::{self, NewUser},
};
use gono_server_plugins::{Payment, Plugins, Set};
use secrecy::SecretString;

use super::{Browser, Fixture, Username, fixture, offer_products, payments::Fake};

/// A product sold to organizations through `fake-pay`, and one that is not.
const TEAM: &str = r#"
[products.team]
name = "Team App"
class = "licence-only"
organizations = true
member_devices = 2
seats = 3

[products.team.plans.team-month]
months = 1
name = "Team monthly"

[products.team.sale]
channels = ["fake-pay"]

[products.team.sale.prices.CNY]
team-month = "100"

[products.team.sale.seat_prices.CNY]
default = "30"

[products.solo]
name = "Solo App"
class = "licence-only"

[products.solo.plans.month]
months = 1

[products.solo.sale]
channels = ["fake-pay"]

[products.solo.sale.prices.CNY]
month = "10"
"#;

/// The fixture with [`TEAM`] sold through a fake channel.
async fn teams() -> (Fixture, Arc<Fake>) {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    f.state.products = Arc::new(Products::from_toml(TEAM).unwrap());
    let fake = Fake::new();
    let mut set = Set::default();
    set.payments
        .insert("fake-pay".to_owned(), Arc::clone(&fake) as Arc<dyn Payment>);
    set.currencies
        .insert("fake-pay".to_owned(), vec!["CNY".to_owned()]);
    f.state.plugins = Arc::new(Plugins::new(set));
    (f, fake)
}

/// Adds `name` with the password `<name> password`.
async fn add_user(f: &Fixture, name: &str) -> i64 {
    let hash = password::hash(&SecretString::from(format!("{name} password"))).unwrap();
    users::create(
        &f.state.db,
        &NewUser {
            username: &Username::new(name).unwrap(),
            display_name: name,
            password_hash: &hash,
            is_admin: false,
            services: gono_server_core::services::Services::NONE,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

/// Signs `browser` in as `name`; returns the session's CSRF token.
async fn sign_in_as(browser: &mut Browser, name: &str) -> String {
    let form = browser.get("/login").await;
    let csrf = form.field("name=\"csrf\" value=\"");
    let password = format!("{name} password");
    let reply = browser
        .post(
            "/login",
            &[("csrf", &csrf), ("user", name), ("password", &password)],
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text());
    browser.get("/account/").await.csrf()
}

#[tokio::test]
async fn the_payer_invites_buys_and_assigns_and_members_join_and_leave() {
    let (f, fake) = teams().await;
    let alice = super::commerce::alice_id(&f).await;
    let bob = add_user(&f, "bob").await;
    let acme = organizations::create(&f.state.db, "Acme", alice, &By::from(Actor::Cli), 0)
        .await
        .unwrap()
        .unwrap();

    // The payer's tab.
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let overview = browser.get("/account/").await.text();
    assert!(
        overview.contains("href=\"/account/organization\""),
        "{overview}"
    );
    let tab = browser.get("/account/organization").await;
    assert_eq!(tab.status, StatusCode::OK);
    let text = tab.text();
    for shown in [
        "<title>Organization – Gono Cloud</title>",
        "Acme",
        "Team App",
        "0 of 0 seats assigned",
        "href=\"/account/purchase/team/checkout?kind=plan&#38;plan=team-month&#38;currency=CNY&#38;org=1\"",
        "New invitation",
    ] {
        assert!(text.contains(shown), "{shown} in {text}");
    }
    assert!(!text.contains("Solo App"), "{text}");
    // The payer does not leave.
    let left = browser
        .post("/account/organization/leave", &[("csrf", &csrf)])
        .await;
    assert_eq!(left.location(), "/account/organization?failed=payer");

    // An invitation with its link and code.
    let invited = browser
        .post("/account/organization/invitations", &[("csrf", &csrf)])
        .await;
    assert_eq!(invited.location(), "/account/organization?done=invited");
    let invitations = organizations::invitations(&f.state.db, acme.id)
        .await
        .unwrap();
    assert_eq!(invitations.len(), 1);
    let code = organizations::format_code(&invitations[0].code);
    let text = browser.get(invited.location()).await.text();
    assert!(
        text.contains("The invitation is ready: send its link or code."),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "https://cloud.example.com/account/organization?code={code}"
        )),
        "{text}"
    );

    // Bob joins through the link.
    let mut bobs = Browser::new(&f.state);
    let bob_csrf = sign_in_as(&mut bobs, "bob").await;
    let join = bobs
        .get(&format!("/account/organization?code={code}"))
        .await
        .text();
    assert!(join.contains("Join an organization"), "{join}");
    assert!(join.contains(&format!("value=\"{code}\"")), "{join}");
    let wrong = bobs
        .post(
            "/account/organization/join",
            &[("csrf", &bob_csrf), ("code", "AAAA-AAAA-AAAA")],
        )
        .await;
    assert_eq!(
        wrong.location(),
        "/account/organization?failed=unknown_code"
    );
    let joined = bobs
        .post(
            "/account/organization/join",
            &[("csrf", &bob_csrf), ("code", &code.to_lowercase())],
        )
        .await;
    assert_eq!(joined.location(), "/account/organization?done=joined");
    let text = bobs.get(joined.location()).await.text();
    for shown in [
        "You joined the organization.",
        "Acme",
        "No seat",
        "Leave the organization",
    ] {
        assert!(text.contains(shown), "{shown} in {text}");
    }
    assert!(!text.contains("New invitation"), "{text}");
    // A member manages nothing.
    let refused = bobs
        .post("/account/organization/invitations", &[("csrf", &bob_csrf)])
        .await;
    assert_eq!(refused.location(), "/account/organization?failed=not_payer");

    // The payer buys a plan for the organization: the organization's order, the payer's to
    // pay.
    let checkout = browser
        .get("/account/purchase/team/checkout?kind=plan&plan=team-month&currency=CNY&org=1")
        .await;
    assert_eq!(checkout.status, StatusCode::OK, "{}", checkout.text());
    let text = checkout.text();
    for shown in ["For the organization", "Acme", "Pay ¥100.00"] {
        assert!(text.contains(shown), "{shown} in {text}");
    }
    let placed = browser
        .post(
            "/account/purchase/team/checkout",
            &[
                ("csrf", csrf.as_str()),
                ("kind", "plan"),
                ("plan", "team-month"),
                ("currency", "CNY"),
                ("org", "1"),
                ("pay", "fake-pay:qr"),
                ("agree", "1"),
            ],
        )
        .await;
    assert_eq!(placed.status, StatusCode::SEE_OTHER, "{}", placed.text());
    let page_path = placed.location().to_owned();
    let id: i64 = page_path.rsplit('/').next().unwrap().parse().unwrap();
    let order = orders::get(&f.state.db, id).await.unwrap().unwrap();
    assert_eq!(order.user_id, acme.holder_id);
    fake.pay("tx-org-1");
    let paid = browser
        .post(&format!("{page_path}/check"), &[("csrf", &csrf)])
        .await;
    assert_eq!(paid.location(), format!("{page_path}?done=paid"));
    let order = orders::get(&f.state.db, id).await.unwrap().unwrap();
    assert_eq!(order.status, Status::Paid);
    // Bob does not see it.
    assert_eq!(bobs.get(&page_path).await.status, StatusCode::NOT_FOUND);
    // The organization gets no trial and no auto-renewal.
    let renew = browser
        .post(
            "/account/purchase/team/checkout",
            &[
                ("csrf", csrf.as_str()),
                ("kind", "plan"),
                ("plan", "team-month"),
                ("currency", "CNY"),
                ("org", "1"),
                ("pay", "fake-pay:qr"),
                ("agree", "1"),
                ("renew", "1"),
            ],
        )
        .await;
    assert_ne!(renew.status, StatusCode::SEE_OTHER, "{}", renew.text());

    // Seats.
    let text = browser.get("/account/organization").await.text();
    assert!(text.contains("0 of 3 seats assigned"), "{text}");
    assert!(
        text.contains(&format!("<option value=\"{bob}\">bob</option>")),
        "{text}"
    );
    let assigned = browser
        .post(
            "/account/organization/seats",
            &[
                ("csrf", csrf.as_str()),
                ("product", "team"),
                ("user_id", &bob.to_string()),
            ],
        )
        .await;
    assert_eq!(assigned.location(), "/account/organization?done=assigned");
    let again = browser
        .post(
            "/account/organization/seats",
            &[
                ("csrf", csrf.as_str()),
                ("product", "team"),
                ("user_id", &bob.to_string()),
            ],
        )
        .await;
    assert_eq!(again.location(), "/account/organization?failed=assigned");
    let solo = browser
        .post(
            "/account/organization/seats",
            &[
                ("csrf", csrf.as_str()),
                ("product", "solo"),
                ("user_id", &bob.to_string()),
            ],
        )
        .await;
    assert_eq!(
        solo.location(),
        "/account/organization?failed=not_for_organizations"
    );
    let text = browser.get("/account/organization").await.text();
    assert!(text.contains("1 of 3 seats assigned"), "{text}");

    // Bob holds the product through the organization.
    let view =
        entitlements::product_view(&f.state.db, &f.state.products, bob, "team", db::unix_now())
            .await
            .unwrap();
    assert_eq!(view.organization.as_deref(), Some("Acme"));
    let products = bobs.get("/account/products").await.text();
    assert!(
        products.contains("Through the organization Acme"),
        "{products}"
    );
    let text = bobs.get("/account/organization").await.text();
    assert!(!text.contains("No seat"), "{text}");
    assert!(text.contains("Team App"), "{text}");
    assert!(text.contains("Your seats in organizations"), "{text}");
    assert!(text.contains("Held now"), "{text}");
    // Only the payer sees the organization's history.
    assert!(!text.contains("Who held which seat"), "{text}");
    let text = browser.get("/account/organization").await.text();
    for shown in ["Seat history", "Who held which seat", "bob", "Held now"] {
        assert!(text.contains(shown), "{shown} in {text}");
    }

    // Bob leaves; his seat returns to the organization.
    let left = bobs
        .post("/account/organization/leave", &[("csrf", &bob_csrf)])
        .await;
    assert_eq!(left.location(), "/account/organization?done=left");
    assert!(
        organizations::assignments(&f.state.db, acme.id)
            .await
            .unwrap()
            .is_empty()
    );
    let text = bobs.get("/account/organization").await.text();
    assert!(text.contains("Join an organization"), "{text}");
    // The seat stays in Bob's history after he left.
    for shown in [
        "Your seats in organizations",
        "Acme",
        "Left the organization",
    ] {
        assert!(text.contains(shown), "{shown} in {text}");
    }
    assert!(!text.contains("Held now"), "{text}");
    let text = browser.get("/account/organization").await.text();
    assert!(text.contains("Left the organization"), "{text}");
}
