//! Viewer work: raw trace loads and client-side analysis, tagged by document generation.

use crate::trace::{TraceId, Traced};
use std::sync::Arc;
use volna_trace::data::SignalRef;
use volna_trace::remote::memory::MemoryBudget;
use volna_trace::session::{
    LoadRequest as TraceRequest, LoadResult as TraceResult, OpenSpec, Session, SignalLoads,
    TablePreview,
};

pub enum LoadRequest {
    Table {
        track: Traced<volna_trace::data::transactions::TrackRef>,
        generation: u64,
        request_id: u64,
        loader: volna_trace::session::TableLoader,
    },
    Upgrade {
        track: Traced<volna_trace::data::transactions::TrackRef>,
        generation: u64,
        request_id: u64,
        preview: TablePreview,
    },
    Derived {
        key: crate::computed::Key,
        request: u64,
        sources: Vec<Arc<dyn volna_trace::data::SignalHistory>>,
        budget: MemoryBudget,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    },
    Occupancy {
        generation: u64,
        request: u64,
        trace: TraceId,
        sources: Vec<Arc<crate::data::loaded_tracks::LoadedGenerator>>,
        budget: MemoryBudget,
    },
    TransactionIndex {
        generation: u64,
        request: u64,
        track: Traced<volna_trace::data::transactions::TrackRef>,
        source: Arc<crate::data::loaded_tracks::LoadedGenerator>,
        occupancy: Arc<crate::data::occupancy::Occupancy>,
        budget: MemoryBudget,
    },
    Trace(TraceRequest<TraceId>),
    Projection {
        request: u64,
        source: Arc<dyn volna_trace::data::SignalHistory>,
        slice: crate::data::projection::BitSlice,
        budget: volna_trace::remote::memory::MemoryBudget,
    },
    Open {
        trace: TraceId,
        generation: u64,
        spec: OpenSpec,
    },
    Sizes {
        trace: TraceId,
        generation: u64,
        session: Arc<dyn Session>,
    },
    ActivityCounter {
        trace: TraceId,
        generation: u64,
        session: Arc<dyn Session>,
        budget: volna_trace::remote::memory::MemoryBudget,
    },
    Activity {
        trace: TraceId,
        generation: u64,
        window: (u64, u64),
        index: Arc<volna_trace::data::ActivityIndex>,
        counter: Arc<crate::data::ActivityCounter>,
        budget: volna_trace::remote::memory::MemoryBudget,
    },
    Summary {
        generation: u64,
        request: u64,
        signal: Traced<SignalRef>,
        history: Arc<dyn volna_trace::data::SignalHistory>,
        kind: crate::data::NumericKind,
        budget: volna_trace::remote::memory::MemoryBudget,
    },
    GroupSummary {
        generation: u64,
        request: u64,
        members: Vec<Arc<dyn volna_trace::data::SignalHistory>>,
        range: (u64, u64),
        budget: volna_trace::remote::memory::MemoryBudget,
    },
    Integral {
        generation: u64,
        request: u64,
        history: Arc<dyn volna_trace::data::SignalHistory>,
        reading: crate::wave::stack::Reading,
        budget: volna_trace::remote::memory::MemoryBudget,
    },
    StackTotal {
        generation: u64,
        request: u64,
        layers: Vec<crate::wave::stack::Layer>,
        range: (u64, u64),
        budget: volna_trace::remote::memory::MemoryBudget,
    },
}

impl LoadRequest {
    #[must_use]
    pub fn remote_id(&self) -> Option<u64> {
        match self {
            Self::Trace(request) => request.remote_id(),
            Self::Table { .. }
            | Self::Upgrade { .. }
            | Self::Derived { .. }
            | Self::Occupancy { .. }
            | Self::TransactionIndex { .. }
            | Self::Projection { .. }
            | Self::Open { .. }
            | Self::Sizes { .. }
            | Self::ActivityCounter { .. }
            | Self::Activity { .. }
            | Self::Summary { .. }
            | Self::GroupSummary { .. }
            | Self::Integral { .. }
            | Self::StackTotal { .. } => None,
        }
    }

