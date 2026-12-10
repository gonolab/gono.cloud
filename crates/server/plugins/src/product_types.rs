//! The types of product plugins (`interface product-types` of `wit/product.wit`): hook inputs,
//! requests to `handle` and its answers, pages and their widgets.

use serde::{Deserialize, Serialize};
#[cfg(feature = "runtime")]
use wasmtime::component::{ComponentType, Lift, Lower};

#[cfg(feature = "runtime")]
types_only_interface!("gono:commerce/product-types@1.0.0");

pub use crate::types::{
    AccountId, Client, Entitlement, Extension, Header, Method, Money, OrderKind, Organization,
    Timestamp,
};

/// An order about to be placed (`may-buy`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Purchase {
    pub account: AccountId,
    /// What the order buys.
    pub kind: OrderKind,
    pub plan: String,
    /// The plan's tier.
    pub tier: String,
    /// Add-on seats or codes: how many; 1 otherwise.
    pub quantity: u32,
    pub channel: String,
    pub price: Money,
    pub client: Client,
    /// The organization `account` is the holder of, when an organization buys.
    #[serde(default)]
    pub organization: Option<Organization>,
    /// Of an organization's purchase: its payer, who buys for it.
    #[serde(default)]
    pub acting: Option<AccountId>,
    /// The buyer signs auto-renewal with it.
    #[cfg_attr(feature = "runtime", component(name = "auto-renew"))]
    #[serde(default)]
    pub auto_renew: bool,
    /// The coupon code the buyer entered.
    #[serde(default)]
    pub coupon: Option<String>,
    /// The language of the buyer's page: `en` or `zh`.
    #[serde(default = "english")]
    pub language: String,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// A paid top-up of prepaid credits about to be credited (`top-up-bonus`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct TopUp {
    pub account: AccountId,
    pub plan: String,
    pub order: i64,
    /// The credits it buys: the plan's list price.
    pub credits: Money,
    /// What the buyer paid.
    pub paid: Money,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// Credits a plugin adds to a top-up (`top-up-bonus`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Bonus {
    /// Minor units of the top-up's currency.
    pub amount: i64,
    pub note: Option<String>,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// Where a grant comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum GrantSource {
    #[cfg_attr(feature = "runtime", component(name = "admin"))]
    Admin,
    #[cfg_attr(feature = "runtime", component(name = "code"))]
    Code,
    /// A paid order, a store's purchase included.
    #[cfg_attr(feature = "runtime", component(name = "order"))]
    Order,
    #[cfg_attr(feature = "runtime", component(name = "plugin"))]
    Plugin,
    #[cfg_attr(feature = "runtime", component(name = "trial"))]
    Trial,
    /// A source of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// A grant about to be made (`adjust-grant`, `redeem`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Grant {
    pub account: AccountId,
    pub plan: String,
    pub tier: String,
    pub months: u32,
    pub days: u32,
    pub seats: u32,
    pub source: GrantSource,
    /// Of a paid order's grant: what the order buys.
    #[serde(default)]
    pub kind: Option<OrderKind>,
    /// How many of the plan the order buys: 1.
    #[serde(default = "one")]
    pub quantity: u32,
    pub reference: String,
    pub note: Option<String>,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

fn one() -> u32 {
    1
}

fn english() -> String {
    "en".to_owned()
}

/// A device of the product (`licence-claims`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Device {
    pub id: i64,
    pub name: String,
    pub platform: String,
}

/// What a licence token is about to be signed for (`licence-claims`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Licence {
    pub account: AccountId,
    pub device: Device,
    /// The entitlement the token licenses, as the account uses it.
    pub entitlement: Entitlement,
    /// The organization whose entitlement it uses through a seat.
    #[serde(default)]
    pub organization: Option<Organization>,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// A field a plugin adds to licence tokens; `value` is JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Claim {
    pub name: String,
    pub value: String,
}

/// A code of the engine that was redeemed (`redeem`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct CodeInfo {
    pub batch: i64,
    pub plan: String,
    pub note: String,
    /// The language of the page it is redeemed on: `en` or `zh`.
    #[serde(default = "english")]
    pub language: String,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// Text that is no code of the engine, being redeemed (`redeem-foreign`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct ForeignCode {
    pub text: String,
    pub account: AccountId,
    /// The language of the page it is redeemed on: `en` or `zh`.
    #[serde(default = "english")]
    pub language: String,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// Who sent a request to `handle`, as the host authenticated them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Principal {
    #[cfg_attr(feature = "runtime", component(name = "nobody"))]
    Nobody,
    #[cfg_attr(feature = "runtime", component(name = "visitor"))]
    Visitor(AccountId),
    #[cfg_attr(feature = "runtime", component(name = "device"))]
    Device(DevicePrincipal),
    /// A principal of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// A device of the product, signed in with its app password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct DevicePrincipal {
    pub account: AccountId,
    pub device: i64,
}

