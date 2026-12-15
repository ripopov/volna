//! Searchable column controls over the loaded generator's attribute catalogue.

use crate::app::Workspace;
use crate::theme::{ThemePx, theme};
use gpui_kit::component::{
    Icon, Selectable, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, Render, ScrollStrategy,
    UniformListScrollHandle, WeakEntity, Window, div, uniform_list,
};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{Arc, Weak},
};
use volna_core::Command;
use volna_core::icons::IconName;
use volna_trace::data::loaded_tracks::GeneratorRows;
use volna_trace::data::transactions::{AttributeType, AttributeValue};

use volna_core::panels::PanelId;
use volna_core::table::columns::{ColumnPreview, ColumnRef, TransactionColumn};
use volna_core::table::{TableCommand, TableModel};

gpui_kit::actions!(
    table_columns,
    [
        NextAttribute,
        PreviousAttribute,
        ToggleAttribute,
        CloseColumns
    ]
);

pub(crate) fn init(cx: &mut App) {
    use gpui_kit::{KeyBinding, NoAction};
    cx.bind_keys([
        KeyBinding::new("down", NextAttribute, Some("ColumnPicker")),
        KeyBinding::new("up", PreviousAttribute, Some("ColumnPicker")),
        KeyBinding::new("enter", NoAction, Some("ColumnPicker")),
        KeyBinding::new("space", NoAction, Some("ColumnPicker")),
        KeyBinding::new("escape", CloseColumns, Some("ColumnPicker")),
        KeyBinding::new("down", NextAttribute, Some("ColumnSearch > Input")),
        KeyBinding::new("up", PreviousAttribute, Some("ColumnSearch > Input")),
        KeyBinding::new("enter", ToggleAttribute, Some("ColumnSearch > Input")),
        KeyBinding::new("space", NoAction, Some("ColumnSearch > Input")),
        KeyBinding::new("escape", CloseColumns, Some("ColumnSearch > Input")),
    ]);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Fields,
    Visible,
    Inspect,
}

#[derive(Clone, Copy)]
enum Field {
    Column(usize),
    Attribute(usize),
    Member(usize),
}

// A shared map may appear through many paths. Bound both expansion and label storage.
#[derive(Default)]
struct MemberPaths {
    fields: Vec<Rc<TransactionColumn>>,
    bytes: usize,
}

impl MemberPaths {
    fn finish(mut self) -> Vec<Rc<TransactionColumn>> {
        self.fields.sort_by(|a, b| a.title().cmp(b.title()));
        self.fields.dedup();
        self.fields
    }

    fn fits(&self, bytes: usize) -> bool {
        self.fields.len() < 4096 && self.bytes + bytes <= 256 * 1024
    }

    fn collect(&mut self, path: &mut Vec<String>, value: &AttributeValue) {
        if path.len() >= 16 {
            return;
        }
        let AttributeValue::Map(items) = value.resolved() else {
            return;
        };
        for (key, value) in items {
            let bytes = path.iter().map(String::len).sum::<usize>() + key.len() + path.len();
            if !self.fits(bytes) {
                break;
            }
            self.bytes += bytes;
            path.push(key.clone());
            self.fields
                .push(Rc::new(TransactionColumn::member(path.clone())));
            self.collect(path, value);
            path.pop();
        }
    }
}

#[derive(Default)]
struct Members {
    generator: Weak<GeneratorRows>,
    selected: Option<usize>,
    may_have_maps: bool,
    catalogue: Vec<Rc<TransactionColumn>>,
    fields: Vec<Rc<TransactionColumn>>,
}

impl Members {
    fn load_catalogue(&mut self, g: &Arc<GeneratorRows>) {
        self.generator = Arc::downgrade(g);
        self.may_have_maps = false;
        let mut paths = MemberPaths::default();
        for a in g.attribute_catalogue() {
            if !matches!(a.value_type, AttributeType::Map | AttributeType::Mixed) {
                continue;
            }
            self.may_have_maps = true;
            if !paths.fits(1) {
                break;
            }
            if let Some(attr) = g.transactions()[a.example_row]
                .attributes
                .iter()
                .find(|item| item.key == a.key)
            {
                paths.collect(&mut vec![a.key.clone()], &attr.value);
            }
        }
        self.catalogue = paths.finish();
    }

