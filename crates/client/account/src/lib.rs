//! The account client of Gono Cloud, without iroh: what a device does with its account over
//! HTTPS (`docs/connect-protocol.md`, protocol 3 and 4).
//!
//! - [`Server`]: discovery and device registration through the browser, or a phone app's
//!   WeChat login (protocol 4.6).
//! - [`DeviceKey`]: the device's Ed25519 key, from its seed (signed with ring) or held
//!   elsewhere behind a signing callback. It signs statements of protocol 2.3 only, each
//!   starting with [`key::STATEMENT_PREFIX`].
//! - [`Origin`]: the checks that bind every URL the server names, and every statement the
//!   device signs, to the origin the user entered.
//! - The account API on [`Server`] (`docs/account-api.md`): [`Server::account`],
//!   [`Server::licence`], [`Server::redeem_code`], [`Server::remove_device`] and
//!   [`Server::sign_out`], with the device's [`Credentials`].
//! - [`licence`]: checking licence tokens offline against the server's public keys.
//!
//! gono-connect builds on this crate for products with remote access, and re-exports its
//! registration API. A product without remote access (a licence-only one) uses it directly.
//!
//! **Dependencies.** ring is the only cryptography: rustls with ring, reqwest without a TLS
//! provider of its own. The default feature `webpki-roots` adds `Server::new` with the Mozilla
//! roots; without it, [`Server::with_tls`] takes the product's TLS configuration (the
//! platform's verifier, for example). The protocol crate comes without its `iroh` feature:
//! device IDs are read as bytes, and the server checked their keys when the devices
//! registered.

mod account;
pub mod key;
pub mod licence;
mod origin;
mod register;
#[cfg(feature = "webpki-roots")]
mod tls;

pub use account::{LicenceAnswer, RedeemAnswer};
/// The documents of the account API (`docs/account-api.md`).
pub use gono_protocol::account as account_api;
pub use gono_protocol::connect as protocol;
pub use key::DeviceKey;
pub use origin::Origin;
pub use register::{Credentials, DeviceInfo, PendingRegistration, Server};

use gono_protocol::connect::VERSION;

/// What can go wrong.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The server origin or a URL it named is not usable: not `https` (plain `http` only on a
    /// loopback host), or a URL the server named is not on its origin.
    #[error("invalid URL: {0}")]
    Url(String),
    /// The server calls itself by another origin than the one the device talks to
    /// (`discovery.server` or the registration's `server`): its `server.base_url` does not
    /// match the address entered, or it passes another server's answers on.
    #[error("the server at {expected} calls itself {found}")]
    WrongServer {
        /// The origin the device talks to.
        expected: String,
        /// The origin the server named.
        found: String,
    },
    /// The server speaks another version of the connect protocol than this crate.
    #[error(
        "the server speaks version {0} of the connect protocol; this device speaks version {VERSION}"
    )]
    UnsupportedVersion(u32),
    /// The server does not offer device registration (`404` on the discovery document).
    #[error("this server does not offer device registration")]
    NotOffered,
    /// The server registers devices, but offers no remote access: its discovery document has
    /// no control channel and no relay (protocol 3). Only
    /// [`Origin::check_remote_access`] reports it.
    #[error("this server does not offer remote access")]
    NoRemoteAccess,
    /// An HTTP request failed before an answer arrived.
    #[error("HTTP request failed: {0}")]
    Http(String),
    /// The server answered with an error document.
    #[error("the server answered {status}: {code}")]
    Server {
        /// The HTTP status.
        status: u16,
        /// The `error` code of the body.
        code: String,
    },
    /// The registration ended without a credential: denied, expired or used. A registration
    /// the server refused because of the account is [`Error::Server`] with status `404` and
    /// its code instead (`service_not_enabled`, protocol 4.3).
    #[error("the sign-in was cancelled or has expired")]
    RegistrationGone,
    /// The signing callback of a [`DeviceKey`] failed.
    #[error("the device key could not sign: {0}")]
    Sign(String),
    /// The server no longer takes the device's credential (`401` on an account call): the
    /// device was signed out, removed by another device of the account, or revoked, or the
    /// account was disabled. The device deletes its credential and licence token.
    #[error("the device is signed out")]
    SignedOut,
}

/// Result alias of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::{ClientConfig, RootCertStore};

    /// A TLS configuration for tests on loopback over plain HTTP, also without
    /// `webpki-roots`.
    pub(crate) fn tls() -> ClientConfig {
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth()
    }
}
