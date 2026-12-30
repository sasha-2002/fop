use aes_gcm::aead::{Aead, OsRng};
use aes_gcm::{AeadCore, Aes256Gcm, KeyInit, Nonce};
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use sha2::{Digest, Sha256};

const PREFIX: &str = "v1:";
const NONCE_LEN: usize = 12;

#[derive(Clone)]
pub struct TokenCipher {
    key: [u8; 32],
}

impl TokenCipher {
    pub fn new(secret: &str) -> Self {
        let digest = Sha256::digest(secret.as_bytes());
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        Self { key }
    }

    pub fn encrypt(&self, plaintext: &str) -> Result<String> {
        if plaintext.is_empty() {
            return Ok(String::new());
        }
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| anyhow!("Failed to initialize AES-256-GCM cipher"))?;
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|_| anyhow!("AES-256-GCM encryption failed"))?;

        let mut combined = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        combined.extend_from_slice(&nonce);
        combined.extend_from_slice(&ciphertext);

        Ok(format!("{}{}", PREFIX, STANDARD.encode(combined)))
    }

    pub fn decrypt(&self, encoded: &str) -> Result<String> {
        if encoded.is_empty() {
            return Ok(String::new());
        }
        let b64 = encoded
            .strip_prefix(PREFIX)
            .ok_or_else(|| anyhow!("Unsupported ciphertext format"))?;
        let combined = STANDARD
            .decode(b64)
            .context("Failed to decode base64 token ciphertext")?;
        if combined.len() <= NONCE_LEN {
            return Err(anyhow!("Ciphertext is too short"));
        }

        let (nonce_bytes, ct_bytes) = combined.split_at(NONCE_LEN);
        let nonce = Nonce::from_slice(nonce_bytes);
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| anyhow!("Failed to initialize AES-256-GCM cipher"))?;
        let plaintext = cipher
            .decrypt(nonce, ct_bytes)
            .map_err(|_| anyhow!("AES-256-GCM decryption failed (wrong ENCRYPTION_KEY?)"))?;

        String::from_utf8(plaintext).context("Decrypted token is not valid UTF-8")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let cipher = TokenCipher::new("super-secret-key-123");
        let original = "u1234567890_monobank_token_abcdef";
        let enc1 = cipher.encrypt(original).unwrap();
        let enc2 = cipher.encrypt(original).unwrap();

        assert!(enc1.starts_with("v1:"));
        assert_ne!(enc1, enc2, "random nonces must produce distinct ciphertexts");
        assert_eq!(cipher.decrypt(&enc1).unwrap(), original);
        assert_eq!(cipher.decrypt(&enc2).unwrap(), original);
    }

    #[test]
    fn test_wrong_key_fails() {
        let c1 = TokenCipher::new("key-one");
        let c2 = TokenCipher::new("key-two");
        let enc = c1.encrypt("my-token").unwrap();
        assert!(c2.decrypt(&enc).is_err());
    }

    #[test]
    fn test_empty_plaintext() {
        let c = TokenCipher::new("any-key");
        assert_eq!(c.encrypt("").unwrap(), "");
        assert_eq!(c.decrypt("").unwrap(), "");
    }
}
