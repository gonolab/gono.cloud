//! The `crypto` import: keys by name, read from the files of `keys`, and the operations on them.
//! Plugins never see the bytes of a named key.
//!
//! A key file is, by its content:
//! - a PEM private key: PKCS#8 (RSA, ECDSA P-256, Ed25519) or PKCS#1 (`RSA PRIVATE KEY`),
//!   for `sign` (and `verify` with its public half);
//! - a PEM public key (`PUBLIC KEY`) or certificate (`CERTIFICATE`), for `verify` and, for
//!   certificates, `verify-chain`;
//! - anything else: a secret for `hmac-sha256`, `keyed-digest` and AEAD, the file's bytes (a
//!   UTF-8 file without its trailing line breaks).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use ring::rand::SystemRandom;
use ring::signature::{
    self, EcdsaKeyPair, Ed25519KeyPair, KeyPair as _, RsaKeyPair, UnparsedPublicKey,
};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, SubjectPublicKeyInfoDer, UnixTime};
use x509_parser::prelude::{FromDer, X509Certificate};
use x509_parser::x509::SubjectPublicKeyInfo;

use super::bindings::gono::commerce::crypto::{
    AeadAlgorithm, Certificate, CertificateSource, Error, KeyedDigestAlgorithm, PublicKey, Secret,
    SignatureAlgorithm,
};
use crate::LoadError;

const OID_RSA: &str = "1.2.840.113549.1.1.1";
const OID_RSA_PSS: &str = "1.2.840.113549.1.1.10";
const OID_EC: &str = "1.2.840.10045.2.1";
const OID_ED25519: &str = "1.3.101.112";

enum Key {
    Rsa(RsaKeyPair),
    Ecdsa {
        asn1: Box<EcdsaKeyPair>,
        fixed: Box<EcdsaKeyPair>,
    },
    Ed25519(Ed25519KeyPair),
    /// A public key, as SubjectPublicKeyInfo DER.
    Public(Vec<u8>),
    /// A certificate's DER and its public key.
    Certificate {
        der: Vec<u8>,
        spki: Vec<u8>,
    },
    Secret(Vec<u8>),
}

/// The keys of one plugin.
#[derive(Default)]
pub(crate) struct Keys {
    keys: BTreeMap<String, Key>,
}

impl Keys {
    /// Reads the key files. Their names are checked as the configuration checks them, so a
    /// fixture cannot use a name that `[payments.<id>.keys]` would refuse.
    pub(crate) fn load(files: &BTreeMap<String, PathBuf>) -> Result<Keys, LoadError> {
        let mut keys = BTreeMap::new();
        for (name, path) in files {
            let error = |message: String| LoadError::Key {
                name: name.clone(),
                path: path.clone(),
                message,
            };
            if !gono_server_core::plugin_config::is_id(name) {
                return Err(error(
                    "not a key name (1 to 32 lower-case letters, digits and `-`)".to_owned(),
                ));
            }
            let bytes = std::fs::read(path).map_err(|e| error(e.to_string()))?;
            keys.insert(name.clone(), read_key(&bytes).map_err(error)?);
        }
        Ok(Keys { keys })
    }

    fn get(&self, name: &str) -> Result<&Key, Error> {
        self.keys
            .get(name)
            .ok_or_else(|| Error::UnknownKey(name.to_owned()))
    }

    /// The secret `name` as text for an HTTP header (`http.send-with-secrets`): `None` when it
    /// is no secret of the plugin's keys, or not UTF-8 text without control characters.
    pub(crate) fn secret_text(&self, name: &str) -> Option<&str> {
        match self.keys.get(name)? {
            Key::Secret(bytes) => std::str::from_utf8(bytes)
                .ok()
                .filter(|text| !text.is_empty() && !text.chars().any(char::is_control)),
            _ => None,
        }
    }

