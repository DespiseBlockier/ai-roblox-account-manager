//! Account browsers: one GPUI window per account hosting a WebView2 child, plus the registry the
//! manager uses to find open browsers. Ports AccountBrowser.cs / BrowserHub.Open / Clear.

#[cfg_attr(windows, path = "host_windows.rs")]
#[cfg_attr(not(windows), path = "host_stub.rs")]
mod host;
mod code;
mod email;

pub use code::run_code;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use futures::StreamExt;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::h_flex;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ram_core::login::{self, LoginCredential, LoginOutcome};
use ram_core::{target, Error, Result};
use uuid::Uuid;

pub use host::Host;

use crate::manager::Manager;
use crate::theme::{self, c};
use crate::{platform, rt};

#[cfg_attr(not(windows), allow(dead_code))]
pub enum HostEvent {
    Status(String),
    Source(String),
    NavigationStarting(u64),
    NavigationCompleted { success: bool, id: u64 },
    Launch(String),
    CloseRequested,
}

pub const HOME: &str = "https://www.roblox.com/home";
pub const LOGIN: &str = "https://www.roblox.com/login";

const WARNING_SCRIPT: &str = r#"(() => {
  const lines = document.body?.innerText.split(/\r?\n/).map(line => line.trim().toLowerCase()) ?? [];
  if (!lines.includes('warning') || !lines.includes('what happened') ||
      !lines.some(line => line.startsWith('moderator note:'))) return false;
  return [...document.querySelectorAll('button, [role="button"]')].some(button =>
    button.innerText.trim().toLowerCase() === 'continue' && button.getClientRects().length > 0 &&
    getComputedStyle(button).visibility === 'visible');
})()"#;

struct Entry {
    view: WeakEntity<BrowserView>,
    window: AnyWindowHandle,
}

/// Open account browsers by account id.
#[derive(Default)]
pub struct Browsers {
    entries: HashMap<Uuid, Entry>,
}

impl Browsers {
    pub fn count(&self) -> usize {
        self.entries.len()
    }

    fn view(&self, id: Uuid) -> Option<Entity<BrowserView>> {
        self.entries.get(&id).and_then(|e| e.view.upgrade())
    }

    /// A future reading the open browser's live session, if this account has a ready browser.
    pub fn read_session(&self, id: Uuid, cx: &App) -> Option<impl std::future::Future<Output = Result<String>> + use<>> {
        let view = self.view(id)?;
        let host = view.read(cx).host.clone()?;
        Some(host.read_session())
    }

    pub fn is_on_moderation_page(&self, id: Uuid, cx: &App) -> bool {
        self.view(id).is_some_and(|v| v.read(cx).is_on_moderation_page())
    }

    pub fn close(&mut self, id: Uuid, cx: &mut App) {
        if let Some(entry) = self.entries.remove(&id) {
            let _ = entry.window.update(cx, |_, window, _| window.remove_window());
        }
    }

    pub fn close_all(&mut self, cx: &mut App) {
        for (_, entry) in self.entries.drain() {
            let _ = entry.window.update(cx, |_, window, _| window.remove_window());
        }
    }
}

#[derive(Default)]
struct LoginState {
    credential: Option<Rc<LoginCredential>>,
    active: bool,
    filled: bool,
    autofilling: bool,
    submitted: bool,
    attempt_key: String,
    last_cookie: Option<String>,
    abandoned: bool,
    allow_skip: bool,
    done: Option<oneshot::Sender<LoginOutcome>>,
}

pub struct BrowserView {
    pub account_id: Uuid,
    pub guest: bool,
    manager: WeakEntity<Manager>,
    host: Option<Rc<Host>>,
    pub ready: bool,
    failed: Option<String>,
    pub shown_for_user: bool,
    hwnd: isize,
    address: SharedString,
    status: SharedString,
    navigation_id: u64,
    checking: bool,
    login: LoginState,
    code_nav: Option<(Option<u64>, oneshot::Sender<bool>)>,
    email: email::EmailLogin,
    /// Private verification browser shown over the account page during ram.email.linkAndVerify.
    overlay: Option<Rc<Host>>,
    pub code_running: bool,
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    _tasks: Vec<Task<()>>,
}

