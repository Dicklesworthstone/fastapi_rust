//! Password hashing utilities for secure credential storage.
//!
//! Provides a simple, safe API for hashing and verifying passwords
//! with configurable algorithms and work factors.
//!
//! # Example
//!
//! ```
//! use fastapi_core::{Algorithm, HashConfig, PasswordHasher};
//!
//! let hasher = PasswordHasher::new(HashConfig::default());
//! let hash = hasher.hash_password("secret123");
//! assert!(hasher.verify_password("secret123", &hash));
//! assert!(!hasher.verify_password("wrong", &hash));
//! ```

use std::fmt;

/// Supported hashing algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    /// PBKDF2-HMAC-SHA256 (built-in, no external deps).
    Pbkdf2Sha256,
}

impl fmt::Display for Algorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pbkdf2Sha256 => write!(f, "pbkdf2-sha256"),
        }
    }
}

impl Algorithm {
    /// Parse algorithm from the prefix of a stored hash string.
    fn from_prefix(s: &str) -> Option<Self> {
        if s.starts_with("$pbkdf2-sha256$") {
            Some(Self::Pbkdf2Sha256)
        } else {
            None
        }
    }
}

/// Configuration for password hashing.
#[derive(Debug, Clone)]
pub struct HashConfig {
    /// The algorithm to use.
    pub algorithm: Algorithm,
    /// Number of iterations (work factor).
    pub iterations: u32,
    /// Salt length in bytes.
    pub salt_len: usize,
    /// Output hash length in bytes.
    pub hash_len: usize,
}

impl Default for HashConfig {
    fn default() -> Self {
        Self {
            algorithm: Algorithm::Pbkdf2Sha256,
            // OWASP 2023 recommendation: minimum 600,000 for PBKDF2-SHA256
            iterations: 600_000,
            salt_len: 16,
            hash_len: 32,
        }
    }
}

impl HashConfig {
    /// Create a new config with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the number of iterations.
    #[must_use]
    pub fn iterations(mut self, n: u32) -> Self {
        self.iterations = n;
        self
    }

    /// Set the algorithm.
    #[must_use]
    pub fn algorithm(mut self, alg: Algorithm) -> Self {
        self.algorithm = alg;
        self
    }
}

/// Password hasher with configurable algorithm and work factors.
#[derive(Debug, Clone)]
pub struct PasswordHasher {
    config: HashConfig,
}

impl PasswordHasher {
    /// Create a new hasher with the given config.
    ///
    /// # Panics
    ///
    /// Panics if the iteration count, salt length, or digest length is zero,
    /// or if the digest needs more blocks than PBKDF2 can represent.
    pub fn new(config: HashConfig) -> Self {
        assert!(config.iterations > 0, "PBKDF2 iterations must be nonzero");
        assert!(config.salt_len > 0, "password salt length must be nonzero");
        assert!(
            config.hash_len > 0,
            "password digest length must be nonzero"
        );
        assert!(
            u32::try_from(config.hash_len.div_ceil(32)).is_ok(),
            "password digest exceeds the PBKDF2 block limit"
        );
        Self { config }
    }

    /// Hash a password, returning a string in PHC format.
    ///
    /// Format: `$pbkdf2-sha256$iterations$base64(salt)$base64(hash)`
    pub fn hash_password(&self, password: &str) -> String {
        let salt = generate_salt(self.config.salt_len);
        self.hash_with_salt(password, &salt)
    }

    /// Hash with a specific salt (for testing determinism).
    fn hash_with_salt(&self, password: &str, salt: &[u8]) -> String {
        match self.config.algorithm {
            Algorithm::Pbkdf2Sha256 => {
                let hash = pbkdf2_hmac_sha256(
                    password.as_bytes(),
                    salt,
                    self.config.iterations,
                    self.config.hash_len,
                );
                format!(
                    "$pbkdf2-sha256${}${}${}",
                    self.config.iterations,
                    base64_encode(salt),
                    base64_encode(&hash),
                )
            }
        }
    }

