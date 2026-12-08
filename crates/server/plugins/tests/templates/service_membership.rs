//! Template T3, the service membership (templates/service-membership/plugin): an email address
//! before a membership is bought or tried.

use std::collections::BTreeMap;

use gono_server_plugins::{Hooks, Product};
use serde_json::{Value, json};

use super::{FakeAccounts, Setup, account, purchase, sample_with_plugin};

const WASM: &str = env!("GONO_PLUGIN_WASM_GONO_TEMPLATE_SERVICE_MEMBERSHIP");

/// Account 1 has an email address; account 2 has none and reads English, account 3 none and
/// reads Chinese; account 4 is gone.
async fn plugin(settings: Value) -> std::sync::Arc<dyn Product> {
    let mut setup = Setup::new(WASM, "my-plus", settings);
    setup.accounts = FakeAccounts {
        accounts: BTreeMap::from([
            (2, account(2, "bob", "", false, false)),
            (3, account(3, "chen", "陈", false, true)),
        ]),
        gone: vec![4],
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
            .may_buy(&purchase(2, "member-year", "wechat-pay"))
            .await
            .unwrap(),
        Ok(())
    );
}

#[tokio::test]
async fn an_account_without_an_email_address_neither_buys_nor_tries() {
    let plugin = plugin(json!({"require_email": true})).await;
    for account in [1, 4] {
        assert_eq!(
            plugin
                .may_buy(&purchase(account, "member-year", "wechat-pay"))
                .await
                .unwrap(),
            Ok(()),
            "{account}"
        );
    }

    let refusal = plugin
        .may_buy(&purchase(2, "plus-year", "alipay"))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code, "email-required");
    assert!(
        refusal.message.starts_with("Add an email address"),
        "{refusal:?}"
    );
    // A trial has no channel, and its own words.
    let trial = plugin
        .may_buy(&purchase(2, "trial", ""))
        .await
        .unwrap()
        .unwrap_err();
    assert!(trial.message.contains("start the trial"), "{trial:?}");
    let chinese = plugin
        .may_buy(&purchase(3, "trial", ""))
        .await
        .unwrap()
        .unwrap_err();
    assert!(chinese.message.contains("再开始试用"), "{chinese:?}");
}

#[tokio::test]
async fn the_sample_configuration_turns_the_plugin_on() {
    let registry = sample_with_plugin("service-membership", "my-plus");
    let product = registry.find("my-plus").unwrap();
    let plugin = plugin(product.settings.json()).await;
    assert!(
        plugin
            .may_buy(&purchase(2, "member-month", "wechat-pay"))
            .await
            .unwrap()
            .is_err()
    );
}
