use crate::errors::{DownloadError, DownloadResult};
use reqwest::Url;
use std::path::{Component, Path, PathBuf};

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "token",
    "access_token",
    "auth",
    "sig",
    "signature",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "x-goog-signature",
    "x-goog-credential",
    "key",
    "apikey",
    "api_key",
    "secret",
    "password",
    "passwd",
    "session",
    "expires",
    "se",
    "sp",
    "sv",
    "sr",
];

/// Strips userinfo and sensitive query parameters/fragments so URLs are safe for DB & UI display.
pub fn redact_url_for_storage(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw.trim()) else {
        return "<invalid-url>".to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);

    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            let sensitive = SENSITIVE_QUERY_KEYS
                .iter()
                .any(|s| lower == *s || lower.contains("token") || lower.contains("sig") || lower.contains("secret"));
            if sensitive {
                (k.into_owned(), "REDACTED".to_string())
            } else {
                (k.into_owned(), v.into_owned())
            }
        })
        .collect();

    if pairs.is_empty() {
        url.set_query(None);
    } else {
        let mut ser = url.query_pairs_mut();
        ser.clear();
        for (k, v) in pairs {
            ser.append_pair(&k, &v);
        }
    }
    url.to_string()
}

/// Aggressively strips all query values and credentials before writing to logs.
pub fn redact_url_for_log(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw.trim()) else {
        return "<invalid-url>".to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    let had_query = url.query().is_some();
    url.set_query(None);
    if had_query {
        format!("{url}?redacted")
    } else {
        url.to_string()
    }
}

/// Extracts and decodes `filename*` (RFC 5987) or `filename` from a `Content-Disposition` header.
pub fn extract_filename_from_content_disposition(header_val: &str) -> Option<String> {
    let mut plain_name: Option<String> = None;
    for part in header_val.split(';') {
        let trimmed = part.trim();
        let Some((raw_k, raw_v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = raw_k.trim().to_ascii_lowercase();
        let val = raw_v.trim().trim_matches('"');
        if key == "filename*" {
            // Format: UTF-8''encoded-name
            let encoded = val
                .split_once("''")
                .map(|(_, rhs)| rhs)
                .unwrap_or(val);
            let decoded = percent_decode(encoded);
            if !decoded.trim().is_empty() {
                return Some(decoded);
            }
        } else if key == "filename" && !val.is_empty() {
            plain_name = Some(val.to_string());
        }
    }
    plain_name
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + (b - b'a')),
        b'A'..=b'F' => Some(10 + (b - b'A')),
        _ => None,
    }
}

/// Extracts extension without leading dot in lowercase, if present.
pub fn extract_extension(name: &str) -> Option<String> {
    let file_only = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let (_, ext) = file_only.rsplit_once('.')?;
    let clean: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 16 {
        None
    } else {
        Some(clean)
    }
}

/// Sanitizes an arbitrary remote filename into a safe Windows/POSIX leaf filename.
pub fn sanitize_filename(candidate: &str, fallback_ext: Option<&str>) -> String {
    let unescaped = percent_decode(candidate);
    // Strip any path prefix (both POSIX `/` and Windows `\`) and traversal markers.
    let leaf = unescaped
        .rsplit(['/', '\\'])
        .find(|seg| !seg.trim().is_empty())
        .unwrap_or("download.bin");

    let mut cleaned: String = leaf
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();

    cleaned = cleaned
        .trim_matches(|c: char| c.is_whitespace() || c == '.')
        .to_string();

    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }

    if cleaned.is_empty() || cleaned == "_" {
        cleaned = match fallback_ext {
            Some(ext) if !ext.is_empty() => format!("download.{ext}"),
            _ => "download.bin".to_string(),
        };
    }

    // Handle Windows reserved device names (`CON`, `NUL.txt`, `COM1.exe`, etc.)
    let stem = cleaned.split('.').next().unwrap_or(&cleaned);
    let upper_stem = stem.to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&upper_stem.as_str()) {
        cleaned = format!("_{cleaned}");
    }

    // Enforce bounded length while keeping extension intact.
    const MAX_LEN: usize = 180;
    if cleaned.len() > MAX_LEN {
        if let Some((s, ext)) = cleaned.rsplit_once('.') {
            if !ext.is_empty() && ext.len() <= 16 {
                let keep = MAX_LEN.saturating_sub(ext.len() + 1);
                let mut prefix: String = s.chars().take(keep).collect();
                prefix = prefix.trim_end_matches('.').to_string();
                cleaned = if prefix.is_empty() {
                    format!("download.{ext}")
                } else {
                    format!("{prefix}.{ext}")
                };
            } else {
                cleaned = cleaned.chars().take(MAX_LEN).collect();
            }
        } else {
            cleaned = cleaned.chars().take(MAX_LEN).collect();
        }
    }

    cleaned
}