impl BrowserView {
    fn new(manager: WeakEntity<Manager>, account_id: Uuid, guest: bool, profile: String, private: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hwnd = platform::hwnd_of(window).unwrap_or(0);
        let (tx, rx) = mpsc::unbounded();
        let user_data = manager.read_with(cx, |m, _| m.vault.browser_root(&platform::device_key())).unwrap_or_default();
        let create = cx.spawn_in(window, async move |this, cx| {
            let result = Host::create(hwnd, &user_data, &profile, private, tx).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(host) => {
                        this.host = Some(Rc::new(host));
                        this.ready = true;
                        this.sync_bounds(window);
                    }
                    Err(e) => this.failed = Some(e.friendly()),
                }
                cx.notify();
            });
        });
        let events = cx.spawn_in(window, async move |this, cx| {
            let mut rx = rx;
            while let Some(event) = rx.next().await {
                if this.update_in(cx, |this, window, cx| this.on_event(event, window, cx)).is_err() {
                    break;
                }
            }
        });
        let status = if guest {
            "Fresh private guest session. Sign-ins here are not automatically saved to your account list."
        } else {
            "Sign in on Roblox, then click Connect account. Complete 2-step verification on Roblox if requested."
        };
        let view = Self {
            account_id,
            guest,
            manager,
            host: None,
            ready: false,
            failed: None,
            shown_for_user: false,
            hwnd,
            address: "Loading browser…".into(),
            status: status.into(),
            navigation_id: 0,
            checking: false,
            login: LoginState::default(),
            code_nav: None,
            email: Default::default(),
            overlay: None,
            code_running: false,
            bounds: Rc::new(Cell::new(None)),
            _tasks: vec![create, events],
        };
        let manager = view.manager.clone();
        cx.on_release(move |this: &mut BrowserView, cx| {
            this.finish_login(LoginOutcome::Stopped);
            let id = this.account_id;
            let _ = manager.update(cx, |m, cx| {
                m.browsers.entries.remove(&id);
                cx.notify();
            });
        })
        .detach();
        view
    }

    fn is_on_moderation_page(&self) -> bool {
        let Some(host) = &self.host else { return false };
        !self.guest
            && self.shown_for_user
            && url::Url::parse(&host.source())
                .is_ok_and(|u| target::is_roblox_website(&u) && u.path().trim_end_matches('/').eq_ignore_ascii_case("/not-approved"))
    }

    fn sync_bounds(&self, window: &Window) {
        let Some(b) = self.bounds.get() else { return };
        let s = window.scale_factor();
        for host in self.host.iter().chain(self.overlay.iter()) {
            host.set_bounds((b.origin.x.as_f32() * s) as i32, (b.origin.y.as_f32() * s) as i32, (b.size.width.as_f32() * s) as i32, (b.size.height.as_f32() * s) as i32);
        }
    }

    pub fn show_for_user(&mut self, window: &mut Window) {
        self.shown_for_user = true;
        platform::show_native(self.hwnd);
        window.activate_window();
        if let Some(host) = &self.host {
            host.set_visible(true);
            host.focus();
        }
    }

    pub fn navigate(&self, url: &str) {
        if let Some(host) = &self.host {
            host.navigate(url);
        }
    }

    fn set_status(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.status = message.into();
        cx.notify();
    }

    fn finish_login(&mut self, outcome: LoginOutcome) {
        self.email.cancel();
        if let Some(done) = self.login.done.take() {
            let _ = done.send(outcome);
        }
    }

    fn on_event(&mut self, event: HostEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            HostEvent::Status(s) => self.set_status(s, cx),
            HostEvent::Source(s) => {
                self.address = display_address(&s).into();
                cx.notify();
            }
            HostEvent::NavigationStarting(id) => {
                self.navigation_id = id;
                if let Some((pending @ None, _)) = &mut self.code_nav {
                    *pending = Some(id);
                }
            }
            HostEvent::NavigationCompleted { success, id } => {
                if self.code_nav.as_ref().is_some_and(|(pending, _)| *pending == Some(id)) {
                    let _ = self.code_nav.take().unwrap().1.send(success);
                }
                if !success {
                    return;
                }
                if self.login.active {
                    self.autofill(window, cx);
                } else {
                    self.check_warning(id, window, cx);
                }
            }
            HostEvent::Launch(uri) => {
                let result = self.manager.update(cx, |m, _| m.launch_player(&uri)).unwrap_or(Err(Error::Canceled));
                self.set_status(
                    match result {
                        Ok(()) => "Launch request sent to the Roblox player.".to_string(),
                        Err(e) => e.friendly(),
                    },
                    cx,
                );
            }
            HostEvent::CloseRequested => window.remove_window(),
        }
    }

    /// Observes Roblox's warning notice without interacting with it (CheckBrowserWarning).
    fn check_warning(&mut self, page: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else { return };
        let id = self.account_id;
        let trusted = self.manager.read_with(cx, |m, _| m.state.account(id).filter(|a| a.user_id > 0).map(|a| a.session_cookie.clone())).ok().flatten();
        let Some(trusted) = trusted.filter(|c| !c.is_empty()) else { return };
        if !self.is_on_moderation_page() {
            return;
        }
        let task = cx.spawn_in(window, async move |this, cx| {
            let current = |cx: &mut AsyncWindowContext| {
                this.read_with(cx, |v, _| !v.login.active && v.navigation_id == page && v.is_on_moderation_page()).unwrap_or(false)
            };
            let started = std::time::Instant::now();
            while started.elapsed() < Duration::from_secs(15) && current(cx) {
                if host.execute(WARNING_SCRIPT).await.ok().as_deref() == Some("true") {
                    if current(cx) && host.read_session().await.ok().as_deref() == Some(trusted.as_str()) && current(cx) {
                        let manager = this.read_with(cx, |v, _| v.manager.clone()).ok();
                        if let Some(m) = manager {
                            let _ = m.update(cx, |m, cx| m.browser_warning(id, cx));
                        }
                    }
                    return;
                }
                cx.background_executor().timer(Duration::from_millis(350)).await;
            }
        });
        self._tasks.push(task);
    }

    /// Reads this browser's session, verifies the identity and saves it (AccountBrowser.Connect).
    fn connect(&mut self, automatic: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.checking || self.login.abandoned || !self.ready || self.guest {
            return;
        }
        let Some(host) = self.host.clone() else { return };
        self.checking = true;
        let task = cx.spawn_in(window, async move |this, cx| {
            let result: Result<Option<String>> = async {
                let cookie = host.read_session().await?;
                let skip = this.read_with(cx, |v, _| v.login.abandoned || (automatic && v.login.last_cookie.as_deref() == Some(cookie.as_str()))).unwrap_or(true);
                if skip {
                    return Ok(None);
                }
                this.update(cx, |v, cx| {
                    v.login.last_cookie = Some(cookie.clone());
                    if !automatic {
                        v.set_status("Checking this browser's Roblox identity…", cx);
                    }
                })
                .ok();
                let (manager, id, queued) = this
                    .read_with(cx, |v, _| (v.manager.clone(), v.account_id, v.login.credential.as_ref().map(|c| c.username.clone())))
                    .map_err(|_| Error::Canceled)?;
                let api = manager.read_with(cx, |m, _| m.api.clone()).map_err(|_| Error::Canceled)?;
                let c2 = cookie.clone();
                let identity = rt::run(async move { api.identity(&c2).await }).await?;
                let saved = manager
                    .read_with(cx, |m, _| {
                        m.state.account(id).or(m.enrollment.current.as_ref().filter(|a| a.id == id)).map(|a| (a.user_id, a.username.clone()))
                    })
                    .ok()
                    .flatten();
                if let Some((user_id, username)) = &saved {
                    if *user_id > 0 && *user_id != identity.id {
                        return Err(Error::user(format!("This entry belongs to @{username}. Sign in to that account, or add a new entry for this account.")));
                    }
                }
                if let Some(q) = queued.filter(|q| !q.eq_ignore_ascii_case(&identity.name)) {
                    return Err(Error::user(format!("Sign in to the queued account @{q} before continuing.")));
                }
                manager.update(cx, |m, cx| {
                    let r = m.connected(id, &identity, &cookie, true);
                    if r.is_ok() {
                        m.status = format!("Connected @{}.", identity.name).into();
                    }
                    cx.notify();
                    r
                })
                .map_err(|_| Error::Canceled)??;
                Ok(Some(identity.name))
            }
            .await;
            let _ = this.update_in(cx, |v, window, cx| {
                v.checking = false;
                match result {
                    Ok(Some(name)) => {
                        window.set_window_title(&format!("Roblox · @{name} · Account browser"));
                        v.set_status(format!("Connected @{name}. You can close this browser and launch games from the manager."), cx);
                        v.email.cancel();
                        if let Some((connection, address)) = v.email.pending_binding.take() {
                            let id = v.account_id;
                            let bound = v.manager.update(cx, |m, cx| {
                                let r = crate::gmail::bind(m, id, &connection, &address, true, false);
                                cx.notify();
                                r
                            });
                            if !matches!(bound, Ok(Ok(()))) {
                                v.set_status("Signed in. The local email association could not be saved.", cx);
                            }
                        }
                        v.login.active = false;
                        v.login.credential = None;
                        v.login.last_cookie = None;
                        v.login.allow_skip = false;
                        v.finish_login(LoginOutcome::Connected);
                    }
                    Ok(None) => {}
                    Err(Error::MissingSession) if automatic => {}
                    Err(e) => v.set_status(e.friendly(), cx),
                }
            });
        });
        self._tasks.push(task);
    }

    /// Clears the profile, then opens the login page with the queued credentials (BeginLogin).
    pub fn begin_login(&mut self, credential: Option<LoginCredential>, progress: String, allow_skip: bool, done: oneshot::Sender<LoginOutcome>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            let _ = done.send(LoginOutcome::Stopped);
            return;
        };
        self.finish_login(LoginOutcome::Stopped);
        let observer_name = credential.as_ref().map(|c| c.username.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let cleared = host.clear_session().await;
            let saved_name = this
                .read_with(cx, |v, cx| v.manager.read_with(cx, |m, _| m.state.account(v.account_id).filter(|a| a.user_id > 0).map(|a| a.username.clone())).ok().flatten())
                .ok()
                .flatten();
            let _ = this.update(cx, |v, _| v.reset_email_login());
            if cleared.is_ok() {
                let name = observer_name.or(saved_name).unwrap_or_default();
                // Without the observer, email codes stay manual; sign-in continues regardless.
                let _ = email::install_observer(&this, &host, &name, cx).await;
            }
            let _ = this.update_in(cx, |v, window, cx| {
                if let Err(e) = cleared {
                    let _ = done.send(LoginOutcome::Stopped);
                    v.set_status(e.friendly(), cx);
                    return;
                }
                v.login = LoginState {
                    credential: credential.map(Rc::new),
                    active: true,
                    attempt_key: login::new_attempt_key(),
                    allow_skip,
                    done: Some(done),
                    ..Default::default()
                };
                window.set_window_title(&format!("Roblox sign in · {progress}"));
                let skip = if allow_skip { " Skip account moves to the next login without saving this one." } else { "" };
                v.set_status(format!("{progress} · Complete the Roblox login.{skip} Close this browser to stop the queue."), cx);
                v.show_for_user(window);
                host.navigate(LOGIN);
                v.start_login_timer(window, cx);
            });
        });
        self._tasks.push(task);
    }

    fn start_login_timer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let alive = this
                .update_in(cx, |v, window, cx| {
                    if !v.login.active {
                        return false;
                    }
                    v.autofill(window, cx);
                    v.maybe_fill_email(window, cx);
                    v.connect(true, window, cx);
                    true
                })
                .unwrap_or(false);
            if !alive {
                break;
            }
        });
        self._tasks.push(task);
    }

    fn skip_login(&mut self, window: &mut Window) {
        if !self.login.active || !self.login.allow_skip {
            return;
        }
        self.login.abandoned = true;
        self.login.active = false;
        self.login.credential = None;
        self.finish_login(LoginOutcome::Skipped);
        window.remove_window();
    }

    /// Fills the saved credentials once and presses Log In at most once (AccountBrowser.Autofill).
    fn autofill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(host), Some(credential)) = (self.host.clone(), self.login.credential.clone()) else { return };
        if !self.login.active || self.login.autofilling || !login::is_login_page(&host.source()) {
            return;
        }
        let key = self.login.attempt_key.clone();
        self.login.autofilling = true;
        let task = cx.spawn_in(window, async move |this, cx| {
            let current = |cx: &mut AsyncWindowContext| {
                this.read_with(cx, |v, _| v.login.active && !v.login.abandoned && v.login.attempt_key == key && v.login.credential.as_ref().is_some_and(|c| Rc::ptr_eq(c, &credential)))
                    .unwrap_or(false)
            };
            let filled = this.read_with(cx, |v, _| v.login.filled).unwrap_or(true);
            if !filled {
                let result = host.execute(&login::fill_script(&credential.username, &credential.password)).await;
                if !current(cx) || result.ok().as_deref() != Some("true") {
                    let _ = this.update(cx, |v, _| v.login.autofilling = false);
                    return;
                }
                let _ = this.update(cx, |v, cx| {
                    v.login.filled = true;
                    v.set_status(format!("Filled @{}.", credential.username), cx);
                });
            }
            let submitted = this.read_with(cx, |v, _| v.login.submitted).unwrap_or(true);
            if current(cx) && !submitted && !credential.password.is_empty() && login::is_login_page(&host.source()) {
                // Reserve the attempt before awaiting JS: an uncertain answer must never cause another click.
                let _ = this.update(cx, |v, _| v.login.submitted = true);
                let script = login::submit_script(&key, &credential.username, &credential.password);
                let result = match script {
                    Ok(s) => host.execute(&s).await,
                    Err(e) => Err(e),
                };
                if current(cx) {
                    let _ = this.update(cx, |v, cx| match result.as_deref() {
                        Ok("false") => {
                            v.login.submitted = false;
                            v.set_status("Details filled. Waiting for Log In to become ready; you can also click it manually.", cx);
                        }
                        Ok("true") => v.set_status("Log In pressed. Complete any Roblox verification. The next account opens after a verified sign-in.", cx),
                        _ => v.set_status("Automatic login could not be confirmed. Complete the login manually.", cx),
                    });
                }
            }
            let _ = this.update(cx, |v, _| v.login.autofilling = false);
        });
        self._tasks.push(task);
    }
}