    fn secret<'a>(&'a self, secret: &'a Secret) -> Result<&'a [u8], Error> {
        match secret {
            Secret::Bytes(bytes) => Ok(bytes),
            Secret::Named(name) => match self.get(name)? {
                Key::Secret(bytes) => Ok(bytes),
                _ => Err(Error::InvalidKey(format!("`{name}` is not a secret"))),
            },
            Secret::Other(other) => Err(unsupported("a secret", other)),
        }
    }

    pub(crate) fn hmac_sha256(&self, key: &Secret, data: &[u8]) -> Result<Vec<u8>, Error> {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, self.secret(key)?);
        Ok(ring::hmac::sign(&key, data).as_ref().to_vec())
    }

    /// The digest of `data` followed by the bytes of the secret `key`.
    pub(crate) fn keyed_digest(
        &self,
        key: &Secret,
        algorithm: KeyedDigestAlgorithm,
        data: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let secret = self.secret(key)?;
        let mut message = Vec::with_capacity(data.len() + secret.len());
        message.extend_from_slice(data);
        message.extend_from_slice(secret);
        Ok(match algorithm {
            KeyedDigestAlgorithm::Md5 => {
                use md5::Digest as _;
                md5::Md5::digest(&message).to_vec()
            }
            KeyedDigestAlgorithm::HmacSha256 => {
                let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
                ring::hmac::sign(&key, &message).as_ref().to_vec()
            }
            KeyedDigestAlgorithm::Other(other) => {
                return Err(unsupported("a keyed digest", &other));
            }
        })
    }

    pub(crate) fn sign(
        &self,
        name: &str,
        algorithm: SignatureAlgorithm,
        data: &[u8],
    ) -> Result<Vec<u8>, Error> {
        if let SignatureAlgorithm::Other(other) = &algorithm {
            return Err(unsupported("a signature", other));
        }
        let rng = SystemRandom::new();
        let failed = |_| Error::InvalidInput("signing failed".into());
        let wrong = || {
            Error::InvalidKey(format!(
                "`{name}` cannot sign with {}",
                algorithm_name(&algorithm)
            ))
        };
        match (self.get(name)?, &algorithm) {
            (
                Key::Rsa(key),
                SignatureAlgorithm::RsaPkcs1Sha256 | SignatureAlgorithm::RsaPssSha256,
            ) => {
                let padding: &'static dyn signature::RsaEncoding = match &algorithm {
                    SignatureAlgorithm::RsaPkcs1Sha256 => &signature::RSA_PKCS1_SHA256,
                    _ => &signature::RSA_PSS_SHA256,
                };
                let mut signature = vec![0; key.public().modulus_len()];
                key.sign(padding, &rng, data, &mut signature)
                    .map_err(failed)?;
                Ok(signature)
            }
            (Key::Ecdsa { asn1, .. }, SignatureAlgorithm::EcdsaP256Sha256) => {
                Ok(asn1.sign(&rng, data).map_err(failed)?.as_ref().to_vec())
            }
            (Key::Ecdsa { fixed, .. }, SignatureAlgorithm::EcdsaP256Sha256Fixed) => {
                Ok(fixed.sign(&rng, data).map_err(failed)?.as_ref().to_vec())
            }
            (Key::Ed25519(key), SignatureAlgorithm::Ed25519) => {
                Ok(key.sign(data).as_ref().to_vec())
            }
            (Key::Public(_) | Key::Certificate { .. } | Key::Secret(_), _) => {
                Err(Error::InvalidKey(format!("`{name}` is not a private key")))
            }
            _ => Err(wrong()),
        }
    }

    pub(crate) fn verify(
        &self,
        key: &PublicKey,
        algorithm: SignatureAlgorithm,
        data: &[u8],
        signature: &[u8],
    ) -> Result<bool, Error> {
        let raw = match key {
            PublicKey::Named(name) => match self.get(name)? {
                Key::Rsa(key) => key.public_key().as_ref().to_vec(),
                Key::Ecdsa { asn1, .. } => asn1.public_key().as_ref().to_vec(),
                Key::Ed25519(key) => key.public_key().as_ref().to_vec(),
                Key::Public(spki) | Key::Certificate { spki, .. } => public_key_bits(spki)?,
                Key::Secret(_) => {
                    return Err(Error::InvalidKey(format!(
                        "`{name}` is a secret, not a key"
                    )));
                }
            },
            PublicKey::Pem(pem) => {
                public_key_bits(&spki_of_pem(pem.as_bytes()).map_err(Error::InvalidKey)?)?
            }
            PublicKey::Spki(der) => public_key_bits(der)?,
            PublicKey::Other(other) => return Err(unsupported("a public key", other)),
        };
        let verification: &'static dyn signature::VerificationAlgorithm = match algorithm {
            SignatureAlgorithm::RsaPkcs1Sha256 => &signature::RSA_PKCS1_2048_8192_SHA256,
            SignatureAlgorithm::RsaPssSha256 => &signature::RSA_PSS_2048_8192_SHA256,
            SignatureAlgorithm::EcdsaP256Sha256 => &signature::ECDSA_P256_SHA256_ASN1,
            SignatureAlgorithm::EcdsaP256Sha256Fixed => &signature::ECDSA_P256_SHA256_FIXED,
            SignatureAlgorithm::Ed25519 => &signature::ED25519,
            SignatureAlgorithm::Other(other) => return Err(unsupported("a signature", &other)),
        };
        Ok(UnparsedPublicKey::new(verification, raw)
            .verify(data, signature)
            .is_ok())
    }

    pub(crate) fn aead(
        &self,
        key: &Secret,
        algorithm: AeadAlgorithm,
        nonce: &[u8],
        aad: &[u8],
        data: Vec<u8>,
        encrypt: bool,
    ) -> Result<Vec<u8>, Error> {
        use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
        if let AeadAlgorithm::Other(other) = &algorithm {
            return Err(unsupported("an AEAD", other));
        }
        let key = UnboundKey::new(&AES_256_GCM, self.secret(key)?)
            .map_err(|_| Error::InvalidKey("AES-256-GCM takes a key of 32 bytes".into()))?;
        let key = LessSafeKey::new(key);
        let nonce = Nonce::try_assume_unique_for_key(nonce)
            .map_err(|_| Error::InvalidInput("AES-256-GCM takes a nonce of 12 bytes".into()))?;
        let mut data = data;
        if encrypt {
            key.seal_in_place_append_tag(nonce, Aad::from(aad), &mut data)
                .map_err(|_| Error::InvalidInput("encryption failed".into()))?;
            Ok(data)
        } else {
            let plain = key
                .open_in_place(nonce, Aad::from(aad), &mut data)
                .map_err(|_| Error::DecryptFailed)?;
            Ok(plain.to_vec())
        }
    }

    fn certificates(
        &self,
        sources: &[CertificateSource],
    ) -> Result<Vec<CertificateDer<'static>>, Error> {
        let mut certificates = Vec::new();
        for source in sources {
            match source {
                CertificateSource::Named(name) => match self.get(name)? {
                    Key::Certificate { der, .. } => {
                        certificates.push(CertificateDer::from(der.clone()));
                    }
                    _ => return Err(Error::InvalidKey(format!("`{name}` is not a certificate"))),
                },
                CertificateSource::Pem(pem) => {
                    let before = certificates.len();
                    for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
                        certificates.push(certificate.map_err(|e| {
                            Error::InvalidInput(format!("invalid PEM certificate: {e}"))
                        })?);
                    }
                    if certificates.len() == before {
                        return Err(Error::InvalidInput("no certificate in the PEM text".into()));
                    }
                }
                CertificateSource::Der(der) => certificates.push(CertificateDer::from(der.clone())),
                CertificateSource::Other(other) => {
                    return Err(unsupported("a certificate source", other));
                }
            }
        }
        Ok(certificates)
    }

    /// Checks that `chain` (the end entity first, then intermediates) leads to one of `roots` at
    /// `at`, whatever its extended key usage, and returns the end entity's fields.
    pub(crate) fn verify_chain(
        &self,
        chain: &[CertificateSource],
        roots: &[CertificateSource],
        at: i64,
    ) -> Result<Certificate, Error> {
        let chain = self.certificates(chain)?;
        let roots = self.certificates(roots)?;
        let (end_entity, intermediates) = chain
            .split_first()
            .ok_or_else(|| Error::InvalidInput("the chain is empty".into()))?;
        let anchors = roots
            .iter()
            .map(|root| webpki::anchor_from_trusted_cert(root).map(|anchor| anchor.to_owned()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| Error::InvalidInput(format!("invalid root certificate: {e}")))?;
        let entity = webpki::EndEntityCert::try_from(end_entity)
            .map_err(|e| Error::InvalidInput(format!("invalid certificate: {e}")))?;
        let time = UnixTime::since_unix_epoch(Duration::from_secs(at.max(0) as u64));
        entity
            .verify_for_usage(
                webpki::ALL_VERIFICATION_ALGS,
                &anchors,
                intermediates,
                time,
                AnyUsage,
                None,
                None,
            )
            .map_err(|e| Error::Untrusted(e.to_string()))?;
        certificate_fields(end_entity).map_err(Error::InvalidInput)
    }
}

