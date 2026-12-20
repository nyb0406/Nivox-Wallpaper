#![allow(dead_code)]

use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::NTSTATUS,
        Security::Cryptography::{
            BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS,
            BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptCreateHash,
            BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCryptOpenAlgorithmProvider,
        },
    },
    core::PCWSTR,
};

use crate::{Snapshot, config_dir, redact_user_paths, updater::Version};

const MAX_MESSAGE_CHARS: usize = 400;
const MAX_BANNER_CHARS: usize = 140;
const MAX_PENDING_CRASH_BYTES: u64 = 8 * 1024;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RemoteFlags {
    pub banner_enabled: bool,
    pub banner_text: String,
    pub pause_auto_update: bool,
    pub recommended_version: String,
    pub disable_acrylic_default: bool,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct DiagnosticsState {
    install_hash: String,
    last_heartbeat_day: u64,
    last_crash_day: u64,
    crashes_sent_today: u32,
}

#[derive(Debug, Deserialize, Serialize)]
struct PendingCrash {
    source: String,
    severity: String,
    message: String,
    created_day: u64,
}

fn state_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("diagnostics-state.json"))
}

fn pending_crash_path(source: &str) -> Result<PathBuf> {
    let file_name = match source {
        "daemon" => "pending-crash-daemon.json",
        "studio" => "pending-crash-studio.json",
        _ => "pending-crash.json",
    };
    Ok(config_dir()?.join(file_name))
}

fn remote_flags_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("remote-flags.json"))
}

fn utc_day_stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Computes SHA-256 hex digest using Windows CNG (zero extra crates).
pub fn sha256_bytes_cng(bytes: &[u8]) -> Result<String> {
    struct AlgGuard(BCRYPT_ALG_HANDLE);
    impl Drop for AlgGuard {
        fn drop(&mut self) {
            // SAFETY: Handle was opened by BCryptOpenAlgorithmProvider.
            let _ = unsafe { BCryptCloseAlgorithmProvider(self.0, 0) };
        }
    }
    struct HashGuard(BCRYPT_HASH_HANDLE);
    impl Drop for HashGuard {
        fn drop(&mut self) {
            // SAFETY: Handle was created by BCryptCreateHash.
            let _ = unsafe { BCryptDestroyHash(self.0) };
        }
    }
    fn check_nt(status: NTSTATUS, op: &str) -> Result<()> {
        if status.0 < 0 {
            bail!("{op} failed (0x{:08X})", status.0 as u32);
        }
        Ok(())
    }

    let mut alg = BCRYPT_ALG_HANDLE::default();
    // SAFETY: Stack pointer receives opened algorithm provider handle.
    let status = unsafe {
        BCryptOpenAlgorithmProvider(
            &mut alg,
            BCRYPT_SHA256_ALGORITHM,
            PCWSTR::null(),
            BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
        )
    };
    check_nt(status, "BCryptOpenAlgorithmProvider")?;
    let _alg_guard = AlgGuard(alg);

    let mut hash = BCRYPT_HASH_HANDLE::default();
    // SAFETY: Stack pointer receives created hash handle; algorithm outlives it.
    let status = unsafe { BCryptCreateHash(alg, &mut hash, None, None, 0) };
    check_nt(status, "BCryptCreateHash")?;
    let _hash_guard = HashGuard(hash);

    if !bytes.is_empty() {
        // SAFETY: `hash` is valid and `bytes` is initialized.
        let status = unsafe { BCryptHashData(hash, bytes, 0) };
        check_nt(status, "BCryptHashData")?;
    }

    let mut digest = [0u8; 32];
    // SAFETY: SHA-256 produces exactly 32 bytes.
    let status = unsafe { BCryptFinishHash(hash, &mut digest, 0) };
    check_nt(status, "BCryptFinishHash")?;

    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Strictly scrubs user paths, usernames, hostnames, drive paths, UNC paths,
/// control characters, and private media/shader filenames before any upload.
pub fn sanitize_diagnostic_message(raw: &str) -> String {
    let mut text = redact_user_paths(raw);
    if let Ok(computer) = std::env::var("COMPUTERNAME")
        && computer.len() >= 2
    {
        text = crate::replace_ascii_case_insensitive(&text, &computer, "<host>");
    }

    let cleaned: String = text
        .chars()
        .map(|ch| if ch < ' ' || ch == '\x7f' { ' ' } else { ch })
        .collect();

    let scrubbed = redact_paths_with_spaces(&cleaned);

    let mut tokens = Vec::new();
    for part in scrubbed.split_whitespace() {
        let lower = part.to_ascii_lowercase();
        if looks_like_windows_drive_path(&lower) {
            tokens.push("<path>");
        } else if lower.starts_with("\\\\") {
            tokens.push("<netpath>");
        } else if looks_like_private_filename(&lower) {
            tokens.push("<file>");
        } else {
            tokens.push(part);
        }
    }

    let joined = tokens.join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return "unspecified error".to_owned();
    }
    trimmed.chars().take(MAX_MESSAGE_CHARS).collect()
}

