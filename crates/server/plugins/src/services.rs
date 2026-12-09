//! What the host needs from the server to serve plugins' imports: the store, the clock, HTTP,
//! and the engine's `accounts`, `commerce` and `wechat`.
//!
//! The engine implements [`Accounts`], [`Commerce`] and [`WeChat`] (later streams); until then,
//! and in `gono-cloud plugin test`, the [`Unavailable`] stubs answer. [`DbStore`] keeps the
//! `store` import in the database, [`MemoryStore`] in memory. Failures of a service (`Err`) fail
//! the plugin's call; answers the plugin should see are the inner `Result`s.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use gono_server_core::{db::Pool, plugin_store};
use serde::{Deserialize, Serialize};

pub use crate::types::Organization;
use crate::types::{AccountId, Header, Method, Money, Timestamp};

pub use gono_server_core::plugin_store::Refused;

/// The services a host gives its plugins.
#[derive(Clone)]
pub struct Services {
    pub store: Arc<dyn KeyValue>,
    pub clock: Arc<dyn Clock>,
    pub http: Arc<dyn Transport>,
    pub accounts: Arc<dyn Accounts>,
    pub commerce: Arc<dyn Commerce>,
    pub wechat: Arc<dyn WeChat>,
}

impl Services {
    /// Services of the server: `store` in the database, the system clock, HTTPS to the
    /// internet, and stubs for `accounts`, `commerce` and `wechat` until the engine serves them.
    pub fn server(pool: Pool, http: Arc<dyn Transport>) -> Services {
        Services {
            store: Arc::new(DbStore(pool)),
            clock: Arc::new(SystemClock),
            http,
            accounts: Arc::new(Unavailable),
            commerce: Arc::new(Unavailable),
            wechat: Arc::new(Unavailable),
        }
    }

    /// Services for tests and `plugin test`: a store in memory, the given clock and HTTP, and
    /// the stubs.
    pub fn isolated(clock: Arc<dyn Clock>, http: Arc<dyn Transport>) -> Services {
        Services {
            store: Arc::new(MemoryStore::default()),
            clock,
            http,
            accounts: Arc::new(Unavailable),
            commerce: Arc::new(Unavailable),
            wechat: Arc::new(Unavailable),
        }
    }
}

/// The `store` import: keys of one owner (`plugin_store::owner`). Limits as in
/// [`plugin_store`]; `now` decides what has expired.
#[async_trait]
pub trait KeyValue: Send + Sync {
    async fn get(&self, owner: &str, key: &str, now: i64) -> anyhow::Result<Option<Vec<u8>>>;
    async fn put(
        &self,
        owner: &str,
        key: &str,
        value: &[u8],
        expires: Option<i64>,
        now: i64,
    ) -> anyhow::Result<Result<(), Refused>>;
    async fn add(
        &self,
        owner: &str,
        key: &str,
        value: &[u8],
        expires: Option<i64>,
        now: i64,
    ) -> anyhow::Result<Result<bool, Refused>>;
    async fn delete(&self, owner: &str, key: &str, now: i64) -> anyhow::Result<bool>;
    async fn list_keys(
        &self,
        owner: &str,
        prefix: &str,
        after: Option<&str>,
        limit: u32,
        now: i64,
    ) -> anyhow::Result<Vec<String>>;
}

/// The store in the database (`plugin_store`).
pub struct DbStore(pub Pool);

#[async_trait]
impl KeyValue for DbStore {
    async fn get(&self, owner: &str, key: &str, now: i64) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(plugin_store::get(&self.0, owner, key, now).await?)
    }

    async fn put(
        &self,
        owner: &str,
        key: &str,
        value: &[u8],
        expires: Option<i64>,
        now: i64,
    ) -> anyhow::Result<Result<(), Refused>> {
        Ok(plugin_store::put(&self.0, owner, key, value, expires, now).await?)
    }

    async fn add(
        &self,
        owner: &str,
        key: &str,
        value: &[u8],
        expires: Option<i64>,
        now: i64,
    ) -> anyhow::Result<Result<bool, Refused>> {
        Ok(plugin_store::add(&self.0, owner, key, value, expires, now).await?)
    }

    async fn delete(&self, owner: &str, key: &str, now: i64) -> anyhow::Result<bool> {
        Ok(plugin_store::delete(&self.0, owner, key, now).await?)
    }

    async fn list_keys(
        &self,
        owner: &str,
        prefix: &str,
        after: Option<&str>,
        limit: u32,
        now: i64,
    ) -> anyhow::Result<Vec<String>> {
        Ok(plugin_store::list_keys(&self.0, owner, prefix, after, limit, now).await?)
    }
}

/// Values and expiry by owner and key.
type Entries = BTreeMap<(String, String), (Vec<u8>, Option<i64>)>;

/// A store in memory, with the limits of [`plugin_store`].
#[derive(Default)]
pub struct MemoryStore {
    entries: Mutex<Entries>,
}

impl MemoryStore {
    fn check(key: &str, value: &[u8]) -> Result<(), Refused> {
        if !plugin_store::valid_key(key) {
            Err(Refused::InvalidKey)
        } else if value.len() > plugin_store::MAX_VALUE_BYTES {
            Err(Refused::TooLarge)
        } else {
            Ok(())
        }
    }