/// Accepts any extended key usage: plugins check certificates of payment platforms, not of TLS
/// servers.
struct AnyUsage;

impl webpki::ExtendedKeyUsageValidator for AnyUsage {
    fn validate(&self, _: webpki::KeyPurposeIdIter<'_, '_>) -> Result<(), webpki::Error> {
        Ok(())
    }
}

fn algorithm_name(algorithm: &SignatureAlgorithm) -> &str {
    match algorithm {
        SignatureAlgorithm::RsaPkcs1Sha256 => "rsa-pkcs1-sha256",
        SignatureAlgorithm::RsaPssSha256 => "rsa-pss-sha256",
        SignatureAlgorithm::EcdsaP256Sha256 => "ecdsa-p256-sha256",
        SignatureAlgorithm::EcdsaP256Sha256Fixed => "ecdsa-p256-sha256-fixed",
        SignatureAlgorithm::Ed25519 => "ed25519",
        SignatureAlgorithm::Other(other) => &other.name,
    }
}

/// The answer to an `other` case of a later server: this server does not know it.
fn unsupported(what: &str, other: &crate::types::Extension) -> Error {
    Error::Unsupported(format!("{what} of kind `{}`", other.name))
}

fn read_key(bytes: &[u8]) -> Result<Key, String> {
    if !bytes.windows(11).any(|window| window == b"-----BEGIN ") {
        let mut secret = bytes;
        if std::str::from_utf8(bytes).is_ok() {
            while let [rest @ .., b'\n' | b'\r'] = secret {
                secret = rest;
            }
        }
        if secret.is_empty() {
            return Err("the file is empty".into());
        }
        return Ok(Key::Secret(secret.to_vec()));
    }
    if let Ok(key) = PrivateKeyDer::from_pem_slice(bytes) {
        return private_key(&key);
    }
    if let Ok(certificate) = CertificateDer::from_pem_slice(bytes) {
        let spki = spki_of_certificate(&certificate)?;
        return Ok(Key::Certificate {
            der: certificate.to_vec(),
            spki,
        });
    }
    if let Ok(spki) = SubjectPublicKeyInfoDer::from_pem_slice(bytes) {
        public_key_bits(spki.as_ref()).map_err(|e| format!("{e:?}"))?;
        return Ok(Key::Public(spki.to_vec()));
    }
    Err("no PEM private key, public key or certificate in the file".into())
}

