//! Envelope encryption for tenant provider keys (`app_secrets`).
//!
//! Two levels, because the two things being protected have different lifetimes:
//!
//! - **payload** — the provider key itself, sealed with a random per-secret *data key*;
//! - **data key** — sealed with `HARNESS_MASTER_KEY` and stored beside the payload.
//!
//! Rotating the master key therefore rewraps ~60 bytes per secret instead of re-encrypting
//! every payload: one `rewrap` pass, no plaintext in the loop, and `key_version` records
//! which master key wrapped a row so a rotation can be verified rather than assumed.
//!
//! Boundary: this protects tenant provider keys. The deployment's own infrastructure
//! secrets (database URL, S3 credentials, admin key) stay in the environment and are out
//! of scope; there is no KMS and no HSM in v0.1, and that is a documented choice rather
//! than an oversight.

use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{AeadCore, Aes256Gcm, Key, Nonce};
use anyhow::{bail, Context};
use base64::Engine as _;

pub const NONCE_LEN: usize = 12;
pub const KEY_LEN: usize = 32;

/// One sealed value, exactly as it lives in `app_secrets`.
#[derive(Debug, Clone)]
pub struct Sealed {
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub wrapped_key: Vec<u8>,
    pub wrap_nonce: Vec<u8>,
    pub key_version: i32,
}

/// Parse a master key from `HARNESS_MASTER_KEY`: base64 (standard or url-safe) or hex,
/// 32 bytes either way. Anything else is refused at boot rather than at the first read —
/// a deployment that cannot decrypt its own secrets should not start.
pub fn parse_master_key(raw: &str) -> anyhow::Result<[u8; KEY_LEN]> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("HARNESS_MASTER_KEY is empty");
    }
    let bytes = if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        hex::decode(raw).context("hex master key")?
    } else {
        // base64: accept both alphabets
        base64::engine::general_purpose::STANDARD
            .decode(raw)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw))
            .context("HARNESS_MASTER_KEY must be 32 bytes as base64 or hex")?
    };
    if bytes.len() != KEY_LEN {
        bail!(
            "HARNESS_MASTER_KEY must be 32 bytes (decoded {}); generate one with `openssl rand -base64 32`",
            bytes.len()
        );
    }
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn cipher(master: &[u8; KEY_LEN]) -> Aes256Gcm {
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(master))
}

/// Seal a provider key with a fresh data key, wrapped by `master`.
pub fn seal(
    master: &[u8; KEY_LEN],
    master_version: i32,
    plaintext: &[u8],
) -> anyhow::Result<Sealed> {
    let data_key = Aes256Gcm::generate_key(&mut OsRng);
    let payload_nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ciphertext = cipher(data_key.as_slice().try_into().expect("32-byte data key"))
        .encrypt(&payload_nonce, plaintext)
        .map_err(|_| anyhow::anyhow!("sealing the payload failed"))?;

    let wrap_nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let wrapped_key = cipher(master)
        .encrypt(&wrap_nonce, data_key.as_slice())
        .map_err(|_| anyhow::anyhow!("wrapping the data key failed"))?;

    Ok(Sealed {
        nonce: payload_nonce.to_vec(),
        ciphertext,
        wrapped_key,
        wrap_nonce: wrap_nonce.to_vec(),
        key_version: master_version,
    })
}

/// Open one row with `master`. Fails closed: a wrong key or a tampered payload is an
/// error, never an empty string.
pub fn open(master: &[u8; KEY_LEN], sealed: &Sealed) -> anyhow::Result<Vec<u8>> {
    if sealed.wrapped_key.is_empty() || sealed.wrap_nonce.len() != NONCE_LEN {
        bail!("this secret predates envelope encryption and cannot be opened; set it again");
    }
    let wrap_nonce = Nonce::from_slice(&sealed.wrap_nonce);
    let data_key = cipher(master)
        .decrypt(wrap_nonce, sealed.wrapped_key.as_slice())
        .map_err(|_| anyhow::anyhow!("master key does not unwrap this secret (wrong version?)"))?;
    let key: [u8; KEY_LEN] = data_key
        .as_slice()
        .try_into()
        .context("unwrapped data key is not 32 bytes")?;
    let nonce = Nonce::from_slice(&sealed.nonce);
    cipher(&key)
        .decrypt(nonce, sealed.ciphertext.as_slice())
        .map_err(|_| anyhow::anyhow!("payload failed to decrypt (tampered?)"))
}

