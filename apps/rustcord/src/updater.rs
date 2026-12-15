//! Automatic updates from GitHub Releases (`AyoubBourhfella/RustCord`),
//! supporting both Installed (`RustCordSetup.exe`) and Portable (`rustcord.exe`) copies on Windows.
//!
//! A minute after it starts, and every six hours after that, RustCord asks
//! GitHub for its latest release. A newer version's binary is downloaded,
//! checked against its published SHA-256 checksum (when attached) and PE magic,
//! and applied silently: the new version is in place for the next start (the
//! running program is moved aside as `rustcord.old`), and the title bar shows
//! Discord's green "Update Ready!" button, which restarts into it.
//!
//! Whether automatic checks run is stored in `HKCU\Software\RustCord\AutoUpdate`
//! (0 = off, missing/1 = on). "Check for Updates" in Settings -> About always works.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The latest published (not draft, not pre-release) release.
const LATEST: &str = "https://api.github.com/repos/AyoubBourhfella/RustCord/releases/latest";
/// Where release binaries are downloaded from (nothing else is trusted).
const DOWNLOADS: &str = "https://github.com/AyoubBourhfella/RustCord/releases/download/";
pub const RELEASES_PAGE: &str = "https://github.com/AyoubBourhfella/RustCord/releases";
const FIRST_CHECK: Duration = Duration::from_secs(60);
const EVERY: Duration = Duration::from_secs(6 * 3600);
const EXE: &str = "rustcord.exe";
const UNINSTALLER: &str = "rustcord-uninstall.exe";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMode {
    Installed,
    Portable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AssetKind {
    Installer,
    StandaloneExe,
}

#[derive(Clone, PartialEq)]
pub enum Status {
    /// Not checked yet.
    Idle,
    Checking,
    /// Nothing newer, as of then.
    UpToDate(chrono::DateTime<chrono::Local>),
    Downloading { version: String, done: u64, total: u64 },
    Installing(String),
    /// Installed: RustCord starts as this version from now on.
    Ready(String),
    Failed(String),
}

impl Status {
    /// Checking, downloading or installing.
    pub fn busy(&self) -> bool {
        matches!(self, Self::Checking | Self::Downloading { .. } | Self::Installing(_))
    }
}

pub struct Updater {
    status: Arc<Mutex<Status>>,
    enabled: bool,
    check_now: Sender<()>,
    dir: PathBuf,
    mode: InstallMode,
}

impl Updater {
    /// Start checking in the background for an installed copy (`rustcord-uninstall.exe`
    /// beside `rustcord.exe`) or a standalone release `rustcord.exe` outside `target\`.
    pub fn start(ctx: &eframe::egui::Context) -> Option<Self> {
        if !cfg!(windows) {
            return None;
        }
        // Dev aid (`RUSTCORD_DEV_UPDATE_FROM=<version>`): a development build
        // acts as the installed copy at that version, checking right away.
        let pretend = crate::diagnostics::dev_var("RUSTCORD_DEV_UPDATE_FROM").ok();
        let (dir, mode) = if pretend.is_some() {
            let d = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Programs").join("RustCord");
            if !d.join(UNINSTALLER).exists() {
                return None;
            }
            (d, InstallMode::Installed)
        } else {
            let exe = std::env::current_exe().ok()?;
            if !exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case(EXE)) {
                return None;
            }
            let d = exe.parent()?.to_path_buf();
            if d.join(UNINSTALLER).exists() {
                (d, InstallMode::Installed)
            } else {
                #[cfg(not(debug_assertions))]
                {
                    if is_build_output_dir(&d) {
                        return None;
                    }
                    (d, InstallMode::Portable)
                }
                #[cfg(debug_assertions)]
                {
                    return None;
                }
            }
        };
        let first = if pretend.is_some() { Duration::from_secs(5) } else { FIRST_CHECK };
        let version = pretend.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        let status = Arc::new(Mutex::new(Status::Idle));
        let (check_now, wake) = std::sync::mpsc::channel();
        let (shared, ctx, folder) = (status.clone(), ctx.clone(), dir.clone());
        std::thread::Builder::new()
            .name("updater".into())
            .spawn(move || run(&shared, &wake, &ctx, &folder, version, first, mode))
            .ok()?;
        Some(Self { status, enabled: enabled(), check_now, dir, mode })
    }

    pub fn is_portable(&self) -> bool {
        self.mode == InstallMode::Portable
    }

    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or(Status::Idle)
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Turn automatic updates on or off (turning them on checks right away).
    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        set_enabled(on);
        log::info!("updater: automatic updates turned {}", if on { "on" } else { "off" });
        if on && !self.status().busy() {
            let _ = self.check_now.send(());
        }
    }

    /// "Check for Updates": also installs what it finds, when updates are off.
    pub fn check_now(&self) {
        if !self.status().busy() {
            let _ = self.check_now.send(());
        }
    }

    /// The title bar's button: Some(true) when an update is ready, Some(false)
    /// while one is being fetched.
    pub fn title_bar_button(&self) -> Option<bool> {
        match self.status() {
            Status::Ready(_) => Some(true),
            Status::Downloading { .. } | Status::Installing(_) => Some(false),
            _ => None,
        }
    }

    /// The installed or portable program (the new version, once one is ready).
    pub fn exe(&self) -> PathBuf {
        self.dir.join(EXE)
    }
}

