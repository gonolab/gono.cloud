//! A payment plugin for the plugin host's own tests (`builtin:test`): each `create` method
//! exercises one import or one limit, and the channel functions behave like a tiny fake channel
//! whose notifications are JSON signed with HMAC-SHA256 (key `notify`).
//!
//! It is no example of a good plugin: see `crates/plugins/example-product` for that.

use gono_plugin_sdk::{
    context, crypto,
    encoding::{base64_decode, base64_encode, hex_encode},
    http,
    payment::{
        Action, Channel, Environment, Error, Method, MethodKind, MethodRequest,
        NotificationRequest, Notified, Order, Ownership, Payer, PurchaseState, ReceiptRequest,
        RefundRequest, Report, ReportKind, StorePurchase, Support, header, json_answer, method,
        notified, permanent, report, transient, wechat,
    },
    random, store,
    types::{AccountId, Client, Method as HttpMethod, Money, Refusal},
};
use serde_json::{Value, json};

struct Test;

impl Channel for Test {
    fn supports() -> Support {
        Support {
            receipts: true,
            mandates: false,
            bills: false,
            extra: String::new(),
        }
    }

    fn methods(request: MethodRequest) -> Vec<Method> {
        let label = if request.language == "zh" {
            "测试"
        } else {
            "Test"
        };
        let kind = match request.client {
            Client::Browser => MethodKind::Qr,
            Client::WechatMiniProgram | Client::App => MethodKind::ClientCall,
            _ => MethodKind::Redirect,
        };
        vec![method("test", kind, label)]
    }

    fn create(
        order: Order,
        method: String,
        return_url: String,
        payer: Payer,
    ) -> Result<Action, Error> {
        let out = match method.as_str() {
            "echo" => json!({
                "id": context::id(),
                "base_url": context::base_url(),
                "settings": serde_json::from_str::<Value>(&context::settings()).unwrap(),
                "now": gono_plugin_sdk::now(),
                "random": random::get_bytes(16).len(),
                "order": order.number,
                "amount": order.price.amount,
                "ip": payer.ip,
            }),
            "log" => {
                gono_plugin_sdk::info!("paying {}", order.number);
                gono_plugin_sdk::warn!("{}", "x".repeat(10_000));
                json!("logged")
            }
            "trap" => panic!("asked to trap"),
            "loop" => {
                let mut n: u64 = 0;
                loop {
                    n = std::hint::black_box(n.wrapping_add(1));
                }
            }
            "alloc" => {
                let big = vec![1_u8; 100 << 20];
                json!(std::hint::black_box(big).len())
            }
            "http" => match http::send(&http::Request {
                method: HttpMethod::Post,
                url: return_url,
                headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
                body: b"ping".to_vec(),
                extra: String::new(),
            }) {
                Ok(response) => json!({
                    "status": response.status,
                    "body": String::from_utf8_lossy(&response.body),
                    "headers": response.headers,
                }),
                Err(err) => json!({"error": format!("{err:?}")}),
            },
            // A header with a named secret's text, which the plugin never sees.
            "http-secret" => match http::send_with_secrets(
                &http::Request {
                    method: HttpMethod::Get,
                    url: return_url,
                    headers: Vec::new(),
                    body: Vec::new(),
                    extra: String::new(),
                },
                &[http::SecretHeader {
                    name: "authorization".to_owned(),
                    prefix: "Bearer ".to_owned(),
                    key: "token".to_owned(),
                }],
            ) {
                Ok(response) => json!({
                    "status": response.status,
                    "body": String::from_utf8_lossy(&response.body),
                }),
                Err(err) => json!({"error": format!("{err:?}")}),
            },
            "http-slow" => {
                // A request, then work past the 5 s deadline: the 30 s one applies.
                let _ = http::send(&http::Request {
                    method: HttpMethod::Get,
                    url: return_url,
                    headers: Vec::new(),
                    body: Vec::new(),
                    extra: String::new(),
                });
                let started = gono_plugin_sdk::clock::now();
                while gono_plugin_sdk::clock::now().seconds < started.seconds + 6 {
                    std::hint::black_box(());
                }
                json!("slow")
            }
            "store" => store_round(),
            "crypto" => crypto_round(&return_url),
            "wechat" => json!({
                "token": format!("{:?}", wechat::access_token()),
                "signed": format!("{:?}", wechat::sign_with_session_key(order.account, b"data")),
            }),
            other => return Err(permanent(format!("no method {other}"))),
        };
        Ok(Action::ClientCall(out.to_string()))
    }

