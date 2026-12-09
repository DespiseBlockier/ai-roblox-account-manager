//! Vault data model. Field names and shapes match the C# app's System.Text.Json output
//! (PascalCase, GUID strings, ISO dates, integer enums) so both apps share one vault.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::moderation::ModerationRestriction;
use crate::time;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Account {
    pub id: Uuid,
    pub user_id: i64,
    pub username: String,
    pub display_name: String,
    pub alias: String,
    pub group: String,
    pub notes: String,
    pub favorite: bool,
    #[serde(with = "time::option")]
    pub last_used: Option<DateTime<Utc>>,
    pub saved_target: String,
    pub saved_job: String,
    pub saved_password: String,
    pub session_cookie: String,
    pub gmail_connection_id: Option<Uuid>,
    pub email_address: String,
    pub auto_email_codes: bool,
    #[serde(with = "time::option")]
    pub email_verified_at: Option<DateTime<Utc>>,
    pub session_needs_restore: bool,
    pub robux_balance: Option<i64>,
    #[serde(with = "time::option")]
    pub robux_checked_at: Option<DateTime<Utc>>,
    pub age_group: String,
    pub is_age_checked: Option<bool>,
    #[serde(with = "time::option")]
    pub age_group_checked_at: Option<DateTime<Utc>>,
    pub restriction: Option<ModerationRestriction>,
    #[serde(with = "time::option")]
    pub moderation_checked_at: Option<DateTime<Utc>>,

    // Runtime-only state, never written to the vault.
    #[serde(skip)]
    pub runtime: AccountRuntime,
}

#[derive(Clone, Debug)]
pub struct AccountRuntime {
    pub session_status: String,
    pub session_checked_at: Option<DateTime<Utc>>,
    pub robux_check_status: String,
    pub age_group_check_status: String,
    pub moderation_check_status: String,
}

impl Default for AccountRuntime {
    fn default() -> Self {
        Self {
            session_status: "Not checked".into(),
            session_checked_at: None,
            robux_check_status: "Not refreshed this session".into(),
            age_group_check_status: "Status not refreshed this session".into(),
            moderation_check_status: "Not checked this session".into(),
        }
    }
}

impl Default for Account {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            user_id: 0,
            username: "New account".into(),
            display_name: "Sign in to connect".into(),
            alias: String::new(),
            group: "Default".into(),
            notes: String::new(),
            favorite: false,
            last_used: None,
            saved_target: String::new(),
            saved_job: String::new(),
            saved_password: String::new(),
            session_cookie: String::new(),
            gmail_connection_id: None,
            email_address: String::new(),
            auto_email_codes: false,
            email_verified_at: None,
            session_needs_restore: false,
            robux_balance: None,
            robux_checked_at: None,
            age_group: "Unknown".into(),
            is_age_checked: None,
            age_group_checked_at: None,
            restriction: None,
            moderation_checked_at: None,
            runtime: AccountRuntime::default(),
        }
    }
}

