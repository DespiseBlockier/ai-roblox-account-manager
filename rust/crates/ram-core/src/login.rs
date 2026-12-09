//! Bulk sign-in parsing, login-page autofill scripts, enrollment and session saving.
//! Ported from LoginWorkflow.cs and BrowserAccountStore.cs.

use regex::Regex;
use std::sync::LazyLock;
use url::Url;
use zeroize::Zeroize;

use crate::error::{Error, Result};
use crate::models::{Account, AppState, RobloxIdentity};
use crate::{status, target};

static USERNAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_]{1,20}$").unwrap());
static LOGIN_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^__ram_login_[a-f0-9]{32}$").unwrap());

/// Credentials for one queued sign-in. Never printed; cleared on drop.
#[derive(Clone, Default)]
pub struct LoginCredential {
    pub username: String,
    pub password: String,
    pub group: Option<String>,
    pub notes: Option<String>,
    pub session_cookie: String,
}

impl std::fmt::Debug for LoginCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoginCredential [redacted]")
    }
}

impl Drop for LoginCredential {
    fn drop(&mut self) {
        self.password.zeroize();
        self.session_cookie.zeroize();
        if let Some(n) = self.notes.as_mut() {
            n.zeroize();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkLoginFormat {
    /// `username:password;group;"Note"`
    CredentialsWithMetadata,
    /// `username:password` (everything after the first colon is the password)
    Credentials,
    /// One raw `.ROBLOSECURITY` value per line
    Cookies,
}

pub fn create(username: &str, password: &str, group: Option<&str>, notes: Option<&str>) -> Result<LoginCredential> {
    let username = username.trim();
    let group = group.map(str::trim).filter(|g| !g.is_empty());
    let plen = password.encode_utf16().count();
    if !USERNAME.is_match(username) || !(1..=1024).contains(&plen) || password.chars().any(char::is_control) {
        return Err(Error::user("Enter a Roblox username and a password of 1–1024 characters."));
    }
    if group.is_some_and(|g| g.encode_utf16().count() > 80 || g.chars().any(char::is_control)) {
        return Err(Error::user("Local group names must be at most 80 characters without control characters."));
    }
    if notes.is_some_and(|n| n.encode_utf16().count() > 4000 || n.contains('\0')) {
        return Err(Error::user("Notes must be at most 4,000 characters without null characters."));
    }
    Ok(LoginCredential {
        username: username.into(),
        password: password.into(),
        group: group.map(Into::into),
        notes: notes.map(Into::into),
        session_cookie: String::new(),
    })
}

/// Splits `;`-separated fields with `"quoted"` values and `""` escapes.
fn fields(line: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut field = String::new();
    let (mut quoted, mut closed) = (false, false);
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if quoted {
            if c != '"' {
                field.push(c);
            } else if chars.get(i + 1) == Some(&'"') {
                field.push('"');
                i += 1;
            } else {
                quoted = false;
                closed = true;
            }
        } else if c == ';' {
            out.push(std::mem::take(&mut field));
            closed = false;
        } else if closed {
            return Err(Error::user("A quoted field must end at the separator or end of line."));
        } else if c == '"' && field.is_empty() {
            quoted = true;
        } else {
            field.push(c);
        }
        i += 1;
    }
    if quoted {
        return Err(Error::user("A quoted field is missing its closing quote."));
    }
    out.push(field);
    Ok(out)
}

pub fn parse_bulk(text: &str, format: BulkLoginFormat) -> Result<Vec<LoginCredential>> {
    if text.len() > 512_000 {
        return Err(Error::user("Choose a valid format and add at most 500 accounts at a time."));
    }
    let mut entries = Vec::new();
    let mut unique = std::collections::HashSet::new();
    for (index, raw) in text.replace("\r\n", "\n").split('\n').enumerate() {
        let number = index + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let entry = (|| -> Result<LoginCredential> {
            if format == BulkLoginFormat::Cookies {
                let mut cookie = raw.trim();
                if cookie.len() >= 15 && cookie[..15].eq_ignore_ascii_case(".ROBLOSECURITY=") {
                    cookie = cookie[15..].trim_end_matches(';');
                }
                if cookie.is_empty() || cookie.len() > 20000 || cookie.chars().any(|c| c.is_whitespace() || c == ';') {
                    return Err(Error::user("Enter one raw .ROBLOSECURITY cookie per line, without other cookies or spaces."));
                }
                let mut entry = LoginCredential::default();
                entry.session_cookie = cookie.into();
                return Ok(entry);
            }
            let colon = raw.find(':').filter(|c| *c >= 1).ok_or_else(|| {
                Error::user("Use username:password;group;\"Note\" or select the username:password format.")
            })?;
            let f = if format == BulkLoginFormat::Credentials {
                vec![raw[..colon].to_string(), raw[colon + 1..].to_string()]
            } else {
                fields(&format!("{};{}", &raw[..colon], &raw[colon + 1..]))?
            };
            if !(2..=4).contains(&f.len()) {
                return Err(Error::user("Use username:password;group;\"Note\". Quote fields containing semicolons."));
            }
            create(&f[0], &f[1], f.get(2).map(String::as_str), f.get(3).map(String::as_str))
        })()
        .map_err(|e| Error::user(format!("Line {number}: {e}")))?;
        let id = if format == BulkLoginFormat::Cookies { entry.session_cookie.clone() } else { entry.username.to_uppercase() };
        if !unique.insert(id) {
            return Err(Error::user(format!("Line {number}: This account or cookie is listed more than once.")));
        }
        entries.push(entry);
        if entries.len() > 500 {
            return Err(Error::user("Add at most 500 accounts at a time."));
        }
    }
    if entries.is_empty() {
        return Err(Error::user("Enter at least one account or cookie."));
    }
    Ok(entries)
}

pub fn is_login_page(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| {
        target::is_roblox_website(&u)
            && u.host_str().is_some_and(|h| h.eq_ignore_ascii_case("www.roblox.com"))
            && u.path().trim_end_matches('/').eq_ignore_ascii_case("/login")
    })
}

pub fn new_attempt_key() -> String {
    format!("__ram_login_{}", uuid::Uuid::new_v4().simple())
}

const LOGIN_GUARD: &str = r#"if (location.protocol !== 'https:' || location.hostname !== 'www.roblox.com' ||
      (location.port && location.port !== '443') || location.pathname.replace(/\/$/,'').toLowerCase() !== '/login') return false;"#;

