//! Discovery and device registration (protocol 3 and 4): `gono-account`'s, with iroh's key and
//! this crate's [`Error`].
//!
//! ```text
//! let server = Server::new("https://cloud.example.com")?;
//! let discovery = server.discover().await?;
//! let pending = server.start_registration(&discovery, &key, &device).await?;
//! // Show pending.short_id() on the device, open pending.login_url() in a browser (or show it
//! // as a QR code), then:
//! let credentials = pending.wait().await?;
//! ```
//!
//! A phone app whose AppID is among [`PendingRegistration::wechat_apps`] can grant its own
//! registration with WeChat's login instead of the browser (protocol 4.6): it asks WeChat's
//! OpenSDK for a code (`SendAuth`), passes it to [`PendingRegistration::sign_in_with_wechat`],
//! and then waits as above.
//!
//! Everything is bound to the origin given to [`Server::new`] ([`gono_account::Origin`]): it
//! must be `https` (plain `http` only on a loopback host), the URLs the server names must be on
//! it, redirects are not followed, and the `login` statement names it, never the `server` value
//! of an answer.
//!
//! The credential is a secret: the product keeps it in the platform's protected storage, next
//! to the device key (threat model C13).

pub use gono_account::{Credentials, DeviceInfo};
use gono_account::{DeviceKey, Origin};
use gono_protocol::connect::{Discovery, WeChatAccount};
use iroh::SecretKey;

use crate::Result;

/// A Gono Cloud server, by its origin.
#[derive(Debug, Clone)]
pub struct Server(gono_account::Server);

impl Server {
    /// The server at `origin`, for example `https://cloud.example.com`. It must be `https`;
    /// plain `http` is allowed only on a loopback host (`localhost`, 127.0.0.0/8, `::1`), for
    /// tests. A path is ignored.
    pub fn new(origin: &str) -> Result<Self> {
        Ok(Self(gono_account::Server::new(origin)?))
    }

    /// The server origin, normalized as statements name it: `https://cloud.example.com`.
    pub fn origin(&self) -> &str {
        self.0.origin()
    }

    /// The discovery document (protocol 3), checked: its version is the one this crate
    /// speaks ([`Error::UnsupportedVersion`](crate::Error::UnsupportedVersion)), it names this
    /// origin ([`Error::WrongServer`](crate::Error::WrongServer)), the server offers remote
    /// access ([`Error::NotOffered`](crate::Error::NotOffered)), and its login and WebSocket
    /// URLs are on it ([`Error::Url`](crate::Error::Url)).
    pub async fn discover(&self) -> Result<Discovery> {
        let discovery = self.0.discover().await?;
        Origin::parse(self.origin())?.check_remote_access(&discovery)?;
        Ok(discovery)
    }

    /// Starts registering the device of `key` (protocol 4.1). `discovery` is checked as
    /// [`Server::discover`] checks it.
    pub async fn start_registration(
        &self,
        discovery: &Discovery,
        key: &SecretKey,
        device: &DeviceInfo,
    ) -> Result<PendingRegistration> {
        let key = DeviceKey::from_seed(&key.to_bytes());
        let pending = self.0.start_registration(discovery, &key, device).await?;
        Ok(PendingRegistration(pending))
    }

    /// The same server in `gono-account`, whose errors are its own.
    pub fn account(&self) -> &gono_account::Server {
        &self.0
    }
}

/// A registration waiting for the user to grant it in the browser.
#[derive(Debug, Clone)]
pub struct PendingRegistration(gono_account::PendingRegistration);

impl PendingRegistration {
    /// The URL to open in a browser, or to show as a QR code.
    pub fn login_url(&self) -> &str {
        self.0.login_url()
    }

    /// The device's short ID, which the consent page shows as well: show it on the device.
    pub fn short_id(&self) -> String {
        self.0.short_id()
    }

    /// When the registration expires, UNIX seconds by the server's clock.
    pub fn expires_at(&self) -> i64 {
        self.0.expires_at()
    }

    /// The AppIDs of the phone apps whose WeChat login the server takes for this registration
    /// (protocol 4.6); empty when it takes none.
    pub fn wechat_apps(&self) -> &[String] {
        self.0.wechat_apps()
    }

    /// Grants this registration with the WeChat login of the phone app `app_id` (protocol
    /// 4.6): see [`gono_account::PendingRegistration::sign_in_with_wechat`].
    pub async fn sign_in_with_wechat(
        &self,
        app_id: &str,
        code: &str,
    ) -> Result<Option<WeChatAccount>> {
        Ok(self.0.sign_in_with_wechat(app_id, code).await?)
    }

    /// Polls once: `None` while the user has not decided.
    ///
    /// The credential's `server` is the origin given to [`Server::new`]; an answer naming
    /// another is refused with [`Error::WrongServer`](crate::Error::WrongServer).
    ///
    /// A registration that is unknown, expired, used or denied is
    /// [`Error::RegistrationGone`](crate::Error::RegistrationGone). One the server refused
    /// because of the account that was to grant it is
    /// [`Error::Server`](crate::Error::Server) with status `404` and the protocol's code:
    /// `service_not_enabled` when the account may not use direct connections, which the device
    /// shows as remote access not being enabled for the account, for an administrator to turn
    /// on. Both end the registration.
    pub async fn poll(&self) -> Result<Option<Credentials>> {
        Ok(self.0.poll().await?)
    }

    /// Polls until the user granted or denied the registration, or it expired: after
    /// `expires_at` it stops with [`Error::RegistrationGone`](crate::Error::RegistrationGone),
    /// even while the server cannot be reached.
    ///
    /// It stops at once with what [`Self::poll`] returns for a registration that ended:
    /// `RegistrationGone`, or [`Error::Server`](crate::Error::Server) with status `404` for one
    /// the server refused because of the account (`service_not_enabled`). Only network errors,
    /// `429` and `5xx` are polled again.
    pub async fn wait(&self) -> Result<Credentials> {
        Ok(self.0.wait().await?)
    }

    /// The same registration in `gono-account`, whose errors are its own.
    pub fn account(&self) -> &gono_account::PendingRegistration {
        &self.0
    }
}
