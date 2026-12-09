//! Publisher-signed self-updates. Same trust model and release format as the C# app
//! (Updates.cs / UpdateInstaller.cs), so C# installs can update to the Rust build and vice versa:
//!
//! * GitHub `releases/latest` → `update-manifest.json` + `update-manifest.sig` (ECDSA P-256, SHA-256, IEEE P1363).
//! * `RobloxAccountManager-X.Y.Z-win-x64.zip` with a `RobloxAccountManager/` root, an allow-listed file set and
//!   `SHA256SUMS.txt`. Only application files and Docs are replaced; Data is never touched.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use regex::Regex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use url::Url;

use crate::error::{Error, Result};

pub const REPOSITORY: &str = "DespiseBlockier/ai-roblox-account-manager";
pub const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
pub const EXE_NAME: &str = "RobloxAccountManager.exe";
pub const PUBLIC_KEY: &[u8] = include_bytes!("../assets/UpdatePublicKey.bin");
pub const REQUIRED_FILES: &[&str] = &[EXE_NAME, "START-HERE.txt", "SHA256SUMS.txt", "Docs/README.md", "Docs/NOTICE.md", "Docs/LICENSE", "Docs/examples/join-group.js"];

static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$").unwrap());
static NOTICE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^Docs/ThirdPartyNotices/[A-Za-z0-9._-]+\.txt$").unwrap());
static WORK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-f0-9]{32}$").unwrap());

/// The running app's version (workspace version; must stay plain X.Y.Z for the updater).
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn parse_version(value: &str) -> Result<(u64, u64, u64)> {
    let c = VERSION.captures(value).filter(|_| value.len() <= 32).ok_or_else(|| Error::user("The update version is invalid."))?;
    let n = |i: usize| c[i].parse::<u64>().map_err(|_| Error::user("The update version is invalid."));
    Ok((n(1)?, n(2)?, n(3)?))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct UpdateManifest {
    pub version: String,
    #[serde(rename = "fileName")]
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug)]
pub struct SignedUpdate {
    pub manifest: UpdateManifest,
    pub bytes: Vec<u8>,
    pub signature: Vec<u8>,
    pub release_notes: String,
}

pub fn verify(bytes: &[u8], signature: &[u8], expected_version: &str, public_key: Option<&[u8]>) -> Result<SignedUpdate> {
    if bytes.is_empty() || bytes.len() > 4096 || signature.len() != 64 {
        return Err(Error::user("The update signature is missing or invalid."));
    }
    let key = VerifyingKey::from_public_key_der(public_key.unwrap_or(PUBLIC_KEY)).map_err(|_| Error::user("This build has no trusted update key."))?;
    let sig = Signature::from_slice(signature).map_err(|_| Error::user("The update signature is missing or invalid."))?;
    key.verify(bytes, &sig).map_err(|_| Error::user("Publisher signature verification failed. No update was installed."))?;
    let manifest: UpdateManifest = serde_json::from_slice(bytes).map_err(|_| Error::user("The signed update information is invalid."))?;
    parse_version(&manifest.version)?;
    let hex_ok = manifest.sha256.len() == 64 && manifest.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if manifest.version != expected_version
        || manifest.file_name != format!("RobloxAccountManager-{}-win-x64.zip", manifest.version)
        || manifest.size < 1
        || manifest.size > MAX_DOWNLOAD
        || !hex_ok
    {
        return Err(Error::user("The signed update does not match this release."));
    }
    Ok(SignedUpdate { manifest, bytes: bytes.to_vec(), signature: signature.to_vec(), release_notes: String::new() })
}

pub fn asset_url(version: &str, file: &str) -> Result<Url> {
    parse_version(version)?;
    if file != "update-manifest.json" && file != "update-manifest.sig" && file != format!("RobloxAccountManager-{version}-win-x64.zip") {
        return Err(Error::user("Invalid update asset."));
    }
    Ok(Url::parse(&format!("https://github.com/{REPOSITORY}/releases/download/v{version}/{file}")).unwrap())
}

pub fn allowed_url(url: &Url, redirect: bool) -> bool {
    let plain = url.scheme() == "https" && url.port().is_none() && url.username().is_empty() && url.password().is_none() && url.fragment().is_none();
    let host = url.host_str().unwrap_or("");
    plain
        && if redirect {
            host == "release-assets.githubusercontent.com" || host == "objects.githubusercontent.com"
        } else {
            host == "api.github.com" && url.path() == format!("/repos/{REPOSITORY}/releases/latest") && url.query().is_none()
                || host == "github.com" && url.path().starts_with(&format!("/{REPOSITORY}/releases/download/v")) && url.query().is_none()
        }
}