    #[must_use]
    pub fn fail(self, error: anyhow::Error) -> LoadResult {
        match self {
            Self::Table {
                track,
                generation,
                request_id,
                ..
            } => LoadResult::Table {
                track,
                generation,
                request_id,
                result: Err(error),
            },
            Self::Upgrade {
                track,
                generation,
                request_id,
                ..
            } => LoadResult::Track {
                trace: track.trace,
                track: track.item,
                generation,
                request_id,
                result: Err(error),
            },
            Self::Derived { key, request, .. } => LoadResult::Derived {
                key: Box::new(key),
                request,
                result: Err(error),
            },
            Self::Trace(request) => LoadResult::from_trace(request.fail(error), None),
            Self::Occupancy {
                generation,
                request,
                trace,
                sources,
                budget,
            } => LoadResult::Occupancy {
                generation,
                request,
                trace,
                sources: sources.iter().map(|s| Arc::as_ptr(s) as usize).collect(),
                limits: (budget.limit(), budget.object_limit()),
                result: Err(error),
            },
            Self::TransactionIndex {
                generation,
                request,
                track,
                source,
                budget,
                ..
            } => LoadResult::TransactionIndex {
                generation,
                request,
                track,
                source: Arc::as_ptr(&source) as usize,
                limits: (budget.limit(), budget.object_limit()),
                result: Err(error),
            },
            Self::Projection { request, .. } => LoadResult::Projection {
                request,
                result: Err(error),
            },
            Self::Open {
                trace, generation, ..
            } => LoadResult::Opened {
                trace,
                generation,
                result: Err(error),
            },
            Self::Sizes {
                trace, generation, ..
            } => LoadResult::Sizes {
                trace,
                generation,
                result: Err(error),
            },
            Self::ActivityCounter {
                trace, generation, ..
            } => LoadResult::ActivityCounter {
                trace,
                generation,
                result: Err(error),
            },
            Self::Activity {
                trace,
                generation,
                window,
                ..
            } => LoadResult::Activity {
                trace,
                generation,
                window,
                result: Err(error),
            },
            Self::Summary {
                generation,
                request,
                signal,
                history,
                kind,
                ..
            } => LoadResult::Summary {
                generation,
                request,
                signal,
                kind,
                history: crate::wave::analog::history_identity(&history),
                result: Err(error),
            },
            Self::GroupSummary {
                generation,
                request,
                members,
                ..
            } => LoadResult::GroupSummary {
                generation,
                request,
                key: crate::wave::group::key(&members),
                result: Err(error),
            },
            Self::Integral {
                generation,
                request,
                history,
                reading,
                ..
            } => LoadResult::Integral {
                generation,
                request,
                history: crate::wave::analog::history_identity(&history),
                reading,
                result: Err(error),
            },
            Self::StackTotal {
                generation,
                request,
                layers,
                ..
            } => LoadResult::StackTotal {
                generation,
                request,
                key: crate::wave::stack::key(&layers),
                result: Err(error),
            },
        }
    }

