//! Small shared pieces of the interface.

use gpui::{ElementId, SharedString, Stateful, div, prelude::*, px, rgb};

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
) -> Stateful<gpui::Div> {
    let (fill, hover) = if active {
        (0x3b6fd4, 0x4a7fe4)
    } else {
        (0x2b2f3a, 0x383d4a)
    };
    div()
        .id(id)
        .px_3()
        .py_1()
        .flex_none()
        .rounded_md()
        .cursor_pointer()
        .bg(rgb(fill))
        .hover(move |style| style.bg(rgb(hover)))
        .text_color(rgb(0xe5e7eb))
        .child(label.into())
}

/// A box that is ticked or not, with what it is about.
pub fn checkbox(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on: bool,
) -> Stateful<gpui::Div> {
    let mark = div()
        .w(px(16.))
        .h(px(16.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(rgb(if on { 0x3b6fd4 } else { 0x6b7280 }))
        .text_size(px(12.))
        .when(on, |mark| mark.bg(rgb(0x3b6fd4)).child("✓"));
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .child(mark)
        .child(label.into())
}

/// A wide button with a name and something said about it.
pub fn row(
    id: impl Into<ElementId>,
    name: impl Into<SharedString>,
    detail: impl Into<SharedString>,
) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .px_3()
        .py_2()
        .flex_none()
        .rounded_md()
        .cursor_pointer()
        .bg(rgb(0x2b2f3a))
        .hover(|style| style.bg(rgb(0x3b6fd4)))
        .text_color(rgb(0xe5e7eb))
        .child(name.into())
        .child(div().text_color(rgb(0x9ca3af)).child(detail.into()))
}
