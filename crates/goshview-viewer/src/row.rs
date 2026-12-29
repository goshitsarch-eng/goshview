//! A row of a list that does something when pressed, with room for further
//! buttons beside it. GoshUI's `ContainedList` puts those inside the row's own
//! button, where a press on one would also press the row.

use std::rc::Rc;

use goshui::kit::{
    AnyElement, App, ElementId, InteractiveElement as _, IntoElement, ParentElement as _,
    RenderOnce, Role, SharedString, StatefulInteractiveElement as _, Styled as _, Window, base,
    component::Icon, div, prelude::FluentBuilder as _,
};
use goshui::own_controls::{FocusOutline as _, current_layer};
use goshui::theme::{CarbonText as _, scaled, type_style};
use goshui::{ActiveCarbon as _, CarbonIcon};

/// What pressing a row does.
type Press = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(IntoElement)]
pub struct Row {
    id: ElementId,
    icon: CarbonIcon,
    title: SharedString,
    detail: SharedString,
    /// The name of the button and what it does.
    press: Option<(SharedString, Press)>,
    end: Vec<AnyElement>,
}

impl Row {
    pub fn new(
        id: impl Into<ElementId>,
        icon: CarbonIcon,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            icon,
            title: title.into(),
            detail: detail.into(),
            press: None,
            end: Vec::new(),
        }
    }

    /// Makes the row a button, which a screen reader hears as `label`.
    pub fn on_press(
        mut self,
        label: impl Into<SharedString>,
        run: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.press = Some((label.into(), Rc::new(run)));
        self
    }

    /// Adds an element after the row's own part.
    pub fn end(mut self, element: impl IntoElement) -> Self {
        self.end.push(element.into_any_element());
        self
    }
}

impl RenderOnce for Row {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let layer = current_layer(cx);
        let carbon = cx.carbon();
        let content = div()
            .flex()
            .w_full()
            .items_center()
            .gap(scaled(16.))
            .px(scaled(16.))
            .py(scaled(8.))
            .min_h(scaled(48.))
            .child(
                Icon::new(self.icon)
                    .size(scaled(16.))
                    .text_color(carbon.icon_primary),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_left()
                    .child(div().truncate().child(self.title.clone()))
                    .child(
                        div()
                            .truncate()
                            .type_style(type_style::LABEL_01)
                            .text_color(carbon.text_secondary)
                            .child(self.detail.clone()),
                    ),
            );
        let hover = carbon.layer_hover(layer);
        let main = match self.press {
            Some((label, run)) => base::Button::new("press")
                .accessibility_label(label)
                .focus_outline(carbon)
                .flex_1()
                .min_w_0()
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(move |_, window, cx| run(window, cx))
                .child(content)
                .into_any_element(),
            None => content.flex_1().min_w_0().into_any_element(),
        };
        let has_end = !self.end.is_empty();
        div()
            .id(self.id)
            .role(Role::ListItem)
            .aria_label(self.title)
            .aria_description(self.detail)
            .flex()
            .w_full()
            .items_center()
            .border_b_1()
            .border_color(carbon.border_subtle(layer))
            .child(main)
            .when(has_end, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(scaled(4.))
                        .px(scaled(8.))
                        .children(self.end),
                )
            })
    }
}
