//! The portable encrypted vault. Byte-compatible with the C# app's `accounts.vault`:
//!
//! * `RAMPV003` / `RAM2F005` (authenticator-enabled): magic(8) ‖ salt(16) ‖ nonce(12) ‖ tag(16) ‖ AES-256-GCM ciphertext,
//!   key = PBKDF2-HMAC-SHA256(UTF-8 password, salt, 600 000, 32), associated data = magic.
//! * `RAMNP004`: magic(8) ‖ plaintext JSON (No master password mode).
//! * `RAMLAY01`: password-encrypted layout export (same layout as RAMPV003).
//! * Anything else: the legacy Windows-bound DPAPI vault (conversion only).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use chrono::Utc;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::error::{Error, Result};
use crate::models::{Account, AppState, GameBookmark, VaultAuthentication};
use crate::{email, status, target, totp};

pub const BACKUP_MAGIC: &[u8; 8] = b"RAMLAY01";
pub const PORTABLE_MAGIC: &[u8; 8] = b"RAMPV003";
pub const AUTHENTICATED_MAGIC: &[u8; 8] = b"RAM2F005";
pub const UNPROTECTED_MAGIC: &[u8; 8] = b"RAMNP004";
pub const LEGACY_ENTROPY: &[u8] = b"LocalAccountManager.Metadata.v1";
const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const ITERATIONS: u32 = 600_000;
const HEADER: usize = 52;

type Key = Zeroizing<[u8; 32]>;

pub fn derive_key(password: &str, salt: &[u8]) -> Key {
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, ITERATIONS, key.as_mut());
    key
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rand::thread_rng().fill_bytes(&mut b);
    b
}

fn seal(magic: &[u8; 8], key: &[u8; 32], salt: &[u8; 16], clear: &[u8]) -> Vec<u8> {
    let nonce: [u8; 12] = random();
    let cipher = Aes256Gcm::new(key.into());
    let sealed = cipher.encrypt(&Nonce::from(nonce), Payload { msg: clear, aad: magic }).expect("encrypt");
    let (body, tag) = sealed.split_at(sealed.len() - 16);
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    out
}

fn open(data: &[u8], key: &[u8; 32]) -> Result<Zeroizing<Vec<u8>>> {
    if data.len() < HEADER + 1 {
        return Err(Error::Crypto);
    }
    let mut joined = Vec::with_capacity(data.len() - 36);
    joined.extend_from_slice(&data[HEADER..]);
    joined.extend_from_slice(&data[36..52]);
    let cipher = Aes256Gcm::new(key.into());
    let clear = cipher
        .decrypt(&Nonce::from(<[u8; 12]>::try_from(&data[24..36]).unwrap()), Payload { msg: &joined, aad: &data[..8] })
        .map_err(|_| Error::Crypto)?;
    Ok(Zeroizing::new(clear))
}

fn has_authentication_header(d: &[u8]) -> bool {
    d.len() >= 53 && &d[..8] == AUTHENTICATED_MAGIC
}
fn has_portable_header(d: &[u8]) -> bool {
    d.len() >= 53 && (&d[..8] == PORTABLE_MAGIC || has_authentication_header(d))
}
fn has_unprotected_header(d: &[u8]) -> bool {
    d.len() > 8 && &d[..8] == UNPROTECTED_MAGIC
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    if meta.len() as usize > MAX_BYTES + 2048 {
        return Err(Error::user("The data file is too large."));
    }
    Ok(fs::read(path)?)
}

