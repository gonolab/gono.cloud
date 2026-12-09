//! Products: the operator's catalogue (`[products.<slug>]` in the configuration), what a device
//! registers as (`devices.product`, protocol 4.1), and what its product's class lets it do on
//! the server.
//!
//! The server knows no product of its own: every product is the operator's configuration, read
//! into a [`Products`] registry that the server's state holds and hands to what needs it. A slug
//! the configuration does not declare is a remote-access product without plans.
//!
//! - **Remote** products use the connect protocol: the control channel, the relay, `connect`,
//!   `lookup` and pairing. Each product has its own directory: a device sees, reaches and pairs
//!   with devices of its own product only, so that one product's device never lands in another
//!   product's trust list.
//! - **Licence-only** products register a device to an account to hold the product's licence.
//!   Registering needs no service of the account, and the device's credential reaches nothing
//!   but the account API: no control channel, no relay, no WebDAV, no OCS. Such devices are
//!   counted against a cap of their own, and removing one signs it out.
//! - **Tiers** ([`Tier`], `[products.<slug>.tiers.<id>]`) order what a product sells, from the
//!   lowest rank up (basic, pro). A tier sets the seats of an entitlement and the features its
//!   licence tokens carry, the storage quota of its accounts ([`crate::quota`]) and the
//!   services of this server it opens ([`crate::service_grants`]). A product without tiers has
//!   one, [`DEFAULT_TIER`].
//! - **Plans** ([`Plan`], `[products.<slug>.plans.<id>]`) are what a grant adds: calendar
//!   months or days of one tier. Entitlements, codes and orders keep a plan by its ID. A
//!   perpetual plan ([`PlanKind::Perpetual`]) gives its tier for good, with `updates_months` of
//!   updates; buying it again adds update time.
//! - **A sale** (`[products.<slug>.sale]`, [`crate::sales::Sale`]) prices the plans of a
//!   licence-only product, one price list per currency.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use serde::{Deserialize, Deserializer, de::Error as _};

use crate::{
    coupons::CouponConfig,
    entitlements::{self, DEFAULT_SEATS, MAX_SEATS},
    hooks::{HookSlot, Hooks},
    metering::{Meter, MeterConfig},
    plugin_config::{self, PluginRef},
    sales::Sale,
    services::Service,
};

/// The tier of a product that declares none, and of the plans of such a product.
pub const DEFAULT_TIER: &str = "default";

/// The longest plan in calendar months: ten years.
pub const MAX_PLAN_MONTHS: u32 = 120;

/// The longest plan in days: ten years.
pub const MAX_PLAN_DAYS: u32 = 3660;

/// The most features a tier may have: licence tokens carry them, in at most 2048 bytes.
pub const MAX_FEATURES: usize = 16;

/// The longest name of a product, a plan or a site, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// What a product's devices may do on the server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Class {
    /// Remote access among the devices of the product (connect protocol). Registering needs the
    /// account's direct connection service, and two-step verification when the server requires
    /// it (`connect.require_two_factor`). The class of a product the configuration does not
    /// declare.
    #[default]
    Remote,
    /// A licence only: no connect protocol, no directory.
    LicenceOnly,
}

impl Class {
    /// The configured form: `remote`, `licence-only`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::LicenceOnly => "licence-only",
        }
    }
}

/// A tier of a product (`[products.<slug>.tiers.<id>]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier {
    /// Its ID, the key of its table: `[a-z0-9-]{1,32}`.
    #[serde(skip)]
    pub id: String,
    /// Its place among the product's tiers: higher is more. Unique within the product.
    #[serde(default)]
    pub rank: i64,
    /// The seats of an entitlement of this tier; the product's `seats` when unset.
    #[serde(default)]
    pub seats: Option<i64>,
    /// The storage an account of this tier may use, in bytes (`"200 GB"` in the
    /// configuration). Kept for the quotas of storage plans.
    #[serde(default, deserialize_with = "size")]
    pub quota: Option<u64>,
    /// The services of this server a running period of this tier opens
    /// ([`crate::service_grants`]).
    #[serde(default)]
    pub services: Vec<String>,
    /// What licence tokens of this tier carry in `features`: `[a-z0-9][a-z0-9._-]{0,63}`
    /// each.
    #[serde(default)]
    pub features: Vec<String>,
}

impl Tier {
    /// The tier of a product that declares none.
    fn default_tier() -> Self {
        Self {
            id: DEFAULT_TIER.to_owned(),
            rank: 0,
            seats: None,
            quota: None,
            services: Vec::new(),
            features: Vec::new(),
        }
    }
}

/// How long a grant of a plan runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Length {
    /// Calendar months in UTC ([`entitlements::add_months`]).
    Months(u32),
    /// Days of 86 400 seconds.
    Days(u32),
}

impl Length {
    /// The end of a grant of this length that starts at `start` (UNIX seconds).
    pub fn end(self, start: i64) -> i64 {
        match self {
            Self::Months(months) => entitlements::add_months(start, months),
            Self::Days(days) => start.saturating_add(i64::from(days) * 86_400),
        }
    }

    /// About how many seconds it lasts (a month as 30.436875 days): for ordering plans and
    /// comparing them, never for an end.
    pub fn approx_secs(self) -> i64 {
        match self {
            Self::Months(months) => i64::from(months) * 2_629_746,
            Self::Days(days) => i64::from(days) * 86_400,
        }
    }
}

/// What a grant of a plan is ([`Plan::kind`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanKind {
    /// Time of its tier: the entitlement lapses when its time runs out. The default.
    #[default]
    Period,
    /// A perpetual licence of its tier (template T2): the entitlement never lapses, and the
    /// grant's time (`updates_months`) is its update period, which renewing lengthens.
    Perpetual,
}

impl PlanKind {
    /// The configured form: `period`, `perpetual`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Period => "period",
            Self::Perpetual => "perpetual",
        }
    }
}

