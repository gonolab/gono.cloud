//! The state of one call, and the imports of `wit/imports.wit` it serves.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use ring::rand::SecureRandom as _;
use tokio::io::AsyncWrite;
use wasmtime::component::ResourceTable;
use wasmtime::{StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};
use wasmtime_wasi::{HostWallClock, WasiCtx, WasiCtxView, WasiView};

use super::bindings::gono::commerce::{
    accounts, clock, commerce, context, crypto, http, log, random, store, wechat,
};
use super::crypto::{Keys, sha256};
use crate::services::{self, Clock, CommerceError, HttpRequest, Refused, Services, WeChatError};
use crate::types::{AccountId, Timestamp};
use crate::{
    DEADLINE_SECONDS, HTTP_DEADLINE_SECONDS, LOG_MESSAGE_BYTES, MEMORY_BYTES, RANDOM_BYTES, World,
};

/// How much of a call's standard output and error the host keeps (for the log, and the message
/// of a trap, where a Rust panic writes its message).
const OUTPUT_BYTES: usize = 16 * 1024;

/// What a plugin's calls share: its identity, configuration and keys.
pub(crate) struct Shared {
    pub(crate) id: String,
    pub(crate) world: World,
    pub(crate) settings: String,
    pub(crate) base_url: String,
    pub(crate) http_hosts: Vec<String>,
    pub(crate) keys: Keys,
    pub(crate) owner: String,
    pub(crate) allow_grant: bool,
    pub(crate) wechat: bool,
}

/// The deadline of a call: [`DEADLINE_SECONDS`] from its start, [`HTTP_DEADLINE_SECONDS`] once
/// it sends an HTTP request.
pub(crate) struct Deadline {
    started: Instant,
    limit_ms: AtomicU64,
}

impl Deadline {
    pub(crate) fn new() -> Deadline {
        Deadline {
            started: Instant::now(),
            limit_ms: AtomicU64::new(DEADLINE_SECONDS * 1000),
        }
    }

    pub(crate) fn extend_for_http(&self) {
        self.limit_ms
            .fetch_max(HTTP_DEADLINE_SECONDS * 1000, Ordering::Relaxed);
    }

    pub(crate) fn limit(&self) -> Duration {
        Duration::from_millis(self.limit_ms.load(Ordering::Relaxed))
    }

    pub(crate) fn expired(&self) -> bool {
        self.started.elapsed() >= self.limit()
    }

    /// Resolves `grace` after the deadline, for calls stuck in the host where epoch
    /// interruption cannot reach them.
    pub(crate) async fn watch(&self, grace: Duration) {
        loop {
            let until = self.started + self.limit() + grace;
            let now = Instant::now();
            if now >= until {
                return;
            }
            tokio::time::sleep(until - now).await;
        }
    }
}

/// Standard output and error of a call: the first [`OUTPUT_BYTES`]; the rest is dropped (so
/// writing never fails, and never panics a plugin).
#[derive(Clone, Default)]
pub(crate) struct Output(Arc<Mutex<Vec<u8>>>);

impl Output {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

impl IsTerminal for Output {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for Output {
    fn async_stream(&self) -> Box<dyn AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }
}

impl AsyncWrite for Output {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut output = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let room = OUTPUT_BYTES.saturating_sub(output.len());
        output.extend_from_slice(&buf[..buf.len().min(room)]);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// WASI's wall clock, from the host's [`Clock`].
struct WallClock(Arc<dyn Clock>);

impl HostWallClock for WallClock {
    fn resolution(&self) -> Duration {
        Duration::from_nanos(1)
    }

    fn now(&self) -> Duration {
        let (seconds, nanoseconds) = self.0.now();
        Duration::new(seconds.max(0) as u64, nanoseconds)
    }
}

/// The data of a call's store.
pub(crate) struct State {
    wasi: WasiCtx,
    table: ResourceTable,
    pub(crate) limits: StoreLimits,
    pub(crate) plugin: Arc<Shared>,
    services: Services,
    pub(crate) deadline: Arc<Deadline>,
    /// Set when the epoch callback stopped the call.
    pub(crate) timed_out: bool,
    /// Set when a service failed and the call trapped for it.
    pub(crate) host_error: Option<String>,
}

impl State {
    pub(crate) fn new(
        plugin: Arc<Shared>,
        services: Services,
        deadline: Arc<Deadline>,
        output: Output,
    ) -> State {
        // No files, sockets, environment or arguments: WASI's defaults, with the output
        // captured and the host's clock.
        let wasi = WasiCtx::builder()
            .stdout(output.clone())
            .stderr(output)
            .wall_clock(WallClock(services.clock.clone()))
            .allow_tcp(false)
            .allow_udp(false)
            .allow_ip_name_lookup(false)
            .build();
        State {
            wasi,
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new()
                .memory_size(MEMORY_BYTES)
                .trap_on_grow_failure(true)
                .build(),
            plugin,
            services,
            deadline,
            timed_out: false,
            host_error: None,
        }
    }

