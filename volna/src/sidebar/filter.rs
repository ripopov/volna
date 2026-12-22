//! Member filtering and scope selection.

use gpui_kit::component::{
    Disableable, Sizable,
    button::Button,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu, PopupMenuItem},
    tooltip::Tooltip,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, Context, Entity, Focusable, IntoElement, KeyBinding, ScrollStrategy, SharedString, Window,
    div, px,
};
use volna_core::Command;

use crate::app::Workspace;
use crate::theme::{ThemePx, theme};
use crate::ui::{Icon, IconName, icon_button};

gpui_kit::actions!(member_filter, [ClearFilter, FirstMatch]);

pub(crate) fn init(cx: &mut App) {
    let context = Some("MemberFilter > Input");
    cx.bind_keys([
        KeyBinding::new("escape", ClearFilter, context),
        KeyBinding::new("down", FirstMatch, context),
    ]);
}

impl Workspace {
    pub(crate) fn new_member_filter(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let filter = cx.new(|cx| InputState::new(window, cx));
        cx.subscribe(&filter, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                let text = input.read(cx).value();
                if text.as_str() != this.app.variables.filter {
                    this.variables_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    this.dispatch(Command::SetFilter(text.to_string()), None, cx);
                }
            }
        })
        .detach();
        filter
    }

    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.read(cx).focus_handle(cx).focus(window, cx);
        self.dispatch(Command::SetFilter(String::new()), Some(window), cx);
    }

    fn first_match(&mut self, _: &FirstMatch, window: &mut Window, cx: &mut Context<Self>) {
        if self.app.variables.rows.is_empty() {
            return;
        }
        window.focus(&self.variables_focus, cx);
        self.variables_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.dispatch(
            Command::SelectVar {
                ix: 0,
                modifiers: Default::default(),
            },
            Some(window),
            cx,
        );
    }

    pub(super) fn member_filter(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = *theme(cx);
        let vars = &self.app.variables;
        let traces = self.app.doc.traces();
        let whole = vars.whole_trace();
        let placeholder = if whole {
            "Filter members or paths"
        } else {
            "Filter members"
        };
        if self.filter_placeholder != placeholder {
            self.filter_placeholder = placeholder;
            self.filter.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx);
            });
        }
        if self.filter.read(cx).value().as_str() != vars.filter {
            self.filter.update(cx, |input, cx| {
                input.set_value(vars.filter.clone(), window, cx);
            });
        }
        let global_label = if traces.is_combined() {
            "All traces"
        } else {
            "Whole trace"
        };
        let owner = cx.weak_entity();
        let range = Button::new("member-range")
            .label(if whole { global_label } else { "This scope" })
            .disabled(vars.scope.is_none())
            .small()
            .dropdown_caret(true)
            .accessibility_label("Member search range")
            .dropdown_menu(move |mut menu, _, _| {
                for (global, label) in [(false, "This scope"), (true, global_label)] {
                    let owner = owner.clone();
                    menu = menu.item(PopupMenuItem::new(label).checked(global == whole).on_click(
                        move |_, window, cx| {
                            drop(owner.update(cx, |ws, cx| {
                                ws.dispatch(Command::SetSearchEverywhere(global), Some(window), cx);
                            }));
                        },
                    ));
                }
                menu
            });
        let scope = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                Icon::new(if whole {
                    IconName::Boxes
                } else {
                    IconName::Box
                })
                .size(t.px(14.))
                .color(t.panel.icon_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(t.mono_font)
                    .text_size(px(t.ui_size_small))
                    .text_color(t.panel.text_muted)
                    .child(SharedString::from(vars.breadcrumb(traces))),
            )
            .child(range);
        let input = Input::new(&self.filter)
            .h(t.px(28.))
            .aria_label("Filter members")
            .prefix(
                div()
                    .id("member-filter-help")
                    .tooltip_show_delay(crate::ui::tooltip::delay(cx))
                    .tooltip(move |window, cx| {
                        let example = if whole {
                            "Try gpu*val to find gpu0.data_valid"
                        } else {
                            "Try *_valid or data_?"
                        };
                        Tooltip::new(format!(
                            "* matches any text, ? matches one character.\n{example}"
                        ))
                        .build(window, cx)
                    })
                    .child(
                        Icon::new(IconName::Search)
                            .size(t.px(14.))
                            .color(t.input.icon_muted),
                    ),
            )
            .when(!vars.filter.is_empty(), |input| {
                input.suffix(
                    icon_button("clear-member-filter", IconName::X, t.input, t.hover, cx)
                        .accessibility_label("Clear filter")
                        .tooltip("Clear filter (Esc)")
                        .on_click(cx.listener(|ws, _, window, cx| ws.clear_filter(window, cx))),
                )
            });
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_1()
            .when(self.app.doc.is_loaded(), |el| el.child(scope))
            .child(
                div()
                    .id("member-filter")
                    .key_context("MemberFilter")
                    .on_action(
                        cx.listener(|ws, _: &ClearFilter, window, cx| ws.clear_filter(window, cx)),
                    )
                    .on_action(cx.listener(Self::first_match))
                    .child(input),
            )
    }

    pub(super) fn empty_members(
        &self,
        message: &'static str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let t = *theme(cx);
        let whole = self.app.variables.whole_trace();
        let recover = self.app.doc.is_loaded() && (!whole || !self.app.variables.filter.is_empty());
        let label = if whole {
            "Clear filter"
        } else if self.app.doc.traces().is_combined() {
            "Search all traces"
        } else {
            "Search whole trace"
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_2()
            .gap_2()
            .text_align(gpui_kit::TextAlign::Center)
            .text_size(px(t.ui_size_small))
            .text_color(t.panel.text_muted)
            .child(div().w_full().min_w_0().whitespace_normal().child(message))
            .when(recover, |el| {
                el.child(
                    Button::new("member-recover")
                        .label(label)
                        .on_click(cx.listener(move |ws, _, window, cx| {
                            if whole {
                                ws.clear_filter(window, cx);
                            } else {
                                ws.dispatch(Command::SetSearchEverywhere(true), Some(window), cx);
                            }
                        })),
                )
            })
    }
}
