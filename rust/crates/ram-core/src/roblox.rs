//! Roblox web API client. Ported from RobloxApi.cs. Only allow-listed hosts are contacted,
//! redirects are never followed and cookies are attached explicitly per request.

use std::time::Duration;

use reqwest::{header, Method, Response, StatusCode};
use serde_json::Value;
use url::Url;

use crate::error::{Error, Result};
use crate::game_access;
use crate::models::{GameServer, RobloxIdentity, ServerPage};
use crate::moderation::{self, ModerationKind, ModerationRestriction, RestrictionSource};
use crate::status::{self, AgeGroupResult};
use crate::target;

const MAX_JSON: usize = 2 * 1024 * 1024;

/// Presence as Roblox reports it to the signed-in account. `kind` 2 means in a game.
#[derive(Clone, Debug, Default)]
pub struct Presence {
    pub kind: i64,
    pub place_id: Option<i64>,
    pub root_place_id: Option<i64>,
    pub game_id: Option<String>,
    pub location: String,
}

fn valid_token(t: &str) -> bool {
    !t.is_empty() && t.len() <= 128 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Identifies the rendered image behind a thumbnail URL. Roblox serves the same image from
/// rotating CDN hosts, so the host is ignored and only the image hash segment is compared.
pub fn image_key(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    let host = u.host_str()?;
    if !host.ends_with(".rbxcdn.com") {
        return None;
    }
    let first = u.path_segments()?.find(|s| !s.is_empty())?;
    // e.g. "30DAY-AvatarHeadshot-<HASH>-Png" or a bare "<HASH>".
    let hash = first.split('-').filter(|p| p.len() >= 16).max_by_key(|p| p.len()).unwrap_or(first);
    Some(hash.to_ascii_uppercase())
}

#[derive(Clone)]
pub struct RobloxApi {
    client: reqwest::Client,
}

impl Default for RobloxApi {
    fn default() -> Self {
        Self::new()
    }
}

fn valid_cookie(cookie: &str) -> bool {
    !cookie.is_empty() && cookie.len() <= 20000 && !cookie.chars().any(|c| c.is_control() || c == ';')
}

fn check(response: &Response) -> Result<()> {
    let s = response.status();
    if s.is_success() {
        return Ok(());
    }
    Err(Error::api(
        s.as_u16(),
        match s {
            StatusCode::UNAUTHORIZED => "This Roblox session expired. Open the account browser and sign in again.".into(),
            StatusCode::FORBIDDEN => "Roblox requires you to verify this action. Open the account browser and complete any verification there.".into(),
            StatusCode::TOO_MANY_REQUESTS => "Roblox is rate limiting requests. Wait a little before trying again.".into(),
            _ => format!("Roblox could not complete the request (HTTP {}).", s.as_u16()),
        },
    ))
}

/// Reads a JSON body with a size limit.
pub async fn read_json(mut response: Response, max: usize) -> Result<Value> {
    let mut buffer = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if buffer.len() + chunk.len() > max {
            return Err(Error::user("Roblox returned a response that was too large."));
        }
        buffer.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buffer).map_err(|_| Error::user("Roblox returned an unexpected response."))
}

async fn json(response: Response) -> Result<Value> {
    check(&response)?;
    read_json(response, MAX_JSON).await
}

