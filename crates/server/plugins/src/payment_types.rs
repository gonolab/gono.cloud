//! The types of payment plugins (`interface payment-types` of `wit/payment.wit`).

use serde::{Deserialize, Serialize};
#[cfg(feature = "runtime")]
use wasmtime::component::{ComponentType, Lift, Lower};

#[cfg(feature = "runtime")]
types_only_interface!("gono:commerce/payment-types@1.0.0");

pub use crate::types::{
    AccountId, Client, Extension, Header, Money, OrderKind, Organization, Refusal, Timestamp,
};

/// How a method of payment works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum MethodKind {
    /// A QR code to scan (WeChat Native).
    #[cfg_attr(feature = "runtime", component(name = "qr"))]
    Qr,
    /// A page of the channel (H5, page pay): a link or a posted form.
    #[cfg_attr(feature = "runtime", component(name = "redirect"))]
    Redirect,
    /// Parameters for the client: JSAPI, the mini program, an app.
    #[cfg_attr(feature = "runtime", component(name = "client-call"))]
    ClientCall,
    /// Instructions to follow outside the server, such as a bank transfer.
    #[cfg_attr(feature = "runtime", component(name = "instructions"))]
    Instructions,
    /// A kind of a later server: hidden.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// A method the purchase page offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Method {
    pub id: String,
    pub kind: MethodKind,
    pub label: String,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// What methods are asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Purpose {
    /// Paying an order.
    #[default]
    #[cfg_attr(feature = "runtime", component(name = "purchase"))]
    Purchase,
    /// Signing an auto-renewal.
    #[cfg_attr(feature = "runtime", component(name = "mandate"))]
    Mandate,
    /// A purpose of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// What the server asks a channel's methods for (`methods`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct MethodRequest {
    pub client: Client,
    #[serde(default = "english")]
    pub language: String,
    /// Empty when the server only names the channel.
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub amount: Option<i64>,
    #[serde(default)]
    pub purpose: Purpose,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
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
    /// What it buys.
    #[serde(default = "plan_kind")]
    pub kind: OrderKind,
    /// Seats or codes: how many; 1 otherwise.
    #[serde(default = "one")]
    pub quantity: u32,
    /// The organization that buys, through its payer.
    #[serde(default)]
    pub organization: Option<Organization>,
    pub description: String,
    pub price: Money,
    pub created: Timestamp,
    pub expires: Timestamp,
    #[cfg_attr(feature = "runtime", component(name = "channel-ref"))]
    pub channel_ref: Option<String>,
    /// The channel's id of the mandate that pays it, for a period `mandate-charge` charges.
    #[serde(default)]
    pub mandate: Option<String>,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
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
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// A form the buyer's browser posts to the channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct PostForm {
    /// An `https://` URL.
    pub url: String,
    /// Names and values, in order.
    #[serde(default)]
    pub fields: Vec<(String, String)>,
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
    /// Post this form.
    #[cfg_attr(feature = "runtime", component(name = "post-form"))]
    PostForm(PostForm),
    /// Call the client with these parameters (JSON).
    #[cfg_attr(feature = "runtime", component(name = "client-call"))]
    ClientCall(String),
    /// Follow these instructions (plain text).
    #[cfg_attr(feature = "runtime", component(name = "instructions"))]
    Instructions(String),
    /// An action of a later server: refused.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// The state of an order at the channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum ReportKind {
    #[cfg_attr(feature = "runtime", component(name = "pending"))]
    Pending,
    /// The buyer must act, such as to authenticate a charge.
    #[cfg_attr(feature = "runtime", component(name = "action-needed"))]
    ActionNeeded(Action),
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
    /// The buyer disputes the payment with the channel.
    #[cfg_attr(feature = "runtime", component(name = "dispute-opened"))]
    DisputeOpened,
    /// The dispute is lost: the payment is taken back.
    #[cfg_attr(feature = "runtime", component(name = "dispute-lost"))]
    DisputeLost,
    /// The dispute is won.
    #[cfg_attr(feature = "runtime", component(name = "dispute-won"))]
    DisputeWon,
    /// A state of a later server: ignored and logged.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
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
    /// The channel's fee for the payment.
    #[serde(default)]
    pub fee: Option<Money>,
    /// The tax the channel collected.
    #[serde(default)]
    pub tax: Option<Money>,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// A refund an admin asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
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
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// A notification of the channel to `POST /gono/v1/payments/<channel>/notify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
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
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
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
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// Whose a store purchase is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Ownership {
    /// The account bought it.
    #[default]
    #[cfg_attr(feature = "runtime", component(name = "purchased"))]
    Purchased,
    /// A member of the buyer's family shares it.
    #[cfg_attr(feature = "runtime", component(name = "family-shared"))]
    FamilyShared,
    /// A kind of a later server: refused.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// The store's environment of a purchase.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Environment {
    #[default]
    #[cfg_attr(feature = "runtime", component(name = "production"))]
    Production,
    /// A test purchase.
    #[cfg_attr(feature = "runtime", component(name = "sandbox"))]
    Sandbox,
    /// An environment of a later server: refused.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// Why a store revoked a purchase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum RevocationReason {
    #[cfg_attr(feature = "runtime", component(name = "refunded"))]
    Refunded,
    #[cfg_attr(feature = "runtime", component(name = "chargeback"))]
    Chargeback,
    #[cfg_attr(feature = "runtime", component(name = "sharing-ended"))]
    SharingEnded,
    /// A reason of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// A store's revocation of a purchase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Revocation {
    pub at: Timestamp,
    pub reason: RevocationReason,
    /// Of a partial refund: how much; the purchase stays in force.
    #[serde(default)]
    pub amount: Option<Money>,
}