/// A plan of a product (`[products.<slug>.plans.<id>]`): what a grant adds.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Its ID, the key of its table: `[a-z0-9-]{1,32}`. Entitlements, codes, orders and
    /// licence tokens name the plan by it.
    #[serde(skip)]
    pub id: String,
    /// The tier it grants: one of the product's tiers. [`DEFAULT_TIER`] when unset, which a
    /// product with tiers does not have; a credits plan, which grants no time, may leave it
    /// unset there.
    #[serde(default = "default_tier")]
    pub tier: String,
    /// `period` (the default) or `perpetual` ([`PlanKind`]).
    #[serde(default)]
    pub kind: PlanKind,
    /// Calendar months it adds; exactly one of `months` and `days` for a period plan.
    #[serde(default)]
    pub months: Option<u32>,
    /// Days it adds.
    #[serde(default)]
    pub days: Option<u32>,
    /// The calendar months of updates a perpetual plan gives with its licence, and each
    /// renewal adds: its only length.
    #[serde(default)]
    pub updates_months: Option<u32>,
    /// Its name for people, `Monthly`; made from its length when unset.
    #[serde(default)]
    pub name: Option<String>,
    /// Its name in Chinese, `按月`; `name` when unset.
    #[serde(default)]
    pub name_zh: Option<String>,
    /// A free trial: costs nothing, once per account and product. Kept for trials.
    #[serde(default)]
    pub trial: bool,
    /// The trial needs a signed auto-renewal first. Kept for trials.
    #[serde(default)]
    pub trial_mandate: bool,
    /// The plan a trial with a mandate converts to at its end. Kept for trials.
    #[serde(default)]
    pub converts_to: Option<String>,
    /// A top-up of prepaid credits ([`crate::credits`]) instead of time: its list price in a
    /// currency is what a paid order adds to the account's balance. Only a product with meters
    /// has one; it gives neither months nor days and is never granted.
    #[serde(default)]
    pub credits: bool,
}

fn default_tier() -> String {
    DEFAULT_TIER.to_owned()
}

impl Plan {
    /// How long a grant of it runs on the time line: a perpetual plan's update period. A plan
    /// that gives no length (a credits plan; [`Products::validate`] refuses any other) runs no
    /// time.
    pub fn length(&self) -> Length {
        if self.is_perpetual() {
            return Length::Months(self.updates_months.unwrap_or(0));
        }
        match (self.months, self.days) {
            (Some(months), _) => Length::Months(months),
            (None, days) => Length::Days(days.unwrap_or(0)),
        }
    }

    /// Whether it is a perpetual licence ([`PlanKind::Perpetual`]).
    pub fn is_perpetual(&self) -> bool {
        self.kind == PlanKind::Perpetual
    }

    /// Its configured name, in Chinese if `chinese` (the English one when it has no Chinese
    /// one); `None` when it has none, and the caller names it by its length.
    pub fn configured_name(&self, chinese: bool) -> Option<&str> {
        if chinese {
            self.name_zh.as_deref().or(self.name.as_deref())
        } else {
            self.name.as_deref()
        }
    }
}

/// A product the configuration declares (`[products.<slug>]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Product {
    /// The slug devices send, the key of its table: `[a-z0-9-]{1,32}`.
    #[serde(skip)]
    pub slug: String,
    /// Its name for people.
    pub name: String,
    /// Its name on pages in Chinese; `name` when unset.
    #[serde(default)]
    pub name_zh: Option<String>,
    /// The site name the top bar and the tab titles of the product's pages
    /// (`/products/<slug>/*`) and of its purchase page show instead of the server's. Account
    /// pages keep the server's. Optional.
    #[serde(default)]
    pub site_name: Option<String>,
    /// What its devices may do: `remote` (the default) or `licence-only`.
    #[serde(default)]
    pub class: Class,
    /// The seats of an entitlement whose tier sets none: devices that may hold a licence at
    /// once. [`DEFAULT_SEATS`] by default.
    #[serde(default = "default_seats")]
    pub seats: i64,
    /// Its plugin, optional: `builtin:<name>` or a component file, relative to the
    /// configuration file's directory.
    #[serde(default)]
    pub plugin: Option<PluginRef>,
    /// The SHA-256 of the plugin file, 64 lower-case hex digits: required for a file, which
    /// must match it, and refused for a built-in plugin, which is the binary's (D27).
    #[serde(default)]
    pub plugin_sha256: Option<String>,
    /// Whether the plugin may grant its own product directly. Off by default.
    #[serde(default)]
    pub allow_grant: bool,
    /// The only hosts the plugin may send HTTPS requests to: host names, optionally with a
    /// port. None by default.
    #[serde(default)]
    pub http_hosts: Vec<String>,
    /// `[products.<slug>.keys]`: key files by name, relative to the configuration file. The
    /// server reads them; the plugin names them in its `crypto` calls and never sees them.
    #[serde(default)]
    pub keys: BTreeMap<String, PathBuf>,
    /// `[products.<slug>.settings]`: handed to the plugin as JSON, as is. No secrets: those
    /// are key files.
    #[serde(default)]
    pub settings: PluginSettings,
    /// The services of this server a running period of any tier opens, beyond those of the tier
    /// ([`crate::service_grants`]).
    #[serde(default)]
    pub services: Vec<String>,
    /// Its tiers, lowest rank first; one, [`DEFAULT_TIER`], when it declares none.
    #[serde(default, deserialize_with = "keyed")]
    pub tiers: Vec<Tier>,
    /// Its plans: by the rank of their tier, then shortest first.
    #[serde(default, deserialize_with = "keyed")]
    pub plans: Vec<Plan>,
    /// Its sale, if the account pages sell it.
    #[serde(default)]
    pub sale: Option<Sale>,
    /// `[products.<slug>.coupons.<id>]`: coupons buyers type at checkout, by ID.
    #[serde(default, deserialize_with = "keyed")]
    pub coupons: Vec<CouponConfig>,
    /// `[products.<slug>.meters.<meter>]`: the price of each meter of metered usage
    /// ([`crate::metering`]), by meter. The product meters the usage of the services it grants
    /// (`services`); no two products with meters grant the same metered service.
    #[serde(default, deserialize_with = "keyed")]
    pub meters: Vec<MeterConfig>,
    /// Whether organizations may hold it (template T6, [`crate::organizations`]): their
    /// payers buy it for them, and assign its seats to their members. Off by default. On an
    /// organization's entitlement the seats ([`Product::seats_of`], add-on seats) count members.
    #[serde(default)]
    pub organizations: bool,
    /// The devices of each member with a seat of an organization's entitlement that may hold a
    /// licence at once (1 to 50). [`DEFAULT_SEATS`] by default.
    #[serde(default = "default_seats")]
    pub member_devices: i64,
}

