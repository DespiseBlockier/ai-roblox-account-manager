//! Moderation (ban / warning / account lock) parsing and labels. Ported from Moderation.cs.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::models::Account;
use crate::time;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModerationKind {
    #[default]
    Legacy = 0,
    Warning = 1,
    AccountVerification = 2,
    PermanentBan = 3,
}

impl Serialize for ModerationKind {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_i32(*self as i32)
    }
}
impl<'de> Deserialize<'de> for ModerationKind {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        match i32::deserialize(d)? {
            0 => Ok(Self::Legacy),
            1 => Ok(Self::Warning),
            2 => Ok(Self::AccountVerification),
            3 => Ok(Self::PermanentBan),
            _ => Err(serde::de::Error::custom("invalid moderation kind")),
        }
    }
}

fn is_default_kind(k: &ModerationKind) -> bool {
    *k == ModerationKind::Legacy
}
fn is_false(b: &bool) -> bool {
    !*b
}

/// Cached evidence from Roblox, not a prediction based on failed authentication.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ModerationRestriction {
    #[serde(with = "time::option", default)]
    pub began: Option<DateTime<Utc>>,
    #[serde(with = "time::option", default)]
    pub ends: Option<DateTime<Utc>>,
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "is_default_kind")]
    pub kind: ModerationKind,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_browser_warning: bool,
}

impl ModerationRestriction {
    pub fn new(began: Option<DateTime<Utc>>, ends: Option<DateTime<Utc>>, reason: String, kind: ModerationKind) -> Self {
        Self { began, ends, reason, kind, is_browser_warning: false }
    }
    pub fn requires_verification(&self) -> bool {
        self.kind == ModerationKind::AccountVerification
    }
    pub fn is_permanent_ban(&self) -> bool {
        self.kind == ModerationKind::PermanentBan
    }
    pub fn is_warning(&self) -> bool {
        self.kind == ModerationKind::Warning
            || self.kind == ModerationKind::Legacy
                && (self.is_browser_warning || matches!((self.began, self.ends), (Some(s), Some(e)) if s == e))
    }
    pub fn has_expired(&self, now: DateTime<Utc>) -> bool {
        !self.is_warning() && !self.requires_verification() && !self.is_permanent_ban() && matches!(self.ends, Some(e) if e <= now)
    }
    pub fn label(&self, now: DateTime<Utc>) -> String {
        if self.requires_verification() {
            "Verify account".into()
        } else if self.is_warning() {
            "Warning".into()
        } else if self.is_permanent_ban() {
            "Banned · permanent".into()
        } else if self.has_expired(now) {
            "Expired · reactivate".into()
        } else if let (Some(s), Some(e)) = (self.began, self.ends) {
            format!("Banned · {}", duration(e - s))
        } else {
            "Restricted · duration unknown".into()
        }
    }
    pub fn timing(&self) -> String {
        match self.ends {
            Some(end) if !self.is_warning() && !self.requires_verification() && !self.is_permanent_ban() => format!(
                "{}{}",
                if self.has_expired(Utc::now()) { "Ended " } else { "Ends " },
                time::local(&end, "%b %-d, %H:%M")
            ),
            _ => "Open browser for details".into(),
        }
    }
}

pub fn duration(value: Duration) -> String {
    let days = value.num_days();
    let hours = value.num_hours();
    if days >= 1 {
        let h = hours - days * 24;
        format!("{days} day{}{}", if days == 1 { "" } else { "s" }, if h > 0 { format!(" {h}h") } else { String::new() })
    } else if hours >= 1 {
        let m = value.num_minutes() - hours * 60;
        format!("{hours} hour{}{}", if hours == 1 { "" } else { "s" }, if m > 0 { format!(" {m}m") } else { String::new() })
    } else {
        let minutes = ((value.num_seconds() as f64) / 60.0).ceil().max(1.0) as i64;
        format!("{minutes} min")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestrictionSource {
    Moderation,
    AccountLock,
    Other(i32),
}

fn invalid() -> Error {
    Error::user("Roblox returned an unexpected moderation response. Open the account browser for details.")
}

fn date(root: &Value, key: &str) -> Result<Option<DateTime<Utc>>> {
    match root.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(t)) if !t.is_empty() && t.len() <= 100 => time::parse(t).map(Some).ok_or_else(invalid),
        _ => Err(invalid()),
    }
}

/// Parses `usermoderation.roblox.com/v1/not-approved`.
pub fn parse(root: &Value, expected_user_id: Option<i64>) -> Result<Option<ModerationRestriction>> {
    let obj = root.as_object().ok_or_else(invalid)?;
    if obj.contains_key("errors") {
        return Err(invalid());
    }
    let mut punished: i64 = 0;
    if let Some(user) = obj.get("punishedUserId").filter(|v| !v.is_null()) {
        punished = match user {
            Value::Number(n) => n.as_i64().ok_or_else(invalid)?,
            Value::String(s) if s.chars().all(|c| c.is_ascii_digit()) && !s.is_empty() => s.parse().map_err(|_| invalid())?,
            _ => return Err(invalid()),
        };
        if punished < 0 {
            return Err(invalid());
        }
        if let Some(expected) = expected_user_id {
            if punished > 0 && punished != expected {
                return Err(Error::user("Roblox returned moderation for a different account."));
            }
        }
    }
    let punishment = obj.get("punishmentTypeDescription").and_then(Value::as_str);
    let warning = punishment == Some("Warn");
    let permanent = punishment == Some("Delete");
    let typed = warning || permanent || punishment.is_some_and(|p| p.starts_with("Ban "));
    if !typed || punished == 0 {
        match obj.get("interventionId") {
            None | Some(Value::Null) => {
                if typed {
                    return Err(invalid());
                }
                return Ok(None);
            }
            Some(Value::Number(n)) if n.as_i64().is_some_and(|i| i > 0) => {}
            Some(Value::String(s)) if !s.is_empty() && s.len() <= 200 => {}
            _ => return Err(invalid()),
        }
    }
    let began = date(root, "beginDate")?;
    let ends = if permanent { None } else { date(root, "endDate")? };
    if let (Some(s), Some(e)) = (began, ends) {
        if e < s {
            return Err(invalid());
        }
    }
    let reason = match obj.get("messageToUser") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(t)) if t.chars().count() <= 4000 && !t.contains('\0') => t.clone(),
        _ => return Err(invalid()),
    };
    let kind = if permanent {
        ModerationKind::PermanentBan
    } else if warning {
        ModerationKind::Warning
    } else {
        ModerationKind::Legacy
    };
    Ok(Some(ModerationRestriction::new(began, ends, reason, kind)))
}