    /// Verify a password against a stored hash.
    ///
    /// Uses the stored positive iteration count and nonempty salt, and compares
    /// the complete digest with timing-safe equality. The digest length must
    /// match this hasher's configured `hash_len`: a shortened digest must not
    /// lower the number of bytes checked. Select a hasher with the original
    /// digest width when verifying records created with another configuration.
    /// Malformed records return `false` before password derivation.
    pub fn verify_password(&self, password: &str, stored_hash: &str) -> bool {
        let Some(algorithm) = Algorithm::from_prefix(stored_hash) else {
            return false;
        };
        match algorithm {
            Algorithm::Pbkdf2Sha256 => self.verify_pbkdf2(password, stored_hash),
        }
    }

    fn verify_pbkdf2(&self, password: &str, stored_hash: &str) -> bool {
        // Parse: $pbkdf2-sha256$iterations$salt$hash
        let mut parts = stored_hash.split('$');
        if parts.next() != Some("") || parts.next() != Some("pbkdf2-sha256") {
            return false;
        }
        let (Some(iterations), Some(salt), Some(digest), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        if iterations.is_empty() || !iterations.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        let Ok(iterations) = iterations.parse::<std::num::NonZeroU32>() else {
            return false;
        };

        // Reject a mismatched digest width before allocating its decoded bytes.
        // The decoder below also checks padding, alphabet, and unused tail bits.
        let encoded_len = digest.trim_end_matches('=').len();
        let decoded_len = (encoded_len / 4) * 3 + (encoded_len % 4) * 3 / 4;
        if decoded_len != self.config.hash_len {
            return false;
        }
        let Some(salt) = base64_decode(salt).filter(|salt| !salt.is_empty()) else {
            return false;
        };
        let Some(expected) = base64_decode(digest) else {
            return false;
        };
        let computed = pbkdf2_hmac_sha256(
            password.as_bytes(),
            &salt,
            iterations.get(),
            self.config.hash_len,
        );
        constant_time_eq(&computed, &expected)
    }

    /// Returns the config.
    pub fn config(&self) -> &HashConfig {
        &self.config
    }
}

impl Default for PasswordHasher {
    fn default() -> Self {
        Self::new(HashConfig::default())
    }
}

// ============================================================
// PBKDF2-HMAC-SHA256 implementation (no external deps)
// ============================================================

/// PBKDF2 using HMAC-SHA256 per RFC 2898.
fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, dk_len: usize) -> Vec<u8> {
    let mut result = Vec::with_capacity(dk_len);
    let blocks_needed = dk_len.div_ceil(32);

    for block_index in 1..=blocks_needed as u32 {
        let mut u = hmac_sha256(password, &[salt, &block_index.to_be_bytes()].concat());
        let mut block = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for (b, v) in block.iter_mut().zip(u.iter()) {
                *b ^= v;
            }
        }
        result.extend_from_slice(&block);
    }

    result.truncate(dk_len);
    result
}

/// HMAC-SHA256.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let block_size = 64;
    let mut padded_key = [0u8; 64];

    if key.len() > block_size {
        let hashed = sha256(key);
        padded_key[..32].copy_from_slice(&hashed);
    } else {
        padded_key[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= padded_key[i];
        opad[i] ^= padded_key[i];
    }

    let inner = sha256(&[&ipad[..], message].concat());
    sha256(&[&opad[..], &inner[..]].concat())
}

/// SHA-256 (pure Rust, no deps).
#[allow(clippy::many_single_char_names)]
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    // Padding
    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    // Process blocks
    for chunk in padded.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut result = [0u8; 32];
    for (i, val) in h.iter().enumerate() {
        result[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
    }
    result
}

// ============================================================
// Utility functions
// ============================================================

/// Generate random salt bytes from the OS entropy source.
///
/// Uses `getrandom`, which dispatches to `getrandom(2)` / `/dev/urandom` on
/// Unix and `BCryptGenRandom` on Windows, so all supported targets receive
/// cryptographically secure entropy.
fn generate_salt(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    if let Err(err) = getrandom::fill(&mut buf) {
        unavailable_csprng(err);
    }
    buf
}