    fn write(
        &self,
        owner: &str,
        key: &str,
        value: &[u8],
        expires: Option<i64>,
        now: i64,
        replace: bool,
    ) -> Result<bool, Refused> {
        Self::check(key, value)?;
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, (_, expires)| expires.is_none_or(|at| at > now));
        let id = (owner.to_owned(), key.to_owned());
        if entries.contains_key(&id) {
            if !replace {
                return Ok(false);
            }
        } else {
            let count = entries.keys().filter(|(o, _)| o == owner).count();
            if count as i64 >= plugin_store::MAX_KEYS {
                return Err(Refused::Full);
            }
        }
        entries.insert(id, (value.to_vec(), expires));
        Ok(true)
    }
}

#[async_trait]
impl KeyValue for MemoryStore {
    async fn get(&self, owner: &str, key: &str, now: i64) -> anyhow::Result<Option<Vec<u8>>> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Ok(entries
            .get(&(owner.to_owned(), key.to_owned()))
            .filter(|(_, expires)| expires.is_none_or(|at| at > now))
            .map(|(value, _)| value.clone()))
    }

    async fn put(
        &self,
        owner: &str,
        key: &str,
        value: &[u8],
        expires: Option<i64>,
        now: i64,
    ) -> anyhow::Result<Result<(), Refused>> {
        Ok(self
            .write(owner, key, value, expires, now, true)
            .map(|_| ()))
    }

    async fn add(
        &self,
        owner: &str,
        key: &str,
        value: &[u8],
        expires: Option<i64>,
        now: i64,
    ) -> anyhow::Result<Result<bool, Refused>> {
        Ok(self.write(owner, key, value, expires, now, false))
    }

    async fn delete(&self, owner: &str, key: &str, now: i64) -> anyhow::Result<bool> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Ok(entries
            .remove(&(owner.to_owned(), key.to_owned()))
            .is_some_and(|(_, expires)| expires.is_none_or(|at| at > now)))
    }

    async fn list_keys(
        &self,
        owner: &str,
        prefix: &str,
        after: Option<&str>,
        limit: u32,
        now: i64,
    ) -> anyhow::Result<Vec<String>> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Ok(entries
            .iter()
            .filter(|((o, key), (_, expires))| {
                o == owner
                    && key.starts_with(prefix)
                    && after.is_none_or(|after| key.as_str() > after)
                    && expires.is_none_or(|at| at > now)
            })
            .map(|((_, key), _)| key.clone())
            .take(limit.min(plugin_store::MAX_LIST) as usize)
            .collect())
    }
}

/// The time the `clock` import (and WASI's wall clock) tells plugins.
pub trait Clock: Send + Sync {
    /// UNIX seconds and nanoseconds.
    fn now(&self) -> (i64, u32);
}

/// The system's clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> (i64, u32) {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        (since.as_secs() as i64, since.subsec_nanos())
    }
}

/// A clock that stands still, for fixtures and tests.
pub struct FixedClock(pub i64);

impl Clock for FixedClock {
    fn now(&self) -> (i64, u32) {
        (self.0, 0)
    }
}

/// A request of the `http` import, after the host's checks (HTTPS, allowed host, sizes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    #[serde(default)]
    pub headers: Vec<Header>,
    #[serde(with = "crate::types::body", default)]
    pub body: Vec<u8>,
}

/// A response for the `http` import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<Header>,
    #[serde(with = "crate::types::body", default)]
    pub body: Vec<u8>,
}

/// Why an HTTP request failed (`http.error` of the WIT).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "kebab-case")]
pub enum HttpError {
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("timed out")]
    Timeout,
    #[error("body too large")]
    TooLarge,
    #[error("failed: {0}")]
    Failed(String),
}

/// Sends the `http` import's requests: to the internet, or replayed from a fixture.
#[async_trait]
pub trait Transport: Send + Sync {
    /// Sends `request`, which may go to the hosts of `allowed` only (redirects included).
    async fn send(
        &self,
        request: HttpRequest,
        allowed: &[String],
    ) -> Result<HttpResponse, HttpError>;
}

/// A transport that refuses every request.
pub struct NoNetwork;

#[async_trait]
impl Transport for NoNetwork {
    async fn send(&self, request: HttpRequest, _: &[String]) -> Result<HttpResponse, HttpError> {
        Err(HttpError::Failed(format!(
            "no network here: {} {}",
            request.method.as_str(),
            request.url
        )))
    }
}

/// An account, as `accounts.get` tells plugins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    pub username: String,
    pub display_name: String,
    pub created: Timestamp,
    pub has_email: bool,
    pub language: String,
    /// The organization it is the holder of; `None` for a person's account.
    pub organization: Option<Organization>,
}

/// Where an account's quota comes from (`quota-source`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuotaSource {
    Admin,
    Tier { product: String, tier: String },
    Default,
    Unlimited,
}

/// Why an account's grace period runs (`grace-reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GraceReason {
    Quota,
    Service,
    Unfunded,
}

