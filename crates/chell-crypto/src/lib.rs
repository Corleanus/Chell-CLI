//! Chell Crypto - NaCl secretbox encryption + Ed25519 auth challenge
//!
//! Compatible with TweetNaCl and react-native-libsodium (mobile).
//! Wire format: `base64(nonce[24] || ciphertext)` using standard base64.

use base64::{engine::general_purpose, Engine};
use rand::RngCore;
use xsalsa20poly1305::{
    aead::{Aead, KeyInit, OsRng},
    XSalsa20Poly1305, Nonce,
};

mod error;
pub use error::CryptoError;

/// Nonce length for XSalsa20-Poly1305
const NONCE_LEN: usize = 24;

/// Secret key length (32 bytes)
pub const KEY_LEN: usize = 32;

/// Encrypt a JSON value using NaCl secretbox (XSalsa20-Poly1305).
///
/// Returns `nonce[24] || ciphertext` as raw bytes.
pub fn encrypt(data: &serde_json::Value, key: &[u8; KEY_LEN]) -> Result<Vec<u8>, CryptoError> {
    let json_bytes = serde_json::to_vec(data).map_err(|e| CryptoError::Serialization(e.to_string()))?;

    let mut nonce_bytes = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from(nonce_bytes);

    let cipher = XSalsa20Poly1305::new(key.into());
    let ciphertext = cipher
        .encrypt(&nonce, json_bytes.as_ref())
        .map_err(|_| CryptoError::EncryptionFailed)?;

    let mut result = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    result.extend_from_slice(&nonce_bytes);
    result.extend_from_slice(&ciphertext);
    Ok(result)
}

/// Decrypt raw bytes (nonce[24] || ciphertext) using NaCl secretbox.
///
/// Returns the parsed JSON value.
pub fn decrypt(data: &[u8], key: &[u8; KEY_LEN]) -> Result<serde_json::Value, CryptoError> {
    if data.len() < NONCE_LEN {
        return Err(CryptoError::InvalidData("data too short for nonce".into()));
    }

    let nonce = Nonce::from_slice(&data[..NONCE_LEN]);
    let ciphertext = &data[NONCE_LEN..];

    let cipher = XSalsa20Poly1305::new(key.into());
    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|_| CryptoError::DecryptionFailed)?;

    serde_json::from_slice(&plaintext).map_err(|e| CryptoError::Deserialization(e.to_string()))
}

/// Encrypt a JSON value and return standard base64 encoded string.
///
/// This is the wire format used for Socket.IO messages.
pub fn encrypt_to_base64(data: &serde_json::Value, key: &[u8; KEY_LEN]) -> Result<String, CryptoError> {
    let encrypted = encrypt(data, key)?;
    Ok(general_purpose::STANDARD.encode(encrypted))
}

/// Decrypt a standard base64 encoded string.
pub fn decrypt_from_base64(b64: &str, key: &[u8; KEY_LEN]) -> Result<serde_json::Value, CryptoError> {
    let data = general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| CryptoError::Base64Decode(e.to_string()))?;
    decrypt(&data, key)
}

/// Encode bytes to standard base64.
pub fn encode_base64(data: &[u8]) -> String {
    general_purpose::STANDARD.encode(data)
}

/// Decode standard base64 to bytes.
pub fn decode_base64(b64: &str) -> Result<Vec<u8>, CryptoError> {
    general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| CryptoError::Base64Decode(e.to_string()))
}

/// Encode bytes to base64url (no padding).
pub fn encode_base64url(data: &[u8]) -> String {
    general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// Decode base64url to bytes.
pub fn decode_base64url(b64: &str) -> Result<Vec<u8>, CryptoError> {
    general_purpose::URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|e| CryptoError::Base64Decode(e.to_string()))
}

/// Parse a 32-byte key from a base64 string (standard or url-safe).
pub fn parse_key(b64: &str) -> Result<[u8; KEY_LEN], CryptoError> {
    // Try standard base64 first, then url-safe
    let bytes = general_purpose::STANDARD
        .decode(b64)
        .or_else(|_| general_purpose::URL_SAFE_NO_PAD.decode(b64))
        .map_err(|e| CryptoError::Base64Decode(e.to_string()))?;

    bytes
        .try_into()
        .map_err(|_| CryptoError::InvalidData("key must be exactly 32 bytes".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let key = [42u8; KEY_LEN];
        let data = serde_json::json!({"hello": "world", "n": 42});

        let encrypted = encrypt(&data, &key).unwrap();
        let decrypted = decrypt(&encrypted, &key).unwrap();

        assert_eq!(data, decrypted);
    }

    #[test]
    fn encrypt_decrypt_base64_roundtrip() {
        let key = [7u8; KEY_LEN];
        let data = serde_json::json!({"message": "encrypted terminal output"});

        let b64 = encrypt_to_base64(&data, &key).unwrap();
        let decrypted = decrypt_from_base64(&b64, &key).unwrap();

        assert_eq!(data, decrypted);
    }

    #[test]
    fn decrypt_wrong_key_fails() {
        let key1 = [1u8; KEY_LEN];
        let key2 = [2u8; KEY_LEN];
        let data = serde_json::json!({"secret": true});

        let encrypted = encrypt(&data, &key1).unwrap();
        assert!(decrypt(&encrypted, &key2).is_err());
    }

    #[test]
    fn parse_key_standard_base64() {
        let key = [55u8; KEY_LEN];
        let b64 = general_purpose::STANDARD.encode(key);
        let parsed = parse_key(&b64).unwrap();
        assert_eq!(parsed, key);
    }

    #[test]
    fn parse_key_url_safe_base64() {
        let key = [0xFFu8; KEY_LEN];
        let b64 = general_purpose::URL_SAFE_NO_PAD.encode(key);
        let parsed = parse_key(&b64).unwrap();
        assert_eq!(parsed, key);
    }

    #[test]
    fn base64_encode_decode_roundtrip() {
        let data = b"hello world";
        let encoded = encode_base64(data);
        let decoded = decode_base64(&encoded).unwrap();
        assert_eq!(decoded, data);
    }
}
