//! The main account manager window. Ports MainWindow.xaml(.cs), MainWindow.Selection.cs and
//! MainWindow.Updates.cs.

use std::collections::HashMap;
use std::time::Duration;

use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{h_flex, v_flex, IndexPath};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use gpui_component::Disableable as _;
use ram_core::login::{LoginCredential, LoginOutcome};
use ram_core::models::{Account, GameBookmark};
use ram_core::{bulk_edit, target, Error, Result};
use uuid::Uuid;

use crate::manager::{self, Manager};
use crate::theme::{self, c};
use crate::ui::{dialogs, kit, windows};
use crate::{browser, player, rt};

const ALL_GROUPS: &str = "All groups";

/// Opens the main window; `replaces` (the unlock window) closes once it exists, so the app never
/// has zero windows in between.
pub fn open(vault: ram_core::vault::Vault, state: ram_core::models::AppState, replaces: Option<AnyWindowHandle>, cx: &mut App) {
    let manager = cx.new(|_| Manager::new(vault, state));
    let options = kit::window_options("Roblox Account Manager", 1280., 800., cx);
    let mut options = options;
    options.window_min_size = Some(size(px(1040.), px(640.)));
    let task = gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| MainView::new(manager, window, cx)));
    cx.spawn(async move |cx| {
        let opened = task.await.is_ok();
        let _ = cx.update(|cx| {
            if let Some(previous) = replaces {
                let _ = previous.update(cx, |_, w, _| w.remove_window());
            }
            if !opened {
                cx.quit();
            }
        });
    })
    .detach();
}

