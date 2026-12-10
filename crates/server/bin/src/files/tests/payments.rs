//! Paying through a payment channel (`crate::payments`), with a fake channel: the purchase
//! page's methods and disclosures, checking out, the order's page, notifications and their
//! checks, free orders, cancelling, the watcher, and refunds through the channel.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::StatusCode;
use gono_server_core::{
    audit::{self, Actor},
    db, hooks,
    orders::{self, Status},
    payment_refunds,
    products::Products,
    refunds::{self, Effect},
};
use gono_server_plugins::{
    CallError, Payment, Plugins, Set,
    payment_types::{
        Action, Answer, Client, Error as ChannelError, Mandate, MandateReport, Method, MethodKind,
        MethodRequest, Money, NotificationRequest, Notified, Order, Payer, PostForm,
        ReceiptRequest, RefundRequest, Refusal, Report, ReportKind, StorePurchase, Support,
    },
};

use super::{Browser, Fixture, commerce::REGISTRY, fixture, offer_products};
use crate::{
    i18n::Lang,
    payments::{
        Checkout, CheckoutError, Engine, Outcome, Pay, Purchase, RefundAsk, RefundDone,
        RefundError, Watcher,
    },
};

/// What the fake channel does with a refund.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refunds {
    /// Refunds at once.
    Done,
    /// Takes it; confirms later.
    Later,
    /// Refuses.
    Refuse,
}

#[derive(Debug)]
struct FakeState {
    /// The transaction that paid the order, as `query` reports it.
    paid: Option<String>,
    closed: bool,
    refunds: Refunds,
    /// The refund numbers asked for.
    asked: Vec<String>,
}

/// A payment channel that charges CNY, with a QR method and a redirect method on the web and
/// a client call in the mini program, and whose notifications are its reports as JSON.
pub(super) struct Fake {
    state: Mutex<FakeState>,
}

impl Fake {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState {
                paid: None,
                closed: false,
                refunds: Refunds::Done,
                asked: Vec::new(),
            }),
        })
    }

    pub(super) fn pay(&self, reference: &str) {
        self.state.lock().unwrap().paid = Some(reference.to_owned());
    }

    /// Forgets the payment `query` reports.
    pub(super) fn unpay(&self) {
        self.state.lock().unwrap().paid = None;
    }

    fn refunds(&self, refunds: Refunds) {
        self.state.lock().unwrap().refunds = refunds;
    }
}

fn refusal(code: &str) -> ChannelError {
    ChannelError::Refused(Refusal {
        code: code.to_owned(),
        message: format!("the fake channel says {code}"),
    })
}

#[async_trait]
impl Payment for Fake {
    fn id(&self) -> &str {
        "fake-pay"
    }

    async fn supports(&self) -> Result<Support, CallError> {
        Ok(Support {
            receipts: false,
            mandates: false,
            bills: false,
            extra: String::new(),
        })
    }

    async fn methods(&self, request: &MethodRequest) -> Result<Vec<Method>, CallError> {
        let method = |id: &str, kind| Method {
            id: id.to_owned(),
            kind,
            label: "Fake Pay".to_owned(),
            extra: String::new(),
        };
        Ok(match request.client {
            Client::Browser | Client::MobileBrowser => vec![
                method("qr", MethodKind::Qr),
                method("page", MethodKind::Redirect),
                method("form", MethodKind::Redirect),
                method("bank", MethodKind::Instructions),
                // Not for the web: left out.
                method("app", MethodKind::ClientCall),
            ],
            Client::WechatMiniProgram => vec![method("app", MethodKind::ClientCall)],
            _ => Vec::new(),
        })
    }

    async fn create(
        &self,
        order: &Order,
        method: &str,
        _return_url: &str,
        payer: &Payer,
    ) -> Result<Result<Action, ChannelError>, CallError> {
        Ok(Ok(match method {
            "qr" => Action::Qr(format!("fakepay://{}", order.number)),
            "page" => Action::Redirect(format!("https://pay.example.com/{}", order.number)),
            "form" => Action::PostForm(PostForm {
                url: "https://form.example.com/pay".to_owned(),
                fields: vec![
                    ("order".to_owned(), order.number.clone()),
                    ("note".to_owned(), "a \"quoted\" <value>".to_owned()),
                ],
            }),
            "bank" => Action::Instructions(format!(
                "Transfer {} fen to account 6222 0000 with the reference {}.",
                order.price.amount, order.number
            )),
            "app" => Action::ClientCall(
                serde_json::json!({
                    "package": format!("prepay_id={}", order.number),
                    "openid": payer.platform_id,
                })
                .to_string(),
            ),
            _ => return Ok(Err(ChannelError::Unsupported)),
        }))
    }

