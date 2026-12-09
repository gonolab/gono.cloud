//! The types of payment plugins (`interface payment-types` of `wit/payment.wit`).

use serde::{Deserialize, Serialize};
#[cfg(feature = "runtime")]
use wasmtime::component::{ComponentType, Lift, Lower};

#[cfg(feature = "runtime")]
types_only_interface!("gono:commerce/payment-types@1.0.0");

pub use crate::types::{AccountId, Client, Header, Money, Refusal, Timestamp};

/// How a method of payment works.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(enum)
)]
#[repr(u8)]
pub enum MethodKind {
    /// A QR code to scan (WeChat Native).
    #[cfg_attr(feature = "runtime", component(name = "qr"))]
    Qr,
    /// A page of the channel (H5, page pay).
    #[cfg_attr(feature = "runtime", component(name = "redirect"))]
    Redirect,
    /// Parameters for the client: JSAPI, the mini program, an app.
    #[cfg_attr(feature = "runtime", component(name = "client-call"))]
    ClientCall,
}

/// A method the purchase page offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Method {
    pub id: String,
    pub kind: MethodKind,
    pub label: String,
}

/// An order of the engine, as a channel sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Order {
    pub id: i64,
    pub number: String,
    pub account: AccountId,
    pub product: String,
    pub plan: String,
    pub description: String,
    pub price: Money,
    pub created: Timestamp,
    pub expires: Timestamp,
    #[cfg_attr(feature = "runtime", component(name = "channel-ref"))]
    pub channel_ref: Option<String>,
    /// The channel's id of the mandate that pays it, for a period `mandate-charge` charges.
    #[serde(default)]
    pub mandate: Option<String>,
}

/// Who pays, and where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Payer {
    pub client: Client,
    pub ip: String,
    /// The buyer's id on its client's platform: its openid in the WeChat mini program.
    #[cfg_attr(feature = "runtime", component(name = "platform-id"))]
    #[serde(default)]
    pub platform_id: Option<String>,
    pub language: String,
}

/// What the buyer does next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Action {
    /// Scan this payload as a QR code.
    #[cfg_attr(feature = "runtime", component(name = "qr"))]
    Qr(String),
    /// Go to this URL.
    #[cfg_attr(feature = "runtime", component(name = "redirect"))]
    Redirect(String),
    /// Call the client with these parameters (JSON).
    #[cfg_attr(feature = "runtime", component(name = "client-call"))]
    ClientCall(String),
}

/// The state of an order at the channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(enum)
)]
#[repr(u8)]
pub enum ReportKind {
    #[cfg_attr(feature = "runtime", component(name = "pending"))]
    Pending,
    #[cfg_attr(feature = "runtime", component(name = "paid"))]
    Paid,
    #[cfg_attr(feature = "runtime", component(name = "closed"))]
    Closed,
    #[cfg_attr(feature = "runtime", component(name = "refund-pending"))]
    RefundPending,
    #[cfg_attr(feature = "runtime", component(name = "refunded"))]
    Refunded,
    #[cfg_attr(feature = "runtime", component(name = "refund-failed"))]
    RefundFailed,
}

/// What a channel says about an order. The engine checks it against the order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Report {
    /// The order's number.
    pub order: String,
    pub kind: ReportKind,
    #[cfg_attr(feature = "runtime", component(name = "channel-ref"))]
    pub channel_ref: Option<String>,
    pub amount: Option<Money>,
    pub at: Option<Timestamp>,
    /// The channel's ID of the refund.
    pub refund: Option<String>,
}

/// A refund an admin asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct RefundRequest {
    /// The engine's number of the refund, unique per order.
    pub number: String,
    pub amount: Money,
    pub reason: String,
}

/// A notification of the channel to `POST /gono/v1/payments/<channel>/notify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct NotificationRequest {
    pub headers: Vec<Header>,
    #[serde(default)]
    pub query: String,
    #[serde(with = "crate::types::body", default)]
    pub body: Vec<u8>,
}