fn is_build_output_dir(dir: &Path) -> bool {
    let leaf = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let parent = dir.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
    parent.eq_ignore_ascii_case("target") && (leaf.eq_ignore_ascii_case("debug") || leaf.eq_ignore_ascii_case("release"))
}

fn clean_version(tag: &str) -> Result<String, String> {
    let version = tag.trim().trim_start_matches(['v', 'V']);
    if version.is_empty() || version.len() > 32 || !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err("GitHub's release tag has an invalid version format".into());
    }
    Ok(version.to_string())
}

fn select_release_asset(
    assets: &[serde_json::Value],
    version: &str,
    mode: InstallMode,
) -> Result<(AssetKind, String, u64, Option<String>), String> {
    let find_asset = |file: &str| {
        assets
            .iter()
            .find(|a| a["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(file)))
            .and_then(|a| {
                Some((
                    a["name"].as_str()?.to_string(),
                    a["browser_download_url"].as_str()?.to_string(),
                    a["size"].as_u64().unwrap_or(0),
                ))
            })
    };
    let with_sum = |(actual_name, url, size): (String, String, u64), kind: AssetKind| {
        let sum_url = find_asset(&format!("{actual_name}.sha256")).map(|(_, u, _)| u);
        (kind, url, size, sum_url)
    };
    let installer_name = format!("RustCordSetup-{version}.exe");
    let standalone_names = [
        EXE.to_string(),
        format!("RustCord-{version}.exe"),
        format!("rustcord-{version}.exe"),
    ];

    match mode {
        InstallMode::Installed => {
            if let Some(hit) = find_asset(&installer_name) {
                return Ok(with_sum(hit, AssetKind::Installer));
            }
            for cand in &standalone_names {
                if let Some(hit) = find_asset(cand) {
                    return Ok(with_sum(hit, AssetKind::StandaloneExe));
                }
            }
        }
        InstallMode::Portable => {
            for cand in &standalone_names {
                if let Some(hit) = find_asset(cand) {
                    return Ok(with_sum(hit, AssetKind::StandaloneExe));
                }
            }
            if let Some(hit) = find_asset(&installer_name) {
                return Ok(with_sum(hit, AssetKind::Installer));
            }
        }
    }
    Err(format!("RustCord {version} has no Windows release binary yet"))
}

/// The background thread: `installed` is the running version, and the first
/// check comes after `first`.
fn run(
    status: &Mutex<Status>,
    wake: &Receiver<()>,
    ctx: &eframe::egui::Context,
    dir: &Path,
    mut installed: String,
    first: Duration,
    mode: InstallMode,
) {
    let set = |s: Status| {
        if let Ok(mut current) = status.lock() {
            *current = s;
        }
        ctx.request_repaint();
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .redirect(discord::http::https_only_redirects())
        .user_agent("RustCord")
        .build()
    else {
        return;
    };
    // The program the last update moved aside (it was running then).
    let _ = std::fs::remove_file(dir.join("rustcord.old"));
    let mut next = Instant::now() + first;
    loop {
        let asked = match wake.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(()) => true,
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if !asked {
            next = Instant::now() + EVERY;
            if !enabled() {
                continue;
            }
        }
        let ready = status.lock().ok().and_then(|s| if let Status::Ready(v) = &*s { Some(v.clone()) } else { None });
        set(Status::Checking);
        match runtime.block_on(update(&client, dir, &installed, mode, &set)) {
            Ok(Some(version)) => {
                log::info!("updater: RustCord {version} is ready and starts next time");
                installed = version.clone();
                set(Status::Ready(version));
            }
            // (An update that is ready stays ready.)
            Ok(None) => set(ready.map_or_else(|| Status::UpToDate(chrono::Local::now()), Status::Ready)),
            Err(e) => {
                log::warn!("updater: {e}");
                set(ready.map_or(Status::Failed(e), Status::Ready));
            }
        }
    }
}

/// Install the latest release if it is newer than `installed`: returns its version when applied.
async fn update(
    client: &reqwest::Client,
    dir: &Path,
    installed: &str,
    mode: InstallMode,
    set: &impl Fn(Status),
) -> Result<Option<String>, String> {
    let offline = |e: reqwest::Error| format!("Couldn't reach GitHub ({e})");
    let release: serde_json::Value = client
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(offline)?
        .json()
        .await
        .map_err(offline)?;
    let raw_tag = release["tag_name"].as_str().ok_or("GitHub's answer had no version in it")?;
    let version = clean_version(raw_tag)?;
    if !newer(&version, installed) {
        return Ok(None);
    }
    let assets = release["assets"].as_array().map(|v| v.as_slice()).unwrap_or(&[]);
    let (kind, url, size, sum_url) = select_release_asset(assets, &version, mode)?;
    if !url.starts_with(DOWNLOADS) || sum_url.as_ref().is_some_and(|u| !u.starts_with(DOWNLOADS)) {
        return Err(format!("RustCord {version}'s release isn't on RustCord's GitHub page"));
    }

    const MAX_SUM_BYTES: usize = 4096;
    const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;
    let failed = |e: reqwest::Error| format!("Couldn't download RustCord {version} ({})", e.without_url());

    let expected = if let Some(sum_url) = sum_url {
        let mut sum_resp = client.get(&sum_url).send().await.and_then(|r| r.error_for_status()).map_err(failed)?;
        let mut sum_bytes = Vec::new();
        while let Some(chunk) = sum_resp.chunk().await.map_err(failed)? {
            if sum_bytes.len().saturating_add(chunk.len()) > MAX_SUM_BYTES {
                return Err(format!("RustCord {version}'s checksum file is too large"));
            }
            sum_bytes.extend_from_slice(&chunk);
        }
        let sums = String::from_utf8(sum_bytes).map_err(|_| format!("RustCord {version}'s checksum file is unreadable"))?;
        let hash = sums
            .split_whitespace()
            .next()
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or(format!("RustCord {version}'s checksum file is unreadable"))?
            .to_ascii_lowercase();
        Some(hash)
    } else {
        None
    };

    log::info!("updater: downloading RustCord {version} ({kind:?})");
    // Use an unpredictable filename in a private staging subfolder to mitigate temp-file TOCTOU.
    let stage_dir = directories::ProjectDirs::from("dev", "RustCord", "RustCord")
        .map(|d| d.cache_dir().join("updates"))
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&stage_dir);
    let file = stage_dir.join(format!("RustCordUpdate-{version}-{:016x}.exe", rand::random::<u64>()));
    let mut response = client.get(&url).timeout(Duration::from_secs(30 * 60)).send().await.and_then(|r| r.error_for_status()).map_err(failed)?;
    let total = response.content_length().unwrap_or(size);
    if total > MAX_BINARY_BYTES {
        return Err(format!("RustCord {version}'s download exceeds the maximum allowed size"));
    }
    let downloaded = async {
        use sha2::Digest;
        use std::io::Write;
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&file).map_err(|e| format!("Couldn't save the download ({e})"))?;
        let mut hash = sha2::Sha256::new();
        let mut done = 0u64;
        let mut shown = u64::MAX;
        let mut magic = [0u8; 2];
        let mut magic_len = 0usize;
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            if magic_len < 2 {
                let take = (2 - magic_len).min(chunk.len());
                magic[magic_len..magic_len + take].copy_from_slice(&chunk[..take]);
                magic_len += take;
            }
            done = done.saturating_add(chunk.len() as u64);
            if done > MAX_BINARY_BYTES {
                return Err(format!("RustCord {version}'s download exceeds the maximum allowed size"));
            }
            out.write_all(&chunk).map_err(|e| format!("Couldn't save the download ({e})"))?;
            hash.update(&chunk);
            // (The page shows whole percents: no repaint for less.)
            let percent = done * 100 / total.max(1);
            if percent != shown {
                shown = percent;
                set(Status::Downloading { version: version.clone(), done, total });
            }
        }
        out.flush().map_err(|e| format!("Couldn't save the download ({e})"))?;
        if magic_len < 2 || &magic != b"MZ" {
            return Err(format!("RustCord {version}'s download is not a valid Windows executable"));
        }
        if let Some(expected) = expected {
            let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
            if got != expected {
                return Err(format!("RustCord {version}'s download was damaged (its checksum doesn't match)"));
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = downloaded {
        let _ = std::fs::remove_file(&file);
        return Err(e);
    }

    set(Status::Installing(version.clone()));
    log::info!("updater: installing RustCord {version}");
    match kind {
        AssetKind::Installer => {
            // The installer's silent mode: keeps shortcuts and settings,
            // and moves the running program aside instead of closing it.
            let mut setup = std::process::Command::new(&file);
            setup.arg("/S").arg("--dir").arg(dir);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                setup.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let result = setup.status();
            let _ = std::fs::remove_file(&file);
            match result {
                Ok(s) if s.success() => Ok(Some(version)),
                Ok(s) => Err(format!("RustCord {version}'s installer failed (exit code {})", s.code().unwrap_or(-1))),
                Err(e) => Err(format!("Couldn't start RustCord {version}'s installer ({e})")),
            }
        }
        AssetKind::StandaloneExe => {
            let staged = dir.join("rustcord.new");
            let copy_res = std::fs::copy(&file, &staged);
            let _ = std::fs::remove_file(&file);
            copy_res.map_err(|e| format!("Couldn't stage update next to rustcord.exe ({e})"))?;

            let target = dir.join(EXE);
            let old = dir.join("rustcord.old");
            let _ = std::fs::remove_file(&old);
            let moved_old = if target.exists() {
                match std::fs::rename(&target, &old) {
                    Ok(()) => true,
                    Err(e) => {
                        let _ = std::fs::remove_file(&staged);
                        return Err(format!("Couldn't move running rustcord.exe aside ({e})"));
                    }
                }
            } else {
                false
            };
            if let Err(e) = std::fs::rename(&staged, &target) {
                if moved_old {
                    let _ = std::fs::rename(&old, &target);
                }
                let _ = std::fs::remove_file(&staged);
                return Err(format!("Couldn't swap updated rustcord.exe into place ({e})"));
            }
            Ok(Some(version))
        }
    }
}

/// Is version `a` newer than `b`? ("0.10.0" is newer than "0.9.2".)
fn newer(a: &str, b: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|p| p.trim().parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (mut a, mut b) = (parts(a), parts(b));
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

#[cfg(windows)]
fn registry_names() -> (Vec<u16>, Vec<u16>) {
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    (wide("Software\\RustCord"), wide("AutoUpdate"))
}

/// Automatic updates are on (the installer's choice, or Settings').
#[cfg(windows)]
fn enabled() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let (key, name) = registry_names();
    let mut value = 1u32;
    let mut size = 4u32;
    // SAFETY: NUL-terminated names; a DWORD and its size in bytes.
    let read = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut value as *mut u32).cast(), &mut size) };
    read != 0 || value != 0
}

