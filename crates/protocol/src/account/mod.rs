//! The account API (`docs/account-api.md`): what a registered device asks of its account over
//! HTTPS, with HTTP Basic (the account's username and the device's app password).
//!
//! - [`paths`]: where the calls live.
//! - [`AccountInfo`]: `GET /gono/v1/account`, the account as the device's product sees it.
//! - [`IssuedLicence`]: `POST /gono/v1/licence`, a licence token for the device, or
//!   [`TooManyDevices`] when the account's seats are taken.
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
}

/// The plans an entitlement can come from: a grant adds one, three or twelve calendar months.
pub mod plans {
    /// One month.
    pub const MONTH: &str = "month";
    /// Three months.
    pub const QUARTER: &str = "quarter";
    /// Twelve months.
    pub const YEAR: &str = "year";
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
}

/// An account's entitlement to a product.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entitlement {
    /// The plan of the latest grant: one of [`plans`]. Other values may come.
    pub plan: String,
    /// Paid up until then, UNIX seconds.
    pub paid_until: i64,
    /// Whether it entitles the account now, by the server's clock: `paid_until` (and the
    /// server's grace period after it) has not passed.
    pub active: bool,
}

/// How many devices may hold a licence at once, and how many do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seats {
    /// Devices holding a licence that has not expired.
    pub taken: u32,
    /// The most that may.
    pub limit: u32,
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
