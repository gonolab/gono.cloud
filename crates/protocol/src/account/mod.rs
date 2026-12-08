//! The account API (`docs/account-api.md`): what a registered device asks of its account over
//! HTTPS, with HTTP Basic (the account's username and the device's app password).
//!
//! - [`paths`]: where the calls live.
//! - [`AccountInfo`]: `GET /gono/v1/account`, the account as the device's product sees it.
//! - [`IssuedLicence`]: `POST /gono/v1/licence`, a licence token for the device, or
//!   [`TooManyDevices`] when the account's seats are taken.
//! - [`RedeemCode`] and [`RedeemedCode`]: `POST /gono/v1/codes/redeem`, an activation code
//!   redeemed for the account.
//! - [`licence`]: the token format, which devices check offline.
//!
//! Like the connect protocol, the API is only ever extended: fields are added, never changed
//! or removed, and a client ignores the fields it does not know.

pub mod licence;

use serde::{Deserialize, Serialize};

use crate::connect::DeviceId;

/// HTTP paths of the account API.
pub mod paths {
    /// The account as the device's product sees it (`GET`).
    pub const ACCOUNT: &str = "/gono/v1/account";
    /// A licence token for the device (`POST`).
    pub const LICENCE: &str = "/gono/v1/licence";
    /// Another device of the account and product: `DELETE /gono/v1/devices/<endpoint id>`
    /// signs it out. A device signs itself out with `DELETE /gono/v1/device`
    /// ([`crate::connect::paths::DEVICE`]).
    pub const DEVICES: &str = "/gono/v1/devices";
    /// Redeems an activation code for the account (`POST`).
    pub const REDEEM: &str = "/gono/v1/codes/redeem";
}

/// Error codes of the account API, in `{"error": "<code>"}`.
pub mod errors {
    /// The account has no entitlement to the device's product, or it has lapsed (`403`).
    pub const NOT_ENTITLED: &str = "not_entitled";
    /// Every seat of the account's entitlement is taken (`409`, [`super::TooManyDevices`]).
    pub const TOO_MANY_DEVICES: &str = "too_many_devices";
    /// The server issues no licences: it has no licence key (`404`).
    pub const NOT_OFFERED: &str = "not_offered";
    /// No such device among the account's devices of the product (`404`).
    pub const NOT_FOUND: &str = "not_found";
    /// No such activation code, or its batch is disabled (`404`).
    pub const CODE_INVALID: &str = "code_invalid";
    /// The product's plugin refused the code; `reason` and `message` say why.
    pub const CODE_REFUSED: &str = "code_refused";
    /// The activation code was redeemed before (`409`, [`super::CodeUsed`]).
    pub const CODE_USED: &str = "code_used";
    /// Too many failed attempts from the account or its address (`429`, with `Retry-After`).
    pub const RATE_LIMITED: &str = "rate_limited";
}

/// `GET /gono/v1/account`: the account as the device's product sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// The account's username.
    pub username: String,
    /// The account's display name.
    pub display_name: String,
    /// The device's product, which everything below is about.
    pub product: String,
    /// The account's entitlement to the product, lapsed or not; `None` if it never had one.
    pub entitlement: Option<Entitlement>,
    /// The seats of the entitlement.
    pub seats: Seats,
    /// The account's devices of the product that are not signed out or revoked, this one
    /// included.
    pub devices: Vec<ProductDevice>,
    /// This device's latest licence token while it has not expired.
    pub licence: Option<IssuedLicence>,
    /// Whether the server issues licences (it has a licence key). Without one,
    /// `POST /gono/v1/licence` answers `404 not_offered`.
    pub licences_offered: bool,
    /// What the account stores and its quota. Servers before 3.4 leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
}

/// What an account stores and its quota, which covers every way of storing files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Storage {
    /// Bytes stored: its files and its unfinished uploads.
    pub used: u64,
    /// Of `used`, the bytes of unfinished uploads.
    pub uploads: u64,
    /// Its quota in bytes; `None` for no limit.
    pub quota: Option<u64>,
    /// It stores more than its quota: it may read, move and delete, but store nothing new.
    pub read_only: bool,
    /// While it is over its quota, or its file services ended: from when on what is beyond its
    /// quota may be deleted, UNIX seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_ends_at: Option<i64>,
}

