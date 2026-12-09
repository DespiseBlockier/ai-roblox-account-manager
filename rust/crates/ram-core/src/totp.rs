//! Authenticator-app (TOTP, RFC 6238: SHA1, 6 digits, 30 s) and recovery codes. Ported from Authenticator.cs.

use hmac::{Hmac, Mac};
use rand::RngCore;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use zeroize::Zeroize;

use crate::error::{Error, Result};
use crate::models::VaultAuthentication;

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn new_secret() -> String {
    let mut bytes = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for b in bytes {
        buffer = (buffer << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    bytes.zeroize();
    out
}

fn decode(secret: &str) -> Result<[u8; 20]> {
    if secret.len() != 32 || !secret.bytes().all(|c| ALPHABET.contains(&c)) {
        return Err(Error::user("The authenticator setup key is invalid."));
    }
    let mut out = [0u8; 20];
    let (mut buffer, mut bits, mut index) = (0u32, 0u32, 0usize);
    for c in secret.bytes() {
        let v = ALPHABET.iter().position(|a| *a == c).unwrap() as u32;
        buffer = (buffer << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out[index] = (buffer >> bits) as u8;
            index += 1;
        }
    }
    Ok(out)
}

pub fn code(secret: &str, unix_seconds: i64) -> Result<String> {
    if unix_seconds < 0 {
        return Err(Error::user("Invalid time."));
    }
    let mut key = decode(secret)?;
    let mut mac = Hmac::<Sha1>::new_from_slice(&key).expect("any key length");
    key.zeroize();
    mac.update(&((unix_seconds / 30) as u64).to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = (hash[19] & 15) as usize;
    let value = u32::from_be_bytes([hash[offset], hash[offset + 1], hash[offset + 2], hash[offset + 3]]) & 0x7fff_ffff;
    Ok(format!("{:06}", value % 1_000_000))
}

/// Returns the accepted time step, or None. Steps at or below `last_accepted_step` are rejected (no replay).
pub fn verify(secret: &str, code_text: &str, last_accepted_step: i64, now_unix: i64) -> Option<i64> {
    let code_text = code_text.trim();
    if code_text.len() != 6 || !code_text.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let step = now_unix / 30;
    for candidate in [step, step - 1, step + 1] {
        if candidate > last_accepted_step && candidate >= 0 {
            if let Ok(expected) = code(secret, candidate * 30) {
                if bool::from(expected.as_bytes().ct_eq(code_text.as_bytes())) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn new_recovery_codes() -> Vec<String> {
    (0..8)
        .map(|_| {
            let mut bytes = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut bytes);
            let hex = hex::encode_upper(bytes);
            (0..4).map(|i| &hex[i * 8..i * 8 + 8]).collect::<Vec<_>>().join("-")
        })
        .collect()
}

pub fn recovery_hash(id: Uuid, code: &str) -> String {
    let normalized = code.trim().replace('-', "").to_uppercase();
    let input = format!("{}:{}", id.simple(), normalized);
    hex::encode_upper(Sha256::digest(input.as_bytes()))
}

/// Mirrors `otpauth://` provisioning used by the setup QR code.
pub fn provisioning_uri(secret: &str, account: &str) -> String {
    format!(
        "otpauth://totp/{}:{}?secret={secret}&issuer={}&algorithm=SHA1&digits=6&period=30",
        crate::target::escape_data("Roblox Account Manager"),
        crate::target::escape_data(account),
        crate::target::escape_data("Roblox Account Manager")
    )
}

pub fn validate(config: &VaultAuthentication) -> Result<()> {
    let invalid = || Error::user("The vault authentication settings are invalid.");
    if config.last_accepted_step < -1 || config.recovery_hashes.len() > 8 {
        return Err(invalid());
    }
    let mut seen = std::collections::HashSet::new();
    for h in &config.recovery_hashes {
        if h.len() != 64 || !h.bytes().all(|c| c.is_ascii_hexdigit()) || !seen.insert(h.to_ascii_uppercase()) {
            return Err(invalid());
        }
    }
    if config.enabled {
        if config.id.is_nil() {
            return Err(invalid());
        }
        let mut key = decode(&config.secret)?;
        key.zeroize();
    } else if !config.id.is_nil() || !config.secret.is_empty() || !config.recovery_hashes.is_empty() || config.last_accepted_step != -1 {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_vector() {
        // RFC 6238 SHA1 seed "12345678901234567890" in base32.
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(code(secret, 59).unwrap(), "287082");
        assert_eq!(code(secret, 1111111109).unwrap(), "081804");
        assert_eq!(verify(secret, "081804", -1, 1111111109), Some(1111111109 / 30));
        assert_eq!(verify(secret, "081804", 1111111109 / 30, 1111111109), None);
    }

    #[test]
    fn secrets_and_recovery() {
        let s = new_secret();
        assert_eq!(s.len(), 32);
        assert!(decode(&s).is_ok());
        let codes = new_recovery_codes();
        assert_eq!(codes.len(), 8);
        assert_eq!(codes[0].len(), 35);
        let id = Uuid::new_v4();
        assert_eq!(recovery_hash(id, &codes[0]), recovery_hash(id, &codes[0].to_lowercase().replace('-', "")));
    }
}