/// Fills `#login-username` / `#login-password` on the official login page only.
pub fn fill_script(username: &str, password: &str) -> String {
    let values = serde_json::to_string(&[username, password]).unwrap();
    format!(
        r#"(() => {{
  {LOGIN_GUARD}
  const user = document.querySelector('#login-username');
  const pass = document.querySelector('#login-password');
  if (!(user instanceof HTMLInputElement) || !(pass instanceof HTMLInputElement) || pass.type !== 'password') return false;
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
  const values = {values};
  [user, pass].forEach((field, i) => {{
    setter.call(field, values[i]);
    field.dispatchEvent(new Event('input', {{ bubbles: true }}));
    field.dispatchEvent(new Event('change', {{ bubbles: true }}));
  }});
  return true;
}})();"#
    )
}

/// Presses Log In at most once per attempt key, and only when the filled values still match.
pub fn submit_script(key: &str, username: &str, password: &str) -> Result<String> {
    if !LOGIN_KEY.is_match(key) {
        return Err(Error::user("Invalid login attempt identifier."));
    }
    let key = serde_json::to_string(key).unwrap();
    let values = serde_json::to_string(&[username, password]).unwrap();
    Ok(format!(
        r#"(() => {{
  {LOGIN_GUARD}
  const key = {key};
  const values = {values};
  let attempt = window[key];
  if (attempt && attempt.submitted) return true;
  const user = document.querySelector('#login-username');
  const pass = document.querySelector('#login-password');
  const button = document.querySelector('#login-button');
  if (!(user instanceof HTMLInputElement) || !(pass instanceof HTMLInputElement) || pass.type !== 'password' ||
      !(button instanceof HTMLButtonElement)) return false;
  if (!attempt) {{
    attempt = {{submitted:false, button:null}};
    Object.defineProperty(window, key, {{value:attempt, configurable:true, enumerable:false}});
  }}
  if (attempt.button !== button) {{
    attempt.button = button;
    button.addEventListener('click', () => {{ attempt.submitted = true; }}, {{capture:true, once:true}});
  }}
  if (!values[1] || user.value !== values[0] || pass.value !== values[1] || button.disabled ||
      button.getAttribute('aria-disabled') === 'true' || !button.getClientRects().length ||
      getComputedStyle(button).visibility === 'hidden') return false;
  attempt.submitted = true;
  button.click();
  return true;
}})();"#
    ))
}