/// An account's grace period (`grace`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grace {
    pub reason: GraceReason,
    pub since: Timestamp,
    pub ends_at: Timestamp,
}

/// What an account stores and its quota, as `accounts.storage` tells plugins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Storage {
    pub files: u64,
    pub uploads: u64,
    /// `None`: unlimited.
    pub quota: Option<u64>,
    pub source: QuotaSource,
    pub read_only: bool,
    pub grace: Option<Grace>,
}

/// The `accounts` import of product plugins.
#[async_trait]
pub trait Accounts: Send + Sync {
    async fn get(&self, account: AccountId) -> anyhow::Result<Option<Account>>;

    /// What the account stores and its quota; `None` without such an account (the default:
    /// an implementation that knows no storage).
    async fn storage(&self, account: AccountId) -> anyhow::Result<Option<Storage>> {
        let _ = account;
        Ok(None)
    }
}

/// An entitlement to the plugin's product.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entitlement {
    pub plan: String,
    pub tier: String,
    pub paid_until: Timestamp,
    /// When `tier` gives way to `next_tier`; `None` when it runs until `paid_until`.
    pub tier_until: Option<Timestamp>,
    pub next_tier: Option<String>,
    pub trial: bool,
    pub seats: u32,
    pub perpetual: bool,
    pub updates_until: Option<Timestamp>,
    /// Of a perpetual licence: its own tier, whatever tier runs now.
    pub licence_tier: Option<String>,
}

/// The state of an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrderStatus {
    Pending,
    Paid,
    Refunded,
    Closed,
}

/// An order of the plugin's product.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub id: i64,
    pub number: String,
    pub plan: String,
    pub channel: String,
    pub channel_ref: Option<String>,
    pub price: Money,
    pub status: OrderStatus,
    pub created: Timestamp,
    pub updated: Timestamp,
}

/// Why `commerce` said no.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommerceError {
    NotAllowed,
    UnknownAccount,
    UnknownPlan(String),
    UnknownOrder,
    Invalid(String),
}

/// The `commerce` import of product plugins, always about the plugin's own `product`. The host
/// answers `not-allowed` to `grant`, `set_seats` and `revoke` itself unless the product has
/// `allow_grant = true` (D10), so an implementation is only asked when it is.
#[async_trait]
pub trait Commerce: Send + Sync {
    async fn entitlement(
        &self,
        product: &str,
        account: AccountId,
    ) -> anyhow::Result<Option<Entitlement>>;
    async fn orders(&self, product: &str, account: AccountId) -> anyhow::Result<Vec<Order>>;
    async fn grant(
        &self,
        product: &str,
        account: AccountId,
        plan: &str,
        reference: &str,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>>;
    async fn set_seats(
        &self,
        product: &str,
        account: AccountId,
        seats: u32,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>>;
    async fn revoke(&self, product: &str, order: i64) -> anyhow::Result<Result<(), CommerceError>>;
}

/// Why `wechat` said no.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WeChatError {
    NotAllowed,
    NoSession,
    Failed(String),
}

/// The `wechat` import of payment plugins with `wechat = true` (the host answers
/// `not-allowed` to the others itself).
#[async_trait]
pub trait WeChat: Send + Sync {
    async fn access_token(&self) -> anyhow::Result<Result<String, WeChatError>>;
    async fn sign_with_session_key(
        &self,
        account: AccountId,
        data: &[u8],
    ) -> anyhow::Result<Result<Vec<u8>, WeChatError>>;
}

/// The stub of `accounts`, `commerce` and `wechat` until the engine serves them: no accounts,
/// no entitlements or orders, and `not-allowed`.
pub struct Unavailable;

#[async_trait]
impl Accounts for Unavailable {
    async fn get(&self, _: AccountId) -> anyhow::Result<Option<Account>> {
        Ok(None)
    }
}

#[async_trait]
impl Commerce for Unavailable {
    async fn entitlement(&self, _: &str, _: AccountId) -> anyhow::Result<Option<Entitlement>> {
        Ok(None)
    }

    async fn orders(&self, _: &str, _: AccountId) -> anyhow::Result<Vec<Order>> {
        Ok(Vec::new())
    }

    async fn grant(
        &self,
        _: &str,
        _: AccountId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>> {
        Ok(Err(CommerceError::NotAllowed))
    }

    async fn set_seats(
        &self,
        _: &str,
        _: AccountId,
        _: u32,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>> {
        Ok(Err(CommerceError::NotAllowed))
    }

    async fn revoke(&self, _: &str, _: i64) -> anyhow::Result<Result<(), CommerceError>> {
        Ok(Err(CommerceError::NotAllowed))
    }
}

#[async_trait]
impl WeChat for Unavailable {
    async fn access_token(&self) -> anyhow::Result<Result<String, WeChatError>> {
        Ok(Err(WeChatError::NotAllowed))
    }

    async fn sign_with_session_key(
        &self,
        _: AccountId,
        _: &[u8],
    ) -> anyhow::Result<Result<Vec<u8>, WeChatError>> {
        Ok(Err(WeChatError::NotAllowed))
    }
}