/// A plugin's settings: a TOML table, handed to the plugin as JSON.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct PluginSettings(pub toml::Table);

// Settings hold no NaN that would make them unequal to themselves in practice; products are
// compared whole when the configuration is checked for changes.
impl Eq for PluginSettings {}

impl PluginSettings {
    /// The settings as the plugin gets them.
    pub fn json(&self) -> serde_json::Value {
        plugin_config::settings_json(&self.0)
    }
}

fn default_seats() -> i64 {
    DEFAULT_SEATS
}

impl Product {
    /// Its name for people, in Chinese if `chinese`.
    pub fn name(&self, chinese: bool) -> &str {
        match &self.name_zh {
            Some(name) if chinese => name,
            _ => &self.name,
        }
    }

    /// Whether its devices hold licences only.
    pub fn is_licence_only(&self) -> bool {
        self.class == Class::LicenceOnly
    }

    /// The tier `id`.
    pub fn tier(&self, id: &str) -> Option<&Tier> {
        self.tiers.iter().find(|tier| tier.id == id)
    }

    /// The plan `id`.
    pub fn plan(&self, id: &str) -> Option<&Plan> {
        self.plans.iter().find(|plan| plan.id == id)
    }

    /// The seats of an entitlement of tier `tier`: the tier's, else the product's.
    pub fn seats_of(&self, tier: &str) -> i64 {
        self.tier(tier)
            .and_then(|tier| tier.seats)
            .unwrap_or(self.seats)
    }

    /// The price of meter `meter`, if the product meters it.
    pub fn meter(&self, meter: Meter) -> Option<&MeterConfig> {
        self.meters
            .iter()
            .find(|config| config.id == meter.as_str())
    }

    /// Whether its own `services` (beyond its tiers') name `service`: what its metered usage
    /// grants ([`crate::metering`]). The relay brings direct connections.
    pub fn grants_service(&self, service: Service) -> bool {
        self.services.iter().any(|name| {
            name.parse::<Service>().is_ok_and(|named| {
                named == service || (named == Service::Relay && service == Service::Direct)
            })
        })
    }

    /// Its plans that top up credits, in its order.
    pub fn credits_plans(&self) -> impl Iterator<Item = &Plan> {
        self.plans.iter().filter(|plan| plan.credits)
    }

    /// The features licence tokens of tier `tier` carry: none for a tier it does not have.
    pub fn features_of(&self, tier: &str) -> &[String] {
        self.tier(tier).map_or(&[], |tier| tier.features.as_slice())
    }

    /// Fills in what the keys of its tables say, adds the default tier to a product without
    /// tiers, and orders its tiers and plans.
    fn settle(&mut self, slug: String) {
        self.slug = slug;
        if self.tiers.is_empty() {
            self.tiers.push(Tier::default_tier());
        }
        self.tiers
            .sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| a.id.cmp(&b.id)));
        let rank = |plan: &Plan| {
            self.tiers
                .iter()
                .position(|tier| tier.id == plan.tier)
                .unwrap_or(usize::MAX)
        };
        let mut plans = std::mem::take(&mut self.plans);
        plans.sort_by(|a, b| {
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.length().approx_secs().cmp(&b.length().approx_secs()))
                .then_with(|| a.id.cmp(&b.id))
        });
        self.plans = plans;
    }
}

/// The tables of a map, keyed by ID, as a list with the IDs filled in.
fn keyed<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Keyed,
{
    let map = BTreeMap::<String, T>::deserialize(deserializer)?;
    Ok(map
        .into_iter()
        .map(|(id, mut item)| {
            item.set_id(id);
            item
        })
        .collect())
}

/// A table whose key is its ID.
pub(crate) trait Keyed {
    fn set_id(&mut self, id: String);
}

impl Keyed for Tier {
    fn set_id(&mut self, id: String) {
        self.id = id;
    }
}

impl Keyed for Plan {
    fn set_id(&mut self, id: String) {
        self.id = id;
    }
}

impl Keyed for MeterConfig {
    fn set_id(&mut self, id: String) {
        self.id = id;
    }
}

/// The products of the configuration (`[products.*]`), by slug, and the hooks of their
/// plugins ([`crate::hooks`]), which the server installs once it loaded them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "BTreeMap<String, Product>")]
pub struct Products {
    list: Vec<Product>,
    hooks: HookSlot,
}

impl From<BTreeMap<String, Product>> for Products {
    fn from(map: BTreeMap<String, Product>) -> Self {
        Self {
            list: map
                .into_iter()
                .map(|(slug, mut product)| {
                    product.settle(slug);
                    product
                })
                .collect(),
            hooks: HookSlot::default(),
        }
    }
}

