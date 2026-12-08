//! Licence tokens (`docs/account-api.md`, "Licence tokens"): the server's signed word that a
//! device of an account may use a product's paid features until a time.
//!
//! The construction is the one of the connect protocol's signed statements (protocol 2.3) with
//! a context of its own:
//!
//! - the payload is a [`Licence`] as UTF-8 JSON, serialized once by the server;
//! - the signature is Ed25519 by the server's licence key over
//!   `"gono-licence v1" ‖ 0x00 ‖ payload` ([`signed_bytes`]);
//! - the token is `base64url(payload) "." base64url(signature)`, without padding.
//!
//! There is no algorithm header to trust: the algorithm is Ed25519, and the key ID (`kid`)
//! sits inside the signed payload. The context keeps a token from being taken for any other
//! statement, and any other statement from being taken for a token.
//!
//! This crate has no Ed25519 implementation: [`sign_with`] takes the signature from a callback
//! (the server signs with ring), and [`split`] only takes a token apart. `gono-account`'s
//! `licence` module verifies tokens.
//!
//! **The verifier's rule.** A device is licensed while `now < expires_at`. The server sets
//! `expires_at` to the earlier of `issued_at` plus the token lifetime and `paid_until` plus its
//! grace period, so a token never outlives what was paid for. `tier` and `features` say what
//! the device may use; `plan` and `paid_until` are for display.
//!
//! **Perpetual licences** (`perpetual: true`) never lapse: their tokens expire after the token
//! lifetime only, and devices renew them as any other. `updates_until` is the end of the
//! licence's update period: a release of the product made before then is covered, a later one
//! is not ([`Licence::covers_release`]).

use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::connect::DeviceId;

/// The signature context: the signed bytes start with it and a zero byte.
pub const CONTEXT: &str = "gono-licence v1";

/// The payload version this crate reads and writes ([`Licence::v`]).
pub const VERSION: u32 = 1;

/// The largest payload, in bytes. A payload is about 360 bytes, a feature adds up to 67, and
/// the fields of a product's plugin up to 2048 together.
pub const MAX_PAYLOAD_BYTES: usize = 4096;

/// The length of an Ed25519 signature.
pub const SIGNATURE_BYTES: usize = 64;

/// The payload of a licence token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Licence {
    /// The payload version, [`VERSION`]. A verifier refuses others.
    pub v: u32,
    /// The ID of the key that signed it: verifiers hold the public keys by ID, so keys can
    /// rotate.
    pub kid: String,
    /// The server origin that issued it, `https://cloud.example.com`.
    pub issuer: String,
    /// The product it licenses.
    pub product: String,
    /// The account, as an opaque ID of the account and product: random, never derived from
    /// the account's name, email address or phone number. Paired devices see it.
    pub account: String,
    /// The device it was issued to, as its key (64 lowercase hex digits). A peer compares it
    /// with the key the device authenticated with.
    pub device: DeviceId,
    /// The plan of the account's latest grant, by the ID the server's configuration gives it
    /// (`month`, `pro-year`, ...).
    pub plan: String,
    /// The tier of that plan (`default` for a product without tiers, `basic`, `pro`, ...):
    /// what the product's paid features depend on.
    pub tier: String,
    /// What the tier includes, as the server's configuration names it (`rich-clipboard`, ...):
    /// a product may switch features on by them instead of by the tier.
    pub features: Vec<String>,
    /// The account is paid up until then, UNIX seconds.
    pub paid_until: i64,
    /// When the server issued it, UNIX seconds.
    pub issued_at: i64,
    /// The device is licensed until then (exclusive), UNIX seconds.
    pub expires_at: i64,
    /// The token's own ID.
    pub id: String,
    /// A perpetual licence: the account holds the tier for good. Left out when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub perpetual: bool,
    /// Of a perpetual licence: the end of its update period, UNIX seconds. Releases of the
    /// product made before then are covered. Left out of other tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates_until: Option<i64>,
    /// Fields the product's plugin added (`licence-claims`), by name: never one of the
    /// engine's ([`Licence::is_engine_field`]). Verifiers that do not know them ignore them.
    #[serde(flatten, default)]
    pub claims: BTreeMap<String, serde_json::Value>,
}

/// The fields of a token that are the engine's: a product's plugin may add others only.
pub const ENGINE_FIELDS: &[&str] = &[
    "v",
    "kid",
    "issuer",
    "product",
    "account",
    "device",
    "plan",
    "tier",
    "features",
    "paid_until",
    "issued_at",
    "expires_at",
    "id",
    "perpetual",
    "updates_until",
];

impl Licence {
    /// Whether `name` is a field of the engine's ([`ENGINE_FIELDS`], with the ones a later
    /// version may add).
    pub fn is_engine_field(name: &str) -> bool {
        ENGINE_FIELDS.contains(&name)
    }

