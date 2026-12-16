//! Viewer preparation of immutable raw transaction owners: stacking, palettes and
//! placement.

use super::admission::PackedIndices;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, OnceLock};
use volna_trace::data::loaded_tracks::{LoadedGenerator as RawGenerator, LoadedTrack as RawTrack};
use volna_trace::data::loaded_tracks::{LoadedRelation, TransactionLocation};
use volna_trace::data::pipeline::{Header, PipelineSource};
use volna_trace::data::transactions::{TrackRef, Transaction, TransactionRef, TransactionStage};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StageCensus {
    pub lanes: Vec<LaneCensus>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaneCensus {
    pub lane: String,
    pub stages: u64,
    pub names: Vec<NameCensus>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NameCensus {
    pub name: String,
    pub count: u64,
    pub position_sum: u64,
}

#[derive(Default)]
struct StageIndex<'a> {
    lanes: HashMap<&'a str, usize>,
    names: HashMap<(&'a str, &'a str), usize>,
    cursors: Vec<(u64, usize)>,
    touched: Vec<usize>,
}

impl StageCensus {
    async fn add<'a, F: std::future::Future<Output = ()>>(
        &mut self,
        stages: impl IntoIterator<Item = &'a TransactionStage>,
        repetitions: u64,
        index: &mut StageIndex<'a>,
        reservation: &mut Option<volna_trace::remote::memory::Reservation>,
        checkpoint: &mut impl FnMut() -> F,
    ) -> anyhow::Result<()> {
        let mut lane = 0;
        for stage in stages {
            checkpoint().await;
            if self.lanes.get(lane).is_none_or(|l| l.lane != stage.lane) {
                let entry = index.lanes.entry(&stage.lane);
                if let Some(r) = reservation
                    && matches!(entry, Entry::Vacant(_))
                {
                    r.grow_object("the generator view", 512 + stage.lane.len() as u64 * 4)?;
                }
                lane = *entry.or_insert_with(|| {
                    self.lanes.push(LaneCensus {
                        lane: stage.lane.to_string(),
                        stages: 0,
                        names: Vec::new(),
                    });
                    index.cursors.push((0, 0));
                    self.lanes.len() - 1
                });
            }
            let census = &mut self.lanes[lane];
            census.stages += repetitions;
            let (position, hint) = index.cursors[lane];
            if position == 0 {
                index.touched.push(lane);
            }
            let name = if census.names.get(hint).is_some_and(|n| n.name == stage.name) {
                hint
            } else {
                let entry = index.names.entry((&stage.lane, &stage.name));
                if let Some(r) = reservation
                    && matches!(entry, Entry::Vacant(_))
                {
                    r.grow_object("the generator view", 512 + stage.name.len() as u64 * 4)?;
                }
                *entry.or_insert_with(|| {
                    census.names.push(NameCensus {
                        name: stage.name.to_string(),
                        count: 0,
                        position_sum: 0,
                    });
                    census.names.len() - 1
                })
            };
            census.names[name].count += repetitions;
            census.names[name].position_sum += position * repetitions;
            index.cursors[lane] = (position + 1, name + 1);
        }
        for lane in index.touched.drain(..) {
            index.cursors[lane] = (0, 0);
        }
        Ok(())
    }

    fn bytes(&self) -> u64 {
        let mut bytes = (self.lanes.capacity() * std::mem::size_of::<LaneCensus>()) as u64;
        for lane in &self.lanes {
            bytes += lane.lane.capacity() as u64
                + (lane.names.capacity() * std::mem::size_of::<NameCensus>()) as u64;
            bytes += lane
                .names
                .iter()
                .map(|name| name.name.capacity() as u64)
                .sum::<u64>();
        }
        bytes
    }
}

#[derive(Debug)]
enum Source {
    Full(Arc<RawGenerator>),
    Projected(Box<PipelineSource>),
}

impl Source {
    fn full(&self) -> Option<&Arc<RawGenerator>> {
        match self {
            Self::Full(raw) => Some(raw),
            Self::Projected(_) => None,
        }
    }
    fn projection(&self) -> Option<&PipelineSource> {
        match self {
            Self::Full(_) => None,
            Self::Projected(p) => Some(p),
        }
    }
    fn len(&self) -> usize {
        match self {
            Self::Full(raw) => raw.transactions().len(),
            Self::Projected(p) => p.len(),
        }
    }
    fn header(&self, i: usize) -> Header {
        match self {
            Self::Full(raw) => Header::from(&raw.transactions()[i]),
            Self::Projected(p) => p.header(i),
        }
    }
    fn headers(&self) -> impl ExactSizeIterator<Item = Header> + DoubleEndedIterator + Clone {
        (0..self.len()).map(|i| self.header(i))
    }
}

