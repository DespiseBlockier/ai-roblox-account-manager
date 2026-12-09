//! Game/group targets, allowed hosts, and the Roblox player launch URI. Ported from Security.cs.

use rand::Rng;
use regex::Regex;
use std::sync::LazyLock;
use url::Url;
use uuid::Uuid;

use crate::error::{Error, Result};

static GAME_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/games/([0-9]+)(?:/[^/]*)?/?$").unwrap());
static GROUP_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/(?:groups|communities)/([0-9]+)(?:/[^/]*)?/?$").unwrap());
static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_-]{1,256}$").unwrap());
static OWNED_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/v1/users/[1-9][0-9]*/items/Asset/[1-9][0-9]*/is-owned$").unwrap());

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameTarget {
    pub place_id: Option<i64>,
    pub private_url: Option<String>,
}

/// Parses a strictly positive decimal ID (no sign, no whitespace), like `NumberStyles.None`.
pub fn try_id(value: &str) -> Option<i64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<i64>().ok().filter(|i| *i > 0)
}

fn plain(url: &Url) -> bool {
    url.scheme() == "https" && url.port().is_none() && url.username().is_empty() && url.password().is_none()
}

fn host(url: &Url) -> String {
    url.host_str().unwrap_or("").to_ascii_lowercase()
}

pub fn is_roblox_website(url: &Url) -> bool {
    plain(url) && matches!(host(url).as_str(), "www.roblox.com" | "roblox.com")
}

pub fn is_browser_page(address: &str) -> bool {
    Url::parse(address).map(|u| is_roblox_website(&u)).unwrap_or(false)
}

/// The fixed allow-list of Roblox API endpoints the native client may call.
pub fn is_api_url(url: &Url) -> bool {
    if !plain(url) {
        return false;
    }
    let h = host(url);
    let path = url.path();
    let no_query = url.query().is_none();
    let no_fragment = url.fragment().is_none();
    matches!(h.as_str(), "users.roblox.com" | "auth.roblox.com" | "games.roblox.com" | "groups.roblox.com" | "usermoderation.roblox.com")
        || h == "economy.roblox.com" && path == "/v1/user/currency" && no_query && no_fragment
        || h == "accountsettings.roblox.com" && no_query && (path == "/v1/email" || path == "/v1/email/verify")
        || h == "apis.roblox.com" && path == "/user-settings-api/v1/account-insights/age-group" && no_query
        || h == "inventory.roblox.com" && no_query && no_fragment && OWNED_PATH.is_match(path)
        || h == "presence.roblox.com" && path == "/v1/presence/users" && no_query && no_fragment
        || h == "thumbnails.roblox.com" && no_fragment && (path == "/v1/batch" && no_query || path == "/v1/users/avatar-headshot")
}

pub fn is_player_launch_uri(uri: &str) -> bool {
    uri.len() <= 20000 && !uri.chars().any(char::is_control) && uri.get(..14).is_some_and(|p| p.eq_ignore_ascii_case("roblox-player:"))
}

pub fn can_launch_from_browser(uri: &str, origin: &str, top_level: &str) -> bool {
    is_browser_page(origin) && is_browser_page(top_level) && is_player_launch_uri(uri)
}

fn query(url: &Url, name: &str) -> Result<String> {
    let values: Vec<String> =
        url.query_pairs().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.into_owned()).collect();
    if values.len() > 1 {
        return Err(Error::user("The link has duplicate parameters."));
    }
    Ok(values.into_iter().next().unwrap_or_default())
}

fn escape(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>().replace('+', "%20")
}

impl GameTarget {
    pub fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.chars().count() > 4096 {
            return Err(Error::user("The game link is too long."));
        }
        if value.chars().any(char::is_control) {
            return Err(Error::user("The game link contains invalid characters."));
        }
        if let Some(id) = try_id(value) {
            return Ok(Self { place_id: Some(id), private_url: None });
        }
        let url = Url::parse(value)
            .ok()
            .filter(is_roblox_website)
            .ok_or_else(|| Error::user("Enter a positive place ID or an HTTPS link from www.roblox.com."))?;
        if url.path().eq_ignore_ascii_case("/share") {
            let code = query(&url, "code")?;
            if query(&url, "type")? != "Server" || !CODE.is_match(&code) {
                return Err(Error::user("Use a Roblox server share link with type=Server and a valid code."));
            }
            return Ok(Self {
                place_id: None,
                private_url: Some(format!("https://www.roblox.com/share?code={}&type=Server", escape(&code))),
            });
        }
        let id = GAME_PATH
            .captures(url.path())
            .and_then(|c| try_id(&c[1]))
            .ok_or_else(|| Error::user("That link does not identify a Roblox game."))?;
        let code = query(&url, "privateServerLinkCode")?;
        if code.is_empty() {
            return Ok(Self { place_id: Some(id), private_url: None });
        }
        if !CODE.is_match(&code) {
            return Err(Error::user("The private server code is invalid."));
        }
        Ok(Self {
            place_id: Some(id),
            private_url: Some(format!("https://www.roblox.com/games/{id}?privateServerLinkCode={}", escape(&code))),
        })
    }
}

