//! Auto-renewal and store purchases through the router and the renewal job, with a fake
//! channel that signs mandates and verifies receipts: the checkout's disclosures and signing,
//! the channel's reports, the renewal job's notice, charge, retries and end with their mails,
//! a higher price accepted on the purchase page, cancelling there, the reminder of a renewal,
//! the mini program's messages of these events, and receipts sent by a device.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use axum::{body::Body, http::StatusCode};
use base64::Engine as _;
use gono_server_core::{
    audit::Actor,
    db,
    mandates::{self, EndReason, State as MandateState},
    orders::{self, Status},
    payments::SkuConfig,
    products::Products,
    receipts,
    refunds::Effect,
    wechat::{self, Message},
};
use gono_server_plugins::{
    CallError, Payment, Plugins, Set,
    payment_types::{
        Action, Answer, Client, Error as ChannelError, Failure, Mandate, MandateReport,
        MandateReportKind, Method, MethodKind, MethodRequest, NotificationRequest, Notified, Order,
        Payer, ReceiptRequest, RefundRequest, Refusal, Report, ReportKind, StorePurchase, Support,
    },
};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::{Browser, Fixture, Reply, commerce::REGISTRY, fixture, offer_products};
use crate::{
    janitor::{Janitor, Reminders},
    mail::{MemoryMailer, Sent},
    payments::{Engine, RefundAsk, RefundDone},
    renewals::Renewer,
};

const DAY: i64 = 86_400;
pub(super) const CHANNEL: &str = "sign-pay";

/// What the fake channel answers to a charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Charge {
    Paid,
    Refuse,
    /// Fails without saying whether it took the charge (a timeout, say).
    Fail,
}

#[derive(Debug)]
struct SignerState {
    /// The mandates it reports signed when asked.
    signed: Vec<String>,
    /// The orders it reports paid when asked.
    paid: Vec<String>,
    charge: Charge,
    /// Whether it fails to take a notice.
    notice_fails: bool,
    /// The orders it was told of, charged, and the mandates it cancelled.
    noticed: Vec<String>,
    charged: Vec<String>,
    cancelled: Vec<String>,
    /// A refusal of every receipt.
    refuse_receipts: bool,
}

/// A channel that charges CNY and signs mandates: with a first payment through a page in a
/// browser, alone (a trial) with a QR code, and with a client call in the mini program. It
/// verifies receipts that are its purchases as JSON, and its notifications are `Notified` as
/// JSON.
pub(super) struct Signer {
    state: Mutex<SignerState>,
}

impl Signer {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SignerState {
                signed: Vec::new(),
                paid: Vec::new(),
                charge: Charge::Paid,
                notice_fails: false,
                noticed: Vec::new(),
                charged: Vec::new(),
                cancelled: Vec::new(),
                refuse_receipts: false,
            }),
        })
    }

    /// Mandate `number` is signed when asked.
    pub(super) fn sign(&self, number: &str) {
        self.state.lock().unwrap().signed.push(number.to_owned());
    }

    /// Order `number` is paid when asked.
    pub(super) fn pay(&self, number: &str) {
        self.state.lock().unwrap().paid.push(number.to_owned());
    }

    pub(super) fn charge(&self, charge: Charge) {
        self.state.lock().unwrap().charge = charge;
    }

    fn notice_fails(&self, fails: bool) {
        self.state.lock().unwrap().notice_fails = fails;
    }

    fn refuse_receipts(&self) {
        self.state.lock().unwrap().refuse_receipts = true;
    }

    fn noticed(&self) -> Vec<String> {
        self.state.lock().unwrap().noticed.clone()
    }

    pub(super) fn charged(&self) -> Vec<String> {
        self.state.lock().unwrap().charged.clone()
    }

    pub(super) fn cancelled(&self) -> Vec<String> {
        self.state.lock().unwrap().cancelled.clone()
    }
}

fn refused(code: &str) -> Refusal {
    Refusal {
        code: code.to_owned(),
        message: format!("the fake channel says {code}"),
    }
}

#[async_trait]
impl Payment for Signer {
    fn id(&self) -> &str {
        CHANNEL
    }

    async fn supports(&self) -> Result<Support, CallError> {
        Ok(Support {
            receipts: true,
            mandates: true,
            bills: true,
            extra: String::new(),
        })
    }

    async fn methods(&self, request: &MethodRequest) -> Result<Vec<Method>, CallError> {
        let method = |id: &str, kind| Method {
            id: id.to_owned(),
            kind,
            label: "Sign Pay".to_owned(),
            extra: String::new(),
        };
        Ok(match request.client {
            Client::Browser | Client::MobileBrowser => vec![method("page", MethodKind::Redirect)],
            Client::WechatMiniProgram => vec![method("app", MethodKind::ClientCall)],
            _ => Vec::new(),
        })
    }

    async fn create(
        &self,
        order: &Order,
        method: &str,
        _return_url: &str,
        _payer: &Payer,
    ) -> Result<Result<Action, ChannelError>, CallError> {
        Ok(Ok(match method {
            "page" => Action::Redirect(format!("https://sign.example.com/pay/{}", order.number)),
            "app" => Action::ClientCall(
                json!({ "requestPayment": { "package": order.number } }).to_string(),
            ),
            _ => return Ok(Err(ChannelError::Unsupported)),
        }))
    }

    async fn notification(&self, request: &NotificationRequest) -> Result<Notified, CallError> {
        let mut notified: Notified = serde_json::from_slice(&request.body).unwrap();
        notified.answer = Answer {
            status: 200,
            content_type: "text/plain".to_owned(),
            body: b"ok".to_vec(),
            extra: String::new(),
        };
        Ok(notified)
    }

    async fn query(&self, order: &Order) -> Result<Result<Report, ChannelError>, CallError> {
        let paid = self.state.lock().unwrap().paid.contains(&order.number);
        Ok(Ok(Report {
            order: order.number.clone(),
            kind: if paid {
                ReportKind::Paid
            } else {
                ReportKind::Pending
            },
            channel_ref: paid.then(|| format!("T-{}", order.number)),
            amount: paid.then(|| order.price.clone()),
            at: None,
            refund: None,
            fee: None,
            tax: None,
            extra: String::new(),
        }))
    }

    async fn close(&self, _order: &Order) -> Result<Result<(), ChannelError>, CallError> {
        Ok(Ok(()))
    }

    async fn refund(
        &self,
        _order: &Order,
        _refund: &RefundRequest,
    ) -> Result<Result<Report, ChannelError>, CallError> {
        Ok(Err(ChannelError::Unsupported))
    }

    async fn receipt(
        &self,
        request: &ReceiptRequest,
        _account: i64,
    ) -> Result<Result<Vec<StorePurchase>, Refusal>, CallError> {
        if self.state.lock().unwrap().refuse_receipts {
            return Ok(Err(refused("bad_receipt")));
        }
        Ok(serde_json::from_slice(&request.body).map_err(|_| refused("not_json")))
    }

    async fn mandate_create(
        &self,
        mandate: &Mandate,
        first: Option<&Order>,
        _method: Option<&str>,
        _return_url: &str,
        payer: &Payer,
    ) -> Result<Result<Action, ChannelError>, CallError> {
        Ok(Ok(match (&payer.client, first) {
            (Client::WechatMiniProgram, Some(order)) => Action::ClientCall(
                json!({ "requestPayment": { "package": order.number, "contract": mandate.number } })
                    .to_string(),
            ),
            (Client::WechatMiniProgram, None) => Action::ClientCall(
                json!({ "navigateToMiniProgram": { "extraData": { "contract": mandate.number } } })
                    .to_string(),
            ),
            (_, Some(order)) => Action::Redirect(format!(
                "https://sign.example.com/pay/{}?contract={}",
                order.number, mandate.number
            )),
            (_, None) => Action::Qr(format!("signpay://sign/{}", mandate.number)),
        }))
    }

