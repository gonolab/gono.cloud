//! The official payment channels (`builtin:wechat-pay`, `builtin:alipay`) against their
//! fixtures, which this test makes: from the documented shapes of the channels' requests,
//! answers and notifications, signed and encrypted with the test keys of
//! `crates/plugins/<channel>/fixtures/keys` (made with openssl; no merchant's). RSA PKCS#1 v1.5
//! signatures and AES-GCM with a fixed nonce are deterministic, so the fixtures are the same
//! every time: the test fails when the committed ones differ, and `GONO_WRITE_FIXTURES=1`
//! writes them again. Then it runs them as `gono-cloud plugin test` does and checks what a
//! fixture cannot: the signatures of the redirects and of the mini program's parameters.

#![cfg(feature = "runtime")]
#![recursion_limit = "512"]

use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gono_server_core::plugin_config::PluginRef;
use gono_server_plugins::fixture::{self, Fixture, Outcome};
use ring::{aead, rand::SystemRandom, signature};
use serde_json::{Value, json};
use x509_parser::prelude::FromDer as _;

/// 2026-12-08T10:30:00+08:00.
const NOW: i64 = 1_796_697_000;
const ORDER: &str = "G1ABCDEFGH";
const REFUND: &str = "R1ABCDEFGH";
const MCHID: &str = "1900000001";
const KEY_ID: &str = "PUB_KEY_ID_0000000000000001";
const CERT_SERIAL: &str = "5157F09EFDC096DE15EBE81A47057A7232F1B8E1";
const APP_ID: &str = "2021000000000001";

fn plugins_dir(channel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins")
        .join(channel)
}

/// The DER of the first PEM block of `path`.
fn pem_der(path: &Path) -> Vec<u8> {
    let text = std::fs::read_to_string(path).unwrap();
    let body: String = text
        .lines()
        .skip_while(|line| !line.starts_with("-----BEGIN"))
        .skip(1)
        .take_while(|line| !line.starts_with("-----END"))
        .collect();
    STANDARD.decode(body).unwrap()
}

/// `message` signed with the RSA key (PKCS#8 PEM) at `key`, in Base64.
fn rsa_sign(key: &Path, message: &[u8]) -> String {
    let pair = signature::RsaKeyPair::from_pkcs8(&pem_der(key)).unwrap();
    let mut out = vec![0; pair.public().modulus_len()];
    pair.sign(
        &signature::RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        message,
        &mut out,
    )
    .unwrap();
    STANDARD.encode(out)
}

/// Whether `signature` (Base64) is of `message` by the public key (SPKI PEM) at `key`.
fn rsa_verifies(key: &Path, message: &[u8], signature: &str) -> bool {
    let der = pem_der(key);
    let (_, spki) = x509_parser::x509::SubjectPublicKeyInfo::from_der(&der).unwrap();
    signature::UnparsedPublicKey::new(
        &signature::RSA_PKCS1_2048_8192_SHA256,
        spki.subject_public_key.data.as_ref(),
    )
    .verify(message, &STANDARD.decode(signature).unwrap())
    .is_ok()
}

/// `plain` sealed with AES-256-GCM, in Base64 (ciphertext and tag).
fn seal(key: &[u8], nonce: &[u8], aad: &[u8], plain: &[u8]) -> String {
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).unwrap());
    let mut data = plain.to_vec();
    key.seal_in_place_append_tag(
        aead::Nonce::try_assume_unique_for_key(nonce).unwrap(),
        aead::Aad::from(aad),
        &mut data,
    )
    .unwrap();
    STANDARD.encode(data)
}

fn order(amount: i64) -> Value {
    json!({
        "id": 1,
        "number": ORDER,
        "account": 42,
        "product": "example-app",
        "plan": "year",
        "description": "Example App · Yearly",
        "price": {"amount": amount, "currency": "CNY"},
        "created": NOW - 60,
        "expires": NOW + 1740,
        "channel-ref": null,
    })
}

/// The buyer, with its id on the client's platform (the mini program's openid).
fn payer(client: &str, platform_id: Option<&str>) -> Value {
    json!({"client": client, "ip": "203.0.113.7", "platform-id": platform_id, "language": "zh"})
}

/// Compares `made` with the committed fixture at `path` (or writes it), then runs it.
async fn check(channel: &str, name: &str, made: &Value) -> Vec<Outcome> {
    let dir = plugins_dir(channel).join("fixtures");
    let path = dir.join(name);
    let text = format!("{}\n", serde_json::to_string_pretty(made).unwrap());
    if std::env::var_os("GONO_WRITE_FIXTURES").is_some() {
        std::fs::write(&path, &text).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == text,
        "{} is not what the test makes: run the test with GONO_WRITE_FIXTURES=1",
        path.display()
    );
    let fixture: Fixture = serde_json::from_str(&committed).unwrap();
    let outcomes = fixture::run(&PluginRef::Builtin(channel.into()), &fixture, &dir)
        .await
        .unwrap();
    assert_eq!(outcomes.len(), fixture.calls.len());
    for (index, outcome) in outcomes.iter().enumerate() {
        assert_ne!(
            outcome.matched,
            Some(false),
            "{name} call {index} ({}): {}",
            outcome.call,
            outcome.output
        );
    }
    outcomes
}

// ---------------------------------------------------------------------------------------------
// WeChat Pay
// ---------------------------------------------------------------------------------------------

fn wechat_keys() -> PathBuf {
    plugins_dir("wechat-pay").join("fixtures/keys")
}

fn api_v3() -> Vec<u8> {
    let key = std::fs::read(wechat_keys().join("api-v3.key")).unwrap();
    key.strip_suffix(b"\n").unwrap_or(&key).to_vec()
}

