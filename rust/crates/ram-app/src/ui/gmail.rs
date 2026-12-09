//! Gmail connections window (GmailWindow): import the Google Desktop client, connect mailboxes,
//! toggle automatic email 2FA codes and associate selected accounts with a mailbox locally.

use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::{h_flex, v_flex, Disableable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ram_core::{Error, Result};
use uuid::Uuid;

use crate::gmail;
use crate::manager::Manager;
use crate::theme::{self, c};
use crate::ui::kit;

struct GmailWindow {
    manager: WeakEntity<Manager>,
    selected_accounts: Vec<Uuid>,
    mailbox: Option<Uuid>,
    address: Entity<InputState>,
    busy: bool,
    feedback: SharedString,
}

fn pick_client() -> Result<Option<std::path::PathBuf>> {
    #[cfg(windows)]
    {
        Ok(rfd::FileDialog::new().add_filter("Google Desktop client JSON", &["json"]).pick_file())
    }
    #[cfg(not(windows))]
    {
        Err(Error::user("File dialogs are only available on Windows."))
    }
}

impl GmailWindow {
    fn selected(&self, cx: &App) -> Result<ram_core::models::GmailConnection> {
        let id = self.mailbox.ok_or_else(|| Error::user("Select a connected mailbox first."))?;
        self.manager.read_with(cx, |m, _| m.state.gmail.connections.iter().find(|c| c.id == id).cloned()).ok().flatten().ok_or_else(|| Error::user("Select a connected mailbox first."))
    }

    fn finish(&mut self, result: Result<String>, cx: &mut Context<Self>) {
        self.busy = false;
        self.feedback = match result {
            Ok(m) => m.into(),
            Err(Error::Canceled) => "Gmail operation canceled.".into(),
            Err(e) => e.friendly().into(),
        };
        let first = self.manager.read_with(cx, |m, _| m.state.gmail.connections.first().map(|c| c.id)).ok().flatten();
        let exists = self.mailbox.is_some_and(|id| self.manager.read_with(cx, |m, _| m.state.gmail.connections.iter().any(|c| c.id == id)).unwrap_or(false));
        if !exists {
            self.mailbox = first;
        }
        cx.notify();
    }

    fn local(&mut self, f: impl FnOnce(&mut Manager, &mut Self, &App) -> Result<String>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(manager) = self.manager.upgrade() else { return };
        let result = manager.update(cx, |m, cx| {
            let r = f(m, self, cx);
            cx.notify();
            r
        });
        self.finish(result, cx);
    }

    fn import(&mut self, cx: &mut Context<Self>) {
        self.local(
            |m, _, _| {
                let Some(path) = pick_client()? else { return Ok("No file chosen.".into()) };
                if std::fs::metadata(&path)?.len() > 16000 {
                    return Err(Error::user("The Google client file is too large."));
                }
                gmail::import_client(m, &std::fs::read_to_string(&path)?)?;
                Ok("Client imported. Connect Gmail to grant read-only access.".into())
            },
            cx,
        );
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.feedback = "Complete Google sign-in in your normal browser. No hosted server is needed.".into();
        cx.notify();
        let manager = self.manager.clone();
        cx.spawn(async move |this, cx| {
            let result = gmail::connect(manager, cx).await.map(|address| format!("Connected {address}."));
            let _ = this.update(cx, |v, cx| {
                if v.mailbox.is_none() {
                    v.mailbox = v.manager.read_with(cx, |m, _| m.state.gmail.connections.last().map(|c| c.id)).ok().flatten();
                }
                v.finish(result, cx)
            });
        })
        .detach();
    }

    fn test(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let connection = match self.selected(cx) {
            Ok(c) => c,
            Err(e) => return self.finish(Err(e), cx),
        };
        self.busy = true;
        self.feedback = "Checking the Gmail connection…".into();
        cx.notify();
        let manager = self.manager.clone();
        cx.spawn(async move |this, cx| {
            let result = gmail::test(manager, connection.id, cx).await.map(|_| "Gmail connection is valid.".to_string());
            let _ = this.update(cx, |v, cx| v.finish(result, cx));
        })
        .detach();
    }
}

impl Render for GmailWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(manager) = self.manager.upgrade() else { return kit::page() };
        let m = manager.read(cx);
        let busy = self.busy;
        let unprotected = !m.vault.uses_master_password();
        let client_status = if m.state.gmail.client.client_id.is_empty() { "No Desktop client imported." } else { "Desktop client configured." };
        let selected = self.mailbox;
        let auto = selected.and_then(|id| m.state.gmail.connections.iter().find(|c| c.id == id)).map(|c| c.automatic_login_codes);
        let rows: Vec<_> = m
            .state
            .gmail
            .connections
            .iter()
            .map(|conn| {
                let id = conn.id;
                h_flex()
                    .id(SharedString::from(format!("mailbox-{id}")))
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected == Some(id), |d| d.bg(c(theme::SELECTED)))
                    .child(div().flex_1().text_sm().child(conn.address.clone()))
                    .child(div().w(px(160.)).text_sm().text_color(c(theme::MUTED)).child(if conn.automatic_login_codes { "Auto login codes: on" } else { "Auto login codes: off" }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.mailbox = Some(id);
                        cx.notify();
                    }))
            })
            .collect();
        let associations: Vec<String> = self.selected_accounts.iter().filter_map(|id| m.state.account(*id)).map(|a| format!("@{} · {}", a.username, a.email_label())).collect();
        let has_selection = !self.selected_accounts.is_empty();
        kit::page()
            .child(
                div()
                    .id("gmail-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .gap_3()
                            .child(kit::title("Gmail · Google sign-in"))
                            .child(kit::muted("Google grants read-only mailbox access. This app queries Roblox verification mail only. Connections and refresh tokens stay in your portable vault; your Google password is never entered here."))
                            .when(unprotected, |d| d.child(kit::warning("No master password · Not recommended. Google refresh tokens will be readable in this unprotected Data folder. Enable vault protection before connecting if you want them encrypted.")))
                            .child(kit::panel().child(div().text_sm().text_color(c(theme::MUTED)).whitespace_normal().child(ram_core::gmail::SETUP_GUIDE)))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(Button::new("import").label("Import Desktop client JSON…").disabled(busy).on_click(cx.listener(|this, _, _, cx| this.import(cx))))
                                    .child(Button::new("console").label("Google Cloud setup").on_click(|_, _, _| {
                                        let _ = open::that_detached("https://console.cloud.google.com/apis/library/gmail.googleapis.com");
                                    }))
                                    .child(Button::new("grants").label("Google app permissions").on_click(|_, _, _| {
                                        let _ = open::that_detached("https://myaccount.google.com/connections");
                                    })),
                            )
                            .child(kit::text(client_status))
                            .child(kit::heading("CONNECTED MAILBOXES"))
                            .child(kit::panel().min_h(px(80.)).when(rows.is_empty(), |d| d.child(kit::muted("No Gmail mailbox connected."))).children(rows))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(Button::new("connect").primary().label("Connect Gmail").loading(busy).disabled(busy).on_click(cx.listener(|this, _, _, cx| this.connect(cx))))
                                    .child(Button::new("test").label("Test selected").disabled(busy || selected.is_none()).on_click(cx.listener(|this, _, _, cx| this.test(cx))))
                                    .child(Button::new("remove").label("Disconnect locally").disabled(busy || selected.is_none()).on_click(cx.listener(|this, _, _, cx| {
                                        this.local(
                                            |m, v, cx| {
                                                let c = v.selected(cx)?;
                                                gmail::remove(m, c.id)?;
                                                Ok("Disconnected locally. You can also revoke access under Google app permissions.".into())
                                            },
                                            cx,
                                        )
                                    }))),
                            )
                            .child(
                                Checkbox::new("auto")
                                    .label("Automatically retrieve and fill Roblox email 2FA during account sign-in")
                                    .checked(auto.unwrap_or(false))
                                    .disabled(busy || auto.is_none())
                                    .on_click(cx.listener(|this, v: &bool, _, cx| {
                                        let value = *v;
                                        this.local(
                                            move |m, view, cx| {
                                                let c = view.selected(cx)?;
                                                gmail::set_automatic(m, c.id, value)?;
                                                Ok(if value { "Automatic email codes enabled for this mailbox.".into() } else { "Automatic email codes disabled for this mailbox.".into() })
                                            },
                                            cx,
                                        )
                                    })),
                            )
                            .child(kit::heading(format!("LOCAL ACCOUNT ASSOCIATION · {} SELECTED", self.selected_accounts.len())))
                            .child(kit::muted("This associates accounts in the manager. It does not change their email on Roblox. Use the browser-code \"Link and verify Gmail\" example to add and verify an email on Roblox."))
                            .child(kit::field("Email used on Roblox · may forward to the selected Gmail inbox (blank uses the inbox address)", Input::new(&self.address).disabled(busy)))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(Button::new("assign").label("Associate selected accounts").disabled(busy || !has_selection).on_click(cx.listener(|this, _, _, cx| {
                                        this.local(
                                            |m, v, cx| {
                                                let c = v.selected(cx)?;
                                                let address = v.address.read(cx).value().trim().to_string();
                                                gmail::associate(m, &v.selected_accounts, Some(&c), &address, true)?;
                                                Ok("Local Gmail association saved. Roblox email settings were not changed.".into())
                                            },
                                            cx,
                                        )
                                    })))
                                    .child(Button::new("clear").label("Clear local association").disabled(busy || !has_selection).on_click(cx.listener(|this, _, _, cx| {
                                        this.local(
                                            |m, v, _| {
                                                gmail::associate(m, &v.selected_accounts, None, "", false)?;
                                                Ok("Local Gmail associations cleared.".into())
                                            },
                                            cx,
                                        )
                                    }))),
                            )
                            .children(associations.into_iter().map(kit::muted)),
                    ),
            )
            .child(h_flex().gap_3().child(div().flex_1().child(kit::text(self.feedback.clone()))).child(Button::new("close").label("Close").on_click(|_, window, _| window.remove_window())))
    }
}

pub fn open(manager: WeakEntity<Manager>, selected: Vec<Uuid>, cx: &mut App) {
    let (first, address) = manager
        .read_with(cx, |m, _| {
            let address = if selected.len() == 1 { m.state.account(selected[0]).map(|a| a.email_address.clone()).unwrap_or_default() } else { String::new() };
            (m.state.gmail.connections.first().map(|c| c.id), address)
        })
        .unwrap_or_default();
    kit::open("Gmail connections", 850., 790., cx, move |window, cx| {
        let address = cx.new(|cx| InputState::new(window, cx).placeholder("name@example.com").default_value(address));
        GmailWindow { manager, selected_accounts: selected, mailbox: first, address, busy: false, feedback: "".into() }
    });
}
