//! Secondary windows: bulk sign in, saved password, bulk edit, servers, game access results,
//! settings, vault security and authenticator setup, data & backups, about and update review.

use std::time::Duration;

use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{h_flex, v_flex, IndexPath};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use gpui_component::Disableable as _;
use ram_core::bulk_edit::{self, BulkChanges, BulkPreview};
use ram_core::login::{self, BulkLoginFormat, LoginCredential};
use ram_core::models::{AppState, GameServer};
use ram_core::roblox::RobloxApi;
use ram_core::update::SignedUpdate;
use ram_core::{totp, vault, Error, Result};
use uuid::Uuid;

use crate::manager::{self, Manager};
use crate::rt;
use crate::theme::{self, c};
use crate::ui::{dialogs, kit};

fn footer() -> Div {
    h_flex().justify_end().gap_2()
}

fn close_button() -> Button {
    Button::new("close").label("Cancel").on_click(|_, window, _| window.remove_window())
}

fn masked(window: &mut Window, cx: &mut App, placeholder: &str) -> Entity<InputState> {
    let p = placeholder.to_string();
    cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(p))
}

// ---- Bulk sign in -----------------------------------------------------------------------------

const FORMATS: [&str; 3] = ["username:password;group;note", "username:password", "Cookie login"];

struct BulkSignIn {
    format: Entity<SelectState<Vec<String>>>,
    format_index: usize,
    lines: Entity<TextareaState>,
    feedback: Option<SharedString>,
    on_start: Option<Box<dyn FnOnce(Vec<LoginCredential>, &mut Window, &mut App)>>,
    _subs: Vec<Subscription>,
}

impl Render for BulkSignIn {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = match self.format_index {
            0 => "Example: account_one:password_here;Alts;\"Group payouts\"\nGroup and note are optional. Group means a local manager group. Quote fields containing semicolons; use two quotes (\"\") for a quote inside a quoted field.",
            1 => "Example: account_one:password_here\nEverything after the first colon is the password, including spaces, colons, and semicolons.",
            _ => "Paste one raw .ROBLOSECURITY cookie per line. A .ROBLOSECURITY= prefix is also accepted. Cookies grant account access: keep them private. Invalid cookies are skipped; existing saved passwords are kept.",
        };
        kit::page()
            .child(kit::title("Bulk sign in"))
            .child(kit::muted("Choose a format, then enter one account per line. Credential sign-ins fill and press Log In once; complete any verification yourself. Cookie sign-ins are checked with Roblox before saving. Storage follows Vault security."))
            .child(Select::new(&self.format))
            .child(kit::text(hint))
            .child(div().flex_1().min_h(px(200.)).child(Textarea::new(&self.lines).h_full()))
            .children(self.feedback.clone().map(kit::warning))
            .child(
                footer().child(close_button()).child(Button::new("start").primary().label("Start sign-in queue").on_click(cx.listener(|this, _, window, cx| {
                    let format = match this.format_index {
                        0 => BulkLoginFormat::CredentialsWithMetadata,
                        1 => BulkLoginFormat::Credentials,
                        _ => BulkLoginFormat::Cookies,
                    };
                    let text = this.lines.read(cx).value().to_string();
                    if text.len() > 512_000 {
                        this.feedback = Some("The list is too long.".into());
                        return cx.notify();
                    }
                    match login::parse_bulk(&text, format) {
                        Ok(credentials) => {
                            this.lines.update(cx, |s, cx| s.set_value("", window, cx));
                            if let Some(f) = this.on_start.take() {
                                f(credentials, window, cx);
                            }
                            window.remove_window();
                        }
                        Err(e) => {
                            this.feedback = Some(e.friendly().into());
                            cx.notify();
                        }
                    }
                }))),
            )
    }
}

pub fn bulk_sign_in(cx: &mut App, on_start: impl FnOnce(Vec<LoginCredential>, &mut Window, &mut App) + 'static) {
    kit::open("Bulk sign in", 640., 620., cx, move |window, cx| {
        let format = cx.new(|cx| SelectState::new(FORMATS.iter().map(|s| s.to_string()).collect::<Vec<_>>(), Some(IndexPath::default()), window, cx));
        let lines = cx.new(|cx| TextareaState::new(window, cx));
        let subs = vec![cx.subscribe_in(&format, window, |this: &mut BulkSignIn, _, e: &SelectEvent<Vec<String>>, _, cx| {
            let SelectEvent::Confirm(v) = e;
            this.format_index = v.as_ref().and_then(|v| FORMATS.iter().position(|f| f == v)).unwrap_or(0);
            cx.notify();
        })];
        BulkSignIn { format, format_index: 0, lines, feedback: None, on_start: Some(Box::new(on_start)), _subs: subs }
    });
}

// ---- Saved password --------------------------------------------------------------------------

struct SavedPassword {
    manager: WeakEntity<Manager>,
    id: Uuid,
    username: String,
    password: Entity<InputState>,
    feedback: Option<SharedString>,
}

impl Render for SavedPassword {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        kit::page()
            .child(kit::title(format!("Saved password for @{}", self.username)))
            .child(kit::muted("Used by Sign in to fill Roblox's login page and press Log In once. Leave empty to forget it. This changes the local saved password; it does not change your password on Roblox. Storage follows Vault security. No master password (Not recommended) stores it in readable form."))
            .child(Input::new(&self.password).mask_toggle())
            .children(self.feedback.clone().map(kit::warning))
            .child(footer().child(close_button()).child(Button::new("save").primary().label("Save password").on_click(cx.listener(|this, _, window, cx| {
                let value = this.password.read(cx).value().to_string();
                let id = this.id;
                let result = (|| {
                    if value.chars().count() > 1024 {
                        return Err(Error::user("Passwords must be at most 1024 characters."));
                    }
                    this.manager
                        .update(cx, |m, cx| {
                            let old = m.state.account(id).map(|a| a.saved_password.clone()).unwrap_or_default();
                            if let Some(a) = m.state.account_mut(id) {
                                a.saved_password = value.clone();
                            }
                            if let Err(e) = m.save() {
                                if let Some(a) = m.state.account_mut(id) {
                                    a.saved_password = old;
                                }
                                return Err(e);
                            }
                            m.set_status("Saved password updated using the current vault protection setting.", cx);
                            Ok(())
                        })
                        .map_err(|_| Error::Canceled)?
                })();
                match result {
                    Ok(()) => {
                        this.password.update(cx, |s, cx| s.set_value("", window, cx));
                        window.remove_window();
                    }
                    Err(e) => {
                        this.feedback = Some(e.friendly().into());
                        cx.notify();
                    }
                }
            }))))
    }
}

