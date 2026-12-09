//! Runs browser code for one account (AccountBrowser.RunCode): opens the account's browser,
//! verifies its identity, installs `ram`, polls the page every 500 ms, serves `ram.addAccount`
//! and, when asked, confirms group membership before reporting completion.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures::channel::oneshot;
use futures::future::{select, Either};
use gpui_kit::*;
use ram_core::code::{self, AddAccountRequest, CodeRequest, Outcome, Phase};
use ram_core::gmail::{self as gm, EmailInfo, EmailRequest, MailPurpose};
use ram_core::{login, status, target, Error, Result};
use serde_json::json;
use uuid::Uuid;

use super::{BrowserView, Host, HOME};
use crate::manager::Manager;
use crate::{gmail, rt};

const STOPPED: &str = "Browser closed or Stop requested. Remaining accounts were not run.";
const TIMED_OUT: &str = "The account timed out. The queue stopped without marking it completed.";

enum Halt {
    Stopped,
    TimedOut,
    Failed(Error),
}

impl From<Error> for Halt {
    fn from(e: Error) -> Self {
        Halt::Failed(e)
    }
}

struct Run<'a> {
    manager: WeakEntity<Manager>,
    view: WeakEntity<BrowserView>,
    host: Rc<Host>,
    account: Option<Uuid>,
    user_id: i64,
    stop: Rc<Cell<bool>>,
    deadline: Instant,
    executor: BackgroundExecutor,
    progress: &'a dyn Fn(String, &mut AsyncApp),
    last: String,
    key: Option<String>,
    started: chrono::DateTime<chrono::Utc>,
}

