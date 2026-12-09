//! Read-only Gmail access for Roblox verification mail (GoogleOAuth.cs, GmailService.cs,
//! RobloxMail.cs, GmailModels.cs). Stateless: the app keeps connections in the vault and caches
//! access tokens itself.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, TimeZone, Utc};
use rand::RngCore;
use regex::{Regex, RegexBuilder};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::models::{GmailConnection, GoogleDesktopClient};
use crate::{email, target, Error, Result};

pub const SCOPE: &str = "https://www.googleapis.com/auth/gmail.readonly";

pub const SETUP_GUIDE: &str = "No hosted server is needed. Everything runs on this PC; Google hosts Gmail and sign-in.

1. In Google Cloud Console, create/select a project and enable Gmail API.
2. Configure Google Auth Platform → Branding/Audience. For a personal app, use External/Testing and add your Gmail address as a test user.
3. In Data Access, add https://www.googleapis.com/auth/gmail.readonly.
4. Create an OAuth client with application type Desktop app. Download its JSON.
5. Import that JSON here, then choose Connect Gmail and approve read-only access in your normal browser.

The temporary callback listens only on 127.0.0.1 and closes after sign-in. There is no public callback server. Google may expire grants for apps in Testing after seven days; reconnect when needed.

Only fresh, authenticated Roblox verification messages are processed. Unmatched messages and other verification methods stay manual. No sending, deleting, marking mail read, or general inbox access is exposed to JavaScript.";

#[derive(Clone)]
pub struct GoogleTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires: DateTime<Utc>,
}

impl std::fmt::Debug for GoogleTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GoogleTokens [redacted]")
    }
}

fn friendly_http(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        Error::user("Google took too long to respond. Retry or reconnect Gmail.")
    } else {
        Error::user("Could not reach Google. Check your connection and retry.")
    }
}

pub fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random() -> String {
    let mut bytes = [0u8; 48];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64url(&bytes)
}

fn secret(value: &str, max: usize) -> bool {
    !value.is_empty() && value.encode_utf16().count() <= max && !value.chars().any(char::is_control)
}

fn query(values: &[(&str, &str)]) -> String {
    values.iter().map(|(k, v)| format!("{}={}", target::escape_data(k), target::escape_data(v))).collect::<Vec<_>>().join("&")
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn parse_query(q: &str) -> Result<HashMap<String, String>> {
    let invalid = || Error::user("Google returned an invalid sign-in callback.");
    let mut result = HashMap::new();
    for pair in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').ok_or_else(invalid)?;
        if result.insert(percent_decode(k).ok_or_else(invalid)?, percent_decode(v).ok_or_else(invalid)?).is_some() {
            return Err(invalid());
        }
    }
    Ok(result)
}

pub fn http_client() -> Client {
    Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(25)).build().expect("http client")
}

