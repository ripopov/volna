//! Immutable generator rows and complete track indexes.

use crate::remote::memory::{MemoryBudget, Reservation, check_object};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::transactions::attributes::{Page, Storage};
use super::transactions::{
    AttributeSummary, AttributeType, AttributeValue, Relation, SharedValue, TrackRef, Transaction,
    TransactionAttribute, TransactionRef,
};

struct Coverage {
    value_type: AttributeType,
    first: usize,
    last: usize,
    rows: usize,
}

const SCAN_LEAVES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct TransactionLocation {
    pub transaction: TransactionRef,
    pub generator: Option<TrackRef>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LoadedRelation {
    pub id: u64,
    pub from_generator: Option<TrackRef>,
    pub to_generator: Option<TrackRef>,
    pub relation: Relation,
}

/// Time-ordered owner rows shared by table queries. Only complete tracks
/// include activity IDs, stages and events.
#[derive(Debug)]
pub struct GeneratorRows {
    // Attribute storage can outlive either a local preview or a remote track.
    pub(super) shared_reservation: Option<Arc<Reservation>>,
    reservation: Option<Reservation>,
    generator: TrackRef,
    transactions: Vec<Transaction>,
    attributes: Vec<AttributeSummary>,
    pub max_duration: u64,
    by_id: HashMap<TransactionRef, (usize, TrackRef)>,
    children: HashMap<TransactionRef, Vec<TransactionRef>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Extent {
    Complete,
    SingleRecord,
}

#[derive(Debug)]
pub struct LoadedGenerator {
    extent: Extent,
    rows: Arc<GeneratorRows>,
    parents: HashMap<TransactionRef, TransactionLocation>,
    // Resource tracks can display their occupants without loading the owners' full tracks.
    parent_labels: HashMap<TransactionRef, String>,
    relations: Vec<LoadedRelation>,
    by_endpoint: HashMap<TransactionRef, Vec<u32>>,
    max_end: Vec<u64>,
    leaves: usize,
}

fn synchronous<T>(work: impl std::future::Future<Output = T>) -> T {
    let mut build = std::pin::pin!(work);
    match std::future::Future::poll(
        build.as_mut(),
        &mut std::task::Context::from_waker(std::task::Waker::noop()),
    ) {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => unreachable!("local index construction never yields"),
    }
}

/// Keep one reservation from decoding through publication so a competing
/// load cannot claim the same space during the handoff.
pub(super) struct LoadBudget {
    reservation: Option<Reservation>,
    shared: u64,
}

impl LoadBudget {
    pub(super) fn new(
        budget: Option<&MemoryBudget>,
        preview: Option<&GeneratorRows>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            reservation: budget.map(|b| b.reserve(0)).transpose()?,
            shared: preview
                .and_then(|rows| rows.shared_reservation.as_ref())
                .map_or(0, |r| r.bytes()),
        })
    }

    pub(super) fn is_metered(&self) -> bool {
        self.reservation.is_some()
    }

    pub(super) fn charge(&mut self, bytes: u64) -> anyhow::Result<()> {
        if let Some(r) = &mut self.reservation {
            check_object(
                "a generator",
                self.shared.saturating_add(r.bytes()).saturating_add(bytes),
                r.budget().object_limit(),
                "retry",
            )?;
            r.grow(bytes)?;
        }
        Ok(())
    }

    pub(super) fn decoding(&mut self) -> DecodeBudget<'_> {
        DecodeBudget {
            load: self,
            reserved: 0,
        }
    }

    pub(super) fn decode_row(
        &mut self,
        decode: impl FnOnce(&mut DecodeBudget<'_>) -> anyhow::Result<Transaction>,
    ) -> anyhow::Result<Transaction> {
        let mut budget = self.decoding();
        budget.reserve(size_of::<Transaction>())?;
        let row = decode(&mut budget)?;
        budget.finish_row(&row)?;
        Ok(row)
    }

    pub(super) fn finish(self, total: u64) -> anyhow::Result<Option<Reservation>> {
        let Some(mut r) = self.reservation else {
            return Ok(None);
        };
        check_object("a generator", total, r.budget().object_limit(), "retry")?;
        let additional = total
            .checked_sub(self.shared)
            .ok_or_else(|| anyhow::anyhow!("invalid shared attribute charge"))?;
        if additional > r.bytes() {
            r.grow(additional - r.bytes())?;
        } else {
            r.shrink(r.bytes() - additional)?;
        }
        Ok(Some(r))
    }
}

/// Credit allocations made during decoding against the finished record.
pub(super) struct DecodeBudget<'a> {
    load: &'a mut LoadBudget,
    reserved: u64,
}