fn private_key(key: &PrivateKeyDer<'_>) -> Result<Key, String> {
    let rng = SystemRandom::new();
    match key {
        PrivateKeyDer::Pkcs1(der) => RsaKeyPair::from_der(der.secret_pkcs1_der())
            .map(Key::Rsa)
            .map_err(|e| format!("invalid RSA key: {e}")),
        PrivateKeyDer::Pkcs8(der) => {
            let der = der.secret_pkcs8_der();
            if let Ok(key) = RsaKeyPair::from_pkcs8(der) {
                return Ok(Key::Rsa(key));
            }
            if let (Ok(asn1), Ok(fixed)) = (
                EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_ASN1_SIGNING, der, &rng),
                EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, der, &rng),
            ) {
                return Ok(Key::Ecdsa {
                    asn1: Box::new(asn1),
                    fixed: Box::new(fixed),
                });
            }
            if let Ok(key) = Ed25519KeyPair::from_pkcs8_maybe_unchecked(der) {
                return Ok(Key::Ed25519(key));
            }
            Err("a PKCS#8 key of a kind other than RSA (2048 to 8192 bits), ECDSA P-256 or Ed25519".into())
        }
        PrivateKeyDer::Sec1(_) => Err(
            "an EC key in SEC1 form; convert it to PKCS#8: openssl pkcs8 -topk8 -nocrypt -in KEY -out KEY.pk8".into(),
        ),
        _ => Err("an unknown kind of private key".into()),
    }
}