pub fn allowed_file(relative: &str) -> bool {
    REQUIRED_FILES.contains(&relative) || NOTICE.is_match(relative)
}

pub fn digest_file(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Rejects paths outside `root` and any symbolic link / junction along the way.
pub fn no_links(root: &Path, target: &Path) -> Result<()> {
    let root = std::path::absolute(root)?;
    let target = std::path::absolute(target)?;
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    let (r, t) = (lower(&root), lower(&target));
    let r = r.trim_end_matches(['/', '\\']).to_string();
    if t != r && !t.starts_with(&format!("{r}{}", std::path::MAIN_SEPARATOR)) {
        return Err(Error::user("The update path left its application folder."));
    }
    let mut current = Some(target.as_path());
    while let Some(p) = current {
        if let Ok(meta) = fs::symlink_metadata(p) {
            if is_reparse(&meta) {
                return Err(Error::user("Updates cannot use symbolic links or junctions. Use a normal local application folder."));
            }
        }
        current = p.parent();
    }
    Ok(())
}

#[cfg(windows)]
fn is_reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}
#[cfg(not(windows))]
fn is_reparse(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

pub struct UpdateClient {
    http: reqwest::Client,
    public_key: Option<Vec<u8>>,
}

impl UpdateClient {
    pub fn new(public_key: Option<Vec<u8>>) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(300))
            .user_agent(format!("AIRobloxAccountManager/{}", current_version()))
            .build()
            .expect("http client");
        Self { http, public_key }
    }

    async fn download(&self, mut url: Url, max: u64, mut sink: impl FnMut(&[u8], u64) -> Result<()>) -> Result<()> {
        let mut redirect = false;
        for _ in 0..4 {
            if !allowed_url(&url, redirect) {
                return Err(Error::user("An update download redirected to an untrusted location."));
            }
            let mut response = self.http.get(url.clone()).header("Accept", "application/vnd.github+json").send().await?;
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if url.host_str() == Some("api.github.com") {
                    return Err(Error::user("The update service unexpectedly redirected."));
                }
                let location = response.headers().get("location").and_then(|v| v.to_str().ok()).ok_or_else(|| Error::user("Invalid update redirect."))?;
                url = url.join(location).map_err(|_| Error::user("Invalid update redirect."))?;
                redirect = true;
                continue;
            }
            if status == 403 || status == 429 {
                return Err(Error::user("GitHub update checks are rate limited. Try again later."));
            }
            if !response.status().is_success() {
                return Err(Error::user("The update service is unavailable. Try again later."));
            }
            if response.content_length().is_some_and(|l| l > max) {
                return Err(Error::user("The update download exceeds its allowed size."));
            }
            let mut total = 0u64;
            while let Some(chunk) = response.chunk().await? {
                total += chunk.len() as u64;
                if total > max {
                    return Err(Error::user("The update download exceeds its allowed size."));
                }
                sink(&chunk, total)?;
            }
            return Ok(());
        }
        Err(Error::user("Too many update redirects."))
    }

    async fn bytes(&self, url: Url, max: u64) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.download(url, max, |c, _| {
            out.extend_from_slice(c);
            Ok(())
        })
        .await?;
        Ok(out)
    }

    /// Returns a verified newer stable release, or None when up to date.
    pub async fn check(&self, current: &str) -> Result<Option<SignedUpdate>> {
        let latest = Url::parse(&format!("https://api.github.com/repos/{REPOSITORY}/releases/latest")).unwrap();
        let metadata = tokio::time::timeout(Duration::from_secs(25), self.bytes(latest, 512 * 1024)).await.map_err(|_| Error::user("The update check timed out."))??;
        let root: serde_json::Value = serde_json::from_slice(&metadata).map_err(|_| Error::user("The release information is invalid."))?;
        if root.get("draft").and_then(|v| v.as_bool()) != Some(false) || root.get("prerelease").and_then(|v| v.as_bool()) != Some(false) {
            return Ok(None);
        }
        let tag = root.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
        let version = tag.strip_prefix('v').ok_or_else(|| Error::user("The release tag is invalid."))?;
        if parse_version(version)? <= parse_version(current)? {
            return Ok(None);
        }
        let bytes = self.bytes(asset_url(version, "update-manifest.json")?, 4096).await?;
        let signature = self.bytes(asset_url(version, "update-manifest.sig")?, 64).await?;
        let mut notes: String = root.get("body").and_then(|v| v.as_str()).unwrap_or("").into();
        if notes.chars().count() > 20000 {
            notes = notes.chars().take(20000).collect::<String>() + "\n\n(Release log truncated.)";
        }
        let mut update = verify(&bytes, &signature, version, self.public_key.as_deref())?;
        update.release_notes = notes;
        Ok(Some(update))
    }

    /// Downloads and verifies the release into `.updates/<id>`, returning that work folder.
    pub async fn prepare(&self, update: &SignedUpdate, app_root: &Path, mut progress: impl FnMut(f64)) -> Result<PathBuf> {
        let update = verify(&update.bytes, &update.signature, &update.manifest.version, self.public_key.as_deref())?;
        let root = std::path::absolute(app_root)?;
        let folder = root.join(".updates").join(uuid::Uuid::new_v4().simple().to_string());
        no_links(&root, &folder)?;
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("manifest.json"), &update.bytes)?;
        fs::write(folder.join("manifest.sig"), &update.signature)?;
        let zip = folder.join("release.zip");
        let mut out = fs::OpenOptions::new().write(true).create_new(true).open(&zip)?;
        let size = update.manifest.size;
        self.download(asset_url(&update.manifest.version, &update.manifest.file_name)?, size, |c, total| {
            out.write_all(c)?;
            progress(total as f64 / size as f64);
            Ok(())
        })
        .await?;
        out.sync_all()?;
        drop(out);
        extract_verified(&zip, &folder.join("preview"), &update, self.public_key.as_deref())?;
        Ok(folder)
    }
}