async fn read_header(stream: &mut tokio::net::TcpStream) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    let mut one = [0u8; 1];
    while bytes.len() < 8192 {
        if stream.read(&mut one).await? != 1 {
            break;
        }
        bytes.push(one[0]);
        if bytes.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn reply(stream: &mut tokio::net::TcpStream, status: u16, body: &str) {
    let headers = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        if status == 200 { "OK" } else { "Bad Request" },
        body.len()
    );
    let _ = stream.write_all(headers.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
}

/// Loopback OAuth with PKCE. `open_browser` gets the Google URL (system browser, never embedded).
/// Must run on a tokio runtime.
pub async fn connect(http: &Client, config: &GoogleDesktopClient, open_browser: impl FnOnce(String)) -> Result<GoogleTokens> {
    email::validate_client(config, false)?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let (state, verifier) = (random(), random());
    let redirect = format!("http://127.0.0.1:{port}/oauth/callback/");
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?{}",
        query(&[
            ("client_id", &config.client_id),
            ("redirect_uri", &redirect),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ])
    );
    open_browser(url);
    let wait = async {
        for _ in 0..16 {
            let (mut socket, _) = listener.accept().await?;
            let header = match tokio::time::timeout(Duration::from_secs(5), read_header(&mut socket)).await {
                Ok(Ok(h)) => h,
                _ => continue,
            };
            let line: Vec<&str> = header.split("\r\n").next().unwrap_or("").split(' ').collect();
            if line.len() != 3 || line[0] != "GET" || !line[1].starts_with("/oauth/callback/?") {
                reply(&mut socket, 400, "Invalid sign-in callback.").await;
                continue;
            }
            let values = match parse_query(&line[1]["/oauth/callback/?".len()..]) {
                Ok(v) => v,
                Err(_) => {
                    reply(&mut socket, 400, "Invalid sign-in callback.").await;
                    continue;
                }
            };
            let state_ok = values.get("state").is_some_and(|actual| actual.len() == state.len() && bool::from(actual.as_bytes().ct_eq(state.as_bytes())));
            if !state_ok {
                reply(&mut socket, 400, "Invalid sign-in state. Return to the original sign-in window.").await;
                continue;
            }
            reply(&mut socket, 200, "Sign-in received. Return to Roblox Account Manager. You can close this tab.").await;
            if values.contains_key("error") {
                return Err(Error::user("Google sign-in was canceled or access was not granted."));
            }
            let code = values.get("code").filter(|c| (1..=4096).contains(&c.len())).ok_or_else(|| Error::user("Google did not return a valid sign-in code."))?;
            return exchange(http, config, &[("code", code), ("redirect_uri", &redirect), ("code_verifier", &verifier), ("grant_type", "authorization_code")], true, "").await;
        }
        Err(Error::user("Too many invalid local sign-in callbacks. Start Google sign-in again."))
    };
    tokio::time::timeout(Duration::from_secs(180), wait).await.map_err(|_| Error::user("Google sign-in timed out. Click Connect Gmail to try again."))?
}

pub async fn refresh(http: &Client, config: &GoogleDesktopClient, refresh_token: &str) -> Result<GoogleTokens> {
    exchange(http, config, &[("refresh_token", refresh_token), ("grant_type", "refresh_token")], false, refresh_token).await
}

async fn read_json(response: reqwest::Response, max: usize) -> Result<Value> {
    let bytes = response.bytes().await.map_err(friendly_http)?;
    if bytes.len() > max {
        return Err(Error::user("The mail provider returned too much data."));
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::user("The mail provider returned an invalid response."))
}

async fn exchange(http: &Client, config: &GoogleDesktopClient, values: &[(&str, &str)], require_refresh: bool, previous_refresh: &str) -> Result<GoogleTokens> {
    email::validate_client(config, false)?;
    let mut form: Vec<(&str, &str)> = values.to_vec();
    form.push(("client_id", &config.client_id));
    form.push(("client_secret", &config.client_secret));
    let body = form.iter().map(|(k, v)| format!("{}={}", target::escape_data(k), target::escape_data(v))).collect::<Vec<_>>().join("&");
    let response = http
        .post("https://oauth2.googleapis.com/token")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(friendly_http)?;
    let ok = response.status().is_success();
    let root = read_json(response, 64000).await?;
    let invalid = || Error::user("Google returned an invalid token response.");
    let Value::Object(root) = root else { return Err(invalid()) };
    if !ok || root.contains_key("error") {
        return Err(Error::user("Google rejected the connection. Reconnect Gmail; check the OAuth client, test users, and Gmail API setup."));
    }
    let access = root.get("access_token").and_then(Value::as_str).filter(|a| secret(a, 16384)).ok_or_else(invalid)?;
    let seconds = root.get("expires_in").and_then(Value::as_i64).filter(|s| (30..=86400).contains(s)).ok_or_else(invalid)?;
    if require_refresh && !root.contains_key("scope") {
        return Err(Error::user("Google did not confirm the requested Gmail scope."));
    }
    if let Some(scopes) = root.get("scope") {
        if !scopes.as_str().is_some_and(|s| s.split(' ').any(|x| x == SCOPE)) {
            return Err(Error::user("Read-only Gmail access was not granted."));
        }
    }
    let refresh = root.get("refresh_token").and_then(Value::as_str).unwrap_or(previous_refresh).to_string();
    if (require_refresh || !refresh.is_empty()) && !secret(&refresh, 8192) {
        return Err(Error::user("Google did not provide offline access. Remove the previous app grant in Google Account permissions and reconnect."));
    }
    Ok(GoogleTokens { access_token: access.into(), refresh_token: refresh, expires: Utc::now() + chrono::Duration::seconds(seconds) })
}

