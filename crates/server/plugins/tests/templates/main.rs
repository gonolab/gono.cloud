//! The sample plugins of templates T2 to T6 (`templates/*/plugin`) in the host, with fake
//! services: every hook with its settings and without them, and the settings their sample
//! configurations leave commented out. T1's plugin has `template.rs`.

#![cfg(feature = "runtime")]

mod metered_usage;
mod perpetual_licence;
mod service_membership;
mod storage_plans;
mod team_seats;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gono_server_core::plugin_config::PluginRef;
use gono_server_core::products::Products;
use gono_server_plugins::product_types::{Grant, GrantSource, Purchase};
use gono_server_plugins::services::{
    Account, Accounts, Commerce, CommerceError, Entitlement, FixedClock, HttpError, HttpRequest,
    HttpResponse, KeyValue, MemoryStore, Order, Services, Transport,
};
use gono_server_plugins::types::{Client, Money};
use gono_server_plugins::{Host, Plugin, Product, Spec, World, sha256_hex};
use serde_json::Value;

pub const NOW: i64 = 1_800_000_000;
pub const DAY: i64 = 86_400;

/// The entitlements of the accounts, by account; no orders, and no grants of the plugin's own.
pub struct FakeCommerce {
    pub product: &'static str,
    pub entitlements: BTreeMap<i64, Entitlement>,
}

#[async_trait]
impl Commerce for FakeCommerce {
    async fn entitlement(
        &self,
        product: &str,
        account: i64,
    ) -> anyhow::Result<Option<Entitlement>> {
        assert_eq!(product, self.product);
        Ok(self.entitlements.get(&account).cloned())
    }

    async fn orders(&self, _: &str, _: i64) -> anyhow::Result<Vec<Order>> {
        Ok(Vec::new())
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

/// An entitlement of `plan` of `tier` until `paid_until`.
pub fn entitlement(plan: &str, tier: &str, paid_until: i64) -> Entitlement {
    Entitlement {
        plan: plan.into(),
        tier: tier.into(),
        paid_until,
        seats: 3,
    }
}

/// Accounts named `user<id>`, without a display name, with an email address, reading English,
/// unless `accounts` has them; `gone` are deleted.
#[derive(Default)]
pub struct FakeAccounts {
    pub accounts: BTreeMap<i64, Account>,
    pub gone: Vec<i64>,
}

#[async_trait]
impl Accounts for FakeAccounts {
    async fn get(&self, account: i64) -> anyhow::Result<Option<Account>> {
        if self.gone.contains(&account) {
            return Ok(None);
        }
        Ok(Some(self.accounts.get(&account).cloned().unwrap_or_else(
            || Account {
                id: account,
                username: format!("user{account}"),
                display_name: String::new(),
                created: NOW - 400 * DAY,
                has_email: true,
                language: "en".into(),
            },
        )))
    }
}

/// An account with `username`, `display_name`, `has_email` and `language`.
pub fn account(id: i64, username: &str, display_name: &str, has_email: bool, zh: bool) -> Account {
    Account {
        id,
        username: username.into(),
        display_name: display_name.into(),
        created: NOW - 400 * DAY,
        has_email,
        language: if zh { "zh" } else { "en" }.into(),
    }
}

/// Keeps what the plugin sends to `host` and answers with `status` and `body`.
pub struct Recorder {
    pub host: &'static str,
    pub status: Mutex<u16>,
    pub body: Mutex<Vec<u8>>,
    pub sent: Mutex<Vec<HttpRequest>>,
}

impl Recorder {
    pub fn new(host: &'static str, status: u16) -> Arc<Recorder> {
        Arc::new(Recorder {
            host,
            status: Mutex::new(status),
            body: Mutex::new(Vec::new()),
            sent: Mutex::new(Vec::new()),
        })
    }

    /// The bodies sent, as JSON.
    pub fn bodies(&self) -> Vec<Value> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|sent| serde_json::from_slice(&sent.body).unwrap())
            .collect()
    }
}

#[async_trait]
impl Transport for Recorder {
    async fn send(
        &self,
        request: HttpRequest,
        allowed: &[String],
    ) -> Result<HttpResponse, HttpError> {
        assert_eq!(allowed, [self.host]);
        self.sent.lock().unwrap().push(request);
        Ok(HttpResponse {
            status: *self.status.lock().unwrap(),
            headers: Vec::new(),
            body: self.body.lock().unwrap().clone(),
        })
    }
}

/// What a template's plugin runs with.
pub struct Setup {
    /// `GONO_PLUGIN_WASM_<CRATE>` of the plugin's crate.
    pub wasm: &'static str,
    pub product: &'static str,
    pub settings: Value,
    pub entitlements: BTreeMap<i64, Entitlement>,
    pub accounts: FakeAccounts,
    pub http: Arc<Recorder>,
    pub store: Arc<dyn KeyValue>,
    pub keys: BTreeMap<String, PathBuf>,
}

impl Setup {
    pub fn new(wasm: &'static str, product: &'static str, settings: Value) -> Setup {
        Setup {
            wasm,
            product,
            settings,
            entitlements: BTreeMap::new(),
            accounts: FakeAccounts::default(),
            http: Recorder::new("hooks.example.com", 200),
            store: Arc::new(MemoryStore::default()),
            keys: BTreeMap::new(),
        }
    }