/// Returns "" for an empty job, or the canonical lowercase GUID.
pub fn validate_job(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    // Guid.TryParseExact(value, "D"): 8-4-4-4-12 hex digits with hyphens.
    if value.len() != 36 || value.as_bytes().iter().enumerate().any(|(i, b)| matches!(i, 8 | 13 | 18 | 23) != (*b == b'-')) {
        return Err(Error::user("The server Job ID must be a GUID, or leave it empty."));
    }
    Uuid::parse_str(value)
        .map(|g| g.hyphenated().to_string())
        .map_err(|_| Error::user("The server Job ID must be a GUID, or leave it empty."))
}

pub const MAX_SCRIPT_ID: i64 = 9_007_199_254_740_991;

pub fn validate_group(id: i64) -> Result<i64> {
    if id > 0 && id <= MAX_SCRIPT_ID { Ok(id) } else { Err(Error::user("Invalid group/community ID.")) }
}

pub fn parse_group(value: &str) -> Result<i64> {
    let value = value.trim();
    if value.chars().any(char::is_control) || value.chars().count() > 4096 {
        return Err(Error::user("Enter a group/community ID or a Roblox community link."));
    }
    if let Some(id) = try_id(value) {
        return validate_group(id);
    }
    let url = Url::parse(value)
        .ok()
        .filter(is_roblox_website)
        .ok_or_else(|| Error::user("Enter a group/community ID or an HTTPS Roblox community link."))?;
    let id = GROUP_PATH
        .captures(url.path())
        .and_then(|c| try_id(&c[1]))
        .ok_or_else(|| Error::user("That link does not identify a Roblox group/community."))?;
    validate_group(id)
}

pub fn group_url(id: i64) -> Result<String> {
    Ok(format!("https://www.roblox.com/communities/{}", validate_group(id)?))
}

pub fn build_launch_uri(place_id: i64, job: &str, ticket: &str) -> Result<String> {
    if place_id <= 0 {
        return Err(Error::user("Invalid place ID."));
    }
    let job = validate_job(job)?;
    if ticket.is_empty() || ticket.len() > 8192 || ticket.chars().any(char::is_control) {
        return Err(Error::user("Roblox returned an invalid launch ticket."));
    }
    let tracker: i64 = rand::thread_rng().gen_range(10_000_000..i32::MAX as i64);
    let launcher = format!(
        "https://assetgame.roblox.com/game/PlaceLauncher.ashx?request={}&browserTrackerId={tracker}&placeId={place_id}{}&isPlayTogetherGame=false",
        if job.is_empty() { "RequestGame" } else { "RequestGameJob" },
        if job.is_empty() { String::new() } else { format!("&gameId={job}") }
    );
    Ok(format!(
        "roblox-player:1+launchmode:play+gameinfo:{}+launchtime:{}+placelauncherurl:{}+browsertrackerid:{tracker}+robloxLocale:en_us+gameLocale:en_us+channel:+LaunchExp:InApp",
        escape_data(ticket),
        chrono::Utc::now().timestamp_millis(),
        escape_data(&launcher)
    ))
}

/// Uri.EscapeDataString: percent-encode everything outside RFC 3986 unreserved characters.
pub fn escape_data(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        assert_eq!(GameTarget::parse(" 1818 ").unwrap().place_id, Some(1818));
        let g = GameTarget::parse("https://www.roblox.com/games/920587237/Adopt-Me").unwrap();
        assert_eq!(g, GameTarget { place_id: Some(920587237), private_url: None });
        let p = GameTarget::parse("https://www.roblox.com/games/5/x?privateServerLinkCode=abc_1").unwrap();
        assert_eq!(p.private_url.as_deref(), Some("https://www.roblox.com/games/5?privateServerLinkCode=abc_1"));
        let s = GameTarget::parse("https://www.roblox.com/share?code=abc&type=Server").unwrap();
        assert_eq!(s.place_id, None);
        assert!(GameTarget::parse("http://www.roblox.com/games/5").is_err());
        assert!(GameTarget::parse("https://evil.com/games/5").is_err());
        assert!(GameTarget::parse("https://www.roblox.com:8443/games/5").is_err());
        assert!(GameTarget::parse("-5").is_err());
    }

    #[test]
    fn jobs_and_groups() {
        assert_eq!(validate_job("").unwrap(), "");
        assert_eq!(validate_job("A1B2C3D4-0000-0000-0000-00000000000F").unwrap(), "a1b2c3d4-0000-0000-0000-00000000000f");
        assert!(validate_job("a1b2c3d40000000000000000000000000f00").is_err());
        assert_eq!(parse_group("https://www.roblox.com/communities/123/name").unwrap(), 123);
        assert_eq!(parse_group("https://www.roblox.com/groups/7").unwrap(), 7);
    }

    #[test]
    fn launch_uri_and_hosts() {
        let uri = build_launch_uri(5, "", "T/1").unwrap();
        assert!(uri.starts_with("roblox-player:1+launchmode:play+gameinfo:T%2F1+launchtime:"));
        assert!(is_player_launch_uri(&uri));
        assert!(is_api_url(&Url::parse("https://users.roblox.com/v1/users/authenticated").unwrap()));
        assert!(!is_api_url(&Url::parse("https://economy.roblox.com/v1/user/currency?x=1").unwrap()));
        assert!(is_api_url(&Url::parse("https://inventory.roblox.com/v1/users/1/items/Asset/2/is-owned").unwrap()));
    }
}
