use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use sha1::{Digest, Sha1};

/// Constant authentication key used in Roku's ECP-2 WebSocket handshake.
pub const ROKU_AUTH_KEY: &str = "95E610D0-7C29-44EF-FB0F-97F1FCE4C297";

/// Transform the Roku ECP-2 key:
/// - Hex digits (`0-9`, `A-F`, `a-f`) map via `v -> (15 - v + 9) & 15` as uppercase hex.
/// - Non-hex characters (such as `-`) are kept unchanged.
pub fn transform_key(key: &str) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(key.len());
    for ch in key.chars() {
        if let Some(v) = ch.to_digit(16) {
            let mapped = ((15 - v + 9) & 15) as usize;
            out.push(HEX_UPPER[mapped] as char);
        } else {
            out.push(ch);
        }
    }
    out
}

/// Compute `param-response = base64(sha1((challenge + transformed_key).as_bytes()))`.
pub fn compute_auth_response(challenge: &str) -> String {
    let transformed = transform_key(ROKU_AUTH_KEY);
    let mut hasher = Sha1::new();
    hasher.update(challenge.as_bytes());
    hasher.update(transformed.as_bytes());
    let digest = hasher.finalize();
    BASE64_STANDARD.encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_transform_matches_spec() {
        let transformed = transform_key(ROKU_AUTH_KEY);
        assert_eq!(transformed, "F3A278B8-1C6F-44A9-9D89-F1979CA4C6F1");
        // The mapping v -> (15 - v + 9) & 15 is an involution on 0..16.
        assert_eq!(transform_key(&transformed), ROKU_AUTH_KEY);
    }

    #[test]
    fn key_transform_handles_all_hex_digits_and_hyphens() {
        assert_eq!(
            transform_key("0123456789ABCDEF-abcdef"),
            "876543210FEDCBA9-EDCBA9"
        );
    }

    #[test]
    fn auth_response_matches_known_sha1_base64() {
        // Verify against independently calculated SHA-1 of:
        // "test-challenge" + "F3A278B8-1C6F-44A9-9D89-F1979CA4C6F1"
        let challenge = "test-challenge";
        let resp = compute_auth_response(challenge);

        let mut hasher = Sha1::new();
        hasher.update(b"test-challengeF3A278B8-1C6F-44A9-9D89-F1979CA4C6F1");
        let expected = BASE64_STANDARD.encode(hasher.finalize());
        assert_eq!(resp, expected);
        // Standard Base64 of 20-byte SHA-1 digest is always 28 chars ending with '='.
        assert_eq!(resp.len(), 28);
        assert!(resp.ends_with('='));
    }
}