pub struct MainView {
    pub manager: Entity<Manager>,
    search: Entity<InputState>,
    group: Entity<SelectState<Vec<String>>>,
    group_items: Vec<String>,
    group_filter: String,
    favorites_only: bool,
    place: Entity<InputState>,
    job: Entity<InputState>,
    notes: Entity<TextareaState>,
    note_drafts: HashMap<Uuid, String>,
    note_account: Option<Uuid>,
    loading_note: bool,
    selected: Vec<Uuid>,
    anchor: Option<Uuid>,
    tab: usize,
    quick_tab: usize,
    quick_selected: Option<usize>,
    add_menu: bool,
    login_account: Option<Uuid>,
    multi_instance: bool,
    _subs: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

impl MainView {
    fn new(manager: Entity<Manager>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search username, alias, group, or notes"));
        let group = cx.new(|cx| SelectState::new(vec![ALL_GROUPS.to_string()], Some(IndexPath::default()), window, cx));
        let place = cx.new(|cx| InputState::new(window, cx).placeholder("Place ID or Roblox game / server link"));
        let job = cx.new(|cx| InputState::new(window, cx).placeholder("Server Job ID · optional"));
        let notes = cx.new(|cx| TextareaState::new(window, cx).placeholder("Select an account to read its full note."));
        let subs = vec![
            cx.subscribe_in(&search, window, |this, _, e, _, cx| {
                if let InputEvent::Change = e {
                    this.prune_selection(cx);
                    cx.notify();
                }
            }),
            cx.subscribe_in(&group, window, |this, _, e: &SelectEvent<Vec<String>>, _, cx| {
                let SelectEvent::Confirm(value) = e;
                this.group_filter = value.clone().unwrap_or_else(|| ALL_GROUPS.into());
                this.prune_selection(cx);
                cx.notify();
            }),
            cx.subscribe_in(&notes, window, |this, input, e, _, cx| {
                if let InputEvent::Change = e {
                    if this.loading_note {
                        return;
                    }
                    let Some(id) = this.note_account else { return };
                    let text = input.read(cx).value().to_string();
                    let saved = this.manager.read(cx).state.account(id).map(|a| a.notes.clone()).unwrap_or_default();
                    if text == saved {
                        this.note_drafts.remove(&id);
                    } else {
                        this.note_drafts.insert(id, text);
                    }
                    cx.notify();
                }
            }),
            cx.observe_in(&manager, window, |this, _, window, cx| this.sync_groups(window, cx)),
        ];
        let mut view = Self {
            manager,
            search,
            group,
            group_items: vec![ALL_GROUPS.into()],
            group_filter: ALL_GROUPS.into(),
            favorites_only: false,
            place,
            job,
            notes,
            note_drafts: HashMap::new(),
            note_account: None,
            loading_note: false,
            selected: Vec::new(),
            anchor: None,
            tab: 0,
            quick_tab: 0,
            quick_selected: None,
            add_menu: false,
            login_account: None,
            multi_instance: false,
            _subs: subs,
            _tasks: Vec::new(),
        };
        view.sync_groups(window, cx);
        view.start_timers(window, cx);
        let me = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = me.update(cx, |v, cx| {
                let _ = v.save_pending_notes(cx);
                v.manager.update(cx, |m, cx| m.shutdown(cx));
            });
            cx.quit();
            true
        });
        view
    }

    // ---- shared helpers -------------------------------------------------------------------

    fn status(&self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        let message = message.into();
        self.manager.update(cx, |m, cx| m.set_status(message, cx));
    }

    fn sync_groups(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut items = vec![ALL_GROUPS.to_string()];
        items.extend(self.manager.read(cx).state.groups());
        if items != self.group_items {
            if !items.contains(&self.group_filter) {
                self.group_filter = ALL_GROUPS.into();
            }
            let index = items.iter().position(|g| *g == self.group_filter).unwrap_or(0);
            self.group_items = items.clone();
            self.group.update(cx, |s, cx| {
                s.set_items(items, window, cx);
                s.set_selected_index(Some(IndexPath::default().row(index)), window, cx);
            });
        }
        self.prune_selection(cx);
    }

    fn visible(&self, cx: &App) -> Vec<Uuid> {
        let m = self.manager.read(cx);
        let search = self.search.read(cx).value().trim().to_lowercase();
        m.state
            .accounts
            .iter()
            .filter(|a| self.group_filter == ALL_GROUPS || a.group == self.group_filter)
            .filter(|a| !self.favorites_only || a.favorite)
            .filter(|a| search.is_empty() || format!("{} {} {} {} {}", a.username, a.display_name, a.alias, a.group, a.notes).to_lowercase().contains(&search))
            .map(|a| a.id)
            .collect()
    }

    fn prune_selection(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible(cx);
        self.selected.retain(|id| visible.contains(id));
    }

    fn selected_one(&self) -> Result<Uuid> {
        self.selected.first().copied().ok_or_else(|| Error::user("Select an account first."))
    }

    fn selected_many(&self) -> Result<Vec<Uuid>> {
        if self.selected.is_empty() {
            return Err(Error::user("Select at least one account first."));
        }
        Ok(self.selected.clone())
    }

    fn save_pending_notes(&mut self, cx: &mut Context<Self>) -> Result<()> {
        if self.note_drafts.is_empty() {
            return Ok(());
        }
        let drafts: Vec<(Uuid, String)> = self.note_drafts.iter().map(|(k, v)| (*k, v.clone())).collect();
        self.manager.update(cx, |m, cx| {
            let Manager { vault, state, .. } = m;
            let r = bulk_edit::apply_notes(state, &drafts, |s| vault.save(s));
            cx.notify();
            r
        })?;
        self.note_drafts.clear();
        Ok(())
    }

    /// Runs one user action: blocks re-entry, saves note drafts first and reports failures
    /// (MainWindow.Run).
    fn run<F>(&mut self, show_errors: bool, window: &mut Window, cx: &mut Context<Self>, work: F)
    where
        F: AsyncFnOnce(WeakEntity<Self>, &mut AsyncWindowContext) -> Result<()> + 'static,
    {
        let (busy, code) = { let m = self.manager.read(cx); (m.busy, m.code_running) };
        if busy {
            return;
        }
        if code {
            self.status("Stop the browser-code queue before changing accounts or launching another action.", cx);
            return;
        }
        if let Err(e) = self.save_pending_notes(cx) {
            self.status(e.friendly(), cx);
            return;
        }
        self.manager.update(cx, |m, _| m.busy = true);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = work(this.clone(), cx).await;
            let _ = this.update(cx, |v, cx| {
                v.manager.update(cx, |m, cx| {
                    m.busy = false;
                    if let Err(e) = &result {
                        m.set_status(e.friendly(), cx);
                    }
                    cx.notify();
                });
                if let (Err(e), true) = (&result, show_errors) {
                    if !matches!(e, Error::Canceled) {
                        dialogs::message("Account Manager", e.friendly(), cx);
                    }
                }
                cx.notify();
            });
        });
        self._tasks.push(task);
        self._tasks.retain(|t| !t.is_ready());
    }

    fn mgr(this: &WeakEntity<Self>, cx: &mut AsyncApp) -> Result<WeakEntity<Manager>> {
        this.read_with(cx, |v, _| v.manager.downgrade()).map_err(|_| Error::Canceled)
    }

    fn save_refresh(&mut self, message: &str, cx: &mut Context<Self>) -> Result<()> {
        let message = message.to_string();
        self.manager.update(cx, |m, cx| {
            m.save()?;
            m.set_status(message, cx);
            Ok(())
        })
    }

    // ---- timers ----------------------------------------------------------------------------

    fn start_timers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Session checks at startup and every five minutes.
        let sessions = cx.spawn_in(window, async move |this, cx| loop {
            let Ok(ids) = this.read_with(cx, |v, cx| v.manager.read(cx).state.accounts.iter().map(|a| a.id).collect::<Vec<_>>()) else { break };
            let Ok(m) = Self::mgr(&this, cx) else { break };
            check_sessions(m, ids, false, cx).await;
            cx.background_executor().timer(Duration::from_secs(300)).await;
        });
        // Update checks: once at startup, then the 30-second automatic-update tick.
        let updates = cx.spawn_in(window, async move |this, cx| {
            let failed_before = crate::platform::app_root().join(".updates").join("last-error.txt").exists();
            if failed_before {
                let _ = this.update(cx, |v, cx| {
                    v.manager.update(cx, |m, cx| {
                        m.update.paused = true;
                        m.update.status = "Last update failed. Automatic updates paused; use Check for updates. Data was preserved.".into();
                        cx.notify();
                    })
                });
            } else if let Ok(m) = Self::mgr(&this, cx) {
                check_updates(this.clone(), m, true, cx).await;
            }
            loop {
                cx.background_executor().timer(Duration::from_secs(30)).await;
                let Ok(m) = Self::mgr(&this, cx) else { break };
                let due = m
                    .read_with(cx, |m, _| {
                        let idle = !m.closing && m.state.settings.automatic_updates && !m.update.paused && !m.update.checking;
                        (idle, m.update.last_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(1800)))
                    })
                    .unwrap_or((false, false));
                match due {
                    (true, true) => check_updates(this.clone(), m, true, cx).await,
                    (true, false) => try_automatic_update(this.clone(), m, cx).await,
                    _ => {}
                }
            }
        });
        // Moderation timing labels refresh every minute.
        let clock = cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(60)).await;
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        });
        self._tasks.extend([sessions, updates, clock]);
    }

    // ---- account actions -------------------------------------------------------------------

    fn click_row(&mut self, id: Uuid, modifiers: Modifiers, window: &mut Window, cx: &mut Context<Self>) {
        if modifiers.control || modifiers.platform {
            if let Some(i) = self.selected.iter().position(|x| *x == id) {
                self.selected.remove(i);
            } else {
                self.selected.push(id);
            }
            self.anchor = Some(id);
        } else if modifiers.shift {
            let visible = self.visible(cx);
            let a = self.anchor.and_then(|a| visible.iter().position(|x| *x == a)).unwrap_or(0);
            let b = visible.iter().position(|x| *x == id).unwrap_or(0);
            self.selected = visible[a.min(b)..=a.max(b)].to_vec();
        } else {
            self.selected = vec![id];
            self.anchor = Some(id);
        }
        if self.selected.len() == 1 {
            let saved = self.manager.read(cx).state.account(id).filter(|a| !a.saved_target.is_empty()).map(|a| (a.saved_target.clone(), a.saved_job.clone()));
            if let Some((t, j)) = saved {
                self.place.update(cx, |s, cx| s.set_value(t, window, cx));
                self.job.update(cx, |s, cx| s.set_value(j, window, cx));
            }
        }
        self.load_note(window, cx);
        cx.notify();
    }

    fn load_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.note_account = if self.selected.len() == 1 { self.selected.first().copied() } else { None };
        let text = self
            .note_account
            .map(|id| self.note_drafts.get(&id).cloned().unwrap_or_else(|| self.manager.read(cx).state.account(id).map(|a| a.notes.clone()).unwrap_or_default()))
            .unwrap_or_default();
        self.loading_note = true;
        self.notes.update(cx, |s, cx| s.set_value(text, window, cx));
        self.loading_note = false;
    }

    fn clear_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selected.clear();
        self.load_note(window, cx);
        cx.notify();
    }

    fn open_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let account = self.selected.first().copied();
        self.run(true, window, cx, async move |this, cx| {
            let m = Self::mgr(&this, cx)?;
            browser::open(m.clone(), account, browser::HOME.into(), true, true, cx).await?;
            let _ = m.update(cx, |m, cx| m.set_status("Browser opened.", cx));
            Ok(())
        });
    }

    fn sign_in_saved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.manager.read(cx).busy {
            return;
        }
        let credential = self.selected_one().and_then(|id| {
            let m = self.manager.read(cx);
            let a = m.state.account(id).ok_or_else(|| Error::user("Select an account first."))?;
            Ok(make_credential(&a.username, &a.saved_password, None, None, ""))
        });
        match credential {
            Ok(c) => self.start_addition(vec![Some(c)], false, window, cx),
            Err(e) => self.status(e.friendly(), cx),
        }
    }

    fn resume_login(&self, cx: &mut Context<Self>) {
        if let Some(id) = self.login_account {
            let m = self.manager.clone();
            m.update(cx, |m, cx| browser::show(m, id, cx));
        }
    }

    fn add_clicked(&mut self, cx: &mut Context<Self>) {
        let m = self.manager.read(cx);
        if m.code_running {
            self.status("Stop the browser-code queue before adding accounts.", cx);
            return;
        }
        if m.login_running {
            self.resume_login(cx);
            return;
        }
        self.add_menu = !self.add_menu;
        cx.notify();
    }

    fn bulk_sign_in(&mut self, cx: &mut Context<Self>) {
        self.add_menu = false;
        if self.manager.read(cx).login_running {
            self.resume_login(cx);
            return;
        }
        let this = cx.entity().downgrade();
        windows::bulk_sign_in(cx, move |credentials, window, cx| {
            let _ = this.update(cx, |v, cx| v.start_addition(credentials.into_iter().map(Some).collect(), true, window, cx));
        });
        cx.notify();
    }

    /// Starts the sign-in queue (StartAddition / ProcessAddition).
    fn start_addition(&mut self, entries: Vec<Option<LoginCredential>>, allow_skip: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.add_menu = false;
        let (code, running, closing) = { let m = self.manager.read(cx); (m.code_running, m.login_running, m.closing) };
        if code {
            self.status("Stop the browser-code queue before signing in.", cx);
            return;
        }
        if running || closing {
            self.resume_login(cx);
            return;
        }
        if let Err(e) = self.save_pending_notes(cx) {
            self.status(e.friendly(), cx);
            return;
        }
        self.manager.update(cx, |m, _| m.login_running = true);
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(m) = Self::mgr(&this, cx) else { return };
            let result = process_addition(this.clone(), m.clone(), entries, allow_skip, cx).await;
            let _ = m.update(cx, |m, cx| {
                m.login_running = false;
                if let Err(e) = &result {
                    if !m.closing {
                        m.set_status(e.friendly(), cx);
                    }
                }
                cx.notify();
            });
            let _ = this.update(cx, |v, cx| {
                v.login_account = None;
                cx.notify();
            });
            if let Err(e) = result {
                let _ = cx.update(|_, cx| dialogs::message("Sign-in queue", e.friendly(), cx));
            }
        });
        self._tasks.push(task);
    }

    fn check_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids = self.selected_many();
        self.run(true, window, cx, async move |this, cx| {
            let m = Self::mgr(&this, cx)?;
            check_sessions(m, ids?, true, cx).await;
            Ok(())
        });
    }

    fn join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids = self.selected_many();
        let raw = self.place.read(cx).value().trim().to_string();
        let job = self.job.read(cx).value().to_string();
        self.run(true, window, cx, async move |this, cx| {
            let ids = ids?;
            let target = target::GameTarget::parse(&raw)?;
            let job = target::validate_job(&job)?;
            if target.private_url.is_some() && !job.is_empty() {
                return Err(Error::user("Clear the Job ID when using a private server link."));
            }
            let m = Self::mgr(&this, cx)?;
            for (i, id) in ids.iter().enumerate() {
                let name = m.read_with(cx, |m, _| m.state.account(*id).map(|a| a.username.clone())).ok().flatten().unwrap_or_default();
                let _ = m.update(cx, |m, cx| m.set_status(format!("Verifying @{name}…"), cx));
                let cookie = manager::verified_cookie(m.clone(), *id, cx).await?;
                if let Some(url) = &target.private_url {
                    browser::open(m.clone(), Some(*id), url.clone(), true, true, cx).await?;
                    let _ = m.update(cx, |m, cx| m.set_status(format!("Private server opened for @{name}. Click Play on Roblox to join."), cx));
                } else {
                    let api = m.read_with(cx, |m, _| m.api.clone()).map_err(|_| Error::Canceled)?;
                    let ticket = rt::run(async move { api.ticket(&cookie).await }).await?;
                    let uri = target::build_launch_uri(target.place_id.unwrap(), &job, &ticket)?;
                    m.update(cx, |m, cx| {
                        m.launch_player(&uri)?;
                        if let Some(a) = m.state.account_mut(*id) {
                            a.last_used = Some(chrono::Utc::now());
                        }
                        m.set_status(format!("Launch request sent for @{name}."), cx);
                        Ok::<_, Error>(())
                    })
                    .map_err(|_| Error::Canceled)??;
                }
                let place_name = target.place_id.map(|p| format!("Place {p}")).unwrap_or_else(|| "Private server".into());
                m.update(cx, |m, _| {
                    m.state.recent.retain(|g| !(g.target == raw && g.job == job));
                    m.state.recent.insert(0, GameBookmark { name: place_name, target: raw.clone(), job: job.clone() });
                    m.state.recent.truncate(30);
                    m.save()
                })
                .map_err(|_| Error::Canceled)??;
                if ids.len() > 1 && i + 1 < ids.len() {
                    cx.background_executor().timer(Duration::from_millis(1700)).await;
                }
            }
            Ok(())
        });
    }

    fn check_game_access(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids = self.selected_many();
        let raw = self.place.read(cx).value().to_string();
        self.run(true, window, cx, async move |this, cx| {
            let ids = ids?;
            let place = target::GameTarget::parse(&raw)?.place_id.ok_or_else(|| Error::user("Enter a Roblox game link or place ID to check experience access."))?;
            let m = Self::mgr(&this, cx)?;
            if ids.len() == 1 {
                let id = ids[0];
                let name = m.read_with(cx, |m, _| m.state.account(id).map(|a| a.username.clone())).ok().flatten().unwrap_or_default();
                let _ = m.update(cx, |m, cx| m.set_status(format!("Checking game access for @{name}…"), cx));
                let result = manager::check_game_access(m.clone(), id, place, cx).await?;
                let _ = m.update(cx, |m, cx| {
                    let _ = m.save();
                    m.set_status(format!("@{name} · {result}"), cx);
                });
                return Ok(());
            }
            if m.read_with(cx, |m, _| m.checking_sessions).unwrap_or(false) {
                return Err(Error::user("Wait for the current account status check to finish, then check game access."));
            }
            cx.update(|_, cx| windows::game_access(m, place, ids, cx)).map_err(|_| Error::Canceled)?;
            Ok(())
        });
    }

    fn install_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.manager.read(cx).live_install {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        self.run(true, window, cx, async move |this, cx| {
            let m = Self::mgr(&this, cx)?;
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let folder = m
                .update(cx, |m, cx| {
                    m.live_install = Some(cancel.clone());
                    m.set_status("Checking the current Roblox LIVE player…", cx);
                    m.player.begin_install()
                })
                .map_err(|_| Error::Canceled)??;
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<String>();
            let progress_m = m.clone();
            let progress = cx.spawn(async move |cx| {
                use futures::StreamExt;
                while let Some(message) = rx.next().await {
                    let _ = progress_m.update(cx, |m, cx| {
                        if m.live_install.is_some() {
                            m.set_status(message, cx)
                        }
                    });
                }
            });
            let f2 = folder.clone();
            let result = rt::run(player::download_live(f2, move |s| { let _ = tx.unbounded_send(s); }, cancel)).await;
            drop(progress);
            m.update(cx, |m, cx| {
                m.live_install = None;
                m.player.finish_install(folder, &result);
                match &result {
                    Ok(version) => m.set_status(format!("Roblox LIVE ({version}) is ready for server joins."), cx),
                    Err(Error::Canceled) => m.set_status("Roblox LIVE install canceled.", cx),
                    Err(_) => {}
                }
            })
            .map_err(|_| Error::Canceled)?;
            match result {
                Err(Error::Canceled) => Ok(()),
                r => r.map(|_| ()),
            }
        });
    }

    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids = match self.selected_many() {
            Ok(ids) => ids,
            Err(e) => return self.status(e.friendly(), cx),
        };
        if let Err(e) = self.save_pending_notes(cx) {
            return self.status(e.friendly(), cx);
        }
        if ids.len() > 1 {
            return self.bulk_edit(window, cx);
        }
        let id = ids[0];
        let Some(a) = self.manager.read(cx).state.account(id).cloned() else { return };
        if self.manager.read(cx).enrollment.current.as_ref().is_some_and(|c| c.id == id) {
            return self.status("Finish or close the active sign-in before editing that account.", cx);
        }
        let m = self.manager.downgrade();
        let me = cx.entity().downgrade();
        dialogs::form(
            "Edit account",
            &format!("Add a label, group, and notes for @{}", a.username),
            vec![("Alias", a.alias.clone(), 80), ("Group", a.group.clone(), 80), ("Notes", a.notes.clone(), 4000)],
            move |values, window, cx| {
                let alias = values[0].trim().to_string();
                let group = if values[1].trim().is_empty() { "Default".to_string() } else { values[1].trim().to_string() };
                if alias.chars().count() > 80 || group.chars().count() > 80 || values[2].chars().count() > 4000 {
                    return Err(Error::user("Alias and group must be at most 80 characters; notes at most 4000."));
                }
                let notes = values[2].clone();
                m.update(cx, |m, cx| {
                    let previous = m.state.account(id).cloned();
                    if let Some(a) = m.state.account_mut(id) {
                        a.alias = alias;
                        a.group = group;
                        a.notes = notes;
                    }
                    if let Err(e) = m.save() {
                        if let (Some(p), Some(a)) = (previous, m.state.account_mut(id)) {
                            *a = p;
                        }
                        return Err(e);
                    }
                    m.set_status("Account details saved.", cx);
                    Ok(())
                })
                .map_err(|_| Error::Canceled)??;
                let _ = me.update(cx, |v, cx| {
                    v.note_drafts.remove(&id);
                    let _ = window;
                    cx.notify();
                });
                Ok(())
            },
            cx,
        );
    }

    fn bulk_edit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let ids = match self.selected_many() {
            Ok(ids) => ids,
            Err(e) => return self.status(e.friendly(), cx),
        };
        if self.manager.read(cx).enrollment.current.as_ref().is_some_and(|c| ids.contains(&c.id)) {
            return self.status("Finish or close the active sign-in before editing that account.", cx);
        }
        if let Err(e) = self.save_pending_notes(cx) {
            return self.status(e.friendly(), cx);
        }
        windows::bulk_edit(self.manager.downgrade(), ids, cx);
    }

    fn saved_password(&mut self, cx: &mut Context<Self>) {
        let Ok(id) = self.selected_one() else { return self.status("Select an account first.", cx) };
        let Some(a) = self.manager.read(cx).state.account(id).cloned() else { return };
        windows::saved_password(self.manager.downgrade(), id, a.username.clone(), !a.saved_password.is_empty(), cx);
    }

    fn toggle_favorite(&mut self, cx: &mut Context<Self>) {
        let r = self.selected_many().and_then(|ids| {
            self.manager.update(cx, |m, _| {
                for id in &ids {
                    if let Some(a) = m.state.account_mut(*id) {
                        a.favorite = !a.favorite;
                    }
                }
            });
            self.save_refresh("Favorites updated.", cx)
        });
        if let Err(e) = r {
            self.status(e.friendly(), cx);
        }
    }

    fn move_account(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Ok(id) = self.selected_one() else { return self.status("Select an account first.", cx) };
        let moved = self.manager.update(cx, |m, _| {
            let Some(index) = m.state.accounts.iter().position(|a| a.id == id) else { return false };
            let next = index as isize + delta;
            if next < 0 || next as usize >= m.state.accounts.len() {
                return false;
            }
            let a = m.state.accounts.remove(index);
            m.state.accounts.insert(next as usize, a);
            true
        });
        if moved {
            if let Err(e) = self.save_refresh("Account order saved.", cx) {
                self.status(e.friendly(), cx);
            }
        }
    }

    fn save_target(&mut self, cx: &mut Context<Self>) {
        let raw = self.place.read(cx).value().trim().to_string();
        let job = self.job.read(cx).value().to_string();
        let r = (|| {
            target::GameTarget::parse(&raw)?;
            let job = target::validate_job(&job)?;
            let ids = self.selected_many()?;
            self.manager.update(cx, |m, _| {
                for id in &ids {
                    if let Some(a) = m.state.account_mut(*id) {
                        a.saved_target = raw.clone();
                        a.saved_job = job.clone();
                    }
                }
            });
            self.save_refresh("Default game target saved for selected accounts.", cx)
        })();
        if let Err(e) = r {
            self.status(e.friendly(), cx);
        }
    }

    fn sign_out(&mut self, cx: &mut Context<Self>) {
        let ids = match self.selected_many() {
            Ok(ids) => ids,
            Err(e) => return self.status(e.friendly(), cx),
        };
        let me = cx.entity().downgrade();
        let body = format!("Clear local browser sessions for {} selected account(s)? You will need to sign in again. This does not revoke sessions on other devices.", ids.len());
        dialogs::confirm("Sign out locally", body, move |_, cx| {
            let _ = me.update(cx, |v, cx| {
                v.run_detached(cx, async move |this, cx| {
                    let m = Self::mgr(&this, cx)?;
                    for id in ids {
                        browser::clear(m.clone(), id, cx).await?;
                    }
                    m.update(cx, |m, cx| {
                        m.save()?;
                        m.set_status("Selected local sessions cleared. Saved passwords were kept for signing in again.", cx);
                        Ok(())
                    })
                    .map_err(|_| Error::Canceled)?
                });
            });
        }, cx);
    }

    fn remove(&mut self, cx: &mut Context<Self>) {
        let ids = match self.selected_many() {
            Ok(ids) => ids,
            Err(e) => return self.status(e.friendly(), cx),
        };
        if self.manager.read(cx).enrollment.current.as_ref().is_some_and(|c| ids.contains(&c.id)) {
            return self.status("Close the active sign-in browser before removing this account.", cx);
        }
        let me = cx.entity().downgrade();
        let body = format!("Remove {} selected account(s) and clear their local browser sessions?", ids.len());
        dialogs::confirm("Remove accounts", body, move |_, cx| {
            let _ = me.update(cx, |v, cx| {
                v.run_detached(cx, async move |this, cx| {
                    let m = Self::mgr(&this, cx)?;
                    for id in ids {
                        browser::clear(m.clone(), id, cx).await?;
                        m.update(cx, |m, _| {
                            m.state.accounts.retain(|a| a.id != id);
                            m.save()
                        })
                        .map_err(|_| Error::Canceled)??;
                    }
                    let _ = this.update(cx, |v, cx| v.prune_selection(cx));
                    let _ = m.update(cx, |m, cx| m.set_status("Selected accounts removed.", cx));
                    Ok(())
                });
            });
        }, cx);
    }

    /// Like `run`, for callbacks (confirmations) that only have an `App` context.
    fn run_detached<F>(&mut self, cx: &mut Context<Self>, work: F)
    where
        F: AsyncFnOnce(WeakEntity<Self>, &mut AsyncApp) -> Result<()> + 'static,
    {
        if self.manager.read(cx).busy {
            return;
        }
        self.manager.update(cx, |m, _| m.busy = true);
        let task = cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = work(this.clone(), cx).await;
            let _ = this.update(cx, |v, cx| {
                v.manager.update(cx, |m, cx| {
                    m.busy = false;
                    if let Err(e) = &result {
                        m.set_status(e.friendly(), cx);
                    }
                });
                if let Err(e) = &result {
                    dialogs::message("Account Manager", e.friendly(), cx);
                }
                cx.notify();
            });
        });
        self._tasks.push(task);
    }

    fn add_favorite_game(&mut self, cx: &mut Context<Self>) {
        let raw = self.place.read(cx).value().trim().to_string();
        let job = self.job.read(cx).value().to_string();
        let checked = target::GameTarget::parse(&raw).and_then(|_| target::validate_job(&job));
        let job = match checked {
            Ok(j) => j,
            Err(e) => return self.status(e.friendly(), cx),
        };
        let m = self.manager.downgrade();
        dialogs::form("Favorite game", "Save this game or private server link for quick access.", vec![("Name", String::new(), 100)], move |values, _, cx| {
            let name = values[0].trim().to_string();
            if name.is_empty() {
                return Ok(());
            }
            if name.chars().count() > 100 {
                return Err(Error::user("Names must be at most 100 characters."));
            }
            m.update(cx, |m, cx| {
                m.state.favorites.push(GameBookmark { name, target: raw.clone(), job: job.clone() });
                if let Err(e) = m.save() {
                    m.state.favorites.pop();
                    return Err(e);
                }
                m.set_status("Game added to favorites.", cx);
                Ok(())
            })
            .map_err(|_| Error::Canceled)?
        }, cx);
    }

    fn load_bookmark(&mut self, game: GameBookmark, window: &mut Window, cx: &mut Context<Self>) {
        self.place.update(cx, |s, cx| s.set_value(game.target.clone(), window, cx));
        self.job.update(cx, |s, cx| s.set_value(game.job.clone(), window, cx));
        self.status(format!("Loaded {}.", game.name), cx);
    }

    fn remove_favorite_game(&mut self, cx: &mut Context<Self>) {
        let Some(i) = self.quick_selected.filter(|_| self.quick_tab == 0) else { return };
        let r = self.manager.update(cx, |m, cx| {
            if i >= m.state.favorites.len() {
                return Ok(());
            }
            let removed = m.state.favorites.remove(i);
            if let Err(e) = m.save() {
                m.state.favorites.insert(i, removed);
                return Err(e);
            }
            m.set_status("Favorite removed.", cx);
            Ok(())
        });
        self.quick_selected = None;
        if let Err(e) = r {
            self.status(e.friendly(), cx);
        }
    }

    fn servers(&mut self, cx: &mut Context<Self>) {
        let raw = self.place.read(cx).value().to_string();
        let place = match target::GameTarget::parse(&raw) {
            Ok(t) if t.private_url.is_none() && t.place_id.is_some() => t.place_id.unwrap(),
            Ok(_) => return self.status("Enter a public game place ID to browse its servers.", cx),
            Err(e) => return self.status(e.friendly(), cx),
        };
        let api = self.manager.read(cx).api.clone();
        let me = cx.entity().downgrade();
        let manager = self.manager.downgrade();
        let account = self.selected.first().copied();
        windows::servers(api, manager, account, place, cx, move |job, window, cx| {
            let _ = me.update(cx, |v, cx| {
                v.job.update(cx, |s, cx| s.set_value(job, window, cx));
                v.status("Server loaded. Click Join server to launch the selected account(s).", cx);
            });
        });
    }

    fn toggle_multi(&mut self, enable: bool, cx: &mut Context<Self>) {
        let r = self.manager.update(cx, |m, _| m.toggle_multi(enable));
        match r {
            Ok(message) => {
                self.multi_instance = enable;
                self.status(message, cx);
            }
            Err(e) => {
                self.multi_instance = false;
                self.status(e.friendly(), cx);
            }
        }
        cx.notify();
    }

    fn save_notes(&mut self, cx: &mut Context<Self>) {
        match self.save_pending_notes(cx) {
            Ok(()) => self.status("Account notes saved.", cx),
            Err(e) => self.status(e.friendly(), cx),
        }
        cx.notify();
    }

    fn browser_code(&mut self, cx: &mut Context<Self>) {
        let (busy, running) = { let m = self.manager.read(cx); (m.busy || m.closing, m.code_running || m.login_running) };
        if busy {
            return;
        }
        if running {
            return self.status("Finish or stop the current queue first.", cx);
        }
        if let Err(e) = self.save_pending_notes(cx) {
            return self.status(e.friendly(), cx);
        }
        crate::ui::code::open(self.manager.downgrade(), self.selected.clone(), cx);
    }

    fn update_clicked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (busy, closing, available) = { let m = self.manager.read(cx); (m.busy, m.closing, m.update.available.clone()) };
        if busy || closing {
            return;
        }
        let me = cx.entity().downgrade();
        // The install must run in the main window: the review window closes when Install is
        // clicked, and a task tied to a closed window can no longer shut the app down to restart.
        let main = window.window_handle();
        match available {
            None => {
                let task = cx.spawn_in(window, async move |this, cx| {
                    if let Ok(m) = Self::mgr(&this, cx) {
                        check_updates(this, m, false, cx).await;
                    }
                });
                self._tasks.push(task);
            }
            Some(update) => windows::update_review(update.clone(), cx, move |cx| {
                let _ = main.update(cx, |_, window, cx| {
                    let _ = me.update(cx, |v, cx| v.install_update(update, false, window, cx));
                });
            }),
        }
    }

    fn install_update(&mut self, update: ram_core::update::SignedUpdate, automatic: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.run(!automatic, window, cx, async move |this, cx| {
            let m = Self::mgr(&this, cx)?;
            install_update(this, m, update, automatic, cx).await
        });
    }

    // ---- rendering ---------------------------------------------------------------------------

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.manager.read(cx);
        let (protection, protected) = m.protection_label();
        let update_label = if m.update.available.is_some() { "View update" } else { "Check for updates" };
        let updating = m.update.checking || m.update.installing;
        h_flex()
            .justify_between()
            .items_start()
            .child(
                v_flex()
                    .gap_1()
                    .child(kit::heading("ACCOUNT MANAGER"))
                    .child(kit::title("Your Roblox accounts"))
                    .child(kit::colored(protection, if protected { c(theme::MUTED) } else { c(theme::BAD) })),
            )
            .child(
                v_flex()
                    .items_end()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Button::new("gmail").label("Gmail").on_click(cx.listener(|this, _, _, cx| {
                                if this.save_pending_notes(cx).is_ok() {
                                    crate::ui::gmail::open(this.manager.downgrade(), this.selected.clone(), cx)
                                }
                            })))
                            .child(Button::new("settings").label("Settings").on_click(cx.listener(|this, _, _, cx| windows::settings(this.manager.downgrade(), cx))))
                            .child(Button::new("security").label("Vault security…").on_click(cx.listener(|this, _, _, cx| {
                                if this.save_pending_notes(cx).is_ok() {
                                    windows::vault_security(this.manager.downgrade(), cx)
                                }
                            })))
                            .child(Button::new("data").label("Data & backups").on_click(cx.listener(|this, _, _, cx| windows::data_backups(this.manager.downgrade(), cx))))
                            .child(Button::new("about").label("About").on_click(|_, _, cx| windows::about(cx))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(kit::muted(m.update.status.clone()).max_w(px(420.)))
                            .child(Button::new("update").primary().label(update_label).loading(updating).disabled(updating).on_click(cx.listener(|this, _, window, cx| this.update_clicked(window, cx)))),
                    ),
            )
    }

    fn render_row(&self, a: &Account, index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.selected.contains(&a.id);
        let id = a.id;
        let now = chrono::Utc::now();
        let _ = now;
        let bg = if selected {
            c(theme::SELECTED)
        } else if a.has_restriction() {
            c(theme::DANGER_ROW)
        } else {
            c(theme::PANEL)
        };
        h_flex()
            .id(("account", index))
            .w_full()
            .px_3()
            .py_2()
            .gap_3()
            .bg(bg)
            .border_b_1()
            .border_color(c(theme::BORDER))
            .hover(|s| s.bg(c(theme::PANEL_ALT)))
            .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                if e.click_count() >= 2 {
                    this.selected = vec![id];
                    this.open_browser(window, cx);
                } else {
                    this.click_row(id, e.modifiers(), window, cx);
                }
            }))
            .child(
                v_flex()
                    .w(px(220.))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(format!("{}{}", if a.favorite { "★ " } else { "" }, a.label())))
                    .child(kit::muted(a.handle()))
                    .child(div().text_xs().text_color(c(theme::MUTED)).child(a.credential_label())),
            )
            .child(div().flex_1().text_sm().text_color(c(theme::MUTED)).overflow_hidden().child(a.note_preview()))
            .child(div().w(px(110.)).text_sm().child(a.group.clone()))
            .child(
                v_flex()
                    .w(px(260.))
                    .child(kit::colored(a.runtime.session_status.clone(), theme::tone(a.session_tone())))
                    .child(kit::colored(a.moderation_label(), theme::tone(a.moderation_tone())))
                    .child(div().text_xs().text_color(c(theme::MUTED)).child(a.moderation_timing()))
                    .child(div().text_xs().text_color(c(theme::MUTED)).child(format!("{} · {}", a.age_group_label(), a.robux_label()))),
            )
    }

    fn render_accounts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let visible = self.visible(cx);
        let (rows, total, login_running): (Vec<Account>, usize, bool) = {
            let m = self.manager.read(cx);
            (visible.iter().filter_map(|id| m.state.account(*id).cloned()).collect(), m.state.accounts.len(), m.login_running)
        };
        let empty = rows.is_empty();
        let add_label = if login_running { "Sign-in queue · Resume" } else { "+  Add account ▾" };
        let list = v_flex()
            .id("accounts")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .border_1()
            .border_color(c(theme::BORDER))
            .rounded_md()
            .children(rows.iter().enumerate().map(|(i, a)| self.render_row(a, i, cx)))
            .when(empty, |d| {
                d.child(
                    v_flex()
                        .items_center()
                        .py_10()
                        .gap_2()
                        .child(div().text_2xl().text_color(c(theme::MUTED)).child("◇"))
                        .child(kit::title(if total == 0 { "A home for every account" } else { "No matching accounts" }))
                        .child(kit::muted(if total == 0 { "Add an account and sign in on Roblox to get started." } else { "Try a different search or group filter." })),
                )
            });
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.search).cleanable(true)))
                    .child(div().w(px(180.)).child(Select::new(&self.group)))
                    .child(Button::new("add").primary().label(add_label).on_click(cx.listener(|this, _, _, cx| this.add_clicked(cx)))),
            )
            .when(self.add_menu, |d| {
                d.child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("add-browser").label("Browser login").on_click(cx.listener(|this, _, window, cx| this.start_addition(vec![None], false, window, cx))))
                        .child(Button::new("add-bulk").label("Bulk sign in…").on_click(cx.listener(|this, _, _, cx| this.bulk_sign_in(cx)))),
                )
            })
            .child(
                h_flex()
                    .gap_3()
                    .child(kit::muted(format!("{} of {} accounts", rows.len(), total)))
                    .child(Button::new("clear-selection").ghost().label("Clear selection").on_click(cx.listener(|this, _, window, cx| this.clear_selection(window, cx))))
                    .child(Checkbox::new("favorites-only").label("Favorites only").checked(self.favorites_only).on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.favorites_only = *checked;
                        this.prune_selection(cx);
                        cx.notify();
                    }))),
            )
            .child(
                h_flex()
                    .px_3()
                    .gap_3()
                    .child(div().w(px(220.)).child(kit::heading("ACCOUNT")))
                    .child(div().flex_1().child(kit::heading("NOTE")))
                    .child(div().w(px(110.)).child(kit::heading("GROUP")))
                    .child(div().w(px(260.)).child(kit::heading("STATUS"))),
            )
            .child(list)
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(Button::new("edit").label("Edit").on_click(cx.listener(|this, _, window, cx| this.edit(window, cx))))
                    .child(Button::new("bulk-edit").label("Bulk edit…").on_click(cx.listener(|this, _, window, cx| this.bulk_edit(window, cx))))
                    .child(Button::new("password").label("Password…").on_click(cx.listener(|this, _, _, cx| this.saved_password(cx))))
                    .child(Button::new("star").label("★").tooltip("Toggle favorite").on_click(cx.listener(|this, _, _, cx| this.toggle_favorite(cx))))
                    .child(Button::new("up").label("↑").tooltip("Move account up").on_click(cx.listener(|this, _, _, cx| this.move_account(-1, cx))))
                    .child(Button::new("down").label("↓").tooltip("Move account down").on_click(cx.listener(|this, _, _, cx| this.move_account(1, cx))))
                    .child(Button::new("sign-out").label("Sign out").on_click(cx.listener(|this, _, _, cx| this.sign_out(cx))))
                    .child(Button::new("remove").danger().label("Remove").on_click(cx.listener(|this, _, _, cx| this.remove(cx)))),
            )
    }

    fn selection_label(&self, cx: &App) -> String {
        match self.selected.len() {
            0 => "Select an account".into(),
            1 => self.manager.read(cx).state.account(self.selected[0]).map(|a| format!("@{}", a.username)).unwrap_or_default(),
            n => format!("{n} accounts selected"),
        }
    }

    fn render_launch(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.manager.read(cx);
        let live_label = if m.live_install.is_some() {
            "Cancel LIVE install"
        } else if m.player.is_ready() {
            "Temporary Roblox LIVE ready"
        } else {
            "Install temporary Roblox LIVE"
        };
        let live_ready = m.player.is_ready();
        let games: Vec<GameBookmark> = if self.quick_tab == 0 { m.state.favorites.clone() } else { m.state.recent.clone() };
        v_flex()
            .gap_3()
            .child(kit::heading("LAUNCH AN EXPERIENCE"))
            .child(kit::text(self.selection_label(cx)))
            .child(Input::new(&self.place))
            .child(Input::new(&self.job))
            .child(Button::new("join").primary().label("▶   Join server").on_click(cx.listener(|this, _, window, cx| this.join(window, cx))))
            .child(
                Button::new("live")
                    .label(live_label)
                    .disabled(live_ready)
                    .tooltip("Use the LIVE Windows player for this session. Closing the manager closes its temporary Roblox windows and removes the install.")
                    .on_click(cx.listener(|this, _, window, cx| this.install_live(window, cx))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(Button::new("game-access").label("Check game access").tooltip("Check this experience for the selected accounts.").on_click(cx.listener(|this, _, window, cx| this.check_game_access(window, cx))))
                    .child(Button::new("open-browser").label("Open browser").on_click(cx.listener(|this, _, window, cx| this.open_browser(window, cx))))
                    .child(Button::new("check").label("Check status").tooltip("Check the selected accounts' sessions, ban status, age groups, and Robux balances.").on_click(cx.listener(|this, _, window, cx| this.check_selected(window, cx))))
                    .child(Button::new("sign-in").label("Sign in · use saved login").tooltip("Fills the saved username and password and presses Log In once. Complete any verification on Roblox.").on_click(cx.listener(|this, _, window, cx| this.sign_in_saved(window, cx))))
                    .child(Button::new("code").label("Open browser with code…").tooltip("Run code for selected accounts, or use a fresh guest browser when no account is selected.").on_click(cx.listener(|this, _, _, cx| this.browser_code(cx))))
                    .child(Button::new("servers").label("Server list").on_click(cx.listener(|this, _, _, cx| this.servers(cx))))
                    .child(Button::new("save-target").label("Save target").on_click(cx.listener(|this, _, _, cx| this.save_target(cx))))
                    .child(Button::new("bookmark").label("+ Favorite").on_click(cx.listener(|this, _, _, cx| this.add_favorite_game(cx)))),
            )
            .child(
                Checkbox::new("multi")
                    .label("Multi-instance · experimental")
                    .tooltip("Legacy mutex method. Enable with Roblox closed. Compatibility depends on the current Roblox client.")
                    .checked(self.multi_instance)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| this.toggle_multi(*checked, cx))),
            )
            .child(kit::heading("QUICK ACCESS"))
            .child(
                TabBar::new("quick")
                    .selected_index(self.quick_tab)
                    .child(Tab::new().label("Favorites"))
                    .child(Tab::new().label("Recent"))
                    .on_click(cx.listener(|this, index: &usize, _, cx| {
                        this.quick_tab = *index;
                        this.quick_selected = None;
                        cx.notify();
                    })),
            )
            .child(
                v_flex()
                    .id("games")
                    .max_h(px(180.))
                    .overflow_y_scroll()
                    .children(games.into_iter().enumerate().map(|(i, g)| {
                        let selected = self.quick_selected == Some(i);
                        let game = g.clone();
                        div()
                            .id(("game", i))
                            .px_2()
                            .py_1()
                            .text_sm()
                            .when(selected, |d| d.bg(c(theme::SELECTED)))
                            .hover(|s| s.bg(c(theme::PANEL_ALT)))
                            .on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                                this.quick_selected = Some(i);
                                if e.click_count() >= 2 {
                                    this.load_bookmark(game.clone(), window, cx);
                                }
                                cx.notify();
                            }))
                            .child(format!("{} · {}{}", g.name, g.target, if g.job.is_empty() { String::new() } else { format!(" · {}", g.job) }))
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(kit::muted("Double-click to load"))
                    .when(self.quick_tab == 0, |d| d.child(Button::new("remove-favorite").ghost().label("Remove favorite").on_click(cx.listener(|this, _, _, cx| this.remove_favorite_game(cx))))),
            )
    }

    fn render_notes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.manager.read(cx);
        let owner = self.note_account.and_then(|id| m.state.account(id)).map(|a| format!("Note for @{}", a.username)).unwrap_or_else(|| "Select one account".into());
        let hint = match self.note_account.and_then(|id| m.state.account(id)) {
            None => "Select an account to read its full note.",
            Some(a) if self.note_drafts.contains_key(&a.id) => "Unsaved note. Drafts are kept when switching accounts; save here or close the manager to save.",
            Some(a) if a.notes.is_empty() => "No note yet. Type below to add one.",
            Some(_) => "Saved note. You can edit it directly below.",
        };
        v_flex()
            .gap_2()
            .flex_1()
            .child(kit::text(owner))
            .child(kit::muted(hint))
            .child(div().child(Textarea::new(&self.notes).h(px(360.)).disabled(self.note_account.is_none())))
            .child(Button::new("save-notes").primary().label("Save notes").disabled(self.note_drafts.is_empty()).on_click(cx.listener(|this, _, _, cx| this.save_notes(cx))))
    }

    fn render_moderation(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.manager.read(cx);
        let details = if self.selected.len() == 1 {
            m.state.account(self.selected[0]).map(|a| a.moderation_details()).unwrap_or_default()
        } else {
            "Select one account to see ban status, duration, and the latest check.".into()
        };
        v_flex()
            .gap_3()
            .child(Button::new("moderation-browser").label("Open account browser").on_click(cx.listener(|this, _, window, cx| this.open_browser(window, cx))))
            .child(kit::text(details))
    }
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let notes_label = if self.note_drafts.is_empty() { "Notes" } else { "Notes *" };
        let side = match self.tab {
            0 => self.render_launch(cx).into_any_element(),
            1 => self.render_notes(cx).into_any_element(),
            _ => self.render_moderation(cx).into_any_element(),
        };
        let status = self.manager.read(cx).status.clone();
        kit::page()
            .child(self.render_header(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .gap_4()
                    .child(self.render_accounts(cx))
                    .child(
                        kit::panel()
                            .w(px(400.))
                            .h_full()
                            .child(
                                TabBar::new("tabs")
                                    .selected_index(self.tab)
                                    .child(Tab::new().label("Launch"))
                                    .child(Tab::new().label(notes_label))
                                    .child(Tab::new().label("Ban status"))
                                    .on_click(cx.listener(|this, index: &usize, _, cx| {
                                        this.tab = *index;
                                        cx.notify();
                                    })),
                            )
                            .child(div().id("side").flex_1().min_h_0().overflow_y_scroll().child(side)),
                    ),
            )
            .child(
                h_flex()
                    .justify_between()
                    .child(kit::muted(status))
                    .child(kit::muted(format!("Portable {}", ram_core::update::current_version()))),
            )
    }
}

