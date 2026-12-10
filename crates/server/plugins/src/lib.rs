//! The plugin host of Gono Cloud: WebAssembly components of the WIT package
//! `gono:commerce@1.0.0` (`wit/` in the repository), run with wasmtime.
//!
//! - **Worlds.** A plugin is a **payment** plugin (`[payments.<id>]`, the [`Payment`] trait) or
//!   a **product** plugin (`[products.<slug>] plugin`, the [`Product`] trait). The engine calls
//!   plugins through these traits only, so its tests can use fakes, and a build without the
//!   `runtime` feature (the server's `plugins` feature) compiles the same code but refuses to
//!   load plugins ([`LoadError::Unsupported`]).
//! - **Loading** ([`Host::load`]): a file, whose SHA-256 must equal its pin (`plugin_sha256`,
//!   D27), or `builtin:<name>`, a component embedded at build time from `crates/plugins/*`
//!   ([`builtin`], D9). The host checks the world, the version and the imports, reads the key
//!   files, and compiles the component once per hash.
//! - **Calls.** Each call gets a fresh instance from a pool: no state survives a call (plugins
//!   keep it in `store`). A call has 64 MiB of memory and 5 s, 30 s once it sent an HTTP request
//!   (epoch interruption); no WASI files, sockets or environment. A trap, a timeout or a failed
//!   import fails that call only ([`CallError`]) and is logged with the plugin and the export.
//! - **Imports** (`wit/imports.wit`): `context`, `log`, `clock`, `random`, `http` (HTTPS to
//!   `http_hosts` only), `crypto` (keys by name, never their bytes), `store` (`plugin_store`),
//!   and the engine's `accounts`, `commerce` and `wechat` through the [`services`] traits.
//!
//! `docs/plugins.md` is the guide for plugin authors.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use gono_server_core::payments::PaymentConfig;
use gono_server_core::plugin_config::PluginRef;
use gono_server_core::products::{Product as ProductConfig, Products};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[macro_use]
pub mod types;
pub mod builtin;
pub mod engine;
pub mod events;
pub mod fixture;
pub mod payment_types;
pub mod product_types;
pub mod services;

#[cfg(feature = "runtime")]
mod runtime;
#[cfg(not(feature = "runtime"))]
mod stub;

#[cfg(feature = "runtime")]
pub use runtime::Host;
#[cfg(not(feature = "runtime"))]
pub use stub::Host;

use events::Event;
use payment_types::{
    Action, Error as PaymentError, Mandate, MandateReport, Method, MethodRequest,
    NotificationRequest, Notified, Order, Payer, ReceiptRequest, RefundRequest, Report,
    StorePurchase, Support,
};
use product_types::{
    Bonus, Claim, CodeInfo, ForeignCode, Grant, Licence, Purchase, Request, Response, TopUp,
};
use types::Timestamp;
use types::{AccountId, Refusal};

/// The version of the WIT package this host serves. Plugins built for `1.x` with `x` up to the
/// minor version here load; others do not.
pub const WIT_VERSION: (u64, u64) = (1, 0);

/// Whether this build runs plugins (the `runtime` feature, which the server's `plugins`
/// feature turns on).
pub const SUPPORTED: bool = cfg!(feature = "runtime");

/// Per call: the deadline of a call without HTTP requests.
pub const DEADLINE_SECONDS: u64 = 5;
/// Per call: the deadline of a call once it sent an HTTP request.
pub const HTTP_DEADLINE_SECONDS: u64 = 30;
/// Per call: the most memory of an instance.
pub const MEMORY_BYTES: usize = 64 << 20;
/// Per HTTP request: the time it may take.
pub const HTTP_TIMEOUT_SECONDS: u64 = 10;
/// Per HTTP request: the largest request or response body.
pub const HTTP_BODY_BYTES: usize = 1 << 20;
/// Per `log` call: the longest message; longer ones are cut.
pub const LOG_MESSAGE_BYTES: usize = 4096;
/// Per `random.get-bytes` call: the most bytes.
pub const RANDOM_BYTES: u32 = 65536;

/// A world of the WIT package: what kind of plugin a component is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum World {
    Product,
    Payment,
}

impl World {
    pub fn as_str(self) -> &'static str {
        match self {
            World::Product => "product",
            World::Payment => "payment",
        }
    }
}

