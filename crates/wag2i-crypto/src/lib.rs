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

#[derive(Error, Debug)]
pub enum CryptoError {
    #[error("Invalid hex key: expected 64 hex characters (32 bytes)")]
    InvalidKeyFormat,
    #[error("Backup file is too short or has a corrupted header")]
    TruncatedHeader,
    #[error("IV not found in crypt15 protobuf header")]
    MissingIv,
    #[error("Malformed crypt15 protobuf header: {0}")]
    MalformedHeader(String),
    #[error("AES-256-GCM authentication failed (wrong 64-digit key or tampered backup)")]
    AuthFailed,
    #[error("Gzip decompression failed: {0}")]
    DecompressFailed(#[from] std::io::Error),
}

/// Parses a 64-character hex string into a 32-byte root key.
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
    let mut priv_mac = <HmacSha256 as Mac>::new_from_slice(&[0u8; 32]).unwrap();
    priv_mac.update(root_key);
    let private_key = priv_mac.finalize().into_bytes();

    let mut data_mac = <HmacSha256 as Mac>::new_from_slice(&private_key).unwrap();
    data_mac.update(b"backup encryption");
    data_mac.update(&[0x01]);
    let derived = data_mac.finalize().into_bytes();

    let mut out = [0u8; 32];
    out.copy_from_slice(&derived);
    out
}

/// Reads a protobuf base-128 varint starting at `pos`.
/// Returns `(value, position_after)` or `None` on truncation or overflow.
fn read_varint(buf: &[u8], pos: usize) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    let mut i = pos;
    loop {
        let byte = *buf.get(i)?;
        value |= u64::from(byte & 0x7f) << shift;
        i += 1;
        if byte & 0x80 == 0 {
            return Some((value, i));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

/// Scans a length-delimited protobuf message and returns the payload of field 1
/// (the IV in a crypt15 header). Every step is bounds-checked; never blind-slices.
fn find_field_1(header: &[u8]) -> Result<Option<&[u8]>, CryptoError> {
    let mut pos = 0usize;
    while pos < header.len() {
        let (tag, next) = read_varint(header, pos)
            .ok_or_else(|| CryptoError::MalformedHeader("truncated field tag".into()))?;
        pos = next;
        let field = (tag >> 3) as u32;
        match tag & 0x07 {
            0 => {
                let (_, after) = read_varint(header, pos)
                    .ok_or_else(|| CryptoError::MalformedHeader("truncated varint".into()))?;
                pos = after;
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&end| end <= header.len())
                    .ok_or_else(|| CryptoError::MalformedHeader("truncated fixed64".into()))?;
            }
            2 => {
                let (len, after_len) = read_varint(header, pos)
                    .ok_or_else(|| CryptoError::MalformedHeader("truncated field length".into()))?;
                let len = usize::try_from(len)
                    .map_err(|_| CryptoError::MalformedHeader("field length exceeds usize".into()))?;
                let end = after_len
                    .checked_add(len)
                    .filter(|&end| end <= header.len())
                    .ok_or_else(|| CryptoError::MalformedHeader("field payload out of bounds".into()))?;
                if field == 1 {
                    return Ok(Some(&header[after_len..end]));
                }
                pos = end;
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&end| end <= header.len())
                    .ok_or_else(|| CryptoError::MalformedHeader("truncated fixed32".into()))?;
            }
            _ => {
                return Err(CryptoError::MalformedHeader(format!(
                    "unsupported wire type {}",
                    tag & 0x07
                )))
            }
        }
    }
    Ok(None)
}

/// Minimal header reader for `.crypt15` to locate IV and ciphertext offset.
/// Layout: [header_len: u8] [optional 0x01 feature byte] [protobuf header with IV]
/// [AES-256-GCM ciphertext + 16B tag] [32B trailing checksum].
pub fn extract_iv_and_payload(raw: &[u8]) -> Result<(&[u8], &[u8]), CryptoError> {
    if raw.len() < 4 {
        return Err(CryptoError::TruncatedHeader);
    }
    let header_len = raw[0] as usize;
    let mut offset = 1;
    // crypt15 writes a 0x01 feature byte between the length byte and the protobuf header.
    if raw.get(offset) == Some(&0x01) {
        offset += 1;
    }
    let header_end = offset
        .checked_add(header_len)
        .ok_or(CryptoError::TruncatedHeader)?;
    // A valid frame needs ciphertext (>= 1 byte) + a 16-byte GCM tag + a 32-byte checksum.
    if header_end.checked_add(49).ok_or(CryptoError::TruncatedHeader)? > raw.len() {
        return Err(CryptoError::TruncatedHeader);
    }
    let header = &raw[offset..header_end];
    let iv = find_field_1(header)?.ok_or(CryptoError::MissingIv)?;
    if iv.len() != 12 && iv.len() != 16 {
        return Err(CryptoError::MalformedHeader(format!(
            "IV field must be 12 or 16 bytes, found {}",
            iv.len()
        )));
    }
    let payload = &raw[header_end..raw.len() - 32];
    Ok((iv, payload))
}

