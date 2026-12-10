//! Alipay (支付宝): the official payment channel `builtin:alipay` (`docs/plugins.md`,
//! "Official channels"). One-time payments in CNY through Alipay's own pages:
//!
//! - **page pay** (`page`, 电脑网站支付, `alipay.trade.page.pay`) in a computer's browser;
//! - **wap pay** (`wap`, 手机网站支付, `alipay.trade.wap.pay`) in a phone's browser.
//!
//! WeChat's browser and the mini program get no method: Alipay does not open there.
//!
//! Requests are signed with RSA2 (SHA256withRSA) with the application's private key (key
//! `app`); answers and notifications are verified with Alipay's public key (key `alipay`), in
//! public-key mode a PEM public key, in certificate mode (`app_cert_sn` and
//! `alipay_root_cert_sn` set) Alipay's public-key certificate.

use gono_plugin_sdk::{
    context,
    crypto::{self, PublicKey, SignatureAlgorithm},
    encoding::{base64_decode, base64_encode},
    form, http,
    payment::{
        Action, Answer, Channel, Error, Method, MethodKind, MethodRequest, NotificationRequest,
        Notified, Order, Payer, RefundRequest, Report, ReportKind, method, permanent, transient,
    },
    time,
    types::{Client, Method as HttpMethod, Money, Refusal},
};
use serde::Deserialize;
use serde_json::{Value, json};

/// Alipay's gateway.
const GATEWAY: &str = "https://openapi.alipay.com/gateway.do";

/// The only currency of the domestic products.
const CNY: &str = "CNY";

/// `[payments.<id>.settings]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The application's ID (APPID).
    app_id: String,
    /// Certificate mode: the SN of the application's public-key certificate
    /// (`appCertPublicKey_<APPID>.crt`).
    #[serde(default)]
    app_cert_sn: Option<String>,
    /// Certificate mode: the SN of Alipay's root certificate (`alipayRootCert.crt`).
    #[serde(default)]
    alipay_root_cert_sn: Option<String>,
    /// The gateway, for the sandbox and tests.
    #[serde(default = "gateway")]
    gateway: String,
}

fn gateway() -> String {
    GATEWAY.to_owned()
}

fn settings() -> Result<Settings, Error> {
    gono_plugin_sdk::settings()
        .map_err(|err| permanent(format!("the settings are not valid: {err}")))
}

struct Alipay;

impl Channel for Alipay {
    fn methods(request: MethodRequest) -> Vec<Method> {
        let label = if request.language == "zh" {
            "支付宝"
        } else {
            "Alipay"
        };
        let method = |id: &str| method(id, MethodKind::Redirect, label);
        match request.client {
            Client::Browser => vec![method("page")],
            Client::MobileBrowser => vec![method("wap")],
            _ => Vec::new(),
        }
    }

    fn create(
        order: Order,
        method: String,
        return_url: String,
        _payer: Payer,
    ) -> Result<Action, Error> {
        let settings = settings()?;
        if order.price.currency != CNY {
            return Err(Error::Unsupported);
        }
        let (api, product) = match method.as_str() {
            "page" => ("alipay.trade.page.pay", "FAST_INSTANT_TRADE_PAY"),
            "wap" => ("alipay.trade.wap.pay", "QUICK_WAP_WAY"),
            _ => return Err(Error::Unsupported),
        };
        let mut biz = json!({
            "out_trade_no": order.number,
            "total_amount": gono_plugin_sdk::money::format(order.price.amount),
            "subject": cut(&order.description, 256),
            "product_code": product,
            "time_expire": time::format_plain(order.expires, time::CHINA),
        });
        if method == "wap" {
            biz["quit_url"] = json!(return_url);
        }
        let params = signed(&settings, api, &biz, Some(&return_url))?;
        let pairs: Vec<(&str, &str)> = params
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        Ok(Action::Redirect(format!(
            "{}?{}",
            settings.gateway,
            form::encode(&pairs)
        )))
    }

    fn notification(notification: NotificationRequest) -> Notified {
        let answer = |status: u16, body: &str| Answer {
            status,
            content_type: "text/plain; charset=utf-8".to_owned(),
            body: body.as_bytes().to_vec(),
            extra: String::new(),
        };
        match read_notification(&notification) {
            Ok(reports) => Notified {
                reports,
                purchases: Vec::new(),
                mandates: Vec::new(),
                answer: answer(200, "success"),
                extra: String::new(),
            },
            Err(message) => {
                gono_plugin_sdk::warn!("a notification is refused: {message}");
                gono_plugin_sdk::payment::notified(answer(400, "fail"))
            }
        }
    }