impl fmt::Display for World {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the host needs to load one plugin.
#[derive(Debug, Clone)]
pub struct Spec {
    /// The payment channel's ID or the product's slug.
    pub id: String,
    pub world: World,
    pub source: PluginRef,
    /// The pin of a file (`plugin_sha256`). Required for files; builtins need none.
    pub sha256: Option<String>,
    /// Hosts the plugin may send HTTPS requests to (`host` or `host:port`).
    pub http_hosts: Vec<String>,
    /// Key files by the names the plugin uses (absolute, or relative to the working directory).
    pub keys: BTreeMap<String, PathBuf>,
    /// What `context.settings` returns, as JSON.
    pub settings: serde_json::Value,
    /// What `context.base-url` returns: the server's `base_url`.
    pub base_url: String,
    /// Product plugins: whether `commerce.grant`, `set-seats` and `revoke` are allowed (D10).
    pub allow_grant: bool,
    /// Payment plugins: whether `wechat` is allowed.
    pub wechat: bool,
}

impl Spec {
    /// The spec of `[payments.<id>]`, whose paths the configuration resolved already.
    pub fn payment(id: &str, config: &PaymentConfig, base_url: &str) -> Spec {
        Spec {
            id: id.to_owned(),
            world: World::Payment,
            source: config.plugin.clone(),
            sha256: config.plugin_sha256.clone(),
            http_hosts: config.http_hosts.clone(),
            keys: config.keys.clone(),
            settings: config.settings_json(),
            base_url: base_url.to_owned(),
            allow_grant: false,
            wechat: config.wechat,
        }
    }

    /// The spec of the plugin of `[products.<slug>]`, whose paths the configuration resolved
    /// already; `None` when the product has no plugin.
    pub fn product(product: &ProductConfig, base_url: &str) -> Option<Spec> {
        Some(Spec {
            id: product.slug.clone(),
            world: World::Product,
            source: product.plugin.clone()?,
            sha256: product.plugin_sha256.clone(),
            http_hosts: product.http_hosts.clone(),
            keys: product.keys.clone(),
            settings: product.settings.json(),
            base_url: base_url.to_owned(),
            allow_grant: product.allow_grant,
            wechat: false,
        })
    }

    /// A spec for trying a plugin out (`plugin check`, `plugin test`): no keys, hosts or
    /// settings.
    pub fn bare(id: &str, world: World, source: PluginRef) -> Spec {
        Spec {
            id: id.to_owned(),
            world,
            source,
            sha256: None,
            http_hosts: Vec::new(),
            keys: BTreeMap::new(),
            settings: serde_json::Value::Object(Default::default()),
            base_url: "https://localhost".to_owned(),
            allow_grant: false,
            wechat: false,
        }
    }
}

/// The bytes of a plugin and their SHA-256.
#[derive(Clone)]
pub struct Source {
    pub bytes: Arc<[u8]>,
    pub sha256: String,
    pub builtin: bool,
}

impl Source {
    /// Reads a plugin, without checking a pin.
    pub fn read(source: &PluginRef) -> Result<Source, LoadError> {
        match source {
            PluginRef::Builtin(name) => match builtin::get(name) {
                Some(bytes) => Ok(Source {
                    bytes: Arc::from(bytes),
                    sha256: sha256_hex(bytes),
                    builtin: true,
                }),
                None => Err(LoadError::UnknownBuiltin {
                    name: name.clone(),
                    known: builtin::names().join(", "),
                }),
            },
            PluginRef::File(path) => {
                let bytes = std::fs::read(path).map_err(|error| LoadError::Read {
                    path: path.clone(),
                    error,
                })?;
                Ok(Source {
                    sha256: sha256_hex(&bytes),
                    bytes: Arc::from(bytes),
                    builtin: false,
                })
            }
        }
    }

