//! WeChat Pay (微信支付), API v3: the official payment channel `builtin:wechat-pay`
//! (`docs/plugins.md`, "Official channels"). One-time payments in CNY:
//!
//! - **Native** (`native`, a QR code) in a computer's browser, and in a phone's browser unless
//!   H5 is on;
//! - **H5** (`h5`, WeChat's page) in a phone's browser, when the merchant has H5 payments
//!   (`h5 = true`);
//! - **JSAPI** (`jsapi`, the parameters of `wx.requestPayment`) in the mini program, with the
//!   mini program's AppID (`mini_program_appid`) and the payer's openid. WeChat's own browser
//!   gets no method: JSAPI there needs a 公众号's openid, which accounts do not have.
//!
//! Requests are signed with the merchant's API key (`WECHATPAY2-SHA256-RSA2048`, key
//! `merchant`); answers and notifications are verified with WeChat Pay's public key (key
//! `platform`, with `platform_key_id`), or, without `platform_key_id`, with the platform
//! certificates that `/v3/certificates` hands out, which the plugin keeps in its store.
//! Notifications are decrypted with the APIv3 key (key `api-v3`, AES-256-GCM).
//!
//! Auto-renewal (委托代扣) with `[payments.<id>.settings.papay]` and key `api-v2`: see
//! [`papay`].

mod papay;

use gono_plugin_sdk::{
    context,
    crypto::{self, AeadAlgorithm, PublicKey, Secret, SignatureAlgorithm},
    encoding::{base64_decode, base64_encode, hex_encode},
    http,
    payment::{
        Action, Answer, Channel, Error, Mandate, MandateReport, Method, MethodKind, MethodRequest,
        NotificationRequest, Notified, Order, Payer, RefundRequest, Report, ReportKind, Support,
        header, json_answer, method, permanent, transient,
    },
    random, store, time,
    types::{Client, Method as HttpMethod, Money, Refusal},
};
use serde::Deserialize;
use serde_json::{Value, json};

/// WeChat Pay's API.
const API: &str = "https://api.mch.weixin.qq.com";

/// The only currency of domestic payments.
const CNY: &str = "CNY";

/// How far the time of a notification may be from the server's, in seconds.
const SKEW: i64 = 300;

/// How long a platform certificate is kept before it is fetched again, in seconds.
const CERTIFICATES_FOR: i64 = 12 * 3600;

/// `[payments.<id>.settings]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The merchant's number (商户号).
    mchid: String,
    /// The AppID that Native and H5 payments are made for (a 公众号, 网站应用 or app bound to
    /// the merchant).
    #[serde(default)]
    appid: Option<String>,
    /// The mini program's AppID, for JSAPI in the mini program (`[wechat] appid`).
    #[serde(default)]
    mini_program_appid: Option<String>,
    /// The serial number of the merchant's API certificate (商户API证书序列号).
    serial_no: String,
    /// The ID of WeChat Pay's public key (`PUB_KEY_ID_...`): answers are verified with key
    /// `platform`. Without it, with the platform certificates.
    #[serde(default)]
    platform_key_id: Option<String>,
    /// H5 payments are open to the merchant: phones' browsers get WeChat's page.
    #[serde(default)]
    h5: bool,
    /// Auto-renewal (委托代扣), when the merchant has it: the template and how API v2
    /// requests are signed.
    #[serde(default)]
    papay: Option<papay::Papay>,
    /// The API's origin, for tests.
    #[serde(default = "api")]
    api: String,
}

fn api() -> String {
    API.to_owned()
}

fn settings() -> Result<Settings, Error> {
    gono_plugin_sdk::settings()
        .map_err(|err| permanent(format!("the settings are not valid: {err}")))
}

struct WeChatPay;

impl Channel for WeChatPay {
    fn supports() -> Support {
        Support {
            receipts: false,
            mandates: settings().is_ok_and(|settings| settings.papay.is_some()),
            bills: settings().is_ok_and(|settings| {
                settings
                    .papay
                    .as_ref()
                    .is_some_and(|papay| papay.bills_plan_id.is_some())
            }),
            extra: String::new(),
        }
    }

