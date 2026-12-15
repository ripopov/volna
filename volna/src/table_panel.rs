//! Search, field selection and row actions for native and web tables.

use std::fmt::Write;

use crate::dock::CanvasPanelView;
use crate::table_columns::Mode;
use crate::theme::theme;
use crate::ui::action_button;
use gpui_kit::component::{
    Selectable, Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu, PopupMenu, PopupMenuItem},
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Empty, Entity, Focusable, Window, div, px};
use volna_core::Command;
use volna_core::icons::IconName;
use volna_core::table::{TableCommand, TableModel, TableState};

pub(crate) fn format_menu(
    mut menu: PopupMenu,
    owner: &Entity<crate::app::Workspace>,
    panel: volna_core::panels::PanelId,
    generation: u64,
    column: Option<usize>,
    window: &Window,
    cx: &App,
) -> PopupMenu {
    let ws = owner.read(cx);
    if ws.app.doc.generation() != generation {
        return menu;
    }
    let Some(table) = ws.app.panels.get(panel).and_then(|p| p.kind.table()) else {
        return menu;
    };
    let t = theme(cx);
    let available = (window.viewport_size().width - px(32.0 * t.zoom)).max(px(0.0));
    let menu_width = px(340.0).min(available);
    let content_width = (menu_width - px(56.0 * t.zoom)).max(px(0.0));
    let (heading, choices) = if let Some(column) = column {
        let Some(format) = table.column_formats(column) else {
            return menu;
        };
        (format!("Format · {}", table.column_title(column)), format)
    } else {
        ("Default number format".into(), table.number_formats())
    };
    menu = menu.item(
        PopupMenuItem::element(move |_, cx| {
            div()
                .id("table-format-heading")
                .w(content_width)
                .truncate()
                .text_color(theme(cx).panel.text_muted)
                .aria_label(heading.clone())
                .child(heading.clone())
        })
        .disabled(true),
    );
    for (index, choice) in choices.into_iter().enumerate() {
        if column.is_some() && index == 1 {
            menu = menu.separator();
        }
        let owner = owner.clone();
        let selector = format!(
            "table-format-choice-{}",
            choice.translator.as_deref().unwrap_or("inherit")
        );
        let command = match column {
            Some(source_index) => TableCommand::ColumnFormat {
                source_index,
                translator: choice.translator,
            },
            None => TableCommand::NumberFormat(choice.translator.expect("number format")),
        };
        menu = menu.item(
            PopupMenuItem::element(move |_, cx| {
                let t = theme(cx);
                let selector = selector.clone();
                div()
                    .id(("table-format-choice", index))
                    .debug_selector(move || selector)
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .w(content_width)
                    .max_w(content_width)
                    .items_center()
                    .gap_2()
                    .aria_label(format!("{} {}", choice.label, choice.preview))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(choice.label.clone()),
                    )
                    .when(!choice.preview.is_empty(), |el| {
                        el.child(
                            div()
                                .max_w(px(110.0 * t.zoom).min(content_width * 0.45))
                                .truncate()
                                .font_family(t.mono_font)
                                .text_color(t.panel.text_muted)
                                .child(choice.preview.clone()),
                        )
                    })
            })
            .checked(choice.checked)
            .on_click(move |_, window, cx| {
                owner.update(cx, |ws, cx| {
                    ws.dispatch_if_current(
                        generation,
                        Command::Table(panel, command.clone()),
                        Some(window),
                        cx,
                    );
                });
            }),
        );
    }
    menu.min_w(menu_width).max_w(menu_width)
}

gpui_kit::actions!(
    table_column,
    [NarrowColumn, WidenColumn, FitColumn, SortColumn]
);

pub(crate) fn init(cx: &mut gpui_kit::App) {
    use gpui_kit::KeyBinding;
    cx.bind_keys([
        KeyBinding::new("enter", SortColumn, Some("TableColumnSort")),
        KeyBinding::new("space", SortColumn, Some("TableColumnSort")),
        KeyBinding::new("left", NarrowColumn, Some("TableColumnResize")),
        KeyBinding::new("shift-left", NarrowColumn, Some("TableColumnResize")),
        KeyBinding::new("right", WidenColumn, Some("TableColumnResize")),
        KeyBinding::new("shift-right", WidenColumn, Some("TableColumnResize")),
        KeyBinding::new("enter", FitColumn, Some("TableColumnResize")),
    ]);
}

