//! Template T5, the metered usage (templates/metered-usage/plugin): billing alerts for the
//! operator.

use std::collections::BTreeMap;
use std::sync::Arc;

use gono_server_plugins::events::{
    BillIssued, BillOverdue, CreditsLow, Event, EventKind, OrderPaid,
};
use gono_server_plugins::types::{Money, OrderKind};
use gono_server_plugins::{Hooks, Product};
use serde_json::{Value, json};

use super::{FakeAccounts, NOW, Recorder, Setup, account, key, sample_with_plugin};

const WASM: &str = env!("GONO_PLUGIN_WASM_GONO_TEMPLATE_METERED_USAGE");

/// Account 2 is Bob; account 9 is the holder of the organization Acme; account 5 is gone.
async fn plugin(settings: Value, http: Arc<Recorder>) -> Arc<dyn Product> {
    let mut setup = Setup::new(WASM, "my-cloud", settings);
    setup.http = http;
    setup.accounts = FakeAccounts {
        accounts: BTreeMap::from([
            (2, account(2, "bob", "Bob", true, false)),
            (9, account(9, "org-7-abcdefgh", "Acme", false, false)),
        ]),
        gone: vec![5],
    };
    setup.keys = BTreeMap::from([("alerts".to_owned(), key("notify.key"))]);
    setup.load().await
}

fn settings() -> Value {
    json!({"alert_url": "https://hooks.example.com/gono/alerts"})
}

fn cny(amount: i64) -> Money {
    Money {
        amount,
        currency: "CNY".into(),
    }
}

fn event(id: i64, account: i64, kind: EventKind) -> Event {
    Event {
        id,
        account,
        at: NOW,
        kind,
        extra: String::new(),
    }
}

fn credits_low(id: i64, account: i64) -> Event {
    event(
        id,
        account,
        EventKind::CreditsLow(CreditsLow { balance: cny(320) }),
    )
}

fn bill_issued(id: i64) -> Event {
    event(
        id,
        9,
        EventKind::BillIssued(BillIssued {
            number: "B-7".into(),
            amount: cny(12_345),
            due_at: NOW + 7 * super::DAY,
        }),
    )
}

#[tokio::test]
async fn without_settings_the_template_changes_nothing() {
    let http = Recorder::new("hooks.example.com", 200);
    let plugin = plugin(json!({}), http.clone()).await;
    assert_eq!(
        plugin.hooks(),
        Hooks {
            may_buy: false,
            adjust_grant: false,
            licence_claims: false,
            redeem: false,
            redeem_foreign: false,
            on_event: true,
            handle: false,
            top_up_bonus: false,
        }
    );
    assert_eq!(plugin.on_event(&credits_low(1, 2)).await.unwrap(), Ok(()));
    assert!(http.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn billing_events_are_posted_signed_with_a_line_for_people() {
    let http = Recorder::new("hooks.example.com", 204);
    let plugin = plugin(settings(), http.clone()).await;
    let paid = event(
        3,
        2,
        EventKind::OrderPaid(OrderPaid {
            order: 4,
            number: "O-4".into(),
            kind: OrderKind::Credits,
            plan: "credits-50".into(),
            quantity: 1,
            price: cny(5000),
            channel: "alipay".into(),
        }),
    );
    let overdue = event(
        4,
        5,
        EventKind::BillOverdue(BillOverdue {
            number: "B-5".into(),
            amount: cny(990),
        }),
    );
    for event in [credits_low(1, 2), bill_issued(2), paid, overdue] {
        assert_eq!(plugin.on_event(&event).await.unwrap(), Ok(()));
    }

    // Three billing events; the order is none.
    let bodies = http.bodies();
    assert_eq!(bodies.len(), 3);
    assert_eq!(
        bodies[0],
        json!({
            "id": 1,
            "at": NOW,
            "kind": "credits.low",
            "product": "my-cloud",
            "account": {"id": 2, "username": "bob", "display_name": "Bob"},
            "facts": {"balance": 320, "currency": "CNY"},
            "text": "my-cloud: Bob (bob) is low on credits, 3.20 CNY left.",
        })
    );
    assert_eq!(bodies[1]["kind"], "bill.issued");
    assert_eq!(
        bodies[1]["text"],
        "my-cloud: bill B-7 of Acme (org-7-abcdefgh) for 123.45 CNY was issued, due 2027-01-22."
    );
    assert_eq!(bodies[2]["account"]["username"], Value::Null);
    assert!(
        bodies[2]["text"]
            .as_str()
            .unwrap()
            .starts_with("my-cloud: bill B-5 of account 5 for 9.90 CNY is overdue")
    );

    // Each post names its event and is signed with the key `alerts`.
    let sent = http.sent.lock().unwrap();
    let first = &sent[0];
    assert_eq!(first.url, "https://hooks.example.com/gono/alerts");
    let header = |name: &str| {
        first
            .headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(header("x-gono-event").as_deref(), Some("1"));
    let secret = std::fs::read_to_string(key("notify.key")).unwrap();
    let mac = ring::hmac::sign(
        &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.trim_end().as_bytes()),
        &first.body,
    );
    let mac: String = mac.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(header("x-gono-signature"), Some(mac));
}

#[tokio::test]
async fn kinds_and_language_are_the_operators() {
    let http = Recorder::new("hooks.example.com", 200);
    let plugin = plugin(
        json!({
            "alert_url": "https://hooks.example.com/gono/alerts",
            "alert_kinds": ["bill.issued"],
            "alert_language": "zh",
        }),
        http.clone(),
    )
    .await;
    assert_eq!(plugin.on_event(&credits_low(1, 2)).await.unwrap(), Ok(()));
    assert_eq!(plugin.on_event(&bill_issued(2)).await.unwrap(), Ok(()));
    let bodies = http.bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0]["text"],
        "my-cloud：Acme (org-7-abcdefgh) 的账单 B-7 已出，金额 123.45 CNY，2027-01-22 前支付。"
    );
}

#[tokio::test]
async fn an_alert_not_taken_is_tried_again() {
    let http = Recorder::new("hooks.example.com", 503);
    let plugin = plugin(settings(), http.clone()).await;
    let failed = plugin
        .on_event(&credits_low(1, 2))
        .await
        .unwrap()
        .unwrap_err();
    assert!(failed.contains("503"), "{failed}");
}

#[tokio::test]
async fn the_sample_configuration_turns_the_plugin_on() {
    let registry = sample_with_plugin("metered-usage", "my-cloud");
    let product = registry.find("my-cloud").unwrap();
    assert_eq!(product.http_hosts, ["ops.example.com"]);
    let http = Recorder::new("ops.example.com", 200);
    let plugin = plugin(product.settings.json(), http.clone()).await;
    // The sample posts overdue bills only, in Chinese.
    assert_eq!(plugin.on_event(&bill_issued(2)).await.unwrap(), Ok(()));
    let overdue = event(
        4,
        2,
        EventKind::BillOverdue(BillOverdue {
            number: "B-5".into(),
            amount: cny(990),
        }),
    );
    assert_eq!(plugin.on_event(&overdue).await.unwrap(), Ok(()));
    let sent = http.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url, "https://ops.example.com/gono/billing-alerts");
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert!(body["text"].as_str().unwrap().contains("已逾期"), "{body}");
}