impl Products {
    /// The products of `[products.*]` tables in `toml`, checked: for tests and tools. Every
    /// problem is in the error.
    pub fn from_toml(toml: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Root {
            #[serde(default)]
            products: Products,
        }
        let root: Root = toml::from_str(toml).map_err(|err| err.to_string())?;
        let mut problems = Vec::new();
        root.products
            .validate(true, &mut |_, message| problems.push(message));
        if problems.is_empty() {
            Ok(root.products)
        } else {
            Err(problems.join("; "))
        }
    }

    /// The hooks of the products' plugins: [`crate::hooks::NoHooks`] until the server installs
    /// its own.
    pub fn hooks(&self) -> &dyn Hooks {
        &*self.hooks.0
    }

    /// Installs the hooks of the products' plugins (the server does, before it shares the
    /// registry).
    pub fn set_hooks(&mut self, hooks: Arc<dyn Hooks>) {
        self.hooks = HookSlot(hooks);
    }

    /// Every product, by slug.
    pub fn iter(&self) -> impl Iterator<Item = &Product> {
        self.list.iter()
    }

    /// Whether the configuration declares no product.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The product of `slug`, if the configuration declares it.
    pub fn find(&self, slug: &str) -> Option<&Product> {
        self.list.iter().find(|product| product.slug == slug)
    }

    /// The class of the product `slug`: [`Class::Remote`] for a product the configuration does
    /// not declare.
    pub fn class(&self, slug: &str) -> Class {
        self.find(slug)
            .map_or(Class::Remote, |product| product.class)
    }

    /// Whether devices of the product `slug` use the connect protocol.
    pub fn is_remote(&self, slug: &str) -> bool {
        self.class(slug) == Class::Remote
    }

    /// The name of the product `slug` for people, in Chinese if `chinese`; the slug itself for
    /// a product the configuration does not declare.
    pub fn name(&self, slug: &str, chinese: bool) -> String {
        self.find(slug).map_or_else(
            || slug.to_owned(),
            |product| product.name(chinese).to_owned(),
        )
    }

    /// The products whose meters price metered usage ([`crate::metering`]), by slug.
    pub fn metered(&self) -> impl Iterator<Item = &Product> {
        self.list
            .iter()
            .filter(|product| !product.meters.is_empty())
    }

    /// The product with meters that meters the usage of `service`: the one whose `services`
    /// include it ([`Products::validate`] refuses two). Direct connections are not metered.
    pub fn metering(&self, service: Service) -> Option<&Product> {
        if service == Service::Direct {
            return None;
        }
        self.metered()
            .find(|product| product.grants_service(service))
    }

    /// The product that meters storage (`storage_gb_days`): an account's storage is one amount,
    /// so one product at most meters it.
    pub fn metering_storage(&self) -> Option<&Product> {
        self.metered()
            .find(|product| product.meter(Meter::StorageGbDays).is_some())
    }

    /// The licence-only products, by slug.
    pub fn licence_only(&self) -> impl Iterator<Item = &Product> {
        self.list.iter().filter(|product| product.is_licence_only())
    }

    /// The licence-only product `slug`.
    pub fn licence_only_product(&self, slug: &str) -> Option<&Product> {
        self.find(slug).filter(|product| product.is_licence_only())
    }

    /// The product `slug` and its plan `plan`, if both exist.
    pub fn plan(&self, slug: &str, plan: &str) -> Option<(&Product, &Plan)> {
        let product = self.find(slug)?;
        Some((product, product.plan(plan)?))
    }

    /// The seats of a new entitlement to the product `slug` without a tier yet (what the pages
    /// show before a grant): the product's, or [`DEFAULT_SEATS`].
    pub fn default_seats(&self, slug: &str) -> i64 {
        self.find(slug)
            .map_or(DEFAULT_SEATS, |product| product.seats)
    }

    /// Resolves relative plugin files against `base_dir`, the configuration file's directory.
    pub(crate) fn resolve_relative_paths(&mut self, base_dir: &std::path::Path) {
        for product in &mut self.list {
            if let Some(plugin) = product.plugin.as_mut() {
                plugin.resolve(base_dir);
            }
            for path in product.keys.values_mut() {
                if !path.as_os_str().is_empty() && path.is_relative() {
                    *path = base_dir.join(&*path);
                }
            }
        }
    }

    /// Checks every product. `licences` says whether the server issues licences (`[licence]`),
    /// which a sale needs. Every problem goes to `reject` with the key `products`, its message
    /// naming the table.
    pub fn validate(&self, licences: bool, reject: &mut impl FnMut(&'static str, String)) {
        for product in &self.list {
            validate_product(product, licences, &mut |message| {
                reject("products", message);
            });
        }
        // Usage is charged once: each metered service is metered by one product, and the
        // storage of an account, one amount over the file services, by one product.
        for service in [Service::Files, Service::Webdav, Service::S3, Service::Relay] {
            let granting: Vec<&str> = self
                .metered()
                .filter(|product| product.grants_service(service))
                .map(|product| product.slug.as_str())
                .collect();
            if granting.len() > 1 {
                reject(
                    "products",
                    format!(
                        "meters: {} have meters and grant the service {service}; the usage of a \
                         service is metered by one product, so only one of them may grant it",
                        granting.join(", ")
                    ),
                );
            }
        }
        let storage: Vec<&str> = self
            .metered()
            .filter(|product| product.meter(Meter::StorageGbDays).is_some())
            .map(|product| product.slug.as_str())
            .collect();
        if storage.len() > 1 {
            reject(
                "products",
                format!(
                    "meters: {} meter storage_gb_days; an account's storage is one amount over \
                     the file services, so only one product may meter it",
                    storage.join(", ")
                ),
            );
        }
    }

    /// Settings that are valid but probably not what the operator wants.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings: Vec<String> = self
            .licence_only()
            .filter(|product| product.plans.is_empty())
            .map(|product| {
                format!(
                    "[products.{}] is licence-only and has no plans: nothing can grant it",
                    product.slug
                )
            })
            .collect();
        for product in &self.list {
            for plan in product
                .plans
                .iter()
                .filter(|plan| plan.trial_mandate && plan.converts_to.is_none())
            {
                warnings.push(format!(
                    "[products.{}.plans.{}]: a trial that needs a signed auto-renewal is not \
                     offered without converts_to, the plan it renews as",
                    product.slug, plan.id
                ));
            }
            if let Some(sale) = &product.sale {
                warnings.extend(crate::sales::warnings(product, sale));
            }
        }
        warnings
    }
}

