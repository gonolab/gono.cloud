//! Template T2, the perpetual licence (templates/perpetual-licence/plugin): more months of
//! updates for renewing on time and during a launch.

use std::collections::BTreeMap;

use gono_server_plugins::product_types::GrantSource;
use gono_server_plugins::services::Entitlement;
use gono_server_plugins::{Hooks, Product};
use serde_json::{Value, json};

use super::{DAY, NOW, Setup, entitlement, grant, sample_with_plugin};

const WASM: &str = env!("GONO_PLUGIN_WASM_GONO_TEMPLATE_PERPETUAL_LICENCE");

fn settings(launch_until: &str) -> Value {
    json!({
        "early_renewal_months": 2,
        "launch_months": 6,
        "launch_until": launch_until,
    })
}

/// A licence of `tier` whose updates run until `updates_until`, paid until `paid_until`.
fn licence(tier: &str, updates_until: i64, paid_until: i64) -> Entitlement {
    Entitlement {
        perpetual: true,
        updates_until: Some(updates_until),
        licence_tier: Some(tier.into()),
        ..entitlement(tier, tier, paid_until)
    }
}

/// Account 1's Standard licence has a month of updates left; account 2's updates ended
/// yesterday; account 3 has none; account 4 tries Pro while holding the Standard licence;
/// account 5's Pro updates ended yesterday, but time of a Standard subscription runs on.
async fn plugin(settings: Value) -> std::sync::Arc<dyn Product> {
    let mut setup = Setup::new(WASM, "my-tool", settings);
    let mut trial = licence("standard", NOW + 30 * DAY, NOW + 30 * DAY);
    trial.plan = "trial".into();
    trial.tier = "pro".into();
    trial.trial = true;
    setup.entitlements = BTreeMap::from([
        (1, licence("standard", NOW + 30 * DAY, NOW + 30 * DAY)),
        (2, licence("standard", NOW - DAY, NOW - DAY)),
        (4, trial),
        (5, licence("pro", NOW - DAY, NOW + 20 * DAY)),
    ]);
    setup.load().await
}

#[tokio::test]
async fn without_settings_the_template_changes_nothing() {
    let plugin = plugin(json!({})).await;
    assert_eq!(
        plugin.hooks(),
        Hooks {
            may_buy: false,
            adjust_grant: true,
            licence_claims: false,
            redeem: false,
            redeem_foreign: false,
            on_event: false,
            handle: false,
            top_up_bonus: false,
        }
    );
    let renewal = grant(1, "standard", "standard", 12, GrantSource::Order);
    assert_eq!(plugin.adjust_grant(&renewal).await.unwrap(), renewal);
}

#[tokio::test]
async fn renewing_on_time_and_buying_in_the_launch_add_months() {
    let plugin = plugin(settings("2027-03-31T23:59:59+08:00")).await;
    let months = async |account, plan: &str, source| {
        let adjusted = plugin
            .adjust_grant(&grant(account, plan, plan, 12, source))
            .await
            .unwrap();
        (adjusted.months, adjusted.note)
    };

    // Account 1 renews while its updates run, during the launch.
    assert_eq!(
        months(1, "standard", GrantSource::Order).await,
        (
            20,
            Some(
                "renewed before the updates ended: 2 more months; launch offer: 6 more months"
                    .into()
            )
        )
    );
    // Its upgrade to Pro, a licence after the updates ended, a first licence: the launch only.
    let launch = (18, Some("launch offer: 6 more months".to_owned()));
    assert_eq!(months(1, "pro", GrantSource::Order).await, launch);
    assert_eq!(months(2, "standard", GrantSource::Order).await, launch);
    assert_eq!(months(3, "pro", GrantSource::Order).await, launch);
    // A Pro trial runs over the Standard licence: buying Pro is an upgrade, buying Standard
    // renews the licence (`licence-tier`).
    assert_eq!(months(4, "pro", GrantSource::Order).await, launch);
    assert_eq!(
        months(4, "standard", GrantSource::Order).await,
        (
            20,
            Some(
                "renewed before the updates ended: 2 more months; launch offer: 6 more months"
                    .into()
            )
        )
    );
    // The Pro updates ended: the Standard time after them does not make it on time.
    assert_eq!(months(5, "pro", GrantSource::Order).await, launch);
    // Codes, trials and admins give what the plan says.
    for source in [GrantSource::Code, GrantSource::Trial, GrantSource::Admin] {
        assert_eq!(months(1, "standard", source).await, (12, None));
    }
}

#[tokio::test]
async fn after_the_launch_only_renewing_on_time_counts() {
    let plugin = plugin(settings("2027-01-15T15:59:59+08:00")).await;
    let renewal = plugin
        .adjust_grant(&grant(1, "standard", "standard", 12, GrantSource::Order))
        .await
        .unwrap();
    assert_eq!(renewal.months, 14);
    let first = grant(3, "pro", "pro", 12, GrantSource::Order);
    assert_eq!(plugin.adjust_grant(&first).await.unwrap(), first);
}

#[tokio::test]
async fn settings_it_cannot_read_count_as_none() {
    let renewal = grant(1, "standard", "standard", 12, GrantSource::Order);
    // A launch without an end it can read, and a setting it does not know.
    let no_end = plugin(json!({"launch_months": 6, "launch_until": "spring"})).await;
    assert_eq!(no_end.adjust_grant(&renewal).await.unwrap(), renewal);
    let unknown = plugin(json!({"early_renewal": 2})).await;
    assert_eq!(unknown.adjust_grant(&renewal).await.unwrap(), renewal);
}

#[tokio::test]
async fn the_sample_configuration_turns_the_plugin_on() {
    let registry = sample_with_plugin("perpetual-licence", "my-tool");
    let product = registry.find("my-tool").unwrap();
    assert!(product.http_hosts.is_empty());
    let plugin = plugin(product.settings.json()).await;
    // Two months for renewing on time, six of the launch, which runs until March 2027.
    let renewal = plugin
        .adjust_grant(&grant(1, "standard", "standard", 12, GrantSource::Order))
        .await
        .unwrap();
    assert_eq!(renewal.months, 20);
    let first = plugin
        .adjust_grant(&grant(3, "pro", "pro", 12, GrantSource::Order))
        .await
        .unwrap();
    assert_eq!(first.months, 18);
}