impl DecodeBudget<'_> {
    pub(super) fn reserve(&mut self, bytes: usize) -> anyhow::Result<()> {
        if bytes != 0 && self.load.is_metered() {
            self.load.charge(bytes as u64)?;
            self.reserved += bytes as u64;
        }
        Ok(())
    }

    pub(super) fn settle(self, bytes: u64) -> anyhow::Result<()> {
        if bytes > self.reserved {
            self.load.charge(bytes - self.reserved)?;
        } else if bytes < self.reserved
            && let Some(r) = &mut self.load.reservation
        {
            r.shrink(self.reserved - bytes)?;
        }
        Ok(())
    }

    pub(super) fn finish_child(
        self,
        name: &str,
        attributes: &super::transactions::Attributes,
    ) -> anyhow::Result<()> {
        let storage = size_of::<super::transactions::TransactionStage>()
            + size_of::<(TransactionRef, usize, TrackRef)>()
            + name.len();
        self.settle(storage as u64 + attributes_bytes(attributes, &mut AttributeMemory::default()))
    }

    pub(super) fn finish_relation(self, relation: &Relation) -> anyhow::Result<()> {
        let storage = size_of::<LoadedRelation>()
            + relation.kind.len()
            + 2 * size_of::<(TransactionRef, u32)>();
        self.settle(
            storage as u64
                + attributes_bytes(&relation.attributes, &mut AttributeMemory::default()),
        )
    }

    pub(super) fn finish_indexed_row(
        self,
        count: usize,
        added: &[TransactionAttribute],
    ) -> anyhow::Result<()> {
        let storage = size_of::<Transaction>()
            + size_of::<(TransactionRef, usize, TrackRef)>()
            + count * size_of::<u16>()
            + size_of_val(added);
        self.settle(storage as u64 + AttributeMemory::default().field_heap(added))
    }

    pub(super) fn finish_row(self, row: &Transaction) -> anyhow::Result<()> {
        if !self.load.is_metered() {
            return Ok(());
        }
        let bytes = GeneratorRows::row_bytes(
            std::slice::from_ref(row),
            &mut AttributeMemory::default(),
            self.load.shared == 0,
        );
        let ids = 1 + row.stages.len() + row.events.len();
        let storage =
            size_of::<Transaction>() + ids * size_of::<(TransactionRef, usize, TrackRef)>();
        self.settle(bytes.saturating_add(storage as u64))
    }
}

impl GeneratorRows {
    #[must_use]
    pub fn memory_budget(&self) -> Option<MemoryBudget> {
        self.reservation.as_ref().map(Reservation::budget)
    }

    pub(super) fn reserve_table(&mut self, budget: LoadBudget) -> anyhow::Result<()> {
        let mut memory = AttributeMemory::default();
        let total = self
            .bytes(&mut memory)
            .saturating_add(memory.shared_bytes());
        let Some(mut reservation) = budget.finish(total)? else {
            return Ok(());
        };
        // A preview has no activity. Only the owner attributes survive its replacement.
        self.shared_reservation = Some(Arc::new(reservation.split(total - self.index_bytes())?));
        self.reservation = Some(reservation);
        Ok(())
    }

    fn index_bytes(&self) -> u64 {
        self.attribute_catalogue_bytes()
            .saturating_add(
                (self.transactions.capacity() as u64)
                    .saturating_mul(std::mem::size_of::<Transaction>() as u64),
            )
            .saturating_add(index_bytes(
                self.children.capacity(),
                std::mem::size_of::<TransactionRef>(),
                self.children.values().map(Vec::capacity).sum(),
                std::mem::size_of::<TransactionRef>(),
            ))
            .saturating_add((self.by_id.capacity() as u64).saturating_mul(
                (std::mem::size_of::<TransactionRef>() + std::mem::size_of::<(usize, TrackRef)>())
                    as u64,
            ))
    }