/// Whether `id` is a valid ID of a product, tier or plan: `[a-z0-9-]{1,32}`.
pub fn is_id(id: &str) -> bool {
    gono_protocol::connect::name::is_slug(id)
}

/// Whether `feature` is a valid feature name: `[a-z0-9][a-z0-9._-]{0,63}`.
pub fn is_feature(feature: &str) -> bool {
    let bytes = feature.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// A name for people: not empty, at most [`MAX_NAME_CHARS`] characters, no control characters.
fn check_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(format!(
            "must be 1 to {MAX_NAME_CHARS} characters without control characters, got {name:?}"
        ));
    }
    Ok(())
}

fn check_services(services: &[String], fail: &mut impl FnMut(String), table: &str) {
    for service in services {
        if service.parse::<Service>().is_err() {
            fail(format!(
                "{table}: services: {service:?} is not a service (files, webdav, s3, direct, \
                 relay)"
            ));
        }
    }
}

fn validate_product(product: &Product, licences: bool, fail: &mut impl FnMut(String)) {
    let slug = &product.slug;
    let table = format!("[products.{slug}]");
    if !is_id(slug) {
        fail(format!(
            "{table}: the slug must be 1 to 32 lower-case letters, digits and '-'"
        ));
    }
    for (key, name) in [
        ("name", Some(&product.name)),
        ("name_zh", product.name_zh.as_ref()),
        ("site_name", product.site_name.as_ref()),
    ] {
        if let Some(Err(message)) = name.map(|name| check_name(name)) {
            fail(format!("{table}: {key} {message}"));
        }
    }
    if !(1..=MAX_SEATS).contains(&product.seats) {
        fail(format!("{table}: seats must be 1 to {MAX_SEATS}"));
    }
    if !(1..=MAX_SEATS).contains(&product.member_devices) {
        fail(format!("{table}: member_devices must be 1 to {MAX_SEATS}"));
    }
    match (&product.plugin, &product.plugin_sha256) {
        (None, Some(_)) => fail(format!("{table}: plugin_sha256 without a plugin")),
        (Some(PluginRef::Builtin(name)), _) if !plugin_config::is_id(name) => fail(format!(
            "{table}: plugin builtin:{name} must name a built-in plugin, [a-z0-9-]{{1,32}}"
        )),
        (Some(PluginRef::Builtin(_)), Some(_)) => fail(format!(
            "{table}: plugin_sha256 is for plugin files; a built-in plugin is the binary's"
        )),
        (Some(PluginRef::File(_)), None) => fail(format!(
            "{table}: plugin_sha256 is required for a plugin file (`gono-cloud plugin check \
             <file>` prints it)"
        )),
        _ => {}
    }
    if let Some(sha256) = &product.plugin_sha256
        && !plugin_config::is_sha256(sha256)
    {
        fail(format!(
            "{table}: plugin_sha256 must be 64 lower-case hex digits"
        ));
    }
    if product.plugin.is_none() {
        for (key, set) in [
            ("allow_grant", product.allow_grant),
            ("http_hosts", !product.http_hosts.is_empty()),
            ("keys", !product.keys.is_empty()),
            ("settings", !product.settings.0.is_empty()),
        ] {
            if set {
                fail(format!("{table}: {key} is for a product with a plugin"));
            }
        }
    }
    for host in &product.http_hosts {
        if !plugin_config::is_http_host(host) {
            fail(format!(
                "{table}: http_hosts: {host:?} is not a lower-case host name with an optional \
                 port (no scheme, path or wildcard)"
            ));
        }
    }
    for (name, path) in &product.keys {
        if !plugin_config::is_id(name) {
            fail(format!(
                "{table}: keys: {name:?} is not a key name (1 to 32 lower-case letters, digits \
                 and `-`)"
            ));
        }
        if path.as_os_str().is_empty() {
            fail(format!("{table}: keys: the file of {name:?} is empty"));
        }
    }
    check_services(&product.services, fail, &table);

    for (index, tier) in product.tiers.iter().enumerate() {
        let table = format!("[products.{slug}.tiers.{}]", tier.id);
        if !is_id(&tier.id) {
            fail(format!(
                "{table}: a tier ID is 1 to 32 lower-case letters, digits and '-'"
            ));
        }
        if product.tiers[..index]
            .iter()
            .any(|other| other.rank == tier.rank)
        {
            fail(format!(
                "{table}: another tier has rank {}; ranks order the tiers",
                tier.rank
            ));
        }
        if tier
            .seats
            .is_some_and(|seats| !(1..=MAX_SEATS).contains(&seats))
        {
            fail(format!("{table}: seats must be 1 to {MAX_SEATS}"));
        }
        check_services(&tier.services, fail, &table);
        if tier.features.len() > MAX_FEATURES {
            fail(format!(
                "{table}: at most {MAX_FEATURES} features, which licence tokens carry"
            ));
        }
        for (index, feature) in tier.features.iter().enumerate() {
            if tier.features[..index].contains(feature) {
                fail(format!("{table}: feature {feature:?} is listed twice"));
            }
            if !is_feature(feature) {
                fail(format!(
                    "{table}: feature {feature:?} must be 1 to 64 of a-z, 0-9, '.', '_' and \
                     '-', starting with a letter or digit"
                ));
            }
        }
    }

    for plan in &product.plans {
        let table = format!("[products.{slug}.plans.{}]", plan.id);
        if !is_id(&plan.id) {
            fail(format!(
                "{table}: a plan ID is 1 to 32 lower-case letters, digits and '-'"
            ));
        }
        if plan.credits {
            if plan.months.is_some()
                || plan.days.is_some()
                || plan.trial
                || plan.is_perpetual()
                || plan.updates_months.is_some()
            {
                fail(format!(
                    "{table}: a credits plan gives credits, not months, days, updates or a trial"
                ));
            }
            if product.meters.is_empty() {
                fail(format!(
                    "{table}: credits pay for metered usage; the product has no meters"
                ));
            }
        }
        match (plan.kind, plan.months, plan.days, plan.updates_months) {
            _ if plan.credits => {}
            (PlanKind::Period, _, _, Some(_)) => {
                fail(format!(
                    "{table}: updates_months is for kind = \"perpetual\"; a period plan gives \
                     months or days"
                ));
            }
            (PlanKind::Period, Some(_), Some(_), _) | (PlanKind::Period, None, None, _) => {
                fail(format!("{table}: give months or days, one of them"));
            }
            (PlanKind::Period, Some(months), None, _)
                if !(1..=MAX_PLAN_MONTHS).contains(&months) =>
            {
                fail(format!("{table}: months must be 1 to {MAX_PLAN_MONTHS}"));
            }
            (PlanKind::Period, None, Some(days), _) if !(1..=MAX_PLAN_DAYS).contains(&days) => {
                fail(format!("{table}: days must be 1 to {MAX_PLAN_DAYS}"));
            }
            (PlanKind::Perpetual, months, days, _) if months.is_some() || days.is_some() => {
                fail(format!(
                    "{table}: a perpetual plan gives updates_months, not months or days"
                ));
            }
            (PlanKind::Perpetual, _, _, None) => {
                fail(format!(
                    "{table}: a perpetual plan needs updates_months, the months of updates its \
                     licence includes"
                ));
            }
            (PlanKind::Perpetual, _, _, Some(months))
                if !(1..=MAX_PLAN_MONTHS).contains(&months) =>
            {
                fail(format!(
                    "{table}: updates_months must be 1 to {MAX_PLAN_MONTHS}"
                ));
            }
            _ => {}
        }
        if plan.is_perpetual() && plan.trial {
            fail(format!("{table}: a perpetual plan cannot be a free trial"));
        }
        // A credits plan grants no time of a tier: it may leave its tier unset.
        let tierless_credits = plan.credits && plan.tier == DEFAULT_TIER;
        if product.tier(&plan.tier).is_none() && !tierless_credits {
            let tiers: Vec<&str> = product.tiers.iter().map(|tier| tier.id.as_str()).collect();
            fail(format!(
                "{table}: tier must be one of the product's tiers ({}), got {:?}",
                tiers.join(", "),
                plan.tier
            ));
        }
        for (key, name) in [("name", &plan.name), ("name_zh", &plan.name_zh)] {
            if let Some(Err(message)) = name.as_ref().map(|name| check_name(name)) {
                fail(format!("{table}: {key} {message}"));
            }
        }
        if plan.trial_mandate && !plan.trial {
            fail(format!("{table}: trial_mandate needs trial = true"));
        }
        if let Some(target) = &plan.converts_to {
            if !plan.trial {
                fail(format!("{table}: converts_to needs trial = true"));
            }
            match product.plan(target) {
                None => fail(format!(
                    "{table}: converts_to names no plan of the product: {target:?}"
                )),
                Some(target) if target.trial || target.credits => {
                    fail(format!(
                        "{table}: converts_to must name a plan that is no trial"
                    ));
                }
                Some(target) if target.is_perpetual() => {
                    fail(format!(
                        "{table}: converts_to must name a period plan, not a perpetual one"
                    ));
                }
                Some(_) => {}
            }
        }
    }

    if let Some(sale) = &product.sale {
        crate::sales::validate_sale(product, sale, licences, fail);
    } else if !product.coupons.is_empty() {
        fail(format!("{table}: coupons need a sale"));
    }
    crate::coupons::validate(product, fail);
    crate::metering::validate(product, fail);
}