    /// Reads a plugin and checks a file against its pin (D27).
    pub fn read_pinned(source: &PluginRef, pin: Option<&str>) -> Result<Source, LoadError> {
        let read = Source::read(source)?;
        if let PluginRef::File(path) = source {
            match pin {
                None => {
                    return Err(LoadError::Unpinned {
                        path: path.clone(),
                        actual: read.sha256,
                    });
                }
                Some(expected) if !expected.eq_ignore_ascii_case(&read.sha256) => {
                    return Err(LoadError::Mismatch {
                        path: path.clone(),
                        expected: expected.to_owned(),
                        actual: read.sha256,
                    });
                }
                Some(_) => {}
            }
        }
        Ok(read)
    }
}

/// The SHA-256 of `bytes`, in lowercase hex: the form of `plugin_sha256`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What a component is: what `plugin check` prints.
#[derive(Debug, Clone, Serialize)]
pub struct Inspection {
    pub sha256: String,
    pub size: usize,
    /// The world its exports belong to.
    pub world: World,
    /// The version of `gono:commerce` it was built for.
    pub version: String,
    /// Exported interfaces, by full name.
    pub exports: Vec<String>,
    /// Imported interfaces, by full name.
    pub imports: Vec<String>,
    /// Imports the host does not provide: calling them traps (WASI files and sockets).
    pub trapping_imports: Vec<String>,
}

/// A loaded plugin, and what it is.
pub struct Loaded {
    pub plugin: Plugin,
    pub inspection: Inspection,
}

/// A loaded plugin of either world.
#[derive(Clone)]
pub enum Plugin {
    Payment(Arc<dyn Payment>),
    Product(Arc<dyn Product>),
}

/// Why a plugin did not load.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(
        "this build of gono-cloud cannot run plugins (it was built without the `plugins` feature)"
    )]
    Unsupported,
    #[error("there is no built-in plugin `{name}` (built in: {known})")]
    UnknownBuiltin { name: String, known: String },
    #[error("cannot read {}: {error}", path.display())]
    Read {
        path: PathBuf,
        error: std::io::Error,
    },
    #[error(
        "{} has no pin: check the file, then add plugin_sha256 = \"{actual}\"",
        path.display()
    )]
    Unpinned { path: PathBuf, actual: String },
    #[error(
        "{} differs from its pin: plugin_sha256 is {expected}, the file's SHA-256 is {actual}",
        path.display()
    )]
    Mismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("not a plugin of gono:commerce: {0}")]
    Invalid(String),
    #[error("a {found} plugin, where a {expected} plugin belongs")]
    WrongWorld { expected: World, found: World },
    #[error("built for gono:commerce@{found}; this server serves 1.0 to 1.{}", WIT_VERSION.1)]
    Version { found: String },
    #[error("key `{name}` ({}): {message}", path.display())]
    Key {
        name: String,
        path: PathBuf,
        message: String,
    },
    #[error("cannot compile or link the plugin: {0}")]
    Compile(String),
    /// The system would not let wasmtime make the compiled code executable, which no plugin
    /// causes: a sandbox forbids it.
    #[error(
        "the system refuses to make the plugin's compiled code executable, which a sandbox \
         forbids (such as systemd's MemoryDenyWriteExecute=yes, which gono-cloud's unit leaves \
         out, or SELinux's deny_execmem); the plugin itself is not at fault: {0}"
    )]
    NotExecutable(String),
}

/// Why a call of a plugin failed. Each fails that one operation only.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CallError {
    #[error("the plugin trapped: {0}")]
    Trap(String),
    #[error("the plugin ran out of time ({0} s)")]
    Timeout(u64),
    #[error("the plugin is busy: too many calls at once")]
    Busy,
    #[error("the host failed: {0}")]
    Host(String),
}

/// A payment plugin (`world payment`). Receipts and mandates of a plugin without those
/// exports answer `unsupported`.
#[async_trait]
pub trait Payment: Send + Sync {
    /// The channel's ID: the `<id>` of `[payments.<id>]`.
    fn id(&self) -> &str;
    async fn supports(&self) -> Result<Support, CallError>;
    async fn methods(&self, request: &MethodRequest) -> Result<Vec<Method>, CallError>;
    async fn create(
        &self,
        order: &Order,
        method: &str,
        return_url: &str,
        payer: &Payer,
    ) -> Result<Result<Action, PaymentError>, CallError>;
    async fn notification(&self, request: &NotificationRequest) -> Result<Notified, CallError>;
    async fn query(&self, order: &Order) -> Result<Result<Report, PaymentError>, CallError>;
    async fn close(&self, order: &Order) -> Result<Result<(), PaymentError>, CallError>;
    async fn refund(
        &self,
        order: &Order,
        refund: &RefundRequest,
    ) -> Result<Result<Report, PaymentError>, CallError>;
    async fn receipt(
        &self,
        request: &ReceiptRequest,
        account: AccountId,
    ) -> Result<Result<Vec<StorePurchase>, Refusal>, CallError>;
    async fn mandate_create(
        &self,
        mandate: &Mandate,
        first: Option<&Order>,
        method: Option<&str>,
        return_url: &str,
        payer: &Payer,
    ) -> Result<Result<Action, PaymentError>, CallError>;
    async fn mandate_notice(
        &self,
        mandate: &Mandate,
        order: &Order,
    ) -> Result<Result<Option<Timestamp>, PaymentError>, CallError>;
    async fn mandate_charge(
        &self,
        mandate: &Mandate,
        order: &Order,
    ) -> Result<Result<Report, PaymentError>, CallError>;
    async fn mandate_query(
        &self,
        mandate: &Mandate,
    ) -> Result<Result<Option<MandateReport>, PaymentError>, CallError>;
    async fn mandate_cancel(
        &self,
        mandate: &Mandate,
    ) -> Result<Result<(), PaymentError>, CallError>;
}

