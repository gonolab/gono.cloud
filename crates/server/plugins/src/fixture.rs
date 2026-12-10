//! Fixtures of `gono-cloud plugin test`: a plugin's configuration, recorded HTTP exchanges and
//! calls with their inputs (and, optionally, what they should return), in JSON.
//!
//! ```json
//! {
//!   "world": "payment",
//!   "id": "test-pay",
//!   "now": 1767225600,
//!   "settings": {"api": "https://api.example.com"},
//!   "keys": {"notify": "keys/notify.key"},
//!   "http-hosts": ["api.example.com"],
//!   "http": [
//!     {"request": {"method": "get", "url": "https://api.example.com/orders/A1"},
//!      "response": {"status": 200, "body": "{\"state\":\"paid\"}"}}
//!   ],
//!   "calls": [
//!     {"call": "query", "order": {...}, "expect": {"ok": {"kind": "paid"}}}
//!   ]
//! }
//! ```
//!
//! Inputs use the WIT's names (kebab-case); bodies are text, or `{"base64": "..."}`. Paths of
//! keys are relative to the fixture. HTTP requests are answered from `http` in order (method,
//! URL and, when given, body must match); nothing reaches the network. Outputs are JSON: a
//! WIT `result` as `{"ok": ...}` or `{"err": ...}`, a failed call as `{"call-error": "..."}`.
//! `expect` matches when every field it names matches (arrays element by element).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gono_server_core::plugin_config::PluginRef;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::events::Event;
use crate::payment_types::{
    Mandate, MethodRequest, NotificationRequest, Order, Payer, ReceiptRequest, RefundRequest,
};
use crate::product_types::{CodeInfo, ForeignCode, Grant, Licence, Purchase, Request, TopUp};
use crate::services::{
    Clock, FixedClock, HttpError, HttpRequest, HttpResponse, Services, SystemClock, Transport,
};
use crate::types::{AccountId, Method};
use crate::{CallError, Host, LoadError, Plugin, Source, Spec, World};

/// A fixture file.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Fixture {
    /// The world the plugin must have; the plugin's own when missing.
    pub world: Option<World>,
    #[serde(default = "default_id")]
    pub id: String,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    /// The time the plugin sees (UNIX seconds); the system's when missing.
    pub now: Option<i64>,
    #[serde(default = "empty_object")]
    pub settings: Value,
    #[serde(default)]
    pub keys: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub http_hosts: Vec<String>,
    #[serde(default)]
    pub allow_grant: bool,
    #[serde(default)]
    pub wechat: bool,
    #[serde(default)]
    pub http: Vec<Exchange>,
    pub calls: Vec<Step>,
}

fn default_id() -> String {
    "test".into()
}

fn default_base_url() -> String {
    "https://cloud.example.com".into()
}

fn empty_object() -> Value {
    json!({})
}

/// A recorded HTTP exchange: what the plugin must ask, and the answer (or error) it gets.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exchange {
    pub request: RecordedRequest,
    pub response: Option<HttpResponse>,
    pub error: Option<HttpError>,
}

/// The request of an exchange: method and URL, and the body when it matters.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedRequest {
    pub method: Method,
    pub url: String,
    pub body: Option<String>,
}

/// One call, and what it should return.
#[derive(Debug, Clone, Deserialize)]
pub struct Step {
    #[serde(flatten)]
    pub call: Call,
    pub expect: Option<Value>,
}