/// A size written `"200 GB"`, in bytes: a whole number and a unit, `B`, `kB`, `MB`, `GB`, `TB`
/// (powers of 1000) or `KiB`, `MiB`, `GiB`, `TiB` (powers of 1024).
pub(crate) fn size<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    text.map(|text| parse_size(&text).map_err(D::Error::custom))
        .transpose()
}

/// The bytes of a size written `"200 GB"` (see [`size`]).
pub fn parse_size(text: &str) -> Result<u64, String> {
    let wrong = || format!("must be a size like \"200 GB\" or \"50 GiB\", got {text:?}");
    let trimmed = text.trim();
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(wrong)?;
    let (number, unit) = trimmed.split_at(split);
    let number: u64 = number.parse().map_err(|_| wrong())?;
    let factor: u64 = match unit.trim() {
        "B" => 1,
        "kB" | "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        _ => return Err(wrong()),
    };
    number
        .checked_mul(factor)
        .filter(|bytes| *bytes > 0)
        .ok_or_else(wrong)
}

/// `bytes` written as [`parse_size`] reads it back: in the largest unit that divides it.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [(&str, u64); 8] = [
        ("TiB", 1 << 40),
        ("TB", 1_000_000_000_000),
        ("GiB", 1 << 30),
        ("GB", 1_000_000_000),
        ("MiB", 1 << 20),
        ("MB", 1_000_000),
        ("KiB", 1 << 10),
        ("kB", 1_000),
    ];
    UNITS
        .iter()
        .find(|(_, factor)| bytes >= *factor && bytes.is_multiple_of(*factor))
        .map_or_else(
            || format!("{bytes} B"),
            |(unit, factor)| format!("{} {unit}", bytes / factor),
        )
}

