use crate::errors::{DownloadError, DownloadResult};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::AsyncReadExt;

/// Normalizes and validates a user-supplied 64-character hexadecimal SHA-256 string.
pub fn normalize_sha256(raw: &str) -> DownloadResult<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(DownloadError::InvalidState(
            "expected SHA-256 must be exactly 64 hexadecimal characters".to_string(),
        ));
    }
    Ok(trimmed)
}

/// Streams a file in bounded 64 KiB chunks to compute its lowercase SHA-256 digest
/// without loading the file into RAM.
pub async fn compute_file_sha256(path: &Path) -> DownloadResult<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];

    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    let digest = hasher.finalize();
    Ok(hex_encode(&digest))
}

/// Computes SHA-256 of `path` and verifies it against `expected_hex`.
pub async fn verify_file_sha256(path: &Path, expected_hex: &str) -> DownloadResult<String> {
    let normalized = normalize_sha256(expected_hex)?;
    let actual = compute_file_sha256(path).await?;
    if actual != normalized {
        return Err(DownloadError::ChecksumMismatch {
            expected: normalized,
            actual,
        });
    }
    Ok(actual)
}

fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}
