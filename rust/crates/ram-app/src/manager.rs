//! Shared app model: the unlocked vault, account state, Roblox API, LIVE player and the
//! account-browser registry. Views observe this entity. Ports the non-UI parts of MainWindow
//! and BrowserHub (CheckHealth, VerifyCookie, CheckModeration, CheckGameAccess).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use gpui_kit::*;
use ram_core::login::Enrollment;
use ram_core::models::{AppState, RobloxIdentity};
use ram_core::roblox::RobloxApi;
use ram_core::update::{SignedUpdate, UpdateClient};
use ram_core::vault::Vault;
use ram_core::{moderation, status, Error, Result};
use uuid::Uuid;

use crate::browser::Browsers;
use crate::platform::NamedMutex;
use crate::player::LivePlayer;
use crate::rt;

#[derive(Default)]
pub struct UpdateState {
    pub available: Option<SignedUpdate>,
    pub checking: bool,
    pub installing: bool,
    pub paused: bool,
    pub status: SharedString,
    pub tooltip: Option<SharedString>,
    pub last_check: Option<std::time::Instant>,
}

pub struct Manager {
    pub vault: Vault,
    pub state: AppState,
    pub api: RobloxApi,
    pub updates: Arc<UpdateClient>,
    pub update: UpdateState,
    pub player: LivePlayer,
    pub live_install: Option<Arc<AtomicBool>>,
    pub multi: Option<NamedMutex>,
    pub enrollment: Enrollment,
    pub browsers: Browsers,
    pub busy: bool,
    pub checking_sessions: bool,
    pub login_running: bool,
    pub code_running: bool,
    pub code_window: Option<AnyWindowHandle>,
    pub code_stop: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    pub closing: bool,
    pub status: SharedString,
    pub gmail_http: reqwest::Client,
    pub gmail_tokens: std::collections::HashMap<Uuid, ram_core::gmail::GoogleTokens>,
}

impl Manager {
    pub fn new(vault: Vault, mut state: AppState) -> Self {
        let removed = state.remove_legacy_placeholders();
        let empty = state.accounts.is_empty();
        let mut manager = Self {
            vault,
            state,
            api: RobloxApi::new(),
            updates: Arc::new(UpdateClient::new(None)),
            update: UpdateState { status: "Updates are installed only when you choose.".into(), ..Default::default() },
            player: LivePlayer::default(),
            live_install: None,
            multi: None,
            enrollment: Enrollment::default(),
            browsers: Browsers::default(),
            busy: false,
            checking_sessions: false,
            login_running: false,
            code_running: false,
            code_window: None,
            code_stop: None,
            closing: false,
            status: if empty { "Ready. Add an account to begin.".into() } else { "Ready.".into() },
            gmail_http: ram_core::gmail::http_client(),
            gmail_tokens: Default::default(),
        };
        if removed > 0 {
            manager.status = match manager.save() {
                Ok(()) => format!("Removed {removed} unsaved placeholder account(s) from an earlier version.").into(),
                Err(e) => e.friendly().into(),
            };
        }
        manager
    }

    pub fn save(&mut self) -> Result<()> {
        self.vault.save(&mut self.state)
    }

    pub fn set_status(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.status = message.into();
        cx.notify();
    }

    pub fn protection_label(&self) -> (String, bool) {
        if self.vault.uses_master_password() {
            let factor = if self.state.authentication.enabled { " + Authenticator 2FA" } else { " protection" };
            (format!("●  Master password{factor} · Portable"), true)
        } else {
            ("⚠  No master password · Not recommended".into(), false)
        }
    }

