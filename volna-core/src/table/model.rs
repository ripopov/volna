use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::sync::Arc;

use web_time::Instant;

use super::columns::{
    CellValue, ColumnPreview, ColumnRef, ColumnSet, TransactionColumn, TransactionColumns,
};
use super::copy::{CopyColumn, CopyRequest};
use super::format::{self, CellBitmask, FormatChoice, TableFormats};
use super::layout::{
    CELL_PADDING, ColumnHeader, HEADER_HEIGHT, MAX_COLUMN_WIDTH, MAX_PREPARED_ROWS, ROW_HEIGHT,
    RowViewport, TableLayout,
};
use super::selection::{RowOrder, RowSelection, SelectionMode};
use super::source::{Rows, TableSource};
use crate::data::translator::{TableCellStyle, Translated, Translator, Translators};
use crate::document::Document;
use crate::geometry::{MouseButton, Point, Rect};
use crate::nav::{Link, NavState};
use crate::scene::{FontRole, TextMeasure};
use crate::theme::Theme;
use crate::trace::Traced;
use crate::wave::model::PointerEvent;
use volna_trace::data::loaded_tracks::GeneratorRows;
use volna_trace::data::transactions::{AttributeType, Transaction, TransactionRef};
use volna_trace::data::{SignalHistory, SignalRef};
use volna_trace::remote::memory::{MemoryBudget, Reservation};

pub use crate::data::text::{COPY_BYTES, PREVIEW_BYTES};