fn make_credential(username: &str, password: &str, group: Option<String>, notes: Option<String>, cookie: &str) -> LoginCredential {
    let mut c = LoginCredential::default();
    c.username = username.into();
    c.password = password.into();
    c.group = group;
    c.notes = notes;
    c.session_cookie = cookie.into();
    c
}

// ---- long-running flows ------------------------------------------------------------------------

/// Session, ban, age-group and Robux checks (MainWindow.CheckSessions).
pub async fn check_sessions(m: WeakEntity<Manager>, ids: Vec<Uuid>, manual: bool, cx: &mut AsyncWindowContext) {
    let allowed = m
        .update(cx, |m, _| {
            let blocked = m.checking_sessions || m.closing || m.code_running || m.login_running || (!manual && m.busy);
            if !blocked {
                m.checking_sessions = true;
            }
            !blocked
        })
        .unwrap_or(false);
    if !allowed {
        return;
    }
    let mut rate_limited = false;
    for id in &ids {
        let skip = m
            .read_with(cx, |m, _| (m.closing || m.code_running || m.login_running || m.state.account(*id).is_none(), m.enrollment.current.as_ref().is_some_and(|c| c.id == *id)))
            .unwrap_or((true, false));
        if skip.0 {
            break;
        }
        if skip.1 {
            continue;
        }
        let _ = m.update(cx, |m, cx| {
            if let Some(a) = m.state.account_mut(*id) {
                a.runtime.session_status = "Checking…".into();
            }
            cx.notify();
        });
        if let Err(e) = manager::check_health(m.clone(), *id, cx).await {
            if e.status() == Some(429) {
                rate_limited = true;
                break;
            }
        }
        cx.background_executor().timer(Duration::from_millis(650)).await;
    }
    let _ = m.update(cx, |m, cx| {
        m.checking_sessions = false;
        if m.closing {
            return;
        }
        let saved = if ids.is_empty() { Ok(()) } else { m.save() };
        match saved {
            Err(e) => m.set_status(format!("Status results could not be saved. {}", e.friendly()), cx),
            Ok(()) if manual => m.set_status(
                if rate_limited {
                    "Roblox rate limited status checks. Remaining accounts were left unchanged; retry later."
                } else {
                    "Session, ban, and age-group checks finished. See the Ban status tab for details."
                },
                cx,
            ),
            Ok(()) => cx.notify(),
        }
    });
}

