use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::NTSTATUS,
        Networking::WinHttp::*,
        Security::Cryptography::{
            BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS,
            BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptCreateHash,
            BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCryptOpenAlgorithmProvider,
        },
    },
    core::PCWSTR,
};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Enables checking, downloading, and SHA-256 verifying official GitHub releases.
pub const UPDATER_ENABLED: bool = true;
const GITHUB_API_HOST: &str = "api.github.com";
const GITHUB_LATEST_PATH: &str = "/repos/nyb0406/Nivox-Wallpaper/releases/latest";
const INSTALLER_ASSET_NAME: &str = "Nivox-Wallpaper-Setup.exe";
const CHECKSUM_ASSET_NAME: &str = "SHA256SUMS.txt";
const MIN_INSTALLER_BYTES: u64 = 1_000_000;
const MAX_INSTALLER_BYTES: u64 = 100 * 1024 * 1024;
const MAX_API_BYTES: usize = 512 * 1024;
const RETRY_COOLDOWN_SECS: u64 = 15 * 60;
const MAX_REDIRECTS: usize = 5;
const TRUSTED_RELEASE_PREFIX: &str = "/nyb0406/Nivox-Wallpaper/releases/download/";
const TRUSTED_HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let clean = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        if clean.is_empty() || clean.contains(['-', '+']) {
            return None;
        }
        let mut parts = clean.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        let patch = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Clone, Debug)]
pub struct UpdateInfo {
    pub version: String,
    pub tag: String,
    pub installer_url: String,
    pub installer_size: u64,
    pub expected_sha256: String,
    pub notes: String,
}

#[derive(Debug, Deserialize)]
struct ReleasePayload {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct UpdateStateFile {
    last_version: String,
    attempted_at_secs: u64,
}

pub fn updates_dir() -> Result<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
    {
        return Ok(PathBuf::from(local).join("Nivox").join("updates"));
    }
    Ok(crate::config_dir()?.join("updates"))
}

pub fn is_installed_copy() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    dir.join("unins000.exe").is_file()
}

pub fn is_trusted_github_url(url: &str) -> bool {
    parse_trusted_https_url(url).is_ok()
}

pub fn is_trusted_release_asset_url(url: &str) -> bool {
    let Ok((host, _, path)) = parse_trusted_https_url(url) else {
        return false;
    };
    if host.eq_ignore_ascii_case("github.com") {
        return path.starts_with(TRUSTED_RELEASE_PREFIX);
    }
    if host.eq_ignore_ascii_case("api.github.com") {
        return path.starts_with("/repos/nyb0406/Nivox-Wallpaper/");
    }
    true
}

fn parse_trusted_https_url(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("https://")
        .context("Update URL must use HTTPS")?;
    let (authority, path_part) = match rest.find(['/', '?', '#']) {
        Some(idx) => {
            let (auth, tail) = rest.split_at(idx);
            if tail.starts_with('/') {
                (auth, tail.to_string())
            } else {
                (auth, format!("/{tail}"))
            }
        }
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() || authority.contains('@') {
        bail!("Blocked untrusted update authority: {url}");
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().context("Invalid port")?),
        None => (authority, 443),
    };
    if host.is_empty() || port != 443 {
        bail!("Blocked non-443 or empty host in update URL: {url}");
    }
    if !TRUSTED_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        bail!("Blocked untrusted update host: {host}");
    }
    Ok((host.to_string(), port, path_part))
}

fn split_https_url(url: &str) -> Result<(String, u16, String)> {
    parse_trusted_https_url(url)
}

pub fn parse_sha256sums(contents: &str, file_name: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim();
        let name = parts
            .next()
            .unwrap_or("")
            .trim()
            .trim_start_matches('*')
            .trim_start_matches("./");
        if name.eq_ignore_ascii_case(file_name)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn cleanup_old_updates() {
    let Ok(dir) = updates_dir() else {
        return;
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let current = Version::parse(CURRENT_VERSION);
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".part") {
            let _ = fs::remove_file(&path);
            continue;
        }
        if let Some(rest) = name.strip_prefix("Nivox-Wallpaper-Setup-")
            && let Some(ver_str) = rest.strip_suffix(".exe")
            && let (Some(found), Some(cur)) = (Version::parse(ver_str), current)
            && found <= cur
        {
            let _ = fs::remove_file(&path);
        }
    }
}