/// WeChat Pay's signature headers of `body`, by `serial`, with the platform's key.
fn wechat_signed(body: &str, serial: &str, at: i64, nonce: &str) -> Value {
    let message = format!("{at}\n{nonce}\n{body}\n");
    let signature = rsa_sign(
        &wechat_keys().join("platform-private.pem"),
        message.as_bytes(),
    );
    json!([
        ["wechatpay-timestamp", at.to_string()],
        ["wechatpay-nonce", nonce],
        ["wechatpay-signature", signature],
        ["wechatpay-serial", serial],
    ])
}

/// A recorded exchange with an answer of WeChat Pay.
fn wechat_exchange(method: &str, path: &str, status: u16, body: &str, serial: &str) -> Value {
    json!({
        "request": {"method": method, "url": format!("https://api.mch.weixin.qq.com{path}")},
        "response": {
            "status": status,
            "headers": wechat_signed(body, serial, NOW, "ANSWERNONCE0001"),
            "body": body,
        },
    })
}

/// A notification of `event` with `resource` encrypted, signed at `at` (or with a forged
/// signature).
fn wechat_notification(event: &str, kind: &str, resource: &Value, at: i64, forged: bool) -> Value {
    let plain = resource.to_string();
    let body = json!({
        "id": format!("EV-{event}"),
        "create_time": "2026-12-08T10:30:00+08:00",
        "resource_type": "encrypt-resource",
        "event_type": event,
        "summary": "通知",
        "resource": {
            "original_type": kind,
            "algorithm": "AEAD_AES_256_GCM",
            "ciphertext": seal(&api_v3(), b"fixturenonce", kind.as_bytes(), plain.as_bytes()),
            "associated_data": kind,
            "nonce": "fixturenonce",
        },
    })
    .to_string();
    let mut headers = wechat_signed(&body, KEY_ID, at, "NOTIFYNONCE0001");
    if forged {
        headers[2][1] = json!(rsa_sign(
            &wechat_keys().join("merchant.pem"),
            b"something else"
        ));
    }
    json!({"headers": headers, "query": "", "body": body})
}

fn paid_transaction() -> Value {
    json!({
        "mchid": MCHID,
        "appid": "wx0000000000000001",
        "out_trade_no": ORDER,
        "transaction_id": "4200000001202612080000000001",
        "trade_type": "NATIVE",
        "trade_state": "SUCCESS",
        "trade_state_desc": "支付成功",
        "bank_type": "OTHERS",
        "success_time": "2026-12-08T10:29:30+08:00",
        "payer": {"openid": "oTEST0000000000000000000001"},
        "amount": {"total": 9800, "payer_total": 9800, "currency": "CNY", "payer_currency": "CNY"},
    })
}

