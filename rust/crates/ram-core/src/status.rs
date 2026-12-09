//! Age group, Robux balance and session-health parsing. Ported from AgeGroups.cs,
//! RobuxBalances.cs and SessionHealth.

use chrono::Utc;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::models::Account;

const AGE_LABELS: &[(&str, &str)] = &[
    ("Under9", "Under 9"),
    ("9To12", "9–12"),
    ("Under13", "Under 13"),
    ("13To15", "13–15"),
    ("16To17", "16–17"),
    ("18To20", "18–20"),
    ("Over21", "21+"),
    ("Over13", "13+"),
    ("Under18", "Under 18"),
    ("Over18", "18+"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgeGroupResult {
    pub group: String,
    pub is_checked: Option<bool>,
}

pub fn age_group_is_valid(value: &str) -> bool {
    value == "Unknown" || value == "Unchecked" || AGE_LABELS.iter().any(|(_, l)| *l == value)
}

fn age_invalid() -> Error {
    Error::user("Roblox returned an unexpected age-group response. Try Check status again later.")
}

/// Only known Roblox translation keys become labels. Never infer a bracket from a birthday.
pub fn parse_age_group(root: &Value) -> Result<AgeGroupResult> {
    let obj = root.as_object().ok_or_else(age_invalid)?;
    if obj.contains_key("errors") {
        return Err(age_invalid());
    }
    let unknown = |checked| AgeGroupResult { group: "Unknown".into(), is_checked: checked };
    match obj.get("isChecked") {
        None | Some(Value::Null) => return Ok(unknown(None)),
        Some(Value::Bool(false)) => return Ok(AgeGroupResult { group: "Unchecked".into(), is_checked: Some(false) }),
        Some(Value::Bool(true)) => {}
        _ => return Err(age_invalid()),
    }
    let key = match obj.get("ageGroupTranslationKey") {
        None | Some(Value::Null) => return Ok(unknown(Some(true))),
        Some(Value::String(k)) if k.chars().count() <= 150 => k,
        _ => return Err(age_invalid()),
    };
    for prefix in ["Label.AgeGroup", "Label.AgeBand"] {
        if let Some(rest) = key.strip_prefix(prefix) {
            if let Some((_, label)) = AGE_LABELS.iter().find(|(k, _)| *k == rest) {
                return Ok(AgeGroupResult { group: (*label).into(), is_checked: Some(true) });
            }
        }
    }
    Ok(unknown(Some(true)))
}

pub fn apply_age_group(account: &mut Account, result: &AgeGroupResult) -> Result<()> {
    if !age_group_is_valid(&result.group) || result.is_checked == Some(true) && result.group == "Unchecked" {
        return Err(age_invalid());
    }
    account.is_age_checked = result.is_checked;
    account.age_group = match result.is_checked {
        Some(false) => "Unchecked".into(),
        Some(true) => result.group.clone(),
        None => "Unknown".into(),
    };
    account.age_group_checked_at = Some(Utc::now());
    account.runtime.age_group_check_status = match result.is_checked {
        Some(false) => "Roblox reports that this account has not completed an age check.",
        None => "Roblox did not provide an age-check status.",
        Some(true) if result.group == "Unknown" => "Roblox did not provide a recognized age group.",
        Some(true) => "Status refreshed",
    }
    .into();
    Ok(())
}

pub fn age_group_failure(account: &mut Account, error: &Error) {
    account.runtime.age_group_check_status = match error {
        Error::Api { status: 401 | 403, .. } | Error::MissingSession => "Age-group check needs sign-in",
        Error::Api { status: 429, .. } => "Age-group check rate limited · retry later",
        _ => "Age-group check failed · retry",
    }
    .into();
}

pub fn parse_robux(root: &Value) -> Result<i64> {
    let err = || Error::user("Roblox returned an unexpected Robux balance. Try Check status again later.");
    let obj = root.as_object().ok_or_else(err)?;
    if obj.contains_key("errors") {
        return Err(err());
    }
    obj.get("robux").and_then(Value::as_i64).filter(|b| *b >= 0).ok_or_else(err)
}

pub fn apply_robux(account: &mut Account, balance: i64) -> Result<()> {
    if balance < 0 {
        return Err(Error::user("Invalid Robux balance."));
    }
    account.robux_balance = Some(balance);
    account.robux_checked_at = Some(Utc::now());
    account.runtime.robux_check_status = "Status refreshed".into();
    Ok(())
}

pub fn robux_failure(account: &mut Account, error: &Error) {
    account.runtime.robux_check_status = match error {
        Error::Api { status: 401 | 403, .. } | Error::MissingSession => "Robux check needs sign-in",
        Error::Api { status: 429, .. } => "Robux check rate limited · retry later",
        _ => "Robux check failed · retry",
    }
    .into();
}

pub fn session_failure(account: &mut Account, error: &Error) {
    account.runtime.session_checked_at = Some(Utc::now());
    account.runtime.session_status = match error {
        Error::Api { status: 401, .. } => "Expired · sign in",
        Error::Api { status: 403, .. } => "Verification needed",
        Error::MissingSession => "No session · sign in",
        _ => "Check failed · retry",
    }
    .into();
}

pub fn session_valid(account: &mut Account) {
    account.runtime.session_status = "Valid session".into();
    account.runtime.session_checked_at = Some(Utc::now());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn age_groups() {
        assert_eq!(parse_age_group(&json!({"isChecked": true, "ageGroupTranslationKey": "Label.AgeGroupOver21"})).unwrap().group, "21+");
        assert_eq!(parse_age_group(&json!({"isChecked": false})).unwrap().group, "Unchecked");
        assert_eq!(parse_age_group(&json!({})).unwrap().is_checked, None);
        assert_eq!(parse_robux(&json!({"robux": 1200})).unwrap(), 1200);
        assert!(parse_robux(&json!({"robux": -1})).is_err());
    }
}
