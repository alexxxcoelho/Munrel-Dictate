// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! PKCE (RFC 7636) primitives — verifier, S256 challenge, CSRF state.

use rand::Rng;
use sha2::Digest;
use uuid::Uuid;

/// Generate a cryptographically random code verifier (64 URL-safe chars).
pub fn generate_code_verifier() -> String {
    let mut bytes = [0u8; 48];
    rand::rng().fill_bytes(&mut bytes);
    base64url_encode(&bytes)
}

/// Compute the S256 code challenge from a verifier: `base64url(sha256(verifier))`.
pub fn generate_code_challenge(verifier: &str) -> String {
    let hash = sha2::Sha256::digest(verifier.as_bytes());
    base64url_encode(&hash)
}

/// Generate a random CSRF state token.
pub fn generate_state() -> String {
    Uuid::new_v4().to_string()
}

/// Minimal BASE64URL encoding (no padding) without external crate.
pub fn base64url_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4 + 2) / 3);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i] as u32;
        let b1 = if i + 1 < input.len() {
            input[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < input.len() {
            input[i + 2] as u32
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 63) as usize] as char);
        if i + 1 < input.len() {
            out.push(ALPHABET[((triple >> 6) & 63) as usize] as char);
        }
        if i + 2 < input.len() {
            out.push(ALPHABET[(triple & 63) as usize] as char);
        }
        i += 3;
    }
    out
}
