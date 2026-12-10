//! The hooks of product plugins in the engine against a real database (SQLite, or MySQL with
//! `GONO_TEST_MYSQL_URL`), with a fake plugin: `may-buy` before orders and trials,
//! `adjust-grant` on every kind of grant, `redeem` and `redeem-foreign` for codes, the fields
//! `licence-claims` adds to tokens and the entitlement it is told of (an organization's through a
//! seat), `top-up-bonus` on credits top-ups and their refunds, the tier, kind and organization a
//! purchase names, and a failing plugin.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gono_protocol::account::licence::split;
use gono_server_core::{
    Error, Username,
    audit::{self, Actor},
    codes::{self, NewBatch, Redeemed},
    credits::{self, EntryKind},
    db::{self, Pool},
    devices::{Device, EndpointId, NewDevice, Registration},
    entitlements::{self, Issued, LicenceSettings, NewGrant, Source, add_months},
    hooks::{
        Bonus, Claim, Client, CodeInfo, Draft, Exports, Hooks, Licence, OrderKind, Organization,
        Purchase, Refusal, TopUp,
    },
    licence::LicenceKey,
    login_flows::{self, DevicePoll},
    orders::{self, Fulfilment, Kind, NewOrder, Order, Refused},
    organizations,
    products::{self, Products},
    refunds::{self, Effect, NewRefund},
    trials,
    users::{self, NewUser},
};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use secrecy::ExposeSecret as _;

const DAY: i64 = 86_400;
/// 2026-12-05 00:00 UTC.
const NOW: i64 = 1_796_428_800;
const PRODUCT: &str = "example-app";

/// A plugin of `example-app` that refuses to sell `year`, adds 3 days and a note to every
/// grant, refuses codes of the batch `blocked` and doubles the others, takes `PARTNER-7` as a
/// month, refuses `PARTNER-0`, adds licence fields (some of them refused by the engine), and
/// adds a tenth to every top-up of credits (twice the credits bought to one of `credits-big`).
#[derive(Default)]
struct Plugin {
    exports: Exports,
    failing: bool,
    purchases: Mutex<Vec<Purchase>>,
    adjusted: Mutex<Vec<Draft>>,
    top_ups: Mutex<Vec<TopUp>>,
    licences: Mutex<Vec<Licence>>,
}

impl Plugin {
    fn every_hook() -> Self {
        Self {
            exports: Exports {
                may_buy: true,
                adjust_grant: true,
                licence_claims: true,
                redeem: true,
                redeem_foreign: true,
                on_event: true,
                handle: true,
                top_up_bonus: true,
            },
            ..Self::default()
        }
    }

