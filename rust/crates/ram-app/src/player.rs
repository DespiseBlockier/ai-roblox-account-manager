//! Launching the Roblox player and the optional temporary Roblox LIVE install.
//! Ported from TemporaryLivePlayer.cs / LivePlayerDownload.cs, including the temp-folder fix:
//! helpers such as RobloxCrashHandler that run from the install folder are stopped on close,
//! and orphaned `ram-live-player-*` folders from earlier sessions are removed at startup.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::LazyLock;
use std::time::Duration;

use md5::{Digest, Md5};
use ram_core::{target, Error, Result};
use regex::Regex;

const FOLDER_PREFIX: &str = "ram-live-player-";
const LOCK_NAME: &str = ".ram-in-use";
const VERSION_URL: &str = "https://clientsettingscdn.roblox.com/v2/client-version/WindowsPlayer/channel/LIVE";
const CDN: &str = "https://setup-aws.rbxcdn.com/";
pub const EXECUTABLE_NAME: &str = "RobloxPlayerBeta.exe";
const INSTALLER_NAME: &str = "RobloxPlayerInstaller.exe";
const MAX_DOWNLOAD: u64 = 2 * 1024 * 1024 * 1024;
const MAX_EXTRACTED: u64 = 4 * 1024 * 1024 * 1024;

const PACKAGE_FOLDERS: &[(&str, &str)] = &[
    ("RobloxApp.zip", ""),
    ("redist.zip", ""),
    ("shaders.zip", "shaders"),
    ("ssl.zip", "ssl"),
    ("WebView2.zip", ""),
    ("WebView2RuntimeInstaller.zip", "WebView2RuntimeInstaller"),
    ("content-avatar.zip", "content/avatar"),
    ("content-configs.zip", "content/configs"),
    ("content-fonts.zip", "content/fonts"),
    ("content-sky.zip", "content/sky"),
    ("content-sounds.zip", "content/sounds"),
    ("content-textures2.zip", "content/textures"),
    ("content-models.zip", "content/models"),
    ("content-platform-fonts.zip", "PlatformContent/pc/fonts"),
    ("content-platform-dictionaries.zip", "PlatformContent/pc/shared_compression_dictionaries"),
    ("content-terrain.zip", "PlatformContent/pc/terrain"),
    ("content-textures3.zip", "PlatformContent/pc/textures"),
    ("extracontent-luapackages.zip", "ExtraContent/LuaPackages"),
    ("extracontent-translations.zip", "ExtraContent/translations"),
    ("extracontent-models.zip", "ExtraContent/models"),
    ("extracontent-textures.zip", "ExtraContent/textures"),
    ("extracontent-places.zip", "ExtraContent/places"),
];

static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^version-[0-9a-f]{16}$").unwrap());
static MD5_HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]{32}$").unwrap());
static RESERVED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:CON|PRN|AUX|NUL|COM[1-9¹²³]|LPT[1-9¹²³])(?:\.|$)").unwrap());

/// Opens a `roblox-player:` URI with the installed player.
pub fn launch_installed(uri: &str) -> Result<()> {
    if !target::is_player_launch_uri(uri) {
        return Err(Error::user("Blocked an invalid Roblox launch request."));
    }
    open::that_detached(uri).map_err(|_| Error::user("Windows could not open Roblox. Install Roblox from roblox.com, then try again."))
}

#[derive(Default)]
pub struct LivePlayer {
    owned: Vec<PathBuf>,
    locks: Vec<(PathBuf, std::fs::File)>,
    players: Vec<Child>,
    installed: Option<PathBuf>,
}

fn temp_root() -> PathBuf {
    let t = std::env::temp_dir();
    std::path::absolute(&t).unwrap_or(t)
}

fn manifest_folder(name: &str) -> Option<&'static str> {
    PACKAGE_FOLDERS.iter().find(|(n, _)| *n == name).map(|(_, f)| *f)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Package {
    pub name: String,
    pub digest: String,
    pub download_bytes: u64,
    pub extracted_bytes: u64,
}

