//! The payment channels (`[payments.<id>]`): each one a plugin of the `payment` world
//! (`wit/payment.wit`), embedded in the binary (`builtin:<name>`, the official ones) or a file
//! of the operator's, pinned by its SHA-256 (D27).
//!
//! ```toml
//! [payments.wechat-pay]
//! plugin = "builtin:wechat-pay"
//! currencies = ["CNY"]
//! http_hosts = ["api.mch.weixin.qq.com"]
//! [payments.wechat-pay.settings]          # handed to the plugin as JSON: no secrets here
//! mchid = "1900000000"
//! [payments.wechat-pay.keys]              # files the server reads; the plugin names them
//! merchant = "keys/wechatpay/apiclient_key.pem"
//!
//! [payments.huawei-iap]                   # a store channel, written by the integrator
//! plugin = "plugins/huawei-iap.wasm"
//! plugin_sha256 = "9f2c..."
//! http_hosts = ["orders-drcn.iap.cloud.huawei.com.cn"]
//! [payments.huawei-iap.skus]              # store product id -> product and plan
//! "example.pro.month" = { product = "example-app", plan = "month" }
//! ```
//!
//! The configuration is checked here for its form only; the plugin host loads the plugin and
//! checks its hash, its world and its keys (`config check`, `plugin check`, `serve`).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::plugin_config::{self, PluginRef};

/// `[payments.<id>]`: a payment channel.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaymentConfig {
    /// The channel's component: `builtin:<name>` or the path of a file.
    pub plugin: PluginRef,
    /// The SHA-256 of the file, in lower-case hex; required for a file (D27), refused for a
    /// builtin. `gono-cloud plugin check <file>` prints it.
    #[serde(default)]
    pub plugin_sha256: Option<String>,
    /// The currencies the channel charges (D31): ISO 4217 codes.
    #[serde(default)]
    pub currencies: Vec<String>,
    /// The only hosts the plugin may send HTTPS requests to: host names, optionally with a
    /// port.
    #[serde(default)]
    pub http_hosts: Vec<String>,
    /// `[payments.<id>.settings]`: handed to the plugin as JSON, as is. No secrets: those are
    /// key files.
    #[serde(default)]
    pub settings: toml::Table,
    /// `[payments.<id>.keys]`: key files by name. The server reads them; the plugin names them
    /// in its `crypto` calls and never sees their bytes. Relative to the configuration file.
    #[serde(default)]
    pub keys: BTreeMap<String, PathBuf>,
    /// `[payments.<id>.skus]`: store channels, the store's product ids and the product and plan
    /// each one buys.
    #[serde(default)]
    pub skus: BTreeMap<String, SkuConfig>,
    /// Whether the plugin may use the `wechat` import (the mini program's virtual payment);
    /// needs `[wechat]`.
    #[serde(default)]
    pub wechat: bool,
    /// Whether store purchases of the store's sandbox (test purchases) are taken as any other;
    /// without it they are refused. For a test server only.
    #[serde(default)]
    pub sandbox: bool,
}

/// What a store's product id buys.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkuConfig {
    /// The product's slug.
    pub product: String,
    /// The plan's id.
    pub plan: String,
}

impl PaymentConfig {
    /// Makes the plugin's and the keys' relative paths absolute by joining them onto
    /// `base_dir`.
    pub fn resolve_relative_paths(&mut self, base_dir: &Path) {
        self.plugin.resolve(base_dir);
        for path in self.keys.values_mut() {
            if !path.as_os_str().is_empty() && path.is_relative() {
                *path = base_dir.join(&*path);
            }
        }
    }

    /// The settings as the plugin gets them.
    pub fn settings_json(&self) -> serde_json::Value {
        plugin_config::settings_json(&self.settings)
    }
}