    fn bytes<'a>(&'a self, memory: &mut AttributeMemory<'a>) -> u64 {
        use rayon::prelude::*;
        let chunk = self
            .transactions
            .len()
            .div_ceil(rayon::current_num_threads())
            .max(4096);
        if self.transactions.len() <= chunk {
            return self.index_bytes().saturating_add(Self::row_bytes(
                &self.transactions,
                memory,
                true,
            ));
        }
        // Count independent row storage in parallel. Shared graphs may span chunks
        // and relations, so visit their roots only once for the whole generator.
        let parts: Vec<_> = self
            .transactions
            .par_chunks(chunk)
            .map(|rows| {
                let mut local = AttributeMemory::default();
                let bytes = Self::row_bytes(rows, &mut local, true);
                (bytes, local.roots, local.pages)
            })
            .collect();
        parts
            .into_iter()
            .fold(self.index_bytes(), |total, (bytes, roots, pages)| {
                memory.pages.extend(pages);
                for root in roots {
                    memory.share(root);
                }
                total.saturating_add(bytes)
            })
    }

    fn row_bytes<'a>(
        rows: &'a [Transaction],
        memory: &mut AttributeMemory<'a>,
        owners: bool,
    ) -> u64 {
        rows.iter().fold(0u64, |bytes, tx| {
            let mut names = HashSet::new();
            let mut name_bytes = |name: &smol_str::SmolStr| {
                if name.is_heap_allocated() && names.insert(name.as_ptr()) {
                    (name.len() + 2 * size_of::<usize>()) as u64
                } else {
                    0
                }
            };
            bytes
                .saturating_add(if owners {
                    match &tx.attributes.0 {
                        Storage::Owned(fields) => transaction_attributes_bytes(fields, memory),
                        Storage::Indexed { page, .. } => {
                            memory.page(page);
                            0
                        }
                    }
                } else {
                    0
                })
                .saturating_add(
                    (tx.events.capacity() as u64).saturating_mul(std::mem::size_of::<
                        super::transactions::TransactionEvent,
                    >() as u64),
                )
                .saturating_add(tx.events.iter().fold(0, |sum, event| {
                    sum.saturating_add(name_bytes(&event.name))
                        .saturating_add(attributes_bytes(&event.attributes, memory))
                }))
                .saturating_add(
                    (tx.stages.capacity() as u64).saturating_mul(std::mem::size_of::<
                        super::transactions::TransactionStage,
                    >() as u64),
                )
                .saturating_add(tx.stages.iter().fold(0, |sum, stage| {
                    sum.saturating_add(name_bytes(&stage.name))
                        .saturating_add(name_bytes(&stage.lane))
                        .saturating_add(attributes_bytes(&stage.attributes, memory))
                }))
        })
    }

    pub(super) fn new(
        generator: TrackRef,
        mut transactions: Vec<Transaction>,
    ) -> anyhow::Result<Self> {
        use rayon::prelude::*;
        transactions.par_sort_unstable_by_key(|tx| (tx.begin, tx.end, tx.id.0));
        synchronous(Self::from_sorted(generator, transactions, || {
            std::future::ready(())
        }))
    }

    async fn from_sorted<F: std::future::Future<Output = ()>>(
        generator: TrackRef,
        transactions: Vec<Transaction>,
        mut checkpoint: impl FnMut() -> F,
    ) -> anyhow::Result<Self> {
        let mut count = transactions.len();
        for tx in &transactions {
            checkpoint().await;
            count += tx.stages.len() + tx.events.len();
        }
        let mut by_id = HashMap::with_capacity(count);
        let mut children = HashMap::<_, Vec<_>>::new();
        let mut previous = None;
        let mut max_duration = 0;
        let mut columns = HashMap::new();
        let mut attributes: Vec<(&str, Coverage)> = Vec::new();
        for (index, tx) in transactions.iter().enumerate() {
            checkpoint().await;
            if tx.status != vtr::Status::Open {
                max_duration = max_duration.max(tx.end.saturating_sub(tx.begin));
            }
            for (position, attribute) in tx.attributes.iter().enumerate() {
                checkpoint().await;
                let key = attribute.key.as_str();
                let kind = AttributeType::of(&attribute.value);
                // Stable field order avoids hashing. Sparse or reordered rows still match by key.
                let column = if attributes
                    .get(position)
                    .is_some_and(|&(name, _)| name == key)
                {
                    position
                } else {
                    *columns.entry(key).or_insert_with(|| {
                        attributes.push((
                            key,
                            Coverage {
                                value_type: kind,
                                first: index,
                                last: index,
                                rows: 1,
                            },
                        ));
                        attributes.len() - 1
                    })
                };
                let coverage = &mut attributes[column].1;
                if coverage.last != index {
                    coverage.last = index;
                    coverage.rows += 1;
                }
                if coverage.value_type != kind {
                    coverage.value_type = AttributeType::Mixed;
                }
            }
            let key = (tx.begin, tx.end, tx.id.0);
            anyhow::ensure!(
                previous.is_none_or(|last| last <= key),
                "unordered transaction payload"
            );
            previous = Some(key);
            anyhow::ensure!(
                tx.generator == generator,
                "transaction belongs to another generator"
            );
            anyhow::ensure!(tx.begin <= tx.end, "reversed transaction interval");
            anyhow::ensure!(
                by_id.insert(tx.id, (index, generator)).is_none(),
                "duplicate transaction identity"
            );
            if let Some(parent) = tx.parent {
                children.entry(parent).or_default().push(tx.id);
            }
            for (id, source) in tx
                .events
                .iter()
                .map(|event| (event.id, event.generator.unwrap_or(generator)))
                .chain(
                    tx.stages
                        .iter()
                        .map(|stage| (stage.id, stage.generator.unwrap_or(generator))),
                )
            {
                checkpoint().await;
                anyhow::ensure!(
                    by_id.insert(id, (index, source)).is_none(),
                    "duplicate activity record identity"
                );
            }
        }
        let mut attributes: Vec<_> = attributes
            .into_iter()
            .map(|(key, coverage)| AttributeSummary {
                key: key.to_owned(),
                value_type: coverage.value_type,
                example_row: coverage.first,
                rows: coverage.rows,
            })
            .collect();
        attributes.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        Ok(Self {
            reservation: None,
            shared_reservation: None,
            attributes,
            max_duration,
            generator,
            transactions,
            by_id,
            children,
        })
    }

    #[must_use]
    pub fn attribute_catalogue(&self) -> &[AttributeSummary] {
        &self.attributes
    }

    pub(crate) fn attribute_catalogue_bytes(&self) -> u64 {
        (self.attributes.capacity() * std::mem::size_of::<AttributeSummary>()) as u64
            + self
                .attributes
                .iter()
                .map(|a| a.key.capacity() as u64)
                .sum::<u64>()
    }

    #[must_use]
    pub fn generator(&self) -> TrackRef {
        self.generator
    }
    #[must_use]
    pub fn transactions(&self) -> &[Transaction] {
        &self.transactions
    }

    #[must_use]
    pub fn children(&self, parent: TransactionRef) -> &[TransactionRef] {
        self.children.get(&parent).map_or(&[], Vec::as_slice)
    }

    /// Activity IDs resolve to their owning row, including projected located records.
    #[must_use]
    pub fn transaction(&self, id: TransactionRef) -> Option<&Transaction> {
        self.by_id
            .get(&id)
            .map(|&(index, _)| &self.transactions[index])
    }

    #[must_use]
    pub fn transaction_ordinal(&self, id: TransactionRef) -> Option<usize> {
        self.by_id.get(&id).map(|&(index, _)| index)
    }

    #[must_use]
    pub fn record_generator(&self, id: TransactionRef) -> Option<TrackRef> {
        self.by_id.get(&id).map(|&(_, source)| source)
    }
}