    fn notification(notification: NotificationRequest) -> Notified {
        let signature = header(&notification, "x-signature").and_then(base64_decode);
        let expected = crypto::hmac_sha256(
            &crypto::Secret::Named("notify".to_owned()),
            &notification.body,
        );
        let valid = matches!((&signature, &expected), (Some(got), Ok(want)) if got == want);
        if !valid {
            return notified(json_answer(401, &json!({"code": "SIGN_ERROR"})));
        }
        let Ok(body) = serde_json::from_slice::<Value>(&notification.body) else {
            return notified(json_answer(400, &json!({"code": "PARAM_ERROR"})));
        };
        let mut out = notified(json_answer(200, &json!({"code": "SUCCESS"})));
        out.reports.push(Report {
            channel_ref: body["transaction"].as_str().map(str::to_owned),
            amount: Some(Money {
                amount: body["amount"].as_i64().unwrap_or_default(),
                currency: body["currency"].as_str().unwrap_or("CNY").to_owned(),
            }),
            at: body["at"].as_i64(),
            ..report(body["order"].as_str().unwrap_or_default(), ReportKind::Paid)
        });
        out
    }

    fn query(order: Order) -> Result<Report, Error> {
        let settings: Value =
            gono_plugin_sdk::settings().map_err(|err| permanent(err.to_string()))?;
        let api = settings["api"].as_str().unwrap_or_default();
        let response = http::send(&http::Request {
            method: HttpMethod::Get,
            url: format!("{api}/orders/{}", order.number),
            headers: Vec::new(),
            body: Vec::new(),
            extra: String::new(),
        })
        .map_err(|err| transient(format!("{err:?}")))?;
        let body: Value =
            serde_json::from_slice(&response.body).map_err(|err| permanent(err.to_string()))?;
        let paid = body["state"] == "paid";
        let kind = if paid {
            ReportKind::Paid
        } else {
            ReportKind::Pending
        };
        Ok(Report {
            channel_ref: body["transaction"].as_str().map(str::to_owned),
            amount: paid.then(|| order.price.clone()),
            at: body["at"].as_i64(),
            ..report(order.number, kind)
        })
    }

    fn close(order: Order) -> Result<(), Error> {
        if order.channel_ref.is_some() {
            return Err(Error::Refused(Refusal {
                code: "paid".to_owned(),
                message: "The order is paid.".to_owned(),
            }));
        }
        Ok(())
    }

    fn refund(order: Order, refund: RefundRequest) -> Result<Report, Error> {
        Ok(Report {
            amount: Some(refund.amount),
            refund: Some(refund.number),
            ..report(order.number, ReportKind::RefundPending)
        })
    }

    fn receipt(receipt: ReceiptRequest, account: AccountId) -> Result<Vec<StorePurchase>, Refusal> {
        let body: Value = serde_json::from_slice(&receipt.body).map_err(|_| Refusal {
            code: "malformed".to_owned(),
            message: "The receipt is not JSON.".to_owned(),
        })?;
        Ok(vec![StorePurchase {
            sku: body["sku"].as_str().unwrap_or_default().to_owned(),
            channel_ref: format!("{account}-{}", body["id"].as_str().unwrap_or_default()),
            original_ref: None,
            amount: Money {
                amount: body["amount"].as_i64().unwrap_or_default(),
                currency: "CNY".to_owned(),
            },
            at: gono_plugin_sdk::now(),
            quantity: body["quantity"].as_u64().map_or(1, |n| n as u32),
            expires: None,
            state: PurchaseState::Active,
            ownership: Ownership::Purchased,
            environment: if body["sandbox"] == true {
                Environment::Sandbox
            } else {
                Environment::Production
            },
            grace_until: None,
            auto_renew: None,
            offer: None,
            account: Some(account),
            extra: String::new(),
        }])
    }
}

/// Puts, adds, lists and deletes keys, and reports what the store said.
fn store_round() -> Value {
    let put = store::put("a/1", b"one", None);
    let added_again = store::add("a/1", b"uno", None);
    let added = store::add("a/2", b"two", Some(gono_plugin_sdk::now() + 3600));
    let got =
        store::get("a/1").map(|value| value.map(|v| String::from_utf8_lossy(&v).into_owned()));
    let listed = store::list_keys("a/", None, 10);
    let too_large = store::put("big", &vec![0; 64 * 1024 + 1], None);
    let bad_key = store::put("", b"", None);
    let deleted = store::delete("a/1");
    let missing = store::get("a/1");
    json!({
        "put": format!("{put:?}"),
        "added_again": format!("{added_again:?}"),
        "added": format!("{added:?}"),
        "got": format!("{got:?}"),
        "listed": format!("{listed:?}"),
        "too_large": format!("{too_large:?}"),
        "bad_key": format!("{bad_key:?}"),
        "deleted": format!("{deleted:?}"),
        "missing": format!("{missing:?}"),
    })
}