/// A call of an export, with its arguments by their WIT names.
#[derive(Debug, Clone, Deserialize)]
#[serde(
    tag = "call",
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case"
)]
pub enum Call {
    Supports,
    /// `methods`: the fields of its `method-request`.
    Methods {
        #[serde(flatten)]
        request: MethodRequest,
    },
    Create {
        order: Order,
        method: String,
        return_url: String,
        payer: Payer,
    },
    Notification {
        request: NotificationRequest,
    },
    Query {
        order: Order,
    },
    Close {
        order: Order,
    },
    Refund {
        order: Order,
        refund: RefundRequest,
    },
    Receipt {
        request: ReceiptRequest,
        account: AccountId,
    },
    MandateCreate {
        mandate: Mandate,
        first: Option<Order>,
        #[serde(default)]
        method: Option<String>,
        return_url: String,
        payer: Payer,
    },
    MandateNotice {
        mandate: Mandate,
        order: Order,
    },
    MandateCharge {
        mandate: Mandate,
        order: Order,
    },
    MandateQuery {
        mandate: Mandate,
    },
    MandateCancel {
        mandate: Mandate,
    },
    MayBuy {
        purchase: Purchase,
    },
    AdjustGrant {
        grant: Grant,
    },
    LicenceClaims {
        licence: Licence,
    },
    Redeem {
        code: CodeInfo,
        grant: Grant,
    },
    /// `redeem-foreign`: the fields of its `foreign-code`.
    RedeemForeign {
        #[serde(flatten)]
        code: ForeignCode,
    },
    OnEvent {
        event: Event,
    },
    Handle {
        request: Request,
    },
    TopUpBonus {
        top_up: TopUp,
    },
}

impl Call {
    /// The export's function, as the WIT names it.
    pub fn name(&self) -> &'static str {
        match self {
            Call::Supports => "supports",
            Call::Methods { .. } => "methods",
            Call::Create { .. } => "create",
            Call::Notification { .. } => "notification",
            Call::Query { .. } => "query",
            Call::Close { .. } => "close",
            Call::Refund { .. } => "refund",
            Call::Receipt { .. } => "receipt",
            Call::MandateCreate { .. } => "mandate-create",
            Call::MandateNotice { .. } => "mandate-notice",
            Call::MandateCharge { .. } => "mandate-charge",
            Call::MandateQuery { .. } => "mandate-query",
            Call::MandateCancel { .. } => "mandate-cancel",
            Call::MayBuy { .. } => "may-buy",
            Call::AdjustGrant { .. } => "adjust-grant",
            Call::LicenceClaims { .. } => "licence-claims",
            Call::Redeem { .. } => "redeem",
            Call::RedeemForeign { .. } => "redeem-foreign",
            Call::OnEvent { .. } => "on-event",
            Call::Handle { .. } => "handle",
            Call::TopUpBonus { .. } => "top-up-bonus",
        }
    }
}

/// What one call returned.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub call: &'static str,
    pub output: Value,
    /// Whether the output matched `expect`; `None` without `expect`.
    pub matched: Option<bool>,
}

/// Answers HTTP requests from recorded exchanges, in order.
pub struct Replay {
    exchanges: Mutex<Vec<(Exchange, bool)>>,
    /// The requests the plugin sent.
    pub sent: Mutex<Vec<HttpRequest>>,
}

impl Replay {
    pub fn new(exchanges: Vec<Exchange>) -> Replay {
        Replay {
            exchanges: Mutex::new(exchanges.into_iter().map(|e| (e, false)).collect()),
            sent: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Transport for Replay {
    async fn send(
        &self,
        request: HttpRequest,
        _allowed: &[String],
    ) -> Result<HttpResponse, HttpError> {
        self.sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.clone());
        let mut exchanges = self.exchanges.lock().unwrap_or_else(|e| e.into_inner());
        let found = exchanges.iter_mut().find(|(exchange, used)| {
            !*used
                && exchange.request.method == request.method
                && exchange.request.url == request.url
                && exchange
                    .request
                    .body
                    .as_ref()
                    .is_none_or(|body| body.as_bytes() == request.body)
        });
        let Some((exchange, used)) = found else {
            return Err(HttpError::Failed(format!(
                "no recorded exchange for {} {}",
                request.method.as_str().unwrap_or("?"),
                request.url
            )));
        };
        *used = true;
        match (&exchange.response, &exchange.error) {
            (Some(response), _) => Ok(response.clone()),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => Err(HttpError::Failed(
                "the recorded exchange has no response".into(),
            )),
        }
    }
}

/// Whether `actual` has everything `expected` names.
pub fn matches(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => expected
            .iter()
            .all(|(key, value)| actual.get(key).is_some_and(|found| matches(value, found))),
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len()
                && expected.iter().zip(actual).all(|(e, a)| matches(e, a))
        }
        _ => expected == actual,
    }
}

