//! The licence key and the tokens it signs (`docs/account-api.md`, "Licence tokens").
//!
//! The key is an Ed25519 seed of 32 bytes in the file of `licence.key_file`, made once by
//! `gono-cloud licence keygen` and never replaced: products build its public key in, by the key
//! ID of `licence.key_id`. A new key gets a new ID, and products that trust both keep working
//! through the change. The format of the tokens is `gono_protocol::account::licence`;
//! [`crate::entitlements`] decides who gets one.

use std::{fmt, path::Path};

pub use gono_protocol::account::licence::Licence;
use gono_protocol::account::licence::sign_with;
use rand::RngExt as _;
use ring::signature::{Ed25519KeyPair, KeyPair as _};

use crate::{
    error::Result,
    sealing::{create_key_file, read_key_file},
};

/// The server's licence key and its ID.
pub struct LicenceKey {
    kid: String,
    pair: Ed25519KeyPair,
    public: [u8; 32],
}

impl fmt::Debug for LicenceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LicenceKey({}, {})", self.kid, self.public_key_hex())
    }
}

impl LicenceKey {
    /// The key of the 32-byte Ed25519 `seed`, with the ID `kid`.
    pub fn from_seed(kid: &str, seed: &[u8; 32]) -> Self {
        let pair =
            Ed25519KeyPair::from_seed_unchecked(seed).expect("ring takes every seed of 32 bytes");
        let public = pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("an Ed25519 public key has 32 bytes");
        Self {
            kid: kid.to_owned(),
            pair,
            public,
        }
    }

    /// Reads the key file at `path` (32 bytes, or 64 hex digits) as the key `kid`. `None` if
    /// the file does not exist.
    pub fn load(path: &Path, kid: &str) -> Result<Option<Self>> {
        Ok(read_key_file(path)?.map(|seed| Self::from_seed(kid, &seed)))
    }

    /// Creates the key file at `path` with a new random seed, readable by its owner and group
    /// only. Returns `false` if it exists already: a key is never replaced.
    pub fn create(path: &Path) -> Result<bool> {
        create_key_file(path, 0o640)
    }

    /// The key ID tokens carry.
    pub fn kid(&self) -> &str {
        &self.kid
    }

    /// The public key, which products build in.
    pub fn public_key(&self) -> [u8; 32] {
        self.public
    }

    /// The public key as 64 lowercase hex digits.
    pub fn public_key_hex(&self) -> String {
        self.public
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Signs `licence`, whose `kid` must be this key's: the token.
    pub fn sign(&self, licence: &Licence) -> String {
        debug_assert_eq!(licence.kid, self.kid);
        let signed = sign_with(licence, |bytes| {
            let signature: [u8; 64] = self
                .pair
                .sign(bytes)
                .as_ref()
                .try_into()
                .expect("an Ed25519 signature has 64 bytes");
            Ok::<_, std::convert::Infallible>(signature)
        });
        match signed {
            Ok(token) => token,
            Err(never) => match never {},
        }
    }
}

/// A random ID: `prefix` and 16 characters of `[0-9A-Za-z]` (95 bits). Licence tokens carry
/// one for themselves (`l_`) and one for the account (`a_`, [`crate::entitlements`]).
pub fn random_id(prefix: &str) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut rng = rand::rng();
    let mut id = String::with_capacity(prefix.len() + 16);
    id.push_str(prefix);
    for _ in 0..16 {
        id.push(char::from(ALPHABET[rng.random_range(0..ALPHABET.len())]));
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test vector of `docs/account-api.md`, which `gono-account`'s verifier pins too.
    const SEED: [u8; 32] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31,
    ];
    const PUBLIC_KEY: &str = "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8";
    const PAYLOAD: &str = "{\"v\":1,\"kid\":\"test-2026-12\",\"issuer\":\"https://cloud.example.com\",\"product\":\"example-app\",\"account\":\"a_7Q2M9X4K8B1R5T3V\",\"device\":\"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c\",\"plan\":\"pro-year\",\"tier\":\"pro\",\"features\":[\"rich-clipboard\"],\"paid_until\":1830297600,\"issued_at\":1764892800,\"expires_at\":1767484800,\"id\":\"l_Xq3MZb7RkT0aVd9L\"}";
    const TOKEN: &str = "eyJ2IjoxLCJraWQiOiJ0ZXN0LTIwMjYtMTIiLCJpc3N1ZXIiOiJodHRwczovL2Nsb3VkLmV4YW1wbGUuY29tIiwicHJvZHVjdCI6ImV4YW1wbGUtYXBwIiwiYWNjb3VudCI6ImFfN1EyTTlYNEs4QjFSNVQzViIsImRldmljZSI6IjhhODhlM2RkNzQwOWYxOTVmZDUyZGIyZDNjYmE1ZDcyY2E2NzA5YmYxZDk0MTIxYmYzNzQ4ODAxYjQwZjZmNWMiLCJwbGFuIjoicHJvLXllYXIiLCJ0aWVyIjoicHJvIiwiZmVhdHVyZXMiOlsicmljaC1jbGlwYm9hcmQiXSwicGFpZF91bnRpbCI6MTgzMDI5NzYwMCwiaXNzdWVkX2F0IjoxNzY0ODkyODAwLCJleHBpcmVzX2F0IjoxNzY3NDg0ODAwLCJpZCI6ImxfWHEzTVpiN1JrVDBhVmQ5TCJ9.tWQVzhCDU_SP2Gc-DLYjwFcXFTn-WTN2E8OYGDrQBE9rkQLi2pKXer0iEic3kNrnI0d5_auUeFPcQ5vT7auHDw";

    #[test]
    fn the_server_signs_the_test_vector() {
        let key = LicenceKey::from_seed("test-2026-12", &SEED);
        assert_eq!(key.public_key_hex(), PUBLIC_KEY);
        assert_eq!(key.kid(), "test-2026-12");
        let licence: Licence = serde_json::from_str(PAYLOAD).unwrap();
        assert_eq!(key.sign(&licence), TOKEN);
        assert!(format!("{key:?}").contains(PUBLIC_KEY));
    }

    #[test]
    fn key_files_are_made_once_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("licence.key");
        assert!(LicenceKey::load(&path, "k").unwrap().is_none());
        assert!(LicenceKey::create(&path).unwrap());
        assert!(!LicenceKey::create(&path).unwrap(), "never replaced");
        let key = LicenceKey::load(&path, "k").unwrap().unwrap();
        assert_eq!(
            LicenceKey::load(&path, "k").unwrap().unwrap().public_key(),
            key.public_key()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o640, "{mode:o}");
        }
        // 64 hex digits work as well.
        std::fs::write(dir.path().join("hex.key"), format!("{}\n", hex(&SEED))).unwrap();
        let from_hex = LicenceKey::load(&dir.path().join("hex.key"), "k")
            .unwrap()
            .unwrap();
        assert_eq!(from_hex.public_key_hex(), PUBLIC_KEY);
    }

    #[test]
    fn random_ids_have_their_prefix_and_16_characters() {
        let id = random_id("a_");
        assert_eq!(id.len(), 18);
        assert!(id.starts_with("a_"));
        assert!(id[2..].bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(random_id("a_"), random_id("a_"));
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}
