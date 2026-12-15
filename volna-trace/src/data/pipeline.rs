//! Local pipeline projection. Owner labels and stage geometry are sufficient
//! for navigation. Tables and inspectors request their own detail projections.

use anyhow::{Context, Result};
use rayon::prelude::*;
use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::{
    loaded_tracks::{LoadBudget, LoadedGenerator, TransactionLocation},
    transactions::{
        AttributeValue, DEFAULT_LANE, TrackRef, Transaction, TransactionAttribute, TransactionRef,
        TransactionStage,
    },
    vtr_source::{LocalReader, ProjectionRequest},
    vtr_values::record_label,
};
use crate::remote::memory::MemoryBudget;

const ROWS_PER_GROUP: usize = 128;

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
struct Shape {
    id_high: u32,
    name: u32,
    lane: Option<u32>,
    generator: Option<TrackRef>,
    begin: u64,
    end: Option<u64>,
}

#[derive(Debug)]
struct StageInstance {
    shape: u32,
    id_low: u32,
}

#[derive(Debug, Default)]
pub struct StageGeometry {
    ranges: Vec<Range<u32>>,
    shapes: Vec<TransactionStage>,
    instances: Vec<StageInstance>,
    stage_bounds: Vec<(u64, u64)>,
    event_owners: Vec<(u64, TransactionRef)>,
    exceeds_owner: bool,
}

impl StageGeometry {
    fn id(&self, instance: &StageInstance) -> u64 {
        self.shapes[instance.shape as usize].id.0 | u64::from(instance.id_low)
    }

    /// The owner index handles ordinary IDs. For stage IDs, prune groups
    /// before inspecting their compact instances instead of indexing every stage twice.
    #[must_use]
    pub fn activity_ordinal(&self, owners: &LoadedGenerator, id: TransactionRef) -> Option<usize> {
        if let Ok(i) = self
            .event_owners
            .binary_search_by_key(&id.0, |event| event.0)
        {
            return owners.transaction_ordinal(self.event_owners[i].1);
        }
        for (group, &(min, max)) in self.stage_bounds.iter().enumerate() {
            if !(min..=max).contains(&id.0) {
                continue;
            }
            let start = group * ROWS_PER_GROUP;
            for row in start..(start + ROWS_PER_GROUP).min(self.ranges.len()) {
                if self.ranges[row]
                    .clone()
                    .any(|i| self.id(&self.instances[i as usize]) == id.0)
                {
                    return Some(row);
                }
            }
        }
        None
    }

    #[must_use]
    pub fn exceeds_owner(&self) -> bool {
        self.exceeds_owner
    }

    pub fn templates(&self, ordinal: usize) -> impl ExactSizeIterator<Item = &TransactionStage> {
        self.ranges[ordinal]
            .clone()
            .map(|i| &self.shapes[self.instances[i as usize].shape as usize])
    }

    pub fn timings(
        &self,
        ordinal: usize,
        start: u64,
    ) -> impl ExactSizeIterator<Item = (&TransactionStage, u64, Option<u64>)> {
        self.templates(ordinal).map(move |template| {
            // Stages can precede their owner. Modular deltas preserve the entire tick range.
            let begin = start.wrapping_add(template.begin);
            let end = template.end.map(|delta| start.wrapping_add(delta));
            (template, begin, end)
        })
    }

    pub fn stages(
        &self,
        ordinal: usize,
        start: u64,
    ) -> impl ExactSizeIterator<Item = TransactionStage> + '_ {
        self.timings(ordinal, start)
            .zip(self.ranges[ordinal].clone())
            .map(move |((template, begin, end), i)| TransactionStage {
                id: TransactionRef(self.id(&self.instances[i as usize])),
                begin,
                end,
                ..template.clone()
            })
    }
}

struct PendingOwner {
    id: TransactionRef,
    begin: u64,
    end: u64,
    status: vtr::Status,
    kind: vtr::SpanKind,
    parent: Option<TransactionRef>,
    attributes: Arc<Vec<TransactionAttribute>>,
    stages: Vec<StageInstance>,
}