    async fn notification(&self, request: &NotificationRequest) -> Result<Notified, CallError> {
        let reports: Vec<Report> = serde_json::from_slice(&request.body).unwrap_or_default();
        Ok(Notified {
            reports,
            purchases: Vec::new(),
            mandates: Vec::new(),
            answer: Answer {
                status: 200,
                content_type: "text/plain".to_owned(),
                body: b"ok".to_vec(),
                extra: String::new(),
            },
            extra: String::new(),
        })
    }

    async fn query(&self, order: &Order) -> Result<Result<Report, ChannelError>, CallError> {
        let state = self.state.lock().unwrap();
        Ok(Ok(Report {
            order: order.number.clone(),
            kind: match (&state.paid, state.closed) {
                (Some(_), _) => ReportKind::Paid,
                (None, true) => ReportKind::Closed,
                (None, false) => ReportKind::Pending,
            },
            channel_ref: state.paid.clone(),
            amount: state.paid.as_ref().map(|_| order.price.clone()),
            at: None,
            refund: None,
            fee: None,
            tax: None,
            extra: String::new(),
        }))
    }

    async fn close(&self, _order: &Order) -> Result<Result<(), ChannelError>, CallError> {
        let mut state = self.state.lock().unwrap();
        if state.paid.is_some() {
            return Ok(Err(refusal("paid")));
        }
        state.closed = true;
        Ok(Ok(()))
    }

    async fn refund(
        &self,
        order: &Order,
        refund: &RefundRequest,
    ) -> Result<Result<Report, ChannelError>, CallError> {
        let mut state = self.state.lock().unwrap();
        state.asked.push(refund.number.clone());
        let kind = match state.refunds {
            Refunds::Done => ReportKind::Refunded,
            Refunds::Later => ReportKind::RefundPending,
            Refunds::Refuse => return Ok(Err(refusal("no_money"))),
        };
        Ok(Ok(Report {
            order: order.number.clone(),
            kind,
            channel_ref: Some(format!("rf-{}", refund.number)),
            amount: Some(refund.amount.clone()),
            at: None,
            refund: Some(refund.number.clone()),
            fee: None,
            tax: None,
            extra: String::new(),
        }))
    }

    async fn receipt(
        &self,
        _request: &ReceiptRequest,
        _account: i64,
    ) -> Result<Result<Vec<StorePurchase>, Refusal>, CallError> {
        Ok(Ok(Vec::new()))
    }

    async fn mandate_create(
        &self,
        _mandate: &Mandate,
        _first: Option<&Order>,
        _method: Option<&str>,
        _return_url: &str,
        _payer: &Payer,
    ) -> Result<Result<Action, ChannelError>, CallError> {
        Ok(Err(ChannelError::Unsupported))
    }

    async fn mandate_notice(
        &self,
        _mandate: &Mandate,
        _order: &Order,
    ) -> Result<Result<Option<i64>, ChannelError>, CallError> {
        Ok(Err(ChannelError::Unsupported))
    }

    async fn mandate_charge(
        &self,
        _mandate: &Mandate,
        _order: &Order,
    ) -> Result<Result<Report, ChannelError>, CallError> {
        Ok(Err(ChannelError::Unsupported))
    }

    async fn mandate_query(
        &self,
        _mandate: &Mandate,
    ) -> Result<Result<Option<MandateReport>, ChannelError>, CallError> {
        Ok(Err(ChannelError::Unsupported))
    }

    async fn mandate_cancel(
        &self,
        _mandate: &Mandate,
    ) -> Result<Result<(), ChannelError>, CallError> {
        Ok(Err(ChannelError::Unsupported))
    }
}