pub fn parse_manifest(manifest: &str) -> Result<Vec<Package>> {
    let lines: Vec<&str> = manifest.trim().split('\n').map(str::trim).collect();
    if lines.len() < 5 || lines[0] != "v0" || (lines.len() - 1) % 4 != 0 {
        return Err(Error::user("Roblox returned an unsupported LIVE player package manifest."));
    }
    let mut packages: Vec<Package> = Vec::new();
    for chunk in lines[1..].chunks(4) {
        let name = chunk[0];
        if name == INSTALLER_NAME {
            continue;
        }
        let packed = target::try_id(chunk[2]).map(|v| v as u64);
        let expanded = target::try_id(chunk[3]).map(|v| v as u64);
        let bad = manifest_folder(name).is_none()
            || packages.iter().any(|p| p.name == name)
            || !MD5_HEX.is_match(chunk[1])
            || !packed.is_some_and(|p| p <= MAX_DOWNLOAD)
            || !expanded.is_some_and(|e| e <= MAX_EXTRACTED);
        if bad {
            return Err(Error::user("Roblox returned an unsupported package in the LIVE player manifest."));
        }
        packages.push(Package { name: name.into(), digest: chunk[1].into(), download_bytes: packed.unwrap(), extracted_bytes: expanded.unwrap() });
    }
    if !packages.iter().any(|p| p.name == "RobloxApp.zip")
        || packages.iter().map(|p| p.download_bytes).sum::<u64>() > MAX_DOWNLOAD
        || packages.iter().map(|p| p.extracted_bytes).sum::<u64>() > MAX_EXTRACTED
    {
        return Err(Error::user("The Roblox LIVE player manifest is incomplete or exceeds the install size limit."));
    }
    Ok(packages)
}

fn extract(download: &Path, folder: &Path, size: u64, cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(download)?).map_err(|_| Error::user("A Roblox package could not be opened."))?;
    let total: u64 = (0..archive.len()).filter_map(|i| archive.by_index_raw(i).ok().map(|e| e.size())).sum();
    if archive.len() > 80_000 || total > size {
        return Err(Error::user("A Roblox archive exceeds its manifest size."));
    }
    for i in 0..archive.len() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Canceled);
        }
        let mut entry = archive.by_index(i).map_err(|_| Error::user("A Roblox package could not be read."))?;
        let mut name = entry.name().replace('\\', "/");
        let directory = name.ends_with('/');
        // Roblox content archives mark directories with a leading backslash, including the archive root.
        if directory && entry.size() == 0 && name.starts_with('/') {
            name = name[1..].to_string();
        }
        if directory && name.is_empty() {
            std::fs::create_dir_all(folder)?;
            continue;
        }
        let parts: Vec<&str> = name.trim_end_matches('/').split('/').collect();
        let invalid = parts.iter().any(|p| {
            p.is_empty() || p.ends_with('.') || p.ends_with(' ') || p.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c)) || RESERVED.is_match(p)
        });
        if invalid {
            return Err(Error::user("A Roblox package contained an invalid file path."));
        }
        let destination = parts.iter().fold(folder.to_path_buf(), |p, part| p.join(part));
        if directory {
            std::fs::create_dir_all(&destination)?;
            continue;
        }
        std::fs::create_dir_all(destination.parent().unwrap())?;
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&destination)?;
        let expected = entry.size();
        let copied = std::io::copy(&mut (&mut entry).take(expected + 1), &mut out)?;
        if copied != expected {
            return Err(Error::user("A Roblox package contained an incomplete file."));
        }
    }
    Ok(())
}

