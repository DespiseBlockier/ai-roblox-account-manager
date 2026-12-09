//! Bulk edit preview/apply. Ported from BulkEditing.cs.

use uuid::Uuid;

use crate::error::{Error, Result};
use crate::models::AppState;

#[derive(Clone, Debug, Default)]
pub struct BulkChanges {
    pub group: Option<String>,
    pub alias_template: Option<String>,
    pub notes: Option<String>,
    pub append_notes: bool,
    pub favorite: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BulkPreview {
    pub id: Uuid,
    pub username: String,
    pub group: String,
    pub alias: String,
    pub notes: String,
    pub favorite: bool,
}

pub fn preview(state: &AppState, ids: &[Uuid], changes: &BulkChanges) -> Result<Vec<BulkPreview>> {
    if ids.is_empty() {
        return Err(Error::user("Select accounts to edit."));
    }
    if changes.group.is_none() && changes.alias_template.is_none() && changes.notes.is_none() && changes.favorite.is_none() {
        return Err(Error::user("Choose at least one field to apply."));
    }
    let mut out = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let a = state.account(*id).ok_or_else(|| Error::user("An account was removed while editing."))?;
        let group = match &changes.group {
            None => a.group.clone(),
            Some(g) if g.trim().is_empty() => "Default".into(),
            Some(g) => g.trim().into(),
        };
        let alias = match &changes.alias_template {
            None => a.alias.clone(),
            Some(t) => t
                .replace("{username}", &a.username)
                .replace("{displayName}", &a.display_name)
                .replace("{index}", &(i + 1).to_string()),
        };
        let notes = match &changes.notes {
            None => a.notes.clone(),
            Some(n) if changes.append_notes && !a.notes.is_empty() && !n.is_empty() => format!("{}\n{n}", a.notes),
            Some(n) if changes.append_notes && n.is_empty() => a.notes.clone(),
            Some(n) => n.clone(),
        };
        let u16 = |s: &str| s.encode_utf16().count();
        if u16(&group) > 80 || group.chars().any(char::is_control) || u16(&alias) > 80 || alias.contains('\0') || u16(&notes) > 4000 || notes.contains('\0') {
            return Err(Error::user(
                "An edited value exceeds its limit (group/alias: 80, notes: 4,000 characters). Check the preview and alias expansion.",
            ));
        }
        out.push(BulkPreview { id: *id, username: format!("@{}", a.username), group, alias, notes, favorite: changes.favorite.unwrap_or(a.favorite) });
    }
    Ok(out)
}

pub fn apply(state: &mut AppState, ids: &[Uuid], changes: &BulkChanges, save: impl FnOnce(&mut AppState) -> Result<()>) -> Result<()> {
    let next = preview(state, ids, changes)?;
    let snapshot = state.accounts.clone();
    for p in &next {
        let a = state.account_mut(p.id).unwrap();
        a.group = p.group.clone();
        a.alias = p.alias.clone();
        a.notes = p.notes.clone();
        a.favorite = p.favorite;
    }
    save(state).inspect_err(|_| state.accounts = snapshot)
}

/// Saves pending note drafts in one write (Notes tab).
pub fn apply_notes(state: &mut AppState, drafts: &[(Uuid, String)], save: impl FnOnce(&mut AppState) -> Result<()>) -> Result<()> {
    if drafts.iter().any(|(_, n)| n.encode_utf16().count() > 4000 || n.contains('\0')) {
        return Err(Error::user("Notes must be at most 4,000 characters without null characters."));
    }
    let snapshot = state.accounts.clone();
    let mut changed = false;
    for (id, n) in drafts {
        if let Some(a) = state.account_mut(*id) {
            a.notes = n.clone();
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    save(state).inspect_err(|_| state.accounts = snapshot)
}