impl RobloxApi {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(25))
            .user_agent("LocalAccountManager/1.0")
            .build()
            .expect("http client");
        Self { client }
    }

    async fn send(&self, method: Method, url: &str, cookie: Option<&str>, csrf: Option<&str>) -> Result<Response> {
        let parsed = Url::parse(url).map_err(|_| Error::user("Blocked an unexpected API destination."))?;
        if !target::is_api_url(&parsed) {
            return Err(Error::user("Blocked an unexpected API destination."));
        }
        let mut request = self.client.request(method.clone(), parsed).header(header::REFERER, "https://www.roblox.com/");
        if let Some(c) = cookie {
            if !valid_cookie(c) {
                return Err(Error::user("The Roblox session is invalid. Sign in again."));
            }
            request = request.header(header::COOKIE, format!(".ROBLOSECURITY={c}"));
        }
        if method == Method::POST {
            // Roblox rejects a POST without a Content-Type with HTTP 415 (Unsupported Media Type).
            request = request.header(header::CONTENT_TYPE, "application/json").body("{}");
        }
        if let Some(t) = csrf {
            request = request.header("X-CSRF-TOKEN", t);
        }
        Ok(request.send().await?)
    }

    pub async fn identity(&self, cookie: &str) -> Result<RobloxIdentity> {
        let r = json(self.send(Method::GET, "https://users.roblox.com/v1/users/authenticated", Some(cookie), None).await?).await?;
        let id = r.get("id").and_then(Value::as_i64).unwrap_or(0);
        let name = r.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let display = r.get("displayName").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| name.clone());
        if id <= 0 || name.is_empty() || name.len() > 100 || display.len() > 100 {
            return Err(Error::user("Roblox returned an invalid account identity."));
        }
        Ok(RobloxIdentity { id, name, display_name: display })
    }

    pub async fn robux_balance(&self, cookie: &str) -> Result<i64> {
        let r = json(self.send(Method::GET, "https://economy.roblox.com/v1/user/currency", Some(cookie), None).await?).await?;
        status::parse_robux(&r)
    }

    pub async fn age_group(&self, cookie: &str) -> Result<AgeGroupResult> {
        let url = "https://apis.roblox.com/user-settings-api/v1/account-insights/age-group";
        status::parse_age_group(&json(self.send(Method::GET, url, Some(cookie), None).await?).await?)
    }

    pub async fn restriction(&self, cookie: &str, expected_user_id: Option<i64>) -> Result<Option<ModerationRestriction>> {
        let mut lock_error = None;
        let mut source = None;
        match self.send(Method::GET, "https://usermoderation.roblox.com/v2/not-approved", Some(cookie), None).await {
            Ok(resp) => match json(resp).await {
                Ok(v) => {
                    source = moderation::read_restriction_source(&v)?;
                    if source == Some(RestrictionSource::AccountLock) {
                        return Ok(Some(ModerationRestriction::new(None, None, String::new(), ModerationKind::AccountVerification)));
                    }
                }
                Err(e @ Error::Api { status: 401 | 403, .. }) => lock_error = Some(e),
                Err(e) => return Err(e),
            },
            Err(e) => return Err(e),
        }
        let v = json(self.send(Method::GET, "https://usermoderation.roblox.com/v1/not-approved", Some(cookie), None).await?).await?;
        let restriction = moderation::parse(&v, expected_user_id)?;
        if restriction.is_none() {
            if let Some(e) = lock_error {
                return Err(e);
            }
            if source == Some(RestrictionSource::Moderation) {
                return Err(Error::user("Roblox reported a restriction without moderation details. Open the account browser to review it."));
            }
        }
        Ok(restriction)
    }

    pub async fn check_game_access(&self, place_id: i64, user_id: i64, cookie: &str) -> Result<String> {
        if place_id <= 0 || user_id <= 0 {
            return Err(Error::user("Select a connected account and enter a valid Roblox place ID."));
        }
        let details = json(
            self.send(Method::GET, &format!("https://games.roblox.com/v1/games/multiget-place-details?placeIds={place_id}"), Some(cookie), None)
                .await?,
        )
        .await?;
        let game = game_access::read_place(&details, place_id)?;
        let access = json(
            self.send(
                Method::GET,
                &format!("https://games.roblox.com/v1/games/multiget-playability-status?universeIds={}", game.universe_id),
                Some(cookie),
                None,
            )
            .await?,
        )
        .await?;
        let result = game_access::read_status(&access, game.universe_id)?;
        let mut owns = None;
        if game.paid || result.purchase_required {
            if let Some(root) = game.root_place_id {
                let url = format!("https://inventory.roblox.com/v1/users/{user_id}/items/Asset/{root}/is-owned");
                match async { json(self.send(Method::GET, &url, Some(cookie), None).await?).await }.await {
                    Ok(Value::Bool(b)) => owns = Some(b),
                    Ok(_) => {}
                    Err(e @ Error::Api { status: 429, .. }) => return Err(e),
                    Err(_) => {} // The access result remains useful without ownership.
                }
            }
        }
        Ok(game_access::describe(&game, &result, owns))
    }

    pub async fn is_group_member(&self, cookie: &str, user_id: i64, group_id: i64) -> Result<bool> {
        target::validate_group(group_id)?;
        if user_id <= 0 {
            return Err(Error::user("Invalid account user ID."));
        }
        let v = json(self.send(Method::GET, &format!("https://groups.roblox.com/v2/users/{user_id}/groups/roles"), Some(cookie), None).await?).await?;
        let data = v.get("data").and_then(Value::as_array).ok_or_else(|| Error::user("Roblox returned an unexpected membership response."))?;
        Ok(data.iter().any(|i| i.pointer("/group/id").and_then(Value::as_i64) == Some(group_id)))
    }

    /// One-time authentication ticket for launching the player (CSRF handshake included).
    pub async fn ticket(&self, cookie: &str) -> Result<String> {
        const URL: &str = "https://auth.roblox.com/v1/authentication-ticket/";
        let ticket = |r: &Response| r.headers().get("rbx-authentication-ticket").and_then(|v| v.to_str().ok()).map(str::to_string);
        let first = self.send(Method::POST, URL, Some(cookie), None).await?;
        if first.status().is_success() {
            if let Some(t) = ticket(&first) {
                return Ok(t);
            }
        }
        let csrf = first.headers().get("x-csrf-token").and_then(|v| v.to_str().ok()).map(str::to_string);
        let Some(csrf) = csrf.filter(|_| first.status() == StatusCode::FORBIDDEN) else {
            check(&first)?;
            return Err(Error::user("Roblox did not return a launch ticket."));
        };
        let second = self.send(Method::POST, URL, Some(cookie), Some(&csrf)).await?;
        check(&second)?;
        ticket(&second).ok_or_else(|| Error::user("Roblox did not return a launch ticket. Try playing from the account browser."))
    }

    pub async fn servers(&self, place: i64, cursor: Option<&str>, smallest: bool) -> Result<ServerPage> {
        self.server_page(place, cursor, smallest, true, None).await
    }

    /// One page of public servers. Full servers are included when `exclude_full` is false.
    /// A signed-in cookie gets Roblox's higher per-account rate limit instead of the shared anonymous one.
    pub async fn server_page(&self, place: i64, cursor: Option<&str>, smallest: bool, exclude_full: bool, cookie: Option<&str>) -> Result<ServerPage> {
        if place <= 0 || cursor.is_some_and(|c| c.len() > 2048) {
            return Err(Error::user("Invalid server query."));
        }
        let mut url = format!(
            "https://games.roblox.com/v1/games/{place}/servers/Public?sortOrder={}&excludeFullGames={exclude_full}&limit=100",
            if smallest { "Asc" } else { "Desc" }
        );
        if let Some(c) = cursor.filter(|c| !c.is_empty()) {
            url += &format!("&cursor={}", target::escape_data(c));
        }
        let v = json(self.send(Method::GET, &url, cookie, None).await?).await?;
        let mut servers = Vec::new();
        for item in v.get("data").and_then(Value::as_array).into_iter().flatten() {
            let id = target::validate_job(item.get("id").and_then(Value::as_str).unwrap_or(""))?;
            if id.is_empty() {
                continue;
            }
            servers.push(GameServer {
                id,
                playing: item.get("playing").and_then(Value::as_i64).unwrap_or(0) as i32,
                max_players: item.get("maxPlayers").and_then(Value::as_i64).unwrap_or(0) as i32,
                ping: item.get("ping").and_then(Value::as_i64).map(|p| p as i32),
                fps: item.get("fps").and_then(Value::as_f64),
                player_tokens: item
                    .get("playerTokens")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|t| valid_token(t))
                    .take(200)
                    .map(str::to_string)
                    .collect(),
            });
        }
        let next_cursor = v.get("nextPageCursor").and_then(Value::as_str).map(str::to_string);
        Ok(ServerPage { servers, next_cursor })
    }

    /// Sends a JSON body; an authenticated POST repeats once with the CSRF token Roblox hands back.
    async fn send_json(&self, url: &str, cookie: Option<&str>, body: &Value) -> Result<Response> {
        let parsed = Url::parse(url).map_err(|_| Error::user("Blocked an unexpected API destination."))?;
        if !target::is_api_url(&parsed) {
            return Err(Error::user("Blocked an unexpected API destination."));
        }
        let build = |csrf: Option<&str>| -> Result<reqwest::RequestBuilder> {
            let mut r = self.client.post(parsed.clone()).header(header::REFERER, "https://www.roblox.com/").json(body);
            if let Some(c) = cookie {
                if !valid_cookie(c) {
                    return Err(Error::user("The Roblox session is invalid. Sign in again."));
                }
                r = r.header(header::COOKIE, format!(".ROBLOSECURITY={c}"));
            }
            if let Some(t) = csrf {
                r = r.header("X-CSRF-TOKEN", t);
            }
            Ok(r)
        };
        let first = build(None)?.send().await?;
        if first.status() == StatusCode::FORBIDDEN && cookie.is_some() {
            if let Some(t) = first.headers().get("x-csrf-token").and_then(|v| v.to_str().ok()).map(str::to_string) {
                return Ok(build(Some(&t))?.send().await?);
            }
        }
        Ok(first)
    }

    /// Resolves an exact username to (user id, username).
    pub async fn user_by_name(&self, username: &str) -> Result<Option<(i64, String)>> {
        let name = username.trim().trim_start_matches('@');
        if name.is_empty() || name.len() > 20 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(Error::user("Enter a valid Roblox username."));
        }
        let body = serde_json::json!({ "usernames": [name], "excludeBannedUsers": false });
        let v = json(self.send_json("https://users.roblox.com/v1/usernames/users", None, &body).await?).await?;
        Ok(v.pointer("/data/0").and_then(|u| Some((u.get("id")?.as_i64()?, u.get("name")?.as_str()?.to_string()))))
    }

    /// What Roblox shows this signed-in account about a user's presence.
    pub async fn presence(&self, cookie: &str, user_id: i64) -> Result<Option<Presence>> {
        let body = serde_json::json!({ "userIds": [user_id] });
        let v = json(self.send_json("https://presence.roblox.com/v1/presence/users", Some(cookie), &body).await?).await?;
        Ok(v.pointer("/userPresences/0").map(|p| Presence {
            kind: p.get("userPresenceType").and_then(Value::as_i64).unwrap_or(0),
            place_id: p.get("placeId").and_then(Value::as_i64),
            root_place_id: p.get("rootPlaceId").and_then(Value::as_i64),
            game_id: p.get("gameId").and_then(Value::as_str).and_then(|g| target::validate_job(g).ok()).filter(|g| !g.is_empty()),
            location: p.get("lastLocation").and_then(Value::as_str).unwrap_or("").chars().take(120).collect(),
        }))
    }

    /// The user's current headshot image URL. Returns None while Roblox is still rendering it.
    pub async fn headshot(&self, user_id: i64) -> Result<Option<String>> {
        let url = format!("https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={user_id}&size=150x150&format=Png&isCircular=false");
        let v = json(self.send(Method::GET, &url, None, None).await?).await?;
        let item = v.pointer("/data/0");
        Ok(item.filter(|i| i.get("state").and_then(Value::as_str) == Some("Completed")).and_then(|i| i.get("imageUrl")?.as_str()).map(str::to_string))
    }

    /// Headshot URLs for up to 100 server player tokens, as (token, url) pairs.
    pub async fn token_headshots(&self, tokens: &[String]) -> Result<Vec<(String, String)>> {
        let batch: Vec<Value> = tokens
            .iter()
            .take(100)
            .map(|t| {
                serde_json::json!({
                    "requestId": format!("0:{t}:AvatarHeadshot:150x150:png:regular"),
                    "type": "AvatarHeadshot", "targetId": 0, "token": t,
                    "format": "png", "size": "150x150"
                })
            })
            .collect();
        let v = json(self.send_json("https://thumbnails.roblox.com/v1/batch", None, &Value::Array(batch)).await?).await?;
        let mut out = Vec::new();
        for item in v.get("data").and_then(Value::as_array).into_iter().flatten() {
            let token = item.get("requestId").and_then(Value::as_str).and_then(|r| r.split(':').nth(1));
            if let (Some(token), Some(url)) = (token, item.get("imageUrl").and_then(Value::as_str)) {
                out.push((token.to_string(), url.to_string()));
            }
        }
        Ok(out)
    }

    /// Public username check used before a signup; never sends a cookie or password.
    pub async fn check_signup_username(&self, username: &str, birthday: &str) -> Result<()> {
        let url = format!(
            "https://auth.roblox.com/v1/usernames/validate?request.username={}&request.birthday={}&request.context=Signup",
            target::escape_data(username),
            target::escape_data(birthday)
        );
        let resp = self.client.get(url).send().await?;
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            return Err(Error::api(429, "Roblox is rate limiting username checks. Wait before trying again."));
        }
        if !resp.status().is_success() {
            return Err(Error::user(format!("Roblox could not check this username (HTTP {}). No signup was submitted.", resp.status().as_u16())));
        }
        let v = read_json(resp, 8192).await.map_err(|_| Error::user("Roblox could not confirm this username. No signup was submitted."))?;
        match v.get("code").and_then(Value::as_i64) {
            Some(0) => Ok(()),
            Some(1) => Err(Error::user("This username is already taken. Choose a different username.")),
            Some(2) => Err(Error::user("Roblox says this username is not appropriate. Choose a different username.")),
            Some(10) => Err(Error::user("Roblox says this username contains private information. Choose a different username.")),
            Some(12) => Err(Error::user("This username is not available. Choose a different username.")),
            Some(c) if c > 0 => Err(Error::user("Roblox rejected this username. Check its username rules and choose another.")),
            _ => Err(Error::user("Roblox could not confirm this username. No signup was submitted.")),
        }
    }

    // ---- account email (used by Gmail link-and-verify) ----

    pub async fn email_info(&self, cookie: &str) -> Result<Value> {
        json(self.send(Method::GET, "https://accountsettings.roblox.com/v1/email", Some(cookie), None).await?).await
    }

    pub async fn set_email(&self, cookie: &str, address: &str, password: &str) -> Result<()> {
        let body = serde_json::json!({"emailAddress": crate::email::normalize(address)?, "password": password, "skipVerificationEmail": false});
        self.email_post("https://accountsettings.roblox.com/v1/email", cookie, body).await
    }

    pub async fn resend_email_verification(&self, cookie: &str) -> Result<()> {
        self.email_post("https://accountsettings.roblox.com/v1/email/verify", cookie, serde_json::json!({})).await
    }

    async fn email_post(&self, url: &str, cookie: &str, body: Value) -> Result<()> {
        if !target::is_api_url(&Url::parse(url).unwrap()) || !valid_cookie(cookie) {
            return Err(Error::user("A valid Roblox session is required to link email."));
        }
        let post = |csrf: Option<String>| {
            let mut r = self
                .client
                .post(url)
                .header(header::COOKIE, format!(".ROBLOSECURITY={cookie}"))
                .header(header::REFERER, "https://www.roblox.com/")
                .json(&body);
            if let Some(t) = csrf {
                r = r.header("X-CSRF-TOKEN", t);
            }
            r.send()
        };
        let first = post(None).await?;
        if first.status() == StatusCode::FORBIDDEN && !first.headers().contains_key("rblx-challenge-type") {
            if let Some(t) = first.headers().get("x-csrf-token").and_then(|v| v.to_str().ok()) {
                if t.is_empty() || t.len() > 8192 {
                    return Err(Error::user("Roblox returned invalid email authorization."));
                }
                return check_email(post(Some(t.to_string())).await?).await;
            }
        }
        check_email(first).await
    }
}