    fn update(&mut self, g: &Arc<GeneratorRows>, selected: Option<usize>) {
        if !self.generator.ptr_eq(&Arc::downgrade(g)) {
            self.load_catalogue(g);
        } else if self.selected == selected {
            return;
        }
        self.selected = selected;
        let mut paths = MemberPaths::default();
        if let Some(tx) = selected.and_then(|i| g.transactions().get(i)) {
            for attr in tx.attributes.iter() {
                if matches!(attr.value.resolved(), AttributeValue::Map(_)) {
                    paths.collect(&mut vec![attr.key.to_string()], &attr.value);
                }
            }
        }
        if paths.fields.is_empty() {
            self.fields.clone_from(&self.catalogue);
            return;
        }
        let selected_paths: HashSet<_> = paths.fields.iter().cloned().collect();
        for field in &self.catalogue {
            if selected_paths.contains(field) {
                continue;
            }
            let bytes = field.title().len();
            if !paths.fits(bytes) {
                break;
            }
            paths.bytes += bytes;
            paths.fields.push(field.clone());
        }
        self.fields = paths.finish();
    }
}

pub(crate) struct ColumnPicker {
    ws: WeakEntity<Workspace>,
    panel: PanelId,
    generation: u64,
    filters: Entity<crate::table_filters::FilterRow>,
    parent: FocusHandle,
    focus: FocusHandle,
    search: Entity<InputState>,
    mode: Option<Mode>,
    active: usize,
    rows: Vec<Field>,
    members: Members,
    visible: Vec<usize>,
    snapshot: Option<volna_core::table::columns::ColumnSet>,
    scroll: UniformListScrollHandle,
}

