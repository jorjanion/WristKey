use semver::Version;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const GITHUB_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/jorjanion/WristKey/releases/latest";
const ALLOWED_RELEASE_DOWNLOAD_PREFIX: &str =
    "https://github.com/jorjanion/WristKey/releases/download/";
const MAX_INSTALLER_SIZE_BYTES: u64 = 150 * 1024 * 1024; // 150 MB safety cap

#[derive(serde::Serialize, Clone, Debug)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub download_url: String,
    pub checksum_url: Option<String>,
    pub release_notes: String,
}

fn build_http_agent(timeout_secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(timeout_secs))
        .timeout_write(Duration::from_secs(5))
        .user_agent(&format!("WristKey/{}", env!("CARGO_PKG_VERSION")))
        .build()
}

pub fn is_newer_version(current: &str, candidate_tag: &str) -> bool {
    let cur = Version::parse(current.trim().trim_start_matches('v'));
    let cand = Version::parse(candidate_tag.trim().trim_start_matches('v'));
    match (cur, cand) {
        (Ok(c), Ok(n)) => n > c,
        _ => false,
    }
}

pub fn validate_release_asset_url(url: &str, required_suffix: &str) -> Result<(), String> {
    if !url.starts_with(ALLOWED_RELEASE_DOWNLOAD_PREFIX)
        || !url.ends_with(required_suffix)
        || url.contains("..")
        || url.contains('\r')
        || url.contains('\n')
    {
        return Err("Invalid GitHub release asset URL".to_string());
    }
    Ok(())
}

