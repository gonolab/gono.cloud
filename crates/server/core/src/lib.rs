//! Core building blocks of Gono Cloud that do not depend on any HTTP framework.
//!
//! - [`config`]: the TOML configuration file, its defaults and its validation.
//! - [`db`]: the database (SQLite or MySQL): connections, write transactions, ids, the
//!   embedded schema migrations and the helpers that keep queries portable.
//! - [`meta`]: rules shared by every query on path-keyed metadata.
//! - [`path`]: [`RelPath`], the validated and NFC-normalized form of storage paths.
//! - [`storage`]: layout of the data directory.
//! - [`settings`]: server-wide generated settings such as the instance id.
//! - [`types`]: validated domain types such as [`Username`] and [`Permission`].
//! - [`password`]: hashing of web login passwords.
//! - [`users`]: user account storage.
//! - [`app_passwords`]: device credentials and their mount scopes.
//! - [`devices`]: the directory of devices registered for remote access, its event log and
//!   its approvals.
//! - [`audit`]: the audit log of remote access and account changes, kept 180 days whether
//!   the account stays or not.
//! - [`entitlements`]: what accounts are entitled to per product, the grants, and the
//!   licences their devices hold.
//! - [`licence`]: the server's licence key and the tokens it signs.
//! - [`codes`]: activation codes, in batches, each granting a plan of a product once.
//! - [`declared`]: what the database holds that the configuration must declare, checked before
//!   the database is migrated.
//! - [`orders`]: what accounts bought, kept anonymized `[billing] retention_years` after the
//!   account is deleted; [`quotes`] prices a purchase, [`timeline`] lays out its time,
//!   [`coupons`], [`trials`] and [`refunds`] are the rest of selling, and [`deletion`] says
//!   what deleting an account ends.
//! - [`payments`]: the payment channels (`[payments.<id>]`), each a plugin;
//!   [`payment_refunds`] are the refunds asked of them.
//! - [`plugin_config`]: what the configuration says about a plugin: its component, hash, hosts,
//!   keys and settings.
//! - [`plugin_store`]: the key-value store of plugins.
//! - [`hooks`]: what product plugins decide in the commerce engine; [`events`]: the outbox of
//!   their events; [`leases`]: the leases of periodic jobs, so several instances can run them.
//! - [`two_factor`]: two-step verification of accounts.
//! - [`locks`]: persistent WebDAV locks.
//! - [`uploads`]: chunked upload sessions.
//! - [`login_flows`]: pending Login Flow v2 sign-ins.
//! - [`web_sessions`]: browser sessions of the server's HTML pages.
//! - [`direct_downloads`]: links that let media players stream a file without credentials.
//! - [`email`]: email addresses of accounts and the one-time codes that prove them.
//! - [`sign_in_codes`]: one-time codes that sign in with an email address, or sign up with it.
//! - [`identities`]: third-party identities of accounts (WeChat, Google, GitHub), the rule of
//!   the last way in, and the identities waiting to be bound.
//! - [`wechat`]: the WeChat mini program: the tickets that bind its users' identities and its
//!   sessions.
//! - [`s3`]: S3 buckets (names bound to folders) and S3 access keys.
//! - [`services`]: the services an account may use, which admins turn on and entitlements
//!   grant ([`service_grants`]).
//! - [`rescan`]: walking a user's tree on disk for `gono-cloud rescan`.
//! - [`secret`]: random tokens and their digests.
//! - [`sealing`]: secrets stored encrypted because the server must read them back.
//! - [`stats`]: counts shown on the web admin UI.
//! - [`error`]: the domain error types.

pub mod app_passwords;
pub mod audit;
pub mod bills;
pub mod codes;
pub mod config;
pub mod coupons;
pub mod credits;
pub mod db;
pub mod declared;
pub mod deletion;
pub mod devices;
pub mod direct_downloads;
pub mod email;
pub mod entitlements;
pub mod error;
pub mod events;
pub mod hooks;
pub mod identities;
pub mod leases;
pub mod licence;
pub mod locks;
pub mod login_flows;
pub mod mandates;
pub mod meta;
pub mod metering;
pub mod orders;
pub mod organizations;
pub mod password;
pub mod path;
pub mod payment_refunds;
pub mod payments;
pub mod plugin_config;
pub mod plugin_store;
pub mod products;
pub mod quota;
pub mod quotes;
pub mod receipts;
pub mod refunds;
pub mod rescan;
pub mod s3;
pub mod sales;
pub mod sealing;
pub mod secret;
pub mod service_grants;
pub mod services;
pub mod settings;
pub mod sign_in_codes;
pub mod stats;
pub mod storage;
pub mod timeline;
pub mod trials;
pub mod two_factor;
pub mod types;
pub mod uploads;
pub mod users;
pub mod web_sessions;
pub mod wechat;

pub use config::Config;
pub use error::{ConfigError, Error, Result};
pub use path::RelPath;
pub use types::{Permission, Username};

/// Product name reported to clients and used in user-facing output.
pub const PRODUCT_NAME: &str = "Gono Cloud";