/// Decrypts `.crypt15` bytes in memory and returns the decompressed `msgstore.db` SQLite bytes.
pub fn decrypt_crypt15(raw: &[u8], root_key: &[u8; 32]) -> Result<Vec<u8>, CryptoError> {
    let (iv_full, ciphertext_with_tag) = extract_iv_and_payload(raw)?;
    let aes_key = derive_backup_key(root_key);
    let cipher = Aes256Gcm::new_from_slice(&aes_key).map_err(|_| CryptoError::AuthFailed)?;

    // AES-GCM takes the first 12 bytes of the IV stored in the crypt15 protobuf header.
    let nonce = Nonce::from_slice(&iv_full[..12]);
    let compressed = cipher
        .decrypt(nonce, ciphertext_with_tag)
        .map_err(|_| CryptoError::AuthFailed)?;

    let mut decoder = GzDecoder::new(&compressed[..]);
    let mut sqlite_bytes = Vec::new();
    decoder.read_to_end(&mut sqlite_bytes)?;
    Ok(sqlite_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    /// Builds a valid minimal `.crypt15` frame:
    /// [header_len] [0x01] [protobuf header with 16-byte IV] [GCM ct + tag] [32B checksum].
    fn build_crypt15(root: &[u8; 32], iv: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
        let aes_key = derive_backup_key(root);
        let cipher = Aes256Gcm::new_from_slice(&aes_key).unwrap();
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&iv[..12]), gzip(plaintext).as_slice())
            .unwrap();

        let mut frame = Vec::new();
        frame.push(18u8); // header_len: 0x0a 0x10 + 16 IV bytes
        frame.push(0x01); // crypt15 feature byte
        frame.extend_from_slice(&[0x0a, 0x10]); // protobuf field 1, length-delimited
        frame.extend_from_slice(iv);
        frame.extend_from_slice(&ciphertext);
        frame.extend_from_slice(&[0u8; 32]); // trailing checksum placeholder
        frame
    }

    #[test]
    fn parse_hex_key_accepts_only_64_hex_chars() {
        let good = "a".repeat(64);
        assert_eq!(parse_hex_key(&good).unwrap(), [0xaa; 32]);

        // Whitespace is stripped, not rejected.
        let spaced = format!("{} {}", &good[..32], &good[32..]);
        assert_eq!(parse_hex_key(&spaced).unwrap(), [0xaa; 32]);

        for bad in ["a".repeat(63), "a".repeat(65), "g".repeat(64), String::new()] {
            assert!(
                matches!(parse_hex_key(&bad), Err(CryptoError::InvalidKeyFormat)),
                "should reject {:?}",
                bad
            );
        }
    }

    #[test]
    fn derived_key_is_deterministic_and_differs_from_root() {
        let root = [7u8; 32];
        assert_eq!(derive_backup_key(&root), derive_backup_key(&root));
        assert_ne!(derive_backup_key(&root), root);
    }

    #[test]
    fn synthetic_crypt15_round_trips() {
        let root = [0x42u8; 32];
        let iv = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let plaintext = b"SQLite format 3\x00 synthetic msgstore payload";
        let frame = build_crypt15(&root, &iv, plaintext);
        assert_eq!(decrypt_crypt15(&frame, &root).unwrap(), plaintext);
    }

    #[test]
    fn wrong_key_fails_authentication() {
        let root = [0x42u8; 32];
        let wrong = [0x43u8; 32];
        let frame = build_crypt15(&root, &[0u8; 16], b"secret sqlite bytes");
        match decrypt_crypt15(&frame, &wrong) {
            Err(CryptoError::AuthFailed) => {}
            other => panic!("expected AuthFailed, got {:?}", other),
        }
    }

    #[test]
    fn truncated_and_empty_input_are_rejected() {
        let root = [0x42u8; 32];
        for bad in [Vec::new(), vec![0x12u8, 0x0a, 0x10], vec![0u8; 32]] {
            match decrypt_crypt15(&bad, &root) {
                Err(CryptoError::TruncatedHeader) => {}
                other => panic!("expected TruncatedHeader, got {:?}", other),
            }
        }
    }

    #[test]
    fn header_without_iv_is_rejected() {
        let root = [0x42u8; 32];
        // Protobuf header with only field 2 (length-delimited), no field 1 (IV).
        let mut frame = vec![5u8, 0x01, 0x12, 0x02, 0xaa, 0xbb];
        frame.extend_from_slice(&[0u8; 100]); // fake ciphertext
        frame.extend_from_slice(&[0u8; 32]); // trailing checksum
        match decrypt_crypt15(&frame, &root) {
            Err(CryptoError::MissingIv) => {}
            other => panic!("expected MissingIv, got {:?}", other),
        }
    }

    #[test]
    fn malformed_protobuf_is_reported_not_panicked() {
        let root = [0x42u8; 32];
        // Field 1 claims 16 bytes but the header stops after 3: out-of-bounds payload.
        let mut frame = vec![4u8, 0x01, 0x0a, 0x10, 0xaa];
        frame.extend_from_slice(&[0u8; 100]);
        frame.extend_from_slice(&[0u8; 32]);
        match decrypt_crypt15(&frame, &root) {
            Err(CryptoError::MalformedHeader(_) | CryptoError::MissingIv) => {}
            other => panic!("expected a header error, got {:?}", other),
        }
    }
}