/// The HTTP answer a channel expects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Answer {
    pub status: u16,
    #[cfg_attr(feature = "runtime", component(name = "content-type"))]
    pub content_type: String,
    #[serde(with = "crate::types::body")]
    pub body: Vec<u8>,
}

/// A verified purchase of a store channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct StorePurchase {
    pub sku: String,
    #[cfg_attr(feature = "runtime", component(name = "channel-ref"))]
    pub channel_ref: String,
    #[cfg_attr(feature = "runtime", component(name = "original-ref"))]
    pub original_ref: Option<String>,
    pub amount: Money,
    pub at: Timestamp,
    pub expires: Option<Timestamp>,
    pub revoked: bool,
    /// The account the store's data names, as the plugin read it.
    #[serde(default)]
    pub account: Option<AccountId>,
}

/// What happened to an auto-renewal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(enum)
)]
#[repr(u8)]
pub enum MandateReportKind {
    #[cfg_attr(feature = "runtime", component(name = "signed"))]
    Signed,
    #[cfg_attr(feature = "runtime", component(name = "cancelled"))]
    Cancelled,
}

/// What a channel says about an auto-renewal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct MandateReport {
    /// The mandate's number.
    pub mandate: String,
    pub kind: MandateReportKind,
    #[cfg_attr(feature = "runtime", component(name = "channel-ref"))]
    pub channel_ref: Option<String>,
    pub at: Timestamp,
}

/// What a notification said, and the answer for the channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Notified {
    #[serde(default)]
    pub reports: Vec<Report>,
    #[serde(default)]
    pub purchases: Vec<StorePurchase>,
    #[serde(default)]
    pub mandates: Vec<MandateReport>,
    pub answer: Answer,
}

/// A store receipt a device sent to `POST /gono/v1/payments/<channel>/receipts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct ReceiptRequest {
    #[cfg_attr(feature = "runtime", component(name = "content-type"))]
    pub content_type: String,
    #[serde(with = "crate::types::body")]
    pub body: Vec<u8>,
    pub client: Client,
}

/// An auto-renewal of the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Mandate {
    pub id: i64,
    pub number: String,
    pub account: AccountId,
    pub product: String,
    pub plan: String,
    pub description: String,
    pub price: Money,
    #[cfg_attr(feature = "runtime", component(name = "channel-ref"))]
    pub channel_ref: Option<String>,
    /// What it pays.
    #[serde(default)]
    pub kind: MandateKind,
    /// How often it charges.
    #[serde(default)]
    pub period: Period,
}

/// How often a mandate charges: its plan's length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Period {
    #[cfg_attr(feature = "runtime", component(name = "months"))]
    Months(u32),
    #[cfg_attr(feature = "runtime", component(name = "days"))]
    Days(u32),
}

impl Default for Period {
    /// A month, as bills are issued.
    fn default() -> Period {
        Period::Months(1)
    }
}

/// What a mandate pays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(enum)
)]
#[repr(u8)]
pub enum MandateKind {
    /// Each period of its plan, at its price.
    #[default]
    #[cfg_attr(feature = "runtime", component(name = "renewal"))]
    Renewal,
    /// Postpaid bills, each at most its price (the cap).
    #[cfg_attr(feature = "runtime", component(name = "bills"))]
    Bills,
}

/// What a channel does beyond one-time payments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Support {
    pub receipts: bool,
    pub mandates: bool,
    /// Mandates of bills: charges of varying amounts up to a cap.
    #[serde(default)]
    pub bills: bool,
}

/// A channel's error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Error {
    /// The channel cannot do this.
    #[cfg_attr(feature = "runtime", component(name = "unsupported"))]
    Unsupported,
    /// The channel said no, for a reason people can read.
    #[cfg_attr(feature = "runtime", component(name = "refused"))]
    Refused(Refusal),
    /// The channel could not be reached or answered nonsense.
    #[cfg_attr(feature = "runtime", component(name = "failed"))]
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unsupported => f.write_str("unsupported"),
            Error::Refused(refusal) => write!(f, "refused: {} ({})", refusal.message, refusal.code),
            Error::Failed(message) => write!(f, "failed: {message}"),
        }
    }
}