pub fn recently_failed(version: &str) -> bool {
    let Ok(path) = updates_dir().map(|d| d.join("state.json")) else {
        return false;
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(state) = serde_json::from_str::<UpdateStateFile>(&raw) else {
        return false;
    };
    if state.last_version != version {
        return false;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    now.saturating_sub(state.attempted_at_secs) < RETRY_COOLDOWN_SECS
}

pub fn record_attempt(version: &str) {
    let Ok(dir) = updates_dir() else {
        return;
    };
    let _ = fs::create_dir_all(&dir);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let state = UpdateStateFile {
        last_version: version.to_string(),
        attempted_at_secs: now,
    };
    if let Ok(data) = serde_json::to_vec_pretty(&state) {
        let _ = fs::write(dir.join("state.json"), data);
    }
}

struct ReleaseCandidate {
    version: Version,
    tag_name: String,
    installer: ReleaseAsset,
    checksum: ReleaseAsset,
    notes: String,
}

fn parse_release_candidate(body: &[u8], current: Version) -> Result<Option<ReleaseCandidate>> {
    let release: ReleasePayload =
        serde_json::from_slice(body).context("Parse GitHub release response")?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let Some(remote) = Version::parse(&release.tag_name) else {
        return Ok(None);
    };
    if remote <= current {
        return Ok(None);
    }
    let mut installer = None;
    let mut checksum = None;
    for asset in release.assets {
        if installer.is_none() && asset.name.eq_ignore_ascii_case(INSTALLER_ASSET_NAME) {
            installer = Some(asset);
        } else if checksum.is_none() && asset.name.eq_ignore_ascii_case(CHECKSUM_ASSET_NAME) {
            checksum = Some(asset);
        }
    }
    let installer = installer.context("Release is missing Nivox-Wallpaper-Setup.exe")?;
    let checksum = checksum.context("Release is missing SHA256SUMS.txt")?;
    if installer.size < MIN_INSTALLER_BYTES || installer.size > MAX_INSTALLER_BYTES {
        bail!("Installer size out of expected bounds: {}", installer.size);
    }
    if !is_trusted_release_asset_url(&installer.browser_download_url)
        || !is_trusted_release_asset_url(&checksum.browser_download_url)
    {
        bail!("Release asset URL is outside trusted repository release paths");
    }
    Ok(Some(ReleaseCandidate {
        version: remote,
        tag_name: release.tag_name,
        installer,
        checksum,
        notes: release.body.unwrap_or_default(),
    }))
}

pub fn check_latest() -> Result<Option<UpdateInfo>> {
    if !UPDATER_ENABLED {
        return Ok(None);
    }
    let current = Version::parse(CURRENT_VERSION)
        .with_context(|| format!("Invalid current version {CURRENT_VERSION}"))?;
    let api_url = format!("https://{GITHUB_API_HOST}{GITHUB_LATEST_PATH}");
    let body = fetch_bytes(&api_url, MAX_API_BYTES)?;
    let Some(candidate) = parse_release_candidate(&body, current)? else {
        return Ok(None);
    };
    let sums_bytes = fetch_bytes(&candidate.checksum.browser_download_url, 64 * 1024)?;
    let sums_text = String::from_utf8(sums_bytes).context("SHA256SUMS.txt must be UTF-8")?;
    let expected_sha256 = parse_sha256sums(&sums_text, INSTALLER_ASSET_NAME)
        .context("SHA256SUMS.txt does not contain a valid digest for Nivox-Wallpaper-Setup.exe")?;
    Ok(Some(UpdateInfo {
        version: candidate.version.to_string(),
        tag: candidate.tag_name,
        installer_url: candidate.installer.browser_download_url,
        installer_size: candidate.installer.size,
        expected_sha256,
        notes: candidate.notes,
    }))
}

pub fn download_and_verify(
    info: &UpdateInfo,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf> {
    if !UPDATER_ENABLED {
        bail!("Self-updater is disabled in Nivox");
    }
    if !is_trusted_release_asset_url(&info.installer_url) {
        bail!("Untrusted installer download URL");
    }
    let dir = updates_dir()?;
    fs::create_dir_all(&dir)?;
    let final_path = dir.join(format!("Nivox-Wallpaper-Setup-{}.exe", info.version));
    if let Ok(meta) = fs::metadata(&final_path)
        && meta.is_file()
        && meta.len() >= MIN_INSTALLER_BYTES
        && meta.len() <= MAX_INSTALLER_BYTES
        && verify_pe_and_sha256(&final_path, &info.expected_sha256).is_ok()
    {
        on_progress(meta.len(), meta.len());
        return Ok(final_path);
    }
    let part_path = dir.join(format!("Nivox-Wallpaper-Setup-{}.exe.part", info.version));
    let _ = fs::remove_file(&part_path);
    let download_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)?;
        let expected_total = info.installer_size;
        let written = stream_https_to_writer(
            &info.installer_url,
            &mut file,
            MAX_INSTALLER_BYTES,
            |done, total| {
                on_progress(done, total.max(expected_total));
            },
        )?;
        file.sync_all()?;
        drop(file);
        if !(MIN_INSTALLER_BYTES..=MAX_INSTALLER_BYTES).contains(&written) {
            bail!("Downloaded installer size ({written} bytes) is out of bounds");
        }
        verify_pe_and_sha256(&part_path, &info.expected_sha256)?;
        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        fs::rename(&part_path, &final_path)?;
        Ok(())
    })();
    if download_res.is_err() {
        let _ = fs::remove_file(&part_path);
    }
    download_res?;
    Ok(final_path)
}