    /// Work that closing the app would interrupt, in words for the update status line
    /// (used for automatic updates). `busy` is left out: an install sets it for itself.
    pub fn restart_blocker(&self) -> Option<String> {
        let browsers = self.browsers.count();
        if self.closing {
            Some("the app to close".into())
        } else if self.login_running || self.enrollment.current.is_some() {
            Some("the sign-in queue to finish".into())
        } else if self.code_running {
            Some("the browser code run to finish".into())
        } else if browsers > 0 {
            Some(if browsers == 1 { "the open account browser to close".into() } else { format!("{browsers} open account browsers to close") })
        } else if self.checking_sessions {
            Some("the account status check to finish".into())
        } else {
            None
        }
    }

    /// Commits a verified identity for a saved or staged account (MainWindow.Connected).
    pub fn connected(&mut self, id: Uuid, identity: &RobloxIdentity, cookie: &str, from_login: bool) -> Result<()> {
        let Manager { vault, state, enrollment, .. } = self;
        enrollment.commit(state, id, identity, cookie, from_login, |s| vault.save(s))
    }

    /// Records a Roblox warning notice seen in the account browser (BrowserWarningDetected).
    pub fn browser_warning(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        let Some(account) = self.state.account_mut(id) else { return };
        if account.restriction.as_ref().is_some_and(|r| r.requires_verification() || r.is_permanent_ban()) {
            return;
        }
        let mut warning = account
            .restriction
            .clone()
            .filter(|r| r.is_warning())
            .unwrap_or_else(|| moderation::ModerationRestriction::new(None, None, String::new(), Default::default()));
        warning.is_browser_warning = true;
        moderation::apply(account, Some(warning));
        if let Err(e) = self.save() {
            self.status = format!("Warning detected. It could not be saved. {}", e.friendly()).into();
        }
        cx.notify();
    }

    pub fn toggle_multi(&mut self, enable: bool) -> Result<String> {
        if !enable {
            self.multi = None;
            return Ok("Legacy multi-instance mode disabled.".into());
        }
        if crate::platform::is_running("RobloxPlayerBeta.exe") {
            return Err(Error::user("Close Roblox before enabling multi-instance mode."));
        }
        self.multi = Some(NamedMutex::acquire("ROBLOX_singletonMutex").ok_or_else(|| {
            Error::user("The legacy Roblox mutex is already in use. Close other launchers and Roblox, then retry.")
        })?);
        Ok("Legacy multi-instance mode enabled. Current Roblox versions may still limit simultaneous clients.".into())
    }

