//! Auto-renewal (委托代扣, `[payments.<id>.settings.papay]`): WeChat Pay's periodic deductions
//! for directly connected merchants, which are API v2 (XML, signed with the API v2 key, key
//! `api-v2`), and their pre-debit notices (预扣费通知), which are API v3.
//!
//! - **Signing.** While paying the first period (支付中签约, `/pay/contractorder`): a QR code
//!   (`NATIVE`) in a computer's browser, WeChat's page (`MWEB`) in a phone's browser with H5,
//!   and `wx.requestPayment` (`JSAPI`) in the mini program. Signing alone (for a trial that
//!   needs it): WeChat's signing mini program (`wx.navigateToMiniProgram`) from the mini
//!   program, WeChat's signing page in WeChat's own browser (`/papay/entrustweb`) and in a
//!   phone's browser with H5 (`/papay/h5entrustweb`). A computer's browser cannot sign alone.
//!   The contract code is the mandate's number, the request serial its ID, and the account
//!   WeChat shows (`contract_display_account`) the mandate's number too.
//! - **Charging.** Before each charge the buyer is told (`/v3/papay/contracts/{id}/notify`,
//!   between 07:00 and 22:00 China time); the charge is made from the second day after
//!   (`/pay/pappayapply`, trade type `PAP`). WeChat accepts it and reports the result later
//!   (notification, `/pay/orderquery`).
//! - **Mandates of bills** (`MandateKind::Bills`, D42) are signed alone with `bills_plan_id`, a
//!   template whose deductions vary (非固定金额), and each charge is one postpaid bill's amount,
//!   never above the mandate's price, the cap. Without `bills_plan_id` the channel signs none.
//! - **Where a mandate stands**: `/papay/querycontract`; **cancelling**: `/papay/deletecontract`.
//! - **Notifications** of signing, cancelling, charges and payments come as XML signed with
//!   the API v2 key, to the channel's notify route like the others.

use std::collections::BTreeMap;

use gono_plugin_sdk::{
    crypto::{self, KeyedDigestAlgorithm, Secret},
    encoding::hex_encode,
    form, http,
    payment::{
        Action, Answer, Error, Mandate, MandateKind, MandateReport, MandateReportKind, Notified,
        Order, Payer, Report, ReportKind, transient,
    },
    store, time,
    types::{Client, Method as HttpMethod, Money, Refusal},
};
use serde::Deserialize;
use serde_json::json;

use crate::{CNY, Settings, cut, nonce, notify_url};

/// The AppID of WeChat's signing mini program.
const SIGNING_APP: &str = "wxbd687630cd02ce1d";

/// How many days a notice lets the charge run (1 to 3).
const NOTICE_DAYS: i64 = 3;

/// `[payments.<id>.settings.papay]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Papay {
    /// The ID of the auto-renewal template (模板ID) of the merchant platform.
    pub plan_id: String,
    /// The ID of a template whose deductions vary (非固定金额), for mandates that pay postpaid
    /// bills; without it the channel signs none (`supports().bills` is false).
    #[serde(default)]
    pub bills_plan_id: Option<String>,
    /// How API v2 requests are signed with key `api-v2`: `HMAC-SHA256` (the default) or
    /// `MD5`.
    #[serde(default = "hmac_sha256")]
    pub sign_type: String,
}

fn hmac_sha256() -> String {
    "HMAC-SHA256".to_owned()
}

impl Papay {
    fn algorithm(&self) -> Result<KeyedDigestAlgorithm, Error> {
        match self.sign_type.as_str() {
            "HMAC-SHA256" => Ok(KeyedDigestAlgorithm::HmacSha256),
            "MD5" => Ok(KeyedDigestAlgorithm::Md5),
            other => Err(transient(format!("papay.sign_type {other} is not known"))),
        }
    }
}

/// The settings and their papay part, or `unsupported` without it.
fn papay(settings: &Settings) -> Result<&Papay, Error> {
    settings.papay.as_ref().ok_or(Error::Unsupported)
}