#[derive(Debug)]
pub struct LoadedGenerator {
    source: Source,
    sub_rows: PackedIndices,
    points: Option<crate::data::points::PointIndex>,
    depth: usize,
    median_lifetime: u64,
    stages_exceed_owner: bool,
    stage_census: StageCensus,
    palette: crate::pipeline::palette::StagePalette,
    stage_order: Vec<OnceLock<Box<[usize]>>>,
    pub(crate) row_index: Option<crate::pipeline::occupancy::RowIndex>,
    reservation: Option<volna_trace::remote::memory::Reservation>,
}
impl LoadedGenerator {
    #[must_use]
    pub fn full(&self) -> Option<&Arc<RawGenerator>> {
        self.source.full()
    }
    #[must_use]
    pub fn generator(&self) -> TrackRef {
        match &self.source {
            Source::Full(raw) => raw.generator(),
            Source::Projected(p) => p.generator(),
        }
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.source.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[must_use]
    pub fn header(&self, i: usize) -> Header {
        self.source.header(i)
    }
    #[must_use]
    pub fn begin_bounds(&self) -> Option<(u64, u64)> {
        (!self.is_empty()).then(|| (self.header(0).begin, self.header(self.len() - 1).begin))
    }
    pub fn headers(&self) -> impl ExactSizeIterator<Item = Header> + DoubleEndedIterator + Clone {
        self.source.headers()
    }
    #[must_use]
    pub fn record(&self, i: usize) -> Cow<'_, Transaction> {
        match &self.source {
            Source::Full(raw) => Cow::Borrowed(&raw.transactions()[i]),
            Source::Projected(p) => Cow::Owned(p.record(i)),
        }
    }
    #[must_use]
    pub fn children(&self, id: TransactionRef) -> &[TransactionRef] {
        match &self.source {
            Source::Full(raw) => raw.children(id),
            Source::Projected(p) => p.children(id),
        }
    }
    pub fn relations_of(&self, id: TransactionRef) -> impl Iterator<Item = &LoadedRelation> {
        self.full()
            .into_iter()
            .flat_map(move |raw| raw.relations_of(id))
    }
    #[must_use]
    pub fn parent(&self, id: TransactionRef) -> Option<TransactionLocation> {
        match &self.source {
            Source::Full(raw) => raw.parent(id),
            Source::Projected(p) => p.parent(id).map(|transaction| TransactionLocation {
                transaction,
                generator: None,
            }),
        }
    }
    #[must_use]
    pub fn display_label<'a>(&'a self, tx: &'a Transaction) -> Option<&'a str> {
        match &self.source {
            Source::Full(raw) => raw.display_label(tx),
            Source::Projected(_) => {
                tx.attributes
                    .iter()
                    .find_map(|attr| match (&*attr.key, &attr.value) {
                        ("vtr.label", volna_trace::data::transactions::AttributeValue::Text(s)) => {
                            Some(s.as_str())
                        }
                        _ => None,
                    })
            }
        }
    }
    pub fn visit_window_ordinals(
        &self,
        start: u64,
        end: u64,
        mut visit: impl FnMut(usize, Header) -> bool,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(start <= end, "transaction window is reversed");
        match &self.source {
            Source::Full(raw) => raw.visit_window_ordinals(start, end, |i, tx| visit(i, tx.into())),
            Source::Projected(p) => Ok(p.visit_window(start, end, visit)),
        }
    }
    pub fn prepare(
        raw: Arc<RawGenerator>,
        budget: Option<&volna_trace::remote::memory::MemoryBudget>,
    ) -> anyhow::Result<Self> {
        prepare_synchronously(Self::prepare_with(raw, budget, || std::future::ready(())))
    }
    pub(crate) async fn prepare_with<F: std::future::Future<Output = ()>>(
        raw: Arc<RawGenerator>,
        budget: Option<&volna_trace::remote::memory::MemoryBudget>,
        checkpoint: impl FnMut() -> F,
    ) -> anyhow::Result<Self> {
        Self::prepare_rows(Source::Full(raw), budget, checkpoint).await
    }