impl ColumnPicker {
    pub fn new(
        ws: WeakEntity<Workspace>,
        panel: PanelId,
        generation: u64,
        filters: Entity<crate::table_filters::FilterRow>,
        parent: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Find a column or path"));
        cx.subscribe(&search, |view, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                view.snapshot = None;
                view.active = 0;
                view.scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
        })
        .detach();
        Self {
            ws,
            panel,
            generation,
            filters,
            parent,
            focus: cx.focus_handle(),
            search,
            mode: None,
            active: 0,
            rows: Vec::new(),
            members: Members::default(),
            visible: Vec::new(),
            snapshot: None,
            scroll: UniformListScrollHandle::new(),
        }
    }

    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
    }
    pub fn mode(&self) -> Option<Mode> {
        self.mode
    }
    pub fn toggle(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Some(mode) || (mode == Mode::Fields && self.mode == Some(Mode::Visible)) {
            self.close(window, cx);
            return;
        }
        self.open(mode, window, cx);
    }
    fn open(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        self.snapshot = None;
        self.mode = Some(mode);
        self.active = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.search
            .update(cx, |input, cx| input.set_value("", window, cx));
        if mode == Mode::Inspect {
            self.parent.focus(window, cx);
        } else {
            self.search.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }
    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = None;
        self.rows.clear();
        self.members = Members::default();
        self.snapshot = None;
        self.parent.focus(window, cx);
        cx.notify();
    }

    fn dispatch(&self, command: TableCommand, window: &mut Window, cx: &mut Context<Self>) {
        drop(self.ws.update(cx, |ws, cx| {
            ws.dispatch_if_current(
                self.generation,
                Command::Table(self.panel, command),
                Some(window),
                cx,
            );
        }));
        cx.notify();
    }

    fn table<'a>(&self, cx: &'a App) -> Option<&'a TableModel> {
        self.ws
            .upgrade()?
            .read(cx)
            .app
            .panels
            .get(self.panel)?
            .kind
            .table()
    }

    fn fields(&mut self, table: &TableModel, cx: &App) {
        let generator = table.loaded_generator();
        let selected = table.active_ordinal().and_then(|o| table.source_index(o));
        if self.snapshot.as_ref() == Some(table.columns.get())
            && (self.mode == Some(Mode::Visible)
                || match generator {
                    None => self.members.generator.ptr_eq(&Weak::new()),
                    Some(g) => {
                        self.members.selected == selected
                            && self.members.generator.ptr_eq(&Arc::downgrade(g))
                    }
                })
        {
            return;
        }
        self.snapshot = Some(table.columns.get().clone());
        let query = self.search.read(cx).value().to_lowercase();
        let matches = |s: &str| query.is_empty() || s.to_lowercase().contains(&query);
        let matches_column = |i| {
            matches(table.column_title(i))
                || table
                    .transaction_column(i)
                    .and_then(TransactionColumn::attribute_key)
                    .is_some_and(matches)
                || (matches("cycle")
                    && matches!(
                        table.transaction_column(i),
                        Some(
                            TransactionColumn::Begin
                                | TransactionColumn::Duration
                                | TransactionColumn::End
                        )
                    )
                    && table.column_format_badge(i).is_some())
        };
        self.rows.clear();
        self.visible = table.columns.visible_indices().collect();
        if self.mode == Some(Mode::Visible) {
            self.rows.extend(
                self.visible
                    .iter()
                    .copied()
                    .filter(|&i| matches_column(i))
                    .map(Field::Column),
            );
            return;
        }
        let Some(g) = generator else {
            self.members = Members::default();
            self.rows.extend(
                (0..table.columns.len())
                    .filter(|&i| matches_column(i))
                    .map(Field::Column),
            );
            return;
        };
        self.members.update(g, selected);
        let mut attributes = HashMap::new();
        let mut members = HashMap::new();
        for i in 0..table.columns.len() {
            match table.transaction_column(i) {
                Some(TransactionColumn::Attribute(key)) => {
                    attributes.insert(key.as_str(), i);
                }
                Some(field @ TransactionColumn::Member { .. }) => {
                    members.insert(field, i);
                }
                _ if matches_column(i) => self.rows.push(Field::Column(i)),
                _ => {}
            }
        }
        for (i, a) in g.attribute_catalogue().iter().enumerate() {
            if a.key == "vtr.label" {
                continue;
            }
            if let Some(j) = attributes.remove(a.key.as_str()) {
                if matches_column(j) {
                    self.rows.push(Field::Column(j));
                }
            } else if matches(&a.key) {
                self.rows.push(Field::Attribute(i));
            }
        }
        for (i, field) in self.members.fields.iter().enumerate() {
            let row = members
                .remove(field.as_ref())
                .map_or(Field::Member(i), Field::Column);
            if matches(field.title()) {
                self.rows.push(row);
            }
        }
        let mut other: Vec<_> = attributes
            .into_values()
            .chain(members.into_values())
            .collect();
        other.sort_unstable();
        self.rows.extend(
            other
                .into_iter()
                .filter(|&i| matches_column(i))
                .map(Field::Column),
        );
    }

    fn new_column(&self, field: Field, table: &TableModel) -> Option<TransactionColumn> {
        match field {
            Field::Column(_) => None,
            Field::Attribute(i) => Some(TransactionColumn::Attribute(
                table
                    .loaded_generator()?
                    .attribute_catalogue()
                    .get(i)?
                    .key
                    .clone(),
            )),
            Field::Member(i) => self
                .members
                .fields
                .get(i)
                .map(|field| field.as_ref().clone()),
        }
    }

    fn move_active(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        self.active = self
            .active
            .saturating_add_signed(step)
            .min(self.rows.len() - 1);
        self.scroll
            .scroll_to_item(self.active, ScrollStrategy::Nearest);
        self.focus.focus(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn toggle_row(&self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = self.table(cx) else { return };
        let command = match self.rows.get(index) {
            Some(Field::Column(i)) => table
                .transaction_column(*i)
                .map_or(TableCommand::ToggleSignalColumn(*i), |col| {
                    TableCommand::ToggleTransactionColumn(col.clone())
                }),
            Some(field) => {
                let Some(column) = self.new_column(*field, table) else {
                    return;
                };
                TableCommand::ToggleTransactionColumn(column)
            }
            None => return,
        };
        self.dispatch(command, window, cx);
    }

    fn filter(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        let index = if let Field::Column(i) = field {
            i
        } else {
            let Some(table) = self.table(cx) else { return };
            let Some(column) = self.new_column(field, table) else {
                return;
            };
            let index = table.columns.len();
            self.dispatch(TableCommand::RegisterColumn(column), window, cx);
            index
        };
        let Some(table) = self.table(cx) else { return };
        if self.mode == Some(Mode::Inspect)
            && index < table.columns.len()
            && let Some(filter) = table
                .active_ordinal()
                .and_then(|o| table.cell_filter(o, index))
        {
            self.dispatch(
                TableCommand::SetFilter {
                    source_index: index,
                    filter: Some(filter),
                },
                window,
                cx,
            );
            self.parent.focus(window, cx);
            return;
        }
        self.close(window, cx);
        self.filters
            .update(cx, |row, cx| row.edit(index, window, cx));
    }

    fn field_label(&self, name: &str, cx: &App) -> gpui_kit::StyledText {
        let text = gpui_kit::StyledText::new(gpui_kit::SharedString::from(name.to_owned()));
        let query = self.search.read(cx).value();
        if query.is_empty() {
            return text;
        }
        let lower = name.to_lowercase();
        let needle = query.to_lowercase();
        // Lowercasing can change byte offsets in Unicode field names.
        let highlight = lower
            .find(&needle)
            .filter(|_| lower.len() == name.len())
            .map(|start| start..start + needle.len())
            .filter(|range| name.get(range.clone()).is_some());
        text.with_highlights(highlight.map(|range| {
            (
                range,
                gpui_kit::HighlightStyle {
                    color: Some(theme(cx).panel.icon_accent),
                    ..Default::default()
                },
            )
        }))
    }

    fn row(
        &self,
        position: usize,
        table: &TableModel,
        ordinal: Option<u64>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = *theme(cx);
        let field = self.rows[position];
        let inspect = self.mode == Some(Mode::Inspect);
        let generator = table.loaded_generator();
        let checked = matches!(field, Field::Column(i) if table.columns.is_visible(i));
        let preview = |column| table.column_preview(column, ordinal, !inspect);
        let ColumnPreview {
            title: name,
            value,
            attribute: attr,
        } = match field {
            Field::Column(i) => preview(ColumnRef::Registered(i)),
            Field::Member(i) => preview(ColumnRef::Available(&self.members.fields[i])),
            Field::Attribute(_) => {
                let Some(column) = self.new_column(field, table) else {
                    return div().into_any_element();
                };
                preview(ColumnRef::Available(&column))
            }
        };
        let hint = if let Some(attr) = attr {
            format!("{} · {} · {value}", attr.key, attr.value_type.name())
        } else if let Field::Column(index) = field
            && matches!(
                table.transaction_column(index),
                Some(TransactionColumn::Attribute(_))
            )
        {
            format!("{name} · No values in this source")
        } else {
            format!("{name} · {value}")
        };
        let mut row = div()
            .id(("column-option", position))
            .w_full()
            .h(t.px(46.0))
            .flex()
            .items_center()
            .gap_1()
            .rounded_sm()
            .when(position == self.active && !inspect, |el| el.bg(t.hover.bg))
            .child(
                Checkbox::new(("column-check", position))
                    .checked(checked)
                    .accessibility_label(name.clone())
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px_1()
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.toggle_row(position, window, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .flex_1()
                            .child(div().truncate().child(self.field_label(&name, cx)))
                            .child(
                                div()
                                    .truncate()
                                    .font_family(t.mono_font)
                                    .text_size(gpui_kit::px(t.ui_size_small))
                                    .text_color(t.panel.text_muted)
                                    .child(value),
                            ),
                    ),
            )
            .tooltip_show_delay(crate::ui::tooltip::delay(cx))
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(hint.clone()).build(window, cx)
            });
        if self.mode == Some(Mode::Visible)
            && let Field::Column(index) = field
            && table.transaction_column(index).is_some()
        {
            let visible = &self.visible;
            let pos = visible.iter().position(|&i| i == index).unwrap();
            for (dir, icon, before) in [
                (
                    "left",
                    IconName::ArrowLeft,
                    pos.checked_sub(1).map(|p| Some(visible[p])),
                ),
                (
                    "right",
                    IconName::ArrowRight,
                    (pos + 1 < visible.len()).then(|| visible.get(pos + 2).copied()),
                ),
            ] {
                if let Some(before) = before {
                    row = row.child(
                        Button::new((dir, position))
                            .small()
                            .compact()
                            .ghost()
                            .icon(Icon::empty().path(icon.path()))
                            .tooltip(format!("Move {name} {dir}"))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.dispatch(
                                    TableCommand::MoveColumn {
                                        source_index: index,
                                        before,
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    );
                }
            }
        } else {
            if let (Some(a), Some(generator)) = (attr, generator)
                && !inspect
            {
                row = row.child(
                    div()
                        .text_size(gpui_kit::px(t.ui_size_small))
                        .text_color(t.panel.text_muted)
                        .child(format!("{}/{}", a.rows, generator.transactions().len())),
                );
            }
            row = row.child(
                Button::new(("filter-column", position))
                    .small()
                    .compact()
                    .ghost()
                    .icon(Icon::empty().path(IconName::ListFilter.path()))
                    .tooltip(if inspect {
                        format!("Match {name} or edit filter")
                    } else {
                        format!("Filter {name}")
                    })
                    .on_click(
                        cx.listener(move |view, _, window, cx| view.filter(field, window, cx)),
                    ),
            );
        }
        row.into_any_element()
    }
}

impl Render for ColumnPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *theme(cx);
        let Some(table) = self.table(cx) else {
            return div().into_any_element();
        };
        let inspect = self.mode == Some(Mode::Inspect);
        self.fields(table, cx);
        self.active = self.active.min(self.rows.len().saturating_sub(1));
        let ordinal = table
            .active_ordinal()
            .or_else(|| (!inspect && !table.is_empty()).then_some(table.viewport.top));
        let title = if inspect {
            ordinal.map_or_else(|| "Select a row".into(), |o| format!("Row {}", o + 1))
        } else {
            "Columns".to_owned()
        };
        let mut root = div()
            .id("table-column-picker")
            .debug_selector(|| "table-column-picker".into())
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(t.panel.bg)
            .text_color(t.panel.text)
            .border_l_1()
            .border_color(t.border_variant)
            .track_focus(&self.focus)
            .key_context("ColumnPicker")
            .on_key_down(
                cx.listener(|view, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if view.focus.is_focused(window)
                        && matches!(event.keystroke.key.as_str(), "enter" | "space")
                    {
                        view.toggle_row(view.active, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .on_action(
                cx.listener(|view, _: &NextAttribute, window, cx| view.move_active(1, window, cx)),
            )
            .on_action(cx.listener(|view, _: &PreviousAttribute, window, cx| {
                view.move_active(-1, window, cx);
            }))
            .on_action(cx.listener(|view, _: &ToggleAttribute, window, cx| {
                view.toggle_row(view.active, window, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|view, _: &CloseColumns, window, cx| {
                view.close(window, cx);
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(title)
                    .child(
                        Button::new("columns-close")
                            .small()
                            .ghost()
                            .icon(Icon::empty().path(IconName::X.path()))
                            .accessibility_label("Close sidebar")
                            .on_click(cx.listener(|view, _, window, cx| view.close(window, cx))),
                    ),
            )
            .child(
                div()
                    .key_context("ColumnSearch")
                    .child(Input::new(&self.search).small()),
            );
        if let Some(info) = table.source_info() {
            root = root.child(
                div()
                    .id("table-source")
                    .truncate()
                    .text_color(t.panel.text_muted)
                    .text_size(gpui_kit::px(t.ui_size_small))
                    .child(info.lines().next().unwrap_or_default().to_owned())
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(info.clone()).build(window, cx)
                    }),
            );
        }
        if !inspect {
            let mut tabs = div().flex().gap_1();
            for (id, mode, label) in [
                ("fields", Mode::Fields, "Fields".to_owned()),
                (
                    "visible-fields",
                    Mode::Visible,
                    format!("Visible · {}", self.visible.len()),
                ),
            ] {
                tabs = tabs.child(
                    Button::new(id)
                        .small()
                        .ghost()
                        .selected(self.mode == Some(mode))
                        .label(label)
                        .on_click(
                            cx.listener(move |view, _, window, cx| view.open(mode, window, cx)),
                        ),
                );
            }
            root = root.child(tabs);
            if self.mode == Some(Mode::Fields) && self.members.may_have_maps {
                root = root.child(
                    div()
                        .text_size(gpui_kit::px(t.ui_size_small))
                        .text_color(t.panel.text_muted)
                        .child("Nested fields come from examples and the selected row. Select another row to find more."),
                );
            }
        }
        let list = uniform_list(
            "table-field-list",
            self.rows.len(),
            cx.processor(move |view, range: std::ops::Range<usize>, _, cx| {
                let Some(table) = view.table(cx) else {
                    return Vec::new();
                };
                range
                    .filter_map(|i| view.rows.get(i).map(|_| view.row(i, table, ordinal, cx)))
                    .collect()
            }),
        )
        .track_scroll(&self.scroll)
        .flex_1()
        .min_h_0()
        .w_full();
        root.when(self.rows.is_empty(), |el| el.child("No matching fields"))
            .child(list)
            .when(
                !inspect || (table.loaded_generator().is_some() && ordinal.is_some()),
                |el| {
                    el.child(
                        Button::new("columns-reset")
                            .small()
                            .ghost()
                            .label(if inspect {
                                "Open transaction"
                            } else {
                                "Reset columns"
                            })
                            .on_click(cx.listener(move |view, _, window, cx| {
                                if inspect {
                                    drop(view.ws.update(cx, |ws, cx| {
                                        ws.dispatch_if_current(
                                            view.generation,
                                            Command::ShowTransaction { from: view.panel },
                                            Some(window),
                                            cx,
                                        );
                                    }));
                                } else {
                                    view.dispatch(TableCommand::ResetColumns, window, cx);
                                }
                            })),
                    )
                },
            )
            .into_any_element()
    }
}