impl Run<'_> {
    fn check(&self, cx: &mut AsyncApp) -> std::result::Result<(), Halt> {
        if self.stop.get() || self.view.read_with(cx, |_, _| ()).is_err() || self.manager.read_with(cx, |m, _| m.closing).unwrap_or(true) {
            return Err(Halt::Stopped);
        }
        if Instant::now() >= self.deadline {
            return Err(Halt::TimedOut);
        }
        Ok(())
    }

    /// Awaits `fut`, giving up after `limit` or when the run is stopped.
    async fn within<T>(&self, fut: impl Future<Output = Result<T>>, limit: Duration, on_timeout: &str, cx: &mut AsyncApp) -> std::result::Result<T, Halt> {
        let until = Instant::now() + limit;
        let mut fut = std::pin::pin!(fut);
        loop {
            self.check(cx)?;
            if Instant::now() >= until {
                return Err(Halt::Failed(Error::user(on_timeout)));
            }
            let tick = self.executor.timer(Duration::from_millis(100));
            match select(fut.as_mut(), std::pin::pin!(tick)).await {
                Either::Left((result, _)) => return Ok(result?),
                Either::Right(_) => {}
            }
        }
    }

    async fn sleep(&self, duration: Duration, cx: &mut AsyncApp) -> std::result::Result<(), Halt> {
        let until = Instant::now() + duration;
        while Instant::now() < until {
            self.check(cx)?;
            self.executor.timer(Duration::from_millis(100)).await;
        }
        Ok(())
    }

    fn report(&mut self, message: &str, cx: &mut AsyncApp) {
        if message == self.last {
            return;
        }
        self.last = message.to_string();
        let text = message.to_string();
        let _ = self.view.update(cx, |v, cx| v.set_status(text, cx));
        (self.progress)(message.to_string(), cx);
    }

    async fn execute(&self, script: String, cx: &mut AsyncApp) -> std::result::Result<String, Halt> {
        self.within(self.host.execute(&script), Duration::from_secs(5), "Browser code stopped responding. The browser was closed and the queue stopped.", cx).await
    }

    async fn api(&self, cx: &mut AsyncApp) -> std::result::Result<ram_core::roblox::RobloxApi, Halt> {
        self.manager.read_with(cx, |m, _| m.api.clone()).map_err(|_| Halt::Stopped)
    }

    async fn session(&self, cx: &mut AsyncApp) -> std::result::Result<String, Halt> {
        self.within(self.host.read_session(), Duration::from_secs(15), "The browser session could not be read.", cx).await
    }

    /// VerifyCodeIdentity: the live browser session must belong to the selected account.
    async fn verify_identity(&self, cx: &mut AsyncApp) -> std::result::Result<String, Halt> {
        let id = self.account.expect("saved account");
        let cookie = self.session(cx).await?;
        let api = self.api(cx).await?;
        let c = cookie.clone();
        let identity = self.within(rt::run(async move { api.identity(&c).await }), Duration::from_secs(60), "Roblox did not respond.", cx).await?;
        let matches = self.user_id > 0 && identity.id == self.user_id;
        let _ = self.manager.update(cx, |m, cx| {
            if let Some(a) = m.state.account_mut(id) {
                if matches {
                    status::session_valid(a);
                } else {
                    a.runtime.session_status = "Wrong account · sign in".into();
                }
            }
            cx.notify();
        });
        if !matches {
            return Err(Halt::Failed(Error::user("The browser identity does not match the selected account. The queue stopped.")));
        }
        Ok(cookie)
    }

    /// LoadCodePage: navigate and wait (30 s) for that navigation to complete.
    async fn load(&self, url: &str, cx: &mut AsyncApp) -> std::result::Result<(), Halt> {
        let (tx, rx) = oneshot::channel();
        self.view
            .update(cx, |v, _| {
                v.code_nav = Some((None, tx));
                v.navigate(url);
            })
            .map_err(|_| Halt::Stopped)?;
        let loaded = self.within(async { rx.await.map_err(|_| Error::Canceled) }, Duration::from_secs(30), "The Roblox page could not load. The queue stopped before running code.", cx).await;
        let _ = self.view.update(cx, |v, _| v.code_nav = None);
        if !loaded? {
            return Err(Halt::Failed(Error::user("The Roblox page could not load. The queue stopped before running code.")));
        }
        Ok(())
    }

    /// `ram.addAccount(password)`: saves the browser's current verified session.
    async fn add_account(&self, call: &AddAccountRequest, cx: &mut AsyncApp) -> std::result::Result<serde_json::Value, Halt> {
        let result: std::result::Result<(i64, String), Halt> = async {
            login::validate_password(call.password.as_deref())?;
            let cookie = self.session(cx).await?;
            let api = self.api(cx).await?;
            let c = cookie.clone();
            let identity = self.within(rt::run(async move { api.identity(&c).await }), Duration::from_secs(60), "Roblox did not respond.", cx).await?;
            if !target::is_browser_page(&self.host.source()) || self.session(cx).await? != cookie {
                return Err(Error::user("The browser session changed. Try adding the current account again.").into());
            }
            if self.account.is_some() && identity.id != self.user_id {
                return Err(Error::user("This browser no longer matches its selected account. Use a guest browser to add a different account.").into());
            }
            while self.manager.read_with(cx, |m, _| m.checking_sessions && !m.closing).unwrap_or(false) {
                self.sleep(Duration::from_millis(100), cx).await?;
            }
            let password = call.password.clone();
            let saved = self
                .manager
                .update(cx, |m, cx| -> Result<String> {
                    if m.closing || m.login_running || m.enrollment.current.is_some() {
                        return Err(Error::user("Finish the active sign-in operation before adding this browser account."));
                    }
                    let Manager { vault, state, .. } = m;
                    let id = login::save_verified(state, &identity, &cookie, password.as_deref(), None, |s| vault.save(s))?;
                    let username = state.account_mut(id).map(|a| {
                        status::session_valid(a);
                        a.username.clone()
                    });
                    let username = username.unwrap_or_default();
                    m.set_status(format!("Saved @{username} from browser code."), cx);
                    Ok(username)
                })
                .map_err(|_| Halt::Stopped)??;
            Ok((identity.id, saved))
        }
        .await;
        match result {
            Ok((user_id, username)) => Ok(json!({"success": true, "userId": user_id.to_string(), "username": username})),
            Err(Halt::Failed(e)) => Ok(json!({"success": false, "error": e.friendly()})),
            Err(other) => Err(other),
        }
    }

    fn stopped(&self) -> bool {
        self.stop.get() || Instant::now() >= self.deadline
    }

    /// `ram.email.*` (AccountBrowser.Code Email).
    async fn email(&mut self, mut call: EmailRequest, cx: &mut AsyncApp) -> std::result::Result<serde_json::Value, Halt> {
        let result: std::result::Result<serde_json::Value, Halt> = async {
            call.validate()?;
            if call.action == "list" {
                return Ok(self.manager.read_with(cx, |m, _| gmail::list(m)).map_err(|_| Halt::Stopped)?);
            }
            let connection = self.manager.read_with(cx, |m, _| gmail::resolve(m, &call.mailbox)).map_err(|_| Halt::Stopped)??;
            let recipient = gmail::recipient(&connection, &call.address)?;
            if call.action == "waitForCode" {
                let key = self.view.read_with(cx, |v, _| v.email.key.clone()).map_err(|_| Halt::Stopped)?;
                let prompt = super::email::prompt(&self.host, &key).await.unwrap_or_default();
                let saved = self.account.and_then(|id| self.manager.read_with(cx, |m, _| m.state.account(id).map(|a| a.username.clone())).ok().flatten());
                let expected = saved.clone().unwrap_or_else(|| prompt.username.clone());
                let username = if call.username.is_empty() { expected.clone() } else { call.username.clone() };
                let known = self.manager.read_with(cx, |m, _| gmail::known_login(m, connection.id, &username, &recipient)).unwrap_or(false);
                if username.is_empty() || (!expected.is_empty() && !expected.eq_ignore_ascii_case(&username)) || (saved.is_none() && expected.is_empty() && !known) {
                    return Err(Error::user("Email codes must match this account, its observed login, or a saved Gmail-associated account.").into());
                }
                let mail = gmail::wait(&self.manager, &connection, &username, &recipient, MailPurpose::LoginCode, self.started, Duration::from_secs(call.timeout_seconds as u64), &|| self.stopped(), cx).await;
                self.check(cx)?;
                let mail = mail?;
                self.manager.update(cx, |m, _| gmail::consume(m, &connection, &mail)).map_err(|_| Halt::Stopped)??;
                return Ok(json!({"code": mail.value, "receivedAt": mail.received.to_rfc3339()}));
            }
            let cookie = self.session(cx).await?;
            let api = self.api(cx).await?;
            let c = cookie.clone();
            let identity = self.within(rt::run(async move { api.identity(&c).await }), Duration::from_secs(60), "Roblox did not respond.", cx).await?;
            if (self.account.is_some() && identity.id != self.user_id) || self.session(cx).await? != cookie {
                return Err(Error::user("This browser does not match the account being linked.").into());
            }
            let verified = self.link_and_verify(&connection, &recipient, &identity, cookie, call.replace_existing, cx).await?;
            Ok(json!({"verified": verified, "address": recipient, "username": identity.name}))
        }
        .await;
        match result {
            Ok(value) => Ok(json!({"success": true, "value": value})),
            Err(Halt::Failed(Error::Canceled)) => Err(Halt::Stopped),
            Err(Halt::Failed(e)) => Ok(json!({"success": false, "error": e.friendly()})),
            Err(other) => Err(other),
        }
    }

    async fn email_info(&self, cookie: &str, cx: &mut AsyncApp) -> std::result::Result<EmailInfo, Halt> {
        let api = self.api(cx).await?;
        let c = cookie.to_string();
        let raw = self.within(rt::run(async move { api.email_info(&c).await }), Duration::from_secs(60), "Roblox did not respond.", cx).await?;
        Ok(EmailInfo::parse(&raw)?)
    }

    /// VerifyEmailInBrowser: sets (or re-sends) the Roblox email, then opens the matching fresh
    /// verification link in a private overlay browser and waits for Roblox to report it verified.
    async fn link_and_verify(&mut self, connection: &ram_core::models::GmailConnection, recipient: &str, identity: &ram_core::models::RobloxIdentity, cookie: String, replace_existing: bool, cx: &mut AsyncApp) -> std::result::Result<bool, Halt> {
        let (saved, password) = self
            .manager
            .read_with(cx, |m, _| gmail::saved_account(m, identity).map(|id| (id, m.state.account(id).map(|a| a.saved_password.clone()).unwrap_or_default())))
            .map_err(|_| Halt::Stopped)??;
        let bind = |verified: bool, this: &Self, cx: &mut AsyncApp| -> std::result::Result<(), Halt> {
            this.manager
                .update(cx, |m, cx| {
                    let r = gmail::bind(m, saved, connection, recipient, true, verified);
                    cx.notify();
                    r
                })
                .map_err(|_| Halt::Stopped)??;
            Ok(())
        };
        let mut current = self.email_info(&cookie, cx).await?;
        let was_verified = current.verified;
        if current.exactly_matches(recipient) && current.verified {
            bind(true, self, cx)?;
            return Ok(true);
        }
        let same = current.could_match(recipient);
        if !current.address.is_empty() && !same && !replace_existing {
            return Err(Error::user("This Roblox account already has a different email. Use replaceExisting:true only if you intend to replace it.").into());
        }
        if current.masked && current.verified && same && !replace_existing {
            return Err(Error::user("Roblox reports an already verified email but hides its full address. The manager cannot confirm an exact match. Use the Gmail window to associate it locally without changing the Roblox email.").into());
        }
        self.check(cx)?;
        let overlay = super::email::open_overlay(&self.view, cookie.clone(), cx).await?;
        overlay.navigate("https://www.roblox.com/my/account#!/info");
        let started = chrono::Utc::now();
        self.report(&format!("Linking the Roblox email address to @{}…", identity.name), cx);
        let api = self.api(cx).await?;
        let (c, r) = (cookie.clone(), recipient.to_string());
        self.within(
            rt::run(async move {
                if same {
                    api.resend_email_verification(&c).await
                } else {
                    api.set_email(&c, &r, &password).await
                }
            }),
            Duration::from_secs(60),
            "Roblox did not respond.",
            cx,
        )
        .await?;
        bind(false, self, cx)?;
        overlay.navigate("https://www.roblox.com/my/account#!/info");
        self.report(&format!("Waiting for a fresh Roblox verification email for @{}…", identity.name), cx);
        let (mut navigated, mut confirmation) = (false, false);
        let until = Instant::now() + Duration::from_secs(120);
        while Instant::now() < until {
            self.check(cx)?;
            let session = self.within(overlay.read_session(), Duration::from_secs(15), "The verification browser stopped responding.", cx).await;
            if session.ok().as_deref() != Some(cookie.as_str()) {
                return Err(Error::user("The verification browser session changed. The account is saved; check email verification in Roblox.").into());
            }
            current = self.email_info(&cookie, cx).await?;
            // A masked address alone cannot prove which full address Roblox verified.
            if current.verified && (current.exactly_matches(recipient) || (current.masked && current.could_match(recipient) && !was_verified && navigated)) {
                bind(true, self, cx)?;
                self.report(&format!("Roblox confirmed the email is verified for @{}.", identity.name), cx);
                return Ok(true);
            }
            if !navigated {
                if let Ok(mail) = gmail::find(&self.manager, connection, &identity.name, recipient, MailPurpose::VerifyEmail, started, cx).await? {
                    self.manager.update(cx, |m, _| gmail::consume(m, connection, &mail)).map_err(|_| Halt::Stopped)??;
                    if !gm::is_verification_url(&mail.value) {
                        return Err(Error::user("The verification link is unsupported. Complete verification manually.").into());
                    }
                    overlay.navigate(&mail.value);
                    navigated = true;
                    self.report("Opened Roblox's email verification page. Waiting for Roblox to confirm verification…", cx);
                }
            }
            if navigated && !confirmation {
                confirmation = true;
                let result = self.within(overlay.execute(gm::scripts::CONFIRM_VERIFICATION), Duration::from_secs(5), "The verification browser stopped responding.", cx).await;
                // Proven no click: try again. An uncertain result is never replayed.
                if matches!(result.as_ref().map(String::as_str), Ok("false")) {
                    confirmation = false;
                }
            }
            self.sleep(Duration::from_secs(5), cx).await?;
        }
        Err(Error::user("The account is saved, but the manager could not confirm the requested email. Check the verification browser before trying email setup again.").into())
    }

    async fn run(&mut self, request: &CodeRequest, cx: &mut AsyncApp) -> std::result::Result<(Outcome, String), Halt> {
        let guest = self.account.is_none();
        self.report("Loading the requested Roblox page…", cx);
        let observed = self.account.and_then(|id| self.manager.read_with(cx, |m, _| m.state.account(id).map(|a| a.username.clone())).ok().flatten()).unwrap_or_default();
        super::email::install_observer(&self.view, &self.host, &observed, cx).await?;
        self.load(&request.url, cx).await?;
        if !guest {
            self.report("Verifying the selected account before running code…", cx);
            self.verify_identity(cx).await?;
        }
        let key = code::new_key();
        self.key = Some(key.clone());
        let username = self.account.and_then(|id| self.manager.read_with(cx, |m, _| m.state.account(id).map(|a| a.username.clone())).ok().flatten()).unwrap_or_default();
        let identity = (!guest).then_some((self.user_id, username.as_str()));
        let installed = self.execute(code::install(&key, identity, &request.code)?, cx).await?;
        let ok = serde_json::from_str::<serde_json::Value>(&installed).ok().is_some_and(|v| v.get("installed") == Some(&serde_json::Value::Bool(true)));
        if !ok {
            return Err(Error::user("The code could not start. Check its JavaScript syntax and starting page.").into());
        }
        let mut next_membership_check = Instant::now();
        let mut account_ids = std::collections::HashSet::new();
        let mut email_ids = std::collections::HashSet::new();
        loop {
            self.check(cx)?;
            let source = self.host.source();
            if !target::is_browser_page(&source) || (!guest && login::is_login_page(&source)) {
                return Err(Error::user("The browser left the signed-in Roblox page. The queue stopped.").into());
            }
            let raw = self.execute(code::read(&key)?, cx).await?;
            let state = code::parse(&raw)?;
            if let Some(call) = &state.account {
                if !account_ids.insert(call.id) {
                    return Err(Error::user("Invalid concurrent account save.").into());
                }
                let reply = self.add_account(call, cx).await?;
                let _ = self.host.execute(&code::reply_account(&key, call.id, &reply)?).await;
            }
            if let Some(call) = state.email {
                if !email_ids.insert(call.id) {
                    return Err(Error::user("Await each email operation before starting another.").into());
                }
                let id = call.id;
                let reply = self.email(call, cx).await?;
                let _ = self.host.execute(&code::reply_email(&key, id, &reply)?).await;
            }
            if state.phase != Phase::Done || request.confirm_group.is_none() {
                self.report(&state.message, cx);
            }
            match state.phase {
                Phase::Stopped => return Ok((Outcome::Stopped, state.message)),
                Phase::Failed => return Ok((Outcome::Failed, state.message)),
                Phase::Done if Instant::now() >= next_membership_check => {
                    if guest {
                        return Ok((Outcome::Completed, "Guest code completed.".into()));
                    }
                    let cookie = self.verify_identity(cx).await?;
                    match request.confirm_group {
                        Some(group) => {
                            let api = self.api(cx).await?;
                            let user = self.user_id;
                            let member = self.within(rt::run(async move { api.is_group_member(&cookie, user, group).await }), Duration::from_secs(60), "Roblox did not respond.", cx).await?;
                            if member {
                                return Ok((Outcome::Completed, "Group membership independently confirmed.".into()));
                            }
                            next_membership_check = Instant::now() + Duration::from_secs(5);
                            self.report("Waiting for Roblox to confirm actual group membership. A pending request does not complete this account.", cx);
                        }
                        None => return Ok((Outcome::Completed, "Code completed.".into())),
                    }
                }
                _ => {}
            }
            self.sleep(Duration::from_millis(500), cx).await?;
        }
    }
}

