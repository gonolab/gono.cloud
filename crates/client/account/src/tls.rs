//! The TLS client configuration of [`Server::new`](crate::Server::new): ring, TLS 1.2 and 1.3,
//! the Mozilla roots of `webpki-roots` (the roots gono-connect and iroh's relay client use), and
//! nothing from the platform. A product that wants the platform's roots builds its own
//! configuration and passes it to [`Server::with_tls`](crate::Server::with_tls).

use std::sync::Arc;

use rustls::{ClientConfig, RootCertStore};

/// The client configuration of [`Server::new`](crate::Server::new).
pub(crate) fn webpki_client_config() -> ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}
