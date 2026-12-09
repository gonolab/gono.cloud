//! The events of product plugins (`interface events` of `wit/product.wit`), delivered to
//! `on-event` from the engine's outbox.

use serde::{Deserialize, Serialize};
#[cfg(feature = "runtime")]
use wasmtime::component::{ComponentType, Lift, Lower};

#[cfg(feature = "runtime")]
types_only_interface!("gono:commerce/events@1.0.0");

pub use crate::product_types::GrantSource;
pub use crate::types::{AccountId, Money, OrderKind, Timestamp};

/// An event of the product. Plugins must be idempotent on `id`: delivery is at least once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct Event {
    pub id: i64,
    pub account: AccountId,
    pub at: Timestamp,
    pub kind: EventKind,
}

/// What happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(variant)
)]
pub enum EventKind {
    #[cfg_attr(feature = "runtime", component(name = "order-paid"))]
    OrderPaid(OrderPaid),
    #[cfg_attr(feature = "runtime", component(name = "order-refunded"))]
    OrderRefunded(OrderRefunded),
    #[cfg_attr(feature = "runtime", component(name = "entitlement-granted"))]
    EntitlementGranted(EntitlementGranted),
    #[cfg_attr(feature = "runtime", component(name = "entitlement-ending"))]
    EntitlementEnding(EntitlementEnd),
    #[cfg_attr(feature = "runtime", component(name = "entitlement-lapsed"))]
    EntitlementLapsed(EntitlementEnd),
    #[cfg_attr(feature = "runtime", component(name = "mandate-created"))]
    MandateCreated(MandateEvent),
    #[cfg_attr(feature = "runtime", component(name = "mandate-cancelled"))]
    MandateCancelled(MandateEvent),
    #[cfg_attr(feature = "runtime", component(name = "mandate-charge-failed"))]
    MandateChargeFailed(MandateChargeFailed),
    #[cfg_attr(feature = "runtime", component(name = "device-registered"))]
    DeviceRegistered(DeviceEvent),
    #[cfg_attr(feature = "runtime", component(name = "device-removed"))]
    DeviceRemoved(DeviceEvent),
    #[cfg_attr(feature = "runtime", component(name = "account-deleting"))]
    AccountDeleting,
    #[cfg_attr(feature = "runtime", component(name = "account-deleted"))]
    AccountDeleted,
    #[cfg_attr(feature = "runtime", component(name = "credits-low"))]
    CreditsLow(CreditsLow),
    #[cfg_attr(feature = "runtime", component(name = "bill-issued"))]
    BillIssued(BillIssued),
    #[cfg_attr(feature = "runtime", component(name = "bill-overdue"))]
    BillOverdue(BillOverdue),
    #[cfg_attr(feature = "runtime", component(name = "member-joined"))]
    MemberJoined(MemberEvent),
    #[cfg_attr(feature = "runtime", component(name = "member-left"))]
    MemberLeft(MemberEvent),
    #[cfg_attr(feature = "runtime", component(name = "seat-assigned"))]
    SeatAssigned(SeatEvent),
    #[cfg_attr(feature = "runtime", component(name = "seat-removed"))]
    SeatRemoved(SeatEvent),
    /// An event the WIT has no case for (a later server's), or a reason it has none for.
    #[cfg_attr(feature = "runtime", component(name = "other"))]
    Other(OtherEvent),
}

/// An event as the server keeps it: its kind (`order.paid`) and its facts as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct OtherEvent {
    pub name: String,
    pub json: String,
}

/// `order.paid`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct OrderPaid {
    pub order: i64,
    pub number: String,
    pub kind: OrderKind,
    pub plan: String,
    /// Add-on seats or codes: how many; 1 otherwise.
    pub quantity: u32,
    pub price: Money,
    pub channel: String,
}

/// `order.refunded`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct OrderRefunded {
    pub order: i64,
    pub number: String,
    pub refund: Money,
    pub full: bool,
}

/// `entitlement.granted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct EntitlementGranted {
    pub plan: String,
    pub tier: String,
    pub source: GrantSource,
    pub reference: String,
    #[cfg_attr(feature = "runtime", component(name = "paid-until"))]
    pub paid_until: Timestamp,
    pub seats: u32,
}

/// `entitlement.ending` and `entitlement.lapsed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct EntitlementEnd {
    #[cfg_attr(feature = "runtime", component(name = "paid-until"))]
    pub paid_until: Timestamp,
}

/// `mandate.created` and `mandate.cancelled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct MandateEvent {
    pub mandate: i64,
    pub channel: String,
    pub plan: String,
}

/// `mandate.charge_failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct MandateChargeFailed {
    pub mandate: i64,
    pub channel: String,
    pub plan: String,
    pub reason: String,
}

/// `device.registered` and `device.removed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct DeviceEvent {
    pub device: i64,
}

/// `credits.low`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct CreditsLow {
    pub balance: Money,
}

/// `bill.issued`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct BillIssued {
    pub number: String,
    pub amount: Money,
    #[cfg_attr(feature = "runtime", component(name = "due-at"))]
    pub due_at: Timestamp,
}

/// `bill.overdue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct BillOverdue {
    pub number: String,
    pub amount: Money,
}

/// `member.joined` and `member.left`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct MemberEvent {
    pub organization: i64,
    pub name: String,
    pub reason: MemberReason,
}

/// How a member joined, or why it left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(enum)
)]
#[repr(u8)]
pub enum MemberReason {
    #[cfg_attr(feature = "runtime", component(name = "invited"))]
    Invited,
    #[cfg_attr(feature = "runtime", component(name = "payer"))]
    Payer,
    #[cfg_attr(feature = "runtime", component(name = "left"))]
    Left,
    #[cfg_attr(feature = "runtime", component(name = "removed"))]
    Removed,
    #[cfg_attr(feature = "runtime", component(name = "dissolved"))]
    Dissolved,
}

/// `seat.assigned` and `seat.removed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(record)
)]
pub struct SeatEvent {
    pub organization: i64,
    pub name: String,
    pub product: String,
    pub tier: String,
    pub reason: SeatReason,
}

/// Why a seat was given, or why it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(
    feature = "runtime",
    derive(ComponentType, Lift, Lower),
    component(enum)
)]
#[repr(u8)]
pub enum SeatReason {
    #[cfg_attr(feature = "runtime", component(name = "assigned"))]
    Assigned,
    #[cfg_attr(feature = "runtime", component(name = "renewed"))]
    Renewed,
    #[cfg_attr(feature = "runtime", component(name = "taken-back"))]
    TakenBack,
    #[cfg_attr(feature = "runtime", component(name = "left"))]
    Left,
    #[cfg_attr(feature = "runtime", component(name = "removed"))]
    Removed,
    #[cfg_attr(feature = "runtime", component(name = "reduced"))]
    Reduced,
    #[cfg_attr(feature = "runtime", component(name = "lapsed"))]
    Lapsed,
    #[cfg_attr(feature = "runtime", component(name = "dissolved"))]
    Dissolved,
}