impl std::ops::Deref for LoadedGenerator {
    type Target = GeneratorRows;
    fn deref(&self) -> &GeneratorRows {
        &self.rows
    }
}

impl LoadedGenerator {
    #[must_use]
    pub fn rows(&self) -> &Arc<GeneratorRows> {
        &self.rows
    }

    pub fn set_reservation(&mut self, reservation: Reservation) -> anyhow::Result<()> {
        Arc::get_mut(&mut self.rows)
            .ok_or_else(|| anyhow::anyhow!("generator rows already published"))?
            .reservation = Some(reservation);
        Ok(())
    }

    pub(crate) fn set_shared_reservation(&mut self, reservation: Arc<Reservation>) {
        Arc::get_mut(&mut self.rows)
            .expect("unpublished generator")
            .shared_reservation = Some(reservation);
    }

    pub(super) fn index_storage(&self) -> u64 {
        self.storage_bytes(self.rows.index_bytes())
    }

    fn storage_bytes(&self, rows: u64) -> u64 {
        rows.saturating_add(
            (self.max_end.capacity() as u64).saturating_mul(std::mem::size_of::<u64>() as u64),
        )
        .saturating_add((self.parents.capacity() as u64).saturating_mul(
            (std::mem::size_of::<TransactionRef>() + std::mem::size_of::<TransactionLocation>())
                as u64,
        ))
        .saturating_add(
            (self.relations.capacity() as u64)
                .saturating_mul(std::mem::size_of::<LoadedRelation>() as u64),
        )
        .saturating_add(index_bytes(
            self.by_endpoint.capacity(),
            std::mem::size_of::<TransactionRef>(),
            self.by_endpoint.values().map(Vec::capacity).sum(),
            std::mem::size_of::<u32>(),
        ))
    }

    #[must_use]
    pub fn resident_bytes(&self) -> u64 {
        let mut memory = AttributeMemory::default();
        let transactions = self.storage_bytes(self.rows.bytes(&mut memory));
        let transactions = transactions.saturating_add(self.parent_labels_bytes());
        self.relations
            .iter()
            .fold(transactions, |bytes, edge| {
                bytes
                    .saturating_add(edge.relation.kind.capacity() as u64)
                    .saturating_add(attributes_bytes(&edge.relation.attributes, &mut memory))
            })
            .saturating_add(memory.shared_bytes())
    }

    pub fn new(
        generator: TrackRef,
        transactions: Vec<Transaction>,
        parents: HashMap<TransactionRef, TransactionLocation>,
        relations: Vec<LoadedRelation>,
        parent_labels: HashMap<TransactionRef, String>,
    ) -> anyhow::Result<Self> {
        let rows = GeneratorRows::new(generator, transactions)?;
        Self::from_rows(rows, parents, relations, parent_labels, Extent::Complete)
    }

    pub fn with_placed_records(
        &self,
        transactions: Vec<Transaction>,
        relations: Vec<LoadedRelation>,
    ) -> anyhow::Result<Self> {
        Self::from_rows(
            GeneratorRows::new(self.generator(), transactions)?,
            self.parents.clone(),
            relations,
            self.parent_labels.clone(),
            self.extent,
        )
    }

    pub(super) fn from_rows(
        rows: GeneratorRows,
        parents: HashMap<TransactionRef, TransactionLocation>,
        relations: Vec<LoadedRelation>,
        parent_labels: HashMap<TransactionRef, String>,
        extent: Extent,
    ) -> anyhow::Result<Self> {
        synchronous(Self::finish(
            rows,
            parents,
            relations,
            parent_labels,
            extent,
            || std::future::ready(()),
        ))
    }

    pub(crate) async fn from_sorted<F: std::future::Future<Output = ()>>(
        generator: TrackRef,
        transactions: Vec<Transaction>,
        parents: HashMap<TransactionRef, TransactionLocation>,
        relations: Vec<LoadedRelation>,
        parent_labels: HashMap<TransactionRef, String>,
        mut checkpoint: impl FnMut() -> F,
    ) -> anyhow::Result<Self> {
        let rows = GeneratorRows::from_sorted(generator, transactions, &mut checkpoint).await?;
        Self::finish(
            rows,
            parents,
            relations,
            parent_labels,
            Extent::Complete,
            checkpoint,
        )
        .await
    }