    pub(crate) fn project(
        projection: PipelineSource,
        budget: Option<&volna_trace::remote::memory::MemoryBudget>,
    ) -> anyhow::Result<LoadedTrack> {
        let track = projection.generator();
        let generator = prepare_synchronously(Self::prepare_rows(
            Source::Projected(Box::new(projection)),
            budget,
            || std::future::ready(()),
        ))?;
        Ok(LoadedTrack {
            track,
            generators: vec![Arc::new(generator)],
        })
    }

    #[must_use]
    pub fn transaction_ordinal(&self, id: TransactionRef) -> Option<usize> {
        match &self.source {
            Source::Full(raw) => raw.transaction_ordinal(id),
            Source::Projected(p) => p.transaction_ordinal(id),
        }
    }

    #[must_use]
    pub fn transaction(&self, id: TransactionRef) -> Option<Cow<'_, Transaction>> {
        Some(self.record(self.transaction_ordinal(id)?))
    }

    pub(crate) fn pipeline_stage_times(
        &self,
        ordinal: usize,
    ) -> impl Iterator<Item = (&TransactionStage, u64, Option<u64>)> {
        let projected = self
            .source
            .projection()
            .into_iter()
            .flat_map(move |p| p.timings(ordinal));
        let full = self.full().into_iter().flat_map(move |raw| {
            raw.transactions()[ordinal]
                .stages
                .iter()
                .map(|stage| (stage, stage.begin, stage.end))
        });
        projected.chain(full)
    }

    pub(crate) fn pipeline_row(&self, ordinal: usize) -> Cow<'_, Transaction> {
        let mut tx = self.record(ordinal);
        if let Some(p) = self.source.projection() {
            tx.to_mut().stages = p.stages(ordinal).collect();
        }
        tx
    }

    async fn prepare_rows<F: std::future::Future<Output = ()>>(
        source: Source,
        budget: Option<&volna_trace::remote::memory::MemoryBudget>,
        mut checkpoint: impl FnMut() -> F,
    ) -> anyhow::Result<Self> {
        let transactions = source.full().map_or(&[][..], |raw| raw.transactions());
        let geometry = source.projection();
        let mut order_bytes = 0u64;
        for tx in transactions {
            checkpoint().await;
            order_bytes = order_bytes.saturating_add(
                (tx.stages.len() as u64).saturating_mul(std::mem::size_of::<usize>() as u64),
            );
        }
        let row_bytes = if geometry.is_some() {
            size_of::<usize>() as u64
        } else {
            128
        };
        let scratch = budget
            .filter(|_| geometry.is_some())
            .map(|b| b.reserve((source.len() as u64).saturating_mul(128 - row_bytes)))
            .transpose()?;
        let upper = (source.len() as u64)
            .saturating_mul(row_bytes)
            .saturating_add(256)
            .saturating_add(order_bytes);
        let mut reservation = budget
            .map(|b| b.reserve_object("the generator view", upper))
            .transpose()?;
        let points = crate::data::points::PointIndex::build(transactions, &mut checkpoint).await;
        let mut sub_rows = Vec::new();
        sub_rows.try_reserve_exact(source.len())?;
        let mut open = std::collections::BinaryHeap::new();
        let mut free = std::collections::BinaryHeap::new();
        let mut depth = 0usize;
        for tx in source.headers() {
            checkpoint().await;
            if points.is_some() {
                sub_rows.push(0);
                depth = 1;
                continue;
            }
            while let Some(&std::cmp::Reverse((end, point, row))) = open.peek() {
                if end > tx.begin || end == tx.begin && point {
                    break;
                }
                open.pop();
                free.push(std::cmp::Reverse(row));
            }
            let row = if let Some(std::cmp::Reverse(row)) = free.pop() {
                row
            } else {
                let row = depth;
                depth += 1;
                row
            };
            sub_rows.push(row);
            open.push(std::cmp::Reverse((tx.end, tx.begin == tx.end, row)));
        }
        let mut stage_census = StageCensus::default();
        let mut stages_exceed_owner = geometry.is_some_and(PipelineSource::exceeds_owner);
        let mut index = StageIndex::default();
        if let Some(geometry) = geometry {
            for (count, stages) in geometry.stage_sequences() {
                checkpoint().await;
                stage_census
                    .add(stages, count, &mut index, &mut reservation, &mut checkpoint)
                    .await?;
            }
        }
        for tx in transactions {
            checkpoint().await;
            if !stages_exceed_owner {
                stages_exceed_owner = tx
                    .stages
                    .iter()
                    .any(|s| s.begin < tx.begin || s.end.unwrap_or(tx.end) > tx.end);
            }
            stage_census
                .add(&tx.stages, 1, &mut index, &mut reservation, &mut checkpoint)
                .await?;
        }
        drop(index);
        let median_lifetime = {
            let mut lifetimes = Vec::with_capacity(source.len());
            for tx in source.headers() {
                checkpoint().await;
                lifetimes.push(tx.end - tx.begin);
            }
            let mid = lifetimes.len() / 2;
            if lifetimes.is_empty() {
                0
            } else {
                *lifetimes.select_nth_unstable(mid).1
            }
        };

        let palette =
            crate::pipeline::palette::StagePalette::from_censuses(std::iter::once(&stage_census));
        let mut stage_order = Vec::new();
        // Only the transaction inspector needs lane order. Reserve its eventual
        // storage now so opening a detail view cannot exceed the track budget.
        if geometry.is_none() {
            stage_order.resize_with(source.len(), OnceLock::new);
        }
        drop(open);
        drop(free);
        let sub_rows = PackedIndices::from_rows(sub_rows, depth);
        let bytes = points
            .as_ref()
            .map_or(0, crate::data::points::PointIndex::bytes)
            + palette.resident_bytes()
            + (stage_order.capacity() * std::mem::size_of::<OnceLock<Box<[usize]>>>()) as u64
            + order_bytes
            + sub_rows.bytes() as u64
            + stage_census.bytes();
        if let Some(r) = &mut reservation {
            anyhow::ensure!(
                bytes <= r.bytes(),
                "generator view allocation exceeded admission"
            );
            r.shrink(r.bytes() - bytes)?;
        }
        drop(scratch);
        let mut generator = Self {
            source,
            sub_rows,
            points,
            depth,
            median_lifetime,
            stages_exceed_owner,
            stage_census,
            palette,
            stage_order,
            row_index: None,
            reservation,
        };
        generator.row_index =
            crate::pipeline::occupancy::RowIndex::build(&generator, budget, &mut checkpoint).await;
        Ok(generator)
    }
    pub(crate) fn scale_times(&mut self, scale: u64) -> anyhow::Result<()> {
        anyhow::ensure!(scale > 0, "timeline scale must be positive");
        let raw = self
            .full()
            .ok_or_else(|| anyhow::anyhow!("pipeline projection is already scaled"))?;
        let budget = raw.memory_budget().or_else(|| {
            self.reservation
                .as_ref()
                .map(volna_trace::remote::memory::Reservation::budget)
        });
        let reservation = budget
            .as_ref()
            .map(|b| b.reserve_object("the placed generator", raw.resident_bytes()))
            .transpose()?;
        let mut transactions = raw.transactions().to_vec();
        let mut relations = raw.relations().to_vec();
        let time = |t: &mut u64| -> anyhow::Result<()> {
            *t = t
                .checked_mul(scale)
                .ok_or_else(|| anyhow::anyhow!("transaction time exceeds the session timeline"))?;
            Ok(())
        };
        let attributes = |attrs: &mut volna_trace::data::transactions::Attributes| {
            for (key, value) in attrs {
                scale_attribute(key, value, scale);
            }
        };
        for tx in &mut transactions {
            time(&mut tx.begin)?;
            time(&mut tx.end)?;
            for a in tx.attributes_mut() {
                scale_attribute(&a.key, &mut a.value, scale);
            }
            for event in &mut tx.events {
                time(&mut event.time)?;
                attributes(&mut event.attributes);
            }
            for stage in &mut tx.stages {
                time(&mut stage.begin)?;
                if let Some(end) = &mut stage.end {
                    time(end)?;
                }
                attributes(&mut stage.attributes);
            }
        }
        for relation in &mut relations {
            attributes(&mut relation.relation.attributes);
        }

        let mut scaled = raw.with_placed_records(transactions, relations)?;
        if let Some(reservation) = reservation {
            scaled.set_reservation(reservation)?;
        }
        self.source = Source::Full(Arc::new(scaled));
        self.median_lifetime = self.median_lifetime.saturating_mul(scale);
        if let Some(index) = &mut self.row_index {
            index.scale_times(scale);
        }
        Ok(())
    }
    pub fn new(
        generator: TrackRef,
        transactions: Vec<Transaction>,
        parents: HashMap<TransactionRef, TransactionLocation>,
        relations: Vec<LoadedRelation>,
    ) -> anyhow::Result<Self> {
        Self::prepare(
            Arc::new(RawGenerator::new(
                generator,
                transactions,
                parents,
                relations,
                Default::default(),
            )?),
            None,
        )
    }
    #[must_use]
    pub fn sub_row(&self, ordinal: usize) -> usize {
        if ordinal < self.len() {
            self.sub_rows.get(ordinal)
        } else {
            0
        }
    }

    #[must_use]
    pub fn points(&self) -> Option<&crate::data::points::PointIndex> {
        self.points.as_ref()
    }

    #[must_use]
    pub fn depth(&self) -> usize {
        self.depth
    }

    #[must_use]
    pub fn median_lifetime(&self) -> u64 {
        self.median_lifetime
    }

    #[must_use]
    pub fn palette(&self) -> &crate::pipeline::palette::StagePalette {
        &self.palette
    }
    #[must_use]
    pub(crate) fn stage_order(&self, ordinal: usize) -> &[usize] {
        let Some(order) = self.stage_order.get(ordinal) else {
            return &[];
        };
        order.get_or_init(|| {
            let stages = &self.full().unwrap().transactions()[ordinal].stages;
            let mut lanes = HashMap::new();
            for stage in stages {
                let rank = lanes.len() + 1;
                lanes.entry(stage.lane.as_str()).or_insert(rank);
            }
            let mut order: Vec<_> = (0..stages.len()).collect();
            let primary = self.palette.primary_lane();
            order.sort_unstable_by_key(|&i| {
                let lane = stages[i].lane.as_str();
                (if lane == primary { 0 } else { lanes[lane] }, i)
            });
            order.into_boxed_slice()
        })
    }
    #[must_use]
    pub fn stage_census(&self) -> &StageCensus {
        &self.stage_census
    }

    #[must_use]
    pub(crate) fn stages_exceed_owner(&self) -> bool {
        self.stages_exceed_owner
    }
}
#[derive(Clone, Debug)]
pub struct LoadedTrack {
    pub track: TrackRef,
    pub generators: Vec<Arc<LoadedGenerator>>,
}
impl LoadedTrack {
    pub fn prepare(
        raw: RawTrack,
        budget: Option<&volna_trace::remote::memory::MemoryBudget>,
    ) -> anyhow::Result<Self> {
        prepare_synchronously(Self::prepare_with(raw, budget, || std::future::ready(())))
    }
    pub(crate) async fn prepare_with<F: std::future::Future<Output = ()>>(
        raw: RawTrack,
        budget: Option<&volna_trace::remote::memory::MemoryBudget>,
        mut checkpoint: impl FnMut() -> F,
    ) -> anyhow::Result<Self> {
        let mut generators = Vec::with_capacity(raw.generators.len());
        for g in raw.generators {
            generators.push(Arc::new(
                LoadedGenerator::prepare_with(g, budget, &mut checkpoint).await?,
            ));
        }
        Ok(Self {
            track: raw.track,
            generators,
        })
    }
}
fn prepare_synchronously<T>(work: impl std::future::Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    match std::future::Future::poll(
        work.as_mut(),
        &mut std::task::Context::from_waker(std::task::Waker::noop()),
    ) {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => unreachable!("blocking preparation never yields"),
    }
}