impl Account {
    pub fn label(&self) -> &str {
        if self.alias.trim().is_empty() { &self.display_name } else { &self.alias }
    }
    pub fn initial(&self) -> String {
        self.username.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into())
    }
    pub fn handle(&self) -> String {
        if self.user_id > 0 { format!("@{}", self.username) } else { "Login required".into() }
    }
    pub fn credential_label(&self) -> &'static str {
        if self.saved_password.is_empty() { "No saved password" } else { "Password saved" }
    }
    pub fn note_preview(&self) -> String {
        self.notes.replace(['\r', '\n'], " ")
    }
    pub fn last_used_label(&self) -> String {
        self.last_used.map(|t| time::local(&t, "%b %-d, %H:%M")).unwrap_or_else(|| "Never launched".into())
    }
    pub fn session_check_label(&self) -> String {
        match self.runtime.session_checked_at {
            Some(t) => format!("Last checked {}", time::local(&t, "%b %-d, %H:%M:%S")),
            None => "This session has not been checked yet.".into(),
        }
    }
    pub fn session_tone(&self) -> Tone {
        let s = &self.runtime.session_status;
        if s.starts_with("Valid") { Tone::Good } else if s.contains("Expired") || s.contains("Wrong account") { Tone::Bad } else { Tone::Neutral }
    }
    pub fn robux_label(&self) -> String {
        match self.robux_balance {
            Some(v) => format!(
                "Robux: {}{}",
                group_thousands(v),
                if self.runtime.robux_check_status == "Status refreshed" { "" } else { " (cached)" }
            ),
            None => "Robux: Unchecked".into(),
        }
    }
    pub fn robux_details(&self) -> String {
        let mut s = format!("{}\n{}", self.robux_label(), self.runtime.robux_check_status);
        if let Some(t) = self.robux_checked_at {
            s += &format!("\nLast successful check: {}", time::local(&t, "%A, %B %-d, %Y %H:%M"));
        }
        s + "\nCheck status refreshes the available Robux balance. Failed checks retain the last confirmed value."
    }
    pub fn age_group_label(&self) -> String {
        let value = if self.is_age_checked == Some(false) || self.age_group == "Unchecked" {
            "Unchecked"
        } else if self.is_age_checked == Some(true) {
            self.age_group.as_str()
        } else {
            "Unknown"
        };
        format!("Age group: {value}")
    }
    pub fn age_group_details(&self) -> String {
        let check = match self.is_age_checked { Some(true) => "Completed", Some(false) => "Unchecked", None => "Unknown" };
        let mut s = format!("{}\nAge check: {check}\n{}", self.age_group_label(), self.runtime.age_group_check_status);
        if let Some(t) = self.age_group_checked_at {
            s += &format!("\nLast successful check: {}", time::local(&t, "%A, %B %-d, %Y %H:%M"));
        }
        s + "\nReported by Roblox. Check status refreshes it. Failed checks keep the last confirmed status."
    }
    pub fn has_restriction(&self) -> bool {
        matches!(&self.restriction, Some(r) if !r.is_warning() && !r.requires_verification())
    }
    pub fn moderation_label(&self) -> String {
        match &self.restriction {
            Some(r) => r.label(Utc::now()),
            None if self.moderation_checked_at.is_none() => "Ban not checked".into(),
            None => "No active ban".into(),
        }
    }
    pub fn moderation_timing(&self) -> String {
        self.restriction.as_ref().map(|r| r.timing()).unwrap_or_default()
    }
    pub fn moderation_tone(&self) -> Tone {
        match &self.restriction {
            None => Tone::Neutral,
            Some(r) if r.is_warning() => Tone::Warning,
            Some(r) if r.has_expired(Utc::now()) => Tone::Caution,
            Some(_) => Tone::Bad,
        }
    }
    pub fn moderation_details(&self) -> String {
        crate::moderation::details(self)
    }
    pub fn email_label(&self) -> String {
        if self.email_address.is_empty() {
            return "Not linked".into();
        }
        match self.email_verified_at {
            None => format!("{} · Roblox email status not checked", self.email_address),
            Some(t) => format!("{} · Last verified {}", self.email_address, time::local(&t, "%x %H:%M")),
        }
    }
    /// Matches the C# placeholder cleanup from v1.0.
    pub fn is_legacy_placeholder(&self) -> bool {
        self.user_id == 0
            && self.username == "New account"
            && self.display_name == "Sign in to connect"
            && self.alias.is_empty()
            && self.notes.is_empty()
            && self.saved_password.is_empty()
            && self.session_cookie.is_empty()
    }
}

/// Colour intent for status text; the UI maps these to theme colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Good,
    Neutral,
    Warning,
    Caution,
    Bad,
}