fn spki_of_certificate(certificate: &CertificateDer<'_>) -> Result<Vec<u8>, String> {
    let (_, parsed) =
        X509Certificate::from_der(certificate).map_err(|e| format!("invalid certificate: {e}"))?;
    Ok(parsed.public_key().raw.to_vec())
}

/// The SubjectPublicKeyInfo of a PEM public key or certificate.
fn spki_of_pem(pem: &[u8]) -> Result<Vec<u8>, String> {
    if let Ok(spki) = SubjectPublicKeyInfoDer::from_pem_slice(pem) {
        return Ok(spki.to_vec());
    }
    if let Ok(certificate) = CertificateDer::from_pem_slice(pem) {
        return spki_of_certificate(&certificate);
    }
    Err("no PEM public key or certificate".into())
}

/// The key bits of a SubjectPublicKeyInfo, in the form ring verifies with.
fn public_key_bits(spki: &[u8]) -> Result<Vec<u8>, Error> {
    let (_, info) = SubjectPublicKeyInfo::from_der(spki)
        .map_err(|e| Error::InvalidKey(format!("invalid public key: {e}")))?;
    let bits = info.subject_public_key.data.to_vec();
    match info.algorithm.algorithm.to_id_string().as_str() {
        OID_RSA | OID_RSA_PSS => Ok(bits),
        OID_EC if bits.len() == 65 && bits[0] == 4 => Ok(bits),
        OID_EC => Err(Error::InvalidKey("an EC key, but not on P-256".into())),
        OID_ED25519 => Ok(bits),
        other => Err(Error::InvalidKey(format!(
            "a public key of algorithm {other}"
        ))),
    }
}

fn certificate_fields(der: &CertificateDer<'_>) -> Result<Certificate, String> {
    let (_, parsed) =
        X509Certificate::from_der(der).map_err(|e| format!("invalid certificate: {e}"))?;
    Ok(Certificate {
        subject: parsed.subject().to_string(),
        issuer: parsed.issuer().to_string(),
        serial: parsed
            .raw_serial()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        not_before: parsed.validity().not_before.timestamp(),
        not_after: parsed.validity().not_after.timestamp(),
        spki: parsed.public_key().raw.to_vec(),
        extra: String::new(),
    })
}

/// SHA-256 of `data`.
pub(crate) fn sha256(data: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .to_vec()
}