fn redact_paths_with_spaces(input: &str) -> String {
    const EXTS: [&str; 10] = [
        ".mp4", ".webm", ".mkv", ".avi", ".mov", ".wgsl", ".hlsl", ".spv", ".png", ".jpg",
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let is_drive = i + 2 < bytes.len()
            && input.is_char_boundary(i)
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
            && (i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'"' | b'\'' | b'(' | b'[' | b':' | b'=' | b',' | b';'
                ));
        let is_unc = i + 2 < bytes.len()
            && input.is_char_boundary(i)
            && bytes[i] == b'\\'
            && bytes[i + 1] == b'\\'
            && (i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'"' | b'\'' | b'(' | b'[' | b':' | b'=' | b',' | b';'
                ));
        if is_drive || is_unc {
            let quote = if i > 0 && (bytes[i - 1] == b'"' || bytes[i - 1] == b'\'') {
                Some(bytes[i - 1])
            } else {
                None
            };
            let rest = &input[i..];
            let mut end = None;
            if let Some(q) = quote
                && let Some(pos) = rest.find(q as char)
            {
                end = Some(pos);
            }
            if end.is_none() {
                let rest_lower = rest.to_ascii_lowercase();
                for ext in EXTS {
                    if let Some(pos) = rest_lower.find(ext) {
                        let candidate_end = pos + ext.len();
                        let next_ok = rest
                            .as_bytes()
                            .get(candidate_end)
                            .is_none_or(|b| !b.is_ascii_alphanumeric());
                        if next_ok {
                            let next =
                                end.map_or(candidate_end, |cur: usize| cur.min(candidate_end));
                            end = Some(next);
                        }
                    }
                }
            }
            if let Some(len) = end {
                out.push_str(if is_unc { "<netpath>" } else { "<path>" });
                i += len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn looks_like_windows_drive_path(lower: &str) -> bool {
    let trimmed =
        lower.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';'));
    let bytes = trimmed.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn looks_like_private_filename(lower: &str) -> bool {
    const EXTENSIONS: [&str; 10] = [
        ".mp4", ".webm", ".mkv", ".avi", ".mov", ".wgsl", ".hlsl", ".spv", ".png", ".jpg",
    ];
    let trimmed = lower
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | ':'));
    EXTENSIONS.iter().any(|ext| trimmed.ends_with(ext))
}

fn sanitize_banner_text(raw: &str) -> String {
    raw.chars()
        .map(|ch| if ch < ' ' || ch == '\x7f' { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_BANNER_CHARS)
        .collect()
}

/// Panic-hook-safe local writer. Performs ZERO network I/O and never blocks exit.
pub fn record_pending_crash(source: &str, severity: &str, raw_message: &str) {
    let safe_source = match source {
        "daemon" => "daemon",
        _ => "studio",
    };
    let safe_severity = match severity {
        "PANIC" => "PANIC",
        "WARN" => "WARN",
        _ => "ERROR",
    };
    let Ok(dir) = config_dir() else {
        return;
    };
    let _ = fs::create_dir_all(&dir);
    let Ok(path) = pending_crash_path(safe_source) else {
        return;
    };
    let payload = PendingCrash {
        source: safe_source.to_owned(),
        severity: safe_severity.to_owned(),
        message: sanitize_diagnostic_message(raw_message),
        created_day: utc_day_stamp(),
    };
    if let Ok(bytes) = serde_json::to_vec(&payload)
        && (bytes.len() as u64) <= MAX_PENDING_CRASH_BYTES
    {
        let _ = fs::write(path, bytes);
    }
}

/// Instant local-cache read so Studio startup never blocks on remote network calls.
pub fn load_cached_remote_flags() -> RemoteFlags {
    let Ok(path) = remote_flags_path() else {
        return RemoteFlags::default();
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return RemoteFlags::default();
    };
    let mut flags: RemoteFlags = serde_json::from_str(&raw).unwrap_or_default();
    flags.banner_text = sanitize_banner_text(&flags.banner_text);
    if !flags.recommended_version.is_empty() && Version::parse(&flags.recommended_version).is_none()
    {
        flags.recommended_version.clear();
    }
    flags
}

/// Local diagnostic hook (remote telemetry upload is disabled in Nivox Wallpaper).
pub fn spawn_background_sync(
    _snapshot: Snapshot,
    _current_version: String,
    _gpu_backend: String,
    _gpu_vendor: String,
) {
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_paths_files_and_caps_utf8_chars() {
        let raw = concat!(
            r"Failed loading C:\Users\Someone\Videos\PrivateAnime.mp4 ",
            r"on \\server\share\clip.mkv\nwith extra",
        );
        let clean = sanitize_diagnostic_message(raw);
        assert!(!clean.contains("Someone"));
        assert!(!clean.contains("PrivateAnime"));
        assert!(!clean.contains("server"));
        assert!(clean.contains("<path>"));
        assert!(clean.contains("<netpath>"));

        let spaced = concat!(
            r#"Open "C:\Users\Alice\My Videos\Private Clip.mp4" "#,
            r"or \\server\My Share\clip.mkv or D:\Clips\日本語 動画.mp4",
        );
        let clean_spaced = sanitize_diagnostic_message(spaced);
        assert!(!clean_spaced.contains("Alice"));
        assert!(!clean_spaced.contains("Private Clip"));
        assert!(!clean_spaced.contains("My Share"));
        assert!(!clean_spaced.contains("日本語"));
        assert!(clean_spaced.contains("<path>"));
        assert!(clean_spaced.contains("<netpath>"));

        let long_utf8 = "é".repeat(600);
        let capped = sanitize_diagnostic_message(&long_utf8);
        assert_eq!(capped.chars().count(), MAX_MESSAGE_CHARS);
    }

    #[test]
    fn sha256_bytes_cng_matches_known_vector() {
        assert_eq!(
            sha256_bytes_cng(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn pending_crash_paths_are_isolated_per_source() {
        let daemon = pending_crash_path("daemon").unwrap();
        let studio = pending_crash_path("studio").unwrap();
        let legacy = pending_crash_path("legacy").unwrap();
        assert_ne!(daemon, studio);
        assert_ne!(daemon, legacy);
        assert_ne!(studio, legacy);
        assert_eq!(
            daemon.file_name().and_then(|n| n.to_str()),
            Some("pending-crash-daemon.json")
        );
        assert_eq!(
            studio.file_name().and_then(|n| n.to_str()),
            Some("pending-crash-studio.json")
        );
    }
}