async fn get(http: &Client, path: &str, access: &str) -> Result<Value> {
    let response = http.get(format!("https://gmail.googleapis.com/gmail/v1/users/me/{path}")).bearer_auth(access).send().await.map_err(friendly_http)?;
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Error::user("Gmail access was denied. Reconnect Gmail and check Gmail API/OAuth permissions.")),
        StatusCode::TOO_MANY_REQUESTS => return Err(Error::user("Google is rate limiting mailbox access. Wait before trying again.")),
        s if !s.is_success() => return Err(Error::user("Google could not read the verification email. Try again later.")),
        _ => {}
    }
    read_json(response, 256000).await
}

/// The mailbox address for an access token.
pub async fn profile(http: &Client, access: &str) -> Result<String> {
    let doc = get(http, "profile", access).await?;
    email::normalize(doc.get("emailAddress").and_then(Value::as_str).ok_or_else(|| Error::user("Google returned an invalid profile."))?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailPurpose {
    LoginCode,
    VerifyEmail,
}

#[derive(Clone)]
pub struct RobloxMail {
    pub message_id: String,
    pub received: DateTime<Utc>,
    /// The six-digit code, or the verification link.
    pub value: String,
}

impl std::fmt::Debug for RobloxMail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RobloxMail [redacted]")
    }
}

/// Replay-protection digest stored in `GmailSettings.used_messages`.
pub fn digest(connection: &GmailConnection, mail: &RobloxMail) -> String {
    hex::encode(Sha256::digest(format!("{}:{}", connection.id.hyphenated(), mail.message_id).as_bytes()))
}

static USERNAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9_]{3,20}$").unwrap());
static MESSAGE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-zA-Z0-9_-]{1,128}$").unwrap());

/// Lists up to 10 matching messages and returns the first fresh, authenticated one not in `used`.
/// `progress` receives the reason a candidate was skipped.
#[allow(clippy::too_many_arguments)]
pub async fn find(http: &Client, access: &str, connection: &GmailConnection, username: &str, recipient: &str, purpose: MailPurpose, since: DateTime<Utc>, used: &[String]) -> Result<std::result::Result<RobloxMail, String>> {
    let recipient = email::normalize(recipient)?;
    if !USERNAME.is_match(username) {
        return Err(Error::user("A Roblox username is required to match verification mail."));
    }
    let sender = match purpose {
        MailPurpose::LoginCode => "{from:no-reply@roblox.com from:accounts@roblox.com}",
        MailPurpose::VerifyEmail => "{from:email_validate@roblox.com from:no-reply@roblox.com}",
    };
    let q = format!("{sender} after:{} to:{recipient} \"{username}\"", since.timestamp());
    let list = get(http, &format!("messages?maxResults=10&q={}", target::escape_data(&q)), access).await?;
    let none = "No new Roblox verification email was found in the connected Gmail yet.".to_string();
    let Some(messages) = list.get("messages").and_then(Value::as_array) else { return Ok(Err(none)) };
    let mut skipped: Option<String> = None;
    for item in messages.iter().take(10) {
        let Some(id) = item.get("id").and_then(Value::as_str).filter(|id| MESSAGE_ID.is_match(id)) else { continue };
        let message = get(http, &format!("messages/{id}?format=full"), access).await?;
        match parse_mail(&message, username, &recipient, purpose, since, Utc::now()) {
            Ok(found) => {
                if !used.contains(&digest(connection, &found)) {
                    return Ok(Ok(found));
                }
                skipped.get_or_insert_with(|| "This email was already used by the manager. Request a new code in Roblox.".into());
            }
            Err(Some(reason)) => {
                skipped.get_or_insert(reason);
            }
            Err(None) => {}
        }
    }
    Ok(Err(skipped.unwrap_or(none)))
}

fn rx(pattern: &str) -> Regex {
    RegexBuilder::new(pattern).case_insensitive(true).size_limit(1 << 22).build().unwrap()
}

