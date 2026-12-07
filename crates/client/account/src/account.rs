//! The account API (`docs/account-api.md`): what a registered device asks of its account, with
//! the credential it got at registration.
//!
//! ```text
//! let info = server.account(&credentials).await?;          // entitlement, seats, devices
//! match server.licence(&credentials).await? {
//!     LicenceAnswer::Issued(issued) => store(issued.token), // check it with licence::Verifier
//!     LicenceAnswer::NotEntitled => show_upgrade(),
//!     LicenceAnswer::TooManyDevices(refusal) => offer_removal(refusal.devices),
//! }
//! server.remove_device(&credentials, &other).await?;       // frees its seat
//! match server.redeem_code(&credentials, typed).await? {
//!     RedeemAnswer::Redeemed(redeemed) => show(redeemed.entitlement), // then ask for a licence
//!     RedeemAnswer::Invalid => say_check_the_code(),
//!     RedeemAnswer::Used { .. } => say_used(),
//!     RedeemAnswer::RateLimited { retry_after } => wait(retry_after),
//! }
//! server.sign_out(&credentials).await?;                    // this device
//! ```
//!
//! Every call authenticates with HTTP Basic: the account's username and the device's app
//! password. A credential the server no longer takes (the device was signed out, removed by
//! another device, or revoked) is [`Error::SignedOut`]: the device deletes its credential and
//! its token, and registers again if the user wants.

use std::time::Duration;

use gono_protocol::{
    account::{
        AccountInfo, CodeUsed, IssuedLicence, RedeemCode, RedeemedCode, TooManyDevices, errors,
        paths,
    },
    connect::{DeviceId, paths::DEVICE},
};

use crate::{
    Error, Result,
    register::{Credentials, Server, json_body, read_body},
};

/// The answer of [`Server::licence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LicenceAnswer {
    /// A new token for the device. Check it with [`crate::licence::Verifier`] before relying
    /// on it, keep it, and ask again after `renew_after`.
    Issued(IssuedLicence),
    /// The account has no active entitlement to the product (`403 not_entitled`).
    NotEntitled,
    /// Other devices hold every seat (`409 too_many_devices`): the app can offer to remove one
    /// of `devices` ([`Server::remove_device`]).
    TooManyDevices(TooManyDevices),
}

/// The answer of [`Server::redeem_code`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemAnswer {
    /// The code was redeemed for the account: its plan was added to the entitlement of its
    /// product, which may be another product than the device's. A device of the product asks
    /// for a licence next ([`Server::licence`]).
    Redeemed(RedeemedCode),
    /// No such code, or its batch was disabled (`404 code_invalid`): the user checks what
    /// they typed.
    Invalid,
    /// The code was redeemed before (`409 code_used`); `by_this_account` when it was this
    /// account, as after a repeated request whose first answer got lost.
    Used {
        /// This account redeemed it.
        by_this_account: bool,
    },
    /// Too many failed attempts of the account or its address (`429 rate_limited`): try again
    /// after `retry_after`, when the server said.
    RateLimited {
        /// The server's `Retry-After`.
        retry_after: Option<Duration>,
    },
}

impl Server {
    /// `GET /gono/v1/account`: the account as the device's product sees it.
    pub async fn account(&self, credentials: &Credentials) -> Result<AccountInfo> {
        let response = self
            .authorized(reqwest::Method::GET, paths::ACCOUNT, credentials)?
            .send()
            .await
            .map_err(|err| Error::Http(err.to_string()))?;
        json_body(signed_in(response)?).await
    }