/// Parses `usermoderation.roblox.com/v2/not-approved`.
pub fn read_restriction_source(root: &Value) -> Result<Option<RestrictionSource>> {
    let obj = root.as_object().ok_or_else(invalid)?;
    if obj.contains_key("errors") {
        return Err(invalid());
    }
    let restriction = obj.get("restriction").ok_or_else(invalid)?;
    if restriction.is_null() {
        return Ok(None);
    }
    let source = restriction.get("source").and_then(Value::as_i64).filter(|k| *k > 0).ok_or_else(invalid)?;
    Ok(Some(match source {
        1 => RestrictionSource::Moderation,
        5 => RestrictionSource::AccountLock,
        other => RestrictionSource::Other(other as i32),
    }))
}

pub fn apply(account: &mut Account, restriction: Option<ModerationRestriction>) {
    let browser = restriction.as_ref().is_some_and(|r| r.is_browser_warning);
    account.restriction = restriction;
    account.moderation_checked_at = Some(Utc::now());
    account.runtime.moderation_check_status =
        if browser { "Warning seen in the account browser".into() } else { "Checked".into() };
}

pub fn failure(account: &mut Account, error: &Error) {
    account.runtime.moderation_check_status = match error {
        Error::Api { status: 401, .. } | Error::MissingSession => "Ban check needs sign-in",
        Error::Api { status: 429, .. } => "Ban check rate limited · retry later",
        _ => "Ban check failed · retry",
    }
    .into();
}

pub(crate) fn details(account: &Account) -> String {
    let full = "%A, %B %-d, %Y %H:%M";
    let mut s = account.moderation_label() + "\n";
    if let Some(r) = &account.restriction {
        let now = Utc::now();
        if r.requires_verification() {
            s += "\nRoblox locked this account. Open the account browser to verify it.";
        } else if r.is_warning() {
            if let Some(b) = r.began {
                s += &format!("\nIssued: {}", time::local(&b, full));
            }
            s += "\nOpen the account browser to review this warning.";
        } else {
            s += &match r.began {
                Some(b) => format!("\nStarted: {}", time::local(&b, full)),
                None => "\nStart date unavailable".into(),
            };
            s += &if r.is_permanent_ban() {
                "\nNo scheduled end.".to_string()
            } else if let Some(e) = r.ends {
                format!("\nEnds: {}", time::local(&e, full))
            } else {
                "\nRoblox did not provide an end date. Duration is unknown.".into()
            };
            if let (Some(b), Some(e)) = (r.began, r.ends) {
                if e > b {
                    s += &format!("\nDuration: {}", duration(e - b));
                }
            }
            if r.has_expired(now) {
                s += "\nThe end time has passed. Open the browser to review/reactivate; this does not confirm the account is unbanned.";
            }
        }
        if !r.reason.is_empty() {
            s += &format!("\n\nRoblox message:\n{}", r.reason);
        }
        s += "\n";
    }
    s += &format!("\n{}", account.runtime.moderation_check_status);
    if let Some(t) = account.moderation_checked_at {
        s += &format!("\nLast successful check: {}", time::local(&t, full));
    }
    s + "\n\nChecks run at startup and every 5 minutes while the manager is open. Check status refreshes selected accounts. A failed check keeps the last known result."
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_temporary_ban() {
        let r = parse(
            &json!({"punishedUserId": 5, "punishmentTypeDescription": "Ban 3 Days", "beginDate": "2026-01-01T00:00:00Z", "endDate": "2026-01-04T02:00:00Z", "messageToUser": "x"}),
            Some(5),
        )
        .unwrap()
        .unwrap();
        assert_eq!(r.kind, ModerationKind::Legacy);
        assert_eq!(duration(r.ends.unwrap() - r.began.unwrap()), "3 days 2h");
    }

    #[test]
    fn permanent_and_none() {
        let r = parse(&json!({"punishedUserId": 5, "punishmentTypeDescription": "Delete", "endDate": "2026-01-04T00:00:00Z"}), Some(5)).unwrap().unwrap();
        assert!(r.is_permanent_ban() && r.ends.is_none());
        assert!(parse(&json!({}), None).unwrap().is_none());
        assert!(parse(&json!({"punishedUserId": 6, "punishmentTypeDescription": "Warn"}), Some(5)).is_err());
    }

    #[test]
    fn serializes_like_dotnet() {
        let r = ModerationRestriction::new(None, None, String::new(), ModerationKind::Legacy);
        assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"Began":null,"Ends":null,"Reason":""}"#);
        let w = ModerationRestriction::new(None, None, String::new(), ModerationKind::Warning);
        assert!(serde_json::to_string(&w).unwrap().contains(r#""Kind":1"#));
    }
}