fn matches(value: &str, pattern: &str) -> bool {
    rx(pattern).is_match(value)
}

/// `Display Name <user@host>` or `user@host` → lowercase address.
fn mail_address(value: &str) -> Option<String> {
    let value = value.trim();
    let inner = match (value.rfind('<'), value.rfind('>')) {
        (Some(a), Some(b)) if a < b => &value[a + 1..b],
        _ => value,
    };
    let inner = inner.trim().trim_matches('"');
    let (user, host) = inner.split_once('@')?;
    if user.is_empty() || host.is_empty() || inner.contains(char::is_whitespace) || host.contains('@') {
        return None;
    }
    Some(inner.to_ascii_lowercase())
}

/// Decodes HTML character references (named common ones and numeric).
pub fn html_decode(value: &str) -> String {
    static ENTITY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[a-zA-Z]{2,8});").unwrap());
    ENTITY
        .replace_all(value, |c: &regex::Captures| {
            let e = &c[1];
            let ch = if let Some(hex) = e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = e.strip_prefix('#') {
                dec.parse().ok().and_then(char::from_u32)
            } else {
                match e {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some('\u{a0}'),
                    "copy" => Some('©'),
                    "reg" => Some('®'),
                    "ndash" => Some('–'),
                    "mdash" => Some('—'),
                    "hellip" => Some('…'),
                    "rsquo" => Some('\u{2019}'),
                    "lsquo" => Some('\u{2018}'),
                    "rdquo" => Some('\u{201d}'),
                    "ldquo" => Some('\u{201c}'),
                    _ => None,
                }
            };
            ch.map(String::from).unwrap_or_else(|| c[0].to_string())
        })
        .into_owned()
}