    /// Whether it licenses its device at `now` (UNIX seconds): `now < expires_at`.
    pub fn is_live(&self, now: i64) -> bool {
        now < self.expires_at
    }

    /// Whether its tier includes `feature` (one of [`Licence::features`]).
    pub fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|each| each == feature)
    }

    /// Whether it covers a release of the product made at `released_at` (UNIX seconds): every
    /// release for a licence that is not perpetual (its token expires with what was paid), and
    /// for a perpetual licence the releases made before its update period ended.
    pub fn covers_release(&self, released_at: i64) -> bool {
        !self.perpetual || self.updates_until.is_some_and(|until| released_at < until)
    }
}

/// Why a token is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LicenceError {
    /// Not a token: not two base64url parts, too large, or not a payload.
    #[error("malformed licence token")]
    Malformed,
    /// Another payload version than [`VERSION`].
    #[error("licence token of version {0}")]
    UnsupportedVersion(u32),
    /// Signed by a key the verifier does not hold (its `kid`).
    #[error("licence token signed by an unknown key {0:?}")]
    UnknownKey(String),
    /// The signature does not hold.
    #[error("bad licence token signature")]
    BadSignature,
    /// Issued by another server than the one the verifier trusts.
    #[error("licence token of another issuer {0:?}")]
    WrongIssuer(String),
    /// Issued for another product.
    #[error("licence token for another product {0:?}")]
    WrongProduct(String),
    /// Issued to another device.
    #[error("licence token of another device")]
    WrongDevice,
    /// Expired: `now` is not before `expires_at`.
    #[error("licence token expired at {0}")]
    Expired(i64),
}

/// The bytes a signature covers: [`CONTEXT`] ‖ 0x00 ‖ `payload`.
pub fn signed_bytes(payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(CONTEXT.len() + 1 + payload.len());
    bytes.extend_from_slice(CONTEXT.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(payload);
    bytes
}

/// Serializes `licence` and has `sign` sign it: `sign` gets [`signed_bytes`] of the payload
/// and returns the Ed25519 signature of the licence key over them. Returns the token.
pub fn sign_with<E>(
    licence: &Licence,
    sign: impl FnOnce(&[u8]) -> Result<[u8; SIGNATURE_BYTES], E>,
) -> Result<String, E> {
    let payload = serde_json::to_vec(licence).unwrap_or_default();
    let signature = sign(&signed_bytes(&payload))?;
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&payload),
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

/// A token taken apart, its signature not yet verified. Nothing in it may be acted on before
/// the signature holds: read `licence.kid` to find the key, then verify `signature` over
/// [`signed_bytes`] of `payload`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unverified {
    /// The payload as it was signed.
    pub payload: Vec<u8>,
    /// The signature.
    pub signature: [u8; SIGNATURE_BYTES],
    /// The payload, parsed.
    pub licence: Licence,
}

