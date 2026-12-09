//! Small layout helpers shared by every window.

use gpui_component::{h_flex, v_flex};
use gpui_kit::*;

use crate::theme::{self, c};

pub fn title(text: impl Into<SharedString>) -> Div {
    div().text_xl().font_weight(FontWeight::SEMIBOLD).text_color(c(theme::TEXT)).child(text.into())
}

pub fn heading(text: impl Into<SharedString>) -> Div {
    div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(c(theme::MUTED)).child(text.into())
}

pub fn text(text: impl Into<SharedString>) -> Div {
    div().text_sm().text_color(c(theme::TEXT)).child(text.into())
}

pub fn muted(text: impl Into<SharedString>) -> Div {
    div().text_sm().text_color(c(theme::MUTED)).child(text.into())
}

pub fn colored(text: impl Into<SharedString>, color: Hsla) -> Div {
    div().text_sm().text_color(color).child(text.into())
}

pub fn warning(text: impl Into<SharedString>) -> Div {
    colored(text, c(theme::BAD))
}

/// A labelled form row.
pub fn field(label: impl Into<SharedString>, control: impl IntoElement) -> Div {
    v_flex().gap_1().child(text(label)).child(control)
}

pub fn panel() -> Div {
    v_flex().bg(c(theme::PANEL)).border_1().border_color(c(theme::BORDER)).rounded_md().p_3().gap_2()
}

pub fn row() -> Div {
    h_flex().gap_2().items_center()
}

pub fn page() -> Div {
    v_flex().size_full().overflow_hidden().bg(c(theme::BG)).text_color(c(theme::TEXT)).p_5().gap_3()
}

pub fn window_options(title: &str, width: f32, height: f32, cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions { title: Some(title.to_string().into()), ..Default::default() }),
        window_min_size: Some(size(px(width.min(420.)), px(height.min(320.)))),
        ..Default::default()
    }
}

/// Opens a separate top-level window with the given view.
pub fn open<V: Render + 'static>(title: &str, width: f32, height: f32, cx: &mut App, build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static) {
    let options = window_options(title, width, height, cx);
    gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| build(window, cx))).detach_and_log_err(cx);
}
