//! The plugin host with the test plugins (`builtin:test`, crates/plugins/test-plugin, which
//! the `builtin-test` feature embeds; crates/plugins/test-product) and the example product
//! plugin: imports, limits, failures, loading, hooks.

#![cfg(feature = "runtime")]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use gono_server_core::plugin_config::PluginRef;
use gono_server_plugins::events::{Event, EventKind, OrderPaid};
use gono_server_plugins::fixture::{Exchange, Replay};
use gono_server_plugins::payment_types::{
    Action, Error as PaymentError, Failure, MethodKind, MethodRequest, NotificationRequest, Order,
    Payer, ReceiptRequest, RefundRequest, ReportKind,
};
use gono_server_plugins::product_types::{
    Block, Bonus, CodeInfo, Device, DevicePrincipal, ForeignCode, Grant, GrantSource, Licence,
    Principal, Purchase, Request, Response, Surface, TopUp,
};
use gono_server_plugins::services::{
    Account, Accounts, Commerce, CommerceError, Entitlement, FixedClock, MemoryStore, NoNetwork,
    Organization, QuotaSource, Services, Storage, Transport, Unavailable, WeChat, WeChatError,
};
use gono_server_plugins::types::{Client, Method, Money, OrderKind};
use gono_server_plugins::{
    CallError, Hooks, Host, LoadError, Payment, Plugin, Product, Spec, World, sha256_hex,
};
use serde_json::{Value, json};

const NOW: i64 = 1_800_000_000;

fn keys_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/keys")
}

fn keys() -> BTreeMap<String, PathBuf> {
    ["rsa", "rsa-public", "ec", "ec-public", "ed", "ed-public"]
        .into_iter()
        .map(|name| (name.to_owned(), keys_dir().join(format!("{name}.pem"))))
        .chain(
            ["aes", "notify", "partner", "token"]
                .into_iter()
                .map(|name| (name.to_owned(), keys_dir().join(format!("{name}.key")))),
        )
        .collect()
}

fn services(http: Arc<dyn Transport>) -> Services {
    Services::isolated(Arc::new(FixedClock(NOW)), http)
}

fn spec(world: World, source: PluginRef) -> Spec {
    let mut spec = Spec::bare("test-pay", world, source);
    spec.keys = keys();
    spec.http_hosts = vec!["api.example.com".into()];
    spec.settings = json!({"api": "https://api.example.com", "mchid": "1900"});
    spec.base_url = "https://cloud.example.com".into();
    spec
}

async fn payment_with(services: Services, edit: impl FnOnce(&mut Spec)) -> Arc<dyn Payment> {
    let host = Host::new(services).unwrap();
    let mut spec = spec(World::Payment, PluginRef::Builtin("test".into()));
    edit(&mut spec);
    match host.load(&spec).await.unwrap().plugin {
        Plugin::Payment(plugin) => plugin,
        Plugin::Product(_) => panic!("a product plugin"),
    }
}

async fn payment(http: Arc<dyn Transport>) -> Arc<dyn Payment> {
    payment_with(services(http), |_| {}).await
}

fn order(number: &str) -> Order {
    Order {
        id: 1,
        number: number.into(),
        account: 42,
        product: "example-app".into(),
        plan: "month".into(),
        description: "Example App, 1 month".into(),
        price: Money {
            amount: 2880,
            currency: "CNY".into(),
        },
        created: NOW,
        expires: NOW + 7200,
        channel_ref: None,
        mandate: None,
        kind: OrderKind::Plan,
        quantity: 1,
        organization: None,
        extra: String::new(),
    }
}

/// A foreign code `text` that `account` redeems.
fn foreign(text: &str, account: i64) -> ForeignCode {
    ForeignCode {
        text: text.to_owned(),
        account,
        language: "en".into(),
        extra: String::new(),
    }
}

fn payer() -> Payer {
    Payer {
        client: Client::Browser,
        ip: "203.0.113.7".into(),
        platform_id: None,
        language: "en".into(),
        extra: String::new(),
    }
}

/// Calls `create` with a method of the test plugin and reads its JSON answer.
async fn create(plugin: &dyn Payment, method: &str, return_url: &str) -> Result<Value, CallError> {
    match plugin
        .create(&order("A1"), method, return_url, &payer())
        .await?
    {
        Ok(Action::ClientCall(json)) => Ok(serde_json::from_str(&json).unwrap()),
        other => panic!("{other:?}"),
    }
}

fn exchanges(value: Value) -> Vec<Exchange> {
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn the_builtin_test_plugin_loads_as_a_payment_plugin() {
    let host = Host::new(services(Arc::new(NoNetwork))).unwrap();
    let loaded = host
        .load(&spec(World::Payment, PluginRef::Builtin("test".into())))
        .await
        .unwrap();
    let inspection = &loaded.inspection;
    assert_eq!(inspection.world, World::Payment);
    assert_eq!(inspection.version, "1.0.0");
    assert_eq!(
        inspection.sha256,
        sha256_hex(gono_server_plugins::builtin::get("test").unwrap())
    );
    for export in ["channel", "receipts", "mandates"] {
        let name = format!("gono:commerce/{export}@1.0.0");
        assert!(inspection.exports.contains(&name), "{inspection:?}");
    }
    assert!(inspection.trapping_imports.is_empty(), "{inspection:?}");

    let Plugin::Payment(plugin) = loaded.plugin else {
        panic!("not a payment plugin");
    };
    assert_eq!(plugin.id(), "test-pay");
    let support = plugin.supports().await.unwrap();
    assert!(support.receipts && !support.mandates);
    let methods = plugin
        .methods(&MethodRequest::new(Client::WechatMiniProgram, "zh"))
        .await
        .unwrap();
    assert_eq!(methods[0].kind, MethodKind::ClientCall);
    assert_eq!(methods[0].label, "测试");

    // Loaded as a product plugin, it is refused.
    let error = host
        .load(&spec(World::Product, PluginRef::Builtin("test".into())))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, LoadError::WrongWorld { .. }), "{error}");
}

