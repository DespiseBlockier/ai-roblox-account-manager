//! Email 2FA during sign-in (AccountBrowser.Email): observes Roblox's email-code prompt, finds the
//! matching fresh code in a connected Gmail inbox, fills it once and presses Verify at most once.

use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gpui_kit::*;
use ram_core::gmail::{scripts, MailPurpose};
use ram_core::models::GmailConnection;
use ram_core::{Error, Result};

use super::{BrowserView, Host};
use crate::gmail;

#[derive(Default)]
pub(super) struct EmailLogin {
    pub(super) key: String,
    script: Option<String>,
    started: Option<DateTime<Utc>>,
    tried: bool,
    pub(super) attempt: u64,
    pub(super) pending_binding: Option<(GmailConnection, String)>,
}

impl EmailLogin {
    pub(super) fn cancel(&mut self) {
        self.attempt += 1;
    }
}

/// Installs the prompt observer for every new document in this browser.
pub(super) async fn install_observer(this: &WeakEntity<BrowserView>, host: &Rc<Host>, username: &str, cx: &mut AsyncApp) -> Result<()> {
    let key = scripts::new_key();
    let old = this.update(cx, |v, _| v.email.script.take()).map_err(|_| Error::Canceled)?;
    if let Some(old) = old {
        host.remove_script(&old);
    }
    let id = host.add_script(&scripts::install(&key, username)?).await?;
    this.update(cx, |v, _| {
        v.email.key = key;
        v.email.script = Some(id);
    })
    .map_err(|_| Error::Canceled)
}

/// The email 2FA prompt on the current page, if any.
pub(super) async fn prompt(host: &Rc<Host>, key: &str) -> Option<scripts::Prompt> {
    if key.is_empty() || !ram_core::target::is_browser_page(&host.source()) {
        return None;
    }
    let raw = host.execute(&scripts::snapshot(key).ok()?).await.ok()?;
    scripts::parse_prompt(&raw)
}

impl BrowserView {
    /// Starts a new sign-in attempt: older email fills are abandoned.
    pub(super) fn reset_email_login(&mut self) {
        self.email.cancel();
        self.email.started = Some(Utc::now());
        self.email.tried = false;
        self.email.pending_binding = None;
    }

