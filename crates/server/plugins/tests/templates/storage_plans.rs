//! Template T4, the storage plans (templates/storage-plans/plugin): a smaller size waits for the
//! end of the larger one.

use std::collections::BTreeMap;

use gono_server_plugins::{Hooks, Product};
use serde_json::{Value, json};

use super::{DAY, FakeAccounts, NOW, Setup, account, entitlement, purchase, sample_with_plugin};

const WASM: &str = env!("GONO_PLUGIN_WASM_GONO_TEMPLATE_STORAGE_PLANS");

fn settings() -> Value {
    json!({
        "sizes_gb": {"s50": 50, "s200": 200, "t1": 1000},
        "smaller_window_days": 30,
    })
}

/// Account 1 (reading Chinese) has 1 TB for 100 days more; account 2 has 200 GB for 10 days
/// more; account 3's 1 TB ended yesterday; account 4 never bought; account 5 has 1 TB for 10
/// days more, then 50 GB for a year.
async fn plugin(settings: Value) -> std::sync::Arc<dyn Product> {
    let mut setup = Setup::new(WASM, "my-drive", settings);
    let mut queued = entitlement("t1-year", "t1", NOW + 375 * DAY);
    queued.tier_until = Some(NOW + 10 * DAY);
    queued.next_tier = Some("s50".into());
    setup.entitlements = BTreeMap::from([
        (1, entitlement("t1-year", "t1", NOW + 100 * DAY)),
        (2, entitlement("s200-year", "s200", NOW + 10 * DAY)),
        (3, entitlement("t1-year", "t1", NOW - DAY)),
        (5, queued),
    ]);
    setup.accounts = FakeAccounts {
        accounts: BTreeMap::from([(1, account(1, "li", "", true, true))]),
        gone: Vec::new(),
    };
    setup.load().await
}

#[tokio::test]
async fn without_settings_the_template_changes_nothing() {
    let plugin = plugin(json!({})).await;
    assert_eq!(
        plugin.hooks(),
        Hooks {
            may_buy: true,
            adjust_grant: false,
            licence_claims: false,
            redeem: false,
            redeem_foreign: false,
            on_event: false,
            handle: false,
            top_up_bonus: false,
        }
    );
    assert_eq!(
        plugin
            .may_buy(&purchase(1, "s50-month", "wechat-pay"))
            .await
            .unwrap(),
        Ok(())
    );
}

#[tokio::test]
async fn a_smaller_size_waits_until_the_last_days_of_the_larger() {
    let plugin = plugin(settings()).await;
    for plan in ["s50-month", "s200-year"] {
        let refusal = plugin
            .may_buy(&purchase(1, plan, "wechat-pay"))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(refusal.code, "smaller-size");
        // 100 days after NOW is 2027-04-25, 30 days before that 2027-03-26.
        assert!(
            refusal
                .message
                .contains("当前 1000 GB 套餐到 2027-04-25 结束")
                && refusal.message.contains("2027-03-26 之后"),
            "{refusal:?}"
        );
    }

    for (account, plan) in [
        // The same size again (a renewal), or a tier the settings do not size.
        (1, "t1-year"),
        (1, "s5-month"),
        // A larger size is an upgrade.
        (2, "t1-year"),
        // 200 GB ends within 30 days: the smaller plan is its renewal.
        (2, "s50-year"),
        // Nothing runs, or never did.
        (3, "s50-month"),
        (4, "s50-month"),
        // 1 TB gives way to 50 GB within 30 days: more of it extends what follows.
        (5, "s50-month"),
        (5, "s200-month"),
    ] {
        assert_eq!(
            plugin
                .may_buy(&purchase(account, plan, "wechat-pay"))
                .await
                .unwrap(),
            Ok(()),
            "{account} {plan}"
        );
    }
}

#[tokio::test]
async fn the_sample_configuration_turns_the_plugin_on() {
    let registry = sample_with_plugin("storage-plans", "my-drive");
    let product = registry.find("my-drive").unwrap();
    let plugin = plugin(product.settings.json()).await;
    let refusal = plugin
        .may_buy(&purchase(1, "s50-year", "alipay"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code, "smaller-size");
    assert_eq!(
        plugin
            .may_buy(&purchase(2, "s50-year", "alipay"))
            .await
            .unwrap(),
        Ok(())
    );
}