/// The template `mandate` is signed with: the one of bills for a mandate of bills (which
/// needs one), else the template of renewals.
fn plan_id(papay: &Papay, mandate: &Mandate) -> Result<String, Error> {
    match mandate.kind {
        MandateKind::Renewal => Ok(papay.plan_id.clone()),
        MandateKind::Bills => papay.bills_plan_id.clone().ok_or(Error::Unsupported),
        MandateKind::Other(_) => Err(Error::Unsupported),
    }
}

// ---------------------------------------------------------------------------------------------
// API v2: XML and signatures
// ---------------------------------------------------------------------------------------------

/// The fields of a flat `<xml>` document of API v2, without CDATA and entities.
pub(crate) fn read_xml(text: &str) -> Option<BTreeMap<String, String>> {
    let body = text.trim();
    // No declarations or DTDs: API v2 sends none, and nothing is resolved here anyway.
    if body.contains("<!DOCTYPE") || body.contains("<!ENTITY") {
        return None;
    }
    let inner = body.strip_prefix("<xml>")?.strip_suffix("</xml>")?;
    let mut fields = BTreeMap::new();
    let mut rest = inner.trim_start();
    while !rest.is_empty() {
        let open = rest.strip_prefix('<')?;
        let end = open.find('>')?;
        let name = &open[..end];
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        let after = &open[end + 1..];
        let close = format!("</{name}>");
        let stop = after.find(&close)?;
        let raw = &after[..stop];
        let value = match raw.strip_prefix("<![CDATA[") {
            Some(data) => data.strip_suffix("]]>")?.to_owned(),
            None => unescape(raw),
        };
        fields.insert(name.to_owned(), value);
        rest = after[stop + close.len()..].trim_start();
    }
    Some(fields)
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// `fields` as an `<xml>` document, each value in CDATA.
pub(crate) fn write_xml(fields: &BTreeMap<String, String>) -> String {
    let mut out = String::from("<xml>");
    for (name, value) in fields {
        out.push_str(&format!(
            "<{name}><![CDATA[{}]]></{name}>",
            value.replace("]]>", "]]]]><![CDATA[>")
        ));
    }
    out.push_str("</xml>");
    out
}

/// The API v2 signature of `fields` (all but `sign`, the empty ones left out, by name):
/// `stringA&key=<api-v2>` digested, in upper-case hex.
pub(crate) fn v2_sign(
    fields: &BTreeMap<String, String>,
    algorithm: KeyedDigestAlgorithm,
) -> Result<String, Error> {
    let mut text: String = fields
        .iter()
        .filter(|(name, value)| *name != "sign" && !value.is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    text.push_str("&key=");
    crypto::keyed_digest(
        &Secret::Named("api-v2".to_owned()),
        &algorithm,
        text.as_bytes(),
    )
    .map(|digest| hex_encode(&digest).to_uppercase())
    .map_err(|err| transient(format!("cannot sign with key `api-v2`: {err:?}")))
}

/// Whether `fields` carry a valid API v2 signature (with their `sign_type`, if any).
fn v2_verifies(fields: &BTreeMap<String, String>, papay: &Papay) -> bool {
    let algorithm = match fields.get("sign_type").map(String::as_str) {
        Some("HMAC-SHA256") => KeyedDigestAlgorithm::HmacSha256,
        Some("MD5") => KeyedDigestAlgorithm::Md5,
        Some(_) => return false,
        None => match papay.algorithm() {
            Ok(algorithm) => algorithm,
            Err(_) => return false,
        },
    };
    match (fields.get("sign"), v2_sign(fields, algorithm)) {
        (Some(sign), Ok(expected)) => sign.eq_ignore_ascii_case(&expected),
        _ => false,
    }
}

/// `fields` with `sign_type` (unless MD5, the default) and `sign`.
fn signed(
    mut fields: BTreeMap<String, String>,
    papay: &Papay,
) -> Result<BTreeMap<String, String>, Error> {
    let algorithm = papay.algorithm()?;
    if papay.sign_type != "MD5" {
        fields.insert("sign_type".to_owned(), papay.sign_type.clone());
    }
    let sign = v2_sign(&fields, algorithm)?;
    fields.insert("sign".to_owned(), sign);
    Ok(fields)
}

fn fields(pairs: &[(&str, String)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

/// Sends a signed API v2 request (`POST` of XML) and reads its answer: the fields of a
/// `SUCCESS` answer whose signature verifies, `Refused` with WeChat's code otherwise, `Failed`
/// when WeChat is busy or cannot be reached.
fn v2_post(
    settings: &Settings,
    papay: &Papay,
    path: &str,
    fields: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, Error> {
    let body = write_xml(&signed(fields, papay)?);
    let response = http::send(&http::Request {
        method: HttpMethod::Post,
        url: format!("{}{path}", settings.api.trim_end_matches('/')),
        headers: vec![
            (
                "content-type".to_owned(),
                "text/xml; charset=utf-8".to_owned(),
            ),
            ("user-agent".to_owned(), "gono-cloud".to_owned()),
        ],
        body: body.into_bytes(),
        extra: String::new(),
    })
    .map_err(|err| transient(format!("WeChat Pay cannot be reached: {err:?}")))?;
    v2_answer(papay, &response)
}

/// Reads an API v2 answer (see [`v2_post`]).
fn v2_answer(papay: &Papay, response: &http::Response) -> Result<BTreeMap<String, String>, Error> {
    if response.status != 200 {
        return Err(transient(format!(
            "WeChat Pay answered {}",
            response.status
        )));
    }
    let text = String::from_utf8_lossy(&response.body);
    let answer =
        read_xml(&text).ok_or_else(|| transient("WeChat Pay's answer is not XML".to_owned()))?;
    if answer.get("return_code").map(String::as_str) != Some("SUCCESS") {
        let message = answer.get("return_msg").cloned().unwrap_or_default();
        return Err(transient(format!("WeChat Pay answered FAIL: {message}")));
    }
    if !v2_verifies(&answer, papay) {
        return Err(transient(
            "the signature of WeChat Pay's answer does not verify".to_owned(),
        ));
    }
    if answer.get("result_code").map(String::as_str) == Some("FAIL") {
        let code = answer
            .get("err_code")
            .cloned()
            .unwrap_or_else(|| "FAIL".to_owned());
        let message = answer.get("err_code_des").cloned().unwrap_or_default();
        return Err(match code.as_str() {
            "SYSTEMERROR" | "SYSTEM_ERROR" | "FREQUENCY_LIMITED" | "BANKERROR" => {
                transient(format!("WeChat Pay answered {code}: {message}"))
            }
            _ => Error::Refused(Refusal { code, message }),
        });
    }
    Ok(answer)
}

/// `yyyyMMddHHmmss` in China's time.
fn compact(secs: i64) -> String {
    time::format_plain(secs, time::CHINA)
        .chars()
        .filter(char::is_ascii_digit)
        .collect()
}

/// A `yyyyMMddHHmmss` or `yyyy-MM-dd HH:mm:ss` time of China's.
fn china_time(text: &str) -> Option<i64> {
    if text.len() == 14 && text.bytes().all(|b| b.is_ascii_digit()) {
        let plain = format!(
            "{}-{}-{} {}:{}:{}",
            &text[..4],
            &text[4..6],
            &text[6..8],
            &text[8..10],
            &text[10..12],
            &text[12..14]
        );
        return time::parse_plain(&plain, time::CHINA);
    }
    time::parse_plain(text, time::CHINA)
}

// ---------------------------------------------------------------------------------------------
// The AppID of a mandate
// ---------------------------------------------------------------------------------------------

/// The AppID a mandate is signed with, which its notices and charges name: kept in the
/// plugin's store at signing.
fn signed_appid(settings: &Settings, mandate: &Mandate) -> Option<String> {
    store::get(&format!("appid/{}", mandate.number))
        .ok()
        .flatten()
        .and_then(|appid| String::from_utf8(appid).ok())
        .or_else(|| settings.mini_program_appid.clone())
        .or_else(|| settings.appid.clone())
}

fn keep_appid(mandate: &Mandate, appid: &str) {
    if let Err(err) = store::put(&format!("appid/{}", mandate.number), appid.as_bytes(), None) {
        gono_plugin_sdk::warn!("cannot keep the AppID of a mandate: {err:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// The exports
// ---------------------------------------------------------------------------------------------

/// `mandate-create`.
pub(crate) fn create(
    settings: &Settings,
    mandate: Mandate,
    first: Option<Order>,
    return_url: String,
    payer: Payer,
) -> Result<Action, Error> {
    let papay = papay(settings)?;
    if mandate.price.currency != CNY {
        return Err(Error::Unsupported);
    }
    // A mandate of bills needs its template, and is signed alone.
    plan_id(papay, &mandate)?;
    if mandate.kind == MandateKind::Bills && first.is_some() {
        return Err(Error::Unsupported);
    }
    match first {
        Some(order) => pay_and_sign(settings, papay, &mandate, &order, &return_url, &payer),
        None => sign_only(settings, papay, &mandate, &payer),
    }
}

/// The fields every contract request names.
fn contract_fields(
    settings: &Settings,
    papay: &Papay,
    mandate: &Mandate,
) -> Vec<(&'static str, String)> {
    vec![
        ("mch_id", settings.mchid.clone()),
        // `create` refused a mandate without its template.
        ("plan_id", plan_id(papay, mandate).unwrap_or_default()),
        ("contract_code", mandate.number.clone()),
        ("request_serial", mandate.id.to_string()),
        ("contract_display_account", mandate.number.clone()),
    ]
}

/// 支付中签约: the first period paid and the contract signed at once.
fn pay_and_sign(
    settings: &Settings,
    papay: &Papay,
    mandate: &Mandate,
    order: &Order,
    return_url: &str,
    payer: &Payer,
) -> Result<Action, Error> {
    let (trade_type, appid) = match payer.client {
        Client::WechatMiniProgram => ("JSAPI", settings.mini_program_appid.clone()),
        Client::MobileBrowser if settings.h5 => ("MWEB", settings.appid.clone()),
        Client::Browser | Client::MobileBrowser => ("NATIVE", settings.appid.clone()),
        _ => return Err(Error::Unsupported),
    };
    let Some(appid) = appid else {
        return Err(Error::Unsupported);
    };
    if trade_type == "JSAPI" && payer.platform_id.is_none() {
        return Err(Error::Unsupported);
    }
    let mut pairs = vec![
        ("appid", appid.clone()),
        ("contract_appid", appid.clone()),
        ("contract_mchid", settings.mchid.clone()),
        ("nonce_str", nonce()),
        ("body", cut(&order.description, 128)),
        ("out_trade_no", order.number.clone()),
        ("total_fee", order.price.amount.to_string()),
        ("spbill_create_ip", payer.ip.clone()),
        ("time_expire", compact(order.expires)),
        ("notify_url", notify_url()),
        ("contract_notify_url", notify_url()),
        ("trade_type", trade_type.to_owned()),
        ("openid", payer.platform_id.clone().unwrap_or_default()),
    ];
    if trade_type == "NATIVE" {
        pairs.push(("product_id", order.number.clone()));
    }
    pairs.extend(contract_fields(settings, papay, mandate));
    let answer = v2_post(settings, papay, "/pay/contractorder", fields(&pairs))?;
    keep_appid(mandate, &appid);
    let get = |name: &str| {
        answer
            .get(name)
            .filter(|value| !value.is_empty())
            .cloned()
            .ok_or_else(|| transient(format!("no {name} in WeChat Pay's answer")))
    };
    match trade_type {
        "NATIVE" => Ok(Action::Qr(get("code_url")?)),
        "MWEB" => Ok(Action::Redirect(format!(
            "{}&redirect_url={}",
            get("mweb_url")?,
            form::encode_value(return_url)
        ))),
        _ => {
            let package = format!("prepay_id={}", get("prepay_id")?);
            let mut params = fields(&[
                ("appId", appid),
                ("timeStamp", gono_plugin_sdk::now().to_string()),
                ("nonceStr", nonce()),
                ("package", package),
                ("signType", papay.sign_type.clone()),
            ]);
            let sign = v2_sign(&params, papay.algorithm()?)?;
            params.remove("appId");
            params.insert("paySign".to_owned(), sign);
            Ok(Action::ClientCall(
                json!({ "requestPayment": params }).to_string(),
            ))
        }
    }
}

/// Signing alone: WeChat's signing mini program, or its signing page.
fn sign_only(
    settings: &Settings,
    papay: &Papay,
    mandate: &Mandate,
    payer: &Payer,
) -> Result<Action, Error> {
    let stamp = gono_plugin_sdk::now().to_string();
    match payer.client {
        Client::WechatMiniProgram => {
            let Some(appid) = settings.mini_program_appid.clone() else {
                return Err(Error::Unsupported);
            };
            let mut pairs = vec![
                ("appid", appid.clone()),
                ("notify_url", notify_url()),
                ("timestamp", stamp),
            ];
            pairs.extend(contract_fields(settings, papay, mandate));
            let data = signed(fields(&pairs), papay)?;
            keep_appid(mandate, &appid);
            Ok(Action::ClientCall(
                json!({
                    "navigateToMiniProgram": {
                        "appId": SIGNING_APP,
                        "path": "pages/index/index",
                        "extraData": data,
                    }
                })
                .to_string(),
            ))
        }
        Client::WechatBrowser | Client::MobileBrowser => {
            let Some(appid) = settings.appid.clone() else {
                return Err(Error::Unsupported);
            };
            let h5 = payer.client == Client::MobileBrowser;
            if h5 && !settings.h5 {
                return Err(Error::Unsupported);
            }
            let mut pairs = vec![
                ("appid", appid.clone()),
                ("notify_url", notify_url()),
                ("version", "1.0".to_owned()),
                ("timestamp", stamp),
            ];
            if h5 {
                pairs.push(("clientip", payer.ip.clone()));
            }
            pairs.extend(contract_fields(settings, papay, mandate));
            let query: Vec<(String, String)> = signed(fields(&pairs), papay)?.into_iter().collect();
            let query: Vec<(&str, &str)> = query
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            let api = settings.api.trim_end_matches('/');
            keep_appid(mandate, &appid);
            if !h5 {
                return Ok(Action::Redirect(format!(
                    "{api}/papay/entrustweb?{}",
                    form::encode(&query)
                )));
            }
            let response = http::send(&http::Request {
                method: HttpMethod::Get,
                url: format!("{api}/papay/h5entrustweb?{}", form::encode(&query)),
                headers: vec![("user-agent".to_owned(), "gono-cloud".to_owned())],
                body: Vec::new(),
                extra: String::new(),
            })
            .map_err(|err| transient(format!("WeChat Pay cannot be reached: {err:?}")))?;
            let answer = v2_answer(papay, &response)?;
            answer
                .get("redirect_url")
                .filter(|url| !url.is_empty())
                .map(|url| Action::Redirect(url.clone()))
                .ok_or_else(|| transient("no redirect_url in WeChat Pay's answer".to_owned()))
        }
        // No signing alone in a computer's browser.
        _ => Err(Error::Unsupported),
    }
}

/// `mandate-notice`: the pre-debit notice (API v3), between 07:00 and 22:00 China time; the
/// charge may be made from the start of the second day after.
pub(crate) fn notice(
    settings: &Settings,
    mandate: Mandate,
    order: Order,
) -> Result<Option<i64>, Error> {
    papay(settings)?;
    let Some(contract) = &mandate.channel_ref else {
        return Err(Error::Refused(Refusal {
            code: "CONTRACT_NOT_EXIST".to_owned(),
            message: "the mandate is not signed".to_owned(),
        }));
    };
    let now = gono_plugin_sdk::now();
    let local = now + i64::from(time::CHINA);
    let hour = local.rem_euclid(86_400) / 3600;
    if !(7..22).contains(&hour) {
        return Err(transient(
            "WeChat Pay takes notices from 07:00 to 22:00 China time".to_owned(),
        ));
    }
    let appid = signed_appid(settings, &mandate).ok_or(Error::Unsupported)?;
    let body = json!({
        "mchid": settings.mchid,
        "appid": appid,
        "deduct_duration": {"count": NOTICE_DAYS, "unit": "DAY"},
        "estimated_amount": {"amount": order.price.amount, "currency": CNY},
    });
    let path = format!(
        "/v3/papay/contracts/{}/notify",
        form::encode_value(contract)
    );
    let answer = crate::call(settings, HttpMethod::Post, &path, Some(&body))?;
    // Told already of this charge.
    if answer.code() == Some("RESOURCE_ALREADY_EXISTS") {
        return Ok(Some(second_day(now)));
    }
    crate::refused(answer)?;
    Ok(Some(second_day(now)))
}

/// The start of the second day after `now`, China time.
fn second_day(now: i64) -> i64 {
    let offset = i64::from(time::CHINA);
    let today = (now + offset).div_euclid(86_400) * 86_400 - offset;
    today + 2 * 86_400
}

/// `mandate-charge`: asks WeChat Pay to deduct `order` (`/pay/pappayapply`); WeChat accepts
/// it and reports the result later.
pub(crate) fn charge(settings: &Settings, mandate: Mandate, order: Order) -> Result<Report, Error> {
    let papay = papay(settings)?;
    let Some(contract) = mandate.channel_ref.clone() else {
        return Err(Error::Refused(Refusal {
            code: "CONTRACT_NOT_EXIST".to_owned(),
            message: "the mandate is not signed".to_owned(),
        }));
    };
    if order.price.currency != CNY {
        return Err(Error::Unsupported);
    }
    let appid = signed_appid(settings, &mandate).ok_or(Error::Unsupported)?;
    let pairs = vec![
        ("appid", appid),
        ("mch_id", settings.mchid.clone()),
        ("nonce_str", nonce()),
        ("body", cut(&order.description, 128)),
        ("out_trade_no", order.number.clone()),
        ("total_fee", order.price.amount.to_string()),
        ("notify_url", notify_url()),
        ("trade_type", "PAP".to_owned()),
        ("contract_id", contract),
    ];
    match v2_post(settings, papay, "/pay/pappayapply", fields(&pairs)) {
        Ok(_) => Ok(pending(&order)),
        // Taken before, or paid: the query says.
        Err(Error::Refused(refusal))
            if matches!(refusal.code.as_str(), "ORDER_ACCEPTED" | "ORDERPAID") =>
        {
            Ok(pending(&order))
        }
        Err(Error::Refused(refusal)) if refusal.code == "ORDERCLOSED" => Ok(Report {
            kind: ReportKind::Closed,
            ..pending(&order)
        }),
        Err(err) => Err(err),
    }
}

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

/// `query` of an order a mandate pays (`/pay/orderquery`).
pub(crate) fn query(settings: &Settings, order: &Order) -> Result<Report, Error> {
    let papay = papay(settings)?;
    let appid = settings
        .mini_program_appid
        .clone()
        .or_else(|| settings.appid.clone())
        .ok_or(Error::Unsupported)?;
    let pairs = vec![
        ("appid", appid),
        ("mch_id", settings.mchid.clone()),
        ("out_trade_no", order.number.clone()),
        ("nonce_str", nonce()),
    ];
    match v2_post(settings, papay, "/pay/orderquery", fields(&pairs)) {
        Ok(answer) => Ok(v2_trade(&answer).unwrap_or_else(|| pending(order))),
        Err(Error::Refused(refusal)) if refusal.code == "ORDERNOTEXIST" => Ok(pending(order)),
        Err(err) => Err(err),
    }
}

/// What an API v2 trade (an order query's answer, or a notification) says.
fn v2_trade(fields: &BTreeMap<String, String>) -> Option<Report> {
    let order = fields.get("out_trade_no")?.clone();
    let kind = match fields.get("trade_state").map(String::as_str) {
        Some("SUCCESS" | "REFUND") => ReportKind::Paid,
        Some("CLOSED" | "REVOKED" | "PAYERROR" | "PAY_FAIL") => ReportKind::Closed,
        Some(_) => ReportKind::Pending,
        // A payment's notification has no state: its result says.
        None => match fields.get("result_code").map(String::as_str) {
            Some("SUCCESS") => ReportKind::Paid,
            Some(_) => ReportKind::Closed,
            None => return None,
        },
    };
    let paid = kind == ReportKind::Paid;
    Some(Report {
        order,
        kind,
        channel_ref: fields.get("transaction_id").cloned(),
        amount: paid
            .then(|| {
                Some(Money {
                    amount: fields.get("total_fee")?.parse().ok()?,
                    currency: fields
                        .get("fee_type")
                        .cloned()
                        .unwrap_or_else(|| CNY.to_owned()),
                })
            })
            .flatten(),
        at: fields.get("time_end").and_then(|text| china_time(text)),
        refund: None,
        fee: None,
        tax: None,
        extra: String::new(),
    })
}

/// `mandate-query` (`/papay/querycontract`).
pub(crate) fn mandate_query(
    settings: &Settings,
    mandate: Mandate,
) -> Result<Option<MandateReport>, Error> {
    let papay = papay(settings)?;
    let appid = signed_appid(settings, &mandate).ok_or(Error::Unsupported)?;
    let pairs = vec![
        ("appid", appid),
        ("mch_id", settings.mchid.clone()),
        ("plan_id", plan_id(papay, &mandate)?),
        ("contract_code", mandate.number.clone()),
        ("version", "1.0".to_owned()),
    ];
    let answer = match v2_post(settings, papay, "/papay/querycontract", fields(&pairs)) {
        Ok(answer) => answer,
        // Not signed (yet).
        Err(Error::Refused(refusal))
            if matches!(
                refusal.code.as_str(),
                "CONTRACT_NOT_EXIST" | "CONTRACTNOTEXIST"
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let kind = match answer.get("contract_state").map(String::as_str) {
        Some("0") => MandateReportKind::Signed,
        Some("1") => MandateReportKind::Cancelled,
        _ => return Ok(None),
    };
    let at = match kind {
        MandateReportKind::Signed => answer.get("contract_signed_time"),
        _ => answer.get("contract_terminated_time"),
    }
    .and_then(|text| china_time(text))
    .unwrap_or_else(gono_plugin_sdk::now);
    Ok(Some(MandateReport {
        mandate: mandate.number,
        kind,
        channel_ref: answer.get("contract_id").cloned(),
        at,
        extra: String::new(),
    }))
}

/// `mandate-cancel` (`/papay/deletecontract`).
pub(crate) fn cancel(settings: &Settings, mandate: Mandate) -> Result<(), Error> {
    let papay = papay(settings)?;
    let appid = signed_appid(settings, &mandate).ok_or(Error::Unsupported)?;
    let mut pairs = vec![
        ("appid", appid),
        ("mch_id", settings.mchid.clone()),
        ("plan_id", plan_id(papay, &mandate)?),
        (
            "contract_termination_remark",
            "auto-renewal cancelled".to_owned(),
        ),
        ("version", "1.0".to_owned()),
    ];
    match &mandate.channel_ref {
        Some(contract) => pairs.push(("contract_id", contract.clone())),
        None => pairs.push(("contract_code", mandate.number.clone())),
    }
    match v2_post(settings, papay, "/papay/deletecontract", fields(&pairs)) {
        Ok(_) => Ok(()),
        // Gone already.
        Err(Error::Refused(refusal))
            if matches!(
                refusal.code.as_str(),
                "CONTRACT_NOT_EXIST" | "CONTRACTNOTEXIST" | "CONTRACT_TERMINATED"
            ) =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Reads an API v2 notification (XML): a contract signed or cancelled, a charge's result, or
/// a payment's.
pub(crate) fn notification(settings: &Settings, body: &[u8]) -> Notified {
    let answer = |ok: bool, message: &str| Answer {
        status: if ok { 200 } else { 400 },
        content_type: "text/xml; charset=utf-8".to_owned(),
        body: write_xml(&fields(&[
            (
                "return_code",
                if ok { "SUCCESS" } else { "FAIL" }.to_owned(),
            ),
            ("return_msg", message.to_owned()),
        ]))
        .into_bytes(),
        extra: String::new(),
    };
    let refused = |message: &str| {
        gono_plugin_sdk::warn!("a notification is refused: {message}");
        gono_plugin_sdk::payment::notified(answer(false, message))
    };
    let Ok(papay) = papay(settings) else {
        return refused("auto-renewal is not set up");
    };
    let Some(fields) = read_xml(&String::from_utf8_lossy(body)) else {
        return refused("not XML");
    };
    if fields
        .get("return_code")
        .is_some_and(|code| code != "SUCCESS")
    {
        return refused("not a success");
    }
    if !v2_verifies(&fields, papay) {
        return refused("the signature does not verify");
    }
    if fields
        .get("mch_id")
        .is_some_and(|mchid| *mchid != settings.mchid)
    {
        return refused("another merchant's notification");
    }
    let mut notified = Notified {
        reports: Vec::new(),
        purchases: Vec::new(),
        mandates: Vec::new(),
        answer: answer(true, "OK"),
        extra: String::new(),
    };
    if let Some(change) = fields.get("change_type") {
        let kind = match change.as_str() {
            "ADD" => MandateReportKind::Signed,
            "DELETE" => MandateReportKind::Cancelled,
            _ => return notified,
        };
        if let Some(code) = fields.get("contract_code") {
            notified.mandates.push(MandateReport {
                mandate: code.clone(),
                kind,
                channel_ref: fields.get("contract_id").cloned(),
                at: fields
                    .get("operate_time")
                    .and_then(|text| china_time(text))
                    .unwrap_or_else(gono_plugin_sdk::now),
                extra: String::new(),
            });
        }
        return notified;
    }
    // 支付中签约 reports the contract with the payment.
    if fields.get("contract_result_code").map(String::as_str) == Some("SUCCESS")
        && let Some(code) = fields.get("contract_code")
    {
        notified.mandates.push(MandateReport {
            mandate: code.clone(),
            kind: MandateReportKind::Signed,
            channel_ref: fields.get("contract_id").cloned(),
            at: fields
                .get("contract_signed_time")
                .and_then(|text| china_time(text))
                .unwrap_or_else(gono_plugin_sdk::now),
            extra: String::new(),
        });
    }
    notified.reports.extend(v2_trade(&fields));
    notified
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_reads_and_writes() {
        let text = "<xml><return_code><![CDATA[SUCCESS]]></return_code>\n<total_fee>9800</total_fee><body>a &amp; b</body></xml>";
        let fields = read_xml(text).unwrap();
        assert_eq!(fields["return_code"], "SUCCESS");
        assert_eq!(fields["total_fee"], "9800");
        assert_eq!(fields["body"], "a & b");
        let written = write_xml(&fields);
        assert_eq!(read_xml(&written).unwrap(), fields);
        assert!(read_xml("<!DOCTYPE x><xml></xml>").is_none());
        assert!(read_xml("<xml><a>1</b></xml>").is_none());
    }

    #[test]
    fn times_read() {
        assert_eq!(china_time("20261208103000"), Some(1_796_697_000));
        assert_eq!(china_time("2026-12-08 10:30:00"), Some(1_796_697_000));
        assert_eq!(compact(1_796_697_000), "20261208103000");
        // 10:30 on the 8th: from midnight on the 10th.
        assert_eq!(second_day(1_796_697_000), 1_796_832_000);
    }
}
