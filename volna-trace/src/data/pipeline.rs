//! Local pipeline projection. Owner labels and stage geometry are sufficient
//! for navigation. Tables and inspectors request their own detail projections.

mod owners;
use anyhow::{Context, Result};
pub use owners::Header;
use owners::Owners;
use rayon::prelude::*;
use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::{
    loaded_tracks::LoadBudget,
    transactions::{
        AttributeValue, DEFAULT_LANE, TrackRef, Transaction, TransactionAttribute,
        TransactionAttributes, TransactionRef, TransactionStage,
    },
    vtr_source::{LocalReader, ProjectionRequest},
    vtr_values::record_label,
};
use crate::remote::memory::{MemoryBudget, Reservation};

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

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
struct StageInstance {
    shape: u32,
    id_delta: u32,
}

#[derive(Debug, Default)]
pub struct PipelineSource {
    track: u32,
    owners: Owners,
    labels: Vec<TransactionAttributes>,
    parents: HashMap<TransactionRef, TransactionRef>,
    children: HashMap<TransactionRef, Vec<TransactionRef>>,
    reservation: Option<crate::remote::memory::Reservation>,
    shapes: Vec<TransactionStage>,
    instances: Vec<StageInstance>,
    stage_bounds: Vec<(u64, u64)>,
    event_owners: Vec<(u64, TransactionRef)>,
    exceeds_owner: bool,
}

