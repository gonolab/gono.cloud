//! An example store channel (`world payment`, `receipts`), for authors of store channels to
//! start from (`docs/plugins.md`, "Store channels"). It speaks to a fake app store whose API
//! is made up for the example; a real store (Huawei IAP, Apple's App Store, Google Play) has its
//! own, but the shape is the same:
//!
//! - **Receipts.** An app buys in the store, then sends the store's receipt to
//!   `POST /gono/v1/payments/<id>/receipts` with the account's app password; the server hands it
//!   to `receipt`, which asks the store to verify it and returns the purchases it proves. The
//!   server grants each by `[payments.<id>.skus]` and keeps it (`payment_receipts`), once.
//! - **Notifications.** The store tells the server of renewals and revocations at the channel's
//!   notify route; `notification` verifies them and returns the purchases. A renewal names the
//!   original purchase, whose account the server knows from the first receipt.
//! - Nothing is paid through the server: no methods, and `create`, `query`, `close` and
//!   `refund` are unsupported.
//!
//! Configure it as
//!
//! ```toml
//! [payments.example-store]
//! plugin = "plugins/gono_plugin_example_store.wasm"
//! plugin_sha256 = "..."                      # gono-cloud plugin check prints it
//! http_hosts = ["store.example.com"]
//!
//! [payments.example-store.settings]
//! api = "https://store.example.com"
//! app = "com.example.app"
//!
//! [payments.example-store.keys]
//! store = "keys/example-store.key"          # the secret the store and the server share
//!
//! [payments.example-store.skus]
//! "com.example.app.pro.year" = { product = "example-app", plan = "pro-year" }
//! ```
//!
//! The fake store: `POST <api>/v1/receipts/verify` with `{"app", "receipt"}` (the receipt in
//! Base64) and the body's HMAC-SHA256 under key `store` in hex in `x-signature` answers
//! `{"status": "valid", "transactions": [...]}` or `{"status": "invalid", "reason"}`, signed the
//! same way. A transaction is `{transaction_id, original_transaction_id, product_id, price,
//! currency, purchased_at, expires_at, revoked_at, account_token}` (times in UNIX seconds;
//! `account_token` the account the app bought for, if it said: the account's id in decimal,
//! which the purchase passes on as `account`), and optionally `quantity` (units, 1 without
//! it), `family_shared`, `sandbox`, `revocation_reason`, `refunded` (the amount of a partial
//! refund) and `reinstated`. Its notifications are `{"type", "transaction"}`, signed the same
//! way.

use gono_plugin_sdk::{
    crypto::{self, Secret},
    encoding::{base64_encode, hex_encode},
    http,
    payment::{
        Action, Channel, Environment, Error, Method, MethodRequest, NotificationRequest, Notified,
        Order, Ownership, Payer, PurchaseState, ReceiptRequest, RefundRequest, Report, Revocation,
        RevocationReason, StorePurchase, Support, header, json_answer, notified,
    },
    types::{AccountId, Method as HttpMethod, Money, Refusal},
};
use serde::Deserialize;
use serde_json::json;

/// `[payments.<id>.settings]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The store's API.
    api: String,
    /// The app's ID in the store.
    app: String,
}

fn settings() -> Result<Settings, String> {
    gono_plugin_sdk::settings().map_err(|err| format!("the settings are not valid: {err}"))
}

/// A transaction of the store.
#[derive(Debug, Deserialize)]
struct Transaction {
    transaction_id: String,
    original_transaction_id: Option<String>,
    product_id: String,
    price: i64,
    currency: String,
    purchased_at: i64,
    expires_at: Option<i64>,
    revoked_at: Option<i64>,
    account_token: Option<String>,
    #[serde(default)]
    quantity: Option<u32>,
    #[serde(default)]
    family_shared: bool,
    #[serde(default)]
    sandbox: bool,
    #[serde(default)]
    revocation_reason: Option<String>,
    /// Of a partial refund: how much.
    #[serde(default)]
    refunded: Option<i64>,
    /// Given back after it was revoked.
    #[serde(default)]
    reinstated: bool,
}

impl Transaction {
    fn purchase(self) -> StorePurchase {
        let revocation = |at| Revocation {
            at,
            reason: match self.revocation_reason.as_deref() {
                Some("chargeback") => RevocationReason::Chargeback,
                Some("sharing_ended") => RevocationReason::SharingEnded,
                _ => RevocationReason::Refunded,
            },
            amount: self.refunded.map(|amount| Money {
                amount,
                currency: self.currency.clone(),
            }),
        };
        let state = match self.revoked_at {
            _ if self.reinstated => PurchaseState::Reinstated,
            Some(at) => PurchaseState::Revoked(revocation(at)),
            None => PurchaseState::Active,
        };
        StorePurchase {
            sku: self.product_id,
            channel_ref: self.transaction_id,
            original_ref: self.original_transaction_id,
            amount: Money {
                amount: self.price,
                currency: self.currency,
            },
            at: self.purchased_at,
            quantity: self.quantity.unwrap_or(1),
            expires: self.expires_at,
            state,
            ownership: if self.family_shared {
                Ownership::FamilyShared
            } else {
                Ownership::Purchased
            },
            environment: if self.sandbox {
                Environment::Sandbox
            } else {
                Environment::Production
            },
            grace_until: None,
            auto_renew: None,
            offer: None,
            // The engine needs it only for a notification of a subscription that no receipt
            // named an account for yet.
            account: self
                .account_token
                .as_deref()
                .and_then(|token| token.parse().ok()),
            extra: String::new(),
        }
    }
}