pub fn normalize_group(group: Option<&str>) -> Result<Option<String>> {
    let Some(g) = group else { return Ok(None) };
    if g.encode_utf16().count() > 80 || g.chars().any(char::is_control) {
        return Err(Error::user("The manager group must be at most 80 characters without control characters."));
    }
    Ok(Some(if g.trim().is_empty() { "Default".into() } else { g.trim().into() }))
}

pub fn validate_password(password: Option<&str>) -> Result<()> {
    if let Some(p) = password {
        if !(1..=1024).contains(&p.encode_utf16().count()) || p.chars().any(char::is_control) {
            return Err(Error::user("If supplied, the saved password must be 1–1024 characters without control characters."));
        }
    }
    Ok(())
}

fn valid_cookie(cookie: &str) -> bool {
    !cookie.is_empty() && cookie.len() <= 20000 && !cookie.chars().any(|c| c.is_control() || c == ';')
}

/// Saves a session whose identity Roblox has verified with this exact cookie (`ram.addAccount`).
/// Existing entries are matched by user ID; group/notes are kept unless a group is given.
/// `save` is called with the updated state; on failure the change is rolled back.
pub fn save_verified(
    state: &mut AppState,
    identity: &RobloxIdentity,
    cookie: &str,
    password: Option<&str>,
    group: Option<&str>,
    save: impl FnOnce(&mut AppState) -> Result<()>,
) -> Result<uuid::Uuid> {
    validate_password(password)?;
    let group = normalize_group(group)?;
    if identity.id <= 0 || !USERNAME.is_match(&identity.name) || !valid_cookie(cookie) {
        return Err(Error::user("A verified Roblox session is required before adding an account."));
    }
    let snapshot = state.accounts.clone();
    let id = match state.accounts.iter().position(|a| a.user_id == identity.id) {
        Some(i) => state.accounts[i].id,
        None => {
            state.accounts.push(Account::default());
            state.accounts.last().unwrap().id
        }
    };
    {
        let a = state.account_mut(id).unwrap();
        a.user_id = identity.id;
        a.username = identity.name.clone();
        a.display_name = identity.display_name.clone();
        a.session_cookie = cookie.into();
        a.session_needs_restore = true;
        if let Some(p) = password {
            a.saved_password = p.into();
        }
        if let Some(g) = group {
            a.group = g;
        }
    }
    if let Err(e) = save(state) {
        state.accounts = snapshot;
        return Err(e);
    }
    status::session_valid(state.account_mut(id).unwrap());
    Ok(id)
}

/// Staged sign-in: rows are only added after Roblox confirms the intended identity.
#[derive(Default)]
pub struct Enrollment {
    pub current: Option<Account>,
    pub credential: Option<LoginCredential>,
    /// Set when `current` refers to an existing saved account (reconnect).
    pub existing: bool,
    pub committed: bool,
}

impl Enrollment {
    pub fn begin(&mut self, state: &AppState, credential: Option<LoginCredential>) -> Result<Account> {
        if self.current.is_some() {
            return Err(Error::user("Finish or close the current sign-in browser first."));
        }
        let existing = credential.as_ref().and_then(|c| state.accounts.iter().find(|a| a.username.eq_ignore_ascii_case(&c.username)));
        self.existing = existing.is_some();
        let account = match (existing, &credential) {
            (Some(a), _) => a.clone(),
            (None, Some(c)) => Account { username: c.username.clone(), display_name: c.username.clone(), ..Default::default() },
            (None, None) => Account::default(),
        };
        self.credential = credential;
        self.committed = false;
        self.current = Some(account.clone());
        Ok(account)
    }

    pub fn begin_cookie(&mut self, state: &AppState, credential: LoginCredential, identity: &RobloxIdentity) -> Result<Account> {
        if self.current.is_some() {
            return Err(Error::user("Finish the current sign-in first."));
        }
        if credential.session_cookie.is_empty() || identity.id <= 0 || !credential.username.eq_ignore_ascii_case(&identity.name) {
            return Err(Error::user("Verify the cookie identity before saving it."));
        }
        let existing = state.accounts.iter().find(|a| a.user_id == identity.id);
        self.existing = existing.is_some();
        let account = existing.cloned().unwrap_or_else(|| Account {
            username: identity.name.clone(),
            display_name: identity.display_name.clone(),
            ..Default::default()
        });
        self.credential = Some(credential);
        self.committed = false;
        self.current = Some(account.clone());
        Ok(account)
    }