    async fn finish<F: std::future::Future<Output = ()>>(
        rows: GeneratorRows,
        parents: HashMap<TransactionRef, TransactionLocation>,
        relations: Vec<LoadedRelation>,
        parent_labels: HashMap<TransactionRef, String>,
        extent: Extent,
        mut checkpoint: impl FnMut() -> F,
    ) -> anyhow::Result<Self> {
        let generator = rows.generator;
        let transactions = &rows.transactions;
        let by_id = &rows.by_id;
        for tx in transactions {
            checkpoint().await;
            anyhow::ensure!(
                tx.parent == parents.get(&tx.id).map(|p| p.transaction),
                "parent location does not match transaction"
            );
        }
        for id in parents.keys() {
            checkpoint().await;
            anyhow::ensure!(
                by_id
                    .get(id)
                    .is_some_and(|&(index, _)| transactions[index].id == *id),
                "unknown child in parent locations"
            );
        }
        let mut unresolved_labels = HashSet::new();
        for parent in parent_labels.keys() {
            checkpoint().await;
            unresolved_labels.insert(*parent);
        }
        for parent in parents.values() {
            checkpoint().await;
            unresolved_labels.remove(&parent.transaction);
            if extent == Extent::Complete && parent.generator == Some(generator) {
                anyhow::ensure!(
                    by_id.contains_key(&parent.transaction),
                    "missing parent in complete generator"
                );
            }
        }
        anyhow::ensure!(unresolved_labels.is_empty(), "label for an unknown parent");
        let mut relation_ids = HashSet::with_capacity(relations.len());
        for edge in &relations {
            checkpoint().await;
            anyhow::ensure!(relation_ids.insert(edge.id), "duplicate relation identity");
            let from_here = by_id.contains_key(&edge.relation.from);
            let to_here = by_id.contains_key(&edge.relation.to);
            anyhow::ensure!(from_here || to_here, "relation does not touch generator");
            for (id, source) in [
                (edge.relation.from, edge.from_generator),
                (edge.relation.to, edge.to_generator),
            ] {
                anyhow::ensure!(
                    match by_id.get(&id) {
                        Some(&(_, expected)) => source == Some(expected),
                        None => extent == Extent::SingleRecord || source != Some(generator),
                    },
                    "missing or misplaced relation endpoint"
                );
            }
        }
        let mut by_endpoint: HashMap<TransactionRef, Vec<u32>> = HashMap::new();
        for (index, edge) in relations.iter().enumerate() {
            checkpoint().await;
            let index = u32::try_from(index).map_err(|_| anyhow::anyhow!("too many relations"))?;
            let from = by_id
                .contains_key(&edge.relation.from)
                .then_some(edge.relation.from);
            let to = by_id
                .contains_key(&edge.relation.to)
                .then_some(edge.relation.to);
            let keys = [
                from,
                to,
                from.map(|id| transactions[by_id[&id].0].id),
                to.map(|id| transactions[by_id[&id].0].id),
            ];
            for (position, key) in keys.iter().enumerate() {
                if let Some(key) = key
                    && !keys[..position].contains(&Some(*key))
                {
                    by_endpoint.entry(*key).or_default().push(index);
                }
            }
        }
        let leaves = transactions
            .len()
            .div_ceil(SCAN_LEAVES)
            .max(1)
            .checked_next_power_of_two()
            .ok_or_else(|| anyhow::anyhow!("transaction index too large"))?;
        let tree_len = leaves
            .checked_mul(2)
            .ok_or_else(|| anyhow::anyhow!("transaction index too large"))?;
        let mut max_end = Vec::new();
        max_end.try_reserve_exact(tree_len)?;
        for _ in 0..tree_len {
            checkpoint().await;
            max_end.push(0);
        }
        for (i, tx) in transactions.iter().enumerate() {
            checkpoint().await;
            let leaf = &mut max_end[leaves + i / SCAN_LEAVES];
            *leaf = (*leaf).max(tx.end);
        }
        for i in (1..leaves).rev() {
            checkpoint().await;
            max_end[i] = max_end[i * 2].max(max_end[i * 2 + 1]);
        }
        Ok(Self {
            extent,
            rows: Arc::new(rows),
            parents,
            parent_labels,
            relations,
            by_endpoint,
            max_end,
            leaves,
        })
    }

    #[must_use]
    pub fn parent_labels(&self) -> &HashMap<TransactionRef, String> {
        &self.parent_labels
    }

    pub(crate) fn parent_labels_bytes(&self) -> u64 {
        (self.parent_labels.capacity() as u64)
            .saturating_mul(std::mem::size_of::<(TransactionRef, String)>() as u64)
            .saturating_add(
                self.parent_labels
                    .values()
                    .map(|label| label.capacity() as u64)
                    .sum::<u64>(),
            )
    }

    #[must_use]
    pub fn display_label<'a>(&'a self, record: &'a Transaction) -> Option<&'a str> {
        record
            .attributes
            .iter()
            .find_map(|attr| match (&*attr.key, &attr.value) {
                ("vtr.label", AttributeValue::Text(text)) => Some(text.as_str()),
                _ => None,
            })
            .or_else(|| {
                record
                    .parent
                    .and_then(|parent| self.parent_labels.get(&parent).map(String::as_str))
            })
    }

