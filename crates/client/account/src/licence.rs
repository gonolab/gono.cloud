//! Checking licence tokens offline (`docs/account-api.md`, "Licence tokens").
//!
//! A product builds in the public keys of the server it trusts, by key ID, and checks every
//! token with a [`Verifier`]: its own, when it starts without network, and its peers', which
//! they show it to prove they are licensed.
//!
//! ```text
//! let verifier = Verifier::new("https://cloud.example.com")
//!     .with_key("cloud-2026-12", CURRENT_KEY)
//!     .with_key("cloud-2027-12", NEXT_KEY);
//! // A peer's token: bound to the key the peer authenticated with.
//! let licence = verifier.verify(&token, "example-app", &peer_id, now)?;
//! ```
//!
//! The signature is checked with ring (Ed25519, `context ‖ 0x00 ‖ payload`, the context being
//! `gono-licence v1`). Nothing in a token is acted on before its signature holds.

pub use gono_protocol::account::licence::{CONTEXT, Licence, LicenceError, VERSION};
use gono_protocol::{
    account::licence::{signed_bytes, split},
    connect::DeviceId,
};
use ring::signature::{ED25519, UnparsedPublicKey};

/// Checks licence tokens of one issuer against the public keys it signs with.
#[derive(Debug, Clone)]
pub struct Verifier {
    issuer: String,
    keys: Vec<(String, [u8; 32])>,
}

impl Verifier {
    /// A verifier of the tokens `issuer` signs: the server origin as tokens name it,
    /// `https://cloud.example.com` (scheme and host in lower case, no path, no trailing slash,
    /// the port only if it is not the scheme's). It trusts no key yet.
    pub fn new(issuer: &str) -> Self {
        Self {
            issuer: issuer.to_owned(),
            keys: Vec::new(),
        }
    }

    /// Trusts `public_key`, the issuer's Ed25519 public key of ID `kid`. A key ID added twice
    /// keeps its first key.
    #[must_use]
    pub fn with_key(mut self, kid: &str, public_key: [u8; 32]) -> Self {
        if !self.keys.iter().any(|(known, _)| known == kid) {
            self.keys.push((kid.to_owned(), public_key));
        }
        self
    }

    /// The token's licence if it is well formed, signed by a trusted key, issued by this
    /// verifier's issuer and for `product`, whether it has expired or not (to show what a
    /// device held). [`Verifier::verify`] decides whether a device is licensed.
    pub fn open(&self, token: &str, product: &str) -> Result<Licence, LicenceError> {
        let parts = split(token)?;
        let kid = &parts.licence.kid;
        let key = self
            .keys
            .iter()
            .find(|(known, _)| known == kid)
            .map(|(_, key)| key)
            .ok_or_else(|| LicenceError::UnknownKey(kid.clone()))?;
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&signed_bytes(&parts.payload), &parts.signature)
            .map_err(|_| LicenceError::BadSignature)?;
        let licence = parts.licence;
        if licence.issuer != self.issuer {
            return Err(LicenceError::WrongIssuer(licence.issuer));
        }
        if licence.product != product {
            return Err(LicenceError::WrongProduct(licence.product));
        }
        Ok(licence)
    }

    /// The token's licence if it licenses `device` for `product` at `now` (UNIX seconds):
    /// [`Verifier::open`]'s checks, then the device it was issued to, then `now < expires_at`.
    pub fn verify(
        &self,
        token: &str,
        product: &str,
        device: &DeviceId,
        now: i64,
    ) -> Result<Licence, LicenceError> {
        let licence = self.open(token, product)?;
        if licence.device != *device {
            return Err(LicenceError::WrongDevice);
        }
        if !licence.is_live(now) {
            return Err(LicenceError::Expired(licence.expires_at));
        }
        Ok(licence)
    }
}