/// Checks one `[payments.<id>]` table; every problem names the channel. `wechat` says whether
/// `[wechat]` is enabled.
pub fn validate(
    id: &str,
    payment: &PaymentConfig,
    wechat: bool,
    reject: &mut impl FnMut(&'static str, String),
) {
    let mut fail = |message: String| reject("payments", format!("[payments.{id}]: {message}"));
    if !plugin_config::is_id(id) {
        fail(
            "a channel's id must be 1 to 32 lower-case letters, digits and `-`, starting with a \
             letter or digit"
                .to_owned(),
        );
    }
    if let PluginRef::Builtin(name) = &payment.plugin
        && !plugin_config::is_id(name)
    {
        fail(format!("{name:?} is not a builtin plugin's name"));
    }
    if let Some(hash) = &payment.plugin_sha256 {
        if !plugin_config::is_sha256(hash) {
            fail("plugin_sha256 must be a SHA-256 in lower-case hex (64 digits)".to_owned());
        }
        if matches!(payment.plugin, PluginRef::Builtin(_)) {
            fail("plugin_sha256 is for plugin files; a builtin plugin is the binary's".to_owned());
        }
    }
    for currency in &payment.currencies {
        if !plugin_config::is_currency(currency) {
            fail(format!(
                "currencies: {currency:?} is not an ISO 4217 code (three upper-case letters)"
            ));
        }
    }
    if has_duplicates(&payment.currencies) {
        fail("currencies: each currency once".to_owned());
    }
    for host in &payment.http_hosts {
        if !plugin_config::is_http_host(host) {
            fail(format!(
                "http_hosts: {host:?} is not a lower-case host name with an optional port (no \
                 scheme, path or wildcard)"
            ));
        }
    }
    for (name, path) in &payment.keys {
        if !plugin_config::is_id(name) {
            fail(format!(
                "keys: {name:?} is not a key name (1 to 32 lower-case letters, digits and `-`)"
            ));
        }
        if path.as_os_str().is_empty() {
            fail(format!("keys: the file of {name:?} is empty"));
        }
    }
    for (sku, target) in &payment.skus {
        if sku.is_empty() || sku.len() > 128 {
            fail(format!("skus: {sku:?} must be 1 to 128 bytes"));
        }
        if !plugin_config::is_id(&target.product) || !plugin_config::is_id(&target.plan) {
            fail(format!(
                "skus: {sku:?} must name a product's slug and a plan's id, both 1 to 32 \
                 lower-case letters, digits and `-`"
            ));
        }
    }
    if payment.wechat && !wechat {
        fail("wechat = true needs [wechat] enabled".to_owned());
    }
}

fn has_duplicates(items: &[String]) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    items.iter().any(|item| !seen.insert(item))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> PaymentConfig {
        toml::from_str(raw).unwrap()
    }

    fn problems(id: &str, payment: &PaymentConfig, wechat: bool) -> Vec<String> {
        let mut problems = Vec::new();
        validate(id, payment, wechat, &mut |key, message| {
            assert_eq!(key, "payments");
            problems.push(message);
        });
        problems
    }

    #[test]
    fn a_full_table_parses_and_resolves() {
        let mut payment = parse(
            r#"
            plugin = "plugins/huawei-iap.wasm"
            plugin_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
            currencies = ["CNY", "USD"]
            http_hosts = ["orders-drcn.iap.cloud.huawei.com.cn", "localhost:8443"]
            wechat = true
            [settings]
            app_id = "100"
            [keys]
            public = "keys/huawei.pem"
            absolute = "/etc/keys/x.pem"
            [skus]
            "example.pro.month" = { product = "example-app", plan = "month" }
            "#,
        );
        payment.resolve_relative_paths(Path::new("/etc/gono-cloud"));
        assert_eq!(
            payment.plugin,
            PluginRef::File("/etc/gono-cloud/plugins/huawei-iap.wasm".into())
        );
        assert_eq!(
            payment.keys["public"],
            PathBuf::from("/etc/gono-cloud/keys/huawei.pem")
        );
        assert_eq!(payment.keys["absolute"], PathBuf::from("/etc/keys/x.pem"));
        assert_eq!(payment.skus["example.pro.month"].plan, "month");
        assert_eq!(
            payment.settings_json(),
            serde_json::json!({"app_id": "100"})
        );
        assert_eq!(problems("huawei-iap", &payment, true), Vec::<String>::new());
        assert_eq!(
            problems("huawei-iap", &payment, false),
            ["[payments.huawei-iap]: wechat = true needs [wechat] enabled"]
        );
    }

    #[test]
    fn a_builtin_needs_nothing_else() {
        let payment = parse(r#"plugin = "builtin:wechat-pay""#);
        assert_eq!(payment.plugin, PluginRef::Builtin("wechat-pay".to_owned()));
        assert!(payment.settings.is_empty());
        assert_eq!(
            problems("wechat-pay", &payment, false),
            Vec::<String>::new()
        );
    }

    #[test]
    fn mistakes_are_named() {
        assert!(toml::from_str::<PaymentConfig>(r#"plugin = """#).is_err());
        assert!(
            toml::from_str::<PaymentConfig>(
                r#"plugin = "builtin:x"
            colour = "red""#
            )
            .is_err()
        );
        let payment = parse(
            r#"
            plugin = "builtin:Bad_Name"
            plugin_sha256 = "ABC"
            currencies = ["cny", "CNY", "CNY"]
            http_hosts = ["https://api.example.com"]
            [keys]
            "Bad Name" = "x.pem"
            empty = ""
            [skus]
            "" = { product = "Example", plan = "month" }
            "#,
        );
        assert_eq!(
            problems("Wechat_Pay", &payment, false),
            [
                "[payments.Wechat_Pay]: a channel's id must be 1 to 32 lower-case letters, \
                 digits and `-`, starting with a letter or digit",
                "[payments.Wechat_Pay]: \"Bad_Name\" is not a builtin plugin's name",
                "[payments.Wechat_Pay]: plugin_sha256 must be a SHA-256 in lower-case hex (64 \
                 digits)",
                "[payments.Wechat_Pay]: plugin_sha256 is for plugin files; a builtin plugin is \
                 the binary's",
                "[payments.Wechat_Pay]: currencies: \"cny\" is not an ISO 4217 code (three \
                 upper-case letters)",
                "[payments.Wechat_Pay]: currencies: each currency once",
                "[payments.Wechat_Pay]: http_hosts: \"https://api.example.com\" is not a \
                 lower-case host name with an optional port (no scheme, path or wildcard)",
                "[payments.Wechat_Pay]: keys: \"Bad Name\" is not a key name (1 to 32 \
                 lower-case letters, digits and `-`)",
                "[payments.Wechat_Pay]: keys: the file of \"empty\" is empty",
                "[payments.Wechat_Pay]: skus: \"\" must be 1 to 128 bytes",
                "[payments.Wechat_Pay]: skus: \"\" must name a product's slug and a plan's id, \
                 both 1 to 32 lower-case letters, digits and `-`",
            ]
        );
    }
}