/// Where a store purchase stands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum PurchaseState {
    #[default]
    #[cfg_attr(feature = "runtime", component(name = "active"))]
    Active,
    #[cfg_attr(feature = "runtime", component(name = "revoked"))]
    Revoked(Revocation),
    /// The store gave back what it revoked.
    #[cfg_attr(feature = "runtime", component(name = "reinstated"))]
    Reinstated,
    /// A state of a later server: ignored.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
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
    /// What it cost in all.
    pub amount: Money,
    pub at: Timestamp,
    /// How many units: 1 to 1000.
    #[serde(default = "one")]
    pub quantity: u32,
    pub expires: Option<Timestamp>,
    #[serde(default)]
    pub state: PurchaseState,
    #[serde(default)]
    pub ownership: Ownership,
    #[serde(default)]
    pub environment: Environment,
    /// The end of a billing grace period.
    #[cfg_attr(feature = "runtime", component(name = "grace-until"))]
    #[serde(default)]
    pub grace_until: Option<Timestamp>,
    /// Whether it renews automatically.
    #[cfg_attr(feature = "runtime", component(name = "auto-renew"))]
    #[serde(default)]
    pub auto_renew: Option<bool>,
    /// The store's promotional offer.
    #[serde(default)]
    pub offer: Option<String>,
    /// The account the store's data names, as the plugin read it.
    #[serde(default)]
    pub account: Option<AccountId>,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// What happened to an auto-renewal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum MandateReportKind {
    #[cfg_attr(feature = "runtime", component(name = "signed"))]
    Signed,
    /// Charges are paused: logged, the mandate is kept.
    #[cfg_attr(feature = "runtime", component(name = "suspended"))]
    Suspended,
    #[cfg_attr(feature = "runtime", component(name = "cancelled"))]
    Cancelled,
    /// A kind of a later server: ignored and logged.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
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
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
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
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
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
    /// The device's language: `en` or `zh`.
    #[serde(default = "english")]
    pub language: String,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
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
    /// When its first charge falls due.
    #[serde(default)]
    pub anchor: Timestamp,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// How often a mandate charges: its plan's length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// A period of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

impl Default for Period {
    /// A month, as bills are issued.
    fn default() -> Period {
        Period::Months(1)
    }
}

/// What a mandate pays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum MandateKind {
    /// Each period of its plan, at its price.
    #[default]
    #[cfg_attr(feature = "runtime", component(name = "renewal"))]
    Renewal,
    /// Postpaid bills, each at most its price (the cap).
    #[cfg_attr(feature = "runtime", component(name = "bills"))]
    Bills,
    /// A kind of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// What a channel does beyond one-time payments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// Why a channel failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Failure {
    pub message: String,
    /// Trying again later may work.
    #[serde(default)]
    pub transient: bool,
    /// Seconds to wait before trying again.
    #[cfg_attr(feature = "runtime", component(name = "retry-after"))]
    #[serde(default)]
    pub retry_after: Option<u32>,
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
    Failed(Failure),
    /// An error of a later server: treated as a transient failure.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

impl MethodRequest {
    /// The request of a purchase by `client` in `language`, for no amount in particular.
    pub fn new(client: Client, language: impl Into<String>) -> MethodRequest {
        MethodRequest {
            client,
            language: language.into(),
            currency: String::new(),
            amount: None,
            purpose: Purpose::Purchase,
            extra: String::new(),
        }
    }
}

impl Failure {
    /// A transient failure without a time to wait.
    pub fn transient(message: impl Into<String>) -> Failure {
        Failure {
            message: message.into(),
            transient: true,
            retry_after: None,
        }
    }

    /// A failure that trying again does not mend.
    pub fn permanent(message: impl Into<String>) -> Failure {
        Failure {
            message: message.into(),
            transient: false,
            retry_after: None,
        }
    }
}

impl Error {
    /// A transient [`Error::Failed`].
    pub fn failed(message: impl Into<String>) -> Error {
        Error::Failed(Failure::transient(message))
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)?;
        match (self.transient, self.retry_after) {
            (true, Some(seconds)) => write!(f, " (try again in {seconds} s)"),
            (true, None) => Ok(()),
            (false, _) => f.write_str(" (trying again does not help)"),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unsupported => f.write_str("unsupported"),
            Error::Refused(refusal) => write!(f, "refused: {} ({})", refusal.message, refusal.code),
            Error::Failed(failure) => write!(f, "failed: {failure}"),
            Error::Other(other) => write!(f, "{}: {}", other.name, other.data),
        }
    }
}

fn one() -> u32 {
    1
}

fn plan_kind() -> OrderKind {
    OrderKind::Plan
}

fn english() -> String {
    "en".to_owned()
}