/// RobloxMailParser.Parse. `Err(Some(reason))` explains a skipped candidate; `Err(None)` ignores it.
pub fn parse_mail(message: &Value, username: &str, recipient: &str, purpose: MailPurpose, since: DateTime<Utc>, now: DateTime<Utc>) -> std::result::Result<RobloxMail, Option<String>> {
    let skip = |reason: &str| Err(Some(reason.to_string()));
    let unsupported = || Some("The verification email format is not supported. Complete verification manually.".to_string());
    if !USERNAME.is_match(username) {
        return Err(None);
    }
    let recipient = email::normalize(recipient).map_err(|_| None)?;
    let id = message.get("id").and_then(Value::as_str).filter(|id| MESSAGE_ID.is_match(id)).ok_or(None)?;
    let millis: i64 = message.get("internalDate").and_then(Value::as_str).and_then(|d| d.parse().ok()).ok_or(None)?;
    let received = Utc.timestamp_millis_opt(millis).single().ok_or(None)?;
    if received < since {
        return skip("The email predates this login attempt. Request a new code in Roblox.");
    }
    if received < now - chrono::Duration::minutes(15) {
        return skip("The email code has expired. Request a new code in Roblox.");
    }
    if received > now + chrono::Duration::minutes(1) {
        return skip("The email timestamp is ahead of this PC. Check the Windows clock.");
    }
    let payload = message.get("payload").ok_or_else(unsupported)?;
    let headers = payload.get("headers").and_then(Value::as_array).ok_or_else(unsupported)?;
    let header = |name: &str| -> String {
        headers
            .iter()
            .find(|h| h.get("name").and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .and_then(|h| h.get("value").and_then(Value::as_str))
            .unwrap_or("")
            .to_string()
    };
    let Some(sender) = mail_address(&header("From")) else { return Err(None) };
    let allowed = match purpose {
        MailPurpose::LoginCode => ["no-reply@roblox.com", "accounts@roblox.com"],
        MailPurpose::VerifyEmail => ["email_validate@roblox.com", "no-reply@roblox.com"],
    };
    if !allowed.contains(&sender.as_str()) {
        return skip("The email sender is not a supported Roblox verification sender.");
    }
    // Use Gmail's first authentication result, never a later sender-supplied lookalike.
    let auth = header("Authentication-Results");
    if !matches(&auth, r"^mx\.google\.com\s*;") || !matches(&auth, r"(?:^|;)\s*dmarc=pass\b[^;]*\bheader\.from=roblox\.com(?:\s|;|$)") {
        return skip("Gmail did not authenticate this email as Roblox mail. Complete verification manually.");
    }
    let to_recipient = |value: String| value.split(',').filter_map(mail_address).any(|a| a.eq_ignore_ascii_case(&recipient));
    if !to_recipient(header("To")) && !to_recipient(header("Delivered-To")) {
        return skip("The email recipient differs from this account's associated address. Check the Gmail association or plus alias.");
    }
    let subject = header("Subject");
    let login_request = matches(&subject, &format!(r"^Roblox Login Request:\s*{}\s*$", regex::escape(username)));
    let subject_ok = match purpose {
        MailPurpose::LoginCode => login_request || matches(&subject, r"(?:2|two)[ -]step\s+verification|security\s+code|login\s+code"),
        MailPurpose::VerifyEmail => matches(&subject, r"verif(?:y|ication).{0,40}email|email.{0,40}verif(?:y|ication)"),
    };
    if !subject_ok {
        return skip("The email subject is not a supported verification message for this account.");
    }
    let (mut text, mut html, mut parts) = (String::new(), String::new(), 0);
    fn read(part: &Value, depth: usize, parts: &mut usize, text: &mut String, html: &mut String) -> bool {
        if depth > 8 {
            return true;
        }
        *parts += 1;
        if *parts > 32 {
            return true;
        }
        if part.get("filename").and_then(Value::as_str).is_some_and(|f| !f.is_empty()) {
            return true;
        }
        let mime = part.get("mimeType").and_then(Value::as_str).unwrap_or("");
        if mime == "text/plain" || mime == "text/html" {
            if let Some(data) = part.get("body").and_then(|b| b.get("data")).and_then(Value::as_str) {
                if data.len() > 88000 || text.len() + html.len() > 128000 {
                    return true;
                }
                let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(data.trim_end_matches('=')) else { return false };
                let decoded = String::from_utf8_lossy(&bytes);
                let target: &mut String = if mime == "text/plain" { &mut *text } else { &mut *html };
                target.push_str(&decoded);
                target.push('\n');
            }
        }
        if let Some(children) = part.get("parts").and_then(Value::as_array) {
            for child in children {
                if !read(child, depth + 1, parts, text, html) {
                    return false;
                }
            }
        }
        true
    }
    if !read(payload, 0, &mut parts, &mut text, &mut html) {
        return Err(unsupported());
    }
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| RegexBuilder::new(r"<script\b[^>]*>[\s\S]*?</script>|<style\b[^>]*>[\s\S]*?</style>").case_insensitive(true).build().unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]{0,2000}>").unwrap());
    let clean = html_decode(&TAG.replace_all(&SCRIPT.replace_all(&html, " "), " "));
    // Some Roblox login messages also include literal HTML in their text/plain alternative.
    let plain = html_decode(&TAG.replace_all(&text, " "));
    let content = format!("{plain}\n{clean}");
    // Ambiguous messages are left to the user rather than guessing between alt accounts.
    let account = format!(r"{}(?:[^A-Za-z0-9_]|$)", regex::escape(username));
    let greeting = matches(&content, &format!(r"(?:\bhi|\bhello|\bhey|\busername\s*:)\s+@?{account}"));
    let named_login = purpose == MailPurpose::LoginCode && login_request && matches(&content, &format!(r"\b(?:your\s+)?Roblox\s+account\s+@?{account}"));
    if !greeting && !named_login {
        return skip("The email does not identify the expected Roblox account in a supported format.");
    }
    if purpose == MailPurpose::LoginCode {
        static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[^0-9])([0-9]{6})(?:[^0-9]|$)").unwrap());
        let mut codes: Vec<String> = Vec::new();
        // Overlap-safe scan: step one char at a time past each match start.
        let mut start = 0;
        while let Some(c) = CODE.captures_at(&content, start) {
            let m = c.get(1).unwrap();
            if !codes.contains(&m.as_str().to_string()) {
                codes.push(m.as_str().to_string());
            }
            start = m.end();
        }
        return if codes.len() == 1 { Ok(RobloxMail { message_id: id.into(), received, value: codes.remove(0) }) } else { skip("The email does not contain one unambiguous six-digit code. Complete verification manually.") };
    }
    static LINK: LazyLock<Regex> = LazyLock::new(|| RegexBuilder::new("https://[^\\s<>\"']+").case_insensitive(true).build().unwrap());
    let links_text = format!("{text}\n{}", html_decode(&html));
    let mut links: Vec<String> = Vec::new();
    for m in LINK.find_iter(&links_text) {
        if is_verification_url(m.as_str()) && !links.iter().any(|l| l == m.as_str()) {
            links.push(m.as_str().to_string());
        }
    }
    if links.len() == 1 {
        Ok(RobloxMail { message_id: id.into(), received, value: links.remove(0) })
    } else {
        skip("The email does not contain one supported Roblox verification link.")
    }
}