pub fn saved_password(manager: WeakEntity<Manager>, id: Uuid, username: String, _has_password: bool, cx: &mut App) {
    let current = manager.read_with(cx, |m, _| m.state.account(id).map(|a| a.saved_password.clone())).ok().flatten().unwrap_or_default();
    kit::open(&format!("Saved password · @{username}"), 500., 330., cx, move |window, cx| {
        let password = cx.new(|cx| InputState::new(window, cx).masked(true).default_value(current));
        SavedPassword { manager, id, username, password, feedback: None }
    });
}

// ---- Bulk edit -------------------------------------------------------------------------------

struct BulkEdit {
    manager: WeakEntity<Manager>,
    ids: Vec<Uuid>,
    group: Entity<InputState>,
    alias: Entity<InputState>,
    notes: Entity<TextareaState>,
    use_group: bool,
    use_alias: bool,
    use_notes: bool,
    append: bool,
    use_favorite: bool,
    favorite: bool,
    preview: Vec<BulkPreview>,
    feedback: SharedString,
}

impl BulkEdit {
    fn changes(&self, cx: &App) -> BulkChanges {
        BulkChanges {
            group: self.use_group.then(|| self.group.read(cx).value().to_string()),
            alias_template: self.use_alias.then(|| self.alias.read(cx).value().to_string()),
            notes: self.use_notes.then(|| self.notes.read(cx).value().to_string()),
            append_notes: self.append,
            favorite: self.use_favorite.then_some(self.favorite),
        }
    }
    fn state(&self, cx: &App) -> Option<AppState> {
        self.manager.upgrade().map(|m| m.read(cx).state.clone())
    }
}

impl Render for BulkEdit {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let check = |id: &'static str, label: &'static str, value: bool, f: fn(&mut BulkEdit, bool)| {
            Checkbox::new(id).label(label).checked(value).on_click(cx.listener(move |this, v: &bool, _, cx| {
                f(this, *v);
                cx.notify();
            }))
        };
        let rows = self.preview.iter().map(|p| {
            h_flex()
                .gap_3()
                .py_1()
                .border_b_1()
                .border_color(c(theme::BORDER))
                .child(div().w(px(150.)).text_sm().child(p.username.clone()))
                .child(div().w(px(130.)).text_sm().child(p.group.clone()))
                .child(div().w(px(160.)).text_sm().child(p.alias.clone()))
                .child(div().w(px(70.)).text_sm().child(if p.favorite { "★" } else { "" }))
                .child(div().flex_1().text_sm().text_color(c(theme::MUTED)).child(p.notes.chars().take(120).collect::<String>()))
        });
        kit::page()
            .child(kit::title(format!("Edit {} selected accounts", self.ids.len())))
            .child(kit::muted("Check the fields to apply. Unchecked fields keep each account's existing values. Groups here are local manager groups."))
            .child(kit::row().child(div().w(px(140.)).child(check("use-group", "Apply group", self.use_group, |t, v| t.use_group = v))).child(div().flex_1().child(Input::new(&self.group).disabled(!self.use_group))))
            .child(kit::row().child(div().w(px(140.)).child(check("use-alias", "Apply alias", self.use_alias, |t, v| t.use_alias = v))).child(div().flex_1().child(Input::new(&self.alias).disabled(!self.use_alias))))
            .child(kit::muted("Alias templates: {username}, {displayName}, {index}. Blank alias clears it; blank group uses Default."))
            .child(kit::row().items_start().child(div().w(px(140.)).child(check("use-notes", "Apply notes", self.use_notes, |t, v| t.use_notes = v))).child(div().flex_1().h(px(80.)).child(Textarea::new(&self.notes).h_full().disabled(!self.use_notes))))
            .child(check("append", "Append notes instead of replacing", self.append, |t, v| t.append = v))
            .child(kit::row().child(div().w(px(140.)).child(check("use-favorite", "Apply favorite", self.use_favorite, |t, v| t.use_favorite = v))).child(check("favorite", "Favorite", self.favorite, |t, v| t.favorite = v)))
            .child(div().id("preview").flex_1().min_h_0().overflow_y_scroll().children(rows))
            .child(
                h_flex()
                    .justify_between()
                    .child(kit::muted(self.feedback.clone()))
                    .child(
                        footer()
                            .child(close_button())
                            .child(Button::new("preview-btn").label("Preview").on_click(cx.listener(|this, _, _, cx| {
                                let changes = this.changes(cx);
                                match this.state(cx).ok_or(Error::Canceled).and_then(|s| bulk_edit::preview(&s, &this.ids, &changes)) {
                                    Ok(p) => {
                                        this.preview = p;
                                        this.feedback = "Preview only. Saved values have not changed.".into();
                                    }
                                    Err(e) => this.feedback = e.friendly().into(),
                                }
                                cx.notify();
                            })))
                            .child(Button::new("apply").primary().label(format!("Apply to {} accounts", self.ids.len())).on_click(cx.listener(|this, _, window, cx| {
                                let changes = this.changes(cx);
                                let ids = this.ids.clone();
                                let r = this
                                    .manager
                                    .update(cx, |m, cx| {
                                        bulk_edit::preview(&m.state, &ids, &changes)?;
                                        let Manager { vault, state, .. } = m;
                                        bulk_edit::apply(state, &ids, &changes, |s| vault.save(s))?;
                                        m.set_status(format!("Updated {} selected accounts.", ids.len()), cx);
                                        Ok(())
                                    })
                                    .map_err(|_| Error::Canceled)
                                    .and_then(|r| r);
                                match r {
                                    Ok(()) => window.remove_window(),
                                    Err(e) => {
                                        this.feedback = e.friendly().into();
                                        cx.notify();
                                    }
                                }
                            }))),
                    ),
            )
    }
}

pub fn bulk_edit(manager: WeakEntity<Manager>, ids: Vec<Uuid>, cx: &mut App) {
    let title = format!("Bulk edit · {} accounts", ids.len());
    kit::open(&title, 900., 740., cx, move |window, cx| BulkEdit {
        manager,
        ids,
        group: cx.new(|cx| InputState::new(window, cx).placeholder("Default")),
        alias: cx.new(|cx| InputState::new(window, cx)),
        notes: cx.new(|cx| TextareaState::new(window, cx)),
        use_group: false,
        use_alias: false,
        use_notes: false,
        append: false,
        use_favorite: false,
        favorite: false,
        preview: Vec::new(),
        feedback: "Choose fields, then preview or apply.".into(),
    });
}

// ---- Server list -----------------------------------------------------------------------------