    /// Fails the call for a failed service.
    fn host_failed(&mut self, what: &str, error: anyhow::Error) -> wasmtime::Error {
        let message = format!("{what}: {error:#}");
        self.host_error = Some(message.clone());
        wasmtime::format_err!("{message}")
    }

    fn now(&self) -> Timestamp {
        self.services.clock.now().0
    }
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// `text` cut to at most `limit` bytes, at a character boundary.
fn cut(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl context::Host for State {
    async fn id(&mut self) -> wasmtime::Result<String> {
        Ok(self.plugin.id.clone())
    }

    async fn base_url(&mut self) -> wasmtime::Result<String> {
        Ok(self.plugin.base_url.clone())
    }

    async fn settings(&mut self) -> wasmtime::Result<String> {
        Ok(self.plugin.settings.clone())
    }
}

impl log::Host for State {
    async fn log(&mut self, level: log::Level, message: String) -> wasmtime::Result<()> {
        let plugin = &self.plugin.id;
        let world = self.plugin.world.as_str();
        let message = cut(&message, LOG_MESSAGE_BYTES);
        match level {
            log::Level::Debug => {
                tracing::debug!(target: "gono::plugin", plugin, world, "{message}");
            }
            log::Level::Info => tracing::info!(target: "gono::plugin", plugin, world, "{message}"),
            log::Level::Warn => tracing::warn!(target: "gono::plugin", plugin, world, "{message}"),
            log::Level::Error => {
                tracing::error!(target: "gono::plugin", plugin, world, "{message}");
            }
        }
        Ok(())
    }
}

impl clock::Host for State {
    async fn now(&mut self) -> wasmtime::Result<clock::Datetime> {
        let (seconds, nanoseconds) = self.services.clock.now();
        Ok(clock::Datetime {
            seconds,
            nanoseconds,
        })
    }
}

impl random::Host for State {
    async fn get_bytes(&mut self, len: u32) -> wasmtime::Result<Vec<u8>> {
        if len > RANDOM_BYTES {
            wasmtime::bail!("random.get-bytes takes at most {RANDOM_BYTES} bytes, not {len}");
        }
        let mut bytes = vec![0; len as usize];
        ring::rand::SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| wasmtime::format_err!("the system's random numbers failed"))?;
        Ok(bytes)
    }
}

/// The most headers with named secrets one request may carry.
const MAX_SECRET_HEADERS: usize = 8;

impl http::Host for State {
    async fn send(
        &mut self,
        request: http::Request,
    ) -> wasmtime::Result<Result<http::Response, http::Error>> {
        self.send_http(request, Vec::new()).await
    }

