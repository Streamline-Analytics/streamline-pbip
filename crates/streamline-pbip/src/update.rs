use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

const GITHUB_REPO: &str = "Streamline-Analytics/streamline-pbip";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const CHECK_INTERVAL_SECS: u64 = 24 * 3600;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const ALLOWED_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub published_at: String,
    pub asset_name: Option<String>,
    pub brew_managed: bool,
    pub upgrade_command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SelfUpdateResult {
    pub updated: bool,
    pub current_version: String,
    pub latest_version: String,
    pub message: String,
    pub install_path: Option<String>,
    pub release_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedCheck {
    checked_at_unix: u64,
    latest_version: String,
    release_url: String,
    published_at: String,
}

#[derive(Debug, Deserialize)]
struct GithubLatestRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    published_at: String,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn update_check_disabled() -> bool {
    if std::env::var("CI").is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0" && v.trim() != "false") {
        return true;
    }
    if let Ok(v) = std::env::var("STREAMLINE_PBIP_NO_UPDATE_CHECK") {
        let low = v.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "1" | "true" | "yes" | "on") {
            return true;
        }
    }
    false
}

fn cache_file_path() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("STREAMLINE_PBIP_CACHE_DIR") {
        if !custom.trim().is_empty() {
            return Ok(PathBuf::from(custom).join("update-check.json"));
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| anyhow!("Neither HOME nor USERPROFILE is set"))?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("streamline-pbip")
        .join("update-check.json"))
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let (core, has_pre) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed, false),
    };
    let core = core.split_once('+').map(|(c, _)| c).unwrap_or(core);
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, has_pre))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let (Some((cmaj, cmin, cpat, cpre)), Some((lmaj, lmin, lpat, lpre))) =
        (parse_semver(current), parse_semver(latest))
    else {
        return false;
    };
    match (lmaj, lmin, lpat).cmp(&(cmaj, cmin, cpat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        // Stable release (lpre == false) is newer than prerelease (cpre == true) of the same tuple
        std::cmp::Ordering::Equal => cpre && !lpre,
    }
}

pub fn is_brew_managed_path(exe: &Path) -> bool {
    let s = exe.to_string_lossy().replace('\\', "/");
    s.contains("/Cellar/streamline-pbip/")
        || s.contains("/opt/homebrew/")
        || s.contains("/home/linuxbrew/")
}

fn is_brew_managed() -> bool {
    std::env::current_exe()
        .ok()
        .map(|p| {
            let resolved = std::fs::canonicalize(&p).unwrap_or(p);
            is_brew_managed_path(&resolved)
        })
        .unwrap_or(false)
}

pub fn platform_asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("streamline-pbip-macos-arm64.tar.gz"),
        ("macos", "x86_64") => Some("streamline-pbip-macos-x64.tar.gz"),
        ("linux", "x86_64") => Some("streamline-pbip-linux-x64.tar.gz"),
        ("linux", "aarch64") => Some("streamline-pbip-linux-arm64.tar.gz"),
        ("windows", "x86_64") => Some("streamline-pbip-windows-x64.zip"),
        _ => None,
    }
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .user_agent(format!("streamline-pbip/{CURRENT_VERSION}"))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            let scheme = attempt.url().scheme().to_string();
            let host = attempt.url().host_str().unwrap_or("").to_string();
            if scheme != "https" {
                return attempt.error("refusing non-HTTPS redirect");
            }
            if !ALLOWED_HOSTS.contains(&host.as_str()) {
                return attempt.error(format!("refusing redirect to unallowlisted host: {host}"));
            }
            attempt.follow()
        }))
        .build()
        .context("Failed to initialize HTTP client")
}

fn validate_github_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).with_context(|| format!("Invalid URL: {raw}"))?;
    if url.scheme() != "https" {
        bail!("Refusing non-HTTPS URL: {raw}");
    }
    let host = url.host_str().unwrap_or("");
    if !ALLOWED_HOSTS.contains(&host) {
        bail!("Refusing unallowlisted host: {host}");
    }
    Ok(url)
}