#[cfg(windows)]
fn set_enabled(on: bool) {
    use windows_sys::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD};
    let (key, name) = registry_names();
    let value = u32::from(on);
    // SAFETY: NUL-terminated names; a DWORD and its size in bytes.
    let written = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_DWORD, (&value as *const u32).cast(), 4) };
    if written != 0 {
        log::warn!("updater: couldn't save the setting (error {written})");
    }
}

#[cfg(not(windows))]
fn enabled() -> bool {
    false
}

#[cfg(not(windows))]
fn set_enabled(_on: bool) {}

#[cfg(test)]
mod tests {
    use super::{clean_version, is_build_output_dir, newer, select_release_asset, AssetKind, InstallMode};
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn versions_compare_by_number() {
        assert!(newer("0.4.39", "0.4.38"));
        assert!(newer("0.10.0", "0.9.2"));
        assert!(newer("1.0", "0.99.99"));
        assert!(!newer("0.4.38", "0.4.38"));
        assert!(!newer("0.4.38", "0.4.39"));
        assert!(!newer("0.4", "0.4.0"));
    }

    #[test]
    fn tag_cleaning_and_build_dir_detection() {
        assert_eq!(clean_version("v0.4.41").unwrap(), "0.4.41");
        assert_eq!(clean_version("V0.10.0").unwrap(), "0.10.0");
        assert!(clean_version("../evil").is_err());
        assert!(clean_version("").is_err());
        assert!(is_build_output_dir(Path::new(r"D:\DEV\projects\rustcord\target\release")));
        assert!(is_build_output_dir(Path::new(r"D:\DEV\projects\rustcord\target\debug")));
        assert!(!is_build_output_dir(Path::new(r"C:\Users\Test\Desktop\RustCord")));
    }