pub const PANEL_BYTES: u64 = 4 * 1024 * 1024;
const FIT_PREVIEW_BYTES: usize = 16 * 1024;
// Leave half the panel reservation for row metadata and painting, even at the maximum row count.
const ROW_PREVIEW_BYTES: usize = PANEL_BYTES as usize / 2 / MAX_PREPARED_ROWS as usize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowIdentity {
    Transaction(TransactionRef),
    SignalTime(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedCell {
    pub text: String,
    pub bitmask: Option<CellBitmask>,
    pub changed: bool,
    pub missing: bool,
    pub status: Option<vtr::Status>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedRow {
    pub ordinal: u64,
    pub identity: RowIdentity,
    pub time: u64,
    pub cells: Vec<PreparedCell>,
    pub(super) duration: Option<i128>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedWindow {
    pub start: u64,
    pub end: u64,
    pub rows: Vec<PreparedRow>,
    pub bytes: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccessibleRow {
    pub ordinal: u64,
    pub label: String,
    pub selected: bool,
    pub active: bool,
    pub bounds: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableState {
    Loading,
    Ready,
    Empty,
    Failed(String),
    Refused(String),
    Unavailable,
}

struct SignalAxisBuild {
    histories: Vec<Arc<dyn SignalHistory>>,
    cursor: Vec<usize>,
    heap: BinaryHeap<Reverse<(u64, usize)>>,
    axis: Vec<u64>,
    upper_bytes: u64,
    reservation: Reservation,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum TableDrag {
    Vertical {
        grab: f32,
    },
    Horizontal {
        grab: f32,
    },
    Column {
        source_index: usize,
        start_x: f32,
        width: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowNavigation {
    First,
    Last,
    Previous,
    Next,
    Page(i8),
}

#[derive(Clone, Debug, PartialEq)]
pub enum TableCommand {
    ToggleFilters,
    Search(String),
    RevealFilter(usize),
    RegisterColumn(TransactionColumn),
    SetFilter {
        source_index: usize,
        filter: Option<super::filter::ColumnFilter>,
    },
    ClearFilters,
    SortColumn(usize),
    NumberFormat(String),
    ColumnFormat {
        source_index: usize,
        translator: Option<String>,
    },
    Scroll(f32),
    Select(u64),
    ToggleRow(u64),
    ExtendTo(u64),
    SelectAll,
    Navigate {
        direction: RowNavigation,
        extend: bool,
    },
    GoTo(u64),
    ToggleTransactionColumn(TransactionColumn),
    ShowTransactionColumn(TransactionColumn),
    ToggleSignalColumn(usize),
    MoveColumn {
        source_index: usize,
        before: Option<usize>,
    },
    ResizeColumn {
        source_index: usize,
        width: f32,
    },
    ResetColumns,
    ClearSelection,
    Cancel,
    Retry,
}

const TIME_FORMAT_RAW: &str = "time";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnFormatBadge {
    pub badge: String,
    pub name: String,
    pub inherited: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColumnPreset {
    AwaitingCatalogue,
    Records,
    Logs,
}

pub struct TableModel {
    pub source: TableSource,
    pub state: TableState,
    pub columns: crate::history::Journaled<ColumnSet>,
    pub widths: crate::history::Journaled<Vec<Option<f32>>>,
    pub formats: crate::history::Journaled<TableFormats>,
    translators: Translators,
    preset: ColumnPreset,
    label_chars: usize,
    description: Option<Arc<str>>,
    search: super::filter::Search,
    pub filters_visible: bool,
    pub filters: Vec<Option<super::filter::ColumnFilter>>,
    filter_unit: crate::trace::Unit,
    linked_clock: Option<(String, Arc<crate::clock::ClockTimeline>)>,
    pub viewport: RowViewport,
    pub active: Option<RowIdentity>,
    selection: RowSelection,
    pub nav: NavState,
    pub window: PreparedWindow,
    pub horizontal: f32,
    pub layout: TableLayout,
    pub request: u64,
    pub sort_requested: Option<super::sort::Sort>,
    pub query_error: Option<String>,
    query_order: Option<Arc<super::query::Order>>,
    query_job: Option<super::query::Job>,
    reveal_column: Option<usize>,
    drag: Option<TableDrag>,
    pointer: Option<Point>,
    rows: Rows,
    axis_build: Option<SignalAxisBuild>,
    signal_results: HashMap<Traced<SignalRef>, Result<Arc<dyn SignalHistory>, String>>,
    attached: bool,
    budget: MemoryBudget,
    panel_reservation: Option<Reservation>,
}

impl TableModel {
    pub(crate) fn for_document(
        source: TableSource,
        link: Link,
        budget: MemoryBudget,
        doc: &Document,
    ) -> Self {
        let track = source.generator_track().and_then(|track| {
            doc.session(track.trace)?
                .tracks()
                .iter()
                .find(|t| t.id == track.item)
        });
        let log = track.is_some_and(|t| t.kind == "LOG");
        let mut table = Self::new(source, link, budget, doc.translators.clone());
        table.description = track
            .and_then(|t| t.attributes.iter().find(|(k, _)| k == "vtr.description"))
            .and_then(|(_, v)| match v.resolved() {
                volna_trace::data::transactions::AttributeValue::Text(s) => {
                    Some(Arc::from(s.as_str()))
                }
                _ => None,
            });
        let base = doc.time_base();
        table.filter_unit = crate::trace::Unit {
            timescale: base.timescale,
            name: base.unit.map(str::to_owned),
        };
        table.linked_clock = table
            .source
            .generator_track()
            .and_then(|track| doc.clocks.linked(track))
            .and_then(|clock| {
                clock
                    .timeline()
                    .cloned()
                    .map(|timeline| (clock.name.clone(), timeline))
            });
        if log {
            table.preset = ColumnPreset::Logs;
            let columns = ColumnSet::Transactions(TransactionColumns::logs());
            let count = columns.len();
            table.columns.restore(columns);
            table.widths.restore(vec![None; count]);
            table.formats.restore(TableFormats::new(count));
            table.filters.resize(count, None);
        }
        table
    }

    #[must_use]
    pub fn new(
        source: TableSource,
        link: Link,
        budget: MemoryBudget,
        translators: Translators,
    ) -> Self {
        let columns = match &source {
            TableSource::Statistics(data) => ColumnSet::signals(data.signal_count()),
            TableSource::Generator(_) => ColumnSet::transactions_default(),
            TableSource::Signals(signals) => ColumnSet::signals(signals.len()),
        };
        let count = match &source {
            TableSource::Statistics(data) => data.signal_count() + 1,
            TableSource::Generator(_) => TransactionColumn::ALL.len(),
            TableSource::Signals(signals) => signals.len() + 1,
        };
        let mut nav = NavState::new();
        nav.link = link;
        let mut formats = TableFormats::new(count);
        if matches!(&source, TableSource::Statistics(data) if data.has_intervals()) {
            formats.columns[2] = Some("udec".into());
        }
        Self {
            source,
            state: TableState::Loading,
            columns: crate::history::Journaled::new(columns),
            widths: crate::history::Journaled::new(vec![None; count]),
            formats: crate::history::Journaled::new(formats),
            translators,
            preset: ColumnPreset::AwaitingCatalogue,
            label_chars: 0,
            description: None,
            search: Default::default(),
            filters_visible: false,
            filters: vec![None; count],
            filter_unit: crate::trace::Unit {
                timescale: -9,
                name: None,
            },
            linked_clock: None,
            viewport: RowViewport::default(),
            active: None,
            selection: RowSelection::default(),
            nav,
            window: PreparedWindow::default(),
            horizontal: 0.0,
            layout: TableLayout::default(),
            request: 0,
            sort_requested: None,
            query_error: None,
            query_order: None,
            query_job: None,
            reveal_column: None,
            drag: None,
            pointer: None,
            rows: Rows::None,
            axis_build: None,
            signal_results: HashMap::new(),
            attached: false,
            budget,
            panel_reservation: None,
        }
    }

    #[must_use]
    pub fn clone_view(&self) -> Self {
        let mut clone = Self::new(
            self.source.clone(),
            self.nav.link,
            self.budget.clone(),
            self.translators.clone(),
        );
        clone.columns = self.columns.clone();
        clone.preset = self.preset;
        clone.description.clone_from(&self.description);
        clone.search.clone_from(&self.search);
        clone.widths = self.widths.clone();
        clone.formats = self.formats.clone();
        clone.sort_requested = self.sort_requested;
        clone.filters.clone_from(&self.filters);
        clone.filters_visible = self.filters_visible;
        clone
    }

    pub fn attach(
        &mut self,
        doc: &mut Document,
        resident: &crate::wave::model::Resident,
    ) -> anyhow::Result<()> {
        if self.attached {
            return Ok(());
        }
        if self.panel_reservation.is_none() {
            match self.budget.reserve(PANEL_BYTES) {
                Ok(reservation) => {
                    self.panel_reservation = Some(reservation);
                    if matches!(self.state, TableState::Refused(_)) {
                        self.state = TableState::Loading;
                    }
                }
                Err(error) => {
                    self.state = TableState::Refused(format!(
                        "Table needs {PANEL_BYTES} bytes; admission failed: {error}"
                    ));
                }
            }
        }
        if matches!(self.state, TableState::Refused(_)) {
            return Ok(());
        }
        self.attached = true;
        self.nav.reset(Some(doc.limits()));
        match &mut self.source {
            TableSource::Statistics(data) => {
                data.validate()?;
                self.refresh(doc);
            }
            TableSource::Generator(source) => {
                let Some(track) = source.track() else {
                    self.state = TableState::Unavailable;
                    return Ok(());
                };
                doc.retain_table(track)?;
                self.refresh(doc);
            }
            TableSource::Signals(sources) => {
                let unresolved = sources.iter_mut().any(|source| {
                    !doc.hierarchy(source.trace)
                        .is_some_and(|hierarchy| source.resolve(hierarchy))
                });
                if unresolved {
                    self.state = TableState::Unavailable;
                    return Ok(());
                }
                for signal in sources.iter().filter_map(|source| source.signal) {
                    if let Some(history) = resident.get(&signal) {
                        self.signal_results.insert(signal, Ok(history.clone()));
                    } else {
                        doc.request_signal(signal);
                    }
                }
                self.refresh(doc);
            }
        }
        Ok(())
    }

    pub fn detach(&mut self, doc: &mut Document) {
        self.selection = RowSelection::default();
        self.reset_query();
        if !self.attached {
            return;
        }
        if let TableSource::Generator(source) = &self.source
            && let Some(track) = source.track()
        {
            doc.release_table(track);
        }
        self.attached = false;
        self.rows = Rows::None;
        self.axis_build = None;
        self.signal_results.clear();
        self.window = PreparedWindow::default();
        self.request = self.request.wrapping_add(1);
    }

    pub(crate) fn park(&mut self, doc: &mut Document) {
        self.detach(doc);
        self.panel_reservation = None;
    }

    pub fn signal_demand(&self) -> Box<dyn Iterator<Item = Traced<SignalRef>> + '_> {
        if !self.attached {
            return Box::new(std::iter::empty());
        }
        match &self.source {
            TableSource::Signals(sources) => Box::new(sources.iter().filter_map(|s| s.signal)),
            TableSource::Generator(_) | TableSource::Statistics(_) => Box::new(std::iter::empty()),
        }
    }

    #[must_use]
    pub fn histories(&self) -> Vec<(Traced<SignalRef>, Arc<dyn SignalHistory>)> {
        self.signal_results
            .iter()
            .filter_map(|(&signal, result)| result.as_ref().ok().map(|h| (signal, h.clone())))
            .collect()
    }

    pub fn finish_signal(
        &mut self,
        signal: Traced<SignalRef>,
        result: Result<Arc<dyn SignalHistory>, String>,
    ) {
        if self.attached && self.signal_demand().any(|wanted| wanted == signal) {
            self.signal_results.insert(signal, result);
        }
    }

    pub(crate) fn upgrade(&mut self, doc: &Document, previous: &Arc<GeneratorRows>) {
        if !self
            .loaded_generator()
            .is_some_and(|rows| Arc::ptr_eq(rows, previous))
        {
            return;
        }
        let Some(Ok(rows)) = self
            .source
            .generator_track()
            .and_then(|track| doc.table_rows(track))
        else {
            return;
        };
        // Full activity adds children to the same immutable owner rows. Keep
        // source ordinals, prepared cells and indexes, including selection ranges.
        if let Some(order) = &mut self.query_order {
            Arc::make_mut(order).use_generator(rows);
        }
        self.selection.use_generator(rows);
        self.rows = Rows::Generator(rows.clone());
    }

    pub fn refresh(&mut self, doc: &Document) {
        let base = doc.time_base();
        let unit = crate::trace::Unit {
            timescale: base.timescale,
            name: base.unit.map(str::to_owned),
        };
        if self.filter_unit != unit {
            self.filter_unit = unit;
            self.query_changed();
        }
        let linked_clock = self
            .source
            .generator_track()
            .and_then(|track| doc.clocks.linked(track))
            .and_then(|clock| {
                clock
                    .timeline()
                    .cloned()
                    .map(|timeline| (clock.name.clone(), timeline))
            });
        let clock_changed = match (&self.linked_clock, &linked_clock) {
            (None, None) => false,
            (Some((a_name, a_tl)), Some((b_name, b_tl))) => {
                a_name != b_name || !Arc::ptr_eq(a_tl, b_tl)
            }
            _ => true,
        };
        if clock_changed {
            let previous = self.filter_clock();
            self.linked_clock = linked_clock;
            self.time_display_changed(previous);
        }
        if matches!(self.state, TableState::Refused(_)) || !self.attached {
            return;
        }
        match &self.source {
            TableSource::Statistics(data) => {
                if matches!(self.rows, Rows::None) {
                    let bytes = (data.len() * size_of::<u64>()) as u64;
                    let reservation = match self.budget.reserve(bytes) {
                        Ok(reservation) => reservation,
                        Err(error) => {
                            self.state = TableState::Refused(format!(
                                "Interval statistics need {bytes} bytes: {error}"
                            ));
                            return;
                        }
                    };
                    self.rows = Rows::Signals {
                        histories: data.histories(),
                        axis: Some(
                            (0..data.len())
                                .map(|index| data.row(index).expect("statistics row").start)
                                .collect(),
                        ),
                        axis_reservation: Some(Arc::new(reservation)),
                    };
                    self.state = if data.len() == 0 {
                        TableState::Empty
                    } else {
                        TableState::Ready
                    };
                }
            }
            TableSource::Generator(source) => {
                let Some(track) = source.track() else {
                    self.state = TableState::Unavailable;
                    return;
                };
                match doc.table_rows(track) {
                    None => self.state = TableState::Loading,
                    Some(Err(error)) => self.state = TableState::Failed(error.to_owned()),
                    Some(Ok(generator)) => {
                        if let Rows::Generator(previous) = &self.rows {
                            if Arc::ptr_eq(previous, generator) {
                                return;
                            }
                            let sort = self.sort_requested;
                            self.reset_query();
                            self.sort_requested = sort;
                        }
                        let empty = generator.transactions().is_empty();
                        self.set_generator(generator.clone());
                        if self.preset == ColumnPreset::AwaitingCatalogue {
                            self.keep_columns();
                            if self.unlabeled() {
                                self.columns.restore(ColumnSet::Transactions(
                                    TransactionColumns::unlabeled(),
                                ));
                                self.refresh_search();
                            }
                        }
                        self.state = if empty {
                            TableState::Empty
                        } else {
                            TableState::Ready
                        };
                        self.invalidate_window();
                    }
                }
            }
            TableSource::Signals(sources) => {
                if self.axis_build.is_some() {
                    self.state = TableState::Loading;
                    return;
                }
                if matches!(self.rows, Rows::Signals { .. })
                    && matches!(self.state, TableState::Ready | TableState::Empty)
                {
                    return;
                }
                let mut histories = Vec::with_capacity(sources.len());
                for source in sources {
                    let Some(signal) = source.signal else {
                        self.state = TableState::Unavailable;
                        return;
                    };
                    match self.signal_results.get(&signal) {
                        Some(Ok(history)) => histories.push(history.clone()),
                        Some(Err(error)) => {
                            self.state = TableState::Failed(error.clone());
                            return;
                        }
                        None => {
                            self.state = TableState::Loading;
                            return;
                        }
                    }
                }
                let started = self.begin_signal_rows(histories).and_then(|ready| {
                    if ready.is_none() {
                        self.advance_signal_axis(4096)
                    } else {
                        Ok(ready)
                    }
                });
                match started {
                    Ok(Some(empty)) => {
                        self.state = if empty {
                            TableState::Empty
                        } else {
                            TableState::Ready
                        }
                    }
                    Ok(None) => self.state = TableState::Loading,
                    Err(error) => self.state = TableState::Refused(format!("{error:#}")),
                }
                self.invalidate_window();
            }
        }
    }

    #[cfg(test)]
    fn build_signal_rows(
        &mut self,
        histories: Vec<Arc<dyn SignalHistory>>,
    ) -> anyhow::Result<bool> {
        if let Some(empty) = self.begin_signal_rows(histories)? {
            return Ok(empty);
        }
        loop {
            if let Some(empty) = self.advance_signal_axis(usize::MAX)? {
                return Ok(empty);
            }
        }
    }

    fn begin_signal_rows(
        &mut self,
        histories: Vec<Arc<dyn SignalHistory>>,
    ) -> anyhow::Result<Option<bool>> {
        if histories.len() <= 1 {
            let empty = histories.first().is_none_or(|h| h.is_empty());
            self.rows = Rows::Signals {
                histories,
                axis: None,
                axis_reservation: None,
            };
            return Ok(Some(empty));
        }
        let upper = histories.iter().try_fold(0u64, |sum, history| {
            sum.checked_add(history.len() as u64)
                .ok_or_else(|| anyhow::anyhow!("signal axis size overflow"))
        })?;
        let upper_bytes = upper
            .checked_mul(8)
            .ok_or_else(|| anyhow::anyhow!("signal axis size overflow"))?;
        let reservation = self.budget.reserve(upper_bytes).map_err(|error| {
            anyhow::anyhow!(
                "Signal axis needs at most {upper_bytes} bytes before merge; admission failed: {error}"
            )
        })?;
        let cursor = vec![0usize; histories.len()];
        let mut heap = BinaryHeap::new();
        for (index, history) in histories.iter().enumerate() {
            if !history.is_empty() {
                heap.push(Reverse((history.time(0), index)));
            }
        }
        let mut axis = Vec::new();
        axis.try_reserve_exact(usize::try_from(upper)?)?;
        self.axis_build = Some(SignalAxisBuild {
            histories,
            cursor,
            heap,
            axis,
            upper_bytes,
            reservation,
        });
        Ok(None)
    }

    fn advance_signal_axis(&mut self, limit: usize) -> anyhow::Result<Option<bool>> {
        let Some(build) = self.axis_build.as_mut() else {
            return Ok(None);
        };
        for _ in 0..limit {
            let Some(Reverse((next, signal))) = build.heap.pop() else {
                let SignalAxisBuild {
                    histories,
                    mut axis,
                    upper_bytes,
                    mut reservation,
                    ..
                } = self.axis_build.take().expect("active axis build");
                let actual = (axis.len() as u64)
                    .checked_mul(8)
                    .ok_or_else(|| anyhow::anyhow!("signal axis size overflow"))?;
                reservation.shrink(upper_bytes - actual)?;
                axis.shrink_to_fit();
                let empty = axis.is_empty();
                self.rows = Rows::Signals {
                    histories,
                    axis: Some(axis.into()),
                    axis_reservation: Some(Arc::new(reservation)),
                };
                return Ok(Some(empty));
            };
            if build.axis.last().copied() != Some(next) {
                build.axis.push(next);
            }
            let history = &build.histories[signal];
            let index = &mut build.cursor[signal];
            while *index < history.len() && history.time(*index) == next {
                *index += 1;
            }
            if *index < history.len() {
                build.heap.push(Reverse((history.time(*index), signal)));
            }
        }
        Ok(None)
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        let changed = self.nav.tick(now) | self.poll_query();
        if self.axis_build.is_none() {
            return changed || self.querying();
        }
        match self.advance_signal_axis(4096) {
            Ok(Some(empty)) => {
                self.state = if empty {
                    TableState::Empty
                } else {
                    TableState::Ready
                };
                self.invalidate_window();
                true
            }
            Ok(None) => true,
            Err(error) => {
                self.axis_build = None;
                self.state = TableState::Refused(format!("{error:#}"));
                true
            }
        }
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.axis_build.is_some() || self.nav.is_animating() || self.querying()
    }

    fn invalidate_window(&mut self) {
        self.request = self.request.wrapping_add(1);
        self.window = PreparedWindow::default();
    }

    #[must_use]
    pub fn source_index(&self, ordinal: u64) -> Option<usize> {
        if ordinal >= self.len() {
            return None;
        }
        if let Some(order) = &self.query_order {
            return usize::try_from(order.source_row(ordinal)?).ok();
        }
        usize::try_from(ordinal).ok()
    }

    #[must_use]
    pub fn applied_sort(&self) -> Option<super::sort::Sort> {
        self.query_order.as_ref().and_then(|o| o.sort)
    }

    #[must_use]
    pub fn querying(&self) -> bool {
        if self.query_job.is_some() {
            return true;
        }
        self.query_error.is_none()
            && (self.sort_requested != self.applied_sort() || !self.filters_applied())
            && matches!(self.state, TableState::Ready | TableState::Empty)
    }

    fn invalidate_query(&mut self) {
        self.query_error = None;
        if let Some(job) = &self.query_job {
            job.cancel();
        }
    }

    fn reset_query(&mut self) {
        self.invalidate_query();
        self.sort_requested = None;
        if let Some(order) = self.query_order.take() {
            crate::background::retire(order);
            self.invalidate_window();
        }
    }

    fn cancel_query(&mut self) {
        if let Some(order) = self.query_order.clone()
            && self.restore_query(&order)
        {
            self.invalidate_query();
            self.invalidate_window();
            return;
        }
        // A removed field or a replaced clock can make the old result impossible to display.
        self.search = Default::default();
        self.filters.fill(None);
        self.reset_query();
    }

    fn restore_query(&mut self, order: &super::query::Order) -> bool {
        let columns = order.filters.iter().map(|(column, _)| column);
        if !columns
            .chain(&order.search.columns)
            .all(|column| self.has_query_column(column))
        {
            return false;
        }
        self.sort_requested = order.sort;
        self.filters.fill(None);
        for (column, filter) in &order.filters {
            self.filters[column.index()] = Some(filter.clone());
        }
        if !order.search.columns.is_empty() && order.search.columns != self.search_columns() {
            let mut shown = vec![false; self.columns.len()];
            for column in &order.search.columns {
                shown[column.index()] = true;
            }
            self.columns
                .update(|columns| columns.set_visibility(&shown));
        }
        self.search.clone_from(&order.search);
        if !self.same_query_formats(&order.formats) {
            let mut formats = self.formats.get().clone();
            for (i, inherited) in self.changed_query_formats(&order.formats) {
                formats.columns[i] = order.formats.columns.get(i).cloned().flatten();
                if inherited {
                    formats.numbers.clone_from(&order.formats.numbers);
                }
            }
            self.formats.set(formats);
        }
        self.filters_applied()
    }

    #[must_use]
    pub fn active_filter_count(&self) -> usize {
        self.filters.iter().filter(|f| f.is_some()).count()
    }

    #[must_use]
    pub fn applied_filter(&self, index: usize) -> Option<&super::filter::ColumnFilter> {
        let (column, filter) = self
            .query_order
            .as_ref()?
            .filters
            .iter()
            .find(|(column, _)| column.index() == index)?;
        self.has_query_column(column).then_some(filter)
    }

    #[must_use]
    pub fn applied_filter_count(&self) -> usize {
        self.query_order
            .as_ref()
            .map_or(0, |order| order.filters.len())
    }

    #[must_use]
    pub fn source_info(&self) -> Option<String> {
        let TableSource::Generator(source) = &self.source else {
            return None;
        };
        let mut info = source.path().join(".");
        if let Some(desc) = &self.description {
            info.push('\n');
            info.push_str(desc);
        }
        if let Some((name, _)) = &self.linked_clock {
            info.push_str("\nClock · ");
            info.push_str(name);
        }
        Some(info)
    }

    pub(super) fn keep_columns(&mut self) {
        if self.preset == ColumnPreset::AwaitingCatalogue {
            self.preset = ColumnPreset::Records;
        }
    }

    fn set_generator(&mut self, generator: Arc<GeneratorRows>) {
        const SAMPLE_ROWS: usize = 64;
        const MAX_LABEL_CHARS: usize = 60;
        // Sample source order once so scrolling and filtering never move the column edges.
        let rows = generator.transactions();
        let mut lengths: Vec<_> = rows
            .iter()
            .step_by(rows.len().div_ceil(SAMPLE_ROWS).max(1))
            .filter_map(
                |row| match TransactionColumn::Label.attribute(row)?.resolved() {
                    volna_trace::data::transactions::AttributeValue::Text(text) => {
                        Some(text.chars().take(MAX_LABEL_CHARS).count())
                    }
                    _ => None,
                },
            )
            .collect();
        lengths.sort_unstable();
        let percentile = (lengths.len() * 95).div_ceil(100);
        self.label_chars = lengths
            .get(percentile.saturating_sub(1))
            .copied()
            .unwrap_or_default();
        self.rows = Rows::Generator(generator);
    }

    fn unlabeled(&self) -> bool {
        self.preset != ColumnPreset::Logs
            && self.loaded_generator().is_some_and(|g| {
                g.attribute_catalogue()
                    .binary_search_by_key(&"vtr.label", |a| a.key.as_str())
                    .is_err()
            })
    }

    #[must_use]
    pub fn search(&self) -> &str {
        &self.search.text
    }

    fn filter_column(&self, index: usize) -> super::filter::Column {
        use super::filter::Column;
        if let Some(column) = self.transaction_column(index) {
            Column::Transaction(column.clone(), index)
        } else if index == 0 {
            Column::Time
        } else {
            Column::Signal {
                index: index - 1,
                name: self.column_title(index).to_owned(),
            }
        }
    }

    fn has_query_column(&self, column: &super::filter::Column) -> bool {
        use super::filter::Column;
        // Reset and undo can reuse a transaction column's index for another field.
        match column {
            Column::Transaction(field, i) => self.transaction_column(*i) == Some(field),
            Column::Signal { .. } | Column::Time => column.index() < self.columns.len(),
        }
    }

    pub(super) fn set_search(&mut self, text: String) {
        self.search = super::filter::Search {
            text,
            columns: Vec::new(),
        };
        if !self.search.text.is_empty() {
            self.search.columns = self.search_columns();
        }
    }

    fn search_columns(&self) -> Vec<super::filter::Column> {
        (0..self.columns.len())
            .filter(|&i| self.columns.is_visible(i))
            .map(|i| self.filter_column(i))
            .collect()
    }

    fn refresh_search(&mut self) {
        if self.search.text.is_empty() {
            return;
        }
        let columns = self.search_columns();
        if self.search.columns != columns {
            self.search.columns = columns;
            self.query_changed();
        }
    }

    fn filtering(&self) -> bool {
        !self.search.text.is_empty() || self.active_filter_count() != 0
    }

    fn filter_clock(&self) -> Option<super::filter::ClockColumns> {
        let (_, timeline) = self.linked_clock.as_ref()?;
        let uses_clock = |column| {
            let i = TransactionColumn::ALL
                .iter()
                .position(|c| *c == column)
                .expect("time column");
            self.query_uses_format(i) && self.time_column_uses_clock(i)
        };
        let begin = uses_clock(TransactionColumn::Begin);
        let duration = uses_clock(TransactionColumn::Duration);
        let end = uses_clock(TransactionColumn::End);
        (begin || duration || end).then(|| super::filter::ClockColumns {
            timeline: timeline.clone(),
            begin,
            duration,
            end,
        })
    }

    fn time_display_changed(&mut self, previous: Option<super::filter::ClockColumns>) {
        if self.filter_clock() != previous {
            self.query_changed();
        }
        self.invalidate_window();
    }

    fn query_uses_format(&self, index: usize) -> bool {
        use super::filter::{FilterMode, Missing};
        if !self.search.text.is_empty() && self.columns.is_visible(index) {
            return true;
        }
        self.filters
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|filter| {
                filter.mode != FilterMode::RawExact
                    && (filter.missing != Missing::Only || self.is_time_column(index))
            })
    }

    fn changed_query_formats<'a>(
        &'a self,
        other: &'a TableFormats,
    ) -> impl Iterator<Item = (usize, bool)> + 'a {
        self.formats
            .columns
            .iter()
            .enumerate()
            .filter_map(move |(i, current)| {
                if !self.query_uses_format(i) {
                    return None;
                }
                let previous = other.columns.get(i).and_then(Option::as_ref);
                let shape = match (&self.rows, self.transaction_column(i)) {
                    (Rows::Generator(g), Some(field)) => field.filter_shape(g).0,
                    _ => self.column_shape(i),
                };
                if matches!(shape, Some(volna_trace::data::SignalShape::Vector { .. })) {
                    (current.as_ref().unwrap_or(&self.formats.numbers)
                        != previous.unwrap_or(&other.numbers))
                    .then_some((i, previous.is_none()))
                } else {
                    (current.as_ref() != previous).then_some((i, false))
                }
            })
    }

    fn same_query_formats(&self, other: &TableFormats) -> bool {
        self.formats.get() == other
            || !self.filtering()
            || self.changed_query_formats(other).next().is_none()
    }

    fn formats_changing(&mut self, next: &TableFormats) {
        if !self.same_query_formats(next) {
            self.invalidate_query();
        }
        self.invalidate_window();
    }

    fn edit_formats(&mut self, edit: impl FnOnce(&mut TableFormats)) -> bool {
        let mut next = self.formats.get().clone();
        edit(&mut next);
        if self.formats.get() == &next {
            return false;
        }
        self.formats_changing(&next);
        self.formats.set(next)
    }

    fn filters_applied(&self) -> bool {
        self.query_order.as_ref().map_or_else(
            || !self.filtering(),
            |o| {
                o.search == self.search
                    && o.filters.len() == self.active_filter_count()
                    && o.filters.iter().all(|(column, filter)| {
                        self.has_query_column(column)
                            && self.filters[column.index()].as_ref() == Some(filter)
                    })
                    && o.clock == self.filter_clock()
                    && self.same_query_formats(&o.formats)
                    && (o.filters.is_empty() || o.unit == self.filter_unit)
            },
        )
    }

    fn query_changed(&mut self) {
        if self.sort_requested.is_none() && !self.filtering() {
            self.reset_query();
        } else {
            self.invalidate_query();
        }
    }

    #[must_use]
    pub fn supports_raw_filter(&self, column: usize) -> bool {
        use volna_trace::data::SignalShape;
        match self.transaction_column(column) {
            Some(field) => self.loaded_generator().is_some_and(|g| {
                matches!(
                    field.filter_type(g),
                    AttributeType::Logic
                        | AttributeType::Bytes
                        | AttributeType::Map
                        | AttributeType::List
                        | AttributeType::Mixed
                )
            }),
            None => matches!(
                self.column_shape(column),
                Some(SignalShape::Vector { .. } | SignalShape::Bit | SignalShape::Text)
            ),
        }
    }

    #[must_use]
    pub fn default_filter_mode(&self, column: usize) -> super::filter::FilterMode {
        use super::filter::FilterMode;
        match self.transaction_column(column) {
            Some(
                TransactionColumn::Begin
                | TransactionColumn::End
                | TransactionColumn::Duration
                | TransactionColumn::Id,
            ) => FilterMode::Expression,
            Some(field @ (TransactionColumn::Attribute(_) | TransactionColumn::Member { .. }))
                if self
                    .loaded_generator()
                    .and_then(|g| field.example(g))
                    .is_some_and(|value| {
                        matches!(
                            AttributeType::of(value),
                            AttributeType::I64
                                | AttributeType::U64
                                | AttributeType::F64
                                | AttributeType::Pointer
                                | AttributeType::Fixed
                                | AttributeType::UFixed
                                | AttributeType::Time
                        )
                    }) =>
            {
                FilterMode::Expression
            }
            None if column == 0 => FilterMode::Expression,
            _ => FilterMode::Contains,
        }
    }

    #[must_use]
    pub fn can_sort_column(&self, column: usize) -> bool {
        if column >= self.widths.len()
            || !matches!(self.state, TableState::Ready | TableState::Empty)
        {
            return false;
        }
        let clearing = self
            .sort_requested
            .is_some_and(|sort| sort.column == column && sort.descending);
        let filtered = self.filtering();
        if clearing && !filtered {
            return true;
        }
        if self.query_error.is_some() {
            return false;
        }
        let matches = if self.filters_applied() {
            self.len()
        } else {
            self.source_len()
        };
        let sort_bytes = if clearing {
            Some(0)
        } else {
            super::query::index_bytes(self.source_len(), matches)
        };
        let bitmap_bytes = if filtered {
            super::filter::index::required_bytes(self.source_len())
        } else {
            Some(0)
        };
        sort_bytes.zip(bitmap_bytes).is_some_and(|(sort, bitmap)| {
            sort <= self.budget.object_limit()
                && bitmap <= self.budget.object_limit()
                && sort.checked_add(bitmap).is_some_and(|bytes| {
                    bytes <= self.budget.limit().saturating_sub(self.budget.used())
                })
        })
    }

    fn cycle_sort(&mut self, column: usize) -> bool {
        if !self.can_sort_column(column) {
            return false;
        }
        self.sort_requested = match self.sort_requested {
            Some(sort) if sort.column == column && sort.descending => None,
            Some(sort) if sort.column == column => Some(super::sort::Sort {
                column,
                descending: true,
            }),
            _ => Some(super::sort::Sort {
                column,
                descending: false,
            }),
        };
        self.query_changed();
        true
    }

    fn poll_query(&mut self) -> bool {
        let mut changed = false;
        if let Some((cancelled, result)) = self
            .query_job
            .as_mut()
            .and_then(|job| job.poll().map(|result| (job.cancelled(), result)))
        {
            self.query_job = None;
            changed = true;
            if !cancelled {
                match result {
                    Ok(mut order) => {
                        if let Some(rows) = self.loaded_generator() {
                            order.use_generator(rows);
                        }
                        if let Some(old) = self.query_order.replace(Arc::new(order)) {
                            crate::background::retire(old);
                        }
                        if let Some(rank) = self.active_ordinal() {
                            self.viewport.reveal(
                                rank,
                                self.len(),
                                self.layout.body.height(),
                                self.row_px(),
                            );
                        }
                        self.invalidate_window();
                    }
                    Err(error) => self.query_error = Some(format!("{error:#}")),
                }
            } else if let Ok(order) = result {
                crate::background::retire(order);
            }
        }
        if self.query_job.is_none() && self.querying() {
            let sort = self.sort_requested;
            let source = match &self.rows {
                Rows::Generator(g) => super::sort::Source::Generator(
                    g.clone(),
                    self.transaction_column(sort.map_or(0, |s| s.column))
                        .expect("query column")
                        .clone(),
                ),
                Rows::Signals {
                    histories,
                    axis,
                    axis_reservation,
                } => super::sort::Source::Signals {
                    histories: histories.clone(),
                    axis: axis.clone(),
                    _reservation: axis_reservation.clone(),
                },
                Rows::None => return changed,
            };
            let filters = self
                .filters
                .iter()
                .enumerate()
                .filter_map(|(i, f)| f.clone().map(|filter| (self.filter_column(i), filter)))
                .collect();
            let query = super::query::Query {
                sort,
                filters,
                search: self.search.clone(),
                unit: self.filter_unit.clone(),
                display: super::filter::QueryFormat {
                    formats: self.formats.get().clone(),
                    translators: self.translators.clone(),
                    clock: self.filter_clock(),
                },
            };
            match super::query::Job::start(source, self.source_len(), query, self.budget.clone()) {
                Ok(job) => self.query_job = Some(job),
                Err(error) => self.query_error = Some(format!("{error:#}")),
            }
            changed = true;
        }
        changed
    }

    #[must_use]
    pub fn len(&self) -> u64 {
        self.query_order
            .as_ref()
            .map_or_else(|| self.source_len(), |order| order.len())
    }

    #[must_use]
    pub fn source_len(&self) -> u64 {
        match &self.rows {
            Rows::None => 0,
            Rows::Generator(generator) => generator.transactions().len() as u64,
            Rows::Signals {
                histories, axis, ..
            } => axis.as_ref().map_or_else(
                || histories.first().map_or(0, |h| h.len() as u64),
                |a| a.len() as u64,
            ),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn status(&self) -> String {
        if let Some(error) = &self.query_error {
            return format!("Query failed: {error} · previous results retained");
        }
        if self.querying() && !self.filters_applied() {
            return format!(
                "{} of {} rows · filtering… previous results shown",
                self.len(),
                self.source_len()
            );
        }
        if self.querying() {
            return format!("{} rows · sorting… previous order shown", self.len());
        }
        match &self.state {
            TableState::Loading => "Loading source…".into(),
            TableState::Ready
                if self
                    .query_order
                    .as_ref()
                    .is_some_and(|o| !o.search.text.is_empty() || !o.filters.is_empty()) =>
            {
                format!("{} of {} rows", self.len(), self.source_len())
            }
            TableState::Ready => format!("{} rows", self.len()),
            TableState::Empty => "Source is empty".into(),
            TableState::Failed(error) => format!("Load failed: {error}"),
            TableState::Refused(error) => format!("Load refused: {error}"),
            TableState::Unavailable => "Source unavailable".into(),
        }
    }

    #[must_use]
    pub fn row_time(&self, ordinal: u64) -> Option<u64> {
        let index = self.source_index(ordinal)?;
        match &self.rows {
            Rows::Generator(generator) => generator.transactions().get(index).map(|tx| tx.begin),
            Rows::Signals {
                histories, axis, ..
            } => axis
                .as_ref()
                .and_then(|axis| axis.get(index).copied())
                .or_else(|| {
                    histories
                        .first()
                        .filter(|h| axis.is_none() && index < h.len())
                        .map(|h| h.time(index))
                }),
            Rows::None => None,
        }
    }

    pub(crate) fn retime(&mut self, by: crate::trace::Rescale) {
        if let TableSource::Statistics(data) = &mut self.source {
            Arc::make_mut(data).retime(by);
            self.rows = Rows::None;
            self.query_changed();
        }
        if let Some(RowIdentity::SignalTime(time)) = &mut self.active {
            crate::trace::Retime::retime(time, by);
        }
    }

    fn ordinal_of(&self, identity: &RowIdentity) -> Option<u64> {
        let source_row = match (&self.rows, identity) {
            (Rows::Generator(generator), RowIdentity::Transaction(id)) => {
                generator.transaction_ordinal(*id).map(|x| x as u64)
            }
            (
                Rows::Signals {
                    histories, axis, ..
                },
                RowIdentity::SignalTime(time),
            ) => axis.as_ref().map_or_else(
                || {
                    histories.first().and_then(|h| {
                        let i = h.index_at(*time)?;
                        (h.time(i) == *time).then_some(i as u64)
                    })
                },
                |a| a.binary_search(time).ok().map(|x| x as u64),
            ),
            _ => None,
        }?;
        if let Some(order) = &self.query_order {
            return order.rank(source_row);
        }
        Some(source_row)
    }

    #[must_use]
    pub fn active_ordinal(&self) -> Option<u64> {
        self.active
            .as_ref()
            .and_then(|identity| self.ordinal_of(identity))
    }

    fn row_order(&self) -> RowOrder {
        RowOrder {
            len: self.len(),
            query: self.query_order.clone(),
        }
    }

    #[must_use]
    pub fn selection_count(&self) -> u64 {
        self.selection.len()
    }

    #[must_use]
    pub fn row_selected(&self, ordinal: u64) -> bool {
        self.source_index(ordinal)
            .is_some_and(|source| self.selection.contains(source as u64))
    }

    fn select_rows(&mut self, ordinal: u64, mode: SelectionMode) -> bool {
        self.selection
            .select(self.row_order(), ordinal, mode, self.active_ordinal())
    }

    pub fn select(
        &mut self,
        doc: &mut Document,
        panel: crate::panels::PanelId,
        ordinal: u64,
        now: Instant,
    ) -> bool {
        if !self.select_rows(ordinal, SelectionMode::Replace) {
            return false;
        }
        self.activate(doc, panel, ordinal, now)
    }

    fn activate(
        &mut self,
        doc: &mut Document,
        panel: crate::panels::PanelId,
        ordinal: u64,
        now: Instant,
    ) -> bool {
        let Some((identity, time)) = self.identity_and_time(ordinal) else {
            return false;
        };
        if let (RowIdentity::Transaction(id), Some(track)) =
            (&identity, self.source.generator_track())
        {
            self.nav.select(
                doc,
                Some(crate::document::TxSelection {
                    track,
                    id: *id,
                    origin: panel,
                }),
            );
        }
        self.active = Some(identity);
        self.viewport.reveal(
            ordinal,
            self.len(),
            self.layout.body.height(),
            self.row_px(),
        );
        self.nav.set_cursor(doc, Some(time));
        self.nav.reveal_cursor(doc, now);
        true
    }

    pub fn follow_selection(&mut self, doc: &Document) -> bool {
        let (Rows::Generator(_), Some(track)) = (&self.rows, self.source.generator_track()) else {
            return false;
        };
        let wanted = match self.nav.selection(doc) {
            Some(selection) if selection.track == track => {
                Some(RowIdentity::Transaction(selection.id))
            }
            Some(_) => return false,
            None => None,
        };
        let changed = self.active != wanted;
        self.active = wanted;
        changed
    }

    pub(crate) fn reveal_selection(&mut self, doc: &Document) -> bool {
        if self.nav.selection(doc).map(|s| s.track) != self.source.generator_track() {
            return false;
        }
        let Some(ordinal) = self.active_ordinal() else {
            return false;
        };
        if self.layout.body.height() <= 0.0 {
            return false;
        }
        self.viewport.reveal(
            ordinal,
            self.len(),
            self.layout.body.height(),
            self.row_px(),
        );
        true
    }

    fn row_px(&self) -> f32 {
        if self.layout.row_height > 0.0 {
            self.layout.row_height
        } else {
            ROW_HEIGHT
        }
    }

    fn identity_and_time(&self, ordinal: u64) -> Option<(RowIdentity, u64)> {
        let index = self.source_index(ordinal)?;
        match &self.rows {
            Rows::Generator(generator) => {
                let tx = generator.transactions().get(index)?;
                Some((RowIdentity::Transaction(tx.id), tx.begin))
            }
            Rows::Signals { .. } => {
                let time = self.row_time(ordinal)?;
                Some((RowIdentity::SignalTime(time), time))
            }
            Rows::None => None,
        }
    }

    pub fn command(
        &mut self,
        doc: &mut Document,
        panel: crate::panels::PanelId,
        command: TableCommand,
        now: Instant,
    ) -> bool {
        match command {
            TableCommand::Search(text) => {
                if text.len() > super::filter::MAX_QUERY_BYTES {
                    self.query_error = Some(format!(
                        "Search exceeds {} bytes",
                        super::filter::MAX_QUERY_BYTES
                    ));
                    return true;
                }
                if text == self.search.text && self.query_error.is_none() {
                    return false;
                }
                self.set_search(text);
                self.query_changed();
                true
            }
            TableCommand::RevealFilter(index) => {
                if !self.columns.is_visible(index) {
                    return false;
                }
                self.filters_visible = true;
                self.reveal_column = Some(index);
                true
            }
            TableCommand::RegisterColumn(column) => self.edit_columns(|set| {
                let ColumnSet::Transactions(cols) = set else {
                    return false;
                };
                cols.register(column)
            }),
            TableCommand::ToggleFilters => {
                self.filters_visible = !self.filters_visible;
                true
            }
            TableCommand::SetFilter {
                source_index,
                filter,
            } => {
                if source_index >= self.filters.len() {
                    return false;
                }
                if filter
                    .as_ref()
                    .is_some_and(|f| f.query.len() > super::filter::MAX_QUERY_BYTES)
                {
                    self.query_error = Some(format!(
                        "Filter exceeds {} bytes",
                        super::filter::MAX_QUERY_BYTES
                    ));
                    return true;
                }
                let filter = filter.filter(super::filter::ColumnFilter::active);
                if self.filters[source_index] == filter && self.query_error.is_none() {
                    return false;
                }
                self.filters[source_index] = filter;
                self.query_changed();
                true
            }
            TableCommand::ClearFilters => {
                if self.active_filter_count() == 0 {
                    return false;
                }
                self.filters.fill(None);
                self.query_changed();
                true
            }
            TableCommand::SortColumn(column) => self.cycle_sort(column),
            TableCommand::NumberFormat(translator) => {
                if !format::number_translators(&self.translators)
                    .iter()
                    .any(|t| t.id() == translator)
                {
                    return false;
                }
                self.edit_formats(|f| f.numbers = translator)
            }
            TableCommand::ColumnFormat {
                source_index,
                translator,
            } => {
                let Some(menu) = self.column_formats(source_index) else {
                    return false;
                };
                if !menu.iter().any(|c| c.translator == translator) {
                    return false;
                }
                self.edit_formats(|f| f.columns[source_index] = translator)
            }
            TableCommand::Scroll(pixels) => {
                self.viewport
                    .scroll(pixels, self.len(), self.layout.body.height(), self.row_px());
                self.prepare_visible();
                true
            }
            TableCommand::ToggleRow(row) | TableCommand::ExtendTo(row) => {
                let extend = matches!(command, TableCommand::ExtendTo(_));
                self.select_rows(
                    row,
                    if extend {
                        SelectionMode::Extend
                    } else {
                        SelectionMode::Toggle
                    },
                ) && self.activate(doc, panel, row, now)
            }
            TableCommand::SelectAll => self.selection.select_all(self.row_order()),
            TableCommand::Navigate { direction, extend } => {
                if self.is_empty() {
                    return false;
                }
                let current = if extend {
                    self.selection
                        .focus_rank(&self.row_order())
                        .or_else(|| self.active_ordinal())
                } else {
                    self.active_ordinal()
                };
                let page = RowViewport::full_rows(self.layout.body.height(), self.row_px());
                let target = match direction {
                    RowNavigation::First => 0,
                    RowNavigation::Last => self.len() - 1,
                    RowNavigation::Previous => current.unwrap_or(0).saturating_sub(1),
                    RowNavigation::Next => current
                        .map_or(0, |r| r.saturating_add(1))
                        .min(self.len() - 1),
                    RowNavigation::Page(direction) => {
                        let current = current.unwrap_or(self.viewport.top);
                        if direction < 0 {
                            current.saturating_sub(page)
                        } else {
                            current.saturating_add(page).min(self.len() - 1)
                        }
                    }
                };
                self.select_rows(
                    target,
                    if extend {
                        SelectionMode::Extend
                    } else {
                        SelectionMode::Replace
                    },
                ) && self.activate(doc, panel, target, now)
            }
            TableCommand::Select(row) | TableCommand::GoTo(row) => {
                self.select(doc, panel, row, now)
            }
            TableCommand::ShowTransactionColumn(column) => {
                let column = column.canonical();
                if !self.columns.transaction_visible(column.clone()) {
                    self.edit_columns(|columns| columns.toggle_transaction(column.clone()));
                }
                if let ColumnSet::Transactions(columns) = self.columns.get() {
                    self.reveal_column = columns
                        .iter()
                        .find(|(_, c, _)| *c == &column)
                        .map(|(i, _, _)| i);
                }
                self.reveal_column.is_some()
            }
            TableCommand::ToggleTransactionColumn(column) => {
                let column = column.canonical();
                let showing = matches!(
                    column,
                    TransactionColumn::Attribute(_) | TransactionColumn::Member { .. }
                ) && !self.columns.transaction_visible(column.clone());
                let changed =
                    self.edit_columns(|columns| columns.toggle_transaction(column.clone()));
                if showing
                    && changed
                    && let ColumnSet::Transactions(columns) = self.columns.get()
                {
                    self.reveal_column = columns
                        .iter()
                        .find(|(_, c, _)| *c == &column)
                        .map(|(i, _, _)| i);
                }
                changed
            }
            TableCommand::MoveColumn {
                source_index,
                before,
            } => self.edit_columns(|columns| columns.move_transaction(source_index, before)),
            TableCommand::ToggleSignalColumn(index) => {
                self.edit_columns(|columns| columns.toggle_signal(index))
            }
            TableCommand::ResizeColumn {
                source_index,
                width,
            } => self.resize_column(source_index, width),
            TableCommand::ResetColumns => {
                let log = self.preset == ColumnPreset::Logs;
                let unlabeled = self.unlabeled();
                let columns = self.edit_columns(|columns| {
                    if log {
                        *columns = ColumnSet::Transactions(TransactionColumns::logs());
                    } else if unlabeled {
                        *columns = ColumnSet::Transactions(TransactionColumns::unlabeled());
                    } else {
                        columns.reset();
                    }
                    true
                });
                let widths = self.widths.update(|widths| widths.fill(None));
                columns || widths
            }
            TableCommand::ClearSelection => {
                let changed = self.active.take().is_some() || self.selection.len() > 0;
                self.selection.clear();
                if changed && self.nav.selection(doc).is_some_and(|s| s.origin == panel) {
                    self.nav.select(doc, None);
                }
                changed
            }
            TableCommand::Cancel => {
                if self.querying() {
                    self.cancel_query();
                    return true;
                }
                self.detach(doc);
                self.state = TableState::Failed("Cancelled".into());
                true
            }
            TableCommand::Retry => {
                if self.query_error.is_some() {
                    self.query_error = None;
                    true
                } else {
                    self.retry(doc)
                }
            }
        }
    }

    #[must_use]
    pub fn transaction_column(&self, index: usize) -> Option<&TransactionColumn> {
        match self.columns.get() {
            ColumnSet::Transactions(columns) => columns.column(index),
            ColumnSet::Signals { .. } => None,
        }
    }

    #[must_use]
    pub fn loaded_generator(&self) -> Option<&Arc<GeneratorRows>> {
        match &self.rows {
            Rows::Generator(generator) => Some(generator),
            _ => None,
        }
    }

    #[must_use]
    pub fn number_format(&self) -> &'static str {
        self.translators
            .get(&self.formats.numbers)
            .expect("number translator")
            .badge()
    }

    #[must_use]
    pub fn number_formats(&self) -> Vec<FormatChoice> {
        format::number_translators(&self.translators)
            .iter()
            .map(|t| FormatChoice {
                translator: Some(t.id().into()),
                label: t.name().into(),
                preview: String::new(),
                checked: t.id() == self.formats.numbers,
            })
            .collect()
    }

    fn column_shape(&self, column: usize) -> Option<volna_trace::data::SignalShape> {
        match &self.rows {
            Rows::Signals { histories, .. } => column
                .checked_sub(1)
                .and_then(|i| histories.get(i))
                .map(|h| h.shape()),
            Rows::Generator(generator) => self.transaction_column(column)?.shape(generator),
            Rows::None => None,
        }
    }

    fn column_translators(&self, column: usize) -> Vec<std::sync::Arc<dyn Translator>> {
        self.column_shape(column).map_or_else(Vec::new, |shape| {
            self.translators
                .applicable(shape)
                .into_iter()
                .filter(|t| {
                    matches!(
                        self.source,
                        TableSource::Signals(_) | TableSource::Statistics(_)
                    ) || t.numeric_kind() != Some(crate::data::NumericKind::Float)
                })
                .collect()
        })
    }

    #[must_use]
    pub fn column_translator(&self, column: usize) -> Option<Arc<dyn Translator>> {
        (self.column_translators(column).len() > 1).then(|| {
            self.formats.translator(
                &self.translators,
                column,
                self.column_shape(column).expect("column shape"),
            )
        })
    }

    pub(super) fn valid_column_format(&self, index: usize, id: &str) -> bool {
        if self.is_time_column(index) {
            id == TIME_FORMAT_RAW
        } else {
            self.translators.get(id).is_some()
        }
    }

    fn is_time_column(&self, column: usize) -> bool {
        matches!(
            self.transaction_column(column),
            Some(TransactionColumn::Begin | TransactionColumn::End | TransactionColumn::Duration)
        )
    }

    fn time_column_uses_clock(&self, column: usize) -> bool {
        self.is_time_column(column)
            && self.linked_clock.is_some()
            && self.formats.columns.get(column).and_then(Option::as_deref) != Some(TIME_FORMAT_RAW)
    }

    fn time_unit_label(&self) -> String {
        self.filter_unit
            .name
            .clone()
            .unwrap_or_else(|| crate::wave::timeline::unit_label(self.filter_unit.timescale))
    }

    fn time_readout(
        &self,
        column: &TransactionColumn,
        tx: &Transaction,
        uses_clock: bool,
    ) -> Option<(String, i128)> {
        if uses_clock && let Some((_, timeline)) = &self.linked_clock {
            let value = column.clock_value(tx, timeline)?;
            return Some((value.to_string(), value.hundredths()));
        }
        match column.value(tx) {
            CellValue::Time(ticks) => Some((ticks.to_string(), i128::from(ticks))),
            _ => None,
        }
    }

    pub(super) fn duration_scale(&self, index: usize) -> Option<(i128, u32)> {
        if self.transaction_column(index)? != &TransactionColumn::Duration {
            return None;
        }
        let ticks = self.loaded_generator()?.max_duration.max(1);
        if self.time_column_uses_clock(index) {
            let cycles = self.linked_clock.as_ref()?.1.cycle_bound(ticks).max(1);
            Some((i128::from(cycles) * 100, cycles.ilog10() + 4))
        } else {
            Some((i128::from(ticks), ticks.ilog10() + 1))
        }
    }

    #[must_use]
    pub fn column_format_badge(&self, column: usize) -> Option<ColumnFormatBadge> {
        if self.is_time_column(column) {
            let (clock_name, _) = self.linked_clock.as_ref()?;
            let uses_clock = self.time_column_uses_clock(column);
            let unit = self.time_unit_label();
            return Some(ColumnFormatBadge {
                badge: if uses_clock {
                    "clk".into()
                } else {
                    unit.clone()
                },
                name: if uses_clock {
                    format!("Clock cycles ({clock_name})")
                } else {
                    format!("Timestamp ({unit})")
                },
                inherited: uses_clock,
            });
        }
        let translator = self.column_translator(column)?;
        let inherited = self.formats.columns.get(column).is_none_or(Option::is_none);
        Some(ColumnFormatBadge {
            badge: translator.badge().into(),
            name: translator.name().into(),
            inherited,
        })
    }

    #[must_use]
    pub fn column_formats(&self, column: usize) -> Option<Vec<FormatChoice>> {
        if self.is_time_column(column) {
            let (clock_name, _) = self.linked_clock.as_ref()?;
            let uses_clock = self.time_column_uses_clock(column);
            let unit = self.time_unit_label();
            let tx_col = self.transaction_column(column)?;
            let example_tx = match &self.rows {
                Rows::Generator(generator) => self
                    .active_ordinal()
                    .and_then(|i| self.source_index(i))
                    .or(Some(0))
                    .and_then(|i| generator.transactions().get(i)),
                _ => None,
            };
            let preview = |clock| {
                example_tx
                    .and_then(|tx| self.time_readout(tx_col, tx, clock))
                    .map_or_else(|| "—".into(), |(text, _)| text)
            };
            return Some(vec![
                FormatChoice {
                    translator: None,
                    label: format!("Clock cycles · {clock_name}"),
                    preview: preview(true),
                    checked: uses_clock,
                },
                FormatChoice {
                    translator: Some(TIME_FORMAT_RAW.into()),
                    label: format!("Timestamp ({unit})"),
                    preview: preview(false),
                    checked: !uses_clock,
                },
            ]);
        }
        let current = self.column_translator(column)?;
        let shape = self.column_shape(column)?;
        let inherited = self.formats.columns.get(column)?.is_none();
        let default = self.formats.default_translator(&self.translators, shape);
        let mut choices = vec![FormatChoice {
            translator: None,
            label: format!("Use table default · {}", default.name()),
            preview: String::new(),
            checked: inherited,
        }];
        for translator in self.column_translators(column) {
            let preview = match &self.rows {
                Rows::Generator(generator) => {
                    let field = self.transaction_column(column).expect("transaction column");
                    let selected = self.active_ordinal().and_then(|i| self.source_index(i));
                    let example = field
                        .summary(generator)
                        .map_or(0, |entry| entry.example_row);
                    selected
                        .and_then(|i| generator.transactions().get(i))
                        .filter(|tx| !matches!(field.value(tx), CellValue::Missing))
                        .or_else(|| generator.transactions().get(example))
                        .map(|tx| {
                            let value = field.value(tx);
                            self.formats.preview_cell(
                                &self.translators,
                                value,
                                column,
                                translator.as_ref(),
                                48,
                            )
                        })
                }
                Rows::Signals { histories, .. } => {
                    let history = &histories[column - 1];
                    let time = self
                        .active_ordinal()
                        .and_then(|i| self.row_time(i))
                        .or_else(|| self.row_time(self.viewport.top));
                    time.and_then(|t| history.index_at(t)).map(|i| {
                        TableFormats::preview_signal(
                            translator.as_ref(),
                            &history.value_view(Some(i)),
                            48,
                        )
                    })
                }
                Rows::None => None,
            }
            .unwrap_or_default();
            choices.push(FormatChoice {
                checked: !inherited && translator.id() == current.id(),
                translator: Some(translator.id().into()),
                label: translator.name().into(),
                preview,
            });
        }
        Some(choices)
    }

    fn edit_columns(&mut self, f: impl FnOnce(&mut ColumnSet) -> bool) -> bool {
        let mut columns = self.columns.get().clone();
        if !f(&mut columns) || !self.columns.set(columns) {
            return false;
        }
        self.keep_columns();
        self.refresh_search();
        let count = self.columns.len();
        self.widths.update(|widths| widths.resize(count, None));
        self.formats.update(|f| f.columns.resize(count, None));
        if self.filters.len() != count {
            let removed = self
                .filters
                .get(count..)
                .is_some_and(|tail| tail.iter().any(Option::is_some));
            self.filters.resize(count, None);
            if removed {
                self.query_changed();
            }
        }
        if self
            .sort_requested
            .into_iter()
            .chain(self.applied_sort())
            .any(|s| s.column >= count)
        {
            self.reset_query();
        }
        self.invalidate_window();
        true
    }

    fn resize_column(&mut self, source_index: usize, width: f32) -> bool {
        if source_index >= self.widths.len() || !width.is_finite() {
            return false;
        }
        let minimum = ColumnHeader::minimum_width(self.column_format_badge(source_index).is_some());
        self.widths.update(|widths| {
            widths[source_index] = Some(width.clamp(minimum, MAX_COLUMN_WIDTH));
        })
    }

    #[must_use]
    pub fn resizing_column(&self) -> Option<usize> {
        match self.drag {
            Some(TableDrag::Column { source_index, .. }) => Some(source_index),
            _ => None,
        }
    }

    fn column_edge_at(&self, position: Point) -> Option<&super::layout::ColumnRect> {
        if !self.layout.header.contains(position)
            && !self.layout.filter_row.contains(position)
            && !self.layout.body.contains(position)
        {
            return None;
        }
        self.layout
            .columns
            .iter()
            .find(|column| column.resize.contains(position))
    }

    pub fn column_fit_width(
        &self,
        source_index: usize,
        theme: &Theme,
        measure: &mut dyn TextMeasure,
    ) -> Option<f32> {
        if source_index >= self.widths.len() {
            return None;
        }
        let has_format = self.column_format_badge(source_index).is_some();
        let header_title = self.column_header_title(source_index);
        let title_width = measure.text_width(&header_title, FontRole::Mono, theme.mono_size);
        let mut width: f32 = 0.0;
        let end = self
            .viewport
            .top
            .saturating_add(RowViewport::visible_rows(
                self.layout.body.height() + self.viewport.subrow_px,
                self.layout.row_height,
            ))
            .min(self.len())
            .min(self.viewport.top.saturating_add(MAX_PREPARED_ROWS));
        if self
            .column_translator(source_index)
            .is_some_and(|t| t.table_cell_style() == TableCellStyle::Bitmask)
            && let Some(volna_trace::data::SignalShape::Vector { width: bits }) =
                self.column_shape(source_index)
        {
            width = width.max(super::paint::bitmask_fit_width(
                bits as usize,
                theme,
                measure,
            ));
        } else {
            for ordinal in self.viewport.top..end {
                if let Some(text) = self.cell_text(ordinal, source_index, FIT_PREVIEW_BYTES) {
                    width = width.max(measure.text_width(&text, FontRole::Mono, theme.mono_size));
                }
            }
        }
        Some(
            (width / theme.zoom + 16.0)
                .max(ColumnHeader::width_for_title(title_width / theme.zoom))
                .clamp(ColumnHeader::minimum_width(has_format), MAX_COLUMN_WIDTH),
        )
    }

    pub(crate) fn take_edits(
        &mut self,
        panel: crate::panels::PanelId,
        history: &mut crate::history::History,
    ) {
        if let Some(columns) = self.columns.take_before() {
            history.record(
                crate::history::Edit::Prop {
                    panel,
                    prop: crate::panels::content::Prop::Table(Prop::Columns(columns)),
                },
                Some("Change columns".into()),
            );
        }
        if let Some(formats) = self.formats.take_before() {
            history.record(
                crate::history::Edit::Prop {
                    panel,
                    prop: crate::panels::content::Prop::Table(Prop::Formats(formats)),
                },
                Some("Change table format".into()),
            );
        }
        if let Some(widths) = self.widths.take_before() {
            history.record(
                crate::history::Edit::Prop {
                    panel,
                    prop: crate::panels::content::Prop::Table(Prop::Widths(widths)),
                },
                Some("Resize table column".into()),
            );
        }
    }

    pub(crate) fn swap_columns(&mut self, columns: ColumnSet) -> ColumnSet {
        let old = self.columns.swap(columns);
        self.refresh_search();
        let previous = self.filters.clone();
        self.filters = (0..self.columns.len())
            .map(|i| {
                let column = self.transaction_column(i);
                let previous_index = match &old {
                    ColumnSet::Transactions(columns) => columns
                        .iter()
                        .find(|(_, c, _)| Some(*c) == column)
                        .map(|(j, _, _)| j),
                    ColumnSet::Signals { .. } => Some(i),
                };
                previous_index.and_then(|j| previous.get(j).cloned().flatten())
            })
            .collect();
        if !super::filter::same_filters(&previous, &self.filters) {
            self.query_changed();
        }
        if self
            .sort_requested
            .into_iter()
            .chain(self.applied_sort())
            .any(|sort| {
                let previous = match &old {
                    ColumnSet::Transactions(c) => c.column(sort.column),
                    ColumnSet::Signals { .. } => None,
                };
                previous != self.transaction_column(sort.column)
            })
        {
            self.reset_query();
        }
        self.invalidate_window();
        old
    }

    fn retry(&mut self, doc: &mut Document) -> bool {
        if self.panel_reservation.is_none() {
            match self.budget.reserve(PANEL_BYTES) {
                Ok(reservation) => {
                    self.panel_reservation = Some(reservation);
                    self.state = TableState::Loading;
                }
                Err(error) => {
                    self.state = TableState::Refused(format!(
                        "Table needs {PANEL_BYTES} bytes; admission failed: {error}"
                    ));
                    return true;
                }
            }
        }
        if !self.attached {
            let resident = HashMap::new();
            return self.attach(doc, &resident).is_ok();
        }
        if matches!(self.state, TableState::Refused(_)) {
            self.state = TableState::Loading;
            self.rows = Rows::None;
            self.axis_build = None;
            self.refresh(doc);
            return true;
        }
        match &self.source {
            TableSource::Statistics(_) => false,
            TableSource::Generator(source) => {
                source.track().is_some_and(|track| doc.retry_track(track))
            }
            TableSource::Signals(sources) => {
                let mut requested = false;
                for signal in sources.iter().filter_map(|s| s.signal) {
                    if self.signal_results.get(&signal).is_some_and(Result::is_err) {
                        self.signal_results.remove(&signal);
                        requested |= doc.request_signal(signal);
                    }
                }
                if requested {
                    self.state = TableState::Loading;
                }
                requested
            }
        }
    }

    pub fn pointer(
        &mut self,
        doc: &mut Document,
        panel: crate::panels::PanelId,
        event: PointerEvent,
        now: Instant,
    ) -> bool {
        let hovered = (
            self.vertical_scrollbar_hovered(),
            self.horizontal_scrollbar_hovered(),
            self.hovered_cell(),
            self.hovered_header(),
        );
        match event {
            PointerEvent::Down { position, .. }
            | PointerEvent::Move { position }
            | PointerEvent::Wheel { position, .. }
            | PointerEvent::Pinch { position, .. } => self.pointer = Some(position),
            PointerEvent::Leave => self.pointer = None,
            PointerEvent::Up => {}
        }
        let hover_changed = hovered
            != (
                self.vertical_scrollbar_hovered(),
                self.horizontal_scrollbar_hovered(),
                self.hovered_cell(),
                self.hovered_header(),
            );
        if let PointerEvent::Down {
            position,
            button: MouseButton::Left,
            ..
        } = event
            && let Some(column) = self.column_edge_at(position)
        {
            self.drag = Some(TableDrag::Column {
                source_index: column.source_index,
                start_x: position.x,
                width: column.rect.width() / (self.layout.row_height / ROW_HEIGHT),
            });
            return true;
        }
        let handled = match event {
            PointerEvent::Down {
                position,
                button: MouseButton::Left,
                ..
            } if self.layout.header.contains(position) => self
                .layout
                .columns
                .iter()
                .find(|column| column.header.sort_target.contains(position))
                .map(|column| column.source_index)
                .is_some_and(|column| self.cycle_sort(column)),
            PointerEvent::Down {
                position,
                button: MouseButton::Left,
                ..
            } if self.layout.vertical_bar.contains(position) => {
                let grab = if self.layout.vertical_thumb.contains(position) {
                    position.y - self.layout.vertical_thumb.top()
                } else {
                    self.layout.vertical_thumb.height() * 0.5
                };
                self.drag = Some(TableDrag::Vertical { grab });
                self.drag_vertical(position.y, grab);
                self.prepare_visible();
                true
            }
            PointerEvent::Down {
                position,
                button: MouseButton::Left,
                ..
            } if self.layout.horizontal_bar.contains(position) => {
                let grab = if self.layout.horizontal_thumb.contains(position) {
                    position.x - self.layout.horizontal_thumb.left()
                } else {
                    self.layout.horizontal_thumb.width() * 0.5
                };
                self.drag = Some(TableDrag::Horizontal { grab });
                self.drag_horizontal(position.x, grab);
                true
            }
            PointerEvent::Down {
                position,
                button: MouseButton::Left,
                modifiers,
            } if self.layout.body.contains(position) || self.layout.gutter.contains(position) => {
                let y = position.y - self.layout.body.top();
                self.viewport
                    .row_at(y, self.len(), self.layout.row_height)
                    .is_some_and(|row| {
                        self.select_rows(
                            row,
                            if modifiers.shift {
                                SelectionMode::Extend
                            } else if modifiers.secondary() {
                                SelectionMode::Toggle
                            } else {
                                SelectionMode::Replace
                            },
                        ) && self.activate(doc, panel, row, now)
                    })
            }
            PointerEvent::Wheel { dx, dy, .. } => {
                self.horizontal = (self.horizontal - dx).max(0.0);
                self.viewport.scroll(
                    -dy,
                    self.len(),
                    self.layout.body.height(),
                    self.layout.row_height,
                );
                self.prepare_visible();
                true
            }
            PointerEvent::Move { position } => match self.drag {
                Some(TableDrag::Column {
                    source_index,
                    start_x,
                    width,
                }) => {
                    let zoom = self.layout.row_height / ROW_HEIGHT;
                    self.resize_column(source_index, width + (position.x - start_x) / zoom)
                }
                Some(TableDrag::Vertical { grab }) => {
                    self.drag_vertical(position.y, grab);
                    self.prepare_visible();
                    true
                }
                Some(TableDrag::Horizontal { grab }) => {
                    self.drag_horizontal(position.x, grab);
                    true
                }
                None => false,
            },
            PointerEvent::Up | PointerEvent::Leave if self.drag.take().is_some() => true,
            _ => false,
        };
        handled
            || (hover_changed && matches!(event, PointerEvent::Move { .. } | PointerEvent::Leave))
    }

    pub(super) fn vertical_scrollbar_hovered(&self) -> bool {
        self.pointer
            .is_some_and(|p| self.layout.vertical_bar.contains(p))
            || matches!(self.drag, Some(TableDrag::Vertical { .. }))
    }

    pub(super) fn horizontal_scrollbar_hovered(&self) -> bool {
        self.pointer
            .is_some_and(|p| self.layout.horizontal_bar.contains(p))
            || matches!(self.drag, Some(TableDrag::Horizontal { .. }))
    }

    #[must_use]
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub(crate) fn cancel_drag(&mut self) {
        self.drag = None;
    }

    fn drag_vertical(&mut self, pointer_y: f32, grab: f32) {
        let track =
            (self.layout.vertical_bar.height() - self.layout.vertical_thumb.height()).max(0.0);
        let max_top = self.len().saturating_sub(RowViewport::full_rows(
            self.layout.body.height(),
            self.row_px(),
        ));
        let offset = (pointer_y - grab - self.layout.vertical_bar.top()).clamp(0.0, track);
        self.viewport.top = normalized_u64(offset, track, max_top);
        self.viewport.subrow_px = 0.0;
    }

    fn drag_horizontal(&mut self, pointer_x: f32, grab: f32) {
        let track =
            (self.layout.horizontal_bar.width() - self.layout.horizontal_thumb.width()).max(0.0);
        let max_scroll = (self.layout.content_width - self.layout.body.width()).max(0.0);
        let offset = (pointer_x - grab - self.layout.horizontal_bar.left()).clamp(0.0, track);
        self.horizontal = if track == 0.0 {
            0.0
        } else {
            offset / track * max_scroll
        };
    }

    pub fn layout(
        &mut self,
        bounds: Rect,
        theme: &Theme,
        measure: &mut dyn TextMeasure,
    ) -> &TableLayout {
        let zoom = theme.zoom;
        let row_height = ROW_HEIGHT * zoom;
        let header_height = HEADER_HEIGHT * zoom;
        let filter_height = if self.filters_visible {
            super::layout::FILTER_HEIGHT * zoom
        } else {
            0.0
        };
        let digits = self.len().max(1).ilog10() + 1;
        let digit_width = measure.text_width("0", FontRole::Mono, theme.mono_size);
        let gutter_width = (digits as f32 * digit_width + 2.0 * CELL_PADDING * zoom)
            .max(64.0 * zoom)
            .ceil();
        let bar = 12.0 * zoom;

        let header = Rect::from_xywh(
            bounds.left() + gutter_width,
            bounds.top(),
            (bounds.width() - gutter_width - bar).max(0.0),
            header_height,
        );
        let filter_row = Rect::from_xywh(
            header.left(),
            header.bottom(),
            header.width(),
            filter_height,
        );
        let body = Rect::from_xywh(
            header.left(),
            filter_row.bottom(),
            header.width(),
            (bounds.height() - header_height - filter_height - bar).max(0.0),
        );
        let gutter = Rect::from_xywh(bounds.left(), body.top(), gutter_width, body.height());
        let vertical_bar = Rect::from_xywh(body.right(), body.top(), bar, body.height());
        let horizontal_bar = Rect::from_xywh(body.left(), body.bottom(), body.width(), bar);
        let mut widths = self.visible_column_widths(digit_width / zoom);
        let mut spare =
            (body.width() / zoom - widths.iter().map(|(_, width)| width).sum::<f32>()).max(0.0);
        if let Some((_, width)) = widths.iter_mut().find(|(i, _)| {
            self.widths[*i].is_none()
                && self.transaction_column(*i) == Some(&TransactionColumn::Label)
        }) {
            let preferred =
                (self.label_chars as f32 * digit_width / zoom + 2.0 * CELL_PADDING).ceil();
            let extra = (preferred - *width).clamp(0.0, spare);
            *width += extra;
            spare -= extra;
        }
        let fill = widths
            .iter()
            .position(|(i, _)| {
                self.widths[*i].is_none()
                    && self.preset == ColumnPreset::Logs
                    && matches!(self.transaction_column(*i), Some(TransactionColumn::Attribute(key)) if key == "log.message")
            })
            .or_else(|| {
                widths.iter().position(|(i, _)| {
                    self.widths[*i].is_none()
                        && self.transaction_column(*i) == Some(&TransactionColumn::Attributes)
                })
            });
        if let Some(index) = fill {
            widths[index].1 = (widths[index].1 + spare).min(MAX_COLUMN_WIDTH);
        }
        let content_width = widths.iter().map(|(_, width)| *width * zoom).sum::<f32>();
        if let Some(target) = self.reveal_column.take() {
            let mut left = 0.0;
            for (index, width) in &widths {
                let right = left + width * zoom;
                if *index == target {
                    if left < self.horizontal {
                        self.horizontal = left;
                    } else if right > self.horizontal + body.width() {
                        self.horizontal = (right - body.width()).max(0.0);
                    }
                    break;
                }
                left = right;
            }
        }
        self.horizontal = self
            .horizontal
            .clamp(0.0, (content_width - body.width()).max(0.0));
        let previous_columns: Vec<_> = self
            .layout
            .columns
            .iter()
            .map(|column| (column.source_index, column.preview_bytes))
            .collect();
        let mut x = body.left() - self.horizontal;
        let mut columns = Vec::new();
        for (source_index, width) in widths {
            let width = width * zoom;
            let rect = Rect::from_xywh(x, header.top(), width, header_height);
            if rect.right() >= body.left() && rect.left() <= body.right() {
                columns.push(super::layout::ColumnRect {
                    source_index,
                    prepared_index: columns.len(),
                    rect,
                    resize: Rect::from_xywh(
                        rect.right() - 1.0 - theme.splitter_grab / 2.0,
                        header.top(),
                        theme.splitter_grab,
                        header_height + filter_height + body.height(),
                    ),
                    header: ColumnHeader::new(
                        rect,
                        self.column_format_badge(source_index).is_some(),
                        self.filters[source_index].is_some()
                            || self
                                .pointer
                                .is_some_and(|p| header.contains(p) && rect.contains(p)),
                        zoom,
                    ),
                    preview_bytes: ((width / (theme.mono_size * 0.5).max(1.0)).ceil() as usize * 4)
                        .max(PREVIEW_BYTES)
                        .next_power_of_two()
                        .min(ROW_PREVIEW_BYTES),
                });
            }
            x += width;
        }
        let preview_bytes = columns
            .iter()
            .map(|column| column.preview_bytes)
            .sum::<usize>();
        if preview_bytes > ROW_PREVIEW_BYTES {
            for column in &mut columns {
                column.preview_bytes = column.preview_bytes * ROW_PREVIEW_BYTES / preview_bytes;
            }
        }
        self.viewport.clamp(self.len(), body.height(), row_height);
        let visible = RowViewport::visible_rows(body.height(), row_height) as f32;
        let thumb_h = (vertical_bar.height() * (visible / self.len().max(1) as f32).min(1.0))
            .max(24.0 * zoom)
            .min(vertical_bar.height());
        let max_top = self
            .len()
            .saturating_sub(RowViewport::full_rows(body.height(), row_height));
        let fraction = if max_top == 0 {
            0.0
        } else {
            self.viewport.top as f32 / max_top as f32
        };
        let vertical_thumb = Rect::from_xywh(
            vertical_bar.left() + 2.0 * zoom,
            vertical_bar.top() + (vertical_bar.height() - thumb_h) * fraction,
            (bar - 4.0 * zoom).max(0.0),
            thumb_h,
        );
        let thumb_w = (horizontal_bar.width() * horizontal_bar.width() / content_width.max(1.0))
            .max(24.0 * zoom)
            .min(horizontal_bar.width());
        let hfrac = self.horizontal / (content_width - body.width()).max(1.0);
        let horizontal_thumb = Rect::from_xywh(
            horizontal_bar.left() + (horizontal_bar.width() - thumb_w) * hfrac,
            horizontal_bar.top() + 2.0 * zoom,
            thumb_w,
            (bar - 4.0 * zoom).max(0.0),
        );
        self.layout = TableLayout {
            filter_row,
            bounds,
            header,
            body,
            gutter,
            vertical_bar,
            vertical_thumb,
            horizontal_bar,
            horizontal_thumb,
            columns,
            row_height,
            horizontal: self.horizontal,
            content_width,
        };
        if previous_columns
            != self
                .layout
                .columns
                .iter()
                .map(|column| (column.source_index, column.preview_bytes))
                .collect::<Vec<_>>()
        {
            self.invalidate_window();
        }
        self.prepare_visible();
        &self.layout
    }

    fn visible_column_widths(&self, char_width: f32) -> Vec<(usize, f32)> {
        self.columns
            .get()
            .visible_indices()
            .map(|index| {
                let width =
                    self.widths[index].unwrap_or_else(|| match self.transaction_column(index) {
                        Some(TransactionColumn::Attribute(key))
                            if self.preset == ColumnPreset::Logs && key == "log.message" =>
                        {
                            480.0
                        }
                        Some(column) => {
                            let mut width = column.width();
                            if self.is_time_column(index)
                                || matches!(
                                    column,
                                    TransactionColumn::Id | TransactionColumn::Status
                                )
                            {
                                let title = self.column_header_title(index);
                                let text = title.chars().take(20).count() as f32 * char_width;
                                width = width.max(ColumnHeader::width_for_title(text));
                            }
                            width
                        }
                        None if index == 0 => 130.0,
                        None => 180.0,
                    });
                let min = ColumnHeader::minimum_width(self.column_format_badge(index).is_some());
                (index, width.max(min))
            })
            .collect()
    }

    #[must_use]
    pub fn column_header_title(&self, source_index: usize) -> std::borrow::Cow<'_, str> {
        let base = self.column_title(source_index);
        if let Some(badge) = self.column_format_badge(source_index) {
            std::borrow::Cow::Owned(format!("{base} ({})", badge.badge))
        } else if self.is_time_column(source_index) {
            std::borrow::Cow::Owned(format!("{base} ({})", self.time_unit_label()))
        } else {
            std::borrow::Cow::Borrowed(base)
        }
    }

    #[must_use]
    pub fn column_title(&self, source_index: usize) -> &str {
        match &self.source {
            TableSource::Statistics(data) => {
                super::statistics::column_title(&data.name, data.has_intervals(), source_index)
            }
            TableSource::Generator(_) => {
                self.transaction_column(source_index)
                    .map_or("", |c| match c {
                        TransactionColumn::Begin if self.preset == ColumnPreset::Logs => "Time",
                        TransactionColumn::Attribute(key)
                            if self.preset == ColumnPreset::Logs && key == "log.severity" =>
                        {
                            "Severity"
                        }
                        TransactionColumn::Attribute(key)
                            if self.preset == ColumnPreset::Logs && key == "log.message" =>
                        {
                            "Message"
                        }
                        _ => c.title(),
                    })
            }
            TableSource::Signals(signals) => {
                if source_index == 0 {
                    "Time"
                } else {
                    signals
                        .get(source_index - 1)
                        .map_or("", |s| s.name.as_str())
                }
            }
        }
    }

    fn prepare_visible(&mut self) {
        if !matches!(self.state, TableState::Ready | TableState::Empty) {
            self.window = PreparedWindow::default();
            return;
        }
        let visible = RowViewport::visible_rows(self.layout.body.height(), self.layout.row_height)
            .saturating_add(4)
            .min(MAX_PREPARED_ROWS);
        let start = self.viewport.top.saturating_sub(2);
        let end = start.saturating_add(visible).min(self.len());
        if self.window.start == start
            && self.window.end == end
            && self.window.rows.len() as u64 == end.saturating_sub(start)
        {
            return;
        }
        let mut window = PreparedWindow {
            start,
            end,
            rows: Vec::with_capacity((end - start) as usize),
            bytes: 0,
        };
        let mut signal_hints = match &self.rows {
            Rows::Signals { histories, .. } => vec![None; histories.len()],
            _ => Vec::new(),
        };
        for ordinal in start..end {
            let Some(row) = self.prepare_row(ordinal, &mut signal_hints) else {
                continue;
            };
            window.bytes += row
                .cells
                .iter()
                .map(|c| c.text.len() + c.bitmask.as_ref().map_or(0, CellBitmask::bytes))
                .sum::<usize>();
            if window.bytes > PANEL_BYTES as usize {
                break;
            }
            window.rows.push(row);
        }
        self.window = window;
    }

    fn prepare_row(&self, ordinal: u64, signal_hints: &mut [Option<usize>]) -> Option<PreparedRow> {
        let index = self.source_index(ordinal)?;
        match &self.rows {
            Rows::Generator(generator) => {
                let tx = generator.transactions().get(index)?;
                let mut duration = None;
                let cells = self
                    .layout
                    .columns
                    .iter()
                    .map(|column| {
                        let tx_col = self
                            .transaction_column(column.source_index)
                            .expect("transaction column");
                        if self.is_time_column(column.source_index) {
                            let readout = self.time_readout(
                                tx_col,
                                tx,
                                self.time_column_uses_clock(column.source_index),
                            );
                            if *tx_col == TransactionColumn::Duration {
                                duration = readout.as_ref().map(|(_, value)| *value);
                            }
                            let missing = readout.is_none();
                            PreparedCell {
                                text: readout.map_or_else(|| "—".into(), |(text, _)| text),
                                bitmask: None,
                                changed: false,
                                missing,
                                status: None,
                            }
                        } else {
                            let value = tx_col.value(tx);
                            let formatted = self.formats.prepare_cell(
                                &self.translators,
                                value,
                                column.source_index,
                                column.preview_bytes,
                            );
                            PreparedCell {
                                text: formatted.text,
                                bitmask: formatted.bitmask,
                                changed: false,
                                missing: matches!(value, CellValue::Missing),
                                status: matches!(tx_col, TransactionColumn::Status)
                                    .then_some(tx.status),
                            }
                        }
                    })
                    .collect();
                Some(PreparedRow {
                    ordinal,
                    identity: RowIdentity::Transaction(tx.id),
                    time: tx.begin,
                    duration,
                    cells,
                })
            }
            Rows::Signals {
                histories, axis, ..
            } => {
                let row_time = axis
                    .as_ref()
                    .and_then(|a| a.get(index).copied())
                    .or_else(|| {
                        histories
                            .first()
                            .filter(|h| axis.is_none() && index < h.len())
                            .map(|h| h.time(index))
                    })?;
                let mut cells = Vec::new();
                for column in &self.layout.columns {
                    if column.source_index == 0 {
                        cells.push(PreparedCell {
                            text: row_time.to_string(),
                            bitmask: None,
                            changed: false,
                            missing: false,
                            status: None,
                        });
                        continue;
                    }
                    let history = histories.get(column.source_index - 1)?;
                    let hint = signal_hints.get_mut(column.source_index - 1)?;
                    let sample = if self.sort_requested.is_some() {
                        history.index_at(row_time)
                    } else {
                        history.index_at_hint(row_time, hint.unwrap_or(0))
                    };
                    *hint = sample;
                    let missing = sample.is_none();
                    let changed = sample.is_some_and(|i| history.time(i) == row_time);
                    let formatted = self.formats.prepare_signal(
                        &self.translators,
                        column.source_index,
                        history.as_ref(),
                        sample,
                        column.preview_bytes,
                    );
                    cells.push(PreparedCell {
                        text: formatted.text,
                        bitmask: formatted.bitmask,
                        changed,
                        missing,
                        status: None,
                    });
                }
                Some(PreparedRow {
                    ordinal,
                    identity: RowIdentity::SignalTime(row_time),
                    time: row_time,
                    duration: None,
                    cells,
                })
            }
            Rows::None => None,
        }
    }

    #[must_use]
    pub fn cell_filter(&self, ordinal: u64, index: usize) -> Option<super::filter::ColumnFilter> {
        use super::filter::ColumnFilter;
        match &self.rows {
            Rows::Generator(generator) => {
                let tx = generator.transactions().get(self.source_index(ordinal)?)?;
                let column = self.transaction_column(index)?;
                if self.time_column_uses_clock(index)
                    && let Some((_, clock)) = &self.linked_clock
                {
                    return Some(
                        column
                            .clock_value(tx, clock)
                            .map_or_else(ColumnFilter::missing_only, |v| {
                                ColumnFilter::numeric(v.decimal().to_string())
                            }),
                    );
                }
                let format = self.formats.column(&self.translators, index);
                ColumnFilter::exact_cell(column.value(tx), &format)
            }
            Rows::Signals { histories, .. } => {
                let time = self.row_time(ordinal)?;
                if index == 0 {
                    return Some(ColumnFilter::numeric(time.to_string()));
                }
                let history = histories.get(index - 1)?;
                let Some(sample) = history.index_at(time) else {
                    return Some(ColumnFilter::missing_only());
                };
                ColumnFilter::exact_signal(history.value_view(Some(sample)))
            }
            Rows::None => None,
        }
    }

    fn hovered_header(&self) -> Option<usize> {
        let p = self.pointer?;
        if !self.layout.header.contains(p) {
            return None;
        }
        self.layout
            .columns
            .iter()
            .find(|c| c.rect.contains(p))
            .map(|c| c.source_index)
    }

    #[must_use]
    pub fn hovered_cell(&self) -> Option<(u64, usize)> {
        let p = self.pointer?;
        if !self.layout.body.contains(p) {
            return None;
        }
        let row = self.viewport.row_at(
            p.y - self.layout.body.top(),
            self.len(),
            self.layout.row_height,
        )?;
        let col = self
            .layout
            .columns
            .iter()
            .find(|c| c.rect.left() <= p.x && p.x < c.rect.right())?;
        Some((row, col.source_index))
    }

    #[must_use]
    pub fn column_preview(
        &self,
        column: ColumnRef<'_>,
        ordinal: Option<u64>,
        allow_example: bool,
    ) -> ColumnPreview<'_> {
        const LIMIT: usize = 256;
        let (index, field, title) = match column {
            ColumnRef::Registered(i) => (i, self.transaction_column(i), self.column_title(i)),
            ColumnRef::Available(field) => (self.columns.len(), Some(field), field.title()),
        };
        let mut attribute = None;
        let value = if let Some(field) = field.filter(|f| f.attribute_key().is_some())
            && let Some(generator) = self.loaded_generator()
        {
            let summary = field.summary(generator);
            if !matches!(field, TransactionColumn::Member { .. }) {
                attribute = summary;
            }
            let at = |i| field.attribute(generator.transactions().get(i)?);
            ordinal
                .and_then(|row| self.source_index(row))
                .and_then(at)
                .or_else(|| {
                    if allow_example {
                        at(summary?.example_row)
                    } else {
                        None
                    }
                })
                .map(|value| {
                    self.formats
                        .column(&self.translators, index)
                        .cell(CellValue::Attribute(value), LIMIT, None)
                        .text
                })
        } else {
            ordinal
                .filter(|_| index < self.columns.len())
                .and_then(|row| self.cell_text(row, index, LIMIT))
        };
        ColumnPreview {
            title: title.to_owned(),
            value: value.unwrap_or_else(|| "—".into()),
            attribute,
        }
    }

    #[must_use]
    pub fn cell_text(&self, ordinal: u64, source_index: usize, limit: usize) -> Option<String> {
        match &self.rows {
            Rows::Generator(generator) => {
                let tx = generator.transactions().get(self.source_index(ordinal)?)?;
                if self.is_time_column(source_index) {
                    return Some(
                        self.time_readout(
                            self.transaction_column(source_index)?,
                            tx,
                            self.time_column_uses_clock(source_index),
                        )
                        .map_or_else(|| "—".into(), |(text, _)| text),
                    );
                }
                Some(self.transaction_cell(tx, source_index, limit).text)
            }
            Rows::Signals { histories, .. } => {
                let time = self.row_time(ordinal)?;
                if source_index == 0 {
                    return Some(time.to_string());
                }
                let history = histories.get(source_index - 1)?;
                let sample = history.index_at(time);
                Some(
                    self.formats
                        .format_signal(
                            &self.translators,
                            source_index,
                            history.as_ref(),
                            sample,
                            limit,
                        )
                        .text,
                )
            }
            Rows::None => None,
        }
    }

    pub fn accessible_rows(&self) -> impl Iterator<Item = AccessibleRow> + '_ {
        self.window.rows.iter().filter_map(|row| {
            let y =
                self.layout.body.top() + self.viewport.y_of(row.ordinal, self.layout.row_height);
            let bounds = Rect::from_xywh(
                self.layout.gutter.left(),
                y,
                self.layout.body.right() - self.layout.gutter.left(),
                self.layout.row_height,
            );
            (bounds.bottom() > self.layout.body.top() && bounds.top() < self.layout.body.bottom())
                .then(|| AccessibleRow {
                    ordinal: row.ordinal,
                    label: format!(
                        "Row {}. {}",
                        row.ordinal.saturating_add(1),
                        row.cells
                            .iter()
                            .map(|cell| cell.text.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    selected: self.row_selected(row.ordinal),
                    active: self.active.as_ref() == Some(&row.identity),
                    bounds,
                })
        })
    }

    fn copy_request(&self) -> CopyRequest {
        CopyRequest {
            rows: self.rows.clone(),
            order: self.row_order(),
            selection: self.selection.clone(),
            active: self.active_ordinal(),
            columns: self
                .columns
                .get()
                .visible_indices()
                .map(|source_index| CopyColumn {
                    source_index,
                    title: self.column_title(source_index).to_owned(),
                    transaction: self.transaction_column(source_index).cloned(),
                })
                .collect(),
            formats: self.formats.get().clone(),
            translators: self.translators.clone(),
        }
    }

    pub fn copy_task(&self) -> impl FnOnce() -> anyhow::Result<String> + Send + 'static {
        let request = self.copy_request();
        move || request.run()
    }

    pub fn copy_tsv(&self) -> anyhow::Result<String> {
        self.copy_request().run()
    }
}

impl Drop for TableModel {
    fn drop(&mut self) {
        if let Some(order) = self.query_order.take() {
            crate::background::retire(order);
        }
    }
}

impl TableModel {
    fn transaction_cell(&self, tx: &Transaction, source_index: usize, limit: usize) -> Translated {
        let column = self
            .transaction_column(source_index)
            .expect("transaction column");
        self.formats
            .column(&self.translators, source_index)
            .cell(column.value(tx), limit, None)
    }
}

fn normalized_u64(offset: f32, track: f32, maximum: u64) -> u64 {
    if maximum == 0 || !offset.is_finite() || !track.is_finite() || track <= 0.0 {
        return 0;
    }
    const UNITS_PER_PIXEL: f64 = 1024.0;
    let denominator = ((f64::from(track) * UNITS_PER_PIXEL).round() as u64).max(1);
    let numerator =
        ((f64::from(offset.clamp(0.0, track)) * UNITS_PER_PIXEL).round() as u64).min(denominator);
    ((u128::from(maximum) * u128::from(numerator)) / u128::from(denominator)) as u64
}

pub(crate) enum Prop {
    Columns(ColumnSet),
    Widths(Vec<Option<f32>>),
    Formats(TableFormats),
}

impl Prop {
    pub(crate) fn kind(&self) -> u8 {
        match self {
            Self::Columns(_) => 0,
            Self::Widths(_) => 1,
            Self::Formats(_) => 2,
        }
    }
    pub(crate) fn bytes(&self) -> usize {
        match self {
            Self::Columns(columns) => columns.bytes(),
            Self::Widths(widths) => widths.len() * std::mem::size_of::<Option<f32>>(),
            Self::Formats(formats) => formats.bytes(),
        }
    }
}

impl TableModel {
    pub(crate) fn matches_prop(&self, prop: &Prop) -> bool {
        match prop {
            Prop::Columns(columns) => self.columns.get() == columns,
            Prop::Widths(widths) => self.widths.get() == widths,
            Prop::Formats(formats) => self.formats.get() == formats,
        }
    }

    pub(crate) fn swap_prop(&mut self, prop: Prop) -> Prop {
        match prop {
            Prop::Columns(columns) => Prop::Columns(self.swap_columns(columns)),
            Prop::Widths(widths) => Prop::Widths(self.widths.swap(widths)),
            Prop::Formats(formats) => {
                self.formats_changing(&formats);
                Prop::Formats(self.formats.swap(formats))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::point;
    use crate::pipeline::TrackSource;
    use crate::table::SignalSource;
    use crate::table::layout::MIN_COLUMN_WIDTH;
    use volna_trace::data::history::VecHistory;
    use volna_trace::data::transactions::{AttributeValue, SpanKind, Status, TransactionAttribute};
    use volna_trace::data::{SignalShape, WaveValue};

    fn history(times: &[u64], values: &[&str]) -> Arc<dyn SignalHistory> {
        Arc::new(VecHistory {
            shape: SignalShape::Bit,
            times: times.to_vec(),
            values: values
                .iter()
                .map(|value| WaveValue::Bits((*value).into()))
                .collect(),
            initial: WaveValue::Unavailable,
        })
    }

    fn signal_source(name: &str, id: u32) -> SignalSource {
        SignalSource {
            trace: crate::trace::TraceId::A,
            path: vec![name.into()],
            nth: None,
            var: Some(id as usize),
            signal: Some(Traced::new(crate::trace::TraceId::A, SignalRef(id))),
            name: name.into(),
        }
    }

    fn signal_model(budget: MemoryBudget) -> TableModel {
        let mut model = TableModel::new(
            TableSource::Signals(vec![signal_source("a", 1), signal_source("b", 2)]),
            Link::default(),
            budget,
            Translators::builtin(),
        );
        model
            .attach(&mut Document::new(), &Default::default())
            .unwrap();
        model
    }

    #[test]
    fn merged_axis_collapses_coincident_and_repeated_changes() {
        let budget = MemoryBudget::new(16 * 1024 * 1024);
        let mut model = signal_model(budget.clone());
        let a = history(&[5, 5, 10, 30], &["0", "1", "0", "1"]);
        let b = history(&[1, 10, 20], &["1", "0", "1"]);
        assert!(!model.build_signal_rows(vec![a, b]).unwrap());
        let Rows::Signals {
            axis: Some(axis), ..
        } = &model.rows
        else {
            panic!()
        };
        assert_eq!(&**axis, &[1, 5, 10, 20, 30]);
        assert_eq!(budget.used(), PANEL_BYTES + 5 * 8);
        drop(model);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn single_signal_uses_history_as_its_axis_without_allocation() {
        let budget = MemoryBudget::new(8 * 1024 * 1024);
        let mut model = TableModel::new(
            TableSource::Signals(vec![signal_source("a", 1)]),
            Link::default(),
            budget.clone(),
            Translators::builtin(),
        );
        model
            .attach(&mut Document::new(), &Default::default())
            .unwrap();
        model
            .build_signal_rows(vec![history(&[2, 8], &["0", "1"])])
            .unwrap();
        assert_eq!(model.len(), 2);
        assert_eq!(model.row_time(1), Some(8));
        assert_eq!(budget.used(), PANEL_BYTES);
    }

    #[test]
    fn axis_refusal_is_atomic_and_reports_required_admission() {
        let budget = MemoryBudget::new(PANEL_BYTES + 16);
        let mut model = signal_model(budget.clone());
        let error = model
            .build_signal_rows(vec![
                history(&[1, 2], &["0", "1"]),
                history(&[3, 4], &["0", "1"]),
            ])
            .unwrap_err()
            .to_string();
        assert!(error.contains("32 bytes"));
        assert_eq!(budget.used(), PANEL_BYTES);
        assert_eq!(model.len(), 0);
    }

    #[test]
    fn signal_axis_work_is_sliced_and_cancel_releases_the_build() {
        let budget = MemoryBudget::new(16 * 1024 * 1024);
        let mut model = signal_model(budget.clone());
        let times: Vec<u64> = (0..20_000).collect();
        let values = vec!["0"; times.len()];
        assert_eq!(
            model
                .begin_signal_rows(vec![history(&times, &values), history(&times, &values)])
                .unwrap(),
            None
        );
        assert!(model.tick(Instant::now()));
        assert!(model.axis_build.is_some(), "one tick must remain bounded");
        assert!(budget.used() > PANEL_BYTES);

        model.attached = true;
        assert!(model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::Cancel,
            Instant::now(),
        ));
        assert!(model.axis_build.is_none());
        assert_eq!(budget.used(), PANEL_BYTES);
    }

    #[test]
    fn signal_window_formats_only_horizontally_intersecting_columns() {
        let sources = (0..20)
            .map(|index| signal_source(&format!("s{index}"), index + 1))
            .collect();
        let histories = (0..20).map(|_| history(&[1, 2], &["0", "1"])).collect();
        let mut model = TableModel::new(
            TableSource::Signals(sources),
            Link::default(),
            MemoryBudget::new(16 * 1024 * 1024),
            Translators::builtin(),
        );
        model.build_signal_rows(histories).unwrap();
        model.state = TableState::Ready;
        model.layout(
            Rect::from_xywh(0.0, 0.0, 320.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        let first: Vec<_> = model
            .layout
            .columns
            .iter()
            .map(|column| column.source_index)
            .collect();
        assert!(
            model
                .window
                .rows
                .iter()
                .all(|row| row.cells.len() == first.len())
        );
        assert!(first.len() < 21);

        model.horizontal = 2_000.0;
        model.layout(
            Rect::from_xywh(0.0, 0.0, 320.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        let second: Vec<_> = model
            .layout
            .columns
            .iter()
            .map(|column| column.source_index)
            .collect();
        assert_ne!(first, second);
        assert!(
            model
                .window
                .rows
                .iter()
                .all(|row| row.cells.len() == second.len())
        );
    }

    #[test]
    fn signal_projection_borrows_before_enforcing_preview_and_copy_limits() {
        struct BorrowOnly {
            value: String,
        }
        impl SignalHistory for BorrowOnly {
            fn shape(&self) -> SignalShape {
                SignalShape::Text
            }
            fn len(&self) -> usize {
                1
            }
            fn time(&self, _: usize) -> u64 {
                7
            }
            fn value(&self, _: Option<usize>) -> WaveValue {
                panic!("table must not clone the complete signal value")
            }
            fn value_view(&self, _: Option<usize>) -> volna_trace::data::value_view::ValueView<'_> {
                volna_trace::data::value_view::ValueView::Text(self.value.as_str().into())
            }
            fn bit(&self, _: Option<usize>) -> volna_trace::data::Bit {
                volna_trace::data::Bit::Other
            }
        }

        let mut model = TableModel::new(
            TableSource::Signals(vec![signal_source("wide", 1)]),
            Link::default(),
            MemoryBudget::new(16 * 1024 * 1024),
            Translators::builtin(),
        );
        model
            .build_signal_rows(vec![Arc::new(BorrowOnly {
                value: "x".repeat(COPY_BYTES + 1),
            })])
            .unwrap();
        model.state = TableState::Ready;
        model.layout(
            Rect::from_xywh(0.0, 0.0, 500.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        assert!(model.window.rows[0].cells[1].text.len() <= PREVIEW_BYTES);
        assert_eq!(
            model.column_fit_width(1, &Theme::one_dark(), &mut crate::scene::MonoMeasure),
            Some(MAX_COLUMN_WIDTH)
        );
        model.resize_column(1, 1200.0);
        model.layout(
            Rect::from_xywh(0.0, 0.0, 500.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        assert!(model.window.rows[0].cells[1].text.len() > PREVIEW_BYTES);
        assert!(model.window.rows[0].cells[1].text.ends_with('…'));
        model.active = Some(RowIdentity::SignalTime(7));
        assert!(model.copy_tsv().unwrap_err().to_string().contains("64 KiB"));
    }

    fn transaction(id: u64, begin: u64, label: &str) -> Transaction {
        Transaction {
            id: TransactionRef(id),
            generator: volna_trace::data::transactions::TrackRef(7),
            begin,
            end: begin + 8,
            status: Status::Ok,
            kind: SpanKind::Producer,
            parent: None,
            attributes: vec![
                TransactionAttribute {
                    key: "vtr.label".into(),
                    value: AttributeValue::Text(label.into()),
                },
                TransactionAttribute {
                    key: "addr".into(),
                    value: AttributeValue::U64(0x80),
                },
            ]
            .into(),
            events: vec![],
            stages: vec![],
        }
    }

    fn generator_model(records: Vec<Transaction>) -> TableModel {
        let generator = crate::data::loaded_tracks::LoadedGenerator::new(
            volna_trace::data::transactions::TrackRef(7),
            records,
            HashMap::new(),
            vec![],
        )
        .unwrap();
        let mut model = TableModel::new(
            TableSource::Generator(TrackSource::Unresolved {
                trace: crate::trace::TraceId::A,
                path: vec!["request".into()],
            }),
            Link::default(),
            MemoryBudget::new(16 * 1024 * 1024),
            Translators::builtin(),
        );
        model.set_generator(generator.full().unwrap().rows().clone());
        model.state = TableState::Ready;
        model
    }

    fn set_filter(
        model: &mut TableModel,
        column: usize,
        mode: super::super::filter::FilterMode,
        query: &str,
    ) {
        assert!(model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::SetFilter {
                source_index: column,
                filter: Some(super::super::filter::ColumnFilter {
                    mode,
                    query: query.into(),
                    ..Default::default()
                })
            },
            Instant::now()
        ));
    }

    #[test]
    fn picker_examples_use_the_table_radix_and_inspection_keeps_missing_values() {
        let first = transaction(1, 0, "idle");
        let mut second = transaction(2, 1, "transfer");
        second.attributes_mut().push(TransactionAttribute {
            key: "request".into(),
            value: AttributeValue::Map(vec![("size".into(), AttributeValue::U64(16))]),
        });
        let mut table = generator_model(vec![first, second]);
        let addr = TransactionColumn::Attribute("addr".into());
        let size = TransactionColumn::member(vec!["request".into(), "size".into()]);
        let example = |table: &TableModel, field: &TransactionColumn| {
            table
                .column_preview(ColumnRef::Available(field), Some(0), true)
                .value
        };
        assert_eq!(example(&table, &addr), "0x80");
        assert_eq!(example(&table, &size), "0x10");
        assert_eq!(
            table
                .column_preview(ColumnRef::Available(&size), Some(0), false)
                .value,
            "—"
        );
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        table.command(
            &mut doc,
            panel,
            TableCommand::NumberFormat("bin".into()),
            Instant::now(),
        );
        assert_eq!(example(&table, &size), "0b10000");
        table.command(
            &mut doc,
            panel,
            TableCommand::ShowTransactionColumn(size),
            Instant::now(),
        );
        let index = table
            .columns
            .visible_indices()
            .find(|&i| table.column_title(i) == "request.size")
            .unwrap();
        assert_eq!(table.cell_text(1, index, 64).as_deref(), Some("0b10000"));
        table.command(
            &mut doc,
            panel,
            TableCommand::ColumnFormat {
                source_index: index,
                translator: Some("udec".into()),
            },
            Instant::now(),
        );
        assert_eq!(
            table
                .column_preview(ColumnRef::Registered(index), Some(0), true)
                .value,
            "16"
        );
    }

    #[test]
    fn nested_fields_filter_and_copy_distinctly_from_dotted_keys() {
        let records = ["read", "write"]
            .into_iter()
            .enumerate()
            .map(|(i, operation)| {
                let mut record = transaction(i as u64 + 1, i as u64, "request");
                record.attributes_mut().push(TransactionAttribute {
                    key: "payload.request".into(),
                    value: AttributeValue::Map(vec![(
                        "op".into(),
                        AttributeValue::Text(operation.into()),
                    )]),
                });
                record.attributes_mut().push(TransactionAttribute {
                    key: "payload.request.op".into(),
                    value: AttributeValue::Text("unrelated".into()),
                });
                record
            })
            .collect();
        let mut table = generator_model(records);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        let nested = TransactionColumn::member(vec!["payload.request".into(), "op".into()]);
        table.command(
            &mut doc,
            panel,
            TableCommand::ShowTransactionColumn(nested),
            Instant::now(),
        );
        let index = table
            .columns
            .visible_indices()
            .find(|&i| table.column_title(i) == "payload.request.op")
            .unwrap();
        set_filter(
            &mut table,
            index,
            super::super::filter::FilterMode::Exact,
            "write",
        );
        finish_sort(&mut table);
        assert_eq!(table.len(), 1);
        table.command(&mut doc, panel, TableCommand::Select(0), Instant::now());
        let tsv = table.copy_tsv().unwrap();
        assert!(tsv.lines().next().unwrap().ends_with("payload.request.op"));
        assert!(tsv.ends_with("\twrite"), "{tsv}");
    }

    #[test]
    fn cancelling_a_visibility_change_restores_the_searched_column() {
        let mut table = generator_model(vec![
            transaction(1, 10, "transfer"),
            transaction(2, 20, "idle"),
        ]);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        table.command(
            &mut doc,
            panel,
            TableCommand::Search("transfer".into()),
            Instant::now(),
        );
        finish_sort(&mut table);
        let hide = TableCommand::ToggleTransactionColumn(TransactionColumn::Label);
        table.command(&mut doc, panel, hide.clone(), Instant::now());
        table.tick(Instant::now());
        table.command(&mut doc, panel, TableCommand::Cancel, Instant::now());
        finish_sort(&mut table);
        assert!(table.columns.transaction_visible(TransactionColumn::Label));
        assert_eq!(table.search(), "transfer");
        assert_eq!(table.len(), 1);
        assert_eq!(table.row_time(0), Some(10));
        table.command(&mut doc, panel, hide, Instant::now());
        finish_sort(&mut table);
        assert!(table.is_empty());
    }

    #[test]
    fn cancelling_after_reset_does_not_transfer_a_filter_to_a_replacement_column() {
        use super::super::filter::FilterMode;
        let transfer = |id, src: &str, dst: &str| {
            let mut row = transaction(id, id * 10, "transfer");
            for (key, value) in [("src", src), ("dst", dst)] {
                row.attributes_mut().push(TransactionAttribute {
                    key: key.into(),
                    value: AttributeValue::Text(value.into()),
                });
            }
            row
        };
        let mut table = generator_model(vec![
            transfer(1, "east", "west"),
            transfer(2, "west", "east"),
        ]);
        let mut doc = Document::new();
        let mut apply = |table: &mut TableModel, command| {
            assert!(table.command(&mut doc, crate::panels::PanelId(1), command, Instant::now()));
        };
        let show = |key: &str| {
            TableCommand::ShowTransactionColumn(TransactionColumn::Attribute(key.into()))
        };
        apply(&mut table, show("src"));
        set_filter(&mut table, 5, FilterMode::Exact, "ok");
        set_filter(&mut table, 7, FilterMode::Exact, "east");
        finish_sort(&mut table);
        assert_eq!(table.len(), 1);
        assert_eq!(table.row_time(0), Some(10));

        apply(&mut table, TableCommand::ResetColumns);
        table.tick(Instant::now());
        apply(&mut table, show("dst"));
        assert!(table.querying());
        assert_eq!(table.applied_filter(7), None);
        apply(&mut table, TableCommand::Cancel);
        finish_sort(&mut table);
        assert!(
            table
                .columns
                .transaction_visible(TransactionColumn::Attribute("dst".into()))
        );
        assert_eq!(table.applied_filter(7), None);
        assert_eq!(table.len(), 2);

        set_filter(&mut table, 7, FilterMode::Exact, "east");
        finish_sort(&mut table);
        assert_eq!(table.len(), 1);
        assert_eq!(table.row_time(0), Some(20));
    }

    #[test]
    fn cancelling_a_radix_change_keeps_the_matching_id_without_requerying() {
        let mut table = generator_model(vec![transaction(0x82a2, 10, "transfer")]);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        table.command(
            &mut doc,
            panel,
            TableCommand::Search("0x82a2".into()),
            Instant::now(),
        );
        finish_sort(&mut table);
        for change in [
            TableCommand::NumberFormat("udec".into()),
            TableCommand::ColumnFormat {
                source_index: 4,
                translator: Some("bin".into()),
            },
        ] {
            table.command(&mut doc, panel, change, Instant::now());
            assert!(table.querying());
            table.command(&mut doc, panel, TableCommand::Cancel, Instant::now());
            table.tick(Instant::now());
            assert!(!table.querying());
            assert_eq!(table.search(), "0x82a2");
            assert_eq!(table.cell_text(0, 4, 64).as_deref(), Some("0x82a2"));
        }
    }

    #[test]
    fn cancelling_an_id_format_change_preserves_the_applied_table_radix() {
        let mut table = generator_model(vec![transaction(16, 10, "transfer")]);
        let mut doc = Document::new();
        let mut apply = |table: &mut TableModel, command| {
            assert!(table.command(&mut doc, crate::panels::PanelId(1), command, Instant::now()));
        };
        let id_format = |id: &str| TableCommand::ColumnFormat {
            source_index: 4,
            translator: Some(id.into()),
        };
        apply(
            &mut table,
            TableCommand::ShowTransactionColumn(TransactionColumn::Attribute("addr".into())),
        );
        apply(&mut table, id_format("udec"));
        set_filter(
            &mut table,
            4,
            super::super::filter::FilterMode::Expression,
            "16",
        );
        finish_sort(&mut table);
        apply(&mut table, TableCommand::NumberFormat("bin".into()));
        assert!(!table.querying());
        assert_eq!(table.cell_text(0, 7, 64).as_deref(), Some("0b10000000"));

        apply(&mut table, id_format("hex"));
        assert!(table.querying());
        apply(&mut table, TableCommand::Cancel);
        assert!(!table.querying());
        assert_eq!(table.cell_text(0, 4, 64).as_deref(), Some("16"));
        assert_eq!(table.cell_text(0, 7, 64).as_deref(), Some("0b10000000"));
    }

    #[test]
    fn search_finds_displayed_null_but_skips_absent_attributes() {
        let mut absent = transaction(1, 10, "transfer");
        absent.attributes_mut().truncate(1);
        let mut explicit = transaction(2, 20, "transfer");
        explicit.attributes_mut()[1].value = AttributeValue::Null;
        let mut table = generator_model(vec![absent, explicit]);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        table.command(
            &mut doc,
            panel,
            TableCommand::ShowTransactionColumn(TransactionColumn::Attribute("addr".into())),
            Instant::now(),
        );
        assert_eq!(table.cell_text(0, 7, 64).as_deref(), Some("—"));
        assert_eq!(table.cell_text(1, 7, 64).as_deref(), Some("null"));
        table.command(
            &mut doc,
            panel,
            TableCommand::Search("null".into()),
            Instant::now(),
        );
        finish_sort(&mut table);
        assert_eq!(table.len(), 1);
        assert_eq!(table.row_time(0), Some(20));
    }

    #[test]
    fn changing_radix_reuses_results_for_text_and_overridden_columns() {
        use crate::table::filter::FilterMode;
        let mut table = generator_model(vec![
            transaction(16, 10, "transfer"),
            transaction(17, 20, "idle"),
        ]);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        let mut apply = |table: &mut TableModel, command| {
            assert!(table.command(&mut doc, panel, command, Instant::now()));
            finish_sort(table);
        };
        set_filter(&mut table, 0, FilterMode::Contains, "transfer");
        finish_sort(&mut table);
        let one_index = table.budget.used();
        table.budget.set_limit(one_index);
        apply(&mut table, TableCommand::NumberFormat("udec".into()));
        assert_eq!(table.len(), 1);
        assert_eq!(table.cell_text(0, 4, 64).as_deref(), Some("16"));

        table.budget.set_limit(2 * one_index);
        apply(
            &mut table,
            TableCommand::ColumnFormat {
                source_index: 4,
                translator: Some("hex".into()),
            },
        );
        apply(&mut table, TableCommand::Search("0x10".into()));
        table.budget.set_limit(one_index);
        apply(&mut table, TableCommand::NumberFormat("bin".into()));
        assert_eq!(table.len(), 1);
        assert_eq!(table.cell_text(0, 4, 64).as_deref(), Some("0x10"));
    }

    #[test]
    fn search_finds_displayed_ids_and_rechecks_when_formats_change() {
        let mut table = generator_model(vec![
            transaction(0x82a2, 10, "transfer"),
            transaction(0x1234, 20, "transfer"),
        ]);
        let mut doc = Document::new();
        let mut apply = |command| {
            assert!(table.command(&mut doc, crate::panels::PanelId(1), command, Instant::now()));
            finish_sort(&mut table);
            (table.len(), table.row_time(0))
        };
        assert_eq!(apply(TableCommand::Search("33442".into())), (0, None));
        for query in ["0x82a2", "0X82A2", "82a2", "0x82a2"] {
            assert_eq!(
                apply(TableCommand::Search(query.into())),
                (1, Some(10)),
                "{query}"
            );
        }
        assert_eq!(apply(TableCommand::NumberFormat("bin".into())), (0, None));
        assert_eq!(
            apply(TableCommand::Search("0b1000001010100010".into())),
            (1, Some(10))
        );
        assert_eq!(
            apply(TableCommand::ColumnFormat {
                source_index: 4,
                translator: Some("bitmask".into()),
            }),
            (0, None)
        );
        assert_eq!(apply(TableCommand::Search("0x82a2".into())), (1, Some(10)));
        assert_eq!(
            apply(TableCommand::NumberFormat("udec".into())),
            (1, Some(10))
        );
    }

    #[test]
    fn signal_search_and_numeric_filters_follow_the_displayed_format() {
        let mut table = signal_model(MemoryBudget::new(16 * 1024 * 1024));
        let signals = |width, bits: [&str; 2]| {
            Arc::new(VecHistory {
                shape: SignalShape::Vector { width },
                times: vec![7, 9],
                values: bits
                    .into_iter()
                    .map(|v| WaveValue::Bits(v.into()))
                    .collect(),
                initial: WaveValue::Unavailable,
            }) as Arc<dyn SignalHistory>
        };
        table
            .build_signal_rows(vec![
                signals(
                    32,
                    [
                        "00111111110000000000000000000000",
                        "00000000000000000000000000000000",
                    ],
                ),
                signals(8, ["11111111", "00001010"]),
            ])
            .unwrap();
        table.state = TableState::Ready;
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        let exact = table.cell_filter(1, 2);
        table.command(
            &mut doc,
            panel,
            TableCommand::Search("00001010".into()),
            Instant::now(),
        );
        finish_sort(&mut table);
        assert!(table.is_empty());
        table.command(
            &mut doc,
            panel,
            TableCommand::Search(String::new()),
            Instant::now(),
        );
        set_filter(
            &mut table,
            2,
            crate::table::filter::FilterMode::Exact,
            "00001010",
        );
        finish_sort(&mut table);
        assert!(table.is_empty());
        table.command(
            &mut doc,
            panel,
            TableCommand::SetFilter {
                source_index: 2,
                filter: exact,
            },
            Instant::now(),
        );
        finish_sort(&mut table);
        assert_eq!((table.len(), table.row_time(0)), (1, Some(9)));
        table.command(&mut doc, panel, TableCommand::ClearFilters, Instant::now());
        for (index, format, query, expected) in [
            (2, "hex", "0x0a", 9),
            (2, "bin", "0b00001010", 9),
            (2, "sdec", "-1", 7),
            (2, "udec", "255", 7),
            (1, "float", "1.5", 7),
        ] {
            table.command(
                &mut doc,
                panel,
                TableCommand::ColumnFormat {
                    source_index: index,
                    translator: Some(format.into()),
                },
                Instant::now(),
            );
            table.command(
                &mut doc,
                panel,
                TableCommand::Search(query.into()),
                Instant::now(),
            );
            finish_sort(&mut table);
            assert_eq!(table.len(), 1, "{query}");
            assert_eq!(table.row_time(0), Some(expected));
            assert_eq!(table.cell_text(0, index, 64).as_deref(), Some(query));

            table.command(
                &mut doc,
                panel,
                TableCommand::Search(String::new()),
                Instant::now(),
            );
            set_filter(
                &mut table,
                index,
                crate::table::filter::FilterMode::Expression,
                query,
            );
            finish_sort(&mut table);
            assert_eq!(table.len(), 1, "{format} filter {query}");
            assert_eq!(table.row_time(0), Some(expected));
            table.command(&mut doc, panel, TableCommand::ClearFilters, Instant::now());
        }
    }

    #[test]
    fn nested_fields_are_searchable_inside_their_column() {
        use crate::table::filter::FilterMode;
        let mut row = transaction(1, 1, "read");
        row.attributes_mut()[1].value =
            AttributeValue::Map(vec![("size".into(), AttributeValue::U64(16))]);
        let mut table = generator_model(vec![row]);
        table.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        assert_eq!(table.cell_text(0, 7, 64).as_deref(), Some("map[1]"));
        table.command(
            &mut doc,
            panel,
            TableCommand::Search("0x10".into()),
            Instant::now(),
        );
        finish_sort(&mut table);
        assert!(table.is_empty());
        table.command(
            &mut doc,
            panel,
            TableCommand::Search(String::new()),
            Instant::now(),
        );
        for (mode, query) in [
            (FilterMode::Contains, "0x10"),
            (FilterMode::Expression, "10"),
        ] {
            set_filter(&mut table, 7, mode, query);
            finish_sort(&mut table);
            assert_eq!(table.len(), 1);
        }
    }

    #[test]
    fn mixed_attributes_use_each_cells_display_format() {
        use crate::table::filter::FilterMode;
        let values = [
            AttributeValue::Text("read".into()),
            AttributeValue::U64(16),
            AttributeValue::U64(10),
            AttributeValue::F64(10.0),
        ];
        let mut table = generator_model(
            values
                .into_iter()
                .enumerate()
                .map(|(i, value)| {
                    let mut row = transaction(i as u64 + 1, i as u64, "row");
                    row.attributes_mut()[1].value = value;
                    row
                })
                .collect(),
        );
        table.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        assert_eq!(table.cell_text(1, 7, 64).as_deref(), Some("0x10"));
        assert_eq!(table.cell_text(3, 7, 64).as_deref(), Some("10.0"));
        for (mode, query, expected) in [
            (FilterMode::Expression, "10", vec![1, 3]),
            (FilterMode::Expression, "a", vec![2]),
            (FilterMode::Exact, "10", vec![]),
            (FilterMode::Contains, "10", vec![1, 3]),
        ] {
            set_filter(&mut table, 7, mode, query);
            finish_sort(&mut table);
            assert_eq!(
                (0..table.len())
                    .map(|r| table.row_time(r).unwrap())
                    .collect::<Vec<_>>(),
                expected,
                "{query}"
            );
        }
    }

    #[test]
    fn exact_byte_filter_distinguishes_equal_length_values() {
        let mut rows = vec![transaction(1, 1, "row"), transaction(2, 2, "row")];
        rows[0].attributes_mut()[1].value = AttributeValue::Bytes(vec![0, 0xfe]);
        rows[1].attributes_mut()[1].value = AttributeValue::Bytes(vec![0, 0xff]);
        let mut table = generator_model(rows);
        table.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        for row in 0..2 {
            assert_eq!(table.cell_text(row, 7, 64).as_deref(), Some("2 bytes"));
        }
        let filter = table.cell_filter(1, 7);
        table.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::SetFilter {
                source_index: 7,
                filter,
            },
            Instant::now(),
        );
        finish_sort(&mut table);
        assert_eq!((table.len(), table.row_time(0)), (1, Some(2)));
    }

    #[test]
    fn filtering_by_a_real_cell_preserves_its_exact_value() {
        let mut table = generator_model(
            [0.3, 0.3_f64.next_up(), 1e-200]
                .into_iter()
                .enumerate()
                .map(|(i, v)| {
                    let mut row = transaction(i as u64 + 1, i as u64, "row");
                    row.attributes_mut()[1].value = AttributeValue::F64(v);
                    row
                })
                .collect(),
        );
        table.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        for row in 0..3 {
            let filter = table.cell_filter(row, 7);
            table.command(
                &mut doc,
                panel,
                TableCommand::SetFilter {
                    source_index: 7,
                    filter,
                },
                Instant::now(),
            );
            finish_sort(&mut table);
            assert_eq!((table.len(), table.row_time(0)), (1, Some(row)));
            table.command(&mut doc, panel, TableCommand::ClearFilters, Instant::now());
        }
    }

    #[test]
    fn numeric_filters_follow_the_column_radix_and_support_explicit_bases() {
        use crate::table::filter::FilterMode::Expression;
        let mut table = generator_model(
            [2, 10, 16, 0x82a2, u64::MAX]
                .into_iter()
                .enumerate()
                .map(|(i, id)| transaction(id, i as u64, "item"))
                .collect(),
        );
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        for (query, expected) in [
            ("82a2", 3),
            ("0x82a2", 3),
            (">= f AND < 11", 2),
            ("a..f", 1),
            ("0b10", 0),
            ("0d10", 1),
            ("10", 2),
        ] {
            set_filter(&mut table, 4, Expression, query);
            finish_sort(&mut table);
            assert_eq!(table.len(), 1, "{query}");
            assert_eq!(table.row_time(0), Some(expected), "{query}");
        }
        for (format, expected) in [("bin", 0), ("udec", 1), ("sdec", 1)] {
            table.command(
                &mut doc,
                panel,
                TableCommand::ColumnFormat {
                    source_index: 4,
                    translator: Some(format.into()),
                },
                Instant::now(),
            );
            finish_sort(&mut table);
            assert_eq!(table.len(), 1);
            assert_eq!(table.row_time(0), Some(expected));
        }
        set_filter(&mut table, 4, Expression, "-1");
        finish_sort(&mut table);
        assert_eq!(table.row_time(0), Some(4));
        assert_eq!(table.cell_filter(0, 4).unwrap().query, "-1");
    }

    #[test]
    fn search_tracks_visible_fields_and_cell_filters_keep_exact_raw_values() {
        let mut a = transaction(1, 10, "read");
        let mut b = transaction(2, 20, "read");
        a.attributes_mut()[1].value = AttributeValue::U64(u64::MAX);
        b.attributes_mut()[1].value = AttributeValue::U64(u64::MAX - 1);
        let mut table = generator_model(vec![a, b]);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        let address = TransactionColumn::Attribute("addr".into());
        table.command(
            &mut doc,
            panel,
            TableCommand::Search("0xfffffff".into()),
            Instant::now(),
        );
        finish_sort(&mut table);
        assert!(table.is_empty());
        table.command(
            &mut doc,
            panel,
            TableCommand::ShowTransactionColumn(address.clone()),
            Instant::now(),
        );
        finish_sort(&mut table);
        assert_eq!(table.len(), 2);
        let column = table
            .columns
            .visible_indices()
            .find(|&i| table.column_title(i) == "addr")
            .unwrap();
        assert_eq!(
            table.cell_text(0, column, 64).unwrap(),
            "0xffffffffffffffff"
        );
        let filter = table.cell_filter(0, column);
        table.command(
            &mut doc,
            panel,
            TableCommand::SetFilter {
                source_index: column,
                filter,
            },
            Instant::now(),
        );
        finish_sort(&mut table);
        assert_eq!(table.len(), 1);
        assert_eq!(table.row_time(0), Some(10));
        table.command(
            &mut doc,
            panel,
            TableCommand::ToggleTransactionColumn(address),
            Instant::now(),
        );
        finish_sort(&mut table);
        assert!(table.is_empty());
        table.command(
            &mut doc,
            panel,
            TableCommand::Search(String::new()),
            Instant::now(),
        );
        finish_sort(&mut table);
        assert_eq!(table.len(), 1);
        assert_eq!(table.row_time(0), Some(10));
    }

    #[test]
    #[ignore = "10M resident transactions; run in release mode"]
    fn ten_million_transactions_filter_on_background_worker() {
        use super::super::filter::FilterMode;
        let rows = (0..10_000_000)
            .map(|i| Transaction {
                id: TransactionRef(i + 1),
                generator: volna_trace::data::transactions::TrackRef(7),
                begin: i,
                end: i + 1,
                status: Status::Ok,
                kind: SpanKind::Producer,
                parent: None,
                attributes: Default::default(),
                events: vec![],
                stages: vec![],
            })
            .collect();
        let mut model = generator_model(rows);
        set_filter(&mut model, 1, FilterMode::Expression, "> 5000000");
        set_filter(&mut model, 4, FilterMode::Expression, "<= 0d9000000");
        let start = std::time::Instant::now();
        finish_sort(&mut model);
        assert_eq!(model.len(), 3_999_999);
        assert_eq!(model.row_time(0), Some(5_000_001));
        assert_eq!(model.row_time(model.len() - 1), Some(8_999_999));
        assert_eq!(model.budget.used(), 1_406_256);
        eprintln!(
            "10M resident transactions, two numeric predicates: {:?}, {} index bytes",
            start.elapsed(),
            model.budget.used()
        );
    }

    #[test]
    fn filters_combine_raw_values_preserve_sort_and_selected_identity() {
        use super::super::filter::FilterMode;
        let mut records: Vec<_> = (1..=40)
            .map(|i| {
                transaction(
                    i,
                    i * 10,
                    if i % 2 == 0 {
                        "cache_load_miss"
                    } else {
                        "store"
                    },
                )
            })
            .collect();
        records[19].attributes_mut()[1].value =
            AttributeValue::shared(AttributeValue::U64(9_007_199_254_740_993));
        records[21].attributes_mut()[1].value =
            AttributeValue::shared(AttributeValue::U64(9_007_199_254_740_992));
        let mut model = generator_model(records);
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        model.cycle_sort(1);
        model.cycle_sort(1);
        finish_sort(&mut model);
        model.active = Some(RowIdentity::Transaction(TransactionRef(20)));
        set_filter(&mut model, 0, FilterMode::Wildcard, "*LOAD*");
        set_filter(&mut model, 1, FilterMode::Expression, "> 100 AND < 300");
        finish_sort(&mut model);
        assert_eq!(model.len(), 9);
        assert_eq!(model.row_time(0), Some(280));
        assert_eq!(model.active_ordinal(), Some(4));
        assert!(model.applied_sort().unwrap().descending);
        set_filter(
            &mut model,
            7,
            FilterMode::Expression,
            "= 0d9007199254740993",
        );
        finish_sort(&mut model);
        assert_eq!(model.len(), 1);
        assert_eq!(model.row_time(0), Some(200));
        assert_eq!(model.active_ordinal(), Some(0));
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        model.command(&mut doc, panel, TableCommand::ToggleFilters, Instant::now());
        model.command(&mut doc, panel, TableCommand::ToggleFilters, Instant::now());
        model.command(
            &mut doc,
            panel,
            TableCommand::NumberFormat("udec".into()),
            Instant::now(),
        );
        assert_eq!(model.len(), 1);
        assert!(!model.filters_visible);
        model.command(&mut doc, panel, TableCommand::ClearFilters, Instant::now());
        finish_sort(&mut model);
        assert_eq!(model.len(), 40);
        assert_eq!(model.row_time(0), Some(400));
    }

    #[test]
    fn aggregate_missing_filters_do_not_treat_null_leaves_as_missing_columns() {
        use super::super::filter::{ColumnFilter, FilterMode, Missing};
        let mut records: Vec<_> = (1..=4).map(|i| transaction(i, i, "row")).collect();
        records[0].attributes_mut().truncate(1);
        records[1].attributes_mut()[1].value = AttributeValue::List(vec![AttributeValue::Null]);
        records[2].attributes_mut()[1].value = AttributeValue::Null;
        records[3].attributes_mut()[1].value =
            AttributeValue::Map(vec![("nested".into(), AttributeValue::Null)]);
        let mut model = generator_model(records);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        for (missing, query) in [(Missing::Only, ""), (Missing::Include, "no match")] {
            model.command(
                &mut doc,
                panel,
                TableCommand::SetFilter {
                    source_index: 6,
                    filter: Some(ColumnFilter {
                        missing,
                        query: query.into(),
                        mode: FilterMode::Contains,
                        ..Default::default()
                    }),
                },
                Instant::now(),
            );
            finish_sort(&mut model);
            assert_eq!(model.len(), 1);
            assert_eq!(model.row_time(0), Some(1));
        }
        model.command(&mut doc, panel, TableCommand::ClearFilters, Instant::now());
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        model.command(
            &mut doc,
            panel,
            TableCommand::SetFilter {
                source_index: 7,
                filter: Some(ColumnFilter {
                    missing: Missing::Only,
                    ..Default::default()
                }),
            },
            Instant::now(),
        );
        finish_sort(&mut model);
        assert_eq!(model.len(), 2);
        assert_eq!(model.row_time(0), Some(1));
        assert_eq!(model.row_time(1), Some(3));
    }

    #[test]
    fn filtered_sort_admission_includes_bitmap_and_retained_index() {
        use super::super::filter::FilterMode;
        let mut model = generator_model((1..=100).map(|i| transaction(i, i, "row")).collect());
        set_filter(&mut model, 4, FilterMode::Expression, ">= 0d99");
        finish_sort(&mut model);
        let bitmap = super::super::filter::index::required_bytes(100).unwrap();
        assert_eq!(model.budget.used(), bitmap);
        model.budget.set_limit(bitmap + 8);
        assert!(
            !model.can_sort_column(1),
            "a sparse sort still needs the source bitmap"
        );
        model.budget.set_limit(bitmap * 2 + 8);
        assert!(model.cycle_sort(1));
        finish_sort(&mut model);
        model.budget.set_limit(128);
        assert!(model.cycle_sort(1));
        finish_sort(&mut model);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while model.budget.used() != 8 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        model.budget.set_limit(8);
        assert!(
            !model.can_sort_column(1),
            "returning filtered rows to source order needs a bitmap"
        );
        model.budget.set_limit(8 + bitmap);
        assert!(model.cycle_sort(1));
        finish_sort(&mut model);
        assert_eq!(model.applied_sort(), None);
        assert_eq!(model.len(), 2);
    }

    #[test]
    fn reentering_a_failed_filter_retries_and_rejected_drafts_do_not_poison_results() {
        use super::super::filter::{ColumnFilter, FilterMode, MAX_QUERY_BYTES};
        let mut model = generator_model((1..=100).map(|i| transaction(i, i, "row")).collect());
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        model.budget.set_limit(0);
        set_filter(&mut model, 1, FilterMode::Expression, "> 50");
        model.tick(Instant::now());
        assert!(model.query_error.is_some());
        model.budget.set_limit(1024);
        set_filter(&mut model, 1, FilterMode::Expression, "> 50");
        finish_sort(&mut model);
        assert_eq!(model.len(), 50);
        model.command(
            &mut doc,
            panel,
            TableCommand::SetFilter {
                source_index: 1,
                filter: Some(ColumnFilter {
                    query: "x".repeat(MAX_QUERY_BYTES + 1),
                    ..Default::default()
                }),
            },
            Instant::now(),
        );
        assert!(model.query_error.is_some());
        set_filter(&mut model, 1, FilterMode::Expression, "> 50");
        finish_sort(&mut model);
        assert!(model.query_error.is_none());
        assert_eq!(model.len(), 50);
    }

    #[test]
    fn invalid_newer_and_refused_filters_keep_the_previous_result() {
        use super::super::filter::{ColumnFilter, FilterMode};
        let mut model = generator_model((1..=12_347).map(|i| transaction(i, i, "row")).collect());
        set_filter(&mut model, 1, FilterMode::Expression, "> 100");
        model.tick(Instant::now());
        set_filter(&mut model, 1, FilterMode::Expression, "> 12000");
        finish_sort(&mut model);
        assert_eq!(model.len(), 347);
        assert_eq!(model.row_time(0), Some(12001));
        set_filter(&mut model, 0, FilterMode::Regex, "[");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while model.querying() {
            model.tick(Instant::now());
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(model.query_error.as_ref().unwrap().contains("Label"));
        assert_eq!(model.len(), 347);
        model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::SetFilter {
                source_index: 0,
                filter: None,
            },
            Instant::now(),
        );
        finish_sort(&mut model);
        let retained = model.budget.used();
        model.budget.set_limit(retained);
        set_filter(&mut model, 1, FilterMode::Expression, "> 12200");
        model.tick(Instant::now());
        assert!(model.query_error.is_some());
        assert_eq!(model.len(), 347);
        assert_eq!(model.budget.used(), retained);
        model.budget.set_limit(1024 * 1024);
        model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::Retry,
            Instant::now(),
        );
        finish_sort(&mut model);
        assert_eq!(model.len(), 147);
        set_filter(&mut model, 1, FilterMode::Expression, "< 10000");
        model.tick(Instant::now());
        model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::Cancel,
            Instant::now(),
        );
        finish_sort(&mut model);
        assert_eq!(model.len(), 147);
        assert_eq!(
            model.filters[1],
            Some(ColumnFilter {
                mode: FilterMode::Expression,
                query: "> 12200".into(),
                ..Default::default()
            })
        );
        let budget = model.budget.clone();
        drop(model);
        while budget.used() != 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    #[test]
    fn missing_values_signal_axes_and_filter_row_geometry_are_consistent() {
        use super::super::filter::{ColumnFilter, FilterMode, Missing};
        let mut model = signal_model(MemoryBudget::new(1024 * 1024));
        model
            .build_signal_rows(vec![
                history(&[2, 5, 9], &["1", "0", "1"]),
                history(&[5, 8], &["1", "0"]),
            ])
            .unwrap();
        model.state = TableState::Ready;
        set_filter(&mut model, 0, FilterMode::Expression, "> 2");
        set_filter(&mut model, 1, FilterMode::Expression, "= 1");
        finish_sort(&mut model);
        assert_eq!(model.len(), 1);
        assert_eq!(model.row_time(0), Some(9));
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        model.command(&mut doc, panel, TableCommand::ClearFilters, Instant::now());
        model.command(
            &mut doc,
            panel,
            TableCommand::SetFilter {
                source_index: 2,
                filter: Some(ColumnFilter {
                    missing: Missing::Only,
                    ..Default::default()
                }),
            },
            Instant::now(),
        );
        finish_sort(&mut model);
        assert_eq!(model.len(), 1);
        assert_eq!(model.row_time(0), Some(2));
        model.filters_visible = true;
        for mut theme in [Theme::one_dark(), Theme::volna(false)] {
            for zoom in [1.0, 1.5, 2.0] {
                theme.zoom = zoom;
                model.layout(
                    Rect::from_xywh(0.0, 0.0, 360.0, 500.0),
                    &theme,
                    &mut crate::scene::MonoMeasure,
                );
                assert_eq!(model.layout.header.bottom(), model.layout.filter_row.top());
                assert_eq!(model.layout.filter_row.bottom(), model.layout.body.top());
                assert_eq!(
                    model.layout.filter_row.height(),
                    super::super::layout::FILTER_HEIGHT * zoom
                );
            }
        }
    }

    #[test]
    fn column_formats_override_defaults_without_changing_selection_or_sort() {
        let mut model = generator_model((1..=30).map(|i| transaction(i, i, "row")).collect());
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        model.cycle_sort(7);
        finish_sort(&mut model);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        let now = Instant::now();
        model.select(&mut doc, panel, 20, now);
        let selected = model.active.clone();
        let viewport = model.viewport;
        let sort = model.applied_sort();
        assert_eq!(model.cell_text(0, 7, 64).unwrap(), "0x80");
        assert!(
            model
                .column_formats(7)
                .unwrap()
                .iter()
                .any(|c| c.preview == "128")
        );
        assert!(model.command(
            &mut doc,
            panel,
            TableCommand::ColumnFormat {
                source_index: 7,
                translator: Some("udec".into())
            },
            now
        ));
        assert!(model.command(
            &mut doc,
            panel,
            TableCommand::NumberFormat("bin".into()),
            now
        ));
        assert_eq!(model.cell_text(0, 7, 64).unwrap(), "128");
        assert_eq!(model.cell_text(0, 4, 64).unwrap(), "0b1");
        assert_eq!(model.cell_text(0, 1, 64).unwrap(), "1");
        assert_eq!(model.active, selected);
        assert_eq!(model.viewport, viewport);
        assert_eq!(model.applied_sort(), sort);
        assert!(!model.command(
            &mut doc,
            panel,
            TableCommand::ColumnFormat {
                source_index: 7,
                translator: Some("text".into())
            },
            now
        ));
        assert!(!model.command(
            &mut doc,
            panel,
            TableCommand::NumberFormat("float".into()),
            now
        ));
        model.edit_columns(|c| c.move_transaction(7, Some(1)));
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute("addr".into())));
        assert_eq!(model.clone_view().formats.get(), model.formats.get());
        assert_eq!(model.cell_text(0, 7, 64).unwrap(), "128");
        assert!(model.command(
            &mut doc,
            panel,
            TableCommand::ColumnFormat {
                source_index: 7,
                translator: None
            },
            now
        ));
        assert_eq!(model.cell_text(0, 7, 64).unwrap(), "0b10000000");
        model.layout(
            Rect::from_xywh(0.0, 0.0, 1400.0, 400.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        let slot = model
            .layout
            .columns
            .iter()
            .position(|c| c.source_index == 7)
            .unwrap();
        assert_eq!(model.window.rows[0].cells[slot].text, "0b10000000");
    }

    #[test]
    fn signal_formats_share_translators_for_display_previews_and_clipboard() {
        let mut model = signal_model(MemoryBudget::new(16 * 1024 * 1024));
        let history = |width, bits: &str| {
            Arc::new(VecHistory {
                shape: SignalShape::Vector { width },
                times: vec![7],
                values: vec![WaveValue::Bits(bits.into())],
                initial: WaveValue::Unavailable,
            }) as Arc<dyn SignalHistory>
        };
        model
            .build_signal_rows(vec![
                history(32, "00111111110000000000000000000000"),
                history(8, "11111111"),
            ])
            .unwrap();
        model.state = TableState::Ready;
        model.layout(
            Rect::from_xywh(0.0, 0.0, 800.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        assert_eq!(model.window.rows[0].cells[1].text, "0x3fc00000");
        let choices = model.column_formats(1).unwrap();
        assert!(
            choices
                .iter()
                .any(|c| c.translator.as_deref() == Some("float") && c.preview == "1.5")
        );
        assert!(
            !model
                .column_formats(2)
                .unwrap()
                .iter()
                .any(|c| c.translator.as_deref() == Some("float"))
        );
        assert!(model.column_formats(0).is_none());
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        for (column, translator) in [(1, "float"), (2, "sdec")] {
            assert!(model.command(
                &mut doc,
                panel,
                TableCommand::ColumnFormat {
                    source_index: column,
                    translator: Some(translator.into())
                },
                Instant::now()
            ));
        }
        model.layout(
            Rect::from_xywh(0.0, 0.0, 800.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        assert_eq!(model.window.rows[0].cells[1].text, "1.5");
        assert_eq!(model.window.rows[0].cells[2].text, "-1");
        model.active = Some(RowIdentity::SignalTime(7));
        assert_eq!(model.copy_tsv().unwrap(), "Time\ta\tb\n7\t1.5\t-1");
    }

    #[test]
    fn bitmask_format_paints_aligned_bits_preserves_copy_and_fits_width() {
        let mut t0 = transaction(1, 10, "v_add_f32");
        t0.attributes_mut().push(TransactionAttribute {
            key: "exec_mask".into(),
            value: AttributeValue::U64(0xffff_ffff_ffff_fffe),
        });
        let mut t1 = transaction(2, 20, "s_cbranch_execz");
        t1.attributes_mut().push(TransactionAttribute {
            key: "exec_mask".into(),
            value: AttributeValue::U64(0x0003_fff0),
        });
        let mut model = generator_model(vec![t0, t1]);
        model.edit_columns(|c| {
            c.toggle_transaction(TransactionColumn::Attribute("exec_mask".into()))
        });
        let col = (0..model.columns.len())
            .find(|&i| model.column_title(i) == "exec_mask")
            .unwrap();
        let choices = model.column_formats(col).unwrap();
        assert!(
            choices
                .iter()
                .any(|c| c.translator.as_deref() == Some("bitmask") && c.preview == "63/64")
        );

        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        let now = Instant::now();
        assert!(model.command(
            &mut doc,
            panel,
            TableCommand::ColumnFormat {
                source_index: col,
                translator: Some("bitmask".into()),
            },
            now,
        ));
        assert_eq!(model.column_translator(col).unwrap().badge(), "mask");

        let theme = Theme::one_dark();
        let mut measure = crate::scene::MonoMeasure;
        model.layout(
            Rect::from_xywh(0.0, 0.0, 1400.0, 400.0),
            &theme,
            &mut measure,
        );
        let fitted = model.column_fit_width(col, &theme, &mut measure).unwrap();
        let mask_min = crate::table::paint::bitmask_width(64, 64, theme.zoom) + 16.0;
        assert!(fitted >= mask_min, "fitted width {fitted} < {mask_min}");
        assert!(model.resize_column(col, fitted));
        model.layout(
            Rect::from_xywh(0.0, 0.0, 1400.0, 400.0),
            &theme,
            &mut measure,
        );

        let slot = model
            .layout
            .columns
            .iter()
            .position(|c| c.source_index == col)
            .unwrap();
        let col_rect = model.layout.columns[slot].rect;

        let mut scene = crate::scene::Scene::default();
        let mut text_cache = crate::scene::TextCache::default();
        crate::table::paint::paint(&model, &theme, &mut text_cache, &mut measure, &mut scene);

        let row0_y = model.layout.body.top();
        let row1_y = row0_y + model.layout.row_height;
        let row_quads = |row_y: f32| -> Vec<(f32, crate::color::Color)> {
            scene
                .prims
                .iter()
                .filter_map(|p| match *p {
                    crate::scene::Prim::Quad { rect, fill, .. }
                        if rect.left() >= col_rect.left()
                            && rect.right() <= col_rect.right()
                            && rect.top() >= row_y
                            && rect.bottom() <= row_y + model.layout.row_height
                            && rect.width() < 10.0 =>
                    {
                        Some((rect.left(), fill))
                    }
                    _ => None,
                })
                .collect()
        };
        let r0 = row_quads(row0_y);
        let r1 = row_quads(row1_y);
        assert_eq!(r0.len(), 64);
        assert_eq!(r1.len(), 64);
        for (a, b) in r0.iter().zip(r1.iter()) {
            assert_eq!(a.0, b.0, "bit columns must align vertically across rows");
        }
        // Row 0 (0xfffffffffffffffe): MSB=1, LSB=0.
        assert_eq!(r0[0].1, theme.wave_signal);
        assert_ne!(r0[63].1, theme.wave_signal);
        // Row 1 (0x3fff0): MSB=0, bit 4 (index 59 from MSB)=1, LSB (index 63)=0.
        assert_ne!(r1[0].1, theme.wave_signal);
        assert_eq!(r1[59].1, theme.wave_signal);
        assert_ne!(r1[63].1, theme.wave_signal);

        // Copying still exports lossless hex values.
        model.command(&mut doc, panel, TableCommand::SelectAll, now);
        let tsv = model.copy_tsv().unwrap();
        assert!(tsv.contains("0xfffffffffffffffe"));
        assert!(tsv.contains("0x3fff0"));
    }

    #[test]
    fn bitmask_format_distinguishes_four_state_logic_in_signal_tables() {
        let mut model = signal_model(MemoryBudget::new(16 * 1024 * 1024));
        let history = Arc::new(VecHistory {
            shape: SignalShape::Vector { width: 8 },
            times: vec![10],
            values: vec![WaveValue::Bits("10xz-h01".into())],
            initial: WaveValue::Unavailable,
        }) as Arc<dyn SignalHistory>;
        let other = Arc::new(VecHistory {
            shape: SignalShape::Vector { width: 8 },
            times: vec![10],
            values: vec![WaveValue::Bits("00000000".into())],
            initial: WaveValue::Unavailable,
        }) as Arc<dyn SignalHistory>;
        model.build_signal_rows(vec![history, other]).unwrap();
        model.state = TableState::Ready;
        let theme = Theme::one_dark();
        let mut measure = crate::scene::MonoMeasure;
        model.layout(
            Rect::from_xywh(0.0, 0.0, 800.0, 240.0),
            &theme,
            &mut measure,
        );

        let choices = model.column_formats(1).unwrap();
        assert!(
            choices
                .iter()
                .any(|c| c.translator.as_deref() == Some("bitmask") && c.preview == "2/8 · x/z")
        );

        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        assert!(model.command(
            &mut doc,
            panel,
            TableCommand::ColumnFormat {
                source_index: 1,
                translator: Some("bitmask".into()),
            },
            Instant::now(),
        ));
        model.layout(
            Rect::from_xywh(0.0, 0.0, 800.0, 240.0),
            &theme,
            &mut measure,
        );

        let col_rect = model.layout.columns[1].rect;
        let row_y = model.layout.body.top();
        let mut scene = crate::scene::Scene::default();
        let mut text_cache = crate::scene::TextCache::default();
        crate::table::paint::paint(&model, &theme, &mut text_cache, &mut measure, &mut scene);

        let colors: Vec<_> = scene
            .prims
            .iter()
            .filter_map(|p| match *p {
                crate::scene::Prim::Quad { rect, fill, .. }
                    if rect.left() >= col_rect.left()
                        && rect.right() <= col_rect.right()
                        && rect.top() >= row_y
                        && rect.bottom() <= row_y + model.layout.row_height
                        && rect.width() < 10.0 =>
                {
                    Some(fill)
                }
                _ => None,
            })
            .collect();
        assert_eq!(colors.len(), 8);
        assert_eq!(colors[0], theme.wave_signal);
        assert_eq!(colors[1], theme.editor.text.with_alpha(0.14));
        assert_eq!(colors[2], theme.wave_undef);
        assert_eq!(colors[3], theme.wave_highimp);
        assert_eq!(colors[4], theme.wave_dontcare);
        assert_eq!(colors[5], theme.wave_weak);
        assert_eq!(colors[6], theme.editor.text.with_alpha(0.14));
        assert_eq!(colors[7], theme.wave_signal);
    }

    #[test]
    fn copying_an_instruction_preserves_visible_columns_order_and_full_values() {
        let label = format!("addi {}", "operand".repeat(100));
        let mut instruction = transaction(1, 10, &label);
        instruction.attributes_mut()[1].key = "pc".into();
        let mut model = generator_model(vec![instruction]);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        for command in [
            TableCommand::ShowTransactionColumn(TransactionColumn::Attribute("pc".into())),
            TableCommand::ToggleTransactionColumn(TransactionColumn::Duration),
            TableCommand::ToggleTransactionColumn(TransactionColumn::Status),
            TableCommand::ToggleTransactionColumn(TransactionColumn::Id),
            TableCommand::MoveColumn {
                source_index: 7,
                before: Some(0),
            },
            TableCommand::ColumnFormat {
                source_index: 7,
                translator: Some("udec".into()),
            },
            TableCommand::Select(0),
        ] {
            model.command(&mut doc, panel, command, Instant::now());
        }
        model.layout(
            Rect::from_xywh(0.0, 0.0, 180.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        assert_eq!(
            model.copy_tsv().unwrap(),
            format!("pc\tLabel\tBegin\n128\t{label}\t10")
        );
    }

    #[test]
    fn copying_signals_omits_hidden_time_and_data_columns() {
        let mut model = signal_model(MemoryBudget::new(16 * 1024 * 1024));
        model
            .build_signal_rows(vec![history(&[7], &["1"]), history(&[7], &["0"])])
            .unwrap();
        model.state = TableState::Ready;
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        for command in [
            TableCommand::ToggleSignalColumn(0),
            TableCommand::ToggleSignalColumn(1),
            TableCommand::Select(0),
        ] {
            model.command(&mut doc, panel, command, Instant::now());
        }
        assert_eq!(model.copy_tsv().unwrap(), "b\n0");
    }

    #[test]
    fn copying_an_instruction_rejects_values_above_the_clipboard_limit() {
        let mut model = generator_model(vec![transaction(1, 10, &"x".repeat(COPY_BYTES + 1))]);
        model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::Select(0),
            Instant::now(),
        );
        assert!(model.copy_tsv().unwrap_err().to_string().contains("64 KiB"));
    }

    #[test]
    fn copying_an_oversized_numeric_attribute_rejects_shortened_translations() {
        let mut record = transaction(1, 10, "wide");
        record.attributes_mut()[1].value = AttributeValue::Logic {
            width: 300_000,
            states: 2,
            data: vec![0xff; 37_500],
        };
        let mut model = generator_model(vec![record]);
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attributes));
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        model.command(
            &mut doc,
            panel,
            TableCommand::NumberFormat("udec".into()),
            Instant::now(),
        );
        model.command(&mut doc, panel, TableCommand::Select(0), Instant::now());
        assert!(model.copy_tsv().unwrap_err().to_string().contains("64 KiB"));
        model.command(
            &mut doc,
            panel,
            TableCommand::ToggleTransactionColumn(TransactionColumn::Attributes),
            Instant::now(),
        );
        model.command(
            &mut doc,
            panel,
            TableCommand::ShowTransactionColumn(TransactionColumn::Attribute("addr".into())),
            Instant::now(),
        );
        assert!(model.copy_tsv().unwrap_err().to_string().contains("64 KiB"));
    }

    #[test]
    fn copy_keeps_rows_columns_and_formats_after_the_table_closes() {
        let mut model = generator_model(vec![
            transaction(1, 10, "load\t\"a\"\nnext"),
            transaction(2, 20, "store"),
        ]);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        for column in [
            TransactionColumn::Begin,
            TransactionColumn::Duration,
            TransactionColumn::Status,
        ] {
            model.command(
                &mut doc,
                panel,
                TableCommand::ToggleTransactionColumn(column),
                Instant::now(),
            );
        }
        model.command(
            &mut doc,
            panel,
            TableCommand::ShowTransactionColumn(TransactionColumn::Id),
            Instant::now(),
        );
        model.command(&mut doc, panel, TableCommand::SelectAll, Instant::now());
        let copy = model.copy_task();
        for command in [
            TableCommand::Select(1),
            TableCommand::NumberFormat("udec".into()),
            TableCommand::ToggleTransactionColumn(TransactionColumn::Label),
        ] {
            model.command(&mut doc, panel, command, Instant::now());
        }
        assert_eq!(model.copy_tsv().unwrap(), "ID\n2");
        drop(model);
        assert_eq!(
            copy().unwrap(),
            "Label\tID\n\"load\t\"\"a\"\"\nnext\"\t0x1\nstore\t0x2"
        );
    }

    #[test]
    fn selecting_a_ten_million_row_signal_remains_copyable_after_narrowing() {
        struct Clock;
        impl SignalHistory for Clock {
            fn shape(&self) -> SignalShape {
                SignalShape::Bit
            }
            fn len(&self) -> usize {
                10_000_000
            }
            fn time(&self, index: usize) -> u64 {
                index as u64
            }
            fn value(&self, _: Option<usize>) -> WaveValue {
                WaveValue::Bits("1".into())
            }
            fn bit(&self, _: Option<usize>) -> volna_trace::data::Bit {
                volna_trace::data::Bit::One
            }
        }
        let mut model = TableModel::new(
            TableSource::Signals(vec![signal_source("clock", 1)]),
            Link::default(),
            MemoryBudget::new(16 * 1024 * 1024),
            Translators::builtin(),
        );
        model.build_signal_rows(vec![Arc::new(Clock)]).unwrap();
        model.state = TableState::Ready;
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        model.command(&mut doc, panel, TableCommand::SelectAll, Instant::now());
        assert_eq!(model.selection_count(), 10_000_000);
        assert!(model.copy_tsv().unwrap_err().to_string().contains("64 KiB"));
        model.command(
            &mut doc,
            panel,
            TableCommand::Select(9_999_998),
            Instant::now(),
        );
        model.command(
            &mut doc,
            panel,
            TableCommand::ExtendTo(9_999_999),
            Instant::now(),
        );
        assert_eq!(
            model.copy_tsv().unwrap(),
            "Time\tclock\n9999998\t1\n9999999\t1"
        );
    }

    fn finish_sort(model: &mut TableModel) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while model.querying() {
            model.tick(Instant::now());
            assert!(std::time::Instant::now() < deadline, "sort did not finish");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(model.query_error.is_none(), "{:?}", model.query_error);
        model.layout(
            Rect::from_xywh(0.0, 0.0, 1400.0, 400.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
    }

    #[test]
    fn attribute_columns_keep_exact_values_missing_cells_and_identity_after_reorder() {
        let mut records = (1..=4)
            .map(|i| transaction(i, i, "row"))
            .collect::<Vec<_>>();
        records[0].attributes_mut()[1].value = AttributeValue::U64(u64::MAX);
        records[1].attributes_mut()[1].value = AttributeValue::U64(u64::MAX - 1);
        records[2].attributes_mut().pop();
        records[3].attributes_mut()[1].value = AttributeValue::Null;
        let mut model = generator_model(records);
        let attribute = TransactionColumn::Attribute("addr".into());
        assert!(model.edit_columns(|c| c.toggle_transaction(attribute.clone())));
        let slot = 7;
        model.layout(
            Rect::from_xywh(0.0, 0.0, 1400.0, 400.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        let cell = model
            .layout
            .columns
            .iter()
            .position(|c| c.source_index == slot)
            .unwrap();
        assert_eq!(model.window.rows[0].cells[cell].text, "0xffffffffffffffff");
        assert!(model.window.rows[2].cells[cell].missing);
        assert_eq!(model.window.rows[2].cells[cell].text, "—");
        assert!(!model.window.rows[3].cells[cell].missing);
        assert_eq!(model.window.rows[3].cells[cell].text, "null");
        model.resize_column(slot, 240.0);
        model.edit_columns(|c| c.move_transaction(slot, Some(4)));
        model.edit_columns(|c| c.toggle_transaction(attribute.clone()));
        model.edit_columns(|c| c.toggle_transaction(attribute.clone()));
        assert_eq!(model.widths[slot], Some(240.0));
        let ColumnSet::Transactions(columns) = model.columns.get() else {
            panic!()
        };
        assert_eq!(columns.iter().nth(1).unwrap().0, slot);
        assert_eq!(
            columns.iter().filter(|(_, c, _)| *c == &attribute).count(),
            1
        );
        for expected in [[2, 1, 4, 3], [1, 2, 4, 3]] {
            model.cycle_sort(slot);
            finish_sort(&mut model);
            assert_eq!(
                (0..4)
                    .map(|i| match model.identity_and_time(i).unwrap().0 {
                        RowIdentity::Transaction(id) => id.0,
                        RowIdentity::SignalTime(_) => panic!(),
                    })
                    .collect::<Vec<_>>(),
                expected
            );
        }
        let before = model.columns.get().clone();
        model.edit_columns(|c| {
            c.reset();
            true
        });
        assert_eq!(model.sort_requested, None);
        model.columns.take_before();
        model.swap_columns(before);
        assert_eq!(model.column_title(slot), "addr");
        model.edit_columns(|c| {
            c.toggle_transaction(TransactionColumn::Attribute("vtr.label".into()))
        });
        assert_eq!(model.columns.len(), 8);
        assert!(!model.columns.transaction_visible(TransactionColumn::Label));
        model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::ShowTransactionColumn(TransactionColumn::Attribute("vtr.label".into())),
            Instant::now(),
        );
        assert!(model.columns.transaction_visible(TransactionColumn::Label));
        assert_eq!(model.columns.len(), 8);
        assert_eq!(model.reveal_column, Some(0));
    }

    #[test]
    fn sort_cycles_exact_keys_stable_ties_and_preserves_selected_record() {
        let big = 1u64 << 54;
        let mut model = generator_model(vec![
            transaction(30, big + 2, "z"),
            transaction(10, big + 1, "a"),
            transaction(20, big + 1, "a"),
        ]);
        model.active = Some(RowIdentity::Transaction(TransactionRef(30)));
        model.cycle_sort(1);
        finish_sort(&mut model);
        assert_eq!(
            (0..3)
                .map(|r| model.identity_and_time(r).unwrap().0)
                .collect::<Vec<_>>(),
            vec![
                RowIdentity::Transaction(TransactionRef(10)),
                RowIdentity::Transaction(TransactionRef(20)),
                RowIdentity::Transaction(TransactionRef(30))
            ]
        );
        assert_eq!(model.active_ordinal(), Some(2));
        assert!(
            model
                .copy_tsv()
                .unwrap()
                .contains(&format!("z\t0x1e\t{}\t8\tok", big + 2))
        );
        assert_eq!(model.window.rows[0].time, big + 1);
        model.cycle_sort(1);
        finish_sort(&mut model);
        assert_eq!(model.active_ordinal(), Some(0));
        assert_eq!(
            model.identity_and_time(1).unwrap().0,
            RowIdentity::Transaction(TransactionRef(10))
        );
        assert_eq!(
            model.identity_and_time(2).unwrap().0,
            RowIdentity::Transaction(TransactionRef(20))
        );
        let mut doc = Document::new();
        model.command(
            &mut doc,
            crate::panels::PanelId(1),
            TableCommand::Navigate {
                direction: crate::table::RowNavigation::Last,
                extend: false,
            },
            Instant::now(),
        );
        assert_eq!(
            model.active,
            Some(RowIdentity::Transaction(TransactionRef(20)))
        );
        model.cycle_sort(1);
        finish_sort(&mut model);
        assert_eq!(model.applied_sort(), None);
        assert_eq!(model.active_ordinal(), Some(1));
        assert_eq!(model.row_time(0), Some(big + 1));
    }

    #[test]
    fn open_transaction_times_agree_across_display_copy_sort_and_filter() {
        use super::super::filter::{ColumnFilter, FilterMode, Missing};
        let mut open = transaction(1, 10, "open");
        open.status = Status::Open;
        open.end = u64::MAX;
        let mut model = generator_model(vec![open, transaction(2, 20, "done")]);
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::End));
        model.layout(
            Rect::from_xywh(0.0, 0.0, 1600.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        for column in [2, 3] {
            let cell = model
                .layout
                .columns
                .iter()
                .position(|c| c.source_index == column)
                .unwrap();
            assert_eq!(model.window.rows[0].cells[cell].text, "—");
            assert!(model.window.rows[0].cells[cell].missing);
            assert!(!model.window.rows[1].cells[cell].missing);
            assert_eq!(
                model.cell_text(1, column, 64).unwrap(),
                if column == 2 { "8" } else { "28" }
            );
        }
        model.active = Some(RowIdentity::Transaction(TransactionRef(1)));
        assert_eq!(
            model
                .copy_tsv()
                .unwrap()
                .lines()
                .nth(1)
                .unwrap()
                .split('\t')
                .collect::<Vec<_>>(),
            ["open", "0x1", "10", "—", "—", "open"]
        );
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        for column in [2, 3] {
            for _ in 0..2 {
                assert!(model.cycle_sort(column));
                finish_sort(&mut model);
                assert_eq!(model.row_time(1), Some(10));
            }
            set_filter(&mut model, column, FilterMode::Expression, "> 0");
            finish_sort(&mut model);
            assert_eq!(model.len(), 1);
            assert_eq!(model.row_time(0), Some(20));
            model.command(
                &mut doc,
                panel,
                TableCommand::SetFilter {
                    source_index: column,
                    filter: Some(ColumnFilter {
                        missing: Missing::Only,
                        ..Default::default()
                    }),
                },
                Instant::now(),
            );
            finish_sort(&mut model);
            assert_eq!(model.len(), 1);
            assert_eq!(model.row_time(0), Some(10));
            model.command(&mut doc, panel, TableCommand::ClearFilters, Instant::now());
            finish_sort(&mut model);
        }
    }

    #[test]
    fn missing_values_stay_last_and_signal_rows_use_sorted_time_axis() {
        let mut open = transaction(1, 1, "open");
        open.status = vtr::Status::Open;
        let mut model = generator_model(vec![open, transaction(2, 2, "done")]);
        for _ in 0..2 {
            model.cycle_sort(2);
            finish_sort(&mut model);
            assert_eq!(
                model.identity_and_time(1).unwrap().0,
                RowIdentity::Transaction(TransactionRef(1))
            );
        }
        let mut model = signal_model(MemoryBudget::new(16 * 1024 * 1024));
        model
            .build_signal_rows(vec![
                history(&[2, 4, 6], &["1", "0", "1"]),
                history(&[1, 5], &["0", "1"]),
            ])
            .unwrap();
        model.state = TableState::Ready;
        model.active = Some(RowIdentity::SignalTime(4));
        model.cycle_sort(1);
        finish_sort(&mut model);
        assert_eq!(
            (0..5)
                .map(|r| model.row_time(r).unwrap())
                .collect::<Vec<_>>(),
            vec![4, 5, 2, 6, 1]
        );
        assert_eq!(model.active_ordinal(), Some(0));
        assert_eq!(model.window.rows[0].cells[1].text, "0");
        assert!(model.window.rows[4].cells[1].missing);
        model.cycle_sort(1);
        finish_sort(&mut model);
        assert_eq!(
            (0..5)
                .map(|r| model.row_time(r).unwrap())
                .collect::<Vec<_>>(),
            vec![2, 6, 4, 5, 1]
        );
        assert_eq!(model.active_ordinal(), Some(2));
    }

    #[test]
    fn sort_admission_accounts_for_retained_index_and_rechecks_before_allocation() {
        let mut model = generator_model((0..100).map(|i| transaction(i, i, "row")).collect());
        model.budget.set_limit(400);
        assert!(model.cycle_sort(1));
        let blocker = model.budget.reserve(400).unwrap();
        model.tick(Instant::now());
        assert!(
            model.query_error.is_some(),
            "admission must recheck after the click"
        );
        assert_eq!(model.applied_sort(), None);
        assert!(!model.can_sort_column(1));
        assert_eq!(model.budget.used(), 400);
        drop(blocker);
        model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::Retry,
            Instant::now(),
        );
        finish_sort(&mut model);
        assert_eq!(
            model.budget.used(),
            400,
            "completed indices retain their reservation"
        );
        assert!(!model.can_sort_column(1));
        assert!(!model.cycle_sort(1));
        assert!(!model.can_sort_column(4));
        model.budget.set_limit(800);
        assert!(model.cycle_sort(1));
        finish_sort(&mut model);
        model.budget.set_limit(400);
        assert!(model.can_sort_column(1), "clearing requires no new index");
        assert!(model.cycle_sort(1));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while model.budget.used() != 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(model.can_sort_column(4));
        model.budget.set_object_limit(399);
        assert!(!model.can_sort_column(4));
    }

    #[test]
    fn every_transaction_column_sorts_its_complete_typed_values() {
        let mut records = vec![
            transaction(1, 10, "z"),
            transaction(2, 20, "a"),
            transaction(3, 30, "m"),
        ];
        for (record, (duration, status, address)) in records.iter_mut().zip([
            (5, vtr::Status::Open, 300),
            (100, vtr::Status::Ok, 20),
            (10, vtr::Status::Aborted, 100),
        ]) {
            record.end = record.begin + duration;
            record.status = status;
            record.attributes_mut()[1].value = AttributeValue::U64(address);
        }
        let mut model = generator_model(records);
        for (column, expected) in [
            [2, 3, 1],
            [1, 2, 3],
            [3, 2, 1],
            [3, 2, 1],
            [1, 2, 3],
            [3, 2, 1],
            [2, 3, 1],
        ]
        .into_iter()
        .enumerate()
        {
            model.cycle_sort(column);
            finish_sort(&mut model);
            let actual: Vec<_> = (0..3)
                .map(|rank| match model.identity_and_time(rank).unwrap().0 {
                    RowIdentity::Transaction(id) => id.0,
                    RowIdentity::SignalTime(_) => unreachable!(),
                })
                .collect();
            assert_eq!(actual, expected, "column {column}");
        }
    }

    #[test]
    fn newest_sort_wins_and_failed_admission_preserves_previous_order() {
        let mut model =
            generator_model((0..2000).map(|i| transaction(i, 2000 - i, "row")).collect());
        model.cycle_sort(1);
        model.tick(Instant::now());
        model.cycle_sort(4);
        model.cycle_sort(4);
        finish_sort(&mut model);
        assert_eq!(
            model.applied_sort(),
            Some(super::super::sort::Sort {
                column: 4,
                descending: true
            })
        );
        assert_eq!(
            model.identity_and_time(0).unwrap().0,
            RowIdentity::Transaction(TransactionRef(1999))
        );
        model.budget.set_limit(1);
        assert!(!model.can_sort_column(1));
        assert!(!model.cycle_sort(1));
        assert!(!model.querying());
        assert!(model.query_error.is_none());
        assert_eq!(
            model.identity_and_time(0).unwrap().0,
            RowIdentity::Transaction(TransactionRef(1999))
        );
        assert!(
            model.can_sort_column(4),
            "restoring source order needs no allocation"
        );
        model.budget.set_limit(16 * 1024 * 1024);
        assert!(model.can_sort_column(1));
        assert!(model.cycle_sort(1));
        finish_sort(&mut model);
        assert_eq!(model.applied_sort().unwrap().column, 1);
        model.cycle_sort(4);
        model.tick(Instant::now());
        model.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::Cancel,
            Instant::now(),
        );
        finish_sort(&mut model);
        assert_eq!(model.applied_sort().unwrap().column, 1);
    }

    #[test]
    fn body_column_edges_resize_after_scrolling_and_stay_inside_the_table() {
        let mut model = generator_model((1..=100).map(|id| transaction(id, id, "row")).collect());
        let theme = Theme::one_dark().zoomed(1.5);
        let bounds = Rect::from_xywh(20.0, 30.0, 800.0, 400.0);
        model.horizontal = 80.0;
        model.viewport.top = 20;
        model.layout(bounds, &theme, &mut crate::scene::MonoMeasure);
        let column = model.layout.columns[0];
        let start = point(column.rect.right() - 1.0, model.layout.body.bottom() - 1.0);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        let now = Instant::now();
        assert!(model.pointer(
            &mut doc,
            panel,
            PointerEvent::Down {
                position: start,
                button: MouseButton::Left,
                modifiers: Default::default(),
            },
            now,
        ));
        assert_eq!(model.resizing_column(), Some(column.source_index));
        model.pointer(
            &mut doc,
            panel,
            PointerEvent::Move {
                position: point(start.x + 90.0, start.y + 100.0),
            },
            now,
        );
        model.pointer(&mut doc, panel, PointerEvent::Up, now);
        assert_eq!(
            model.widths[column.source_index],
            Some(column.rect.width() / theme.zoom + 60.0),
        );
        assert_eq!(model.active, None);
        assert_eq!(model.viewport.top, 20);
        assert_eq!(model.horizontal, 80.0);
        assert!(!model.dragging());
        assert!(
            model
                .column_edge_at(point(start.x, model.layout.body.bottom()))
                .is_none()
        );
        assert!(
            model
                .column_edge_at(point(start.x, model.layout.header.top() - 1.0))
                .is_none()
        );

        model.horizontal = model.widths[column.source_index].unwrap() * theme.zoom;
        model.layout(bounds, &theme, &mut crate::scene::MonoMeasure);
        let body = model.layout.body;
        let clipped_edge = point(body.left() - 2.0, body.top() + 5.0);
        assert!(model.layout.columns[0].resize.contains(clipped_edge));
        assert!(model.column_edge_at(clipped_edge).is_none());
        assert!(
            model
                .column_edge_at(point(body.right(), clipped_edge.y))
                .is_none()
        );
    }

    #[test]
    fn header_controls_remain_separate_at_minimum_width_after_scrolling_and_zooming() {
        use crate::scene::{MonoMeasure, Prim, Scene, TextCache};

        let key = "gpu.ενεργές_μονάδες".repeat(8);
        let mut record = transaction(1, 0, "row");
        record.attributes_mut()[1].key = key.clone().into();
        let mut model = generator_model(vec![record]);
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attribute(key.clone())));
        model.edit_columns(|c| c.move_transaction(7, Some(0)));
        model.resize_column(7, 1.0);
        for zoom in [0.75, 1.0, 1.5, 2.0] {
            for horizontal in [0.0, 20.0] {
                let theme = Theme::volna(true).zoomed(zoom);
                model.horizontal = horizontal;
                model.layout(
                    Rect::from_xywh(0.0, 0.0, 360.0, 400.0),
                    &theme,
                    &mut crate::scene::MonoMeasure,
                );
                let column = model.layout.columns[0];
                let header = column.header;
                let format = header.format.unwrap();
                assert!(header.title.right() < header.sort_icon.left());
                assert!(format.right() <= header.sort_target.left());
                assert!(header.sort_icon.right() < column.resize.left());
                assert_eq!(
                    format.top() + format.height() * 0.5,
                    column.rect.top() + column.rect.height() * 0.5,
                );
                let mut scene = Scene::default();
                super::super::paint::paint(
                    &model,
                    &theme,
                    &mut TextCache::default(),
                    &mut MonoMeasure,
                    &mut scene,
                );
                let title = scene
                    .prims
                    .iter()
                    .find_map(|prim| match prim {
                        Prim::Text { origin, text, .. } if *origin == header.title.origin => {
                            Some(text)
                        }
                        _ => None,
                    })
                    .unwrap();
                assert!(title.ends_with('…'));
                assert!(
                    MonoMeasure.text_width(title, FontRole::Mono, theme.mono_size)
                        <= header.title.width()
                );
                let center = point(
                    format.left() + format.width() * 0.5,
                    format.top() + format.height() * 0.5,
                );
                assert!(!model.pointer(
                    &mut Document::new(),
                    crate::panels::PanelId(1),
                    PointerEvent::Down {
                        position: center,
                        button: MouseButton::Left,
                        modifiers: Default::default()
                    },
                    Instant::now(),
                ));
                assert!(model.sort_requested.is_none());
                assert!(!model.dragging());
            }
        }
    }

    #[test]
    fn fitting_a_filtered_duration_keeps_the_clock_unit_readable() {
        use crate::clock::ClockTimeline;
        use crate::scene::{MonoMeasure, Prim, Scene, TextCache};
        let mut table = generator_model(vec![transaction(1, 10, "transfer")]);
        let clock = ClockTimeline::new(vec![(0, 100, 2)], false).unwrap();
        table.linked_clock = Some(("clk".into(), Arc::new(clock)));
        set_filter(
            &mut table,
            2,
            super::super::filter::FilterMode::Expression,
            "4",
        );
        finish_sort(&mut table);
        for zoom in [0.75, 1.0, 1.5, 2.0] {
            let theme = Theme::volna(true).zoomed(zoom);
            let width = table.column_fit_width(2, &theme, &mut MonoMeasure).unwrap();
            table.resize_column(2, width);
            table.layout(
                Rect::from_xywh(0.0, 0.0, 1800.0, 400.0),
                &theme,
                &mut MonoMeasure,
            );
            let header = table
                .layout
                .columns
                .iter()
                .find(|c| c.source_index == 2)
                .unwrap()
                .header;
            let mut scene = Scene::default();
            super::super::paint::paint(
                &table,
                &theme,
                &mut TextCache::default(),
                &mut MonoMeasure,
                &mut scene,
            );
            assert!(scene.prims.iter().any(|prim| {
                matches!(prim, Prim::Text { origin, text, .. }
                    if *origin == header.title.origin && text == "Duration (clk)")
            }));
            let filter = header.filter.unwrap();
            assert!(header.title.right() <= filter.left());
            assert!(header.format.unwrap().right() <= filter.left());
            assert!(filter.right() <= header.sort_target.left());
        }
    }

    #[test]
    fn header_arrows_follow_applied_sort_without_moving_the_format_control() {
        use crate::icons::IconName;
        use crate::scene::{MonoMeasure, Prim, Scene, TextCache};

        let mut model = generator_model(vec![transaction(2, 0, "row"), transaction(1, 1, "row")]);
        let theme = Theme::volna(true);
        model.layout(
            Rect::from_xywh(0.0, 0.0, 1400.0, 400.0),
            &theme,
            &mut crate::scene::MonoMeasure,
        );
        let header = model
            .layout
            .columns
            .iter()
            .find(|c| c.source_index == 4)
            .unwrap()
            .header;
        let arrow = |model: &TableModel| {
            let mut scene = Scene::default();
            super::super::paint::paint(
                model,
                &theme,
                &mut TextCache::default(),
                &mut MonoMeasure,
                &mut scene,
            );
            scene
                .prims
                .into_iter()
                .find_map(|prim| match prim {
                    Prim::Icon { name, rect, .. } if rect == header.sort_icon => Some(name),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(arrow(&model), IconName::ArrowUpDown);
        for (expected, first_id) in [
            (IconName::ArrowUp, 1),
            (IconName::ArrowDown, 2),
            (IconName::ArrowUpDown, 2),
        ] {
            let previous = arrow(&model);
            assert!(model.cycle_sort(4));
            if model.querying() {
                assert_eq!(arrow(&model), previous);
            }
            finish_sort(&mut model);
            assert_eq!(arrow(&model), expected);
            assert_eq!(
                model.window.rows[0].identity,
                RowIdentity::Transaction(TransactionRef(first_id))
            );
            let current = model
                .layout
                .columns
                .iter()
                .find(|c| c.source_index == 4)
                .unwrap()
                .header;
            assert_eq!(current.format, header.format);
            assert_eq!(current.sort_icon, header.sort_icon);
        }
    }

    #[test]
    fn wide_tables_keep_identifiers_near_typical_labels_and_respect_manual_widths() {
        use crate::scene::MonoMeasure;
        let typical = "a".repeat(46);
        let mut records: Vec<_> = (1..=128).map(|i| transaction(i, i, &typical)).collect();
        records[0] = transaction(1, 1, &"x".repeat(2048));
        let mut model = generator_model(records);
        for zoom in [1.0, 1.5] {
            let theme = Theme::volna(true).zoomed(zoom);
            let text = MonoMeasure.text_width(&typical, FontRole::Mono, theme.mono_size);
            let bounds = Rect::from_xywh(0.0, 0.0, 2576.0, 600.0);
            model.layout(bounds, &theme, &mut MonoMeasure);
            let label = model.layout.columns[0].rect;
            let id = model.layout.columns[1].rect;
            assert!(label.width() >= text + 2.0 * CELL_PADDING * zoom);
            assert!(id.left() - label.left() < text + 48.0 * zoom);
            model.viewport.top = 70;
            model.layout(bounds, &theme, &mut MonoMeasure);
            assert_eq!(model.layout.columns[1].rect.left(), id.left());
            model.layout(
                Rect::from_xywh(0., 0., 850.0 * zoom, 600.),
                &theme,
                &mut MonoMeasure,
            );
            assert!(model.layout.content_width <= model.layout.body.width() + 0.01);
        }
        model.resize_column(0, 320.0);
        model.layout(
            Rect::from_xywh(0., 0., 2600., 400.),
            &Theme::volna(false),
            &mut MonoMeasure,
        );
        assert_eq!(model.layout.columns[0].rect.width(), 320.0);
    }

    #[test]
    fn trailing_column_fills_space_until_dragged_and_reset_restores_auto_width() {
        let mut model = generator_model(vec![transaction(1, 0, "row")]);
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attributes));
        let theme = Theme::one_dark().zoomed(1.5);
        let bounds = Rect::from_xywh(20.0, 30.0, 1850.0, 240.0);
        model.layout(bounds, &theme, &mut crate::scene::MonoMeasure);
        let attributes = *model.layout.columns.last().unwrap();
        assert!((attributes.rect.right() - model.layout.header.right()).abs() < 0.01);
        let start =
            crate::geometry::point(attributes.rect.right() - 2.0, attributes.rect.top() + 5.0);
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        let now = Instant::now();
        assert!(model.pointer(
            &mut doc,
            panel,
            PointerEvent::Down {
                position: start,
                button: MouseButton::Left,
                modifiers: Default::default(),
            },
            now
        ));
        assert_eq!(model.resizing_column(), Some(attributes.source_index));
        model.pointer(
            &mut doc,
            panel,
            PointerEvent::Move {
                position: crate::geometry::point(start.x + 120.0, start.y + 300.0),
            },
            now,
        );
        model.pointer(&mut doc, panel, PointerEvent::Up, now);
        let width = attributes.rect.width() / theme.zoom + 80.0;
        assert!((model.widths[attributes.source_index].unwrap() - width).abs() < 0.01);
        assert_eq!(model.active, None);
        assert!(!model.dragging());
        model.layout(bounds, &theme, &mut crate::scene::MonoMeasure);
        assert!(model.layout.content_width > model.layout.header.width());
        assert_eq!(model.clone_view().widths.get(), model.widths.get());

        for _ in 0..2 {
            model.command(
                &mut doc,
                panel,
                TableCommand::ToggleTransactionColumn(TransactionColumn::Attributes),
                now,
            );
        }
        model.layout(
            Rect::from_xywh(0.0, 0.0, 2000.0, 240.0),
            &Theme::one_dark(),
            &mut crate::scene::MonoMeasure,
        );
        assert!((model.layout.columns.last().unwrap().rect.width() - width).abs() < 0.01);
        model.command(&mut doc, panel, TableCommand::ResetColumns, now);
        model.command(
            &mut doc,
            panel,
            TableCommand::ShowTransactionColumn(TransactionColumn::Attributes),
            now,
        );
        model.layout(bounds, &theme, &mut crate::scene::MonoMeasure);
        assert!(model.widths.iter().all(Option::is_none));
        assert!(
            (model.layout.columns.last().unwrap().rect.right() - model.layout.header.right()).abs()
                < 0.01
        );
    }

    #[test]
    fn widening_attributes_rebuilds_preview_and_keeps_unicode_and_rows_bounded() {
        let mut record = transaction(1, 0, "hidden label");
        record
            .attributes_mut()
            .extend((0..20).map(|index| TransactionAttribute {
                key: format!("field{index}").into(),
                value: AttributeValue::Text("α".repeat(20)),
            }));
        let records = (0..300)
            .map(|index| {
                let mut record = record.clone();
                record.id = TransactionRef(index + 1);
                record.begin = index;
                record.end = index + 8;
                record
            })
            .collect();
        let mut model = generator_model(records);
        model.edit_columns(|c| c.toggle_transaction(TransactionColumn::Attributes));
        let theme = Theme::one_dark();
        let bounds = Rect::from_xywh(0.0, 0.0, 1000.0, 10_000.0);
        model.layout(bounds, &theme, &mut crate::scene::MonoMeasure);
        let first = &model.window.rows[0].cells.last().unwrap().text;
        assert!(!first.contains("field19="));
        assert!(model.resize_column(6, 4000.0));
        model.layout(bounds, &theme, &mut crate::scene::MonoMeasure);
        let expanded = &model.window.rows[0].cells.last().unwrap().text;
        assert!(expanded.contains("field19="), "{expanded}");
        assert!(expanded.len() > PREVIEW_BYTES);
        assert!(!expanded.contains("vtr.label"));
        assert_eq!(model.window.rows.len(), MAX_PREPARED_ROWS as usize);
        assert!(model.window.bytes <= PANEL_BYTES as usize / 2);

        let mut record = transaction(1, 0, "row");
        record.attributes_mut()[1].key = "α".repeat(1000).into();
        let preview = model.transaction_cell(&record, 6, 32).text;
        assert!(preview.ends_with('…'));
        assert!(preview.len() <= 32);
    }

    #[test]
    fn fit_measures_header_and_visible_full_values_independently_of_preview_and_zoom() {
        let mut model = generator_model(vec![
            transaction(1, 0, "short"),
            transaction(2, 1, &"x".repeat(300)),
        ]);
        let bounds = Rect::from_xywh(0.0, 0.0, 1000.0, 76.0);
        let theme = Theme::one_dark();
        model.layout(bounds, &theme, &mut crate::scene::MonoMeasure);
        let short = model
            .column_fit_width(0, &theme, &mut crate::scene::MonoMeasure)
            .unwrap();
        assert!(short < 210.0);
        model.viewport.subrow_px = 5.0;
        let long = model
            .column_fit_width(0, &theme, &mut crate::scene::MonoMeasure)
            .unwrap();
        assert!(long > 2100.0);
        let zoomed = theme.zoomed(2.0);
        model.layout(
            Rect::from_xywh(0.0, 0.0, 2000.0, 152.0),
            &zoomed,
            &mut crate::scene::MonoMeasure,
        );
        let zoomed_width = model
            .column_fit_width(0, &zoomed, &mut crate::scene::MonoMeasure)
            .unwrap();
        assert!((long - zoomed_width).abs() < 0.01);
        assert!(!model.resize_column(0, f32::NAN));
        assert!(!model.resize_column(usize::MAX, 100.0));
        model.resize_column(0, 0.0);
        assert_eq!(model.widths[0], Some(MIN_COLUMN_WIDTH));
        model.resize_column(0, f32::MAX);
        assert_eq!(model.widths[0], Some(MAX_COLUMN_WIDTH));
    }

    #[test]
    fn generator_window_is_bounded_and_selection_uses_identity() {
        let records = (1..=1000)
            .map(|id| transaction(id, id * 4, &format!("row {id}")))
            .collect();
        let generator = Arc::new(
            crate::data::loaded_tracks::LoadedGenerator::new(
                volna_trace::data::transactions::TrackRef(7),
                records,
                HashMap::new(),
                vec![],
            )
            .unwrap(),
        );
        let mut model = TableModel::new(
            TableSource::Generator(TrackSource::Resolved {
                track: Traced::new(
                    crate::trace::TraceId::A,
                    volna_trace::data::transactions::TrackRef(7),
                ),
                path: vec!["soc".into(), "request".into()],
            }),
            Link::default(),
            MemoryBudget::new(16 * 1024 * 1024),
            Translators::builtin(),
        );
        model.set_generator(generator.full().unwrap().rows().clone());
        model.state = TableState::Ready;
        model.layout.body = Rect::from_xywh(0.0, 0.0, 800.0, 10_000.0);
        model.layout.row_height = ROW_HEIGHT;
        model.prepare_visible();
        assert_eq!(model.window.rows.len(), MAX_PREPARED_ROWS as usize);
        model.active = Some(RowIdentity::Transaction(TransactionRef(900)));
        assert_eq!(model.active_ordinal(), Some(899));
        assert_eq!(
            model.copy_tsv().unwrap(),
            "Label\tID\tBegin\tDuration\tStatus\nrow 900\t0x384\t3600\t8\tok"
        );
    }

    #[test]
    fn row_viewport_keeps_u64_positions_exact() {
        let mut viewport = RowViewport {
            top: u64::MAX - 1000,
            subrow_px: 0.0,
        };
        viewport.reveal(u64::MAX - 10, u64::MAX, 240.0, 24.0);
        assert_eq!(viewport.top, u64::MAX - 19);
        assert_eq!(viewport.row_at(216.0, u64::MAX, 24.0), Some(u64::MAX - 10));
    }

    #[test]
    fn row_numbers_fit_and_align_without_gutter_changes_while_scrolling() {
        use crate::scene::{MonoMeasure, Prim, Scene, TextCache};

        struct History(usize);
        impl SignalHistory for History {
            fn shape(&self) -> SignalShape {
                SignalShape::Bit
            }
            fn len(&self) -> usize {
                self.0
            }
            fn time(&self, index: usize) -> u64 {
                index as u64
            }
            fn value(&self, _: Option<usize>) -> WaveValue {
                WaveValue::Bits("0".into())
            }
            fn bit(&self, _: Option<usize>) -> volna_trace::data::Bit {
                volna_trace::data::Bit::Zero
            }
            fn index_at_hint(&self, time: u64, _: usize) -> Option<usize> {
                self.index_at(time)
            }
        }

        let bounds = Rect::from_xywh(15.0, 20.0, 360.0, 500.0);
        for count in [0, 1, 9, 10, 99_999, 100_000, 999_999, 1_000_000, usize::MAX] {
            let mut model = TableModel::new(
                TableSource::Signals(vec![signal_source("a", 1)]),
                Link::default(),
                MemoryBudget::new(16 * 1024 * 1024),
                Translators::builtin(),
            );
            model
                .build_signal_rows(vec![Arc::new(History(count))])
                .unwrap();
            model.state = if count == 0 {
                TableState::Empty
            } else {
                TableState::Ready
            };
            for base in [Theme::volna(true), Theme::volna(false)] {
                for zoom in [0.75, 1.0, 1.5, 2.0] {
                    let theme = base.zoomed(zoom);
                    model.viewport = RowViewport::default();
                    model.layout(bounds, &theme, &mut MonoMeasure);
                    let gutter_width = model.layout.gutter.width();
                    let text_width =
                        MonoMeasure.text_width(&count.to_string(), FontRole::Mono, theme.mono_size);
                    let padding = CELL_PADDING * zoom;
                    assert!(
                        gutter_width + 0.001 >= text_width + 2.0 * padding,
                        "{count} rows, zoom {zoom}: gutter {gutter_width}, text {text_width}, padding {padding}"
                    );
                    assert!(gutter_width >= 64.0 * zoom);
                    assert_eq!(model.layout.body.left(), model.layout.gutter.right());
                    assert_eq!(model.layout.header.left(), model.layout.body.left());

                    let mut cache = TextCache::default();
                    for top in [0, 9, count.saturating_sub(1)] {
                        model.viewport.top = top as u64;
                        model.layout(bounds, &theme, &mut MonoMeasure);
                        assert_eq!(model.layout.gutter.width(), gutter_width);
                        let mut scene = Scene::default();
                        super::super::paint::paint(
                            &model,
                            &theme,
                            &mut cache,
                            &mut MonoMeasure,
                            &mut scene,
                        );
                        let labels: Vec<_> = scene
                            .prims
                            .iter()
                            .filter_map(|prim| {
                                if let Prim::Text { origin, text, .. } = prim
                                    && origin.x < model.layout.gutter.right()
                                    && origin.y >= model.layout.body.top()
                                    && origin.y < model.layout.body.bottom()
                                {
                                    Some((origin, text))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        assert_eq!(labels.is_empty(), count == 0);
                        for (origin, text) in labels {
                            let width =
                                MonoMeasure.text_width(text, FontRole::Mono, theme.mono_size);
                            assert!(origin.x >= model.layout.gutter.left() + padding - 0.001);
                            assert!(
                                (origin.x + width - (model.layout.gutter.right() - padding)).abs()
                                    < 0.001
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn row_number_gutter_resizes_to_filtered_count_and_font_size() {
        use super::super::filter::FilterMode;
        use crate::scene::MonoMeasure;

        let mut model = generator_model((0..1000).map(|i| transaction(i, i, "row")).collect());
        let mut theme = Theme::volna(true);
        theme.mono_size = 32.0;
        let bounds = Rect::from_xywh(0.0, 0.0, 1000.0, 500.0);
        model.layout(bounds, &theme, &mut MonoMeasure);
        let full_width = model.layout.gutter.width();
        set_filter(&mut model, 1, FilterMode::Expression, "< 10");
        finish_sort(&mut model);
        assert_eq!(model.len(), 10);
        model.layout(bounds, &theme, &mut MonoMeasure);
        assert!(model.layout.gutter.width() < full_width);
        theme.mono_size = 64.0;
        model.layout(bounds, &theme, &mut MonoMeasure);
        assert!(
            model.layout.gutter.width()
                >= MonoMeasure.text_width("10", FontRole::Mono, theme.mono_size)
                    + 2.0 * CELL_PADDING
        );
    }

    #[test]
    fn row_viewport_scrolls_until_the_last_row_is_whole() {
        let mut viewport = RowViewport::default();
        viewport.scroll(f32::MAX / 2.0, 100, 100.0, 24.0);
        assert_eq!(viewport.top, 96);
        viewport.top = 0;
        viewport.reveal(4, 100, 100.0, 24.0);
        assert_eq!(viewport.top, 1, "a clipped row is not revealed");
    }

    #[test]
    fn normalized_scrollbar_math_preserves_u64_endpoints() {
        assert_eq!(normalized_u64(0.0, 997.0, u64::MAX), 0);
        assert_eq!(normalized_u64(997.0, 997.0, u64::MAX), u64::MAX);
        assert_eq!(
            normalized_u64(498.5, 997.0, u64::MAX),
            (u128::from(u64::MAX) / 2) as u64
        );
    }

    #[test]
    fn retry_reenters_panel_admission_after_capacity_is_released() {
        let budget = MemoryBudget::new(PANEL_BYTES);
        let blocker = budget.reserve(PANEL_BYTES).unwrap();
        let mut model = TableModel::new(
            TableSource::Signals(vec![signal_source("a", 1)]),
            Link::default(),
            budget.clone(),
            Translators::builtin(),
        );
        model
            .attach(&mut Document::new(), &Default::default())
            .unwrap();
        assert!(matches!(model.state, TableState::Refused(_)));
        drop(blocker);

        assert!(model.retry(&mut Document::new()));
        assert_eq!(budget.used(), PANEL_BYTES);
        assert!(matches!(model.state, TableState::Unavailable));
    }

    #[test]
    fn duration_filters_follow_header_units_and_respect_explicit_time_units() {
        use crate::table::filter::FilterMode::Expression;
        let mut table = generator_model(
            [(10, 4110), (20, 3980), (30, 5000), (40, 411)]
                .into_iter()
                .map(|(begin, duration)| {
                    let mut tx = transaction(begin, begin, "transfer");
                    tx.end = begin + duration;
                    tx
                })
                .collect(),
        );
        table.filter_unit = crate::trace::Unit {
            timescale: -12,
            name: None,
        };
        table.linked_clock = Some((
            "clk".into(),
            Arc::new(crate::clock::ClockTimeline::new(vec![(10, 6000, 10)], false).unwrap()),
        ));
        assert_eq!(table.cell_text(0, 2, 64).as_deref(), Some("411"));
        for (query, expected) in [
            ("411", vec![10]),
            ("< 500", vec![10, 20, 40]),
            ("398..411", vec![10, 20]),
            ("4110 ticks", vec![10]),
            ("4.11 ns", vec![10]),
            ("411", vec![10]),
        ] {
            set_filter(&mut table, 2, Expression, query);
            finish_sort(&mut table);
            let rows: Vec<_> = (0..table.len())
                .map(|i| table.row_time(i).unwrap())
                .collect();
            assert_eq!(rows, expected, "{query}");
        }
        assert!(table.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::ColumnFormat {
                source_index: 2,
                translator: Some(TIME_FORMAT_RAW.into()),
            },
            Instant::now(),
        ));
        finish_sort(&mut table);
        assert_eq!(table.column_header_title(2), "Duration (ps)");
        assert_eq!(table.len(), 1);
        assert_eq!(table.row_time(0), Some(40));
    }

    #[test]
    fn search_and_cell_filters_find_displayed_fractional_clock_values() {
        let mut a = transaction(1, 4, "read");
        a.end = 14;
        let mut b = transaction(2, 6, "read");
        b.end = 18;
        let mut table = generator_model(vec![a, b]);
        table.linked_clock = Some((
            "clk".into(),
            Arc::new(crate::clock::ClockTimeline::new(vec![(3, 60, 3)], false).unwrap()),
        ));
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        assert_eq!(table.cell_text(0, 2, 64).as_deref(), Some("3.33"));
        let filter = table.cell_filter(0, 2);
        assert_eq!(filter.as_ref().unwrap().query, "3.33");
        for command in [
            TableCommand::Search("3.33".into()),
            TableCommand::Search("0 + 0.33".into()),
            TableCommand::SetFilter {
                source_index: 2,
                filter,
            },
            TableCommand::Search(String::new()),
        ] {
            table.command(&mut doc, panel, command, Instant::now());
            finish_sort(&mut table);
            assert_eq!(table.len(), 1);
            assert_eq!(table.row_time(0), Some(4));
        }
    }

    #[test]
    fn duration_filters_track_period_changes_and_missing_clock_values() {
        use crate::table::filter::FilterMode::Expression;
        let mut open = transaction(4, 28, "open");
        open.status = Status::Open;
        let mut table = generator_model(vec![
            transaction(1, 0, "before clock"),
            transaction(2, 4, "fast"),
            transaction(3, 24, "slow"),
            open,
        ]);
        table.linked_clock = Some((
            "clk".into(),
            Arc::new(
                crate::clock::ClockTimeline::new(vec![(4, 16, 2), (20, 40, 4)], false).unwrap(),
            ),
        ));
        let missing = table.cell_filter(3, 2);
        set_filter(&mut table, 2, Expression, "2 AND 8 ticks");
        finish_sort(&mut table);
        assert_eq!(table.len(), 1);
        assert_eq!(table.row_time(0), Some(24));
        table.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::SetFilter {
                source_index: 2,
                filter: missing,
            },
            Instant::now(),
        );
        finish_sort(&mut table);
        assert_eq!(table.len(), 2);
        assert_eq!(table.row_time(0), Some(0));
        assert_eq!(table.row_time(1), Some(28));
    }

    #[test]
    fn duration_bars_compare_the_displayed_units_across_clock_rates() {
        use crate::scene::{MonoMeasure, Prim, Scene, TextCache};

        let mut fast = transaction(1, 0, "fast");
        fast.end = 10;
        let mut slow = transaction(2, 24, "slow");
        slow.end = 44;
        let mut short = transaction(3, 48, "short");
        short.end = 58;
        let mut table = generator_model(vec![fast, slow, short]);
        table.linked_clock = Some((
            "clk".into(),
            Arc::new(
                crate::clock::ClockTimeline::new(vec![(0, 20, 2), (24, 64, 4)], false).unwrap(),
            ),
        ));
        let bars = |table: &mut TableModel| {
            let theme = Theme::one_dark();
            table.layout(
                Rect::from_xywh(0.0, 0.0, 1200.0, 300.0),
                &theme,
                &mut MonoMeasure,
            );
            let mut scene = Scene::default();
            crate::table::paint::paint(
                table,
                &theme,
                &mut TextCache::default(),
                &mut MonoMeasure,
                &mut scene,
            );
            let widths: Vec<_> = scene
                .prims
                .iter()
                .filter_map(|p| match p {
                    Prim::Quad { rect, fill, .. }
                        if *fill == theme.panel.icon_accent
                            && rect.top() >= table.layout.body.top() =>
                    {
                        Some(rect.width())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(widths.len(), 3);
            assert!(widths[0] > 0.0);
            widths
        };
        let cycles = bars(&mut table);
        assert_eq!(table.cell_text(2, 2, 64).as_deref(), Some("2.50"));
        assert!((cycles[0] - cycles[1]).abs() < 0.01);
        assert!((cycles[0] - 2.0 * cycles[2]).abs() < 0.01);
        table.command(
            &mut Document::new(),
            crate::panels::PanelId(1),
            TableCommand::ColumnFormat {
                source_index: 2,
                translator: Some(TIME_FORMAT_RAW.into()),
            },
            Instant::now(),
        );
        let ticks = bars(&mut table);
        assert!((ticks[1] - 2.0 * ticks[0]).abs() < 0.01);
        assert!((ticks[0] - ticks[2]).abs() < 0.01);
    }

    #[test]
    fn time_columns_show_units_in_header_and_default_to_linked_clock_cycles() {
        use crate::clock::ClockTimeline;
        use crate::scene::MonoMeasure;

        let mut tx = transaction(1, 20, "row");
        tx.end = 50;
        let mut model = generator_model(vec![tx]);
        model.filter_unit = crate::trace::Unit {
            timescale: -12,
            name: None,
        };
        let theme = Theme::volna(true);
        let bounds = Rect::from_xywh(0.0, 0.0, 1200.0, 300.0);
        model.layout(bounds, &theme, &mut MonoMeasure);

        // Without a linked clock: headers show trace timescale unit in parentheses,
        // no format switcher badge is shown, and cells show raw ticks.
        assert_eq!(model.column_header_title(1), "Begin (ps)");
        assert_eq!(model.column_header_title(2), "Duration (ps)");
        assert_eq!(model.column_header_title(3), "End (ps)");
        assert!(model.column_format_badge(1).is_none());
        assert!(model.column_formats(1).is_none());
        assert_eq!(model.window.rows[0].cells[2].text, "20");
        assert_eq!(model.window.rows[0].cells[3].text, "30");

        // With a linked 10-tick clock starting at t=10: Begin/Duration default to cycles
        // and show the unit via the header format pill instead of duplicating it in the title.
        let timeline = Arc::new(ClockTimeline::new(vec![(10, 100, 10)], false).unwrap());
        model.linked_clock = Some(("clk".into(), timeline));
        model.invalidate_window();
        model.layout(bounds, &theme, &mut MonoMeasure);

        assert_eq!(model.column_header_title(1), "Begin (clk)");
        assert_eq!(model.column_header_title(2), "Duration (clk)");
        let duration = model
            .layout
            .columns
            .iter()
            .find(|c| c.source_index == 2)
            .unwrap();
        assert!(
            duration.header.title.width()
                >= MonoMeasure.text_width("Duration (clk)", FontRole::Mono, theme.mono_size)
        );
        assert_eq!(model.column_header_title(3), "End (clk)");
        let badge = model.column_format_badge(1).expect("clock format badge");
        assert_eq!(badge.badge, "clk");
        assert!(badge.inherited);
        assert_eq!(model.window.rows[0].cells[2].text, "1");
        assert_eq!(model.window.rows[0].cells[3].text, "3");
        assert_eq!(model.window.rows[0].cells[4].status, Some(vtr::Status::Ok));

        // Switching Begin to raw timestamp units updates only Begin to ps and raw ticks.
        let mut doc = Document::new();
        let panel = crate::panels::PanelId(1);
        assert!(model.command(
            &mut doc,
            panel,
            TableCommand::ColumnFormat {
                source_index: 1,
                translator: Some(TIME_FORMAT_RAW.into()),
            },
            Instant::now(),
        ));
        model.layout(bounds, &theme, &mut MonoMeasure);
        assert_eq!(model.column_header_title(1), "Begin (ps)");
        assert_eq!(model.column_header_title(2), "Duration (clk)");
        let badge = model.column_format_badge(1).expect("raw format badge");
        assert_eq!(badge.badge, "ps");
        assert!(!badge.inherited);
        assert_eq!(model.window.rows[0].cells[2].text, "20");
        assert_eq!(model.window.rows[0].cells[3].text, "3");

        // Switching Begin back to default restores clock cycles.
        assert!(model.command(
            &mut doc,
            panel,
            TableCommand::ColumnFormat {
                source_index: 1,
                translator: None,
            },
            Instant::now(),
        ));
        model.layout(bounds, &theme, &mut MonoMeasure);
        assert_eq!(model.column_header_title(1), "Begin (clk)");
        assert_eq!(model.window.rows[0].cells[2].text, "1");
    }
}
