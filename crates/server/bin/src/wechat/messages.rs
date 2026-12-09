//! The mini program's subscription messages (`[wechat.templates]`,
//! `docs/wechat-miniprogram.md`, "Subscription messages"): a device added to an account, devices
//! revoked, services turned on, and the events of auto-renewal (`crate::renewals`): the
//! reminder, a charge paid or failed, a higher price to accept, the end.
//!
//! - **Queue.** The changes queue the messages themselves, in their own transactions, for the
//!   WeChat that accepted a send of the message's template, taking that send
//!   (`gono_server_core::wechat::queue_in`), also when the `gono-cloud` CLI makes them; the
//!   renewal job and the reminders queue theirs once the change is made
//!   (`gono_server_core::wechat::queue`). [`run`] reads the queue every [`TICK`] and sends what
//!   it finds, oldest first, then removes it. With several instances on one database only the
//!   one that holds the lease [`LEASE_JOB`] sends (D33), so no message goes out twice.
//! - **What a message says** ([`compose`]): the values of the message (the device's name and
//!   system, who revoked it, the services, the product, amounts, the time) in the keywords
//!   `[wechat.templates.<message>]` names, each cut to what its keyword type takes. Times are
//!   China Standard Time (UTC+8), as the mini program's users read them. Nothing else: no
//!   address, no username, no ID but the device's in the page the message opens.
//! - **Failures.** WeChat's answer that the user has no send left (43101) drops the message and
//!   the count of its template; a refusal of the message itself (a template that does not fit,
//!   an unknown page) drops the message. WeChat out of reach, busy or limiting keeps the message
//!   and pauses the queue for [`RETRY_AFTER`]. A message not sent within
//!   [`store::MESSAGE_TTL_SECS`] is dropped. Every drop is logged, never with the openid.
//! - **WeChat's API.** [`HttpMessages`] gets the mini program's access token from
//!   `cgi-bin/stable_token` (`getStableAccessToken` in its normal mode, which never ends the
//!   token another caller holds), keeps it until shortly before it ends, and sends with
//!   `cgi-bin/message/subscribe/send`; a token WeChat no longer takes is fetched again once.
//!   The AppSecret and the token never reach a log or an error. Tests use [`FakeMessages`].

use std::{fmt, future::Future, pin::Pin, sync::Arc, time::Duration};

use anyhow::Context as _;
use gono_server_core::{
    config::{MessageState, WeChatTemplate},
    db::{self, Pool},
    services::Service,
    wechat::{self as store, Message, Queued},
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio::time::Instant;
use url::Url;

use super::WeChat;
use crate::i18n::Lang;

/// WeChat's `getStableAccessToken`.
pub const TOKEN_ENDPOINT: &str = "https://api.weixin.qq.com/cgi-bin/stable_token";

/// WeChat's endpoint that sends a subscription message.
pub const SEND_ENDPOINT: &str = "https://api.weixin.qq.com/cgi-bin/message/subscribe/send";

/// How often [`run`] reads the queue.
pub const TICK: Duration = Duration::from_secs(5);

/// How long [`run`] waits after WeChat failed before it tries again.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

/// Messages read from the queue at once.
const BATCH: i64 = 20;

/// The job lease of the queue (D33): one instance sends it at a time ([`pass`]).
pub const LEASE_JOB: &str = "wechat-messages";

/// How long an instance holds the queue, claimed again every [`TICK`].
pub const LEASE_SECS: i64 = 120;

/// How long a pass starts new sends: well within [`LEASE_SECS`], so that the last one ends
/// before the lease could pass to another instance (each send gives up within 30 seconds).
const PASS_BUDGET: Duration = Duration::from_secs(60);

/// An access token is fetched again this long before WeChat says it ends.
const TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);

/// The largest answer read, in bytes; WeChat's have a few hundred.
const MAX_ANSWER_BYTES: usize = 16 * 1024;

/// China Standard Time, in which messages give times: UTC+8, without daylight saving time.
const CHINA_OFFSET_SECS: i32 = 8 * 60 * 60;

/// A message ready for WeChat's `subscribe/send`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    /// The recipient's openid. Never logged.
    pub openid: String,
    /// The template.
    pub template_id: String,
    /// The page of the mini program the message opens.
    pub page: String,
    /// Which version of the mini program it opens.
    pub state: MessageState,
    /// The keywords: `{"thing1": {"value": "..."}, ...}`.
    pub data: serde_json::Value,
}

/// Why a message was not sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// The user has no send of the template left (WeChat's 43101): the message is dropped and
    /// the count forgotten.
    NoSubscription,
    /// WeChat refuses this message: it is dropped. The text is for the log.
    Refused(String),
    /// WeChat could not be reached, is busy or limits the calls: the message waits. The text is
    /// for the log and holds no secret.
    Failed(String),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSubscription => f.write_str("the user has no send of the template left"),
            Self::Refused(why) | Self::Failed(why) => f.write_str(why),
        }
    }
}

/// What [`MessageApi::send`] returns.
pub type Sending<'a> = Pin<Box<dyn Future<Output = Result<(), SendError>> + Send + 'a>>;

/// WeChat's API of subscription messages, for one mini program.
pub trait MessageApi: Send + Sync + fmt::Debug {
    /// Sends `message`.
    fn send<'a>(&'a self, message: &'a Outgoing) -> Sending<'a>;
}