    async fn mandate_notice(
        &self,
        _mandate: &Mandate,
        order: &Order,
    ) -> Result<Result<Option<i64>, ChannelError>, CallError> {
        let mut state = self.state.lock().unwrap();
        if state.notice_fails {
            return Ok(Err(ChannelError::Failed(Failure::transient("not now"))));
        }
        state.noticed.push(order.number.clone());
        Ok(Ok(None))
    }

    async fn mandate_charge(
        &self,
        mandate: &Mandate,
        order: &Order,
    ) -> Result<Result<Report, ChannelError>, CallError> {
        assert!(mandate.channel_ref.is_some(), "charged without a contract");
        let mut state = self.state.lock().unwrap();
        state.charged.push(order.number.clone());
        Ok(match state.charge {
            Charge::Paid => Ok(Report {
                order: order.number.clone(),
                kind: ReportKind::Paid,
                channel_ref: Some(format!("T-{}", order.number)),
                amount: Some(order.price.clone()),
                at: None,
                refund: None,
                fee: None,
                tax: None,
                extra: String::new(),
            }),
            Charge::Refuse => Err(ChannelError::Refused(refused("NOTENOUGH"))),
            Charge::Fail => Err(ChannelError::Failed(Failure::transient(
                "no answer in time",
            ))),
        })
    }

    async fn mandate_query(
        &self,
        mandate: &Mandate,
    ) -> Result<Result<Option<MandateReport>, ChannelError>, CallError> {
        let signed = self.state.lock().unwrap().signed.contains(&mandate.number);
        Ok(Ok(signed.then(|| MandateReport {
            mandate: mandate.number.clone(),
            kind: MandateReportKind::Signed,
            channel_ref: Some(format!("C-{}", mandate.number)),
            at: 0,
            extra: String::new(),
        })))
    }

    async fn mandate_cancel(
        &self,
        mandate: &Mandate,
    ) -> Result<Result<(), ChannelError>, CallError> {
        self.state
            .lock()
            .unwrap()
            .cancelled
            .push(mandate.number.clone());
        Ok(Ok(()))
    }
}

