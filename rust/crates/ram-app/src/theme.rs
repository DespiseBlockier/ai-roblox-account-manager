//! Dark palette matching the WPF app (Styles.xaml).

use gpui_kit::*;

pub const BG: u32 = 0x0F1218;
pub const PANEL: u32 = 0x161B24;
pub const PANEL_ALT: u32 = 0x1C2230;
pub const BORDER: u32 = 0x2A3242;
pub const TEXT: u32 = 0xE8ECF3;
pub const MUTED: u32 = 0xA9B3C5;
#[allow(dead_code)]
pub const ACCENT: u32 = 0x7DB8FF;
pub const SELECTED: u32 = 0x23324A;
pub const DANGER_ROW: u32 = 0x3A1E1E;
#[allow(dead_code)]
pub const GOOD: u32 = 0xC3F27D;
pub const BAD: u32 = 0xFF927D;
pub const WARN: u32 = 0xFFE26A;

pub fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

pub fn tone(t: ram_core::models::Tone) -> Hsla {
    c(t.hex())
}

pub fn apply(cx: &mut App) {
    gpui_component::theme::Theme::change(gpui_component::theme::ThemeMode::Dark, None, cx);
}