/// An access token and when to fetch the next.
struct Token {
    value: SecretString,
    renew_at: Instant,
}

/// [`MessageApi`] over HTTPS, with the mini program's AppID and AppSecret.
pub struct HttpMessages {
    http: reqwest::Client,
    token_endpoint: Url,
    send_endpoint: Url,
    app_id: String,
    secret: SecretString,
    token: tokio::sync::Mutex<Option<Token>>,
}

impl fmt::Debug for HttpMessages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpMessages")
            .field("app_id", &self.app_id)
            .finish_non_exhaustive()
    }
}

/// How an answer of `subscribe/send` ends, before a refused token is fetched again.
enum Sent {
    Done,
    /// WeChat no longer takes the token (40001, 40014, 42001).
    StaleToken,
    Error(SendError),
}

impl HttpMessages {
    /// The API of the mini program `app_id` with its AppSecret.
    pub fn new(app_id: &str, secret: SecretString) -> anyhow::Result<Self> {
        Self::with_endpoints(
            Url::parse(TOKEN_ENDPOINT).context("WeChat's token endpoint")?,
            Url::parse(SEND_ENDPOINT).context("WeChat's endpoint of subscription messages")?,
            app_id,
            secret,
        )
    }

    /// The API at other endpoints than WeChat's, for tests.
    fn with_endpoints(
        token_endpoint: Url,
        send_endpoint: Url,
        app_id: &str,
        secret: SecretString,
    ) -> anyhow::Result<Self> {
        let http = crate::http_client::client()
            .context("set up the HTTPS client of WeChat's subscription messages")?;
        Ok(Self {
            http,
            token_endpoint,
            send_endpoint,
            app_id: app_id.to_owned(),
            secret,
            token: tokio::sync::Mutex::new(None),
        })
    }

    /// POSTs `body` as JSON to `url` and returns WeChat's answer, at most
    /// [`MAX_ANSWER_BYTES`].
    async fn post(&self, url: Url, body: &serde_json::Value) -> Result<Vec<u8>, SendError> {
        let response = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|err| SendError::Failed(crate::http_client::describe("WeChat", err)))?;
        let status = response.status();
        let answer = crate::http_client::read_body("WeChat", response, MAX_ANSWER_BYTES)
            .await
            .map_err(SendError::Failed)?;
        if !status.is_success() {
            return Err(SendError::Failed(format!("WeChat answered HTTP {status}")));
        }
        Ok(answer)
    }

    /// The access token as it stands, for the `wechat` import of payment plugins
    /// ([`super::pay`]): the one kept, or a new one.
    pub(crate) async fn current_token(&self) -> Result<SecretString, SendError> {
        self.access_token(false).await
    }

    /// The access token: the one kept, unless it is about to end or `stale`, else a new one
    /// from `stable_token`.
    async fn access_token(&self, stale: bool) -> Result<SecretString, SendError> {
        let mut kept = self.token.lock().await;
        if !stale
            && let Some(token) = kept
                .as_ref()
                .filter(|token| Instant::now() < token.renew_at)
        {
            return Ok(token.value.clone());
        }
        *kept = None;
        let answer = self
            .post(
                self.token_endpoint.clone(),
                &serde_json::json!({
                    "grant_type": "client_credential",
                    "appid": self.app_id,
                    "secret": self.secret.expose_secret(),
                    "force_refresh": false,
                }),
            )
            .await?;
        let (value, expires_in) = parse_token(&answer)?;
        let lifetime = Duration::from_secs(expires_in.unsigned_abs());
        *kept = Some(Token {
            value: value.clone(),
            renew_at: Instant::now() + lifetime.saturating_sub(TOKEN_MARGIN),
        });
        Ok(value)
    }

    /// Sends `message` with `token` once.
    async fn send_with(&self, message: &Outgoing, token: &SecretString) -> Sent {
        let mut url = self.send_endpoint.clone();
        url.query_pairs_mut()
            .append_pair("access_token", token.expose_secret());
        let body = serde_json::json!({
            "touser": message.openid,
            "template_id": message.template_id,
            "page": message.page,
            "miniprogram_state": message.state.as_str(),
            "lang": "zh_CN",
            "data": message.data,
        });
        match self.post(url, &body).await {
            Ok(answer) => parse_sent(&answer),
            Err(err) => Sent::Error(err),
        }
    }

    async fn deliver(&self, message: &Outgoing) -> Result<(), SendError> {
        let token = self.access_token(false).await?;
        match self.send_with(message, &token).await {
            Sent::Done => return Ok(()),
            Sent::Error(err) => return Err(err),
            Sent::StaleToken => {}
        }
        // Once more with a new token.
        let token = self.access_token(true).await?;
        match self.send_with(message, &token).await {
            Sent::Done => Ok(()),
            Sent::Error(err) => Err(err),
            Sent::StaleToken => Err(SendError::Failed(
                "WeChat refuses a new access token".to_owned(),
            )),
        }
    }
}

impl MessageApi for HttpMessages {
    fn send<'a>(&'a self, message: &'a Outgoing) -> Sending<'a> {
        Box::pin(self.deliver(message))
    }
}

/// The fields of WeChat's answers that are read.
#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    errcode: i64,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

