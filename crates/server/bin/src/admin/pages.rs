//! Templates of the admin UI (`crates/server/bin/templates/admin/`) and the values they show.
//!
//! Everything a template prints is prepared here as text, so the templates only lay values
//! out; askama escapes every value. Element ids are fixed per page (see the uniqueness test).

use askama::Template;
use gono_server_core::{app_passwords::Scope, db};

use crate::{
    commands::output::format_time,
    i18n::{Text, fill},
    web::{Chrome, page},
};

page!(
    LoginPage<'_>,
    NotAdminPage<'_>,
    MessagePage,
    OverviewPage,
    UsersPage,
    NewUserPage,
    UserPage,
    CreatedPage,
    DeletePage,
    RevokeDevicePage,
    RelayPage,
    CodesPage,
    OrdersPage,
    OrderPage,
    CouponsPage,
    PluginsPage,
);

/// What every page of the signed-in admin UI shows around its content.
#[derive(Debug, Clone)]
pub struct Frame {
    /// The admin path, for example `/manage`.
    pub prefix: String,
    /// Highlight "Overview" in the navigation.
    pub on_overview: bool,
    /// Highlight "Users" in the navigation.
    pub on_users: bool,
    /// Show "Relay" in the navigation: the relay is enabled.
    pub relay_tab: bool,
    /// Highlight "Relay" in the navigation.
    pub on_relay: bool,
    /// Show "Codes" in the navigation: the server issues licences.
    pub codes_tab: bool,
    /// Highlight "Codes" in the navigation.
    pub on_codes: bool,
    /// Show "Sales" in the navigation: some product is on sale ([`super::sales::offered`]).
    pub sales_tab: bool,
    /// Highlight "Sales" in the navigation.
    pub on_sales: bool,
    /// Show "Plugins" in the navigation: plugins are loaded or events wait.
    pub plugins_tab: bool,
    /// Highlight "Plugins" in the navigation.
    pub on_plugins: bool,
    /// Show "Organizations" in the navigation: a product is sold to organizations, or the
    /// server meters usage.
    pub orgs_tab: bool,
    /// Highlight "Organizations" in the navigation.
    pub on_orgs: bool,
    /// CSRF token of the session, for every form.
    pub csrf: String,
    /// Server version.
    pub version: &'static str,
    /// Implemented Nextcloud protocol version.
    pub nextcloud: String,
    /// Instance id.
    pub instance_id: String,
}

/// `admin/login.html`.
#[derive(Template)]
#[template(path = "admin/login.html")]
pub struct LoginPage<'a> {
    pub chrome: Chrome,
    pub prefix: &'a str,
    pub csrf: &'a str,
    pub user: &'a str,
    pub error: Option<&'a str>,
    /// The buttons of the third-party providers, which go on to `next`.
    pub providers: Vec<crate::oauth::Button>,
    pub next: String,
}

/// `admin/not_admin.html`: signed in, but not as an admin.
#[derive(Template)]
#[template(path = "admin/not_admin.html")]
pub struct NotAdminPage<'a> {
    pub chrome: Chrome,
    pub prefix: &'a str,
    pub csrf: &'a str,
    pub username: &'a str,
}

/// `admin/message.html`.
#[derive(Template)]
#[template(path = "admin/message.html")]
pub struct MessagePage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub heading: String,
    pub lead: String,
    pub link_href: String,
    pub link_label: String,
}

/// One label and value of a facts list.
#[derive(Debug, Clone)]
pub struct Fact {
    pub label: &'static str,
    pub value: String,
    pub mono: bool,
}

/// One row of the overview's feature list.
#[derive(Debug, Clone)]
pub struct Feature {
    pub name: &'static str,
    pub detail: String,
    pub on: bool,
}

