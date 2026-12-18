//! Shared table previews and complete transaction tracks.

use super::{
    Delivered, Document, LoadRequest, TraceId, TraceRequest, Traced, TransactionProjection,
};
use crate::data::loaded_tracks::{LoadedGenerator, LoadedTrack};
use std::sync::Arc;
use volna_trace::data::loaded_tracks::GeneratorRows;
use volna_trace::data::transactions::{TrackRef, TransactionRef};
use volna_trace::session::TablePreview;

pub(super) struct TrackLoad {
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

impl Document {
    pub(super) fn reload_tracks(&mut self, trace: TraceId) {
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

    pub(super) fn next_track_request_id(&mut self) -> Option<u64> {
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

    pub(super) fn deliver_table(
        &mut self,
        track: Traced<TrackRef>,
        generation: u64,
        request_id: u64,
        result: anyhow::Result<TablePreview>,
    ) -> Option<Delivered> {
        self.decoding.remove(&request_id);
        if !self.wants_track_request(track.trace, generation, request_id, track.item) {
            if let Ok(data) = result {
                crate::background::retire(data);
            }
            return None;
        }
        let load = self.tracks.get_mut(&track)?;
        load.data = match result {
            Ok(table) if table.rows().generator() == track.item => TrackData::TableReady(table),
            Ok(_) => TrackData::TableFailed("table identity mismatch".into()),
            Err(error) => TrackData::TableFailed(format!("{error:#}")),
        };
        Some(Delivered::Track { replaced: None })
    }

    pub(super) fn deliver_track(
        &mut self,
        track: Traced<TrackRef>,
        generation: u64,
        request_id: u64,
        result: anyhow::Result<LoadedTrack>,
    ) -> Option<Delivered> {
        self.decoding.remove(&request_id);
        let trace = track.trace;
        if !self.wants_track_request(trace, generation, request_id, track.item) {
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
            Ok(mut loaded) if loaded.track == track.item => {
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