fn answer_of(body: &[u8]) -> Result<Answer, SendError> {
    serde_json::from_slice(body)
        .map_err(|_| SendError::Failed("WeChat's answer is not the expected JSON".to_owned()))
}

/// Whether WeChat's `errcode` says to try again later: busy (-1) or a call limit (45009,
/// 45011).
fn is_transient(errcode: i64) -> bool {
    matches!(errcode, -1 | 45009 | 45011)
}

/// The token and its lifetime in seconds from an answer of `stable_token`.
fn parse_token(body: &[u8]) -> Result<(SecretString, i64), SendError> {
    let answer = answer_of(body)?;
    match answer.errcode {
        0 => {}
        40164 => {
            return Err(SendError::Failed(
                "WeChat refuses this server's IP address for the access token (40164): add it \
                 to the mini program's IP whitelist (开发管理 > 开发设置)"
                    .to_owned(),
            ));
        }
        // 40013 (invalid AppID), 40125 (invalid AppSecret), -1 (busy), ...: errmsg is not
        // repeated, the code says enough.
        code => {
            return Err(SendError::Failed(format!(
                "WeChat answered errcode {code} to the access token request"
            )));
        }
    }
    match (answer.access_token, answer.expires_in) {
        (Some(token), Some(expires_in)) if !token.is_empty() && expires_in > 0 => {
            Ok((SecretString::from(token), expires_in))
        }
        _ => Err(SendError::Failed(
            "WeChat's answer has no access token".to_owned(),
        )),
    }
}

/// How an answer of `subscribe/send` ends.
fn parse_sent(body: &[u8]) -> Sent {
    let answer = match answer_of(body) {
        Ok(answer) => answer,
        Err(err) => return Sent::Error(err),
    };
    let refused = |why: &str| Sent::Error(SendError::Refused(why.to_owned()));
    match answer.errcode {
        0 => Sent::Done,
        40001 | 40014 | 42001 => Sent::StaleToken,
        43101 => Sent::Error(SendError::NoSubscription),
        40003 => refused("WeChat does not know the recipient for this mini program (40003)"),
        40037 => refused("WeChat does not know the template id (40037)"),
        41030 => refused(
            "the page does not exist in that version of the mini program (41030): check \
             wechat.message_state",
        ),
        47003 => refused(
            "the template refuses the message's values (47003): check the keywords of \
             [wechat.templates]",
        ),
        code if is_transient(code) => {
            Sent::Error(SendError::Failed(format!("WeChat answered errcode {code}")))
        }
        code => Sent::Error(SendError::Refused(format!(
            "WeChat answered errcode {code}"
        ))),
    }
}

/// A [`MessageApi`] that keeps what it sends and answers what it is told, for tests.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct FakeMessages {
    sent: std::sync::Mutex<Vec<Outgoing>>,
    /// The answers to the next sends, in order; `Ok` once they are used up.
    answers: std::sync::Mutex<std::collections::VecDeque<Result<(), SendError>>>,
}

#[cfg(test)]
impl FakeMessages {
    /// Makes the next send answer `answer`, after those told before.
    pub fn answer(&self, answer: Result<(), SendError>) {
        self.answers.lock().unwrap().push_back(answer);
    }

    /// The messages sent so far, refused ones included.
    pub fn sent(&self) -> Vec<Outgoing> {
        self.sent.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl MessageApi for FakeMessages {
    fn send<'a>(&'a self, message: &'a Outgoing) -> Sending<'a> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(message.clone());
            self.answers.lock().unwrap().pop_front().unwrap_or(Ok(()))
        })
    }
}

// ---------------------------------------------------------------------------------------------
// What a message says
// ---------------------------------------------------------------------------------------------

/// The page that shows the device `endpoint_id`.
fn device_page(endpoint_id: &str) -> String {
    format!("pages/device/device?id={endpoint_id}")
}

/// The page of the devices.
const DEVICES_PAGE: &str = "pages/devices/devices";

/// The page of the account.
const HOME_PAGE: &str = "pages/home/home";

/// The page of product `product`, where its auto-renewal is shown.
fn product_page(product: &str) -> String {
    format!("pages/product/product?product={product}")
}

/// `amount` minor units of `currency` as a keyword of type `amount` takes it: a currency sign
/// and the number (`¥10.00`), the number alone for a currency without a sign of its own.
fn amount_text(amount: i64, currency: &str) -> String {
    let number = gono_server_core::sales::decimal(amount);
    match currency {
        "CNY" => format!("¥{number}"),
        "USD" => format!("${number}"),
        _ => number,
    }
}

/// Who revoked, as `device_revoked` names it.
fn revoked_by(by: &str) -> &'static str {
    match by {
        "account_page" => "账户页",
        "admin" => "管理员",
        "cli" => "命令行",
        "mini_program" => "小程序",
        _ => "其他",
    }
}

/// `at` (UNIX seconds) in China Standard Time: `2026年12月4日 15:01`, or the date alone for a
/// keyword of type `date`.
fn china_time(at: i64, date_only: bool) -> Option<String> {
    let offset = time::UtcOffset::from_whole_seconds(CHINA_OFFSET_SECS).ok()?;
    let at = time::OffsetDateTime::from_unix_timestamp(at)
        .ok()?
        .to_offset(offset);
    let date = format!("{}年{}月{}日", at.year(), u8::from(at.month()), at.day());
    Some(if date_only {
        date
    } else {
        format!("{date} {:02}:{:02}", at.hour(), at.minute())
    })
}

