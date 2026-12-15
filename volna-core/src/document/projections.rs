//! Pipeline geometry and individual inspector records share the lifetime of their readers.

use anyhow::Context as _;
use volna_trace::session::ProjectionRequest;

use super::{
    Arc, Document, LoadRequest, LoadedGenerator, Traced, TrackLoadState, TrackRef,
    TransactionProjection, TransactionRef,
};

// All readers of a key share the first reader's choice until the last release.
// A full track can finish loading (or fail) independently of a projection.
pub(super) struct ProjectionLoad {
    readers: usize,
    source: ProjectionSource,
}

enum ProjectionSource {
    FullTrack,
    Local(LocalProjection),
}

pub(super) struct LocalProjection {
    reader: Arc<()>,
    pub(super) request_id: u64,
    pub(super) state: TrackLoadState,
}

impl ProjectionLoad {
    pub(super) fn local_mut(&mut self) -> Option<&mut LocalProjection> {
        match &mut self.source {
            ProjectionSource::FullTrack => None,
            ProjectionSource::Local(load) => Some(load),
        }
    }
}

impl Document {
    pub(crate) fn retain_pipeline(&mut self, track: Traced<TrackRef>) -> anyhow::Result<()> {
        self.retain_projection(track, TransactionProjection::Pipeline)
    }

    pub(crate) fn retain_record(
        &mut self,
        track: Traced<TrackRef>,
        id: TransactionRef,
    ) -> anyhow::Result<()> {
        self.retain_projection(track, TransactionProjection::Record(id))
    }

    fn retain_projection(
        &mut self,
        track: Traced<TrackRef>,
        projection: TransactionProjection,
    ) -> anyhow::Result<()> {
        let key = (track, projection);
        if let Some(load) = self.projections.get_mut(&key) {
            load.readers += 1;
            return Ok(());
        }
        let loader = self
            .session(track.trace)
            .and_then(|s| s.transaction_loader(track.item))
            .filter(|loader| {
                !matches!(self.track(track), Some(TrackLoadState::Ready(_)))
                    && loader.prefers_projection()
            });
        let source = if let Some(loader) = loader {
            let load = self
                .queue_projection(key, loader)
                .context("cannot load transaction projection")?;
            // A standalone inspector also needs the original ordinal and stage palette.
            if matches!(projection, TransactionProjection::Record(_))
                && let Err(error) = self.retain_pipeline(track)
            {
                self.cancel_projection(load.request_id);
                return Err(error);
            }
            ProjectionSource::Local(load)
        } else {
            self.retain_track(track)?;
            ProjectionSource::FullTrack
        };
        self.projections
            .insert(key, ProjectionLoad { readers: 1, source });
        Ok(())
    }

    fn local_projection(
        &self,
        track: Traced<TrackRef>,
        projection: TransactionProjection,
    ) -> Option<&LocalProjection> {
        match &self.projections.get(&(track, projection))?.source {
            ProjectionSource::FullTrack => None,
            ProjectionSource::Local(load) => Some(load),
        }
    }

    fn queue_projection(
        &mut self,
        (track, projection): (Traced<TrackRef>, TransactionProjection),
        loader: volna_trace::session::TransactionLoader,
    ) -> Option<LocalProjection> {
        let scale = self.traces.get(track.trace)?.placement().scale();
        let request_id = self.next_track_request_id()?;
        let load = LocalProjection {
            reader: Arc::new(()),
            request_id,
            state: TrackLoadState::Loading,
        };
        let source = ProjectionRequest::new(track.item, request_id, &load.reader);
        match projection {
            TransactionProjection::Record(id) => self.requests.push(LoadRequest::Record {
                id,
                trace: track.trace,
                source,
                loader,
                scale,
            }),
            TransactionProjection::Pipeline => {
                for request in &mut self.requests {
                    if let LoadRequest::PipelineSources {
                        trace,
                        sources,
                        scale: queued_scale,
                        ..
                    } = request
                        && *trace == track.trace
                        && *queued_scale == scale
                    {
                        sources.push(source);
                        return Some(load);
                    }
                }
                self.requests.push(LoadRequest::PipelineSources {
                    trace: track.trace,
                    sources: vec![source],
                    loader,
                    scale,
                });
            }
        }
        Some(load)
    }

    pub(super) fn reload_projection(
        &mut self,
        key: (Traced<TrackRef>, TransactionProjection),
    ) -> bool {
        let track = key.0;
        if self.local_projection(track, key.1).is_none() {
            return false;
        }
        let Some(loader) = self
            .session(track.trace)
            .and_then(|s| s.transaction_loader(track.item))
        else {
            return false;
        };
        let Some(next) = self.queue_projection(key, loader) else {
            return false;
        };
        let load = self
            .projections
            .get_mut(&key)
            .and_then(ProjectionLoad::local_mut)
            .expect("retained local projection");
        let old = load.request_id;
        *load = next;
        self.cancel_projection(old);
        true
    }