/// A public key from 64 hex digits, as `gono-cloud licence public-key` prints it.
pub fn parse_public_key(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut key = [0u8; 32];
    for (byte, pair) in key.iter_mut().zip(hex.as_bytes().chunks(2)) {
        let pair = std::str::from_utf8(pair).ok()?;
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(key)
}

/// The test vector of `docs/account-api.md`: the server's test suite signs the same payload
/// with the same seed and must produce this token.
#[cfg(test)]
pub(crate) mod vector {
    /// The licence key's seed: bytes 0 to 31.
    pub const SEED: [u8; 32] = {
        let mut seed = [0u8; 32];
        let mut i = 0;
        while i < 32 {
            seed[i] = i as u8;
            i += 1;
        }
        seed
    };
    /// Its public key.
    pub const PUBLIC_KEY: &str = "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8";
    /// The payload, as the server serializes it.
    pub const PAYLOAD: &str = "{\"v\":1,\"kid\":\"test-2026-12\",\"issuer\":\"https://cloud.example.com\",\"product\":\"example-app\",\"account\":\"a_7Q2M9X4K8B1R5T3V\",\"device\":\"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\",\"plan\":\"pro-year\",\"tier\":\"pro\",\"features\":[\"rich-clipboard\"],\"paid_until\":1830297600,\"issued_at\":1764892800,\"expires_at\":1767484800,\"id\":\"l_Xq3MZb7RkT0aVd9L\"}";
    /// The token.
    pub const TOKEN: &str = "eyJ2IjoxLCJraWQiOiJ0ZXN0LTIwMjYtMTIiLCJpc3N1ZXIiOiJodHRwczovL2Nsb3VkLmV4YW1wbGUuY29tIiwicHJvZHVjdCI6ImV4YW1wbGUtYXBwIiwiYWNjb3VudCI6ImFfN1EyTTlYNEs4QjFSNVQzViIsImRldmljZSI6IjhhODhlM2RkNzQwOWYxOTVmZDUyZGIyZDNjYmE1ZDcyY2E2NzA5YmYxZDk0MTIxYmYzNzQ4ODAxYjQwZjZmNWMiLCJwbGFuIjoicHJvLXllYXIiLCJ0aWVyIjoicHJvIiwiZmVhdHVyZXMiOlsicmljaC1jbGlwYm9hcmQiXSwicGFpZF91bnRpbCI6MTgzMDI5NzYwMCwiaXNzdWVkX2F0IjoxNzY0ODkyODAwLCJleHBpcmVzX2F0IjoxNzY3NDg0ODAwLCJpZCI6ImxfWHEzTVpiN1JrVDBhVmQ5TCJ9.tWQVzhCDU_SP2Gc-DLYjwFcXFTn-WTN2E8OYGDrQBE9rkQLi2pKXer0iEic3kNrnI0d5_auUeFPcQ5vT7auHDw";
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    use super::{vector::*, *};

    const DEVICE: &str = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
    const ISSUED_AT: i64 = 1_764_892_800;
    const EXPIRES_AT: i64 = 1_767_484_800;

    fn pair(seed: &[u8; 32]) -> Ed25519KeyPair {
        Ed25519KeyPair::from_seed_unchecked(seed).unwrap()
    }

    fn public(seed: &[u8; 32]) -> [u8; 32] {
        pair(seed).public_key().as_ref().try_into().unwrap()
    }

    fn sign(seed: &[u8; 32], licence: &Licence) -> String {
        gono_protocol::account::licence::sign_with(licence, |bytes| {
            Ok::<_, ()>(pair(seed).sign(bytes).as_ref().try_into().unwrap())
        })
        .unwrap()
    }

    fn licence() -> Licence {
        serde_json::from_str(PAYLOAD).unwrap()
    }

    fn verifier() -> Verifier {
        Verifier::new("https://cloud.example.com")
            .with_key("test-2026-12", parse_public_key(PUBLIC_KEY).unwrap())
    }

    fn device() -> DeviceId {
        DEVICE.parse().unwrap()
    }

    #[test]
    fn the_test_vector_holds() {
        assert_eq!(hex(&public(&SEED)), PUBLIC_KEY);
        // The payload is the licence as serde serializes it, field for field.
        assert_eq!(serde_json::to_string(&licence()).unwrap(), PAYLOAD);
        let token = sign(&SEED, &licence());
        assert_eq!(token, TOKEN);
        let (payload, _) = TOKEN.split_once('.').unwrap();
        assert_eq!(URL_SAFE_NO_PAD.decode(payload).unwrap(), PAYLOAD.as_bytes());
        assert_eq!(
            verifier().verify(TOKEN, "example-app", &device(), ISSUED_AT),
            Ok(licence())
        );
    }

    #[test]
    fn tokens_are_refused_for_every_reason_in_turn() {
        let verifier = verifier();
        let device = device();
        let now = ISSUED_AT;
        assert_eq!(
            verifier.verify(TOKEN, "example-app", &device, EXPIRES_AT - 1),
            Ok(licence())
        );
        assert_eq!(
            verifier.verify(TOKEN, "example-app", &device, EXPIRES_AT),
            Err(LicenceError::Expired(EXPIRES_AT))
        );
        // `open` takes an expired token: it shows what a device held.
        assert_eq!(verifier.open(TOKEN, "example-app"), Ok(licence()));
        let other_device = DeviceId::from_bytes(&public(&[9; 32])).unwrap();
        assert_eq!(
            verifier.verify(TOKEN, "example-app", &other_device, now),
            Err(LicenceError::WrongDevice)
        );
        assert_eq!(
            verifier.verify(TOKEN, "example-remote", &device, now),
            Err(LicenceError::WrongProduct("example-app".to_owned()))
        );
        assert_eq!(
            Verifier::new("https://other.example.com")
                .with_key("test-2026-12", public(&SEED))
                .verify(TOKEN, "example-app", &device, now),
            Err(LicenceError::WrongIssuer(
                "https://cloud.example.com".to_owned()
            ))
        );
        // A key the verifier does not hold, and a key ID that names another key.
        assert_eq!(
            Verifier::new("https://cloud.example.com").verify(TOKEN, "example-app", &device, now),
            Err(LicenceError::UnknownKey("test-2026-12".to_owned()))
        );
        assert_eq!(
            Verifier::new("https://cloud.example.com")
                .with_key("test-2026-12", public(&[9; 32]))
                .verify(TOKEN, "example-app", &device, now),
            Err(LicenceError::BadSignature)
        );
        // A token signed by another key under the trusted key's ID.
        let forged = sign(&[9; 32], &licence());
        assert_eq!(
            verifier.verify(&forged, "example-app", &device, now),
            Err(LicenceError::BadSignature)
        );
        // A payload changed after signing: a later expiry.
        let (_, signature) = TOKEN.split_once('.').unwrap();
        let changed = PAYLOAD.replace("1767484800", "1867484800");
        let tampered = format!("{}.{signature}", URL_SAFE_NO_PAD.encode(changed));
        assert_eq!(
            verifier.verify(&tampered, "example-app", &device, now),
            Err(LicenceError::BadSignature)
        );
        // The same payload signed as something else than a licence (another context).
        let mut other_context = b"gono-connect login v1\0".to_vec();
        other_context.extend_from_slice(PAYLOAD.as_bytes());
        let signature = pair(&SEED).sign(&other_context);
        let replayed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(PAYLOAD),
            URL_SAFE_NO_PAD.encode(signature.as_ref())
        );
        assert_eq!(
            verifier.verify(&replayed, "example-app", &device, now),
            Err(LicenceError::BadSignature)
        );
        assert_eq!(
            verifier.verify("not a token", "example-app", &device, now),
            Err(LicenceError::Malformed)
        );
    }

    #[test]
    fn keys_rotate_by_id() {
        let next = [5; 32];
        let mut later = licence();
        later.kid = "test-2027-12".to_owned();
        let token = sign(&next, &later);
        let verifier = verifier().with_key("test-2027-12", public(&next));
        assert_eq!(
            verifier.verify(&token, "example-app", &device(), ISSUED_AT),
            Ok(later)
        );
        assert_eq!(
            verifier.verify(TOKEN, "example-app", &device(), ISSUED_AT),
            Ok(licence())
        );
        // A second key under a known ID changes nothing.
        let verifier = verifier.with_key("test-2026-12", public(&next));
        assert_eq!(
            verifier.verify(TOKEN, "example-app", &device(), ISSUED_AT),
            Ok(licence())
        );
    }

    #[test]
    fn perpetual_licences_verify_and_cover_the_releases_of_their_update_period() {
        let mut perpetual = licence();
        perpetual.perpetual = true;
        perpetual.updates_until = Some(ISSUED_AT + 100);
        let token = sign(&SEED, &perpetual);
        let verified = verifier()
            .verify(&token, "example-app", &device(), ISSUED_AT)
            .unwrap();
        assert!(verified.perpetual);
        assert!(verified.covers_release(ISSUED_AT + 99));
        assert!(!verified.covers_release(ISSUED_AT + 100));
        // A licence that is not perpetual covers every release while it is valid.
        assert!(licence().covers_release(ISSUED_AT + 10_000_000));
    }

    #[test]
    fn public_keys_are_64_hex_digits() {
        assert_eq!(parse_public_key(PUBLIC_KEY), Some(public(&SEED)));
        assert_eq!(
            parse_public_key(&PUBLIC_KEY.to_ascii_uppercase()),
            Some(public(&SEED))
        );
        assert_eq!(parse_public_key(&PUBLIC_KEY[2..]), None);
        assert_eq!(parse_public_key(&format!("{}zz", &PUBLIC_KEY[2..])), None);
        assert_eq!(parse_public_key(&format!("{}é", &PUBLIC_KEY[3..])), None);
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}