/// An account's entitlement to a product.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entitlement {
    /// The plan that runs now, as the server's configuration names it (`year`); after a
    /// lapse, the last one that ran.
    pub plan: String,
    /// The tier of that plan: what the entitlement unlocks (`default` for a product without
    /// tiers).
    pub tier: String,
    /// Paid up until then, UNIX seconds: the end of the last time of any tier.
    pub paid_until: i64,
    /// Whether it entitles the account now, by the server's clock: `paid_until` (and the
    /// server's grace period after it) has not passed.
    pub active: bool,
    /// Until when `tier` runs, UNIX seconds: `paid_until`, or earlier when a lower tier's time
    /// follows. Servers before 3.4 leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_until: Option<i64>,
    /// The tier that runs after `tier_until`, if another does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_tier: Option<String>,
    /// What runs now is a free trial.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trial: bool,
    /// A perpetual licence: the account holds `tier` for good, and `active` stays true after
    /// `paid_until`. Left out when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub perpetual: bool,
    /// Of a perpetual licence: the end of its update period, UNIX seconds (`paid_until`).
    /// Releases of the product made before then are covered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates_until: Option<i64>,
    /// The server's services the entitlement gives the account now (`files`, `webdav`, `s3`,
    /// `direct`, `relay`), as if an admin had switched them on: those of the tier whose time
    /// runs. Left out when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    /// The organization whose seat gives the account the entitlement, by its name; left out
    /// for the account's own. A member with a seat holds the organization's plan and tier,
    /// with the devices of a member's seat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
}

/// How many devices may hold a licence at once, and how many do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seats {
    /// Devices holding a licence that has not expired.
    pub taken: u32,
    /// The most that may, add-on seats included.
    pub limit: u32,
    /// Of `limit`, the add-on seats bought, which end at `extra_until`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra: u32,
    /// When the add-on seats end, UNIX seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_until: Option<i64>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// A device of the account and product, as the account API lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductDevice {
    /// Its key.
    pub endpoint_id: DeviceId,
    /// Its name.
    pub name: String,
    /// Its platform.
    pub platform: String,
    /// Its version.
    pub version: String,
    /// When it registered.
    pub registered_at: i64,
    /// When it last used its credential, if the server noticed.
    pub last_seen_at: Option<i64>,
    /// When its licence expires, while it holds a seat: its latest token has not expired.
    pub licensed_until: Option<i64>,
    /// Whether this is the device asking.
    pub this_device: bool,
}

/// `POST /gono/v1/licence`: a token for the device asking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedLicence {
    /// The token ([`licence`]).
    pub token: String,
    /// When it expires, as its payload says.
    pub expires_at: i64,
    /// When to ask for the next one, UNIX seconds: never later than `expires_at`.
    pub renew_after: i64,
}

/// `409 too_many_devices` of `POST /gono/v1/licence`: every seat is taken by other devices.
/// The app can offer to remove one (`DELETE /gono/v1/devices/<endpoint id>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TooManyDevices {
    /// [`errors::TOO_MANY_DEVICES`].
    pub error: String,
    /// The seats.
    pub seats: Seats,
    /// The devices of the product, as [`AccountInfo::devices`] lists them.
    pub devices: Vec<ProductDevice>,
}

/// `POST /gono/v1/codes/redeem`: the activation code to redeem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemCode {
    /// The code as the user typed it: 20 characters of Crockford's base32, in groups of five
    /// or not. Case, hyphens and white space do not matter, and `I`, `L` and `O` count as `1`,
    /// `1` and `0`.
    pub code: String,
}

/// `200` of `POST /gono/v1/codes/redeem`: what the code granted. A code may be for another
/// product than the device's: it is redeemed for the account all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemedCode {
    /// The product the code granted.
    pub product: String,
    /// The plan it granted, as the server's configuration names it.
    pub plan: String,
    /// The account's entitlement to the product afterwards.
    pub entitlement: Entitlement,
}

/// `409 code_used` of `POST /gono/v1/codes/redeem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeUsed {
    /// [`errors::CODE_USED`].
    pub error: String,
    /// Whether this account redeemed it: a repeated request after an answer that got lost.
    pub by_this_account: bool,
}