    fn methods(request: MethodRequest) -> Vec<Method> {
        let Ok(settings) = settings() else {
            return Vec::new();
        };
        let label = if request.language == "zh" {
            "微信支付"
        } else {
            "WeChat Pay"
        };
        let method = |id: &str, kind| method(id, kind, label);
        match request.client {
            Client::Browser if settings.appid.is_some() => vec![method("native", MethodKind::Qr)],
            Client::MobileBrowser if settings.appid.is_some() && settings.h5 => {
                vec![method("h5", MethodKind::Redirect)]
            }
            Client::MobileBrowser if settings.appid.is_some() => {
                vec![method("native", MethodKind::Qr)]
            }
            Client::WechatMiniProgram if settings.mini_program_appid.is_some() => {
                vec![method("jsapi", MethodKind::ClientCall)]
            }
            _ => Vec::new(),
        }
    }

    fn create(
        order: Order,
        method: String,
        return_url: String,
        payer: Payer,
    ) -> Result<Action, Error> {
        let settings = settings()?;
        if order.price.currency != CNY {
            return Err(Error::Unsupported);
        }
        let mut body = json!({
            "mchid": settings.mchid,
            "description": cut(&order.description, 127),
            "out_trade_no": order.number,
            "time_expire": time::format_rfc3339(order.expires, time::CHINA),
            "notify_url": notify_url(),
            "amount": {"total": order.price.amount, "currency": CNY},
        });
        let path = match method.as_str() {
            "native" | "h5" => {
                let Some(appid) = &settings.appid else {
                    return Err(Error::Unsupported);
                };
                body["appid"] = json!(appid);
                if method == "h5" {
                    body["scene_info"] = json!({
                        "payer_client_ip": payer.ip,
                        "h5_info": {"type": "Wap"},
                    });
                }
                format!("/v3/pay/transactions/{method}")
            }
            "jsapi" => {
                let (Some(appid), Some(openid)) =
                    (&settings.mini_program_appid, &payer.platform_id)
                else {
                    return Err(Error::Unsupported);
                };
                body["appid"] = json!(appid);
                body["payer"] = json!({"openid": openid});
                "/v3/pay/transactions/jsapi".to_owned()
            }
            _ => return Err(Error::Unsupported),
        };
        let answer = call(&settings, HttpMethod::Post, &path, Some(&body))?;
        let answer = refused(answer)?;
        match method.as_str() {
            "native" => answer["code_url"]
                .as_str()
                .map(|url| Action::Qr(url.to_owned()))
                .ok_or_else(|| transient("no code_url in the answer".to_owned())),
            "h5" => answer["h5_url"]
                .as_str()
                .map(|url| {
                    Action::Redirect(format!(
                        "{url}&redirect_url={}",
                        gono_plugin_sdk::form::encode_value(&return_url)
                    ))
                })
                .ok_or_else(|| transient("no h5_url in the answer".to_owned())),
            _ => {
                let prepay = answer["prepay_id"]
                    .as_str()
                    .ok_or_else(|| transient("no prepay_id in the answer".to_owned()))?;
                let appid = settings.mini_program_appid.as_deref().unwrap_or_default();
                let stamp = gono_plugin_sdk::now().to_string();
                let nonce = nonce();
                let package = format!("prepay_id={prepay}");
                let signature = sign(&format!("{appid}\n{stamp}\n{nonce}\n{package}\n"))?;
                Ok(Action::ClientCall(
                    json!({
                        "timeStamp": stamp,
                        "nonceStr": nonce,
                        "package": package,
                        "signType": "RSA",
                        "paySign": signature,
                    })
                    .to_string(),
                ))
            }
        }
    }

