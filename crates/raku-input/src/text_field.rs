use gpui::{
    AnyElement, App, Div, ElementId, InteractiveElement, Interactivity, MouseButton, ParentElement,
    RenderOnce, Stateful, StyleRefinement, Styled, Window, div, prelude::*, px,
};

use crate::TextInput;
use raku_ui::theme::{SMALL_UI_FONT_SIZE, Theme, sp};
use raku_ui::ui::icon;

/// The one-line text box shell: a fixed-height bordered field around a
/// [`TextInput`], with an optional leading icon and a focus-ring border
/// while focused. Children are trailing controls, drawn after the input.
///
/// The embedded input must stay single-line (the default mode) — that is
/// what keeps the text from wrapping and slides overlong content under the
/// clipped viewport instead of growing out of the fixed-height shell.
/// Construction stays at the call site because the entity needs the window;
/// this component owns everything visual.
#[derive(IntoElement)]
pub struct TextField {
    base: Stateful<Div>,
    input: gpui::Entity<TextInput>,
    icon: Option<(&'static str, f32)>,
    trailing: Vec<AnyElement>,
    grows: bool,
}

impl TextField {
    pub fn new(id: impl Into<ElementId>, input: gpui::Entity<TextInput>) -> Self {
        Self {
            base: div().id(id),
            input,
            icon: None,
            trailing: Vec::new(),
            grows: false,
        }
    }

    /// Let the shell grow with an auto-height input. Trailing controls stay on
    /// the first line, close to the edge.
    pub fn grows(mut self) -> Self {
        self.grows = true;
        self
    }

    /// Leading icon, tinted tertiary like the address bar's lock.
    pub fn icon(mut self, path: &'static str, size: f32) -> Self {
        self.icon = Some((path, size));
        self
    }
}

impl Styled for TextField {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl InteractiveElement for TextField {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl ParentElement for TextField {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.trailing.extend(elements);
    }
}

impl RenderOnce for TextField {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::current(cx);
        let focused = self.input.read(cx).is_visually_focused(window);
        let input_focus = self.input.read(cx).focus();
        self.base
            .px(px(8.0))
            .map(|shell| {
                if self.grows {
                    shell.min_h(px(28.0)).py(px(2.0)).pr(px(2.0)).items_start()
                } else {
                    shell.h(px(28.0)).items_center()
                }
            })
            .rounded(px(6.0))
            .border_1()
            .bg(theme.field)
            .border_color(if focused {
                theme.focus_ring()
            } else {
                theme.border_strong
            })
            .flex()
            .gap(px(6.0))
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .line_height(sp(16.0))
            // The shell counts as the field: a press on its padding, icon, or a
            // trailing control that takes no focus of its own keeps (or gives)
            // the input focus instead of reading as an outside click.
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                if !window.default_prevented() {
                    window.focus(&input_focus, cx);
                    window.prevent_default();
                }
            })
            .when_some(self.icon, |element, (path, size)| {
                element.child(icon(path, size, theme.text_tertiary))
            })
            .child(div().min_w_0().flex_1().child(self.input))
            .children(self.trailing)
    }
}