/// Verifies the ZIP against the signed manifest and its SHA256SUMS, extracting into `destination`.
/// Returns relative path → lowercase SHA-256.
pub fn extract_verified(archive: &Path, destination: &Path, update: &SignedUpdate, public_key: Option<&[u8]>) -> Result<Vec<(String, String)>> {
    let update = verify(&update.bytes, &update.signature, &update.manifest.version, public_key)?;
    if fs::metadata(archive)?.len() != update.manifest.size || digest_file(archive)? != update.manifest.sha256 {
        return Err(Error::user("The update ZIP failed SHA-256 verification. Nothing was installed."));
    }
    let mut zip = zip::ZipArchive::new(fs::File::open(archive)?).map_err(|_| Error::user("The update package layout is invalid."))?;
    if !(3..=128).contains(&zip.len()) || destination.exists() {
        return Err(Error::user("The update package layout is invalid."));
    }
    let mut files: Vec<(String, usize, u64)> = Vec::new();
    let mut total = 0u64;
    for i in 0..zip.len() {
        let entry = zip.by_index_raw(i).map_err(|_| Error::user("Unsafe entry in the update ZIP."))?;
        let name = entry.name().replace('\\', "/");
        let unix_mode = entry.unix_mode().unwrap_or(0);
        if !name.starts_with("RobloxAccountManager/") || name.chars().any(char::is_control) || unix_mode & 0o170000 == 0o120000 {
            return Err(Error::user("Unsafe entry in the update ZIP."));
        }
        let relative = name["RobloxAccountManager/".len()..].to_string();
        if relative.split('/').any(|p| p == "." || p == ".." || p.contains(':')) {
            return Err(Error::user("Unsafe update path."));
        }
        if name.ends_with('/') {
            if !matches!(relative.as_str(), "" | "Docs/" | "Docs/ThirdPartyNotices/" | "Docs/examples/") {
                return Err(Error::user("Unexpected folder in the update ZIP."));
            }
            continue;
        }
        let size = entry.size();
        if !allowed_file(&relative) || files.iter().any(|(r, _, _)| r.eq_ignore_ascii_case(&relative)) || size < 1 || size > MAX_DOWNLOAD {
            return Err(Error::user("Unexpected file in the update ZIP."));
        }
        total += size;
        if total > 768 * 1024 * 1024 {
            return Err(Error::user("The extracted update is too large."));
        }
        files.push((relative, i, size));
    }
    if !REQUIRED_FILES.iter().all(|f| files.iter().any(|(r, _, _)| r.eq_ignore_ascii_case(f))) {
        return Err(Error::user("The update package is incomplete."));
    }
    let mut hashes = Vec::new();
    for (relative, index, size) in &files {
        let path = destination.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        fs::create_dir_all(path.parent().unwrap())?;
        no_links(destination, &path)?;
        let mut entry = zip.by_index(*index).map_err(|_| Error::user("Unsafe entry in the update ZIP."))?;
        let mut out = fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        let copied = std::io::copy(&mut (&mut entry).take(size + 1), &mut out)?;
        if copied != *size {
            return Err(Error::user("The update entry is truncated or exceeded its declared size."));
        }
        out.sync_all()?;
        hashes.push((relative.clone(), digest_file(&path)?));
    }
    let mut head = [0u8; 2];
    fs::File::open(destination.join(EXE_NAME))?.read_exact(&mut head)?;
    if &head != b"MZ" {
        return Err(Error::user("The update executable is invalid."));
    }
    let sums = fs::read_to_string(destination.join("SHA256SUMS.txt"))?;
    let mut checked = std::collections::HashSet::new();
    for line in sums.trim_start_matches('\u{feff}').lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let (digest, name) = line.split_once("  ").ok_or_else(|| Error::user("An update file failed checksum verification."))?;
        let name = name.replace('\\', "/");
        let known = hashes.iter().find(|(r, _)| r.eq_ignore_ascii_case(&name)).map(|(_, d)| d.as_str());
        if !checked.insert(name.to_lowercase()) || known != Some(digest) {
            return Err(Error::user("An update file failed checksum verification."));
        }
    }
    let expected: std::collections::HashSet<String> =
        hashes.iter().filter(|(r, _)| r != "SHA256SUMS.txt").map(|(r, _)| r.to_lowercase()).collect();
    if checked != expected {
        return Err(Error::user("The update checksum list is incomplete."));
    }
    Ok(hashes)
}

