//! The `http` import: the host's checks, and the transport to the internet.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use url::Url;

use crate::services::{HttpError, HttpRequest, HttpResponse, Transport};
use crate::{HTTP_BODY_BYTES, HTTP_TIMEOUT_SECONDS};

/// Headers that the transport sets itself.
const HOST_HEADERS: [&str; 5] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
];

/// The most redirects a request follows, all to its own host.
const MAX_REDIRECTS: usize = 5;

/// The host and port a URL goes to, as `http_hosts` names them: `host`, or `host:port` for a
/// port other than 443.
fn authority(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

/// Checks a request of a plugin before it is sent: HTTPS, to an allowed host, with headers the
/// host does not set and a body of at most [`HTTP_BODY_BYTES`].
pub(crate) fn check(request: &HttpRequest, allowed: &[String]) -> Result<(), HttpError> {
    if request.method.as_str().is_none() {
        return Err(HttpError::Forbidden(
            "plugins send GET, HEAD, POST, PUT, PATCH and DELETE only".into(),
        ));
    }
    let url = Url::parse(&request.url)
        .map_err(|error| HttpError::Forbidden(format!("invalid URL: {error}")))?;
    if url.scheme() != "https" {
        return Err(HttpError::Forbidden(
            "plugins send HTTPS requests only".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(HttpError::Forbidden(
            "URLs with credentials are not allowed".into(),
        ));
    }
    let authority =
        authority(&url).ok_or_else(|| HttpError::Forbidden("the URL has no host".into()))?;
    if !allowed.contains(&authority) {
        return Err(HttpError::Forbidden(format!(
            "{authority} is not in http_hosts"
        )));
    }
    if let Some((name, _)) = request
        .headers
        .iter()
        .find(|(name, _)| HOST_HEADERS.contains(&name.to_ascii_lowercase().as_str()))
    {
        return Err(HttpError::Forbidden(format!(
            "the host sets the header {name} itself"
        )));
    }
    if request.body.len() > HTTP_BODY_BYTES {
        return Err(HttpError::TooLarge);
    }
    Ok(())
}

/// HTTPS to the internet with reqwest: rustls with ring and the webpki roots (as the server's
/// other outgoing requests), HTTP/1.1, no proxy, 10 s, bodies of at most 1 MiB, and redirects
/// only to the request's own host.
pub struct Internet {
    client: reqwest::Client,
}

impl Internet {
    pub fn new() -> Result<Internet, String> {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let redirects = reqwest::redirect::Policy::custom(|attempt| {
            let first = attempt.previous().first().and_then(authority);
            if attempt.previous().len() > MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if attempt.url().scheme() == "https" && authority(attempt.url()) == first {
                attempt.follow()
            } else {
                // A redirect to another host comes back to the plugin as it is.
                attempt.stop()
            }
        });
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECONDS))
            .redirect(redirects)
            .no_proxy()
            .user_agent(concat!("gono-cloud/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Internet { client })
    }
}

fn describe(error: reqwest::Error) -> HttpError {
    if error.is_timeout() {
        return HttpError::Timeout;
    }
    let error = error.without_url();
    // reqwest's own text names the kind of failure; its sources say why.
    let mut text = error.to_string();
    let mut cause = std::error::Error::source(&error);
    while let Some(inner) = cause {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        cause = inner.source();
    }
    HttpError::Failed(text)
}

#[async_trait]
impl Transport for Internet {
    async fn send(
        &self,
        request: HttpRequest,
        allowed: &[String],
    ) -> Result<HttpResponse, HttpError> {
        check(&request, allowed)?;
        let name = request.method.as_str().unwrap_or_default();
        let method = reqwest::Method::from_bytes(name.as_bytes())
            .map_err(|error| HttpError::Failed(error.to_string()))?;
        let mut builder = self.client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let mut response = builder.body(request.body).send().await.map_err(describe)?;
        if response
            .content_length()
            .is_some_and(|length| length > HTTP_BODY_BYTES as u64)
        {
            return Err(HttpError::TooLarge);
        }
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(describe)? {
            if body.len() + chunk.len() > HTTP_BODY_BYTES {
                return Err(HttpError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Method;

    fn request(url: &str) -> HttpRequest {
        HttpRequest {
            method: Method::Get,
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    #[test]
    fn requests_go_to_allowed_hosts_over_https_only() {
        let allowed = vec![
            "api.example.com".to_owned(),
            "pay.example.com:8443".to_owned(),
        ];
        assert_eq!(
            check(&request("https://api.example.com/v3/pay"), &allowed),
            Ok(())
        );
        assert_eq!(
            check(&request("https://API.example.com:443/"), &allowed),
            Ok(())
        );
        assert_eq!(
            check(&request("https://pay.example.com:8443/x"), &allowed),
            Ok(())
        );
        for url in [
            "http://api.example.com/",
            "https://pay.example.com/",
            "https://evil.example.com/",
            "https://user:pw@api.example.com/",
            "https://api.example.com.evil.com/",
            "not a url",
        ] {
            assert!(
                matches!(check(&request(url), &allowed), Err(HttpError::Forbidden(_))),
                "{url}"
            );
        }

        let mut with_host = request("https://api.example.com/");
        with_host
            .headers
            .push(("Host".into(), "evil.example.com".into()));
        assert!(matches!(
            check(&with_host, &allowed),
            Err(HttpError::Forbidden(_))
        ));

        let mut large = request("https://api.example.com/");
        large.body = vec![0; HTTP_BODY_BYTES + 1];
        assert_eq!(check(&large, &allowed), Err(HttpError::TooLarge));
    }
}