/// The hooks of a product plugin: those it exports or, when it exports `hooks`, those it lists
/// there. The server calls these only, and queues events for the product only with `on_event`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Hooks {
    pub may_buy: bool,
    pub adjust_grant: bool,
    pub licence_claims: bool,
    pub redeem: bool,
    pub redeem_foreign: bool,
    pub on_event: bool,
    pub handle: bool,
    pub top_up_bonus: bool,
}

/// A product plugin (`world product`). Every hook is optional: without it (see [`Hooks`]), the
/// call answers the default of `wit/product.wit` without running the plugin.
#[async_trait]
pub trait Product: Send + Sync {
    /// The product's slug.
    fn id(&self) -> &str;
    fn hooks(&self) -> Hooks;
    async fn may_buy(&self, purchase: &Purchase) -> Result<Result<(), Refusal>, CallError>;
    async fn adjust_grant(&self, grant: &Grant) -> Result<Grant, CallError>;
    async fn licence_claims(&self, licence: &Licence) -> Result<Vec<Claim>, CallError>;
    async fn redeem(
        &self,
        code: &CodeInfo,
        grant: &Grant,
    ) -> Result<Result<Grant, Refusal>, CallError>;
    async fn redeem_foreign(
        &self,
        code: &ForeignCode,
    ) -> Result<Result<Option<Grant>, Refusal>, CallError>;
    async fn on_event(&self, event: &Event) -> Result<Result<(), String>, CallError>;
    async fn handle(&self, request: &Request) -> Result<Response, CallError>;
    /// Credits added to a top-up for free; none by default (a plugin without the hook).
    async fn top_up_bonus(&self, top_up: &TopUp) -> Result<Bonus, CallError> {
        let _ = top_up;
        Ok(Bonus::default())
    }
}

/// The plugins a server runs, by channel ID and product slug.
#[derive(Clone, Default)]
pub struct Set {
    pub payments: BTreeMap<String, Arc<dyn Payment>>,
    pub products: BTreeMap<String, Arc<dyn Product>>,
    /// What each plugin is, by world and ID.
    pub inspections: BTreeMap<(World, String), Inspection>,
    /// The currencies each payment channel charges (`[payments.<id>] currencies`), so that a
    /// reload changes them with the plugins.
    pub currencies: BTreeMap<String, Vec<String>>,
    /// The store products of each store channel (`[payments.<id>.skus]`), with the plugins.
    pub skus: BTreeMap<String, BTreeMap<String, gono_server_core::payments::SkuConfig>>,
    /// The store channels that take purchases of the store's sandbox (`[payments.<id>]
    /// sandbox = true`), with the plugins.
    pub sandbox: std::collections::BTreeSet<String>,
}

impl Set {
    pub fn insert(&mut self, id: &str, loaded: Loaded) {
        let world = loaded.inspection.world;
        match loaded.plugin {
            Plugin::Payment(plugin) => {
                self.payments.insert(id.to_owned(), plugin);
            }
            Plugin::Product(plugin) => {
                self.products.insert(id.to_owned(), plugin);
            }
        }
        self.inspections
            .insert((world, id.to_owned()), loaded.inspection);
    }