fn table_status(table: &TableModel) -> String {
    let selected = table.selection_count();
    let mut status = table.status();
    if selected > 0 {
        use volna_core::table::RowIdentity;
        write!(status, " · {selected} selected").expect("String write");
        if table.applied_filter_count() > 0 || !table.search().is_empty() {
            status.push_str(" · Copy includes visible rows only");
        }
        match table.active.as_ref() {
            Some(RowIdentity::Transaction(id)) => {
                write!(status, " · ID {}", id.0).expect("String write");
            }
            Some(RowIdentity::SignalTime(time)) => {
                write!(status, " · @{time}").expect("String write");
            }
            None => {}
        }
    }
    status
}

fn filter_chips(table: &TableModel) -> impl Iterator<Item = (usize, String)> + '_ {
    table.filters.iter().enumerate().filter_map(|(i, f)| {
        let filter = f.as_ref()?;
        if table.filters_visible && table.columns.is_visible(i) {
            return None;
        }
        use volna_core::table::filter::{FilterMode, Missing};
        let missing = match filter.missing {
            Missing::Only => "missing only",
            Missing::Include => " + missing",
            Missing::Exclude => "",
        };
        let text = if filter.missing == Missing::Only {
            missing.to_string()
        } else if filter.mode == FilterMode::Expression {
            format!("{}{missing}", filter.query)
        } else {
            format!("{} {}{}", filter.mode.badge(), filter.query, missing)
        };
        Some((i, format!("{} · {text}", table.column_header_title(i))))
    })
}

impl CanvasPanelView {
    fn table_command(&self, command: TableCommand, window: &mut Window, cx: &mut Context<Self>) {
        drop(self.ws.update(cx, |ws, cx| {
            ws.dispatch_if_current(
                self.generation,
                Command::Table(self.id, command),
                Some(window),
                cx,
            );
        }));
    }