/// `text` in at most `max` characters: a longer one ends in `…`.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// `text` fitted to a keyword of type `kind`, as WeChat's rules for its types say: `thing` 20
/// characters, `phrase` 5, `character_string` 32 letters, digits and symbols, `letter` 32
/// letters.
fn fit(kind: &str, text: &str) -> String {
    match kind {
        "phrase" => cut(text, 5),
        "character_string" => {
            let ascii: String = text.chars().filter(char::is_ascii_graphic).collect();
            ascii.chars().take(32).collect()
        }
        "letter" => {
            let letters: String = text.chars().filter(char::is_ascii_alphabetic).collect();
            letters.chars().take(32).collect()
        }
        _ => cut(text, 20),
    }
}

/// The values of a message as text, by the value names of [`Message::values`], with the times
/// apart (`time`, the moment of the change, and `until`), and the page it opens.
struct Said {
    values: Vec<(&'static str, String)>,
    times: Vec<(&'static str, i64)>,
    page: String,
}

#[derive(Deserialize)]
struct DeviceAdded {
    endpoint_id: String,
    name: String,
    platform: String,
    at: i64,
}

#[derive(Deserialize)]
struct RevokedDevice {
    endpoint_id: String,
    name: String,
}

#[derive(Deserialize)]
struct DeviceRevoked {
    devices: Vec<RevokedDevice>,
    by: String,
    at: i64,
}

#[derive(Deserialize)]
struct ServicesEnabled {
    services: Vec<String>,
    at: i64,
}

/// The body of the renewal messages (`crate::renewals`): the product and its name, amounts in
/// minor units of `currency`, and the times.
#[derive(Deserialize)]
struct Renewal {
    product: String,
    name: String,
    #[serde(default)]
    currency: String,
    #[serde(default)]
    amount: Option<i64>,
    #[serde(default)]
    new_amount: Option<i64>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    /// The name of the plan an auto-renewal renews now (`renewal_changed`).
    #[serde(default)]
    plan: Option<String>,
    #[serde(default)]
    until: Option<i64>,
    at: i64,
}

/// What renewal message `message` with `body` says.
fn said_renewal(message: Message, body: &str) -> Option<Said> {
    let renewal: Renewal = serde_json::from_str(body).ok()?;
    let amount = |minor: Option<i64>| minor.map(|minor| amount_text(minor, &renewal.currency));
    let mut values = vec![("product", renewal.name.clone())];
    match message {
        Message::RenewalPrice => {
            values.push(("price", amount(renewal.amount)?));
            values.push(("new_price", amount(renewal.new_amount)?));
        }
        Message::RenewalEnded => values.push(("reason", renewal.reason.clone()?)),
        Message::RenewalChanged => {
            values.push(("plan", renewal.plan.clone()?));
            values.push(("amount", amount(renewal.amount)?));
        }
        _ => values.push(("amount", amount(renewal.amount)?)),
    }
    if message == Message::RenewalFailed {
        values.push(("reason", renewal.reason.clone()?));
    }
    if let Some(channel) = &renewal.channel {
        values.push(("channel", channel.clone()));
    }
    let mut times = vec![("time", renewal.at)];
    if let Some(until) = renewal.until {
        times.push(("until", until));
    }
    Some(Said {
        values,
        times,
        page: product_page(&renewal.product),
    })
}

/// What the queued `message` with `body` says, or `None` for a body that does not read.
fn said(message: Message, body: &str) -> Option<Said> {
    match message {
        Message::DeviceAdded => {
            let added: DeviceAdded = serde_json::from_str(body).ok()?;
            Some(Said {
                values: vec![
                    ("device", added.name),
                    ("system", crate::login_flow::platform_name(&added.platform)),
                ],
                times: vec![("time", added.at)],
                page: device_page(&added.endpoint_id),
            })
        }
        Message::DeviceRevoked => {
            let revoked: DeviceRevoked = serde_json::from_str(body).ok()?;
            let first = revoked.devices.first()?;
            let (device, page) = match revoked.devices.len() {
                1 => (first.name.clone(), device_page(&first.endpoint_id)),
                count => (
                    // The count stays whole however long the name is.
                    format!("{} 等 {count} 台", cut(&first.name, 12)),
                    DEVICES_PAGE.to_owned(),
                ),
            };
            Some(Said {
                values: vec![
                    ("device", device),
                    ("by", revoked_by(&revoked.by).to_owned()),
                ],
                times: vec![("time", revoked.at)],
                page,
            })
        }
        Message::ServicesEnabled => {
            let enabled: ServicesEnabled = serde_json::from_str(body).ok()?;
            let t = Lang::Zh.t();
            let names: Vec<&str> = enabled
                .services
                .iter()
                .filter_map(|name| {
                    Service::ALL
                        .into_iter()
                        .find(|service| service.as_str() == name)
                })
                .map(|service| crate::service_view::name(t, service))
                .collect();
            if names.is_empty() {
                return None;
            }
            Some(Said {
                values: vec![("services", names.join("、"))],
                times: vec![("time", enabled.at)],
                page: HOME_PAGE.to_owned(),
            })
        }
        Message::RenewalReminder
        | Message::RenewalCharged
        | Message::RenewalFailed
        | Message::RenewalPrice
        | Message::RenewalEnded
        | Message::RenewalChanged => said_renewal(message, body),
    }
}

/// The message to send for `queued` with its `template` (configured, of the same id), or `None`
/// for a body that does not read.
pub fn compose(
    queued: &Queued,
    template: &WeChatTemplate,
    state: MessageState,
) -> Option<Outgoing> {
    let said = said(queued.message, &queued.body)?;
    let mut data = serde_json::Map::new();
    for (value, keyword) in &template.keywords {
        let kind = store::keyword_type(keyword)?;
        let text = if Message::is_time(value) {
            let (_, at) = said.times.iter().find(|(name, _)| name == value)?;
            china_time(*at, kind == "date")?
        } else {
            let (_, text) = said.values.iter().find(|(name, _)| name == value)?;
            fit(kind, text)
        };
        data.insert(keyword.clone(), serde_json::json!({ "value": text }));
    }
    Some(Outgoing {
        openid: queued.openid.clone(),
        template_id: queued.template_id.clone(),
        page: said.page,
        state,
        data: serde_json::Value::Object(data),
    })
}

// ---------------------------------------------------------------------------------------------
// Sending the queue
// ---------------------------------------------------------------------------------------------

/// How a pass over the queue ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    /// Everything read was sent or dropped.
    Done,
    /// WeChat or the database failed: wait [`RETRY_AFTER`].
    Failed,
}

/// Why a queued message is dropped unsent, if it is.
fn unsendable(wechat: &WeChat, queued: &Queued, now: i64) -> Option<&'static str> {
    if queued.realm != wechat.app_id {
        return Some("its WeChat is of another mini program");
    }
    if now - queued.created_at >= store::MESSAGE_TTL_SECS {
        return Some("it was not sent within an hour");
    }
    match wechat.templates.get(queued.message) {
        None => Some("its message has no template any more"),
        Some(template) if template.id != queued.template_id => {
            Some("its message has another template now")
        }
        Some(_) => None,
    }
}