/// [`REGISTRY`] sold through `sign-pay` with terms of sale, a pro trial that needs
/// auto-renewal, and the store product `app.month`.
pub(super) fn sell_with_mandates(f: &mut Fixture) -> Arc<Signer> {
    let registry = format!(
        "{REGISTRY}
[products.example-app.plans.try-pro]
tier = \"pro\"
days = 14
trial = true
trial_mandate = true
converts_to = \"pro-month\"
name = \"Pro, tried\"

[products.example-app.sale]
channels = [\"{CHANNEL}\"]
terms_url = \"https://example.com/terms\"

[products.example-app.coupons.gift]
percent_off = 100
"
    );
    f.state.products = Arc::new(Products::from_toml(&registry).unwrap());
    let signer = Signer::new();
    let mut set = Set::default();
    set.payments
        .insert(CHANNEL.to_owned(), Arc::clone(&signer) as Arc<dyn Payment>);
    set.currencies
        .insert(CHANNEL.to_owned(), vec!["CNY".to_owned()]);
    set.skus.insert(
        CHANNEL.to_owned(),
        [(
            "app.month".to_owned(),
            SkuConfig {
                product: "example-app".to_owned(),
                plan: "month".to_owned(),
            },
        )]
        .into(),
    );
    f.state.plugins = Arc::new(Plugins::new(set));
    signer
}

/// The fixture sold through the signing channel, with a mailer and alice's address.
async fn renewing() -> (Fixture, Arc<Signer>, Arc<MemoryMailer>) {
    let mut f = fixture().await;
    offer_products(&mut f).await;
    let signer = sell_with_mandates(&mut f);
    let mailer = Arc::new(MemoryMailer::default());
    f.state.mailer = Some(mailer.clone());
    sqlx::query("UPDATE users SET email = 'alice@example.com' WHERE username = 'alice'")
        .execute(&f.state.db)
        .await
        .unwrap();
    (f, signer, mailer)
}

async fn alice(f: &Fixture) -> i64 {
    super::commerce::alice_id(f).await
}

/// The mails sent once there are `count` (they are sent in the background).
pub(super) async fn mails(mailer: &MemoryMailer, count: usize) -> Vec<Sent> {
    for _ in 0..300 {
        let sent = mailer.sent();
        if sent.len() >= count {
            return sent;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    mailer.sent()
}

/// An active mandate of alice for `plan` at `price`, signed as the channel's `C-<number>`.
async fn signed(f: &Fixture, plan: &str, price: i64) -> mandates::Mandate {
    let now = db::unix_now();
    let mandate = mandates::create(
        &f.state.db,
        &mandates::NewMandate {
            user_id: alice(f).await,
            product: "example-app",
            plan,
            currency: "CNY",
            price,
            channel: CHANNEL,
            method: None,
            trial: None,
            pays: mandates::Pays::Plan,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    let reference = format!("C-{}", mandate.number);
    match mandates::signed(&f.state.db, mandate.id, &reference, now)
        .await
        .unwrap()
    {
        mandates::Signed::Active(mandate) => mandate,
        other => panic!("{other:?}"),
    }
}

/// Binds a WeChat of the mini program to alice (once) that accepted `sends` more of each
/// renewal message.
async fn alice_subscribes(f: &Fixture, sends: usize) {
    let user = alice(f).await;
    let bound: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM external_identities WHERE user_id = ? AND provider = 'wechat'",
    )
    .bind(user)
    .fetch_optional(&f.state.db)
    .await
    .unwrap();
    let identity = match bound {
        Some(identity) => identity,
        None => {
            let mut tx = db::begin_immediate(&f.state.db).await.unwrap();
            let identity = db::next_id(&mut tx, "external_identities").await.unwrap();
            sqlx::query(
                "INSERT INTO external_identities (id, user_id, provider, realm, subject, \
                 label, created_at, last_seen_at) VALUES (?, ?, 'wechat', \
                 'wxd930ea5d5a258f4f', 'oAlice', '', 0, 0)",
            )
            .bind(identity)
            .bind(user)
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
            identity
        }
    };
    let accepted: Vec<(Message, &str)> = [
        Message::RenewalReminder,
        Message::RenewalCharged,
        Message::RenewalFailed,
        Message::RenewalPrice,
        Message::RenewalEnded,
        Message::RenewalChanged,
    ]
    .into_iter()
    .map(|message| (message, "tpl"))
    .collect();
    for _ in 0..sends {
        wechat::subscribe(&f.state.db, identity, &accepted, db::unix_now())
            .await
            .unwrap();
    }
}

/// The mini program's messages queued so far, oldest first: which, and what each says.
async fn queued(f: &Fixture) -> Vec<(Message, Value)> {
    wechat::queued(&f.state.db, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|queued| (queued.message, serde_json::from_str(&queued.body).unwrap()))
        .collect()
}

async fn mandate(f: &Fixture, id: i64) -> mandates::Mandate {
    mandates::get(&f.state.db, id).await.unwrap().unwrap()
}

/// Makes `mandate` due now for the renewal job.
async fn due_now(f: &Fixture, id: i64) {
    sqlx::query("UPDATE payment_mandates SET next_at = 0 WHERE id = ?")
        .bind(id)
        .execute(&f.state.db)
        .await
        .unwrap();
}

fn renewer(f: &Fixture) -> Renewer {
    Renewer {
        engine: Engine::of(&f.state),
    }
}

/// Sends `notified` to the notify route of the signing channel.
async fn notify(browser: &mut Browser, notified: &Value) -> Reply {
    browser
        .send(
            "POST",
            &format!("/gono/v1/payments/{CHANNEL}/notify"),
            &[("Content-Type", "application/json")],
            Body::from(notified.to_string()),
        )
        .await
}

const CHECKOUT: &str = "/account/purchase/example-app/checkout";

/// Posts the checkout of a month with auto-renewal through the signing channel, its box
/// ticked if `agree` is not empty.
async fn sign_month(browser: &mut Browser, csrf: &str, agree: &str) -> Reply {
    browser
        .post(
            CHECKOUT,
            &[
                ("csrf", csrf),
                ("kind", "plan"),
                ("plan", "month"),
                ("currency", "CNY"),
                ("agree", "1"),
                ("renew", CHANNEL),
                ("renew_agree", agree),
            ],
        )
        .await
}

#[tokio::test]
async fn checking_out_offers_auto_renewal_with_its_terms_and_signs_with_the_first_payment() {
    let (f, signer, _) = renewing().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;

    let page = browser.get("/account/purchase/example-app").await.text();
    assert!(page.contains("Auto-renewal through Sign Pay."), "{page}");
    // The trial that needs auto-renewal is offered with it.
    assert!(
        page.contains("checkout?kind=plan&#38;plan=pro-month&#38;currency=CNY&#38;trial=try-pro"),
        "{page}"
    );

    let checkout = browser
        .get(&format!("{CHECKOUT}?kind=plan&plan=month&currency=CNY"))
        .await;
    assert_eq!(checkout.status, StatusCode::OK);
    let text = checkout.text();
    for shown in [
        "Or renew automatically",
        "First charge: ¥10.00 now, for",
        "Then ¥10.00 for each period of 1 month, the next charge around",
        "through Sign Pay.",
        "The price changes only with your consent",
        "Cancel any time on the account page or in the mini program",
        "name=\"renew\" value=\"sign-pay\" checked",
        "<input type=\"checkbox\" name=\"renew_agree\" value=\"1\" required>",
        "Pay ¥10.00 and renew automatically",
    ] {
        assert!(text.contains(shown), "{shown} in {text}");
    }

    let refused = sign_month(&mut browser, &csrf, "").await;
    assert_eq!(refused.status, StatusCode::OK);
    assert!(
        refused
            .text()
            .contains("Tick the box to agree to auto-renewal."),
        "{}",
        refused.text()
    );
    assert!(
        mandates::of_user(&f.state.db, alice(&f).await)
            .await
            .unwrap()
            .is_empty()
    );

    let going = sign_month(&mut browser, &csrf, "1").await;
    assert_eq!(going.status, StatusCode::OK, "{}", going.text());
    let listed = mandates::of_user(&f.state.db, alice(&f).await)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    let pending = &listed[0];
    assert_eq!(pending.state, MandateState::Pending);
    assert_eq!(pending.price, 1000);
    assert_eq!(pending.plan, "month");
    let first = orders::get(&f.state.db, pending.first_order_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.status, Status::Pending);
    assert_eq!(first.mandate_id, Some(pending.id));
    assert_eq!(first.amount, 1000);
    let text = going.text();
    assert!(
        text.contains(&format!(
            "https://sign.example.com/pay/{}?contract={}",
            first.number, pending.number
        )),
        "{text}"
    );

    // The channel reports the contract and the payment.
    let reply = notify(
        &mut browser,
        &json!({
            "reports": [{
                "order": first.number,
                "kind": "paid",
                "channel-ref": "T-first",
                "amount": { "amount": 1000, "currency": "CNY" },
            }],
            "mandates": [{
                "mandate": pending.number,
                "kind": "signed",
                "channel-ref": "C-first",
                "at": 0,
            }],
            "answer": { "status": 0, "content-type": "", "body": "" },
        }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let active = mandate(&f, pending.id).await;
    assert_eq!(active.state, MandateState::Active);
    assert_eq!(active.channel_ref.as_deref(), Some("C-first"));
    assert_eq!(
        orders::get(&f.state.db, first.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        Status::Paid
    );
    assert!(signer.cancelled().is_empty());

    // The page tells of it, and auto-renewal is offered no more.
    let page = browser.get("/account/purchase/example-app").await.text();
    for shown in [
        "Example App renews automatically through Sign Pay: ¥10.00 each period",
        "Cancel auto-renewal",
    ] {
        assert!(page.contains(shown), "{shown} in {page}");
    }
    let checkout = browser
        .get(&format!("{CHECKOUT}?kind=plan&plan=month&currency=CNY"))
        .await
        .text();
    assert!(!checkout.contains("renew_agree"), "{checkout}");
    let again = sign_month(&mut browser, &csrf, "1").await;
    assert!(
        again
            .text()
            .contains("Auto-renewal of this product is on already."),
        "{}",
        again.text()
    );
}

#[tokio::test]
async fn a_trial_with_auto_renewal_starts_when_signed_and_ends_when_cancelled() {
    let (f, signer, _) = renewing().await;
    let mut browser = Browser::new(&f.state);
    let csrf = browser.sign_in().await;
    let user_id = alice(&f).await;
    let query = "?kind=plan&plan=pro-month&currency=CNY&trial=try-pro";

    let checkout = browser.get(&format!("{CHECKOUT}{query}")).await.text();
    for shown in [
        "The free trial of Pro, tried runs until",
        "nothing is charged now",
        "cancelling during the trial ends it at once",
        "Start the trial with auto-renewal",
    ] {
        assert!(checkout.contains(shown), "{shown} in {checkout}");
    }

    let signing = browser
        .post(
            CHECKOUT,
            &[
                ("csrf", &csrf),
                ("kind", "plan"),
                ("plan", "pro-month"),
                ("currency", "CNY"),
                ("trial", "try-pro"),
                ("agree", "1"),
                ("renew", CHANNEL),
                ("renew_agree", "1"),
            ],
        )
        .await;
    assert_eq!(signing.status, StatusCode::OK, "{}", signing.text());
    let text = signing.text();
    assert!(text.contains("<svg"), "{text}");
    let pending = mandates::of_user(&f.state.db, user_id).await.unwrap()[0].clone();
    assert_eq!(pending.trial.as_deref(), Some("try-pro"));
    assert_eq!(pending.first_order_id, None);
    let check = format!("/account/purchase/example-app?renewal={}", pending.id);
    assert!(text.contains(&check), "{text}");

    // Not signed yet; then signed: the trial starts.
    let waiting = browser.get(&check).await.text();
    assert!(
        waiting.contains("has not reported your signature yet"),
        "{waiting}"
    );
    signer.sign(&pending.number);
    let done = browser.get(&check).await.text();
    assert!(done.contains("Auto-renewal is on."), "{done}");
    let entitlement = gono_server_core::entitlements::get(
        &f.state.db,
        &f.state.products,
        user_id,
        "example-app",
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(entitlement.paid_until > db::unix_now() + 13 * DAY);

    // Cancelled during the trial: it ends now, at the channel too.
    let page = browser.get("/account/purchase/example-app").await;
    let form_csrf = page.csrf();
    let cancelled = browser
        .post(
            "/account/purchase/example-app/renewal",
            &[
                ("csrf", form_csrf.as_str()),
                ("action", "cancel"),
                ("mandate", &pending.id.to_string()),
            ],
        )
        .await;
    assert_eq!(cancelled.status, StatusCode::SEE_OTHER);
    assert_eq!(
        cancelled.location(),
        "/account/purchase/example-app?done=renew-cancelled"
    );
    let ended = mandate(&f, pending.id).await;
    assert_eq!(ended.state, MandateState::Cancelled);
    assert_eq!(ended.end_reason, Some(EndReason::Account));
    assert_eq!(ended.cancel_at, None);
    assert_eq!(signer.cancelled(), std::slice::from_ref(&pending.number));
    let left = gono_server_core::entitlements::get(
        &f.state.db,
        &f.state.products,
        user_id,
        "example-app",
        db::unix_now(),
    )
    .await
    .unwrap()
    .map_or(0, |entitlement| entitlement.paid_until);
    assert!(left <= db::unix_now() + 5, "{left}");
    let notice = browser
        .get("/account/purchase/example-app?done=renew-cancelled")
        .await
        .text();
    assert!(notice.contains("Auto-renewal is cancelled."), "{notice}");
}

#[tokio::test]
async fn the_renewal_job_gives_notice_charges_and_renews() {
    let (f, signer, _) = renewing().await;
    let user_id = alice(&f).await;
    alice_subscribes(&f, 2).await;
    // Nothing paid yet: the next period is due at once.
    let active = signed(&f, "month", 1000).await;
    let job = renewer(&f);

    // A channel that fails to take the notice is asked again later; nothing is charged.
    signer.notice_fails(true);
    job.run_once().await;
    let waiting = mandate(&f, active.id).await;
    let order_id = waiting.renewal_order_id.expect("a renewal order");
    assert_eq!(waiting.notice_order_id, None);
    assert!(waiting.next_at.unwrap() > db::unix_now() + 60);
    assert!(signer.charged().is_empty());

    signer.notice_fails(false);
    due_now(&f, active.id).await;
    job.run_once().await;
    let order = orders::get(&f.state.db, order_id).await.unwrap().unwrap();
    assert_eq!(signer.noticed(), std::slice::from_ref(&order.number));
    let noticed = mandate(&f, active.id).await;
    assert_eq!(noticed.notice_order_id, Some(order_id));
    assert!(signer.charged().is_empty(), "noticed, not yet charged");

    // Charged in the next pass: paid, the month granted, the next period waits.
    job.run_once().await;
    assert_eq!(signer.charged(), std::slice::from_ref(&order.number));
    let paid = orders::get(&f.state.db, order_id).await.unwrap().unwrap();
    assert_eq!(paid.status, Status::Paid);
    assert_eq!(paid.pay_method.as_deref(), Some("mandate"));
    let renewed = mandate(&f, active.id).await;
    assert_eq!(renewed.renewal_order_id, None);
    assert_eq!(renewed.failures, 0);
    let paid_until = mandates::paid_until(
        &f.state.db,
        &f.state.products,
        user_id,
        "example-app",
        db::unix_now(),
    )
    .await
    .unwrap();
    assert!(paid_until > db::unix_now() + 27 * DAY, "{paid_until}");
    job.run_once().await;
    let later = mandate(&f, active.id).await;
    assert_eq!(later.renewal_order_id, None);
    assert_eq!(later.next_at, Some(paid_until - mandates::RENEW_LEAD_SECS));
    assert_eq!(signer.charged().len(), 1);
    // The mini program is told once, though the payment was reported twice (the charge's
    // answer and the order's fulfilment).
    let told = queued(&f).await;
    assert_eq!(told.len(), 1, "{told:?}");
    let (message, body) = &told[0];
    assert_eq!(*message, Message::RenewalCharged);
    assert_eq!(body["product"], "example-app");
    assert_eq!(body["name"], "示例应用");
    assert_eq!(body["amount"], 1000);
    assert_eq!(body["currency"], "CNY");
    assert_eq!(body["until"], paid_until);
}

#[tokio::test]
async fn failed_charges_are_tried_again_mailed_and_end_the_mandate() {
    let (f, signer, mailer) = renewing().await;
    alice_subscribes(&f, 5).await;
    let active = signed(&f, "month", 1000).await;
    let job = renewer(&f);
    signer.charge(Charge::Refuse);

    for failure in 1..=mandates::MAX_FAILURES {
        // Notice, then charge.
        due_now(&f, active.id).await;
        job.run_once().await;
        due_now(&f, active.id).await;
        job.run_once().await;
        let now = mandate(&f, active.id).await;
        if failure < mandates::MAX_FAILURES {
            assert_eq!(now.failures, failure);
            assert_eq!(now.state, MandateState::Active);
            assert_eq!(now.renewal_order_id, None);
            // Twice as long each time.
            let wait = now.next_at.unwrap() - db::unix_now();
            let expected = mandates::RETRY_SECS << (failure - 1);
            assert!((expected - 5..=expected).contains(&wait), "{wait}");
        }
    }
    assert_eq!(signer.charged().len() as i64, mandates::MAX_FAILURES);
    let ended = mandate(&f, active.id).await;
    assert_eq!(ended.state, MandateState::Ended);
    assert_eq!(ended.end_reason, Some(EndReason::ChargeFailed));
    assert_eq!(signer.cancelled(), std::slice::from_ref(&active.number));
    let sent = mails(&mailer, mandates::MAX_FAILURES as usize).await;
    assert_eq!(sent.len() as i64, mandates::MAX_FAILURES, "{sent:?}");
    for failed in &sent[..sent.len() - 1] {
        assert!(
            failed
                .subject
                .ends_with(" / Example App: the renewal charge failed"),
            "{}",
            failed.subject
        );
        assert!(
            failed.text.contains("the fake channel says NOTENOUGH"),
            "{}",
            failed.text
        );
    }
    let last = sent.last().unwrap();
    assert!(
        last.subject.ends_with(" / Example App: auto-renewal ended"),
        "{}",
        last.subject
    );
    assert!(
        last.text.contains("the renewal charges failed"),
        "{}",
        last.text
    );
    // The mini program hears of each failure, and of the end.
    let told = queued(&f).await;
    assert_eq!(told.len() as i64, mandates::MAX_FAILURES, "{told:?}");
    for (message, body) in &told[..told.len() - 1] {
        assert_eq!(*message, Message::RenewalFailed);
        assert_eq!(body["amount"], 1000);
        assert!(
            body["reason"].as_str().unwrap().contains("NOTENOUGH"),
            "{body}"
        );
    }
    let (message, body) = told.last().unwrap();
    assert_eq!(*message, Message::RenewalEnded);
    assert_eq!(body["reason"], "多次扣款失败");
}

/// A charge the channel did not answer may have been taken: it is charged again (channels charge
/// an order once), it stays pending when the mandate moves to another plan, and no second order
/// of the period is placed while it is; paid late, it is paid once.
#[tokio::test]
async fn a_charge_without_an_answer_is_never_placed_twice() {
    let (f, signer, _) = renewing().await;
    let user_id = alice(&f).await;
    // Agreed as high as pro monthly's price: an upgrade moves it without a new consent.
    let active = signed(&f, "month", 3000).await;
    let job = renewer(&f);
    signer.charge(Charge::Fail);
    // Nothing paid yet: noticed, then charged in the next pass, without an answer.
    job.run_once().await;
    job.run_once().await;
    let order_id = mandate(&f, active.id).await.renewal_order_id.unwrap();
    let order = orders::get(&f.state.db, order_id).await.unwrap().unwrap();
    assert_eq!(signer.charged(), std::slice::from_ref(&order.number));
    assert_eq!(order.status, Status::Pending);
    assert_eq!(order.pay_method.as_deref(), Some("mandate"));
    assert_eq!(order.next_check_at, None);
    // Charged again later: the same order.
    due_now(&f, active.id).await;
    job.run_once().await;
    assert_eq!(
        signer.charged(),
        [order.number.clone(), order.number.clone()]
    );
    assert_eq!(
        mandate(&f, active.id).await.renewal_order_id,
        Some(order_id)
    );

    // An upgrade to pro monthly moves the mandate and lets the month's order go.
    grant_at(&f, "month", db::unix_now()).await;
    let upgrade = orders::create(
        &f.state.db,
        &f.state.products,
        &orders::NewOrder {
            user_id,
            product: "example-app",
            kind: orders::Kind::Upgrade,
            plan: "pro-month",
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: CHANNEL,
        },
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap();
    signer.pay(&upgrade.number);
    let engine = Engine::of(&f.state);
    assert_eq!(
        engine.check(&upgrade, None).await.unwrap().status,
        Status::Paid
    );
    let moved = mandate(&f, active.id).await;
    assert_eq!(
        (moved.plan.as_str(), moved.state, moved.renewal_order_id),
        ("pro-month", MandateState::Active, None)
    );
    // The channel may still take the month's charge: pending, and asked about.
    let let_go = orders::get(&f.state.db, order_id).await.unwrap().unwrap();
    assert_eq!(let_go.status, Status::Pending);
    assert!(let_go.next_check_at.is_some());

    // The next period, once due, waits for that charge.
    let paid_until = mandates::paid_until(
        &f.state.db,
        &f.state.products,
        user_id,
        "example-app",
        db::unix_now(),
    )
    .await
    .unwrap();
    let late = paid_until - mandates::RENEW_LEAD_SECS + 60;
    job.next_period(&moved, late).await.unwrap();
    let mandate_orders = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM orders WHERE mandate_id = ?")
            .bind(active.id)
            .fetch_one(&f.state.db)
            .await
            .unwrap()
    };
    assert_eq!(mandate_orders().await, 1, "a second order of the period");
    let waiting = mandate(&f, active.id).await;
    assert_eq!(waiting.renewal_order_id, None);
    assert_eq!(waiting.next_at, Some(late + 30 * 60));

    // Taken late after all: the month is paid once, and the next period is placed at its time.
    signer.pay(&let_go.number);
    assert_eq!(
        engine.check(&let_go, None).await.unwrap().status,
        Status::Paid
    );
    let paid_until = mandates::paid_until(
        &f.state.db,
        &f.state.products,
        user_id,
        "example-app",
        db::unix_now(),
    )
    .await
    .unwrap();
    assert!(paid_until > late + 27 * DAY, "{paid_until}");
    let late = paid_until - mandates::RENEW_LEAD_SECS + 60;
    job.next_period(&mandate(&f, active.id).await, late)
        .await
        .unwrap();
    assert_eq!(mandate_orders().await, 2);
    let next = mandate(&f, active.id).await.renewal_order_id.unwrap();
    let next = orders::get(&f.state.db, next).await.unwrap().unwrap();
    assert_eq!(
        (next.plan.as_str(), next.status),
        ("pro-month", Status::Pending)
    );
}

/// A mandate listed as due that waits for the account's consent by the time the job places its
/// period keeps the time it waits until: it is not cancelled before the time paid ends.
#[tokio::test]
async fn a_mandate_waiting_for_consent_keeps_its_time_when_the_job_comes_late() {
    let (f, _signer, _) = renewing().await;
    let job = renewer(&f);
    let listed = signed(&f, "month", 1000).await;
    // Before the job comes to it, the mandate waits for consent to a higher price until the
    // time paid ends.
    let now = db::unix_now();
    let until = now + 2 * DAY;
    assert!(
        mandates::ask_consent(&f.state.db, listed.id, 1200, until, now)
            .await
            .unwrap()
    );
    job.next_period(&listed, now).await.unwrap();
    let waiting = mandate(&f, listed.id).await;
    assert_eq!(waiting.state, MandateState::AwaitingConsent);
    assert_eq!(waiting.next_at, Some(until));
    assert_eq!(waiting.renewal_order_id, None);
}

/// The job listed the mandate as active before its renewal is due; before it comes to it, the
/// mandate waits for consent to a higher price: the job leaves the consent's deadline alone.
#[tokio::test]
async fn a_mandate_waiting_for_consent_keeps_its_time_when_the_job_comes_early() {
    let (f, _signer, _) = renewing().await;
    let job = renewer(&f);
    let now = db::unix_now();
    grant_at(&f, "month", now).await;
    let listed = signed(&f, "month", 1000).await;
    let until = now + 20 * DAY;
    assert!(
        mandates::ask_consent(&f.state.db, listed.id, 1200, until, now)
            .await
            .unwrap()
    );
    job.next_period(&listed, now).await.unwrap();
    let waiting = mandate(&f, listed.id).await;
    assert_eq!(waiting.state, MandateState::AwaitingConsent);
    assert_eq!(waiting.next_at, Some(until));
}

#[tokio::test]
async fn a_higher_price_waits_until_the_account_accepts_it() {
    let (f, signer, mailer) = renewing().await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    // Consented to ¥8; the month costs ¥10 now.
    alice_subscribes(&f, 1).await;
    let active = signed(&f, "month", 800).await;
    let job = renewer(&f);
    job.run_once().await;
    let waiting = mandate(&f, active.id).await;
    assert_eq!(waiting.state, MandateState::AwaitingConsent);
    assert_eq!(waiting.new_price, Some(1000));
    let told = queued(&f).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0, Message::RenewalPrice);
    assert_eq!(told[0].1["amount"], 800);
    assert_eq!(told[0].1["new_amount"], 1000);
    assert!(signer.noticed().is_empty());
    let sent = mails(&mailer, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]
            .subject
            .ends_with(" / Example App: accept the new price to keep renewing"),
        "{}",
        sent[0].subject
    );
    assert!(
        sent[0].text.contains("from ¥8.00 to ¥10.00 per period"),
        "{}",
        sent[0].text
    );

    let page = browser.get("/account/purchase/example-app").await;
    let text = page.text();
    for shown in [
        "The price went up from ¥8.00 to ¥10.00.",
        "Accept the new price",
        "Cancel auto-renewal",
    ] {
        assert!(text.contains(shown), "{shown} in {text}");
    }
    let csrf = page.csrf();
    let id = active.id.to_string();
    let accepted = browser
        .post(
            "/account/purchase/example-app/renewal",
            &[("csrf", &csrf), ("action", "accept"), ("mandate", &id)],
        )
        .await;
    assert_eq!(
        accepted.location(),
        "/account/purchase/example-app?done=renew-accepted"
    );
    let active = mandate(&f, active.id).await;
    assert_eq!(active.state, MandateState::Active);
    assert_eq!(active.price, 1000);

    // Another account's mandate, or one that is over, is not found.
    let other = browser
        .post(
            "/account/purchase/example-app/renewal",
            &[("csrf", &csrf), ("action", "accept"), ("mandate", "999")],
        )
        .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);

    // Charged at the accepted price.
    due_now(&f, active.id).await;
    job.run_once().await;
    let order = orders::get(
        &f.state.db,
        mandate(&f, active.id).await.renewal_order_id.unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(order.amount, 1000);
}

#[tokio::test]
async fn a_price_never_accepted_ends_the_mandate_with_the_time_paid() {
    let (f, signer, mailer) = renewing().await;
    let active = signed(&f, "month", 800).await;
    let job = renewer(&f);
    job.run_once().await;
    assert_eq!(
        mandate(&f, active.id).await.state,
        MandateState::AwaitingConsent
    );
    // The time paid ended.
    due_now(&f, active.id).await;
    job.run_once().await;
    let ended = mandate(&f, active.id).await;
    assert_eq!(ended.state, MandateState::Ended);
    assert_eq!(ended.end_reason, Some(EndReason::PriceNotAccepted));
    assert_eq!(signer.cancelled(), std::slice::from_ref(&active.number));
    let sent = mails(&mailer, 2).await;
    assert!(
        sent[1]
            .subject
            .ends_with(" / Example App: auto-renewal ended"),
        "{}",
        sent[1].subject
    );
    assert!(
        sent[1].text.contains("the new price was not accepted"),
        "{}",
        sent[1].text
    );
}

/// Grants alice a month 27 days before `now`: it ends 1 to 4 days from now, within the
/// reminder's lead.
async fn month_ending_soon(f: &Fixture, now: i64) {
    use gono_server_core::{
        audit::Actor,
        entitlements::{self, NewGrant, Source},
    };

    entitlements::grant(
        &f.state.db,
        &f.state.products,
        alice(f).await,
        &NewGrant::of(
            f.state.products.find("example-app").unwrap(),
            f.state.products.plan("example-app", "month").unwrap().1,
            Source::Admin,
            Actor::Cli,
        ),
        now - 27 * DAY,
    )
    .await
    .unwrap();
}

/// A janitor that sends the renewal reminders through `mailer`.
fn reminding(f: &Fixture, mailer: &Arc<MemoryMailer>) -> Janitor {
    Janitor {
        db: f.state.db.clone(),
        uploads: f.state.uploads.clone(),
        s3: None,
        layout: f.state.dav.fs().layout().clone(),
        deleted_retention_secs: 7 * DAY,
        billing_retention_years: 10,
        reminders: Some(Reminders {
            mailer: Some(mailer.clone()),
            base_url: super::ORIGIN.parse().unwrap(),
            products: f.state.products.clone(),
            plugins: f.state.plugins.clone(),
        }),
        quota: None,
        deletions: None,
    }
}

#[tokio::test]
async fn the_reminder_before_a_renewal_says_what_is_charged() {
    let (f, _, mailer) = renewing().await;
    let now = db::unix_now();
    month_ending_soon(&f, now).await;
    signed(&f, "month", 1000).await;
    alice_subscribes(&f, 1).await;
    let janitor = reminding(&f, &mailer);
    janitor.run_once().await;
    let sent = mails(&mailer, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]
            .subject
            .ends_with(" / Example App renews automatically soon"),
        "{}",
        sent[0].subject
    );
    for part in [
        "¥10.00 is charged through Sign Pay",
        "/account/purchase/example-app",
    ] {
        assert!(sent[0].text.contains(part), "{part}: {}", sent[0].text);
    }
    let told = queued(&f).await;
    assert_eq!(told.len(), 1, "{told:?}");
    let (message, body) = &told[0];
    assert_eq!(*message, Message::RenewalReminder);
    assert_eq!(body["amount"], 1000);
    assert!(body["channel"].is_string(), "{body}");
    assert!(body["until"].as_i64().unwrap() > now + DAY, "{body}");

    // Without mail the mini program is still reminded.
    sqlx::query("DELETE FROM mp_messages")
        .execute(&f.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE entitlements SET reminded_until = NULL")
        .execute(&f.state.db)
        .await
        .unwrap();
    alice_subscribes(&f, 1).await;
    let without_mail = Janitor {
        reminders: janitor.reminders.clone().map(|reminders| Reminders {
            mailer: None,
            ..reminders
        }),
        ..janitor
    };
    without_mail.run_once().await;
    assert_eq!(queued(&f).await[0].0, Message::RenewalReminder);
    assert_eq!(mailer.sent().len(), 1);
}

#[tokio::test]
async fn the_reminder_asks_for_consent_to_a_higher_price() {
    let (f, signer, mailer) = renewing().await;
    let now = db::unix_now();
    month_ending_soon(&f, now).await;
    // Consented to ¥8; the month costs ¥10 now. The reminder comes before the renewal order.
    let active = signed(&f, "month", 800).await;
    alice_subscribes(&f, 1).await;
    reminding(&f, &mailer).run_once().await;
    let waiting = mandate(&f, active.id).await;
    assert_eq!(waiting.state, MandateState::AwaitingConsent);
    assert_eq!(waiting.new_price, Some(1000));
    let sent = mails(&mailer, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]
            .subject
            .ends_with(" / Example App: accept the new price to keep renewing"),
        "{}",
        sent[0].subject
    );
    let told = queued(&f).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0, Message::RenewalPrice);
    assert_eq!(told[0].1["amount"], 800);
    assert_eq!(told[0].1["new_amount"], 1000);
    // The renewal job charges nothing until the account accepts.
    renewer(&f).run_once().await;
    assert!(signer.noticed().is_empty());
    assert_eq!(
        mandate(&f, active.id).await.state,
        MandateState::AwaitingConsent
    );
}

/// [`renewing`], with a perpetual licence of the higher tier on sale as well, whose updates are
/// renewed for ¥20 a year.
async fn renewing_with_a_licence() -> (Fixture, Arc<MemoryMailer>) {
    let (mut f, _, mailer) = renewing().await;
    let registry = format!(
        "{REGISTRY}
[products.example-app.plans.pro-licence]
kind = \"perpetual\"
tier = \"pro\"
updates_months = 12
name = \"Pro licence\"

[products.example-app.sale]
channels = [\"{CHANNEL}\"]

[products.example-app.sale.renewal_prices.CNY]
pro-licence = \"20\"
"
    )
    .replace(
        "pro-month = \"30\"\n",
        "pro-month = \"30\"\npro-licence = \"100\"\n",
    );
    f.state.products = Arc::new(Products::from_toml(&registry).unwrap());
    (f, mailer)
}

/// Grants alice `plan` of example-app at `at`.
async fn grant_at(f: &Fixture, plan: &str, at: i64) {
    use gono_server_core::entitlements::{self, NewGrant, Source};

    let (product, plan) = f.state.products.plan("example-app", plan).unwrap();
    entitlements::grant(
        &f.state.db,
        &f.state.products,
        alice(f).await,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        at,
    )
    .await
    .unwrap();
}

/// The reminder before a perpetual licence's updates end looks at a mandate of a perpetual
/// plan only: a mandate of a subscription renews the time paid, which ends later. And the
/// reminder before a subscription ends looks at a mandate of a subscription only.
#[tokio::test]
async fn the_reminder_takes_only_a_mandate_of_what_ends() {
    let (f, mailer) = renewing_with_a_licence().await;
    let now = db::unix_now();
    // The licence's updates end within two or three days; a month of the lower tier runs after
    // them.
    grant_at(&f, "pro-licence", now - 363 * DAY).await;
    grant_at(&f, "month", now - 363 * DAY).await;
    // Auto-renewal of the month, consented to at ¥8 while it costs ¥10 now.
    let monthly = signed(&f, "month", 800).await;
    alice_subscribes(&f, 1).await;
    reminding(&f, &mailer).run_once().await;
    let sent = mails(&mailer, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].subject.ends_with("Example App updates end soon"),
        "{}",
        sent[0].subject
    );
    // The month's mandate is left alone: neither quoted nor asked to consent.
    let left = mandate(&f, monthly.id).await;
    assert_eq!(left.state, MandateState::Active);
    assert_eq!(left.new_price, None);
    assert_eq!(left.next_at, monthly.next_at);
    assert!(queued(&f).await.is_empty());

    // A month of its own, ending soon, with auto-renewal of the licence's updates at ¥15
    // (¥20 now): the subscription's reminder, and the licence's mandate left alone too.
    let (f, mailer) = renewing_with_a_licence().await;
    month_ending_soon(&f, now).await;
    let updates = signed(&f, "pro-licence", 1500).await;
    alice_subscribes(&f, 1).await;
    reminding(&f, &mailer).run_once().await;
    let sent = mails(&mailer, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        !sent[0].subject.contains("renews automatically")
            && !sent[0].subject.contains("accept the new price"),
        "{}",
        sent[0].subject
    );
    let left = mandate(&f, updates.id).await;
    assert_eq!(left.state, MandateState::Active);
    assert_eq!(left.new_price, None);
    assert!(queued(&f).await.is_empty());
}

#[tokio::test]
async fn the_channel_cancelling_a_mandate_ends_it_and_mails() {
    let (f, signer, mailer) = renewing().await;
    let active = signed(&f, "month", 1000).await;
    let mut browser = Browser::new(&f.state);
    let reply = notify(
        &mut browser,
        &json!({
            "mandates": [{
                "mandate": active.number,
                "kind": "cancelled",
                "at": 0,
            }],
            "answer": { "status": 0, "content-type": "", "body": "" },
        }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let ended = mandate(&f, active.id).await;
    assert_eq!(ended.state, MandateState::Cancelled);
    assert_eq!(ended.end_reason, Some(EndReason::Channel));
    // It cancelled it itself.
    assert!(signer.cancelled().is_empty());
    let sent = mails(&mailer, 1).await;
    assert!(
        sent[0]
            .subject
            .ends_with(" / Example App: auto-renewal ended"),
        "{}",
        sent[0].subject
    );
}

/// Registers a device of example-app for alice; its `Authorization` header.
async fn device_of_alice(f: &Fixture) -> String {
    use gono_server_core::{
        devices::{EndpointId, NewDevice, Registration},
        login_flows,
    };
    let now = db::unix_now();
    let new = NewDevice {
        endpoint_id: EndpointId([7; 32]),
        product: "example-app".to_owned(),
        platform: "ios".to_owned(),
        name: "Phone".to_owned(),
        version: String::new(),
    };
    let (flow, _) = login_flows::create_device(&f.state.db, &new, now)
        .await
        .unwrap()
        .unwrap();
    let found = login_flows::find(&f.state.db, flow.login_token.expose_secret(), now)
        .await
        .unwrap()
        .unwrap();
    login_flows::grant(&f.state.db, found.id, alice(f).await, None, now)
        .await
        .unwrap();
    let (_, registration) = login_flows::complete_device(
        &f.state.db,
        &f.state.products,
        flow.poll_token.expose_secret(),
        now,
    )
    .await
    .unwrap()
    .done()
    .unwrap();
    let Registration::Registered { app_password, .. } = registration else {
        panic!("registered");
    };
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("alice:{}", app_password.expose_secret()))
    )
}

fn store_purchase(channel_ref: &str, original: Option<&str>) -> Value {
    json!({
        "sku": "app.month",
        "channel-ref": channel_ref,
        "original-ref": original,
        "amount": { "amount": 600, "currency": "CNY" },
        "at": db::unix_now(),
        "expires": null,
        "state": "active",
    })
}

#[tokio::test]
async fn devices_send_store_receipts_and_notifications_renew_them() {
    let (f, signer, _) = renewing().await;
    let user_id = alice(&f).await;
    let device = device_of_alice(&f).await;
    let mut app = Browser::new(&f.state);
    let path = format!("/gono/v1/payments/{CHANNEL}/receipts");
    let send = |authorization: Option<String>, body: Value| {
        let path = path.clone();
        let router = Browser::new(&f.state);
        async move {
            let mut router = router;
            let mut headers = vec![("Content-Type", "application/json".to_owned())];
            if let Some(authorization) = authorization {
                headers.push(("Authorization", authorization));
            }
            let headers: Vec<(&str, &str)> =
                headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            router
                .send("POST", &path, &headers, Body::from(body.to_string()))
                .await
        }
    };

    // Only an account's device or mini program.
    let anonymous = send(None, json!([store_purchase("T1", None)])).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    let taken = send(
        Some(device.clone()),
        json!([store_purchase("T1", None), { "sku": "app.year", "channel-ref": "T9", "original-ref": null, "amount": { "amount": 1, "currency": "CNY" }, "at": 0, "expires": null, "state": "active" }]),
    )
    .await;
    assert_eq!(taken.status, StatusCode::OK, "{}", taken.text());
    let body: Value = serde_json::from_slice(&taken.body).unwrap();
    let purchases = body["purchases"].as_array().unwrap();
    assert_eq!(purchases[0]["channel_ref"], "T1");
    assert_eq!(purchases[0]["outcome"], "granted");
    assert!(purchases[0]["order"].is_i64());
    assert_eq!(purchases[1]["outcome"], "unknown_sku");
    assert_eq!(purchases[1]["order"], Value::Null);
    let order = orders::get(&f.state.db, purchases[0]["order"].as_i64().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(order.status, Status::Paid);
    assert_eq!(order.amount, 600);
    assert_eq!(order.channel, CHANNEL);

    // Sent again: known.
    let again = send(Some(device.clone()), json!([store_purchase("T1", None)])).await;
    let body: Value = serde_json::from_slice(&again.body).unwrap();
    assert_eq!(body["purchases"][0]["outcome"], "known");
    assert_eq!(body["purchases"][0]["order"], order.id);

    // Of the store's sandbox, which the channel does not take; of a kind this server does not
    // know; shared by a family member (booked at 0), and of two units.
    let mut sandbox = store_purchase("T5", None);
    sandbox["environment"] = json!("sandbox");
    let mut later = store_purchase("T6", None);
    later["ownership"] = json!({ "other": { "name": "gifted", "data": "{}" } });
    let mut shared = store_purchase("T7", None);
    shared["ownership"] = json!("family-shared");
    let mut two = store_purchase("T8", None);
    two["quantity"] = json!(2);
    two["amount"] = json!({ "amount": 1200, "currency": "CNY" });
    let more = send(Some(device.clone()), json!([sandbox, later, shared, two])).await;
    assert_eq!(more.status, StatusCode::OK, "{}", more.text());
    let body: Value = serde_json::from_slice(&more.body).unwrap();
    let outcomes: Vec<&str> = body["purchases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|purchase| purchase["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(
        outcomes,
        ["unsupported", "unsupported", "granted", "granted"]
    );
    assert_eq!(body["purchases"][0]["order"], Value::Null);
    let order_of = |at: usize| {
        let id = body["purchases"][at]["order"].as_i64().unwrap();
        let db = f.state.db.clone();
        async move { orders::get(&db, id).await.unwrap().unwrap() }
    };
    let shared = order_of(2).await;
    assert_eq!((shared.status, shared.amount), (Status::Paid, 0));
    let two = order_of(3).await;
    assert_eq!((two.amount, two.quantity), (1200, 2));
    assert!(
        receipts::by_channel_ref(&f.state.db, CHANNEL, "T5")
            .await
            .unwrap()
            .is_none()
    );

    // The store's notification of the renewal is alice's.
    let reply = notify(
        &mut app,
        &json!({
            "purchases": [store_purchase("T2", Some("T1"))],
            "answer": { "status": 0, "content-type": "", "body": "" },
        }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let renewal = receipts::by_channel_ref(&f.state.db, CHANNEL, "T2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renewal.user_id, user_id);
    assert_eq!(
        receipts::of_user(&f.state.db, user_id).await.unwrap().len(),
        4
    );

    // Refused by the plugin; too large; a channel that takes no receipts.
    signer.refuse_receipts();
    let refused = send(Some(device.clone()), json!([])).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(body["error"], "refused");
    assert_eq!(body["reason"], "bad_receipt");
    let large = send(
        Some(device.clone()),
        Value::String("x".repeat(crate::renewals::MAX_RECEIPT_BYTES + 1)),
    )
    .await;
    assert_eq!(large.status, StatusCode::PAYLOAD_TOO_LARGE);
    let elsewhere = app
        .send(
            "POST",
            "/gono/v1/payments/nothing/receipts",
            &[("Authorization", &device)],
            Body::from("[]"),
        )
        .await;
    assert_eq!(elsewhere.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_upgrade_at_the_price_agreed_moves_auto_renewal_and_tells_the_mini_program() {
    let (f, signer, _mailer) = renewing().await;
    alice_subscribes(&f, 1).await;
    // A month of basic, renewing automatically at a price agreed as high as pro monthly's.
    super::commerce::paid(&f, orders::Kind::Plan, "month", 1).await;
    let active = signed(&f, "month", 3000).await;

    let upgrade = orders::create(
        &f.state.db,
        &f.state.products,
        &orders::NewOrder {
            user_id: alice(&f).await,
            product: "example-app",
            kind: orders::Kind::Upgrade,
            plan: "pro-month",
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: CHANNEL,
        },
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap();
    signer.pay(&upgrade.number);
    let paid = Engine::of(&f.state).check(&upgrade, None).await.unwrap();
    assert_eq!(paid.status, Status::Paid);

    // No price to accept: it renews pro monthly at once, and the mini program says so.
    let moved = mandate(&f, active.id).await;
    assert_eq!(
        (
            moved.plan.as_str(),
            moved.state,
            moved.price,
            moved.new_price
        ),
        ("pro-month", MandateState::Active, 3000, None)
    );
    let told = queued(&f).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0, Message::RenewalChanged);
    assert_eq!(told[0].1["plan"], "Pro monthly");
    assert_eq!(told[0].1["amount"], 3000);
}

/// A mandate the account began to sign but never signed follows an upgrade too, but renews
/// nothing yet: the mini program is not told of a plan it renews.
#[tokio::test]
async fn an_upgrade_tells_nothing_of_a_mandate_never_signed() {
    let (f, signer, _mailer) = renewing().await;
    alice_subscribes(&f, 1).await;
    super::commerce::paid(&f, orders::Kind::Plan, "month", 1).await;
    let pending = mandates::create(
        &f.state.db,
        &mandates::NewMandate {
            user_id: alice(&f).await,
            product: "example-app",
            plan: "month",
            currency: "CNY",
            price: 3000,
            channel: CHANNEL,
            method: None,
            trial: None,
            pays: mandates::Pays::Plan,
        },
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap();

    let upgrade = orders::create(
        &f.state.db,
        &f.state.products,
        &orders::NewOrder {
            user_id: alice(&f).await,
            product: "example-app",
            kind: orders::Kind::Upgrade,
            plan: "pro-month",
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: CHANNEL,
        },
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap();
    signer.pay(&upgrade.number);
    let paid = Engine::of(&f.state).check(&upgrade, None).await.unwrap();
    assert_eq!(paid.status, Status::Paid);
    let moved = mandate(&f, pending.id).await;
    assert_eq!(
        (moved.plan.as_str(), moved.state),
        ("pro-month", MandateState::Pending)
    );
    let told = queued(&f).await;
    assert!(told.is_empty(), "{told:?}");
}

#[tokio::test]
async fn an_upgrade_moves_auto_renewal_to_the_higher_plan_and_asks_for_its_price() {
    let (f, signer, mailer) = renewing().await;
    let mut browser = Browser::new(&f.state);
    browser.sign_in().await;
    alice_subscribes(&f, 1).await;
    // A month of basic, renewing automatically at ¥10.
    super::commerce::paid(&f, orders::Kind::Plan, "month", 1).await;
    let active = signed(&f, "month", 1000).await;

    // Upgraded to pro monthly (¥30), paid at the channel.
    let upgrade = orders::create(
        &f.state.db,
        &f.state.products,
        &orders::NewOrder {
            user_id: alice(&f).await,
            product: "example-app",
            kind: orders::Kind::Upgrade,
            plan: "pro-month",
            quantity: 1,
            currency: "CNY",
            coupon: None,
            channel: CHANNEL,
        },
        db::unix_now(),
    )
    .await
    .unwrap()
    .unwrap();
    signer.pay(&upgrade.number);
    let paid = Engine::of(&f.state).check(&upgrade, None).await.unwrap();
    assert_eq!(paid.status, Status::Paid);

    let moved = mandate(&f, active.id).await;
    assert_eq!(moved.plan, "pro-month");
    assert_eq!(moved.state, MandateState::AwaitingConsent);
    assert_eq!((moved.price, moved.new_price), (1000, Some(3000)));
    let sent = mails(&mailer, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]
            .subject
            .ends_with(" / Example App: accept the price of your new plan to keep renewing"),
        "{}",
        sent[0].subject
    );
    for said in [
        "moves from Monthly to Pro monthly",
        "from ¥10.00 to ¥30.00",
        "/account/purchase/example-app",
    ] {
        assert!(sent[0].text.contains(said), "{said} in {}", sent[0].text);
    }
    let told = queued(&f).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0, Message::RenewalPrice);
    assert_eq!(told[0].1["amount"], 1000);
    assert_eq!(told[0].1["new_amount"], 3000);

    let page = browser.get("/account/purchase/example-app").await.text();
    for shown in [
        "The price went up from ¥10.00 to ¥30.00.",
        "Accept the new price",
    ] {
        assert!(page.contains(shown), "{shown} in {page}");
    }

    // The upgrade refunded in full: auto-renewal renews the month again at its price, and the
    // account is told.
    let refunded = Engine::of(&f.state)
        .refund(&RefundAsk {
            order_id: upgrade.id,
            amount: None,
            effect: Effect::Full,
            reason: "asked by the buyer",
            actor: Actor::Admin,
            admin: Some("root"),
            client_ip: None,
            record_only: true,
        })
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(refunded, RefundDone::Recorded(_)));
    let back = mandate(&f, active.id).await;
    assert_eq!(
        (back.plan.as_str(), back.state, back.price, back.new_price),
        ("month", MandateState::Active, 1000, None)
    );
    let sent = mails(&mailer, 2).await;
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(
        sent[1]
            .subject
            .ends_with(" / Example App: auto-renewal is back on your earlier plan"),
        "{}",
        sent[1].subject
    );
    for said in [
        "moves back from Pro monthly to Monthly",
        "¥10.00",
        "改回",
        "/account/purchase/example-app",
    ] {
        assert!(sent[1].text.contains(said), "{said} in {}", sent[1].text);
    }
    // The mini program is told too: the plan it renews now, at its price.
    let told = queued(&f).await;
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[1].0, Message::RenewalChanged);
    assert_eq!(told[1].1["plan"], "Monthly");
    assert_eq!(told[1].1["amount"], 1000);
    assert!(told[1].1["until"].as_i64().unwrap() > 0, "{told:?}");
}