struct Servers {
    api: RobloxApi,
    manager: WeakEntity<Manager>,
    account: Option<Uuid>,
    player: Entity<InputState>,
    searching: bool,
    stop_search: bool,
    place: i64,
    servers: Vec<GameServer>,
    selected: Option<usize>,
    cursor: Option<String>,
    smallest: bool,
    loaded_smallest: bool,
    busy: bool,
    status: SharedString,
    on_select: Option<Box<dyn FnOnce(String, &mut Window, &mut App)>>,
}

impl Servers {
    fn load(&mut self, next: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = "Loading public servers…".into();
        if !next {
            self.loaded_smallest = self.smallest;
        }
        let (api, place, cursor, smallest) = (self.api.clone(), self.place, if next { self.cursor.clone() } else { None }, self.loaded_smallest);
        cx.spawn_in(window, async move |this, cx| {
            let result = rt::run(async move { api.servers(place, cursor.as_deref(), smallest).await }).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.selected = None;
                match result {
                    Ok(page) => {
                        this.status = format!("{} public servers returned. Ping is reported by Roblox.", page.servers.len()).into();
                        this.servers = page.servers;
                        this.cursor = page.next_cursor;
                    }
                    Err(e) => {
                        this.cursor = None;
                        this.status = e.friendly().into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

/// What the player search found, shown in the server list window.
enum Found {
    Presence(String),
    Avatar(GameServer),
    Elsewhere(String),
    NotFound(String),
}

impl Servers {
    fn find_player(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.searching {
            self.stop_search = true;
            self.status = "Stopping the player search…".into();
            cx.notify();
            return;
        }
        if self.busy {
            return;
        }
        let name = self.player.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.status = "Enter the username of the player to find.".into();
            cx.notify();
            return;
        }
        self.searching = true;
        self.stop_search = false;
        self.selected = None;
        self.status = format!("Looking up {name}…").into();
        let (api, manager, account, place) = (self.api.clone(), self.manager.clone(), self.account, self.place);
        cx.spawn_in(window, async move |this, cx| {
            let found = search_player(api, manager, account, place, name, &this, cx).await;
            let _ = this.update(cx, |v, cx| {
                v.searching = false;
                match found {
                    Ok(Found::Presence(job)) => {
                        v.status = "Found through Roblox presence. Select it and click Use selected server.".into();
                        v.servers = vec![GameServer { id: job, playing: 0, max_players: 0, ping: None, fps: None, player_tokens: Vec::new() }];
                        v.selected = Some(0);
                        v.cursor = None;
                    }
                    Ok(Found::Avatar(server)) => {
                        v.status = "Found by matching the player's avatar picture. Anyone with an identical avatar would match too.".into();
                        v.servers = vec![server];
                        v.selected = Some(0);
                        v.cursor = None;
                    }
                    Ok(Found::Elsewhere(m)) | Ok(Found::NotFound(m)) => v.status = m.into(),
                    Err(Error::Canceled) => v.status = "Player search stopped.".into(),
                    Err(e) => v.status = e.friendly().into(),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

fn progress(this: &WeakEntity<Servers>, cx: &mut AsyncWindowContext, text: String) -> bool {
    this.update(cx, |v, cx| {
        if !v.stop_search {
            v.status = text.into();
        }
        cx.notify();
        !v.stop_search
    })
    .unwrap_or(false)
}

/// Runs a Roblox call, waiting and retrying while Roblox rate limits it.
async fn patient<T: Send + 'static>(
    this: &WeakEntity<Servers>,
    cx: &mut AsyncWindowContext,
    what: &str,
    call: impl Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send>>,
) -> Result<T> {
    let mut wait = 4;
    loop {
        match rt::run(call()).await {
            Err(e) if e.status() == Some(429) && wait <= 64 => {
                for left in (1..=wait).rev() {
                    if !progress(this, cx, format!("{what} · Roblox is rate limiting, continuing in {left}s")) {
                        return Err(Error::Canceled);
                    }
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                }
                wait *= 2;
            }
            other => return other,
        }
    }
}

async fn search_player(
    api: RobloxApi,
    manager: WeakEntity<Manager>,
    account: Option<Uuid>,
    place: i64,
    name: String,
    this: &WeakEntity<Servers>,
    cx: &mut AsyncWindowContext,
) -> Result<Found> {
    let a = api.clone();
    let n = name.clone();
    let Some((user_id, name)) = patient(this, cx, "Looking up the username", move || {
        let (a, n) = (a.clone(), n.clone());
        Box::pin(async move { a.user_by_name(&n).await })
    })
    .await?
    else {
        return Ok(Found::NotFound(format!("No Roblox user is named {name}.")));
    };

    // 1. Presence, as the selected account is allowed to see it.
    let mut session: Option<String> = None;
    if let Some(id) = account {
        progress(this, cx, format!("Checking where @{name} is…"));
        if let Ok(cookie) = manager::read_cookie_for_check(&manager, id, cx).await {
            session = Some(cookie.clone());
            let a = api.clone();
            if let Ok(Some(p)) = rt::run(async move { a.presence(&cookie, user_id).await }).await {
                let here = p.place_id == Some(place) || p.root_place_id == Some(place);
                match (p.kind, &p.game_id) {
                    (2, Some(job)) if here => return Ok(Found::Presence(job.clone())),
                    (2, _) if !here && p.place_id.is_some() => {
                        return Ok(Found::Elsewhere(format!("@{name} is playing a different game ({}, place {}).", if p.location.is_empty() { "unknown" } else { &p.location }, p.place_id.unwrap_or_default())))
                    }
                    (1, _) => return Ok(Found::Elsewhere(format!("@{name} is on the Roblox website, not in a game."))),
                    (3, _) => return Ok(Found::Elsewhere(format!("@{name} is in Roblox Studio, not in a game."))),
                    _ => {}
                }
            }
        }
    }

    // 2. Avatar sweep over the public server list.
    let mut target = None;
    for _ in 0..4 {
        let a = api.clone();
        if let Some(url) = patient(this, cx, "Loading the player's avatar", move || {
            let a = a.clone();
            Box::pin(async move { a.headshot(user_id).await })
        })
        .await?
        {
            target = ram_core::roblox::image_key(&url);
            break;
        }
        cx.background_executor().timer(Duration::from_secs(2)).await;
    }
    let Some(target) = target else {
        return Ok(Found::NotFound(format!("Roblox has no avatar picture for @{name} yet, so the servers can't be searched. Try again shortly.")));
    };

    let mut seen: std::collections::HashSet<String> = Default::default();
    let (mut pages, mut servers_seen, mut players) = (0usize, 0usize, 0usize);
    let (mut occupied, mut tokens_listed) = (0usize, 0usize);
    for pass in 1..=3 {
        let mut cursor: Option<String> = None;
        let mut new_in_pass = 0;
        loop {
            if !progress(this, cx, format!("Searching for @{name} · pass {pass} · {pages} pages · {servers_seen} servers · {players} players checked")) {
                return Ok(Found::NotFound("Player search stopped.".into()));
            }
            let (a, c, k) = (api.clone(), cursor.clone(), session.clone());
            let label = format!("Searching for @{name} · pass {pass} · {pages} pages · {servers_seen} servers · {players} players checked");
            let page = match patient(this, cx, &label, move || {
                let (a, c, k) = (a.clone(), c.clone(), k.clone());
                Box::pin(async move { a.server_page(place, c.as_deref(), false, false, k.as_deref()).await })
            })
            .await
            {
                // A session Roblox no longer accepts (expired, banned) falls back to anonymous requests.
                Err(Error::Api { status: 401 | 403, .. }) if session.is_some() => {
                    session = None;
                    continue;
                }
                Err(Error::Canceled) => return Ok(Found::NotFound("Player search stopped.".into())),
                other => other?,
            };
            pages += 1;
            if pass == 1 {
                servers_seen += page.servers.len();
                occupied += page.servers.iter().filter(|s| s.playing > 0).count();
                tokens_listed += page.servers.iter().map(|s| s.player_tokens.len()).sum::<usize>();
                // Roblox can stop listing who is in each server; without tokens the sweep can't work.
                if pages >= 2 && occupied > 0 && tokens_listed == 0 {
                    return Ok(Found::NotFound(if session.is_some() {
                        format!("Roblox didn't list any players in {servers_seen} servers for this account, so @{name} can't be searched this way. Presence didn't show their server either.")
                    } else {
                        format!("Roblox doesn't list who is in each server to signed-out requests. Select an account with a working (not banned) session and search again for @{name}.")
                    }));
                }
            }
            let mut owner = std::collections::HashMap::new();
            let mut fresh = Vec::new();
            for s in &page.servers {
                for t in &s.player_tokens {
                    if seen.insert(t.clone()) {
                        owner.insert(t.clone(), s.clone());
                        fresh.push(t.clone());
                    }
                }
            }
            new_in_pass += fresh.len();
            for chunk in fresh.chunks(100) {
                let (a, batch) = (api.clone(), chunk.to_vec());
                let label = format!("Searching for @{name} · pass {pass} · {pages} pages · {servers_seen} servers · {players} players checked");
                let images = patient(this, cx, &label, move || {
                    let (a, chunk) = (a.clone(), batch.clone());
                    Box::pin(async move { a.token_headshots(&chunk).await })
                })
                .await?;
                players += chunk.len();
                if let Some((token, _)) = images.iter().find(|(_, url)| ram_core::roblox::image_key(url).as_deref() == Some(target.as_str())) {
                    if let Some(server) = owner.remove(token) {
                        return Ok(Found::Avatar(server));
                    }
                }
            }
            cursor = page.next_cursor.filter(|c| !c.is_empty());
            if cursor.is_none() || pages >= 1500 {
                break;
            }
            cx.background_executor().timer(Duration::from_millis(250)).await;
        }
        if new_in_pass == 0 {
            break;
        }
    }
    Ok(Found::NotFound(format!(
        "@{name} wasn't found in {servers_seen} public servers ({players} players checked). Roblox lists only some players per server, so they could still be in one; they may also be in a private or reserved server, or not in this game."
    )))
}

impl Render for Servers {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = h_flex()
            .gap_3()
            .px_2()
            .child(div().flex_1().child(kit::heading("SERVER ID")))
            .children(["PLAYING", "MAX", "PING", "FPS"].map(|h| div().w(px(70.)).child(kit::heading(h))));
        let rows = self.servers.iter().enumerate().map(|(i, s)| {
            h_flex()
                .id(("server", i))
                .gap_3()
                .px_2()
                .py_2()
                .text_sm()
                .when(self.selected == Some(i), |d| d.bg(c(theme::SELECTED)))
                .hover(|d| d.bg(c(theme::PANEL_ALT)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = Some(i);
                    cx.notify();
                }))
                .child(div().flex_1().child(s.id.clone()))
                .child(div().w(px(70.)).child(s.playing.to_string()))
                .child(div().w(px(70.)).child(s.max_players.to_string()))
                .child(div().w(px(70.)).child(s.ping.map(|p| p.to_string()).unwrap_or_default()))
                .child(div().w(px(70.)).child(s.fps.map(|f| format!("{f:.0}")).unwrap_or_default()))
        });
        let find_label = if self.searching { "Stop search" } else { "Find player" };
        kit::page()
            .child(
                kit::row()
                    .child(div().w(px(260.)).child(Input::new(&self.player)))
                    .child(Button::new("find").label(find_label).disabled(self.busy || self.searching && self.stop_search).on_click(cx.listener(|this, _, window, cx| this.find_player(window, cx))))
                    .child(kit::muted(if self.account.is_some() { "Uses the selected account to check presence first." } else { "Select an account first to also check presence." })),
            )
            .child(
                kit::row()
                    .child(Button::new("refresh").label("Refresh").disabled(self.busy || self.searching).on_click(cx.listener(|this, _, window, cx| this.load(false, window, cx))))
                    .child(Button::new("next").label("Next page").disabled(self.busy || self.searching || self.cursor.is_none()).on_click(cx.listener(|this, _, window, cx| this.load(true, window, cx))))
                    .child(Checkbox::new("smallest").label("Smallest servers first").checked(self.smallest).on_click(cx.listener(|this, v: &bool, _, cx| {
                        this.smallest = *v;
                        this.cursor = None;
                        cx.notify();
                    }))),
            )
            .child(kit::muted(self.status.clone()))
            .child(header)
            .child(div().id("servers").flex_1().min_h_0().overflow_y_scroll().children(rows))
            .child(footer().child(close_button()).child(Button::new("use").primary().label("Use selected server").on_click(cx.listener(|this, _, window, cx| {
                let Some(server) = this.selected.and_then(|i| this.servers.get(i)) else { return };
                let id = server.id.clone();
                if let Some(f) = this.on_select.take() {
                    f(id, window, cx);
                }
                window.remove_window();
            }))))
    }
}

pub fn servers(api: RobloxApi, manager: WeakEntity<Manager>, account: Option<Uuid>, place: i64, cx: &mut App, on_select: impl FnOnce(String, &mut Window, &mut App) + 'static) {
    kit::open(&format!("Public servers · Place {place}"), 860., 600., cx, move |window, cx| Servers {
        api,
        manager,
        account,
        player: cx.new(|cx| InputState::new(window, cx).placeholder("Player username")),
        searching: false,
        stop_search: false,
        place,
        servers: Vec::new(),
        selected: None,
        cursor: None,
        smallest: true,
        loaded_smallest: true,
        busy: false,
        status: "Refresh to fetch public servers from Roblox.".into(),
        on_select: Some(Box::new(on_select)),
    });
}

// ---- Game access results ---------------------------------------------------------------------

struct GameAccess {
    place: i64,
    rows: Vec<(String, String)>,
    running: bool,
    stop: bool,
    progress: SharedString,
}

impl Render for GameAccess {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows.iter().map(|(a, r)| h_flex().gap_3().py_2().border_b_1().border_color(c(theme::BORDER)).child(div().w(px(180.)).text_sm().child(a.clone())).child(div().flex_1().text_sm().child(r.clone())));
        let action = if self.running { "Stop after current" } else { "Close" };
        kit::page()
            .child(kit::title("Game access results"))
            .child(kit::muted(format!("Place {} · {} accounts", self.place, self.rows.len())))
            .child(div().id("rows").flex_1().min_h_0().overflow_y_scroll().children(rows))
            .child(h_flex().justify_between().child(kit::muted(self.progress.clone())).child(Button::new("action").label(action).disabled(self.stop && self.running).on_click(cx.listener(|this, _, window, cx| {
                if this.running {
                    this.stop = true;
                    this.progress = "Stopping after the current check…".into();
                    cx.notify();
                } else {
                    window.remove_window();
                }
            }))))
    }
}

pub fn game_access(m: WeakEntity<Manager>, place: i64, ids: Vec<Uuid>, cx: &mut App) {
    let names: Vec<String> = m.read_with(cx, |m, _| ids.iter().map(|id| m.state.account(*id).map(|a| format!("@{}", a.username)).unwrap_or_default()).collect()).unwrap_or_default();
    kit::open("Game access results", 1000., 650., cx, move |window, cx| {
        window.on_window_should_close(cx, |_, _| true);
        let total = ids.len();
        cx.spawn_in(window, async move |this, cx| {
            let mut checked = 0;
            let mut rate_limited = false;
            while checked < total {
                if this.read_with(cx, |v: &GameAccess, _| v.stop).unwrap_or(true) {
                    break;
                }
                let index = checked;
                checked += 1;
                let _ = this.update(cx, |v, cx| {
                    v.progress = format!("Checking {checked} of {total} accounts…").into();
                    v.rows[index].1 = "Checking…".into();
                    cx.notify();
                });
                let before = m.read_with(cx, |m, _| m.state.account(ids[index]).and_then(|a| a.moderation_checked_at)).ok().flatten();
                let result = match manager::check_game_access(m.clone(), ids[index], place, cx).await {
                    Ok(r) => r,
                    Err(e) => {
                        if e.status() == Some(429) {
                            rate_limited = true;
                            let _ = this.update(cx, |v, _| v.stop = true);
                        }
                        e.friendly()
                    }
                };
                let after = m.read_with(cx, |m, _| m.state.account(ids[index]).and_then(|a| a.moderation_checked_at)).ok().flatten();
                if before != after {
                    let _ = m.update(cx, |m, cx| {
                        let _ = m.save();
                        cx.notify();
                    });
                }
                let _ = this.update(cx, |v, cx| {
                    v.rows[index].1 = result;
                    cx.notify();
                });
                if checked < total {
                    cx.background_executor().timer(Duration::from_millis(650)).await;
                }
            }
            let _ = this.update(cx, |v, cx| {
                for row in v.rows.iter_mut().skip(checked) {
                    row.1 = if rate_limited { "Not checked · Roblox rate limited the batch".into() } else { "Not checked · stopped".into() };
                }
                let mut summary = format!("Checked {checked} of {total} accounts.");
                if rate_limited {
                    summary += " Roblox rate limited the batch.";
                }
                v.progress = summary.clone().into();
                v.running = false;
                let _ = m.update(cx, |m, cx| m.set_status(summary, cx));
                cx.notify();
            });
        })
        .detach();
        GameAccess { place, rows: names.into_iter().map(|n| (n, "Waiting".into())).collect(), running: true, stop: false, progress: "Checking game access…".into() }
    });
}

// ---- Settings --------------------------------------------------------------------------------

struct Settings {
    manager: WeakEntity<Manager>,
    automatic: bool,
    feedback: Option<SharedString>,
}

impl Render for Settings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        kit::page()
            .child(kit::title("Settings"))
            .child(Checkbox::new("automatic").label("Automatically install updates").checked(self.automatic).on_click(cx.listener(|this, v: &bool, _, cx| {
                this.automatic = *v;
                cx.notify();
            })))
            .child(kit::muted("Off by default. When enabled, verified updates download, install, and restart the manager automatically. Checks run at startup and every 30 minutes. Installation waits for login queues, browsers, and dialogs to close. Your account data stays in place."))
            .children(self.feedback.clone().map(kit::warning))
            .child(div().flex_1())
            .child(footer().child(close_button()).child(Button::new("save").primary().label("Save").on_click(cx.listener(|this, _, window, cx| {
                let enabled = this.automatic;
                let r = this
                    .manager
                    .update(cx, |m, cx| {
                        let previous = m.state.settings.automatic_updates;
                        m.state.settings.automatic_updates = enabled;
                        if let Err(e) = m.save() {
                            m.state.settings.automatic_updates = previous;
                            return Err(e);
                        }
                        m.set_status(if enabled { "Settings saved. Automatic updates enabled." } else { "Settings saved. Automatic updates disabled." }, cx);
                        if enabled {
                            m.update.paused = false;
                            m.update.last_check = None; // the 30-second tick checks right away
                        } else {
                            m.update.status = match &m.update.available {
                                None => "Automatic updates off. Use Check for updates anytime.".into(),
                                Some(u) => format!("Version {} available. Use View update to install.", u.manifest.version).into(),
                            };
                        }
                        Ok(())
                    })
                    .map_err(|_| Error::Canceled)
                    .and_then(|r| r);
                match r {
                    Ok(()) => window.remove_window(),
                    Err(e) => {
                        this.feedback = Some(e.friendly().into());
                        cx.notify();
                    }
                }
            }))))
    }
}

pub fn settings(manager: WeakEntity<Manager>, cx: &mut App) {
    let automatic = manager.read_with(cx, |m, _| m.state.settings.automatic_updates).unwrap_or(false);
    kit::open("Settings", 560., 330., cx, move |_, _| Settings { manager, automatic, feedback: None });
}

// ---- Vault security --------------------------------------------------------------------------

struct VaultSecurity {
    manager: WeakEntity<Manager>,
}

impl Render for VaultSecurity {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(m) = self.manager.upgrade() else { return kit::page() };
        let m = m.read(cx);
        let protected = m.vault.uses_master_password();
        let auth = &m.state.authentication;
        let protection = if protected { "Master password protection enabled · Portable vault" } else { "No master password (Not recommended) · Saved credentials are readable" };
        let status = if auth.enabled { format!("Enabled · {} recovery codes remaining", auth.recovery_hashes.len()) } else { "Disabled".into() };
        let manage = if auth.enabled { "Manage authenticator…" } else { "Set up authenticator…" };
        kit::page()
            .child(kit::title("Vault security"))
            .child(kit::text(protection))
            .child(div().child(Button::new("change").label("Change master password / protection").on_click(cx.listener(|this, _, _, cx| change_protection(this.manager.clone(), cx)))))
            .child(div().pt_4().text_lg().font_weight(FontWeight::SEMIBOLD).child("Authenticator-app 2FA"))
            .child(kit::text(status))
            .child(kit::text("Requires a master password. Adds an authenticator or recovery-code check when the app opens. Updates continue the session you already unlocked."))
            .child(kit::muted("This is a local app-unlock check. It does not add another layer of offline encryption: someone with your master password and the vault file can bypass the check using other software."))
            .child(div().child(Button::new("manage").label(manage).disabled(!protected).on_click(cx.listener(|this, _, _, cx| authenticator(this.manager.clone(), cx)))))
            .child(div().flex_1())
            .child(footer().child(Button::new("done").label("Done").on_click(|_, window, _| window.remove_window())))
    }
}

pub fn vault_security(manager: WeakEntity<Manager>, cx: &mut App) {
    kit::open("Vault security", 600., 520., cx, move |window, cx| {
        if let Some(m) = manager.upgrade() {
            cx.observe_in(&m, window, |_, _, _, cx| cx.notify()).detach();
        }
        VaultSecurity { manager }
    });
}

struct ChangeProtection {
    manager: WeakEntity<Manager>,
    current: Entity<InputState>,
    password: Entity<InputState>,
    confirm: Entity<InputState>,
    factor: Entity<InputState>,
    no_password: bool,
    acknowledge: bool,
    short: bool,
    feedback: Option<SharedString>,
}

impl Render for ChangeProtection {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(m) = self.manager.upgrade() else { return kit::page() };
        let (has_password, two_factor) = { let m = m.read(cx); (m.vault.uses_master_password(), m.state.authentication.enabled) };
        let plain = self.no_password;
        kit::page()
            .child(kit::title("Vault security"))
            .child(kit::muted("Your vault stays in Data beside the EXE. A master password protects saved accounts, passwords, and cookies when you copy the folder between PCs."))
            .when(has_password, |d| d.child(kit::field("Current master password", Input::new(&self.current).mask_toggle())))
            .child(
                Checkbox::new("no-password")
                    .label("No master password (Not recommended)")
                    .checked(plain)
                    .disabled(two_factor)
                    .on_click(cx.listener(|this, v: &bool, _, cx| {
                        this.no_password = *v;
                        cx.notify();
                    })),
            )
            .when(plain, |d| {
                d.child(kit::warning("Not recommended: saved passwords and cookies will be stored in readable form. Anyone with this folder can access your accounts. Opening the app will not ask for a password."))
                    .child(Checkbox::new("ack").label("I understand that anyone with this folder can read my saved passwords and cookies.").checked(self.acknowledge).on_click(cx.listener(|this, v: &bool, _, cx| {
                        this.acknowledge = *v;
                        cx.notify();
                    })))
            })
            .when(!plain, |d| {
                d.child(kit::field("New master password", Input::new(&self.password).mask_toggle()))
                    .when(self.short, |d| d.child(kit::warning("Not secure: short passwords are easier to guess. Use at least 12 characters for better protection.")))
                    .child(kit::field("Confirm master password", Input::new(&self.confirm).mask_toggle()))
                    .child(kit::muted("Keep this password safe. The app cannot recover it."))
            })
            .when(two_factor, |d| d.child(kit::field("Authenticator code or unused recovery code", Input::new(&self.factor))).child(kit::muted("Use a fresh six-digit code. A recovery code can only be used once.")))
            .children(self.feedback.clone().map(kit::warning))
            .child(div().flex_1())
            .child(footer().child(close_button()).child(Button::new("save").primary().label("Save").on_click(cx.listener(|this, _, window, cx| {
                let (current, password, confirm, factor) = (
                    this.current.read(cx).value().to_string(),
                    this.password.read(cx).value().to_string(),
                    this.confirm.read(cx).value().to_string(),
                    this.factor.read(cx).value().to_string(),
                );
                let plain = this.no_password;
                let ack = this.acknowledge;
                let r = (|| {
                    if plain && !ack {
                        return Err(Error::user("Confirm that you understand the risk of storing data without a master password."));
                    }
                    if !plain && password != confirm {
                        return Err(Error::user("The master passwords do not match."));
                    }
                    this.manager
                        .update(cx, |m, cx| {
                            let Manager { vault, state, .. } = m;
                            vault.change_protection(state, if plain { None } else { Some(password.as_str()) }, &current, &factor)?;
                            m.set_status("Vault protection updated.", cx);
                            cx.notify();
                            Ok(())
                        })
                        .map_err(|_| Error::Canceled)?
                })();
                match r {
                    Ok(()) => window.remove_window(),
                    Err(e) => {
                        this.feedback = Some(e.friendly().into());
                        this.factor.update(cx, |s, cx| s.set_value("", window, cx));
                        cx.notify();
                    }
                }
            }))))
    }
}

fn change_protection(manager: WeakEntity<Manager>, cx: &mut App) {
    kit::open("Change vault protection", 560., 620., cx, move |window, cx| {
        let password = masked(window, cx, "New master password");
        let sub = cx.subscribe_in(&password, window, |this: &mut ChangeProtection, input, e, _, cx| {
            if let InputEvent::Change = e {
                let n = input.read(cx).value().chars().count();
                this.short = n > 0 && n < 12;
                cx.notify();
            }
        });
        std::mem::forget(sub);
        ChangeProtection {
            manager,
            current: masked(window, cx, "Current master password"),
            password,
            confirm: masked(window, cx, "Confirm master password"),
            factor: masked(window, cx, "123456 or recovery code"),
            no_password: false,
            acknowledge: false,
            short: false,
            feedback: None,
        }
    });
}

struct Authenticator {
    manager: WeakEntity<Manager>,
    enabled: bool,
    secret: String,
    qr: Vec<Vec<bool>>,
    password: Entity<InputState>,
    code: Entity<InputState>,
    feedback: Option<SharedString>,
    recovery: Option<Vec<String>>,
    saved: bool,
}

impl Authenticator {
    fn qr_element(&self) -> impl IntoElement {
        let cell = px(4.);
        v_flex().bg(gpui_kit::white()).p_2().children(self.qr.iter().map(|row| h_flex().children(row.iter().map(|dark| div().size(cell).when(*dark, |d| d.bg(gpui_kit::black()))))))
    }
}

impl Render for Authenticator {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = if self.enabled { "Manage authenticator" } else { "Set up authenticator" };
        if let Some(codes) = &self.recovery {
            return kit::page()
                .child(kit::title(title))
                .child(kit::text("2FA is enabled. Save these recovery codes somewhere separate from the vault. Each works once. The app will not show them again; generating new codes invalidates all previous codes."))
                .child(kit::panel().child(div().font_family("Consolas").text_base().child(codes.join("\n"))))
                .child(Checkbox::new("saved").label("I saved my recovery codes somewhere safe.").checked(self.saved).on_click(cx.listener(|this, v: &bool, _, cx| {
                    this.saved = *v;
                    cx.notify();
                })))
                .child(footer().child(Button::new("done").primary().label("Done").disabled(!self.saved).on_click(|_, window, _| window.remove_window())));
        }
        kit::page()
            .child(kit::title(title))
            .when(!self.enabled, |d| {
                d.child(kit::text("Scan this QR code with your authenticator app, or enter the setup key manually."))
                    .child(
                        h_flex()
                            .gap_4()
                            .items_start()
                            .child(self.qr_element())
                            .child(v_flex().gap_2().child(kit::text("Manual setup key")).child(div().font_family("Consolas").text_sm().child(self.secret.clone())).child(kit::muted("Roblox Account Manager · Local vault\nTime-based (TOTP), SHA1\n6 digits · 30 seconds"))),
                    )
                    .child(kit::muted("Generated offline. Keep the QR code and setup key private."))
            })
            .child(kit::field("Current master password", Input::new(&self.password).mask_toggle()))
            .child(kit::field(if self.enabled { "Fresh authenticator code or unused recovery code" } else { "Current six-digit authenticator code" }, Input::new(&self.code)))
            .children(self.feedback.clone().map(kit::warning))
            .child(div().flex_1())
            .child(
                footer()
                    .child(close_button())
                    .when(self.enabled, |d| {
                        d.child(Button::new("disable").label("Disable 2FA").on_click(cx.listener(|this, _, window, cx| {
                            let (p, c) = (this.password.read(cx).value().to_string(), this.code.read(cx).value().to_string());
                            let r = this.manager.update(cx, |m, cx| {
                                let Manager { vault, state, .. } = m;
                                let r = vault.disable_authenticator(state, &p, &c);
                                cx.notify();
                                r
                            });
                            match r.map_err(|_| Error::Canceled).and_then(|r| r) {
                                Ok(()) => window.remove_window(),
                                Err(e) => {
                                    this.feedback = Some(e.friendly().into());
                                    this.code.update(cx, |s, cx| s.set_value("", window, cx));
                                    cx.notify();
                                }
                            }
                        })))
                    })
                    .child(Button::new("primary").primary().label(if self.enabled { "New recovery codes" } else { "Enable 2FA" }).on_click(cx.listener(|this, _, window, cx| {
                        let (p, c) = (this.password.read(cx).value().to_string(), this.code.read(cx).value().to_string());
                        let (enabled, secret) = (this.enabled, this.secret.clone());
                        let r = this.manager.update(cx, |m, cx| {
                            let Manager { vault, state, .. } = m;
                            let r = if enabled { vault.regenerate_recovery_codes(state, &p, &c) } else { vault.enable_authenticator(state, &p, &secret, &c) };
                            cx.notify();
                            r
                        });
                        match r.map_err(|_| Error::Canceled).and_then(|r| r) {
                            Ok(codes) => {
                                this.password.update(cx, |s, cx| s.set_value("", window, cx));
                                this.code.update(cx, |s, cx| s.set_value("", window, cx));
                                this.secret.clear();
                                this.qr.clear();
                                this.feedback = None;
                                this.recovery = Some(codes);
                            }
                            Err(e) => {
                                this.feedback = Some(e.friendly().into());
                                this.code.update(cx, |s, cx| s.set_value("", window, cx));
                            }
                        }
                        cx.notify();
                    }))),
            )
    }
}

fn qr_modules(data: &str) -> Vec<Vec<bool>> {
    let Ok(code) = qrcode::QrCode::with_error_correction_level(data.as_bytes(), qrcode::EcLevel::M) else { return Vec::new() };
    let width = code.width();
    let colors = code.to_colors();
    let quiet = 2;
    let size = width + quiet * 2;
    (0..size)
        .map(|y| {
            (0..size)
                .map(|x| {
                    let (cx, cy) = (x as isize - quiet as isize, y as isize - quiet as isize);
                    cx >= 0 && cy >= 0 && (cx as usize) < width && (cy as usize) < width && colors[cy as usize * width + cx as usize] == qrcode::Color::Dark
                })
                .collect()
        })
        .collect()
}

fn authenticator(manager: WeakEntity<Manager>, cx: &mut App) {
    let enabled = manager.read_with(cx, |m, _| m.state.authentication.enabled).unwrap_or(false);
    let secret = if enabled { String::new() } else { totp::new_secret() };
    let qr = if enabled { Vec::new() } else { qr_modules(&totp::provisioning_uri(&secret, "Local vault")) };
    kit::open("Authenticator-app 2FA", 600., if enabled { 420. } else { 720. }, cx, move |window, cx| Authenticator {
        manager,
        enabled,
        secret,
        qr,
        password: masked(window, cx, "Current master password"),
        code: cx.new(|cx| InputState::new(window, cx).placeholder("123456")),
        feedback: None,
        recovery: None,
        saved: false,
    });
}

// ---- Data & backups --------------------------------------------------------------------------

struct Data {
    manager: WeakEntity<Manager>,
    root: String,
    password: Entity<InputState>,
    short: bool,
    feedback: Option<SharedString>,
    _sub: Subscription,
}

fn pick_file(save: bool) -> Result<Option<std::path::PathBuf>> {
    #[cfg(windows)]
    {
        let dialog = rfd::FileDialog::new().add_filter("Encrypted layout", &["ramlayout"]);
        Ok(if save { dialog.set_file_name(format!("roblox-layout-{}.ramlayout", chrono::Local::now().format("%Y-%m-%d"))).save_file() } else { dialog.pick_file() })
    }
    #[cfg(not(windows))]
    {
        let _ = save;
        Err(Error::user("File dialogs are only available on Windows."))
    }
}

/// Merges a restored layout: imported accounts get fresh ids and must sign in again.
fn merge_layout(m: &mut Manager, restored: AppState) -> Result<()> {
    let mut merged = m.state.clone();
    for mut a in restored.accounts {
        if a.user_id > 0 && merged.accounts.iter().any(|e| e.user_id == a.user_id) {
            continue;
        }
        a.id = Uuid::new_v4();
        a.runtime.session_status = "Sign in required".into();
        merged.accounts.push(a);
    }
    for game in restored.favorites {
        if !merged.favorites.iter().any(|g| g.target == game.target && g.job == game.job) {
            merged.favorites.push(game);
        }
    }
    m.vault.save(&mut merged)?;
    m.state.accounts = merged.accounts;
    m.state.favorites = merged.favorites;
    m.state.version = merged.version;
    Ok(())
}

impl Render for Data {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        kit::page()
            .child(kit::title("Your portable vault"))
            .child(kit::muted(self.root.clone()))
            .child(kit::text("Encrypted layout backups contain account labels, groups, notes, and game links. Browser sessions and passwords are not included. Restored accounts need to sign in again."))
            .child(kit::field("Backup password · 12+ characters recommended", Input::new(&self.password).mask_toggle()))
            .when(self.short, |d| d.child(kit::warning("Not secure: short passwords are easier to guess. Use at least 12 characters for better protection.")))
            .child(
                kit::row()
                    .child(Button::new("export").primary().label("Export layout").on_click(cx.listener(|this, _, window, cx| {
                        let password = this.password.read(cx).value().to_string();
                        let r = (|| {
                            if password.is_empty() {
                                return Err(Error::user("Enter a backup password."));
                            }
                            let Some(file) = pick_file(true)? else { return Ok(None) };
                            let state = this.manager.read_with(cx, |m, _| m.state.clone()).map_err(|_| Error::Canceled)?;
                            vault::export_layout(&file, &state, &password)?;
                            Ok(Some("Encrypted layout saved. Keep its password somewhere safe."))
                        })();
                        this.finish(r, window, cx);
                    })))
                    .child(Button::new("import").label("Import layout").on_click(cx.listener(|this, _, window, cx| {
                        let password = this.password.read(cx).value().to_string();
                        let r = (|| {
                            let Some(file) = pick_file(false)? else { return Ok(None) };
                            let imported = vault::import_layout(&file, &password)?;
                            this.manager
                                .update(cx, |m, cx| {
                                    merge_layout(m, imported)?;
                                    m.set_status("Layout restored. Sign in to each imported account to reconnect its session.", cx);
                                    Ok::<_, Error>(())
                                })
                                .map_err(|_| Error::Canceled)??;
                            Ok(Some("Layout merged. Existing accounts were kept; imported sessions require a fresh login."))
                        })();
                        this.finish(r, window, cx);
                    }))),
            )
            .children(self.feedback.clone().map(kit::text))
            .child(div().flex_1())
            .child(footer().child(Button::new("done").label("Done").on_click(|_, window, _| window.remove_window())))
    }
}

impl Data {
    fn finish(&mut self, r: Result<Option<&'static str>>, window: &mut Window, cx: &mut Context<Self>) {
        match r {
            Ok(Some(message)) => {
                self.password.update(cx, |s, cx| s.set_value("", window, cx));
                self.feedback = Some(message.into());
            }
            Ok(None) => {}
            Err(e) => self.feedback = Some(e.friendly().into()),
        }
        cx.notify();
    }
}

pub fn data_backups(manager: WeakEntity<Manager>, cx: &mut App) {
    let root = manager.read_with(cx, |m, _| m.vault.root().display().to_string()).unwrap_or_default();
    kit::open("Local data & backups", 580., 470., cx, move |window, cx| {
        let password = masked(window, cx, "Backup password");
        let sub = cx.subscribe_in(&password, window, |this: &mut Data, input, e, _, cx| {
            if let InputEvent::Change = e {
                let n = input.read(cx).value().chars().count();
                this.short = n > 0 && n < 12;
                cx.notify();
            }
        });
        Data { manager, root, password, short: false, feedback: None, _sub: sub }
    });
}

// ---- About / update review -------------------------------------------------------------------

pub fn about(cx: &mut App) {
    dialogs::message(
        "About",
        format!(
            "Roblox Account Manager · Portable {}\n\n• Single and bulk sign-in queues\n• Optional master-password protection and authenticator unlock checks\n• Session, age-group and ban checks\n• Optional read-only Gmail connection for Roblox verification\n• Publisher-signed updates\n• No remote control server, telemetry or plugins\n\nRemaining verification steps stay in Roblox's visible browser. Layout exports exclude passwords, cookies and Google access. Software running as your Windows user may access unlocked data.\n\nGPL-3.0-only. Source and attribution are included with the release. See LICENSE, NOTICE.md and README.md in Docs.",
            ram_core::update::current_version()
        ),
        cx,
    );
}

struct UpdateReview {
    update: SignedUpdate,
    /// Starts the install. It gets no window: the review window closes first, so work tied to it
    /// would lose its window before the app can restart.
    on_install: Option<Box<dyn FnOnce(&mut App)>>,
}

impl Render for UpdateReview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = &self.update.manifest;
        let notes = if self.update.release_notes.trim().is_empty() { "No release log was provided for this version.".to_string() } else { self.update.release_notes.clone() };
        kit::page()
            .child(kit::title("What's new"))
            .child(kit::text(format!("Version {} → {} · {:.1} MB", ram_core::update::current_version(), m.version, m.size as f64 / 1024. / 1024.)))
            .child(kit::muted("Review the release log below. Installing preserves your Data folder and restarts the app."))
            // Release text is displayed literally: no HTML, scripts, images or remote content.
            .child(kit::panel().id("notes").flex_1().min_h_0().overflow_y_scroll().child(kit::text(notes)))
            .child(footer().child(close_button()).child(Button::new("install").primary().label("Install update & restart").on_click(cx.listener(|this, _, window, cx| {
                if let Some(f) = this.on_install.take() {
                    window.remove_window();
                    f(cx);
                }
            }))))
    }
}

pub fn update_review(update: SignedUpdate, cx: &mut App, on_install: impl FnOnce(&mut App) + 'static) {
    let title = format!("What's new · Version {}", update.manifest.version);
    kit::open(&title, 800., 680., cx, move |_, _| UpdateReview { update, on_install: Some(Box::new(on_install)) });
}