/// # Panics
///
/// Always panics. Reached only when the OS CSPRNG is unavailable, which
/// indicates a severely misconfigured or compromised system. Password hashing
/// MUST use a CSPRNG - there is no safe way to generate salts without one.
#[cold]
fn unavailable_csprng(err: getrandom::Error) -> ! {
    panic!(
        "FATAL: OS cryptographically secure random source is unavailable ({err}). \
         Password hashing requires a CSPRNG for salt generation. \
         Cannot safely generate password hashes without cryptographic entropy."
    );
}

/// Timing-safe byte comparison.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Trait providing a timing-safe equality check (`secure_eq`) for common types.
///
/// This is intentionally tiny (no extra dependencies) and is used by auth and
/// security-sensitive middleware.
pub trait SecureCompare<Rhs: ?Sized = Self> {
    /// Timing-safe equality check.
    fn secure_eq(&self, other: &Rhs) -> bool;
}

impl SecureCompare for [u8] {
    fn secure_eq(&self, other: &[u8]) -> bool {
        constant_time_eq(self, other)
    }
}

impl SecureCompare for str {
    fn secure_eq(&self, other: &str) -> bool {
        constant_time_eq(self.as_bytes(), other.as_bytes())
    }
}

/// Simple base64 encode (standard alphabet, no padding).
fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity((data.len() * 4).div_ceil(3));
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        result.push(CHARS[((n >> 18) & 63) as usize] as char);
        result.push(CHARS[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            result.push(CHARS[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            result.push(CHARS[(n & 63) as usize] as char);
        }
    }
    result
}

/// Simple base64 decode (standard alphabet, no padding required).
///
/// Returns `None` for invalid characters, incomplete groups, incorrect padding,
/// or nonzero unused tail bits. Both unpadded and correctly padded encodings are
/// accepted.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn char_val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(c - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let unpadded = s.trim_end_matches('=');
    let padding = s.len() - unpadded.len();
    let remainder = unpadded.len() % 4;
    if remainder == 1
        || padding > 2
        || (padding != 0 && (s.len() % 4 != 0 || padding != 4 - remainder))
    {
        return None;
    }
    let bytes = unpadded.as_bytes();
    let mut result = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        // Every byte in the chunk must be a valid base64 character
        let mut vals = [0u32; 4];
        let mut count = 0;
        for &b in chunk {
            vals[count] = char_val(b)?; // Return None on invalid char
            count += 1;
        }
        if (count == 2 && vals[1] & 0xf != 0) || (count == 3 && vals[2] & 0x3 != 0) {
            return None;
        }
        if count >= 2 {
            result.push(((vals[0] << 2) | (vals[1] >> 4)) as u8);
        }
        if count >= 3 {
            result.push((((vals[1] & 0xf) << 4) | (vals[2] >> 2)) as u8);
        }
        if count >= 4 {
            result.push((((vals[2] & 0x3) << 6) | vals[3]) as u8);
        }
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify() {
        let hasher = PasswordHasher::default();
        let hash = hasher.hash_password("secret123");
        assert!(hasher.verify_password("secret123", &hash));
    }

    #[test]
    fn wrong_password_fails() {
        let hasher = PasswordHasher::default();
        let hash = hasher.hash_password("correct");
        assert!(!hasher.verify_password("wrong", &hash));
    }

    #[test]
    fn unique_salts() {
        let hasher = PasswordHasher::default();
        let h1 = hasher.hash_password("same");
        let h2 = hasher.hash_password("same");
        // Different salts produce different hashes
        assert_ne!(h1, h2);
        // But both verify
        assert!(hasher.verify_password("same", &h1));
        assert!(hasher.verify_password("same", &h2));
    }

    #[test]
    fn deterministic_with_known_salt() {
        let hasher = PasswordHasher::new(HashConfig::new().iterations(1000));
        let salt = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let h1 = hasher.hash_with_salt("test", &salt);
        let h2 = hasher.hash_with_salt("test", &salt);
        assert_eq!(h1, h2);
        assert!(hasher.verify_password("test", &h1));
    }

    #[test]
    fn hash_format() {
        let hasher = PasswordHasher::default();
        let hash = hasher.hash_password("password");
        assert!(hash.starts_with("$pbkdf2-sha256$"));
        let parts: Vec<&str> = hash.split('$').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[1], "pbkdf2-sha256");
        assert_eq!(parts[2], "600000"); // OWASP 2023 minimum for PBKDF2-SHA256
    }

    #[test]
    fn custom_iterations() {
        let hasher = PasswordHasher::new(HashConfig::new().iterations(10_000));
        let hash = hasher.hash_password("test");
        assert!(hash.contains("$10000$"));
        assert!(hasher.verify_password("test", &hash));
    }

    #[test]
    fn invalid_hash_string() {
        let hasher = PasswordHasher::default();
        assert!(!hasher.verify_password("test", "not-a-hash"));
        assert!(!hasher.verify_password("test", "$unknown$100$salt$hash"));
        assert!(!hasher.verify_password("test", ""));
    }

    #[test]
    fn missing_digest_never_authenticates() {
        let hasher = PasswordHasher::default();
        for digest in ["", "=", "===", "A"] {
            let stored = format!("$pbkdf2-sha256$1$c2FsdA${digest}");
            for password in ["", "correct", "wrong"] {
                assert!(
                    !hasher.verify_password(password, &stored),
                    "malformed digest {digest:?} authenticated {password:?}"
                );
            }
        }
    }

    #[test]
    fn truncated_digest_never_authenticates() {
        let hasher = PasswordHasher::new(HashConfig::new().iterations(2));
        let digest = pbkdf2_hmac_sha256(b"correct", b"salt", 2, 32);
        let full = format!("$pbkdf2-sha256$2$c2FsdA${}", base64_encode(&digest));
        assert!(hasher.verify_password("correct", &full));
        assert!(!hasher.verify_password("wrong", &full));

        // A valid base64 encoding of a prefix must not lower the verification
        // width, even though PBKDF2's corresponding prefix would compare equal.
        for length in 1..digest.len() {
            let stored = format!(
                "$pbkdf2-sha256$2$c2FsdA${}",
                base64_encode(&digest[..length])
            );
            assert!(
                !hasher.verify_password("correct", &stored),
                "accepted a {length}-byte prefix of a complete digest"
            );
        }
    }

    #[test]
    fn digest_width_follows_the_hasher_configuration() {
        let config = HashConfig {
            iterations: 2,
            hash_len: 64,
            ..HashConfig::default()
        };
        let hasher = PasswordHasher::new(config);
        let stored = hasher.hash_with_salt("correct", b"salt");
        assert!(hasher.verify_password("correct", &stored));
        assert!(!hasher.verify_password("wrong", &stored));
        assert!(!PasswordHasher::default().verify_password("correct", &stored));

        let shorter =
            PasswordHasher::new(HashConfig::new().iterations(2)).hash_with_salt("correct", b"salt");
        assert!(!hasher.verify_password("correct", &shorter));
    }

    #[test]
    fn zero_iterations_and_empty_salt_never_authenticate() {
        let hasher = PasswordHasher::default();
        let zero_iterations = format!(
            "$pbkdf2-sha256$0$c2FsdA${}",
            base64_encode(&pbkdf2_hmac_sha256(b"correct", b"salt", 1, 32))
        );
        assert!(!hasher.verify_password("correct", &zero_iterations));

        let empty_salt = format!(
            "$pbkdf2-sha256$1$${}",
            base64_encode(&pbkdf2_hmac_sha256(b"correct", b"", 1, 32))
        );
        assert!(!hasher.verify_password("correct", &empty_salt));
    }

    #[test]
    fn malformed_records_never_authenticate() {
        let hasher = PasswordHasher::default();
        let digest = base64_encode(&pbkdf2_hmac_sha256(b"correct", b"salt", 1, 32));
        for iterations in ["", "0", "+1", "-1", "1 ", " 1", "4294967296"] {
            let stored = format!("$pbkdf2-sha256${iterations}$c2FsdA${digest}");
            assert!(!hasher.verify_password("correct", &stored), "{stored}");
        }
        for salt in [
            "",
            "A",
            "c2FsdA=",
            "c2FsdA===",
            "c2FsdB",
            "c2Fs=dA",
            " c2FsdA",
        ] {
            let stored = format!("$pbkdf2-sha256$1${salt}${digest}");
            assert!(!hasher.verify_password("correct", &stored), "{stored}");
        }
        for stored in [
            format!("$pbkdf2-sha256$1$c2FsdA${digest}$"),
            format!("$pbkdf2-sha256$1$c2FsdA${digest}=="),
            format!("$pbkdf2-sha256$1$c2FsdA${digest}\n"),
        ] {
            assert!(!hasher.verify_password("correct", &stored), "{stored}");
        }
    }

    #[test]
    fn valid_padding_and_stored_work_factor_are_preserved() {
        let hasher = PasswordHasher::default();
        let digest = base64_encode(&pbkdf2_hmac_sha256(b"correct", b"salt", 2, 32));
        for (salt, suffix) in [("c2FsdA", ""), ("c2FsdA==", "=")] {
            let stored = format!("$pbkdf2-sha256$2${salt}${digest}{suffix}");
            assert!(hasher.verify_password("correct", &stored));
            assert!(!hasher.verify_password("wrong", &stored));
        }
    }

    #[test]
    fn invalid_generation_configuration_is_rejected() {
        for config in [
            HashConfig::new().iterations(0),
            HashConfig {
                salt_len: 0,
                ..HashConfig::default()
            },
            HashConfig {
                hash_len: 0,
                ..HashConfig::default()
            },
        ] {
            assert!(std::panic::catch_unwind(|| PasswordHasher::new(config)).is_err());
        }
    }

    #[test]
    fn pbkdf2_hmac_sha256_known_vectors() {
        let expected = [
            (
                1,
                "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
            ),
            (
                2,
                "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
            ),
            (
                4096,
                "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
            ),
        ];
        for (iterations, expected) in expected {
            let result = pbkdf2_hmac_sha256(b"password", b"salt", iterations, 32);
            let expected: Vec<u8> = (0..expected.len())
                .step_by(2)
                .map(|index| u8::from_str_radix(&expected[index..index + 2], 16).unwrap())
                .collect();
            assert_eq!(result, expected, "PBKDF2 at {iterations} iterations");
        }
    }

    #[test]
    fn base64_rejects_incomplete_or_noncanonical_encodings() {
        for encoded in [
            "A", "AAAAA", "Zg=", "Zg===", "Zg====", "Zg==A", "Z=g=", "Zh", "Zm9", "=",
        ] {
            assert!(base64_decode(encoded).is_none(), "accepted {encoded:?}");
        }
        for (encoded, decoded) in [
            ("", &b""[..]),
            ("Zg", &b"f"[..]),
            ("Zg==", &b"f"[..]),
            ("Zm8", &b"fo"[..]),
            ("Zm8=", &b"fo"[..]),
            ("Zm9v", &b"foo"[..]),
        ] {
            assert_eq!(base64_decode(encoded).as_deref(), Some(decoded));
        }
    }

    #[test]
    fn empty_password() {
        let hasher = PasswordHasher::default();
        let hash = hasher.hash_password("");
        assert!(hasher.verify_password("", &hash));
        assert!(!hasher.verify_password("notempty", &hash));
    }

    #[test]
    fn sha256_known_vector() {
        // SHA-256("") = e3b0c44298fc1c149afbf4c8996fb924...
        let result = sha256(b"");
        assert_eq!(result[0], 0xe3);
        assert_eq!(result[1], 0xb0);
        assert_eq!(result[2], 0xc4);
        assert_eq!(result[3], 0x42);
    }

    #[test]
    fn sha256_abc_vector() {
        // SHA-256("abc") = ba7816bf8f01cfea414140de5dae2223...
        let result = sha256(b"abc");
        assert_eq!(result[0], 0xba);
        assert_eq!(result[1], 0x78);
        assert_eq!(result[2], 0x16);
        assert_eq!(result[3], 0xbf);
    }

    #[test]
    fn base64_roundtrip() {
        let data = b"hello world";
        let encoded = base64_encode(data);
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(&decoded, data);
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn algorithm_display() {
        assert_eq!(Algorithm::Pbkdf2Sha256.to_string(), "pbkdf2-sha256");
    }
}