    /// `POST /gono/v1/licence`: a licence token for the device. A server without a licence
    /// key answers [`Error::Server`] with status `404` and code `not_offered`.
    pub async fn licence(&self, credentials: &Credentials) -> Result<LicenceAnswer> {
        let response = self
            .authorized(reqwest::Method::POST, paths::LICENCE, credentials)?
            .send()
            .await
            .map_err(|err| Error::Http(err.to_string()))?;
        let response = signed_in(response)?;
        if response.status() == reqwest::StatusCode::CONFLICT {
            let body = read_body(response).await?;
            if let Ok(refusal) = serde_json::from_slice::<TooManyDevices>(&body)
                && refusal.error == errors::TOO_MANY_DEVICES
            {
                return Ok(LicenceAnswer::TooManyDevices(refusal));
            }
            return Err(Error::Server {
                status: 409,
                code: String::new(),
            });
        }
        match json_body(response).await {
            Ok(issued) => Ok(LicenceAnswer::Issued(issued)),
            Err(Error::Server { status: 403, code }) if code == errors::NOT_ENTITLED => {
                Ok(LicenceAnswer::NotEntitled)
            }
            Err(err) => Err(err),
        }
    }

    /// `DELETE /gono/v1/devices/<endpoint id>`: signs out another device of the account and
    /// product, which frees its seat at once (its token stays valid until it expires). A
    /// device that is not one of them is [`Error::Server`] with status `404`.
    pub async fn remove_device(&self, credentials: &Credentials, device: &DeviceId) -> Result<()> {
        let path = format!("{}/{}", paths::DEVICES, device.to_hex());
        let response = self
            .authorized(reqwest::Method::DELETE, &path, credentials)?
            .send()
            .await
            .map_err(|err| Error::Http(err.to_string()))?;
        no_content(signed_in(response)?).await
    }

    /// `POST /gono/v1/codes/redeem`: redeems the activation code `code`, as the user typed it,
    /// for the account.
    pub async fn redeem_code(&self, credentials: &Credentials, code: &str) -> Result<RedeemAnswer> {
        let request = RedeemCode {
            code: code.to_owned(),
        };
        let response = self
            .authorized(reqwest::Method::POST, paths::REDEEM, credentials)?
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&request).unwrap_or_default())
            .send()
            .await
            .map_err(|err| Error::Http(err.to_string()))?;
        let response = signed_in(response)?;
        match response.status() {
            reqwest::StatusCode::CONFLICT => {
                let body = read_body(response).await?;
                match serde_json::from_slice::<CodeUsed>(&body) {
                    Ok(used) if used.error == errors::CODE_USED => Ok(RedeemAnswer::Used {
                        by_this_account: used.by_this_account,
                    }),
                    _ => Err(Error::Server {
                        status: 409,
                        code: String::new(),
                    }),
                }
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map(Duration::from_secs);
                Ok(RedeemAnswer::RateLimited { retry_after })
            }
            _ => match json_body(response).await {
                Ok(redeemed) => Ok(RedeemAnswer::Redeemed(redeemed)),
                Err(Error::Server { status: 404, code }) if code == errors::CODE_INVALID => {
                    Ok(RedeemAnswer::Invalid)
                }
                Err(err) => Err(err),
            },
        }
    }

    /// `DELETE /gono/v1/device`: signs this device out. The device then deletes its
    /// credential and its licence token. A credential the server no longer takes counts as
    /// signed out already.
    pub async fn sign_out(&self, credentials: &Credentials) -> Result<()> {
        let response = self
            .authorized(reqwest::Method::DELETE, DEVICE, credentials)?
            .send()
            .await
            .map_err(|err| Error::Http(err.to_string()))?;
        match signed_in(response) {
            Ok(response) => no_content(response).await,
            Err(Error::SignedOut) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// A request to `path` with the device's credential. The credential must be this
    /// server's: one registered with another origin is [`Error::WrongServer`], and is never
    /// sent.
    fn authorized(
        &self,
        method: reqwest::Method,
        path: &str,
        credentials: &Credentials,
    ) -> Result<reqwest::RequestBuilder> {
        if credentials.server != self.origin() {
            return Err(Error::WrongServer {
                expected: self.origin().to_owned(),
                found: credentials.server.clone(),
            });
        }
        Ok(self
            .http()
            .request(method, self.url(path))
            .basic_auth(&credentials.username, Some(&credentials.app_password)))
    }
}

/// `401` is [`Error::SignedOut`]; anything else is passed on.
fn signed_in(response: reqwest::Response) -> Result<reqwest::Response> {
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(Error::SignedOut);
    }
    Ok(response)
}