/// Takes `token` apart without verifying it: [`LicenceError::Malformed`] unless it is two
/// base64url parts without padding, a payload of at most [`MAX_PAYLOAD_BYTES`] that parses,
/// and a signature of 64 bytes; [`LicenceError::UnsupportedVersion`] for another `v`.
pub fn split(token: &str) -> Result<Unverified, LicenceError> {
    // Base64 grows by 4/3; refuse oversized input before decoding it.
    if token.len() > (MAX_PAYLOAD_BYTES + SIGNATURE_BYTES) / 3 * 4 + 8 {
        return Err(LicenceError::Malformed);
    }
    let (payload, signature) = token.split_once('.').ok_or(LicenceError::Malformed)?;
    let payload = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| LicenceError::Malformed)?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(LicenceError::Malformed);
    }
    let signature: [u8; SIGNATURE_BYTES] = URL_SAFE_NO_PAD
        .decode(signature)
        .ok()
        .and_then(|signature| signature.try_into().ok())
        .ok_or(LicenceError::Malformed)?;
    // The version first, so that a later payload that no longer parses as this one is
    // reported as what it is.
    #[derive(Deserialize)]
    struct Version {
        v: u32,
    }
    let Version { v } = serde_json::from_slice(&payload).map_err(|_| LicenceError::Malformed)?;
    if v != VERSION {
        return Err(LicenceError::UnsupportedVersion(v));
    }
    let licence = serde_json::from_slice(&payload).map_err(|_| LicenceError::Malformed)?;
    Ok(Unverified {
        payload,
        signature,
        licence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn licence() -> Licence {
        Licence {
            v: VERSION,
            kid: "cloud-2026-12".to_owned(),
            issuer: "https://cloud.example.com".to_owned(),
            product: "example-app".to_owned(),
            account: "a_7Q2M9X4K8B1R5T3V".to_owned(),
            device: "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
                .parse()
                .unwrap(),
            plan: "pro-year".to_owned(),
            tier: "pro".to_owned(),
            features: vec!["rich-clipboard".to_owned()],
            paid_until: 1_830_297_600,
            issued_at: 1_764_892_800,
            expires_at: 1_767_484_800,
            id: "l_Xq3MZb7RkT0aVd9L".to_owned(),
            perpetual: false,
            updates_until: None,
            claims: BTreeMap::new(),
        }
    }

    #[test]
    fn perpetual_licences_carry_their_update_period() {
        let plain = serde_json::to_value(licence()).unwrap();
        assert!(plain.get("perpetual").is_none() && plain.get("updates_until").is_none());
        assert!(licence().covers_release(i64::MAX));
        let perpetual = Licence {
            perpetual: true,
            updates_until: Some(1_830_297_600),
            ..licence()
        };
        let value = serde_json::to_value(&perpetual).unwrap();
        assert_eq!(value["perpetual"], true);
        assert_eq!(value["updates_until"], 1_830_297_600);
        let token = sign_with(&perpetual, |_| Ok::<_, ()>([7; SIGNATURE_BYTES])).unwrap();
        let parts = split(&token).unwrap();
        assert_eq!(parts.licence, perpetual);
        assert!(parts.licence.claims.is_empty());
        assert!(perpetual.covers_release(1_830_297_599));
        assert!(!perpetual.covers_release(1_830_297_600));
    }

    #[test]
    fn tokens_are_payload_and_signature_and_come_apart_again() {
        let mut signed = Vec::new();
        let token = sign_with(&licence(), |bytes| {
            signed = bytes.to_vec();
            Ok::<_, ()>([7; SIGNATURE_BYTES])
        })
        .unwrap();
        assert!(signed.starts_with(b"gono-licence v1\0{\"v\":1,"));
        let parts = split(&token).unwrap();
        assert_eq!(parts.licence, licence());
        assert!(parts.licence.has_feature("rich-clipboard"));
        assert!(!parts.licence.has_feature("files"));
        assert_eq!(parts.signature, [7; SIGNATURE_BYTES]);
        assert_eq!(signed_bytes(&parts.payload), signed);
        assert!(!token.contains('='));
        assert!(token.len() < 600, "{}", token.len());
        assert!(parts.licence.is_live(1_767_484_799));
        assert!(!parts.licence.is_live(1_767_484_800));
    }

    #[test]
    fn malformed_tokens_and_other_versions_are_refused() {
        let token = sign_with(&licence(), |_| Ok::<_, ()>([7; SIGNATURE_BYTES])).unwrap();
        let (payload, signature) = token.split_once('.').unwrap();
        for bad in [
            "",
            ".",
            payload,
            &format!("{payload}.{signature}="),
            &format!("{payload}.{}", &signature[..10]),
            &format!("{payload}.{signature}.{signature}"),
            &format!("{}.{signature}", URL_SAFE_NO_PAD.encode(b"{\"v\":1}")),
            &format!("{}.{signature}", URL_SAFE_NO_PAD.encode(b"[]")),
            &format!("{}.{signature}", "A".repeat(4000)),
        ] {
            assert_eq!(split(bad), Err(LicenceError::Malformed), "{bad}");
        }
        let later = URL_SAFE_NO_PAD.encode(b"{\"v\":2,\"anything\":true}");
        assert_eq!(
            split(&format!("{later}.{signature}")),
            Err(LicenceError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn other_payload_fields_are_claims() {
        let mut value = serde_json::to_value(licence()).unwrap();
        value["later"] = "field".into();
        let payload = serde_json::to_vec(&value).unwrap();
        let token = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(&payload),
            URL_SAFE_NO_PAD.encode([0; SIGNATURE_BYTES])
        );
        let parts = split(&token).unwrap();
        let mut expected = licence();
        expected
            .claims
            .insert("later".to_owned(), serde_json::json!("field"));
        assert_eq!(parts.licence, expected);
        // The signature covers the payload as sent, unknown fields included.
        assert_eq!(parts.payload, payload);
    }

    #[test]
    fn plugin_claims_sit_beside_the_engine_fields() {
        let mut with_claims = licence();
        with_claims
            .claims
            .insert("edition".to_owned(), serde_json::json!("school"));
        with_claims
            .claims
            .insert("max_rooms".to_owned(), serde_json::json!(40));
        let value = serde_json::to_value(&with_claims).unwrap();
        assert_eq!(value["edition"], "school");
        assert_eq!(value["max_rooms"], 40);
        assert_eq!(value["product"], "example-app");
        let token = sign_with(&with_claims, |_| Ok::<_, ()>([7; SIGNATURE_BYTES])).unwrap();
        assert_eq!(split(&token).unwrap().licence, with_claims);
        for field in ["plan", "paid_until", "features", "id"] {
            assert!(Licence::is_engine_field(field), "{field}");
        }
        assert!(!Licence::is_engine_field("edition"));
    }
}
