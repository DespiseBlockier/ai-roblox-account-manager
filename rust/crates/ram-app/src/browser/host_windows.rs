//! WebView2 hosted as a child of a GPUI window (Windows). Mirrors AccountBrowser.Initialize:
//! per-account profiles in one shared environment, Roblox-only navigation, no downloads,
//! permissions or certificate overrides, and `roblox-player:` handoff only from Roblox pages.

use std::cell::RefCell;
use std::path::Path;

use futures::channel::{mpsc, oneshot};
use ram_core::{target, Error, Result};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::core::{Interface, BOOL, HSTRING, PWSTR};
use windows::Win32::Foundation::{HWND, RECT};

use super::HostEvent;

thread_local! {
    static ENVIRONMENT: RefCell<Option<ICoreWebView2Environment>> = const { RefCell::new(None) };
}

fn take(p: PWSTR) -> String {
    if p.is_null() { String::new() } else { webview2_com::take_pwstr(p) }
}

fn com(_: windows::core::Error) -> Error {
    Error::user("The account browser stopped responding. Close it and open it again.")
}

const RUNTIME_MISSING: &str = "Microsoft Edge WebView2 Runtime is required. Install it from Microsoft's WebView2 download page, then reopen this app.";

async fn environment(user_data: &Path) -> Result<ICoreWebView2Environment> {
    if let Some(env) = ENVIRONMENT.with(|e| e.borrow().clone()) {
        return Ok(env);
    }
    std::fs::create_dir_all(user_data)?;
    let (tx, rx) = oneshot::channel();
    let options = CoreWebView2EnvironmentOptions::default();
    unsafe {
        options.set_are_browser_extensions_enabled(false);
        options.set_allow_single_sign_on_using_os_primary_account(false);
    }
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let folder = HSTRING::from(user_data.as_os_str());
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |hr, env| {
        let _ = tx.send(hr.and_then(|_| env.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER))));
        Ok(())
    }));
    unsafe { CreateCoreWebView2EnvironmentWithOptions(&HSTRING::new(), &folder, &options, &handler) }.map_err(|_| Error::user(RUNTIME_MISSING))?;
    let env = rx.await.map_err(|_| Error::user(RUNTIME_MISSING))?.map_err(|_| Error::user(RUNTIME_MISSING))?;
    ENVIRONMENT.with(|e| *e.borrow_mut() = Some(env.clone()));
    Ok(env)
}