/// `204`, or the error the body names.
async fn no_content(response: reqwest::Response) -> Result<()> {
    if response.status().is_success() {
        return Ok(());
    }
    json_body::<serde::de::IgnoredAny>(response)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    use super::*;
    use crate::protocol::DeviceEntry;

    /// A server on loopback that answers each connection with the next of `answers`
    /// (status line, body) and reports the requests it read.
    async fn canned(
        answers: Vec<(&'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in answers {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                // The head, then as much body as its content-length says.
                let complete = |request: &[u8]| {
                    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        return false;
                    };
                    let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    request.len() >= end + 4 + length
                };
                while !complete(&request) {
                    let read = socket.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                requests.push(String::from_utf8_lossy(&request).into_owned());
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(answer.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
            requests
        });
        (origin, task)
    }

    fn credentials(server: &str) -> Credentials {
        Credentials {
            server: server.to_owned(),
            username: "alice".to_owned(),
            app_password: "secret-password".to_owned(),
            device: serde_json::from_value::<DeviceEntry>(serde_json::json!({
                "endpoint_id": ID,
                "name": "Mac",
                "product": "example-app",
                "platform": "macos",
                "version": "1.0.0",
                "registered_at": 1,
                "online": false,
                "last_seen_at": null,
                "accept_remote": false,
                "unattended": false,
                "services": [],
                "revoked_at": null,
            }))
            .unwrap(),
            pairing_open_until: None,
        }
    }

    const ID: &str = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";

    fn device_json(this: bool) -> serde_json::Value {
        serde_json::json!({
            "endpoint_id": ID,
            "name": "Mac",
            "platform": "macos",
            "version": "1.0.0",
            "registered_at": 1,
            "last_seen_at": 2,
            "licensed_until": 3,
            "this_device": this,
        })
    }

    #[tokio::test]
    async fn the_calls_send_the_credential_and_read_their_answers() {
        let account = serde_json::json!({
            "username": "alice",
            "display_name": "Alice",
            "product": "example-app",
            "entitlement": {
                "plan": "year", "tier": "default", "paid_until": 100, "active": true, "later": 1,
            },
            "seats": { "taken": 1, "limit": 5 },
            "devices": [device_json(true)],
            "licence": null,
            "licences_offered": true,
            "a_later_field": "ignored",
        });
        let issued = serde_json::json!({ "token": "a.b", "expires_at": 9, "renew_after": 5 });
        let redeemed = serde_json::json!({
            "product": "example-app",
            "plan": "year",
            "entitlement": { "plan": "year", "tier": "default", "paid_until": 200, "active": true },
        });
        let too_many = serde_json::json!({
            "error": "too_many_devices",
            "seats": { "taken": 1, "limit": 1 },
            "devices": [device_json(false)],
        });
        let (origin, server) = canned(vec![
            ("200 OK", account.to_string()),
            ("200 OK", issued.to_string()),
            ("409 Conflict", too_many.to_string()),
            ("403 Forbidden", r#"{"error":"not_entitled"}"#.to_owned()),
            ("404 Not Found", r#"{"error":"not_offered"}"#.to_owned()),
            ("204 No Content", String::new()),
            ("404 Not Found", r#"{"error":"not_found"}"#.to_owned()),
            ("401 Unauthorized", String::new()),
            ("401 Unauthorized", String::new()),
            ("204 No Content", String::new()),
            ("200 OK", redeemed.to_string()),
            ("404 Not Found", r#"{"error":"code_invalid"}"#.to_owned()),
            (
                "409 Conflict",
                r#"{"error":"code_used","by_this_account":true}"#.to_owned(),
            ),
            (
                "429 Too Many Requests\r\nretry-after: 42",
                r#"{"error":"rate_limited"}"#.to_owned(),
            ),
        ])
        .await;
        let client = Server::with_tls(&origin, crate::tests::tls()).unwrap();
        let credentials = credentials(client.origin());

        let info = client.account(&credentials).await.unwrap();
        assert_eq!(info.entitlement.unwrap().plan, "year");
        assert_eq!(info.devices[0].endpoint_id.to_hex(), ID);
        assert_eq!(
            client.licence(&credentials).await.unwrap(),
            LicenceAnswer::Issued(serde_json::from_value(issued).unwrap())
        );
        let LicenceAnswer::TooManyDevices(refusal) = client.licence(&credentials).await.unwrap()
        else {
            panic!("expected too_many_devices");
        };
        assert_eq!(refusal.seats.limit, 1);
        assert_eq!(
            client.licence(&credentials).await.unwrap(),
            LicenceAnswer::NotEntitled
        );
        assert!(matches!(
            client.licence(&credentials).await,
            Err(Error::Server { status: 404, code }) if code == "not_offered"
        ));
        let other: DeviceId = ID.parse().unwrap();
        client.remove_device(&credentials, &other).await.unwrap();
        assert!(matches!(
            client.remove_device(&credentials, &other).await,
            Err(Error::Server { status: 404, code }) if code == "not_found"
        ));
        assert!(matches!(
            client.account(&credentials).await,
            Err(Error::SignedOut)
        ));
        // Signing out a credential the server no longer takes is done already.
        client.sign_out(&credentials).await.unwrap();
        client.sign_out(&credentials).await.unwrap();
        let RedeemAnswer::Redeemed(answer) = client
            .redeem_code(&credentials, "abcde-fghjk-mnpqr-stvwx")
            .await
            .unwrap()
        else {
            panic!("expected a redeemed code");
        };
        assert_eq!(
            (answer.product.as_str(), answer.entitlement.paid_until),
            ("example-app", 200)
        );
        assert_eq!(
            client.redeem_code(&credentials, "x").await.unwrap(),
            RedeemAnswer::Invalid
        );
        assert_eq!(
            client.redeem_code(&credentials, "x").await.unwrap(),
            RedeemAnswer::Used {
                by_this_account: true
            }
        );
        assert_eq!(
            client.redeem_code(&credentials, "x").await.unwrap(),
            RedeemAnswer::RateLimited {
                retry_after: Some(Duration::from_secs(42))
            }
        );

        let requests = server.await.unwrap();
        let lines: Vec<&str> = requests
            .iter()
            .map(|request| request.lines().next().unwrap())
            .collect();
        assert_eq!(
            lines,
            [
                "GET /gono/v1/account HTTP/1.1",
                "POST /gono/v1/licence HTTP/1.1",
                "POST /gono/v1/licence HTTP/1.1",
                "POST /gono/v1/licence HTTP/1.1",
                "POST /gono/v1/licence HTTP/1.1",
                &format!("DELETE /gono/v1/devices/{ID} HTTP/1.1"),
                &format!("DELETE /gono/v1/devices/{ID} HTTP/1.1"),
                "GET /gono/v1/account HTTP/1.1",
                "DELETE /gono/v1/device HTTP/1.1",
                "DELETE /gono/v1/device HTTP/1.1",
                "POST /gono/v1/codes/redeem HTTP/1.1",
                "POST /gono/v1/codes/redeem HTTP/1.1",
                "POST /gono/v1/codes/redeem HTTP/1.1",
                "POST /gono/v1/codes/redeem HTTP/1.1",
            ]
        );
        assert!(
            requests[10].ends_with(r#"{"code":"abcde-fghjk-mnpqr-stvwx"}"#),
            "{}",
            requests[10]
        );
        // alice:secret-password
        assert!(
            requests
                .iter()
                .all(|r| r.contains("authorization: Basic YWxpY2U6c2VjcmV0LXBhc3N3b3Jk")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_credential_of_another_server_is_never_sent() {
        let client = Server::with_tls("http://127.0.0.1:9", crate::tests::tls()).unwrap();
        let credentials = credentials("https://other.example.com");
        assert!(matches!(
            client.account(&credentials).await,
            Err(Error::WrongServer { .. })
        ));
        assert!(matches!(
            client.sign_out(&credentials).await,
            Err(Error::WrongServer { .. })
        ));
    }
}