#[tokio::test]
async fn files_load_only_with_their_pin() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.wasm");
    std::fs::write(&path, gono_server_plugins::builtin::get("test").unwrap()).unwrap();
    let host = Host::new(services(Arc::new(NoNetwork))).unwrap();
    let mut spec = spec(World::Payment, PluginRef::File(path.clone()));

    let error = host.load(&spec).await.err().unwrap();
    assert!(matches!(error, LoadError::Unpinned { .. }), "{error}");
    spec.sha256 = Some("0".repeat(64));
    let error = host.load(&spec).await.err().unwrap();
    assert!(matches!(error, LoadError::Mismatch { .. }), "{error}");
    spec.sha256 = Some(sha256_hex(&std::fs::read(&path).unwrap()));
    host.load(&spec).await.unwrap();

    std::fs::write(&path, b"not a component").unwrap();
    spec.sha256 = Some(sha256_hex(b"not a component"));
    let error = host.load(&spec).await.err().unwrap();
    assert!(matches!(error, LoadError::Invalid(_)), "{error}");

    // A key file that is no key.
    spec.source = PluginRef::Builtin("test".into());
    spec.keys.insert("broken".into(), keys_dir().join("README"));
    spec.keys
        .insert("missing".into(), keys_dir().join("missing.pem"));
    let error = host.load(&spec).await.err().unwrap();
    assert!(
        matches!(&error, LoadError::Key { name, .. } if name == "missing"),
        "{error}"
    );

    // A name the configuration would refuse ([payments.<id>.keys]).
    spec.keys.clear();
    spec.keys
        .insert("api_v3".into(), keys_dir().join("notify.key"));
    let error = host.load(&spec).await.err().unwrap();
    assert!(
        matches!(&error, LoadError::Key { name, .. } if name == "api_v3"),
        "{error}"
    );
}

#[tokio::test]
async fn context_clock_random_and_log_reach_the_plugin() {
    let plugin = payment(Arc::new(NoNetwork)).await;
    let echo = create(&*plugin, "echo", "").await.unwrap();
    assert_eq!(
        echo,
        json!({
            "id": "test-pay",
            "base_url": "https://cloud.example.com",
            "settings": {"api": "https://api.example.com", "mchid": "1900"},
            "now": NOW,
            "random": 16,
            "order": "A1",
            "amount": 2880,
            "ip": "203.0.113.7",
        })
    );
    // A message of 10 000 characters is cut, not refused.
    assert_eq!(create(&*plugin, "log", "").await.unwrap(), json!("logged"));
}

#[tokio::test]
async fn a_trap_fails_one_call_only() {
    let plugin = payment(Arc::new(NoNetwork)).await;
    let error = create(&*plugin, "trap", "").await.unwrap_err();
    let CallError::Trap(message) = &error else {
        panic!("{error:?}");
    };
    assert!(message.contains("asked to trap"), "{message}");
    // The next call gets a fresh instance.
    assert_eq!(create(&*plugin, "echo", "").await.unwrap()["order"], "A1");
    // An unknown method is the plugin's own error, not a failed call.
    let answer = plugin
        .create(&order("A1"), "nope", "", &payer())
        .await
        .unwrap();
    assert_eq!(
        answer,
        Err(PaymentError::Failed(Failure::permanent("no method nope")))
    );
}

#[tokio::test]
async fn memory_is_capped_at_64_mib() {
    let plugin = payment(Arc::new(NoNetwork)).await;
    let error = create(&*plugin, "alloc", "").await.unwrap_err();
    assert!(matches!(error, CallError::Trap(_)), "{error:?}");
    assert_eq!(create(&*plugin, "echo", "").await.unwrap()["random"], 16);
}

#[tokio::test]
async fn a_call_stops_after_five_seconds() {
    let plugin = payment(Arc::new(NoNetwork)).await;
    let started = Instant::now();
    let error = create(&*plugin, "loop", "").await.unwrap_err();
    assert!(matches!(error, CallError::Timeout(5)), "{error:?}");
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(5) && took < Duration::from_secs(8),
        "{took:?}"
    );
    assert_eq!(create(&*plugin, "echo", "").await.unwrap()["order"], "A1");
}

/// A clock that runs: `http-slow` waits for 6 s of it.
struct RunningClock;

impl gono_server_plugins::services::Clock for RunningClock {
    fn now(&self) -> (i64, u32) {
        gono_server_plugins::services::SystemClock.now()
    }
}

#[tokio::test]
async fn a_call_that_sent_a_request_has_thirty_seconds() {
    let replay = Arc::new(Replay::new(exchanges(json!([
        {"request": {"method": "get", "url": "https://api.example.com/slow"}, "response": {"status": 204}}
    ]))));
    let services = Services::isolated(Arc::new(RunningClock), replay);
    let plugin = payment_with(services, |_| {}).await;
    assert_eq!(
        create(&*plugin, "http-slow", "https://api.example.com/slow")
            .await
            .unwrap(),
        json!("slow")
    );
}