    fn fail(&self) -> Result<(), String> {
        if self.failing {
            Err("wasm trap: unreachable".into())
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl Hooks for Plugin {
    fn exports(&self, product: &str) -> Exports {
        if product == PRODUCT {
            self.exports
        } else {
            Exports::default()
        }
    }

    async fn may_buy(
        &self,
        product: &str,
        purchase: &Purchase,
    ) -> Result<Result<(), Refusal>, String> {
        assert_eq!(product, PRODUCT);
        self.fail()?;
        self.purchases.lock().unwrap().push(purchase.clone());
        Ok(if purchase.plan == "year" {
            Err(Refusal {
                code: "too-early".into(),
                message: "Not yet.".into(),
            })
        } else {
            Ok(())
        })
    }

    async fn adjust_grant(&self, _: &str, draft: &Draft) -> Result<Draft, String> {
        self.fail()?;
        self.adjusted.lock().unwrap().push(draft.clone());
        Ok(Draft {
            days: draft.days + 3,
            note: Some("three more days".into()),
            // Ignored: the engine keeps its own.
            plan: "quarter".into(),
            user_id: 0,
            ..draft.clone()
        })
    }

    async fn redeem(
        &self,
        _: &str,
        code: &CodeInfo,
        draft: &Draft,
    ) -> Result<Result<Draft, Refusal>, String> {
        self.fail()?;
        Ok(if code.note == "blocked" {
            Err(Refusal {
                code: "blocked-batch".into(),
                message: "This batch is held back.".into(),
            })
        } else {
            Ok(Draft {
                months: draft.months * 2,
                ..draft.clone()
            })
        })
    }

    async fn redeem_foreign(
        &self,
        _: &str,
        text: &str,
        user_id: i64,
        _: &str,
    ) -> Result<Result<Option<Draft>, Refusal>, String> {
        self.fail()?;
        Ok(match text {
            "PARTNER-7" => Ok(Some(Draft {
                user_id,
                plan: "month".into(),
                tier: String::new(),
                months: 0,
                days: 0,
                seats: 0,
                source: Source::Admin,
                reference: "partner-7".into(),
                note: None,
                kind: None,
                quantity: 1,
            })),
            "PARTNER-0" => Err(Refusal {
                code: "used-code".into(),
                message: "Used before.".into(),
            }),
            _ => Ok(None),
        })
    }

    async fn licence_claims(&self, _: &str, licence: &Licence) -> Result<Vec<Claim>, String> {
        self.fail()?;
        self.licences.lock().unwrap().push(licence.clone());
        let claim = |name: &str, value: &str| Claim {
            name: name.into(),
            value: value.into(),
        };
        Ok(vec![
            claim("edition", "\"pro\""),
            claim("max_projects", "100"),
            // Refused: the engine's, a bad name, twice, not JSON.
            claim("product", "\"other\""),
            claim("Edition", "1"),
            claim("edition", "\"basic\""),
            claim("limits", "{not json"),
        ])
    }

    async fn top_up_bonus(&self, _: &str, top_up: &TopUp) -> Result<Bonus, String> {
        self.fail()?;
        self.top_ups.lock().unwrap().push(top_up.clone());
        Ok(if top_up.plan == "credits-big" {
            // More than the engine takes.
            Bonus {
                amount: top_up.credits * 2,
                note: None,
            }
        } else {
            Bonus {
                amount: top_up.credits / 10,
                note: Some("A tenth more\n".into()),
            }
        })
    }
}

fn registry_with(plugin: Arc<Plugin>) -> Products {
    let mut registry = Products::from_toml(&format!(
        "{}\n[products.example-app.plans.trial]\ndays = 7\ntrial = true\n\
         [products.example-app.plans.forever]\nkind = \"perpetual\"\nupdates_months = 12\n\
         [products.example-app.sale.prices.CNY]\nmonth = \"28.80\"\nyear = \"198.80\"\n",
        products::TESTING
    ))
    .unwrap();
    registry.set_hooks(plugin);
    registry
}

/// `example-app` with credits for metered requests to buy, and `plugin` as its hooks.
fn credits_registry_with(plugin: Arc<Plugin>) -> Products {
    let mut registry = Products::from_toml(
        r#"
[products.example-app]
name = "Example App"
class = "licence-only"
services = ["s3"]

[products.example-app.plans.month]
months = 1

[products.example-app.plans.credits-50]
credits = true

[products.example-app.plans.credits-big]
credits = true

[products.example-app.meters.requests]
unit = 10000
prices.CNY = "0.01"

[products.example-app.sale.prices.CNY]
month = "28.80"
credits-50 = "50"
credits-big = "100"
"#,
    )
    .unwrap();
    registry.set_hooks(plugin);
    registry
}

async fn fixture() -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::testing::database(dir.path()).await;
    (dir, pool)
}

async fn user(pool: &Pool, name: &str) -> i64 {
    let username = Username::new(name).unwrap();
    users::create(
        pool,
        &NewUser {
            username: &username,
            display_name: name,
            password_hash: "x",
            is_admin: false,
            services: gono_server_core::services::Services::ALL,
        },
        |_| Ok(()),
    )
    .await
    .unwrap()
}

fn order(user_id: i64, plan: &str) -> NewOrder<'_> {
    NewOrder {
        user_id,
        product: PRODUCT,
        kind: Kind::Plan,
        plan,
        quantity: 1,
        currency: "CNY",
        coupon: None,
        channel: "example-pay",
    }
}

/// Buys `plan` of credits for `user_id` at `at` under `registry`, paid at once.
async fn top_up(pool: &Pool, registry: &Products, user_id: i64, plan: &str, at: i64) -> Order {
    let placed = orders::create_checked(pool, registry, &order(user_id, plan), Client::App, at)
        .await
        .unwrap()
        .unwrap();
    let channel_ref = format!("T-{}", placed.id);
    match orders::fulfil(pool, registry, placed.id, &channel_ref, None, at)
        .await
        .unwrap()
    {
        Fulfilment::Paid { order, .. } => order,
        other => panic!("order {} not paid: {other:?}", placed.id),
    }
}

/// The `note` the plugin left in the account's latest grant record.
async fn latest_note(pool: &Pool, user_id: i64) -> Option<String> {
    let entries = audit::list(pool, Some(user_id), None, 100).await.unwrap();
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "entitlement.granted")?;
    let details: serde_json::Value = serde_json::from_str(&entry.details).unwrap();
    details["adjusted"]["note"].as_str().map(str::to_owned)
}