/// `admin/overview.html`.
#[derive(Template)]
#[template(path = "admin/overview.html")]
pub struct OverviewPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub host: String,
    pub uptime: String,
    pub warnings: Vec<String>,
    pub stats: gono_server_core::stats::Overview,
    pub users_note: String,
    /// "N used in the last 24 h".
    pub used_today: String,
    /// The connected users of the push tile.
    pub push_note: String,
    pub storage_number: String,
    pub storage_unit: String,
    /// Used and total bytes of the data directory's file system.
    pub disk: Option<(u64, u64)>,
    pub disk_note: String,
    /// Open push connections and connected users, when notify_push is on.
    pub push_live: Option<(usize, usize)>,
    pub server_facts: Vec<Fact>,
    pub server_address: String,
    pub webdav_url: String,
    pub websocket: Option<String>,
    pub data_dir: String,
    pub case_insensitive: Option<bool>,
    pub storage_used: String,
    pub free_of_total: String,
    pub database: String,
    pub db_size: String,
    pub features: Vec<Feature>,
}

/// `admin/relay.html`: the relay's settings, counters, connected devices, reported sessions
/// and refused tombstones. `relay` is `None` when the relay is off.
#[derive(Template)]
#[template(path = "admin/relay.html")]
pub struct RelayPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub relay: Option<RelayView>,
}

/// What the relay page shows of a running or stopped relay.
#[derive(Debug, Clone)]
pub struct RelayView {
    pub host: String,
    pub running: bool,
    pub settings: Vec<Fact>,
    pub connections: usize,
    pub connections_note: String,
    pub traffic: String,
    pub traffic_note: String,
    pub refused: u64,
    pub dropped: u64,
    pub dropped_note: String,
    pub devices: Vec<RelayDeviceRow>,
    pub sessions: Vec<SessionRow>,
    pub refusals: Vec<RefusalRow>,
}

/// A device connected to the relay.
#[derive(Debug, Clone)]
pub struct RelayDeviceRow {
    /// Its name, or "Not registered".
    pub name: String,
    pub short: String,
    /// "Example Remote · Windows", empty when not registered.
    pub what: String,
    /// The account's username, when registered.
    pub account: Option<String>,
    /// Whether its control channel is open; `None` when not registered.
    pub control: Option<bool>,
    pub connections: usize,
    pub source: &'static str,
}

/// A reported session.
#[derive(Debug, Clone)]
pub struct SessionRow {
    pub when: String,
    pub account: String,
    pub device: String,
    pub peer: String,
    pub service: String,
    pub path: String,
    pub relayed: bool,
    pub event: &'static str,
    /// "1.0 MB / 2 KB" for an ended session, empty otherwise.
    pub bytes: String,
}

/// A revoked device that tried the relay.
#[derive(Debug, Clone)]
pub struct RefusalRow {
    pub when: String,
    pub account: String,
    pub device: String,
}

/// One row of the user list.
#[derive(Debug, Clone)]
pub struct UserRow {
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub enabled: bool,
    pub app_passwords: i64,
    pub storage: String,
    pub created: String,
    /// The services it has, by name, or "None".
    pub services: String,
    /// "Self-service: WeChat", for an account its user made.
    pub self_service: Option<String>,
    /// When its grace period ends, while it is over its quota.
    pub grace: Option<String>,
}

/// `admin/users.html`.
#[derive(Template)]
#[template(path = "admin/users.html")]
pub struct UsersPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub notice: Option<String>,
    pub summary: String,
    pub users: Vec<UserRow>,
    /// Only the accounts their users made are listed.
    pub self_service_only: bool,
    /// Only the accounts in a grace period are listed.
    pub over_quota_only: bool,
}

/// `admin/new_user.html`.
#[derive(Template)]
#[template(path = "admin/new_user.html")]
pub struct NewUserPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub error: Option<String>,
    pub username: String,
    pub display_name: String,
    pub admin: bool,
}