/// Sends the queued messages of `wechat` once, oldest first, at `now`.
pub async fn send_queued(pool: &Pool, wechat: &WeChat, api: &dyn MessageApi, now: i64) -> Pass {
    let queued = match store::queued(pool, BATCH).await {
        Ok(queued) => queued,
        Err(err) => {
            tracing::warn!(error = %err, "cannot read the queue of the mini program's messages");
            return Pass::Failed;
        }
    };
    let started = Instant::now();
    for queued in &queued {
        if started.elapsed() > PASS_BUDGET {
            break;
        }
        let message = queued.message.as_str();
        let identity = queued.identity_id;
        let outgoing = match unsendable(wechat, queued, now) {
            Some(why) => {
                tracing::warn!(message, identity, why, "dropped a mini program message");
                None
            }
            None => {
                let template = wechat.templates.get(queued.message);
                let composed =
                    template.and_then(|template| compose(queued, template, wechat.message_state));
                if composed.is_none() {
                    tracing::warn!(
                        message,
                        identity,
                        "dropped a mini program message that does not read"
                    );
                }
                composed
            }
        };
        if let Some(outgoing) = outgoing {
            match api.send(&outgoing).await {
                Ok(()) => tracing::info!(message, identity, "sent a mini program message"),
                Err(SendError::NoSubscription) => {
                    tracing::info!(
                        message,
                        identity,
                        "WeChat says the user has no send of the message left; dropped it"
                    );
                    if let Err(err) = store::unsubscribe(pool, identity, queued.message).await {
                        tracing::warn!(error = %err, "cannot forget a subscription");
                    }
                }
                Err(SendError::Refused(why)) => {
                    tracing::warn!(message, identity, error = %why, "WeChat refused a mini program message; dropped it");
                }
                Err(SendError::Failed(why)) => {
                    tracing::warn!(message, identity, error = %why, "cannot send a mini program message; trying again later");
                    return Pass::Failed;
                }
            }
        }
        if let Err(err) = store::dequeue(pool, queued.id).await {
            tracing::warn!(error = %err, "cannot remove a sent mini program message");
            return Pass::Failed;
        }
    }
    Pass::Done
}

/// One pass of [`run`] at `now`: [`send_queued`] if this instance holds the lease of the queue
/// ([`LEASE_JOB`]), claimed or kept for [`LEASE_SECS`]; `None` when another instance holds it.
pub async fn pass(pool: &Pool, wechat: &WeChat, api: &dyn MessageApi, now: i64) -> Option<Pass> {
    if !crate::janitor::holds(pool, LEASE_JOB, LEASE_SECS, now).await {
        return None;
    }
    Some(send_queued(pool, wechat, api, now).await)
}