pub fn verify_pe_and_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    let mut header = [0u8; 2];
    let mut file = File::open(path)?;
    file.read_exact(&mut header)
        .context("Read executable header")?;
    if &header != b"MZ" {
        bail!("Downloaded file is not a valid Windows executable");
    }
    drop(file);
    let actual = sha256_file_cng(path)?;
    if !actual.eq_ignore_ascii_case(expected_hex) {
        bail!("Installer SHA-256 verification failed (expected {expected_hex}, got {actual})");
    }
    Ok(())
}

fn verify_installer_ready(
    installer_path: &Path,
    expected_sha256: &str,
    allowed_dir: &Path,
) -> Result<PathBuf> {
    if crate::storage::is_reparse_point(allowed_dir)
        || crate::storage::is_reparse_point(installer_path)
    {
        bail!("Refusing installer update across symlink or junction");
    }
    let dir_canon = crate::regular_path(
        &fs::canonicalize(allowed_dir).context("Canonicalize updates directory")?,
    );
    let validated = crate::validate_local_file(installer_path, Some(MAX_INSTALLER_BYTES))?;
    let parent_match = validated.parent().is_some_and(|parent| {
        parent
            .to_string_lossy()
            .eq_ignore_ascii_case(&dir_canon.to_string_lossy())
    });
    anyhow::ensure!(
        parent_match,
        "Refusing installer outside updates directory: {}",
        validated.display()
    );
    let name = validated
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid installer filename")?;
    anyhow::ensure!(
        name.starts_with("Nivox-Wallpaper-Setup-") && name.ends_with(".exe"),
        "Unexpected updater executable name"
    );
    verify_pe_and_sha256(&validated, expected_sha256)?;
    Ok(validated)
}

pub fn launch_silent_installer(installer_path: &Path, expected_sha256: &str) -> Result<()> {
    let dir = updates_dir()?;
    let validated = verify_installer_ready(installer_path, expected_sha256, &dir)?;
    Command::new(&validated)
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/RELAUNCHSTUDIO=1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Start silent update installer")?;
    Ok(())
}

pub fn sha256_file_cng(path: &Path) -> Result<String> {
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

    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        // SAFETY: `hash` is valid and `buf[..read]` is initialized.
        let status = unsafe { BCryptHashData(hash, &buf[..read], 0) };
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

struct WinHttpHandle(*mut core::ffi::c_void);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle came from WinHttpOpen/Connect/OpenRequest.
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn query_status_and_location(
    request: *mut core::ffi::c_void,
) -> Result<(u32, u64, Option<String>)> {
    let mut status_code: u32 = 0;
    let mut len = std::mem::size_of::<u32>() as u32;
    let mut index = 0u32;
    // SAFETY: Queries numeric HTTP status code into stack u32.
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast()),
            &mut len,
            &mut index,
        )?;
    }

    let mut content_length: u64 = 0;
    let mut cl_buf = [0u16; 32];
    let mut cl_bytes = (cl_buf.len() * 2) as u32;
    let mut cl_idx = 0u32;
    // SAFETY: Optional Content-Length header query into stack buffer.
    if unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH,
            PCWSTR::null(),
            Some(cl_buf.as_mut_ptr().cast()),
            &mut cl_bytes,
            &mut cl_idx,
        )
    }
    .is_ok()
    {
        let chars = (cl_bytes as usize) / 2;
        if let Ok(parsed) = String::from_utf16_lossy(&cl_buf[..chars])
            .trim_matches('\0')
            .trim()
            .parse::<u64>()
        {
            content_length = parsed;
        }
    }

    let mut location = None;
    if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
        let mut loc_buf = [0u16; 2048];
        let mut loc_bytes = (loc_buf.len() * 2) as u32;
        let mut loc_idx = 0u32;
        // SAFETY: Queries Location redirect header into stack UTF-16 buffer.
        if unsafe {
            WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_LOCATION,
                PCWSTR::null(),
                Some(loc_buf.as_mut_ptr().cast()),
                &mut loc_bytes,
                &mut loc_idx,
            )
        }
        .is_ok()
        {
            let chars = (loc_bytes as usize) / 2;
            let text = String::from_utf16_lossy(&loc_buf[..chars])
                .trim_matches('\0')
                .trim()
                .to_string();
            if !text.is_empty() {
                location = Some(text);
            }
        }
    }

    Ok((status_code, content_length, location))
}