/// A user as the detail page shows it.
#[derive(Debug, Clone)]
pub struct UserView {
    pub id: i64,
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub enabled: bool,
    pub created: String,
    pub updated: String,
    pub storage: String,
    /// "On since …" or "Off".
    pub two_factor: String,
    pub two_factor_on: bool,
    /// The email address its user bound, or "None".
    pub email: String,
    /// It has a web login password.
    pub has_password: bool,
    /// How it was made: "Admin UI", "Command line", "Self-service: Google".
    pub created_via: String,
    /// "Deleted on …, as its user asked", while it waits for its deletion.
    pub deleting: Option<String>,
    /// Its third-party identities.
    pub identities: Vec<IdentityRow>,
    /// The five services, with the switch of each.
    pub services: Vec<crate::service_view::ServiceRow>,
}

/// One third-party identity of an account.
#[derive(Debug, Clone)]
pub struct IdentityRow {
    pub id: i64,
    /// 微信, Google, GitHub.
    pub provider: &'static str,
    /// The AppID for WeChat (also of a mini program configured before), the label otherwise.
    pub label: String,
    /// "Bound …, last used …".
    pub since: String,
}

/// One mount of an app password, as text.
#[derive(Debug, Clone)]
pub struct ScopeChip {
    pub mount: String,
    pub storage: String,
    pub permission: &'static str,
}

impl ScopeChip {
    pub fn new(scope: &Scope) -> Self {
        Self {
            mount: scope.mount_path.to_string(),
            storage: scope.storage_path.to_string(),
            permission: scope.permission.as_str(),
        }
    }
}

/// One row of a user's app passwords.
#[derive(Debug, Clone)]
pub struct AppPasswordRow {
    pub id: i64,
    pub label: String,
    pub created: String,
    pub scopes: Vec<ScopeChip>,
    pub last_used: String,
    pub expiry: String,
}

/// One mount row of the new app password form, as entered.
#[derive(Debug, Clone, Default)]
pub struct MountInput {
    pub mount: String,
    pub storage: String,
    pub permission: String,
}

/// The new app password form, as entered (kept when the form is shown again with an error).
#[derive(Debug, Clone)]
pub struct AppPasswordForm {
    pub label: String,
    pub expires_in_days: String,
    pub access: String,
    pub mounts: Vec<MountInput>,
}

/// Number of mount rows of the new app password form.
pub const MOUNT_ROWS: usize = 3;

impl Default for AppPasswordForm {
    fn default() -> Self {
        Self {
            label: String::new(),
            expires_in_days: String::new(),
            access: "full".to_owned(),
            mounts: vec![MountInput::default(); MOUNT_ROWS],
        }
    }
}

/// `admin/user.html`.
#[derive(Template)]
#[template(path = "admin/user.html")]
pub struct UserPage {
    pub chrome: Chrome,
    pub frame: Frame,
    /// `<prefix>/users/<username>`.
    pub base: String,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub user: UserView,
    /// The page shows the signed-in admin's own account.
    pub is_self: bool,
    /// The label of the delete button, with the username.
    pub delete_label: String,
    pub app_passwords: Vec<AppPasswordRow>,
    pub form: AppPasswordForm,
    /// The account's devices registered for remote access; `None` when remote connectivity is
    /// off.
    pub remote: Option<Vec<RemoteDeviceRow>>,
    /// The account's S3 buckets and access keys; `None` when the S3 API is off.
    pub s3: Option<super::s3::UserS3>,
    /// The account's subscriptions to the licence-only products; `None` while the server
    /// issues no licences.
    pub products: Option<Vec<super::entitlements::ProductPanel>>,
    /// What it stores and its quota.
    pub quota: super::quota::QuotaPanel,
    /// Its metered usage, credits and bills; `None` while the server meters nothing.
    pub billing: Option<super::billing::BillingPanel>,
    /// Its auto-renewal mandates, newest first.
    pub mandates: Vec<super::mandates::MandateRow>,
}

/// One device registered for remote access.
#[derive(Debug, Clone)]
pub struct RemoteDeviceRow {
    /// Endpoint ID, 64 hex digits.
    pub hex: String,
    pub name: String,
    /// "Example Remote · Windows".
    pub what: String,
    pub short: String,
    /// "Online", "Last seen …", "Revoked …".
    pub status: String,
    pub revoked: bool,
}