/// Signs and verifies with the keys of the configuration; `input` is JSON with a certificate
/// chain to check (`chain`, `roots`: PEM texts; `at`).
fn crypto_round(input: &str) -> Value {
    use crypto::{
        AeadAlgorithm, CertificateSource, KeyedDigestAlgorithm, PublicKey, Secret,
        SignatureAlgorithm,
    };
    let data = b"message";
    let mut out = serde_json::Map::new();
    out.insert(
        "sha256".to_owned(),
        json!(hex_encode(&crypto::sha256(data))),
    );
    out.insert(
        "hmac".to_owned(),
        json!(format!(
            "{:?}",
            crypto::hmac_sha256(&Secret::Bytes(b"key".to_vec()), data).map(|m| hex_encode(&m))
        )),
    );
    // WeChat Pay's API v2 sample: `stringA&key=` and its key.
    let key = Secret::Bytes(b"192006250b4c09247ec02edce69f6a2d".to_vec());
    let signed = b"appid=wxd930ea5d5a258f4f&body=test&device_info=1000&mch_id=10000100&nonce_str=ibuaiVcKdpRxkhJA&key=";
    for (name, algorithm) in [
        ("md5", KeyedDigestAlgorithm::Md5),
        ("hmac-sha256", KeyedDigestAlgorithm::HmacSha256),
    ] {
        out.insert(
            format!("keyed-{name}"),
            json!(format!(
                "{:?}",
                crypto::keyed_digest(&key, &algorithm, signed).map(|m| hex_encode(&m))
            )),
        );
    }
    for (key, public, algorithm) in [
        ("rsa", "rsa-public", SignatureAlgorithm::RsaPkcs1Sha256),
        ("rsa", "rsa-public", SignatureAlgorithm::RsaPssSha256),
        ("ec", "ec-public", SignatureAlgorithm::EcdsaP256Sha256),
        ("ec", "ec-public", SignatureAlgorithm::EcdsaP256Sha256Fixed),
        ("ed", "ed-public", SignatureAlgorithm::Ed25519),
    ] {
        let verdict = crypto::sign(key, &algorithm, data).and_then(|signature| {
            let good = crypto::verify(
                &PublicKey::Named(public.to_owned()),
                &algorithm,
                data,
                &signature,
            )?;
            let bad = crypto::verify(
                &PublicKey::Named(public.to_owned()),
                &algorithm,
                b"other",
                &signature,
            )?;
            Ok((good, bad))
        });
        out.insert(
            format!("{key}-{algorithm:?}"),
            json!(format!("{verdict:?}")),
        );
    }
    out.insert(
        "unknown".to_owned(),
        json!(format!(
            "{:?}",
            crypto::sign("nope", &SignatureAlgorithm::Ed25519, data)
        )),
    );
    let key = Secret::Named("aes".to_owned());
    let nonce = [7_u8; 12];
    let sealed = crypto::aead_encrypt(&key, &AeadAlgorithm::Aes256Gcm, &nonce, b"aad", b"secret");
    let opened = sealed.as_ref().map_err(Clone::clone).and_then(|sealed| {
        crypto::aead_decrypt(&key, &AeadAlgorithm::Aes256Gcm, &nonce, b"aad", sealed)
    });
    let tampered = sealed.as_ref().map_err(Clone::clone).and_then(|sealed| {
        crypto::aead_decrypt(&key, &AeadAlgorithm::Aes256Gcm, &nonce, b"other", sealed)
    });
    out.insert(
        "aead".to_owned(),
        json!(format!(
            "{:?} {:?}",
            opened.map(|p| String::from_utf8_lossy(&p).into_owned()),
            tampered
        )),
    );
    if let Ok(input) = serde_json::from_str::<Value>(input) {
        let pems = |name: &str| -> Vec<CertificateSource> {
            input[name]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|pem| {
                    pem.as_str()
                        .map(|pem| CertificateSource::Pem(pem.to_owned()))
                })
                .collect()
        };
        let checked = crypto::verify_chain(
            &pems("chain"),
            &pems("roots"),
            input["at"].as_i64().unwrap_or_default(),
        );
        out.insert(
            "chain".to_owned(),
            json!(format!(
                "{:?}",
                checked.map(|c| (c.subject, c.issuer, c.serial, base64_encode(&c.spki).len()))
            )),
        );
    }
    Value::Object(out)
}

gono_plugin_sdk::export_payment!(Test);