    /// Closing: save, close account browsers, stop the LIVE player and remove its folder.
    pub fn shutdown(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        self.closing = true;
        if let Some(cancel) = &self.live_install {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(stop) = &self.code_stop {
            stop.set(true);
        }
        if let Some(window) = self.code_window.take() {
            let _ = window.update(cx, |_, w, _| w.remove_window());
        }
        let _ = self.save();
        self.browsers.close_all(cx);
        self.player.remove();
        self.multi = None;
        self.gmail_tokens.clear();
        self.vault.lock();
    }

    pub fn launch_player(&mut self, uri: &str) -> Result<()> {
        if self.live_install.is_some() {
            return Err(Error::user("Wait for the Roblox LIVE install to finish."));
        }
        self.player.launch(uri)
    }
}

fn account_snapshot(this: &WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp) -> Result<(i64, String)> {
    this.read_with(cx, |m, _| m.state.account(id).map(|a| (a.user_id, a.session_cookie.clone())))
        .ok()
        .flatten()
        .ok_or_else(|| Error::user("This account entry is no longer active."))
}

fn with_account(this: &WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp, f: impl FnOnce(&mut ram_core::models::Account)) {
    let _ = this.update(cx, |m, cx| {
        if let Some(a) = m.state.account_mut(id) {
            f(a);
        }
        cx.notify();
    });
}

/// Reads the session cookie: the open browser's live session, else the saved cookie.
async fn read_cookie(this: &WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp) -> Result<String> {
    let live = this.update(cx, |m, cx| m.browsers.read_session(id, cx)).ok().flatten();
    if let Some(live) = live {
        if let Ok(cookie) = live.await {
            if !cookie.is_empty() {
                return Ok(cookie);
            }
        }
    }
    let (_, cookie) = account_snapshot(this, id, cx)?;
    if cookie.is_empty() {
        return Err(Error::MissingSession);
    }
    Ok(cookie)
}

pub(crate) async fn read_cookie_for_check(this: &WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp) -> Result<String> {
    match read_cookie(this, id, cx).await {
        Ok(c) => Ok(c),
        Err(e) => {
            with_account(this, id, cx, |a| status::session_failure(a, &e));
            Err(e)
        }
    }
}

async fn verify_cookie(this: &WeakEntity<Manager>, id: Uuid, cookie: String, cx: &mut AsyncApp) -> Result<String> {
    let api = this.read_with(cx, |m, _| m.api.clone()).map_err(|_| Error::Canceled)?;
    let c = cookie.clone();
    let result = rt::run(async move { api.identity(&c).await }).await;
    let outcome = (|| {
        let identity = result?;
        let (user_id, _) = account_snapshot(this, id, cx)?;
        if user_id == 0 || identity.id != user_id {
            with_account(this, id, cx, |a| a.runtime.session_status = "Wrong account · sign in".into());
            return Err(Error::user("This session belongs to a different account. Click Sign in to reconnect the selected account."));
        }
        this.update(cx, |m, cx| {
            let r = m.connected(id, &identity, &cookie, false);
            cx.notify();
            r
        })
        .map_err(|_| Error::Canceled)??;
        with_account(this, id, cx, status::session_valid);
        Ok(cookie)
    })();
    if let Err(e) = &outcome {
        let wrong = this.read_with(cx, |m, _| m.state.account(id).is_some_and(|a| a.runtime.session_status.starts_with("Wrong account"))).unwrap_or(false);
        if !wrong {
            with_account(this, id, cx, |a| status::session_failure(a, e));
        }
    }
    outcome
}

/// Verifies the account's session belongs to it and returns the cookie (BrowserHub.VerifiedCookie).
pub async fn verified_cookie(this: WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp) -> Result<String> {
    let cookie = read_cookie_for_check(&this, id, cx).await?;
    verify_cookie(&this, id, cookie, cx).await
}

fn fail_all(this: &WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp, e: &Error, moderation_too: bool) {
    with_account(this, id, cx, |a| {
        if moderation_too {
            moderation::failure(a, e);
        }
        status::age_group_failure(a, e);
        status::robux_failure(a, e);
    });
}

async fn check_moderation(this: &WeakEntity<Manager>, id: Uuid, cookie: &str, identity_blocked: bool, cx: &mut AsyncApp) -> Result<()> {
    let (user_id, saved) = account_snapshot(this, id, cx)?;
    if identity_blocked && (user_id <= 0 || cookie != saved) {
        return Err(Error::user("Sign in to the saved account before checking its moderation status."));
    }
    let api = this.read_with(cx, |m, _| m.api.clone()).map_err(|_| Error::Canceled)?;
    let c = cookie.to_string();
    let restriction = rt::run(async move { api.restriction(&c, Some(user_id)).await }).await?;
    let (now_id, now_cookie) = account_snapshot(this, id, cx)?;
    if now_id != user_id || now_cookie != saved {
        return Err(Error::user("The saved session changed during the moderation check. Try again."));
    }
    let on_notice = this.read_with(cx, |m, cx| m.browsers.is_on_moderation_page(id, cx)).unwrap_or(false);
    with_account(this, id, cx, |a| {
        let keep_warning = restriction.is_none() && a.restriction.as_ref().is_some_and(|r| r.is_browser_warning) && (identity_blocked || on_notice);
        if restriction.is_none() && identity_blocked && a.restriction.as_ref().is_some_and(|r| r.is_permanent_ban()) {
            a.runtime.moderation_check_status = "Using the last confirmed permanent ban".into();
        } else if keep_warning {
            a.runtime.moderation_check_status = "Using the last warning seen in the account browser".into();
        } else {
            moderation::apply(a, restriction);
        }
        if a.has_restriction() && identity_blocked {
            a.runtime.session_status = "Restricted · open browser".into();
        }
    });
    Ok(())
}

/// Session, moderation, age-group and Robux checks for one account (BrowserHub.CheckHealth).
pub async fn check_health(this: WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp) -> Result<()> {
    let cookie = match read_cookie_for_check(&this, id, cx).await {
        Ok(c) => c,
        Err(e) => {
            fail_all(&this, id, cx, &e, true);
            return Err(e);
        }
    };
    let mut restricted: Option<Error> = None;
    match verify_cookie(&this, id, cookie.clone(), cx).await {
        Ok(_) => {}
        Err(e @ Error::Api { status: 401 | 403, .. }) => restricted = Some(e),
        Err(e) => {
            fail_all(&this, id, cx, &e, true);
            return Err(e);
        }
    }
    let mut moderation_error = None;
    if let Err(e) = check_moderation(&this, id, &cookie, restricted.is_some(), cx).await {
        with_account(&this, id, cx, |a| moderation::failure(a, &e));
        if e.status() == Some(429) {
            fail_all(&this, id, cx, &e, false);
            return Err(e);
        }
        moderation_error = Some(e);
    }
    if let Some(e) = &restricted {
        fail_all(&this, id, cx, e, false);
    } else {
        let api = this.read_with(cx, |m, _| m.api.clone()).map_err(|_| Error::Canceled)?;
        let (a2, c2) = (api.clone(), cookie.clone());
        match rt::run(async move { a2.age_group(&c2).await }).await {
            Ok(result) => with_account(&this, id, cx, |a| {
                if let Err(e) = status::apply_age_group(a, &result) {
                    status::age_group_failure(a, &e);
                }
            }),
            Err(e) => {
                with_account(&this, id, cx, |a| status::age_group_failure(a, &e));
                if e.status() == Some(429) {
                    with_account(&this, id, cx, |a| status::robux_failure(a, &e));
                    return Err(e);
                }
            }
        }
        let c3 = cookie.clone();
        match rt::run(async move { api.robux_balance(&c3).await }).await {
            Ok(balance) => with_account(&this, id, cx, |a| {
                if let Err(e) = status::apply_robux(a, balance) {
                    status::robux_failure(a, &e);
                }
            }),
            Err(e) => {
                with_account(&this, id, cx, |a| status::robux_failure(a, &e));
                if e.status() == Some(429) {
                    return Err(e);
                }
            }
        }
    }
    match moderation_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// BrowserHub.CheckGameAccess.
pub async fn check_game_access(this: WeakEntity<Manager>, id: Uuid, place_id: i64, cx: &mut AsyncApp) -> Result<String> {
    let cookie = read_cookie_for_check(&this, id, cx).await?;
    match verify_cookie(&this, id, cookie.clone(), cx).await {
        Ok(_) => {}
        Err(e @ Error::Api { status: 401 | 403, .. }) => {
            if let Err(error) = check_moderation(&this, id, &cookie, true, cx).await {
                with_account(&this, id, cx, |a| moderation::failure(a, &error));
                return Err(error);
            }
            let label = this
                .read_with(cx, |m, _| m.state.account(id).and_then(|a| a.restriction.as_ref().map(|r| r.label(chrono::Utc::now()))))
                .ok()
                .flatten();
            return Ok(match label {
                Some(l) => format!("{l} · open the account browser to review Roblox's notice."),
                None => e.friendly(),
            });
        }
        Err(e) => return Err(e),
    }
    let (user_id, _) = account_snapshot(&this, id, cx)?;
    let api = this.read_with(cx, |m, _| m.api.clone()).map_err(|_| Error::Canceled)?;
    rt::run(async move { api.check_game_access(place_id, user_id, &cookie).await }).await
}
