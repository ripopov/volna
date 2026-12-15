//! Durable table declarations and immutable loaded row storage.

use crate::pipeline::TrackSource;
use crate::trace::{TraceId, Traced};
use std::sync::Arc;
use volna_trace::data::loaded_tracks::GeneratorRows;
use volna_trace::data::source::Lookup;
use volna_trace::data::transactions::TrackRef;
use volna_trace::data::{Hierarchy, SignalHistory, SignalRef, VarId};
use volna_trace::remote::memory::Reservation;

#[derive(Clone)]
pub(super) enum Rows {
    None,
    Generator(Arc<GeneratorRows>),
    Signals {
        histories: Vec<Arc<dyn SignalHistory>>,
        axis: Option<Arc<[u64]>>,
        axis_reservation: Option<Arc<Reservation>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalSource {
    pub trace: TraceId,
    pub path: Vec<String>,
    pub nth: Option<usize>,
    pub var: Option<VarId>,
    pub signal: Option<Traced<SignalRef>>,
    pub name: String,
}

impl SignalSource {
    pub fn resolved(hierarchy: &Hierarchy, var: Traced<VarId>) -> anyhow::Result<Self> {
        let declaration = hierarchy
            .get_var(var.item)
            .ok_or_else(|| anyhow::anyhow!("selected signal is missing"))?;
        let (path, nth) = hierarchy.var_path(var.item);
        Ok(Self {
            trace: var.trace,
            name: hierarchy.full_name(var.item),
            path,
            nth,
            var: Some(var.item),
            signal: Some(var.with(declaration.signal)),
        })
    }

    pub fn resolve(&mut self, hierarchy: &Hierarchy) -> bool {
        if let Lookup::Found(var) = hierarchy.find_var(&self.path, self.nth) {
            self.var = Some(var);
            self.signal = Some(Traced::new(self.trace, hierarchy.var(var).signal));
            self.name = hierarchy.full_name(var);
            true
        } else {
            self.var = None;
            self.signal = None;
            false
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TableSource {
    Statistics(std::sync::Arc<super::statistics::Statistics>),
    Generator(TrackSource),
    Signals(Vec<SignalSource>),
}

impl TableSource {
    pub fn traces(&self) -> impl Iterator<Item = TraceId> + '_ {
        let (generator, signals) = match self {
            Self::Statistics(_) => (None, &[][..]),
            Self::Generator(source) => (Some(source.trace()), &[][..]),
            Self::Signals(sources) => (None, sources.as_slice()),
        };
        generator.into_iter().chain(signals.iter().map(|s| s.trace))
    }

    #[must_use]
    pub fn generator_track(&self) -> Option<Traced<TrackRef>> {
        match self {
            Self::Generator(source) => source.track(),
            Self::Signals(_) | Self::Statistics(_) => None,
        }
    }

    pub fn generator(
        hierarchy: &Hierarchy,
        tracks: &[volna_trace::data::transactions::Track],
        track: Traced<TrackRef>,
    ) -> anyhow::Result<Self> {
        let declaration = tracks
            .iter()
            .find(|candidate| candidate.id == track.item)
            .ok_or_else(|| anyhow::anyhow!("selected transaction source is missing"))?;
        anyhow::ensure!(
            hierarchy.generators().iter().any(|g| g.track == track.item),
            "selected generator declaration is missing"
        );
        let path = declaration.path.clone();
        Ok(Self::Generator(TrackSource::Resolved { track, path }))
    }

    pub fn signals(doc: &crate::Document, vars: &[Traced<VarId>]) -> anyhow::Result<Self> {
        anyhow::ensure!(!vars.is_empty(), "Choose one generator, or only signals.");
        let mut sources = Vec::with_capacity(vars.len());
        for &var in vars {
            if !sources
                .iter()
                .any(|s: &SignalSource| (s.trace, s.var) == (var.trace, Some(var.item)))
            {
                let hierarchy = doc
                    .hierarchy(var.trace)
                    .ok_or_else(|| anyhow::anyhow!("trace {} is not open", var.trace))?;
                sources.push(SignalSource::resolved(hierarchy, var)?);
            }
        }
        Ok(Self::Signals(sources))
    }
}