impl PipelineSource {
    #[must_use]
    pub fn generator(&self) -> TrackRef {
        TrackRef(self.track)
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.owners.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[must_use]
    pub fn header(&self, i: usize) -> Header {
        self.owners.header(i)
    }
    pub fn children(&self, id: TransactionRef) -> &[TransactionRef] {
        self.children.get(&id).map_or(&[], Vec::as_slice)
    }
    #[must_use]
    pub fn parent(&self, id: TransactionRef) -> Option<TransactionRef> {
        self.parents.get(&id).copied()
    }
    pub fn visit_window(
        &self,
        start: u64,
        end: u64,
        visit: impl FnMut(usize, Header) -> bool,
    ) -> bool {
        self.owners.visit(start, end, visit)
    }
    #[must_use]
    pub fn record(&self, i: usize) -> Transaction {
        let h = self.header(i);
        let d = self.owners.description(i);
        Transaction {
            generator: self.generator(),
            id: h.id,
            begin: h.begin,
            end: h.end,
            status: h.status,
            kind: d.kind,
            parent: self.parent(h.id),
            attributes: self.labels[d.label as usize].clone(),
            events: vec![],
            stages: vec![],
        }
    }
    fn range(&self, i: usize) -> Range<u32> {
        self.owners.description(i).stages.clone()
    }

    fn id(&self, owner: TransactionRef, instance: StageInstance) -> u64 {
        self.shapes[instance.shape as usize].id.0
            | u64::from((owner.0 as u32).wrapping_add(instance.id_delta))
    }

    /// The owner index handles ordinary IDs. For stage IDs, prune groups
    /// before inspecting their compact instances instead of indexing every stage twice.
    #[must_use]
    pub fn transaction_ordinal(&self, id: TransactionRef) -> Option<usize> {
        if let Some(i) = self.owners.ordinal(id) {
            return Some(i);
        }
        if let Ok(i) = self
            .event_owners
            .binary_search_by_key(&id.0, |event| event.0)
        {
            return self.owners.ordinal(self.event_owners[i].1);
        }
        for (group, &(min, max)) in self.stage_bounds.iter().enumerate() {
            if !(min..=max).contains(&id.0) {
                continue;
            }
            let start = group * ROWS_PER_GROUP;
            for row in start..(start + ROWS_PER_GROUP).min(self.len()) {
                let owner = self.header(row).id;
                if self
                    .range(row)
                    .any(|i| self.id(owner, self.instances[i as usize]) == id.0)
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

    pub fn stage_sequences(
        &self,
    ) -> impl Iterator<Item = (u64, impl Iterator<Item = &TransactionStage>)> {
        self.owners.sequences().map(|(count, range)| {
            (
                count,
                range.map(|i| &self.shapes[self.instances[i as usize].shape as usize]),
            )
        })
    }

    fn templates(&self, ordinal: usize) -> impl ExactSizeIterator<Item = &TransactionStage> {
        self.range(ordinal)
            .map(|i| &self.shapes[self.instances[i as usize].shape as usize])
    }

    pub fn timings(
        &self,
        ordinal: usize,
    ) -> impl ExactSizeIterator<Item = (&TransactionStage, u64, Option<u64>)> {
        let start = self.header(ordinal).begin;
        self.templates(ordinal).map(move |template| {
            // Stages can precede their owner. Modular deltas preserve the entire tick range.
            let begin = start.wrapping_add(template.begin);
            let end = template.end.map(|delta| start.wrapping_add(delta));
            (template, begin, end)
        })
    }

    pub fn stages(&self, ordinal: usize) -> impl ExactSizeIterator<Item = TransactionStage> + '_ {
        let owner = self.header(ordinal).id;
        self.timings(ordinal)
            .zip(self.range(ordinal))
            .map(move |((template, begin, end), i)| TransactionStage {
                id: TransactionRef(self.id(owner, self.instances[i as usize])),
                begin,
                end,
                ..template.clone()
            })
    }
}

// Grow admission with allocated capacity. Temporary buffers share the viewer
// budget but do not count towards the final generator's object limit.
fn reserve<T>(
    data: &mut Vec<T>,
    additional: usize,
    charge: impl FnOnce(u64) -> Result<()>,
) -> Result<()> {
    let required = data
        .len()
        .checked_add(additional)
        .context("pipeline size overflow")?;
    if required > data.capacity() {
        let next = required.max(data.capacity().saturating_mul(2));
        charge(((next - data.capacity()) as u64).saturating_mul(size_of::<T>() as u64))?;
        data.try_reserve_exact(next - data.len())?;
    }
    Ok(())
}

struct Workspace(Option<Reservation>);

impl Workspace {
    fn charge(&mut self, bytes: u64) -> Result<()> {
        if let Some(r) = &mut self.0 {
            r.grow(bytes)?;
        }
        Ok(())
    }
}

// A single collision between frequent patterns can otherwise duplicate millions
// of rows. Bound both the number of probes and the memory used on unique traces.
fn cache_slot<T>(slots: &mut [T], hash: u64, accept: impl Fn(&T) -> bool) -> &mut T {
    let first = hash as usize % slots.len();
    let index = (first..(first + 8).min(slots.len()))
        .find(|&i| accept(&slots[i]))
        .unwrap_or(first);
    &mut slots[index]
}

struct Sequences {
    hash: std::hash::RandomState,
    recent: Vec<Range<u32>>,
}

impl Sequences {
    fn new(rows: usize) -> Self {
        Self {
            hash: Default::default(),
            recent: vec![0..0; rows.clamp(1, 1 << 17)],
        }
    }

    fn intern(
        &mut self,
        data: &mut Vec<StageInstance>,
        row: &[StageInstance],
        charge: impl FnOnce(u64) -> Result<()>,
    ) -> Result<Range<u32>> {
        use std::hash::BuildHasher;
        if row.is_empty() {
            return Ok(0..0);
        }
        let slot = cache_slot(&mut self.recent, self.hash.hash_one(row), |r| {
            r.is_empty() || &data[r.start as usize..r.end as usize] == row
        });
        if &data[slot.start as usize..slot.end as usize] != row {
            let start = data.len();
            reserve(data, row.len(), charge)?;
            data.extend_from_slice(row);
            *slot =
                start as u32..u32::try_from(data.len()).context("too many stages in pipeline")?;
        }
        Ok(slot.clone())
    }
}

struct PendingOwner {
    id: TransactionRef,
    begin: u64,
    end: u64,
    status: vtr::Status,
    kind: vtr::SpanKind,
    parent: Option<TransactionRef>,
    label: u32,
    stages: Range<u32>,
    has_children: bool,
    located: Option<std::num::NonZeroU32>,
}

struct Builder<'a> {
    reader: &'a LocalReader,
    request: &'a ProjectionRequest,
    scale: u64,
    budget: LoadBudget,
    workspace: Workspace,
    geometry: PipelineSource,
    shapes: HashMap<Shape, u32>,
    labels: HashMap<Option<String>, u32>,
    rows: Vec<PendingOwner>,
    located_owners: usize,
    embedded: Vec<StageInstance>,
    pending: Option<Sequences>,
    sequences: Sequences,
    buffer: Vec<StageInstance>,
    located: Vec<(StageInstance, Option<std::num::NonZeroU32>)>,
}

impl<'a> Builder<'a> {
    fn new(
        reader: &'a LocalReader,
        request: &'a ProjectionRequest,
        scale: u64,
        budget: Option<&MemoryBudget>,
    ) -> Result<Self> {
        request.check_active()?;
        let slots = reader
            .transaction_blocks(request.track.0)
            .map(|b| b.estimated_rows().min(1 << 17) as usize)
            .fold(0, usize::saturating_add)
            .clamp(1, 1 << 17);
        let workspace = Workspace(
            budget
                .map(|b| b.reserve((slots * size_of::<Range<u32>>()) as u64))
                .transpose()?,
        );
        Ok(Self {
            workspace,
            reader,
            request,
            scale,
            budget: LoadBudget::new(budget, None)?,
            geometry: PipelineSource {
                track: request.track.0,
                ..Default::default()
            },
            shapes: HashMap::new(),
            labels: HashMap::new(),
            rows: Vec::new(),
            located_owners: 0,
            embedded: Vec::new(),
            pending: None,
            sequences: Sequences::new(slots),
            buffer: Vec::new(),
            located: Vec::new(),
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

    fn store_stages(
        geometry: &mut PipelineSource,
        sequences: &mut Sequences,
        budget: &mut LoadBudget,
        row: &mut [StageInstance],
        begin: u64,
        owner: TransactionRef,
    ) -> Result<Range<u32>> {
        row.sort_unstable_by_key(|instance| {
            let shape = &geometry.shapes[instance.shape as usize];
            (
                begin.wrapping_add(shape.begin),
                geometry.id(owner, *instance),
            )
        });
        sequences.intern(&mut geometry.instances, row, |bytes| budget.charge(bytes))
    }

    fn push(&mut self, record: &vtr::Record) -> Result<()> {
        self.request.check_active()?;
        reserve(&mut self.rows, 1, |bytes| self.workspace.charge(bytes))?;
        reserve(
            &mut self.geometry.event_owners,
            record.events().len(),
            |bytes| self.budget.charge(bytes),
        )?;
        let has_children = !record.child_blocks().is_empty();
        self.located_owners += usize::from(has_children);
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
        let label = if let Some(&code) = self.labels.get(&label) {
            drop(label);
            budget.settle(0)?;
            code
        } else {
            budget.settle(
                (size_of::<TransactionAttribute>() + 96 + label.as_ref().map_or(0, |s| s.len() * 2))
                    as u64,
            )?;
            let attrs: TransactionAttributes = label
                .iter()
                .map(|text| TransactionAttribute {
                    key: "vtr.label".into(),
                    value: AttributeValue::Text(text.clone()),
                })
                .collect::<Vec<_>>()
                .into();
            let code = u32::try_from(self.labels.len())?;
            self.labels.insert(label, code);
            self.geometry.labels.push(attrs);
            code
        };
        self.buffer.clear();
        reserve(&mut self.buffer, record.stages().len(), |bytes| {
            self.workspace.charge(bytes)
        })?;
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
            self.buffer.push(StageInstance {
                shape: code,
                id_delta: stage.id.wrapping_sub(record.id()) as u32,
            });
        }
        // Owners with resource stages need a single ordering across both sources.
        let stages = if has_children && !self.buffer.is_empty() {
            if self.pending.is_none() {
                let slots = self.sequences.recent.len();
                self.workspace
                    .charge((slots * size_of::<Range<u32>>()) as u64)?;
                self.pending = Some(Sequences::new(slots));
            }
            self.pending
                .as_mut()
                .unwrap()
                .intern(&mut self.embedded, &self.buffer, |bytes| {
                    self.workspace.charge(bytes)
                })?
        } else {
            Self::store_stages(
                &mut self.geometry,
                &mut self.sequences,
                &mut self.budget,
                &mut self.buffer,
                start,
                TransactionRef(record.id()),
            )?
        };
        self.rows.push(PendingOwner {
            id: TransactionRef(record.id()),
            begin: start,
            end: self.time(record.end())?,
            status: record.status(),
            kind: record.span_kind(),
            parent: record.parent().map(TransactionRef),
            label,
            stages,
            has_children,
            located: None,
        });
        Ok(())
    }

    fn add_located(&mut self, row: usize, stage: &vtr::Record) -> Result<()> {
        self.request.check_active()?;
        let source = stage.generator().context("missing stage source")?;
        let start = self.rows[row].begin;
        reserve(&mut self.located, 1, |bytes| self.workspace.charge(bytes))?;
        let shape = self.shape(Shape {
            id_high: (stage.id() >> 32) as u32,
            name: self.reader.node(vtr::NodeId(source))?.name,
            lane: None,
            generator: Some(TrackRef(source)),
            begin: self.time(stage.begin())?.wrapping_sub(start),
            end: Some(self.time(stage.end())?.wrapping_sub(start)),
        })?;
        let owner = self.rows[row].id;
        self.located.push((
            StageInstance {
                shape,
                id_delta: stage.id().wrapping_sub(owner.0) as u32,
            },
            self.rows[row].located,
        ));
        self.rows[row].located = std::num::NonZeroU32::new(u32::try_from(self.located.len())?);
        Ok(())
    }

    fn pack(&mut self, budget: Option<&MemoryBudget>) -> Result<()> {
        let geometry = &mut self.geometry;
        let count = u32::try_from(self.rows.len())? as usize;
        let slots = count.clamp(1, 1 << 18);
        let _scratch = budget
            .map(|b| b.reserve(((count + slots) * size_of::<u32>()) as u64))
            .transpose()?;
        let mut codes = Vec::with_capacity(count);
        let mut descriptions = vec![u32::MAX; slots];
        geometry
            .event_owners
            .par_sort_unstable_by_key(|event| event.0);
        geometry.event_owners.shrink_to_fit();
        for owner in &mut self.rows {
            if owner.has_children {
                self.buffer.clear();
                reserve(&mut self.buffer, owner.stages.len(), |bytes| {
                    self.workspace.charge(bytes)
                })?;
                self.buffer.extend_from_slice(
                    &self.embedded[owner.stages.start as usize..owner.stages.end as usize],
                );
                let mut next = owner.located;
                while let Some(index) = next {
                    let (stage, prev) = self.located[index.get() as usize - 1];
                    reserve(&mut self.buffer, 1, |bytes| self.workspace.charge(bytes))?;
                    self.buffer.push(stage);
                    next = prev;
                }
                owner.stages = Self::store_stages(
                    geometry,
                    &mut self.sequences,
                    &mut self.budget,
                    &mut self.buffer,
                    owner.begin,
                    owner.id,
                )?;
            }
            let row = &geometry.instances[owner.stages.start as usize..owner.stages.end as usize];
            if codes.len().is_multiple_of(ROWS_PER_GROUP) {
                geometry.stage_bounds.push((u64::MAX, 0));
            }
            for instance in row {
                let id = geometry.id(owner.id, *instance);
                let bounds = geometry.stage_bounds.last_mut().expect("group started");
                bounds.0 = bounds.0.min(id);
                bounds.1 = bounds.1.max(id);
                let stage = &geometry.shapes[instance.shape as usize];
                geometry.exceeds_owner |= owner.begin.wrapping_add(stage.begin) < owner.begin
                    || stage
                        .end
                        .is_some_and(|delta| owner.begin.wrapping_add(delta) > owner.end);
            }
            codes.push(
                geometry
                    .owners
                    .intern(owner, &mut descriptions, &mut self.budget)?,
            );
            if let Some(parent) = owner.parent {
                self.budget.charge(
                    (2 * size_of::<(TransactionRef, TransactionRef)>()
                        + if geometry.children.contains_key(&parent) {
                            2 * size_of::<TransactionRef>()
                        } else {
                            2 * size_of::<(TransactionRef, Vec<TransactionRef>)>()
                                + 4 * size_of::<TransactionRef>()
                        }) as u64,
                )?;
                geometry.parents.insert(owner.id, parent);
                geometry.children.entry(parent).or_default().push(owner.id);
            }
        }
        geometry
            .owners
            .build(&self.rows, &codes, &mut self.budget)?;
        geometry.instances.shrink_to_fit();
        Ok(())
    }

    fn finish(mut self, budget: Option<&MemoryBudget>) -> Result<PipelineSource> {
        self.request.check_active()?;
        self.rows
            .par_sort_unstable_by_key(|tx| (tx.begin, tx.end, tx.id.0));
        drop(self.pending.take());
        self.pack(budget)?;
        drop(self.embedded);
        drop(self.located);
        drop(self.sequences);
        drop(self.rows);
        drop(self.buffer);
        drop(self.workspace);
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
            + self.geometry.owners.bytes()
            + self.geometry.labels.capacity() * size_of::<TransactionAttributes>()
            + self.geometry.parents.capacity() * size_of::<(TransactionRef, TransactionRef)>()
            + self.geometry.children.capacity()
                * size_of::<(TransactionRef, Vec<TransactionRef>)>()
            + self
                .geometry
                .children
                .values()
                .map(|v| v.capacity() * size_of::<TransactionRef>())
                .sum::<usize>()
            + self.geometry.instances.capacity() * size_of::<StageInstance>();
        self.geometry.reservation = self.budget.finish(storage as u64)?;
        Ok(self.geometry)
    }
}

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
        (b.located_owners != 0).then_some((i, b))
    });
    let mut pending = sources.clone().count();
    let count = sources
        .clone()
        .map(|(_, b)| b.located_owners)
        .sum::<usize>();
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
                .filter(|(_, tx)| tx.has_children)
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