fn fetch_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    stream_https_to_writer(url, &mut out, max_bytes as u64, |done, _| {
        let _ = done;
    })?;
    Ok(out)
}

fn read_http_stream_capped<W: Write>(
    content_length: u64,
    max_bytes: u64,
    writer: &mut W,
    mut on_progress: impl FnMut(u64, u64),
    mut read_chunk: impl FnMut(&mut [u8]) -> Result<usize>,
) -> Result<u64> {
    if content_length > max_bytes {
        bail!("Download size ({content_length} bytes) exceeds {max_bytes} byte limit");
    }
    let mut total_read = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let bytes_read = read_chunk(&mut buf)?;
        if bytes_read == 0 {
            break;
        }
        total_read = total_read.saturating_add(bytes_read as u64);
        if total_read > max_bytes {
            bail!("Download exceeded {max_bytes} byte limit");
        }
        writer.write_all(&buf[..bytes_read])?;
        on_progress(total_read, content_length);
    }
    Ok(total_read)
}

fn stream_https_to_writer<W: Write>(
    url: &str,
    writer: &mut W,
    max_bytes: u64,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<u64> {
    let agent = wide_null(&format!("Nivox Wallpaper/{CURRENT_VERSION}"));
    // SAFETY: Creates a WinHTTP session with OS proxy auto-detection.
    let session = WinHttpHandle(unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        bail!("WinHttpOpen failed: {}", windows::core::Error::from_win32());
    }

    let mut current_url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let (host, port, path) = split_https_url(&current_url)?;
        let host_w = wide_null(&host);
        let path_w = wide_null(&path);
        let verb_w = wide_null("GET");
        // SAFETY: Session handle is live; connects to HTTPS host on specified port.
        let connect =
            WinHttpHandle(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0) });
        if connect.0.is_null() {
            bail!(
                "WinHttpConnect failed: {}",
                windows::core::Error::from_win32()
            );
        }
        // SAFETY: Connect handle is live; opens an HTTPS GET request with TLS validation enabled.
        let request = WinHttpHandle(unsafe {
            WinHttpOpenRequest(
                connect.0,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        });
        if request.0.is_null() {
            bail!(
                "WinHttpOpenRequest failed: {}",
                windows::core::Error::from_win32()
            );
        }
        // Disable automatic redirects so every redirect hop is validated against TRUSTED_HOSTS.
        let never = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
        // SAFETY: Request handle is live; sets redirect policy option.
        unsafe {
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&never),
            )?;
        }
        let headers = wide_null(
            "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n",
        );
        let hdr_slice = &headers[..headers.len().saturating_sub(1)];
        // SAFETY: Request handle and header slice are live for this synchronous send/receive.
        unsafe {
            WinHttpSendRequest(request.0, Some(hdr_slice), None, 0, 0, 0)?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
        }

        let (status, content_length, location) = query_status_and_location(request.0)?;
        if let Some(next_url) = location {
            if !is_trusted_github_url(&next_url) {
                bail!("Blocked redirect to untrusted URL: {next_url}");
            }
            current_url = next_url;
            continue;
        }
        if status != 200 {
            bail!("GitHub returned HTTP {status}");
        }
        return read_http_stream_capped(
            content_length,
            max_bytes,
            writer,
            &mut on_progress,
            |buf| {
                let mut bytes_read = 0u32;
                // SAFETY: Request handle is live and buffer is writable up to buf.len().
                unsafe {
                    WinHttpReadData(
                        request.0,
                        buf.as_mut_ptr().cast(),
                        buf.len() as u32,
                        &mut bytes_read,
                    )?;
                }
                Ok(bytes_read as usize)
            },
        );
    }
    bail!("Too many redirects while contacting GitHub")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_and_compare() {
        let v012 = Version::parse("0.1.2").unwrap();
        let v013 = Version::parse("v0.1.3").unwrap();
        let v100 = Version::parse("V1.0.0").unwrap();
        assert!(v013 > v012);
        assert!(v100 > v013);
        assert_eq!(Version::parse("v0.1.2"), Some(v012));
        assert_eq!(Version::parse("v0.1.3-beta"), None);
        assert_eq!(Version::parse("0.1"), None);
    }

    #[test]
    fn parse_sha256sums_extracts_installer_digest() {
        let body = "8A8435C8CF90CFA7CF94A515A2BCEEBEF31CA1E2087FF5B9764B21EA41DD4112  Nivox-Wallpaper-Setup.exe\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  Nivox-Wallpaper-v0.1.10-win64.zip\n";
        assert_eq!(
            parse_sha256sums(body, INSTALLER_ASSET_NAME).as_deref(),
            Some("8a8435c8cf90cfa7cf94a515a2bceebef31ca1e2087ff5b9764b21ea41dd4112")
        );
        assert_eq!(
            parse_sha256sums(body, "Nivox-Wallpaper-v0.1.10-win64.zip").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        let legacy_star = "8A8435C8CF90CFA7CF94A515A2BCEEBEF31CA1E2087FF5B9764B21EA41DD4112 *Nivox-Wallpaper-Setup.exe\n";
        assert_eq!(
            parse_sha256sums(legacy_star, INSTALLER_ASSET_NAME).as_deref(),
            Some("8a8435c8cf90cfa7cf94a515a2bceebef31ca1e2087ff5b9764b21ea41dd4112")
        );
        assert_eq!(
            parse_sha256sums("deadbeef *Nivox-Wallpaper-Setup.exe", INSTALLER_ASSET_NAME),
            None
        );
        assert_eq!(
            parse_sha256sums(
                "8a8435c8cf90cfa7cf94a515a2bceebef31ca1e2087ff5b9764b21ea41dd4112 *Other.exe",
                INSTALLER_ASSET_NAME
            ),
            None
        );
    }

    #[test]
    fn trusted_github_url_checks_https_and_host() {
        assert!(is_trusted_github_url(
            "https://api.github.com/repos/owner/nivox/releases/latest"
        ));
        assert!(is_trusted_github_url(
            "https://github.com/owner/nivox/releases/download/v0.1.2/Nivox-Wallpaper-Setup.exe"
        ));
        assert!(is_trusted_github_url(
            "https://objects.githubusercontent.com/some/asset"
        ));
        assert!(!is_trusted_github_url("http://github.com/owner/nivox"));
        assert!(!is_trusted_github_url(
            "https://evil.com/Nivox-Wallpaper-Setup.exe"
        ));
        assert!(!is_trusted_github_url(
            "https://github.com@evil.com/Nivox-Wallpaper-Setup.exe"
        ));
        assert!(!is_trusted_github_url(
            "https://api.github.com:8443/repos/nyb0406/Nivox-Wallpaper/releases/latest"
        ));
        assert!(is_trusted_github_url(
            "https://api.github.com:443/repos/nyb0406/Nivox-Wallpaper/releases/latest"
        ));
        assert!(is_trusted_release_asset_url(
            "https://github.com/nyb0406/Nivox-Wallpaper/releases/download/v0.1.10/Nivox-Wallpaper-Setup.exe"
        ));
        assert!(!is_trusted_release_asset_url(
            "https://github.com/other/repo/releases/download/v0.1.10/Nivox-Wallpaper-Setup.exe"
        ));
    }

    #[test]
    fn http_stream_cap_and_installer_confinement_enforce_limits() {
        let mut out = Vec::new();
        let mut chunks = [vec![b'a'; 8], vec![b'b'; 8]].into_iter();
        let err = read_http_stream_capped(
            0,
            12,
            &mut out,
            |_, _| {},
            |buf| {
                if let Some(chunk) = chunks.next() {
                    buf[..chunk.len()].copy_from_slice(&chunk);
                    Ok(chunk.len())
                } else {
                    Ok(0)
                }
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("12 byte limit"));
        assert_eq!(out.len(), 8);

        let updates = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let setup_in = updates.path().join("Nivox-Wallpaper-Setup-0.2.0.exe");
        let setup_out = outside.path().join("Nivox-Wallpaper-Setup-0.2.0.exe");
        fs::write(&setup_in, b"MZvalid-setup-bytes").unwrap();
        fs::write(&setup_out, b"MZoutside-setup-bytes").unwrap();
        let digest_in = sha256_file_cng(&setup_in).unwrap();
        let digest_out = sha256_file_cng(&setup_out).unwrap();

        assert!(verify_installer_ready(&setup_in, &digest_in, updates.path()).is_ok());
        assert!(verify_installer_ready(&setup_out, &digest_out, updates.path()).is_err());
        assert!(
            verify_installer_ready(
                &setup_in,
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                updates.path()
            )
            .is_err()
        );
    }

    #[test]
    fn sha256_file_cng_matches_known_vector() {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(b"abc").unwrap();
        tmp.flush().unwrap();
        let digest = sha256_file_cng(tmp.path()).unwrap();
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn release_candidate_parsing_and_sha256_mismatch_rejection() {
        const { assert!(UPDATER_ENABLED) };
        assert_eq!(
            GITHUB_LATEST_PATH,
            "/repos/nyb0406/Nivox-Wallpaper/releases/latest"
        );

        let payload = br#"{
            "tag_name": "v0.2.0",
            "draft": false,
            "prerelease": false,
            "body": "Notes",
            "assets": [
                {
                    "name": "Nivox-Wallpaper-Setup.exe",
                    "browser_download_url": "https://github.com/nyb0406/Nivox-Wallpaper/releases/download/v0.2.0/Nivox-Wallpaper-Setup.exe",
                    "size": 10500000
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/nyb0406/Nivox-Wallpaper/releases/download/v0.2.0/SHA256SUMS.txt",
                    "size": 256
                }
            ]
        }"#;
        let v019 = Version::parse("0.1.9").unwrap();
        let v0110 = Version::parse("v0.1.10").unwrap();
        assert!(v0110 > v019);

        let current = Version::parse("0.1.10").unwrap();
        let candidate = parse_release_candidate(payload, current)
            .unwrap()
            .expect("v0.2.0 should be newer than 0.1.10");
        assert_eq!(candidate.version.to_string(), "0.2.0");
        assert_eq!(candidate.installer.name, INSTALLER_ASSET_NAME);
        assert_eq!(candidate.checksum.name, CHECKSUM_ASSET_NAME);

        // Older/same version yields None
        assert!(
            parse_release_candidate(payload, Version::parse("0.2.0").unwrap())
                .unwrap()
                .is_none()
        );

        // Untrusted download host is rejected
        let evil_payload = br#"{
            "tag_name": "v0.2.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "Nivox-Wallpaper-Setup.exe",
                    "browser_download_url": "https://evil.example/Nivox-Wallpaper-Setup.exe",
                    "size": 10500000
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/nyb0406/Nivox-Wallpaper/releases/download/v0.2.0/SHA256SUMS.txt",
                    "size": 256
                }
            ]
        }"#;
        assert!(parse_release_candidate(evil_payload, current).is_err());

        // SHA-256 mismatch is rejected by verify_pe_and_sha256
        let mut pe = tempfile::NamedTempFile::new().unwrap();
        pe.write_all(b"MZdummy-installer-bytes").unwrap();
        pe.flush().unwrap();
        let real_digest = sha256_file_cng(pe.path()).unwrap();
        assert!(verify_pe_and_sha256(pe.path(), &real_digest).is_ok());
        assert!(
            verify_pe_and_sha256(
                pe.path(),
                "0000000000000000000000000000000000000000000000000000000000000000"
            )
            .is_err()
        );
    }

    #[test]
    #[ignore = "hits live github.com API over WinHTTP; run manually with --ignored"]
    fn live_github_release_check_succeeds() {
        let result = check_latest().expect("WinHTTP GitHub latest-release check should succeed");
        if let Some(info) = result {
            assert!(!info.version.is_empty());
            assert!(is_trusted_github_url(&info.installer_url));
            assert_eq!(info.expected_sha256.len(), 64);
        }
    }
}