/// Copies verified files over the app folder (the EXE last), with rollback from `backup`.
pub fn apply_payload(payload: &Path, root: &Path, backup: &Path, hashes: &[(String, String)]) -> Result<()> {
    let mut ordered: Vec<&(String, String)> = hashes.iter().collect();
    ordered.sort_by(|a, b| (a.0 == EXE_NAME).cmp(&(b.0 == EXE_NAME)).then(a.0.cmp(&b.0)));
    let mut changed: Vec<(String, bool)> = Vec::new();
    let result = (|| -> Result<()> {
        for (name, hash) in ordered {
            if !allowed_file(name) {
                return Err(Error::user("Blocked an unexpected installation file."));
            }
            let rel = name.replace('/', std::path::MAIN_SEPARATOR_STR);
            let (source, target, old) = (payload.join(&rel), root.join(&rel), backup.join(&rel));
            no_links(payload, &source)?;
            no_links(root, &target)?;
            no_links(backup, &old)?;
            let existed = target.exists();
            if existed {
                fs::create_dir_all(old.parent().unwrap())?;
                fs::copy(&target, &old)?;
            }
            fs::create_dir_all(target.parent().unwrap())?;
            let temp = PathBuf::from(format!("{}.{}.update-tmp", target.display(), uuid::Uuid::new_v4().simple()));
            let r = (|| -> Result<()> {
                fs::copy(&source, &temp)?;
                replace_verified(&temp, &target, hash, name == EXE_NAME)
            })();
            let _ = fs::remove_file(&temp);
            r?;
            changed.push((name.clone(), existed));
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut restored = true;
        for (name, existed) in changed.iter().rev() {
            let rel = name.replace('/', std::path::MAIN_SEPARATOR_STR);
            let r = if *existed { fs::copy(backup.join(&rel), root.join(&rel)).map(|_| ()) } else { fs::remove_file(root.join(&rel)) };
            restored &= r.is_ok();
        }
        if !restored {
            return Err(Error::user("The update failed and rollback was incomplete. Keep the backup folder under .updates and restore the previous app files. Your Data folder was not changed."));
        }
        let detail = match &error {
            Error::Io(e) => e.raw_os_error().map(|c| format!(" (Windows file error {c})")).unwrap_or_default(),
            _ => String::new(),
        };
        return Err(Error::user(format!("The update failed{detail}. Previous app files were restored; your Data folder was not changed.")));
    }
    Ok(())
}

fn replace_verified(temp: &Path, target: &Path, hash: &str, executable: bool) -> Result<()> {
    let mut attempt = 0;
    loop {
        if digest_file(temp)? != hash {
            return Err(Error::user("A staged update file changed. Installation was stopped."));
        }
        match fs::rename(temp, target) {
            Ok(()) => return Ok(()),
            // Windows can keep an image/sharing lock briefly after the old process exits.
            Err(e) if executable && attempt < 24 && matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

pub fn is_work_folder(root: &Path, work: &Path) -> bool {
    work.parent().is_some_and(|p| p.to_string_lossy().eq_ignore_ascii_case(&root.join(".updates").to_string_lossy()))
        && work.file_name().is_some_and(|n| WORK.is_match(&n.to_string_lossy()))
}

/// After a successful update, remove the downloaded ZIP and helper copy, keeping recovery backups.
pub fn cleanup_completed(root: &Path) {
    let parent = root.join(".updates");
    if no_links(root, &parent).is_err() {
        return;
    }
    let Ok(dirs) = fs::read_dir(&parent) else { return };
    for dir in dirs.flatten() {
        let folder = dir.path();
        if !is_work_folder(root, &folder) || !folder.join("completed").exists() {
            continue;
        }
        for name in ["release.zip", "Updater.exe"] {
            let p = folder.join(name);
            if no_links(root, &p).is_ok() {
                let _ = fs::remove_file(p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{signature::Signer, SigningKey};
    use p256::pkcs8::EncodePublicKey;

    fn signed(version: &str, zip: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let key = SigningKey::random(&mut rand::thread_rng());
        let public = key.verifying_key().to_public_key_der().unwrap().as_bytes().to_vec();
        let manifest = serde_json::to_vec(&serde_json::json!({
            "version": version, "fileName": format!("RobloxAccountManager-{version}-win-x64.zip"),
            "size": zip.len(), "sha256": hex::encode(Sha256::digest(zip))
        }))
        .unwrap();
        let sig: Signature = key.sign(&manifest);
        (manifest, sig.to_bytes().to_vec(), public)
    }

    fn package() -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut w = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        let mut sums = String::new();
        for f in REQUIRED_FILES.iter().filter(|f| **f != "SHA256SUMS.txt") {
            let body: Vec<u8> = if *f == EXE_NAME { b"MZ-rust".to_vec() } else { f.as_bytes().to_vec() };
            sums += &format!("{}  {}\n", hex::encode(Sha256::digest(&body)), f);
            w.start_file(format!("RobloxAccountManager/{f}"), opts).unwrap();
            w.write_all(&body).unwrap();
        }
        w.start_file("RobloxAccountManager/SHA256SUMS.txt", opts).unwrap();
        w.write_all(sums.as_bytes()).unwrap();
        w.finish().unwrap();
        buf.into_inner()
    }

    #[test]
    fn verifies_signed_release_and_installs() {
        let zip = package();
        let (manifest, sig, public) = signed("2.0.0", &zip);
        let update = verify(&manifest, &sig, "2.0.0", Some(&public)).unwrap();
        assert!(verify(&manifest, &sig, "2.0.1", Some(&public)).is_err());
        let mut bad = sig.clone();
        bad[0] ^= 1;
        assert!(verify(&manifest, &bad, "2.0.0", Some(&public)).is_err());

        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("release.zip");
        fs::write(&archive, &zip).unwrap();
        let payload = dir.path().join("payload");
        let hashes = extract_verified(&archive, &payload, &update, Some(&public)).unwrap();
        let app = dir.path().join("app");
        fs::create_dir_all(app.join("Data")).unwrap();
        fs::write(app.join(EXE_NAME), b"MZ-old").unwrap();
        fs::write(app.join("Data/accounts.vault"), b"keep").unwrap();
        apply_payload(&payload, &app, &dir.path().join("backup"), &hashes).unwrap();
        assert_eq!(fs::read(app.join(EXE_NAME)).unwrap(), b"MZ-rust");
        assert_eq!(fs::read(app.join("Data/accounts.vault")).unwrap(), b"keep");
        assert_eq!(fs::read(dir.path().join("backup").join(EXE_NAME)).unwrap(), b"MZ-old");
    }

    #[test]
    fn embedded_key_and_urls() {
        assert!(VerifyingKey::from_public_key_der(PUBLIC_KEY).is_ok());
        assert!(parse_version(current_version()).is_ok());
        assert!(parse_version("1.17.3").unwrap() < parse_version("2.0.0").unwrap());
        assert!(allowed_url(&asset_url("2.0.0", "update-manifest.json").unwrap(), false));
        assert!(!allowed_url(&Url::parse("https://evil.example/x").unwrap(), true));
    }
}