fn wechat_fixture() -> Value {
    let query_path = format!("/v3/pay/transactions/out-trade-no/{ORDER}?mchid={MCHID}");
    let refund_success = json!({
        "refund_id": "50300000012026120800000000001",
        "out_refund_no": REFUND,
        "transaction_id": "4200000001202612080000000001",
        "out_trade_no": ORDER,
        "channel": "ORIGINAL",
        "status": "SUCCESS",
        "success_time": "2026-12-08T10:31:00+08:00",
        "create_time": "2026-12-08T10:30:40+08:00",
        "amount": {"total": 9800, "refund": 100, "payer_total": 9800, "payer_refund": 100,
                   "currency": "CNY"},
    });
    let refund_notice = json!({
        "mchid": MCHID,
        "out_trade_no": ORDER,
        "transaction_id": "4200000001202612080000000001",
        "out_refund_no": REFUND,
        "refund_id": "50300000012026120800000000001",
        "refund_status": "SUCCESS",
        "success_time": "2026-12-08T10:31:00+08:00",
        "user_received_account": "支付用户零钱",
        "amount": {"total": 9800, "refund": 100, "payer_total": 9800, "payer_refund": 100},
    });
    let mut forged = wechat_exchange(
        "get",
        &query_path,
        200,
        &paid_transaction().to_string(),
        KEY_ID,
    );
    forged["response"]["headers"][2][1] =
        json!(rsa_sign(&wechat_keys().join("merchant.pem"), b"forged"));
    json!({
        "world": "payment",
        "id": "wechat-pay",
        "now": NOW,
        "settings": {
            "mchid": MCHID,
            "appid": "wx0000000000000001",
            "mini_program_appid": "wx0000000000000002",
            "serial_no": "3775B6A45ACD588826D15E583A95F5DD00000001",
            "platform_key_id": KEY_ID,
            "h5": true,
        },
        "keys": {
            "merchant": "keys/merchant.pem",
            "platform": "keys/platform.pem",
            "api-v3": "keys/api-v3.key",
        },
        "http-hosts": ["api.mch.weixin.qq.com"],
        "http": [
            wechat_exchange("post", "/v3/pay/transactions/native", 200,
                r#"{"code_url":"weixin://wxpay/bizpayurl?pr=TESTONLY"}"#, KEY_ID),
            wechat_exchange("post", "/v3/pay/transactions/h5", 200,
                r#"{"h5_url":"https://wx.tenpay.com/cgi-bin/mmpayweb-bin/checkmweb?prepay_id=wx08103000TESTONLY&package=1"}"#, KEY_ID),
            wechat_exchange("post", "/v3/pay/transactions/jsapi", 200,
                r#"{"prepay_id":"wx08103000TESTONLY"}"#, KEY_ID),
            wechat_exchange("get", &query_path, 200, &paid_transaction().to_string(), KEY_ID),
            wechat_exchange("get", &query_path, 404,
                r#"{"code":"ORDER_NOT_EXIST","message":"订单不存在"}"#, KEY_ID),
            // An answer signed with a key that is not WeChat Pay's.
            forged,
            wechat_exchange("post", &format!("/v3/pay/transactions/out-trade-no/{ORDER}/close"),
                204, "", KEY_ID),
            wechat_exchange("post", "/v3/refund/domestic/refunds", 200,
                &json!({"refund_id": "50300000012026120800000000001", "out_refund_no": REFUND,
                        "status": "PROCESSING",
                        "amount": {"total": 9800, "refund": 100, "currency": "CNY"}}).to_string(),
                KEY_ID),
            wechat_exchange("post", "/v3/refund/domestic/refunds", 200,
                &refund_success.to_string(), KEY_ID),
            wechat_exchange("post", "/v3/refund/domestic/refunds", 400,
                r#"{"code":"INVALID_REQUEST","message":"订单已全额退款"}"#, KEY_ID),
        ],
        "calls": [
            {"call": "methods", "client": "browser", "language": "zh",
             "expect": [{"id": "native", "kind": "qr", "label": "微信支付"}]},
            {"call": "methods", "client": "mobile-browser", "language": "en",
             "expect": [{"id": "h5", "kind": "redirect", "label": "WeChat Pay"}]},
            {"call": "methods", "client": "wechat-browser", "language": "zh", "expect": []},
            {"call": "methods", "client": "wechat-mini-program", "language": "zh",
             "expect": [{"id": "jsapi", "kind": "client-call"}]},
            {"call": "create", "order": order(9800), "method": "native",
             "return-url": "https://cloud.example.com/account/orders/1?check=1",
             "payer": payer("browser", None),
             "expect": {"ok": {"qr": "weixin://wxpay/bizpayurl?pr=TESTONLY"}}},
            {"call": "create", "order": order(9800), "method": "h5",
             "return-url": "https://cloud.example.com/account/orders/1?check=1",
             "payer": payer("mobile-browser", None),
             "expect": {"ok": {"redirect": "https://wx.tenpay.com/cgi-bin/mmpayweb-bin/checkmweb?prepay_id=wx08103000TESTONLY&package=1&redirect_url=https%3A%2F%2Fcloud.example.com%2Faccount%2Forders%2F1%3Fcheck%3D1"}}},
            // Checked by the test: the parameters of wx.requestPayment and their signature.
            {"call": "create", "order": order(9800), "method": "jsapi",
             "return-url": "https://cloud.example.com/account/orders/1?check=1",
             "payer": payer("wechat-mini-program", Some("oTEST0000000000000000000001"))},
            {"call": "create", "order": {"id": 1, "number": ORDER, "account": 42,
                "product": "example-app", "plan": "year", "description": "x",
                "price": {"amount": 499, "currency": "USD"}, "created": NOW, "expires": NOW + 1800,
                "channel-ref": null},
             "method": "native", "return-url": "https://cloud.example.com/",
             "payer": payer("browser", None), "expect": {"err": "unsupported"}},
            {"call": "notification",
             "request": wechat_notification("TRANSACTION.SUCCESS", "transaction",
                &paid_transaction(), NOW - 5, false),
             "expect": {"reports": [{"order": ORDER, "kind": "paid",
                "channel-ref": "4200000001202612080000000001",
                "amount": {"amount": 9800, "currency": "CNY"}, "at": NOW - 30}],
                "answer": {"status": 204}}},
            {"call": "notification",
             "request": wechat_notification("TRANSACTION.SUCCESS", "transaction",
                &paid_transaction(), NOW - 5, true),
             "expect": {"reports": [], "answer": {"status": 401}}},
            {"call": "notification",
             "request": wechat_notification("TRANSACTION.SUCCESS", "transaction",
                &paid_transaction(), NOW - 3600, false),
             "expect": {"reports": [], "answer": {"status": 401}}},
            {"call": "notification",
             "request": wechat_notification("REFUND.SUCCESS", "refund", &refund_notice, NOW, false),
             "expect": {"reports": [{"order": ORDER, "kind": "refunded",
                "channel-ref": "50300000012026120800000000001", "refund": REFUND,
                "amount": {"amount": 100, "currency": "CNY"}}],
                "answer": {"status": 204}}},
            {"call": "query", "order": order(9800),
             "expect": {"ok": {"kind": "paid", "channel-ref": "4200000001202612080000000001",
                "amount": {"amount": 9800, "currency": "CNY"}}}},
            {"call": "query", "order": order(9800), "expect": {"ok": {"kind": "pending"}}},
            {"call": "query", "order": order(9800),
             "expect": {"err": {"failed": {"message": "the signature does not verify"}}}},
            {"call": "close", "order": order(9800), "expect": {"ok": null}},
            {"call": "refund", "order": order(9800),
             "refund": {"number": REFUND, "amount": {"amount": 100, "currency": "CNY"},
                        "reason": "asked by the buyer"},
             "expect": {"ok": {"kind": "refund-pending", "refund": REFUND}}},
            {"call": "refund", "order": order(9800),
             "refund": {"number": REFUND, "amount": {"amount": 100, "currency": "CNY"},
                        "reason": "asked by the buyer"},
             "expect": {"ok": {"kind": "refunded", "refund": REFUND,
                "channel-ref": "50300000012026120800000000001",
                "amount": {"amount": 100, "currency": "CNY"}}}},
            {"call": "refund", "order": order(9800),
             "refund": {"number": "R2ABCDEFGH", "amount": {"amount": 9800, "currency": "CNY"},
                        "reason": "again"},
             "expect": {"err": {"refused": {"code": "INVALID_REQUEST"}}}},
        ],
    })
}

/// Certificate mode: the answer is signed by a platform certificate, which the plugin fetches
/// from `/v3/certificates`, decrypts, and keeps.
fn wechat_certificate_fixture() -> Value {
    let query_path = format!("/v3/pay/transactions/out-trade-no/{ORDER}?mchid={MCHID}");
    let pem = std::fs::read_to_string(wechat_keys().join("platform-certificate.pem")).unwrap();
    let certificates = json!({
        "data": [{
            "serial_no": CERT_SERIAL,
            "effective_time": "2026-01-01T00:00:00+08:00",
            "expire_time": "2031-01-01T00:00:00+08:00",
            "encrypt_certificate": {
                "algorithm": "AEAD_AES_256_GCM",
                "nonce": "certificates",
                "associated_data": "certificate",
                "ciphertext": seal(&api_v3(), b"certificates", b"certificate", pem.as_bytes()),
            },
        }],
    })
    .to_string();
    json!({
        "world": "payment",
        "id": "wechat-pay",
        "now": NOW,
        "settings": {
            "mchid": MCHID,
            "appid": "wx0000000000000001",
            "serial_no": "3775B6A45ACD588826D15E583A95F5DD00000001",
        },
        "keys": {"merchant": "keys/merchant.pem", "api-v3": "keys/api-v3.key"},
        "http-hosts": ["api.mch.weixin.qq.com"],
        "http": [
            wechat_exchange("get", &query_path, 200, &paid_transaction().to_string(), CERT_SERIAL),
            wechat_exchange("get", "/v3/certificates", 200, &certificates, CERT_SERIAL),
            wechat_exchange("get", &query_path, 200, &paid_transaction().to_string(), CERT_SERIAL),
        ],
        "calls": [
            {"call": "query", "order": order(9800),
             "expect": {"ok": {"kind": "paid", "channel-ref": "4200000001202612080000000001"}}},
            // The certificate is kept: no second fetch.
            {"call": "query", "order": order(9800), "expect": {"ok": {"kind": "paid"}}},
        ],
    })
}

// --- Auto-renewal (委托代扣): API v2, XML signed with the API v2 key ---------------------------

const MANDATE: &str = "M7ABCDEFGH";
const CONTRACT: &str = "202612080000000000000001";
const NOTIFY: &str = "https://cloud.example.com/gono/v1/payments/wechat-pay/notify";

fn api_v2() -> Vec<u8> {
    std::fs::read(wechat_keys().join("api-v2.key")).unwrap()
}

/// The API v2 signature (HMAC-SHA256) of `fields`: all but `sign`, the empty ones left out,
/// by name, then `&key=<key>`.
fn v2_sign(fields: &[(&str, String)]) -> String {
    let mut sorted: Vec<&(&str, String)> = fields
        .iter()
        .filter(|(name, value)| *name != "sign" && !value.is_empty())
        .collect();
    sorted.sort_by_key(|(name, _)| *name);
    let mut text = sorted
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
        .into_bytes();
    text.extend_from_slice(b"&key=");
    text.extend_from_slice(&api_v2());
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &api_v2());
    ring::hmac::sign(&key, &text)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

/// `fields` signed (or with a forged signature), as API v2's XML.
fn v2_xml(fields: &[(&str, &str)], forged: bool) -> String {
    let mut owned: Vec<(&str, String)> = fields
        .iter()
        .map(|(name, value)| (*name, (*value).to_owned()))
        .collect();
    let sign = if forged {
        "0".repeat(64)
    } else {
        v2_sign(&owned)
    };
    owned.push(("sign", sign));
    let mut xml = String::from("<xml>");
    for (name, value) in &owned {
        xml.push_str(&format!("<{name}><![CDATA[{value}]]></{name}>"));
    }
    xml.push_str("</xml>");
    xml
}

/// A recorded exchange with an API v2 answer.
fn v2_exchange(method: &str, path: &str, fields: &[(&str, &str)], forged: bool) -> Value {
    json!({
        "request": {"method": method, "url": format!("https://api.mch.weixin.qq.com{path}")},
        "response": {"status": 200, "headers": [], "body": v2_xml(fields, forged)},
    })
}

/// A query component as the SDK's `form::encode` writes it.
fn form_part(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            b' ' => "+".to_owned(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The signed query of the signing page (`entrustweb`, or `h5entrustweb` with the client's
/// address), by name.
fn signing_query(h5: bool) -> String {
    let mut fields = vec![
        ("appid", "wx0000000000000001".to_owned()),
        ("contract_code", MANDATE.to_owned()),
        ("contract_display_account", MANDATE.to_owned()),
        ("mch_id", MCHID.to_owned()),
        ("notify_url", NOTIFY.to_owned()),
        ("plan_id", "12535".to_owned()),
        ("request_serial", "7".to_owned()),
        ("sign_type", "HMAC-SHA256".to_owned()),
        ("timestamp", NOW.to_string()),
        ("version", "1.0".to_owned()),
    ];
    if h5 {
        fields.push(("clientip", "203.0.113.7".to_owned()));
    }
    let sign = v2_sign(&fields);
    fields.push(("sign", sign));
    fields.sort_by_key(|(name, _)| *name);
    fields
        .iter()
        .map(|(name, value)| format!("{}={}", form_part(name), form_part(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn mandate(contract: Option<&str>) -> Value {
    json!({
        "id": 7,
        "number": MANDATE,
        "account": 42,
        "product": "example-app",
        "plan": "year",
        "description": "Example App · Yearly",
        "price": {"amount": 9800, "currency": "CNY"},
        "channel-ref": contract,
    })
}

/// A renewal order the mandate charges.
fn renewal_order() -> Value {
    let mut order = order(9800);
    order["mandate"] = json!(CONTRACT);
    order
}

/// A notification of API v2 (XML), signed or forged.
fn v2_notification(fields: &[(&str, &str)], forged: bool) -> Value {
    json!({
        "headers": [["content-type", "text/xml"]],
        "query": "",
        "body": v2_xml(fields, forged),
    })
}

fn wechat_papay_fixture() -> Value {
    let answer = |more: &[(&'static str, &'static str)]| {
        let mut fields = vec![
            ("return_code", "SUCCESS"),
            ("return_msg", "OK"),
            ("appid", "wx0000000000000001"),
            ("mch_id", MCHID),
            ("nonce_str", "ANSWERNONCE0001"),
            ("result_code", "SUCCESS"),
        ];
        for (name, value) in more {
            match fields.iter_mut().find(|(field, _)| field == name) {
                Some(field) => field.1 = value,
                None => fields.push((name, value)),
            }
        }
        fields
    };
    let paid = [
        ("out_trade_no", ORDER),
        ("transaction_id", "4200000002202612080000000002"),
        ("trade_state", "SUCCESS"),
        ("trade_type", "PAP"),
        ("total_fee", "9800"),
        ("fee_type", "CNY"),
        ("time_end", "20261208102930"),
        ("contract_id", CONTRACT),
    ];
    let signed = [
        ("return_code", "SUCCESS"),
        ("mch_id", MCHID),
        ("plan_id", "12535"),
        ("contract_code", MANDATE),
        ("contract_id", CONTRACT),
        ("openid", "oTEST0000000000000000000001"),
        ("request_serial", "7"),
        ("change_type", "ADD"),
        ("operate_time", "2026-12-08 10:29:00"),
        ("result_code", "SUCCESS"),
    ];
    let mut charged = answer(&[]);
    charged.extend_from_slice(&paid);
    json!({
        "world": "payment",
        "id": "wechat-pay",
        "now": NOW,
        "settings": {
            "mchid": MCHID,
            "appid": "wx0000000000000001",
            "mini_program_appid": "wx0000000000000002",
            "serial_no": "3775B6A45ACD588826D15E583A95F5DD00000001",
            "platform_key_id": KEY_ID,
            "h5": true,
            "papay": {"plan_id": "12535"},
        },
        "keys": {
            "merchant": "keys/merchant.pem",
            "platform": "keys/platform.pem",
            "api-v3": "keys/api-v3.key",
            "api-v2": "keys/api-v2.key",
        },
        "http-hosts": ["api.mch.weixin.qq.com"],
        "http": [
            v2_exchange("post", "/pay/contractorder", &answer(&[
                ("trade_type", "NATIVE"), ("prepay_id", "wx08103000PAPAYTEST"),
                ("code_url", "weixin://wxpay/bizpayurl?pr=PAPAYTEST")]), false),
            v2_exchange("post", "/pay/contractorder", &answer(&[
                ("trade_type", "JSAPI"), ("prepay_id", "wx08103000PAPAYTEST")]), false),
            v2_exchange("get", &format!("/papay/h5entrustweb?{}", signing_query(true)),
                &answer(&[("redirect_url",
                    "https://wx.tenpay.com/cgi-bin/mmpayweb-bin/h5entrust?token=PAPAYTEST")]),
                false),
            wechat_exchange("post", &format!("/v3/papay/contracts/{CONTRACT}/notify"), 204, "",
                KEY_ID),
            v2_exchange("post", "/pay/pappayapply", &answer(&[]), false),
            v2_exchange("post", "/pay/pappayapply", &answer(&[("result_code", "FAIL"),
                ("err_code", "NOTENOUGH"), ("err_code_des", "余额不足")]), false),
            v2_exchange("post", "/pay/orderquery", &charged, false),
            v2_exchange("post", "/papay/querycontract", &answer(&[
                ("plan_id", "12535"), ("contract_code", MANDATE), ("contract_id", CONTRACT),
                ("contract_state", "0"), ("contract_signed_time", "2026-12-08 10:29:00")]),
                false),
            v2_exchange("post", "/papay/querycontract", &answer(&[("result_code", "FAIL"),
                ("err_code", "CONTRACT_NOT_EXIST"), ("err_code_des", "签约协议不存在")]), false),
            v2_exchange("post", "/papay/deletecontract", &answer(&[
                ("plan_id", "12535"), ("contract_id", CONTRACT)]), false),
            // An answer whose signature is not by the API v2 key.
            v2_exchange("post", "/pay/orderquery", &charged, true),
        ],
        "calls": [
            {"call": "supports", "expect": {"receipts": false, "mandates": true}},
            {"call": "mandate-create", "mandate": mandate(None), "first": order(9800),
             "return-url": "https://cloud.example.com/account/orders/1?check=1",
             "payer": payer("browser", None),
             "expect": {"ok": {"qr": "weixin://wxpay/bizpayurl?pr=PAPAYTEST"}}},
            // Checked by the test: wx.requestPayment's parameters and their signature.
            {"call": "mandate-create", "mandate": mandate(None), "first": order(9800),
             "return-url": "https://cloud.example.com/account/orders/1?check=1",
             "payer": payer("wechat-mini-program", Some("oTEST0000000000000000000001"))},
            // Checked by the test: wx.navigateToMiniProgram's data and its signature.
            {"call": "mandate-create", "mandate": mandate(None), "first": null,
             "return-url": "https://cloud.example.com/account/purchase/example-app?renewal=7",
             "payer": payer("wechat-mini-program", Some("oTEST0000000000000000000001"))},
            {"call": "mandate-create", "mandate": mandate(None), "first": null,
             "return-url": "https://cloud.example.com/account/purchase/example-app?renewal=7",
             "payer": payer("wechat-browser", None),
             "expect": {"ok": {"redirect": format!(
                "https://api.mch.weixin.qq.com/papay/entrustweb?{}", signing_query(false))}}},
            {"call": "mandate-create", "mandate": mandate(None), "first": null,
             "return-url": "https://cloud.example.com/account/purchase/example-app?renewal=7",
             "payer": payer("mobile-browser", None),
             "expect": {"ok": {"redirect":
                "https://wx.tenpay.com/cgi-bin/mmpayweb-bin/h5entrust?token=PAPAYTEST"}}},
            {"call": "mandate-create", "mandate": mandate(None), "first": null,
             "return-url": "https://cloud.example.com/", "payer": payer("browser", None),
             "expect": {"err": "unsupported"}},
            // 10:30 China time: the charge from the 10th.
            {"call": "mandate-notice", "mandate": mandate(Some(CONTRACT)),
             "order": renewal_order(), "expect": {"ok": 1_796_832_000}},
            {"call": "mandate-charge", "mandate": mandate(Some(CONTRACT)),
             "order": renewal_order(), "expect": {"ok": {"order": ORDER, "kind": "pending"}}},
            {"call": "mandate-charge", "mandate": mandate(Some(CONTRACT)),
             "order": renewal_order(),
             "expect": {"err": {"refused": {"code": "NOTENOUGH", "message": "余额不足"}}}},
            {"call": "query", "order": renewal_order(),
             "expect": {"ok": {"kind": "paid", "channel-ref": "4200000002202612080000000002",
                "amount": {"amount": 9800, "currency": "CNY"}, "at": NOW - 30}}},
            {"call": "mandate-query", "mandate": mandate(None),
             "expect": {"ok": {"mandate": MANDATE, "kind": "signed", "channel-ref": CONTRACT,
                "at": NOW - 60}}},
            {"call": "mandate-query", "mandate": mandate(None), "expect": {"ok": null}},
            {"call": "mandate-cancel", "mandate": mandate(Some(CONTRACT)), "expect": {"ok": null}},
            {"call": "notification", "request": v2_notification(&signed, false),
             "expect": {"reports": [], "mandates": [{"mandate": MANDATE, "kind": "signed",
                "channel-ref": CONTRACT, "at": NOW - 60}], "answer": {"status": 200}}},
            {"call": "notification", "request": v2_notification(&{
                let mut fields = vec![("return_code", "SUCCESS"), ("result_code", "SUCCESS"),
                    ("appid", "wx0000000000000001"), ("mch_id", MCHID),
                    ("nonce_str", "NOTIFYNONCE0001")];
                fields.extend_from_slice(&paid);
                fields
             }, false),
             "expect": {"reports": [{"order": ORDER, "kind": "paid",
                "channel-ref": "4200000002202612080000000002",
                "amount": {"amount": 9800, "currency": "CNY"}}], "mandates": [],
                "answer": {"status": 200}}},
            {"call": "notification", "request": v2_notification(&signed, true),
             "expect": {"reports": [], "mandates": [], "answer": {"status": 400}}},
            {"call": "query", "order": renewal_order(),
             "expect": {"err": {"failed": {"message": "the signature of WeChat Pay's answer does not verify"}}}},
        ],
    })
}

/// The fields of a client call's JSON object `name` and whether their API v2 signature
/// (`sign_field`, over them and `extra`) verifies.
fn v2_call_verifies(params: &Value, sign_field: &str, extra: &[(&str, String)]) -> bool {
    let mut fields: Vec<(&str, String)> = extra.to_vec();
    let object = params.as_object().unwrap();
    for (name, value) in object {
        if name != sign_field {
            fields.push((name.as_str(), value.as_str().unwrap().to_owned()));
        }
    }
    params[sign_field].as_str() == Some(v2_sign(&fields).as_str())
}

#[tokio::test]
async fn wechat_pay_passes_its_fixtures() {
    let outcomes = check("wechat-pay", "wechat-pay.json", &wechat_fixture()).await;
    // The parameters of wx.requestPayment: the mini program's AppID, the prepay ID, and a
    // signature by the merchant's key.
    let call = outcomes[6].output["ok"]["client-call"].as_str().unwrap();
    let params: Value = serde_json::from_str(call).unwrap();
    assert_eq!(params["package"], "prepay_id=wx08103000TESTONLY");
    assert_eq!(params["signType"], "RSA");
    assert_eq!(params["timeStamp"], NOW.to_string());
    let message = format!(
        "wx0000000000000002\n{}\n{}\n{}\n",
        params["timeStamp"].as_str().unwrap(),
        params["nonceStr"].as_str().unwrap(),
        params["package"].as_str().unwrap()
    );
    assert!(rsa_verifies(
        &wechat_keys().join("merchant-public.pem"),
        message.as_bytes(),
        params["paySign"].as_str().unwrap()
    ));
    check(
        "wechat-pay",
        "wechat-pay-certificates.json",
        &wechat_certificate_fixture(),
    )
    .await;
    let outcomes = check(
        "wechat-pay",
        "wechat-pay-papay.json",
        &wechat_papay_fixture(),
    )
    .await;
    // Paying and signing in the mini program: wx.requestPayment's parameters, signed with the
    // API v2 key over the mini program's AppID too.
    let call: Value =
        serde_json::from_str(outcomes[2].output["ok"]["client-call"].as_str().unwrap()).unwrap();
    let params = &call["requestPayment"];
    assert_eq!(params["package"], "prepay_id=wx08103000PAPAYTEST");
    assert_eq!(params["signType"], "HMAC-SHA256");
    assert!(v2_call_verifies(
        params,
        "paySign",
        &[("appId", "wx0000000000000002".to_owned())]
    ));
    // Signing alone in the mini program: WeChat's signing mini program and its signed data.
    let call: Value =
        serde_json::from_str(outcomes[3].output["ok"]["client-call"].as_str().unwrap()).unwrap();
    let navigate = &call["navigateToMiniProgram"];
    assert_eq!(navigate["appId"], "wxbd687630cd02ce1d");
    let data = &navigate["extraData"];
    assert_eq!(data["appid"], "wx0000000000000002");
    assert_eq!(data["contract_code"], MANDATE);
    assert_eq!(data["notify_url"], NOTIFY);
    assert_eq!(data["timestamp"], NOW.to_string());
    assert!(v2_call_verifies(data, "sign", &[]));
}

// ---------------------------------------------------------------------------------------------
// Alipay
// ---------------------------------------------------------------------------------------------

fn alipay_keys() -> PathBuf {
    plugins_dir("alipay").join("fixtures/keys")
}

/// An answer of the gateway: `{"<name>": <inner>, "sign": ...}`, signed over `inner` as it is
/// written.
fn alipay_answer(name: &str, inner: &str, forged: bool) -> String {
    let key = if forged {
        "app.pem"
    } else {
        "alipay-private.pem"
    };
    let signature = rsa_sign(&alipay_keys().join(key), inner.as_bytes());
    format!(r#"{{"{name}":{inner},"sign":"{signature}"}}"#)
}

fn alipay_exchange(body: String) -> Value {
    json!({
        "request": {"method": "post", "url": "https://openapi.alipay.com/gateway.do"},
        "response": {"status": 200, "headers": [["content-type", "text/html;charset=utf-8"]],
                     "body": body},
    })
}

/// A notification: the form `fields`, signed as Alipay signs (sorted, without `sign` and
/// `sign_type`).
fn alipay_notification(fields: &[(&str, &str)], forged: bool) -> Value {
    let mut sorted: Vec<(&str, &str)> = fields.to_vec();
    sorted.sort();
    let content = sorted
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    let key = if forged {
        "app.pem"
    } else {
        "alipay-private.pem"
    };
    let signature = rsa_sign(&alipay_keys().join(key), content.as_bytes());
    let mut all: Vec<(&str, &str)> = fields.to_vec();
    all.push(("sign_type", "RSA2"));
    all.push(("sign", &signature));
    let body: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(all)
        .finish();
    json!({
        "headers": [["content-type", "application/x-www-form-urlencoded; charset=utf-8"]],
        "query": "",
        "body": body,
    })
}

fn paid_fields() -> Vec<(&'static str, &'static str)> {
    vec![
        ("gmt_create", "2026-12-08 10:29:00"),
        ("charset", "utf-8"),
        ("seller_email", "seller@example.com"),
        ("subject", "Example App · Yearly"),
        ("buyer_id", "2088000000000001"),
        ("invoice_amount", "98.00"),
        ("notify_id", "2026120800222102930000000001"),
        (
            "fund_bill_list",
            r#"[{"amount":"98.00","fundChannel":"ALIPAYACCOUNT"}]"#,
        ),
        ("notify_type", "trade_status_sync"),
        ("trade_status", "TRADE_SUCCESS"),
        ("receipt_amount", "98.00"),
        ("app_id", APP_ID),
        ("buyer_pay_amount", "98.00"),
        ("seller_id", "2088000000000002"),
        ("gmt_payment", "2026-12-08 10:29:30"),
        ("notify_time", "2026-12-08 10:29:31"),
        ("version", "1.0"),
        ("out_trade_no", ORDER),
        ("total_amount", "98.00"),
        ("trade_no", "2026120822001400000000000001"),
        ("auth_app_id", APP_ID),
        ("point_amount", "0.00"),
    ]
}

fn alipay_query_inner() -> String {
    json!({
        "code": "10000",
        "msg": "Success",
        "buyer_logon_id": "tes***@example.com",
        "buyer_pay_amount": "98.00",
        "buyer_user_id": "2088000000000001",
        "invoice_amount": "98.00",
        "out_trade_no": ORDER,
        "point_amount": "0.00",
        "receipt_amount": "98.00",
        "send_pay_date": "2026-12-08 10:29:30",
        "total_amount": "98.00",
        "trade_no": "2026120822001400000000000001",
        "trade_status": "TRADE_SUCCESS",
    })
    .to_string()
}

fn alipay_fixture() -> Value {
    let mut refund_fields: Vec<(&str, &str)> = paid_fields();
    refund_fields.retain(|(name, _)| *name != "notify_id");
    refund_fields.extend([
        ("notify_id", "2026120800222103100000000002"),
        ("out_biz_no", REFUND),
        ("refund_fee", "1.00"),
        ("gmt_refund", "2026-12-08 10:31:00.000"),
    ]);
    json!({
        "world": "payment",
        "id": "alipay",
        "now": NOW,
        "settings": {"app_id": APP_ID},
        "keys": {"app": "keys/app.pem", "alipay": "keys/alipay.pem"},
        "http-hosts": ["openapi.alipay.com"],
        "http": [
            alipay_exchange(alipay_answer("alipay_trade_query_response", &alipay_query_inner(), false)),
            alipay_exchange(alipay_answer("alipay_trade_query_response",
                r#"{"code":"40004","msg":"Business Failed","sub_code":"ACQ.TRADE_NOT_EXIST","sub_msg":"交易不存在","out_trade_no":"G1ABCDEFGH"}"#, false)),
            alipay_exchange(alipay_answer("alipay_trade_query_response", &alipay_query_inner(), true)),
            alipay_exchange(alipay_answer("alipay_trade_close_response",
                r#"{"code":"10000","msg":"Success","out_trade_no":"G1ABCDEFGH","trade_no":"2026120822001400000000000001"}"#, false)),
            alipay_exchange(alipay_answer("alipay_trade_refund_response",
                r#"{"code":"10000","msg":"Success","buyer_logon_id":"tes***@example.com","fund_change":"Y","gmt_refund_pay":"2026-12-08 10:31:00","out_trade_no":"G1ABCDEFGH","refund_fee":"1.00","trade_no":"2026120822001400000000000001"}"#, false)),
            alipay_exchange(alipay_answer("alipay_trade_refund_response",
                r#"{"code":"40004","msg":"Business Failed","sub_code":"ACQ.TRADE_STATUS_ERROR","sub_msg":"交易状态不合法"}"#, false)),
        ],
        "calls": [
            {"call": "methods", "client": "browser", "language": "zh",
             "expect": [{"id": "page", "kind": "redirect", "label": "支付宝"}]},
            {"call": "methods", "client": "mobile-browser", "language": "en",
             "expect": [{"id": "wap", "kind": "redirect", "label": "Alipay"}]},
            {"call": "methods", "client": "wechat-browser", "language": "zh", "expect": []},
            {"call": "methods", "client": "wechat-mini-program", "language": "zh", "expect": []},
            // Checked by the test: the gateway's URL and its signature.
            {"call": "create", "order": order(9800), "method": "page",
             "return-url": "https://cloud.example.com/account/orders/1?check=1",
             "payer": payer("browser", None)},
            {"call": "create", "order": order(9800), "method": "wap",
             "return-url": "https://cloud.example.com/account/orders/1?check=1",
             "payer": payer("mobile-browser", None)},
            {"call": "notification", "request": alipay_notification(&paid_fields(), false),
             "expect": {"reports": [{"order": ORDER, "kind": "paid",
                "channel-ref": "2026120822001400000000000001",
                "amount": {"amount": 9800, "currency": "CNY"}, "at": NOW - 30}],
                "answer": {"status": 200, "body": "success"}}},
            {"call": "notification", "request": alipay_notification(&paid_fields(), true),
             "expect": {"reports": [], "answer": {"status": 400, "body": "fail"}}},
            {"call": "notification", "request": alipay_notification(&refund_fields, false),
             "expect": {"reports": [{"order": ORDER, "kind": "refunded",
                "channel-ref": "2026120822001400000000000001/R1ABCDEFGH", "refund": REFUND,
                "amount": null}],
                "answer": {"status": 200, "body": "success"}}},
            {"call": "query", "order": order(9800),
             "expect": {"ok": {"kind": "paid", "channel-ref": "2026120822001400000000000001",
                "amount": {"amount": 9800, "currency": "CNY"}, "at": NOW - 30}}},
            {"call": "query", "order": order(9800), "expect": {"ok": {"kind": "pending"}}},
            {"call": "query", "order": order(9800),
             "expect": {"err": {"failed": {"message": "the signature does not verify"}}}},
            {"call": "close", "order": order(9800), "expect": {"ok": null}},
            {"call": "refund", "order": order(9800),
             "refund": {"number": REFUND, "amount": {"amount": 100, "currency": "CNY"},
                        "reason": "asked by the buyer"},
             "expect": {"ok": {"kind": "refunded", "refund": REFUND,
                "channel-ref": "2026120822001400000000000001/R1ABCDEFGH",
                "amount": {"amount": 100, "currency": "CNY"}, "at": NOW + 60}}},
            {"call": "refund", "order": order(9800),
             "refund": {"number": "R2ABCDEFGH", "amount": {"amount": 9800, "currency": "CNY"},
                        "reason": "again"},
             "expect": {"err": {"refused": {"code": "ACQ.TRADE_STATUS_ERROR"}}}},
        ],
    })
}

/// Certificate mode: the requests carry the certificates' SNs, and Alipay's answers are
/// verified with its public-key certificate.
fn alipay_certificate_fixture() -> Value {
    let inner = alipay_query_inner();
    let signature = rsa_sign(&alipay_keys().join("alipay-private.pem"), inner.as_bytes());
    let body = format!(
        r#"{{"alipay_trade_query_response":{inner},"alipay_cert_sn":"0123456789abcdef0123456789abcdef","sign":"{signature}"}}"#
    );
    json!({
        "world": "payment",
        "id": "alipay",
        "now": NOW,
        "settings": {
            "app_id": APP_ID,
            "app_cert_sn": "fedcba9876543210fedcba9876543210",
            "alipay_root_cert_sn": "687b59193f3f462dd5336e5abf83c5d8_02941eef3187dddf3d3b83462e1dfcf6",
        },
        "keys": {"app": "keys/app.pem", "alipay": "keys/alipay-certificate.pem"},
        "http-hosts": ["openapi.alipay.com"],
        "http": [alipay_exchange(body)],
        "calls": [
            {"call": "query", "order": order(9800),
             "expect": {"ok": {"kind": "paid", "channel-ref": "2026120822001400000000000001"}}},
        ],
    })
}

/// The parameters of a redirect to the gateway, after checking its signature with the
/// application's public key.
fn alipay_redirect(outcome: &Outcome) -> Vec<(String, String)> {
    let url = outcome.output["ok"]["redirect"].as_str().unwrap();
    let url = url::Url::parse(url).unwrap();
    assert_eq!(
        url.as_str().split('?').next(),
        Some("https://openapi.alipay.com/gateway.do")
    );
    let mut params: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    params.sort();
    let signature = params
        .iter()
        .find(|(name, _)| name == "sign")
        .map(|(_, value)| value.clone())
        .unwrap();
    let content = params
        .iter()
        .filter(|(name, value)| name != "sign" && !value.is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    assert!(rsa_verifies(
        &alipay_keys().join("app-public.pem"),
        content.as_bytes(),
        &signature
    ));
    params
}

fn param<'a>(params: &'a [(String, String)], name: &str) -> &'a str {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .unwrap()
}

#[tokio::test]
async fn alipay_passes_its_fixtures() {
    let outcomes = check("alipay", "alipay.json", &alipay_fixture()).await;
    for (index, method, product) in [
        (4, "alipay.trade.page.pay", "FAST_INSTANT_TRADE_PAY"),
        (5, "alipay.trade.wap.pay", "QUICK_WAP_WAY"),
    ] {
        let params = alipay_redirect(&outcomes[index]);
        assert_eq!(param(&params, "method"), method);
        assert_eq!(param(&params, "app_id"), APP_ID);
        assert_eq!(param(&params, "sign_type"), "RSA2");
        assert_eq!(param(&params, "timestamp"), "2026-12-08 10:30:00");
        assert_eq!(
            param(&params, "notify_url"),
            "https://cloud.example.com/gono/v1/payments/alipay/notify"
        );
        assert_eq!(
            param(&params, "return_url"),
            "https://cloud.example.com/account/orders/1?check=1"
        );
        let biz: Value = serde_json::from_str(param(&params, "biz_content")).unwrap();
        assert_eq!(biz["out_trade_no"], ORDER);
        assert_eq!(biz["total_amount"], "98.00");
        assert_eq!(biz["product_code"], product);
        assert_eq!(biz["subject"], "Example App · Yearly");
        assert_eq!(biz["time_expire"], "2026-12-08 10:59:00");
    }
    check(
        "alipay",
        "alipay-certificates.json",
        &alipay_certificate_fixture(),
    )
    .await;
}