fn scale_attribute(
    key: &str,
    value: &mut volna_trace::data::transactions::AttributeValue,
    scale: u64,
) {
    use volna_trace::data::transactions::AttributeValue;
    match value {
        AttributeValue::Time(t) => *t = t.saturating_mul(scale),
        AttributeValue::U64(t) if key == crate::clock::PERIOD_ATTRIBUTE => {
            *t = t.saturating_mul(scale);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use volna_trace::data::transactions::{SpanKind, Status};
    fn tx(id: u64, begin: u64, end: u64) -> Transaction {
        Transaction {
            id: TransactionRef(id),
            generator: TrackRef(1),
            begin,
            end,
            status: Status::Ok,
            kind: SpanKind::Producer,
            parent: None,
            attributes: Default::default(),
            events: vec![],
            stages: vec![],
        }
    }

    #[test]
    fn stage_census_counts_lanes_names_and_positions_in_any_order() {
        let stage = |id, name: &str, lane: &str| TransactionStage {
            id: TransactionRef(id),
            generator: None,
            name: name.into(),
            lane: lane.into(),
            begin: 0,
            end: Some(1),
            attributes: vec![],
        };
        let mut a = tx(0, 0, 4);
        a.stages = vec![
            stage(100, "F", ""),
            stage(101, "s", "x"),
            stage(102, "E", ""),
            stage(103, "W", ""),
        ];
        let mut b = tx(1, 1, 5);
        b.stages = vec![
            stage(104, "F", ""),
            stage(105, "W", ""),
            stage(106, "E", ""),
        ];
        let loaded = LoadedGenerator::new(TrackRef(1), vec![a, b], HashMap::new(), vec![]).unwrap();
        let census = loaded.stage_census();
        let lanes: Vec<_> = census
            .lanes
            .iter()
            .map(|l| (l.lane.as_str(), l.stages))
            .collect();
        assert_eq!(lanes, [("", 6), ("x", 1)]);
        let names: Vec<_> = census.lanes[0]
            .names
            .iter()
            .map(|n| (n.name.as_str(), n.count, n.position_sum))
            .collect();
        assert_eq!(names, [("F", 2, 0), ("E", 2, 3), ("W", 2, 3)]);
        assert_eq!(census.lanes[1].names[0].position_sum, 0);
    }

    #[test]
    fn records_at_one_instant_stack() {
        let records = vec![tx(1, 5, 5), tx(2, 5, 5), tx(3, 5, 9), tx(4, 6, 6)];
        let loaded = LoadedGenerator::new(TrackRef(1), records, HashMap::new(), vec![]).unwrap();
        let rows: Vec<usize> = (0..4).map(|i| loaded.sub_row(i)).collect();
        assert_eq!(rows, [0, 1, 2, 0]);
    }

    #[test]
    fn unrepresentable_placement_keeps_the_source_and_indexes_unchanged() {
        let mut record = tx(1, 1, 3);
        record.stages.push(TransactionStage {
            id: TransactionRef(2),
            generator: None,
            name: "outlier".into(),
            lane: "0".into(),
            begin: u64::MAX,
            end: Some(u64::MAX),
            attributes: vec![],
        });
        let mut prepared =
            LoadedGenerator::new(TrackRef(1), vec![record], HashMap::new(), vec![]).unwrap();
        let source = prepared.full().unwrap().clone();
        assert!(prepared.scale_times(2).is_err());
        assert!(Arc::ptr_eq(prepared.full().unwrap(), &source));
        assert_eq!(prepared.full().unwrap().transactions()[0].begin, 1);
        assert_eq!(prepared.median_lifetime(), 2);
        assert!(prepared.row_index.is_some());
    }

    #[test]
    fn stacking_boundaries_and_median_match_a_scan() {
        let mut records = vec![tx(0, 0, 400)];
        for id in 1..300 {
            let begin = (id * 37) % 250;
            records.push(tx(id, begin, begin + (id * 13) % 40));
        }
        let loaded = LoadedGenerator::new(TrackRef(1), records, HashMap::new(), vec![]).unwrap();
        let txs = loaded.full().unwrap().transactions();
        let mut deepest = 0;
        for (i, a) in txs.iter().enumerate() {
            let open = txs
                .iter()
                .filter(|b| b.begin <= a.begin && a.begin < b.end.max(b.begin + 1))
                .count();
            deepest = deepest.max(open);
            for (j, b) in txs.iter().enumerate().skip(i + 1) {
                if loaded.sub_row(i) == loaded.sub_row(j) {
                    let end = |t: &Transaction| t.end.max(t.begin + 1);
                    assert!(end(a) <= b.begin || end(b) <= a.begin, "{a:?} {b:?}");
                }
            }
        }
        assert!(loaded.depth() <= deepest);
        assert!(
            txs.iter()
                .enumerate()
                .all(|(i, _)| loaded.sub_row(i) < loaded.depth())
        );
        let mut lifetimes: Vec<_> = txs.iter().map(|t| t.end - t.begin).collect();
        lifetimes.sort_unstable();
        assert_eq!(loaded.median_lifetime(), lifetimes[lifetimes.len() / 2]);
        let mut bounds: Vec<u64> = txs.iter().flat_map(|t| [t.begin, t.end]).collect();
        bounds.sort_unstable();
        bounds.dedup();
        for time in 0..420 {
            assert_eq!(
                loaded.full().unwrap().next_boundary(time),
                bounds.iter().copied().find(|b| *b > time),
                "next after {time}"
            );
            assert_eq!(
                loaded.full().unwrap().prev_boundary(time),
                bounds.iter().copied().rev().find(|b| *b < time),
                "prev before {time}"
            );
        }
        let mut ordinals = vec![];
        loaded
            .visit_window_ordinals(100, 120, |ordinal, tx| {
                assert_eq!(Header::from(&txs[ordinal]), tx);
                ordinals.push(ordinal);
                true
            })
            .unwrap();
        assert!(!ordinals.is_empty());
        let empty = LoadedGenerator::new(TrackRef(1), vec![], HashMap::new(), vec![]).unwrap();
        assert_eq!((empty.depth(), empty.median_lifetime()), (0, 0));
        assert_eq!(empty.full().unwrap().next_boundary(0), None);
        assert_eq!(empty.full().unwrap().prev_boundary(5), None);
    }
    #[test]
    fn preparation_yields_shares_raw_storage_and_charges_only_its_owners() {
        use std::future::{Future, poll_fn};
        use std::task::{Context, Poll, Waker};
        let raw = Arc::new(
            RawGenerator::new(
                TrackRef(1),
                (0..5000).map(|id| tx(id, id * 10, id * 10 + 5)).collect(),
                HashMap::new(),
                vec![],
                Default::default(),
            )
            .unwrap(),
        );
        let budget = volna_trace::remote::memory::MemoryBudget::new(4 << 20);
        let credits = std::cell::Cell::new(0);
        let checkpoint = || {
            poll_fn(|_| {
                if credits.get() == 0 {
                    credits.set(128);
                    Poll::Pending
                } else {
                    credits.set(credits.get() - 1);
                    Poll::Ready(())
                }
            })
        };
        let mut work = std::pin::pin!(LoadedGenerator::prepare_with(
            raw.clone(),
            Some(&budget),
            checkpoint
        ));
        let mut polls = 0;
        let mut prepared = loop {
            polls += 1;
            match work.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Pending => {}
                Poll::Ready(result) => break result.unwrap(),
            }
        };
        assert!(polls > 100, "viewer analysis stays cooperative");
        assert!(
            Arc::ptr_eq(prepared.full().unwrap(), &raw),
            "identity placement shares raw records"
        );
        assert!(budget.used() > 0);
        let original = raw.transactions().to_vec();
        prepared.scale_times(1000).unwrap();
        assert_eq!(raw.transactions(), original);
        assert_eq!(prepared.full().unwrap().transactions()[3].begin, 30_000);
        assert_eq!(prepared.full().unwrap().next_boundary(30_000), Some(35_000));
        assert_eq!(prepared.median_lifetime(), 5000);
        drop(prepared);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn refused_or_dropped_preparation_releases_private_admission() {
        use std::future::{Future, poll_fn};
        use std::task::{Context, Poll, Waker};
        let raw = Arc::new(
            RawGenerator::new(
                TrackRef(1),
                (0..5000).map(|id| tx(id, id, id + 5)).collect(),
                HashMap::new(),
                vec![],
                Default::default(),
            )
            .unwrap(),
        );
        let budget = volna_trace::remote::memory::MemoryBudget::new(0);
        assert!(LoadedGenerator::prepare(raw.clone(), Some(&budget)).is_err());
        assert_eq!(budget.used(), 0);
        budget.set_limit(4 << 20);
        let steps = std::cell::Cell::new(0);
        let checkpoint = || {
            poll_fn(|_| {
                steps.set(steps.get() + 1);
                if steps.get() > 5100 {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
        };
        let mut work = Box::pin(LoadedGenerator::prepare_with(
            raw,
            Some(&budget),
            checkpoint,
        ));
        assert!(matches!(
            work.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        assert!(
            budget.used() > 0,
            "private preparation was admitted before allocation"
        );
        drop(work);
        assert_eq!(budget.used(), 0);
    }
}
