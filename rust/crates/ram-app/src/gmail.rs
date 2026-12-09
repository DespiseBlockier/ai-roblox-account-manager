//! GmailService: Gmail connections kept in the vault, cached access tokens, finding and consuming
//! Roblox verification mail, and local account ↔ mailbox associations.

use std::time::Duration;

use chrono::{DateTime, Utc};
use gpui_kit::*;
use ram_core::gmail::{self, MailPurpose, RobloxMail};
use ram_core::models::{Account, GmailConnection, RobloxIdentity};
use ram_core::{email, Error, Result};
use uuid::Uuid;

use crate::manager::Manager;
use crate::rt;

fn canceled<T>(_: T) -> Error {
    Error::Canceled
}

pub fn list(m: &Manager) -> serde_json::Value {
    serde_json::Value::Array(
        m.state.gmail.connections.iter().map(|c| serde_json::json!({"id": c.id.hyphenated().to_string(), "address": c.address, "automaticLoginCodes": c.automatic_login_codes})).collect(),
    )
}

pub fn resolve(m: &Manager, mailbox: &str) -> Result<GmailConnection> {
    m.state
        .gmail
        .connections
        .iter()
        .find(|c| c.id.hyphenated().to_string().eq_ignore_ascii_case(mailbox) || c.address.eq_ignore_ascii_case(mailbox))
        .cloned()
        .ok_or_else(|| Error::user("Connect this Gmail mailbox in Settings → Gmail first."))
}

/// The Roblox recipient can be a forwarding address; reads stay limited to this mailbox.
pub fn recipient(connection: &GmailConnection, address: &str) -> Result<String> {
    email::normalize(if address.is_empty() { &connection.address } else { address })
}

pub fn has_automatic(m: &Manager) -> bool {
    m.state.gmail.connections.iter().any(|c| c.automatic_login_codes)
}

/// Mailboxes used to fill email 2FA codes for this account's sign-in.
pub fn for_login(m: &Manager, account: Option<&Account>) -> Vec<(GmailConnection, String)> {
    let connections = &m.state.gmail.connections;
    match account.and_then(|a| a.gmail_connection_id.map(|id| (a, id))) {
        Some((a, id)) => connections
            .iter()
            .filter(|c| c.id == id && a.auto_email_codes && c.automatic_login_codes)
            .map(|c| (c.clone(), if a.email_address.is_empty() { c.address.clone() } else { a.email_address.clone() }))
            .collect(),
        None => connections.iter().filter(|c| c.automatic_login_codes).map(|c| (c.clone(), c.address.clone())).collect(),
    }
}

pub fn known_login(m: &Manager, connection: Uuid, username: &str, address: &str) -> bool {
    m.state.accounts.iter().any(|a| a.username.eq_ignore_ascii_case(username) && a.gmail_connection_id == Some(connection) && a.email_address.eq_ignore_ascii_case(address))
}

fn is_connected(m: &Manager, id: Uuid) -> bool {
    m.state.gmail.connections.iter().any(|c| c.id == id)
}

/// Saves the mailbox association for one account (Bind).
pub fn bind(m: &mut Manager, account: Uuid, connection: &GmailConnection, address: &str, automatic: bool, verified: bool) -> Result<()> {
    let address = recipient(connection, address)?;
    let snapshot = m.state.accounts.clone();
    let a = m.state.account_mut(account).ok_or_else(|| Error::user("This account entry is no longer active."))?;
    let same = a.gmail_connection_id == Some(connection.id) && a.email_address == address;
    a.gmail_connection_id = Some(connection.id);
    a.email_address = address;
    a.auto_email_codes = automatic;
    a.email_verified_at = if verified { Some(Utc::now()) } else if same { a.email_verified_at } else { None };
    m.save().inspect_err(|_| m.state.accounts = snapshot)
}

/// Local association for several accounts; `None` clears it (Associate).
pub fn associate(m: &mut Manager, accounts: &[Uuid], connection: Option<&GmailConnection>, address: &str, automatic: bool) -> Result<()> {
    let address = match connection {
        Some(c) => recipient(c, address)?,
        None => String::new(),
    };
    let snapshot = m.state.accounts.clone();
    for id in accounts {
        if let Some(a) = m.state.account_mut(*id) {
            a.gmail_connection_id = connection.map(|c| c.id);
            a.email_address = address.clone();
            a.auto_email_codes = connection.is_some() && automatic;
            a.email_verified_at = None;
        }
    }
    m.save().inspect_err(|_| m.state.accounts = snapshot)
}

