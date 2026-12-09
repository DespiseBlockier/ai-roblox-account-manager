//! Windows-only helpers: DPAPI, the per-PC browser-cache key, and the one-use update unlock token.
//! Formats match the C# app (Dpapi.cs, Vault.DeviceCacheKey, Vault.UpdateUnlock.cs).

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB};
use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows_sys::Win32::System::SystemInformation::{ComputerNameNetBIOS, GetComputerNameExW};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use zeroize::{Zeroize, Zeroizing};

use crate::error::{Error, Result};
use crate::models::AppState;
use crate::vault::Vault;

const CRYPTPROTECT_UI_FORBIDDEN: u32 = 1;
pub const UPDATE_TOKEN_NAME: &str = "unlock-once.dpapi";
const UNLOCK_ENTROPY: &[u8] = b"LocalAccountManager.UpdateUnlock.v1";
const UNLOCK_MAGIC: &[u8; 8] = b"RAMUL001";

fn transform(data: &[u8], entropy: &[u8], protect: bool) -> Result<Zeroizing<Vec<u8>>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let extra = CRYPT_INTEGER_BLOB { cbData: entropy.len() as u32, pbData: entropy.as_ptr() as *mut u8 };
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        let ok = if protect {
            CryptProtectData(&input, std::ptr::null(), &extra, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        } else {
            CryptUnprotectData(&input, std::ptr::null_mut(), &extra, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        };
        if ok == 0 {
            return Err(Error::Crypto);
        }
        let slice = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let result = Zeroizing::new(slice.to_vec());
        slice.zeroize();
        LocalFree(output.pbData as _);
        Ok(result)
    }
}

pub fn dpapi_protect(data: &[u8], entropy: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    transform(data, entropy, true)
}
pub fn dpapi_unprotect(data: &[u8], entropy: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    transform(data, entropy, false)
}

fn machine_name() -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        if GetComputerNameExW(ComputerNameNetBIOS, buf.as_mut_ptr(), &mut len) == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn user_sid() -> String {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return String::new();
        }
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        let mut buf = vec![0u8; needed as usize];
        let mut sid = String::new();
        if GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as _, needed, &mut needed) != 0 {
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) != 0 {
                let mut n = 0;
                while *text.add(n) != 0 {
                    n += 1;
                }
                sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
                LocalFree(text as _);
            }
        }
        CloseHandle(token);
        sid
    }
}

/// `BrowserData/<key>`: SHA-256(MachineName | user SID), first 24 upper-case hex digits.
pub fn device_cache_key() -> String {
    let digest = Sha256::digest(format!("{}|{}", machine_name(), user_sid()).as_bytes());
    hex::encode_upper(digest)[..24].to_string()
}

fn unlock_root_hash(vault_root: &Path, token: &Path) -> [u8; 32] {
    let root = std::path::absolute(vault_root).unwrap_or_else(|_| vault_root.to_path_buf());
    let root = root.to_string_lossy().trim_end_matches(['\\', '/']).to_uppercase();
    let token = std::path::absolute(token).unwrap_or_else(|_| token.to_path_buf()).to_string_lossy().to_uppercase();
    Sha256::digest(format!("{root}\n{token}").as_bytes()).into()
}

fn validate_token_path(app_root: &Path, path: &Path) -> Result<()> {
    let invalid = || Error::user("The one-use update unlock token is invalid or expired. Enter the master password normally.");
    let path = std::path::absolute(path)?;
    let folder = path.parent().ok_or_else(invalid)?;
    if path.file_name().and_then(|n| n.to_str()) != Some(UPDATE_TOKEN_NAME) || !crate::update::is_work_folder(&std::path::absolute(app_root)?, folder) {
        return Err(invalid());
    }
    crate::update::no_links(app_root, &path).map_err(|_| invalid())
}

/// Writes the one-use token holding the derived vault key (never the password), valid 5 minutes.
pub fn create_update_token(vault: &Vault, app_root: &Path, work: &Path) -> Result<Option<PathBuf>> {
    let Some((salt, key)) = vault.handoff_material() else { return Ok(None) };
    let path = work.join(UPDATE_TOKEN_NAME);
    validate_token_path(app_root, &path)?;
    let mut clear = Zeroizing::new(vec![0u8; 96]);
    clear[..8].copy_from_slice(UNLOCK_MAGIC);
    clear[8..16].copy_from_slice(&(chrono::Utc::now().timestamp() + 300).to_le_bytes());
    clear[16..48].copy_from_slice(&unlock_root_hash(vault.root(), &path));
    clear[48..64].copy_from_slice(&salt);
    clear[64..96].copy_from_slice(key.as_ref());
    let protected = dpapi_protect(&clear, UNLOCK_ENTROPY)?;
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
    f.write_all(&protected)?;
    f.sync_all()?;
    Ok(Some(path))
}

/// Consumes (deletes) the token, then unlocks the vault with its key.
pub fn unlock_update_token(vault: &mut Vault, app_root: &Path, token: &Path) -> Result<AppState> {
    let invalid = || Error::user("The one-use update unlock token is invalid or expired. Enter the master password normally.");
    validate_token_path(app_root, token)?;
    let bytes = std::fs::read(token)?;
    std::fs::remove_file(token)?;
    if bytes.is_empty() || bytes.len() > 4096 {
        return Err(invalid());
    }
    let clear = dpapi_unprotect(&bytes, UNLOCK_ENTROPY)?;
    let now = chrono::Utc::now().timestamp();
    if clear.len() != 96 || &clear[..8] != UNLOCK_MAGIC {
        return Err(invalid());
    }
    let expires = i64::from_le_bytes(clear[8..16].try_into().unwrap());
    if expires <= now || expires > now + 300 || !bool::from(clear[16..48].ct_eq(&unlock_root_hash(vault.root(), token))) {
        return Err(invalid());
    }
    let salt: [u8; 16] = clear[48..64].try_into().unwrap();
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&clear[64..96]);
    vault.unlock_with_key(salt, key)
}

pub fn delete_update_token(app_root: &Path, token: &Path) {
    if validate_token_path(app_root, token).is_ok() {
        let _ = std::fs::remove_file(token);
    }
}