    /// The plugin, loaded into a host with these services at [`NOW`].
    pub async fn load(self) -> Arc<dyn Product> {
        let path = PathBuf::from(self.wasm);
        let mut services = Services::isolated(Arc::new(FixedClock(NOW)), self.http.clone());
        services.store = self.store;
        services.accounts = Arc::new(self.accounts);
        services.commerce = Arc::new(FakeCommerce {
            product: self.product,
            entitlements: self.entitlements,
        });
        let host = Host::new(services).unwrap();
        let mut spec = Spec::bare(self.product, World::Product, PluginRef::File(path.clone()));
        spec.sha256 = Some(sha256_hex(&std::fs::read(&path).unwrap()));
        spec.settings = self.settings;
        spec.http_hosts = vec![self.http.host.to_owned()];
        spec.keys = self.keys;
        spec.base_url = "https://cloud.example.com".into();
        match host.load(&spec).await.unwrap().plugin {
            Plugin::Product(plugin) => plugin,
            Plugin::Payment(_) => panic!("a payment plugin"),
        }
    }
}

/// A key file of the tests.
pub fn key(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/keys")
        .join(name)
}

/// A file of `templates/<template>`.
fn template_file(template: &str, name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../templates")
        .join(template)
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

/// The products of `templates/<template>/gono-cloud.toml`, without the tables before them and
/// without `[pages]`.
fn sample_products(template: &str) -> String {
    let text = template_file(template, "gono-cloud.toml");
    let (_, rest) = text.split_once("\n[products.").unwrap();
    format!("[products.{}", rest.split("\n[pages]").next().unwrap())
}

/// `line`, with a hash in place of the placeholder if it is `plugin_sha256`.
fn pinned(line: &str) -> String {
    if line.starts_with("plugin_sha256") {
        format!("plugin_sha256 = \"{}\"", "0".repeat(64))
    } else {
        line.to_owned()
    }
}

/// The products of `templates/<template>/gono-cloud.toml` with the plugin turned on: the lines
/// it leaves commented out for the plugin (`plugin`, `plugin_sha256`, `http_hosts`, `keys` and
/// the `[products.<slug>.settings]` table) in force, with a hash in place of the placeholder.
pub fn sample_with_plugin(template: &str, slug: &str) -> Products {
    let products = sample_products(template);
    let header = format!("[products.{slug}.settings");
    let mut in_settings = false;
    let mut uncommented = 0;
    let mut lines = Vec::new();
    for line in products.lines() {
        let rest = line.strip_prefix("# ");
        let plugin_key = rest.is_some_and(|rest| {
            ["plugin =", "plugin_sha256 =", "http_hosts =", "keys ="]
                .iter()
                .any(|key| rest.starts_with(key))
        });
        match rest {
            Some(rest) if rest.starts_with(&header) => {
                in_settings = true;
                lines.push(rest.to_owned());
                uncommented += 1;
            }
            Some(rest) if plugin_key || (in_settings && is_key_value(rest)) => {
                lines.push(pinned(rest));
                uncommented += 1;
            }
            _ => {
                in_settings &= line.starts_with('#');
                lines.push(line.to_owned());
            }
        }
    }
    assert!(
        uncommented >= 3,
        "{template}: the plugin's lines are missing"
    );
    Products::from_toml(&lines.join("\n")).unwrap_or_else(|error| panic!("{template}: {error}"))
}

/// The products of `templates/<template>/gono-cloud.toml` with the plugin turned on as the
/// README's section "What the plugin adds" says: the keys of its TOML before the first table
/// added to `[products.<slug>]`, and its tables after the products.
pub fn sample_with_readme(template: &str, slug: &str) -> Products {
    let readme = template_file(template, "README.md");
    let (_, section) = readme.split_once("## What the plugin adds").unwrap();
    let (_, snippet) = section.split_once("```toml\n").unwrap();
    let (snippet, _) = snippet.split_once("```").unwrap();
    let (keys, tables) = snippet.split_once("\n[").unwrap();
    let keys: Vec<String> = keys.lines().map(pinned).collect();
    let header = format!("[products.{slug}]");
    let mut lines = Vec::new();
    for line in sample_products(template).lines() {
        lines.push(line.to_owned());
        if line == header {
            lines.extend(keys.iter().cloned());
        }
    }
    let products = format!("{}\n\n[{tables}", lines.join("\n"));
    Products::from_toml(&products).unwrap_or_else(|error| panic!("{template}: {error}"))
}

/// Whether `line` is a TOML key and value, not prose.
fn is_key_value(line: &str) -> bool {
    line.split_once(" = ").is_some_and(|(key, _)| {
        !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-.\"".contains(c))
    })
}

/// A purchase of `plan` by `account` through WeChat Pay at ¥98.00; `channel` empty for a trial.
pub fn purchase(account: i64, plan: &str, channel: &str) -> Purchase {
    Purchase {
        account,
        plan: plan.into(),
        channel: channel.into(),
        price: Money {
            amount: 9800,
            currency: "CNY".into(),
        },
        client: Client::Browser,
    }
}

/// A grant of `months` of `plan` of `tier` to `account` from `source`.
pub fn grant(account: i64, plan: &str, tier: &str, months: u32, source: GrantSource) -> Grant {
    Grant {
        account,
        plan: plan.into(),
        tier: tier.into(),
        months,
        days: 0,
        seats: 3,
        source,
        reference: "17".into(),
        note: None,
    }
}