pub fn remove(m: &mut Manager, id: Uuid) -> Result<()> {
    let snapshot = (m.state.gmail.connections.clone(), m.state.accounts.clone());
    m.state.gmail.connections.retain(|c| c.id != id);
    for a in m.state.accounts.iter_mut().filter(|a| a.gmail_connection_id == Some(id)) {
        a.gmail_connection_id = None;
        a.email_address.clear();
        a.auto_email_codes = false;
        a.email_verified_at = None;
    }
    match m.save() {
        Ok(()) => {
            m.gmail_tokens.remove(&id);
            Ok(())
        }
        Err(e) => {
            (m.state.gmail.connections, m.state.accounts) = snapshot;
            Err(e)
        }
    }
}

pub fn set_automatic(m: &mut Manager, id: Uuid, automatic: bool) -> Result<()> {
    let snapshot = m.state.gmail.connections.clone();
    if let Some(c) = m.state.gmail.connections.iter_mut().find(|c| c.id == id) {
        c.automatic_login_codes = automatic;
    }
    m.save().inspect_err(|_| m.state.gmail.connections = snapshot)
}

pub fn import_client(m: &mut Manager, json: &str) -> Result<()> {
    if !m.state.gmail.connections.is_empty() {
        return Err(Error::user("Disconnect existing Gmail connections before changing the OAuth client."));
    }
    let next = email::parse_client(json)?;
    let previous = std::mem::replace(&mut m.state.gmail.client, next);
    m.save().inspect_err(|_| m.state.gmail.client = previous)
}

/// Marks a message used so it is never filled twice (Consume).
pub fn consume(m: &mut Manager, connection: &GmailConnection, mail: &RobloxMail) -> Result<()> {
    if !is_connected(m, connection.id) {
        return Err(Error::user("This Gmail mailbox was disconnected."));
    }
    let digest = gmail::digest(connection, mail);
    if m.state.gmail.used_messages.contains(&digest) {
        return Err(Error::user("This verification email has already been used by the manager."));
    }
    let previous = m.state.gmail.used_messages.clone();
    m.state.gmail.used_messages.push(digest);
    let excess = m.state.gmail.used_messages.len().saturating_sub(256);
    m.state.gmail.used_messages.drain(..excess);
    m.save().inspect_err(|_| m.state.gmail.used_messages = previous)
}

/// Google sign-in in the system browser, then stores the refresh token (Connect).
pub async fn connect(manager: WeakEntity<Manager>, cx: &mut AsyncApp) -> Result<String> {
    let (http, config, count) = manager.read_with(cx, |m, _| (m.gmail_http.clone(), m.state.gmail.client.clone(), m.state.gmail.connections.len())).map_err(canceled)?;
    if count >= 20 {
        return Err(Error::user("Connect at most 20 Gmail mailboxes."));
    }
    let (tokens, address) = rt::run(async move {
        let tokens = gmail::connect(&http, &config, |url| {
            let _ = open::that_detached(url);
        })
        .await?;
        let address = gmail::profile(&http, &tokens.access_token).await?;
        Ok((tokens, address))
    })
    .await?;
    manager
        .update(cx, |m, cx| -> Result<String> {
            let snapshot = m.state.gmail.connections.clone();
            let id = match m.state.gmail.connections.iter_mut().find(|c| c.address == address) {
                Some(c) => {
                    c.refresh_token = tokens.refresh_token.clone();
                    c.id
                }
                None => {
                    let c = GmailConnection { address: address.clone(), refresh_token: tokens.refresh_token.clone(), ..Default::default() };
                    let id = c.id;
                    m.state.gmail.connections.push(c);
                    id
                }
            };
            if let Err(e) = m.save() {
                m.state.gmail.connections = snapshot;
                return Err(e);
            }
            m.gmail_tokens.insert(id, tokens);
            cx.notify();
            Ok(address)
        })
        .map_err(canceled)?
}