    fn cancel_projection(&mut self, id: u64) {
        self.requests.retain_mut(|request| match request {
            LoadRequest::Record { source, .. } => source.request_id != id,
            LoadRequest::PipelineSources { sources, .. } => {
                sources.retain(|source| source.request_id != id);
                !sources.is_empty()
            }
            _ => true,
        });
    }

    pub(super) fn deliver_projection(&mut self, entry: crate::session::ProjectionResult) -> bool {
        let Some(load) = self
            .projections
            .get_mut(&(entry.track, entry.projection))
            .and_then(ProjectionLoad::local_mut)
            .filter(|load| load.request_id == entry.request_id)
        else {
            if let Ok(data) = entry.result {
                crate::background::retire(data);
            }
            return false;
        };
        load.state = match entry.result {
            Ok(loaded) => TrackLoadState::Ready(loaded),
            Err(error) => TrackLoadState::Failed(format!("{error:#}")),
        };
        true
    }

    pub(crate) fn retry_pipeline(&mut self, track: Traced<TrackRef>) -> bool {
        self.retry_projection(track, TransactionProjection::Pipeline)
    }

    pub(crate) fn retry_record(&mut self, track: Traced<TrackRef>, id: TransactionRef) -> bool {
        self.retry_projection(track, TransactionProjection::Record(id))
    }

    fn retry_projection(
        &mut self,
        track: Traced<TrackRef>,
        projection: TransactionProjection,
    ) -> bool {
        let key = (track, projection);
        match self.local_projection(track, projection) {
            Some(load) => {
                matches!(load.state, TrackLoadState::Failed(_)) && self.reload_projection(key)
            }
            None => self.retry_track(track),
        }
    }

    pub(crate) fn release_pipeline(&mut self, track: Traced<TrackRef>) {
        self.release_projection(track, TransactionProjection::Pipeline);
    }

    pub(crate) fn release_record(&mut self, track: Traced<TrackRef>, id: TransactionRef) {
        self.release_projection(track, TransactionProjection::Record(id));
    }

    fn release_projection(&mut self, track: Traced<TrackRef>, projection: TransactionProjection) {
        let key = (track, projection);
        let std::collections::hash_map::Entry::Occupied(mut entry) = self.projections.entry(key)
        else {
            return;
        };
        entry.get_mut().readers -= 1;
        if entry.get().readers != 0 {
            return;
        }
        match entry.remove().source {
            ProjectionSource::FullTrack => self.release_track(track),
            ProjectionSource::Local(load) => {
                self.cancel_projection(load.request_id);
                if matches!(projection, TransactionProjection::Record(_)) {
                    self.release_pipeline(track);
                }
            }
        }
    }

    pub(crate) fn pipeline_track(&self, track: Traced<TrackRef>) -> Option<&TrackLoadState> {
        self.local_projection(track, TransactionProjection::Pipeline)
            .map(|l| &l.state)
            .or_else(|| self.track(track))
    }

    pub(crate) fn index_generator(&self, track: Traced<TrackRef>) -> Option<Arc<LoadedGenerator>> {
        self.resident_generator(track)
            .or_else(|| self.projected_generator(track).cloned())
    }

    pub(crate) fn has_pipeline_projection(&self, track: Traced<TrackRef>) -> bool {
        self.local_projection(track, TransactionProjection::Pipeline)
            .is_some()
    }

    pub(crate) fn projected_generator(
        &self,
        track: Traced<TrackRef>,
    ) -> Option<&Arc<LoadedGenerator>> {
        let TrackLoadState::Ready(loaded) = &self
            .local_projection(track, TransactionProjection::Pipeline)?
            .state
        else {
            return None;
        };
        loaded.generators.first()
    }

    pub(crate) fn record_state(
        &self,
        track: Traced<TrackRef>,
        id: TransactionRef,
    ) -> Option<&TrackLoadState> {
        let Some(detail) = self.local_projection(track, TransactionProjection::Record(id)) else {
            return self.track(track);
        };
        if let Some(state @ (TrackLoadState::Loading | TrackLoadState::Failed(_))) =
            self.pipeline_track(track)
        {
            return Some(state);
        }
        Some(&detail.state)
    }

    #[must_use]
    pub fn record_generator(
        &self,
        track: Traced<TrackRef>,
        id: TransactionRef,
    ) -> Option<Arc<LoadedGenerator>> {
        if let Some(TrackLoadState::Ready(loaded)) = self.record_state(track, id) {
            return loaded
                .generators
                .iter()
                .find(|g| g.generator() == track.item)
                .cloned();
        }
        self.resident_generator(track)
    }
}