fn read_cached_check() -> Option<CachedCheck> {
    let path = cache_file_path().ok()?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_cached_check(entry: &CachedCheck) {
    let Ok(path) = cache_file_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(entry) {
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

async fn fetch_latest_release(timeout: Duration) -> Result<CachedCheck> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let client = build_http_client(timeout)?;
    let mut req = client
        .get(&url)
        .header("Accept", "application/vnd.github+json");
    if let Ok(tok) = std::env::var("GITHUB_TOKEN").or_else(|_| std::env::var("GH_TOKEN")) {
        let trimmed = tok.trim();
        if !trimmed.is_empty() {
            req = req.bearer_auth(trimmed);
        }
    }
    let resp = req
        .send()
        .await
        .context("Failed to contact GitHub releases API")?;
    if !resp.status().is_success() {
        bail!("GitHub releases API returned HTTP {}", resp.status());
    }
    let rel: GithubLatestRelease = resp.json().await.context("Invalid GitHub release JSON")?;
    let latest_version = rel.tag_name.trim().trim_start_matches(['v', 'V']).to_string();
    let release_url = if rel.html_url.starts_with("https://github.com/") {
        rel.html_url
    } else {
        format!("https://github.com/{GITHUB_REPO}/releases/latest")
    };
    let entry = CachedCheck {
        checked_at_unix: now_unix(),
        latest_version,
        release_url,
        published_at: rel.published_at,
    };
    write_cached_check(&entry);
    Ok(entry)
}

fn build_update_info(entry: CachedCheck) -> UpdateInfo {
    let brew_managed = is_brew_managed();
    let upgrade_command = if brew_managed {
        "brew upgrade streamline-pbip".to_string()
    } else {
        "streamline-pbip update".to_string()
    };
    let update_available = is_newer_version(CURRENT_VERSION, &entry.latest_version);
    UpdateInfo {
        current_version: CURRENT_VERSION.to_string(),
        latest_version: entry.latest_version,
        update_available,
        release_url: entry.release_url,
        published_at: entry.published_at,
        asset_name: platform_asset_name().map(str::to_string),
        brew_managed,
        upgrade_command,
    }
}

/// Check for a newer GitHub release (uses 24h cache unless `force_refresh` is true).
pub async fn check_for_update(force_refresh: bool) -> Result<UpdateInfo> {
    if !force_refresh {
        if let Some(cached) = read_cached_check() {
            if now_unix().saturating_sub(cached.checked_at_unix) < CHECK_INTERVAL_SECS {
                return Ok(build_update_info(cached));
            }
        }
    }
    let fresh = fetch_latest_release(Duration::from_secs(10)).await?;
    Ok(build_update_info(fresh))
}

/// Non-blocking, fail-silent 24h cached update notice printed to stderr only on interactive TTYs.
/// Strictly skipped for machine-readable output, offline runs, CI, and opt-out env var.
pub async fn maybe_print_cli_update_notice(is_machine_output: bool, is_offline: bool) {
    if is_machine_output || is_offline || update_check_disabled() || !std::io::stderr().is_terminal() {
        return;
    }
    let entry = if let Some(cached) = read_cached_check() {
        if now_unix().saturating_sub(cached.checked_at_unix) < CHECK_INTERVAL_SECS {
            Some(cached)
        } else {
            fetch_latest_release(Duration::from_millis(1500)).await.ok().or(Some(cached))
        }
    } else {
        fetch_latest_release(Duration::from_millis(1500)).await.ok()
    };

    if let Some(e) = entry {
        let info = build_update_info(e);
        if info.update_available {
            eprintln!(
                "Update available: streamline-pbip {} -> {} — run `{}` ({})",
                info.current_version, info.latest_version, info.upgrade_command, info.release_url
            );
        }
    }
}

/// Spawn a non-blocking background check on MCP startup that logs at most one diagnostic line to stderr
/// (never touching stdout JSON-RPC).
pub fn spawn_mcp_update_notice() {
    if update_check_disabled() {
        return;
    }
    tokio::spawn(async {
        let entry = if let Some(cached) = read_cached_check() {
            if now_unix().saturating_sub(cached.checked_at_unix) < CHECK_INTERVAL_SECS {
                Some(cached)
            } else {
                fetch_latest_release(Duration::from_secs(3)).await.ok().or(Some(cached))
            }
        } else {
            fetch_latest_release(Duration::from_secs(3)).await.ok()
        };
        if let Some(e) = entry {
            let info = build_update_info(e);
            if info.update_available {
                eprintln!(
                    "[streamline-pbip] Update available: v{} -> v{} — run `{}`",
                    info.current_version, info.latest_version, info.upgrade_command
                );
            }
        }
    });
}

pub fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name == asset_name
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

async fn download_bytes_bounded(client: &reqwest::Client, url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    validate_github_url(url)?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("Failed to download {url}"))?;
    if !resp.status().is_success() {
        bail!("Download failed for {url}: HTTP {}", resp.status());
    }
    if let Some(len) = resp.content_length() {
        if len as usize > max_bytes {
            bail!("Refusing download larger than {max_bytes} bytes ({len} bytes)");
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            bail!("Refusing download exceeding {max_bytes} bytes");
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn extract_binary(archive_path: &Path, extract_dir: &Path, asset_name: &str) -> Result<PathBuf> {
    let exe_name = if cfg!(windows) {
        "streamline-pbip.exe"
    } else {
        "streamline-pbip"
    };

    if asset_name.ends_with(".tar.gz") {
        let status = std::process::Command::new("tar")
            .args(["-xzf"])
            .arg(archive_path)
            .args(["-C"])
            .arg(extract_dir)
            .status()
            .context("Failed to execute `tar` to extract release archive")?;
        if !status.success() {
            bail!("`tar -xzf` exited with status {status}");
        }
    } else if asset_name.ends_with(".zip") {
        // Windows 10/11 includes bsdtar (`tar -xf`), with PowerShell Expand-Archive fallback
        let tar_ok = std::process::Command::new("tar")
            .args(["-xf"])
            .arg(archive_path)
            .args(["-C"])
            .arg(extract_dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !tar_ok {
            let status = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!(
                    "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                    archive_path.display().to_string().replace('\'', "''"),
                    extract_dir.display().to_string().replace('\'', "''"),
                ))
                .status()
                .context("Failed to extract ZIP archive via tar or PowerShell")?;
            if !status.success() {
                bail!("ZIP extraction failed with status {status}");
            }
        }
    } else {
        bail!("Unsupported release archive format: {asset_name}");
    }

    let candidate = extract_dir.join(exe_name);
    let meta = std::fs::symlink_metadata(&candidate)
        .with_context(|| format!("Expected `{exe_name}` inside release archive"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("Refusing non-regular file `{exe_name}` from release archive");
    }
    Ok(candidate)
}

fn replace_current_executable(new_bin: &Path, target_exe: &Path) -> Result<()> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| anyhow!("Cannot determine install directory for {}", target_exe.display()))?;
    let staged = parent.join(format!(
        ".streamline-pbip.update.{}.tmp",
        std::process::id()
    ));
    std::fs::copy(new_bin, &staged)
        .with_context(|| format!("Failed to stage updated binary in {}", parent.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&staged, target_exe).with_context(|| {
            let _ = std::fs::remove_file(&staged);
            format!("Failed to replace {}", target_exe.display())
        })?;
    }

    #[cfg(windows)]
    {
        let backup = target_exe.with_extension("exe.old");
        let _ = std::fs::remove_file(&backup);
        std::fs::rename(target_exe, &backup).with_context(|| {
            let _ = std::fs::remove_file(&staged);
            format!("Failed to move running binary {} aside", target_exe.display())
        })?;
        if let Err(e) = std::fs::rename(&staged, target_exe) {
            let _ = std::fs::rename(&backup, target_exe);
            let _ = std::fs::remove_file(&staged);
            return Err(e).with_context(|| format!("Failed to install {}", target_exe.display()));
        }
    }

    Ok(())
}

/// Download, SHA-256 verify, and atomically install the latest GitHub Release binary.
pub async fn perform_self_update(check_only: bool, force: bool) -> Result<SelfUpdateResult> {
    let info = check_for_update(true).await?;
    if check_only {
        let msg = if info.update_available {
            format!(
                "Update available: v{} -> v{} (run `{}`)",
                info.current_version, info.latest_version, info.upgrade_command
            )
        } else {
            format!("streamline-pbip v{} is up to date.", info.current_version)
        };
        return Ok(SelfUpdateResult {
            updated: false,
            current_version: info.current_version,
            latest_version: info.latest_version,
            message: msg,
            install_path: std::env::current_exe().ok().map(|p| p.display().to_string()),
            release_url: info.release_url,
        });
    }

    if !info.update_available && !force {
        return Ok(SelfUpdateResult {
            updated: false,
            current_version: info.current_version.clone(),
            latest_version: info.latest_version,
            message: format!("Already up to date (v{}).", info.current_version),
            install_path: std::env::current_exe().ok().map(|p| p.display().to_string()),
            release_url: info.release_url,
        });
    }

    if info.brew_managed && !force {
        return Ok(SelfUpdateResult {
            updated: false,
            current_version: info.current_version,
            latest_version: info.latest_version,
            message: "This binary is managed by Homebrew. Run `brew upgrade streamline-pbip` (or pass `--force` to override).".to_string(),
            install_path: std::env::current_exe().ok().map(|p| p.display().to_string()),
            release_url: info.release_url,
        });
    }

    let asset_name = info.asset_name.as_deref().ok_or_else(|| {
        anyhow!(
            "No prebuilt release binary for {}/{}; update from source with `cargo install` or visit {}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            info.release_url
        )
    })?;

    let tag = format!("v{}", info.latest_version);
    let base = format!("https://github.com/{GITHUB_REPO}/releases/download/{tag}");
    let sums_url = format!("{base}/SHA256SUMS.txt");
    let asset_url = format!("{base}/{asset_name}");

    let client = build_http_client(Duration::from_secs(60))?;
    let sums_bytes = download_bytes_bounded(&client, &sums_url, 256 * 1024).await?;
    let sums_text = String::from_utf8(sums_bytes).context("SHA256SUMS.txt is not valid UTF-8")?;
    let expected_sha = parse_sha256_for_asset(&sums_text, asset_name)
        .ok_or_else(|| anyhow!("No SHA-256 entry found for {asset_name} in SHA256SUMS.txt"))?;

    let archive_bytes = download_bytes_bounded(&client, &asset_url, MAX_ARCHIVE_BYTES).await?;
    let actual_sha = sha256_hex(&archive_bytes);
    if actual_sha != expected_sha {
        bail!(
            "SHA-256 mismatch for {asset_name}: expected {expected_sha}, got {actual_sha} — aborting update"
        );
    }

    let tmp_dir = std::env::temp_dir().join(format!(
        "streamline-pbip-update-{}-{}",
        std::process::id(),
        now_unix()
    ));
    std::fs::create_dir_all(&tmp_dir)?;
    let cleanup = || {
        let _ = std::fs::remove_dir_all(&tmp_dir);
    };

    let archive_path = tmp_dir.join(asset_name);
    if let Err(e) = std::fs::write(&archive_path, &archive_bytes) {
        cleanup();
        return Err(e.into());
    }

    let extracted = match extract_binary(&archive_path, &tmp_dir, asset_name) {
        Ok(p) => p,
        Err(e) => {
            cleanup();
            return Err(e);
        }
    };

    let target_exe = std::env::current_exe()
        .and_then(|p| std::fs::canonicalize(&p).or(Ok(p)))
        .context("Cannot resolve current executable path")?;
    if let Err(e) = replace_current_executable(&extracted, &target_exe) {
        cleanup();
        return Err(e);
    }
    cleanup();

    Ok(SelfUpdateResult {
        updated: true,
        current_version: info.current_version.clone(),
        latest_version: info.latest_version.clone(),
        message: format!(
            "Updated streamline-pbip v{} -> v{} (SHA-256 verified) at {}",
            info.current_version,
            info.latest_version,
            target_exe.display()
        ),
        install_path: Some(target_exe.display().to_string()),
        release_url: info.release_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_tags_and_prereleases() {
        assert!(is_newer_version("0.2.0", "0.2.1"));
        assert!(is_newer_version("v0.2.0", "v0.10.0"));
        assert!(is_newer_version("0.2.0", "1.0.0"));
        assert!(is_newer_version("0.2.1-rc.1", "0.2.1"));
        assert!(!is_newer_version("0.2.1", "0.2.1"));
        assert!(!is_newer_version("0.2.1", "0.2.0"));
        assert!(!is_newer_version("0.2.1", "0.2.1-rc.1"));
        assert!(!is_newer_version("0.2.0", "invalid"));
    }

    #[test]
    fn parse_sha256sums_matches_exact_asset() {
        let sums = "\
d533b32f354ca44a9b911049a084de9c3c4d79aa959c483787e7f70b517aa260  streamline-pbip-macos-arm64.tar.gz
a4efb3fb05ed843f3965b5dd1d70964bdb989372b01d9758ba0e3ce46b97501e *streamline-pbip-windows-x64.zip
";
        assert_eq!(
            parse_sha256_for_asset(sums, "streamline-pbip-macos-arm64.tar.gz").as_deref(),
            Some("d533b32f354ca44a9b911049a084de9c3c4d79aa959c483787e7f70b517aa260")
        );
        assert_eq!(
            parse_sha256_for_asset(sums, "streamline-pbip-windows-x64.zip").as_deref(),
            Some("a4efb3fb05ed843f3965b5dd1d70964bdb989372b01d9758ba0e3ce46b97501e")
        );
        assert!(parse_sha256_for_asset(sums, "other.tar.gz").is_none());
    }

    #[test]
    fn brew_path_detection_works() {
        assert!(is_brew_managed_path(Path::new("/opt/homebrew/Cellar/streamline-pbip/0.2.0/bin/streamline-pbip")));
        assert!(is_brew_managed_path(Path::new("/home/linuxbrew/.linuxbrew/bin/streamline-pbip")));
        assert!(!is_brew_managed_path(Path::new("/Users/luke/.local/bin/streamline-pbip")));
    }
}