impl Tone {
    /// The exact colours used by the WPF app.
    pub fn hex(self) -> u32 {
        match self {
            Tone::Good => 0xC3F27D,
            Tone::Neutral => 0xA9B3C5,
            Tone::Warning => 0xFFE26A,
            Tone::Caution => 0xF6C977,
            Tone::Bad => 0xFF927D,
        }
    }
}

pub fn group_thousands(v: i64) -> String {
    let digits = v.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if v < 0 { format!("-{out}") } else { out }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct GameBookmark {
    pub name: String,
    pub target: String,
    pub job: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AppState {
    pub version: i32,
    pub authentication: VaultAuthentication,
    pub gmail: GmailSettings,
    pub settings: AppSettings,
    pub accounts: Vec<Account>,
    pub favorites: Vec<GameBookmark>,
    pub recent: Vec<GameBookmark>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            version: 2,
            authentication: VaultAuthentication::default(),
            gmail: GmailSettings::default(),
            settings: AppSettings::default(),
            accounts: Vec::new(),
            favorites: Vec::new(),
            recent: Vec::new(),
        }
    }
}

impl AppState {
    pub fn account(&self, id: Uuid) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }
    pub fn account_mut(&mut self, id: Uuid) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }
    pub fn uses_gmail(&self) -> bool {
        !self.gmail.client.client_id.is_empty() || !self.gmail.connections.is_empty()
    }
    pub fn remove_legacy_placeholders(&mut self) -> usize {
        let before = self.accounts.len();
        self.accounts.retain(|a| !a.is_legacy_placeholder());
        before - self.accounts.len()
    }
    /// Distinct manager groups, "Default" first.
    pub fn groups(&self) -> Vec<String> {
        let mut groups: Vec<String> = self.accounts.iter().map(|a| a.group.clone()).collect();
        groups.sort_by_key(|g| g.to_lowercase());
        groups.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        groups
    }
    /// Adds a target to Recent (most recent first, at most 30, no duplicates).
    pub fn remember_recent(&mut self, target: &str, job: &str) {
        self.recent.retain(|g| !(g.target == target && g.job == job));
        self.recent.insert(0, GameBookmark { name: target.chars().take(100).collect(), target: target.into(), job: job.into() });
        self.recent.truncate(30);
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AppSettings {
    pub automatic_updates: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase", default)]
pub struct VaultAuthentication {
    pub enabled: bool,
    pub id: Uuid,
    pub secret: String,
    pub recovery_hashes: Vec<String>,
    pub last_accepted_step: i64,
}

impl Default for VaultAuthentication {
    fn default() -> Self {
        Self { enabled: false, id: Uuid::nil(), secret: String::new(), recovery_hashes: Vec::new(), last_accepted_step: -1 }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct GmailSettings {
    pub client: GoogleDesktopClient,
    pub connections: Vec<GmailConnection>,
    pub used_messages: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct GoogleDesktopClient {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct GmailConnection {
    pub id: Uuid,
    pub address: String,
    pub refresh_token: String,
    pub automatic_login_codes: bool,
}

impl Default for GmailConnection {
    fn default() -> Self {
        Self { id: Uuid::new_v4(), address: String::new(), refresh_token: String::new(), automatic_login_codes: true }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RobloxIdentity {
    pub id: i64,
    pub name: String,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GameServer {
    pub id: String,
    pub playing: i32,
    pub max_players: i32,
    pub ping: Option<i32>,
    pub fps: Option<f64>,
    /// Opaque per-player tokens Roblox lists for the server (used only for avatar matching).
    pub player_tokens: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ServerPage {
    pub servers: Vec<GameServer>,
    pub next_cursor: Option<String>,
}

// Deliberately redacted: these types hold passwords, cookies, secrets or tokens.
macro_rules! redacted_debug {
    ($($t:ty),*) => {$(
        impl std::fmt::Debug for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, concat!(stringify!($t), " [redacted]"))
            }
        }
    )*};
}
redacted_debug!(Account, VaultAuthentication, GmailSettings, GoogleDesktopClient, GmailConnection);