    #[must_use]
    pub fn relations(&self) -> &[LoadedRelation] {
        &self.relations
    }
    #[must_use]
    pub fn parent(&self, child: TransactionRef) -> Option<TransactionLocation> {
        self.parents.get(&child).copied()
    }
    pub fn relations_of(&self, id: TransactionRef) -> impl Iterator<Item = &LoadedRelation> {
        self.by_endpoint
            .get(&id)
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|&index| &self.relations[index as usize])
    }
    #[must_use]
    pub fn next_boundary(&self, time: u64) -> Option<u64> {
        let next = self.transactions.partition_point(|tx| tx.begin <= time);
        let mut best = self.transactions.get(next).map(|tx| tx.begin);
        drop(self.visit_window(time, time, |tx| {
            if tx.end > time && best.is_none_or(|b| tx.end < b) {
                best = Some(tx.end);
            }
            true
        }));
        best
    }

    #[must_use]
    pub fn prev_boundary(&self, time: u64) -> Option<u64> {
        let before = self.transactions.partition_point(|tx| tx.begin < time);
        let begin = self.transactions[..before].last()?.begin;
        let mut best = begin;
        drop(self.visit_window(begin, time.saturating_sub(1), |tx| {
            if tx.end < time && tx.end > best {
                best = tx.end;
            }
            true
        }));
        Some(best)
    }

    pub fn visit_window<'a>(
        &'a self,
        start: u64,
        end: u64,
        mut visitor: impl FnMut(&'a Transaction) -> bool,
    ) -> anyhow::Result<bool> {
        self.visit_window_ordinals(start, end, |_, tx| visitor(tx))
    }

    pub fn visit_window_ordinals<'a>(
        &'a self,
        start: u64,
        end: u64,
        mut visitor: impl FnMut(usize, &'a Transaction) -> bool,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(start <= end, "transaction window is reversed");
        let limit = self.transactions.partition_point(|tx| tx.begin <= end);
        Ok(self.visit_node(1, 0, self.leaves * SCAN_LEAVES, start, limit, &mut visitor))
    }

    fn visit_node<'a>(
        &'a self,
        node: usize,
        lo: usize,
        hi: usize,
        start: u64,
        limit: usize,
        visitor: &mut impl FnMut(usize, &'a Transaction) -> bool,
    ) -> bool {
        if lo >= limit || self.max_end[node] < start {
            return true;
        }
        if hi - lo <= SCAN_LEAVES {
            return (lo..hi.min(limit)).all(|i| {
                let tx = &self.transactions[i];
                tx.end < start || visitor(i, tx)
            });
        }
        let mid = lo + (hi - lo) / 2;
        self.visit_node(node * 2, lo, mid, start, limit, visitor)
            && self.visit_node(node * 2 + 1, mid, hi, start, limit, visitor)
    }
}

fn index_bytes(entries: usize, key: usize, values: usize, value: usize) -> u64 {
    (entries as u64)
        .saturating_mul((key + std::mem::size_of::<Vec<u8>>()) as u64)
        .saturating_add((values as u64).saturating_mul(value as u64))
}

fn transaction_attributes_bytes<'a>(
    attributes: &'a Vec<super::transactions::TransactionAttribute>,
    memory: &mut AttributeMemory<'a>,
) -> u64 {
    let fixed = (attributes.capacity() as u64)
        .saturating_mul(std::mem::size_of::<super::transactions::TransactionAttribute>() as u64)
        .saturating_add(
            (std::mem::size_of_val(attributes) + 2 * std::mem::size_of::<usize>()) as u64,
        );
    fixed.saturating_add(memory.field_heap(attributes))
}

fn attributes_bytes<'a>(
    attributes: &'a super::transactions::Attributes,
    memory: &mut AttributeMemory<'a>,
) -> u64 {
    let fixed = (attributes.capacity() as u64)
        .saturating_mul(std::mem::size_of::<(String, AttributeValue)>() as u64);
    attributes.iter().fold(fixed, |bytes, (key, value)| {
        bytes
            .saturating_add(key.capacity() as u64)
            .saturating_add(memory.value(value))
    })
}

#[derive(Default)]
struct AttributeMemory<'a> {
    pages: HashMap<usize, &'a Page>,
    shared: HashSet<*const AttributeValue>,
    roots: Vec<&'a SharedValue>,
    pending: Vec<&'a AttributeValue>,
}

impl<'a> AttributeMemory<'a> {
    fn share(&mut self, value: &'a SharedValue) {
        if self.shared.insert(value.as_ptr()) {
            self.roots.push(value);
        }
    }

    fn field_heap(&mut self, fields: &'a [TransactionAttribute]) -> u64 {
        fields.iter().fold(0, |bytes, field| {
            bytes
                .saturating_add(field.key_bytes())
                .saturating_add(self.value(&field.value))
        })
    }

    fn page(&mut self, page: &'a Page) {
        self.pages.insert(std::ptr::from_ref(page) as usize, page);
    }

    fn shared_bytes(mut self) -> u64 {
        let mut bytes = 0u64;
        for page in std::mem::take(&mut self.pages).into_values() {
            bytes += (size_of::<Page>()
                + 2 * size_of::<usize>()
                + size_of_val(&*page.indices)
                + size_of_val(&*page.fields)) as u64;
            bytes += self.field_heap(&page.fields);
        }
        while let Some(value) = self.roots.pop() {
            bytes = bytes
                .saturating_add(
                    (std::mem::size_of::<AttributeValue>() + 2 * std::mem::size_of::<usize>())
                        as u64,
                )
                .saturating_add(self.value(value));
        }
        bytes
    }