/// The sign-in queue: cookie imports are verified directly; logins run in the account browser.
async fn process_addition(view: WeakEntity<MainView>, m: WeakEntity<Manager>, entries: Vec<Option<LoginCredential>>, allow_skip: bool, cx: &mut AsyncWindowContext) -> Result<()> {
    if m.read_with(cx, |m, _| m.checking_sessions).unwrap_or(false) {
        let _ = m.update(cx, |m, cx| m.set_status("Waiting for the current status check to finish before signing in…", cx));
    }
    while m.read_with(cx, |m, _| m.checking_sessions && !m.closing).unwrap_or(false) {
        cx.background_executor().timer(Duration::from_millis(100)).await;
    }
    let total = entries.len();
    let (mut completed, mut skipped) = (0, 0);
    for (index, credential) in entries.into_iter().enumerate() {
        if m.read_with(cx, |m, _| m.closing).unwrap_or(true) {
            break;
        }
        let outcome = if let Some(c) = credential.as_ref().filter(|c| !c.session_cookie.is_empty()) {
            let _ = m.update(cx, |m, cx| m.set_status(format!("Checking cookie {}/{total}…", index + 1), cx));
            let api = m.read_with(cx, |m, _| m.api.clone()).map_err(|_| Error::Canceled)?;
            let cookie = c.session_cookie.clone();
            let c2 = cookie.clone();
            match rt::run(async move { api.identity(&c2).await }).await {
                Ok(identity) => {
                    let resolved = make_credential(&identity.name, "", c.group.clone(), c.notes.clone(), &cookie);
                    let saved = m
                        .update(cx, |m, cx| {
                            let account = m.enrollment.begin_cookie(&m.state, resolved, &identity)?;
                            let r = m.connected(account.id, &identity, &cookie, true);
                            m.enrollment.finish();
                            m.browsers.close(account.id, cx);
                            cx.notify();
                            r
                        })
                        .map_err(|_| Error::Canceled)?;
                    match saved {
                        Ok(()) => LoginOutcome::Connected,
                        Err(e) => {
                            let _ = m.update(cx, |m, cx| m.set_status(format!("Cookie sign-in skipped. {}", e.friendly()), cx));
                            LoginOutcome::Skipped
                        }
                    }
                }
                Err(e) if e.status() == Some(429) => {
                    let _ = m.update(cx, |m, cx| m.set_status("Roblox rate limited cookie sign-ins. The queue stopped.", cx));
                    LoginOutcome::Stopped
                }
                Err(e @ (Error::Api { .. } | Error::User(_))) => {
                    let _ = m.update(cx, |m, cx| m.set_status(format!("Cookie sign-in skipped. {}", e.friendly()), cx));
                    LoginOutcome::Skipped
                }
                Err(e) => return Err(e),
            }
        } else {
            let account = m.update(cx, |m, _| m.enrollment.begin(&m.state, credential.clone())).map_err(|_| Error::Canceled)??;
            let id = account.id;
            let skip_hint = if allow_skip { "Skip advances without saving; " } else { "" };
            let _ = m.update(cx, |m, cx| m.set_status(format!("Sign-in queue {}/{total}. {skip_hint}close its browser to stop.", index + 1), cx));
            let _ = view.update(cx, |v, cx| {
                v.login_account = Some(id);
                cx.notify();
            });
            let label = format!("{}/{total}{}", index + 1, credential.as_ref().map(|c| format!(" · @{}", c.username)).unwrap_or_default());
            let result = browser::login(m.clone(), id, credential, label, allow_skip, cx).await;
            let closing = m.read_with(cx, |m, _| m.closing).unwrap_or(true);
            if let Ok(LoginOutcome::Connected) = result {
                if !closing {
                    let _ = view.update_in(cx, |v, window, cx| {
                        v.search.update(cx, |s, cx| s.set_value("", window, cx));
                        v.favorites_only = false;
                        v.group_filter = ALL_GROUPS.into();
                        v.selected = vec![id];
                        v.load_note(window, cx);
                    });
                    let _ = m.update(cx, |m, cx| m.browsers.close(id, cx));
                }
            }
            let committed = m
                .update(cx, |m, _| {
                    let c = m.enrollment.committed;
                    m.enrollment.finish();
                    c
                })
                .unwrap_or(true);
            let never_saved = m.read_with(cx, |m, _| m.state.account(id).is_none()).unwrap_or(false);
            if !committed && never_saved && !closing && browser::clear(m.clone(), id, cx).await.is_err() {
                let _ = m.update(cx, |m, cx| m.set_status("Sign-in canceled. Temporary browser storage could not be cleared; no account was saved.", cx));
            }
            if closing { LoginOutcome::Stopped } else { result? }
        };
        match outcome {
            LoginOutcome::Connected => completed += 1,
            LoginOutcome::Skipped => skipped += 1,
            LoginOutcome::Stopped => break,
        }
    }
    let _ = m.update(cx, |m, cx| {
        if !m.closing {
            m.set_status(
                format!("Sign-in queue finished: {completed} connected, {skipped} skipped, {} not completed. Unsaved logins discarded.", total - completed - skipped),
                cx,
            );
        }
    });
    Ok(())
}