    async fn send_with_secrets(
        &mut self,
        request: http::Request,
        secrets: Vec<http::SecretHeader>,
    ) -> wasmtime::Result<Result<http::Response, http::Error>> {
        if secrets.len() > MAX_SECRET_HEADERS {
            return Ok(Err(http::Error::Forbidden(format!(
                "a request takes at most {MAX_SECRET_HEADERS} headers with secrets"
            ))));
        }
        let mut headers = Vec::with_capacity(secrets.len());
        for secret in secrets {
            let name = secret.name.to_ascii_lowercase();
            let valid_name = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));
            if !valid_name || secret.prefix.chars().any(char::is_control) {
                return Ok(Err(http::Error::Forbidden(format!(
                    "`{}` is no header name, or its prefix has control characters",
                    secret.name
                ))));
            }
            let Some(text) = self.plugin.keys.secret_text(&secret.key) else {
                return Ok(Err(http::Error::Forbidden(format!(
                    "`{}` is no secret of the plugin's keys that a header can carry",
                    secret.key
                ))));
            };
            headers.push((name, format!("{}{text}", secret.prefix)));
        }
        self.send_http(request, headers).await
    }
}

impl State {
    /// Sends a plugin's `request` with the host's `secret_headers` added after its checks.
    async fn send_http(
        &mut self,
        request: http::Request,
        secret_headers: Vec<(String, String)>,
    ) -> wasmtime::Result<Result<http::Response, http::Error>> {
        let mut request = HttpRequest {
            method: request.method,
            url: request.url,
            headers: request.headers,
            body: request.body,
        };
        // A secret's header replaces one of the plugin's of the same name.
        for (name, value) in secret_headers {
            request
                .headers
                .retain(|(given, _)| !given.eq_ignore_ascii_case(&name));
            request.headers.push((name, value));
        }
        if let Err(error) = super::http::check(&request, &self.plugin.http_hosts) {
            return Ok(Err(http_error(error)));
        }
        self.deadline.extend_for_http();
        let result = self
            .services
            .http
            .send(request, &self.plugin.http_hosts)
            .await;
        Ok(result
            .map(|response| http::Response {
                status: response.status,
                headers: response.headers,
                body: response.body,
                extra: String::new(),
            })
            .map_err(http_error))
    }
}

fn http_error(error: services::HttpError) -> http::Error {
    match error {
        services::HttpError::Forbidden(message) => http::Error::Forbidden(message),
        services::HttpError::Timeout => http::Error::Timeout,
        services::HttpError::TooLarge => http::Error::TooLarge,
        services::HttpError::Failed(message) => http::Error::Failed(message),
    }
}

impl crypto::Host for State {
    async fn sha256(&mut self, data: Vec<u8>) -> wasmtime::Result<Vec<u8>> {
        Ok(sha256(&data))
    }