    fn notification(notification: NotificationRequest) -> Notified {
        // API v2's (auto-renewal) are XML.
        if notification.body.trim_ascii_start().starts_with(b"<") {
            return match settings() {
                Ok(settings) => papay::notification(&settings, &notification.body),
                Err(err) => gono_plugin_sdk::payment::notified(json_answer(
                    500,
                    &json!({"code": "FAIL", "message": format!("{err:?}")}),
                )),
            };
        }
        match read_notification(&notification) {
            Ok(reports) => Notified {
                reports,
                purchases: Vec::new(),
                mandates: Vec::new(),
                answer: Answer {
                    status: 204,
                    content_type: String::new(),
                    body: Vec::new(),
                    extra: String::new(),
                },
                extra: String::new(),
            },
            Err((status, message)) => {
                gono_plugin_sdk::warn!("a notification is refused: {message}");
                gono_plugin_sdk::payment::notified(json_answer(
                    status,
                    &json!({"code": "FAIL", "message": message}),
                ))
            }
        }
    }

    fn query(order: Order) -> Result<Report, Error> {
        let settings = settings()?;
        if order.mandate.is_some() {
            return papay::query(&settings, &order);
        }
        let path = format!(
            "/v3/pay/transactions/out-trade-no/{}?mchid={}",
            order.number, settings.mchid
        );
        let answer = call(&settings, HttpMethod::Get, &path, None)?;
        if answer.status == 404 && answer.code() == Some("ORDER_NOT_EXIST") {
            return Ok(pending(&order));
        }
        Ok(transaction(&refused(answer)?).unwrap_or_else(|| pending(&order)))
    }

    fn close(order: Order) -> Result<(), Error> {
        let settings = settings()?;
        // A charge cannot be closed: it is over unless WeChat still works on it or it is paid.
        if order.mandate.is_some() {
            return match papay::query(&settings, &order)?.kind {
                ReportKind::Paid => Err(Error::Refused(Refusal {
                    code: "ORDERPAID".to_owned(),
                    message: "the charge is paid".to_owned(),
                })),
                ReportKind::Pending => Err(Error::Refused(Refusal {
                    code: "ACCEPT".to_owned(),
                    message: "WeChat Pay still works on the charge".to_owned(),
                })),
                _ => Ok(()),
            };
        }
        let path = format!("/v3/pay/transactions/out-trade-no/{}/close", order.number);
        let answer = call(
            &settings,
            HttpMethod::Post,
            &path,
            Some(&json!({"mchid": settings.mchid})),
        )?;
        if answer.status == 404 && answer.code() == Some("ORDER_NOT_EXIST") {
            return Ok(());
        }
        refused(answer).map(|_| ())
    }

    fn refund(order: Order, refund: RefundRequest) -> Result<Report, Error> {
        let settings = settings()?;
        if refund.amount.currency != CNY {
            return Err(Error::Unsupported);
        }
        let body = json!({
            "out_trade_no": order.number,
            "out_refund_no": refund.number,
            "reason": cut(&refund.reason, 80),
            "notify_url": notify_url(),
            "amount": {
                "refund": refund.amount.amount,
                "total": order.price.amount,
                "currency": CNY,
            },
        });
        let answer = call(
            &settings,
            HttpMethod::Post,
            "/v3/refund/domestic/refunds",
            Some(&body),
        )?;
        let answer = refused(answer)?;
        Ok(refund_report(&order.number, &answer).unwrap_or(Report {
            order: order.number,
            kind: ReportKind::RefundPending,
            channel_ref: None,
            amount: None,
            at: None,
            refund: Some(refund.number),
            fee: None,
            tax: None,
            extra: String::new(),
        }))
    }

    fn mandate_create(
        mandate: Mandate,
        first: Option<Order>,
        method: Option<String>,
        return_url: String,
        payer: Payer,
    ) -> Result<Action, Error> {
        // WeChat Pay signs with its own page whatever the buyer chose to pay with.
        let _ = method;
        papay::create(&settings()?, mandate, first, return_url, payer)
    }

    fn mandate_notice(mandate: Mandate, order: Order) -> Result<Option<i64>, Error> {
        papay::notice(&settings()?, mandate, order)
    }

    fn mandate_charge(mandate: Mandate, order: Order) -> Result<Report, Error> {
        papay::charge(&settings()?, mandate, order)
    }

    fn mandate_query(mandate: Mandate) -> Result<Option<MandateReport>, Error> {
        papay::mandate_query(&settings()?, mandate)
    }