// ---- updates (MainWindow.Updates.cs) ---------------------------------------------------------

async fn check_updates(view: WeakEntity<MainView>, m: WeakEntity<Manager>, allow_automatic: bool, cx: &mut AsyncWindowContext) {
    let client = m
        .update(cx, |m, cx| {
            if m.update.checking || m.closing {
                return None;
            }
            m.update.checking = true;
            m.update.last_check = Some(std::time::Instant::now());
            m.update.status = "Checking GitHub…".into();
            m.update.tooltip = None;
            cx.notify();
            Some(m.updates.clone())
        })
        .ok()
        .flatten();
    let Some(client) = client else { return };
    let result = rt::run(async move { client.check(ram_core::update::current_version()).await }).await;
    let ok = m
        .update(cx, |m, cx| {
            m.update.checking = false;
            if m.closing {
                return false;
            }
            let ok = match result {
                Ok(available) => {
                    m.update.status = match &available {
                        None => "You're up to date.".into(),
                        Some(u) => format!("Version {} available. Data stays in place.", u.manifest.version).into(),
                    };
                    m.update.available = available;
                    true
                }
                Err(e) => {
                    m.update.status = "Update check unavailable. Try again.".into();
                    m.update.tooltip = Some(match e {
                        Error::User(msg) => msg.into(),
                        _ => "Check your internet connection, then retry.".into(),
                    });
                    false
                }
            };
            cx.notify();
            ok
        })
        .unwrap_or(false);
    if ok && allow_automatic {
        try_automatic_update(view, m, cx).await;
    }
}

