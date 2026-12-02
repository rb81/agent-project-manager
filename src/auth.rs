//! Cryptographic helpers for Web UI admin passwords and session tokens.

use crate::{Error, Result};
use sha2::{Digest, Sha256};

const DEFAULT_ITERATIONS: u32 = 600_000;
const MIN_ITERATIONS: u32 = 10_000;
const MAX_ITERATIONS: u32 = 2_000_000;
const SALT_LEN: usize = 16;
const DK_LEN: usize = 32;
const SCHEME: &str = "pbkdf2_sha256";

/// Hash a password with a random salt using PBKDF2-HMAC-SHA256.
pub fn hash_password(password: &str) -> Result<String> {
    hash_password_with_iterations(password, DEFAULT_ITERATIONS)
}

/// Hash a password with a configurable iteration count (used by tests as well).
pub fn hash_password_with_iterations(password: &str, iterations: u32) -> Result<String> {
    let mut salt = [0u8; SALT_LEN];
    getrandom::fill(&mut salt).map_err(|_| Error::Invalid("random source unavailable"))?;
    let dk = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations);
    Ok(format!(
        "{SCHEME}${iterations}${}${}",
        hex_encode(&salt),
        hex_encode(&dk)
    ))
}

/// Verify a plaintext password against a stored PBKDF2-HMAC-SHA256 hash string.
pub fn verify_password(password: &str, encoded: &str) -> bool {
    let mut parts = encoded.split('$');
    let Some(scheme) = parts.next() else {
        return false;
    };
    let Some(iter_str) = parts.next() else {
        return false;
    };
    let Some(salt_hex) = parts.next() else {
        return false;
    };
    let Some(dk_hex) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || scheme != SCHEME {
        return false;
    }
    let Ok(iterations) = iter_str.parse::<u32>() else {
        return false;
    };
    if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
        return false;
    }
    let Some(salt) = hex_decode(salt_hex) else {
        return false;
    };
    let Some(expected) = hex_decode(dk_hex) else {
        return false;
    };
    if salt.len() != SALT_LEN || expected.len() != DK_LEN {
        return false;
    }
    let derived = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations);
    constant_time_eq(&derived, &expected)
}

/// Generate a cryptographically random 256-bit session token encoded as lowercase hex.
pub fn generate_session_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::Invalid("random source unavailable"))?;
    Ok(hex_encode(&bytes))
}

/// Prefix shared by every MCP bearer token, which makes leaked tokens easy to spot.
pub const MCP_TOKEN_PREFIX: &str = "apm_";
/// Length of the non-secret token prefix shown in the Web UI and CLI listings.
pub const MCP_TOKEN_DISPLAY_LEN: usize = 12;
const MCP_TOKEN_LEN: usize = MCP_TOKEN_PREFIX.len() + 64;

/// Generate an MCP bearer token: `apm_` followed by 256 random bits as lowercase hex.
pub fn generate_mcp_token() -> Result<String> {
    Ok(format!("{MCP_TOKEN_PREFIX}{}", generate_session_token()?))
}

/// Return whether a string has the exact shape of an MCP bearer token.
pub fn is_mcp_token_format(token: &str) -> bool {
    token.len() == MCP_TOKEN_LEN
        && token
            .strip_prefix(MCP_TOKEN_PREFIX)
            .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Hash a session token with SHA-256 before storing or querying in SQLite.
pub fn hash_token(token: &str) -> [u8; 32] {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Constant-time equality comparison for byte slices.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// RFC 2898 PBKDF2-HMAC-SHA256 producing a single 32-byte block (dkLen = 32).
fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; DK_LEN] {
    let (ipad, opad) = hmac_sha256_key_pads(password);
    let inner_base = Sha256::new_with_prefix(ipad);
    let outer_base = Sha256::new_with_prefix(opad);

    // U_1 = PRF(Password, Salt || INT_32_BE(1))
    let mut u = hmac_sha256_from_base(&inner_base, &outer_base, &[salt, &1u32.to_be_bytes()]);
    let mut acc = u;

    for _ in 1..iterations {
        u = hmac_sha256_from_base(&inner_base, &outer_base, &[&u]);
        for i in 0..DK_LEN {
            acc[i] ^= u[i];
        }
    }
    acc
}

fn hmac_sha256_key_pads(key: &[u8]) -> ([u8; 64], [u8; 64]) {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        block[..32].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = block[i] ^ 0x36;
        opad[i] = block[i] ^ 0x5c;
    }
    (ipad, opad)
}

fn hmac_sha256_from_base(inner_base: &Sha256, outer_base: &Sha256, chunks: &[&[u8]]) -> [u8; 32] {
    let mut inner = inner_base.clone();
    for chunk in chunks {
        inner.update(chunk);
    }
    let inner_digest = inner.finalize();

    let mut outer = outer_base.clone();
    outer.update(inner_digest);
    let digest = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if input.len() % 2 != 0 {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_hmac_sha256_matches_standard_vector() {
        // Standard PBKDF2-HMAC-SHA256 vector: password="password", salt="salt", c=1, dkLen=32
        let dk = pbkdf2_hmac_sha256(b"password", b"salt", 1);
        assert_eq!(
            hex_encode(&dk),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        // c=2
        let dk2 = pbkdf2_hmac_sha256(b"password", b"salt", 2);
        assert_eq!(
            hex_encode(&dk2),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
    }

    #[test]
    fn password_hash_and_verify_roundtrip() {
        let h1 = hash_password_with_iterations("correct-horse-battery", 10_000).unwrap();
        let h2 = hash_password_with_iterations("correct-horse-battery", 10_000).unwrap();
        assert_ne!(h1, h2, "each hash must use a fresh salt");
        assert!(verify_password("correct-horse-battery", &h1));
        assert!(!verify_password("wrong-password", &h1));
        assert!(!verify_password("correct-horse-battery", "invalid"));
    }
}