    pub(crate) fn render_table(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(owner) = self.ws.upgrade() else {
            return Empty.into_any_element();
        };
        let id = self.id;
        let generation = self.generation;
        let (search, jump) = self.table_inputs(window, cx);
        let (filters, picker) = self.table_controls(window, cx);
        let mode = picker.read(cx).mode();
        let Some(table) = owner
            .read(cx)
            .app
            .panels
            .get(id)
            .and_then(|p| p.kind.table())
        else {
            return Empty.into_any_element();
        };
        let ordinal = table.active_ordinal();
        let t = *theme(cx);
        let is_generator = table.source.generator_track().is_some();
        let activity = if matches!(table.state, TableState::Loading) || table.querying() {
            Some(("Cancel", TableCommand::Cancel))
        } else if matches!(table.state, TableState::Failed(_) | TableState::Refused(_))
            || table.query_error.is_some()
        {
            Some(("Retry", TableCommand::Retry))
        } else {
            None
        };
        let no_matches = matches!(table.state, TableState::Ready)
            && activity.is_none()
            && table.is_empty()
            && (!table.search().is_empty() || table.active_filter_count() > 0);
        let filters_visible = table.filters_visible;
        let toolbar = self.table_toolbar(&owner, table, &search, mode, activity, cx);
        let chips = Self::table_filter_chips(table, cx);
        let extra = Self::hidden_filter_editor(table, &filters, cx);
        let footer = Self::table_footer(table, ordinal, mode, &jump, cx);

        if !search.read(cx).focus_handle(cx).is_focused(window)
            && search.read(cx).value().as_ref() != table.search()
        {
            let text = table.search().to_owned();
            search.update(cx, |input, cx| input.set_value(text, window, cx));
        }
        let position = ordinal.map(|o| (o + 1).to_string()).unwrap_or_default();
        if !jump.read(cx).focus_handle(cx).is_focused(window)
            && jump.read(cx).value().as_ref() != position
        {
            jump.update(cx, |input, cx| input.set_value(position, window, cx));
        }

        let canvas = div()
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                crate::canvas::PanelCanvas::new(owner.clone(), id, generation)
                    .table(self.focus.clone(), filters),
            )
            .when(no_matches, |el| {
                let top = volna_core::table::layout::HEADER_HEIGHT
                    + if filters_visible {
                        volna_core::table::layout::FILTER_HEIGHT
                    } else {
                        0.0
                    };
                el.child(
                    div()
                        .absolute()
                        .top(px((top + 8.0) * t.zoom))
                        .w_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .text_color(t.panel.text_muted)
                        .child("No matching rows")
                        .child(
                            Button::new("table-show-all")
                                .small()
                                .label("Clear search and filters")
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.table_command(TableCommand::ClearFilters, window, cx);
                                    view.table_command(
                                        TableCommand::Search(String::new()),
                                        window,
                                        cx,
                                    );
                                    view.focus.focus(window, cx);
                                })),
                        ),
                )
            });
        let body = div()
            .flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(canvas)
            .when(mode.is_some(), |el| {
                el.child(
                    div()
                        .w(px(340.0 * t.zoom))
                        .max_w_full()
                        .h_full()
                        .min_w_0()
                        .child(picker),
                )
            });

        div()
            .id(("table-panel", id.0))
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .key_context("Waves Table")
            .on_key_down(cx.listener(move |view, event, window, cx| {
                view.table_key_down(event, ordinal.is_some(), is_generator, window, cx);
            }))
            .child(toolbar)
            .when_some(chips, gpui_kit::ParentElement::child)
            .when_some(extra, gpui_kit::ParentElement::child)
            .child(body)
            .child(footer)
            .into_any_element()
    }

    fn table_controls(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        Entity<crate::table_filters::FilterRow>,
        Entity<crate::table_columns::ColumnPicker>,
    ) {
        let filters = self
            .table_filters
            .get_or_insert_with(|| {
                let filters = cx.new(|cx| {
                    crate::table_filters::FilterRow::new(
                        self.ws.clone(),
                        self.id,
                        self.generation,
                        cx,
                    )
                });
                cx.observe(&filters, |_, _, cx| cx.notify()).detach();
                filters
            })
            .clone();
        let picker = self
            .table_columns
            .get_or_insert_with(|| {
                let picker = cx.new(|cx| {
                    crate::table_columns::ColumnPicker::new(
                        self.ws.clone(),
                        self.id,
                        self.generation,
                        filters.clone(),
                        self.focus.clone(),
                        window,
                        cx,
                    )
                });
                cx.observe(&picker, |_, _, cx| cx.notify()).detach();
                picker
            })
            .clone();
        (filters, picker)
    }

    fn table_toolbar(
        &self,
        owner: &Entity<crate::app::Workspace>,
        table: &TableModel,
        search: &Entity<InputState>,
        mode: Option<Mode>,
        activity: Option<(&'static str, TableCommand)>,
        cx: &Context<Self>,
    ) -> gpui_kit::Div {
        let t = *theme(cx);
        let filter_count = table.active_filter_count();
        let id = self.id;
        let generation = self.generation;
        let mut toolbar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .px_2()
            .min_h(px(32.0 * t.zoom))
            .flex_none();
        let search_input = Input::new(search)
            .small()
            .aria_label("Search visible columns")
            .prefix(gpui_kit::component::Icon::empty().path(IconName::Search.path()))
            .when(!table.search().is_empty(), |input| {
                input.suffix(
                    Button::new("clear-search")
                        .small()
                        .compact()
                        .ghost()
                        .icon(gpui_kit::component::Icon::empty().path(IconName::X.path()))
                        .accessibility_label("Clear search")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.focus.focus(window, cx);
                            view.table_command(TableCommand::Search(String::new()), window, cx);
                        })),
                )
            });
        let search_field = div()
            .id("table-search")
            .flex_1()
            .min_w(px(95.0 * t.zoom))
            .max_w(px(230.0 * t.zoom))
            .tooltip(|window, cx| {
                let hint = "Search displayed text in visible columns · Enter to apply";
                gpui_kit::component::tooltip::Tooltip::new(hint).build(window, cx)
            })
            .child(search_input);
        toolbar = toolbar
            .child(search_field)
            .child(
                action_button(
                    "table-filter",
                    gpui_kit::component::Icon::empty().path(IconName::ListFilter.path()),
                    cx,
                )
                .label(if filter_count == 0 {
                    "Filter".to_owned()
                } else {
                    format!("Filter · {filter_count}")
                })
                .ghost()
                .selected(table.filters_visible)
                .toggled(table.filters_visible)
                .accessibility_label(if table.filters_visible {
                    "Hide column filters"
                } else {
                    "Show column filters"
                })
                .tooltip("Show or hide column filters · Applied filters stay active")
                .debug_selector(|| "table-filter".into())
                .on_click(cx.listener(|view, _, window, cx| {
                    view.table_command(TableCommand::ToggleFilters, window, cx);
                })),
            )
            .when(filter_count > 0, |el| {
                el.child(
                    Button::new("table-clear-filters")
                        .label("Clear filters")
                        .ghost()
                        .small()
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.table_command(TableCommand::ClearFilters, window, cx);
                        })),
                )
            })
            .child(
                action_button(
                    "table-number-format",
                    gpui_kit::component::Icon::empty().path(IconName::Hash.path()),
                    cx,
                )
                .label(table.number_format())
                .accessibility_label(format!("Default number format: {}", table.number_format()))
                .ghost()
                .tooltip("Default number format · Preserves column overrides")
                .debug_selector(|| "table-number-format".into())
                .dropdown_menu({
                    let owner = owner.clone();
                    move |menu, window, cx| {
                        format_menu(menu, &owner, id, generation, None, window, cx)
                    }
                }),
            )
            .child(div().flex_1())
            .child(
                action_button(
                    "table-columns",
                    gpui_kit::component::Icon::empty().path(IconName::TableColumns.path()),
                    cx,
                )
                .label(format!(
                    "Columns · {}",
                    table.columns.visible_indices().count()
                ))
                .ghost()
                .selected(matches!(mode, Some(Mode::Fields | Mode::Visible)))
                .debug_selector(|| "table-columns".into())
                .on_click(
                    cx.listener(|view, _, window, cx| view.toggle_picker(Mode::Fields, window, cx)),
                ),
            );
        if let Some((label, command)) = activity {
            toolbar = toolbar.child(
                Button::new("table-retry")
                    .label(label)
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.table_command(command.clone(), window, cx);
                    })),
            );
        }

        toolbar
    }

    fn table_filter_chips(table: &TableModel, cx: &Context<Self>) -> Option<AnyElement> {
        let mut chip_data = filter_chips(table).peekable();
        chip_data.peek()?;
        let t = *theme(cx);
        let mut chips = div()
            .id("table-chips")
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .overflow_x_scroll()
            .flex_none();
        for (i, label) in chip_data {
            let text = volna_core::data::text::truncate_ref(&label, 64);
            chips = chips.child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .bg(t.selection.bg)
                    .rounded_sm()
                    .child(
                        Button::new(("edit-filter", i))
                            .small()
                            .ghost()
                            .label(text)
                            .tooltip(label)
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.table_filters
                                    .as_ref()
                                    .unwrap()
                                    .update(cx, |f, cx| f.edit(i, window, cx));
                            })),
                    )
                    .child(
                        Button::new(("erase-filter", i))
                            .small()
                            .compact()
                            .ghost()
                            .icon(gpui_kit::component::Icon::empty().path(IconName::X.path()))
                            .accessibility_label("Remove filter")
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.table_command(
                                    TableCommand::SetFilter {
                                        source_index: i,
                                        filter: None,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    ),
            );
        }
        Some(chips.into_any_element())
    }

    fn hidden_filter_editor(
        table: &TableModel,
        filters: &Entity<crate::table_filters::FilterRow>,
        cx: &Context<Self>,
    ) -> Option<gpui_kit::Div> {
        let i = filters.read(cx).extra()?;
        let t = *theme(cx);
        if i >= table.columns.len() || table.columns.is_visible(i) {
            return None;
        }
        Some(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .h(px(32.0 * t.zoom))
                .child(
                    div()
                        .max_w(px(200.0 * t.zoom))
                        .truncate()
                        .child(table.column_title(i).to_owned()),
                )
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .child(filters.read(cx).extra_input()?),
                )
                .child(
                    Button::new("close-extra")
                        .small()
                        .ghost()
                        .label("Close")
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.table_filters
                                .as_ref()
                                .unwrap()
                                .update(cx, super::table_filters::FilterRow::dismiss);
                        })),
                ),
        )
    }

    fn table_key_down(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        has_active: bool,
        is_generator: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use volna_core::table::RowNavigation;
        if self
            .table_columns
            .as_ref()
            .is_some_and(|p| p.read(cx).contains_focus(window, cx))
        {
            return;
        }
        if [&self.table_search, &self.table_jump].iter().any(|input| {
            input
                .as_ref()
                .is_some_and(|i| i.read(cx).focus_handle(cx).is_focused(window))
        }) {
            if event.keystroke.key == "escape" {
                self.focus.focus(window, cx);
                cx.notify();
            }
            return;
        }
        if self
            .table_filters
            .as_ref()
            .is_some_and(|row| row.read(cx).contains_focus(window, cx))
        {
            return;
        }
        let key = event.keystroke.key.as_str();
        let modifiers = crate::app::to_modifiers(event.keystroke.modifiers);
        let direction = match key {
            "home" => Some(RowNavigation::First),
            "end" => Some(RowNavigation::Last),
            "up" => Some(RowNavigation::Previous),
            "down" => Some(RowNavigation::Next),
            "pageup" => Some(RowNavigation::Page(-1)),
            "pagedown" => Some(RowNavigation::Page(1)),
            _ => None,
        };
        if key == "escape"
            && let Some(p) = &self.table_columns
            && p.read(cx).mode().is_some()
        {
            p.update(cx, |p, cx| p.close(window, cx));
            cx.stop_propagation();
        } else if matches!(key, "/" | "g") && !modifiers.secondary() {
            let input = if key == "/" {
                &self.table_search
            } else {
                &self.table_jump
            };
            if let Some(input) = input {
                if key == "g" {
                    input.update(cx, |field, cx| field.set_value("", window, cx));
                }
                input.read(cx).focus_handle(cx).focus(window, cx);
            }
            cx.stop_propagation();
        } else if key == "enter" && has_active {
            if modifiers.secondary() && is_generator {
                self.show_transaction(window, cx);
            } else {
                self.toggle_picker(Mode::Inspect, window, cx);
            }
            cx.stop_propagation();
        } else if key == "escape" {
            self.table_command(TableCommand::ClearSelection, window, cx);
            cx.stop_propagation();
        } else if let Some(direction) = direction {
            self.table_command(
                TableCommand::Navigate {
                    direction,
                    extend: modifiers.shift,
                },
                window,
                cx,
            );
            cx.stop_propagation();
        } else if key.eq_ignore_ascii_case("c") && modifiers.secondary() {
            self.copy_table_row(cx);
            cx.stop_propagation();
        }
    }

    fn table_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Entity<InputState>) {
        let search = self
            .table_search
            .get_or_insert_with(|| {
                let input = cx
                    .new(|cx| InputState::new(window, cx).placeholder("Search visible values · /"));
                cx.subscribe_in(&input, window, |view, input, event, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        let text = input.read(cx).value().to_string();
                        view.table_command(TableCommand::Search(text), window, cx);
                        let focus = view.focus.clone();
                        window.on_next_frame(move |window, cx| focus.focus(window, cx));
                    }
                })
                .detach();
                input
            })
            .clone();
        let jump = self
            .table_jump
            .get_or_insert_with(|| {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("Row"));
                cx.subscribe_in(&input, window, |view, input, event, window, cx| {
                    if !matches!(event, InputEvent::PressEnter { .. }) {
                        return;
                    }
                    let row = input
                        .read(cx)
                        .value()
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .and_then(|v| v.checked_sub(1));
                    drop(view.ws.update(cx, |ws, cx| {
                        let command = match row {
                            Some(i)
                                if ws
                                    .app
                                    .panels
                                    .get(view.id)
                                    .and_then(|p| p.kind.table())
                                    .is_some_and(|t| i < t.len()) =>
                            {
                                Command::Table(view.id, TableCommand::GoTo(i))
                            }
                            _ => Command::Notice(
                                "Choose a row within this table, starting at 1.".into(),
                            ),
                        };
                        ws.dispatch_if_current(view.generation, command, Some(window), cx);
                    }));
                    let focus = view.focus.clone();
                    window.on_next_frame(move |window, cx| focus.focus(window, cx));
                })
                .detach();
                input
            })
            .clone();
        (search, jump)
    }

    fn table_footer(
        table: &TableModel,
        ordinal: Option<u64>,
        mode: Option<Mode>,
        jump: &Entity<InputState>,
        cx: &Context<Self>,
    ) -> gpui_kit::Div {
        let t = *theme(cx);
        let selected = table.selection_count();
        let status = table_status(table);
        let narrow = table.layout.bounds.width() < 520.0 * t.zoom;
        let mut footer = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .px_1()
            .min_h(px(30.0 * t.zoom))
            .flex_none()
            .bg(t.panel.bg)
            .text_color(t.panel.text_muted)
            .text_size(px(t.ui_size_small))
            .child(
                div()
                    .id("table-status")
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .child(status.clone())
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(status.clone()).build(window, cx)
                    }),
            )
            .when(!narrow, |el| el.child("Row"))
            .child(
                div()
                    .w(px(if narrow { 58.0 } else { 78.0 } * t.zoom))
                    .child(Input::new(jump).small().aria_label("Go to row")),
            );
        for (name, icon, tooltip, command) in [
            (
                "table-first",
                IconName::TableFirst,
                "First row (Home)",
                TableCommand::Navigate {
                    direction: volna_core::table::RowNavigation::First,
                    extend: false,
                },
            ),
            (
                "table-previous",
                IconName::TablePrevious,
                "Previous row (Arrow Up)",
                TableCommand::Navigate {
                    direction: volna_core::table::RowNavigation::Previous,
                    extend: false,
                },
            ),
            (
                "table-next",
                IconName::TableNext,
                "Next row (Arrow Down)",
                TableCommand::Navigate {
                    direction: volna_core::table::RowNavigation::Next,
                    extend: false,
                },
            ),
            (
                "table-last",
                IconName::TableLast,
                "Last row (End)",
                TableCommand::Navigate {
                    direction: volna_core::table::RowNavigation::Last,
                    extend: false,
                },
            ),
        ] {
            if narrow && matches!(name, "table-first" | "table-last") {
                continue;
            }
            footer = footer.child(
                action_button(
                    name,
                    gpui_kit::component::Icon::empty().path(icon.path()),
                    cx,
                )
                .tooltip(tooltip)
                .ghost()
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.table_command(command.clone(), window, cx);
                })),
            );
        }
        if ordinal.is_some() || selected > 0 {
            footer = footer.child(
                Button::new("copy-table")
                    .small()
                    .ghost()
                    .label(if narrow {
                        "Copy".to_owned()
                    } else if selected > 1 {
                        format!("Copy {selected} rows")
                    } else {
                        "Copy TSV".to_owned()
                    })
                    .tooltip("Copy selected rows with headings")
                    .on_click(cx.listener(|view, _, _, cx| view.copy_table_row(cx))),
            );
            if ordinal.is_some() {
                footer = footer.child(
                    Button::new("inspect-table")
                        .small()
                        .ghost()
                        .label("Inspect")
                        .selected(mode == Some(Mode::Inspect))
                        .tooltip("Inspect selected row (Enter)")
                        .on_click(cx.listener(|view, _, window, cx| {
                            view.toggle_picker(Mode::Inspect, window, cx);
                        })),
                );
            }
        }
        footer
    }

    fn show_transaction(&self, window: &mut Window, cx: &mut Context<Self>) {
        drop(self.ws.update(cx, |ws, cx| {
            ws.dispatch_if_current(
                self.generation,
                Command::ShowTransaction { from: self.id },
                Some(window),
                cx,
            );
        }));
    }

    fn copy_table_row(&mut self, cx: &mut Context<Self>) {
        let Some(owner) = self.ws.upgrade() else {
            return;
        };
        let Some(copy) = owner
            .read(cx)
            .app
            .panels
            .get(self.id)
            .and_then(|panel| panel.kind.table())
            .map(volna_core::table::TableModel::copy_task)
        else {
            return;
        };
        let generation = self.generation;
        self.table_copy = Some(cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { copy() }).await;
            drop(this.update(cx, |_, cx| {
                if owner.read(cx).app.doc.generation() == generation {
                    crate::app::Workspace::copy_result(&owner, generation, Some(result), cx);
                }
            }));
        }));
    }

    fn toggle_picker(&self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(picker) = &self.table_columns {
            picker.update(cx, |picker, cx| picker.toggle(mode, window, cx));
        }
    }
}