pub fn parse_sha256_for_filename(checksums_text: &str, filename: &str) -> Option<String> {
    let target = filename.to_ascii_lowercase();
    for line in checksums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
            && name.to_ascii_lowercase() == target
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn check_for_updates_blocking() -> Result<Option<UpdateInfo>, String> {
    let current_version = env!("CARGO_PKG_VERSION");
    let agent = build_http_agent(6);

    let resp = match agent
        .get(GITHUB_LATEST_RELEASE_URL)
        .set("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };

    let json: serde_json::Value = match resp.into_json() {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };

    let tag = json.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
    if !is_newer_version(current_version, tag) {
        return Ok(None);
    }

    let mut download_url = String::new();
    let mut checksum_url: Option<String> = None;

    if let Some(assets) = json.get("assets").and_then(|v| v.as_array()) {
        for asset in assets {
            let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) else {
                continue;
            };
            if name.ends_with(".exe") && download_url.is_empty() {
                download_url = url.to_string();
            } else if name.eq_ignore_ascii_case("SHA256SUMS.txt") {
                checksum_url = Some(url.to_string());
            }
        }
    }

    if download_url.is_empty() {
        return Ok(None);
    }

    let notes = json
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    Ok(Some(UpdateInfo {
        current_version: current_version.to_string(),
        latest_version: tag.to_string(),
        download_url,
        checksum_url,
        release_notes: notes,
    }))
}

fn fetch_release_checksum(download_url: &str) -> Result<Option<String>, String> {
    let (base, filename) = download_url
        .rsplit_once('/')
        .ok_or_else(|| "Malformed release URL".to_string())?;
    let sums_url = format!("{}/SHA256SUMS.txt", base);
    validate_release_asset_url(&sums_url, "SHA256SUMS.txt")?;

    let agent = build_http_agent(10);
    match agent.get(&sums_url).call() {
        Ok(resp) => {
            if !resp.get_url().starts_with("https://") {
                return Err("Refused non-HTTPS redirect for SHA256SUMS.txt".to_string());
            }
            let text = resp
                .into_string()
                .map_err(|e| format!("Failed reading SHA256SUMS.txt: {}", e))?;
            let expected = parse_sha256_for_filename(&text, filename).ok_or_else(|| {
                format!(
                    "SHA256SUMS.txt did not contain a valid checksum entry for {}",
                    filename
                )
            })?;
            Ok(Some(expected))
        }
        Err(ureq::Error::Status(404, _)) => {
            // Legacy releases prior to v0.6.0 did not publish SHA256SUMS.txt
            log::warn!("Release does not provide SHA256SUMS.txt; falling back to PE validation.");
            Ok(None)
        }
        Err(e) => Err(format!("Failed to download SHA256SUMS.txt: {}", e)),
    }
}

fn create_private_update_path() -> Result<PathBuf, String> {
    let base_dir = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("WristKey")
        .join("updates");
    std::fs::create_dir_all(&base_dir)
        .map_err(|e| format!("Failed to prepare updates directory: {}", e))?;

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(base_dir.join(format!("WristKey-Update-{}-{}.exe", std::process::id(), ts)))
}

pub fn download_and_install_update_blocking(download_url: String) -> Result<(), String> {
    validate_release_asset_url(&download_url, ".exe")?;

    let expected_sha256 = fetch_release_checksum(&download_url)?;
    let target_exe = create_private_update_path()?;

    let agent = build_http_agent(120);
    let resp = agent
        .get(&download_url)
        .call()
        .map_err(|e| format!("Failed to download update installer: {}", e))?;

    if !resp.get_url().starts_with("https://") {
        return Err("Refused non-HTTPS redirect during update download".to_string());
    }

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target_exe)
        .map_err(|e| format!("Failed to create update file: {}", e))?;

    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let mut header = [0u8; 2];
    let mut header_read = 0usize;
    let mut reader = resp.into_reader().take(MAX_INSTALLER_SIZE_BYTES + 1);
    let mut buf = [0u8; 16 * 1024];

    let write_res: Result<(), String> = (|| {
        use std::io::Write;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("Error downloading installer stream: {}", e))?;
            if n == 0 {
                break;
            }
            total_bytes += n as u64;
            if total_bytes > MAX_INSTALLER_SIZE_BYTES {
                return Err("Downloaded installer exceeds maximum allowed size".to_string());
            }
            if header_read < 2 {
                let take = (2 - header_read).min(n);
                header[header_read..header_read + take].copy_from_slice(&buf[..take]);
                header_read += take;
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n])
                .map_err(|e| format!("Error writing installer to disk: {}", e))?;
        }
        file.flush()
            .map_err(|e| format!("Error flushing installer to disk: {}", e))?;
        Ok(())
    })();

    drop(file);

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&target_exe);
        return Err(e);
    }

    if total_bytes < 100_000 {
        let _ = std::fs::remove_file(&target_exe);
        return Err("Downloaded installer is unexpectedly small".to_string());
    }

    if header_read < 2 || &header != b"MZ" {
        let _ = std::fs::remove_file(&target_exe);
        return Err("Downloaded file is not a valid Windows executable".to_string());
    }

    let actual_sha256 = wristkey_core::registry::hex_encode(&hasher.finalize());
    if let Some(expected) = expected_sha256 {
        if actual_sha256 != expected {
            let _ = std::fs::remove_file(&target_exe);
            return Err(format!(
                "Installer SHA-256 mismatch (expected {}, got {})",
                expected, actual_sha256
            ));
        }
        log::info!(
            "Verified update installer SHA-256 checksum: {}",
            actual_sha256
        );
    }

    #[cfg(windows)]
    {
        // Pass path and PID strictly via environment variables (zero string interpolation into script)
        let ps_exe = std::env::var("SystemRoot")
            .map(|r| PathBuf::from(r).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
            .unwrap_or_else(|_| PathBuf::from("powershell.exe"));

        const WAIT_AND_LAUNCH_SCRIPT: &str = "Wait-Process -Id ([int]$env:WRISTKEY_PARENT_PID) -Timeout 5 -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 500; Start-Process -FilePath $env:WRISTKEY_UPDATER_EXE";

        let mut run_cmd = std::process::Command::new(ps_exe);
        run_cmd.creation_flags(CREATE_NO_WINDOW);
        run_cmd
            .env("WRISTKEY_PARENT_PID", std::process::id().to_string())
            .env("WRISTKEY_UPDATER_EXE", &target_exe)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                WAIT_AND_LAUNCH_SCRIPT,
            ])
            .spawn()
            .map_err(|e| format!("Failed to launch update installer: {}", e))?;
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new(&target_exe)
            .spawn()
            .map_err(|e| format!("Failed to launch update installer: {}", e))?;
    }

    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semver_comparison_rejects_downgrades_and_equal() {
        assert!(is_newer_version("0.5.5", "v0.6.0"));
        assert!(is_newer_version("0.5.5", "0.5.6"));
        assert!(!is_newer_version("0.5.5", "v0.5.5"));
        assert!(!is_newer_version("0.6.0", "v0.5.5"));
        assert!(!is_newer_version("0.5.5", "not-a-version"));
    }

    #[test]
    fn test_validate_release_asset_url() {
        assert!(validate_release_asset_url(
            "https://github.com/jorjanion/WristKey/releases/download/v0.6.0/WristKey_0.6.0_x64-setup.exe",
            ".exe"
        )
        .is_ok());
        assert!(validate_release_asset_url("https://evil.example/WristKey.exe", ".exe").is_err());
        assert!(validate_release_asset_url(
            "https://github.com/jorjanion/WristKey/releases/download/../evil.exe",
            ".exe"
        )
        .is_err());
    }

    #[test]
    fn test_parse_sha256_for_filename() {
        let hash = "a".repeat(64);
        let sums = format!("{}  WristKey_0.6.0_x64-setup.exe\n", hash);
        assert_eq!(
            parse_sha256_for_filename(&sums, "WristKey_0.6.0_x64-setup.exe"),
            Some(hash)
        );
        assert_eq!(parse_sha256_for_filename(&sums, "other.exe"), None);
    }
}