struct Builder<'a> {
    reader: &'a LocalReader,
    request: &'a ProjectionRequest,
    scale: u64,
    budget: LoadBudget,
    geometry: StageGeometry,
    shapes: HashMap<Shape, u32>,
    labels: HashMap<Option<String>, Arc<Vec<TransactionAttribute>>>,
    rows: Vec<PendingOwner>,
    has_located: bool,
}

impl<'a> Builder<'a> {
    fn new(
        reader: &'a LocalReader,
        request: &'a ProjectionRequest,
        scale: u64,
        budget: Option<&MemoryBudget>,
    ) -> Result<Self> {
        request.check_active()?;
        Ok(Self {
            reader,
            request,
            scale,
            budget: LoadBudget::new(budget, None)?,
            geometry: StageGeometry::default(),
            shapes: HashMap::new(),
            labels: HashMap::new(),
            rows: Vec::new(),
            has_located: false,
        })
    }

    fn time(&self, tick: u64) -> Result<u64> {
        tick.checked_mul(self.scale)
            .context("pipeline time exceeds the session timeline")
    }

    fn shape(&mut self, shape: Shape) -> Result<u32> {
        if let Some(&code) = self.shapes.get(&shape) {
            return Ok(code);
        }
        let code = u32::try_from(self.shapes.len())?;
        let name = self.reader.string(shape.name)?;
        let lane = shape
            .lane
            .map(|id| self.reader.string(id))
            .transpose()?
            .filter(|lane| !lane.is_empty())
            .unwrap_or(DEFAULT_LANE);
        self.budget.charge(
            (size_of::<TransactionStage>() + 2 * size_of::<Shape>() + name.len() + lane.len())
                as u64,
        )?;
        self.geometry.shapes.push(TransactionStage {
            // Nearby stages usually share the high half of the 64-bit record ID.
            id: TransactionRef(u64::from(shape.id_high) << 32),
            generator: shape.generator,
            name: name.into(),
            lane: lane.into(),
            begin: shape.begin,
            end: shape.end,
            attributes: vec![],
        });
        self.shapes.insert(shape, code);
        Ok(code)
    }

    fn push(&mut self, record: &vtr::Record) -> Result<()> {
        self.request.check_active()?;
        // The final transaction and index cover the smaller pending owner.
        // Reserve overlapping buffers separately when packing the sorted rows.
        self.budget.charge(
            (size_of::<Transaction>()
                + size_of::<Range<u32>>()
                + 2 * size_of::<(TransactionRef, usize, TrackRef)>()
                + record.events().len() * size_of::<(u64, TransactionRef)>()
                + record.stages().len() * size_of::<StageInstance>()) as u64,
        )?;
        self.has_located |= !record.child_blocks().is_empty();
        self.geometry.event_owners.extend(
            record
                .events()
                .iter()
                .map(|event| (event.id, TransactionRef(record.id()))),
        );
        let start = self.time(record.begin())?;
        let mut budget = self.budget.decoding();
        let label = record_label(
            self.reader,
            record.attributes(),
            record.payload(),
            &mut budget,
        )?;
        let attributes = if let Some(attrs) = self.labels.get(&label) {
            drop(label);
            budget.settle(0)?;
            attrs.clone()
        } else {
            budget.settle(
                (size_of::<TransactionAttribute>() + 96 + label.as_ref().map_or(0, |s| s.len() * 2))
                    as u64,
            )?;
            let attrs = Arc::new(
                label
                    .iter()
                    .map(|text| TransactionAttribute {
                        key: "vtr.label".into(),
                        value: AttributeValue::Text(text.clone()),
                    })
                    .collect::<Vec<_>>(),
            );
            self.labels.insert(label, attrs.clone());
            attrs
        };
        let mut stages = Vec::with_capacity(record.stages().len());
        for stage in record.stages() {
            let begin = self.time(stage.begin)?;
            let code = self.shape(Shape {
                id_high: (stage.id >> 32) as u32,
                name: stage.name,
                lane: Some(stage.lane),
                generator: None,
                begin: begin.wrapping_sub(start),
                end: stage
                    .end
                    .map(|end| self.time(end).map(|t| t.wrapping_sub(start)))
                    .transpose()?,
            })?;
            stages.push(StageInstance {
                shape: code,
                id_low: stage.id as u32,
            });
        }
        self.rows.push(PendingOwner {
            id: TransactionRef(record.id()),
            begin: start,
            end: self.time(record.end())?,
            status: record.status(),
            kind: record.span_kind(),
            parent: record.parent().map(TransactionRef),
            attributes,
            stages,
        });
        Ok(())
    }