    fn query(order: Order) -> Result<Report, Error> {
        let settings = settings()?;
        let answer = call(
            &settings,
            "alipay.trade.query",
            &json!({"out_trade_no": order.number}),
        )?;
        if answer.sub_code() == Some("ACQ.TRADE_NOT_EXIST") {
            return Ok(pending(&order));
        }
        let trade = refused(answer)?;
        Ok(trade_report(&trade, None).unwrap_or_else(|| pending(&order)))
    }

    fn close(order: Order) -> Result<(), Error> {
        let settings = settings()?;
        let answer = call(
            &settings,
            "alipay.trade.close",
            &json!({"out_trade_no": order.number}),
        )?;
        if answer.sub_code() == Some("ACQ.TRADE_NOT_EXIST") {
            return Ok(());
        }
        refused(answer).map(|_| ())
    }

    fn refund(order: Order, refund: RefundRequest) -> Result<Report, Error> {
        let settings = settings()?;
        if refund.amount.currency != CNY {
            return Err(Error::Unsupported);
        }
        let answer = call(
            &settings,
            "alipay.trade.refund",
            &json!({
                "out_trade_no": order.number,
                "refund_amount": gono_plugin_sdk::money::format(refund.amount.amount),
                "out_request_no": refund.number,
                "refund_reason": cut(&refund.reason, 256),
            }),
        )?;
        let refunded = refused(answer)?;
        // A request sent again under its number answers as the first did, without changing
        // the money again (`fund_change` is `N` then): refunded either way.
        let trade = refunded["trade_no"].as_str().unwrap_or_default();
        Ok(Report {
            order: order.number,
            kind: ReportKind::Refunded,
            channel_ref: Some(refund_ref(trade, &refund.number)),
            amount: Some(refund.amount),
            at: refunded["gmt_refund_pay"]
                .as_str()
                .and_then(|at| time::parse_plain(at, time::CHINA)),
            refund: Some(refund.number),
            fee: None,
            tax: None,
            extra: String::new(),
        })
    }
}

gono_plugin_sdk::export_payment!(Alipay);

/// The channel's ID of a refund: Alipay has none of its own, so the trade and the request's
/// number.
fn refund_ref(trade: &str, number: &str) -> String {
    format!("{trade}/{number}")
}

/// At most `max` characters of `text`.
fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The parameters of a request of `api` with `biz`, signed, sorted by name.
fn signed(
    settings: &Settings,
    api: &str,
    biz: &Value,
    return_url: Option<&str>,
) -> Result<Vec<(String, String)>, Error> {
    let mut params: Vec<(String, String)> = vec![
        ("app_id".into(), settings.app_id.clone()),
        ("method".into(), api.into()),
        ("format".into(), "JSON".into()),
        ("charset".into(), "utf-8".into()),
        ("sign_type".into(), "RSA2".into()),
        (
            "timestamp".into(),
            time::format_plain(gono_plugin_sdk::now(), time::CHINA),
        ),
        ("version".into(), "1.0".into()),
        (
            "notify_url".into(),
            format!(
                "{}/gono/v1/payments/{}/notify",
                context::base_url(),
                context::id()
            ),
        ),
        ("biz_content".into(), biz.to_string()),
    ];
    if let Some(url) = return_url {
        params.push(("return_url".into(), url.into()));
    }
    if let (Some(app), Some(root)) = (&settings.app_cert_sn, &settings.alipay_root_cert_sn) {
        params.push(("app_cert_sn".into(), app.clone()));
        params.push(("alipay_root_cert_sn".into(), root.clone()));
    }
    params.sort();
    let signature = crypto::sign(
        "app",
        &SignatureAlgorithm::RsaPkcs1Sha256,
        content(&params).as_bytes(),
    )
    .map_err(|err| transient(format!("cannot sign with key `app`: {err:?}")))?;
    params.push(("sign".into(), base64_encode(&signature)));
    params.sort();
    Ok(params)
}

