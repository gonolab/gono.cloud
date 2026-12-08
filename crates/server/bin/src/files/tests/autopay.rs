//! Automatic payment of postpaid bills (D42) and organizations' auto-renewal (D43) through the
//! router and the renewal job, with the fake channel of [`super::renewals`] that signs mandates
//! of bills: signing on the billing tab with its consent and cap, a bill collected and paid,
//! refused charges mailed and ending it, cancelling, the mail of an issued bill saying how it is
//! paid, the payer signing for its organization, and the payer before told when it hands the
//! organization over.

use std::sync::Arc;

use axum::http::StatusCode;
use gono_server_core::{
    Username,
    audit::Actor,
    bills::{self, Bill},
    credits,
    db::{self, Pool},
    mandates::{self, Collected, EndReason, Mandate, NewMandate, Pays, Signed, State},
    metering, organizations,
    products::Products,
    users::{self, NewUser},
};
use gono_server_plugins::{Payment, Plugins, Set};

use super::{
    Browser, Fixture, billing, fixture, offer_products,
    renewals::{CHANNEL, Charge, Signer, mails},
};
use crate::{mail::MemoryMailer, metered::Metering, payments::Engine, renewals::Renewer};

const DAY: i64 = 86_400;

/// The metered products of the billing tests sold through the signing channel, with
/// `example-app` sold to organizations.
pub(super) async fn sell_bills(f: &mut Fixture) -> Arc<Signer> {
    let registry = billing::registry()
        .replace(
            "channels = [\"fake-pay\"]",
            &format!("channels = [\"{CHANNEL}\"]"),
        )
        .replace(
            "name_zh = \"示例应用\"\n",
            "name_zh = \"示例应用\"\norganizations = true\n",
        );
    sell_through_signer(f, &registry).await
}

/// The products of `registry`, sold through the signing channel only.
async fn sell_through_signer(f: &mut Fixture, registry: &str) -> Arc<Signer> {
    f.state.products = Arc::new(Products::from_toml(registry).unwrap());
    metering::keep_services(&f.state.db, &f.state.products)
        .await
        .unwrap();
    let signer = Signer::new();
    let mut set = Set::default();
    set.payments
        .insert(CHANNEL.to_owned(), Arc::clone(&signer) as Arc<dyn Payment>);
    set.currencies
        .insert(CHANNEL.to_owned(), vec!["CNY".to_owned()]);
    f.state.plugins = Arc::new(Plugins::new(set));
    signer
}

/// [`sell_bills`] with a mailer, and alice postpaid up to ¥500 with an address.
async fn autopaying() -> (Fixture, Arc<Signer>, Arc<MemoryMailer>, i64) {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    let signer = sell_bills(&mut f).await;
    let mailer = Arc::new(MemoryMailer::default());
    f.state.mailer = Some(mailer.clone());
    sqlx::query("UPDATE users SET email = 'alice@example.com' WHERE username = 'alice'")
        .execute(&f.state.db)
        .await
        .unwrap();
    let alice = super::commerce::alice_id(&f).await;
    postpaid(&f.state.db, alice, Some(50_000)).await;
    (f, signer, mailer, alice)
}

/// The product with meters of the billing tests.
const METERED: &str = "example-app";

/// Makes `user_id` postpaid for [`METERED`] in CNY, up to `cap` a month.
pub(super) async fn postpaid(pool: &Pool, user_id: i64, cap: Option<i64>) {
    credits::set_currency(pool, user_id, METERED, "CNY", Actor::Admin.into(), 0)
        .await
        .unwrap()
        .unwrap();
    credits::set_postpaid(pool, user_id, METERED, true, cap, Actor::Admin.into(), 0)
        .await
        .unwrap()
        .unwrap();
}