    fn add_located(&mut self, row: usize, stage: &vtr::Record) -> Result<()> {
        self.request.check_active()?;
        let source = stage.generator().context("missing stage source")?;
        let start = self.rows[row].begin;
        self.budget.charge(size_of::<StageInstance>() as u64)?;
        let shape = self.shape(Shape {
            id_high: (stage.id() >> 32) as u32,
            name: self.reader.node(vtr::NodeId(source))?.name,
            lane: None,
            generator: Some(TrackRef(source)),
            begin: self.time(stage.begin())?.wrapping_sub(start),
            end: Some(self.time(stage.end())?.wrapping_sub(start)),
        })?;
        self.rows[row].stages.push(StageInstance {
            shape,
            id_low: stage.id() as u32,
        });
        Ok(())
    }

    fn pack(&mut self, budget: Option<&MemoryBudget>) -> Result<()> {
        let geometry = &mut self.geometry;
        let count = self.rows.iter().map(|row| row.stages.len()).sum::<usize>();
        u32::try_from(count).context("too many stages in pipeline")?;
        let _scratch = budget
            .map(|b| b.reserve((count * size_of::<StageInstance>()) as u64))
            .transpose()?;
        geometry.instances.try_reserve_exact(count)?;
        geometry.ranges.try_reserve_exact(self.rows.len())?;
        geometry
            .event_owners
            .par_sort_unstable_by_key(|event| event.0);
        geometry.event_owners.shrink_to_fit();
        for owner in &mut self.rows {
            let mut row = std::mem::take(&mut owner.stages);
            let first = geometry.instances.len() as u32;
            row.sort_unstable_by_key(|instance| {
                let shape = &geometry.shapes[instance.shape as usize];
                (owner.begin.wrapping_add(shape.begin), geometry.id(instance))
            });
            if geometry.ranges.len().is_multiple_of(ROWS_PER_GROUP) {
                geometry.stage_bounds.push((u64::MAX, 0));
            }
            for instance in &row {
                let id = geometry.id(instance);
                let bounds = geometry.stage_bounds.last_mut().expect("group started");
                bounds.0 = bounds.0.min(id);
                bounds.1 = bounds.1.max(id);
                let stage = &geometry.shapes[instance.shape as usize];
                geometry.exceeds_owner |= owner.begin.wrapping_add(stage.begin) < owner.begin
                    || stage
                        .end
                        .is_some_and(|delta| owner.begin.wrapping_add(delta) > owner.end);
            }
            geometry.instances.extend(row);
            geometry.ranges.push(first..geometry.instances.len() as u32);
        }
        Ok(())
    }