/// `admin/revoke_device.html`: the second confirmation of revoking a device.
#[derive(Template)]
#[template(path = "admin/revoke_device.html")]
pub struct RevokeDevicePage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub base: String,
    pub username: String,
    pub device: RemoteDeviceRow,
    /// The devices it introduced: `(endpoint ID, name, short ID)`.
    pub introduced: Vec<(String, String, String)>,
}

/// `admin/created.html`: the one-time display of a new app password.
#[derive(Template)]
#[template(path = "admin/created.html")]
pub struct CreatedPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub username: String,
    pub label: String,
    pub token: String,
    pub scopes: Vec<ScopeChip>,
    pub expiry: String,
    pub server: String,
}

/// `admin/codes.html`: the batches of activation codes.
#[derive(Template)]
#[template(path = "admin/codes.html")]
pub struct CodesPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub notice: Option<String>,
    pub error: Option<String>,
    /// The server issues licences, so that codes are redeemed on the account page and by
    /// devices.
    pub offered: bool,
    pub batches: Vec<super::codes::BatchRow>,
    /// The code looked up, and what became of it.
    pub looked_up: Option<super::codes::LookedUp>,
}

/// `admin/plugins.html`: the plugins, the events and the periodic jobs.
#[derive(Template)]
#[template(path = "admin/plugins.html")]
pub struct PluginsPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub plugins: Vec<super::plugins::PluginRow>,
    pub pending: Vec<super::plugins::EventRow>,
    /// Pending events beyond those listed.
    pub more_pending: i64,
    pub dead: Vec<super::plugins::EventRow>,
    pub more_dead: i64,
    pub jobs: Vec<super::plugins::JobRow>,
}

/// `admin/orders.html`.
#[derive(Template)]
#[template(path = "admin/orders.html")]
pub struct OrdersPage {
    pub chrome: Chrome,
    pub frame: Frame,
    /// Some product is on sale.
    pub offered: bool,
    pub statuses: Vec<super::sales::StatusLink>,
    pub orders: Vec<super::sales::OrderRow>,
    /// The next page, while this one is full.
    pub older: Option<String>,
}

/// `admin/order.html`.
#[derive(Template)]
#[template(path = "admin/order.html")]
pub struct OrderPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub title: String,
    pub notice: Option<String>,
    pub error: Option<String>,
    /// The account's name and page, while it exists.
    pub account: Option<(String, String)>,
    pub account_deleted: bool,
    pub facts: Vec<(&'static str, String)>,
    pub refunds: Vec<super::sales::RefundRow>,
    /// The codes it bought to give, with what became of each.
    pub codes: Vec<(String, String)>,
    pub codes_disabled: bool,
    /// It is paid: the refund form is shown.
    pub refundable: bool,
    /// The refunds asked of the payment channel that it has not confirmed, or refused.
    pub channel_refunds: Vec<String>,
    /// It was paid through a payment channel: what refunding does there.
    pub through_channel: Option<String>,
    /// What the payment has left after its refunds.
    pub left: String,
    /// It bought a plan or an upgrade, which a refund may shorten.
    pub shrinkable: bool,
    /// Where the refund form posts.
    pub action: String,
}

/// `admin/coupons.html`.
#[derive(Template)]
#[template(path = "admin/coupons.html")]
pub struct CouponsPage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub configured: Vec<super::sales::ConfigCouponRow>,
    pub batches: Vec<super::sales::CouponBatchRow>,
    /// The batch whose coupons are shown.
    pub batch: Option<super::sales::BatchCodes>,
    /// The products on sale, slug and name, for the form.
    pub products: Vec<(String, String)>,
}

