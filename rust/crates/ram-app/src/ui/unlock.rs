//! First-run setup, legacy conversion and unlock screen. Ported from UnlockVaultWindow.cs.

use std::path::PathBuf;

use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ram_core::models::AppState;
use ram_core::vault::Vault;
use ram_core::Error;

use crate::rt;
use crate::theme::{self, c};
use crate::ui::kit;

pub type OnUnlocked = Box<dyn FnOnce(Vault, AppState, &mut Window, &mut App)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Create,
    Convert,
    Unlock,
}

pub struct UnlockView {
    vault: Option<Vault>,
    mode: Mode,
    legacy_file: Option<PathBuf>,
    import_legacy: bool,
    no_password: bool,
    acknowledge: bool,
    second_factor_pending: bool,
    requires_second_factor: bool,
    password: Entity<InputState>,
    confirm: Entity<InputState>,
    factor: Entity<InputState>,
    feedback: SharedString,
    short_warning: bool,
    working: bool,
    root_label: SharedString,
    on_unlocked: Option<OnUnlocked>,
    _subs: Vec<Subscription>,
}

pub fn legacy_vault_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("LocalRobloxAccountManager").join("accounts.vault"))
}

impl UnlockView {
    pub fn new(vault: Vault, feedback: String, on_unlocked: OnUnlocked, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mode = if !vault.exists() {
            Mode::Create
        } else if vault.is_legacy() {
            Mode::Convert
        } else {
            Mode::Unlock
        };
        let legacy_file = legacy_vault_path().filter(|p| mode == Mode::Create && p.is_file());
        let password = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Master password"));
        let confirm = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Confirm master password"));
        let factor = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("123456 or recovery code"));
        let subs = vec![
            cx.subscribe_in(&password, window, |this, input, event, window, cx| match event {
                InputEvent::Change => {
                    let len = input.read(cx).value().chars().count();
                    this.short_warning = len > 0 && len < 12 && this.mode != Mode::Unlock;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.submit(window, cx),
                _ => {}
            }),
            cx.subscribe_in(&confirm, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.submit(window, cx)
                }
            }),
            cx.subscribe_in(&factor, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.submit(window, cx)
                }
            }),
        ];
        password.update(cx, |p, cx| p.focus(window, cx));
        let pending = vault.has_pending_second_factor();
        Self {
            root_label: vault.root().display().to_string().into(),
            requires_second_factor: vault.requires_second_factor(),
            vault: Some(vault),
            mode,
            import_legacy: legacy_file.is_some(),
            legacy_file,
            no_password: false,
            acknowledge: false,
            second_factor_pending: pending,
            password,
            confirm,
            factor,
            feedback: feedback.into(),
            short_warning: false,
            working: false,
            on_unlocked: Some(on_unlocked),
            _subs: subs,
        }
    }

    fn choose_protection(&self) -> bool {
        self.mode != Mode::Unlock
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        let plain = self.choose_protection() && self.no_password;
        if plain && !self.acknowledge {
            self.feedback = "Read and acknowledge the Not recommended warning first.".into();
            cx.notify();
            return;
        }
        let password = self.password.read(cx).value().to_string();
        let confirm = self.confirm.read(cx).value().to_string();
        let factor = self.factor.read(cx).value().to_string();
        if !plain && self.choose_protection() && password != confirm {
            self.feedback = "The master passwords do not match.".into();
            cx.notify();
            return;
        }
        let Some(mut vault) = self.vault.take() else { return };
        let convert = self.mode == Mode::Convert;
        let pending = self.second_factor_pending;
        let legacy = self.legacy_file.clone().filter(|_| self.import_legacy);
        self.working = true;
        self.feedback = "Opening the vault…".into();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = rt::blocking(move || {
                let r = (|| {
                    let mut state = if plain {
                        vault.unlock_without_password(convert)?
                    } else if pending {
                        vault.complete_second_factor(&factor)?
                    } else {
                        vault.unlock(&password, convert, Some(&factor))?
                    };
                    if let Some(file) = legacy {
                        state = ram_core::vault::read_legacy_windows(&file)?;
                    }
                    vault.save(&mut state)?;
                    Ok(state)
                })();
                Ok((vault, r))
            })
            .await;
            this.update_in(cx, |this, window, cx| {
                this.working = false;
                match result {
                    Ok((vault, Ok(state))) => {
                        this.clear(window, cx);
                        if let Some(done) = this.on_unlocked.take() {
                            done(vault, state, window, cx);
                        }
                        window.remove_window();
                    }
                    Ok((vault, Err(e))) => {
                        this.second_factor_pending = vault.has_pending_second_factor();
                        if matches!(e, Error::SecondFactorRequired) {
                            this.requires_second_factor = true;
                        }
                        this.vault = Some(vault);
                        this.feedback = if matches!(e, Error::SecondFactorRequired) {
                            "Master password accepted. Enter your authenticator code or an unused recovery code.".into()
                        } else {
                            e.friendly().into()
                        };
                        this.factor.update(cx, |f, cx| f.set_value("", window, cx));
                        if this.second_factor_pending {
                            this.password.update(cx, |f, cx| f.set_value("", window, cx));
                            this.factor.update(cx, |f, cx| f.focus(window, cx));
                        }
                    }
                    Err(e) => this.feedback = e.friendly().into(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for input in [&self.password, &self.confirm, &self.factor] {
            input.update(cx, |i, cx| i.set_value("", window, cx));
        }
    }
}

impl Render for UnlockView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match self.mode {
            Mode::Create => "Create portable vault",
            Mode::Convert => "Convert to portable vault",
            Mode::Unlock => "Unlock portable vault",
        };
        let plain = self.no_password && self.choose_protection();
        let show_password = !plain && !self.second_factor_pending;
        let mut body = kit::page()
            .id("unlock")
            .overflow_y_scroll()
            .child(kit::title(title))
            .child(kit::text("Your vault stays in Data beside the EXE. A master password protects saved accounts, passwords, and cookies when you copy the folder between PCs."))
            .child(kit::muted(self.root_label.clone()));

        if self.choose_protection() {
            body = body.child(
                Checkbox::new("no-password")
                    .label("No master password (Not recommended)")
                    .checked(self.no_password)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.no_password = *checked;
                        this.acknowledge = false;
                        cx.notify();
                    })),
            );
        }
        if plain {
            body = body
                .child(kit::warning("Not recommended: saved passwords and cookies will be stored in readable form. Anyone with this folder can access your accounts. Opening the app will not ask for a password."))
                .child(
                    Checkbox::new("acknowledge")
                        .label("I understand that anyone with this folder can read my saved passwords and cookies.")
                        .checked(self.acknowledge)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.acknowledge = *checked;
                            cx.notify();
                        })),
                );
        }
        if show_password {
            let label = if self.choose_protection() { "Master password · 12+ characters recommended" } else { "Master password" };
            body = body.child(kit::field(label, Input::new(&self.password).mask_toggle()));
            if self.short_warning {
                body = body.child(kit::warning("Not secure: short passwords are easier to guess. Use at least 12 characters for better protection."));
            }
            if self.choose_protection() {
                body = body
                    .child(kit::field("Confirm master password", Input::new(&self.confirm)))
                    .child(kit::text("Keep this password safe. The app cannot recover it."));
            }
        }
        if self.requires_second_factor && !plain {
            body = body
                .child(kit::field("Authenticator code or unused recovery code", Input::new(&self.factor)))
                .child(kit::muted("Use a fresh six-digit code. A recovery code can only be used once."));
        }
        if self.legacy_file.is_some() {
            body = body.child(
                Checkbox::new("import-legacy")
                    .label("Import my accounts from the previous local installation on this PC")
                    .checked(self.import_legacy)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.import_legacy = *checked;
                        cx.notify();
                    })),
            );
        }
        if self.mode == Mode::Convert {
            body = body.child(kit::text("The old Windows-bound vault will be converted on this PC."));
        }
        if !self.feedback.is_empty() {
            body = body.child(div().text_sm().text_color(c(theme::WARN)).child(self.feedback.clone()));
        }
        let action = match self.mode {
            Mode::Unlock => "Unlock",
            _ => "Create portable vault",
        };
        body.child(
            h_flex().justify_end().gap_2().pt_2().child(
                Button::new("submit")
                    .primary()
                    .label(action)
                    .loading(self.working)
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            ),
        )
        .child(v_flex())
    }
}
