//! [`DeviceKey`]: the device's Ed25519 key, or a way to sign with it.
//!
//! The device proves its key by signing statements (protocol 2.3). This crate holds the key
//! itself only when the product gives it the 32-byte seed; a product that keeps its key in a key
//! store, or uses the same key elsewhere, gives a signing callback instead.
//!
//! **Domain separation.** Everything this crate has the key sign is `context ‖ 0x00 ‖ JSON`,
//! where the context is `gono-connect <kind> v1` ([`STATEMENT_PREFIX`] and a kind). No such
//! message can be taken for a TLS 1.3 `CertificateVerify` input, which starts with 64 spaces, so
//! a key that is also a TLS identity stays safe to use here. A callback may refuse any message
//! that does not start with [`STATEMENT_PREFIX`].

use std::{fmt, sync::Arc};

use gono_protocol::connect::{DeviceId, Signed, Statement};
use ring::signature::{Ed25519KeyPair, KeyPair as _};

use crate::{Error, Result};

/// How every message this crate asks a [`DeviceKey`] to sign starts: the statement contexts of
/// protocol 2.3 are `gono-connect <kind> v1`, followed by a zero byte.
pub const STATEMENT_PREFIX: &[u8] = b"gono-connect ";

/// The error a signing callback returns.
pub type SignError = Box<dyn std::error::Error + Send + Sync>;

/// A signing callback: the Ed25519 signature of the message, by the device's key.
type SignFn = dyn Fn(&[u8]) -> Result<[u8; 64], SignError> + Send + Sync;

/// What signs.
#[derive(Clone)]
enum Signer {
    /// A key pair made from the seed (ring).
    Seed(Arc<Ed25519KeyPair>),
    /// The product's callback.
    Callback(Arc<SignFn>),
}

/// The device's Ed25519 key, or a way to sign with it. Cloning is cheap.
#[derive(Clone)]
pub struct DeviceKey {
    id: DeviceId,
    signer: Signer,
}

impl DeviceKey {
    /// The key of the 32-byte Ed25519 seed (RFC 8032's private key; iroh's
    /// `SecretKey::to_bytes`). Ed25519 signatures are deterministic, so they are the same as
    /// iroh's for the same seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let pair =
            Ed25519KeyPair::from_seed_unchecked(seed).expect("ring takes every seed of 32 bytes");
        let public: [u8; 32] = pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("an Ed25519 public key has 32 bytes");
        Self {
            id: DeviceId::from_bytes(&public).expect("ring derives a point on the curve"),
            signer: Signer::Seed(Arc::new(pair)),
        }
    }

    /// The key `id`, held elsewhere: `sign` returns the Ed25519 signature of a message by the
    /// key of `id`. It is called for the messages of the module documentation only, all
    /// starting with [`STATEMENT_PREFIX`]; it may refuse others. An error ends the call that
    /// needed the signature with [`Error::Sign`].
    pub fn with_signer(
        id: DeviceId,
        sign: impl Fn(&[u8]) -> Result<[u8; 64], SignError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            id,
            signer: Signer::Callback(Arc::new(sign)),
        }
    }

    /// The device ID: the public key.
    pub fn id(&self) -> DeviceId {
        self.id
    }

    /// Signs `statement`, whose signer must be this key (protocol 2.3).
    pub(crate) fn sign(&self, statement: &Statement) -> Result<Signed> {
        Signed::sign_with(statement, |message| match &self.signer {
            Signer::Seed(pair) => {
                pair.sign(message).as_ref().try_into().map_err(|_| {
                    Error::Sign("ring made a signature of the wrong length".to_owned())
                })
            }
            Signer::Callback(sign) => sign(message).map_err(|err| Error::Sign(err.to_string())),
        })
    }
}

impl fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.signer {
            Signer::Seed(_) => "seed",
            Signer::Callback(_) => "callback",
        };
        f.debug_struct("DeviceKey")
            .field("id", &self.id)
            .field("signer", &kind)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use gono_protocol::connect::statement::Login;

    use super::*;

    fn login(id: DeviceId) -> Statement {
        Statement::Login(Login {
            server: "https://cloud.example.com".to_owned(),
            endpoint_id: id,
            challenge: "Y2hhbGxlbmdl".to_owned(),
        })
    }

    #[test]
    fn seeds_sign_as_iroh_does() {
        let seed = [7; 32];
        let key = DeviceKey::from_seed(&seed);
        let iroh = iroh_base::SecretKey::from_bytes(&seed);
        assert_eq!(key.id(), DeviceId::from(iroh.public()));
        let statement = login(key.id());
        let signed = key.sign(&statement).unwrap();
        assert_eq!(signed, Signed::sign(&statement, &iroh));
        assert_eq!(signed.open().unwrap(), statement);
        assert!(format!("{key:?}").contains("seed"));
    }

    #[test]
    fn callbacks_sign_statements_only() {
        let pair = Arc::new(Ed25519KeyPair::from_seed_unchecked(&[9; 32]).unwrap());
        let id = DeviceId::from_bytes(pair.public_key().as_ref().try_into().unwrap()).unwrap();
        let signer = Arc::clone(&pair);
        let key = DeviceKey::with_signer(id, move |message| {
            if !message.starts_with(STATEMENT_PREFIX) {
                return Err("not a gono-connect statement".into());
            }
            Ok(signer.sign(message).as_ref().try_into()?)
        });
        let statement = login(id);
        let signed = key.sign(&statement).unwrap();
        assert_eq!(signed.open().unwrap(), statement);
        assert_eq!(
            signed,
            DeviceKey::from_seed(&[9; 32]).sign(&statement).unwrap()
        );

        let failing = DeviceKey::with_signer(id, |_| Err("the key store is locked".into()));
        assert!(matches!(
            failing.sign(&statement),
            Err(Error::Sign(message)) if message == "the key store is locked"
        ));
    }
}