fn value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or_else(|error| json!({"call-error": error.to_string()}))
}

fn output<T: Serialize>(result: Result<T, CallError>) -> Value {
    match result {
        Ok(found) => value(&found),
        Err(error) => json!({"call-error": error.to_string()}),
    }
}

fn result<T: Serialize, E: Serialize>(result: Result<Result<T, E>, CallError>) -> Value {
    match result {
        Ok(Ok(found)) => json!({"ok": value(&found)}),
        Ok(Err(error)) => json!({"err": value(&error)}),
        Err(error) => json!({"call-error": error.to_string()}),
    }
}

async fn call(plugin: &Plugin, call: &Call) -> Value {
    match (plugin, call) {
        (Plugin::Payment(p), Call::Supports) => output(p.supports().await),
        (Plugin::Payment(p), Call::Methods { request }) => output(p.methods(request).await),
        (
            Plugin::Payment(p),
            Call::Create {
                order,
                method,
                return_url,
                payer,
            },
        ) => result(p.create(order, method, return_url, payer).await),
        (Plugin::Payment(p), Call::Notification { request }) => {
            output(p.notification(request).await)
        }
        (Plugin::Payment(p), Call::Query { order }) => result(p.query(order).await),
        (Plugin::Payment(p), Call::Close { order }) => result(p.close(order).await),
        (Plugin::Payment(p), Call::Refund { order, refund }) => {
            result(p.refund(order, refund).await)
        }
        (Plugin::Payment(p), Call::Receipt { request, account }) => {
            result(p.receipt(request, *account).await)
        }
        (
            Plugin::Payment(p),
            Call::MandateCreate {
                mandate,
                first,
                method,
                return_url,
                payer,
            },
        ) => result(
            p.mandate_create(
                mandate,
                first.as_ref(),
                method.as_deref(),
                return_url,
                payer,
            )
            .await,
        ),
        (Plugin::Payment(p), Call::MandateNotice { mandate, order }) => {
            result(p.mandate_notice(mandate, order).await)
        }
        (Plugin::Payment(p), Call::MandateCharge { mandate, order }) => {
            result(p.mandate_charge(mandate, order).await)
        }
        (Plugin::Payment(p), Call::MandateQuery { mandate }) => {
            result(p.mandate_query(mandate).await)
        }
        (Plugin::Payment(p), Call::MandateCancel { mandate }) => {
            result(p.mandate_cancel(mandate).await)
        }
        (Plugin::Product(p), Call::MayBuy { purchase }) => result(p.may_buy(purchase).await),
        (Plugin::Product(p), Call::AdjustGrant { grant }) => output(p.adjust_grant(grant).await),
        (Plugin::Product(p), Call::LicenceClaims { licence }) => {
            output(p.licence_claims(licence).await)
        }
        (Plugin::Product(p), Call::Redeem { code, grant }) => result(p.redeem(code, grant).await),
        (Plugin::Product(p), Call::RedeemForeign { code }) => result(p.redeem_foreign(code).await),
        (Plugin::Product(p), Call::OnEvent { event }) => result(p.on_event(event).await),
        (Plugin::Product(p), Call::Handle { request }) => output(p.handle(request).await),
        (Plugin::Product(p), Call::TopUpBonus { top_up }) => output(p.top_up_bonus(top_up).await),
        (Plugin::Payment(_), _) => {
            json!({"call-error": format!("`{}` is no export of payment plugins", call.name())})
        }
        (Plugin::Product(_), _) => {
            json!({"call-error": format!("`{}` is no export of product plugins", call.name())})
        }
    }
}