    pub fn perform(self) -> LoadResult {
        match self {
            Self::Table {
                track,
                generation,
                request_id,
                loader,
            } => LoadResult::Table {
                track,
                generation,
                request_id,
                result: loader.load(),
            },
            Self::Upgrade {
                track,
                generation,
                request_id,
                preview,
            } => LoadResult::Track {
                trace: track.trace,
                track: track.item,
                generation,
                request_id,
                result: preview.upgrade().and_then(|raw| {
                    crate::data::loaded_tracks::LoadedTrack::prepare(
                        raw,
                        preview.rows().memory_budget().as_ref(),
                    )
                }),
            },
            Self::Derived {
                key,
                request,
                sources,
                budget,
                cancelled,
            } => {
                let result = key.build(&sources, &budget, &cancelled);
                LoadResult::Derived {
                    key: Box::new(key),
                    request,
                    result,
                }
            }
            Self::Occupancy {
                generation,
                request,
                trace,
                sources,
                budget,
            } => LoadResult::Occupancy {
                generation,
                request,
                trace,
                sources: sources.iter().map(|s| Arc::as_ptr(s) as usize).collect(),
                limits: (budget.limit(), budget.object_limit()),
                result: crate::data::occupancy::Occupancy::build_sources(&sources, &budget)
                    .map(Arc::new),
            },
            Self::TransactionIndex {
                generation,
                request,
                track,
                source,
                occupancy,
                budget,
            } => {
                let identity = Arc::as_ptr(&source) as usize;
                let limits = (budget.limit(), budget.object_limit());
                LoadResult::TransactionIndex {
                    generation,
                    request,
                    track,
                    source: identity,
                    limits,
                    result: crate::data::transaction_index::TransactionIndex::with_occupancy(
                        source,
                        occupancy,
                        Some(&budget),
                    )
                    .map(Arc::new),
                }
            }
            Self::Trace(request) => {
                let budget = match &request {
                    TraceRequest::Track { session, .. } => session.memory_budget(),
                    _ => None,
                };
                LoadResult::from_trace(request.perform(), budget.as_ref())
            }
            Self::Projection {
                request,
                source,
                slice,
                budget,
            } => LoadResult::Projection {
                request,
                result: crate::data::projection::ProjectedHistory::build(source, slice, &budget)
                    .map(|h| Arc::new(h) as Arc<dyn volna_trace::data::SignalHistory>),
            },
            LoadRequest::Open {
                trace,
                generation,
                spec,
            } => LoadResult::Opened {
                trace,
                generation,
                result: spec.open(),
            },
            LoadRequest::Sizes {
                trace,
                generation,
                session,
            } => LoadResult::Sizes {
                trace,
                generation,
                result: Ok(Arc::new(volna_trace::data::ScopeSizes::count(
                    session.hierarchy(),
                ))),
            },
            LoadRequest::ActivityCounter {
                trace,
                generation,
                session,
                budget,
            } => LoadResult::ActivityCounter {
                trace,
                generation,
                result: crate::data::ActivityCounter::build(session.hierarchy(), &budget)
                    .map(Arc::new),
            },
            LoadRequest::Activity {
                trace,
                generation,
                window,
                index,
                counter,
                budget,
            } => LoadResult::Activity {
                trace,
                generation,
                window,
                result: crate::data::ActivityCounts::classify(&index, &counter, window, &budget)
                    .map(Arc::new),
            },
            LoadRequest::Summary {
                generation,
                request,
                signal,
                history,
                kind,
                budget,
            } => LoadResult::Summary {
                generation,
                request,
                signal,
                kind,
                history: crate::wave::analog::history_identity(&history),
                result: crate::wave::analog::AnalogSummary::build(&history, kind, &budget)
                    .map(Arc::new),
            },
            LoadRequest::GroupSummary {
                generation,
                request,
                members,
                range,
                budget,
            } => {
                let key = crate::wave::group::key(&members);
                let summary = crate::wave::group::GroupSummary::build(&members, range, &budget);
                LoadResult::GroupSummary {
                    generation,
                    request,
                    key,
                    result: summary.map(Arc::new),
                }
            }
            LoadRequest::Integral {
                generation,
                request,
                history,
                reading,
                budget,
            } => LoadResult::Integral {
                generation,
                request,
                history: crate::wave::analog::history_identity(&history),
                reading,
                result: crate::wave::stack::IntegralSummary::build(&history, reading, &budget)
                    .map(Arc::new),
            },
            LoadRequest::StackTotal {
                generation,
                request,
                layers,
                range,
                budget,
            } => {
                let key = crate::wave::stack::key(&layers);
                let summary = crate::wave::stack::TotalSummary::build(&layers, range, &budget);
                LoadResult::StackTotal {
                    generation,
                    request,
                    key,
                    result: summary.map(Arc::new),
                }
            }
        }
    }
}

