//! Browser code runner (BrowserCode.cs): the request validation, the `ram` object injected into
//! the page, and parsing what the page reports back. The window and polling loop live in the app.
//!
//! This build provides `ram.status/done/stop/sleep/signal/account` and `ram.addAccount`.
//! `ram.createAccount` and the CAPTCHA-provider helpers are not included; `ram.email` rejects until
//! Gmail is connected in a later build.

use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::{login, target, Error, Result};

pub const STARTER: &str = "// Runs once for each selected account.\nram.status('Opened @' + ram.account.username);\nawait ram.sleep(1000);\nram.done(); // Close this browser and move to the next account.\n";
pub const GUEST_STARTER: &str = "// Runs once in a fresh private browser. ram.account is null.\nram.status('Guest browser ready');\nawait ram.sleep(1000);\nram.done(); // Close the guest browser.\n";
pub const SAVE_CURRENT: &str = "// Call after the browser is signed in. This saves immediately.\nconst password = undefined; // Set a string to save a password locally.\nconst saved = await ram.addAccount(password);\nram.status('Saved @' + saved.username);\nram.done();\n";
const JOIN_GROUP: &str = include_str!("../../../../examples/join-group.js");

/// An example the code window offers. `group` examples must match the membership confirmation.
pub struct Example {
    pub name: &'static str,
    pub description: &'static str,
    pub code: String,
    pub requires_account: bool,
    pub guest_only: bool,
    pub group: bool,
}

pub fn examples() -> Vec<Example> {
    vec![
        Example { name: "Account starter", description: "Runs once for each selected saved account, then closes and advances.", code: STARTER.into(), requires_account: true, guest_only: false, group: false },
        Example { name: "Guest starter", description: "Runs once in a fresh private session. No saved account is restored.", code: GUEST_STARTER.into(), requires_account: false, guest_only: true, group: false },
        Example {
            name: "Save current account",
            description: "Requires an already authenticated browser session. Omit the password to preserve an existing saved password. This does not create a Roblox account.",
            code: SAVE_CURRENT.into(),
            requires_account: false,
            guest_only: false,
            group: false,
        },
        Example {
            name: "Join a group",
            description: "Requests to join your community with each selected account and waits for actual membership. Set groupId, and enter the same group below for native confirmation.",
            code: JOIN_GROUP.replace("/* GROUP_ID */ 12345678", "0"),
            requires_account: true,
            guest_only: false,
            group: true,
        },
    ]
}

/// The built-in join-group script with the community ID filled in.
pub fn join_group_example(group: i64) -> Result<String> {
    let group = target::validate_group(group)?;
    Ok(JOIN_GROUP.replace("/* GROUP_ID */ 12345678", &group.to_string()))
}

/// The `const groupId = N;` value of a loaded group example, if it is still present.
pub fn example_group_id(code: &str) -> Option<Option<i64>> {
    static GROUP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"const\s+groupId\s*=\s*([0-9]+)\s*;").unwrap());
    GROUP.captures(code).map(|c| target::try_id(&c[1]))
}

#[derive(Clone, Debug)]
pub struct CodeRequest {
    pub url: String,
    pub code: String,
    pub timeout: Duration,
    pub confirm_group: Option<i64>,
    pub guest: bool,
}

impl CodeRequest {
    pub fn validate(mut self) -> Result<Self> {
        if !target::is_browser_page(&self.url) || self.url.chars().count() > 4096 || self.url.chars().any(char::is_control) || (!self.guest && login::is_login_page(&self.url)) {
            return Err(Error::user("Choose a Roblox HTTPS starting page. Login-page scripts require a guest browser."));
        }
        if self.code.trim().is_empty() || self.code.encode_utf16().count() > 128_000 || self.code.contains('\0') {
            return Err(Error::user("Enter JavaScript code (up to 128,000 characters)."));
        }
        if self.timeout < Duration::from_secs(1) || self.timeout > Duration::from_secs(2 * 3600) {
            return Err(Error::user("Choose a timeout of up to 120 minutes per account."));
        }
        if let Some(group) = self.confirm_group {
            target::validate_group(group)?;
            if self.guest {
                return Err(Error::user("Select a saved account to confirm group membership."));
            }
        }
        self.url = url::Url::parse(&self.url).map_err(|_| Error::user("Choose a Roblox HTTPS starting page."))?.to_string();
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Stopped,
    Failed,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Outcome::Completed => "Completed",
            Outcome::Stopped => "Stopped",
            Outcome::Failed => "Failed",
        }
    }
}

pub fn new_key() -> String {
    format!("__ram_run_{}", uuid::Uuid::new_v4().simple())
}

fn key(key: &str) -> Result<String> {
    static KEY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^__ram_run_[a-f0-9]{32}$").unwrap());
    if !KEY.is_match(key) {
        return Err(Error::user("Invalid browser-code run identifier."));
    }
    Ok(serde_json::to_string(key).unwrap())
}