    /// Commits a verified identity for the staged (or an already-saved) account `account_id`.
    pub fn commit(
        &mut self,
        state: &mut AppState,
        account_id: uuid::Uuid,
        identity: &RobloxIdentity,
        cookie: &str,
        save_credential: bool,
        save: impl FnOnce(&mut AppState) -> Result<()>,
    ) -> Result<()> {
        let staged = self.current.as_ref().is_some_and(|c| c.id == account_id);
        let saved = state.account(account_id).is_some();
        if !staged && !saved {
            return Err(Error::user("This account entry is no longer active."));
        }
        let base = state.account(account_id).cloned().or_else(|| self.current.clone()).unwrap();
        if base.user_id > 0 && base.user_id != identity.id {
            return Err(Error::user(format!("Wrong account. Sign in to @{}.", base.username)));
        }
        if staged {
            if let Some(c) = &self.credential {
                if !c.username.is_empty() && !c.username.eq_ignore_ascii_case(&identity.name) {
                    return Err(Error::user(format!(
                        "The signed-in username does not match the queued account. Sign in to @{}.",
                        c.username
                    )));
                }
            }
        }
        if state.accounts.iter().any(|a| a.id != account_id && a.user_id == identity.id) {
            return Err(Error::user("This Roblox account is already in the account list."));
        }
        let snapshot = state.accounts.clone();
        if !saved {
            state.accounts.push(base);
        }
        {
            let a = state.account_mut(account_id).unwrap();
            a.user_id = identity.id;
            a.username = identity.name.clone();
            a.display_name = identity.display_name.clone();
            a.session_cookie = cookie.into();
            if staged && save_credential {
                if let Some(c) = &self.credential {
                    a.session_needs_restore = !c.session_cookie.is_empty();
                    if c.session_cookie.is_empty() {
                        a.saved_password = c.password.clone();
                    }
                    if let Some(g) = &c.group {
                        a.group = g.clone();
                    }
                    if let Some(n) = &c.notes {
                        a.notes = n.clone();
                    }
                }
            }
        }
        if let Err(e) = save(state) {
            state.accounts = snapshot;
            return Err(e);
        }
        status::session_valid(state.account_mut(account_id).unwrap());
        if staged {
            self.committed = true;
        }
        Ok(())
    }

    pub fn finish(&mut self) {
        self.current = None;
        self.credential = None;
        self.committed = false;
        self.existing = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginOutcome {
    Connected,
    Skipped,
    Stopped,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bulk_formats() {
        let e = parse_bulk("account_one:\"pass;word\";Alts;\"Note; with \"\"quotes\"\"\"\n\nb:c", BulkLoginFormat::CredentialsWithMetadata).unwrap();
        assert_eq!(e[0].password, "pass;word");
        assert_eq!(e[0].group.as_deref(), Some("Alts"));
        assert_eq!(e[0].notes.as_deref(), Some("Note; with \"quotes\""));
        assert_eq!(e[1].username, "b");
        let p = parse_bulk("user:pa:ss; x", BulkLoginFormat::Credentials).unwrap();
        assert_eq!(p[0].password, "pa:ss; x");
        let c = parse_bulk(".ROBLOSECURITY=abc;\nxyz", BulkLoginFormat::Cookies).unwrap();
        assert_eq!(c[0].session_cookie, "abc");
        assert!(parse_bulk("a:b\nA:c", BulkLoginFormat::Credentials).unwrap_err().to_string().starts_with("Line 2"));
    }

    #[test]
    fn login_page_and_scripts() {
        assert!(is_login_page("https://www.roblox.com/login/"));
        assert!(!is_login_page("https://roblox.com/login"));
        assert!(submit_script(&new_attempt_key(), "a", "b").is_ok());
        assert!(submit_script("bad", "a", "b").is_err());
        assert!(fill_script("a\"b", "c").contains(r#"["a\"b","c"]"#));
    }

    #[test]
    fn enrollment_commit_rolls_back() {
        let mut state = AppState::default();
        let mut e = Enrollment::default();
        let staged = e.begin(&state, Some(create("alt", "pw", Some("G"), None).unwrap())).unwrap();
        let id = RobloxIdentity { id: 9, name: "Alt".into(), display_name: "Alt".into() };
        assert!(e.commit(&mut state, staged.id, &id, "c", true, |_| Err(Error::user("disk"))).is_err());
        assert!(state.accounts.is_empty());
        e.commit(&mut state, staged.id, &id, "c", true, |_| Ok(())).unwrap();
        assert_eq!(state.accounts[0].group, "G");
        assert_eq!(state.accounts[0].saved_password, "pw");
    }
}