pub enum LoadResult {
    Table {
        track: Traced<volna_trace::data::transactions::TrackRef>,
        generation: u64,
        request_id: u64,
        result: anyhow::Result<TablePreview>,
    },
    Derived {
        key: Box<crate::computed::Key>,
        request: u64,
        result: anyhow::Result<crate::computed::DerivedOutput>,
    },
    Occupancy {
        generation: u64,
        request: u64,
        trace: TraceId,
        sources: Vec<usize>,
        limits: (u64, u64),
        result: anyhow::Result<Arc<crate::data::occupancy::Occupancy>>,
    },
    TransactionIndex {
        generation: u64,
        request: u64,
        track: Traced<volna_trace::data::transactions::TrackRef>,
        source: usize,
        limits: (u64, u64),
        result: anyhow::Result<Arc<crate::data::transaction_index::TransactionIndex>>,
    },
    Projection {
        request: u64,
        result: anyhow::Result<Arc<dyn volna_trace::data::SignalHistory>>,
    },
    ActivityBuilt {
        trace: TraceId,
        generation: u64,
        result: anyhow::Result<()>,
    },
    Track {
        trace: TraceId,
        generation: u64,
        request_id: u64,
        track: volna_trace::data::transactions::TrackRef,
        result: anyhow::Result<crate::data::loaded_tracks::LoadedTrack>,
    },
    Signals {
        trace: TraceId,
        generation: u64,
        results: SignalLoads,
    },
    Opened {
        trace: TraceId,
        generation: u64,
        result: anyhow::Result<Arc<dyn Session>>,
    },
    Sizes {
        trace: TraceId,
        generation: u64,
        result: anyhow::Result<Arc<volna_trace::data::ScopeSizes>>,
    },
    ActivityCounter {
        trace: TraceId,
        generation: u64,
        result: anyhow::Result<Arc<crate::data::ActivityCounter>>,
    },
    Activity {
        trace: TraceId,
        generation: u64,
        window: (u64, u64),
        result: anyhow::Result<Arc<crate::data::ActivityCounts>>,
    },
    Summary {
        generation: u64,
        request: u64,
        signal: Traced<SignalRef>,
        kind: crate::data::NumericKind,
        history: usize,
        result: anyhow::Result<Arc<crate::wave::analog::AnalogSummary>>,
    },
    GroupSummary {
        generation: u64,
        request: u64,
        key: Vec<usize>,
        result: anyhow::Result<Arc<crate::wave::group::GroupSummary>>,
    },
    Integral {
        generation: u64,
        request: u64,
        history: usize,
        reading: crate::wave::stack::Reading,
        result: anyhow::Result<Arc<crate::wave::stack::IntegralSummary>>,
    },
    StackTotal {
        generation: u64,
        request: u64,
        key: crate::wave::stack::Key,
        result: anyhow::Result<Arc<crate::wave::stack::TotalSummary>>,
    },
}

impl LoadResult {
    pub(crate) fn from_trace(raw: TraceResult<TraceId>, budget: Option<&MemoryBudget>) -> Self {
        match raw {
            TraceResult::Opened {
                tag,
                generation,
                result,
            } => LoadResult::Opened {
                trace: tag,
                generation,
                result,
            },
            TraceResult::Signals {
                tag,
                generation,
                results,
            } => LoadResult::Signals {
                trace: tag,
                generation,
                results,
            },
            TraceResult::Track {
                tag,
                generation,
                request_id,
                track,
                result,
            } => LoadResult::Track {
                trace: tag,
                generation,
                request_id,
                track,
                result: result
                    .and_then(|raw| crate::data::loaded_tracks::LoadedTrack::prepare(raw, budget)),
            },
            TraceResult::ActivityBuilt {
                tag,
                generation,
                result,
            } => LoadResult::ActivityBuilt {
                trace: tag,
                generation,
                result,
            },
        }
    }
}