pub struct Host {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

impl Drop for Host {
    fn drop(&mut self) {
        unsafe {
            let _ = self.controller.Close();
        }
    }
}

fn source_of(webview: &ICoreWebView2) -> String {
    let mut p = PWSTR::null();
    unsafe { webview.Source(&mut p) }.map(|_| take(p)).unwrap_or_default()
}

impl Host {
    pub async fn create(parent: isize, user_data: &Path, profile: &str, private: bool, events: mpsc::UnboundedSender<HostEvent>) -> Result<Host> {
        let env = environment(user_data).await?;
        let env10: ICoreWebView2Environment10 = env.cast().map_err(|_| Error::user(RUNTIME_MISSING))?;
        let options = unsafe { env10.CreateCoreWebView2ControllerOptions() }.map_err(com)?;
        unsafe {
            options.SetProfileName(&HSTRING::from(profile)).map_err(com)?;
            options.SetIsInPrivateModeEnabled(private).map_err(com)?;
        }
        let (tx, rx) = oneshot::channel();
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |hr, controller| {
            let _ = tx.send(hr.and_then(|_| controller.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER))));
            Ok(())
        }));
        unsafe { env10.CreateCoreWebView2ControllerWithOptions(HWND(parent as _), &options, &handler) }.map_err(com)?;
        let controller = rx.await.map_err(|_| Error::Canceled)?.map_err(com)?;
        let webview = unsafe { controller.CoreWebView2() }.map_err(com)?;
        let host = Host { controller, webview };
        host.configure(events)?;
        Ok(host)
    }

    fn configure(&self, events: mpsc::UnboundedSender<HostEvent>) -> Result<()> {
        let w = &self.webview;
        unsafe {
            let settings = w.Settings().map_err(com)?;
            settings.SetAreHostObjectsAllowed(false).map_err(com)?;
            settings.SetIsWebMessageEnabled(false).map_err(com)?;
            settings.SetAreDevToolsEnabled(true).map_err(com)?;
            settings.SetAreDefaultContextMenusEnabled(false).map_err(com)?;
            settings.SetIsStatusBarEnabled(true).map_err(com)?;
            if let Ok(w13) = w.cast::<ICoreWebView2_13>() {
                if let Ok(profile) = w13.Profile().and_then(|p| p.cast::<ICoreWebView2Profile6>()) {
                    let _ = profile.SetIsPasswordAutosaveEnabled(false);
                    let _ = profile.SetIsGeneralAutofillEnabled(false);
                }
            }
            let mut token = 0i64;
            w.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(com)?;
            if let Ok(w4) = w.cast::<ICoreWebView2_4>() {
                w4.add_DownloadStarting(
                    &DownloadStartingEventHandler::create(Box::new(|_, args| {
                        if let Some(args) = args {
                            args.SetCancel(true)?;
                        }
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(com)?;
            }
            if let Ok(w14) = w.cast::<ICoreWebView2_14>() {
                w14.add_ServerCertificateErrorDetected(
                    &ServerCertificateErrorDetectedEventHandler::create(Box::new(|_, args| {
                        if let Some(args) = args {
                            args.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL)?;
                        }
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(com)?;
            }
            let (tx, view) = (events.clone(), w.clone());
            w.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut p = PWSTR::null();
                    args.Uri(&mut p)?;
                    let uri = take(p);
                    // The external-scheme event validates the origin and performs the only allowed handoff.
                    if uri.to_ascii_lowercase().starts_with("roblox-player:") && target::is_browser_page(&source_of(&view)) {
                        return Ok(());
                    }
                    if !target::is_browser_page(&uri) && uri != "about:blank" {
                        args.SetCancel(true)?;
                        let _ = tx.unbounded_send(HostEvent::Status("This browser only opens Roblox pages. External navigation was blocked.".into()));
                    } else {
                        let mut id = 0u64;
                        args.NavigationId(&mut id)?;
                        let _ = tx.unbounded_send(HostEvent::NavigationStarting(id));
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(com)?;
            let (tx, view) = (events.clone(), w.clone());
            w.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    args.SetHandled(true)?;
                    let mut p = PWSTR::null();
                    args.Uri(&mut p)?;
                    let uri = take(p);
                    if target::is_browser_page(&uri) {
                        view.Navigate(&HSTRING::from(uri))?;
                    } else {
                        let _ = tx.unbounded_send(HostEvent::Status("An external popup was blocked.".into()));
                    }
                    Ok(())
                })),
                &mut token,
            )
            .map_err(com)?;
            if let Ok(w18) = w.cast::<ICoreWebView2_18>() {
                let (tx, view) = (events.clone(), w.clone());
                w18.add_LaunchingExternalUriScheme(
                    &LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else { return Ok(()) };
                        args.SetCancel(true)?;
                        let (mut u, mut o) = (PWSTR::null(), PWSTR::null());
                        args.Uri(&mut u)?;
                        args.InitiatingOrigin(&mut o)?;
                        let (uri, origin) = (take(u), take(o));
                        if target::can_launch_from_browser(&uri, &origin, &source_of(&view)) {
                            let _ = tx.unbounded_send(HostEvent::Launch(uri));
                        }
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(com)?;
            }
            let (tx, view) = (events.clone(), w.clone());
            w.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |_, _| {
                    let _ = tx.unbounded_send(HostEvent::Source(source_of(&view)));
                    Ok(())
                })),
                &mut token,
            )
            .map_err(com)?;
            let tx = events.clone();
            w.add_WindowCloseRequested(
                &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                    let _ = tx.unbounded_send(HostEvent::CloseRequested);
                    Ok(())
                })),
                &mut token,
            )
            .map_err(com)?;
            let tx = events;
            w.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut ok = BOOL(0);
                    let mut id = 0u64;
                    args.IsSuccess(&mut ok)?;
                    args.NavigationId(&mut id)?;
                    let _ = tx.unbounded_send(HostEvent::NavigationCompleted { success: ok.as_bool(), id });
                    Ok(())
                })),
                &mut token,
            )
            .map_err(com)?;
        }
        Ok(())
    }

    pub fn set_bounds(&self, x: i32, y: i32, width: i32, height: i32) {
        unsafe {
            let _ = self.controller.SetBounds(RECT { left: x, top: y, right: x + width.max(0), bottom: y + height.max(0) });
        }
    }

    pub fn set_visible(&self, visible: bool) {
        unsafe {
            let _ = self.controller.SetIsVisible(visible);
        }
    }

    pub fn focus(&self) {
        unsafe {
            let _ = self.controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }

    pub fn navigate(&self, url: &str) {
        if target::is_browser_page(url) {
            unsafe {
                let _ = self.webview.Navigate(&HSTRING::from(url));
            }
        }
    }

    pub fn source(&self) -> String {
        source_of(&self.webview)
    }

    pub fn open_dev_tools(&self) {
        unsafe {
            let _ = self.webview.OpenDevToolsWindow();
        }
    }

    pub fn execute(&self, script: &str) -> impl std::future::Future<Output = Result<String>> + use<> {
        let (tx, rx) = oneshot::channel();
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |hr, json| {
            let _ = tx.send(hr.map(|_| json));
            Ok(())
        }));
        let started = unsafe { self.webview.ExecuteScript(&HSTRING::from(script), &handler) };
        async move {
            started.map_err(com)?;
            rx.await.map_err(|_| Error::Canceled)?.map_err(com)
        }
    }

    /// Runs `script` in every new top-level document (AddScriptToExecuteOnDocumentCreated).
    pub fn add_script(&self, script: &str) -> impl std::future::Future<Output = Result<String>> + use<> {
        let (tx, rx) = oneshot::channel();
        let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |hr, id| {
            let _ = tx.send(hr.map(|_| id));
            Ok(())
        }));
        let started = unsafe { self.webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(script), &handler) };
        async move {
            started.map_err(com)?;
            rx.await.map_err(|_| Error::Canceled)?.map_err(com)
        }
    }

    pub fn remove_script(&self, id: &str) {
        unsafe {
            let _ = self.webview.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(id));
        }
    }

    fn cookies(&self) -> Result<ICoreWebView2CookieManager> {
        unsafe { self.webview.cast::<ICoreWebView2_2>().and_then(|w| w.CookieManager()) }.map_err(com)
    }

    /// The secure `.ROBLOSECURITY` cookie for roblox.com (AccountBrowser.ReadSession).
    pub fn read_session(&self) -> impl std::future::Future<Output = Result<String>> + use<> {
        let (tx, rx) = oneshot::channel();
        let started = self.cookies().and_then(|m| {
            let handler = GetCookiesCompletedHandler::create(Box::new(move |hr, list| {
                let mut found = String::new();
                if let (Ok(()), Some(list)) = (hr, list) {
                    let mut count = 0u32;
                    unsafe {
                        let _ = list.Count(&mut count);
                        for i in 0..count {
                            let Ok(c) = list.GetValueAtIndex(i) else { continue };
                            let (mut n, mut v, mut d) = (PWSTR::null(), PWSTR::null(), PWSTR::null());
                            let mut secure = BOOL(0);
                            let _ = c.Name(&mut n);
                            let _ = c.Value(&mut v);
                            let _ = c.Domain(&mut d);
                            let _ = c.IsSecure(&mut secure);
                            let (name, value, domain) = (take(n), take(v), take(d));
                            if name == ".ROBLOSECURITY" && secure.as_bool() && matches!(domain.as_str(), ".roblox.com" | "roblox.com" | "www.roblox.com") && !value.is_empty() {
                                found = value;
                            }
                        }
                    }
                }
                let _ = tx.send(found);
                Ok(())
            }));
            unsafe { m.GetCookies(&HSTRING::from("https://www.roblox.com/"), &handler) }.map_err(com)
        });
        async move {
            started?;
            let cookie = rx.await.map_err(|_| Error::Canceled)?;
            if cookie.is_empty() { Err(Error::MissingSession) } else { Ok(cookie) }
        }
    }

    /// Adds the saved session when the profile has none (AccountBrowser.RestoreSession).
    pub async fn restore_session(&self, cookie: String) -> Result<()> {
        if cookie.is_empty() {
            return Ok(());
        }
        if self.read_session().await.is_ok() {
            return Ok(());
        }
        let manager = self.cookies()?;
        unsafe {
            let restored = manager
                .CreateCookie(&HSTRING::from(".ROBLOSECURITY"), &HSTRING::from(cookie), &HSTRING::from(".roblox.com"), &HSTRING::from("/"))
                .map_err(com)?;
            restored.SetIsSecure(true).map_err(com)?;
            restored.SetIsHttpOnly(true).map_err(com)?;
            manager.AddOrUpdateCookie(&restored).map_err(com)?;
        }
        Ok(())
    }

    /// Clears all profile browsing data and cookies (AccountBrowser.ClearSession).
    pub async fn clear_session(&self) -> Result<()> {
        let profile = unsafe { self.webview.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile2>()) }.map_err(com)?;
        let (tx, rx) = oneshot::channel();
        let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |hr| {
            let _ = tx.send(hr);
            Ok(())
        }));
        unsafe { profile.ClearBrowsingData(COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_PROFILE, &handler) }.map_err(com)?;
        rx.await.map_err(|_| Error::Canceled)?.map_err(com)?;
        unsafe { self.cookies()?.DeleteAllCookies() }.map_err(com)?;
        Ok(())
    }
}