    /// MaybeFillEmailLogin: called from the login timer.
    pub(super) fn maybe_fill_email(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else { return };
        if !self.login.active || self.email.tried || self.email.key.is_empty() {
            return;
        }
        let automatic = self.manager.read_with(cx, |m, _| gmail::has_automatic(m)).unwrap_or(false);
        if !automatic {
            return;
        }
        let (key, attempt, started) = (self.email.key.clone(), self.email.attempt, self.email.started.unwrap_or_else(Utc::now));
        let id = self.account_id;
        let queued = self.login.credential.as_ref().map(|c| c.username.clone());
        // Mark tried before the async prompt check so a slow page never starts two fills.
        self.email.tried = true;
        let task = cx.spawn_in(window, async move |this, cx| {
            let current = |cx: &mut AsyncWindowContext| this.read_with(cx, |v, _| v.login.active && v.email.attempt == attempt).unwrap_or(false);
            let Some(found_prompt) = prompt(&host, &key).await else {
                let _ = this.update(cx, |v, _| {
                    if v.email.attempt == attempt {
                        v.email.tried = false;
                    }
                });
                return;
            };
            let manager = this.read_with(cx, |v, _| v.manager.clone()).ok();
            let Some(manager) = manager else { return };
            let saved = manager
                .read_with(cx, |m, _| m.state.account(id).or(m.enrollment.current.as_ref().filter(|a| a.id == id)).filter(|a| a.user_id > 0).map(|a| a.username.clone()))
                .ok()
                .flatten();
            let expected = queued.or(saved).unwrap_or_else(|| found_prompt.username.clone());
            if expected.is_empty() || !expected.eq_ignore_ascii_case(&found_prompt.username) {
                let _ = this.update(cx, |v, _| {
                    if v.email.attempt == attempt {
                        v.email.tried = false;
                    }
                });
                return;
            }
            let status = |text: String, cx: &mut AsyncWindowContext| {
                let _ = this.update(cx, |v, cx| v.set_status(text, cx));
            };
            let connections = manager.read_with(cx, |m, _| gmail::for_login(m, m.state.account(id).or(m.enrollment.current.as_ref().filter(|a| a.id == id)))).unwrap_or_default();
            if connections.is_empty() {
                status("Automatic email codes are disabled for this account. Enable them in Gmail connections.".into(), cx);
                return;
            }
            status(format!("Waiting for a fresh Roblox email code for @{expected}…"), cx);
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            let result: Result<bool> = async {
                while current(cx) && std::time::Instant::now() < deadline {
                    for (connection, address) in &connections {
                        let found = gmail::find(&manager, connection, &expected, address, MailPurpose::LoginCode, started, cx).await?;
                        if !current(cx) {
                            return Ok(true);
                        }
                        let now_prompt = prompt(&host, &key).await;
                        if now_prompt.as_ref().is_none_or(|p| p.document != found_prompt.document || p.id != found_prompt.id || !p.username.eq_ignore_ascii_case(&expected)) {
                            return Ok(true);
                        }
                        let mail = match found {
                            Ok(mail) => mail,
                            Err(reason) => {
                                status(format!("{reason} Still waiting for a fresh code for @{expected}…"), cx);
                                continue;
                            }
                        };
                        if host.execute(&scripts::fill(&key, found_prompt.id, &mail.value, &found_prompt.document)?).await.ok().as_deref() != Some("true") || !current(cx) {
                            return Ok(true);
                        }
                        manager.update(cx, |m, _| gmail::consume(m, connection, &mail)).map_err(|_| Error::Canceled)??;
                        let _ = this.update(cx, |v, _| v.email.pending_binding = Some((connection.clone(), address.clone())));
                        cx.background_executor().timer(Duration::from_millis(200)).await;
                        if !current(cx) {
                            return Ok(true);
                        }
                        let submitted = host.execute(&scripts::submit(&key, found_prompt.id, &mail.value, &found_prompt.document)?).await;
                        if current(cx) {
                            status(
                                if submitted.ok().as_deref() == Some("true") {
                                    "Email 2FA code submitted once. Waiting for verified sign-in…".into()
                                } else {
                                    "Email 2FA code filled. Click Verify in Roblox; no code retry will be made.".into()
                                },
                                cx,
                            );
                        }
                        return Ok(true);
                    }
                    cx.background_executor().timer(Duration::from_secs(5)).await;
                }
                Ok(false)
            }
            .await;
            if current(cx) {
                match result {
                    Ok(false) => status("No matching fresh Roblox email code arrived. Complete email verification manually.".into(), cx),
                    Ok(true) | Err(Error::Canceled) => {}
                    Err(e) => status(format!("{} Complete email 2FA manually.", e.friendly()), cx),
                }
            }
        });
        self._tasks.push(task);
    }
}

/// OpenEmailView: a fresh private WebView2 signed in with `cookie`, shown over the account page so
/// verification links never disturb the page running browser code.
pub(super) async fn open_overlay(view: &WeakEntity<BrowserView>, cookie: String, cx: &mut AsyncApp) -> Result<Rc<Host>> {
    let (hwnd, manager, id, old) = view.update(cx, |v, _| (v.hwnd, v.manager.clone(), v.account_id, v.overlay.take())).map_err(|_| Error::Canceled)?;
    drop(old);
    let (user_data, window) = manager
        .read_with(cx, |m, _| (m.vault.browser_root(&crate::platform::device_key()), m.browsers.entries.get(&id).map(|e| e.window)))
        .map_err(|_| Error::Canceled)?;
    let window = window.ok_or(Error::Canceled)?;
    let (tx, rx) = futures::channel::mpsc::unbounded();
    let host = Rc::new(Host::create(hwnd, &user_data, &format!("Email{}", uuid::Uuid::new_v4().simple()), true, tx).await?);
    host.restore_session(cookie).await?;
    let shown = host.clone();
    window
        .update(cx, |_, w, cx| {
            let _ = view.update(cx, |v, _| {
                if let Some(main) = &v.host {
                    main.set_visible(false);
                }
                v.overlay = Some(shown.clone());
                v.sync_bounds(w);
                shown.set_visible(true);
                shown.focus();
            });
        })
        .map_err(|_| Error::Canceled)?;
    let weak = view.clone();
    cx.spawn(async move |cx| {
        use futures::StreamExt as _;
        let mut rx = rx;
        while let Some(event) = rx.next().await {
            let alive = match event {
                super::HostEvent::Source(s) => weak
                    .update(cx, |v, cx| {
                        v.address = super::display_address(&s).into();
                        cx.notify();
                    })
                    .is_ok(),
                super::HostEvent::CloseRequested => {
                    let _ = window.update(cx, |_, w, _| w.remove_window());
                    false
                }
                _ => weak.read_with(cx, |_, _| ()).is_ok(),
            };
            if !alive {
                break;
            }
        }
    })
    .detach();
    Ok(host)
}