const RUNTIME_HEAD: &str = r#"(() => {
  if (location.protocol !== 'https:' || !['www.roblox.com','roblox.com'].includes(location.hostname) ||
      (location.port && location.port !== '443')) return null;
  if (__GUARD__ && location.pathname.replace(/\/$/, '').toLowerCase() === '/login') return null;
  const key = __KEY__;
  const identity = __IDENTITY__;
  const abort = new AbortController();
  let phase = 'running', message = 'Code is running.', hasStatus = false;
  const text = value => String(value ?? '').slice(0, 2000);
  const finish = (next, value) => {
    if (phase === 'done' || phase === 'stopped' || phase === 'failed') return;
    phase = next; message = text(value);
  };
  const accountOutbox = [], accountPending = new Map();
  let accountSequence = 0;
  const requestAddAccount = password => new Promise((resolve, reject) => {
    if (abort.signal.aborted) { reject(new Error('Stopped')); return; }
    if (password != null && (typeof password !== 'string' || !password.length || password.length > 1024 || /[\x00-\x1f\x7f]/.test(password))) { reject(new Error('Supply a password of 1–1024 characters, or omit it.')); return; }
    if (accountPending.size) { reject(new Error('An account save is already running.')); return; }
    const id = ++accountSequence;
    accountPending.set(id, {resolve, reject}); accountOutbox.push({id, password:password ?? null});
  });
  const unavailable = what => () => Promise.reject(new Error(what));
  abort.signal.addEventListener('abort', () => {
    for (const call of accountPending.values()) call.reject(new Error('Stopped'));
    accountPending.clear(); accountOutbox.length = 0;
  }, {once:true});
  const ram = Object.freeze({
    addAccount: requestAddAccount,
    createAccount: unavailable('Account creation is not available in this version. Sign up in the browser yourself, then call ram.addAccount().'),
    email: Object.freeze({
      list: unavailable('Gmail helpers are not available in this version yet.'),
      waitForCode: unavailable('Gmail helpers are not available in this version yet.'),
      linkAndVerify: unavailable('Gmail helpers are not available in this version yet.')
    }),
    account: identity === null ? null : Object.freeze(identity), signal: abort.signal,
    status: value => { if (phase === 'running' || phase === 'waiting') { message = text(value); hasStatus = true; } },
    done: () => { finish('done', 'Code requested completion.'); abort.abort(); },
    stop: value => { finish('stopped', value || 'Code stopped the queue.'); abort.abort(); },
    sleep: ms => new Promise((resolve, reject) => {
      if (abort.signal.aborted) { reject(new Error('Stopped')); return; }
      const stop = () => { clearTimeout(timer); reject(new Error('Stopped')); };
      const timer = setTimeout(() => { abort.signal.removeEventListener('abort', stop); resolve(); }, Math.max(0, Math.min(Number(ms) || 0, 300000)));
      abort.signal.addEventListener('abort', stop, {once:true});
    })
  });
  Object.defineProperty(window, key, {configurable:true, enumerable:false, value:Object.freeze({
    snapshot: () => ({phase, message, accounts:accountOutbox.splice(0,1)}),
    replyAccount: (id, result) => { const call = accountPending.get(id); if (call) { accountPending.delete(id); result.success ? call.resolve(result) : call.reject(new Error(result.error || 'Could not save the current account.')); } },
    stop: () => { abort.abort(); finish('stopped', 'Stopped'); }
  })});
  setTimeout(async () => {
    try {
      await (async function(ram) {
"#;

const RUNTIME_TAIL: &str = r#"
      })(ram);
      if (phase === 'running') { phase = 'waiting'; if (!hasStatus) message = 'Code returned. Call ram.done() to close this account and advance.'; }
    } catch (error) {
      if (!abort.signal.aborted) finish('failed', error && error.message ? error.message : 'JavaScript failed.');
    }
  }, 0);
  return {installed:true};
})();"#;

/// The script that installs `ram` and starts the user's code. Only account identity is passed to
/// JavaScript; never passwords, cookies or native objects.
pub fn install(run_key: &str, identity: Option<(i64, &str)>, code: &str) -> Result<String> {
    let identity = match identity {
        Some((id, username)) => serde_json::json!({"userId": id.to_string(), "username": username}).to_string(),
        None => "null".into(),
    };
    let head = RUNTIME_HEAD.replace("__GUARD__", if identity == "null" { "false" } else { "true" }).replace("__IDENTITY__", &identity).replace("__KEY__", &key(run_key)?);
    Ok(format!("{head}\n{code}\n{RUNTIME_TAIL}"))
}

pub fn read(run_key: &str) -> Result<String> {
    Ok(format!("(() => {{ const run = window[{}]; return run ? run.snapshot() : null; }})();", key(run_key)?))
}

pub fn stop(run_key: &str) -> Result<String> {
    Ok(format!("(() => {{ const run = window[{}]; if (run) run.stop(); }})();", key(run_key)?))
}

pub fn reply_account(run_key: &str, id: i64, response: &Value) -> Result<String> {
    if id < 1 {
        return Err(Error::user("Invalid account request identifier."));
    }
    Ok(format!("window[{}]?.replyAccount({id},{});", key(run_key)?, response))
}