#[tokio::test]
async fn may_buy_refuses_orders_and_trials_with_its_reason() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::every_hook());
    let registry = registry_with(plugin.clone());
    let alice = user(&pool, "alice").await;

    let refused = orders::create_checked(
        &pool,
        &registry,
        &order(alice, "year"),
        Client::MobileBrowser,
        NOW,
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(
        refused,
        Refused::Plugin(Refusal {
            code: "too-early".into(),
            message: "Not yet.".into(),
        })
    );
    let placed = orders::create_checked(&pool, &registry, &order(alice, "month"), Client::App, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(placed.amount, 2880);
    {
        let purchases = plugin.purchases.lock().unwrap();
        assert_eq!(
            purchases[1],
            Purchase {
                user_id: alice,
                kind: OrderKind::Plan,
                plan: "month".into(),
                tier: "default".into(),
                quantity: 1,
                channel: "example-pay".into(),
                amount: 2880,
                currency: "CNY".into(),
                client: Client::App,
                organization: None,
                acting: None,
                auto_renew: false,
                coupon: None,
                language: "en".into(),
            }
        );
    }
    // A plan the quote refuses is never put to the plugin.
    assert!(matches!(
        orders::create_checked(
            &pool,
            &registry,
            &order(alice, "quarter"),
            Client::Browser,
            NOW
        )
        .await
        .unwrap(),
        Err(Refused::Quote(_))
    ));
    assert_eq!(plugin.purchases.lock().unwrap().len(), 2);

    // A trial is a purchase of nothing on no channel.
    let started = trials::start(
        &pool,
        &registry,
        alice,
        PRODUCT,
        "trial",
        Actor::User,
        Client::WechatMiniProgram,
        None,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        started.paid_until,
        NOW + 10 * DAY,
        "7 days and the plugin's 3"
    );
    let trial = plugin.purchases.lock().unwrap()[2].clone();
    assert_eq!(
        (trial.plan.as_str(), trial.channel.as_str(), trial.amount),
        ("trial", "", 0)
    );
    assert_eq!(trial.client, Client::WechatMiniProgram);
}

#[tokio::test]
async fn a_purchase_names_its_tier_and_the_organization_holding_it() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::every_hook());
    let mut registry = Products::from_toml(
        r#"
[products.example-app]
name = "Example App"
class = "licence-only"
organizations = true

[products.example-app.tiers.basic]
rank = 1

[products.example-app.tiers.pro]
rank = 2

[products.example-app.plans.pro-month]
tier = "pro"
months = 1

[products.example-app.plans.trial]
tier = "pro"
days = 7
trial = true

[products.example-app.sale.prices.CNY]
pro-month = "50"
"#,
    )
    .unwrap();
    registry.set_hooks(plugin.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let acme = organizations::create(&pool, "Acme", alice, &Actor::Cli.into(), NOW)
        .await
        .unwrap()
        .unwrap();

    orders::create_checked(
        &pool,
        &registry,
        &order(acme.holder_id, "pro-month"),
        Client::Browser,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    trials::start(
        &pool,
        &registry,
        acme.holder_id,
        PRODUCT,
        "trial",
        Actor::User,
        Client::Browser,
        None,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    orders::create_checked(
        &pool,
        &registry,
        &order(bob, "pro-month"),
        Client::Browser,
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    let acme = Some(Organization {
        id: acme.id,
        name: "Acme".into(),
    });
    let purchases = plugin.purchases.lock().unwrap();
    let seen: Vec<_> = purchases
        .iter()
        .map(|purchase| {
            (
                purchase.plan.as_str(),
                purchase.tier.as_str(),
                purchase.organization.clone(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("pro-month", "pro", acme.clone()),
            ("trial", "pro", acme),
            // An account of its own: no organization.
            ("pro-month", "pro", None),
        ]
    );
}

#[tokio::test]
async fn top_up_bonus_adds_credits_that_refunds_take_back() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::every_hook());
    let registry = credits_registry_with(plugin.clone());
    let alice = user(&pool, "alice").await;

    let order = top_up(&pool, &registry, alice, "credits-50", NOW).await;
    assert_eq!(
        plugin.top_ups.lock().unwrap()[0],
        TopUp {
            user_id: alice,
            plan: "credits-50".into(),
            order_id: order.id,
            credits: 5000,
            paid: 5000,
            currency: "CNY".into(),
        }
    );
    // One top-up in the ledger: the credits bought and the bonus, with its note.
    let entries = credits::entries(&pool, alice, PRODUCT, None, 10)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].kind, EntryKind::TopUp);
    assert_eq!((entries[0].amount, entries[0].balance), (5500, 5500));
    assert_eq!(entries[0].note.as_deref(), Some("A tenth more"));
    let audited = audit::list(&pool, Some(alice), None, 100).await.unwrap();
    let bonus = audited
        .iter()
        .find(|entry| entry.kind == "credits.bonus")
        .unwrap();
    let details: serde_json::Value = serde_json::from_str(&bonus.details).unwrap();
    assert_eq!(details["amount"], 500);
    assert_eq!(details["order"], order.id);

    // The engine adds at most as many credits as were bought.
    let big = top_up(&pool, &registry, alice, "credits-big", NOW).await;
    let entries = credits::entries(&pool, alice, PRODUCT, None, 1)
        .await
        .unwrap();
    assert_eq!(
        (entries[0].amount, entries[0].note.as_deref()),
        (20_000, None)
    );
    assert_eq!(entries[0].order_id, Some(big.id));

    // Refunds take the bonus back with the credits: in proportion, then the rest.
    let refund = |amount: i64, effect: Effect| NewRefund {
        order_id: order.id,
        amount,
        effect,
        reason: "test",
        actor: Actor::Admin,
        origin: refunds::Origin::Admin,
        admin: None,
        client_ip: None,
        channel_ref: None,
    };
    refunds::refund(&pool, &registry, &refund(2500, Effect::Shrink), NOW)
        .await
        .unwrap()
        .unwrap();
    let balance = || async {
        credits::get(&pool, alice, PRODUCT)
            .await
            .unwrap()
            .unwrap()
            .balance
    };
    assert_eq!(balance().await, 25_500 - 2750);
    refunds::refund(&pool, &registry, &refund(2500, Effect::Full), NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(balance().await, 20_000);
}

#[tokio::test]
async fn a_plugin_without_may_buy_is_not_asked() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::default());
    let registry = registry_with(plugin.clone());
    let alice = user(&pool, "alice").await;
    assert!(
        orders::create_checked(
            &pool,
            &registry,
            &order(alice, "year"),
            Client::Browser,
            NOW
        )
        .await
        .unwrap()
        .is_ok()
    );
    let (product, plan) = registry.plan(PRODUCT, "month").unwrap();
    let (entitlement, _) = entitlements::grant(
        &pool,
        &registry,
        alice,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(entitlement.paid_until, add_months(NOW, 1));
    assert!(plugin.purchases.lock().unwrap().is_empty());
    assert!(plugin.adjusted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn adjust_grant_changes_the_grants_of_admins_and_orders() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::every_hook());
    let registry = registry_with(plugin.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;

    let (product, plan) = registry.plan(PRODUCT, "month").unwrap();
    let (entitlement, grant) = entitlements::grant(
        &pool,
        &registry,
        alice,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    // The plan and the account stay the engine's; the length and the note are the plugin's.
    assert_eq!(entitlement.plan, "month");
    assert_eq!(entitlement.paid_until, add_months(NOW, 1) + 3 * DAY);
    assert_eq!(grant.ends_at, add_months(NOW, 1) + 3 * DAY);
    assert_eq!(
        latest_note(&pool, alice).await.as_deref(),
        Some("three more days")
    );
    {
        let adjusted = plugin.adjusted.lock().unwrap();
        assert_eq!(
            (adjusted[0].user_id, adjusted[0].source, adjusted[0].months),
            (alice, Source::Admin, 1)
        );
        // No order: no kind.
        assert_eq!((adjusted[0].kind, adjusted[0].quantity), (None, 1));
    }

    let placed = orders::create(&pool, &registry, &order(bob, "month"), NOW)
        .await
        .unwrap()
        .unwrap();
    let Fulfilment::Paid { entitlement, .. } =
        orders::fulfil(&pool, &registry, placed.id, "T-1", None, NOW + 60)
            .await
            .unwrap()
    else {
        panic!("not paid");
    };
    assert_eq!(
        entitlement.unwrap().paid_until,
        add_months(NOW + 60, 1) + 3 * DAY
    );
    {
        let adjusted = plugin.adjusted.lock().unwrap();
        let last = adjusted.last().unwrap();
        assert_eq!(
            (last.source, last.reference.as_str()),
            (Source::Order, placed.id.to_string().as_str())
        );
        // What the order bought.
        assert_eq!((last.kind, last.quantity), (Some(OrderKind::Plan), 1));
    }

    // A perpetual plan is drafted with its update period.
    let carol = user(&pool, "carol").await;
    let (product, plan) = registry.plan(PRODUCT, "forever").unwrap();
    let (entitlement, _) = entitlements::grant(
        &pool,
        &registry,
        carol,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    assert!(entitlement.perpetual);
    assert_eq!(
        entitlement.updates_until,
        Some(add_months(NOW, 12) + 3 * DAY)
    );
    let adjusted = plugin.adjusted.lock().unwrap();
    assert_eq!(
        (
            adjusted.last().unwrap().months,
            adjusted.last().unwrap().days
        ),
        (12, 0)
    );
}

#[tokio::test]
async fn redeem_may_refuse_or_change_a_code() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::every_hook());
    let registry = registry_with(plugin);
    let alice = user(&pool, "alice").await;
    let batch = |name| NewBatch {
        name,
        product: PRODUCT,
        plan: "month",
        size: 1,
        actor: Actor::Cli,
    };
    let (_, blocked) = codes::create(&pool, &registry, &batch("blocked"), NOW)
        .await
        .unwrap();
    let (_, doubled) = codes::create(&pool, &registry, &batch("launch"), NOW)
        .await
        .unwrap();

    let refused = codes::redeem(&pool, &registry, alice, &blocked[0], Actor::User, None, NOW)
        .await
        .unwrap();
    assert!(
        matches!(&refused, Redeemed::Refused(refusal) if refusal.code == "blocked-batch"),
        "{refused:?}"
    );
    // A refused code stays unredeemed: the plugin may take it later.
    let status = codes::look_up(&pool, &blocked[0]).await.unwrap().unwrap();
    assert_eq!(status.redeemed_at, None);

    let Redeemed::Granted { entitlement, .. } =
        codes::redeem(&pool, &registry, alice, &doubled[0], Actor::User, None, NOW)
            .await
            .unwrap()
    else {
        panic!("not granted");
    };
    // `redeem` doubled the month, then `adjust-grant` added 3 days.
    assert_eq!(entitlement.paid_until, add_months(NOW, 2) + 3 * DAY);
}

#[tokio::test]
async fn redeem_foreign_takes_the_plugins_own_codes() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::every_hook());
    let registry = registry_with(plugin);
    let alice = user(&pool, "alice").await;

    let Some(Redeemed::Granted {
        batch,
        entitlement,
        grant,
    }) = codes::redeem_foreign(
        &pool,
        &registry,
        alice,
        " PARTNER-7 ",
        None,
        Actor::User,
        None,
        NOW,
    )
    .await
    .unwrap()
    else {
        panic!("not granted");
    };
    assert_eq!(batch, "plugin:example-app");
    assert_eq!(entitlement.plan, "month");
    assert_eq!(entitlement.paid_until, add_months(NOW, 1) + 3 * DAY);
    assert_eq!(
        (grant.source.as_str(), grant.source_ref.as_str()),
        ("plugin", "partner-7")
    );

    let refused = codes::redeem_foreign(
        &pool,
        &registry,
        alice,
        "PARTNER-0",
        Some(PRODUCT),
        Actor::User,
        None,
        NOW,
    )
    .await
    .unwrap();
    assert!(matches!(refused, Some(Redeemed::Refused(refusal)) if refusal.code == "used-code"));
    for (text, product) in [
        ("NOT-OURS", None),
        ("PARTNER-7", Some("example-remote")),
        ("", None),
    ] {
        assert!(
            codes::redeem_foreign(
                &pool,
                &registry,
                alice,
                text,
                product,
                Actor::User,
                None,
                NOW
            )
            .await
            .unwrap()
            .is_none(),
            "{text:?} {product:?}"
        );
    }
}

