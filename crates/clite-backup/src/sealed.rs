//! The `.env` of a backup, sealed with the user's passphrase: PBKDF2-HMAC-SHA256 makes a key
//! of the passphrase and a random salt, ChaCha20-Poly1305 encrypts and authenticates.
//!
//! The passphrase never leaves the machine and is never stored in the backup. Without it the
//! sealed part cannot be read, and a wrong one, or a sealed part that was changed, is refused
//! as one and the same error.

use std::num::NonZeroU32;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

pub const CIPHER: &str = "chacha20-poly1305";
pub const KDF: &str = "pbkdf2-hmac-sha256";
/// OWASP's figure for PBKDF2-HMAC-SHA256 (2023).
pub const DEFAULT_ITERATIONS: u32 = 600_000;
/// What a sealed part may ask for when it is opened: fewer is too weak to have been made here,
/// more would keep the machine busy for minutes.
const MIN_ITERATIONS: u32 = 1_000;
const MAX_ITERATIONS: u32 = 10_000_000;
const SALT_LEN: usize = 16;
/// Ties the ciphertext to what it is, so it cannot be passed off as something else.
const AAD: &[u8] = b"clite-backup/env/v1";

/// The sealed `.env`. `keys` names the variables inside (names only, never values), so a
/// restore can say what it would change before the passphrase is given.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sealed {
    pub cipher: String,
    pub kdf: String,
    pub iterations: u32,
    pub salt: String,
    pub nonce: String,
    pub data: String,
    #[serde(default)]
    pub keys: Vec<String>,
}

fn key_of(passphrase: &str, salt: &[u8], iterations: u32) -> anyhow::Result<LessSafeKey> {
    let rounds = NonZeroU32::new(iterations).ok_or_else(|| anyhow::anyhow!("no PBKDF2 iterations"))?;
    let mut key = [0u8; 32];
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, rounds, salt, passphrase.as_bytes(), &mut key);
    let unbound =
        UnboundKey::new(&CHACHA20_POLY1305, &key).map_err(|_| anyhow::anyhow!("could not make the key"))?;
    key.fill(0);
    Ok(LessSafeKey::new(unbound))
}

/// Seal `plain` with `passphrase`.
pub fn seal(plain: &[u8], passphrase: &str, iterations: u32, keys: Vec<String>) -> anyhow::Result<Sealed> {
    anyhow::ensure!(!passphrase.is_empty(), "the passphrase is empty");
    let random = SystemRandom::new();
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    random.fill(&mut salt).map_err(|_| anyhow::anyhow!("no random numbers"))?;
    random.fill(&mut nonce).map_err(|_| anyhow::anyhow!("no random numbers"))?;
    let key = key_of(passphrase, &salt, iterations)?;
    let mut data = plain.to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(AAD), &mut data)
        .map_err(|_| anyhow::anyhow!("could not encrypt"))?;
    Ok(Sealed {
        cipher: CIPHER.into(),
        kdf: KDF.into(),
        iterations,
        salt: STANDARD.encode(salt),
        nonce: STANDARD.encode(nonce),
        data: STANDARD.encode(data),
        keys,
    })
}

/// What `sealed` holds, when `passphrase` is the one it was sealed with.
pub fn open(sealed: &Sealed, passphrase: &str) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        sealed.cipher == CIPHER && sealed.kdf == KDF,
        "the backup's credentials are sealed in a way this version does not know ({}, {})",
        sealed.cipher,
        sealed.kdf
    );
    anyhow::ensure!(
        (MIN_ITERATIONS..=MAX_ITERATIONS).contains(&sealed.iterations),
        "the backup's credentials ask for {} key rounds, which this version does not accept",
        sealed.iterations
    );
    let refused = || anyhow::anyhow!("wrong passphrase, or the backup was changed");
    let salt = STANDARD.decode(&sealed.salt).map_err(|_| refused())?;
    let nonce: [u8; NONCE_LEN] =
        STANDARD.decode(&sealed.nonce).ok().and_then(|n| n.try_into().ok()).ok_or_else(refused)?;
    let mut data = STANDARD.decode(&sealed.data).map_err(|_| refused())?;
    let key = key_of(passphrase, &salt, sealed.iterations)?;
    let plain = key
        .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(AAD), &mut data)
        .map_err(|_| refused())?;
    Ok(plain.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_passphrase_opens_it() {
        let sealed =
            seal(b"OPENAI_API_KEY=sk-1\n", "correct horse", 1_000, vec!["OPENAI_API_KEY".into()]).unwrap();
        assert!(!sealed.data.contains("sk-1"));
        assert_eq!(open(&sealed, "correct horse").unwrap(), b"OPENAI_API_KEY=sk-1\n");
        let wrong = open(&sealed, "correct horsE").unwrap_err().to_string();
        assert!(wrong.contains("wrong passphrase"), "{wrong}");
        // Two seals of the same text differ (fresh salt and nonce).
        let again = seal(b"OPENAI_API_KEY=sk-1\n", "correct horse", 1_000, Vec::new()).unwrap();
        assert_ne!(sealed.data, again.data);
    }

    #[test]
    fn a_changed_sealed_part_is_refused() {
        let mut sealed = seal(b"A=1\n", "pass phrase", 1_000, Vec::new()).unwrap();
        let mut bytes = STANDARD.decode(&sealed.data).unwrap();
        bytes[0] ^= 1;
        sealed.data = STANDARD.encode(bytes);
        assert!(open(&sealed, "pass phrase").is_err());
        sealed.iterations = 1;
        assert!(open(&sealed, "pass phrase").unwrap_err().to_string().contains("key rounds"));
    }
}