async fn try_automatic_update(view: WeakEntity<MainView>, m: WeakEntity<Manager>, cx: &mut AsyncWindowContext) {
    let next = m
        .update(cx, |m, cx| {
            let update = m.update.available.clone()?;
            if !m.state.settings.automatic_updates || m.update.paused || m.update.checking || m.update.installing || m.closing {
                return None;
            }
            let blocker = m.restart_blocker().or_else(|| m.busy.then(|| "the current action to finish".to_string()));
            if let Some(blocker) = blocker {
                m.update.status = waiting_status(&update.manifest.version, &blocker).into();
                cx.notify();
                return None;
            }
            Some(update)
        })
        .ok()
        .flatten();
    if let Some(update) = next {
        let _ = view.update_in(cx, |v, window, cx| v.install_update(update, true, window, cx));
    }
}

fn waiting_status(version: &str, blocker: &str) -> String {
    format!("Version {version} ready. Automatic install is waiting for {blocker}. Use View update to install now.")
}

/// Downloads and verifies the release, hands the vault key to the helper, then closes so the
/// helper can replace the EXE and restart the app (InstallUpdateAsync).
async fn install_update(_view: WeakEntity<MainView>, m: WeakEntity<Manager>, update: ram_core::update::SignedUpdate, automatic: bool, cx: &mut AsyncWindowContext) -> Result<()> {
    let version = update.manifest.version.clone();
    let result: Result<bool> = async {
        let client = m
            .update(cx, |m, cx| {
                if m.login_running || m.enrollment.current.is_some() {
                    return Err(Error::user("Finish or close the current sign-in queue before updating."));
                }
                m.save()?;
                m.update.installing = true;
                m.update.status = if automatic { "Automatically downloading verified update…".into() } else { "Downloading verified update…".into() };
                cx.notify();
                Ok(m.updates.clone())
            })
            .map_err(|_| Error::Canceled)??;
        let root = crate::platform::app_root();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<f64>();
        let pm = m.clone();
        let progress = cx.spawn(async move |cx| {
            use futures::StreamExt;
            while let Some(p) = rx.next().await {
                let _ = pm.update(cx, |m, cx| {
                    m.update.status = format!("Downloading update… {:.0}%", (p * 100.).clamp(0., 100.)).into();
                    cx.notify();
                });
            }
        });
        let (u2, r2) = (update.clone(), root.clone());
        let folder = rt::run(async move { client.prepare(&u2, &r2, move |p| { let _ = tx.unbounded_send(p); }).await }).await?;
        drop(progress);
        if automatic {
            let blocker = m.read_with(cx, |m, _| m.restart_blocker()).unwrap_or_else(|_| Some("the app to close".into()));
            if let Some(blocker) = blocker {
                let _ = m.update(cx, |m, cx| {
                    m.update.status = waiting_status(&version, &blocker).into();
                    cx.notify();
                });
                return Ok(false);
            }
        }
        let _ = m.update(cx, |m, cx| {
            m.update.status = "Preparing update and restart…".into();
            cx.notify();
        });
        #[cfg(windows)]
        let token = m.read_with(cx, |m, _| ram_core::platform::create_update_token(&m.vault, &root, &folder)).map_err(|_| Error::Canceled)??;
        #[cfg(not(windows))]
        let token: Option<std::path::PathBuf> = None;
        let data_root = m.read_with(cx, |m, _| m.vault.root().to_path_buf()).map_err(|_| Error::Canceled)?;
        let helper = crate::updater::start_helper(root.clone(), folder.clone(), data_root).await;
        let mut helper = match helper {
            Ok(h) => h,
            Err(e) => {
                #[cfg(windows)]
                if let Some(t) = &token {
                    ram_core::platform::delete_update_token(&root, t);
                }
                let _ = token;
                return Err(e);
            }
        };
        // The helper is waiting for this process to exit before replacing files. This goes through
        // the manager rather than `cx.update`, which needs this task's window to still be open.
        let closed = m.update(cx, |m, cx| {
            m.shutdown(cx);
            cx.quit();
        });
        if closed.is_err() {
            let _ = helper.kill();
            #[cfg(windows)]
            if let Some(t) = &token {
                ram_core::platform::delete_update_token(&root, t);
            }
            return Err(Error::user("The app could not close to install the update. Try again."));
        }
        let _ = token;
        Ok(true)
    }
    .await;
    let _ = m.update(cx, |m, cx| {
        m.update.installing = false;
        if result.is_err() && automatic {
            m.update.paused = true;
            m.update.status = "Automatic update failed and is paused. Use View update to retry.".into();
        } else if result.is_err() {
            m.update.status = format!("Version {version} was not installed. Use View update to try again.").into();
        }
        cx.notify();
    });
    result.map(|_| ())
}
