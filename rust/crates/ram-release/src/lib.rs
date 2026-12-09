//! Builds `RobloxAccountManager-X.Y.Z-win-x64.zip` exactly as Build-Release.ps1 lays it out, and
//! signs `update-manifest.json` the way scripts/ReleaseSigner does, so existing installs (C# or
//! Rust) accept the release through Check for updates.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use sha2::{Digest, Sha256};

pub const SIGNING_ENTROPY: &[u8] = b"AI-Roblox-Account-Manager.ReleaseSigning.v1";

pub const START_HERE: &str = "Roblox Account Manager - Portable

Extract this entire folder, then open RobloxAccountManager.exe.
Microsoft Edge WebView2 Runtime must be installed.
Guides, examples and licenses are in Docs. SHA256SUMS.txt lists the file checksums.
Create or unlock your vault on first launch. A master password is recommended.
No master password (Not recommended) stores passwords and cookies in readable form.
Anyone with an unprotected Data folder can access the saved accounts.
All account data is created in Data beside the EXE. Copy the ENTIRE folder to your USB.
Protected vaults use the same master password on another Windows PC; Roblox may require a fresh login.
Keep your master password safe. The app cannot recover it.
Optional authenticator-app unlock checks, with offline QR setup, are in Vault security.
Save recovery codes separately. Short passwords are accepted but are less secure.
Settings has optional automatic updates, off by default. Enabling it permits automatic restarts.
These local checks do not add independent offline encryption; see Docs/README.md.

This release starts empty. It contains no builder accounts, passwords, cookies or browser profiles.
Share the original ZIP, not your used folder containing Data.
Use Check for updates, then Update & restart to install a verified release.
";

pub type Error = Box<dyn std::error::Error>;

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Inputs for one release. `notices` are (file name, contents) placed in Docs/ThirdPartyNotices.
pub struct Package<'a> {
    pub version: &'a str,
    pub exe: &'a Path,
    pub readme: &'a Path,
    pub license: &'a Path,
    pub notice: &'a Path,
    pub example: &'a Path,
    pub notices: Vec<(String, Vec<u8>)>,
}

/// Writes the release ZIP into `out_dir` and returns its path.
pub fn package(p: &Package, out_dir: &Path) -> Result<PathBuf, Error> {
    ram_core::update::parse_version(p.version)?;
    let exe = fs::read(p.exe)?;
    if exe.get(..2) != Some(b"MZ") {
        return Err("The executable is not a Windows PE file.".into());
    }
    let mut files: Vec<(String, Vec<u8>)> = vec![
        (ram_core::update::EXE_NAME.into(), exe),
        ("START-HERE.txt".into(), START_HERE.replace('\n', "\r\n").into_bytes()),
        ("Docs/README.md".into(), fs::read(p.readme)?),
        ("Docs/LICENSE".into(), fs::read(p.license)?),
        ("Docs/NOTICE.md".into(), fs::read(p.notice)?),
        ("Docs/examples/join-group.js".into(), fs::read(p.example)?),
    ];
    for (name, bytes) in &p.notices {
        files.push((format!("Docs/ThirdPartyNotices/{name}"), bytes.clone()));
    }
    for (name, _) in &files {
        if !ram_core::update::allowed_file(name) {
            return Err(format!("{name} is not an allowed release file.").into());
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let sums: String = files.iter().map(|(name, bytes)| format!("{}  {}\r\n", digest(bytes), name.replace('/', "\\"))).collect();
    files.push(("SHA256SUMS.txt".into(), sums.into_bytes()));

    fs::create_dir_all(out_dir)?;
    let zip_path = out_dir.join(format!("RobloxAccountManager-{}-win-x64.zip", p.version));
    let temp = out_dir.join(format!(".{}.tmp", std::process::id()));
    {
        let mut zip = zip::ZipWriter::new(fs::File::create(&temp)?);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).unix_permissions(0o644);
        for (name, bytes) in &files {
            zip.start_file(format!("RobloxAccountManager/{name}"), options)?;
            zip.write_all(bytes)?;
        }
        zip.finish()?;
    }
    fs::rename(&temp, &zip_path)?;
    let zip_bytes = fs::read(&zip_path)?;
    let name = zip_path.file_name().unwrap().to_string_lossy();
    fs::write(out_dir.join(format!("{name}.sha256")), format!("{}  {name}\r\n", digest(&zip_bytes)))?;
    Ok(zip_path)
}

/// The manifest bytes exactly as ReleaseSigner serializes them.
pub fn manifest(zip: &Path, version: &str) -> Result<Vec<u8>, Error> {
    let file_name = zip.file_name().and_then(|n| n.to_str()).ok_or("Invalid release file name.")?;
    if ram_core::update::parse_version(version).is_err() || file_name != format!("RobloxAccountManager-{version}-win-x64.zip") {
        return Err("Release version/file mismatch.".into());
    }
    let bytes = fs::read(zip)?;
    let json = format!(
        "{{\"version\":{},\"fileName\":{},\"size\":{},\"sha256\":\"{}\"}}",
        serde_json::to_string(version)?,
        serde_json::to_string(file_name)?,
        bytes.len(),
        digest(&bytes)
    );
    Ok(json.into_bytes())
}

/// Signs the manifest (ECDSA P-256, SHA-256, IEEE P1363) with a PKCS#8 private key.
pub fn sign(pkcs8: &[u8], zip: &Path, version: &str, manifest_out: &Path, signature_out: &Path) -> Result<(), Error> {
    let key = SigningKey::from_pkcs8_der(pkcs8).map_err(|_| "The signing key is invalid.")?;
    let manifest = manifest(zip, version)?;
    let signature: Signature = key.sign(&manifest);
    fs::write(manifest_out, &manifest)?;
    fs::write(signature_out, signature.to_bytes())?;
    Ok(())
}