/// Infers a sanitized filename from Content-Disposition or URL path.
pub fn derive_filename(content_disposition: Option<&str>, url: &Url, mime: Option<&str>) -> String {
    if let Some(cd) = content_disposition {
        if let Some(name) = extract_filename_from_content_disposition(cd) {
            return sanitize_filename(&name, mime_default_ext(mime));
        }
    }

    if let Some(mut segments) = url.path_segments() {
        if let Some(last) = segments.rfind(|s| !s.is_empty()) {
            return sanitize_filename(last, mime_default_ext(mime));
        }
    }

    sanitize_filename("download", mime_default_ext(mime))
}

fn mime_default_ext(mime: Option<&str>) -> Option<&'static str> {
    let base = mime?
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    match base.as_str() {
        "application/zip" => Some("zip"),
        "application/gzip" | "application/x-gzip" => Some("gz"),
        "application/pdf" => Some("pdf"),
        "application/octet-stream" => Some("bin"),
        "video/mp4" => Some("mp4"),
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        _ => None,
    }
}

/// Validates and canonicalizes a destination directory, blocking traversal components.
pub fn validate_destination_dir(
    dest_dir: &Path,
    approved_roots: Option<&[PathBuf]>,
) -> DownloadResult<PathBuf> {
    if dest_dir.as_os_str().is_empty() {
        return Err(DownloadError::DestinationInvalid(
            "destination directory cannot be empty".into(),
        ));
    }

    for comp in dest_dir.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(DownloadError::DestinationInvalid(
                "destination directory cannot contain `..` path traversal".into(),
            ));
        }
    }

    if !dest_dir.is_absolute() {
        return Err(DownloadError::DestinationInvalid(
            "destination directory must be an absolute path".into(),
        ));
    }

    if dest_dir.exists() && !dest_dir.is_dir() {
        return Err(DownloadError::DestinationInvalid(
            "destination path exists and is not a directory".into(),
        ));
    }

    std::fs::create_dir_all(dest_dir).map_err(|e| {
        DownloadError::DestinationInvalid(format!(
            "cannot access or create destination directory `{}`: {e}",
            dest_dir.display()
        ))
    })?;

    let canonical = std::fs::canonicalize(dest_dir).map_err(|e| {
        DownloadError::DestinationInvalid(format!(
            "cannot canonicalize destination `{}`: {e}",
            dest_dir.display()
        ))
    })?;

    if let Some(roots) = approved_roots {
        let mut allowed = false;
        for root in roots {
            if let Ok(canon_root) = std::fs::canonicalize(root) {
                if canonical.starts_with(&canon_root) {
                    allowed = true;
                    break;
                }
            }
        }
        if !allowed {
            return Err(DownloadError::DestinationInvalid(
                "destination directory is outside allowed download roots".into(),
            ));
        }
    }

    Ok(canonical)
}

/// Resolves a collision-free `(final_path, part_path, final_name)` inside `dest_dir`.
pub fn resolve_unique_destination(dest_dir: &Path, desired_name: &str) -> (PathBuf, PathBuf, String) {
    let safe = sanitize_filename(desired_name, None);
    let (stem, ext_opt) = match safe.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s.to_string(), Some(e.to_string())),
        _ => (safe.clone(), None),
    };

    for idx in 0..10_000u32 {
        let candidate = if idx == 0 {
            safe.clone()
        } else if let Some(ref ext) = ext_opt {
            format!("{stem} ({idx}).{ext}")
        } else {
            format!("{stem} ({idx})")
        };
        let final_path = dest_dir.join(&candidate);
        let part_path = dest_dir.join(format!("{candidate}.part"));
        if !final_path.exists() && !part_path.exists() {
            return (final_path, part_path, candidate);
        }
    }

    let unique = format!("{stem}_{}.bin", uuid::Uuid::new_v4());
    (
        dest_dir.join(&unique),
        dest_dir.join(format!("{unique}.part")),
        unique,
    )
}