    fn mandate_cancel(mandate: Mandate) -> Result<(), Error> {
        papay::cancel(&settings()?, mandate)
    }
}

gono_plugin_sdk::export_payment!(WeChatPay);

/// Where WeChat Pay sends notifications: the server's notify route of this channel.
fn notify_url() -> String {
    format!(
        "{}/gono/v1/payments/{}/notify",
        context::base_url(),
        context::id()
    )
}

/// At most `max` bytes of `text`, cut at a character.
fn cut(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// A random string of 32 hex digits.
fn nonce() -> String {
    hex_encode(&random::get_bytes(16)).to_uppercase()
}

/// `message` signed with the merchant's key, in Base64.
fn sign(message: &str) -> Result<String, Error> {
    crypto::sign(
        "merchant",
        &SignatureAlgorithm::RsaPkcs1Sha256,
        message.as_bytes(),
    )
    .map(|signature| base64_encode(&signature))
    .map_err(|err| transient(format!("cannot sign with key `merchant`: {err:?}")))
}

/// An answer of the API, verified.
struct Answered {
    status: u16,
    body: Value,
}

impl Answered {
    fn code(&self) -> Option<&str> {
        self.body["code"].as_str()
    }
}

/// Sends a signed request to the API and verifies the answer's signature.
fn call(
    settings: &Settings,
    method: HttpMethod,
    path: &str,
    body: Option<&Value>,
) -> Result<Answered, Error> {
    let body = body.map(Value::to_string).unwrap_or_default();
    let verb = match method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        _ => return Err(Error::Unsupported),
    };
    let stamp = gono_plugin_sdk::now();
    let nonce = nonce();
    let signature = sign(&format!("{verb}\n{path}\n{stamp}\n{nonce}\n{body}\n"))?;
    let mut headers = vec![
        (
            "authorization".to_owned(),
            format!(
                "WECHATPAY2-SHA256-RSA2048 mchid=\"{}\",nonce_str=\"{nonce}\",signature=\"{signature}\",timestamp=\"{stamp}\",serial_no=\"{}\"",
                settings.mchid, settings.serial_no
            ),
        ),
        ("accept".to_owned(), "application/json".to_owned()),
        ("user-agent".to_owned(), "gono-cloud".to_owned()),
    ];
    if !body.is_empty() {
        headers.push(("content-type".to_owned(), "application/json".to_owned()));
    }
    if let Some(key_id) = &settings.platform_key_id {
        headers.push(("wechatpay-serial".to_owned(), key_id.clone()));
    }
    let response = http::send(&http::Request {
        method,
        url: format!("{}{path}", settings.api.trim_end_matches('/')),
        headers,
        body: body.into_bytes(),
        extra: String::new(),
    })
    .map_err(|err| transient(format!("WeChat Pay cannot be reached: {err:?}")))?;
    // Answers of 5xx may come from a proxy, unsigned; others are signed.
    if response.status >= 500 {
        return Err(transient(format!(
            "WeChat Pay answered {}",
            response.status
        )));
    }
    let signed = Signed {
        timestamp: response_header(&response, "wechatpay-timestamp"),
        nonce: response_header(&response, "wechatpay-nonce"),
        signature: response_header(&response, "wechatpay-signature"),
        serial: response_header(&response, "wechatpay-serial"),
        body: &response.body,
    };
    verify(settings, &signed).map_err(transient)?;
    let body = if response.body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&response.body)
            .map_err(|err| transient(format!("WeChat Pay's answer is not JSON: {err}")))?
    };
    Ok(Answered {
        status: response.status,
        body,
    })
}

/// The body of a successful answer, or the refusal of a failed one: 4xx answers carry
/// `{code, message}`, which the engine shows; the codes of a busy or broken system fail, to be
/// tried again.
fn refused(answer: Answered) -> Result<Value, Error> {
    if (200..300).contains(&answer.status) {
        return Ok(answer.body);
    }
    let code = answer.code().unwrap_or("UNKNOWN").to_owned();
    let message = answer.body["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    match code.as_str() {
        "SYSTEM_ERROR" | "SYSTEMERROR" | "FREQUENCY_LIMITED" | "NOT_ENOUGH" | "BANKERROR" => {
            Err(transient(format!("WeChat Pay answered {code}: {message}")))
        }
        _ => Err(Error::Refused(Refusal { code, message })),
    }
}