pub fn is_verification_url(value: &str) -> bool {
    if value.len() > 6000 || value.chars().any(char::is_control) {
        return false;
    }
    let Ok(url) = url::Url::parse(value) else { return false };
    if !target::is_roblox_website(&url) || url.host_str() != Some("www.roblox.com") || url.fragment().is_some() || url.path().trim_end_matches('/') != "/account/settings/verify-email" {
        return false;
    }
    let q = url.query().unwrap_or("");
    !q.contains('&') && q.starts_with("ticket=") && q.len() > 7 && q.len() <= 5000
}

/// Roblox's account email status (RobloxEmailInfo).
#[derive(Debug, Clone)]
pub struct EmailInfo {
    pub address: String,
    pub verified: bool,
    pub masked: bool,
}

impl EmailInfo {
    pub fn parse(root: &Value) -> Result<Self> {
        let verified = root.get("verified").and_then(Value::as_bool).ok_or_else(|| Error::user("Roblox returned an unknown email status."))?;
        let mut address = root.get("emailAddress").and_then(Value::as_str).unwrap_or("").to_string();
        let masked = address.contains('*') || address.contains('•');
        if masked {
            static MASK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._+%*•-]+@[A-Za-z0-9.*•-]+\.[A-Za-z0-9*•-]+$").unwrap());
            if address.chars().count() > 254 || !MASK.is_match(&address) {
                return Err(Error::user("Roblox returned an unsupported masked email format. Check email verification in the browser."));
            }
            address = address.to_lowercase();
        } else if !address.is_empty() {
            address = email::normalize(&address)?;
        }
        if address.is_empty() && verified {
            return Err(Error::user("Roblox returned a verified email status without an address."));
        }
        Ok(Self { address, verified, masked })
    }

    pub fn exactly_matches(&self, recipient: &str) -> bool {
        !self.masked && self.address.eq_ignore_ascii_case(recipient)
    }

    pub fn could_match(&self, recipient: &str) -> bool {
        if !self.masked {
            return self.exactly_matches(recipient);
        }
        static STARS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[*•]+").unwrap());
        let mask = STARS.replace_all(&self.address, "*");
        let pattern = format!("^{}$", regex::escape(&mask).replace(r"\*", "[^@]*"));
        email::normalize(recipient).is_ok_and(|r| matches(&r, &pattern))
    }
}

/// `ram.email.*` requests from page code (EmailRequest).
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct EmailRequest {
    pub id: i64,
    pub action: String,
    pub mailbox: String,
    pub address: String,
    pub display_email: String,
    pub username: String,
    pub timeout_seconds: i64,
    pub replace_existing: bool,
}

impl std::fmt::Debug for EmailRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmailRequest [redacted]")
    }
}