/// Registers a device of `example-app` for `user_id` through a device flow.
async fn register(pool: &Pool, registry: &Products, user_id: i64) -> Device {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
    let new = NewDevice {
        endpoint_id: EndpointId::from_slice(pair.public_key().as_ref()).unwrap(),
        product: PRODUCT.to_owned(),
        platform: "macos".to_owned(),
        name: "Mac".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let (flow, _) = login_flows::create_device(pool, &new, NOW)
        .await
        .unwrap()
        .unwrap();
    let poll = flow.poll_token.expose_secret();
    let found = login_flows::find(pool, flow.login_token.expose_secret(), NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(
        login_flows::grant(pool, found.id, user_id, None, NOW)
            .await
            .unwrap()
    );
    assert!(matches!(
        login_flows::device_poll(pool, poll, NOW).await.unwrap(),
        DevicePoll::Granted { .. }
    ));
    let (_, registration) = login_flows::complete_device(pool, registry, poll, NOW)
        .await
        .unwrap()
        .done()
        .unwrap();
    let Registration::Registered { device, .. } = registration else {
        panic!("not registered: {registration:?}");
    };
    *device
}

#[tokio::test]
async fn tokens_carry_the_plugins_fields_but_never_the_engines() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::every_hook());
    let registry = registry_with(plugin.clone());
    let alice = user(&pool, "alice").await;
    let (product, plan) = registry.plan(PRODUCT, "month").unwrap();
    entitlements::grant(
        &pool,
        &registry,
        alice,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    let device = register(&pool, &registry, alice).await;
    let settings = LicenceSettings {
        issuer: "https://cloud.example.com".to_owned(),
        lifetime: 30 * DAY,
        renew_after: 7 * DAY,
        grace: 0,
    };
    let key = LicenceKey::from_seed("test-1", &[42; 32]);
    let Issued::Licence { licence, .. } =
        entitlements::issue(&pool, &registry, &key, &settings, &device, None, NOW + 10)
            .await
            .unwrap()
    else {
        panic!("no licence");
    };
    let token = split(&licence.token).unwrap().licence;
    assert_eq!(token.product, PRODUCT);
    assert_eq!(
        serde_json::to_value(&token.claims).unwrap(),
        serde_json::json!({"edition": "pro", "max_projects": 100})
    );
    // The plugin was told the device and the account's own entitlement.
    let licences = plugin.licences.lock().unwrap();
    let asked = licences.last().unwrap();
    assert_eq!((asked.user_id, asked.device.id), (alice, device.id));
    assert_eq!(asked.entitlement.plan, "month");
    assert_eq!(asked.organization, None);
}

#[tokio::test]
async fn a_members_token_licenses_the_organizations_entitlement() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin::every_hook());
    let mut registry = Products::from_toml(
        r#"
[products.example-app]
name = "Example App"
class = "licence-only"
organizations = true

[products.example-app.tiers.pro]
rank = 1

[products.example-app.plans.pro-month]
tier = "pro"
months = 1
"#,
    )
    .unwrap();
    registry.set_hooks(plugin.clone());
    let alice = user(&pool, "alice").await;
    let acme = organizations::create(&pool, "Acme", alice, &Actor::Cli.into(), NOW)
        .await
        .unwrap()
        .unwrap();
    let (product, plan) = registry.plan(PRODUCT, "pro-month").unwrap();
    entitlements::grant(
        &pool,
        &registry,
        acme.holder_id,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap();
    // Alice, the payer, is a member: she takes a seat.
    organizations::assign(
        &pool,
        &registry,
        acme.id,
        PRODUCT,
        alice,
        &Actor::Cli.into(),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    let device = register(&pool, &registry, alice).await;
    let settings = LicenceSettings {
        issuer: "https://cloud.example.com".to_owned(),
        lifetime: 30 * DAY,
        renew_after: 7 * DAY,
        grace: 0,
    };
    let key = LicenceKey::from_seed("test-1", &[42; 32]);
    let Issued::Licence { .. } =
        entitlements::issue(&pool, &registry, &key, &settings, &device, None, NOW + 10)
            .await
            .unwrap()
    else {
        panic!("no licence");
    };
    let licences = plugin.licences.lock().unwrap();
    let asked = licences.last().unwrap();
    // Her own account, the organization's entitlement, and the organization.
    assert_eq!(asked.user_id, alice);
    assert_eq!(
        (
            asked.entitlement.plan.as_str(),
            asked.entitlement.tier.as_str()
        ),
        ("pro-month", "pro")
    );
    assert_eq!(
        asked.organization,
        Some(Organization {
            id: acme.id,
            name: "Acme".into(),
        })
    );
}

#[tokio::test]
async fn a_failing_plugin_fails_what_asked_it() {
    let (_dir, pool) = fixture().await;
    let plugin = Arc::new(Plugin {
        failing: true,
        ..Plugin::every_hook()
    });
    let registry = registry_with(plugin);
    let alice = user(&pool, "alice").await;

    let error = orders::create_checked(
        &pool,
        &registry,
        &order(alice, "month"),
        Client::Browser,
        NOW,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, Error::Plugin(message) if message.contains("may-buy") && message.contains("wasm trap")),
        "{error:?}"
    );
    let (product, plan) = registry.plan(PRODUCT, "month").unwrap();
    let error = entitlements::grant(
        &pool,
        &registry,
        alice,
        &NewGrant::of(product, plan, Source::Admin, Actor::Cli),
        NOW,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, Error::Plugin(message) if message.contains("adjust-grant")),
        "{error:?}"
    );
    // Nothing was granted.
    assert_eq!(
        entitlements::get(&pool, &registry, alice, PRODUCT, NOW)
            .await
            .unwrap(),
        None
    );
    assert!(
        codes::redeem_foreign(
            &pool,
            &registry,
            alice,
            "PARTNER-7",
            None,
            Actor::User,
            None,
            NOW
        )
        .await
        .is_err()
    );
}