fn response_header<'a>(response: &'a http::Response, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// A signed answer or notification.
struct Signed<'a> {
    timestamp: Option<&'a str>,
    nonce: Option<&'a str>,
    signature: Option<&'a str>,
    serial: Option<&'a str>,
    body: &'a [u8],
}

/// Verifies the signature of an answer or a notification with WeChat Pay's public key or
/// the platform certificate it names.
fn verify(settings: &Settings, signed: &Signed<'_>) -> Result<(), String> {
    let (Some(timestamp), Some(nonce), Some(signature), Some(serial)) = (
        signed.timestamp,
        signed.nonce,
        signed.signature,
        signed.serial,
    ) else {
        return Err("the answer is not signed".to_owned());
    };
    let signature = base64_decode(signature).ok_or("the signature is not Base64")?;
    let mut message = format!("{timestamp}\n{nonce}\n").into_bytes();
    message.extend_from_slice(signed.body);
    message.push(b'\n');
    let key = match &settings.platform_key_id {
        Some(key_id) if key_id == serial => PublicKey::Named("platform".to_owned()),
        Some(_) => return Err(format!("signed by an unknown key {serial}")),
        None => PublicKey::Pem(platform_certificate(settings, serial)?),
    };
    match crypto::verify(
        &key,
        &SignatureAlgorithm::RsaPkcs1Sha256,
        &message,
        &signature,
    ) {
        Ok(true) => Ok(()),
        Ok(false) => Err("the signature does not verify".to_owned()),
        Err(err) => Err(format!("cannot verify the signature: {err:?}")),
    }
}

/// The platform certificate of serial `serial`, as PEM: from the store, or fetched from
/// `/v3/certificates` (whose answer it verifies), decrypted with the APIv3 key.
fn platform_certificate(settings: &Settings, serial: &str) -> Result<String, String> {
    let key = format!("certificate/{serial}");
    if let Ok(Some(pem)) = store::get(&key) {
        return String::from_utf8(pem).map_err(|_| "a stored certificate is broken".to_owned());
    }
    let path = "/v3/certificates";
    let stamp = gono_plugin_sdk::now();
    let nonce = nonce();
    let signature =
        sign(&format!("GET\n{path}\n{stamp}\n{nonce}\n\n")).map_err(|err| format!("{err:?}"))?;
    let response = http::send(&http::Request {
        method: HttpMethod::Get,
        url: format!("{}{path}", settings.api.trim_end_matches('/')),
        headers: vec![
            (
                "authorization".to_owned(),
                format!(
                    "WECHATPAY2-SHA256-RSA2048 mchid=\"{}\",nonce_str=\"{nonce}\",signature=\"{signature}\",timestamp=\"{stamp}\",serial_no=\"{}\"",
                    settings.mchid, settings.serial_no
                ),
            ),
            ("accept".to_owned(), "application/json".to_owned()),
            ("user-agent".to_owned(), "gono-cloud".to_owned()),
        ],
        body: Vec::new(),
        extra: String::new(),
    })
    .map_err(|err| format!("cannot fetch the platform certificates: {err:?}"))?;
    if response.status != 200 {
        return Err(format!(
            "cannot fetch the platform certificates: {}",
            response.status
        ));
    }
    let listed: Value = serde_json::from_slice(&response.body)
        .map_err(|_| "the platform certificates are not JSON".to_owned())?;
    let mut found = None;
    for entry in listed["data"].as_array().into_iter().flatten() {
        let (Some(number), Some(sealed)) = (
            entry["serial_no"].as_str(),
            entry.get("encrypt_certificate"),
        ) else {
            continue;
        };
        let Ok(pem) = decrypt(sealed) else {
            continue;
        };
        let Ok(pem) = String::from_utf8(pem) else {
            continue;
        };
        let _ = store::put(
            &format!("certificate/{number}"),
            pem.as_bytes(),
            Some(stamp + CERTIFICATES_FOR),
        );
        if number == serial {
            found = Some(pem);
        }
    }
    let Some(pem) = found else {
        return Err(format!("no platform certificate {serial}"));
    };
    // The list itself is signed by one of the certificates it lists.
    let mut message = format!(
        "{}\n{}\n",
        response_header(&response, "wechatpay-timestamp").unwrap_or_default(),
        response_header(&response, "wechatpay-nonce").unwrap_or_default()
    )
    .into_bytes();
    message.extend_from_slice(&response.body);
    message.push(b'\n');
    let signer = response_header(&response, "wechatpay-serial").unwrap_or_default();
    let signer_pem = if signer == serial {
        pem.clone()
    } else {
        store::get(&format!("certificate/{signer}"))
            .ok()
            .flatten()
            .and_then(|pem| String::from_utf8(pem).ok())
            .ok_or("the platform certificates are signed by none of them")?
    };
    let signature = response_header(&response, "wechatpay-signature")
        .and_then(base64_decode)
        .ok_or("the platform certificates are not signed")?;
    match crypto::verify(
        &PublicKey::Pem(signer_pem),
        &SignatureAlgorithm::RsaPkcs1Sha256,
        &message,
        &signature,
    ) {
        Ok(true) => Ok(pem),
        _ => {
            let _ = store::delete(&format!("certificate/{serial}"));
            Err("the platform certificates' signature does not verify".to_owned())
        }
    }
}