/// A valid access token for the mailbox, refreshing (and re-checking the address) when needed.
pub async fn access(manager: &WeakEntity<Manager>, id: Uuid, force: bool, cx: &mut AsyncApp) -> Result<String> {
    let (http, config, connection, cached) = manager
        .read_with(cx, |m, _| {
            (m.gmail_http.clone(), m.state.gmail.client.clone(), m.state.gmail.connections.iter().find(|c| c.id == id).cloned(), m.gmail_tokens.get(&id).cloned())
        })
        .map_err(canceled)?;
    let connection = connection.ok_or_else(|| Error::user("This Gmail mailbox was disconnected."))?;
    if let Some(t) = cached.filter(|t| !force && t.expires > Utc::now() + chrono::Duration::minutes(1)) {
        return Ok(t.access_token);
    }
    let refresh_token = connection.refresh_token.clone();
    let (tokens, address) = rt::run(async move {
        let tokens = gmail::refresh(&http, &config, &refresh_token).await?;
        let address = gmail::profile(&http, &tokens.access_token).await?;
        Ok((tokens, address))
    })
    .await?;
    if !address.eq_ignore_ascii_case(&connection.address) {
        return Err(Error::user("The Google connection no longer matches this mailbox. Reconnect Gmail."));
    }
    manager
        .update(cx, |m, _| -> Result<String> {
            let Some(c) = m.state.gmail.connections.iter_mut().find(|c| c.id == id) else {
                return Err(Error::user("This Gmail mailbox was disconnected."));
            };
            if c.refresh_token != tokens.refresh_token {
                let old = std::mem::replace(&mut c.refresh_token, tokens.refresh_token.clone());
                if let Err(e) = m.save() {
                    if let Some(c) = m.state.gmail.connections.iter_mut().find(|c| c.id == id) {
                        c.refresh_token = old;
                    }
                    return Err(e);
                }
            }
            let access = tokens.access_token.clone();
            m.gmail_tokens.insert(id, tokens);
            Ok(access)
        })
        .map_err(canceled)?
}

pub async fn test(manager: WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp) -> Result<()> {
    access(&manager, id, true, cx).await.map(|_| ())
}

/// One search. `Ok(Err(reason))` means nothing usable yet.
pub async fn find(manager: &WeakEntity<Manager>, connection: &GmailConnection, username: &str, address: &str, purpose: MailPurpose, since: DateTime<Utc>, cx: &mut AsyncApp) -> Result<std::result::Result<RobloxMail, String>> {
    let recipient = recipient(connection, address)?;
    let token = access(manager, connection.id, false, cx).await?;
    let (http, used) = manager.read_with(cx, |m, _| (m.gmail_http.clone(), m.state.gmail.used_messages.clone())).map_err(canceled)?;
    let (c, user) = (connection.clone(), username.to_string());
    let found = rt::run(async move { gmail::find(&http, &token, &c, &user, &recipient, purpose, since, &used).await }).await?;
    if !manager.read_with(cx, |m, _| is_connected(m, connection.id)).unwrap_or(false) {
        return Err(Error::user("This Gmail mailbox was disconnected."));
    }
    Ok(found)
}

/// Polls every 5 s until a matching message arrives or `timeout` passes (Wait).
pub async fn wait(manager: &WeakEntity<Manager>, connection: &GmailConnection, username: &str, address: &str, purpose: MailPurpose, since: DateTime<Utc>, timeout: Duration, stopped: &dyn Fn() -> bool, cx: &mut AsyncApp) -> Result<RobloxMail> {
    if timeout < Duration::from_secs(1) || timeout > Duration::from_secs(300) {
        return Err(Error::user("Choose an email wait of 1–300 seconds."));
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if stopped() {
            return Err(Error::Canceled);
        }
        if let Ok(found) = find(manager, connection, username, address, purpose, since, cx).await? {
            return Ok(found);
        }
        let next = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < next {
            if stopped() {
                return Err(Error::Canceled);
            }
            if std::time::Instant::now() >= deadline {
                return Err(Error::user("No matching fresh Roblox verification email arrived. Complete verification manually or request a new email in Roblox."));
            }
            cx.background_executor().timer(Duration::from_millis(200)).await;
        }
    }
}

pub fn saved_account(m: &Manager, identity: &RobloxIdentity) -> Result<Uuid> {
    m.state.accounts.iter().find(|a| a.user_id == identity.id).map(|a| a.id).ok_or_else(|| Error::user("Save this browser account with ram.addAccount() before linking its email."))
}