impl EmailRequest {
    pub fn validate(&mut self) -> Result<()> {
        if self.timeout_seconds == 0 {
            self.timeout_seconds = 120;
        }
        let invalid = || Error::user("Invalid email operation.");
        if self.id < 1
            || !matches!(self.action.as_str(), "list" | "waitForCode" | "linkAndVerify")
            || !(1..=300).contains(&self.timeout_seconds)
            || self.mailbox.chars().count() > 254
            || self.mailbox.chars().any(char::is_control)
            || self.address.chars().count() > 254
            || self.username.chars().count() > 20
            || self.username.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        if self.action != "list" && self.mailbox.is_empty() {
            return Err(Error::user("Choose a connected Gmail mailbox."));
        }
        self.address = email::target(&self.address, &self.display_email)?;
        if !self.username.is_empty() && !USERNAME.is_match(&self.username) {
            return Err(Error::user("Enter a Roblox username for the email operation."));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn b64(s: &str) -> String {
        base64url(s.as_bytes())
    }

    fn message(subject: &str, body: &str, received: DateTime<Utc>, auth: &str) -> Value {
        json!({
            "id": "abc123",
            "internalDate": received.timestamp_millis().to_string(),
            "payload": {
                "mimeType": "multipart/alternative",
                "headers": [
                    {"name": "From", "value": "Roblox <no-reply@roblox.com>"},
                    {"name": "To", "value": "me@gmail.com"},
                    {"name": "Subject", "value": subject},
                    {"name": "Authentication-Results", "value": auth},
                ],
                "parts": [
                    {"mimeType": "text/plain", "body": {"data": b64(body)}},
                    {"mimeType": "text/html", "body": {"data": b64(&format!("<p>{body}</p><style>.x{{}}</style>"))}}
                ]
            }
        })
    }

    const AUTH: &str = "mx.google.com; dkim=pass; spf=pass; dmarc=pass (p=REJECT) header.from=roblox.com";

    #[test]
    fn parses_login_codes() {
        let now = Utc::now();
        let since = now - chrono::Duration::minutes(2);
        let m = message("Roblox Login Request: Builder_1", "Hi Builder_1, your code is 482913. Expires soon.", now - chrono::Duration::seconds(30), AUTH);
        let found = parse_mail(&m, "Builder_1", "me@gmail.com", MailPurpose::LoginCode, since, now).unwrap();
        assert_eq!(found.value, "482913");
        // Another account's name must not match.
        assert!(parse_mail(&m, "Builder", "me@gmail.com", MailPurpose::LoginCode, since, now).is_err());
        // Wrong recipient, unauthenticated mail and stale mail are skipped.
        assert!(parse_mail(&m, "Builder_1", "other@gmail.com", MailPurpose::LoginCode, since, now).is_err());
        let spoof = message("Roblox Login Request: Builder_1", "Hi Builder_1, 482913", now, "mx.google.com; dmarc=fail header.from=roblox.com");
        assert!(parse_mail(&spoof, "Builder_1", "me@gmail.com", MailPurpose::LoginCode, since, now).is_err());
        assert!(parse_mail(&m, "Builder_1", "me@gmail.com", MailPurpose::LoginCode, now, now).is_err());
        let two = message("Roblox Login Request: Builder_1", "Hi Builder_1, 482913 or 111222", now, AUTH);
        assert!(parse_mail(&two, "Builder_1", "me@gmail.com", MailPurpose::LoginCode, since, now).is_err());
    }

    #[test]
    fn parses_verification_links() {
        let now = Utc::now();
        let link = "https://www.roblox.com/account/settings/verify-email?ticket=abcDEF123";
        let m = message("Verify your email", &format!("Hello Builder_1, verify here: {link} thanks"), now, AUTH);
        let found = parse_mail(&m, "Builder_1", "me@gmail.com", MailPurpose::VerifyEmail, now - chrono::Duration::minutes(1), now).unwrap();
        assert_eq!(found.value, link);
        assert!(!is_verification_url("https://evil.com/account/settings/verify-email?ticket=x"));
        assert!(!is_verification_url("https://www.roblox.com/account/settings/verify-email?ticket=x&y=1"));
    }

    #[test]
    fn email_info_masks() {
        let info = EmailInfo::parse(&json!({"emailAddress": "m*****@gmail.com", "verified": true})).unwrap();
        assert!(info.masked && info.could_match("me@gmail.com") && !info.exactly_matches("me@gmail.com"));
        assert!(!info.could_match("you@yahoo.com"));
        let plain = EmailInfo::parse(&json!({"emailAddress": "Me@Gmail.com", "verified": false})).unwrap();
        assert!(plain.exactly_matches("me@gmail.com"));
    }

    #[test]
    fn decodes_entities_and_queries() {
        assert_eq!(html_decode("a&amp;b &#52;&#x32; &nbsp;"), "a&b 42 \u{a0}");
        let q = parse_query("state=a%2Bb&code=4%2F0A").unwrap();
        assert_eq!(q["state"], "a+b");
        assert_eq!(q["code"], "4/0A");
        assert!(parse_query("a=1&a=2").is_err());
    }
}

/// Page scripts for email 2FA prompts and verification links (BrowserEmailScripts).
pub mod scripts {
    use std::sync::LazyLock;

    use regex::Regex;

    use crate::{Error, Result};

    const OBSERVER: &str = include_str!("../assets/browser_email.js");

    pub const CONFIRM_VERIFICATION: &str = r#"(()=>{
  if (location.protocol !== 'https:' || location.hostname !== 'www.roblox.com' || (location.port && location.port !== '443') ||
      location.pathname.replace(/\/$/,'') !== '/account/settings/verify-email' || !new URLSearchParams(location.search).has('ticket')) return false;
  const buttons = [...document.querySelectorAll('button')].filter(e => e.getClientRects().length && !e.disabled &&
    e.getAttribute('aria-disabled') !== 'true' && /^verify (?:my |your )?email(?: address)?$/i.test(e.textContent.trim()));
  if (buttons.length !== 1) return false;
  buttons[0].click(); return true;
})();"#;

