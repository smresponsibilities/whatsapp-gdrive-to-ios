//! `.crypt15` decryption: WhatsApp's `encryptionLoop` HMAC-SHA256 key derivation,
//! AES-256-GCM and gunzip.

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use flate2::read::GzDecoder;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::io::Read;
use thiserror::Error;

type HmacSha256 = Hmac<Sha256>;

#[derive(Error, Debug, PartialEq, Eq)]
pub enum CryptoError {
    #[error("Invalid hex key: expected 64 hex characters (32 bytes)")]
    InvalidKeyFormat,
    #[error("Backup file is too short or corrupted header")]
    TruncatedHeader,
    #[error("IV not found in crypt15 header")]
    MissingIv,
    #[error("AES-256-GCM authentication failed (wrong 64-digit key or tampered backup)")]
    AuthFailed,
    #[error("Gzip decompression failed: {0}")]
    Decompress(String),
}

pub fn parse_hex_key(hex_key: &str) -> Result<[u8; 32], CryptoError> {
    let clean: String = hex_key.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.len() != 64 {
        return Err(CryptoError::InvalidKeyFormat);
    }
    let bytes = hex::decode(clean).map_err(|_| CryptoError::InvalidKeyFormat)?;
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// WhatsApp's `encryptionLoop` HMAC-SHA256 key derivation (`wa-crypt-tools` spec).
/// This is deliberately NOT standard HKDF: the info string is `b"backup encryption"`.
pub fn derive_backup_key(root_key: &[u8; 32]) -> [u8; 32] {
    let mut priv_mac = <HmacSha256 as Mac>::new_from_slice(&[0u8; 32]).expect("hmac key");
    priv_mac.update(root_key);
    let private_key = priv_mac.finalize().into_bytes();

    let mut mac = <HmacSha256 as Mac>::new_from_slice(&private_key).expect("hmac key");
    mac.update(b"backup encryption");
    mac.update(&[0x01]);
    let derived = mac.finalize().into_bytes();

    let mut out = [0u8; 32];
    out.copy_from_slice(&derived);
    out
}

/// Parses `[header_len][optional 0x01][protobuf header][body]` with strict bounds
/// checks and returns `(iv, body)` where body is ciphertext + 16-byte GCM tag,
/// optionally followed by a 32-byte digest footer.
pub fn split_crypt15_frame(raw: &[u8]) -> Result<(&[u8], &[u8]), CryptoError> {
    if raw.len() < 34 {
        return Err(CryptoError::TruncatedHeader);
    }
    let header_len = raw[0] as usize;
    let mut offset = 1usize;
    if offset < raw.len() && raw[offset] == 0x01 {
        offset += 1;
    }
    let header_end = offset
        .checked_add(header_len)
        .ok_or(CryptoError::TruncatedHeader)?;
    // Need at least 17 bytes of body: >= 1 ciphertext byte + 16-byte GCM tag.
    if header_end.checked_add(17).is_none_or(|end| end > raw.len()) {
        return Err(CryptoError::TruncatedHeader);
    }
    let header = &raw[offset..header_end];
    let iv = extract_iv(header).ok_or(CryptoError::MissingIv)?;
    Ok((iv, &raw[header_end..]))
}

/// Heuristic protobuf scan for the length-delimited IV field (12 or 16 bytes).
fn extract_iv(header: &[u8]) -> Option<&[u8]> {
    for len in [16usize, 12usize] {
        let tag = len as u8;
        for i in 0..header.len().saturating_sub(len + 1) {
            if header[i + 1] == tag && (header[i] & 0x07) == 0x02 {
                return Some(&header[i + 2..i + 2 + len]);
            }
        }
    }
    None
}

pub fn decrypt_crypt15(raw: &[u8], root_key: &[u8; 32]) -> Result<Vec<u8>, CryptoError> {
    let (iv, body) = split_crypt15_frame(raw)?;
    let nonce = Nonce::from_slice(&iv[..12]);
    let key = derive_backup_key(root_key);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| CryptoError::AuthFailed)?;

    // Real crypt15 frames end with a 32-byte digest footer; tolerate frames
    // without one by retrying the undecorated body.
    let mut compressed = cipher.decrypt(nonce, body).ok();
    if compressed.is_none() && body.len() >= 48 {
        compressed = cipher.decrypt(nonce, &body[..body.len() - 32]).ok();
    }
    let Some(compressed) = compressed else {
        return Err(CryptoError::AuthFailed);
    };

    let mut decoder = GzDecoder::new(&compressed[..]);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| CryptoError::Decompress(e.to_string()))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn key_parsing_and_validation() {
        let raw = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        let spaced = "00112233 44556677 8899aabb ccddeeff 00112233 44556677 8899aabb ccddeeff";
        assert_eq!(parse_hex_key(raw).unwrap(), parse_hex_key(spaced).unwrap());
        assert_eq!(parse_hex_key("abcd"), Err(CryptoError::InvalidKeyFormat));
        assert_eq!(
            parse_hex_key(&"z".repeat(64)),
            Err(CryptoError::InvalidKeyFormat)
        );
    }

    fn build_frame(root_key: &[u8; 32], iv: &[u8; 16], plaintext: &[u8], footer: bool) -> Vec<u8> {
        let cipher = Aes256Gcm::new_from_slice(&derive_backup_key(root_key)).unwrap();
        let mut gz = GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(plaintext).unwrap();
        let gz_bytes = gz.finish().unwrap();
        let ct = cipher
            .encrypt(Nonce::from_slice(&iv[..12]), gz_bytes.as_slice())
            .unwrap();

        let mut frame = vec![0x12u8, 0x01, 0x0a, 0x10];
        frame.extend_from_slice(iv);
        frame.extend_from_slice(&ct);
        if footer {
            frame.extend_from_slice(&[0u8; 32]); // trailing digest footer
        }
        frame
    }

    #[test]
    fn roundtrip_and_wrong_key_rejected() {
        let root_key = parse_hex_key(&"ab".repeat(32)).unwrap();
        let frame = build_frame(&root_key, &[7u8; 16], b"SQLite format 3\0test", false);

        let decrypted = decrypt_crypt15(&frame, &root_key).unwrap();
        assert_eq!(decrypted, b"SQLite format 3\0test");

        let wrong_key = parse_hex_key(&"cd".repeat(32)).unwrap();
        assert_eq!(
            decrypt_crypt15(&frame, &wrong_key),
            Err(CryptoError::AuthFailed)
        );
    }

    #[test]
    fn frame_with_32byte_footer_round_trips() {
        let root_key = parse_hex_key(&"ef".repeat(32)).unwrap();
        let frame = build_frame(&root_key, &[3u8; 16], b"SQLite format 3\0footer", true);
        assert_eq!(
            decrypt_crypt15(&frame, &root_key).unwrap(),
            b"SQLite format 3\0footer"
        );
    }

    #[test]
    fn garbage_ciphertext_never_yields_plaintext() {
        let mut frame = vec![0x12u8, 0x01, 0x0a, 0x10];
        frame.extend_from_slice(&[7u8; 16]);
        frame.extend_from_slice(&[9u8; 40]);
        assert_eq!(
            decrypt_crypt15(&frame, &[0u8; 32]),
            Err(CryptoError::AuthFailed)
        );
    }

    #[test]
    fn truncated_and_ivless_frames_rejected() {
        let root_key = [0u8; 32];
        assert_eq!(
            decrypt_crypt15(&[1, 2, 3], &root_key),
            Err(CryptoError::TruncatedHeader)
        );
        // Valid-length frame whose header carries no IV field.
        assert_eq!(
            decrypt_crypt15(&[0u8; 40], &root_key),
            Err(CryptoError::MissingIv)
        );
    }
}