/// Downloads and verifies the current LIVE player into `folder`. Runs on the network runtime.
pub async fn download_live(
    folder: PathBuf,
    progress: impl Fn(String) + Send + Sync + 'static,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<String> {
    let client = ::reqwest::Client::builder()
        .redirect(::reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(Error::from)?;
    let text = async |url: String| -> Result<String> {
        let mut r = client.get(url).timeout(Duration::from_secs(45)).send().await.map_err(|_| Error::user("Could not reach Roblox's download service."))?;
        if !r.status().is_success() {
            return Err(Error::user("Roblox's download service is unavailable. Try again later."));
        }
        let mut buf = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(Error::from)? {
            buf.extend_from_slice(&chunk);
            if buf.len() > 64 * 1024 {
                return Err(Error::user("A Roblox download exceeded its expected size."));
            }
        }
        Ok(String::from_utf8_lossy(&buf).trim_start_matches('\u{feff}').to_string())
    };
    let release: serde_json::Value =
        serde_json::from_str(&text(VERSION_URL.into()).await?).map_err(|_| Error::user("Roblox returned an invalid LIVE player version."))?;
    let version = release.get("clientVersionUpload").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if !VERSION.is_match(&version) {
        return Err(Error::user("Roblox returned an invalid LIVE player version."));
    }
    let packages = parse_manifest(&text(format!("{CDN}{version}-rbxPkgManifest.txt")).await?)?;
    let download = folder.join(".package");
    let total: u64 = packages.iter().map(|p| p.download_bytes).sum();
    let mut completed = 0u64;
    for (i, package) in packages.iter().enumerate() {
        let status = format!("Installing Roblox LIVE ({}/{})", i + 1, packages.len());
        let mut response = client
            .get(format!("{CDN}{version}-{}", package.name))
            .timeout(Duration::from_secs(900))
            .send()
            .await
            .map_err(|_| Error::user("Could not download a Roblox package."))?;
        if !response.status().is_success() {
            return Err(Error::user("Could not download a Roblox package."));
        }
        if response.content_length().is_some_and(|l| l != package.download_bytes) {
            return Err(Error::user("A Roblox package did not match its download size."));
        }
        let mut out = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&download)?;
        let mut hasher = Md5::new();
        let mut copied = 0u64;
        let mut last = u64::MAX;
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::user("A Roblox package download was interrupted."))? {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::Canceled);
            }
            copied += chunk.len() as u64;
            if copied > package.download_bytes {
                return Err(Error::user("A Roblox download exceeded its expected size."));
            }
            hasher.update(&chunk);
            out.write_all(&chunk)?;
            let percent = (completed + copied) * 100 / total.max(1);
            if percent != last {
                last = percent;
                progress(format!("{status} · {percent}% downloaded"));
            }
        }
        drop(out);
        if copied != package.download_bytes {
            return Err(Error::user("A Roblox package download was incomplete."));
        }
        // The manifest uses MD5 for package integrity. Authenticode verifies the publisher separately.
        if !hex::encode(hasher.finalize()).eq_ignore_ascii_case(&package.digest) {
            return Err(Error::user("A Roblox package failed its manifest checksum."));
        }
        let sub = manifest_folder(&package.name).unwrap();
        let target = sub.split('/').filter(|s| !s.is_empty()).fold(folder.clone(), |p, s| p.join(s));
        let (from, size, flag) = (download.clone(), package.extracted_bytes, cancel.clone());
        tokio::task::spawn_blocking(move || extract(&from, &target, size, &flag)).await.map_err(|_| Error::Canceled)??;
        std::fs::remove_file(&download)?;
        completed += package.download_bytes;
    }
    let executable = folder.join(EXECUTABLE_NAME);
    progress("Verifying the Roblox publisher signature…".into());
    let signed = {
        let exe = executable.clone();
        tokio::task::spawn_blocking(move || exe.is_file() && crate::platform::is_signed_by_roblox(&exe)).await.unwrap_or(false)
    };
    if !signed {
        return Err(Error::user("Windows could not verify the Roblox Corporation signature on the downloaded player."));
    }
    std::fs::write(
        folder.join("AppSettings.xml"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Settings>\n  <ContentFolder>content</ContentFolder>\n  <BaseUrl>https://www.roblox.com</BaseUrl>\n</Settings>\n",
    )?;
    Ok(version)
}

impl LivePlayer {
    pub fn is_ready(&self) -> bool {
        self.installed.is_some()
    }