    pub fn new_key() -> String {
        format!("__ram_email_{}", uuid::Uuid::new_v4().simple())
    }

    fn key(value: &str) -> Result<String> {
        static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new("^__ram_email_[a-f0-9]{32}$").unwrap());
        if !KEY.is_match(value) {
            return Err(Error::user("Invalid email browser identifier."));
        }
        Ok(serde_json::to_string(value).unwrap())
    }

    /// Observes the login form and Roblox's email 2FA prompt in each new document.
    pub fn install(k: &str, username: &str) -> Result<String> {
        Ok(OBSERVER.replace("EMAIL_KEY", &key(k)?).replace("EXPECTED_USERNAME", &serde_json::to_string(username).unwrap()))
    }

    pub fn snapshot(k: &str) -> Result<String> {
        Ok(format!("window[{}]?.snapshot() ?? null;", key(k)?))
    }

    pub fn fill(k: &str, id: i64, code: &str, context: &str) -> Result<String> {
        Ok(format!("window[{}]?.fill({id},{},{}) ?? false;", key(k)?, serde_json::to_string(code).unwrap(), serde_json::to_string(context).unwrap()))
    }

    pub fn submit(k: &str, id: i64, code: &str, context: &str) -> Result<String> {
        Ok(format!("window[{}]?.submit({id},{},{}) ?? false;", key(k)?, serde_json::to_string(code).unwrap(), serde_json::to_string(context).unwrap()))
    }

    /// The email 2FA prompt currently shown, from `snapshot()`.
    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    pub struct Prompt {
        pub username: String,
        pub id: i64,
        pub document: String,
    }

    pub fn parse_prompt(json: &str) -> Option<Prompt> {
        let v: serde_json::Value = serde_json::from_str(json).ok()?;
        if v.get("kind")?.as_str()? != "email2fa" {
            return None;
        }
        Some(Prompt {
            username: v.get("username").and_then(|u| u.as_str()).unwrap_or("").to_string(),
            id: v.get("id")?.as_i64()?,
            document: v.get("documentId")?.as_str()?.to_string(),
        })
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn scripts() {
            let k = super::new_key();
            let s = super::install(&k, "Builder").unwrap();
            assert!(s.contains(&format!("const key = \"{k}\";")) && s.contains("let username = \"Builder\""));
            assert!(super::install("bad", "x").is_err());
            let p = super::parse_prompt(r#"{"documentId":"d","username":"Builder","kind":"email2fa","id":2,"filled":false}"#).unwrap();
            assert_eq!(p.id, 2);
            assert!(super::parse_prompt(r#"{"kind":"none"}"#).is_none());
        }
    }
}
