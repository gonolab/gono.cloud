//! Template T1, the subscription licence (templates/subscription-licence/plugin), in the host:
//! every hook with its settings and without them.

#![cfg(feature = "runtime")]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gono_server_core::plugin_config::PluginRef;
use gono_server_plugins::events::{
    EntitlementGranted, Event, EventKind, MemberEvent, MemberReason, SeatEvent, SeatReason,
};
use gono_server_plugins::product_types::{
    Block, ButtonAction, Device, DevicePrincipal, Grant, GrantSource, Licence, Principal, Purchase,
    Request, Response, Surface,
};
use gono_server_plugins::services::{
    Account, Accounts, Commerce, CommerceError, Entitlement, FixedClock, HttpError, HttpRequest,
    HttpResponse, MemoryStore, Order, OrderStatus, Services, Transport,
};
use gono_server_plugins::types::{Client, Method, Money, OrderKind};
use gono_server_plugins::{Hooks, Host, Plugin, Product, Spec, World, sha256_hex};
use serde_json::{Value, json};

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn webhook_key() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/keys/notify.key")
}

/// Account 1 has paid `basic-year` for 500 days ahead and one paid order; account 2 had
/// `pro-year`, which ended yesterday, and no paid order; account 3 never bought.
struct FakeCommerce;

#[async_trait]
impl Commerce for FakeCommerce {
    async fn entitlement(
        &self,
        product: &str,
        account: i64,
    ) -> anyhow::Result<Option<Entitlement>> {
        assert_eq!(product, "my-app");
        Ok(match account {
            1 => Some(Entitlement {
                plan: "basic-year".into(),
                tier: "basic".into(),
                paid_until: NOW + 500 * DAY,
                seats: 3,
                tier_until: None,
                next_tier: None,
                trial: false,
                perpetual: false,
                updates_until: None,
                licence_tier: None,
                extra: String::new(),
            }),
            2 => Some(Entitlement {
                plan: "pro-year".into(),
                tier: "pro".into(),
                paid_until: NOW - DAY,
                seats: 5,
                tier_until: None,
                next_tier: None,
                trial: false,
                perpetual: false,
                updates_until: None,
                licence_tier: None,
                extra: String::new(),
            }),
            _ => None,
        })
    }

    async fn orders(&self, _: &str, account: i64) -> anyhow::Result<Vec<Order>> {
        let order = |number: &str, status| Order {
            id: 1,
            number: number.into(),
            kind: OrderKind::Plan,
            plan: "basic-year".into(),
            quantity: 1,
            channel: "wechat-pay".into(),
            channel_ref: None,
            price: Money {
                amount: 9800,
                currency: "CNY".into(),
            },
            status,
            refunded: Money {
                amount: 0,
                currency: "CNY".into(),
            },
            created: NOW - 200 * DAY,
            updated: NOW - 200 * DAY,
            paid_at: (status == OrderStatus::Paid).then_some(NOW - 200 * DAY),
        };
        Ok(match account {
            1 => vec![
                order("A2", OrderStatus::Pending),
                order("A1", OrderStatus::Paid),
            ],
            2 => vec![order("B1", OrderStatus::Pending)],
            _ => Vec::new(),
        })
    }