/// What is signed of `params` (sorted): `name=value` joined by `&`, the values as they are,
/// without the empty ones.
fn content(params: &[(String, String)]) -> String {
    params
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Whether `signature` (Base64) is Alipay's of `data`.
fn verify(data: &[u8], signature: &str) -> Result<(), String> {
    let signature = base64_decode(signature).ok_or("the signature is not Base64")?;
    match crypto::verify(
        &PublicKey::Named("alipay".to_owned()),
        &SignatureAlgorithm::RsaPkcs1Sha256,
        data,
        &signature,
    ) {
        Ok(true) => Ok(()),
        Ok(false) => Err("the signature does not verify".to_owned()),
        Err(err) => Err(format!("cannot verify with key `alipay`: {err:?}")),
    }
}

/// An answer of the gateway, verified: the object of `<api>_response` (or `error_response`).
struct Answered {
    body: Value,
}

impl Answered {
    fn sub_code(&self) -> Option<&str> {
        self.body["sub_code"].as_str()
    }
}

/// Calls `api` with `biz` and verifies the signature of the answer.
fn call(settings: &Settings, api: &str, biz: &Value) -> Result<Answered, Error> {
    let params = signed(settings, api, biz, None)?;
    let pairs: Vec<(&str, &str)> = params
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let response = http::send(&http::Request {
        method: HttpMethod::Post,
        url: settings.gateway.clone(),
        headers: vec![(
            "content-type".to_owned(),
            "application/x-www-form-urlencoded;charset=utf-8".to_owned(),
        )],
        body: form::encode(&pairs).into_bytes(),
        extra: String::new(),
    })
    .map_err(|err| transient(format!("Alipay cannot be reached: {err:?}")))?;
    if response.status != 200 {
        return Err(transient(format!("Alipay answered {}", response.status)));
    }
    let text = String::from_utf8(response.body)
        .map_err(|_| transient("Alipay's answer is not UTF-8".to_owned()))?;
    let name = format!("{}_response", api.replace('.', "_"));
    let (raw, signature) = match (member(&text, &name), member(&text, "error_response")) {
        (Some(raw), _) | (None, Some(raw)) => (raw, member_string(&text, "sign")),
        (None, None) => return Err(transient("Alipay's answer is not one".to_owned())),
    };
    let body: Value = serde_json::from_str(raw)
        .map_err(|_| transient("Alipay's answer is not JSON".to_owned()))?;
    match signature {
        Some(signature) => verify(raw.as_bytes(), &signature).map_err(transient)?,
        // Alipay leaves some errors of the gateway unsigned; they are refusals only.
        None if body["code"] != "10000" => {}
        None => return Err(transient("Alipay's answer is not signed".to_owned())),
    }
    Ok(Answered { body })
}

/// The answer's object if its `code` is `10000`, else the refusal (or, for a busy system,
/// the failure, tried again).
fn refused(answer: Answered) -> Result<Value, Error> {
    if answer.body["code"] == "10000" {
        return Ok(answer.body);
    }
    let code = answer
        .sub_code()
        .or_else(|| answer.body["code"].as_str())
        .unwrap_or("UNKNOWN")
        .to_owned();
    let message = answer.body["sub_msg"]
        .as_str()
        .or_else(|| answer.body["msg"].as_str())
        .unwrap_or_default()
        .to_owned();
    if code == "ACQ.SYSTEM_ERROR" || answer.body["code"] == "20000" {
        return Err(transient(format!("Alipay answered {code}: {message}")));
    }
    Err(Error::Refused(Refusal { code, message }))
}

/// The raw JSON text of the value of member `name` of the top-level object of `text`, as it
/// was signed.
fn member<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let bytes = text.as_bytes();
    let mut i = skip_space(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_space(bytes, i);
        if bytes.get(i) == Some(&b'}') {
            return None;
        }
        let key_end = string_end(bytes, i)?;
        let key: String = serde_json::from_str(&text[i..key_end]).ok()?;
        i = skip_space(bytes, key_end);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        let start = skip_space(bytes, i + 1);
        let end = value_end(bytes, start)?;
        if key == name {
            return Some(&text[start..end]);
        }
        i = skip_space(bytes, end);
        match bytes.get(i) {
            Some(b',') => i += 1,
            _ => return None,
        }
    }
}

/// The string value of member `name` of the top-level object of `text`.
fn member_string(text: &str, name: &str) -> Option<String> {
    serde_json::from_str(member(text, name)?).ok()
}