/// Writes through a flushed temporary file, optionally keeping the old file as `previous`.
pub fn write_atomic(file: &Path, bytes: &[u8], previous: Option<&Path>) -> Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = PathBuf::from(format!("{}.{}.tmp", file.display(), uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<()> {
        {
            let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        if let Some(prev) = previous {
            if file.exists() {
                fs::copy(file, prev)?;
            }
        }
        fs::rename(&temp, file)?;
        Ok(())
    })();
    let _ = fs::remove_file(&temp);
    result
}

fn text(t: &str, max: usize) -> bool {
    t.encode_utf16().count() <= max && !t.contains('\0')
}

pub fn validate(state: &AppState) -> Result<()> {
    totp::validate(&state.authentication)?;
    email::validate_settings(&state.gmail)?;
    if !(1..=3).contains(&state.version) || state.accounts.len() > 2000 || state.favorites.len() > 2000 || state.recent.len() > 30 {
        return Err(Error::user("The data file has an unsupported format or exceeds the account limit."));
    }
    let mut ids = std::collections::HashSet::new();
    for a in &state.accounts {
        let invalid = a.id.is_nil()
            || !ids.insert(a.id)
            || a.user_id < 0
            || !text(&a.username, 100)
            || !text(&a.display_name, 100)
            || !text(&a.alias, 80)
            || !text(&a.group, 80)
            || !text(&a.notes, 4000)
            || !text(&a.saved_target, 4096)
            || !text(&a.saved_job, 40)
            || !text(&a.saved_password, 1024)
            || !text(&a.session_cookie, 20000)
            || a.session_cookie.chars().any(|c| c.is_control() || c == ';')
            || !status::age_group_is_valid(&a.age_group)
            || !text(&a.email_address, 254)
            || a.robux_balance.is_some_and(|b| b < 0);
        if invalid {
            return Err(Error::user("The account data is invalid."));
        }
        if !a.email_address.is_empty() {
            email::normalize(&a.email_address)?;
        }
        if let Some(mailbox) = a.gmail_connection_id {
            if !state.gmail.connections.iter().any(|c| c.id == mailbox) {
                return Err(Error::user("An account refers to a missing Gmail connection."));
            }
        }
        if let Some(r) = &a.restriction {
            if !text(&r.reason, 4000) || matches!((r.began, r.ends), (Some(s), Some(e)) if e < s) {
                return Err(Error::user("The saved moderation data is invalid."));
            }
        }
    }
    for g in state.favorites.iter().chain(&state.recent) {
        if !text(&g.name, 100) || !text(&g.target, 4096) || !text(&g.job, 40) {
            return Err(Error::user("The game data is invalid."));
        }
        target::GameTarget::parse(&g.target)?;
        target::validate_job(&g.job)?;
    }
    Ok(())
}

fn deserialize(bytes: &[u8]) -> Result<AppState> {
    let mut state: AppState =
        serde_json::from_slice(bytes).map_err(|_| Error::user("The saved data is invalid. The original file has been preserved."))?;
    validate(&state)?;
    // Older apps must not discard Gmail tokens.
    state.version = if state.uses_gmail() || state.version == 3 { 3 } else { 2 };
    Ok(state)
}

fn serialize(state: &AppState) -> Result<Zeroizing<Vec<u8>>> {
    let clear = Zeroizing::new(serde_json::to_vec(state).map_err(|_| Error::user("Could not serialize the vault."))?);
    if clear.len() > MAX_BYTES {
        return Err(Error::user("The account database is too large."));
    }
    Ok(clear)
}

fn open_portable(data: &[u8], key: &[u8; 32]) -> Result<Zeroizing<Vec<u8>>> {
    if !has_portable_header(data) {
        return Err(Error::user("The portable vault header is invalid. The file has been preserved."));
    }
    let clear = open(data, key)?;
    let state = deserialize(&clear)?;
    if state.authentication.enabled != has_authentication_header(data) {
        return Err(Error::user("The vault authentication header does not match its settings."));
    }
    Ok(clear)
}

struct PendingUnlock {
    key: Key,
    salt: [u8; 16],
    state: AppState,
    file_hash: [u8; 32],
    created: chrono::DateTime<Utc>,
    attempts: u32,
}

/// The unlocked vault session. Holds the derived key (never the password).
pub struct Vault {
    root: PathBuf,
    key: Option<Key>,
    salt: Option<[u8; 16]>,
    unprotected: bool,
    pending: Option<PendingUnlock>,
    active_authentication: Option<String>,
}

impl Drop for Vault {
    fn drop(&mut self) {
        self.lock();
    }
}

impl Vault {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let root = std::path::absolute(&root).unwrap_or(root);
        Self { root, key: None, salt: None, unprotected: false, pending: None, active_authentication: None }
    }

    /// `Data` beside the executable.
    pub fn default_root(application_folder: &Path) -> PathBuf {
        application_folder.join("Data")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn file_path(&self) -> PathBuf {
        self.root.join("accounts.vault")
    }
    pub fn previous_path(&self) -> PathBuf {
        self.root.join("accounts.vault.previous")
    }
    /// WebView2 user data folder for this PC / Windows user.
    pub fn browser_root(&self, device_key: &str) -> PathBuf {
        self.root.join("BrowserData").join(device_key)
    }
    pub fn exists(&self) -> bool {
        self.file_path().is_file()
    }
    pub fn is_unlocked(&self) -> bool {
        self.key.is_some() || self.unprotected
    }
    pub fn uses_master_password(&self) -> bool {
        !self.unprotected
    }
    pub fn has_pending_second_factor(&self) -> bool {
        self.pending.is_some()
    }
    fn head(&self) -> Option<Vec<u8>> {
        read_bounded(&self.file_path()).ok()
    }
    pub fn is_passwordless(&self) -> bool {
        self.head().is_some_and(|d| has_unprotected_header(&d))
    }
    pub fn is_portable(&self) -> bool {
        self.head().is_some_and(|d| has_portable_header(&d) || has_unprotected_header(&d))
    }
    pub fn requires_second_factor(&self) -> bool {
        self.head().is_some_and(|d| has_authentication_header(&d))
    }
    /// An existing vault that is neither portable nor passwordless: the old DPAPI format.
    pub fn is_legacy(&self) -> bool {
        self.exists() && !self.is_portable()
    }

    pub fn lock(&mut self) {
        self.key = None;
        if let Some(s) = self.salt.as_mut() {
            s.zeroize();
        }
        self.salt = None;
        self.unprotected = false;
        self.pending = None;
        self.active_authentication = None;
    }

    fn remember_authentication(&mut self, state: &AppState) {
        self.active_authentication = serde_json::to_string(&state.authentication).ok();
    }
    fn check_authentication_unchanged(&self, state: &AppState) -> Result<()> {
        if self.active_authentication != serde_json::to_string(&state.authentication).ok() {
            return Err(Error::user("Change authenticator settings through Vault security."));
        }
        Ok(())
    }
    fn require_unlocked(&self) -> Result<()> {
        if self.is_unlocked() { Ok(()) } else { Err(Error::user("Open the portable vault first.")) }
    }

    pub fn unlock(&mut self, password: &str, convert_legacy: bool, second_factor: Option<&str>) -> Result<AppState> {
        let len = password.encode_utf16().count();
        if !(1..=1024).contains(&len) {
            return Err(Error::user("Enter a master password of 1–1024 characters, or choose No master password."));
        }
        self.lock();
        let data = if self.exists() { Some(read_bounded(&self.file_path())?) } else { None };
        if data.as_deref().is_some_and(has_unprotected_header) {
            return Err(Error::user("This vault has no master password. Reopen the manager to load it."));
        }
        let portable = data.as_deref().is_some_and(has_portable_header);
        if data.is_some() && !portable && !convert_legacy {
            return Err(Error::user("This vault uses the old Windows-bound format. Choose conversion on its original PC."));
        }
        let salt: [u8; 16] = if portable { data.as_ref().unwrap()[8..24].try_into().unwrap() } else { random() };
        let key = derive_key(password, &salt);
        let state = if portable {
            let clear = open_portable(data.as_ref().unwrap(), &key)?;
            deserialize(&clear)?
        } else if let Some(_) = &data {
            read_legacy_windows(&self.file_path())?
        } else {
            AppState::default()
        };
        if state.authentication.enabled {
            let file_hash: [u8; 32] = Sha256::digest(data.as_ref().unwrap()).into();
            self.pending = Some(PendingUnlock { key, salt, state, file_hash, created: Utc::now(), attempts: 0 });
            return match second_factor.filter(|c| !c.trim().is_empty()) {
                Some(code) => self.complete_second_factor(code),
                None => Err(Error::SecondFactorRequired),
            };
        }
        self.key = Some(key);
        self.salt = Some(salt);
        self.remember_authentication(&state);
        Ok(state)
    }

    pub fn complete_second_factor(&mut self, code: &str) -> Result<AppState> {
        let mut pending = self.pending.take().ok_or_else(|| Error::user("Enter the master password again."))?;
        let current: [u8; 32] = Sha256::digest(read_bounded(&self.file_path())?).into();
        if Utc::now() - pending.created > chrono::Duration::minutes(2)
            || pending.attempts >= 5
            || !bool::from(pending.file_hash.ct_eq(&current))
        {
            return Err(Error::user("The unlock attempt expired or the vault changed. Enter the master password again."));
        }
        pending.attempts += 1;
        let accepted = match accept_factor(&pending.state.authentication, code) {
            Ok(a) => a,
            Err(e) => {
                if pending.attempts < 5 {
                    self.pending = Some(pending);
                }
                return Err(e);
            }
        };
        let previous = std::mem::replace(&mut pending.state.authentication, accepted);
        if let Err(e) = self.write_snapshots(&pending.state, &pending.key, &pending.salt) {
            pending.state.authentication = previous;
            self.pending = Some(pending);
            return Err(e);
        }
        self.key = Some(pending.key);
        self.salt = Some(pending.salt);
        self.remember_authentication(&pending.state);
        Ok(pending.state)
    }

    pub fn unlock_without_password(&mut self, convert_legacy: bool) -> Result<AppState> {
        self.lock();
        let data = if self.exists() { Some(read_bounded(&self.file_path())?) } else { None };
        if data.as_deref().is_some_and(has_portable_header) {
            return Err(Error::user("Enter the current master password before removing protection."));
        }
        let state = match &data {
            None => AppState::default(),
            Some(d) if has_unprotected_header(d) => deserialize(&d[8..])?,
            Some(_) if convert_legacy => read_legacy_windows(&self.file_path())?,
            Some(_) => return Err(Error::user("Choose explicit conversion for this older vault.")),
        };
        if state.authentication.enabled {
            return Err(Error::user("Authenticator protection requires an encrypted vault."));
        }
        self.unprotected = true;
        self.remember_authentication(&state);
        Ok(state)
    }

    pub fn load(&self) -> Result<AppState> {
        self.require_unlocked()?;
        if !self.exists() {
            return Ok(AppState::default());
        }
        let data = read_bounded(&self.file_path())?;
        if self.unprotected {
            if !has_unprotected_header(&data) {
                return Err(Error::user("The vault protection changed. Reopen the manager."));
            }
            return deserialize(&data[8..]);
        }
        if !has_portable_header(&data) || self.salt.as_ref().map(|s| &s[..]) != Some(&data[8..24]) {
            return Err(Error::user("The vault format or encryption salt changed. Reopen the manager to unlock it again."));
        }
        let clear = open_portable(&data, self.key.as_ref().unwrap())?;
        deserialize(&clear)
    }

    fn encode(clear: &[u8], key: Option<&[u8; 32]>, salt: Option<&[u8; 16]>, authenticated: bool) -> Zeroizing<Vec<u8>> {
        match (key, salt) {
            (Some(k), Some(s)) => Zeroizing::new(seal(if authenticated { AUTHENTICATED_MAGIC } else { PORTABLE_MAGIC }, k, s, clear)),
            _ => {
                let mut v = Vec::with_capacity(8 + clear.len());
                v.extend_from_slice(UNPROTECTED_MAGIC);
                v.extend_from_slice(clear);
                Zeroizing::new(v)
            }
        }
    }

    pub fn save(&self, state: &mut AppState) -> Result<()> {
        self.require_unlocked()?;
        if !(2..=3).contains(&state.version) {
            return Err(Error::user("The account database must be migrated before saving."));
        }
        validate(state)?;
        if state.uses_gmail() {
            state.version = 3;
        }
        self.check_authentication_unchanged(state)?;
        let clear = serialize(state)?;
        let stored = Self::encode(&clear, self.key.as_deref(), self.salt.as_ref(), state.authentication.enabled);
        write_atomic(&self.file_path(), &stored, Some(&self.previous_path()))
    }

    /// Sets (`Some`) or removes (`None`) the master password. Requires the current password when one is set.
    pub fn change_protection(&mut self, state: &mut AppState, new_password: Option<&str>, current_password: &str, second_factor: &str) -> Result<()> {
        self.require_unlocked()?;
        if let Some(p) = new_password {
            if !(1..=1024).contains(&p.encode_utf16().count()) {
                return Err(Error::user("Enter a master password of 1–1024 characters, or choose No master password."));
            }
        }
        validate(state)?;
        if state.uses_gmail() {
            state.version = 3;
        }
        self.check_authentication_unchanged(state)?;
        if new_password.is_none() && state.authentication.enabled {
            return Err(Error::user("Disable authenticator 2FA before removing the master password."));
        }
        if !self.unprotected {
            let data = read_bounded(&self.file_path())?;
            if !has_portable_header(&data) || self.salt.as_ref().map(|s| &s[..]) != Some(&data[8..24]) {
                return Err(Error::user("The vault changed. Reopen it before changing protection."));
            }
            let check = derive_key(current_password, &data[8..24]);
            open_portable(&data, &check)?;
        }
        let previous = state.authentication.clone();
        if previous.enabled {
            state.authentication = accept_factor(&previous, second_factor)?;
        }
        let salt: Option<[u8; 16]> = new_password.map(|_| random());
        let next_key = new_password.map(|p| derive_key(p, salt.as_ref().unwrap()));
        let result = (|| -> Result<()> {
            let clear = serialize(state)?;
            let stored = Self::encode(&clear, next_key.as_deref(), salt.as_ref(), state.authentication.enabled);
            // Replace the known previous save first, so enabling protection never leaves that copy in plaintext.
            if new_password.is_none() {
                write_atomic(&self.file_path(), &stored, Some(&self.previous_path()))
            } else {
                write_atomic(&self.previous_path(), &stored, None)?;
                write_atomic(&self.file_path(), &stored, None)
            }
        })();
        if let Err(e) = result {
            state.authentication = previous;
            return Err(e);
        }
        self.lock();
        self.unprotected = new_password.is_none();
        self.key = next_key;
        self.salt = salt;
        self.remember_authentication(state);
        Ok(())
    }

    pub fn enable_authenticator(&mut self, state: &mut AppState, current_password: &str, secret: &str, code: &str) -> Result<Vec<String>> {
        self.require_unlocked()?;
        self.check_authentication_unchanged(state)?;
        if self.unprotected {
            return Err(Error::user("Enable a master password before setting up authenticator 2FA."));
        }
        if state.authentication.enabled {
            return Err(Error::user("Authenticator 2FA is already enabled."));
        }
        let step = totp::verify(secret, code, -1, Utc::now().timestamp())
            .ok_or_else(|| Error::user("Enter the current six-digit code from your authenticator app to confirm setup."))?;
        let codes = totp::new_recovery_codes();
        let id = uuid::Uuid::new_v4();
        let next = VaultAuthentication {
            enabled: true,
            id,
            secret: secret.into(),
            last_accepted_step: step,
            recovery_hashes: codes.iter().map(|c| totp::recovery_hash(id, c)).collect(),
        };
        self.rekey_authentication(state, current_password, next)?;
        Ok(codes)
    }

    pub fn regenerate_recovery_codes(&mut self, state: &mut AppState, current_password: &str, code: &str) -> Result<Vec<String>> {
        self.require_unlocked()?;
        self.check_authentication_unchanged(state)?;
        if !state.authentication.enabled {
            return Err(Error::user("Set up authenticator 2FA first."));
        }
        let mut next = accept_factor(&state.authentication, code)?;
        let codes = totp::new_recovery_codes();
        next.id = uuid::Uuid::new_v4();
        next.recovery_hashes = codes.iter().map(|c| totp::recovery_hash(next.id, c)).collect();
        self.rekey_authentication(state, current_password, next)?;
        Ok(codes)
    }

    pub fn disable_authenticator(&mut self, state: &mut AppState, current_password: &str, code: &str) -> Result<()> {
        self.require_unlocked()?;
        self.check_authentication_unchanged(state)?;
        if !state.authentication.enabled {
            return Err(Error::user("Authenticator 2FA is already disabled."));
        }
        accept_factor(&state.authentication, code)?;
        self.rekey_authentication(state, current_password, VaultAuthentication::default())
    }

    fn rekey_authentication(&mut self, state: &mut AppState, password: &str, next: VaultAuthentication) -> Result<()> {
        validate(state)?;
        totp::validate(&next)?;
        let salt = self.salt.ok_or_else(|| Error::user("Open the portable vault first."))?;
        let check = derive_key(password, &salt);
        if !bool::from(check.ct_eq(self.key.as_ref().unwrap().as_ref())) {
            return Err(Error::user("The current master password is incorrect."));
        }
        let stored = read_bounded(&self.file_path())?;
        if !has_portable_header(&stored) || stored[8..24] != salt {
            return Err(Error::user("The vault changed. Reopen it first."));
        }
        let new_salt: [u8; 16] = random();
        let key = derive_key(password, &new_salt);
        let previous = std::mem::replace(&mut state.authentication, next);
        if let Err(e) = self.write_snapshots(state, &key, &new_salt) {
            state.authentication = previous;
            return Err(e);
        }
        self.key = Some(key);
        self.salt = Some(new_salt);
        self.remember_authentication(state);
        Ok(())
    }

    fn write_snapshots(&self, state: &AppState, key: &[u8; 32], salt: &[u8; 16]) -> Result<()> {
        validate(state)?;
        let clear = serialize(state)?;
        let stored = Self::encode(&clear, Some(key), Some(salt), state.authentication.enabled);
        write_atomic(&self.previous_path(), &stored, None)?;
        write_atomic(&self.file_path(), &stored, None)
    }

    /// Exposes the derived key for the Windows update-restart handoff (protected with DPAPI by the caller).
    pub fn handoff_material(&self) -> Option<([u8; 16], Key)> {
        Some((self.salt?, self.key.clone()?))
    }

    /// Unlocks with a derived key from an update handoff token.
    pub fn unlock_with_key(&mut self, salt: [u8; 16], key: Key) -> Result<AppState> {
        let stored = read_bounded(&self.file_path())?;
        if !has_portable_header(&stored) || !bool::from(stored[8..24].ct_eq(&salt)) {
            return Err(Error::user("The update unlock token could not be used. Enter your master password below."));
        }
        let clear = open_portable(&stored, &key)?;
        let state = deserialize(&clear)?;
        self.lock();
        self.key = Some(key);
        self.salt = Some(salt);
        self.remember_authentication(&state);
        Ok(state)
    }
}

fn accept_factor(config: &VaultAuthentication, code: &str) -> Result<VaultAuthentication> {
    let mut next = config.clone();
    if let Some(step) = totp::verify(&config.secret, code, config.last_accepted_step, Utc::now().timestamp()) {
        next.last_accepted_step = step;
        return Ok(next);
    }
    let trimmed = code.trim().replace('-', "");
    if trimmed.len() == 32 && trimmed.bytes().all(|c| c.is_ascii_hexdigit()) {
        let hash = totp::recovery_hash(config.id, code);
        if let Some(index) = config.recovery_hashes.iter().position(|h| bool::from(h.to_ascii_uppercase().as_bytes().ct_eq(hash.as_bytes()))) {
            next.recovery_hashes.remove(index);
            return Ok(next);
        }
    }
    Err(Error::user(
        "The code is invalid or already used. Try a fresh authenticator code or an unused recovery code. Check your device's clock.",
    ))
}

/// Strips credentials, sessions and cached Roblox data for a shareable layout backup.
pub fn layout_only(state: &AppState) -> AppState {
    AppState {
        accounts: state
            .accounts
            .iter()
            .map(|a| Account {
                id: a.id,
                user_id: a.user_id,
                username: a.username.clone(),
                display_name: a.display_name.clone(),
                alias: a.alias.clone(),
                group: a.group.clone(),
                notes: a.notes.clone(),
                favorite: a.favorite,
                last_used: a.last_used,
                saved_target: a.saved_target.clone(),
                saved_job: a.saved_job.clone(),
                ..Account::default()
            })
            .collect(),
        favorites: state.favorites.iter().map(|g| GameBookmark { ..g.clone() }).collect(),
        recent: state.recent.iter().map(|g| GameBookmark { ..g.clone() }).collect(),
        ..AppState::default()
    }
}

pub fn export_layout(file: &Path, state: &AppState, password: &str) -> Result<()> {
    if !(1..=1024).contains(&password.encode_utf16().count()) {
        return Err(Error::user("Enter a backup password of 1–1024 characters."));
    }
    validate(state)?;
    let clear = serialize(&layout_only(state))?;
    let salt: [u8; 16] = random();
    let key = derive_key(password, &salt);
    write_atomic(file, &seal(BACKUP_MAGIC, &key, &salt, &clear), None)
}

pub fn import_layout(file: &Path, password: &str) -> Result<AppState> {
    let bytes = read_bounded(file)?;
    if bytes.len() < 53 || &bytes[..8] != BACKUP_MAGIC {
        return Err(Error::user("This is not an encrypted layout backup from this app."));
    }
    let key = derive_key(password, &bytes[8..24]);
    let clear = open(&bytes, &key)?;
    Ok(layout_only(&deserialize(&clear)?))
}

#[cfg(windows)]
pub fn read_legacy_windows(file: &Path) -> Result<AppState> {
    let data = read_bounded(file)?;
    let clear = crate::platform::dpapi_unprotect(&data, LEGACY_ENTROPY)?;
    deserialize(&clear)
}

#[cfg(not(windows))]
pub fn read_legacy_windows(_file: &Path) -> Result<AppState> {
    Err(Error::user("The old Windows-bound vault can only be converted on its original Windows PC."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> AppState {
        let mut s = AppState::default();
        let mut a = Account::default();
        a.user_id = 42;
        a.username = "alt_one".into();
        a.display_name = "Alt".into();
        a.session_cookie = "_|WARNING:-DO-NOT-SHARE-THIS".into();
        a.saved_password = "p@ss".into();
        s.accounts.push(a);
        s
    }

    #[test]
    fn encrypted_round_trip_and_wrong_password() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Vault::new(dir.path());
        let mut s = v.unlock("correct horse", false, None).unwrap();
        s.accounts = sample().accounts;
        v.save(&mut s).unwrap();
        let raw = fs::read(v.file_path()).unwrap();
        assert_eq!(&raw[..8], PORTABLE_MAGIC);
        let mut again = Vault::new(dir.path());
        assert!(matches!(again.unlock("wrong", false, None), Err(Error::Crypto)));
        let loaded = again.unlock("correct horse", false, None).unwrap();
        assert_eq!(loaded.accounts[0].username, "alt_one");
        assert_eq!(loaded.accounts[0].session_cookie, "_|WARNING:-DO-NOT-SHARE-THIS");
    }

    #[test]
    fn passwordless_and_protection_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Vault::new(dir.path());
        let mut s = v.unlock_without_password(false).unwrap();
        s.accounts = sample().accounts;
        v.save(&mut s).unwrap();
        assert!(v.is_passwordless());
        v.change_protection(&mut s, Some("pw"), "", "").unwrap();
        assert!(!v.is_passwordless());
        assert_eq!(&fs::read(v.previous_path()).unwrap()[..8], PORTABLE_MAGIC);
        let mut again = Vault::new(dir.path());
        let mut s2 = again.unlock("pw", false, None).unwrap();
        again.change_protection(&mut s2, None, "pw", "").unwrap();
        assert!(again.is_passwordless());
    }

    #[test]
    fn authenticator_flow() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Vault::new(dir.path());
        let mut s = v.unlock("pw", false, None).unwrap();
        v.save(&mut s).unwrap();
        let secret = totp::new_secret();
        let now = Utc::now().timestamp();
        let code = totp::code(&secret, now).unwrap();
        let recovery = v.enable_authenticator(&mut s, "pw", &secret, &code).unwrap();
        assert!(v.requires_second_factor());
        let mut again = Vault::new(dir.path());
        assert!(matches!(again.unlock("pw", false, None), Err(Error::SecondFactorRequired)));
        // The same TOTP step cannot be reused; a recovery code works once.
        assert!(again.complete_second_factor(&code).is_err());
        let unlocked = again.complete_second_factor(&recovery[0]).unwrap();
        assert_eq!(unlocked.authentication.recovery_hashes.len(), 7);
    }

    #[test]
    fn layout_backup_has_no_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("layout.ramlayout");
        export_layout(&file, &sample(), "b").unwrap();
        let back = import_layout(&file, "b").unwrap();
        assert_eq!(back.accounts[0].username, "alt_one");
        assert!(back.accounts[0].session_cookie.is_empty() && back.accounts[0].saved_password.is_empty());
    }

    /// A vault produced by the C# app (System.Text.Json) must deserialize.
    #[test]
    fn reads_dotnet_json() {
        let json = r#"{"Version":2,"Authentication":{"Enabled":false,"Id":"00000000-0000-0000-0000-000000000000","Secret":"","RecoveryHashes":[],"LastAcceptedStep":-1},
        "Gmail":{"Client":{"ClientId":"","ClientSecret":""},"Connections":[],"UsedMessages":[]},"Settings":{"AutomaticUpdates":false},
        "Accounts":[{"Id":"2f0e8a43-7f0c-4c79-9a3c-1d1b5e0c9a11","UserId":7,"Username":"a","DisplayName":"A","Alias":"","Group":"Alts","Notes":"n",
        "Favorite":true,"LastUsed":"2026-11-11T10:20:30.1234567+00:00","SavedTarget":"","SavedJob":"","SavedPassword":"","SessionCookie":"c",
        "GmailConnectionId":null,"EmailAddress":"","AutoEmailCodes":false,"EmailVerifiedAt":null,"SessionNeedsRestore":false,"RobuxBalance":10,
        "RobuxCheckedAt":null,"AgeGroup":"21+","IsAgeChecked":true,"AgeGroupCheckedAt":null,
        "Restriction":{"Began":"2026-01-01T00:00:00+00:00","Ends":null,"Reason":"","Kind":3},"ModerationCheckedAt":null}],
        "Favorites":[{"Name":"x","Target":"1818","Job":""}],"Recent":[]}"#;
        let s = deserialize(json.as_bytes()).unwrap();
        assert_eq!(s.accounts[0].group, "Alts");
        assert!(s.accounts[0].restriction.as_ref().unwrap().is_permanent_ban());
        let back = serde_json::to_string(&s).unwrap();
        assert!(back.contains(r#""LastUsed":"2026-11-11T10:20:30.1234567+00:00""#));
    }
}