/// The registry of the tests of this repository's crates: a licence-only product
/// `example-app` with three plans of the default tier, and a remote product `example-remote`.
#[cfg(any(test, feature = "testing"))]
pub const TESTING: &str = r#"
[products.example-app]
name = "Example App"
name_zh = "示例应用"
site_name = "Example App Site"
class = "licence-only"

[products.example-app.plans.month]
months = 1
name = "Monthly"
name_zh = "按月"

[products.example-app.plans.quarter]
months = 3
name = "Quarterly"
name_zh = "按季"

[products.example-app.plans.year]
months = 12
name = "Yearly"
name_zh = "按年"

[products.example-remote]
name = "Example Remote"
name_zh = "示例远程"
"#;

/// The registry of [`TESTING`].
#[cfg(any(test, feature = "testing"))]
pub fn testing() -> Products {
    Products::from_toml(TESTING).expect("the test products are valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn products_have_classes_and_names() {
        let products = testing();
        assert_eq!(products.class("example-app"), Class::LicenceOnly);
        assert_eq!(products.class("example-remote"), Class::Remote);
        // Products the configuration does not declare have remote access.
        assert_eq!(products.class("something-else"), Class::Remote);
        assert_eq!(products.name("example-remote", false), "Example Remote");
        assert_eq!(products.name("example-remote", true), "示例远程");
        assert_eq!(products.name("something-else", true), "something-else");
        assert_eq!(
            products
                .licence_only()
                .map(|product| product.slug.as_str())
                .collect::<Vec<_>>(),
            ["example-app"]
        );
        let app = products.find("example-app").unwrap();
        // Without tiers, a product has the default one, and its plans are of it.
        assert_eq!(app.tiers.len(), 1);
        assert_eq!(app.tiers[0].id, DEFAULT_TIER);
        assert_eq!(
            app.plans
                .iter()
                .map(|plan| plan.id.as_str())
                .collect::<Vec<_>>(),
            ["month", "quarter", "year"]
        );
        assert_eq!(app.plan("year").unwrap().length(), Length::Months(12));
        assert_eq!(app.seats_of(DEFAULT_TIER), DEFAULT_SEATS);
        assert!(app.features_of(DEFAULT_TIER).is_empty());
        assert_eq!(app.site_name.as_deref(), Some("Example App Site"));
        assert!(products.plan("example-app", "week").is_none());
        assert!(products.plan("unknown", "month").is_none());
    }

    #[test]
    fn tiers_order_plans_and_set_seats_and_features() {
        let products = Products::from_toml(
            r#"
            [products.tiered]
            name = "Tiered"
            class = "licence-only"
            seats = 2
            [products.tiered.tiers.pro]
            rank = 2
            seats = 5
            quota = "200 GB"
            services = ["relay"]
            features = ["rich-clipboard", "files"]
            [products.tiered.tiers.basic]
            rank = 1
            [products.tiered.plans.pro-month]
            tier = "pro"
            months = 1
            [products.tiered.plans.basic-year]
            tier = "basic"
            months = 12
            [products.tiered.plans.basic-week]
            tier = "basic"
            days = 7
            [products.tiered.plans.pro-trial]
            tier = "pro"
            days = 14
            trial = true
            trial_mandate = true
            converts_to = "pro-month"
            "#,
        )
        .unwrap();
        let product = products.find("tiered").unwrap();
        assert_eq!(
            product
                .tiers
                .iter()
                .map(|tier| tier.id.as_str())
                .collect::<Vec<_>>(),
            ["basic", "pro"]
        );
        assert_eq!(
            product
                .plans
                .iter()
                .map(|plan| plan.id.as_str())
                .collect::<Vec<_>>(),
            ["basic-week", "basic-year", "pro-trial", "pro-month"]
        );
        assert_eq!(product.seats_of("basic"), 2);
        assert_eq!(product.seats_of("pro"), 5);
        assert_eq!(product.features_of("pro"), ["rich-clipboard", "files"]);
        assert_eq!(product.tier("pro").unwrap().quota, Some(200_000_000_000));
        let trial = product.plan("pro-trial").unwrap();
        assert_eq!(trial.length(), Length::Days(14));
        assert!(trial.trial && trial.trial_mandate);
        assert_eq!(trial.converts_to.as_deref(), Some("pro-month"));
        // A day plan adds whole days; a month plan calendar months.
        assert_eq!(Length::Days(7).end(1_000), 1_000 + 7 * 86_400);
        assert_eq!(
            Length::Months(1).end(entitlements::days_from_civil(2026, 1, 31) * 86_400),
            entitlements::days_from_civil(2026, 2, 28) * 86_400
        );
    }

    #[test]
    fn plugins_are_built_in_or_pinned_files() {
        let products = Products::from_toml(
            "[products.a]\nname = \"A\"\nplugin = \"builtin:example\"\n\
             [products.b]\nname = \"B\"\nplugin = \"plugins/b.wasm\"\n\
             plugin_sha256 = \"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n",
        )
        .unwrap();
        assert_eq!(
            products.find("a").unwrap().plugin,
            Some(PluginRef::Builtin("example".to_owned()))
        );
        assert_eq!(
            products
                .find("b")
                .unwrap()
                .plugin
                .as_ref()
                .unwrap()
                .to_string(),
            "plugins/b.wasm"
        );
        let refused = |toml: &str, expected: &str| {
            let err = Products::from_toml(toml).unwrap_err();
            assert!(err.contains(expected), "{err}");
        };
        refused(
            "[products.b]\nname = \"B\"\nplugin = \"plugins/b.wasm\"\n",
            "plugin_sha256 is required for a plugin file (`gono-cloud plugin check <file>` \
             prints it)",
        );
        refused(
            "[products.b]\nname = \"B\"\nplugin_sha256 = \"00\"\n",
            "plugin_sha256 without a plugin",
        );
        refused(
            "[products.b]\nname = \"B\"\nplugin = \"b.wasm\"\nplugin_sha256 = \"ABC\"\n",
            "64 lower-case hex digits",
        );
        refused(
            "[products.b]\nname = \"B\"\nplugin = \"builtin:Wechat\"\n",
            "must name a built-in plugin",
        );
        refused(
            "[products.b]\nname = \"B\"\nplugin = \"builtin:example\"\n\
             plugin_sha256 = \"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n",
            "a built-in plugin is the binary's",
        );
    }

    #[test]
    fn plugins_get_hosts_keys_and_settings() {
        let mut products = Products::from_toml(
            "[products.a]\nname = \"A\"\nplugin = \"builtin:example\"\nallow_grant = true\n\
             http_hosts = [\"api.example.com\", \"localhost:8443\"]\n\
             [products.a.keys]\nsigning = \"keys/a.pem\"\nabsolute = \"/etc/keys/a.pem\"\n\
             [products.a.settings]\nshop = \"A\"\nlimit = 3\n",
        )
        .unwrap();
        products.resolve_relative_paths(std::path::Path::new("/etc/gono-cloud"));
        let product = products.find("a").unwrap();
        assert!(product.allow_grant);
        assert_eq!(product.http_hosts, ["api.example.com", "localhost:8443"]);
        assert_eq!(
            product.keys["signing"],
            PathBuf::from("/etc/gono-cloud/keys/a.pem")
        );
        assert_eq!(product.keys["absolute"], PathBuf::from("/etc/keys/a.pem"));
        assert_eq!(
            product.settings.json(),
            serde_json::json!({ "shop": "A", "limit": 3 })
        );

        let refused = |toml: &str, expected: &str| {
            let err = Products::from_toml(toml).unwrap_err();
            assert!(err.contains(expected), "{toml}: {err}");
        };
        refused(
            "[products.b]\nname = \"B\"\nallow_grant = true\n",
            "allow_grant is for a product with a plugin",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.settings]\nx = 1\n",
            "settings is for a product with a plugin",
        );
        refused(
            "[products.b]\nname = \"B\"\nplugin = \"builtin:example\"\n\
             http_hosts = [\"https://api.example.com\"]\n",
            "is not a lower-case host name",
        );
        refused(
            "[products.b]\nname = \"B\"\nplugin = \"builtin:example\"\n\
             [products.b.keys]\n\"Bad Name\" = \"k.pem\"\n",
            "is not a key name",
        );
    }

    #[test]
    fn what_the_configuration_cannot_say() {
        let refused = |toml: &str, expected: &str| {
            let err = Products::from_toml(toml).unwrap_err();
            assert!(err.contains(expected), "{toml}: {err}");
        };
        refused("[products.Bad]\nname = \"B\"\n", "the slug must be");
        refused("[products.b]\nname = \"\"\n", "name must be");
        refused("[products.b]\nname = \"B\"\nseats = 0\n", "seats must be");
        refused(
            "[products.b]\nname = \"B\"\nservices = [\"teleport\"]\n",
            "is not a service",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.plans.month]\nmonths = 1\ndays = 3\n",
            "give months or days",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.plans.month]\n",
            "give months or days",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.plans.month]\nmonths = 121\n",
            "months must be",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.plans.long]\ndays = 0\n",
            "days must be",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.tiers.pro]\nrank = 1\n\
             [products.b.plans.month]\nmonths = 1\n",
            "tier must be one of the product's tiers (pro)",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.tiers.pro]\nrank = 1\n\
             [products.b.meters.requests]\nunit = \"1000\"\nprices.CNY = \"0.10\"\n\
             [products.b.plans.top-up]\ncredits = true\ntier = \"gold\"\n",
            "tier must be one of the product's tiers (pro)",
        );
        // A credits plan grants no time of a tier, so it may name none.
        if let Err(err) = Products::from_toml(
            "[products.b]\nname = \"B\"\nclass = \"licence-only\"\nservices = [\"files\"]\n\
             [products.b.tiers.pro]\nrank = 1\n\
             [products.b.meters.requests]\nunit = \"1000\"\nprices.CNY = \"0.10\"\n\
             [products.b.plans.top-up]\ncredits = true\n\
             [products.b.sale.prices.CNY]\ntop-up = \"50\"\n",
        ) {
            panic!("{err}");
        }
        refused(
            "[products.b]\nname = \"B\"\n[products.b.tiers.one]\n[products.b.tiers.two]\n",
            "another tier has rank 0",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.tiers.pro]\nfeatures = [\"Big\"]\n",
            "feature \"Big\"",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.tiers.pro]\nquota = \"lots\"\n",
            "must be a size",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.plans.t]\ndays = 7\ntrial_mandate = true\n",
            "trial_mandate needs trial",
        );
        refused(
            "[products.b]\nname = \"B\"\n[products.b.plans.t]\ndays = 7\ntrial = true\n\
             converts_to = \"nothing\"\n",
            "converts_to names no plan",
        );
        refused("[products.b]\nname = \"B\"\nprice = 1\n", "unknown field");
    }

    #[test]
    fn sizes_have_units() {
        assert_eq!(parse_size("200 GB"), Ok(200_000_000_000));
        assert_eq!(parse_size("50GiB"), Ok(50 << 30));
        assert_eq!(parse_size("1 TB"), Ok(1_000_000_000_000));
        assert_eq!(parse_size("512 MiB"), Ok(512 << 20));
        for wrong in [
            "",
            "GB",
            "1.5 GB",
            "0 GB",
            "10 gb",
            "-1 GB",
            "99999999999 TiB",
        ] {
            assert!(parse_size(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn licence_only_products_without_plans_are_warned_of() {
        let products =
            Products::from_toml("[products.a]\nname = \"A\"\nclass = \"licence-only\"\n").unwrap();
        assert_eq!(products.warnings().len(), 1);
        assert!(testing().warnings().is_empty());
    }
}