/// Sends the queue of `wechat`'s messages with `api` until the process ends: every [`TICK`],
/// after a failure every [`RETRY_AFTER`], while this instance holds the queue's lease.
pub async fn run(pool: Pool, wechat: Arc<WeChat>, api: Arc<dyn MessageApi>) {
    loop {
        let wait = match pass(&pool, &wechat, api.as_ref(), db::unix_now()).await {
            Some(Pass::Done) | None => TICK,
            Some(Pass::Failed) => RETRY_AFTER,
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn template(id: &str, keywords: &[(&str, &str)]) -> WeChatTemplate {
        WeChatTemplate {
            id: id.to_owned(),
            keywords: keywords
                .iter()
                .map(|(value, keyword)| ((*value).to_owned(), (*keyword).to_owned()))
                .collect(),
        }
    }

    fn queued(message: Message, body: serde_json::Value) -> Queued {
        Queued {
            id: 1,
            identity_id: 7,
            realm: "wxd930ea5d5a258f4f".to_owned(),
            openid: "oAlice".to_owned(),
            message,
            template_id: "tpl".to_owned(),
            body: body.to_string(),
            created_at: 1_764_833_460,
        }
    }

    /// 2025-12-04 07:31 UTC, 15:31 in China.
    const AT: i64 = 1_764_833_460;

    #[test]
    fn times_are_china_standard_time() {
        assert_eq!(china_time(AT, false).unwrap(), "2025年12月4日 15:31");
        assert_eq!(china_time(AT, true).unwrap(), "2025年12月4日");
        // 23:59:59 UTC on 31 December is the next morning in China.
        assert_eq!(
            china_time(1_767_225_599, false).unwrap(),
            "2026年1月1日 07:59"
        );
    }

    #[test]
    fn values_are_cut_to_their_keyword_types() {
        assert_eq!(fit("thing", "Home PC"), "Home PC");
        let long = "一台名字非常非常非常非常非常长的远程访问电脑设备";
        let thing = fit("thing", long);
        assert_eq!(thing.chars().count(), 20);
        assert!(thing.ends_with('…'));
        assert_eq!(fit("phrase", "管理员"), "管理员");
        assert_eq!(fit("phrase", "一二三四五六"), "一二三四…");
        assert_eq!(fit("character_string", "我的 Mac-mini 2"), "Mac-mini2");
        assert_eq!(fit("letter", "HarmonyOS 5"), "HarmonyOS");
        assert_eq!(fit("character_string", &"x".repeat(40)).len(), 32);
    }

    #[test]
    fn renewal_messages_fill_their_keywords() {
        /// 2025-12-11 07:31 UTC.
        const UNTIL: i64 = AT + 7 * 86_400;
        let body = |extra: serde_json::Value| {
            let mut body = serde_json::json!({
                "product": "example-app",
                "name": "示例应用",
                "currency": "CNY",
                "at": AT,
            });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            body
        };
        let data = |message: Message, extra: serde_json::Value, keywords: &[(&str, &str)]| {
            let outgoing = compose(
                &queued(message, body(extra)),
                &template("tpl", keywords),
                MessageState::Formal,
            )
            .unwrap();
            assert_eq!(outgoing.page, "pages/product/product?product=example-app");
            outgoing.data
        };

        assert_eq!(
            data(
                Message::RenewalReminder,
                serde_json::json!({ "amount": 1000, "channel": "微信支付", "until": UNTIL }),
                &[
                    ("product", "thing1"),
                    ("amount", "amount2"),
                    ("channel", "thing3"),
                    ("until", "date4"),
                ],
            ),
            serde_json::json!({
                "thing1": { "value": "示例应用" },
                "amount2": { "value": "¥10.00" },
                "thing3": { "value": "微信支付" },
                "date4": { "value": "2025年12月11日" },
            })
        );
        assert_eq!(
            data(
                Message::RenewalCharged,
                serde_json::json!({ "amount": 1000, "until": UNTIL }),
                &[
                    ("amount", "character_string1"),
                    ("until", "time2"),
                    ("time", "time3"),
                ],
            ),
            serde_json::json!({
                "character_string1": { "value": "10.00" },
                "time2": { "value": "2025年12月11日 15:31" },
                "time3": { "value": "2025年12月4日 15:31" },
            })
        );
        assert_eq!(
            data(
                Message::RenewalFailed,
                serde_json::json!({ "amount": 1250, "reason": "余额不足" }),
                &[("amount", "amount1"), ("reason", "thing2")],
            ),
            serde_json::json!({
                "amount1": { "value": "¥12.50" },
                "thing2": { "value": "余额不足" },
            })
        );
        assert_eq!(
            data(
                Message::RenewalPrice,
                serde_json::json!({ "amount": 1000, "new_amount": 1200, "until": UNTIL }),
                &[
                    ("price", "amount1"),
                    ("new_price", "amount2"),
                    ("until", "date3"),
                ],
            ),
            serde_json::json!({
                "amount1": { "value": "¥10.00" },
                "amount2": { "value": "¥12.00" },
                "date3": { "value": "2025年12月11日" },
            })
        );
        assert_eq!(
            data(
                Message::RenewalEnded,
                serde_json::json!({ "reason": "多次扣款失败", "until": UNTIL }),
                &[("product", "thing1"), ("reason", "thing2")],
            ),
            serde_json::json!({
                "thing1": { "value": "示例应用" },
                "thing2": { "value": "多次扣款失败" },
            })
        );
        assert_eq!(
            data(
                Message::RenewalChanged,
                serde_json::json!({ "plan": "专业版", "amount": 3000, "until": UNTIL }),
                &[
                    ("product", "thing1"),
                    ("plan", "thing2"),
                    ("amount", "amount3"),
                    ("until", "date4"),
                ],
            ),
            serde_json::json!({
                "thing1": { "value": "示例应用" },
                "thing2": { "value": "专业版" },
                "amount3": { "value": "¥30.00" },
                "date4": { "value": "2025年12月11日" },
            })
        );
        // A body without the value a message needs does not read.
        assert!(
            compose(
                &queued(Message::RenewalCharged, body(serde_json::json!({}))),
                &template("tpl", &[("product", "thing1")]),
                MessageState::Formal,
            )
            .is_none()
        );
    }

    #[test]
    fn messages_fill_the_keywords_the_template_names() {
        let added = queued(
            Message::DeviceAdded,
            serde_json::json!({
                "endpoint_id": "ab".repeat(32),
                "name": "Home PC",
                "product": "example-remote",
                "platform": "macos",
                "at": AT,
            }),
        );
        let outgoing = compose(
            &added,
            &template(
                "tpl",
                &[
                    ("device", "thing1"),
                    ("system", "letter2"),
                    ("time", "time3"),
                ],
            ),
            MessageState::Trial,
        )
        .unwrap();
        assert_eq!(
            outgoing,
            Outgoing {
                openid: "oAlice".to_owned(),
                template_id: "tpl".to_owned(),
                page: format!("pages/device/device?id={}", "ab".repeat(32)),
                state: MessageState::Trial,
                data: serde_json::json!({
                    "thing1": { "value": "Home PC" },
                    "letter2": { "value": "macOS" },
                    "time3": { "value": "2025年12月4日 15:31" },
                }),
            }
        );
        // A value without a keyword is left out.
        let outgoing = compose(
            &added,
            &template("tpl", &[("device", "thing4")]),
            MessageState::Formal,
        )
        .unwrap();
        assert_eq!(
            outgoing.data,
            serde_json::json!({ "thing4": { "value": "Home PC" } })
        );

        let revoked = |devices: serde_json::Value| {
            queued(
                Message::DeviceRevoked,
                serde_json::json!({ "devices": devices, "by": "mini_program", "at": AT }),
            )
        };
        let revoke_template = template(
            "tpl",
            &[("device", "thing1"), ("by", "phrase2"), ("time", "date3")],
        );
        let one = compose(
            &revoked(serde_json::json!([{ "endpoint_id": "cd".repeat(32), "name": "Phone" }])),
            &revoke_template,
            MessageState::Formal,
        )
        .unwrap();
        assert_eq!(
            one.page,
            format!("pages/device/device?id={}", "cd".repeat(32))
        );
        assert_eq!(
            one.data,
            serde_json::json!({
                "thing1": { "value": "Phone" },
                "phrase2": { "value": "小程序" },
                "date3": { "value": "2025年12月4日" },
            })
        );
        // Several devices revoked together: the first is named with the count, and the message
        // opens the list.
        let several = compose(
            &revoked(serde_json::json!([
                { "endpoint_id": "cd".repeat(32), "name": "A very long device name" },
                { "endpoint_id": "ef".repeat(32), "name": "Laptop" },
                { "endpoint_id": "01".repeat(32), "name": "Tablet" },
            ])),
            &revoke_template,
            MessageState::Formal,
        )
        .unwrap();
        assert_eq!(several.page, "pages/devices/devices");
        assert_eq!(several.data["thing1"]["value"], "A very long… 等 3 台");

        let enabled = queued(
            Message::ServicesEnabled,
            serde_json::json!({ "services": ["files", "direct", "relay"], "at": AT }),
        );
        let outgoing = compose(
            &enabled,
            &template("tpl", &[("services", "thing1"), ("time", "time2")]),
            MessageState::Formal,
        )
        .unwrap();
        assert_eq!(outgoing.page, "pages/home/home");
        assert_eq!(outgoing.data["thing1"]["value"], "网页文件、远程直连、中转");

        // Bodies that do not read are not sent.
        for (message, body) in [
            (Message::DeviceAdded, serde_json::json!({ "name": "x" })),
            (
                Message::DeviceRevoked,
                serde_json::json!({ "devices": [], "by": "admin", "at": AT }),
            ),
            (
                Message::ServicesEnabled,
                serde_json::json!({ "services": ["unknown"], "at": AT }),
            ),
        ] {
            assert!(
                compose(
                    &queued(message, body.clone()),
                    &template("tpl", &[("time", "time1")]),
                    MessageState::Formal
                )
                .is_none(),
                "{body}"
            );
        }
    }

    /// An HTTP server on 127.0.0.1 that answers each request with the next of `answers` (a body
    /// with 200 OK) and keeps the request lines and bodies.
    async fn answering(
        answers: Vec<&'static str>,
    ) -> (
        Url,
        Arc<Mutex<Vec<(String, String)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        let task = tokio::spawn(async move {
            for body in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                let head_end = loop {
                    let read = stream.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let head = String::from_utf8_lossy(&request[..head_end]).into_owned();
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                while request.len() < head_end + length {
                    let read = stream.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..read]);
                }
                let line = head.lines().next().unwrap_or_default().to_owned();
                let sent = String::from_utf8_lossy(&request[head_end..]).into_owned();
                kept.lock().unwrap().push((line, sent));
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        (url, seen, task)
    }

    fn api(url: &Url) -> HttpMessages {
        HttpMessages::with_endpoints(
            url.join("cgi-bin/stable_token").unwrap(),
            url.join("cgi-bin/message/subscribe/send").unwrap(),
            "wxd930ea5d5a258f4f",
            SecretString::from(SECRET.to_owned()),
        )
        .unwrap()
    }

    fn outgoing() -> Outgoing {
        Outgoing {
            openid: "oAlice".to_owned(),
            template_id: "tpl".to_owned(),
            page: "pages/home/home".to_owned(),
            state: MessageState::Formal,
            data: serde_json::json!({ "thing1": { "value": "网页文件" } }),
        }
    }

    #[tokio::test]
    async fn messages_go_out_with_a_kept_stable_token() {
        let (url, seen, server) = answering(vec![
            r#"{"access_token":"TOKEN1","expires_in":7200}"#,
            r#"{"errcode":0,"errmsg":"ok","msgid":1}"#,
            r#"{"errcode":0,"errmsg":"ok","msgid":2}"#,
        ])
        .await;
        let api = api(&url);
        assert!(!format!("{api:?}").contains(SECRET));
        api.send(&outgoing()).await.unwrap();
        api.send(&outgoing()).await.unwrap();
        server.await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].0, "POST /cgi-bin/stable_token HTTP/1.1");
        let token: serde_json::Value = serde_json::from_str(&seen[0].1).unwrap();
        assert_eq!(
            token,
            serde_json::json!({
                "grant_type": "client_credential",
                "appid": "wxd930ea5d5a258f4f",
                "secret": SECRET,
                "force_refresh": false,
            })
        );
        // The token is kept for the second message.
        for (line, body) in &seen[1..] {
            assert_eq!(
                line,
                "POST /cgi-bin/message/subscribe/send?access_token=TOKEN1 HTTP/1.1"
            );
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(
                body,
                serde_json::json!({
                    "touser": "oAlice",
                    "template_id": "tpl",
                    "page": "pages/home/home",
                    "miniprogram_state": "formal",
                    "lang": "zh_CN",
                    "data": { "thing1": { "value": "网页文件" } },
                })
            );
        }
    }

    #[tokio::test]
    async fn a_stale_token_is_fetched_again_once() {
        let (url, seen, server) = answering(vec![
            r#"{"access_token":"OLD","expires_in":7200}"#,
            r#"{"errcode":42001,"errmsg":"access_token expired"}"#,
            r#"{"access_token":"NEW","expires_in":7200}"#,
            r#"{"errcode":0,"errmsg":"ok"}"#,
        ])
        .await;
        api(&url).send(&outgoing()).await.unwrap();
        server.await.unwrap();
        let lines: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(l, _)| l.clone())
            .collect();
        assert!(lines[1].contains("access_token=OLD"), "{lines:?}");
        assert!(lines[3].contains("access_token=NEW"), "{lines:?}");
    }

    #[test]
    fn answers_of_wechat_are_told_apart() {
        assert!(matches!(parse_sent(br#"{"errcode":0}"#), Sent::Done));
        assert!(matches!(
            parse_sent(br#"{"errcode":40001,"errmsg":"invalid credential"}"#),
            Sent::StaleToken
        ));
        assert!(matches!(
            parse_sent(br#"{"errcode":43101,"errmsg":"user refuse to accept the msg"}"#),
            Sent::Error(SendError::NoSubscription)
        ));
        for refused in [40003, 40037, 41030, 47003, 43107] {
            let body = format!(r#"{{"errcode":{refused}}}"#);
            assert!(
                matches!(
                    parse_sent(body.as_bytes()),
                    Sent::Error(SendError::Refused(_))
                ),
                "{refused}"
            );
        }
        for later in [-1, 45009, 45011] {
            let body = format!(r#"{{"errcode":{later}}}"#);
            assert!(
                matches!(
                    parse_sent(body.as_bytes()),
                    Sent::Error(SendError::Failed(_))
                ),
                "{later}"
            );
        }
        assert!(matches!(
            parse_sent(b"<html>busy</html>"),
            Sent::Error(SendError::Failed(_))
        ));

        let (token, expires_in) =
            parse_token(br#"{"access_token":"T","expires_in":7200}"#).unwrap();
        assert_eq!((token.expose_secret(), expires_in), ("T", 7200));
        let err = parse_token(br#"{"errcode":40164,"errmsg":"invalid ip 1.2.3.4"}"#)
            .err()
            .unwrap();
        assert!(err.to_string().contains("IP whitelist"), "{err}");
        assert!(!err.to_string().contains("1.2.3.4"));
        assert!(parse_token(br#"{"errcode":40125,"errmsg":"invalid appsecret"}"#).is_err());
        assert!(parse_token(br#"{"access_token":"","expires_in":7200}"#).is_err());
    }

    #[tokio::test]
    async fn failures_never_show_the_secret_or_the_token() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        drop(listener);
        let err = api(&url).send(&outgoing()).await.unwrap_err();
        let SendError::Failed(text) = &err else {
            panic!("{err:?}");
        };
        assert!(text.starts_with("cannot reach WeChat"), "{text}");
        assert!(
            !text.contains(SECRET) && !text.contains("stable_token"),
            "{text}"
        );
    }
}