#[tokio::test]
async fn http_goes_to_allowed_hosts_only() {
    let replay = Arc::new(Replay::new(exchanges(json!([
        {"request": {"method": "post", "url": "https://api.example.com/ping", "body": "ping"},
         "response": {"status": 200, "headers": [["content-type", "text/plain"]], "body": "pong"}}
    ]))));
    let plugin = payment(replay.clone()).await;
    let answer = create(&*plugin, "http", "https://api.example.com/ping")
        .await
        .unwrap();
    assert_eq!(answer["status"], 200);
    assert_eq!(answer["body"], "pong");

    for url in [
        "https://evil.example.com/ping",
        "http://api.example.com/ping",
    ] {
        let answer = create(&*plugin, "http", url).await.unwrap();
        assert!(
            answer["error"]
                .as_str()
                .unwrap()
                .starts_with("Error::Forbidden("),
            "{url}: {answer}"
        );
    }
    // The refused requests never reached the transport.
    assert_eq!(replay.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn named_secrets_go_into_headers_the_plugin_never_reads() {
    let replay = Arc::new(Replay::new(exchanges(json!([
        {"request": {"method": "get", "url": "https://api.example.com/me"},
         "response": {"status": 200, "headers": [], "body": "me"}}
    ]))));
    let plugin = payment(replay.clone()).await;
    let answer = create(&*plugin, "http-secret", "https://api.example.com/me")
        .await
        .unwrap();
    assert_eq!(answer["status"], 200, "{answer}");
    let sent = replay.sent.lock().unwrap().clone();
    assert_eq!(
        sent[0].headers,
        [("authorization".to_owned(), "Bearer secret-token".to_owned())]
    );

    // A key the plugin does not have: refused, nothing sent.
    let replay = Arc::new(Replay::new(Vec::new()));
    let plugin = payment_with(services(replay.clone()), |spec| {
        spec.keys.remove("token");
    })
    .await;
    let answer = create(&*plugin, "http-secret", "https://api.example.com/me")
        .await
        .unwrap();
    assert!(
        answer["error"]
            .as_str()
            .unwrap()
            .starts_with("Error::Forbidden("),
        "{answer}"
    );
    assert!(replay.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_store_keeps_values_per_plugin() {
    let store = Arc::new(MemoryStore::default());
    let mut services = services(Arc::new(NoNetwork));
    services.store = store.clone();
    let plugin = payment_with(services.clone(), |_| {}).await;
    let answer = create(&*plugin, "store", "").await.unwrap();
    assert_eq!(
        answer,
        json!({
            "put": "Ok(())",
            "added_again": "Ok(false)",
            "added": "Ok(true)",
            "got": "Ok(Some(\"one\"))",
            "listed": "Ok([\"a/1\", \"a/2\"])",
            "too_large": "Err(Error::TooLarge)",
            "bad_key": "Err(Error::InvalidKey)",
            "deleted": "Ok(true)",
            "missing": "Ok(None)",
        })
    );
    use gono_server_plugins::services::KeyValue as _;
    assert_eq!(
        store.get("payment:test-pay", "a/2", NOW).await.unwrap(),
        Some(b"two".to_vec())
    );
    // Another channel does not see them.
    let other = payment_with(services, |spec| spec.id = "other".into()).await;
    let answer = create(&*other, "store", "").await.unwrap();
    assert_eq!(answer["added"], "Ok(true)");
}

#[tokio::test]
async fn crypto_signs_verifies_and_checks_chains_with_named_keys() {
    let plugin = payment(Arc::new(NoNetwork)).await;
    let pem = |name: &str| std::fs::read_to_string(keys_dir().join(name)).unwrap();
    let input =
        json!({"chain": [pem("leaf.pem")], "roots": [pem("root.pem")], "at": NOW}).to_string();
    let answer = create(&*plugin, "crypto", &input).await.unwrap();
    assert_eq!(
        answer["sha256"],
        "ab530a13e45914982b79f9b7e3fba994cfd1f3fb22f71cea1afbf02b460c6d1d"
    );
    assert_eq!(
        answer["hmac"],
        "Ok(\"6e9ef29b75fffc5b7abae527d58fdadb2fe42e7219011976917343065f58ed4a\")"
    );
    // The signatures of WeChat Pay's API v2 sample.
    assert_eq!(
        answer["keyed-md5"].as_str().unwrap().to_uppercase(),
        "OK(\"9A0A8659F005D6984697E2CA0A9CF3B7\")"
    );
    assert_eq!(
        answer["keyed-hmac-sha256"].as_str().unwrap().to_uppercase(),
        "OK(\"6A9AE1657590FD6257D693A078E1C3E4BB6BA4DC30B23E0EE2496E54170DACD6\")"
    );
    for key in [
        "rsa-SignatureAlgorithm::RsaPkcs1Sha256",
        "rsa-SignatureAlgorithm::RsaPssSha256",
        "ec-SignatureAlgorithm::EcdsaP256Sha256",
        "ec-SignatureAlgorithm::EcdsaP256Sha256Fixed",
        "ed-SignatureAlgorithm::Ed25519",
    ] {
        assert_eq!(answer[key], "Ok((true, false))", "{key}: {answer}");
    }
    assert_eq!(answer["unknown"], "Err(Error::UnknownKey(\"nope\"))");
    assert_eq!(answer["aead"], "Ok(\"secret\") Err(Error::DecryptFailed)");
    let chain = answer["chain"].as_str().unwrap();
    assert!(
        chain.starts_with(
            "Ok((\"CN=Gono Test Platform, O=Gono Test\", \"CN=Gono Test Root\", \"1234abcd\""
        ),
        "{chain}"
    );

    let untrusted =
        json!({"chain": [pem("leaf.pem")], "roots": [pem("other-root.pem")], "at": NOW})
            .to_string();
    let answer = create(&*plugin, "crypto", &untrusted).await.unwrap();
    assert!(
        answer["chain"]
            .as_str()
            .unwrap()
            .starts_with("Err(Error::Untrusted("),
        "{answer}"
    );
    let expired =
        json!({"chain": [pem("leaf.pem")], "roots": [pem("root.pem")], "at": 5_000_000_000_i64})
            .to_string();
    let answer = create(&*plugin, "crypto", &expired).await.unwrap();
    assert!(
        answer["chain"]
            .as_str()
            .unwrap()
            .starts_with("Err(Error::Untrusted("),
        "{answer}"
    );
}

#[tokio::test]
async fn notifications_are_verified_with_a_named_key() {
    use base64::Engine as _;
    let plugin = payment(Arc::new(NoNetwork)).await;
    let body =
        br#"{"order":"A1","transaction":"T9","amount":2880,"currency":"CNY","at":1800000100}"#;
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"notify-secret");
    let signature = base64::engine::general_purpose::STANDARD.encode(ring::hmac::sign(&key, body));

    let notified = plugin
        .notification(&NotificationRequest {
            headers: vec![("X-Signature".into(), signature)],
            query: String::new(),
            body: body.to_vec(),
            extra: String::new(),
        })
        .await
        .unwrap();
    assert_eq!(notified.answer.status, 200);
    let report = &notified.reports[0];
    assert_eq!(
        (report.order.as_str(), &report.kind),
        ("A1", &ReportKind::Paid)
    );
    assert_eq!(report.channel_ref.as_deref(), Some("T9"));
    assert_eq!(report.at, Some(1_800_000_100));

    let forged = plugin
        .notification(&NotificationRequest {
            headers: vec![("x-signature".into(), "AAAA".into())],
            query: String::new(),
            body: body.to_vec(),
            extra: String::new(),
        })
        .await
        .unwrap();
    assert_eq!(forged.answer.status, 401);
    assert!(forged.reports.is_empty());
}

#[tokio::test]
async fn query_refund_close_receipt_and_mandates() {
    let replay = Arc::new(Replay::new(exchanges(json!([
        {"request": {"method": "get", "url": "https://api.example.com/orders/A1"},
         "response": {"status": 200, "body": "{\"state\":\"paid\",\"transaction\":\"T1\",\"at\":1800000050}"}}
    ]))));
    let plugin = payment(replay).await;
    let report = plugin.query(&order("A1")).await.unwrap().unwrap();
    assert_eq!(report.kind, ReportKind::Paid);
    assert_eq!(report.amount.unwrap().amount, 2880);
    // Not recorded: the request fails, and so does the query.
    let failed = plugin.query(&order("A2")).await.unwrap();
    assert!(matches!(failed, Err(PaymentError::Failed(_))), "{failed:?}");

    let refund = RefundRequest {
        number: "R1".into(),
        amount: Money {
            amount: 100,
            currency: "CNY".into(),
        },
        reason: "asked".into(),
        extra: String::new(),
    };
    let report = plugin.refund(&order("A1"), &refund).await.unwrap().unwrap();
    assert_eq!(
        (report.kind, report.refund.as_deref()),
        (ReportKind::RefundPending, Some("R1"))
    );

    let mut paid = order("A1");
    paid.channel_ref = Some("T1".into());
    assert!(matches!(
        plugin.close(&paid).await.unwrap(),
        Err(PaymentError::Refused(_))
    ));
    assert_eq!(plugin.close(&order("A3")).await.unwrap(), Ok(()));

    let purchases = plugin
        .receipt(
            &ReceiptRequest {
                content_type: "application/json".into(),
                body: br#"{"sku":"pro.month","id":"G1","amount":600}"#.to_vec(),
                client: Client::App,
                language: "en".into(),
                extra: String::new(),
            },
            42,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (purchases[0].sku.as_str(), purchases[0].channel_ref.as_str()),
        ("pro.month", "42-G1")
    );
    // The account the purchase names, which the engine uses for notifications.
    assert_eq!(purchases[0].account, Some(42));

    // The SDK's default for mandates.
    let mandate = gono_server_plugins::payment_types::Mandate {
        id: 1,
        number: "M1".into(),
        account: 42,
        product: "example-app".into(),
        plan: "month".into(),
        description: "monthly".into(),
        price: order("A1").price,
        channel_ref: None,
        kind: gono_server_plugins::payment_types::MandateKind::Renewal,
        period: gono_server_plugins::payment_types::Period::Months(1),
        anchor: 0,
        extra: String::new(),
    };
    assert_eq!(
        plugin.mandate_cancel(&mandate).await.unwrap(),
        Err(PaymentError::Unsupported)
    );
}

struct FakeWeChat;

#[async_trait]
impl WeChat for FakeWeChat {
    async fn access_token(&self) -> anyhow::Result<Result<String, WeChatError>> {
        Ok(Ok("token-1".into()))
    }

    async fn sign_with_session_key(
        &self,
        account: i64,
        data: &[u8],
    ) -> anyhow::Result<Result<Vec<u8>, WeChatError>> {
        if account == 42 {
            Ok(Ok(data.to_vec()))
        } else {
            Ok(Err(WeChatError::NoSession))
        }
    }
}

#[tokio::test]
async fn wechat_needs_its_permission() {
    let mut services = services(Arc::new(NoNetwork));
    services.wechat = Arc::new(FakeWeChat);
    let denied = payment_with(services.clone(), |_| {}).await;
    let answer = create(&*denied, "wechat", "").await.unwrap();
    assert_eq!(
        answer,
        json!({"token": "Err(Error::NotAllowed)", "signed": "Err(Error::NotAllowed)"})
    );

    let allowed = payment_with(services, |spec| spec.wechat = true).await;
    let answer = create(&*allowed, "wechat", "").await.unwrap();
    assert_eq!(
        answer,
        json!({"token": "Ok(\"token-1\")", "signed": "Ok([100, 97, 116, 97])"})
    );
}

struct FailingWeChat;

#[async_trait]
impl WeChat for FailingWeChat {
    async fn access_token(&self) -> anyhow::Result<Result<String, WeChatError>> {
        anyhow::bail!("the database is gone")
    }

    async fn sign_with_session_key(
        &self,
        _: i64,
        _: &[u8],
    ) -> anyhow::Result<Result<Vec<u8>, WeChatError>> {
        anyhow::bail!("the database is gone")
    }
}

#[tokio::test]
async fn a_failed_service_fails_the_call() {
    let mut services = services(Arc::new(NoNetwork));
    services.wechat = Arc::new(FailingWeChat);
    let plugin = payment_with(services, |spec| spec.wechat = true).await;
    let error = create(&*plugin, "wechat", "").await.unwrap_err();
    assert!(
        matches!(&error, CallError::Host(message) if message.contains("the database is gone")),
        "{error:?}"
    );
}

#[tokio::test]
async fn calls_run_side_by_side() {
    let plugin = payment(Arc::new(NoNetwork)).await;
    let calls = (0..40).map(|_| {
        let plugin = plugin.clone();
        tokio::spawn(async move { create(&*plugin, "echo", "").await })
    });
    for call in calls {
        assert_eq!(call.await.unwrap().unwrap()["amount"], 2880);
    }
}

/// `commerce` and `accounts` for the example product.
#[derive(Default)]
struct FakeCommerce {
    granted: Mutex<Vec<(String, i64, String)>>,
}

#[async_trait]
impl Commerce for FakeCommerce {
    async fn entitlement(
        &self,
        product: &str,
        account: i64,
    ) -> anyhow::Result<Option<Entitlement>> {
        assert_eq!(product, "example-app");
        Ok((account == 7).then(|| Entitlement {
            plan: "lifetime".into(),
            tier: "pro".into(),
            paid_until: NOW + 86400,
            seats: 5,
            tier_until: None,
            next_tier: None,
            trial: false,
            perpetual: false,
            updates_until: None,
            licence_tier: None,
            extra: String::new(),
        }))
    }

    async fn orders(
        &self,
        _: &str,
        _: i64,
    ) -> anyhow::Result<Vec<gono_server_plugins::services::Order>> {
        Ok(Vec::new())
    }

    async fn grant(
        &self,
        product: &str,
        account: i64,
        plan: &str,
        _: &str,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>> {
        self.granted
            .lock()
            .unwrap()
            .push((product.into(), account, plan.into()));
        Ok(Err(CommerceError::UnknownPlan(plan.into())))
    }

    async fn set_seats(
        &self,
        _: &str,
        _: i64,
        _: u32,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>> {
        Ok(Err(CommerceError::NotAllowed))
    }

    async fn revoke(&self, _: &str, _: i64) -> anyhow::Result<Result<(), CommerceError>> {
        Ok(Err(CommerceError::UnknownOrder))
    }
}

/// Account 7 is the holder of the organization Acme and stores 2 GB of its 5 GB.
struct FakeAccounts;

#[async_trait]
impl Accounts for FakeAccounts {
    async fn get(&self, account: i64) -> anyhow::Result<Option<Account>> {
        Ok(Some(Account {
            id: account,
            username: "kim".into(),
            display_name: "Kim".into(),
            created: NOW - 86400,
            has_email: true,
            language: "en".into(),
            organization: (account == 7).then(|| Organization {
                id: 1,
                name: "Acme".into(),
            }),
        }))
    }

    async fn storage(&self, account: i64) -> anyhow::Result<Option<Storage>> {
        Ok((account == 7).then(|| Storage {
            files: 1_500_000_000,
            uploads: 500_000_000,
            quota: Some(5_000_000_000),
            source: QuotaSource::Tier {
                product: "example-app".into(),
                tier: "pro".into(),
            },
            read_only: false,
            grace: None,
        }))
    }
}

async fn example(store: Arc<MemoryStore>) -> Arc<dyn Product> {
    let path = PathBuf::from(env!("GONO_PLUGIN_WASM_GONO_PLUGIN_EXAMPLE_PRODUCT"));
    let mut services = services(Arc::new(NoNetwork));
    services.store = store;
    services.accounts = Arc::new(FakeAccounts);
    services.commerce = Arc::new(FakeCommerce::default());
    let host = Host::new(services).unwrap();
    let mut spec = Spec::bare("example-app", World::Product, PluginRef::File(path.clone()));
    spec.sha256 = Some(sha256_hex(&std::fs::read(&path).unwrap()));
    spec.settings = json!({"features": {"pro": ["sync", "files"]}, "bonus_percent": 10});
    spec.keys = keys();
    let loaded = host.load(&spec).await.unwrap();
    assert_eq!(loaded.inspection.world, World::Product);
    match loaded.plugin {
        Plugin::Product(plugin) => plugin,
        Plugin::Payment(_) => panic!("a payment plugin"),
    }
}

fn grant(source: GrantSource) -> Grant {
    Grant {
        account: 9,
        plan: "pro-month".into(),
        tier: "pro".into(),
        months: 1,
        days: 0,
        seats: 5,
        source,
        reference: "ref".into(),
        note: None,
        kind: Some(OrderKind::Plan),
        quantity: 1,
        extra: String::new(),
    }
}

#[tokio::test]
async fn the_example_product_answers_every_hook() {
    let store = Arc::new(MemoryStore::default());
    let plugin = example(store.clone()).await;
    // `export_product!` without a list: every hook.
    assert_eq!(
        plugin.hooks(),
        Hooks {
            may_buy: true,
            adjust_grant: true,
            licence_claims: true,
            redeem: true,
            redeem_foreign: true,
            on_event: true,
            handle: true,
            top_up_bonus: true,
        }
    );

    let purchase = |account| Purchase {
        account,
        kind: OrderKind::Plan,
        quantity: 1,
        plan: "lifetime".into(),
        tier: "pro".into(),
        channel: "wechat-pay".into(),
        price: Money {
            amount: 9900,
            currency: "CNY".into(),
        },
        client: Client::Browser,
        organization: None,
        acting: None,
        auto_renew: false,
        coupon: None,
        language: "en".into(),
        extra: String::new(),
    };
    assert!(plugin.may_buy(&purchase(7)).await.unwrap().is_err());
    assert_eq!(plugin.may_buy(&purchase(8)).await.unwrap(), Ok(()));

    let adjusted = plugin
        .adjust_grant(&grant(GrantSource::Code))
        .await
        .unwrap();
    assert_eq!(adjusted.note.as_deref(), Some("redeemed code"));
    assert_eq!(
        plugin
            .adjust_grant(&grant(GrantSource::Order))
            .await
            .unwrap()
            .note,
        None
    );

    // The features of the tier the token licenses; none for a tier without any.
    let licence = |account, tier: &str| Licence {
        account,
        device: Device {
            id: 3,
            name: "Mac".into(),
            platform: "macos".into(),
        },
        entitlement: Entitlement {
            plan: format!("{tier}-month"),
            tier: tier.into(),
            paid_until: NOW + 86400,
            tier_until: None,
            next_tier: None,
            trial: false,
            seats: 1,
            perpetual: false,
            updates_until: None,
            licence_tier: None,
            extra: String::new(),
        },
        organization: None,
        extra: String::new(),
    };
    let claims = plugin.licence_claims(&licence(7, "pro")).await.unwrap();
    assert_eq!(
        (claims[0].name.as_str(), claims[0].value.as_str()),
        ("features", "[\"sync\",\"files\"]")
    );
    assert!(
        plugin
            .licence_claims(&licence(8, "basic"))
            .await
            .unwrap()
            .is_empty()
    );

    let code = CodeInfo {
        batch: 1,
        plan: "pro-month".into(),
        note: "double".into(),
        language: "en".into(),
        extra: String::new(),
    };
    assert_eq!(
        plugin
            .redeem(&code, &grant(GrantSource::Code))
            .await
            .unwrap()
            .unwrap()
            .months,
        2
    );

    // Partner codes: P-<plan>-<serial>-<HMAC-SHA256 under the key `partner`, 8 bytes in hex>.
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"partner-secret");
    let mac: String = ring::hmac::sign(&key, b"pro-month-0001").as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let text = format!("P-pro-month-0001-{mac}");
    let granted = plugin
        .redeem_foreign(&foreign(&text, 9))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        (granted.plan.as_str(), granted.source),
        ("pro-month", GrantSource::Plugin)
    );
    let again = plugin
        .redeem_foreign(&foreign(&text, 10))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(again.code, "used-code");
    let forged = plugin
        .redeem_foreign(&foreign("P-pro-month-0002-0000000000000000", 9))
        .await
        .unwrap();
    assert_eq!(forged.unwrap_err().code, "invalid-code");
    assert_eq!(
        plugin
            .redeem_foreign(&foreign("ABCD-EFGH", 9))
            .await
            .unwrap(),
        Ok(None)
    );

    let event = Event {
        id: 77,
        account: 9,
        at: NOW,
        kind: EventKind::OrderPaid(OrderPaid {
            order: 5,
            number: "A5".into(),
            kind: OrderKind::Plan,
            plan: "pro-month".into(),
            quantity: 1,
            price: Money {
                amount: 2880,
                currency: "CNY".into(),
            },
            channel: "wechat-pay".into(),
        }),
        extra: String::new(),
    };
    assert_eq!(plugin.on_event(&event).await.unwrap(), Ok(()));
    assert_eq!(plugin.on_event(&event).await.unwrap(), Ok(()));
    use gono_server_plugins::services::KeyValue as _;
    assert_eq!(
        store
            .get("product:example-app", "paid:9", NOW)
            .await
            .unwrap(),
        Some(b"1".to_vec())
    );

    let request = |surface, method, path: &str, principal, body: &[u8]| Request {
        surface,
        method,
        path: path.into(),
        query: String::new(),
        headers: Vec::new(),
        body: body.to_vec(),
        principal,
        language: "en".into(),
        client: Client::Browser,
        extra: String::new(),
    };
    let Response::Page(page) = plugin
        .handle(&request(
            Surface::Web,
            Method::Get,
            "",
            Principal::Visitor(9),
            b"",
        ))
        .await
        .unwrap()
    else {
        panic!("not a page");
    };
    assert!(matches!(&page.blocks[0], Block::Markdown(text) if text.contains("Hello, Kim")));
    assert!(
        page.blocks
            .iter()
            .any(|block| matches!(block, Block::Form(_)))
    );
    let saved = plugin
        .handle(&request(
            Surface::Web,
            Method::Post,
            "feedback",
            Principal::Visitor(9),
            b"text=Nice+app",
        ))
        .await
        .unwrap();
    assert_eq!(saved, Response::Redirect("./?feedback=saved".into()));
    assert_eq!(
        store
            .get("product:example-app", "feedback:9", NOW)
            .await
            .unwrap(),
        Some(b"Nice app".to_vec())
    );
    let device = Principal::Device(DevicePrincipal {
        account: 7,
        device: 3,
    });
    let Response::Json(status) = plugin
        .handle(&request(Surface::Api, Method::Get, "status", device, b""))
        .await
        .unwrap()
    else {
        panic!("not JSON");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&status.body).unwrap(),
        json!({
            "plan": "lifetime",
            "tier": "pro",
            "paid_until": NOW + 86400,
            "updates_until": null,
            "licence_tier": null,
            "organization": "Acme",
            "storage": {"used": 2_000_000_000_u64, "quota": 5_000_000_000_u64, "read_only": false},
        })
    );

    let top_up = TopUp {
        account: 9,
        plan: "credits-50".into(),
        order: 5,
        credits: Money {
            amount: 5000,
            currency: "CNY".into(),
        },
        paid: Money {
            amount: 4500,
            currency: "CNY".into(),
        },
        extra: String::new(),
    };
    assert_eq!(
        plugin.top_up_bonus(&top_up).await.unwrap(),
        Bonus {
            amount: 500,
            note: Some("10% bonus".into()),
            extra: String::new(),
        }
    );
    assert_eq!(
        plugin
            .handle(&request(
                Surface::Api,
                Method::Get,
                "nope",
                Principal::Nobody,
                b""
            ))
            .await
            .unwrap(),
        Response::NotFound
    );
}

#[tokio::test]
async fn a_plugin_that_lists_its_hooks_is_called_for_those_only() {
    let path = PathBuf::from(env!("GONO_PLUGIN_WASM_GONO_PLUGIN_TEST_PRODUCT"));
    let host = Host::new(services(Arc::new(NoNetwork))).unwrap();
    let mut spec = Spec::bare("partial", World::Product, PluginRef::File(path.clone()));
    spec.sha256 = Some(sha256_hex(&std::fs::read(&path).unwrap()));
    let loaded = host.load(&spec).await.unwrap();
    // It exports every hook, as plugins built with the SDK do, and lists two.
    for export in ["hooks", "may-buy", "on-event", "redeem-foreign", "handle"] {
        let name = format!("gono:commerce/{export}@1.0.0");
        assert!(loaded.inspection.exports.contains(&name), "{name}");
    }
    let Plugin::Product(plugin) = loaded.plugin else {
        panic!("not a product plugin");
    };
    // Without `on-event`, the server queues no events for the product (it listens to the
    // plugins whose hooks have `on_event`).
    assert_eq!(
        plugin.hooks(),
        Hooks {
            may_buy: true,
            handle: true,
            ..Hooks::default()
        }
    );

    // The hooks listed run...
    let purchase = Purchase {
        account: 7,
        kind: OrderKind::Plan,
        quantity: 1,
        plan: "month".into(),
        tier: "default".into(),
        channel: "alipay".into(),
        price: Money {
            amount: 1,
            currency: "CNY".into(),
        },
        client: Client::App,
        organization: None,
        acting: None,
        auto_renew: false,
        coupon: None,
        language: "en".into(),
        extra: String::new(),
    };
    assert_eq!(
        plugin.may_buy(&purchase).await.unwrap().unwrap_err().code,
        "ran"
    );
    let request = Request {
        surface: Surface::Api,
        method: Method::Get,
        path: "status".into(),
        query: String::new(),
        headers: Vec::new(),
        body: Vec::new(),
        principal: Principal::Nobody,
        language: "en".into(),
        client: Client::App,
        extra: String::new(),
    };
    let Response::Json(answer) = plugin.handle(&request).await.unwrap() else {
        panic!("not JSON");
    };
    assert_eq!(answer.body, "\"status\"");

    // ...and the others answer their defaults without running the plugin, which would fail.
    let event = Event {
        id: 1,
        account: 7,
        at: NOW,
        kind: EventKind::AccountDeleting,
        extra: String::new(),
    };
    assert_eq!(plugin.on_event(&event).await.unwrap(), Ok(()));
    assert_eq!(
        plugin.redeem_foreign(&foreign("P-1", 7)).await.unwrap(),
        Ok(None)
    );
}

#[tokio::test]
async fn stubs_answer_until_the_engine_serves_its_imports() {
    let store = Arc::new(MemoryStore::default());
    let path = PathBuf::from(env!("GONO_PLUGIN_WASM_GONO_PLUGIN_EXAMPLE_PRODUCT"));
    let host = Host::new(Services {
        store,
        accounts: Arc::new(Unavailable),
        commerce: Arc::new(Unavailable),
        ..services(Arc::new(NoNetwork))
    })
    .unwrap();
    let mut spec = Spec::bare("example-app", World::Product, PluginRef::File(path.clone()));
    spec.sha256 = Some(sha256_hex(&std::fs::read(&path).unwrap()));
    let Plugin::Product(plugin) = host.load(&spec).await.unwrap().plugin else {
        panic!("not a product plugin");
    };
    let purchase = Purchase {
        account: 7,
        kind: OrderKind::Plan,
        quantity: 1,
        plan: "lifetime".into(),
        tier: "pro".into(),
        channel: "alipay".into(),
        price: Money {
            amount: 1,
            currency: "CNY".into(),
        },
        client: Client::App,
        organization: None,
        acting: None,
        auto_renew: false,
        coupon: None,
        language: "en".into(),
        extra: String::new(),
    };
    assert_eq!(plugin.may_buy(&purchase).await.unwrap(), Ok(()));
}

#[tokio::test]
async fn the_store_lives_in_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let pool = gono_server_core::db::testing::database(dir.path()).await;
    let mut services = services(Arc::new(NoNetwork));
    services.store = Arc::new(gono_server_plugins::services::DbStore(pool.clone()));
    let plugin = payment_with(services, |_| {}).await;
    let answer = create(&*plugin, "store", "").await.unwrap();
    assert_eq!(answer["listed"], "Ok([\"a/1\", \"a/2\"])");
    assert_eq!(answer["too_large"], "Err(Error::TooLarge)");
    let stored = gono_server_core::plugin_store::get(&pool, "payment:test-pay", "a/2", NOW)
        .await
        .unwrap();
    assert_eq!(stored, Some(b"two".to_vec()));
}

#[tokio::test]
async fn the_test_plugins_fixture_passes() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/test-plugin/fixtures");
    let json = std::fs::read_to_string(dir.join("notify.json")).unwrap();
    let fixture: gono_server_plugins::fixture::Fixture = serde_json::from_str(&json).unwrap();
    let outcomes =
        gono_server_plugins::fixture::run(&PluginRef::Builtin("test".into()), &fixture, &dir)
            .await
            .unwrap();
    assert_eq!(outcomes.len(), 6);
    for outcome in &outcomes {
        assert_eq!(
            outcome.matched,
            Some(true),
            "{}: {}",
            outcome.call,
            outcome.output
        );
    }
}