    async fn hmac_sha256(
        &mut self,
        key: crypto::Secret,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, crypto::Error>> {
        Ok(self.plugin.keys.hmac_sha256(&key, &data))
    }

    async fn keyed_digest(
        &mut self,
        key: crypto::Secret,
        algorithm: crypto::KeyedDigestAlgorithm,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, crypto::Error>> {
        Ok(self.plugin.keys.keyed_digest(&key, algorithm, &data))
    }

    async fn sign(
        &mut self,
        key: String,
        algorithm: crypto::SignatureAlgorithm,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, crypto::Error>> {
        Ok(self.plugin.keys.sign(&key, algorithm, &data))
    }

    async fn verify(
        &mut self,
        key: crypto::PublicKey,
        algorithm: crypto::SignatureAlgorithm,
        data: Vec<u8>,
        signature: Vec<u8>,
    ) -> wasmtime::Result<Result<bool, crypto::Error>> {
        Ok(self.plugin.keys.verify(&key, algorithm, &data, &signature))
    }

    async fn aead_encrypt(
        &mut self,
        key: crypto::Secret,
        algorithm: crypto::AeadAlgorithm,
        nonce: Vec<u8>,
        aad: Vec<u8>,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, crypto::Error>> {
        Ok(self
            .plugin
            .keys
            .aead(&key, algorithm, &nonce, &aad, data, true))
    }

    async fn aead_decrypt(
        &mut self,
        key: crypto::Secret,
        algorithm: crypto::AeadAlgorithm,
        nonce: Vec<u8>,
        aad: Vec<u8>,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, crypto::Error>> {
        Ok(self
            .plugin
            .keys
            .aead(&key, algorithm, &nonce, &aad, data, false))
    }

    async fn verify_chain(
        &mut self,
        chain: Vec<crypto::CertificateSource>,
        roots: Vec<crypto::CertificateSource>,
        at: Timestamp,
    ) -> wasmtime::Result<Result<crypto::Certificate, crypto::Error>> {
        Ok(self.plugin.keys.verify_chain(&chain, &roots, at))
    }
}

fn store_error(refused: Refused) -> store::Error {
    match refused {
        Refused::InvalidKey => store::Error::InvalidKey,
        Refused::TooLarge => store::Error::TooLarge,
        Refused::Full => store::Error::Full,
    }
}

impl store::Host for State {
    async fn get(
        &mut self,
        key: String,
    ) -> wasmtime::Result<Result<Option<Vec<u8>>, store::Error>> {
        if !gono_server_core::plugin_store::valid_key(&key) {
            return Ok(Err(store::Error::InvalidKey));
        }
        let (store, now) = (self.services.store.clone(), self.now());
        match store.get(&self.plugin.owner, &key, now).await {
            Ok(value) => Ok(Ok(value)),
            Err(error) => Err(self.host_failed("store.get", error)),
        }
    }

    async fn put(
        &mut self,
        key: String,
        value: Vec<u8>,
        expires: Option<Timestamp>,
    ) -> wasmtime::Result<Result<(), store::Error>> {
        let (store, now) = (self.services.store.clone(), self.now());
        match store
            .put(&self.plugin.owner, &key, &value, expires, now)
            .await
        {
            Ok(result) => Ok(result.map_err(store_error)),
            Err(error) => Err(self.host_failed("store.put", error)),
        }
    }

    async fn add(
        &mut self,
        key: String,
        value: Vec<u8>,
        expires: Option<Timestamp>,
    ) -> wasmtime::Result<Result<bool, store::Error>> {
        let (store, now) = (self.services.store.clone(), self.now());
        match store
            .add(&self.plugin.owner, &key, &value, expires, now)
            .await
        {
            Ok(result) => Ok(result.map_err(store_error)),
            Err(error) => Err(self.host_failed("store.add", error)),
        }
    }

    async fn delete(&mut self, key: String) -> wasmtime::Result<Result<bool, store::Error>> {
        if !gono_server_core::plugin_store::valid_key(&key) {
            return Ok(Err(store::Error::InvalidKey));
        }
        let (store, now) = (self.services.store.clone(), self.now());
        match store.delete(&self.plugin.owner, &key, now).await {
            Ok(deleted) => Ok(Ok(deleted)),
            Err(error) => Err(self.host_failed("store.delete", error)),
        }
    }

    async fn list_keys(
        &mut self,
        prefix: String,
        after: Option<String>,
        limit: u32,
    ) -> wasmtime::Result<Result<Vec<String>, store::Error>> {
        let (store, now) = (self.services.store.clone(), self.now());
        match store
            .list_keys(&self.plugin.owner, &prefix, after.as_deref(), limit, now)
            .await
        {
            Ok(keys) => Ok(Ok(keys)),
            Err(error) => Err(self.host_failed("store.list-keys", error)),
        }
    }
}

fn storage(storage: services::Storage) -> accounts::Storage {
    accounts::Storage {
        files: storage.files,
        uploads: storage.uploads,
        quota: storage.quota,
        source: match storage.source {
            services::QuotaSource::Admin => accounts::QuotaSource::Admin,
            services::QuotaSource::Tier { product, tier } => {
                accounts::QuotaSource::Tier(accounts::QuotaTier { product, tier })
            }
            services::QuotaSource::Default => accounts::QuotaSource::Default,
            services::QuotaSource::Unlimited => accounts::QuotaSource::Unlimited,
        },
        read_only: storage.read_only,
        grace: storage.grace.map(|grace| accounts::Grace {
            reason: match grace.reason {
                services::GraceReason::Quota => accounts::GraceReason::Quota,
                services::GraceReason::Service => accounts::GraceReason::Service,
                services::GraceReason::Unfunded => accounts::GraceReason::Unfunded,
            },
            since: grace.since,
            ends_at: grace.ends_at,
        }),
        extra: String::new(),
    }
}

impl accounts::Host for State {
    async fn get(&mut self, account: AccountId) -> wasmtime::Result<Option<accounts::Account>> {
        let accounts = self.services.accounts.clone();
        match accounts.get(account).await {
            Ok(found) => Ok(found.map(|account| accounts::Account {
                id: account.id,
                username: account.username,
                display_name: account.display_name,
                created: account.created,
                has_email: account.has_email,
                language: account.language,
                organization: account.organization,
                extra: String::new(),
            })),
            Err(error) => Err(self.host_failed("accounts.get", error)),
        }
    }

    async fn get_storage(
        &mut self,
        account: AccountId,
    ) -> wasmtime::Result<Option<accounts::Storage>> {
        let accounts = self.services.accounts.clone();
        match accounts.storage(account).await {
            Ok(found) => Ok(found.map(storage)),
            Err(error) => Err(self.host_failed("accounts.get-storage", error)),
        }
    }
}

fn commerce_error(error: CommerceError) -> commerce::Error {
    match error {
        CommerceError::NotAllowed => commerce::Error::NotAllowed,
        CommerceError::UnknownAccount => commerce::Error::UnknownAccount,
        CommerceError::UnknownPlan(plan) => commerce::Error::UnknownPlan(plan),
        CommerceError::UnknownOrder => commerce::Error::UnknownOrder,
        CommerceError::Invalid(message) => commerce::Error::Invalid(message),
    }
}

impl commerce::Host for State {
    async fn get_entitlement(
        &mut self,
        account: AccountId,
    ) -> wasmtime::Result<Option<commerce::Entitlement>> {
        let commerce = self.services.commerce.clone();
        match commerce.entitlement(&self.plugin.id, account).await {
            Ok(found) => Ok(found),
            Err(error) => Err(self.host_failed("commerce.get-entitlement", error)),
        }
    }

    async fn orders(&mut self, account: AccountId) -> wasmtime::Result<Vec<commerce::Order>> {
        let commerce = self.services.commerce.clone();
        match commerce.orders(&self.plugin.id, account).await {
            Ok(orders) => Ok(orders
                .into_iter()
                .map(|order| commerce::Order {
                    id: order.id,
                    number: order.number,
                    kind: order.kind,
                    plan: order.plan,
                    quantity: order.quantity,
                    channel: order.channel,
                    channel_ref: order.channel_ref,
                    price: order.price,
                    status: match order.status {
                        services::OrderStatus::Pending => commerce::OrderStatus::Pending,
                        services::OrderStatus::Paid => commerce::OrderStatus::Paid,
                        services::OrderStatus::Refunded => commerce::OrderStatus::Refunded,
                        services::OrderStatus::Closed => commerce::OrderStatus::Closed,
                    },
                    refunded: order.refunded,
                    created: order.created,
                    updated: order.updated,
                    paid_at: order.paid_at,
                    extra: String::new(),
                })
                .collect()),
            Err(error) => Err(self.host_failed("commerce.orders", error)),
        }
    }

    async fn grant(
        &mut self,
        account: AccountId,
        plan: String,
        reference: String,
    ) -> wasmtime::Result<Result<commerce::Entitlement, commerce::Error>> {
        if !self.plugin.allow_grant {
            return Ok(Err(commerce::Error::NotAllowed));
        }
        let commerce = self.services.commerce.clone();
        match commerce
            .grant(&self.plugin.id, account, &plan, &reference)
            .await
        {
            Ok(result) => Ok(result.map_err(commerce_error)),
            Err(error) => Err(self.host_failed("commerce.grant", error)),
        }
    }

    async fn set_seats(
        &mut self,
        account: AccountId,
        seats: u32,
    ) -> wasmtime::Result<Result<commerce::Entitlement, commerce::Error>> {
        if !self.plugin.allow_grant {
            return Ok(Err(commerce::Error::NotAllowed));
        }
        let commerce = self.services.commerce.clone();
        match commerce.set_seats(&self.plugin.id, account, seats).await {
            Ok(result) => Ok(result.map_err(commerce_error)),
            Err(error) => Err(self.host_failed("commerce.set-seats", error)),
        }
    }

    async fn revoke(&mut self, order: i64) -> wasmtime::Result<Result<(), commerce::Error>> {
        if !self.plugin.allow_grant {
            return Ok(Err(commerce::Error::NotAllowed));
        }
        let commerce = self.services.commerce.clone();
        match commerce.revoke(&self.plugin.id, order).await {
            Ok(result) => Ok(result.map_err(commerce_error)),
            Err(error) => Err(self.host_failed("commerce.revoke", error)),
        }
    }
}

fn wechat_error(error: WeChatError) -> wechat::Error {
    match error {
        WeChatError::NotAllowed => wechat::Error::NotAllowed,
        WeChatError::NoSession => wechat::Error::NoSession,
        WeChatError::Failed(message) => wechat::Error::Failed(message),
    }
}

impl wechat::Host for State {
    async fn access_token(&mut self) -> wasmtime::Result<Result<String, wechat::Error>> {
        if !self.plugin.wechat {
            return Ok(Err(wechat::Error::NotAllowed));
        }
        let wechat = self.services.wechat.clone();
        match wechat.access_token().await {
            Ok(result) => Ok(result.map_err(wechat_error)),
            Err(error) => Err(self.host_failed("wechat.access-token", error)),
        }
    }

    async fn sign_with_session_key(
        &mut self,
        account: AccountId,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<Vec<u8>, wechat::Error>> {
        if !self.plugin.wechat {
            return Ok(Err(wechat::Error::NotAllowed));
        }
        let wechat = self.services.wechat.clone();
        match wechat.sign_with_session_key(account, &data).await {
            Ok(result) => Ok(result.map_err(wechat_error)),
            Err(error) => Err(self.host_failed("wechat.sign-with-session-key", error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::cut;

    #[test]
    fn messages_are_cut_at_characters() {
        assert_eq!(cut("abc", 5), "abc");
        assert_eq!(cut("示例应用", 4), "示");
        assert_eq!(cut("abcdef", 3), "abc");
    }
}