    /// Whether payment channel `id` is loaded and charges `currency`.
    pub fn charges(&self, id: &str, currency: &str) -> bool {
        self.payments.contains_key(id)
            && self
                .currencies
                .get(id)
                .is_some_and(|currencies| currencies.iter().any(|c| c == currency))
    }
}

/// The current [`Set`]; `gono-cloud plugin reload` and `SIGHUP` replace it whole.
#[derive(Default)]
pub struct Plugins {
    current: RwLock<Arc<Set>>,
}

impl fmt::Debug for Plugins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let current = self.current();
        f.debug_struct("Plugins")
            .field("payments", &current.payments.keys().collect::<Vec<_>>())
            .field("products", &current.products.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Plugins {
    pub fn new(set: Set) -> Plugins {
        Plugins {
            current: RwLock::new(Arc::new(set)),
        }
    }

    pub fn current(&self) -> Arc<Set> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn payment(&self, id: &str) -> Option<Arc<dyn Payment>> {
        self.current().payments.get(id).cloned()
    }

    pub fn product(&self, slug: &str) -> Option<Arc<dyn Product>> {
        self.current().products.get(slug).cloned()
    }

    pub fn replace(&self, set: Set) {
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(set);
    }
}

/// Loads the payment plugins of `[payments.*]`, all or none: the errors of every plugin that
/// did not load.
pub async fn load_payments(
    host: &Host,
    payments: &BTreeMap<String, PaymentConfig>,
    base_url: &str,
) -> Result<Set, Vec<(String, LoadError)>> {
    let mut set = Set::default();
    let mut errors = Vec::new();
    for (id, config) in payments {
        match host.load(&Spec::payment(id, config, base_url)).await {
            Ok(loaded) => {
                set.insert(id, loaded);
                set.currencies.insert(id.clone(), config.currencies.clone());
                set.skus.insert(id.clone(), config.skus.clone());
                if config.sandbox {
                    set.sandbox.insert(id.clone());
                }
            }
            Err(error) => errors.push((id.clone(), error)),
        }
    }
    if errors.is_empty() {
        Ok(set)
    } else {
        Err(errors)
    }
}

/// Loads the product plugins of `[products.*]` into `set`, all or none: the errors of every
/// plugin that did not load.
pub async fn load_products(
    host: &Host,
    products: &Products,
    base_url: &str,
    set: &mut Set,
) -> Result<(), Vec<(String, LoadError)>> {
    let mut loaded = Vec::new();
    let mut errors = Vec::new();
    for product in products.iter() {
        let Some(spec) = Spec::product(product, base_url) else {
            continue;
        };
        match host.load(&spec).await {
            Ok(plugin) => loaded.push((spec.id, plugin)),
            Err(error) => errors.push((spec.id, error)),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    for (id, plugin) in loaded {
        set.insert(&id, plugin);
    }
    Ok(())
}

/// The transport of the `http` import on a server: HTTPS to the internet. Without the
/// `runtime` feature, which loads no plugins, a transport that refuses every request.
pub fn internet() -> Result<Arc<dyn services::Transport>, String> {
    #[cfg(feature = "runtime")]
    return Ok(Arc::new(runtime::http::Internet::new()?));
    #[cfg(not(feature = "runtime"))]
    return Ok(Arc::new(services::NoNetwork));
}

/// Reads a plugin argument of the command line: `builtin:<name>` or a path (relative to the
/// working directory). `None` when it is empty.
pub fn plugin_argument(text: &str) -> Option<PluginRef> {
    PluginRef::parse(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_need_their_pin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin.wasm");
        std::fs::write(&path, b"bytes").unwrap();
        let source = PluginRef::File(path);
        let hash = sha256_hex(b"bytes");

        assert!(matches!(
            Source::read_pinned(&source, None),
            Err(LoadError::Unpinned { actual, .. }) if actual == hash
        ));
        assert!(matches!(
            Source::read_pinned(&source, Some(&"0".repeat(64))),
            Err(LoadError::Mismatch { actual, .. }) if actual == hash
        ));
        let read = Source::read_pinned(&source, Some(&hash.to_uppercase())).unwrap();
        assert_eq!(&*read.bytes, b"bytes");
        assert!(!read.builtin);
    }

    #[test]
    fn unknown_builtins_are_named() {
        let error = Source::read(&PluginRef::Builtin("nope".into()))
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("no built-in plugin `nope`"),
            "{error}"
        );
    }
}