/// Loads `source` as the fixture describes it, with a store in memory, the fixture's clock and
/// recorded HTTP, and makes its calls. `base_dir` is where key paths are relative to.
pub async fn run(
    source: &PluginRef,
    fixture: &Fixture,
    base_dir: &Path,
) -> Result<Vec<Outcome>, LoadError> {
    let read = Source::read(source)?;
    let clock: Arc<dyn Clock> = match fixture.now {
        Some(now) => Arc::new(FixedClock(now)),
        None => Arc::new(SystemClock),
    };
    let services = Services::isolated(clock, Arc::new(Replay::new(fixture.http.clone())));
    let host = Host::new(services)?;
    let world = match fixture.world {
        Some(world) => world,
        None => host.inspect(&read).await?.world,
    };
    let spec = Spec {
        id: fixture.id.clone(),
        world,
        source: source.clone(),
        sha256: Some(read.sha256.clone()),
        http_hosts: fixture.http_hosts.clone(),
        keys: fixture
            .keys
            .iter()
            .map(|(name, path)| (name.clone(), base_dir.join(path)))
            .collect(),
        settings: fixture.settings.clone(),
        base_url: fixture.base_url.clone(),
        allow_grant: fixture.allow_grant,
        wechat: fixture.wechat,
    };
    let loaded = host.load(&spec).await?;
    let mut outcomes = Vec::new();
    for step in &fixture.calls {
        let output = call(&loaded.plugin, &step.call).await;
        outcomes.push(Outcome {
            call: step.call.name(),
            matched: step
                .expect
                .as_ref()
                .map(|expected| matches(expected, &output)),
            output,
        });
    }
    Ok(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expectations_match_the_fields_they_name() {
        let actual = json!({"ok": {"kind": "paid", "order": "A1", "list": [1, {"a": 1, "b": 2}]}});
        assert!(matches(&json!({"ok": {"kind": "paid"}}), &actual));
        assert!(matches(&json!({"ok": {"list": [1, {"b": 2}]}}), &actual));
        assert!(!matches(&json!({"ok": {"kind": "pending"}}), &actual));
        assert!(!matches(&json!({"ok": {"list": [1]}}), &actual));
        assert!(!matches(&json!({"err": {}}), &actual));
    }

    #[test]
    fn fixtures_read_calls_by_wit_names() {
        let fixture: Fixture = serde_json::from_value(json!({
            "world": "payment",
            "http-hosts": ["api.example.com"],
            "calls": [
                {"call": "supports"},
                {"call": "methods", "client": "wechat-browser", "language": "zh"},
                {"call": "redeem-foreign", "text": "P-1", "account": 7, "expect": {"ok": null}},
                {"call": "notification", "request": {"headers": [["x-a", "b"]], "body": {"base64": "AAE="}}}
            ]
        }))
        .unwrap();
        assert_eq!(fixture.http_hosts, ["api.example.com"]);
        assert_eq!(fixture.calls.len(), 4);
        assert!(matches!(
            &fixture.calls[1].call,
            Call::Methods { request } if request.client == crate::types::Client::WechatBrowser
                && request.language == "zh"
        ));
        let Call::Notification { request } = &fixture.calls[3].call else {
            panic!("{:?}", fixture.calls[3]);
        };
        assert_eq!(request.body, [0, 1]);
        assert_eq!(fixture.calls[2].expect, Some(json!({"ok": null})));
    }

    #[tokio::test]
    async fn replays_answer_in_order_and_once() {
        let replay = Replay::new(
            serde_json::from_value(json!([
                {"request": {"method": "get", "url": "https://a.example/x"}, "response": {"status": 200, "body": "one"}},
                {"request": {"method": "get", "url": "https://a.example/x"}, "error": "timeout"}
            ]))
            .unwrap(),
        );
        let request = HttpRequest {
            method: Method::Get,
            url: "https://a.example/x".into(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        assert_eq!(
            replay.send(request.clone(), &[]).await.unwrap().body,
            b"one"
        );
        assert_eq!(
            replay.send(request.clone(), &[]).await,
            Err(HttpError::Timeout)
        );
        assert!(matches!(
            replay.send(request, &[]).await,
            Err(HttpError::Failed(_))
        ));
        assert_eq!(replay.sent.lock().unwrap().len(), 3);
    }
}