/// Where a request to `handle` came in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Surface {
    /// `/products/<product>/x/<path>`.
    #[cfg_attr(feature = "runtime", component(name = "web"))]
    Web,
    /// `/gono/v1/products/<product>/x/<path>`.
    #[cfg_attr(feature = "runtime", component(name = "api"))]
    Api,
    /// A surface of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// A request to `handle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Request {
    pub surface: Surface,
    pub method: Method,
    /// The path below `x/`, without a leading `/`.
    pub path: String,
    pub query: String,
    pub headers: Vec<Header>,
    #[serde(with = "crate::types::body", default)]
    pub body: Vec<u8>,
    pub principal: Principal,
    pub language: String,
    pub client: Client,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// The answer of `handle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Response {
    #[cfg_attr(feature = "runtime", component(name = "page"))]
    Page(Page),
    #[cfg_attr(feature = "runtime", component(name = "json"))]
    Json(JsonResponse),
    #[cfg_attr(feature = "runtime", component(name = "redirect"))]
    Redirect(String),
    #[cfg_attr(feature = "runtime", component(name = "not-found"))]
    NotFound,
    /// An answer of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// A JSON answer: status and body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct JsonResponse {
    pub status: u16,
    pub body: String,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// A page the host renders in its layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Page {
    pub title: String,
    pub status: u16,
    pub blocks: Vec<Block>,
    /// JSON extension fields (`extra` in the WIT): empty means none.
    #[serde(default)]
    pub extra: String,
}

/// A part of a page: Markdown or a widget of the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum Block {
    #[cfg_attr(feature = "runtime", component(name = "markdown"))]
    Markdown(String),
    #[cfg_attr(feature = "runtime", component(name = "button"))]
    Button(Button),
    #[cfg_attr(feature = "runtime", component(name = "form"))]
    Form(Form),
    #[cfg_attr(feature = "runtime", component(name = "qr"))]
    Qr(Qr),
    #[cfg_attr(feature = "runtime", component(name = "notice"))]
    Notice(Notice),
    #[cfg_attr(feature = "runtime", component(name = "table"))]
    Table(Table),
    #[cfg_attr(feature = "runtime", component(name = "price"))]
    Price(Price),
    #[cfg_attr(feature = "runtime", component(name = "poll"))]
    Poll(Poll),
    /// A block of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// How a button looks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum ButtonStyle {
    #[cfg_attr(feature = "runtime", component(name = "primary"))]
    Primary,
    #[cfg_attr(feature = "runtime", component(name = "secondary"))]
    Secondary,
    #[cfg_attr(feature = "runtime", component(name = "danger"))]
    Danger,
    /// A style of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// What a button does: follow a link, or post to a path of the plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum ButtonAction {
    #[cfg_attr(feature = "runtime", component(name = "link"))]
    Link(String),
    #[cfg_attr(feature = "runtime", component(name = "post"))]
    Post(String),
    /// An action of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// A button widget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Button {
    pub label: String,
    pub action: ButtonAction,
    pub style: ButtonStyle,
}

/// A form widget, posted to a path of the plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Form {
    pub action: String,
    pub fields: Vec<Field>,
    pub submit: String,
}

/// A field of a form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Field {
    pub name: String,
    pub label: String,
    pub kind: FieldKind,
    pub value: String,
    pub required: bool,
    pub error: Option<String>,
    pub help: Option<String>,
}

/// The kind of a form field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum FieldKind {
    #[cfg_attr(feature = "runtime", component(name = "text"))]
    Text,
    #[cfg_attr(feature = "runtime", component(name = "textarea"))]
    Textarea,
    #[cfg_attr(feature = "runtime", component(name = "number"))]
    Number(NumberRange),
    #[cfg_attr(feature = "runtime", component(name = "select"))]
    Select(Vec<Choice>),
    #[cfg_attr(feature = "runtime", component(name = "checkbox"))]
    Checkbox,
    /// A kind of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// The bounds of a number field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct NumberRange {
    pub min: Option<i64>,
    pub max: Option<i64>,
}

/// An option of a select field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

/// A QR code widget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Qr {
    pub payload: String,
    pub caption: Option<String>,
}

/// The kind of a notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum NoticeKind {
    #[cfg_attr(feature = "runtime", component(name = "info"))]
    Info,
    #[cfg_attr(feature = "runtime", component(name = "success"))]
    Success,
    #[cfg_attr(feature = "runtime", component(name = "warning"))]
    Warning,
    #[cfg_attr(feature = "runtime", component(name = "error"))]
    Error,
    /// A kind of a later server.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(Extension),
}

/// A notice widget, in the host's flash styles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
}

/// A table widget of plain cells.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Table {
    pub head: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// A price widget, with the struck list price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Price {
    pub amount: Money,
    #[cfg_attr(feature = "runtime", component(name = "list-amount"))]
    pub list_amount: Option<Money>,
}

/// A poll widget: the page reloads every `seconds` until the plugin is done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Poll {
    pub path: String,
    pub seconds: u32,
}