fn display_address(source: &str) -> String {
    match url::Url::parse(source) {
        Ok(u) if target::is_roblox_website(&u) && u.path().trim_end_matches('/') == "/account/settings/verify-email" => {
            format!("{}://{}{} · verification link", u.scheme(), u.host_str().unwrap_or(""), u.path())
        }
        _ => source.to_string(),
    }
}

impl Render for BrowserView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bounds = self.bounds.clone();
        let hosts: Vec<Rc<Host>> = self.host.iter().chain(self.overlay.iter()).cloned().collect();
        let surface = canvas(
            move |b, window, _| {
                if bounds.get() != Some(b) {
                    bounds.set(Some(b));
                    for host in &hosts {
                        let s = window.scale_factor();
                        host.set_bounds((b.origin.x.as_f32() * s) as i32, (b.origin.y.as_f32() * s) as i32, (b.size.width.as_f32() * s) as i32, (b.size.height.as_f32() * s) as i32);
                    }
                }
            },
            |_, _, _, _| {},
        )
        .size_full();
        let _ = window;
        let body = match &self.failed {
            Some(error) => div().size_full().p_5().child(crate::ui::kit::warning(error.clone())).into_any_element(),
            None => div().flex_1().size_full().child(surface).into_any_element(),
        };
        let skip = self.login.active && self.login.allow_skip;
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(c(theme::BG))
            .text_color(c(theme::TEXT))
            .child(
                h_flex()
                    .p_3()
                    .gap_2()
                    .child(Button::new("home").label("Home").on_click(cx.listener(|this, _, _, _| this.navigate(HOME))))
                    .child(div().flex_1().text_sm().overflow_hidden().text_ellipsis().whitespace_nowrap().child(self.address.clone()))
                    .child(Button::new("devtools").ghost().label("DevTools").on_click(cx.listener(|this, _, _, _| {
                        if let Some(h) = &this.host {
                            h.open_dev_tools();
                        }
                    })))
                    .when(skip, |d| {
                        d.child(Button::new("skip").label("Skip account →").tooltip("Discard this pending login and continue with the next account. Closing the browser stops the entire queue.").on_click(cx.listener(|this, _, window, _| this.skip_login(window))))
                    })
                    .when(!self.guest, |d| {
                        d.child(Button::new("connect").primary().label("Connect account").on_click(cx.listener(|this, _, window, cx| this.connect(false, window, cx))))
                    }),
            )
            .child(div().flex_1().min_h_0().child(body))
            .child(div().px_4().py_2().text_sm().text_color(c(theme::MUTED)).child(self.status.clone()))
    }
}

