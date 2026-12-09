//! Browser code runner window (BrowserCodeWindow). Filled in below the first compile.

use gpui_kit::*;
use uuid::Uuid;

use crate::manager::Manager;

pub fn open(_manager: WeakEntity<Manager>, _selected: Vec<Uuid>, cx: &mut App) {
    crate::ui::dialogs::message("Browser code", "The browser code runner is not available in this build yet.", cx);
}