/// `ram.addAccount(password)`. The password is wiped on drop.
#[derive(Deserialize)]
pub struct AddAccountRequest {
    pub id: i64,
    pub password: Option<String>,
}

impl Drop for AddAccountRequest {
    fn drop(&mut self) {
        if let Some(p) = self.password.take() {
            zeroize::Zeroize::zeroize(&mut p.into_bytes());
        }
    }
}

impl std::fmt::Debug for AddAccountRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AddAccountRequest [redacted]")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Running,
    Waiting,
    Done,
    Stopped,
    Failed,
}

#[derive(Debug)]
pub struct CodeState {
    pub phase: Phase,
    pub message: String,
    pub account: Option<AddAccountRequest>,
}

/// Parses `snapshot()` as returned by ExecuteScript (JSON).
pub fn parse(json: &str) -> Result<CodeState> {
    let changed = || Error::user("The page changed while code was running. The queue stopped without replaying code.");
    let invalid = || Error::user("Could not read browser-code status. The queue stopped.");
    if json.len() > 280_000 {
        return Err(Error::user("Browser code returned too much status data."));
    }
    let value: Value = serde_json::from_str(json).map_err(|_| invalid())?;
    let Value::Object(mut root) = value else { return Err(changed()) };
    let phase = match root.get("phase").and_then(Value::as_str).ok_or_else(invalid)? {
        "running" => Phase::Running,
        "waiting" => Phase::Waiting,
        "done" => Phase::Done,
        "stopped" => Phase::Stopped,
        "failed" => Phase::Failed,
        _ => return Err(Error::user("Invalid browser-code status.")),
    };
    let mut message = root.get("message").and_then(Value::as_str).ok_or_else(invalid)?.to_string();
    if message.encode_utf16().count() > 2000 {
        message = message.chars().take(2000).collect();
    }
    let mut account = None;
    if let Some(list) = root.remove("accounts") {
        let mut list: Vec<AddAccountRequest> = serde_json::from_value(list).map_err(|_| invalid())?;
        if list.len() > 1 {
            return Err(Error::user("Only one account save can run at a time."));
        }
        if let Some(call) = list.pop() {
            if call.id < 1 {
                return Err(Error::user("Invalid account request."));
            }
            login::validate_password(call.password.as_deref())?;
            account = Some(call);
        }
    }
    Ok(CodeState { phase, message, account })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_requests() {
        let base = CodeRequest { url: "https://www.roblox.com/home".into(), code: "ram.done()".into(), timeout: Duration::from_secs(600), confirm_group: None, guest: false };
        assert!(base.clone().validate().is_ok());
        assert!(CodeRequest { url: "https://www.roblox.com/login".into(), ..base.clone() }.validate().is_err());
        assert!(CodeRequest { url: "https://www.roblox.com/login".into(), guest: true, ..base.clone() }.validate().is_ok());
        assert!(CodeRequest { url: "https://example.com/".into(), ..base.clone() }.validate().is_err());
        assert!(CodeRequest { code: " ".into(), ..base.clone() }.validate().is_err());
        assert!(CodeRequest { timeout: Duration::from_secs(3 * 3600), ..base.clone() }.validate().is_err());
        assert!(CodeRequest { confirm_group: Some(5), guest: true, ..base.clone() }.validate().is_err());
        assert!(CodeRequest { confirm_group: Some(5), ..base }.validate().is_ok());
    }

    #[test]
    fn install_embeds_identity_and_code() {
        let k = new_key();
        let script = install(&k, Some((42, "Builder")), "ram.done();").unwrap();
        assert!(script.contains(r#"{"userId":"42","username":"Builder"}"#));
        assert!(script.contains(&format!("\"{k}\"")));
        assert!(script.contains("\nram.done();\n"));
        assert!(script.contains("if (true && location.pathname"));
        let guest = install(&k, None, "__KEY__").unwrap();
        assert!(guest.contains("const identity = null;") && guest.contains("if (false && location.pathname") && guest.contains("\n__KEY__\n"));
        assert!(install("bad", None, "x").is_err());
    }

    #[test]
    fn parses_snapshots() {
        let s = parse(r#"{"phase":"done","message":"ok","accounts":[]}"#).unwrap();
        assert_eq!(s.phase, Phase::Done);
        assert!(s.account.is_none());
        let s = parse(r#"{"phase":"running","message":"","accounts":[{"id":1,"password":"pw"}]}"#).unwrap();
        assert_eq!(s.account.as_ref().unwrap().password.as_deref(), Some("pw"));
        assert!(parse("null").is_err());
        assert!(parse(r#"{"phase":"weird","message":""}"#).is_err());
        assert!(parse(r#"{"phase":"running","message":"","accounts":[{"id":1,"password":"a\u0001"}]}"#).is_err());
        assert!(parse(r#"{"phase":"running","message":"","accounts":[{"id":1},{"id":2}]}"#).is_err());
    }

    #[test]
    fn group_examples() {
        let code = join_group_example(123).unwrap();
        assert_eq!(example_group_id(&code), Some(Some(123)));
        assert_eq!(example_group_id("x"), None);
    }
}
