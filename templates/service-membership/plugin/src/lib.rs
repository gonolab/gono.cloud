//! Template T3 of Gono Cloud: a **service membership** (服务会员). This server's own services
//! (files, WebDAV, S3, the relay) and storage while a membership runs. The engine does all of that
//! from the configuration (`gono-cloud.toml` next to this crate), so the plugin is optional. This
//! sample adds a rule before a membership is bought or tried (`may-buy`), driven by
//! `[products.<slug>.settings]` and off unless set:
//!
//! - **An email address first**: with `require_email`, an account without a verified email
//!   address can neither buy nor try the membership. When a membership lapses its files stay
//!   closed for the grace period and may be cleaned up after it, and the notices that say so go
//!   by mail: an account that cannot get them should not store files it may lose.
//!
//! The plugin keeps no state: `accounts.get` tells whether the account has an address (never the
//! address itself). Copy the directory, rename the crate, change what your product needs, then
//! build it with `cargo build --release --target wasm32-wasip2` and pin the component in the
//! configuration (`gono-cloud plugin check` prints its SHA-256). `docs/plugins.md` explains every
//! hook.

use gono_plugin_sdk::product::{Product, Purchase, accounts};
use gono_plugin_sdk::settings;
use gono_plugin_sdk::types::Refusal;
use serde::Deserialize;

/// `[products.<slug>.settings]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Whether buying or trying the membership needs a verified email address.
    pub require_email: bool,
}

fn load() -> Settings {
    match settings() {
        Ok(settings) => settings,
        Err(error) => {
            gono_plugin_sdk::warn!("the settings are not what the template reads: {error}");
            Settings::default()
        }
    }
}

/// The refusal of an account without an email address, in its language (`en` or `zh`). A trial
/// (`trial`) is refused with its own words.
pub fn no_email(zh: bool, trial: bool) -> Refusal {
    let message = match (zh, trial) {
        (false, false) => {
            "Add an email address on your account page first: before a lapsed membership's files \
             are cleaned up, we tell you there."
        }
        (false, true) => {
            "Add an email address on your account page first, then start the trial: before a \
             lapsed membership's files are cleaned up, we tell you there."
        }
        (true, false) => "请先在账户页绑定邮箱：会员到期后，文件清理前的通知都会发到邮箱。",
        (true, true) => {
            "请先在账户页绑定邮箱再开始试用：会员到期后，文件清理前的通知都会发到邮箱。"
        }
    };
    Refusal {
        code: "email-required".into(),
        message: message.into(),
    }
}

struct ServiceMembership;

impl Product for ServiceMembership {
    fn may_buy(purchase: Purchase) -> Result<(), Refusal> {
        if !load().require_email {
            return Ok(());
        }
        let Some(account) = accounts::get(purchase.account) else {
            return Ok(());
        };
        if account.has_email {
            return Ok(());
        }
        // A trial is free and has no payment channel.
        let trial = purchase.channel.is_empty();
        Err(no_email(account.language == "zh", trial))
    }
}

// The hooks it overrides: the server calls only these.
gono_plugin_sdk::export_product!(ServiceMembership, hooks: [may_buy]);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refusal_speaks_the_accounts_language() {
        let refusal = no_email(false, true);
        assert_eq!(refusal.code, "email-required");
        assert!(refusal.message.contains("start the trial"));
        assert!(no_email(true, false).message.contains("绑定邮箱"));
    }

    #[test]
    fn unknown_settings_are_refused() {
        assert!(serde_json::from_value::<Settings>(serde_json::json!({"email": true})).is_err());
        assert!(!Settings::default().require_email);
    }
}