/// An issued bill of `user_id` of `amount` for the month starting at `start`, issued now.
async fn insert_bill(pool: &Pool, user_id: i64, amount: i64, start: i64) -> Bill {
    let now = db::unix_now();
    let mut tx = db::begin_immediate(pool).await.unwrap();
    let id = db::next_id(&mut tx, "bills").await.unwrap();
    let number = format!("{}{id:06}", bills::NUMBER_PREFIX);
    sqlx::query(
        "INSERT INTO bills (id, number, user_id, product, currency, period_start, period_end, \
         amount, state, issued_at, due_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'CNY', ?, ?, ?, 'issued', ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&number)
    .bind(user_id)
    .bind(METERED)
    .bind(start)
    .bind(start + 30 * DAY)
    .bind(amount)
    .bind(now)
    .bind(now + 7 * DAY)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    bills::by_number(pool, &number).await.unwrap().unwrap()
}

/// An issued bill of `user_id` of `amount`, for the `month`th month before now, given to
/// automatic payment as the metering job does once it issued it: collected through it.
pub(super) async fn issue(pool: &Pool, user_id: i64, amount: i64, month: i64) -> Bill {
    let bill = insert_bill(
        pool,
        user_id,
        amount,
        db::unix_now() - (month + 1) * 31 * DAY,
    )
    .await;
    assert!(matches!(
        mandates::collect_bill(pool, &bill, db::unix_now())
            .await
            .unwrap(),
        Collected::Collecting(_)
    ));
    bill
}

/// An issued bill of `amount` above the cap of `user_id`'s mandate, left to its page.
async fn issue_over_cap(pool: &Pool, user_id: i64, amount: i64) -> Bill {
    let bill = insert_bill(pool, user_id, amount, db::unix_now() - 400 * DAY).await;
    assert!(matches!(
        mandates::collect_bill(pool, &bill, db::unix_now())
            .await
            .unwrap(),
        Collected::OverCap(_)
    ));
    bill
}

fn renewer(f: &Fixture) -> Renewer {
    Renewer {
        engine: Engine::of(&f.state),
    }
}

/// Two passes of the renewal job: the notice, then the charge.
async fn charge_now(f: &Fixture) {
    let renewer = renewer(f);
    renewer.run_once().await;
    renewer.run_once().await;
}

/// A signed mandate of bills of `user_id` up to `cap`.
async fn signed_bills(pool: &Pool, user_id: i64, cap: i64) -> Mandate {
    signed_mandate(pool, user_id, Pays::Bills, mandates::BILLS_PLAN, cap).await
}

/// A signed mandate of `user_id` that pays `pays` (`plan` of `example-app`) at `price`.
async fn signed_mandate(pool: &Pool, user_id: i64, pays: Pays, plan: &str, price: i64) -> Mandate {
    let now = db::unix_now() - 60;
    let mandate = mandates::create(
        pool,
        &NewMandate {
            user_id,
            product: "example-app",
            pays,
            plan,
            currency: "CNY",
            price,
            channel: CHANNEL,
            method: None,
            trial: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    match mandates::signed(pool, mandate.id, &format!("C-{}", mandate.number), now)
        .await
        .unwrap()
    {
        Signed::Active(mandate) => mandate,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn bills_are_paid_automatically_once_signed_on_the_billing_tab() {
    let (f, signer, _mailer, alice) = autopaying().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;

    let tab = browser.get("/account/billing").await.text();
    for shown in [
        "Automatic payment of bills",
        "I agree that each monthly bill of this account is charged automatically",
        &format!("value=\"{CHANNEL}\" checked"),
        "value=\"500.00\"",
        "At most ¥500.00, the postpaid cap.",
    ] {
        assert!(tab.contains(shown), "{shown} is missing: {tab}");
    }

    let sign = |cap: &'static str, agree: &'static str| {
        [
            ("csrf", csrf.clone()),
            ("product", METERED.to_owned()),
            ("channel", CHANNEL.to_owned()),
            ("cap", cap.to_owned()),
            ("agree", agree.to_owned()),
        ]
    };
    for (cap, agree, failed) in [
        ("200", "", "agree"),
        ("600.00", "1", "cap"),
        ("0", "1", "cap"),
    ] {
        let form = sign(cap, agree);
        let form: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let refused = browser.post("/account/billing/autopay", &form).await;
        assert_eq!(refused.status, StatusCode::SEE_OTHER);
        assert!(
            refused
                .location()
                .contains(&format!("failed=autopay-{failed}")),
            "{}",
            refused.location()
        );
    }
    let shown = browser
        .get("/account/billing?failed=autopay-cap")
        .await
        .text();
    assert!(
        shown.contains("Enter a cap above zero and not above the postpaid cap."),
        "{shown}"
    );

    let form = sign("200.00", "1");
    let form: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let signing = browser.post("/account/billing/autopay", &form).await;
    assert_eq!(signing.status, StatusCode::OK, "{}", signing.text());
    let mandate = mandates::of_bills(&f.state.db, alice, METERED)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mandate.state, State::Pending);
    assert_eq!(mandate.price, 20_000);
    let check = format!("/account/billing/autopay/{}", mandate.id);
    let page = signing.text();
    assert!(page.contains("<svg"), "{page}");
    assert!(page.contains(&format!("href=\"{check}\"")), "{page}");
    // The channel was asked for a mandate of bills, not of a plan.
    signer.sign(&mandate.number);
    let checked = browser.get(&check).await;
    assert_eq!(checked.status, StatusCode::SEE_OTHER);
    assert_eq!(
        checked.location(),
        "/account/billing?product=example-app&done=autopay-signed#autopay"
    );
    let tab = browser.get("/account/billing").await.text();
    assert!(
        tab.contains("Bills are charged automatically through Sign Pay, up to ¥200.00 a bill."),
        "{tab}"
    );

    // A bill issued now is charged through it, and its page offers no payment meanwhile.
    let bill = issue(&f.state.db, alice, 960, 0).await;
    renewer(&f).run_once().await;
    let href = format!("/account/billing/bills/{}", bill.number);
    let page = browser.get(&href).await.text();
    assert!(page.contains("Being charged automatically"), "{page}");
    assert!(!page.contains("Pay ¥9.60"), "{page}");
    let pay = browser
        .post(&format!("{href}/pay"), &[("csrf", &csrf), ("pay", "x:y")])
        .await;
    assert_eq!(pay.status, StatusCode::SEE_OTHER);
    assert_eq!(pay.location(), href);
    renewer(&f).run_once().await;
    assert_eq!(signer.charged().len(), 1);
    let paid = bills::by_number(&f.state.db, &bill.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paid.state, bills::State::Paid);
    let page = browser.get(&href).await.text();
    assert!(page.contains("Paid automatically"), "{page}");

    // Above the cap: paid on its page.
    let big = issue_over_cap(&f.state.db, alice, 30_000).await;
    let page = browser
        .get(&format!("/account/billing/bills/{}", big.number))
        .await
        .text();
    assert!(
        page.contains("Above the cap of automatic payment"),
        "{page}"
    );
    assert!(page.contains("Pay ¥300.00"), "{page}");

    // Cancelled while a bill waits for its charge: its page takes the payment again.
    let waiting = issue(&f.state.db, alice, 480, 2).await;
    let cancelled = browser
        .post(&format!("{check}/cancel"), &[("csrf", &csrf)])
        .await;
    assert_eq!(
        cancelled.location(),
        "/account/billing?product=example-app&done=autopay-cancelled#autopay"
    );
    let page = browser
        .get(&format!("/account/billing/bills/{}", waiting.number))
        .await
        .text();
    assert!(!page.contains("Being charged automatically"), "{page}");
    assert!(page.contains("Pay ¥4.80"), "{page}");
    let ended = mandates::get(&f.state.db, mandate.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(signer.cancelled(), vec![mandate.number.clone()]);
}

#[tokio::test]
async fn the_mail_of_an_issued_bill_says_how_it_is_paid() {
    let (f, _signer, mailer, alice) = autopaying().await;
    let mandate = signed_bills(&f.state.db, alice, 20_000).await;
    // Issued, but their collection never started (it failed, or the server stopped).
    let small = insert_bill(&f.state.db, alice, 12_000, db::unix_now() - 62 * DAY).await;
    let large = insert_bill(&f.state.db, alice, 30_000, db::unix_now() - 31 * DAY).await;
    let metering = Metering {
        db: f.state.db.clone(),
        products: Arc::clone(&f.state.products),
        counters: metering::Counters::new(&f.state.products),
        due_days: 14,
        mailer: f.state.mailer.clone(),
        base_url: (*f.state.base_url).clone(),
    };
    metering.run_once().await;

    assert_eq!(
        mandates::collection_of(&f.state.db, small.id)
            .await
            .unwrap(),
        Some((mandates::Collection::Collecting, 20_000, "CNY".to_owned()))
    );
    assert_eq!(
        mandates::collection_of(&f.state.db, large.id)
            .await
            .unwrap()
            .map(|(collection, ..)| collection),
        Some(mandates::Collection::OverCap)
    );
    assert_eq!(
        mandates::get(&f.state.db, mandate.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        State::Active
    );
    let sent = mails(&mailer, 2).await;
    assert_eq!(sent.len(), 2, "{sent:?}");
    let text_of = |bill: &Bill| {
        sent.iter()
            .find(|mail| mail.subject.contains(&bill.number))
            .unwrap_or_else(|| panic!("no mail of {}: {sent:?}", bill.number))
            .text
            .clone()
    };
    let collected = text_of(&small);
    for said in [
        "It is charged through the automatic payment you turned on",
        "这张账单将通过你开通的自动扣款支付",
    ] {
        assert!(collected.contains(said), "{said} in {collected}");
    }
    let over_cap = text_of(&large);
    for said in [
        "It is above the cap of your automatic payment, ¥200.00",
        "金额超出自动扣款的上限（¥200.00）",
    ] {
        assert!(over_cap.contains(said), "{said} in {over_cap}");
    }
    assert!(!over_cap.contains("you\nneed not pay it yourself"));
}

#[tokio::test]
async fn refused_charges_of_bills_are_mailed_and_two_end_automatic_payment() {
    let (f, signer, mailer, alice) = autopaying().await;
    let mandate = signed_bills(&f.state.db, alice, 20_000).await;
    signer.charge(Charge::Refuse);

    let first = issue(&f.state.db, alice, 960, 1).await;
    charge_now(&f).await;
    let sent = mails(&mailer, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].to, "alice@example.com");
    assert!(
        sent[0].subject.contains(&format!(
            "the automatic payment of bill {} failed",
            first.number
        )),
        "{}",
        sent[0].subject
    );
    assert!(
        sent[0].text.contains("It is not charged again"),
        "{}",
        sent[0].text
    );
    assert_eq!(
        mandates::collection_of(&f.state.db, first.id)
            .await
            .unwrap()
            .map(|(collection, ..)| collection),
        Some(mandates::Collection::Failed)
    );
    assert_eq!(
        mandates::get(&f.state.db, mandate.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        State::Active
    );
    // Its page takes the payment.
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let page = browser
        .get(&format!("/account/billing/bills/{}", first.number))
        .await
        .text();
    assert!(page.contains("The automatic charge failed"), "{page}");
    assert!(page.contains("Pay ¥9.60"), "{page}");

    let second = issue(&f.state.db, alice, 480, 0).await;
    charge_now(&f).await;
    let sent = mails(&mailer, 3).await;
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(
        sent[1].subject.contains(&second.number),
        "{}",
        sent[1].subject
    );
    assert!(
        sent[2]
            .subject
            .contains("the automatic payment of bills ended"),
        "{}",
        sent[2].subject
    );
    assert!(
        sent[2]
            .text
            .contains("two bills in a row could not be charged"),
        "{}",
        sent[2].text
    );
    let ended = mandates::get(&f.state.db, mandate.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.state, State::Ended);
    assert_eq!(ended.end_reason, Some(EndReason::ChargeFailed));
}

#[tokio::test]
async fn the_payer_signs_automatic_payment_and_auto_renewal_for_its_organization() {
    let (f, _signer, _mailer, alice) = autopaying().await;
    let org = organizations::create(&f.state.db, "Acme", alice, &Actor::Cli.into(), 0)
        .await
        .unwrap()
        .unwrap();
    let holder = org.holder_id;
    postpaid(&f.state.db, holder, None).await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;

    let tab = browser.get("/account/organization").await.text();
    assert!(
        tab.contains("I agree that each monthly bill of this organization is charged"),
        "{tab}"
    );
    let signing = browser
        .post(
            "/account/billing/autopay",
            &[
                ("csrf", &csrf),
                ("org", "1"),
                ("channel", CHANNEL),
                ("cap", "100"),
                ("agree", "1"),
            ],
        )
        .await;
    assert_eq!(signing.status, StatusCode::OK, "{}", signing.text());
    let mandate = mandates::of_bills(&f.state.db, holder, METERED)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mandate.price, 10_000);
    assert_eq!(
        mandates::of_bills(&f.state.db, alice, METERED)
            .await
            .unwrap(),
        None
    );
    let checked = browser
        .get(&format!("/account/billing/autopay/{}", mandate.id))
        .await;
    assert_eq!(
        checked.location(),
        "/account/organization?product=example-app&done=autopay-waiting#autopay"
    );

    // Auto-renewal of a plan for the organization, with what it says of seats.
    let checkout = "/account/purchase/example-app/checkout?kind=plan&plan=month&currency=CNY&org=1";
    let page = browser.get(checkout).await.text();
    assert!(
        page.contains("price includes the add-on seats it holds then"),
        "{page}"
    );
    let signed = browser
        .post(
            "/account/purchase/example-app/checkout",
            &[
                ("csrf", &csrf),
                ("kind", "plan"),
                ("plan", "month"),
                ("currency", "CNY"),
                ("org", "1"),
                ("renew", CHANNEL),
                ("renew_agree", "1"),
            ],
        )
        .await;
    assert_eq!(signed.status, StatusCode::OK, "{}", signed.text());
    let renewal = mandates::live(&f.state.db, holder, "example-app")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renewal.pays, Pays::Plan);
    assert_eq!(
        mandates::live(&f.state.db, alice, "example-app")
            .await
            .unwrap(),
        None
    );
    // The organization tab shows it, and the payer cancels it there.
    let tab = browser.get("/account/organization").await.text();
    assert!(tab.contains("Auto-renewal through Sign Pay waits"), "{tab}");
    let cancelled = browser
        .post(
            "/account/purchase/example-app/renewal",
            &[
                ("csrf", &csrf),
                ("mandate", &renewal.id.to_string()),
                ("action", "cancel"),
            ],
        )
        .await;
    assert_eq!(
        cancelled.location(),
        "/account/organization?done=renew-cancelled"
    );
}

#[tokio::test]
async fn handing_the_organization_over_tells_the_payer_before_what_ended() {
    let (f, _signer, mailer, alice) = autopaying().await;
    let org = organizations::create(&f.state.db, "Acme", alice, &Actor::Cli.into(), 0)
        .await
        .unwrap()
        .unwrap();
    let holder = org.holder_id;
    postpaid(&f.state.db, holder, None).await;
    let bills_mandate = signed_bills(&f.state.db, holder, 10_000).await;
    let renewal = signed_mandate(&f.state.db, holder, Pays::Plan, "month", 1_000).await;
    let bob = users::create(
        &f.state.db,
        &NewUser {
            username: &Username::new("bob").unwrap(),
            display_name: "Bob",
            password_hash: "x",
            is_admin: false,
            services: gono_server_core::services::Services::NONE,
        },
        |_| Ok(()),
    )
    .await
    .unwrap();
    let invitation = organizations::invite(&f.state.db, org.id, &Actor::Cli.into(), 0)
        .await
        .unwrap()
        .unwrap();
    organizations::accept(&f.state.db, &invitation.code, bob, &Actor::Cli.into(), 0)
        .await
        .unwrap()
        .unwrap();

    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let handed = browser
        .post(
            "/account/organization/payer",
            &[
                ("csrf", &csrf),
                ("user_id", &bob.to_string()),
                ("confirm", "1"),
            ],
        )
        .await;
    assert_eq!(
        handed.location(),
        "/account/organization?done=handed-over",
        "{}",
        handed.text()
    );
    for id in [bills_mandate.id, renewal.id] {
        let ended = mandates::get(&f.state.db, id).await.unwrap().unwrap();
        assert_eq!(ended.end_reason, Some(EndReason::PayerChanged));
    }

    // Alice, who signed them, hears of both; Bob signs again if he wants.
    let sent = mails(&mailer, 2).await;
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent.iter().all(|mail| mail.to == "alice@example.com"));
    let renewal_mail = sent
        .iter()
        .find(|mail| mail.subject.ends_with("Example App: auto-renewal ended"))
        .unwrap_or_else(|| panic!("{sent:?}"));
    assert!(
        renewal_mail
            .text
            .contains("the organization has another payer now, who signs it again if wanted"),
        "{}",
        renewal_mail.text
    );
    let autopay_mail = sent
        .iter()
        .find(|mail| {
            mail.subject
                .contains("the automatic payment of bills ended")
        })
        .unwrap_or_else(|| panic!("{sent:?}"));
    assert!(
        autopay_mail
            .text
            .contains("组织已更换付款人，如需自动扣款，由新付款人重新开通"),
        "{}",
        autopay_mail.text
    );
}

/// D45: each product with meters has its own bills and its own automatic payment: the billing
/// tab of each shows its panel, with its cap, and signing for one leaves the other's alone.
#[tokio::test]
async fn each_product_with_meters_has_its_own_automatic_payment() {
    let mut f = fixture().await;
    let mut registry = billing::TWO_METERED.to_owned();
    for product in ["drive", "relay-pack"] {
        let prices = format!("[products.{product}.sale.prices.CNY]");
        registry = registry.replace(
            &prices,
            &format!("[products.{product}.sale]\nchannels = [\"{CHANNEL}\"]\n\n{prices}"),
        );
    }
    let signer = sell_through_signer(&mut f, &registry).await;
    let alice = super::commerce::alice_id(&f).await;
    for (product, cap) in [("drive", 50_000), ("relay-pack", 20_000)] {
        credits::set_currency(&f.state.db, alice, product, "CNY", Actor::Admin.into(), 0)
            .await
            .unwrap()
            .unwrap();
        credits::set_postpaid(
            &f.state.db,
            alice,
            product,
            true,
            Some(cap),
            Actor::Admin.into(),
            0,
        )
        .await
        .unwrap()
        .unwrap();
    }
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;

    let drive = browser.get("/account/billing").await.text();
    for shown in [
        "id=\"autopay\"",
        "Automatic payment of bills · Drive",
        "name=\"product\" value=\"drive\"",
        "value=\"500.00\"",
    ] {
        assert!(drive.contains(shown), "{shown} is missing: {drive}");
    }
    let relay = browser
        .get("/account/billing?product=relay-pack")
        .await
        .text();
    for shown in [
        "id=\"autopay-relay-pack\"",
        "Automatic payment of bills · Relay pack",
        "name=\"product\" value=\"relay-pack\"",
        "value=\"200.00\"",
    ] {
        assert!(relay.contains(shown), "{shown} is missing: {relay}");
    }

    // Signed for the relay pack, up to its postpaid cap.
    let signing = browser
        .post(
            "/account/billing/autopay",
            &[
                ("csrf", &csrf),
                ("product", "relay-pack"),
                ("channel", CHANNEL),
                ("cap", ""),
                ("agree", "1"),
            ],
        )
        .await;
    assert_eq!(signing.status, StatusCode::OK, "{}", signing.text());
    let mandate = mandates::of_bills(&f.state.db, alice, "relay-pack")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (mandate.product.as_str(), mandate.price),
        ("relay-pack", 20_000)
    );
    assert_eq!(
        mandates::of_bills(&f.state.db, alice, "drive")
            .await
            .unwrap(),
        None
    );
    signer.sign(&mandate.number);
    let checked = browser
        .get(&format!("/account/billing/autopay/{}", mandate.id))
        .await;
    assert_eq!(
        checked.location(),
        "/account/billing?product=relay-pack&done=autopay-signed#autopay-relay-pack"
    );
    let relay = browser
        .get("/account/billing?product=relay-pack")
        .await
        .text();
    assert!(
        relay.contains("Bills are charged automatically through Sign Pay, up to ¥200.00 a bill."),
        "{relay}"
    );
    // The drive's bills still offer their own.
    let drive = browser.get("/account/billing?product=drive").await.text();
    assert!(
        drive.contains("name=\"product\" value=\"drive\""),
        "{drive}"
    );
    assert!(
        !drive.contains("Bills are charged automatically"),
        "{drive}"
    );
}