#[tokio::test]
async fn the_example_stores_fixture_passes() {
    let dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/example-store/fixtures");
    let json = std::fs::read_to_string(dir.join("example-store.json")).unwrap();
    let fixture: gono_server_plugins::fixture::Fixture = serde_json::from_str(&json).unwrap();
    let path = PathBuf::from(env!("GONO_PLUGIN_WASM_GONO_PLUGIN_EXAMPLE_STORE"));
    let outcomes = gono_server_plugins::fixture::run(&PluginRef::File(path), &fixture, &dir)
        .await
        .unwrap();
    assert_eq!(outcomes.len(), fixture.calls.len());
    for outcome in &outcomes {
        assert_eq!(
            outcome.matched,
            Some(true),
            "{}: {}",
            outcome.call,
            outcome.output
        );
    }
}

/// Components built for `gono:commerce@1.0.0` when 4.0.0 froze it
/// (`tests/fixtures/wit-1.0/README`): every later server loads and calls them.
#[tokio::test]
async fn components_built_for_wit_1_0_load() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wit-1.0");
    let host = Host::new(services(Arc::new(NoNetwork))).unwrap();

    let pinned = |name: &str, spec: &mut Spec| {
        let path = dir.join(name);
        spec.sha256 = Some(sha256_hex(&std::fs::read(&path).unwrap()));
        spec.source = PluginRef::File(path);
    };
    let mut payment = spec(World::Payment, PluginRef::Builtin("test".into()));
    pinned("gono_plugin_test_plugin.wasm", &mut payment);
    let loaded = host.load(&payment).await.unwrap();
    assert_eq!(loaded.inspection.version, "1.0.0");
    let Plugin::Payment(plugin) = loaded.plugin else {
        panic!("not a payment plugin");
    };
    assert!(plugin.supports().await.unwrap().receipts);
    let methods = plugin
        .methods(&MethodRequest::new(Client::Browser, "en"))
        .await
        .unwrap();
    assert!(!methods.is_empty());
    assert_eq!(create(&*plugin, "echo", "").await.unwrap()["order"], "A1");

    let mut product = Spec::bare("partial", World::Product, PluginRef::Builtin("test".into()));
    pinned("gono_plugin_test_product.wasm", &mut product);
    let loaded = host.load(&product).await.unwrap();
    assert_eq!(loaded.inspection.version, "1.0.0");
    let Plugin::Product(plugin) = loaded.plugin else {
        panic!("not a product plugin");
    };
    assert!(plugin.hooks().may_buy);
}