/// The store's answer to a receipt.
#[derive(Debug, Deserialize)]
struct Verified {
    status: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    transactions: Vec<Transaction>,
}

/// A notification of the store.
#[derive(Debug, Deserialize)]
struct StoreNotification {
    #[serde(rename = "type")]
    kind: String,
    transaction: Transaction,
}

/// The HMAC-SHA256 of `body` under key `store`, in hex.
fn signature(body: &[u8]) -> Result<String, String> {
    crypto::hmac_sha256(&Secret::Named("store".to_owned()), body)
        .map(|mac| hex_encode(&mac))
        .map_err(|err| format!("cannot sign with key `store`: {err:?}"))
}

/// Whether `signature` (hex) is the store's of `body`.
fn signed_by_store(body: &[u8], signature_hex: Option<&str>) -> bool {
    match (signature_hex, signature(body)) {
        (Some(given), Ok(expected)) => given.eq_ignore_ascii_case(&expected),
        _ => false,
    }
}

fn refusal(code: &str, message: impl Into<String>) -> Refusal {
    Refusal {
        code: code.to_owned(),
        message: message.into(),
    }
}

struct ExampleStore;

impl Channel for ExampleStore {
    fn supports() -> Support {
        Support {
            receipts: true,
            mandates: false,
            bills: false,
            extra: String::new(),
        }
    }

    /// Nothing is paid through the server.
    fn methods(_request: MethodRequest) -> Vec<Method> {
        Vec::new()
    }

    fn create(
        _order: Order,
        _method: String,
        _return_url: String,
        _payer: Payer,
    ) -> Result<Action, Error> {
        Err(Error::Unsupported)
    }

    fn notification(notification: NotificationRequest) -> Notified {
        let refused = |status: u16, message: &str| {
            gono_plugin_sdk::warn!("a notification is refused: {message}");
            notified(json_answer(status, &json!({"error": message})))
        };
        if !signed_by_store(&notification.body, header(&notification, "x-signature")) {
            return refused(401, "the signature does not verify");
        }
        let Ok(event) = serde_json::from_slice::<StoreNotification>(&notification.body) else {
            return refused(400, "not a notification");
        };
        let mut done = notified(json_answer(200, &json!({"ok": true})));
        match event.kind.as_str() {
            "PURCHASED" | "RENEWED" | "REVOKED" | "REINSTATED" => {
                done.purchases.push(event.transaction.purchase());
            }
            // Others (a test, a price change) say nothing of purchases.
            _ => {}
        }
        done
    }

    fn query(_order: Order) -> Result<Report, Error> {
        Err(Error::Unsupported)
    }

    fn close(_order: Order) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn refund(_order: Order, _refund: RefundRequest) -> Result<Report, Error> {
        Err(Error::Unsupported)
    }

    fn receipt(receipt: ReceiptRequest, account: AccountId) -> Result<Vec<StorePurchase>, Refusal> {
        let settings = settings().map_err(|message| refusal("unavailable", message))?;
        if receipt.body.is_empty() {
            return Err(refusal("invalid_receipt", "The receipt is empty."));
        }
        let body = json!({
            "app": settings.app,
            "receipt": base64_encode(&receipt.body),
        })
        .to_string();
        let signature =
            signature(body.as_bytes()).map_err(|message| refusal("unavailable", message))?;
        let response = http::send(&http::Request {
            method: HttpMethod::Post,
            url: format!("{}/v1/receipts/verify", settings.api.trim_end_matches('/')),
            headers: vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("x-signature".to_owned(), signature),
            ],
            body: body.into_bytes(),
            extra: String::new(),
        })
        .map_err(|err| {
            refusal(
                "unavailable",
                format!("The store cannot be reached: {err:?}"),
            )
        })?;
        let answered = response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-signature"))
            .map(|(_, value)| value.as_str());
        if response.status != 200 || !signed_by_store(&response.body, answered) {
            return Err(refusal(
                "unavailable",
                format!(
                    "The store answered {} without its signature.",
                    response.status
                ),
            ));
        }
        let verified: Verified = serde_json::from_slice(&response.body)
            .map_err(|_| refusal("unavailable", "The store's answer is not JSON."))?;
        if verified.status != "valid" {
            return Err(refusal("invalid_receipt", verified.reason));
        }
        // Purchases the app made for another account are not this one's.
        let account = account.to_string();
        Ok(verified
            .transactions
            .into_iter()
            .filter(|transaction| {
                transaction
                    .account_token
                    .as_ref()
                    .is_none_or(|token| *token == account)
            })
            .map(Transaction::purchase)
            .collect())
    }
}

gono_plugin_sdk::export_payment!(ExampleStore);
