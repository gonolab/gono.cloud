//! Template T6, the team seats (templates/team-seats/plugin): organizations only, the
//! organization in the tokens of members with a seat, and a directory of members and seats for
//! the app's own server.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use gono_server_plugins::events::{
    Event, EventKind, MemberEvent, MemberReason, SeatEvent, SeatReason,
};
use gono_server_plugins::product_types::Device;
use gono_server_plugins::services::{KeyValue, MemoryStore, Organization, Refused};
use gono_server_plugins::{Hooks, Product};
use serde_json::{Value, json};

use super::{FakeAccounts, NOW, Recorder, Setup, account, key, purchase, sample_with_plugin};

const WASM: &str = env!("GONO_PLUGIN_WASM_GONO_TEMPLATE_TEAM_SEATS");

/// Account 3 is Carol, account 4 Dave; account 6 is gone.
fn setup(settings: Value, store: Arc<dyn KeyValue>, http: Arc<Recorder>) -> Setup {
    let mut setup = Setup::new(WASM, "my-team", settings);
    setup.store = store;
    setup.http = http;
    setup.accounts = FakeAccounts {
        accounts: BTreeMap::from([
            (3, account(3, "carol", "Carol", true, false)),
            (4, account(4, "dave", "", true, true)),
        ]),
        gone: vec![6],
    };
    setup.keys = BTreeMap::from([("directory".to_owned(), key("notify.key"))]);
    setup
}

async fn plugin(settings: Value) -> Arc<dyn Product> {
    setup(
        settings,
        Arc::new(MemoryStore::default()),
        Recorder::new("hooks.example.com", 200),
    )
    .load()
    .await
}

fn device() -> Device {
    Device {
        id: 8,
        name: "Laptop".into(),
        platform: "macos".into(),
    }
}

fn seat(id: i64, account: i64, assigned: bool, reason: SeatReason) -> Event {
    let seat = SeatEvent {
        organization: 7,
        name: "Acme".into(),
        product: "my-team".into(),
        tier: "team".into(),
        reason,
    };
    Event {
        id,
        account,
        at: NOW,
        kind: if assigned {
            EventKind::SeatAssigned(seat)
        } else {
            EventKind::SeatRemoved(seat)
        },
    }
}

fn member(id: i64, account: i64, joined: bool, reason: MemberReason) -> Event {
    let member = MemberEvent {
        organization: 7,
        name: "Acme".into(),
        reason,
    };
    Event {
        id,
        account,
        at: NOW,
        kind: if joined {
            EventKind::MemberJoined(member)
        } else {
            EventKind::MemberLeft(member)
        },
    }
}

async fn claims(plugin: &Arc<dyn Product>, account: i64) -> Vec<(String, String)> {
    plugin
        .licence_claims(account, &device())
        .await
        .unwrap()
        .into_iter()
        .map(|claim| (claim.name, claim.value))
        .collect()
}

fn acme() -> Vec<(String, String)> {
    vec![
        ("organization".into(), "7".into()),
        ("organization_name".into(), "\"Acme\"".into()),
    ]
}

#[tokio::test]
async fn without_settings_the_template_changes_nothing() {
    let http = Recorder::new("hooks.example.com", 200);
    let plugin = setup(json!({}), Arc::new(MemoryStore::default()), http.clone())
        .load()
        .await;
    assert_eq!(
        plugin.hooks(),
        Hooks {
            may_buy: true,
            adjust_grant: false,
            licence_claims: true,
            redeem: false,
            redeem_foreign: false,
            on_event: true,
            handle: false,
            top_up_bonus: false,
        }
    );
    assert_eq!(
        plugin
            .on_event(&seat(1, 3, true, SeatReason::Assigned))
            .await
            .unwrap(),
        Ok(())
    );
    assert!(claims(&plugin, 3).await.is_empty());
    assert!(http.sent.lock().unwrap().is_empty());
    assert_eq!(
        plugin
            .may_buy(&purchase(3, "team-month", "alipay"))
            .await
            .unwrap(),
        Ok(())
    );
}

