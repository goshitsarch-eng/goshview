//! A one-line text field, enough for an address, a token or a password.

use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, MouseButton, SharedString, Window,
    div, prelude::*, px, rgb,
};

const LONGEST: usize = 255;

pub enum FieldEvent {
    Submit,
}

pub struct TextField {
    pub content: String,
    placeholder: SharedString,
    focus: FocusHandle,
    /// Where Tab goes.
    pub next: Option<FocusHandle>,
    /// Shows dots instead of what is typed.
    pub secret: bool,
}

impl EventEmitter<FieldEvent> for TextField {}

impl TextField {
    pub fn new(placeholder: &'static str, cx: &mut Context<Self>) -> Self {
        Self {
            content: String::new(),
            placeholder: placeholder.into(),
            focus: cx.focus_handle(),
            next: None,
            secret: false,
        }
    }

    pub fn set(&mut self, content: impl Into<String>, cx: &mut Context<Self>) {
        self.content = content.into();
        cx.notify();
    }

    fn insert(&mut self, text: &str) {
        for c in text.chars().filter(|c| !c.is_control()) {
            if self.content.len() + c.len_utf8() > LONGEST {
                break;
            }
            self.content.push(c);
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers.control || key.modifiers.platform {
            match key.key.as_str() {
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.insert(text.trim());
                    }
                }
                "a" | "u" => self.content.clear(),
                _ => return,
            }
        } else {
            match key.key.as_str() {
                "enter" => cx.emit(FieldEvent::Submit),
                "backspace" => {
                    self.content.pop();
                }
                "tab" => {
                    if let Some(next) = self.next.clone() {
                        window.focus(&next, cx);
                    }
                }
                _ => match &key.key_char {
                    Some(typed) => self.insert(typed),
                    None => return,
                },
            }
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl Focusable for TextField {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        let empty = self.content.is_empty();
        let typed = if self.secret {
            "•".repeat(self.content.chars().count())
        } else {
            self.content.clone()
        };
        let shown: SharedString = if empty && !focused {
            self.placeholder.clone()
        } else if focused {
            format!("{typed}▏").into()
        } else {
            typed.into()
        };
        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)),
            )
            .w_full()
            .h(px(34.))
            .px_3()
            .flex()
            .items_center()
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(rgb(if focused { 0x5b8def } else { 0x3a3f4b }))
            .bg(rgb(0x15171c))
            .text_color(rgb(if empty && !focused {
                0x6b7280
            } else {
                0xe5e7eb
            }))
            .child(shown)
    }
}