    /// Creates the session folder and holds its lock file open.
    pub fn begin_install(&mut self) -> Result<PathBuf> {
        let folder = temp_root().join(format!("{FOLDER_PREFIX}{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&folder)?;
        self.owned.push(folder.clone());
        let lock = std::fs::OpenOptions::new().write(true).create_new(true).open(folder.join(LOCK_NAME))?;
        self.locks.push((folder.clone(), lock));
        Ok(folder)
    }

    pub fn finish_install(&mut self, folder: PathBuf, result: &Result<String>) {
        if result.is_ok() {
            self.installed = Some(folder);
        } else {
            self.release_lock(&folder);
            if try_remove(&folder) {
                self.owned.retain(|f| f != &folder);
            }
        }
    }

    pub fn launch(&mut self, uri: &str) -> Result<()> {
        let Some(folder) = &self.installed else { return launch_installed(uri) };
        if !target::is_player_launch_uri(uri) {
            return Err(Error::user("Blocked an invalid Roblox launch request."));
        }
        let child = std::process::Command::new(folder.join(EXECUTABLE_NAME))
            .arg(uri)
            .current_dir(folder)
            .spawn()
            .map_err(|_| Error::user("Windows could not open the temporary LIVE player."))?;
        self.players.push(child);
        Ok(())
    }

    fn release_lock(&mut self, folder: &Path) {
        if let Some(i) = self.locks.iter().position(|(f, _)| f == folder) {
            self.locks.remove(i);
            let _ = std::fs::remove_file(folder.join(LOCK_NAME));
        }
    }

    /// Stops the players and every process running from the install folders, then deletes them.
    /// Never blocks closing: anything left is removed by the next startup sweep.
    pub fn remove(&mut self) {
        for p in &mut self.players {
            if matches!(p.try_wait(), Ok(None)) {
                let _ = p.kill();
            }
        }
        for p in &mut self.players {
            let _ = p.wait();
        }
        self.players.clear();
        self.installed = None;
        for folder in &self.owned {
            crate::platform::stop_processes_inside(folder);
        }
        let owned = self.owned.clone();
        for folder in &owned {
            self.release_lock(folder);
        }
        for _ in 0..5 {
            self.owned.retain(|f| !try_remove(f));
            if self.owned.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        self.owned.clear();
    }
}

impl Drop for LivePlayer {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Only deletes a folder created for this app, directly inside the temp folder, that is not a link.
fn try_remove(folder: &Path) -> bool {
    let temp = temp_root();
    let named = folder.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(FOLDER_PREFIX));
    if !named || folder.parent().map(|p| p.to_string_lossy().to_lowercase()) != Some(temp.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()) {
        return false;
    }
    match std::fs::symlink_metadata(folder) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(m) if !m.is_dir() || m.file_type().is_symlink() => false,
        Ok(_) => std::fs::remove_dir_all(folder).is_ok(),
    }
}

/// Removes LIVE folders an earlier session left behind. A folder still in use (lock file open or
/// Roblox running from it) cannot be renamed on Windows, so it is skipped.
pub fn remove_abandoned_folders() {
    let temp = temp_root();
    let Ok(entries) = std::fs::read_dir(&temp) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(FOLDER_PREFIX) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        let young = meta.created().ok().and_then(|c| c.elapsed().ok()).is_none_or(|age| age < Duration::from_secs(120));
        if young {
            continue;
        }
        let claimed = temp.join(format!("{FOLDER_PREFIX}abandoned-{}", uuid::Uuid::new_v4().simple()));
        if std::fs::rename(entry.path(), &claimed).is_ok() {
            try_remove(&claimed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_package_manifest() {
        let m = "v0\nRobloxApp.zip\n0123456789abcdef0123456789abcdef\n10\n20\nRobloxPlayerInstaller.exe\n0123456789abcdef0123456789abcdef\n5\n5\n";
        let p = parse_manifest(m).unwrap();
        assert_eq!(p.len(), 1);
        assert!(parse_manifest("v0\nevil.zip\n0123456789abcdef0123456789abcdef\n1\n1").is_err());
    }
}