fn skip_space(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

/// The end of the string starting at `i`.
fn string_end(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    let mut j = i + 1;
    loop {
        match bytes.get(j)? {
            b'\\' => j += 2,
            b'"' => return Some(j + 1),
            _ => j += 1,
        }
    }
}

/// The end of the JSON value starting at `i`.
fn value_end(bytes: &[u8], i: usize) -> Option<usize> {
    match bytes.get(i)? {
        b'"' => string_end(bytes, i),
        b'{' | b'[' => {
            let mut depth = 0_usize;
            let mut j = i;
            loop {
                match bytes.get(j)? {
                    b'"' => {
                        j = string_end(bytes, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        _ => {
            let mut j = i;
            while bytes
                .get(j)
                .is_some_and(|b| !matches!(b, b',' | b'}' | b']') && !b.is_ascii_whitespace())
            {
                j += 1;
            }
            (j > i).then_some(j)
        }
    }
}

/// Verifies and reads a notification (a form): its report, or why it is refused.
fn read_notification(notification: &NotificationRequest) -> Result<Vec<Report>, String> {
    let settings = settings().map_err(|err| format!("{err:?}"))?;
    let pairs = form::parse(&notification.body);
    let signature = form::get(&pairs, "sign").ok_or("not signed")?.to_owned();
    let mut signed: Vec<(String, String)> = pairs
        .iter()
        .filter(|(name, _)| name != "sign" && name != "sign_type")
        .cloned()
        .collect();
    signed.sort();
    verify(content(&signed).as_bytes(), &signature)?;
    if form::get(&pairs, "app_id") != Some(settings.app_id.as_str()) {
        return Err("another application's notification".to_owned());
    }
    let get = |name: &str| form::get(&pairs, name).filter(|value| !value.is_empty());
    let fields = json!({
        "out_trade_no": get("out_trade_no"),
        "trade_no": get("trade_no"),
        "trade_status": get("trade_status"),
        "total_amount": get("total_amount"),
        "send_pay_date": get("gmt_payment"),
    });
    // A refund's notification names the refund's request (`out_biz_no`) and the money refunded
    // in all (`refund_fee`).
    let refund = get("out_biz_no").filter(|_| get("refund_fee").is_some());
    Ok(trade_report(&fields, refund).into_iter().collect())
}

/// A pending report of `order`.
fn pending(order: &Order) -> Report {
    Report {
        order: order.number.clone(),
        kind: ReportKind::Pending,
        channel_ref: None,
        amount: None,
        at: None,
        refund: None,
        fee: None,
        tax: None,
        extra: String::new(),
    }
}

/// What a trade says (the answer of a query, or a notification), or, with `refund`, that the
/// refund of that request's number was made.
fn trade_report(trade: &Value, refund: Option<&str>) -> Option<Report> {
    let order = trade["out_trade_no"].as_str()?.to_owned();
    let reference = trade["trade_no"].as_str();
    if let Some(number) = refund {
        return Some(Report {
            order,
            kind: ReportKind::Refunded,
            channel_ref: reference.map(|trade| refund_ref(trade, number)),
            // `refund_fee` is all that was refunded of the trade, not this refund.
            amount: None,
            at: None,
            refund: Some(number.to_owned()),
            fee: None,
            tax: None,
            extra: String::new(),
        });
    }
    let kind = match trade["trade_status"].as_str()? {
        "TRADE_SUCCESS" | "TRADE_FINISHED" => ReportKind::Paid,
        "TRADE_CLOSED" => ReportKind::Closed,
        _ => ReportKind::Pending,
    };
    let paid = kind == ReportKind::Paid;
    Some(Report {
        order,
        kind,
        channel_ref: reference.map(str::to_owned),
        amount: paid
            .then(|| trade["total_amount"].as_str())
            .flatten()
            .and_then(gono_plugin_sdk::money::parse)
            .map(|amount| Money {
                amount,
                currency: CNY.to_owned(),
            }),
        at: trade["send_pay_date"]
            .as_str()
            .and_then(|at| time::parse_plain(at, time::CHINA)),
        refund: None,
        fee: None,
        tax: None,
        extra: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_are_cut_as_signed() {
        let text = r#"{"alipay_trade_query_response":{"code":"10000","msg":"Success","a":"x\"}y","b":[1,{"c":2}]},"sign":"c2ln","alipay_cert_sn":"9"}"#;
        assert_eq!(
            member(text, "alipay_trade_query_response"),
            Some(r#"{"code":"10000","msg":"Success","a":"x\"}y","b":[1,{"c":2}]}"#)
        );
        assert_eq!(member_string(text, "sign").as_deref(), Some("c2ln"));
        assert_eq!(member(text, "nope"), None);
        assert_eq!(member("not json", "sign"), None);
    }

    #[test]
    fn signed_content_is_sorted_pairs() {
        let mut params = vec![
            ("b".to_owned(), "2".to_owned()),
            ("a".to_owned(), "1 &".to_owned()),
            ("c".to_owned(), String::new()),
        ];
        params.sort();
        assert_eq!(content(&params), "a=1 &&b=2");
    }

    #[test]
    fn trades_read() {
        let paid = trade_report(
            &json!({"out_trade_no": "G1", "trade_no": "2026", "trade_status": "TRADE_SUCCESS",
                    "total_amount": "98.00", "send_pay_date": "2026-12-08 10:30:00"}),
            None,
        )
        .unwrap();
        assert_eq!(paid.kind, ReportKind::Paid);
        assert_eq!(paid.amount.unwrap().amount, 9800);
        assert_eq!(paid.at, Some(1_796_697_000));
        let refunded = trade_report(
            &json!({"out_trade_no": "G1", "trade_no": "2026", "trade_status": "TRADE_SUCCESS"}),
            Some("R1"),
        )
        .unwrap();
        assert_eq!(refunded.kind, ReportKind::Refunded);
        assert_eq!(refunded.channel_ref.as_deref(), Some("2026/R1"));
        assert_eq!(cut("支付宝支付", 3), "支付宝");
    }
}
