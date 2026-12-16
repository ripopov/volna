//! The open traces and everything every view over them must agree on: the trace set, shared
//! navigation, markers, translators and load bookkeeping.

mod projections;
use projections::ProjectionLoad;

use crate::analysis::{AnalysisCache, AnalysisLoad};
use crate::history::Journaled;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::data::loaded_tracks::{LoadedGenerator, LoadedTrack};
use crate::data::{NumericKind, Translators};
use crate::marker::{self, Marker, MarkerId, Reference};
use crate::nav::Tween;
use crate::session::{LoadRequest, LoadResult, TransactionProjection};
use crate::trace::{Rescale, Retime, SlotState, TraceId, TraceSet, TraceSlot, Traced};
use crate::wave::analog::AnalogSummary;
use crate::wave::timeline::TimeBase;
use crate::wave::viewport::Viewport;
use volna_trace::data::loaded_tracks::GeneratorRows;
use volna_trace::data::transactions::{TrackRef, TransactionRef};
use volna_trace::data::{Hierarchy, SignalRef};
use volna_trace::session::{LoadRequest as TraceRequest, OpenSpec, Session, TablePreview};

#[derive(Clone)]
pub enum TraceState {
    Empty,
    Loading { name: String },
    Loaded(Arc<dyn Session>),
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxSelection {
    pub track: Traced<TrackRef>,
    pub id: TransactionRef,
    pub origin: crate::panels::PanelId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordCursor {
    pub track: Traced<TrackRef>,
    pub origin: crate::panels::PanelId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecordRange {
    pub begin: u64,
    pub end: u64,
}

impl Retime for RecordRange {
    fn retime(&mut self, by: Rescale) {
        self.begin.retime(by);
        self.end.retime(by);
    }
}

pub struct Shared {
    pub viewport: Tween<Viewport>,
    pub cursor: Option<u64>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            viewport: Tween::new(Viewport::fit((0, 1000))),
            cursor: None,
        }
    }
}

pub enum Delivered {
    Track {
        replaced: Option<Arc<GeneratorRows>>,
    },
    Summary,
    Sizes,
    Signals(TraceId, volna_trace::session::SignalLoads),
    Opened {
        trace: TraceId,
        result: Result<Arc<dyn Session>, String>,
        refined: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Navigation {
    pub animation: crate::settings::Animation,
    pub snap_px: f64,
}

impl Default for Navigation {
    fn default() -> Self {
        Self {
            animation: crate::settings::Animation::On,
            snap_px: 6.0,
        }
    }
}

#[derive(Clone)]
pub(crate) enum TraceEdit {
    Remove(TraceId),
    Restore(Box<TraceSlot>),
    Rename(TraceId, Option<String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct OccupancyKey(pub(crate) TraceId, pub(crate) Vec<usize>);

trait OccupancyLookup {
    fn parts(&self) -> (TraceId, &[usize]);
}

impl OccupancyLookup for OccupancyKey {
    fn parts(&self) -> (TraceId, &[usize]) {
        (self.0, &self.1)
    }
}

impl OccupancyLookup for (TraceId, &[usize]) {
    fn parts(&self) -> (TraceId, &[usize]) {
        *self
    }
}

impl<'a> std::borrow::Borrow<dyn OccupancyLookup + 'a> for OccupancyKey {
    fn borrow(&self) -> &(dyn OccupancyLookup + 'a) {
        self
    }
}

impl PartialEq for dyn OccupancyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for dyn OccupancyLookup + '_ {}

impl std::hash::Hash for dyn OccupancyLookup + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

pub struct Document {
    pub sampling: crate::sampling::SamplingChoices,
    traces: TraceSet,
    epoch: u64,
    generations: u64,
    pub shared: Shared,
    pub navigation: Navigation,
    markers: crate::history::Journaled<Vec<Marker>>,
    reference: Option<Reference>,
    detached: Option<MarkerId>,
    trace_edits: Vec<(String, TraceEdit)>,
    pub translators: Translators,
    pub(crate) formula_programs: crate::computed::formula::Programs,
    pub(crate) formula_definitions: HashMap<
        crate::computed::FormulaId,
        Option<(Vec<crate::computed::Input>, crate::computed::Definition)>,
    >,
    pending: HashSet<Traced<SignalRef>>,
    requests: Vec<LoadRequest>,
    tracks: HashMap<Traced<TrackRef>, TrackLoad>,
    projections: HashMap<(Traced<TrackRef>, TransactionProjection), ProjectionLoad>,
    next_track_request: u64,
    decoding: HashSet<u64>,
    selection: Option<TxSelection>,
    record_cursor: Option<RecordCursor>,
    selection_range: Option<RecordRange>,
    pub copied_rows: Vec<crate::wave::Entry>,
    transaction_indexes: AnalysisCache<
        (Traced<TrackRef>, usize),
        crate::data::transaction_index::TransactionIndex,
        std::sync::Weak<LoadedGenerator>,
    >,
    transaction_index_limits: Option<(u64, u64)>,
    occupancies: AnalysisCache<
        OccupancyKey,
        crate::data::occupancy::Occupancy,
        Vec<std::sync::Weak<LoadedGenerator>>,
    >,
    occupancy_limits: Option<(u64, u64)>,
    summaries: AnalysisCache<(Traced<SignalRef>, NumericKind, usize), AnalogSummary>,
    group_summaries: AnalysisCache<Vec<usize>, crate::wave::group::GroupSummary>,
    stack_totals: AnalysisCache<crate::wave::stack::Key, crate::wave::stack::TotalSummary>,
    integrals: AnalysisCache<
        (usize, crate::wave::stack::Reading),
        crate::wave::stack::IntegralSummary,
        std::sync::Weak<dyn volna_trace::data::SignalHistory>,
    >,
    pub clocks: crate::clock::Clocks,
}

struct TrackLoad {
    tables: usize,
    readers: usize,
    request_id: u64,
    data: TrackData,
}

enum TrackData {
    TableLoading,
    TableReady(TablePreview),
    TableFailed(String),
    // Keep an existing table usable while activity loads or if admission fails.
    Full(TrackLoadState, Option<TablePreview>),
}

impl TrackData {
    fn full(&self) -> Option<&TrackLoadState> {
        match self {
            Self::Full(state, _) => Some(state),
            _ => None,
        }
    }

    fn preview(&self) -> Option<&TablePreview> {
        match self {
            Self::TableReady(rows) => Some(rows),
            Self::Full(_, preview) => preview.as_ref(),
            _ => None,
        }
    }
}

pub enum TrackLoadState {
    Loading,
    Ready(LoadedTrack),
    Failed(String),
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl Document {
    #[must_use]
    pub fn new() -> Self {
        Document {
            sampling: Default::default(),
            traces: TraceSet::default(),
            epoch: 0,
            generations: 0,
            shared: Shared::default(),
            navigation: Navigation::default(),
            markers: Journaled::default(),
            reference: None,
            detached: None,
            trace_edits: Vec::new(),
            translators: Translators::builtin(),
            formula_programs: crate::computed::formula::Programs::default(),
            formula_definitions: HashMap::new(),
            pending: HashSet::new(),
            requests: Vec::new(),
            tracks: HashMap::new(),
            projections: HashMap::new(),
            next_track_request: 1,
            decoding: HashSet::new(),
            selection: None,
            record_cursor: None,
            selection_range: None,
            copied_rows: Vec::new(),
            transaction_indexes: AnalysisCache::default(),
            transaction_index_limits: None,
            occupancies: AnalysisCache::default(),
            occupancy_limits: None,
            summaries: AnalysisCache::default(),
            group_summaries: AnalysisCache::default(),
            stack_totals: AnalysisCache::default(),
            integrals: AnalysisCache::default(),
            clocks: crate::clock::Clocks::default(),
        }
    }

    #[must_use]
    pub fn selection(&self) -> Option<TxSelection> {
        self.selection
    }

    #[must_use]
    pub fn record_cursor(&self) -> Option<RecordCursor> {
        self.record_cursor
    }

    pub fn set_record_cursor(&mut self, cursor: RecordCursor) {
        self.record_cursor = Some(cursor);
    }

    pub fn select(&mut self, selection: Option<TxSelection>) -> bool {
        self.select_range(selection, None)
    }

    #[must_use]
    pub fn selection_range(&self) -> Option<RecordRange> {
        self.selection_range
    }

    pub fn select_range(
        &mut self,
        selection: Option<TxSelection>,
        range: Option<RecordRange>,
    ) -> bool {
        let range = selection.and(range);
        let changed = self.selection != selection || self.selection_range != range;
        self.selection_range = range;
        self.selection = selection;
        if selection.is_some_and(|s| {
            self.record_cursor
                .is_some_and(|c| c.track != s.track || c.origin != s.origin)
        }) {
            self.record_cursor = None;
        }
        changed
    }

    #[must_use]
    pub fn traces(&self) -> &TraceSet {
        &self.traces
    }

    #[must_use]
    pub fn state(&self) -> TraceState {
        if let Some((_, session)) = self.traces.first_loaded() {
            return TraceState::Loaded(Arc::clone(session));
        }
        let Some(first) = self.traces.iter().next() else {
            return TraceState::Empty;
        };
        match first.state() {
            SlotState::Error(e) => TraceState::Error(e.clone()),
            _ => TraceState::Loading {
                name: first.file_name().to_owned(),
            },
        }
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.epoch
    }

    fn next_generation(&mut self) -> u64 {
        self.generations += 1;
        self.generations
    }

    #[must_use]
    pub fn session(&self, trace: TraceId) -> Option<&Arc<dyn Session>> {
        self.traces.session(trace)
    }

    #[must_use]
    pub(crate) fn enum_translator(
        &self,
        var: Traced<volna_trace::data::VarId>,
    ) -> Option<Arc<dyn crate::data::Translator>> {
        self.traces.get(var.trace)?.enum_translator(var.item)
    }

    #[must_use]
    pub fn hierarchy(&self, trace: TraceId) -> Option<&Hierarchy> {
        self.session(trace).map(|s| s.hierarchy())
    }

    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.traces.first_loaded().is_some()
    }

    #[must_use]
    pub fn trace_name(&self, trace: TraceId) -> Option<String> {
        self.traces.name(trace)
    }

    #[must_use]
    pub fn name(&self) -> Option<String> {
        let names: Vec<String> = self
            .traces
            .ids()
            .filter_map(|id| self.traces.name(id))
            .collect();
        (!names.is_empty()).then(|| names.join(" + "))
    }

    #[must_use]
    pub fn limits(&self) -> (u64, u64) {
        self.traces.limits().unwrap_or((0, 1000))
    }

    #[must_use]
    pub fn timescale(&self) -> i8 {
        self.traces.unit().map_or(-9, |u| u.timescale)
    }

    #[must_use]
    pub fn time_base(&self) -> TimeBase<'_> {
        match self.traces.unit() {
            Some(unit) => TimeBase {
                timescale: unit.timescale,
                unit: unit.name.as_deref(),
            },
            None => TimeBase {
                timescale: -9,
                unit: None,
            },
        }
    }

    pub fn open(&mut self, spec: OpenSpec) {
        self.epoch = self.next_generation();
        let generation = self.next_generation();
        self.tracks.clear();
        self.projections.clear();
        self.traces = TraceSet::default();
        self.traces
            .insert(TraceSlot::new(TraceId::A, spec.source(), None, generation));
        self.requests.push(LoadRequest::Open {
            trace: TraceId::A,
            generation,
            spec,
        });
    }

    pub fn add_trace(&mut self, spec: OpenSpec) -> anyhow::Result<TraceId> {
        let id = self
            .traces
            .free_id()
            .ok_or_else(|| anyhow::anyhow!("at most {} traces can be open", TraceId::MAX))?;
        self.add_trace_as(spec, id)
    }

    pub(crate) fn add_trace_as(&mut self, spec: OpenSpec, id: TraceId) -> anyhow::Result<TraceId> {
        anyhow::ensure!(self.traces.get(id).is_none(), "trace {id} is already open");
        let generation = self.next_generation();
        self.traces
            .insert(TraceSlot::new(id, spec.source(), None, generation));
        self.requests.push(LoadRequest::Open {
            trace: id,
            generation,
            spec,
        });
        Ok(id)
    }

    pub(crate) fn set_uri(&mut self, trace: TraceId, uri: Option<String>) {
        if let Some(slot) = self.traces.get_mut(trace) {
            slot.uri = uri;
        }
    }

    pub fn set_session(&mut self, session: Arc<dyn Session>) {
        self.epoch = self.next_generation();
        let generation = self.next_generation();
        self.traces = TraceSet::default();
        let source = session.info().name.clone();
        self.traces
            .insert(TraceSlot::new(TraceId::A, source, None, generation));
        self.install(TraceId::A, session)
            .expect("the first trace sets the unit");
    }

    pub fn add_session(
        &mut self,
        session: Arc<dyn Session>,
    ) -> anyhow::Result<(TraceId, Option<u64>)> {
        let id = self
            .traces
            .free_id()
            .ok_or_else(|| anyhow::anyhow!("at most {} traces can be open", TraceId::MAX))?;
        let generation = self.next_generation();
        let source = session.info().name.clone();
        self.traces
            .insert(TraceSlot::new(id, source, None, generation));
        match self.install(id, session) {
            Ok(refined) => Ok((id, refined)),
            Err(error) => {
                self.traces.remove(id);
                Err(error)
            }
        }
    }

    pub(crate) fn restart(&mut self, unavailable_traces: Vec<crate::trace::SavedTrace>) {
        self.epoch = self.next_generation();
        self.traces.restore_unavailable(unavailable_traces);
        let loaded: Vec<TraceId> = self.traces.loaded().map(|(id, _)| id).collect();
        for id in loaded {
            let generation = self.next_generation();
            if let Some(slot) = self.traces.get_mut(id) {
                slot.generation = generation;
            }
        }
        self.reset_state();
        self.shared.viewport.set(Viewport::fit(self.limits()));
        let loaded: Vec<(TraceId, Arc<dyn Session>)> = self
            .traces
            .loaded()
            .map(|(id, s)| (id, Arc::clone(s)))
            .collect();
        for (id, session) in loaded {
            self.load_scope_sizes(id, &session);
            self.clocks
                .add_trace(id, session.tracks(), session.hierarchy());
            self.retain_clocks(id);
        }
    }

    pub(crate) fn restore_trace_name(&mut self, trace: TraceId, name: Option<String>) {
        if let Some(slot) = self.traces.get_mut(trace) {
            slot.rename = name;
        }
    }

    pub fn close(&mut self) {
        self.epoch = self.next_generation();
        self.traces = TraceSet::default();
        self.reset_state();
    }

    fn reset_state(&mut self) {
        self.sampling = Default::default();
        self.tracks.clear();
        self.projections.clear();
        self.select(None);
        self.pending.clear();
        self.requests
            .retain(|r| matches!(r, LoadRequest::Open { .. }));
        self.shared = Shared::default();
        self.markers.restore(Vec::new());
        self.reference = None;
        self.detached = None;
        self.trace_edits.clear();
        self.copied_rows.clear();
        self.transaction_indexes.clear();
        self.occupancies.clear();
        self.summaries.clear();
        self.group_summaries.clear();
        self.stack_totals.clear();
        self.integrals.clear();
        self.clocks = crate::clock::Clocks::default();
    }

    fn install(&mut self, id: TraceId, session: Arc<dyn Session>) -> anyhow::Result<Option<u64>> {
        let first = !self.is_loaded();
        if first {
            self.reset_state();
            self.traces.forget_unit();
        }
        let (unit, placement, factor) = self.traces.admit(session.info())?;
        let refined = (factor > 1).then(|| self.refine(factor));
        self.traces.set_unit(unit);
        let slot = self
            .traces
            .get_mut(id)
            .expect("installed traces have slots");
        slot.placement = placement;
        slot.state = SlotState::Loaded(Arc::clone(&session));
        self.traces.mark_available(id);
        self.load_scope_sizes(id, &session);
        if first {
            self.shared.viewport.set(Viewport::fit(self.limits()));
        }
        self.clocks
            .add_trace(id, session.tracks(), session.hierarchy());
        self.retain_clocks(id);
        Ok(refined)
    }

    fn load_scope_sizes(&mut self, trace: TraceId, session: &Arc<dyn Session>) {
        let slot = self
            .traces
            .get_mut(trace)
            .expect("loaded traces have slots");
        if slot.sizes.is_none() {
            slot.sizes = session.scope_sizes();
        }
        if slot.sizes.is_none() {
            self.requests.push(LoadRequest::Sizes {
                trace,
                generation: slot.generation,
                session: Arc::clone(session),
            });
        }
    }

    fn retain_clocks(&mut self, trace: TraceId) {
        let generators: Vec<_> = self
            .clocks
            .iter()
            .filter(|c| c.trace == trace)
            .filter_map(super::clock::Clock::generator)
            .collect();
        self.request_clock_signals(trace);
        for generator in generators {
            if let Err(error) = self.retain_track(generator) {
                self.clocks.deliver(generator, Err(&format!("{error:#}")));
            }
        }
    }

    fn request_clock_signals(&mut self, trace: TraceId) {
        let signals: Vec<_> = self
            .clocks
            .iter()
            .filter(|clock| clock.trace == trace)
            .filter_map(|clock| clock.source.signal())
            .collect();
        for signal in signals {
            self.request_signal(Traced::new(trace, signal));
        }
    }

    fn refine(&mut self, factor: u64) -> u64 {
        let loaded: Vec<TraceId> = self.traces.loaded().map(|(id, _)| id).collect();
        for id in loaded {
            let generation = self.next_generation();
            let slot = self.traces.get_mut(id).expect("loaded");
            slot.generation = generation;
            slot.placement = slot.placement.refined(factor);
            self.clocks.reload(id);
            self.reload_tracks(id);
        }
        let stale: HashSet<TraceId> = self.traces.ids().collect();
        self.pending.retain(|s| !stale.contains(&s.trace));
        self.requests
            .retain(|r| !matches!(r, LoadRequest::Trace(TraceRequest::Signals { .. })));
        self.transaction_indexes.clear();
        self.occupancies.clear();
        self.summaries.clear();
        self.group_summaries.clear();
        self.stack_totals.clear();
        self.integrals.clear();
        for trace in stale {
            self.request_clock_signals(trace);
        }
        self.retime(Rescale::Finer(factor));
        factor
    }

    pub(crate) fn retime(&mut self, by: Rescale) {
        for entry in &mut self.copied_rows {
            entry.retime_derived(by);
        }
        self.shared.viewport.retime(by);
        self.shared.cursor.retime(by);
        self.selection_range.retime(by);
        let mut markers = self.markers.to_vec();
        for m in &mut markers {
            m.time.retime(by);
        }
        self.markers.restore(markers);
        if let Some(Reference::Time(t)) = &mut self.reference {
            t.retime(by);
        }
    }

    fn reload_tracks(&mut self, trace: TraceId) {
        let tracks: Vec<Traced<TrackRef>> = self
            .tracks
            .keys()
            .filter(|t| t.trace == trace)
            .copied()
            .collect();
        for track in tracks {
            self.start_track_load(track);
        }
        let projected: Vec<_> = self
            .projections
            .keys()
            .filter(|(track, _)| track.trace == trace)
            .copied()
            .collect();
        for key in projected {
            self.reload_projection(key);
        }
    }

    pub(crate) fn remove_trace(&mut self, trace: TraceId) -> Option<TraceSlot> {
        let slot = self.traces.remove(trace)?;
        self.forget_trace(trace);
        Some(slot)
    }

    fn forget_trace(&mut self, trace: TraceId) {
        self.sampling.remove_trace(trace);
        if self
            .record_cursor
            .is_some_and(|cursor| cursor.track.trace == trace)
        {
            self.record_cursor = None;
        }
        self.tracks.retain(|t, _| t.trace != trace);
        self.projections.retain(|(t, _), _| t.trace != trace);
        self.pending.retain(|s| s.trace != trace);
        self.requests.retain(|r| match r {
            LoadRequest::Open { trace: t, .. }
            | LoadRequest::Record { trace: t, .. }
            | LoadRequest::PipelineSources { trace: t, .. }
            | LoadRequest::Sizes { trace: t, .. }
            | LoadRequest::Occupancy { trace: t, .. }
            | LoadRequest::ActivityCounter { trace: t, .. }
            | LoadRequest::Activity { trace: t, .. }
            | LoadRequest::Trace(
                TraceRequest::BuildActivity { tag: t, .. }
                | TraceRequest::Signals { tag: t, .. }
                | TraceRequest::Track { tag: t, .. },
            ) => *t != trace,
            LoadRequest::Summary { signal, .. } => signal.trace != trace,
            LoadRequest::Table { track, .. }
            | LoadRequest::Upgrade { track, .. }
            | LoadRequest::TransactionIndex { track, .. } => track.trace != trace,
            LoadRequest::Projection { .. }
            | LoadRequest::GroupSummary { .. }
            | LoadRequest::Integral { .. }
            | LoadRequest::StackTotal { .. }
            | LoadRequest::Pipeline { .. }
            | LoadRequest::Derived { .. } => true,
        });
        self.transaction_indexes.retain(|(t, _)| t.trace != trace);
        self.occupancies.retain(|key| key.0 != trace);
        self.summaries.retain(|(s, _, _)| s.trace != trace);
        if self.selection.is_some_and(|s| s.track.trace == trace) {
            self.select(None);
        }
        self.copied_rows.retain(|e| !e.row.uses_trace(trace));
        self.clocks.remove_trace(trace);
    }

    pub(crate) fn restore_trace(&mut self, mut slot: TraceSlot) -> anyhow::Result<Option<u64>> {
        anyhow::ensure!(
            self.traces.get(slot.id).is_none(),
            "trace {} is already open",
            slot.id
        );
        slot.generation = self.next_generation();
        let id = slot.id;
        let session = slot.session().cloned();
        slot.state = SlotState::Loading;
        self.traces.insert(slot);
        let session = session.ok_or_else(|| anyhow::anyhow!("trace {id} was not open"))?;
        self.install(id, session).inspect_err(|_| {
            self.traces.remove(id);
        })
    }

    pub fn rename_trace(&mut self, trace: TraceId, name: Option<&str>) -> bool {
        let name = name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
        let Some(slot) = self.traces.get_mut(trace) else {
            return false;
        };
        if slot.rename == name {
            return false;
        }
        let before = std::mem::replace(&mut slot.rename, name);
        self.trace_edits.push((
            format!("Rename trace {trace}"),
            TraceEdit::Rename(trace, before),
        ));
        true
    }

    pub(crate) fn note_trace_edit(&mut self, label: String, inverse: TraceEdit) {
        self.trace_edits.push((label, inverse));
    }

    pub(crate) fn swap_trace_name(
        &mut self,
        trace: TraceId,
        name: Option<String>,
    ) -> anyhow::Result<Option<String>> {
        let slot = self
            .traces
            .get_mut(trace)
            .ok_or_else(|| anyhow::anyhow!("trace {trace} is not open"))?;
        Ok(std::mem::replace(&mut slot.rename, name))
    }

    #[must_use]
    pub fn occupancy(
        &self,
        trace: TraceId,
        sources: &[Arc<LoadedGenerator>],
    ) -> Option<&AnalysisLoad<crate::data::occupancy::Occupancy>> {
        if sources.len() <= 16 {
            let mut buf = [0usize; 16];
            for (slot, s) in buf.iter_mut().zip(sources) {
                *slot = Arc::as_ptr(s) as usize;
            }
            return self.occupancy_by_ptrs(trace, &buf[..sources.len()]);
        }
        let ptrs: Vec<usize> = sources.iter().map(|s| Arc::as_ptr(s) as usize).collect();
        self.occupancy_by_ptrs(trace, &ptrs)
    }

    #[must_use]
    pub(crate) fn occupancy_by_ptrs(
        &self,
        trace: TraceId,
        ptrs: &[usize],
    ) -> Option<&AnalysisLoad<crate::data::occupancy::Occupancy>> {
        let key: &(dyn OccupancyLookup + '_) = &(trace, ptrs);
        self.occupancies.get(key)
    }

    pub(crate) fn sync_occupancies(
        &mut self,
        wanted: HashMap<OccupancyKey, Vec<Arc<LoadedGenerator>>>,
        budget: &volna_trace::remote::memory::MemoryBudget,
    ) {
        let limits = (budget.limit(), budget.object_limit());
        if self.occupancy_limits != Some(limits) {
            self.occupancies.retry_failed();
            self.occupancy_limits = Some(limits);
        }
        self.occupancies
            .sync(wanted, |OccupancyKey(trace, _), sources, request| {
                let owners = sources.iter().map(Arc::downgrade).collect();
                self.requests.push(LoadRequest::Occupancy {
                    generation: self.epoch,
                    request,
                    trace: *trace,
                    sources,
                    budget: budget.clone(),
                });
                (owners, AnalysisLoad::Building(request))
            });
        let occupancies = &self.occupancies;
        self.requests.retain(|load| match load {
            LoadRequest::Occupancy {
                trace,
                sources,
                request,
                ..
            } => {
                let ptrs: Vec<usize> = sources.iter().map(|s| Arc::as_ptr(s) as usize).collect();
                let key: &(dyn OccupancyLookup + '_) = &(*trace, ptrs.as_slice());
                matches!(
                    occupancies.get(key),
                    Some(AnalysisLoad::Building(current)) if current == request
                )
            }
            _ => true,
        });
    }

    #[must_use]
    pub fn transaction_index(
        &self,
        track: Traced<TrackRef>,
    ) -> Option<&AnalysisLoad<crate::data::transaction_index::TransactionIndex>> {
        let source = self.index_generator(track)?;
        self.transaction_indexes
            .get(&(track, Arc::as_ptr(&source) as usize))
    }

    pub(crate) fn sync_transaction_indexes(
        &mut self,
        wanted: HashMap<Traced<TrackRef>, Arc<LoadedGenerator>>,
        budget: &volna_trace::remote::memory::MemoryBudget,
    ) {
        let limits = (budget.limit(), budget.object_limit());
        if self.transaction_index_limits != Some(limits) {
            self.transaction_indexes.retry_failed();
            self.transaction_index_limits = Some(limits);
        }
        let wanted = wanted
            .into_iter()
            .filter_map(|(track, source)| {
                let occupancy = match self.occupancy(track.trace, std::slice::from_ref(&source)) {
                    Some(AnalysisLoad::Ready(occupancy)) => Some(occupancy.clone()),
                    Some(AnalysisLoad::Failed) => None,
                    _ => return None,
                };
                Some(((track, Arc::as_ptr(&source) as usize), (source, occupancy)))
            })
            .collect();
        self.transaction_indexes
            .sync(wanted, |&(track, _), (source, occupancy), request| {
                let owner = Arc::downgrade(&source);
                let Some(occupancy) = occupancy else {
                    return (owner, AnalysisLoad::Failed);
                };
                self.requests.push(LoadRequest::TransactionIndex {
                    generation: self.epoch,
                    request,
                    track,
                    source,
                    occupancy,
                    budget: budget.clone(),
                });
                (owner, AnalysisLoad::Building(request))
            });
        self.requests.retain(|request| match request {
            LoadRequest::TransactionIndex { track, source, request, .. } => matches!(self.transaction_indexes.get(&(*track, Arc::as_ptr(source) as usize)), Some(AnalysisLoad::Building(current)) if current == request),
            _ => true,
        });
    }

    #[must_use]
    pub fn analog_summary(
        &self,
        signal: Traced<SignalRef>,
        kind: NumericKind,
        history: &Arc<dyn volna_trace::data::SignalHistory>,
    ) -> Option<&AnalysisLoad<AnalogSummary>> {
        self.summaries
            .get(&(signal, kind, crate::wave::analog::history_identity(history)))
    }

    pub(crate) fn sync_summaries(
        &mut self,
        mut wanted: HashMap<
            (Traced<SignalRef>, NumericKind, usize),
            Arc<dyn volna_trace::data::SignalHistory>,
        >,
        budget: &volna_trace::remote::memory::MemoryBudget,
    ) {
        wanted.retain(|(signal, _, _), _| self.traces.get(signal.trace).is_some());
        self.summaries
            .sync(wanted, |&(signal, kind, _), history, request| {
                let slot = self.traces.get(signal.trace).expect("wanted trace");
                self.requests.push(LoadRequest::Summary {
                    generation: slot.generation,
                    request,
                    signal,
                    history,
                    kind,
                    budget: budget.clone(),
                });
                ((), AnalysisLoad::Building(request))
            });
    }

    #[must_use]
    pub fn group_summary(
        &self,
        key: &[usize],
    ) -> Option<&AnalysisLoad<crate::wave::group::GroupSummary>> {
        self.group_summaries.get(key)
    }

    pub(crate) fn sync_group_summaries(
        &mut self,
        wanted: HashMap<Vec<usize>, Vec<Arc<dyn volna_trace::data::SignalHistory>>>,
        budget: &volna_trace::remote::memory::MemoryBudget,
    ) {
        let range = self.limits();
        self.group_summaries.sync(wanted, |_, members, request| {
            self.requests.push(LoadRequest::GroupSummary {
                generation: self.epoch,
                request,
                members,
                range,
                budget: budget.clone(),
            });
            ((), AnalysisLoad::Building(request))
        });
    }

    #[must_use]
    pub fn stack_total(
        &self,
        key: &crate::wave::stack::Key,
    ) -> Option<&AnalysisLoad<crate::wave::stack::TotalSummary>> {
        self.stack_totals.get(key)
    }

    pub(crate) fn sync_stack_totals(
        &mut self,
        wanted: HashMap<crate::wave::stack::Key, Vec<crate::wave::stack::Layer>>,
        budget: &volna_trace::remote::memory::MemoryBudget,
    ) {
        use crate::wave::stack::{self, TotalSummary};
        let range = self.limits();
        self.stack_totals.sync(wanted, |_, layers, request| {
            if stack::changes(&layers) <= stack::WALK_MAX {
                return (
                    (),
                    TotalSummary::build(&layers, range, budget)
                        .map(Arc::new)
                        .map_or(AnalysisLoad::Failed, AnalysisLoad::Ready),
                );
            }
            self.requests.push(LoadRequest::StackTotal {
                generation: self.epoch,
                request,
                layers,
                range,
                budget: budget.clone(),
            });
            ((), AnalysisLoad::Building(request))
        });
    }

    pub fn integral(
        &self,
        history: &Arc<dyn volna_trace::data::SignalHistory>,
        reading: crate::wave::stack::Reading,
    ) -> Option<&AnalysisLoad<crate::wave::stack::IntegralSummary>> {
        let key = (crate::wave::analog::history_identity(history), reading);
        self.integrals.get(&key)
    }

    pub fn summarize_layers(&self, layers: &mut [crate::wave::stack::Layer]) {
        for layer in layers {
            match self.integral(&layer.history, layer.reading) {
                Some(AnalysisLoad::Ready(s)) => {
                    layer.summary =
                        Some(s.clone()).filter(|s| s.matches(&layer.history, layer.reading));
                }
                Some(AnalysisLoad::Building(_)) => layer.building = true,
                _ => {}
            }
        }
    }

    pub(crate) fn sync_integrals(
        &mut self,
        wanted: HashMap<
            (usize, crate::wave::stack::Reading),
            Arc<dyn volna_trace::data::SignalHistory>,
        >,
        budget: &volna_trace::remote::memory::MemoryBudget,
    ) {
        self.integrals
            .sync(wanted, |&(_, reading), history, request| {
                // Keep the address in the cache key unavailable for reuse until eviction.
                let owner = Arc::downgrade(&history);
                self.requests.push(LoadRequest::Integral {
                    generation: self.epoch,
                    request,
                    history,
                    reading,
                    budget: budget.clone(),
                });
                (owner, AnalysisLoad::Building(request))
            });
    }

    pub fn retain_track(&mut self, track: Traced<TrackRef>) -> anyhow::Result<()> {
        self.retain_generator(track, false)
    }

    pub(crate) fn retain_table(&mut self, track: Traced<TrackRef>) -> anyhow::Result<()> {
        self.retain_generator(track, true)
    }

    fn retain_generator(&mut self, track: Traced<TrackRef>, table: bool) -> anyhow::Result<()> {
        if let Some(load) = self.tracks.get_mut(&track) {
            if table {
                load.tables += 1;
                return Ok(());
            }
            load.readers += 1;
            if load.data.full().is_none() && !self.start_track_load(track) {
                self.release_track(track);
                anyhow::bail!("cannot load complete track {}", track.item.0);
            }
            return Ok(());
        }
        let session = self
            .session(track.trace)
            .ok_or_else(|| anyhow::anyhow!("trace {} is not open", track.trace))?;
        anyhow::ensure!(
            session.capabilities().transactions,
            "transactions unsupported"
        );
        anyhow::ensure!(
            session.tracks().iter().any(|t| t.id == track.item),
            "unknown transaction track {}",
            track.item.0
        );
        let (request_id, data) = if let Some(generator) = self.resident_generator(track) {
            let loaded = LoadedTrack {
                track: track.item,
                generators: vec![generator],
            };
            (0, TrackData::Full(TrackLoadState::Ready(loaded), None))
        } else {
            self.queue_track_load(track, table)
                .ok_or_else(|| anyhow::anyhow!("cannot load track {}", track.item.0))?
        };
        self.tracks.insert(
            track,
            TrackLoad {
                tables: usize::from(table),
                readers: usize::from(!table),
                request_id,
                data,
            },
        );
        Ok(())
    }

    fn start_track_load(&mut self, track: Traced<TrackRef>) -> bool {
        let table_only = self.tracks[&track].readers == 0;
        let Some((request_id, data)) = self.queue_track_load(track, table_only) else {
            return false;
        };
        let load = self.tracks.get_mut(&track).expect("retained track");
        load.request_id = request_id;
        load.data = data;
        true
    }

    fn queue_track_load(
        &mut self,
        track: Traced<TrackRef>,
        table: bool,
    ) -> Option<(u64, TrackData)> {
        let slot = self.traces.get(track.trace)?;
        let session = slot.session()?.clone();
        let generation = slot.generation;
        let identity = slot.placement().is_identity();
        let request_id = self.next_track_request_id()?;
        if table
            && identity
            && let Some(loader) = session.transaction_loader(track.item)
        {
            self.requests.push(LoadRequest::Table {
                track,
                generation,
                request_id,
                loader,
            });
            return Some((request_id, TrackData::TableLoading));
        }
        let previous = self.tracks.get(&track).map(|load| &load.data);
        if matches!(previous, Some(TrackData::TableLoading)) {
            self.requests
                .retain(|r| !matches!(r, LoadRequest::Table {track: id,..} if *id == track));
        }
        let preview = previous
            .filter(|_| identity)
            .and_then(TrackData::preview)
            .cloned();
        self.requests.push(match &preview {
            Some(table) => LoadRequest::Upgrade {
                track,
                generation,
                request_id,
                preview: table.clone(),
            },
            None => LoadRequest::Trace(TraceRequest::Track {
                tag: track.trace,
                generation,
                request_id,
                session,
                track: track.item,
            }),
        });
        let data = TrackData::Full(TrackLoadState::Loading, preview);
        Some((request_id, data))
    }

    pub fn resident_rows(&self, trace: TraceId) -> impl Iterator<Item = ResidentRows<'_>> {
        self.tracks
            .keys()
            .filter(move |track| track.trace == trace)
            .filter_map(|&track| self.table_rows(track)?.ok())
            .map(|r| ResidentRows::Table(r))
            .chain(
                self.projections
                    .keys()
                    .filter_map(move |&(track, projection)| {
                        if track.trace != trace
                            || projection != TransactionProjection::Timeline
                            || self.table_rows(track).is_some_and(|rows| rows.is_ok())
                        {
                            return None;
                        }
                        Some(ResidentRows::Timeline(self.projected_generator(track)?))
                    }),
            )
    }

    #[must_use]
    pub fn resident_generator(&self, id: Traced<TrackRef>) -> Option<Arc<LoadedGenerator>> {
        self.tracks
            .iter()
            .filter(|(track, _)| track.trace == id.trace)
            .find_map(|(_, load)| match load.data.full() {
                Some(TrackLoadState::Ready(data)) => data
                    .generators
                    .iter()
                    .find(|g| g.generator() == id.item)
                    .cloned(),
                _ => None,
            })
    }

    fn next_track_request_id(&mut self) -> Option<u64> {
        let id = self.next_track_request;
        self.next_track_request = id.checked_add(1)?;
        Some(id)
    }

    #[must_use]
    pub fn track(&self, track: Traced<TrackRef>) -> Option<&TrackLoadState> {
        self.tracks.get(&track)?.data.full()
    }

    pub(crate) fn table_rows(
        &self,
        track: Traced<TrackRef>,
    ) -> Option<Result<&Arc<GeneratorRows>, &str>> {
        let data = &self.tracks.get(&track)?.data;
        if let Some(table) = data.preview() {
            return Some(Ok(table.rows()));
        }
        match data {
            TrackData::TableFailed(error) | TrackData::Full(TrackLoadState::Failed(error), _) => {
                Some(Err(error))
            }
            TrackData::Full(TrackLoadState::Ready(loaded), _) => Some(
                loaded
                    .generators
                    .iter()
                    .find(|g| g.generator() == track.item)
                    .and_then(|g| g.full())
                    .map(|g| g.rows())
                    .ok_or("missing generator"),
            ),
            _ => None,
        }
    }

    pub fn release_track(&mut self, track: Traced<TrackRef>) {
        self.release_generator(track, false);
    }

    pub(crate) fn release_table(&mut self, track: Traced<TrackRef>) {
        self.release_generator(track, true);
    }

    fn release_generator(&mut self, track: Traced<TrackRef>, table: bool) {
        let Some(load) = self.tracks.get_mut(&track) else {
            return;
        };
        if table {
            load.tables -= 1;
            if load.tables == 0
                && let TrackData::Full(_, preview) = &mut load.data
            {
                *preview = None;
            }
        } else {
            load.readers -= 1;
        }
        if load.tables == 0 && load.readers == 0 {
            self.tracks.remove(&track);
        } else if load.readers == 0
            && let TrackData::Full(_, Some(rows)) = &load.data
        {
            load.data = TrackData::TableReady(rows.clone());
        } else {
            return;
        }
        self.requests.retain(|request| match request {
            LoadRequest::Table { track: id, .. } | LoadRequest::Upgrade { track: id, .. } => {
                *id != track
            }
            LoadRequest::Trace(TraceRequest::Track { tag, track: id, .. }) => {
                *tag != track.trace || *id != track.item
            }
            _ => true,
        });
    }

    pub fn retry_track(&mut self, track: Traced<TrackRef>) -> bool {
        matches!(
            self.tracks.get(&track).map(|load| &load.data),
            Some(TrackData::TableFailed(_) | TrackData::Full(TrackLoadState::Failed(_), _))
        ) && self.start_track_load(track)
    }

    pub fn request_signal(&mut self, signal: Traced<SignalRef>) -> bool {
        let Some(slot) = self.traces.get(signal.trace) else {
            return false;
        };
        let generation = slot.generation;
        let Some(session) = slot.session().cloned() else {
            return false;
        };
        if !self.pending.insert(signal) {
            return false;
        }
        if let Some(LoadRequest::Trace(TraceRequest::Signals {
            tag: trace,
            signals,
            generation: g,
            ..
        })) = self.requests.last_mut()
            && (*trace, *g) == (signal.trace, generation)
        {
            signals.push(signal.item);
        } else {
            self.requests
                .push(LoadRequest::Trace(TraceRequest::Signals {
                    tag: signal.trace,
                    generation,
                    session,
                    signals: vec![signal.item],
                }));
        }
        true
    }

    #[must_use]
    pub fn is_pending(&self, signal: Traced<SignalRef>) -> bool {
        self.pending.contains(&signal)
    }

    fn current(&self, trace: TraceId, generation: u64) -> bool {
        self.traces
            .get(trace)
            .is_some_and(|slot| slot.generation == generation)
    }

    pub(crate) fn retain_queued_signals(
        &mut self,
        trace: TraceId,
        generation: u64,
        signals: &mut Vec<SignalRef>,
        wanted: &HashSet<Traced<SignalRef>>,
    ) -> bool {
        if !self.current(trace, generation) {
            return false;
        }
        signals.retain(|&signal| {
            let signal = Traced::new(trace, signal);
            if wanted.contains(&signal) {
                true
            } else {
                self.pending.remove(&signal);
                false
            }
        });
        !signals.is_empty()
    }

    pub(crate) fn wants_track_request(
        &self,
        trace: TraceId,
        generation: u64,
        request_id: u64,
        track: TrackRef,
    ) -> bool {
        self.current(trace, generation)
            && self
                .tracks
                .get(&Traced::new(trace, track))
                .is_some_and(|load| {
                    load.request_id == request_id
                        && matches!(
                            load.data,
                            TrackData::TableLoading | TrackData::Full(TrackLoadState::Loading, _)
                        )
                })
    }

    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn take_requests(&mut self) -> Vec<LoadRequest> {
        // Limit concurrent raw pages and keep excess requests cancellable
        // instead of occupying host workers with blocked jobs.
        const MAX_DECODES: usize = 2;
        self.requests
            .extract_if(.., |request| {
                let id = match request {
                    LoadRequest::PipelineSources { sources, .. } => sources[0].request_id,
                    LoadRequest::Record { source, .. } => source.request_id,
                    LoadRequest::Table { request_id, .. }
                    | LoadRequest::Upgrade { request_id, .. } => *request_id,
                    LoadRequest::Trace(TraceRequest::Track {
                        session,
                        tag,
                        track,
                        request_id,
                        ..
                    }) if session.remote_id().is_none()
                        && !self.clocks.is_clock_track(Traced::new(*tag, *track)) =>
                    {
                        *request_id
                    }
                    _ => return true,
                };
                self.decoding.len() < MAX_DECODES && self.decoding.insert(id)
            })
            .collect()
    }

    pub fn deliver(&mut self, result: LoadResult) -> Option<Delivered> {
        if let LoadResult::Track { request_id, .. } | LoadResult::Table { request_id, .. } = &result
        {
            self.decoding.remove(request_id);
        }
        match result {
            LoadResult::TransactionProjection(entries) => {
                self.decoding.remove(&entries.first()?.request_id);
                let mut changed = false;
                for entry in entries {
                    changed |= self.deliver_projection(entry);
                }
                changed.then_some(Delivered::Track { replaced: None })
            }
            LoadResult::Pipeline { .. }
            | LoadResult::Derived { .. }
            | LoadResult::Projection { .. }
            | LoadResult::ActivityBuilt { .. }
            | LoadResult::ActivityCounter { .. }
            | LoadResult::Activity { .. } => None,
            LoadResult::Table {
                track,
                generation,
                request_id,
                result,
            } => {
                if !self.wants_track_request(track.trace, generation, request_id, track.item) {
                    if let Ok(data) = result {
                        crate::background::retire(data);
                    }
                    return None;
                }
                let load = self.tracks.get_mut(&track)?;
                load.data = match result {
                    Ok(table) if table.rows().generator() == track.item => {
                        TrackData::TableReady(table)
                    }
                    Ok(_) => TrackData::TableFailed("table identity mismatch".into()),
                    Err(error) => TrackData::TableFailed(format!("{error:#}")),
                };
                Some(Delivered::Track { replaced: None })
            }
            LoadResult::Track {
                trace,
                generation,
                request_id,
                track,
                result,
            } => {
                if !self.wants_track_request(trace, generation, request_id, track) {
                    if let Ok(data) = result {
                        crate::background::retire(data);
                    }
                    return None;
                }
                let placement = self.traces.get(trace)?.placement();
                let state = match result.and_then(|mut loaded| {
                    placement.place_track(&mut loaded)?;
                    Ok(loaded)
                }) {
                    Ok(mut loaded) if loaded.track == track => {
                        for generator in &mut loaded.generators {
                            if let Some(resident) =
                                self.resident_generator(Traced::new(trace, generator.generator()))
                            {
                                *generator = resident;
                            }
                        }
                        TrackLoadState::Ready(loaded)
                    }
                    Ok(_) => TrackLoadState::Failed("track identity mismatch".into()),
                    Err(error) => TrackLoadState::Failed(format!("{error:#}")),
                };
                let track = Traced::new(trace, track);
                if self.clocks.is_clock_track(track) {
                    self.clocks.deliver(
                        track,
                        match &state {
                            TrackLoadState::Ready(t) => Ok(&t.generators),
                            TrackLoadState::Failed(e) => Err(e),
                            TrackLoadState::Loading => Err("not loaded"),
                        },
                    );
                }
                let load = self.tracks.get_mut(&track).expect("selected track");
                let TrackData::Full(current, preview) = &mut load.data else {
                    return None;
                };
                let replaced = if matches!(state, TrackLoadState::Ready(_)) {
                    preview.take().map(|table| table.rows().clone())
                } else {
                    None
                };
                *current = state;
                Some(Delivered::Track { replaced })
            }
            LoadResult::Signals {
                trace,
                generation,
                results,
            } => {
                if !self.current(trace, generation) {
                    return None;
                }
                let placement = self.traces.get(trace)?.placement();
                for (signal, _) in &results {
                    self.pending.remove(&Traced::new(trace, *signal));
                }
                let results = if placement.is_identity() {
                    results
                } else {
                    results
                        .into_iter()
                        .map(|(signal, result)| {
                            (signal, result.map(|h| placement.place_history(h)))
                        })
                        .collect()
                };
                for (id, history) in &results {
                    self.clocks
                        .deliver_signal(Traced::new(trace, *id), history.as_deref());
                }
                Some(Delivered::Signals(trace, results))
            }
            LoadResult::Sizes {
                trace,
                generation,
                result,
            } => {
                if !self.current(trace, generation) {
                    return None;
                }
                self.traces.get_mut(trace)?.sizes = Some(result.ok()?);
                Some(Delivered::Sizes)
            }
            LoadResult::Occupancy {
                generation,
                request,
                trace,
                sources,
                limits,
                result,
            } => {
                let outdated_refusal = result.is_err() && self.occupancy_limits != Some(limits);
                if let Err(error) = &result {
                    log::warn!("Occupancy unavailable: {error:#}");
                }
                let changed = generation == self.epoch
                    && self
                        .occupancies
                        .deliver(&OccupancyKey(trace, sources), request, result);
                if changed && outdated_refusal {
                    self.occupancies.retry_failed();
                }
                changed.then_some(Delivered::Summary)
            }
            LoadResult::TransactionIndex {
                generation,
                request,
                track,
                source,
                limits,
                result,
            } => {
                let outdated_refusal =
                    result.is_err() && self.transaction_index_limits != Some(limits);
                if let Err(error) = &result {
                    log::warn!("Transaction index unavailable: {error:#}");
                }
                let changed = generation == self.epoch
                    && self
                        .transaction_indexes
                        .deliver(&(track, source), request, result);
                if changed && outdated_refusal {
                    self.transaction_indexes.retry_failed();
                }
                changed.then_some(Delivered::Summary)
            }
            LoadResult::Summary {
                generation,
                request,
                signal,
                kind,
                history,
                result,
            } => (self.current(signal.trace, generation)
                && self
                    .summaries
                    .deliver(&(signal, kind, history), request, result))
            .then_some(Delivered::Summary),
            LoadResult::Integral {
                generation,
                request,
                history,
                reading,
                result,
            } => (generation == self.epoch
                && self.integrals.deliver(&(history, reading), request, result))
            .then_some(Delivered::Summary),
            LoadResult::StackTotal {
                generation,
                request,
                key,
                result,
            } => (generation == self.epoch && self.stack_totals.deliver(&key, request, result))
                .then_some(Delivered::Summary),
            LoadResult::GroupSummary {
                generation,
                request,
                key,
                result,
            } => (generation == self.epoch && self.group_summaries.deliver(&key, request, result))
                .then_some(Delivered::Summary),
            LoadResult::Opened {
                trace,
                generation,
                result,
            } => {
                if !self.current(trace, generation)
                    || !matches!(self.traces.get(trace)?.state(), SlotState::Loading)
                {
                    return None;
                }
                let installed = result
                    .and_then(|session| Ok((self.install(trace, Arc::clone(&session))?, session)));
                match installed {
                    Ok((refined, session)) => Some(Delivered::Opened {
                        trace,
                        result: Ok(session),
                        refined,
                    }),
                    Err(error) => {
                        let error = format!("{error:#}");
                        if self.is_loaded() {
                            self.traces.remove(trace);
                        } else {
                            self.traces.get_mut(trace)?.state = SlotState::Error(error.clone());
                        }
                        Some(Delivered::Opened {
                            trace,
                            result: Err(error),
                            refined: None,
                        })
                    }
                }
            }
        }
    }

    pub(crate) fn restore_markers(&mut self, mut markers: Vec<Marker>) {
        markers.sort_by_key(|m| m.time);
        self.markers.restore(markers);
    }

    #[must_use]
    pub fn reference(&self) -> Option<Reference> {
        self.reference
    }

    #[must_use]
    pub fn reference_time(&self) -> Option<u64> {
        match self.reference? {
            Reference::Time(t) => Some(t),
            Reference::Marker(id) => self.markers.iter().find(|m| m.id == id).map(|m| m.time),
        }
    }

    pub fn set_reference(&mut self, reference: Option<Reference>) -> bool {
        if let Some(Reference::Marker(id)) = reference
            && !self.markers.iter().any(|m| m.id == id)
        {
            return false;
        }
        let changed = self.reference != reference;
        self.reference = reference;
        changed
    }

    fn detach_reference(&mut self, before: &[Marker]) -> Option<MarkerId> {
        let Some(Reference::Marker(id)) = self.reference else {
            return None;
        };
        if self.markers.iter().any(|m| m.id == id) {
            return None;
        }
        self.reference = before
            .iter()
            .find(|m| m.id == id)
            .map(|m| Reference::Time(m.time));
        Some(id)
    }

    fn reattach_reference(&mut self, id: MarkerId) {
        if let (Some(Reference::Time(t)), Some(m)) =
            (self.reference, self.markers.iter().find(|m| m.id == id))
            && m.time == t
        {
            self.reference = Some(Reference::Marker(id));
        }
    }

    #[must_use]
    pub fn markers(&self) -> &[Marker] {
        &self.markers
    }

    pub fn add_marker(&mut self, time: u64) -> Option<MarkerId> {
        let id = marker::free_id(&self.markers)?;
        self.set_marker(id, time).then_some(id)
    }

    pub fn set_marker(&mut self, id: MarkerId, time: u64) -> bool {
        if self.markers.iter().any(|m| m.id == id) {
            return self.move_marker(id, time);
        }
        if marker::at(&self.markers, time).is_some() {
            return false;
        }
        let ix = self.markers.partition_point(|m| m.time < time);
        self.markers.update(|markers| {
            markers.insert(
                ix,
                Marker {
                    id,
                    time,
                    label: None,
                },
            );
        })
    }

    pub fn move_marker(&mut self, id: MarkerId, time: u64) -> bool {
        let Some(ix) = self.markers.iter().position(|m| m.id == id) else {
            return false;
        };
        if self.markers[ix].time == time || marker::at(&self.markers, time).is_some() {
            return false;
        }
        self.markers.update(|markers| {
            let mut m = markers.remove(ix);
            m.time = time;
            let at = markers.partition_point(|n| n.time < time);
            markers.insert(at, m);
        })
    }

    pub fn remove_marker(&mut self, id: MarkerId) -> bool {
        let Some(ix) = self.markers.iter().position(|m| m.id == id) else {
            return false;
        };
        let removed = [self.markers[ix].clone()];
        let changed = self.markers.update(|markers| drop(markers.remove(ix)));
        self.detached = self.detach_reference(&removed).or(self.detached);
        changed
    }

    pub fn remove_all_markers(&mut self) -> bool {
        let before = self.markers.to_vec();
        let changed = self.markers.set(Vec::new());
        self.detached = self.detach_reference(&before).or(self.detached);
        changed
    }

    pub fn rename_marker(&mut self, id: MarkerId, name: &str) -> bool {
        let label = marker::clean_name(name);
        match self.markers.iter().position(|m| m.id == id) {
            Some(ix) => self.markers.update(|markers| markers[ix].label = label),
            None => false,
        }
    }

    pub(crate) fn take_edits(&mut self, history: &mut crate::history::History) {
        self.take_marker_edits(history);
        for (label, edit) in std::mem::take(&mut self.trace_edits) {
            history.record(crate::history::Edit::Traces(edit), Some(label));
        }
    }

    fn take_marker_edits(&mut self, history: &mut crate::history::History) {
        let attached = self.detached.take();
        let Some(before) = self.markers.take_before() else {
            return;
        };
        let renamed = |a: &[Marker], b: &[Marker]| {
            let mut diff = a.iter().zip(b).filter(|(x, y)| x != y);
            match (diff.next(), diff.next()) {
                (Some((x, y)), None) if (x.id, x.time) == (y.id, y.time) => Some(x.id),
                _ => None,
            }
        };
        let only = |a: &[Marker], b: &[Marker]| {
            a.iter()
                .find(|m| !b.iter().any(|n| n.id == m.id))
                .map(|m| m.id)
        };
        let moved = |a: &[Marker], b: &[Marker]| {
            let mut diff = a.iter().filter(|x| !b.contains(x));
            match (diff.next(), diff.next()) {
                (Some(x), None) => b
                    .iter()
                    .find(|y| y.id == x.id && y.label == x.label && y.time != x.time)
                    .map(|_| x.id),
                _ => None,
            }
        };
        let label = match (before.len(), self.markers.len()) {
            (b, a) if a == b + 1 => only(&self.markers, &before)
                .map_or_else(|| "Add marker".into(), |id| format!("Add marker {id}")),
            (b, a) if a + 1 == b => only(&before, &self.markers).map_or_else(
                || "Remove marker".into(),
                |id| format!("Remove marker {id}"),
            ),
            (_, 0) => "Remove all markers".into(),
            (b, a) if a == b => match (
                renamed(&before, &self.markers),
                moved(&before, &self.markers),
            ) {
                (Some(id), _) => format!("Rename marker {id}"),
                (None, Some(id)) => format!("Move marker {id}"),
                (None, None) => "Change markers".into(),
            },
            _ => "Change markers".into(),
        };
        history.record(
            crate::history::Edit::Markers {
                markers: before,
                attached,
            },
            Some(label),
        );
    }

    pub(crate) fn swap_markers(
        &mut self,
        markers: Vec<Marker>,
        attach: Option<MarkerId>,
    ) -> (Vec<Marker>, Option<MarkerId>) {
        let before = self.markers.swap(markers);
        if let Some(id) = attach {
            self.reattach_reference(id);
        }
        let detached = self.detach_reference(&before);
        (before, detached)
    }
}

pub enum ResidentRows<'a> {
    Table(&'a GeneratorRows),
    Timeline(&'a LoadedGenerator),
}

impl<'a> ResidentRows<'a> {
    #[must_use]
    pub fn generator(&self) -> TrackRef {
        match self {
            Self::Table(rows) => rows.generator(),
            Self::Timeline(g) => g.generator(),
        }
    }
    #[must_use]
    pub fn children(&self, id: TransactionRef) -> &'a [TransactionRef] {
        match self {
            Self::Table(rows) => rows.children(id),
            Self::Timeline(g) => g.children(id),
        }
    }
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Table(rows) => rows.transactions().len(),
            Self::Timeline(g) => g.len(),
        }
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[must_use]
    pub fn id(&self, i: usize) -> TransactionRef {
        match self {
            Self::Table(rows) => rows.transactions()[i].id,
            Self::Timeline(g) => g.header(i).id,
        }
    }
}