/// Runs `request` for one saved account (or a guest browser when `account` is None). The browser is
/// always closed afterwards, even if the page ignores the abort signal.
pub async fn run_code(manager: WeakEntity<Manager>, account: Option<Uuid>, request: &CodeRequest, stop: Rc<Cell<bool>>, progress: &dyn Fn(String, &mut AsyncApp), cx: &mut AsyncApp) -> (Outcome, String) {
    let started = Instant::now();
    let view = match super::open(manager.clone(), account, HOME.into(), false, false, cx).await {
        Ok(v) => v,
        Err(e) => return (Outcome::Failed, e.friendly()),
    };
    let (host, browser_id) = match view.read_with(cx, |v, _| (v.host.clone(), v.account_id)) {
        Ok((Some(h), id)) => (h, id),
        _ => return (Outcome::Stopped, STOPPED.into()),
    };
    let user_id = account.and_then(|id| manager.read_with(cx, |m, _| m.state.account(id).map(|a| a.user_id)).ok().flatten()).unwrap_or(0);
    let username = account.and_then(|id| manager.read_with(cx, |m, _| m.state.account(id).map(|a| a.username.clone())).ok().flatten()).unwrap_or_default();
    let window = manager.read_with(cx, |m, _| m.browsers.entries.get(&browser_id).map(|e| e.window)).ok().flatten();
    if let Some(window) = window {
        let title = if account.is_none() { "Browser code · Guest".to_string() } else { format!("Browser code · @{username}") };
        let _ = window.update(cx, |_, w, cx| {
            w.set_window_title(&title);
            let _ = view.update(cx, |v, _| {
                v.code_running = true;
                v.show_for_user(w);
            });
        });
    }
    let executor = cx.background_executor().clone();
    let mut run = Run { manager: manager.clone(), view: view.clone(), host: host.clone(), account, user_id, stop, deadline: started + request.timeout, executor, progress, last: String::new(), key: None, started: chrono::Utc::now() };
    let result = run.run(request, cx).await;
    let outcome = match result {
        Ok(r) => r,
        Err(Halt::Stopped) => (Outcome::Stopped, STOPPED.into()),
        Err(Halt::TimedOut) => (Outcome::Failed, TIMED_OUT.into()),
        Err(Halt::Failed(e)) => {
            if let Some(id) = account {
                if matches!(e, Error::Api { .. } | Error::MissingSession) {
                    let _ = manager.update(cx, |m, cx| {
                        if let Some(a) = m.state.account_mut(id) {
                            status::session_failure(a, &e);
                        }
                        cx.notify();
                    });
                }
            }
            (Outcome::Failed, e.friendly())
        }
    };
    if view.read_with(cx, |_, _| ()).is_ok() {
        // Stop the page's code, then close the browser: closing disposes the document even if the
        // code ignores the abort signal.
        if let Some(script) = run.key.as_deref().and_then(|k| code::stop(k).ok()) {
            let timer = cx.background_executor().timer(Duration::from_millis(500));
            let _ = select(std::pin::pin!(host.execute(&script)), std::pin::pin!(timer)).await;
        }
        let _ = manager.update(cx, |m, cx| m.browsers.close(browser_id, cx));
    }
    outcome
}