    #[test]
    fn selects_asset_by_mode_with_fallbacks() {
        let both = vec![
            json!({ "name": "RustCordSetup-0.4.41.exe", "browser_download_url": "https://example/setup.exe", "size": 100 }),
            json!({ "name": "RustCordSetup-0.4.41.exe.sha256", "browser_download_url": "https://example/setup.sha256", "size": 64 }),
            json!({ "name": "rustcord.exe", "browser_download_url": "https://example/rustcord.exe", "size": 200 }),
        ];
        let (kind, url, _, sum) = select_release_asset(&both, "0.4.41", InstallMode::Installed).unwrap();
        assert_eq!((kind, url.as_str(), sum.as_deref()), (AssetKind::Installer, "https://example/setup.exe", Some("https://example/setup.sha256")));

        let (kind, url, _, sum) = select_release_asset(&both, "0.4.41", InstallMode::Portable).unwrap();
        assert_eq!((kind, url.as_str(), sum), (AssetKind::StandaloneExe, "https://example/rustcord.exe", None));

        // Installed fallback to standalone exe if only rustcord.exe was uploaded.
        let exe_only = vec![json!({ "name": "RustCord-0.4.41.exe", "browser_download_url": "https://example/rc.exe", "size": 200 })];
        let (kind, _, _, _) = select_release_asset(&exe_only, "0.4.41", InstallMode::Installed).unwrap();
        assert_eq!(kind, AssetKind::StandaloneExe);
    }
}