/// `bytes` with every `from` replaced by `to`, of the same length.
fn replace_all(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let mut out = bytes.to_vec();
    let mut at = 0;
    while let Some(found) = out[at..]
        .windows(from.len())
        .position(|window| window == from)
    {
        out[at + found..at + found + to.len()].copy_from_slice(to);
        at += found + to.len();
    }
    out
}

/// A component of a later minor version is refused for its version, even when it exports an
/// interface this server does not know.
#[tokio::test]
async fn a_component_of_a_later_version_is_refused() {
    let built = std::fs::read(env!("GONO_PLUGIN_WASM_GONO_PLUGIN_TEST_PRODUCT")).unwrap();
    let later = replace_all(&built, b"@1.0.0", b"@1.1.0");
    let unknown = replace_all(&later, b"/may-buy@", b"/may-bux@");
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(services(Arc::new(NoNetwork))).unwrap();
    for (name, bytes) in [("later", &later), ("unknown", &unknown)] {
        let path = dir.path().join(format!("{name}.wasm"));
        std::fs::write(&path, bytes).unwrap();
        let mut spec = Spec::bare(name, World::Product, PluginRef::File(path));
        spec.sha256 = Some(sha256_hex(bytes));
        let error = match host.load(&spec).await {
            Ok(_) => panic!("{name}: loaded"),
            Err(error) => error,
        };
        assert!(
            matches!(&error, LoadError::Version { found } if found == "1.1.0"),
            "{name}: {error:?}"
        );
    }
}