/// [`REGISTRY`] sold through `fake-pay`, with terms of sale and a coupon that covers it all.
pub(super) fn sell_through_fake(f: &mut Fixture) -> Arc<Fake> {
    let registry = format!(
        "{REGISTRY}
[products.example-app.sale]
channels = [\"fake-pay\"]
terms_url = \"https://example.com/terms\"

[products.example-app.coupons.gift]
percent_off = 100
"
    );
    f.state.products = Arc::new(Products::from_toml(&registry).unwrap());
    fake_channel(f)
}

/// Runs the fake channel `fake-pay` (CNY) as the server's only payment plugin.
pub(super) fn fake_channel(f: &mut Fixture) -> Arc<Fake> {
    let fake = Fake::new();
    let mut set = Set::default();
    set.payments
        .insert("fake-pay".to_owned(), Arc::clone(&fake) as Arc<dyn Payment>);
    set.currencies
        .insert("fake-pay".to_owned(), vec!["CNY".to_owned()]);
    f.state.plugins = Arc::new(Plugins::new(set));
    fake
}

async fn paying() -> (Fixture, Arc<Fake>) {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    let fake = sell_through_fake(&mut f);
    (f, fake)
}

async fn alice(f: &Fixture) -> i64 {
    super::commerce::alice_id(f).await
}

/// Checks out `plan` for alice with `pay`.
async fn checkout(
    f: &Fixture,
    plan: &str,
    coupon: Option<&str>,
    pay: &str,
) -> Result<Checkout, CheckoutError> {
    let user_id = alice(f).await;
    Engine::of(&f.state)
        .checkout(&Purchase {
            user_id,
            ask: gono_server_core::quotes::Ask {
                product: "example-app",
                kind: gono_server_core::quotes::Kind::Plan,
                plan,
                quantity: 1,
                currency: "CNY",
                coupon,
            },
            pay: Pay::parse(pay).unwrap(),
            client: Client::Browser,
            ip: [192, 0, 2, 7].into(),
            openid: None,
            lang: Lang::En,
        })
        .await
        .unwrap()
}

/// A pending order of alice for `plan`, paid with the QR method.
async fn pending(f: &Fixture, plan: &str) -> orders::Order {
    match checkout(f, plan, None, "fake-pay:qr").await {
        Ok(Checkout::Pay { order, action }) => {
            assert_eq!(action, Action::Qr(format!("fakepay://{}", order.number)));
            order
        }
        other => panic!("not pending: {other:?}"),
    }
}

fn report(order: &orders::Order, kind: ReportKind, reference: &str, amount: i64) -> Report {
    Report {
        order: order.number.clone(),
        kind,
        channel_ref: Some(reference.to_owned()),
        amount: Some(Money {
            amount,
            currency: "CNY".to_owned(),
        }),
        at: None,
        refund: None,
        fee: None,
        tax: None,
        extra: String::new(),
    }
}

/// Sends `reports` to the notify route of `channel`.
async fn notify(browser: &mut Browser, channel: &str, reports: &[Report]) -> super::Reply {
    browser
        .send(
            "POST",
            &format!("/gono/v1/payments/{channel}/notify"),
            &[("Content-Type", "application/json")],
            axum::body::Body::from(serde_json::to_vec(reports).unwrap()),
        )
        .await
}

async fn status(f: &Fixture, id: i64) -> Status {
    orders::get(&f.state.db, id).await.unwrap().unwrap().status
}

#[tokio::test]
async fn the_purchase_page_offers_the_methods_and_checks_out_with_a_qr_code() {
    let (f, fake) = paying().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;

    let page = browser.get("/account/purchase/example-app").await.text();
    for shown in [
        "One-time payment through Fake Pay.",
        "href=\"/account/purchase/example-app/checkout?kind=plan&#38;plan=year&#38;currency=CNY\"",
        "name=\"kind\" value=\"codes\"",
    ] {
        assert!(page.contains(shown), "{shown} in {page}");
    }
    assert!(!page.to_lowercase().contains("renew"), "{page}");

    let checkout = browser
        .get("/account/purchase/example-app/checkout?kind=plan&plan=year&currency=CNY")
        .await;
    assert_eq!(checkout.status, StatusCode::OK);
    let text = checkout.text();
    for shown in [
        "One-time payment of ¥100.00.",
        "If paid now, it runs until",
        "The order waits 30 minutes for its payment, then closes.",
        "Refunds follow the terms of sale.",
        "name=\"agree\"",
        "value=\"fake-pay:qr\" checked",
        "value=\"fake-pay:page\"",
        "Pay ¥100.00",
    ] {
        assert!(text.contains(shown), "{shown} in {text}");
    }
    assert!(!text.contains("fake-pay:app"), "{text}");
    assert!(!text.to_lowercase().contains("renew"), "{text}");

    let form = |agree| {
        [
            ("csrf", csrf.as_str()),
            ("kind", "plan"),
            ("plan", "year"),
            ("currency", "CNY"),
            ("pay", "fake-pay:qr"),
            ("agree", agree),
        ]
    };
    let refused = browser
        .post("/account/purchase/example-app/checkout", &form(""))
        .await;
    assert_eq!(refused.status, StatusCode::OK);
    assert!(
        refused.text().contains("Tick the box"),
        "{}",
        refused.text()
    );

    let placed = browser
        .post("/account/purchase/example-app/checkout", &form("1"))
        .await;
    assert_eq!(placed.status, StatusCode::SEE_OTHER, "{}", placed.text());
    let page_path = placed.location().to_owned();
    let id: i64 = page_path.rsplit('/').next().unwrap().parse().unwrap();
    let order = orders::get(&f.state.db, id).await.unwrap().unwrap();
    assert_eq!(order.status, Status::Pending);
    assert_eq!(order.channel, "fake-pay");
    assert_eq!(order.pay_method.as_deref(), Some("qr"));
    assert_eq!(order.amount, 10_000);

    let shown = browser.get(&page_path).await.text();
    for part in [
        "<svg",
        "Scan the QR code with Fake Pay to pay ¥100.00.",
        "I have paid",
        "Cancel the order",
        &order.number,
        "data-order-status=\"/account/orders/",
    ] {
        assert!(shown.contains(part), "{part} in {shown}");
    }

    // "I have paid" before the channel has the money.
    let check = format!("{page_path}/check");
    let not_yet = browser.post(&check, &[("csrf", &csrf)]).await;
    assert_eq!(not_yet.location(), format!("{page_path}?failed=not-yet"));
    assert!(
        browser
            .get(not_yet.location())
            .await
            .text()
            .contains("has not received the payment yet")
    );

    fake.pay("tx-qr-1");
    let paid = browser.post(&check, &[("csrf", &csrf)]).await;
    assert_eq!(paid.location(), format!("{page_path}?done=paid"));
    let order = orders::get(&f.state.db, id).await.unwrap().unwrap();
    assert_eq!(order.status, Status::Paid);
    assert_eq!(order.channel_ref.as_deref(), Some("tx-qr-1"));
    let after = browser.get(paid.location()).await.text();
    assert!(after.contains("Paid. Thank you!"), "{after}");
    assert!(!after.contains("I have paid"), "{after}");
    let state = browser.get(&format!("{page_path}/status")).await;
    assert_eq!(state.text(), r#"{"status":"paid"}"#);
}

#[tokio::test]
async fn a_redirect_method_goes_on_through_a_page_of_its_own() {
    let (f, _fake) = paying().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let reply = browser
        .post(
            "/account/purchase/example-app/checkout",
            &[
                ("csrf", &csrf),
                ("kind", "plan"),
                ("plan", "month"),
                ("currency", "CNY"),
                ("pay", "fake-pay:page"),
                ("agree", "1"),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let text = reply.text();
    assert!(
        text.contains("href=\"https://pay.example.com/G") && text.contains("data-pay-go"),
        "{text}"
    );
    // A method the page does not offer, or a channel that is not the sale's.
    for pay in ["fake-pay:app", "other-pay:qr", "nonsense"] {
        let reply = browser
            .post(
                "/account/purchase/example-app/checkout",
                &[
                    ("csrf", &csrf),
                    ("kind", "plan"),
                    ("plan", "month"),
                    ("currency", "CNY"),
                    ("pay", pay),
                    ("agree", "1"),
                ],
            )
            .await;
        assert!(
            reply
                .text()
                .contains("Choose a way to pay that this page offers."),
            "{pay}: {}",
            reply.text()
        );
    }
    // The order of the page method waits; continuing to pay goes to the channel again.
    let order = orders::of_user(&f.state.db, alice(&f).await)
        .await
        .unwrap()
        .into_iter()
        .find(|order| order.status == Status::Pending)
        .unwrap();
    let page = browser.get(&format!("/account/orders/{}", order.id)).await;
    assert!(page.text().contains("Continue to pay"), "{}", page.text());
    let again = browser
        .post(
            &format!("/account/orders/{}/pay", order.id),
            &[("csrf", &csrf)],
        )
        .await;
    assert!(again.text().contains("data-pay-go"), "{}", again.text());
}

#[tokio::test]
async fn notifications_are_checked_and_fulfil_an_order_once() {
    let (f, _fake) = paying().await;
    let mut browser = Browser::new(&f.state);
    let order = pending(&f, "year").await;
    let other = pending(&f, "month").await;

    // Unknown channel.
    let reply = notify(&mut browser, "nope", &[]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    // A wrong amount, a wrong currency, no transaction: ignored, the plugin's answer stands.
    let mut wrong_currency = report(&order, ReportKind::Paid, "tx-1", 10_000);
    wrong_currency.amount.as_mut().unwrap().currency = "USD".to_owned();
    let mut no_ref = report(&order, ReportKind::Paid, "tx-1", 10_000);
    no_ref.channel_ref = None;
    let reply = notify(
        &mut browser,
        "fake-pay",
        &[
            report(&order, ReportKind::Paid, "tx-1", 9_999),
            wrong_currency,
            no_ref,
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "ok");
    assert_eq!(status(&f, order.id).await, Status::Pending);

    // The right one, twice: paid once.
    let right = report(&order, ReportKind::Paid, "tx-1", 10_000);
    let reply = notify(&mut browser, "fake-pay", &[right.clone(), right.clone()]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(status(&f, order.id).await, Status::Paid);
    let engine = Engine::of(&f.state);
    assert_eq!(
        engine.apply("fake-pay", &right, None).await.unwrap(),
        Outcome::AlreadyPaid
    );
    let paid = gono_server_core::entitlements::get(
        &f.state.db,
        &f.state.products,
        alice(&f).await,
        "example-app",
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap()
    .paid_until;
    notify(&mut browser, "fake-pay", std::slice::from_ref(&right)).await;
    let again = gono_server_core::entitlements::get(
        &f.state.db,
        &f.state.products,
        alice(&f).await,
        "example-app",
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap()
    .paid_until;
    assert_eq!(paid, again);

    // The same transaction for another order, and a report of another channel: ignored.
    assert!(matches!(
        engine
            .apply(
                "fake-pay",
                &report(&other, ReportKind::Paid, "tx-1", 1_000),
                None
            )
            .await
            .unwrap(),
        Outcome::Ignored(_)
    ));
    assert!(matches!(
        engine
            .apply(
                "other-pay",
                &report(&other, ReportKind::Paid, "tx-2", 1_000),
                None
            )
            .await
            .unwrap(),
        Outcome::Ignored(_)
    ));
    assert_eq!(status(&f, other.id).await, Status::Pending);

    // A second payment of a paid order is not taken.
    assert!(matches!(
        engine
            .apply(
                "fake-pay",
                &report(&order, ReportKind::Paid, "tx-9", 10_000),
                None
            )
            .await
            .unwrap(),
        Outcome::Ignored(_)
    ));

    // A payment of an order that closed meanwhile fulfils it after all.
    assert!(
        orders::close(&f.state.db, other.id, db::unix_now())
            .await
            .unwrap()
    );
    assert_eq!(
        engine
            .apply(
                "fake-pay",
                &report(&other, ReportKind::Paid, "tx-2", 1_000),
                None
            )
            .await
            .unwrap(),
        Outcome::Paid
    );
    assert_eq!(status(&f, other.id).await, Status::Paid);
}

/// A product plugin that refuses yearly plans (`may-buy`) and exports nothing else.
struct RefusingYears;

#[async_trait]
impl hooks::Hooks for RefusingYears {
    fn exports(&self, _: &str) -> hooks::Exports {
        hooks::Exports {
            may_buy: true,
            ..hooks::Exports::default()
        }
    }

    async fn may_buy(
        &self,
        _: &str,
        purchase: &hooks::Purchase,
    ) -> Result<Result<(), hooks::Refusal>, String> {
        Ok(if purchase.plan == "year" {
            Err(hooks::Refusal {
                code: "paid-ahead".into(),
                message: "Not a year yet.".into(),
            })
        } else {
            Ok(())
        })
    }

    async fn adjust_grant(
        &self,
        product: &str,
        draft: &hooks::Draft,
    ) -> Result<hooks::Draft, String> {
        hooks::NoHooks.adjust_grant(product, draft).await
    }

    async fn redeem(
        &self,
        product: &str,
        code: &hooks::CodeInfo,
        draft: &hooks::Draft,
    ) -> Result<Result<hooks::Draft, hooks::Refusal>, String> {
        hooks::NoHooks.redeem(product, code, draft).await
    }

    async fn redeem_foreign(
        &self,
        product: &str,
        text: &str,
        user_id: i64,
        language: &str,
    ) -> Result<Result<Option<hooks::Draft>, hooks::Refusal>, String> {
        hooks::NoHooks
            .redeem_foreign(product, text, user_id, language)
            .await
    }

    async fn licence_claims(
        &self,
        product: &str,
        licence: &hooks::Licence,
    ) -> Result<Vec<hooks::Claim>, String> {
        hooks::NoHooks.licence_claims(product, licence).await
    }
}

#[tokio::test]
async fn the_products_plugin_may_refuse_a_checkout() {
    let (mut f, _fake) = paying().await;
    let mut products = (*f.state.products).clone();
    products.set_hooks(Arc::new(RefusingYears));
    f.state.products = Arc::new(products);

    match checkout(&f, "year", None, "fake-pay:qr").await {
        Err(CheckoutError::Plugin(refusal)) => {
            assert_eq!(refusal.code, "paid-ahead");
            assert_eq!(refusal.message, "Not a year yet.");
        }
        other => panic!("not refused: {other:?}"),
    }
    // A refused purchase places no order.
    let user_id = alice(&f).await;
    assert!(
        orders::of_user(&f.state.db, user_id)
            .await
            .unwrap()
            .is_empty()
    );

    // The checkout page shows the plugin's words.
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let refused = browser
        .post(
            "/account/purchase/example-app/checkout",
            &[
                ("csrf", csrf.as_str()),
                ("kind", "plan"),
                ("plan", "year"),
                ("currency", "CNY"),
                ("pay", "fake-pay:qr"),
                ("agree", "1"),
            ],
        )
        .await;
    assert_eq!(refused.status, StatusCode::OK);
    assert!(
        refused.text().contains("Not a year yet."),
        "{}",
        refused.text()
    );
    assert!(
        orders::of_user(&f.state.db, user_id)
            .await
            .unwrap()
            .is_empty()
    );

    // What the plugin lets through is ordered.
    assert!(matches!(
        checkout(&f, "month", None, "fake-pay:qr").await,
        Ok(Checkout::Pay { .. })
    ));
}

#[tokio::test]
async fn an_order_that_costs_nothing_needs_no_channel() {
    let (f, _fake) = paying().await;
    match checkout(&f, "year", Some("gift"), "free").await {
        Ok(Checkout::Free(order)) => {
            assert_eq!(order.status, Status::Paid);
            assert_eq!(order.channel, orders::FREE_CHANNEL);
            assert_eq!(order.amount, 0);
            assert_eq!(
                order.channel_ref.as_deref(),
                Some(format!("free:{}", order.number).as_str())
            );
        }
        other => panic!("not free: {other:?}"),
    }
    // Free with a channel chosen: no channel is asked.
    assert!(matches!(
        checkout(&f, "month", Some("gift"), "fake-pay:qr").await,
        Ok(Checkout::Free(_))
    ));
    // Nothing to pay chosen for an order that costs money.
    assert_eq!(
        checkout(&f, "month", None, "free").await,
        Err(CheckoutError::NotFree)
    );
    // The closed order released nothing it held; the page shows the free button.
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    let text = browser
        .get("/account/purchase/example-app/checkout?kind=plan&plan=year&currency=CNY&coupon=gift")
        .await
        .text();
    assert!(
        text.contains("Nothing to pay") && text.contains("value=\"free\""),
        "{text}"
    );
}

#[tokio::test]
async fn cancelling_closes_at_the_channel_unless_it_has_the_money() {
    let (f, fake) = paying().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let order = pending(&f, "month").await;
    let cancel = format!("/account/orders/{}/cancel", order.id);
    let reply = browser.post(&cancel, &[("csrf", &csrf)]).await;
    assert_eq!(
        reply.location(),
        format!("/account/orders/{}?done=cancelled", order.id)
    );
    assert_eq!(status(&f, order.id).await, Status::Closed);

    // The channel has the money: the order is not cancelled but paid.
    let order = pending(&f, "year").await;
    fake.pay("tx-late");
    let reply = browser
        .post(
            &format!("/account/orders/{}/cancel", order.id),
            &[("csrf", &csrf)],
        )
        .await;
    assert_eq!(
        reply.location(),
        format!("/account/orders/{}?failed=cancel", order.id)
    );
    assert_eq!(status(&f, order.id).await, Status::Paid);
}

#[tokio::test]
async fn the_watcher_checks_pending_orders_and_closes_expired_ones() {
    let (f, fake) = paying().await;
    let watcher = Watcher {
        engine: Engine::of(&f.state),
    };
    let order = pending(&f, "month").await;
    assert!(order.next_check_at.unwrap() > db::unix_now());
    // Not due yet: nothing happens.
    watcher.run_once().await;
    assert_eq!(
        orders::get(&f.state.db, order.id)
            .await
            .unwrap()
            .unwrap()
            .checks,
        0
    );
    // Due: asked, still pending, asked again later.
    sqlx::query("UPDATE orders SET next_check_at = 0 WHERE id = ?")
        .bind(order.id)
        .execute(&f.state.db)
        .await
        .unwrap();
    watcher.run_once().await;
    let checked = orders::get(&f.state.db, order.id).await.unwrap().unwrap();
    assert_eq!(checked.status, Status::Pending);
    assert_eq!(checked.checks, 1);
    assert!(checked.next_check_at.unwrap() > db::unix_now());
    // Expired: closed at the channel and here.
    sqlx::query("UPDATE orders SET next_check_at = 0, expires_at = 1 WHERE id = ?")
        .bind(order.id)
        .execute(&f.state.db)
        .await
        .unwrap();
    watcher.run_once().await;
    assert_eq!(status(&f, order.id).await, Status::Closed);
    assert!(fake.state.lock().unwrap().closed);

    // Paid meanwhile: the watcher fulfils it.
    let order = pending(&f, "year").await;
    fake.pay("tx-watched");
    sqlx::query("UPDATE orders SET next_check_at = 0 WHERE id = ?")
        .bind(order.id)
        .execute(&f.state.db)
        .await
        .unwrap();
    watcher.run_once().await;
    assert_eq!(status(&f, order.id).await, Status::Paid);
}

fn full(order_id: i64) -> RefundAsk<'static> {
    RefundAsk {
        order_id,
        amount: None,
        effect: Effect::Full,
        reason: "asked by the buyer",
        actor: Actor::Admin,
        admin: Some("root"),
        client_ip: None,
        record_only: false,
    }
}

/// A paid order of `plan` through the fake channel.
async fn paid(f: &Fixture, fake: &Fake, plan: &str) -> orders::Order {
    let order = pending(f, plan).await;
    fake.pay(&format!("tx-{}", order.number));
    Engine::of(&f.state).check(&order, None).await.unwrap()
}

#[tokio::test]
async fn refunds_go_through_the_channel_and_are_recorded_once() {
    let (f, fake) = paying().await;
    let engine = Engine::of(&f.state);

    // At once.
    let order = paid(&f, &fake, "month").await;
    assert_eq!(order.status, Status::Paid);
    let done = engine.refund(&full(order.id)).await.unwrap().unwrap();
    let RefundDone::Recorded(refund) = done else {
        panic!("{done:?}");
    };
    assert_eq!(refund.amount, 1_000);
    assert!(refund.channel_ref.as_deref().unwrap().starts_with("rf-R"));
    assert_eq!(status(&f, order.id).await, Status::Refunded);

    // Later: pending until the channel confirms, in a notification, once.
    *fake.state.lock().unwrap() = FakeState {
        paid: None,
        closed: false,
        refunds: Refunds::Later,
        asked: Vec::new(),
    };
    let order = paid(&f, &fake, "year").await;
    let done = engine.refund(&full(order.id)).await.unwrap().unwrap();
    let RefundDone::Pending(asked) = done else {
        panic!("{done:?}");
    };
    assert_eq!(asked.status, payment_refunds::Status::Pending);
    // Who asked is in the audit log before the channel made the refund.
    let record = audit::list(&f.state.db, None, None, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.kind == "order.refund_asked")
        .unwrap();
    let details: serde_json::Value = serde_json::from_str(&record.details).unwrap();
    assert_eq!(details["order"], order.id);
    assert_eq!(details["admin"], "root");
    assert_eq!(
        engine.refund(&full(order.id)).await.unwrap(),
        Err(RefundError::UnderWay)
    );
    let confirmed = Report {
        order: order.number.clone(),
        kind: ReportKind::Refunded,
        channel_ref: Some(format!("rf-{}", asked.number)),
        amount: Some(Money {
            amount: 10_000,
            currency: "CNY".to_owned(),
        }),
        at: None,
        refund: Some(asked.number.clone()),
        fee: None,
        tax: None,
        extra: String::new(),
    };
    let mut browser = Browser::new(&f.state);
    notify(&mut browser, "fake-pay", std::slice::from_ref(&confirmed)).await;
    assert_eq!(status(&f, order.id).await, Status::Refunded);
    assert_eq!(
        engine.apply("fake-pay", &confirmed, None).await.unwrap(),
        Outcome::AlreadyRefunded
    );
    assert_eq!(
        refunds::of_order(&f.state.db, order.id)
            .await
            .unwrap()
            .len(),
        1
    );

    // Later again, confirmed by the watcher asking under the same number.
    let order = paid(&f, &fake, "month").await;
    let RefundDone::Pending(asked) = engine.refund(&full(order.id)).await.unwrap().unwrap() else {
        panic!("not pending");
    };
    fake.refunds(Refunds::Done);
    sqlx::query("UPDATE payment_refunds SET next_check_at = 0 WHERE id = ?")
        .bind(asked.id)
        .execute(&f.state.db)
        .await
        .unwrap();
    Watcher {
        engine: engine.clone(),
    }
    .run_once()
    .await;
    assert_eq!(status(&f, order.id).await, Status::Refunded);
    let numbers = fake.state.lock().unwrap().asked.clone();
    assert_eq!(
        numbers
            .iter()
            .filter(|number| **number == asked.number)
            .count(),
        2
    );

    // Refused by the channel: nothing recorded; recorded only, without the channel.
    let order = paid(&f, &fake, "month").await;
    fake.refunds(Refunds::Refuse);
    assert!(matches!(
        engine.refund(&full(order.id)).await.unwrap(),
        Err(RefundError::Channel(_))
    ));
    assert_eq!(status(&f, order.id).await, Status::Paid);
    let failed = payment_refunds::of_order(&f.state.db, order.id)
        .await
        .unwrap();
    assert_eq!(failed[0].status, payment_refunds::Status::Failed);
    let record_only = RefundAsk {
        record_only: true,
        ..full(order.id)
    };
    let RefundDone::Recorded(refund) = engine.refund(&record_only).await.unwrap().unwrap() else {
        panic!("not recorded");
    };
    assert_eq!(refund.channel_ref, None);
    assert_eq!(status(&f, order.id).await, Status::Refunded);
}

#[tokio::test]
async fn a_refund_made_at_the_channel_is_recorded_as_reported() {
    let (f, fake) = paying().await;
    let engine = Engine::of(&f.state);
    let order = paid(&f, &fake, "year").await;
    let reported = Report {
        order: order.number.clone(),
        kind: ReportKind::Refunded,
        channel_ref: Some("console-1".to_owned()),
        amount: Some(Money {
            amount: 1_000,
            currency: "CNY".to_owned(),
        }),
        at: None,
        refund: None,
        fee: None,
        tax: None,
        extra: String::new(),
    };
    assert_eq!(
        engine.apply("fake-pay", &reported, None).await.unwrap(),
        Outcome::Refunded
    );
    assert_eq!(
        engine.apply("fake-pay", &reported, None).await.unwrap(),
        Outcome::AlreadyRefunded
    );
    let recorded = refunds::of_order(&f.state.db, order.id).await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].amount, 1_000);
    assert_eq!(recorded[0].effect, Effect::Keep);
    assert_eq!(status(&f, order.id).await, Status::Paid);
}

#[tokio::test]
async fn a_form_is_posted_to_the_channel_and_instructions_are_shown() {
    let (f, _fake) = paying().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let check_out = |pay: &'static str| {
        [
            ("csrf", csrf.clone()),
            ("kind", "plan".to_owned()),
            ("plan", "month".to_owned()),
            ("currency", "CNY".to_owned()),
            ("pay", pay.to_owned()),
            ("agree", "1".to_owned()),
        ]
    };
    let form = check_out("fake-pay:form");
    let form: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let reply = browser
        .post("/account/purchase/example-app/checkout", &form)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let text = reply.text();
    for shown in [
        "<form method=\"post\" action=\"https://form.example.com/pay\" data-pay-go>",
        "name=\"order\" value=\"G",
        "value=\"a &#34;quoted&#34; &#60;value&#62;\"",
    ] {
        assert!(text.contains(shown), "{shown} in {text}");
    }
    // The page may post to the channel's origin, and to no other.
    let csp = reply.header("content-security-policy");
    assert!(
        csp.contains("form-action 'self' https://form.example.com"),
        "{csp}"
    );

    let bank = check_out("fake-pay:bank");
    let bank: Vec<(&str, &str)> = bank.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let reply = browser
        .post("/account/purchase/example-app/checkout", &bank)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let text = reply.text();
    assert!(text.contains("How to pay"), "{text}");
    assert!(
        text.contains("to account 6222 0000 with the reference G"),
        "{text}"
    );
    assert!(!text.contains("data-pay-go"), "{text}");
    // The order waits for the channel; opening it to pay shows the instructions again.
    let order = orders::of_user(&f.state.db, alice(&f).await)
        .await
        .unwrap()
        .into_iter()
        .find(|order| order.pay_method.as_deref() == Some("bank"))
        .unwrap();
    assert_eq!(order.status, Status::Pending);
    let again = browser
        .post(
            &format!("/account/orders/{}/pay", order.id),
            &[("csrf", &csrf)],
        )
        .await;
    assert!(
        again
            .text()
            .contains(&format!("with the reference {}.", order.number)),
        "{}",
        again.text()
    );
}

#[tokio::test]
async fn disputes_are_noted_and_a_lost_one_refunds_in_full() {
    let (f, fake) = paying().await;
    let engine = Engine::of(&f.state);
    let order = paid(&f, &fake, "year").await;
    let dispute = |kind| Report {
        amount: None,
        ..report(&order, kind, "dp-1", 0)
    };
    assert_eq!(
        engine
            .apply("fake-pay", &dispute(ReportKind::DisputeOpened), None)
            .await
            .unwrap(),
        Outcome::Disputed
    );
    assert_eq!(status(&f, order.id).await, Status::Paid);
    assert!(
        refunds::of_order(&f.state.db, order.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        engine
            .apply("fake-pay", &dispute(ReportKind::DisputeLost), None)
            .await
            .unwrap(),
        Outcome::Refunded
    );
    assert_eq!(
        engine
            .apply("fake-pay", &dispute(ReportKind::DisputeLost), None)
            .await
            .unwrap(),
        Outcome::AlreadyRefunded
    );
    let recorded = refunds::of_order(&f.state.db, order.id).await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].amount, order.amount);
    assert_eq!(recorded[0].effect, Effect::Full);
    assert_eq!(recorded[0].channel_ref.as_deref(), Some("dp-1"));
    assert_eq!(recorded[0].reason, "the buyer won a dispute of the payment");
    assert_eq!(status(&f, order.id).await, Status::Refunded);
    // Won after it was lost: noted, and the refund stays.
    assert_eq!(
        engine
            .apply("fake-pay", &dispute(ReportKind::DisputeWon), None)
            .await
            .unwrap(),
        Outcome::Disputed
    );
    assert_eq!(status(&f, order.id).await, Status::Refunded);
    let kinds: Vec<String> = audit::list(&f.state.db, Some(alice(&f).await), None, 50)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.kind)
        .filter(|kind| kind.starts_with("payment.dispute"))
        .collect();
    assert_eq!(
        kinds,
        [
            "payment.dispute_won",
            "payment.dispute_lost",
            "payment.dispute"
        ]
    );
}