    #[inline]
    fn value(&mut self, value: &'a AttributeValue) -> u64 {
        match value {
            AttributeValue::Text(value) => value.capacity() as u64,
            AttributeValue::Bytes(value) => value.capacity() as u64,
            AttributeValue::Logic { data, .. } => data.capacity() as u64,
            AttributeValue::Enum { name, .. } => name.capacity() as u64,
            AttributeValue::List(_) | AttributeValue::Map(_) | AttributeValue::Shared(_) => {
                self.composite(value)
            }
            AttributeValue::Null
            | AttributeValue::Bool(_)
            | AttributeValue::I64(_)
            | AttributeValue::U64(_)
            | AttributeValue::F64(_)
            | AttributeValue::Time(_)
            | AttributeValue::Pointer(_)
            | AttributeValue::Fixed { .. }
            | AttributeValue::UFixed { .. } => 0,
        }
    }

    fn composite(&mut self, value: &'a AttributeValue) -> u64 {
        let mut bytes = 0u64;
        self.pending.push(value);
        while let Some(value) = self.pending.pop() {
            match value {
                AttributeValue::List(values) => {
                    bytes = bytes.saturating_add(
                        (values.capacity() as u64)
                            .saturating_mul(std::mem::size_of::<AttributeValue>() as u64),
                    );
                    self.pending.extend(values);
                }
                AttributeValue::Map(values) => {
                    bytes = bytes.saturating_add(
                        (values.capacity() as u64).saturating_mul(std::mem::size_of::<(
                            String,
                            AttributeValue,
                        )>()
                            as u64),
                    );
                    for (key, value) in values {
                        bytes = bytes.saturating_add(key.capacity() as u64);
                        self.pending.push(value);
                    }
                }
                AttributeValue::Shared(value) => self.share(value),
                value => bytes = bytes.saturating_add(self.value(value)),
            }
        }
        bytes
    }
}

pub(super) fn attribute_value_bytes(value: &AttributeValue) -> u64 {
    AttributeMemory::default().value(value)
}

#[derive(Clone, Debug)]
pub struct LoadedTrack {
    pub track: TrackRef,
    pub generators: Vec<Arc<LoadedGenerator>>,
}