/// `admin/delete.html`.
#[derive(Template)]
#[template(path = "admin/delete.html")]
pub struct DeletePage {
    pub chrome: Chrome,
    pub frame: Frame,
    pub base: String,
    pub username: String,
    pub title: String,
    /// What deleting removes.
    pub effect: String,
    /// What else it ends ([`gono_server_core::deletion::review`]), and what would refuse the
    /// account's own deletion, which does not stop an admin.
    pub endings: Vec<String>,
    pub error: Option<String>,
}

/// `1.4 GB`-style sizes (binary multiples, as Nextcloud shows them).
pub fn format_bytes(bytes: u64) -> String {
    let (number, unit) = split_bytes(bytes);
    format!("{number} {unit}")
}

/// The number and unit of [`format_bytes`].
pub fn split_bytes(bytes: u64) -> (String, &'static str) {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut unit = 0;
    let mut whole = bytes;
    while whole >= 1024 && unit + 1 < UNITS.len() {
        whole /= 1024;
        unit += 1;
    }
    if unit == 0 {
        return (bytes.to_string(), UNITS[0]);
    }
    // One decimal from integer arithmetic: tenths of the unit, rounded down.
    let scale = 1u128 << (10 * unit);
    let tenths = u128::from(bytes) * 10 / scale;
    let text = if tenths >= 1000 {
        (tenths / 10).to_string()
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    };
    (text, UNITS[unit])
}

/// `YYYY-MM-DD` of UNIX seconds (UTC).
pub fn date(secs: i64) -> String {
    format_time(secs).chars().take(10).collect()
}

/// `YYYY-MM-DD HH:MM UTC` of UNIX seconds.
pub fn time(secs: i64) -> String {
    format_time(secs)
}

/// The expiry of an app password, as the list shows it.
pub fn expiry(t: &Text, expires_at: Option<i64>, now: i64) -> String {
    match expires_at {
        None => t.no_expiry.to_owned(),
        Some(at) if at <= now => fill(t.expired, &[&date(at)]),
        Some(at) => fill(t.expires, &[&date(at)]),
    }
}

/// The current time, UNIX seconds.
pub fn now() -> i64 {
    db::unix_now()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1_503_238_553), "1.3 GB");
        assert_eq!(format_bytes(5 * (1 << 40)), "5.0 TB");
        assert_eq!(split_bytes(99 * (1 << 30)), ("99.0".to_owned(), "GB"));
        assert_eq!(split_bytes(999 * (1 << 30)), ("999".to_owned(), "GB"));
        assert_eq!(split_bytes(1023 * (1 << 20) + 1), ("1023".to_owned(), "MB"));
    }

    #[test]
    fn times_in_both_languages() {
        use crate::i18n::{EN, ZH, ago, duration};
        let t = &EN;
        assert_eq!(ago(t, 1000, 990, date), "just now");
        assert_eq!(ago(t, 10_000, 10_000 - 300, date), "5 min ago");
        assert_eq!(ago(t, 100_000, 100_000 - 7200, date), "2 h ago");
        assert_eq!(ago(t, 1_000_000, 1_000_000 - 86_400, date), "1 day ago");
        assert_eq!(
            ago(t, 1_000_000, 1_000_000 - 3 * 86_400, date),
            "3 days ago"
        );
        assert_eq!(ago(t, 100_000_000, 0, date), "1970-01-01");
        assert_eq!(duration(t, 3 * 86_400 + 4 * 3600 + 59), "3 days 4 hours");
        assert_eq!(duration(t, 3600 + 120), "1 hour 2 minutes");
        assert_eq!(duration(t, 59), "0 minutes");
        assert_eq!(expiry(t, None, 0), "Does not expire");
        assert_eq!(expiry(t, Some(0), 1), "Expired 1970-01-01");
        let t = &ZH;
        assert_eq!(ago(t, 10_000, 10_000 - 300, date), "5 分钟前");
        assert_eq!(duration(t, 86_400 + 3600), "1 天 1 小时");
        assert_eq!(expiry(t, Some(0), 1), "已于 1970-01-01 过期");
    }
}
