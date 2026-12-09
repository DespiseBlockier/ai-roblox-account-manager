//! Generic dialogs: message, confirmation and simple forms (ThemedMessageBox / FormDialog).

use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ram_core::Result;

use crate::ui::kit;

pub struct MessageView {
    title: SharedString,
    body: SharedString,
    buttons: Vec<(SharedString, bool)>,
    on_choice: Option<Box<dyn FnOnce(usize, &mut Window, &mut App)>>,
}

impl Render for MessageView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let buttons = self.buttons.iter().enumerate().map(|(i, (label, primary))| {
            let b = Button::new(("choice", i)).label(label.clone()).on_click(cx.listener(move |this, _, window, cx| {
                if let Some(f) = this.on_choice.take() {
                    f(i, window, cx);
                }
                window.remove_window();
            }));
            if *primary { b.primary() } else { b }
        });
        kit::page()
            .child(kit::title(self.title.clone()))
            .child(div().id("body").flex_1().overflow_y_scroll().child(kit::text(self.body.clone())))
            .child(h_flex().justify_end().gap_2().children(buttons))
    }
}

/// Shows a message with an OK button.
pub fn message(title: &str, body: impl Into<SharedString>, cx: &mut App) {
    choose(title, body, &[("OK", true)], |_, _, _| {}, cx);
}

/// Shows a message with custom buttons; `on_choice` receives the button index. Closing the window
/// without choosing calls nothing.
pub fn choose(title: &str, body: impl Into<SharedString>, buttons: &[(&str, bool)], on_choice: impl FnOnce(usize, &mut Window, &mut App) + 'static, cx: &mut App) {
    let body = body.into();
    let lines = body.lines().count() as f32 + body.len() as f32 / 70.;
    let height = (170. + lines * 20.).clamp(200., 620.);
    let (t, buttons) = (SharedString::from(title.to_string()), buttons.iter().map(|(l, p)| (SharedString::from(l.to_string()), *p)).collect());
    kit::open(title, 520., height, cx, move |_, _| MessageView { title: t, body, buttons, on_choice: Some(Box::new(on_choice)) });
}

/// Yes/No confirmation; `on_yes` runs only when confirmed.
pub fn confirm(title: &str, body: impl Into<SharedString>, on_yes: impl FnOnce(&mut Window, &mut App) + 'static, cx: &mut App) {
    choose(title, body, &[("Yes", true), ("No", false)], move |i, w, cx| if i == 0 { on_yes(w, cx) }, cx);
}

pub enum FieldInput {
    Line(Entity<InputState>),
    Multi(Entity<TextareaState>),
}

impl FieldInput {
    pub fn value(&self, cx: &App) -> String {
        match self {
            FieldInput::Line(s) => s.read(cx).value().to_string(),
            FieldInput::Multi(s) => s.read(cx).value().to_string(),
        }
    }
}

pub type FormSubmit = Box<dyn FnMut(Vec<String>, &mut Window, &mut App) -> Result<()>>;

pub struct FormView {
    title: SharedString,
    description: SharedString,
    fields: Vec<(SharedString, FieldInput)>,
    error: Option<SharedString>,
    on_submit: FormSubmit,
    _subs: Vec<Subscription>,
}

impl FormView {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let values = self.fields.iter().map(|(_, f)| f.value(cx)).collect();
        match (self.on_submit)(values, window, cx) {
            Ok(()) => window.remove_window(),
            Err(e) => {
                self.error = Some(e.friendly().into());
                cx.notify();
            }
        }
    }
}

impl Render for FormView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fields = self.fields.iter().map(|(label, input)| match input {
            FieldInput::Line(s) => kit::field(label.clone(), Input::new(s)),
            FieldInput::Multi(s) => kit::field(label.clone(), Textarea::new(s).h(px(140.))),
        });
        kit::page()
            .child(kit::title(self.title.clone()))
            .child(kit::muted(self.description.clone()))
            .child(v_flex().gap_3().flex_1().children(fields))
            .children(self.error.clone().map(kit::warning))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("cancel").label("Cancel").on_click(|_, window, _| window.remove_window()))
                    .child(Button::new("save").primary().label("Save").on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))),
            )
    }
}

/// A form of labelled fields. `(label, value, max_len)`; a max over 200 makes a multi-line field.
pub fn form(title: &str, description: &str, fields: Vec<(&str, String, usize)>, on_submit: impl FnMut(Vec<String>, &mut Window, &mut App) -> Result<()> + 'static, cx: &mut App) {
    let height = 220. + fields.iter().map(|f| if f.2 > 200 { 180. } else { 64. }).sum::<f32>();
    let (t, d) = (SharedString::from(title.to_string()), SharedString::from(description.to_string()));
    let fields: Vec<(String, String, usize)> = fields.into_iter().map(|(l, v, m)| (l.to_string(), v, m)).collect();
    kit::open(title, 520., height, cx, move |window, cx| {
        let mut subs = Vec::new();
        let inputs = fields
            .into_iter()
            .map(|(label, value, max)| {
                let input = if max > 200 {
                    FieldInput::Multi(cx.new(|cx| TextareaState::new(window, cx).default_value(value)))
                } else {
                    let s = cx.new(|cx| InputState::new(window, cx).default_value(value));
                    subs.push(cx.subscribe_in(&s, window, |this: &mut FormView, _, e, window, cx| {
                        if let InputEvent::PressEnter { .. } = e {
                            this.submit(window, cx)
                        }
                    }));
                    FieldInput::Line(s)
                };
                (SharedString::from(label), input)
            })
            .collect();
        FormView { title: t, description: d, fields: inputs, error: None, on_submit: Box::new(on_submit), _subs: subs }
    });
}