#[tokio::test]
async fn only_organizations_may_buy_when_set() {
    let plugin = plugin(json!({"organizations_only": true})).await;
    // Dave reads Chinese.
    let refusal = plugin
        .may_buy(&purchase(4, "team-year", "alipay"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code, "organizations-only");
    assert!(refusal.message.contains("组织"), "{refusal:?}");
    let mut holder = purchase(9, "team-year", "alipay");
    holder.organization = Some(Organization {
        id: 7,
        name: "Acme".into(),
    });
    assert_eq!(plugin.may_buy(&holder).await.unwrap(), Ok(()));
}

#[tokio::test]
async fn tokens_of_a_member_with_a_seat_name_its_organization() {
    let plugin = plugin(json!({"seat_claims": true})).await;
    let mut id = 0;
    let mut deliver = async |event: fn(i64) -> Event| {
        id += 1;
        assert_eq!(plugin.on_event(&event(id)).await.unwrap(), Ok(()));
    };
    deliver(|id| member(id, 3, true, MemberReason::Invited)).await;
    deliver(|id| seat(id, 3, true, SeatReason::Assigned)).await;
    assert_eq!(claims(&plugin, 3).await, acme());
    // Dave is a member without a seat.
    deliver(|id| member(id, 4, true, MemberReason::Invited)).await;
    assert!(claims(&plugin, 4).await.is_empty());

    // The organization's time ends and is renewed: the seat stays assigned, its claims follow.
    deliver(|id| seat(id, 3, false, SeatReason::Lapsed)).await;
    assert!(claims(&plugin, 3).await.is_empty());
    deliver(|id| seat(id, 3, true, SeatReason::Renewed)).await;
    assert_eq!(claims(&plugin, 3).await, acme());
    // Delivered twice: the same.
    assert_eq!(
        plugin
            .on_event(&seat(5, 3, true, SeatReason::Renewed))
            .await
            .unwrap(),
        Ok(())
    );
    assert_eq!(claims(&plugin, 3).await, acme());

    // Carol leaves: her seat goes first, then her membership.
    deliver(|id| seat(id, 3, false, SeatReason::Left)).await;
    deliver(|id| member(id, 3, false, MemberReason::Left)).await;
    assert!(claims(&plugin, 3).await.is_empty());
}

#[tokio::test]
async fn seats_are_kept_before_the_claims_are_turned_on() {
    let store: Arc<dyn KeyValue> = Arc::new(MemoryStore::default());
    let http = Recorder::new("hooks.example.com", 200);
    let off = setup(json!({}), store.clone(), http.clone()).load().await;
    assert_eq!(
        off.on_event(&seat(1, 3, true, SeatReason::Assigned))
            .await
            .unwrap(),
        Ok(())
    );
    let on = setup(json!({"seat_claims": true}), store, http)
        .load()
        .await;
    assert_eq!(claims(&on, 3).await, acme());
}

/// A store that holds 10 000 keys already.
struct FullStore;

#[async_trait]
impl KeyValue for FullStore {
    async fn get(&self, _: &str, _: &str, _: i64) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    async fn put(
        &self,
        _: &str,
        _: &str,
        _: &[u8],
        _: Option<i64>,
        _: i64,
    ) -> anyhow::Result<Result<(), Refused>> {
        Ok(Err(Refused::Full))
    }

    async fn add(
        &self,
        _: &str,
        _: &str,
        _: &[u8],
        _: Option<i64>,
        _: i64,
    ) -> anyhow::Result<Result<bool, Refused>> {
        Ok(Err(Refused::Full))
    }

    async fn delete(&self, _: &str, _: &str, _: i64) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn list_keys(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: u32,
        _: i64,
    ) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn a_full_store_leaves_the_claims_out_and_the_event_taken() {
    let plugin = setup(
        json!({"seat_claims": true}),
        Arc::new(FullStore),
        Recorder::new("hooks.example.com", 200),
    )
    .load()
    .await;
    assert_eq!(
        plugin
            .on_event(&seat(1, 3, true, SeatReason::Assigned))
            .await
            .unwrap(),
        Ok(())
    );
    assert!(claims(&plugin, 3).await.is_empty());
}

#[tokio::test]
async fn the_directory_hears_members_and_seats_signed() {
    let http = Recorder::new("hooks.example.com", 204);
    let plugin = setup(
        json!({"directory_url": "https://hooks.example.com/team/directory"}),
        Arc::new(MemoryStore::default()),
        http.clone(),
    )
    .load()
    .await;
    for event in [
        member(1, 3, true, MemberReason::Invited),
        seat(2, 3, true, SeatReason::Assigned),
        seat(3, 6, false, SeatReason::Removed),
        member(4, 6, false, MemberReason::Removed),
    ] {
        assert_eq!(plugin.on_event(&event).await.unwrap(), Ok(()));
    }
    // An event that is no organization's is not posted.
    let deleted = Event {
        id: 5,
        account: 3,
        at: NOW,
        kind: EventKind::AccountDeleting,
    };
    assert_eq!(plugin.on_event(&deleted).await.unwrap(), Ok(()));

    let bodies = http.bodies();
    let kinds: Vec<&str> = bodies
        .iter()
        .map(|body| body["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "member.joined",
            "seat.assigned",
            "seat.removed",
            "member.left"
        ]
    );
    assert_eq!(
        bodies[1],
        json!({
            "id": 2,
            "at": NOW,
            "kind": "seat.assigned",
            "organization": {"id": 7, "name": "Acme"},
            "tier": "team",
            "reason": "assigned",
            "account": {"id": 3, "username": "carol", "display_name": "Carol"},
        })
    );
    // Account 6 is gone: its id alone.
    assert_eq!(
        bodies[3]["account"],
        json!({"id": 6, "username": null, "display_name": null})
    );
    assert_eq!(bodies[3]["reason"], "removed");

    let sent = http.sent.lock().unwrap();
    let first = &sent[0];
    let signature = first
        .headers
        .iter()
        .find(|(name, _)| name == "x-gono-signature")
        .map(|(_, value)| value.clone());
    let secret = std::fs::read_to_string(key("notify.key")).unwrap();
    let mac = ring::hmac::sign(
        &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.trim_end().as_bytes()),
        &first.body,
    );
    let mac: String = mac.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(signature, Some(mac));
}

#[tokio::test]
async fn a_directory_that_fails_has_the_event_tried_again() {
    let plugin = setup(
        json!({"directory_url": "https://hooks.example.com/team/directory"}),
        Arc::new(MemoryStore::default()),
        Recorder::new("hooks.example.com", 500),
    )
    .load()
    .await;
    let failed = plugin
        .on_event(&seat(1, 3, true, SeatReason::Assigned))
        .await
        .unwrap()
        .unwrap_err();
    assert!(failed.contains("500"), "{failed}");
}

#[tokio::test]
async fn the_sample_configuration_turns_the_plugin_on() {
    let registry = sample_with_plugin("team-seats", "my-team");
    let product = registry.find("my-team").unwrap();
    assert_eq!(product.http_hosts, ["team.example.com"]);
    let http = Recorder::new("team.example.com", 200);
    let plugin = setup(
        product.settings.json(),
        Arc::new(MemoryStore::default()),
        http.clone(),
    )
    .load()
    .await;
    assert_eq!(
        plugin
            .on_event(&seat(1, 3, true, SeatReason::Assigned))
            .await
            .unwrap(),
        Ok(())
    );
    assert_eq!(claims(&plugin, 3).await, acme());
    assert_eq!(
        http.sent.lock().unwrap()[0].url,
        "https://team.example.com/gono/directory"
    );
    let refusal = plugin
        .may_buy(&purchase(3, "team-month", "alipay"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code, "organizations-only");
}