impl LoadedTrack {
    pub(crate) fn reserve(&mut self, budget: &MemoryBudget) -> anyhow::Result<()> {
        for generator in &mut self.generators {
            let generator = Arc::get_mut(generator).ok_or_else(|| {
                anyhow::anyhow!("new local track unexpectedly shared its generator owner")
            })?;
            if generator.reservation.is_some() {
                continue;
            }
            let total = generator.resident_bytes();
            check_object("a generator", total, budget.object_limit(), "retry")?;
            let shared = generator
                .shared_reservation
                .as_ref()
                .map_or(0, |r| r.bytes());
            let additional = total
                .checked_sub(shared)
                .ok_or_else(|| anyhow::anyhow!("invalid shared attribute charge"))?;
            generator.set_reservation(budget.reserve(additional)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::transactions::{SpanKind, Status};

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
    fn catalogue_includes_late_keys_merges_types_and_points_to_sorted_examples() {
        use crate::data::transactions::TransactionAttribute;
        let mut late = tx(2, 500, 510);
        late.attributes = vec![
            TransactionAttribute {
                key: "z.late".into(),
                value: AttributeValue::Bool(true),
            },
            TransactionAttribute {
                key: "mixed".into(),
                value: AttributeValue::Text("text".into()),
            },
        ]
        .into();
        let mut early = tx(1, 1, 2);
        early.attributes = vec![
            TransactionAttribute {
                key: "mixed".into(),
                value: AttributeValue::U64(9),
            },
            TransactionAttribute {
                key: "a.map".into(),
                value: AttributeValue::Map(vec![("nested".into(), AttributeValue::Null)]),
            },
        ]
        .into();
        let loaded = LoadedGenerator::new(
            TrackRef(1),
            vec![late, early],
            HashMap::new(),
            vec![],
            Default::default(),
        )
        .unwrap();
        let catalogue = loaded.attribute_catalogue();
        assert_eq!(
            catalogue.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(),
            ["a.map", "mixed", "z.late"]
        );
        assert_eq!(catalogue[1].value_type, AttributeType::Mixed);
        assert_eq!(
            loaded.transactions()[catalogue[1].example_row].id,
            TransactionRef(1)
        );
        assert_eq!(catalogue[2].value_type, AttributeType::Bool);
        assert_eq!(
            loaded.transactions()[catalogue[2].example_row].id,
            TransactionRef(2)
        );
        assert!(loaded.resident_bytes() >= loaded.attribute_catalogue_bytes());
    }

    #[test]
    fn interval_index_matches_scan_including_long_and_point_records() {
        let mut records = vec![tx(0, 0, u64::MAX), tx(1, u64::MAX, u64::MAX)];
        for id in 2..202 {
            let begin = (id * 37) % 100;
            records.push(tx(id, begin, begin + (id * 19) % 50));
        }
        let loaded = LoadedGenerator::new(
            TrackRef(1),
            records,
            HashMap::new(),
            vec![],
            Default::default(),
        )
        .unwrap();
        for start in 0..160 {
            for end in [start, start + 7, u64::MAX] {
                let expected: Vec<_> = loaded
                    .transactions()
                    .iter()
                    .filter(|tx| tx.begin <= end && tx.end >= start)
                    .map(|tx| tx.id)
                    .collect();
                let mut actual = vec![];
                assert!(
                    loaded
                        .visit_window(start, end, |tx| {
                            actual.push(tx.id);
                            true
                        })
                        .unwrap()
                );
                assert_eq!(actual, expected);
            }
        }
        let mut count = 0;
        assert!(
            !loaded
                .visit_window(0, u64::MAX, |_| {
                    count += 1;
                    false
                })
                .unwrap()
        );
        assert_eq!(count, 1);
        assert!(loaded.visit_window(2, 1, |_| true).is_err());
    }

    #[test]
    fn cooperative_index_yields_and_matches_local_queries() {
        use std::cell::Cell;
        use std::future::{Future, poll_fn};
        use std::task::{Context, Poll, Waker};
        let records: Vec<_> = (0..2000)
            .map(|id| tx(id, id, if id == 0 { 10000 } else { id + 3 }))
            .collect();
        let local = LoadedGenerator::new(
            TrackRef(1),
            records.clone(),
            HashMap::new(),
            vec![],
            Default::default(),
        )
        .unwrap();
        let credits = Cell::new(0);
        let checkpoint = || {
            poll_fn(|_| {
                if credits.get() == 0 {
                    Poll::Pending
                } else {
                    credits.set(credits.get() - 1);
                    Poll::Ready(())
                }
            })
        };
        let mut build = std::pin::pin!(LoadedGenerator::from_sorted(
            TrackRef(1),
            records,
            HashMap::new(),
            vec![],
            HashMap::new(),
            checkpoint
        ));
        let mut polls = 0;
        let remote = loop {
            credits.set(32);
            polls += 1;
            match build.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Pending => assert_eq!(credits.get(), 0),
                Poll::Ready(result) => break result.unwrap(),
            }
        };
        assert!(polls > 100);
        assert_eq!(local.transactions(), remote.transactions());
        assert_eq!(local.by_id, remote.by_id);
        assert_eq!(local.max_end, remote.max_end);
        let mut overlap = Vec::new();
        remote
            .visit_window(1000, 1000, |tx| {
                overlap.push(tx.id);
                true
            })
            .unwrap();
        assert!(overlap.contains(&TransactionRef(0)));
        assert!(overlap.contains(&TransactionRef(1000)));

        let mut unordered = std::pin::pin!(LoadedGenerator::from_sorted(
            TrackRef(1),
            vec![tx(1, 2, 3), tx(2, 1, 2)],
            HashMap::new(),
            vec![],
            HashMap::new(),
            || std::future::ready(())
        ));
        assert!(matches!(
            unordered
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(_))
        ));
    }

    #[test]
    fn validates_complete_objects_and_keeps_parallel_relations() {
        let mut child = tx(2, 10, 10);
        child.parent = Some(TransactionRef(9));
        let parent = TransactionLocation {
            transaction: TransactionRef(9),
            generator: Some(TrackRef(3)),
        };
        let edge = LoadedRelation {
            id: 0,
            from_generator: Some(TrackRef(3)),
            to_generator: Some(TrackRef(1)),
            relation: Relation {
                from: parent.transaction,
                to: child.id,
                kind: "causes".into(),
                attributes: vec![],
            },
        };
        let parents = HashMap::from([(child.id, parent)]);
        assert!(
            LoadedGenerator::new(
                TrackRef(1),
                vec![child.clone()],
                HashMap::new(),
                vec![],
                Default::default()
            )
            .is_err()
        );
        assert!(
            LoadedGenerator::new(
                TrackRef(1),
                vec![child.clone(), child.clone()],
                parents.clone(),
                vec![],
                Default::default()
            )
            .is_err()
        );
        assert!(
            LoadedGenerator::new(
                TrackRef(1),
                vec![child.clone()],
                parents.clone(),
                vec![edge.clone(), edge.clone()],
                Default::default()
            )
            .is_err()
        );
        let mut parallel = edge.clone();
        parallel.id = 1;
        let loaded = Arc::new(
            LoadedGenerator::new(
                TrackRef(1),
                vec![child],
                parents,
                vec![edge, parallel],
                Default::default(),
            )
            .unwrap(),
        );
        assert_eq!(loaded.relations().len(), 2);
        assert_eq!(loaded.parent(TransactionRef(2)), Some(parent));
        assert!(loaded.transaction(TransactionRef(9)).is_none());
        let stream = LoadedTrack {
            track: TrackRef(0),
            generators: vec![loaded.clone()],
        };
        let generator = LoadedTrack {
            track: TrackRef(1),
            generators: vec![loaded.clone()],
        };
        assert!(Arc::ptr_eq(&stream.generators[0], &generator.generators[0]));
        let weak = Arc::downgrade(&loaded);
        drop(loaded);
        drop(stream);
        drop(generator);
        assert!(weak.upgrade().is_none());
        let empty = LoadedGenerator::new(
            TrackRef(1),
            vec![],
            HashMap::new(),
            vec![],
            Default::default(),
        )
        .unwrap();
        assert!(
            empty
                .visit_window(0, u64::MAX, |_| panic!("empty"))
                .unwrap()
        );
    }
}