async fn check_email(response: Response) -> Result<()> {
    if response.status().is_success() {
        return Ok(());
    }
    let status = response.status().as_u16();
    let challenge = response.headers().contains_key("rblx-challenge-type");
    let code = read_json(response, 8192).await.ok().and_then(|v| v.pointer("/errors/0/code").and_then(Value::as_i64));
    let message = if challenge {
        "Roblox requires additional verification before changing email. Complete it in the account browser."
    } else if status == 401 {
        "The Roblox session expired before the email change. Sign in to this account again."
    } else if status == 429 {
        "Roblox has rate limited email changes or verification messages. Wait before trying again."
    } else {
        match code {
            Some(2) => "Roblox currently has email changes disabled for this account. Try again later.",
            Some(3) => "Roblox says too many accounts are associated with this email address. Choose another address.",
            Some(4) => "Roblox says this is already the account's current email address.",
            Some(5) => "Roblox says the account's email is already verified.",
            Some(8) => "Roblox rejected the saved account password when adding the email. Check the password or add the email in the browser.",
            Some(9) => "Roblox rejected this email address. Check its spelling and forwarding setup.",
            Some(10) => "Roblox says no email address has been added to this account.",
            _ => "Roblox could not complete the email change. Check the account browser for any required steps.",
        }
    };
    let suffix = match code {
        Some(c) => format!(" (HTTP {status}, email code {c})"),
        None => format!(" (HTTP {status})"),
    };
    Err(Error::api(status, format!("{message}{suffix}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_key_ignores_cdn_host_and_size() {
        let a = image_key("https://tr.rbxcdn.com/30DAY-AvatarHeadshot-0123456789ABCDEF0123456789ABCDEF-Png/150/150/AvatarHeadshot/Webp/noFilter");
        let b = image_key("https://t7.rbxcdn.com/30DAY-AvatarHeadshot-0123456789abcdef0123456789abcdef-Png/150/150/AvatarHeadshot/Png/noFilter");
        assert_eq!(a, b);
        assert_eq!(a.as_deref(), Some("0123456789ABCDEF0123456789ABCDEF"));
        assert_eq!(image_key("https://tr.rbxcdn.com/abcdef0123456789abcdef0123456789/150/150/AvatarHeadshot/Png").as_deref(), Some("ABCDEF0123456789ABCDEF0123456789"));
        assert_eq!(image_key("https://evil.example.com/abcdef0123456789abcdef/x"), None);
    }

    #[test]
    fn tokens_are_validated() {
        assert!(valid_token("2B5B8C0A3D1E4F67A1B2C3D4E5F60718"));
        assert!(!valid_token("../x"));
        assert!(!valid_token(""));
    }
}
