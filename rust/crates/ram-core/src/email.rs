//! Email address normalization and Gmail settings validation. Ported from GmailModels.cs.

use regex::Regex;
use std::sync::LazyLock;

use crate::error::{Error, Result};
use crate::models::{GmailSettings, GoogleDesktopClient};

static USER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9._+%-]+$").unwrap());
static HOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)+$").unwrap());
static CLIENT_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]+-[a-zA-Z0-9_-]{1,180}\.apps\.googleusercontent\.com$").unwrap());
static DIGEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-f0-9]{64}$").unwrap());

pub fn normalize(value: &str) -> Result<String> {
    let err = || Error::user("Enter a valid email address without a display name.");
    if value.len() < 3 || value.len() > 254 || value.chars().any(|c| c.is_control() || !c.is_ascii()) {
        return Err(err());
    }
    let (user, host) = value.rsplit_once('@').ok_or_else(err)?;
    if user.is_empty() || !USER.is_match(user) || !HOST.is_match(host) {
        return Err(err());
    }
    Ok(value.to_ascii_lowercase())
}

/// Chooses the Roblox-facing address from `address` / `displayEmail` (they must agree when both are set).
pub fn target(address: &str, display_email: &str) -> Result<String> {
    let original = if address.is_empty() { String::new() } else { normalize(address)? };
    let display = if display_email.is_empty() { String::new() } else { normalize(display_email)? };
    if !original.is_empty() && !display.is_empty() && original != display {
        return Err(Error::user("address and displayEmail must match when both are supplied."));
    }
    Ok(if display.is_empty() { original } else { display })
}

pub fn validate_client(client: &GoogleDesktopClient, allow_empty: bool) -> Result<()> {
    if allow_empty && client.client_id.is_empty() && client.client_secret.is_empty() {
        return Ok(());
    }
    if !CLIENT_ID.is_match(&client.client_id)
        || client.client_secret.is_empty()
        || client.client_secret.len() > 1024
        || client.client_secret.chars().any(char::is_control)
    {
        return Err(Error::user("Import the JSON for a Google OAuth Desktop app client. Web app credentials are not supported."));
    }
    Ok(())
}

/// Reads a Google "Desktop app" client JSON. Endpoints and redirect URLs in the file are ignored.
pub fn parse_client(json: &str) -> Result<GoogleDesktopClient> {
    let err = || Error::user("Choose a Google OAuth Desktop app client JSON file.");
    if json.len() > 16000 {
        return Err(Error::user("The Google client file is too large."));
    }
    let value: serde_json::Value = serde_json::from_str(json).map_err(|_| err())?;
    let installed = value.get("installed").ok_or_else(err)?;
    let client = GoogleDesktopClient {
        client_id: installed.get("client_id").and_then(|v| v.as_str()).ok_or_else(err)?.into(),
        client_secret: installed.get("client_secret").and_then(|v| v.as_str()).ok_or_else(err)?.into(),
    };
    validate_client(&client, false)?;
    Ok(client)
}

pub fn validate_settings(settings: &GmailSettings) -> Result<()> {
    if settings.connections.len() > 20 || settings.used_messages.len() > 256 {
        return Err(Error::user("The saved Gmail settings are invalid."));
    }
    validate_client(&settings.client, settings.connections.is_empty())?;
    let mut ids = std::collections::HashSet::new();
    let mut addresses = std::collections::HashSet::new();
    for c in &settings.connections {
        let address = normalize(&c.address).map_err(|_| Error::user("The saved Gmail connection is invalid."))?;
        if c.id.is_nil()
            || !ids.insert(c.id)
            || !addresses.insert(address)
            || c.refresh_token.is_empty()
            || c.refresh_token.len() > 8192
            || c.refresh_token.chars().any(char::is_control)
        {
            return Err(Error::user("The saved Gmail connection is invalid."));
        }
    }
    if settings.used_messages.iter().any(|s| !DIGEST.is_match(s)) {
        return Err(Error::user("The Gmail replay protection data is invalid."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalizes() {
        assert_eq!(normalize("You+Alt@Gmail.com").unwrap(), "you+alt@gmail.com");
        assert!(normalize("Name <a@b.com>").is_err());
        assert!(normalize("a@localhost").is_err());
        assert_eq!(target("", "x@example.com").unwrap(), "x@example.com");
        assert!(target("a@example.com", "b@example.com").is_err());
    }
}