fn window_options(title: String, visible: bool, cx: &App) -> WindowOptions {
    let mut options = crate::ui::kit::window_options(&title, 1160., 820., cx);
    options.window_min_size = Some(size(px(800.), px(600.)));
    options.show = visible;
    options.focus = visible;
    options
}

/// Opens (or reuses) the browser for an account; `None` opens a fresh private guest browser.
/// Ports BrowserHub.Open, including restoring the saved session before the first navigation.
pub async fn open(manager: WeakEntity<Manager>, account: Option<Uuid>, url: String, visible: bool, navigate: bool, cx: &mut AsyncApp) -> Result<WeakEntity<BrowserView>> {
    if !target::is_browser_page(&url) {
        return Err(Error::user("Only the Roblox website can be opened in an account browser."));
    }
    let guest = account.is_none();
    let id = account.unwrap_or_else(Uuid::new_v4);
    let existing = manager.read_with(cx, |m, _| m.browsers.entries.get(&id).map(|e| (e.view.clone(), e.window))).ok().flatten();
    let (view, window) = match existing {
        Some(found) => found,
        None => {
            let (label, profile) = manager
                .read_with(cx, |m, _| {
                    let account = m.state.account(id).or(m.enrollment.current.as_ref().filter(|a| a.id == id));
                    (account.map(|a| a.username.clone()).unwrap_or_default(), id.simple().to_string())
                })
                .map_err(|_| Error::Canceled)?;
            let title = if guest { "Roblox · Guest browser".to_string() } else { format!("Roblox · {label} · Account browser") };
            let m2 = manager.clone();
            let opened = cx
                .update(|cx| {
                    let options = window_options(title, visible, cx);
                    gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| BrowserView::new(m2, id, guest, profile, guest, window, cx)))
                })
                .await
                .map_err(|_| Error::user("Windows could not open the account browser."))?;
            let (window, view) = opened;
            let view = view.downgrade();
            manager
                .update(cx, |m, _| {
                    m.browsers.entries.insert(id, Entry { view: view.clone(), window });
                })
                .map_err(|_| Error::Canceled)?;
            // Wait for WebView2 (at most 30 seconds), then restore the saved session before loading pages.
            let started = std::time::Instant::now();
            loop {
                let state = view.read_with(cx, |v, _| (v.ready, v.failed.clone())).map_err(|_| Error::user("The account browser was closed. Open it again."))?;
                match state {
                    (true, _) => break,
                    (_, Some(e)) => {
                        let _ = window.update(cx, |_, w, _| w.remove_window());
                        return Err(Error::User(e));
                    }
                    _ if started.elapsed() > Duration::from_secs(30) => {
                        let _ = window.update(cx, |_, w, _| w.remove_window());
                        return Err(Error::user("Microsoft Edge WebView2 Runtime is required. Install it from Microsoft's WebView2 download page, then reopen this app."));
                    }
                    _ => cx.background_executor().timer(Duration::from_millis(50)).await,
                }
            }
            if !guest {
                let (needs_restore, cookie) = manager
                    .read_with(cx, |m, _| m.state.account(id).map(|a| (a.session_needs_restore, a.session_cookie.clone())).unwrap_or_default())
                    .map_err(|_| Error::Canceled)?;
                let host = view.read_with(cx, |v, _| v.host.clone()).ok().flatten().ok_or(Error::Canceled)?;
                let restored = async {
                    if needs_restore {
                        host.clear_session().await?;
                    }
                    host.restore_session(cookie).await
                }
                .await;
                if let Err(e) = restored {
                    let _ = window.update(cx, |_, w, _| w.remove_window());
                    return Err(e);
                }
                let _ = manager.update(cx, |m, _| {
                    if let Some(a) = m.state.account_mut(id) {
                        a.session_needs_restore = false;
                    }
                });
            }
            (view, window)
        }
    };
    if visible {
        let _ = window.update(cx, |_, w, cx| {
            let _ = view.update(cx, |v, _| {
                v.show_for_user(w);
                if navigate {
                    v.navigate(&url);
                }
            });
        });
    }
    Ok(view)
}