/// Decrypts an `encrypt_certificate` or a notification's `resource` with the APIv3 key.
fn decrypt(sealed: &Value) -> Result<Vec<u8>, String> {
    if sealed["algorithm"] != "AEAD_AES_256_GCM" {
        return Err("an unknown algorithm".to_owned());
    }
    let nonce = sealed["nonce"].as_str().ok_or("no nonce")?;
    let aad = sealed["associated_data"].as_str().unwrap_or_default();
    let ciphertext = sealed["ciphertext"]
        .as_str()
        .and_then(base64_decode)
        .ok_or("no ciphertext")?;
    crypto::aead_decrypt(
        &Secret::Named("api-v3".to_owned()),
        &AeadAlgorithm::Aes256Gcm,
        nonce.as_bytes(),
        aad.as_bytes(),
        &ciphertext,
    )
    .map_err(|err| format!("cannot decrypt with key `api-v3`: {err:?}"))
}

/// Verifies, decrypts and reads a notification: its reports, or the status and message of
/// the refusal.
fn read_notification(notification: &NotificationRequest) -> Result<Vec<Report>, (u16, String)> {
    let settings = settings().map_err(|err| (500, format!("{err:?}")))?;
    let signed = Signed {
        timestamp: header(notification, "wechatpay-timestamp"),
        nonce: header(notification, "wechatpay-nonce"),
        signature: header(notification, "wechatpay-signature"),
        serial: header(notification, "wechatpay-serial"),
        body: &notification.body,
    };
    let sent = signed
        .timestamp
        .and_then(|stamp| stamp.parse::<i64>().ok())
        .ok_or((401, "no time".to_owned()))?;
    if (gono_plugin_sdk::now() - sent).abs() > SKEW {
        return Err((
            401,
            "the notification is too old or from the future".to_owned(),
        ));
    }
    verify(&settings, &signed).map_err(|message| (401, message))?;
    let body: Value =
        serde_json::from_slice(&notification.body).map_err(|_| (400, "not JSON".to_owned()))?;
    let plain = decrypt(&body["resource"]).map_err(|message| (400, message))?;
    let resource: Value =
        serde_json::from_slice(&plain).map_err(|_| (400, "the resource is not JSON".to_owned()))?;
    if resource["mchid"]
        .as_str()
        .is_some_and(|mchid| mchid != settings.mchid)
    {
        return Err((400, "another merchant's notification".to_owned()));
    }
    let event = body["event_type"].as_str().unwrap_or_default();
    let report = if event.starts_with("TRANSACTION.") {
        transaction(&resource)
    } else if event.starts_with("REFUND.") {
        resource["out_trade_no"]
            .as_str()
            .and_then(|order| refund_report(order, &resource))
    } else {
        None
    };
    Ok(report.into_iter().collect())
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

/// What a transaction (the answer of a query, or a notification's resource) says.
fn transaction(transaction: &Value) -> Option<Report> {
    let order = transaction["out_trade_no"].as_str()?.to_owned();
    let kind = match transaction["trade_state"].as_str()? {
        // A refund later leaves the trade `REFUND`: it was paid.
        "SUCCESS" | "REFUND" => ReportKind::Paid,
        "CLOSED" | "REVOKED" => ReportKind::Closed,
        _ => ReportKind::Pending,
    };
    let paid = kind == ReportKind::Paid;
    Some(Report {
        order,
        kind,
        channel_ref: transaction["transaction_id"].as_str().map(str::to_owned),
        amount: paid
            .then(|| {
                Some(Money {
                    amount: transaction["amount"]["total"].as_i64()?,
                    currency: transaction["amount"]["currency"]
                        .as_str()
                        .unwrap_or(CNY)
                        .to_owned(),
                })
            })
            .flatten(),
        at: transaction["success_time"]
            .as_str()
            .and_then(time::parse_rfc3339),
        refund: None,
        fee: None,
        tax: None,
        extra: String::new(),
    })
}

/// What a refund (the answer of a refund, or a notification's resource) of `order` says.
fn refund_report(order: &str, refund: &Value) -> Option<Report> {
    let status = refund["status"]
        .as_str()
        .or_else(|| refund["refund_status"].as_str())?;
    let kind = match status {
        "SUCCESS" => ReportKind::Refunded,
        "PROCESSING" => ReportKind::RefundPending,
        "CLOSED" | "ABNORMAL" => ReportKind::RefundFailed,
        _ => return None,
    };
    Some(Report {
        order: order.to_owned(),
        kind,
        channel_ref: refund["refund_id"].as_str().map(str::to_owned),
        amount: refund["amount"]["refund"].as_i64().map(|amount| Money {
            amount,
            currency: refund["amount"]["currency"]
                .as_str()
                .unwrap_or(CNY)
                .to_owned(),
        }),
        at: refund["success_time"]
            .as_str()
            .and_then(time::parse_rfc3339),
        refund: refund["out_refund_no"].as_str().map(str::to_owned),
        fee: None,
        tax: None,
        extra: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_cut_at_characters() {
        assert_eq!(cut("微信支付", 7), "微信");
        assert_eq!(cut("abc", 127), "abc");
    }

    #[test]
    fn transactions_and_refunds_read() {
        let paid = transaction(&json!({
            "out_trade_no": "G1ABCDEFGH",
            "transaction_id": "4200000001",
            "trade_state": "SUCCESS",
            "success_time": "2026-12-08T10:30:00+08:00",
            "amount": {"total": 9800, "currency": "CNY"},
        }))
        .unwrap();
        assert_eq!(paid.kind, ReportKind::Paid);
        assert_eq!(paid.amount.unwrap().amount, 9800);
        assert_eq!(paid.at, Some(1_796_697_000));
        let open = transaction(&json!({"out_trade_no": "G1", "trade_state": "NOTPAY"})).unwrap();
        assert_eq!(open.kind, ReportKind::Pending);
        assert!(open.amount.is_none());
        let refunded = refund_report(
            "G1",
            &json!({"refund_id": "5030", "out_refund_no": "R1", "status": "SUCCESS",
                    "amount": {"refund": 100, "total": 9800, "currency": "CNY"}}),
        )
        .unwrap();
        assert_eq!(refunded.kind, ReportKind::Refunded);
        assert_eq!(refunded.refund.as_deref(), Some("R1"));
        assert_eq!(
            refund_report("G1", &json!({"refund_status": "ABNORMAL"}))
                .unwrap()
                .kind,
            ReportKind::RefundFailed
        );
    }
}