    async fn grant(
        &self,
        _: &str,
        _: i64,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>> {
        Ok(Err(CommerceError::NotAllowed))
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
        Ok(Err(CommerceError::NotAllowed))
    }
}

/// Account 1 reads Chinese, every other one English.
struct FakeAccounts;

#[async_trait]
impl Accounts for FakeAccounts {
    async fn get(&self, account: i64) -> anyhow::Result<Option<Account>> {
        Ok(Some(Account {
            id: account,
            username: format!("user{account}"),
            display_name: String::new(),
            created: NOW - 400 * DAY,
            has_email: false,
            language: if account == 1 { "zh" } else { "en" }.into(),
            organization: None,
        }))
    }
}

/// Keeps what the plugin sends and answers with `status`.
struct Webhook {
    status: Mutex<u16>,
    sent: Mutex<Vec<HttpRequest>>,
}

#[async_trait]
impl Transport for Webhook {
    async fn send(
        &self,
        request: HttpRequest,
        allowed: &[String],
    ) -> Result<HttpResponse, HttpError> {
        assert_eq!(allowed, ["hooks.example.com"]);
        self.sent.lock().unwrap().push(request);
        Ok(HttpResponse {
            status: *self.status.lock().unwrap(),
            headers: Vec::new(),
            body: Vec::new(),
        })
    }
}

async fn template(settings: Value, webhook: Arc<Webhook>) -> Arc<dyn Product> {
    let path = PathBuf::from(env!("GONO_PLUGIN_WASM_GONO_TEMPLATE_SUBSCRIPTION_LICENCE"));
    let mut services = Services::isolated(Arc::new(FixedClock(NOW)), webhook);
    services.store = Arc::new(MemoryStore::default());
    services.accounts = Arc::new(FakeAccounts);
    services.commerce = Arc::new(FakeCommerce);
    let host = Host::new(services).unwrap();
    let mut spec = Spec::bare("my-app", World::Product, PluginRef::File(path.clone()));
    spec.sha256 = Some(sha256_hex(&std::fs::read(&path).unwrap()));
    spec.settings = settings;
    spec.http_hosts = vec!["hooks.example.com".into()];
    spec.keys = [("webhook".to_owned(), webhook_key())].into();
    spec.base_url = "https://cloud.example.com".into();
    match host.load(&spec).await.unwrap().plugin {
        Plugin::Product(plugin) => plugin,
        Plugin::Payment(_) => panic!("a payment plugin"),
    }
}

fn webhook(status: u16) -> Arc<Webhook> {
    Arc::new(Webhook {
        status: Mutex::new(status),
        sent: Mutex::new(Vec::new()),
    })
}

fn settings() -> Value {
    json!({
        "max_days_ahead": 400,
        "first_order_days": 7,
        "webhook_url": "https://hooks.example.com/gono/my-app",
        "help_url": "https://example.com/help",
        "claims": {
            "basic": {"edition": "basic", "max_projects": 5},
            "pro": {"edition": "pro"},
        },
    })
}

fn purchase(account: i64, plan: &str) -> Purchase {
    Purchase {
        account,
        kind: OrderKind::Plan,
        plan: plan.into(),
        quantity: 1,
        tier: plan.split('-').next().unwrap_or(plan).into(),
        channel: "wechat-pay".into(),
        price: Money {
            amount: 9800,
            currency: "CNY".into(),
        },
        client: Client::Browser,
        organization: None,
        acting: None,
        auto_renew: false,
        coupon: None,
        language: "en".into(),
        extra: String::new(),
    }
}

fn grant(account: i64, source: GrantSource, reference: &str) -> Grant {
    let kind = (source == GrantSource::Order).then_some(OrderKind::Plan);
    Grant {
        kind,
        account,
        plan: "basic-year".into(),
        tier: "basic".into(),
        months: 12,
        days: 0,
        seats: 3,
        source,
        reference: reference.into(),
        note: None,
        quantity: 1,
        extra: String::new(),
    }
}

/// A token of `account`'s device licensing an entitlement of `tier`.
fn licence(account: i64, tier: &str) -> Licence {
    Licence {
        account,
        device: Device {
            id: 4,
            name: "Mac".into(),
            platform: "macos".into(),
        },
        entitlement: Entitlement {
            plan: format!("{tier}-year"),
            tier: tier.into(),
            paid_until: NOW + 500 * DAY,
            tier_until: None,
            next_tier: None,
            trial: false,
            seats: 3,
            perpetual: false,
            updates_until: None,
            licence_tier: None,
            extra: String::new(),
        },
        organization: None,
        extra: String::new(),
    }
}

fn event(id: i64) -> Event {
    Event {
        id,
        account: 2,
        at: NOW,
        kind: EventKind::EntitlementGranted(EntitlementGranted {
            plan: "pro-year".into(),
            tier: "pro".into(),
            source: GrantSource::Order,
            reference: "B1".into(),
            paid_until: NOW + 365 * DAY,
            seats: 5,
        }),
        extra: String::new(),
    }
}

fn request(surface: Surface, path: &str, principal: Principal, language: &str) -> Request {
    Request {
        surface,
        method: Method::Get,
        path: path.into(),
        query: String::new(),
        headers: Vec::new(),
        body: Vec::new(),
        principal,
        language: language.into(),
        client: Client::Browser,
        extra: String::new(),
    }
}

#[tokio::test]
async fn without_settings_the_template_changes_nothing() {
    let webhook = webhook(200);
    let plugin = template(json!({}), webhook.clone()).await;
    // The hooks it lists; `redeem` and `redeem-foreign` are the engine's.
    assert_eq!(
        plugin.hooks(),
        Hooks {
            may_buy: true,
            adjust_grant: true,
            licence_claims: true,
            redeem: false,
            redeem_foreign: false,
            on_event: true,
            handle: true,
            top_up_bonus: false,
        }
    );

    assert_eq!(
        plugin.may_buy(&purchase(1, "basic-year")).await.unwrap(),
        Ok(())
    );
    let order = grant(3, GrantSource::Order, "C1");
    assert_eq!(plugin.adjust_grant(&order).await.unwrap(), order);
    assert!(
        plugin
            .licence_claims(&licence(1, "basic"))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(plugin.on_event(&event(1)).await.unwrap(), Ok(()));
    assert!(webhook.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn settings_the_template_does_not_know_count_as_none() {
    let plugin = template(json!({"max_day_ahead": 1}), webhook(200)).await;
    assert_eq!(
        plugin.may_buy(&purchase(1, "basic-year")).await.unwrap(),
        Ok(())
    );
}

#[tokio::test]
async fn paying_too_far_ahead_is_refused_for_the_same_plan_only() {
    let plugin = template(settings(), webhook(200)).await;
    let refusal = plugin
        .may_buy(&purchase(1, "basic-year"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code, "paid-ahead");
    // Account 1 reads Chinese; 500 days after NOW is 2028-05-29.
    assert!(refusal.message.contains("2028-05-29"), "{refusal:?}");
    assert!(
        refusal.message.contains("请临近到期时再购买"),
        "{refusal:?}"
    );

    for (account, plan) in [(1, "pro-year"), (2, "pro-year"), (3, "basic-year")] {
        assert_eq!(
            plugin.may_buy(&purchase(account, plan)).await.unwrap(),
            Ok(()),
            "{account} {plan}"
        );
    }
}

#[tokio::test]
async fn the_first_paid_order_gets_more_days() {
    let plugin = template(settings(), webhook(200)).await;
    // Account 2's order B1 is being paid: its first.
    let first = plugin
        .adjust_grant(&grant(2, GrantSource::Order, "B1"))
        .await
        .unwrap();
    assert_eq!((first.months, first.days), (12, 7));
    assert_eq!(first.note.as_deref(), Some("first order: 7 more days"));
    // Account 1 paid A1 before.
    let second = grant(1, GrantSource::Order, "A2");
    assert_eq!(plugin.adjust_grant(&second).await.unwrap(), second);
    // Codes, admins and trials get no bonus.
    let code = grant(2, GrantSource::Code, "17");
    assert_eq!(plugin.adjust_grant(&code).await.unwrap(), code);
}

#[tokio::test]
async fn tokens_carry_the_fields_of_the_tier() {
    let plugin = template(settings(), webhook(200)).await;
    let claims = plugin.licence_claims(&licence(1, "basic")).await.unwrap();
    let claims: Vec<(&str, &str)> = claims
        .iter()
        .map(|claim| (claim.name.as_str(), claim.value.as_str()))
        .collect();
    assert_eq!(claims, [("edition", "\"basic\""), ("max_projects", "5")]);
    let pro = plugin.licence_claims(&licence(2, "pro")).await.unwrap();
    assert_eq!(pro.len(), 1);
    // A tier the settings give no fields.
    assert!(
        plugin
            .licence_claims(&licence(3, "max"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn events_are_posted_signed_and_failures_retried() {
    let webhook = webhook(204);
    let plugin = template(settings(), webhook.clone()).await;
    assert_eq!(plugin.on_event(&event(41)).await.unwrap(), Ok(()));
    let sent = webhook.sent.lock().unwrap().pop().unwrap();
    assert_eq!(sent.method, Method::Post);
    assert_eq!(sent.url, "https://hooks.example.com/gono/my-app");
    let header = |name: &str| {
        sent.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(header("x-gono-event").as_deref(), Some("41"));
    // The text of the key file, without its line break.
    let secret = std::fs::read_to_string(webhook_key()).unwrap();
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.trim_end().as_bytes());
    let mac: String = ring::hmac::sign(&key, &sent.body)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(header("x-gono-signature"), Some(mac));
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["kind"], "entitlement.granted");
    assert_eq!(body["account"], 2);
    assert_eq!(body["facts"]["plan"], "pro-year");

    *webhook.status.lock().unwrap() = 503;
    let failed = plugin.on_event(&event(42)).await.unwrap().unwrap_err();
    assert!(failed.contains("503"), "{failed}");
}

#[tokio::test]
async fn organization_events_cross_into_the_plugin() {
    let webhook = webhook(204);
    let plugin = template(settings(), webhook.clone()).await;
    let seat = Event {
        id: 51,
        account: 3,
        at: NOW,
        kind: EventKind::SeatRemoved(SeatEvent {
            organization: 7,
            name: "Acme".into(),
            product: "my-app".into(),
            tier: "pro".into(),
            reason: SeatReason::TakenBack,
        }),
        extra: String::new(),
    };
    assert_eq!(plugin.on_event(&seat).await.unwrap(), Ok(()));
    let member = Event {
        id: 52,
        account: 3,
        at: NOW,
        kind: EventKind::MemberLeft(MemberEvent {
            organization: 7,
            name: "Acme".into(),
            reason: MemberReason::Removed,
        }),
        extra: String::new(),
    };
    assert_eq!(plugin.on_event(&member).await.unwrap(), Ok(()));
    let bodies: Vec<Value> = webhook
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|sent| serde_json::from_slice(&sent.body).unwrap())
        .collect();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["kind"], "seat.removed");
    assert_eq!(
        bodies[0]["facts"],
        json!({
            "organization": 7,
            "name": "Acme",
            "product": "my-app",
            "tier": "pro",
            "reason": "taken_back",
        })
    );
    assert_eq!(bodies[1]["kind"], "member.left");
    assert_eq!(bodies[1]["facts"]["reason"], "removed");
}

#[tokio::test]
async fn the_licence_page_and_the_status_endpoint() {
    let plugin = template(settings(), webhook(200)).await;

    let Response::Page(page) = plugin
        .handle(&request(Surface::Web, "", Principal::Visitor(1), "en"))
        .await
        .unwrap()
    else {
        panic!("not a page");
    };
    assert_eq!(page.title, "Your licence");
    assert!(
        matches!(&page.blocks[0], Block::Markdown(text) if text.contains("**basic-year**") && text.contains("2028-05-29")),
        "{page:?}"
    );
    assert!(
        page.blocks.iter().any(
            |block| matches!(block, Block::Table(table) if table.rows == [vec![
                "A1".to_owned(),
                "basic-year".to_owned(),
                "98.00 CNY".to_owned(),
                "2026-06-29".to_owned(),
            ]])
        ),
        "{page:?}"
    );
    let links: Vec<&str> = page
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Button(button) => match &button.action {
                ButtonAction::Link(to) => Some(to.as_str()),
                ButtonAction::Post(_) | ButtonAction::Other(_) => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        links,
        [
            "/account/purchase/my-app",
            "/account/products",
            "https://example.com/help"
        ]
    );

    let Response::Page(ended) = plugin
        .handle(&request(Surface::Web, "", Principal::Visitor(2), "zh"))
        .await
        .unwrap()
    else {
        panic!("not a page");
    };
    assert_eq!(ended.title, "我的许可证");
    assert!(matches!(&ended.blocks[0], Block::Notice(notice) if notice.text.contains("已于")));

    let Response::Page(nobody) = plugin
        .handle(&request(Surface::Web, "", Principal::Nobody, "en"))
        .await
        .unwrap()
    else {
        panic!("not a page");
    };
    assert!(matches!(&nobody.blocks[0], Block::Notice(notice) if notice.text.contains("Sign in")));

    let device = Principal::Device(DevicePrincipal {
        account: 1,
        device: 4,
    });
    let Response::Json(status) = plugin
        .handle(&request(Surface::Api, "status", device, "en"))
        .await
        .unwrap()
    else {
        panic!("not JSON");
    };
    assert_eq!(status.status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&status.body).unwrap(),
        json!({
            "plan": "basic-year",
            "tier": "basic",
            "paid_until": NOW + 500 * DAY,
            "seats": 3,
            "active": true,
        })
    );
    let Response::Json(unauthorized) = plugin
        .handle(&request(Surface::Api, "status", Principal::Nobody, "en"))
        .await
        .unwrap()
    else {
        panic!("not JSON");
    };
    assert_eq!(unauthorized.status, 401);
    assert_eq!(
        plugin
            .handle(&request(Surface::Web, "else", Principal::Visitor(1), "en"))
            .await
            .unwrap(),
        Response::NotFound
    );
}

#[tokio::test]
async fn the_sample_configuration_is_valid_and_its_settings_read() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../templates/subscription-licence/gono-cloud.toml");
    let text = std::fs::read_to_string(path).unwrap();
    // The products only, with a hash in place of the placeholder.
    let products = text
        .split("\n[pages]")
        .next()
        .unwrap()
        .lines()
        .map(|line| {
            if line.starts_with("plugin_sha256") {
                format!("plugin_sha256 = \"{}\"", "0".repeat(64))
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let registry = gono_server_core::products::Products::from_toml(&products).unwrap();
    let product = registry.find("my-app").unwrap();
    assert_eq!(product.http_hosts, ["hooks.example.com"]);
    assert!(product.plan("trial").unwrap().trial);

    let plugin = template(product.settings.json(), webhook(200)).await;
    let claims = plugin.licence_claims(&licence(2, "pro")).await.unwrap();
    assert_eq!(
        claims
            .iter()
            .map(|claim| (claim.name.as_str(), claim.value.as_str()))
            .collect::<Vec<_>>(),
        [("edition", "\"pro\""), ("max_projects", "100")]
    );
    // max_days_ahead = 400: account 1 paid 500 days ahead.
    assert!(
        plugin
            .may_buy(&purchase(1, "basic-year"))
            .await
            .unwrap()
            .is_err()
    );
}