/// Rewrap a data key from one master key to another, leaving the payload untouched.
pub fn rewrap(
    old: &[u8; KEY_LEN],
    new: &[u8; KEY_LEN],
    new_version: i32,
    sealed: &Sealed,
) -> anyhow::Result<Sealed> {
    let wrap_nonce = Nonce::from_slice(&sealed.wrap_nonce);
    let data_key = cipher(old)
        .decrypt(wrap_nonce, sealed.wrapped_key.as_slice())
        .map_err(|_| anyhow::anyhow!("old master key does not unwrap this secret"))?;
    let new_nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let wrapped_key = cipher(new)
        .encrypt(&new_nonce, data_key.as_slice())
        .map_err(|_| anyhow::anyhow!("rewrapping failed"))?;
    Ok(Sealed {
        nonce: sealed.nonce.clone(),
        ciphertext: sealed.ciphertext.clone(),
        wrapped_key,
        wrap_nonce: new_nonce.to_vec(),
        key_version: new_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> [u8; KEY_LEN] {
        [byte; KEY_LEN]
    }

    #[test]
    fn a_sealed_secret_round_trips_and_never_contains_the_plaintext() {
        let sealed = seal(&key(1), 1, b"sk-or-v1-super-secret").expect("seal");
        assert!(!sealed.ciphertext.windows(8).any(|w| w == b"sk-or-v1"));
        assert_eq!(
            open(&key(1), &sealed).expect("open"),
            b"sk-or-v1-super-secret"
        );
    }

    #[test]
    fn the_wrong_master_key_fails_closed() {
        let sealed = seal(&key(1), 1, b"value").expect("seal");
        let err = open(&key(2), &sealed).expect_err("wrong key");
        assert!(format!("{err}").contains("does not unwrap"), "{err}");
    }

    #[test]
    fn a_tampered_payload_fails_closed() {
        let mut sealed = seal(&key(3), 1, b"value").expect("seal");
        sealed.ciphertext[0] ^= 0xff;
        assert!(open(&key(3), &sealed).is_err());
    }

    #[test]
    fn rewrapping_changes_the_wrapper_only() {
        let sealed = seal(&key(1), 1, b"provider-key").expect("seal");
        let rewrapped = rewrap(&key(1), &key(9), 2, &sealed).expect("rewrap");
        assert_eq!(rewrapped.key_version, 2);
        assert_eq!(rewrapped.ciphertext, sealed.ciphertext, "payload untouched");
        assert_ne!(rewrapped.wrapped_key, sealed.wrapped_key);
        // the new master opens it, the old one no longer does
        assert_eq!(open(&key(9), &rewrapped).expect("new key"), b"provider-key");
        assert!(open(&key(1), &rewrapped).is_err());
    }

    #[test]
    fn a_pre_envelope_row_is_refused_with_an_action() {
        let sealed = Sealed {
            nonce: vec![0; NONCE_LEN],
            ciphertext: vec![1, 2, 3],
            wrapped_key: Vec::new(),
            wrap_nonce: Vec::new(),
            key_version: 1,
        };
        let err = open(&key(1), &sealed).expect_err("legacy row");
        assert!(format!("{err}").contains("set it again"), "{err}");
    }

    #[test]
    fn a_master_key_is_32_bytes_in_either_encoding() {
        let raw = [7u8; KEY_LEN];
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        assert_eq!(parse_master_key(&b64).expect("base64"), raw);
        assert_eq!(parse_master_key(&hex::encode(raw)).expect("hex"), raw);
        assert!(parse_master_key("too-short").is_err());
        assert!(
            parse_master_key(&base64::engine::general_purpose::STANDARD.encode([0u8; 16])).is_err()
        );
    }
}