    fn finish(mut self, budget: Option<&MemoryBudget>) -> Result<(LoadedGenerator, StageGeometry)> {
        self.request.check_active()?;
        self.rows
            .par_sort_unstable_by_key(|tx| (tx.begin, tx.end, tx.id.0));
        self.pack(budget)?;
        let scratch = budget
            .map(|b| b.reserve((self.rows.capacity() * size_of::<PendingOwner>()) as u64))
            .transpose()?;
        let transactions: Vec<_> = self
            .rows
            .into_iter()
            .map(|row| Transaction {
                generator: self.request.track,
                id: row.id,
                begin: row.begin,
                end: row.end,
                status: row.status,
                kind: row.kind,
                parent: row.parent,
                attributes: row.attributes,
                events: vec![],
                stages: vec![],
            })
            .collect();
        drop(scratch);
        let parents = transactions
            .iter()
            .filter_map(|tx| {
                tx.parent.map(|id| {
                    (
                        tx.id,
                        TransactionLocation {
                            transaction: id,
                            generator: None,
                        },
                    )
                })
            })
            .collect();
        let mut generator = LoadedGenerator::new(
            self.request.track,
            transactions,
            parents,
            vec![],
            HashMap::new(),
        )?;
        self.request.check_active()?;
        self.geometry.shapes.shrink_to_fit();
        let labels = self
            .labels
            .keys()
            .map(|name| {
                size_of::<TransactionAttribute>() + 64 + name.as_ref().map_or(0, String::len)
            })
            .sum::<usize>();
        let stage_names = self
            .geometry
            .shapes
            .iter()
            .map(|s| s.name.len() + s.lane.len())
            .sum::<usize>();
        let storage = labels
            + stage_names
            + self.geometry.stage_bounds.capacity() * size_of::<(u64, u64)>()
            + self.geometry.event_owners.capacity() * size_of::<(u64, TransactionRef)>()
            + self.geometry.shapes.capacity() * size_of::<TransactionStage>()
            + self.geometry.ranges.capacity() * size_of::<Range<u32>>()
            + self.geometry.instances.capacity() * size_of::<StageInstance>();
        if let Some(r) = self
            .budget
            .finish(generator.index_storage().saturating_add(storage as u64))?
        {
            generator.set_reservation(r)?;
        }
        Ok((generator, self.geometry))
    }
}

pub type PipelineSource = (LoadedGenerator, StageGeometry);

// Each source can fail admission independently, even when panels share a scan.
fn read_owners<'a>(
    reader: &'a LocalReader,
    requests: &'a [ProjectionRequest],
    scale: u64,
    budget: Option<&MemoryBudget>,
) -> Result<Vec<Result<Builder<'a>>>> {
    let mut by_id = HashMap::new();
    let builders: Vec<_> = requests
        .iter()
        .enumerate()
        .map(|(i, request)| {
            let builder = Builder::new(reader, request, scale, budget);
            if builder.is_ok() {
                by_id.insert(request.track.0, i);
            }
            Mutex::new(builder)
        })
        .collect();
    let blocks: Vec<_> = reader
        .transaction_blocks_for(by_id.keys().copied())
        .collect();
    if !blocks.is_empty() {
        // Bound both parallelism and decompression scratch independently of the
        // host thread count. A large page is scanned alone, under the same budget.
        let page = blocks
            .iter()
            .map(vtr::trace::TransactionBlock::max_page_bytes)
            .max()
            .unwrap()
            .max(1);
        let scratch_limit = budget.map_or(16 << 20, |b| {
            b.limit().saturating_sub(b.used()).min(16 << 20) as usize
        });
        let workers = (scratch_limit / page)
            .clamp(1, 8)
            .min(rayon::current_num_threads())
            .min(blocks.len());
        let _scratch = budget
            .map(|b| b.reserve((workers * page) as u64))
            .transpose()?;
        let pending = AtomicUsize::new(by_id.len());
        blocks
            .par_chunks(blocks.len().div_ceil(workers))
            .try_for_each(|chunk| -> Result<()> {
                for block in chunk {
                    if pending.load(Ordering::Relaxed) == 0 {
                        break;
                    }
                    block.visit(|record| {
                        let index = by_id[&record.generator().expect("owner generator")];
                        let mut builder = builders[index].lock().expect("pipeline builder");
                        if let Ok(active) = &mut *builder
                            && let Err(error) = active.push(&record)
                        {
                            *builder = Err(error);
                            return pending.fetch_sub(1, Ordering::Relaxed) > 1;
                        }
                        true
                    })?;
                }
                Ok(())
            })?;
    }
    Ok(builders
        .into_iter()
        .map(|b| b.into_inner().expect("pipeline builder"))
        .collect())
}

