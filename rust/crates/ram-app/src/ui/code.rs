//! Browser code window (BrowserCodeWindow): edit JavaScript, then run it once per selected account
//! (or once in a fresh guest browser when nothing is selected).

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_component::{h_flex, v_flex, Disableable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ram_core::code::{self, CodeRequest, Outcome};
use ram_core::{target, Error, Result};
use uuid::Uuid;

use crate::browser;
use crate::manager::Manager;
use crate::theme::{self, c};
use crate::ui::kit;

struct Row {
    account: Option<Uuid>,
    label: String,
    result: SharedString,
    message: SharedString,
}

pub struct CodeWindow {
    manager: WeakEntity<Manager>,
    rows: Vec<Row>,
    url: Entity<InputState>,
    minutes: Entity<InputState>,
    group: Entity<InputState>,
    editor: Entity<EditorState>,
    confirm_group: bool,
    group_example: bool,
    show_examples: bool,
    show_docs: bool,
    running: bool,
    stop: Option<Rc<Cell<bool>>>,
    feedback: SharedString,
}

const DOCS: &[(&str, &str)] = &[
    ("ram.account", "{userId, username} of the selected account, or null in a guest browser."),
    ("ram.status(text)", "Shows a status line in the browser and in this window."),
    ("ram.done()", "Closes this browser and moves to the next account (after membership confirmation, if enabled)."),
    ("ram.stop(text)", "Closes this browser and stops the queue."),
    ("ram.sleep(ms)", "Waits up to 5 minutes. Rejects when the run stops."),
    ("ram.signal", "AbortSignal that fires when the run stops. Pass it to fetch()."),
    ("ram.addAccount(password?)", "Saves the browser's current signed-in Roblox session to the vault, after the manager verifies it with Roblox. Resolves to {userId, username}."),
    ("ram.email.list()", "Connected Gmail mailboxes: {id, address, automaticLoginCodes}. No tokens or mail."),
    ("ram.email.waitForCode({mailbox, username?, timeoutSeconds?})", "Waits for one fresh, authenticated Roblox email 2FA code for this account. Resolves to {code, receivedAt}."),
    ("ram.email.linkAndVerify({mailbox, address?, displayEmail?, replaceExisting?})", "Sets the email on the saved Roblox account and opens the fresh verification link in a private browser. Resolves to {verified, address, username}."),
    ("ram.createAccount", "Not available in this version."),
];

impl CodeWindow {
    fn guest(&self) -> bool {
        self.rows.first().is_some_and(|r| r.account.is_none())
    }

    fn set_code(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = text.to_string();
        self.editor.update(cx, |e, cx| e.set_value(text, window, cx));
    }

    fn validate(&self, cx: &mut Context<Self>) -> Result<CodeRequest> {
        let blocked = self
            .manager
            .read_with(cx, |m, _| {
                if m.busy || m.closing || m.login_running {
                    Some("Finish the current account operation first.")
                } else if self.rows.iter().any(|r| r.account.is_some_and(|id| m.state.account(id).is_none())) {
                    Some("The selected accounts changed. Close this editor and select them again.")
                } else {
                    None
                }
            })
            .map_err(|_| Error::Canceled)?;
        if let Some(message) = blocked {
            return Err(Error::user(message));
        }
        let minutes: u64 = self.minutes.read(cx).value().trim().parse().ok().filter(|m| (1..=120).contains(m)).ok_or_else(|| Error::user("Enter a timeout from 1 to 120 minutes."))?;
        let code_text = self.editor.read(cx).value().to_string();
        let confirm_group = if self.confirm_group { Some(target::parse_group(&self.group.read(cx).value())?) } else { None };
        let request = CodeRequest { url: self.url.read(cx).value().trim().to_string(), code: code_text.clone(), timeout: Duration::from_secs(minutes * 60), confirm_group, guest: self.guest() }.validate()?;
        if self.group_example {
            let Some(Some(example)) = code::example_group_id(&code_text) else {
                return Err(Error::user("Set a valid groupId in the example code before running."));
            };
            if request.confirm_group != Some(example) {
                return Err(Error::user("The code groupId and membership confirmation must match."));
            }
        }
        Ok(request)
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let request = match self.validate(cx) {
            Ok(r) => r,
            Err(e) => {
                self.feedback = e.friendly().into();
                return cx.notify();
            }
        };
        let stop = Rc::new(Cell::new(false));
        self.stop = Some(stop.clone());
        self.running = true;
        for row in &mut self.rows {
            row.result = "Queued".into();
            row.message = "".into();
        }
        let _ = self.manager.update(cx, |m, cx| {
            m.code_running = true;
            m.code_stop = Some(stop.clone());
            cx.notify();
        });
        cx.notify();
        let manager = self.manager.clone();
        let total = self.rows.len();
        cx.spawn(async move |this, cx| {
            let mut completed = 0;
            let mut ran = 0;
            for index in 0..total {
                if stop.get() {
                    break;
                }
                let Ok(account) = this.update(cx, |v, cx| {
                    v.rows[index].result = "Running".into();
                    v.rows[index].message = "Opening account browser…".into();
                    cx.notify();
                    v.rows[index].account
                }) else {
                    break;
                };
                let view = this.clone();
                let progress = move |message: String, cx: &mut AsyncApp| {
                    let _ = view.update(cx, |v, cx| {
                        v.feedback = format!("{}: {message}", v.rows[index].label).into();
                        v.rows[index].message = message.into();
                        cx.notify();
                    });
                };
                let (outcome, message) = browser::run_code(manager.clone(), account, &request, stop.clone(), &progress, cx).await;
                ran += 1;
                let _ = this.update(cx, |v, cx| {
                    v.rows[index].result = outcome.label().into();
                    v.rows[index].message = message.into();
                    cx.notify();
                });
                if outcome != Outcome::Completed {
                    break;
                }
                completed += 1;
                if index + 1 < total {
                    let until = std::time::Instant::now() + Duration::from_millis(1500);
                    while std::time::Instant::now() < until && !stop.get() {
                        cx.background_executor().timer(Duration::from_millis(100)).await;
                    }
                }
            }
            let finished = ran == total && completed == total;
            let _ = manager.update(cx, |m, cx| {
                m.code_running = false;
                m.code_stop = None;
                cx.notify();
            });
            let _ = this.update(cx, |v, cx| {
                for row in v.rows.iter_mut().filter(|r| r.result.as_ref() == "Queued") {
                    row.result = "Not run".into();
                }
                v.feedback = format!("{completed}/{total} completed. {}", if finished { "Queue finished." } else { "Queue stopped; remaining accounts were not run." }).into();
                v.running = false;
                v.stop = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn stop_queue(&mut self, cx: &mut Context<Self>) {
        if let Some(stop) = &self.stop {
            stop.set(true);
            self.feedback = "Stopping the current browser and queue…".into();
            cx.notify();
        }
    }

    fn render_examples(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let guest = self.guest();
        let running = self.running;
        let items = code::examples().into_iter().enumerate().filter(|(_, e)| !(guest && e.requires_account) && !(!guest && e.guest_only)).map(|(i, e)| {
            let code_text = e.code.clone();
            let group = e.group;
            h_flex()
                .gap_3()
                .py_2()
                .border_b_1()
                .border_color(c(theme::BORDER))
                .child(v_flex().flex_1().min_w_0().child(kit::text(e.name)).child(kit::muted(e.description)))
                .child(Button::new(("use", i)).label("Use").disabled(running).on_click(cx.listener(move |this, _, window, cx| {
                    if this.running {
                        return;
                    }
                    this.set_code(&code_text, window, cx);
                    this.group_example = group;
                    this.confirm_group = group;
                    if group {
                        this.group.update(cx, |g, cx| g.set_value("", window, cx));
                    }
                    this.show_examples = false;
                    this.feedback = "Example copied into the editor. Review its settings before running; nothing has run yet.".into();
                    cx.notify();
                })))
        });
        kit::panel().child(kit::heading("EXAMPLES")).children(items)
    }

    fn render_docs(&self) -> impl IntoElement {
        kit::panel().child(kit::heading("JAVASCRIPT API")).children(DOCS.iter().map(|(name, text)| h_flex().gap_3().child(div().w(px(300.)).text_sm().font_family("Consolas").child(*name)).child(div().flex_1().text_sm().text_color(c(theme::MUTED)).child(*text))))
    }
}

impl Render for CodeWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let guest = self.guest();
        let running = self.running;
        let heading = if guest { "JavaScript · Guest browser".to_string() } else { format!("JavaScript · {} selected account(s)", self.rows.len()) };
        let rows = self.rows.iter().map(|r| {
            h_flex()
                .gap_3()
                .py_2()
                .border_b_1()
                .border_color(c(theme::BORDER))
                .child(div().w(px(160.)).text_sm().child(r.label.clone()))
                .child(div().w(px(100.)).text_sm().child(r.result.clone()))
                .child(div().flex_1().text_sm().text_color(c(theme::MUTED)).child(r.message.clone()))
        });
        kit::page()
            .child(
                h_flex()
                    .justify_between()
                    .child(kit::title(heading))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Button::new("docs").label("JS docs").on_click(cx.listener(|this, _, _, cx| {
                                this.show_docs = !this.show_docs;
                                this.show_examples = false;
                                cx.notify();
                            })))
                            .child(Button::new("examples").label("Examples").on_click(cx.listener(|this, _, _, cx| {
                                this.show_examples = !this.show_examples;
                                this.show_docs = false;
                                cx.notify();
                            }))),
                    ),
            )
            .child(kit::muted("ram.done() closes the current browser and advances. ram.stop() closes it and stops the queue. Closing a browser also stops the queue."))
            .child(h_flex().gap_3().child(div().flex_1().child(kit::field("Starting Roblox URL", Input::new(&self.url).disabled(running)))).child(div().w(px(200.)).child(kit::field("Timeout per account (minutes)", Input::new(&self.minutes).disabled(running)))))
            .when(self.show_examples, |d| d.child(self.render_examples(cx)))
            .when(self.show_docs, |d| d.child(self.render_docs()))
            .child(div().flex_1().min_h(px(220.)).child(Editor::new(&self.editor).h_full().readonly(running)))
            .when(!guest, |d| {
                d.child(
                    v_flex()
                        .gap_1()
                        .child(Checkbox::new("confirm").label("Confirm actual membership in this group before advancing").checked(self.confirm_group).disabled(running).on_click(cx.listener(|this, v: &bool, _, cx| {
                            this.confirm_group = *v;
                            cx.notify();
                        })))
                        .child(kit::field("Group/community ID or link · optional membership confirmation", Input::new(&self.group).disabled(running || !self.confirm_group))),
                )
            })
            .child(div().id("results").h(px(150.)).flex_shrink_0().overflow_y_scroll().border_1().border_color(c(theme::BORDER)).rounded_md().px_3().children(rows))
            .child(
                h_flex()
                    .gap_3()
                    .child(div().flex_1().child(kit::muted(self.feedback.clone())))
                    .child(Button::new("start").primary().label(if guest { "Run in guest browser" } else { "Run on selected accounts" }).disabled(running).on_click(cx.listener(|this, _, _, cx| this.start(cx))))
                    .child(Button::new("stop").label("Stop queue").disabled(!running).on_click(cx.listener(|this, _, _, cx| this.stop_queue(cx)))),
            )
    }
}

/// Opens the editor for the selected accounts, or brings the open one to the front.
pub fn open(manager: WeakEntity<Manager>, selected: Vec<Uuid>, cx: &mut App) {
    if let Some(window) = manager.read_with(cx, |m, _| m.code_window).ok().flatten() {
        if window.update(cx, |_, w, _| w.activate_window()).is_ok() {
            return;
        }
    }
    let rows: Vec<Row> = manager
        .read_with(cx, |m, _| {
            selected.iter().filter_map(|id| m.state.account(*id)).map(|a| Row { account: Some(a.id), label: format!("@{}", a.username), result: "Queued".into(), message: "".into() }).collect()
        })
        .unwrap_or_default();
    let guest = rows.is_empty();
    let rows = if guest { vec![Row { account: None, label: "Guest browser".into(), result: "Queued".into(), message: "".into() }] } else { rows };
    let title = if guest { "Open browser with code · Guest browser".to_string() } else { format!("Open browser with code · {} selected accounts", rows.len()) };
    let options = kit::window_options(&title, 1000., 900., cx);
    let m = manager.clone();
    let task = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| {
            let url = cx.new(|cx| InputState::new(window, cx).default_value(browser::HOME));
            let minutes = cx.new(|cx| InputState::new(window, cx).default_value("10"));
            let group = cx.new(|cx| InputState::new(window, cx).placeholder("Group/community ID or link"));
            let editor = cx.new(|cx| EditorState::new(window, cx).language("javascript").default_value(if guest { code::GUEST_STARTER } else { code::STARTER }));
            cx.subscribe(&editor, |this: &mut CodeWindow, editor, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change) && this.group_example && code::example_group_id(&editor.read(cx).value()).is_none() {
                    this.group_example = false;
                }
            })
            .detach();
            // Closing the editor stops the queue (and its browser).
            window.on_window_should_close(cx, |_, cx| {
                let _ = cx;
                true
            });
            let manager = m.clone();
            cx.on_release(move |this: &mut CodeWindow, cx| {
                if let Some(stop) = &this.stop {
                    stop.set(true);
                }
                let _ = manager.update(cx, |m, _| m.code_window = None);
            })
            .detach();
            CodeWindow {
                manager: m,
                rows,
                url,
                minutes,
                group,
                editor,
                confirm_group: false,
                group_example: false,
                show_examples: false,
                show_docs: false,
                running: false,
                stop: None,
                feedback: if guest {
                    "Fresh private guest session. ram.account is null. Saved accounts are not restored. ram.addAccount() saves only when your code explicitly calls it.".into()
                } else {
                    "Ready. Code runs with the selected Roblox session's permissions. Run code you trust.".into()
                },
            }
        })
    });
    cx.spawn(async move |cx| {
        if let Ok((window, _)) = task.await {
            let _ = manager.update(cx, |m, _| m.code_window = Some(window));
        }
    })
    .detach();
}