/// Clears an account's local browser session (BrowserHub.Clear).
pub async fn clear(manager: WeakEntity<Manager>, id: Uuid, cx: &mut AsyncApp) -> Result<()> {
    let view = open(manager.clone(), Some(id), HOME.into(), false, false, cx).await?;
    let host = view.read_with(cx, |v, _| v.host.clone()).ok().flatten().ok_or(Error::Canceled)?;
    host.clear_session().await?;
    manager
        .update(cx, |m, cx| {
            m.browsers.close(id, cx);
            if let Some(a) = m.state.account_mut(id) {
                a.session_cookie.clear();
                a.runtime.session_status = "Signed out locally".into();
            }
        })
        .map_err(|_| Error::Canceled)
}

/// Runs one queued sign-in in the account's browser and waits for its outcome.
pub async fn login(manager: WeakEntity<Manager>, id: Uuid, credential: Option<LoginCredential>, progress: String, allow_skip: bool, cx: &mut AsyncApp) -> Result<LoginOutcome> {
    let view = open(manager.clone(), Some(id), LOGIN.into(), true, false, cx).await?;
    let window = manager.read_with(cx, |m, _| m.browsers.entries.get(&id).map(|e| e.window)).ok().flatten().ok_or(Error::Canceled)?;
    let (tx, rx) = oneshot::channel();
    window
        .update(cx, |_, w, cx| {
            let _ = view.update(cx, |v, cx| v.begin_login(credential, progress, allow_skip, tx, w, cx));
        })
        .map_err(|_| Error::Canceled)?;
    Ok(rx.await.unwrap_or(LoginOutcome::Stopped))
}

/// Brings the active sign-in browser to the front (ResumeLogin).
pub fn show(manager: &Manager, id: Uuid, cx: &mut App) {
    if let Some(entry) = manager.browsers.entries.get(&id) {
        let view = entry.view.clone();
        let _ = entry.window.update(cx, |_, w, cx| {
            let _ = view.update(cx, |v, _| v.show_for_user(w));
        });
    }
}