// Located stages belong to resources, not the instruction generator. Route them
// by parent before sorting, while all source row offsets are still stable.
fn read_stages(
    reader: &LocalReader,
    builders: &mut [Result<Builder<'_>>],
    budget: Option<&MemoryBudget>,
) -> Result<()> {
    let sources = builders.iter().enumerate().filter_map(|(i, slot)| {
        let b = slot.as_ref().ok()?;
        b.has_located.then_some((i, b))
    });
    let mut pending = sources.clone().count();
    let count = sources.clone().map(|(_, b)| b.rows.len()).sum::<usize>();
    if count == 0 {
        return Ok(());
    }
    let _scratch = budget
        .map(|b| b.reserve((count * 2 * size_of::<(TransactionRef, u32, u32)>()) as u64))
        .transpose()?;
    let mut parents = HashMap::new();
    parents.try_reserve(count)?;
    for (source, builder) in sources {
        let source = u32::try_from(source)?;
        u32::try_from(builder.rows.len())?;
        parents.extend(
            builder
                .rows
                .iter()
                .enumerate()
                .map(|(i, tx)| (tx.id.0, (source, i as u32))),
        );
    }
    reader.records(
        vtr::RecordQuery {
            kind: Some(vtr::RecordKind::Stage),
            ..Default::default()
        },
        |stage| {
            if let Some(&(source, row)) = stage.parent().and_then(|id| parents.get(&id))
                && let Ok(builder) = &mut builders[source as usize]
                && let Err(error) = builder.add_located(row as usize, &stage)
            {
                builders[source as usize] = Err(error);
                pending -= 1;
                return pending > 0;
            }
            true
        },
    )?;
    Ok(())
}

pub(super) fn project(
    reader: &LocalReader,
    requests: &[ProjectionRequest],
    scale: u64,
    budget: Option<&MemoryBudget>,
) -> Vec<Result<PipelineSource>> {
    // Allow roughly 512 bytes per pending owner, including its stages and
    // indexes. These estimates guide batching only. Admission uses actual sizes.
    const WORKSPACE: u64 = 640 << 20;
    let mut results: Vec<Result<PipelineSource>> = Vec::with_capacity(requests.len());
    let mut remaining = requests;
    while !remaining.is_empty() {
        // Earlier batches still hold their reservations until delivery.
        for (request, result) in requests.iter().zip(&mut results) {
            if result.is_ok()
                && let Err(error) = request.check_active()
            {
                *result = Err(error);
            }
        }
        let workspace = budget.map_or(WORKSPACE, |b| {
            b.limit().saturating_sub(b.used()).min(WORKSPACE)
        });
        let target_rows = workspace / 512;
        let mut rows = 0u64;
        let mut count = 0;
        for request in remaining {
            if !request.is_active() {
                count += 1;
                continue;
            }
            let estimate = reader
                .transaction_blocks(request.track.0)
                .map(|b| b.estimated_rows())
                .fold(0, u64::saturating_add);
            if count > 0 && rows.saturating_add(estimate) > target_rows {
                break;
            }
            rows = rows.saturating_add(estimate);
            count += 1;
        }
        let (batch, rest) = remaining.split_at(count);
        remaining = rest;
        let sources = read_owners(reader, batch, scale, budget).and_then(|mut builders| {
            read_stages(reader, &mut builders, budget)?;
            Ok(builders)
        });
        match sources {
            Ok(builders) => results.par_extend(
                builders
                    .into_par_iter()
                    .map(|b| b.and_then(|builder| builder.finish(budget))),
            ),
            Err(error) => results.extend(batch.iter().map(|_| Err(anyhow::anyhow!("{error:#}")))),
        }
    }
    results
}
