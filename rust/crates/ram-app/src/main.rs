//! AI Roblox Account Manager: Rust + GPUI port of the WPF app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod browser;
mod gmail;
mod manager;
mod platform;
mod player;
mod rt;
mod theme;
mod ui;
mod updater;

use std::path::PathBuf;

use ram_core::launch_options::{LaunchOptions, USAGE};
use ram_core::models::AppState;
use ram_core::vault::Vault;
use sha2::{Digest, Sha256};

const APP_TITLE: &str = "Roblox Account Manager";

fn fatal(message: &str) -> ! {
    platform::message_box(APP_TITLE, message, true);
    std::process::exit(1)
}

/// Tries the one-use update token or a command-line master password. Mirrors LaunchOptions.TryUnlock.
fn try_unlock(options: &mut LaunchOptions, vault: &mut Vault, app_root: &std::path::Path) -> (Option<AppState>, String) {
    let token = options.unlock_token.take();
    let password = options.take_password();
    let used_token = token.is_some();
    let result = if let Some(token) = token {
        #[cfg(windows)]
        let r = ram_core::platform::unlock_update_token(vault, app_root, &token);
        #[cfg(not(windows))]
        let r: ram_core::Result<AppState> = {
            let _ = (token, app_root);
            Err(ram_core::Error::user("Update unlock tokens are only supported on Windows."))
        };
        r
    } else {
        match password {
            Some(p) if vault.exists() && !vault.is_passwordless() && vault.is_portable() => vault.unlock(&p, false, None),
            _ => return (None, String::new()),
        }
    };
    match result {
        Ok(state) => (Some(state), String::new()),
        Err(ram_core::Error::SecondFactorRequired) => (None, "Master password accepted. Enter your authenticator code or an unused recovery code.".into()),
        Err(_) => {
            vault.lock();
            let message = if used_token {
                "The update unlock token could not be used. Enter your master password below."
            } else {
                "The command-line master password could not unlock this vault. Enter it below."
            };
            (None, message.into())
        }
    }
}

pub struct Startup {
    pub vault: Vault,
    pub state: Option<AppState>,
    pub feedback: String,
    pub instance: platform::NamedMutex,
}

fn prepare() -> Option<Startup> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--apply-update") {
        std::process::exit(updater::run_helper(&args));
    }
    let mut options = match LaunchOptions::parse(&args) {
        Ok(o) => o,
        Err(e) => fatal(&e.friendly()),
    };
    if options.help {
        platform::message_box("Launch arguments", USAGE, false);
        return None;
    }
    let app_root = platform::app_root();
    ram_core::update::cleanup_completed(&app_root);
    player::remove_abandoned_folders();
    let root: PathBuf = options.data_directory.clone().unwrap_or_else(|| Vault::default_root(&app_root));
    let full = std::path::absolute(&root).unwrap_or(root.clone());
    let key = hex::encode_upper(Sha256::digest(full.to_string_lossy().to_uppercase().as_bytes()));
    let Some(instance) = platform::NamedMutex::acquire(&format!("Local\\LocalRobloxAccountManager-{key}")) else {
        platform::message_box(APP_TITLE, "This account manager is already open for this data folder.", false);
        return None;
    };
    let mut vault = Vault::new(full);
    let (mut state, feedback) = try_unlock(&mut options, &mut vault, &app_root);
    if state.is_none() && vault.is_passwordless() {
        match vault.unlock_without_password(false) {
            Ok(s) => state = Some(s),
            Err(e) => fatal(&format!("{}\n\nData folder: {}\nThe app has stopped to preserve your data.", e.friendly(), vault.root().display())),
        }
    }
    Some(Startup { vault, state, feedback, instance })
}

fn main() {
    let Some(startup) = prepare() else { return };
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        theme::apply(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let Startup { vault, state, feedback, instance } = startup;
        // The data-folder mutex lives for the whole process.
        std::mem::forget(instance);
        match state {
            Some(state) => ui::main_view::open(vault, state, None, cx),
            None => {
                let on_unlocked: ui::unlock::OnUnlocked = Box::new(|vault, state, window, cx| ui::main_view::open(vault, state, Some(window.window_handle().into()), cx));
                kit::open::<ui::unlock::UnlockView>(APP_TITLE, 520., 560., cx, move |window, cx| {
                    ui::unlock::UnlockView::new(vault, feedback, on_unlocked, window, cx)
                });
            }
        }
    });
}

use ui::kit;
