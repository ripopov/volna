//! A bounded row hierarchy over immutable records.

use super::{
    activity::Activity,
    order::RowSortMeta,
    raster::PixelMap,
    stages::{StageAnchorFilter, activity_target_score, tx_overlaps_view},
};
use crate::{scene::PresenceMask, wave::viewport::Viewport};
use std::ops::Range;
use volna_trace::{
    data::transactions::{Status, Transaction, TransactionStage},
    remote::memory::{MemoryBudget, Reservation},
};

const BLOCK: usize = 16;
const FRAGMENTS: usize = 32;
const INDEX_LIMIT: usize = 64 * 1024 * 1024;
const INCOMPLETE: u8 = u8::MAX;

#[derive(Clone, Copy, Debug)]
struct Span {
    begin: u64,
    end: u64,
}

#[derive(Clone, Copy, Debug)]
struct Node {
    begin: u64,
    end: u64,
    min_begin: u64,
    max_begin: u64,
    min_end: u64,
    max_end: u64,
    union: u32,
    len: u8,
    aborted: bool,
}

impl Default for Node {
    fn default() -> Self {
        Self {
            begin: u64::MAX,
            end: 0,
            min_begin: u64::MAX,
            max_begin: 0,
            min_end: u64::MAX,
            max_end: 0,
            union: 0,
            len: 0,
            aborted: false,
        }
    }
}

use volna_trace::data::pipeline::Header;
pub(crate) trait TransactionTable {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn get(&self, index: usize) -> Header;
    fn stage_times(
        &self,
        index: usize,
    ) -> impl Iterator<Item = (&TransactionStage, u64, Option<u64>)>;
    fn geometry(&self, index: usize) -> std::borrow::Cow<'_, Transaction>;
}

impl TransactionTable for crate::data::loaded_tracks::LoadedGenerator {
    fn len(&self) -> usize {
        self.len()
    }
    fn get(&self, index: usize) -> Header {
        self.header(index)
    }
    fn stage_times(
        &self,
        index: usize,
    ) -> impl Iterator<Item = (&TransactionStage, u64, Option<u64>)> {
        self.pipeline_stage_times(index)
    }
    fn geometry(&self, index: usize) -> std::borrow::Cow<'_, Transaction> {
        self.pipeline_row(index)
    }
}

#[cfg(test)]
trait TestRecords {
    fn records(&self) -> &[Transaction];
    fn record(&self, i: usize) -> &Transaction {
        &self.records()[i]
    }
}
#[cfg(test)]
impl TestRecords for [Transaction] {
    fn records(&self) -> &[Transaction] {
        self
    }
}
#[cfg(test)]
impl TestRecords for Vec<Transaction> {
    fn records(&self) -> &[Transaction] {
        self
    }
}
#[cfg(test)]
impl<T: TestRecords + ?Sized> TransactionTable for T {
    fn len(&self) -> usize {
        self.records().len()
    }
    fn get(&self, index: usize) -> Header {
        self.record(index).into()
    }
    fn stage_times(
        &self,
        index: usize,
    ) -> impl Iterator<Item = (&TransactionStage, u64, Option<u64>)> {
        self.record(index)
            .stages
            .iter()
            .map(|stage| (stage, stage.begin, stage.end))
    }
    fn geometry(&self, index: usize) -> std::borrow::Cow<'_, Transaction> {
        std::borrow::Cow::Borrowed(self.record(index))
    }
}

#[derive(Debug)]
pub(crate) struct RowIndex {
    nodes: Vec<Node>,
    spans: Vec<Span>,
    leaves: usize,
    block: usize,
    reservation: Option<Reservation>,
}

impl RowIndex {
    pub(super) fn available_bytes(budget: Option<&MemoryBudget>) -> usize {
        let bytes = budget.map_or(INDEX_LIMIT, |b| {
            (INDEX_LIMIT as u64)
                .min(b.limit().saturating_sub(b.used()))
                .min(b.object_limit()) as usize
        });
        if bytes < 2 * size_of::<Node>() {
            0
        } else {
            bytes
        }
    }

    pub(crate) fn build_sync<T: TransactionTable + ?Sized>(
        records: &T,
        budget: Option<&MemoryBudget>,
    ) -> Option<Self> {
        Self::build_filtered_sync(records, None, budget)
    }

    pub(crate) fn build_filtered_sync<T: TransactionTable + ?Sized>(
        records: &T,
        stage_filter: Option<StageAnchorFilter<'_>>,
        budget: Option<&MemoryBudget>,
    ) -> Option<Self> {
        let mut checkpoint = || std::future::ready(());
        let mut future = std::pin::pin!(Self::build_filtered(
            records,
            stage_filter,
            budget,
            &mut checkpoint
        ));
        match std::future::Future::poll(
            future.as_mut(),
            &mut std::task::Context::from_waker(std::task::Waker::noop()),
        ) {
            std::task::Poll::Ready(index) => index,
            std::task::Poll::Pending => unreachable!("synchronous RowIndex build never yields"),
        }
    }

    pub(crate) async fn build<T: TransactionTable + ?Sized, F: std::future::Future<Output = ()>>(
        records: &T,
        budget: Option<&MemoryBudget>,
        checkpoint: &mut impl FnMut() -> F,
    ) -> Option<Self> {
        Self::build_filtered(records, None, budget, checkpoint).await
    }

    async fn build_filtered<T: TransactionTable + ?Sized, F: std::future::Future<Output = ()>>(
        records: &T,
        stage_filter: Option<StageAnchorFilter<'_>>,
        budget: Option<&MemoryBudget>,
        checkpoint: &mut impl FnMut() -> F,
    ) -> Option<Self> {
        if records.is_empty() {
            return None;
        }
        let available = Self::available_bytes(budget);
        // Keep the hierarchy when the preferred leaves would exhaust the
        // budget. Leaf queries still inspect the exact records.
        let mut block = BLOCK;
        let mut leaves = records.len().div_ceil(block).checked_next_power_of_two()?;
        while leaves > available / (2 * size_of::<Node>()) {
            if leaves == 1 {
                return None;
            }
            leaves /= 2;
            block = block.checked_mul(2)?;
        }
        let count = leaves * 2;
        let node_bytes = count * size_of::<Node>();
        let limit = available.min(node_bytes + count * FRAGMENTS * size_of::<Span>());
        let reservation = match budget {
            Some(b) => Some(
                b.reserve_object("the pipeline row index", limit as u64)
                    .ok()?,
            ),
            None => None,
        };
        let mut nodes = Vec::new();
        nodes.try_reserve_exact(count).ok()?;
        for _ in 0..count {
            checkpoint().await;
            nodes.push(Node::default());
        }
        let mut result = Self {
            nodes,
            spans: Vec::new(),
            leaves,
            block,
            reservation,
        };
        let max_spans = (limit - node_bytes) / std::mem::size_of::<Span>();
        let mut union = Vec::with_capacity(FRAGMENTS + 1);
        let len = records.len();
        let leaf_count = len.div_ceil(block);
        for leaf in 0..leaf_count {
            let start = leaf * block;
            let end = (start + block).min(len);
            let mut node = Node::default();
            union.clear();
            let mut complete = true;
            for idx in start..end {
                let tx = records.get(idx);
                checkpoint().await;
                node.min_begin = node.min_begin.min(tx.begin);
                node.max_begin = node.max_begin.max(tx.begin);
                node.min_end = node.min_end.min(tx.end);
                node.max_end = node.max_end.max(tx.end);
                node.aborted |= tx.status == Status::Aborted;
                for span in filtered_geometry(tx, records.stage_times(idx), stage_filter) {
                    checkpoint().await;
                    node.begin = node.begin.min(span.begin);
                    node.end = node.end.max(span.end);
                    if complete {
                        insert(&mut union, span);
                        complete = union.len() <= FRAGMENTS;
                    }
                }
            }
            result.save(&mut node, complete.then_some(union.as_slice()), max_spans);
            result.nodes[leaves + leaf] = node;
        }
        for i in (1..leaves).rev() {
            checkpoint().await;
            let a = result.nodes[i * 2];
            let b = result.nodes[i * 2 + 1];
            let mut node = Node {
                begin: a.begin.min(b.begin),
                end: a.end.max(b.end),
                min_begin: a.min_begin.min(b.min_begin),
                max_begin: a.max_begin.max(b.max_begin),
                min_end: a.min_end.min(b.min_end),
                max_end: a.max_end.max(b.max_end),
                aborted: a.aborted || b.aborted,
                ..Node::default()
            };
            union.clear();
            let mut complete = a.len != INCOMPLETE && b.len != INCOMPLETE;
            if complete {
                for child in [a, b] {
                    for &span in result.summary(child) {
                        checkpoint().await;
                        insert(&mut union, span);
                        if union.len() > FRAGMENTS {
                            complete = false;
                            break;
                        }
                    }
                    if !complete {
                        break;
                    }
                }
            }
            result.save(&mut node, complete.then_some(union.as_slice()), max_spans);
            result.nodes[i] = node;
        }
        if let Some(r) = &mut result.reservation {
            let bytes = node_bytes + result.spans.capacity() * std::mem::size_of::<Span>();
            r.shrink(r.bytes() - bytes as u64)
                .expect("bounded index allocation");
        }
        Some(result)
    }

    fn save(&mut self, node: &mut Node, union: Option<&[Span]>, max_spans: usize) {
        node.len = INCOMPLETE;
        let Some(union) = union else {
            return;
        };
        let required = self.spans.len() + union.len();
        if required > max_spans {
            return;
        }
        if required > self.spans.capacity() {
            let capacity = required
                .max(self.spans.capacity().max(256).saturating_mul(2))
                .min(max_spans);
            if self
                .spans
                .try_reserve_exact(capacity - self.spans.len())
                .is_err()
            {
                return;
            }
        }
        node.union = self.spans.len() as u32;
        node.len = union.len() as u8;
        self.spans.extend_from_slice(union);
    }

    fn summary(&self, node: Node) -> &[Span] {
        &self.spans[node.union as usize..node.union as usize + node.len as usize]
    }

    pub(crate) fn raster<T: TransactionTable + ?Sized>(
        &self,
        records: &T,
        offset: usize,
        map: &PixelMap,
        mask: &mut PresenceMask,
    ) {
        self.raster_filtered(records, offset, None, map, mask);
    }

    pub(crate) fn raster_filtered<T: TransactionTable + ?Sized>(
        &self,
        records: &T,
        offset: usize,
        stage_filter: Option<StageAnchorFilter<'_>>,
        map: &PixelMap,
        mask: &mut PresenceMask,
    ) {
        self.visit_pixels(
            1,
            0..self.leaves * self.block,
            records,
            offset,
            stage_filter,
            map,
            mask,
        );
    }

    #[expect(clippy::too_many_arguments, reason = "recursive segment tree walk")]
    fn visit_pixels<T: TransactionTable + ?Sized>(
        &self,
        i: usize,
        rows: Range<usize>,
        records: &T,
        offset: usize,
        stage_filter: Option<StageAnchorFilter<'_>>,
        map: &PixelMap,
        mask: &mut PresenceMask,
    ) {
        let end = rows.end.min(records.len());
        if rows.start >= end {
            return;
        }
        let node = self.nodes[i];
        if node.begin > node.end {
            return;
        }
        let Some(y) = map
            .y
            .interval((offset + rows.start) as u64, (offset + end) as u64)
        else {
            return;
        };
        if map.x.interval(node.begin, node.end).is_none() && !map.x.contains(node.end) {
            return;
        }
        let full_y = map
            .y
            .inside((offset + rows.start) as u64, (offset + end) as u64, false);
        if y.len() == 1 && full_y {
            if map.x.inside(node.begin, node.end, true)
                && map.x.floor(node.begin) == map.x.floor(node.end)
            {
                let x = map.x.floor(node.begin) as usize;
                mask.fill(x..x + 1, y);
                return;
            }
            if node.len != INCOMPLETE {
                for span in self.summary(node) {
                    if let Some(x) = map.x.interval(span.begin, span.end) {
                        mask.fill(x, y.clone());
                    }
                }
                return;
            }
        }
        if i >= self.leaves {
            raster_source_range_filtered(records, rows.start..end, offset, stage_filter, map, mask);
        } else {
            let mid = usize::midpoint(rows.start, rows.end);
            self.visit_pixels(
                i * 2,
                rows.start..mid,
                records,
                offset,
                stage_filter,
                map,
                mask,
            );
            self.visit_pixels(
                i * 2 + 1,
                mid..rows.end,
                records,
                offset,
                stage_filter,
                map,
                mask,
            );
        }
    }

    pub(crate) fn raster_aborted<T: TransactionTable + ?Sized>(
        &self,
        records: &T,
        offset: usize,
        map: &PixelMap,
        mask: &mut PresenceMask,
    ) {
        self.visit_aborted(1, 0..self.leaves * self.block, records, offset, map, mask);
    }

    fn visit_aborted<T: TransactionTable + ?Sized>(
        &self,
        i: usize,
        rows: Range<usize>,
        records: &T,
        offset: usize,
        map: &PixelMap,
        mask: &mut PresenceMask,
    ) {
        let end = rows.end.min(records.len());
        if !self.nodes[i].aborted || rows.start >= end {
            return;
        }
        let Some(y) = map
            .y
            .interval((offset + rows.start) as u64, (offset + end) as u64)
        else {
            return;
        };
        if y.len() == 1
            && map
                .y
                .inside((offset + rows.start) as u64, (offset + end) as u64, false)
        {
            mask.fill(0..1, y);
            return;
        }
        if i >= self.leaves {
            for row in rows.start..end {
                if records.get(row).status == Status::Aborted {
                    map.aborted(row + offset, mask);
                }
            }
        } else {
            let mid = usize::midpoint(rows.start, rows.end);
            self.visit_aborted(i * 2, rows.start..mid, records, offset, map, mask);
            self.visit_aborted(i * 2 + 1, mid..rows.end, records, offset, map, mask);
        }
    }

    #[cfg(test)]
    pub(crate) fn activity<T: TransactionTable + ?Sized>(
        &self,
        records: &T,
        offset: usize,
        view: Viewport,
        visible: Range<f64>,
        anchor: f64,
        center: f64,
    ) -> Activity {
        self.activity_mapped(
            records,
            ActivityRows::All(offset),
            None,
            None,
            view,
            visible,
            anchor,
            center,
        )
    }

    /// Activity query over a monotonically mapped row coordinate space (e.g. a single source's
    /// stream ordinals mapped to merged panel rows via a strictly increasing reverse index).
    /// When `sort_meta` is `Some`, targets are anchored to each row's monotonic `sort_key`;
    /// when `stage_filter` is `Some`, hidden primary-lane stages are ignored in favor of the
    /// first visible primary-lane stage.
    #[expect(clippy::too_many_arguments, reason = "internal query parameters")]
    pub(super) fn activity_mapped<T: TransactionTable + ?Sized>(
        &self,
        records: &T,
        row_map: ActivityRows<'_>,
        sort_meta: Option<&[RowSortMeta]>,
        stage_filter: Option<StageAnchorFilter<'_>>,
        view: Viewport,
        visible: Range<f64>,
        anchor: f64,
        center: f64,
    ) -> Activity {
        let query = ActivityQuery {
            records,
            row_map,
            sort_meta,
            stage_filter,
            view,
            visible,
            anchor,
            center,
        };
        let mut activity = Activity::default();
        self.count_activity(1, 0..self.leaves * self.block, &query, &mut activity);
        if activity.above == 0 && activity.visible == 0 && activity.below == 0 {
            return activity;
        }
        let mut best = NO_TARGET;
        self.nearest(1, 0..self.leaves * self.block, &query, &mut best);
        activity.target = (best.3 != usize::MAX).then_some(best.3);
        activity
    }

    pub(crate) fn visit_overlapping<T: TransactionTable + ?Sized>(
        &self,
        records: &T,
        view: Viewport,
        limit: usize,
        visit: &mut impl FnMut(usize),
    ) {
        let mut visited = 0usize;
        self.walk_overlapping(
            1,
            0..self.leaves * self.block,
            records,
            view,
            limit,
            &mut visited,
            visit,
        );
    }

    #[expect(clippy::too_many_arguments, reason = "recursive segment tree walk")]
    fn walk_overlapping<T: TransactionTable + ?Sized>(
        &self,
        i: usize,
        rows: Range<usize>,
        records: &T,
        view: Viewport,
        limit: usize,
        visited: &mut usize,
        visit: &mut impl FnMut(usize),
    ) {
        if *visited >= limit {
            return;
        }
        let end = rows.end.min(records.len());
        let node = self.nodes[i];
        if rows.start >= end
            || node.min_begin as f64 > view.end
            || (node.max_end as f64) < view.start
        {
            return;
        }
        if i >= self.leaves {
            for idx in rows.start..end {
                if *visited >= limit {
                    return;
                }
                let tx = records.get(idx);
                if tx.begin as f64 <= view.end && tx.end as f64 >= view.start {
                    visit(idx);
                    *visited += 1;
                }
            }
        } else {
            let mid = usize::midpoint(rows.start, rows.end);
            self.walk_overlapping(i * 2, rows.start..mid, records, view, limit, visited, visit);
            self.walk_overlapping(
                i * 2 + 1,
                mid..rows.end,
                records,
                view,
                limit,
                visited,
                visit,
            );
        }
    }

    fn count_activity<T: TransactionTable + ?Sized>(
        &self,
        i: usize,
        rows: Range<usize>,
        query: &ActivityQuery<'_, T>,
        out: &mut Activity,
    ) {
        let records = query.records;
        let view = query.view;
        let visible = &query.visible;
        let end = rows.end.min(records.len());
        let node = self.nodes[i];
        let tree_lo = node.min_begin.min(node.begin) as f64;
        let tree_hi = node.max_end.max(node.end) as f64;
        if rows.start >= end || tree_lo > view.end || tree_hi < view.start {
            return;
        }
        let ranks = query.row_map.ranks(rows.start..end);
        if ranks.is_empty() {
            return;
        }
        let first = query.row_map.panel_row(ranks.start);
        let last_row = query.row_map.panel_row(ranks.end - 1);
        let last = last_row + 1;
        let zone = if last as f64 <= visible.start {
            0
        } else if first as f64 >= visible.end {
            2
        } else if first as f64 + 1.0 > visible.start && (last_row as f64) < visible.end {
            1
        } else {
            3
        };
        if zone != 3 && node.max_begin as f64 <= view.end && node.min_end as f64 >= view.start {
            match zone {
                0 => {
                    out.above += ranks.len();
                    out.nearest_above =
                        Some(out.nearest_above.map_or(last_row, |p| p.max(last_row)));
                }
                1 => out.visible += ranks.len(),
                _ => {
                    out.below += ranks.len();
                    out.nearest_below = Some(out.nearest_below.map_or(first, |p| p.min(first)));
                }
            }
        } else if i >= self.leaves {
            for rank in ranks {
                let tx = &*records.geometry(query.row_map.record(rank));
                if !tx_overlaps_view(tx, view) {
                    continue;
                }
                let row = query.row_map.panel_row(rank);
                if row as f64 + 1.0 <= visible.start {
                    out.above += 1;
                    out.nearest_above = Some(out.nearest_above.map_or(row, |p| p.max(row)));
                } else if row as f64 >= visible.end {
                    out.below += 1;
                    out.nearest_below = Some(out.nearest_below.map_or(row, |p| p.min(row)));
                } else {
                    out.visible += 1;
                }
            }
        } else {
            let mid = usize::midpoint(rows.start, rows.end);
            self.count_activity(i * 2, rows.start..mid, query, out);
            self.count_activity(i * 2 + 1, mid..rows.end, query, out);
        }
    }

    fn target_bound<T: TransactionTable + ?Sized>(
        &self,
        i: usize,
        rows: &Range<usize>,
        query: &ActivityQuery<'_, T>,
    ) -> TargetScore {
        let records = query.records;
        let view = query.view;
        let anchor = query.anchor;
        let center = query.center;
        let end = rows.end.min(records.len());
        let node = self.nodes[i];
        let tree_lo = node.min_begin.min(node.begin) as f64;
        let tree_hi = node.max_end.max(node.end) as f64;
        if rows.start >= end || tree_lo > view.end || tree_hi < view.start {
            return NO_TARGET;
        }
        let ranks = query.row_map.ranks(rows.start..end);
        if ranks.is_empty() {
            return NO_TARGET;
        }
        let first = query.row_map.panel_row(ranks.start);
        let last_row = query.row_map.panel_row(ranks.end - 1);
        let distance = if query.stage_filter.is_some() {
            // Every primary-lane stage begin and fallback timestamp lies within
            // `[min(min_begin, begin), max(max_end, end)]`, so this bounds every leaf score.
            (tree_lo - anchor).max(anchor - tree_hi).max(0.0)
        } else if let Some(meta) = query.sort_meta {
            // `meta` is ordered by non-decreasing `sort_key` and `row_map` is strictly
            // increasing, so `first`..=`last_row` tightly bounds the subtree's sort keys.
            let min_key = meta[first].sort_key as f64;
            let max_key = meta[last_row].sort_key as f64;
            (min_key - anchor).max(anchor - max_key).max(0.0)
        } else {
            (node.min_begin as f64 - anchor)
                .max(anchor - node.max_end as f64)
                .max(0.0)
        };
        let row_distance = (first as f64 + 0.5 - center)
            .max(center - (last_row as f64 + 0.5))
            .max(0.0);
        (0, distance, row_distance, first)
    }

    fn nearest<T: TransactionTable + ?Sized>(
        &self,
        i: usize,
        rows: Range<usize>,
        query: &ActivityQuery<'_, T>,
        best: &mut TargetScore,
    ) {
        if i >= self.leaves {
            for rank in query
                .row_map
                .ranks(rows.start..rows.end.min(query.records.len()))
            {
                let tx = &*query.records.geometry(query.row_map.record(rank));
                if !tx_overlaps_view(tx, query.view) {
                    continue;
                }
                let row = query.row_map.panel_row(rank);
                let score = activity_target_score(
                    row,
                    tx,
                    query.sort_meta.map(|meta| meta[row]),
                    query.stage_filter,
                    query.anchor,
                    query.center,
                );
                if score < *best {
                    *best = score;
                }
            }
        } else {
            let mid = usize::midpoint(rows.start, rows.end);
            // Visit the most promising time range first. Row proximity alone can
            // walk millions of improving candidates on the way to a distant cursor.
            let child = |index, range| (self.target_bound(index, &range, query), index, range);
            let mut children = [
                child(i * 2, rows.start..mid),
                child(i * 2 + 1, mid..rows.end),
            ];
            if children[1].0 < children[0].0 {
                children.swap(0, 1);
            }
            for (bound, child, rows) in children {
                if bound >= *best {
                    break;
                }
                self.nearest(child, rows, query, best);
            }
        }
    }

    pub(crate) fn scale_times(&mut self, scale: u64) {
        for node in &mut self.nodes {
            if node.begin <= node.end {
                node.begin = node.begin.saturating_mul(scale);
                node.end = node.end.saturating_mul(scale);
            }
            if node.min_begin <= node.max_begin {
                node.min_begin = node.min_begin.saturating_mul(scale);
                node.max_begin = node.max_begin.saturating_mul(scale);
            }
            if node.min_end <= node.max_end {
                node.min_end = node.min_end.saturating_mul(scale);
                node.max_end = node.max_end.saturating_mul(scale);
            }
        }
        for span in &mut self.spans {
            span.begin = span.begin.saturating_mul(scale);
            span.end = span.end.saturating_mul(scale);
        }
    }
}

type TargetScore = (u8, f64, f64, usize);
const NO_TARGET: TargetScore = (u8::MAX, f64::INFINITY, f64::INFINITY, usize::MAX);

#[derive(Clone, Copy)]
pub(super) enum ActivityRows<'a> {
    All(usize),
    /// Generator index, with ordinals mapped to increasing panel rows.
    Stream(&'a [u32]),
    /// Merged index, restricted to a sorted list of panel rows.
    Subset(&'a [u32]),
}

impl ActivityRows<'_> {
    fn ranks(self, rows: Range<usize>) -> Range<usize> {
        match self {
            Self::Subset(selected) => {
                let rank = |row| selected.partition_point(|&r| (r as usize) < row);
                rank(rows.start)..rank(rows.end)
            }
            _ => rows,
        }
    }

    fn record(self, rank: usize) -> usize {
        match self {
            Self::Subset(selected) => selected[rank] as usize,
            _ => rank,
        }
    }

    fn panel_row(self, rank: usize) -> usize {
        match self {
            Self::All(offset) => offset + rank,
            Self::Stream(rows) | Self::Subset(rows) => rows[rank] as usize,
        }
    }
}

struct ActivityQuery<'a, T: TransactionTable + ?Sized> {
    records: &'a T,
    row_map: ActivityRows<'a>,
    sort_meta: Option<&'a [RowSortMeta]>,
    stage_filter: Option<StageAnchorFilter<'a>>,
    view: Viewport,
    visible: Range<f64>,
    anchor: f64,
    center: f64,
}

fn filtered_geometry<'a>(
    tx: Header,
    stages: impl Iterator<Item = (&'a TransactionStage, u64, Option<u64>)> + 'a,
    stage_filter: Option<StageAnchorFilter<'a>>,
) -> impl Iterator<Item = Span> + 'a {
    let mut stages = stages.peekable();
    let fallback = stages.peek().is_none().then_some(Span {
        begin: tx.begin,
        end: tx.end,
    });
    stages
        .filter(move |(stage, _, _)| stage_filter.is_none_or(|f| !f.is_stage_hidden(stage)))
        .map(move |(_, begin, end)| Span {
            begin,
            end: end.unwrap_or(tx.end).max(begin),
        })
        .chain(fallback)
}

impl Span {
    fn joins(self, next: Self) -> bool {
        next.begin < self.end
            || (next.begin == self.end && (next.end > next.begin || self.begin == self.end))
    }
}

fn insert(union: &mut Vec<Span>, span: Span) {
    let i = union.partition_point(|s| (s.begin, s.end) <= (span.begin, span.end));
    union.insert(i, span);
    let mut len = 0;
    for i in 0..union.len() {
        let span = union[i];
        if len > 0 && union[len - 1].joins(span) {
            union[len - 1].end = union[len - 1].end.max(span.end);
        } else {
            union[len] = span;
            len += 1;
        }
    }
    union.truncate(len);
}

pub(crate) fn raster_source<T: TransactionTable + ?Sized>(
    records: &T,
    offset: usize,
    map: &PixelMap,
    mask: &mut PresenceMask,
) {
    raster_source_range_filtered(records, 0..records.len(), offset, None, map, mask);
}

pub(crate) fn raster_source_filtered<T: TransactionTable + ?Sized>(
    records: &T,
    offset: usize,
    stage_filter: Option<StageAnchorFilter<'_>>,
    map: &PixelMap,
    mask: &mut PresenceMask,
) {
    raster_source_range_filtered(records, 0..records.len(), offset, stage_filter, map, mask);
}

fn raster_source_range_filtered<T: TransactionTable + ?Sized>(
    records: &T,
    range: Range<usize>,
    offset: usize,
    stage_filter: Option<StageAnchorFilter<'_>>,
    map: &PixelMap,
    mask: &mut PresenceMask,
) {
    for row in range {
        let Some(y) = map
            .y
            .interval((offset + row) as u64, (offset + row + 1) as u64)
        else {
            continue;
        };
        let tx = records.get(row);
        let mut spans = filtered_geometry(tx, records.stage_times(row), stage_filter).peekable();
        while let Some(mut span) = spans.next() {
            // A point at the excluded right endpoint can light the next pixel.
            while let Some(next) =
                spans.next_if(|next| next.begin >= span.begin && span.joins(*next))
            {
                span.end = span.end.max(next.end);
            }
            if let Some(x) = map.x.interval(span.begin, span.end) {
                mask.fill(x, y.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        geometry::Rect,
        pipeline::{raster::oracle, rows::RowView},
    };
    use volna_trace::data::transactions::{SpanKind, TrackRef, TransactionRef, TransactionStage};

    fn tx(id: u64, begin: u64, end: u64, spans: &[(u64, Option<u64>)]) -> Transaction {
        Transaction {
            id: TransactionRef(id),
            generator: TrackRef(1),
            begin,
            end,
            status: if id.is_multiple_of(7) {
                Status::Aborted
            } else {
                Status::Open
            },
            kind: SpanKind::Unspecified,
            parent: None,
            attributes: Default::default(),
            events: vec![],
            stages: spans
                .iter()
                .enumerate()
                .map(|(i, &(begin, end))| TransactionStage {
                    id: TransactionRef(((id + 1) << 32) | i as u64),
                    generator: None,
                    name: "stage".into(),
                    lane: (i % 2).to_string().into(),
                    begin,
                    end,
                    attributes: vec![],
                })
                .collect(),
        }
    }
    fn build(records: &[Transaction], budget: Option<&MemoryBudget>) -> Option<RowIndex> {
        let mut checkpoint = || std::future::ready(());
        let mut future = std::pin::pin!(RowIndex::build(records, budget, &mut checkpoint));
        match std::future::Future::poll(
            future.as_mut(),
            &mut std::task::Context::from_waker(std::task::Waker::noop()),
        ) {
            std::task::Poll::Ready(index) => index,
            std::task::Poll::Pending => unreachable!(),
        }
    }
    #[test]
    fn hierarchy_and_source_match_inverse_footprints_across_scales_clips_and_phases() {
        let mut seed = 0x37ab_cdef_u64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let records: Vec<_> = (0..83)
            .map(|row| {
                let spans: Vec<_> = (0..row % 7)
                    .map(|i| {
                        let a = (random() % 200) * 10;
                        (
                            a,
                            if i % 5 == 0 {
                                None
                            } else {
                                Some(a + random() % 9)
                            },
                        )
                    })
                    .collect();
                tx(row, row * 2, row * 2 + 20, &spans)
            })
            .collect();
        let index = build(&records, None).unwrap();
        assert!(index.nodes.iter().any(|n| n.len == INCOMPLETE));
        let constrained = build(&records, Some(&MemoryBudget::new(512))).unwrap();
        for case in 0..120 {
            let index = if case % 3 == 0 { &constrained } else { &index };
            let scale = [1.0, 1.25, 1.5, 2.0][case % 4];
            let ui_zoom = [0.75, 1.0, 1.5][case % 3];
            let map = PixelMap::new(
                Rect::from_xywh(0.37, 0.23, 23.0, 9.0),
                Viewport {
                    start: (random() % 220) as f64 * 5.0 - 20.75,
                    end: (random() % 100 + 240) as f64 * 5.0 + 0.125,
                },
                RowView {
                    top: (random() % 95) as f64 - 10.25,
                    row_px: [0.03, 0.13, 0.5, 1.3][case % 4] * ui_zoom,
                },
                scale,
            );
            let expected = oracle(&records, 7, &map);
            let mut actual = map.mask();
            index.raster(&records, 7, &map, &mut actual);
            assert_eq!(actual, expected, "hierarchy case {case}");
            let mut actual = map.mask();
            raster_source(&records, 7, &map, &mut actual);
            assert_eq!(actual, expected, "fallback case {case}");
            let mut aborted = map.aborted_mask();
            index.raster_aborted(&records, 7, &map, &mut aborted);
            let mut expected_aborted = map.aborted_mask();
            for (row, tx) in records.iter().enumerate() {
                if tx.status == Status::Aborted {
                    map.aborted(row + 7, &mut expected_aborted);
                }
            }
            assert_eq!(aborted, expected_aborted);
        }
    }

    #[test]
    fn terminal_points_gaps_outliers_and_late_ticks_survive_aggregation() {
        for origin in [0, 1u64 << 60, u64::MAX - 32768] {
            let records = vec![
                tx(
                    0,
                    origin,
                    origin + 4,
                    &[
                        (origin + 10, Some(origin + 30)),
                        (origin + 50, Some(origin + 70)),
                        (origin + 70, Some(origin + 70)),
                    ],
                ),
                tx(1, origin + 1, origin + 92, &[(origin + 90, None)]),
            ];
            let index = build(&records, None).unwrap();
            let map = PixelMap::new(
                Rect::from_xywh(0.0, 0.0, 16.0, 2.0),
                Viewport {
                    start: origin as f64,
                    end: origin as f64 + 32768.0,
                },
                RowView {
                    top: 0.0,
                    row_px: 0.5,
                },
                1.0,
            );
            let mut actual = map.mask();
            index.raster(&records, 0, &map, &mut actual);
            assert_eq!(actual, oracle(&records, 0, &map));
        }
        let records = vec![tx(
            0,
            0,
            80,
            &[
                (10, Some(30)),
                (50, Some(70)),
                (70, Some(70)),
                (80, Some(80)),
            ],
        )];
        let map = PixelMap::new(
            Rect::from_xywh(0.0, 0.0, 8.0, 1.0),
            Viewport {
                start: 0.0,
                end: 80.0,
            },
            RowView {
                top: 0.0,
                row_px: 1.0,
            },
            1.0,
        );
        let mut actual = map.mask();
        build(&records, None)
            .unwrap()
            .raster(&records, 0, &map, &mut actual);
        assert_eq!(
            (0..8).map(|x| actual.contains(x, 0)).collect::<Vec<_>>(),
            [false, true, true, false, false, true, true, true]
        );
    }

    #[test]
    fn lifetime_counts_and_nearest_targets_match_a_scan() {
        let records: Vec<_> = (0..1003)
            .map(|row| tx(row, row * 3, row * 3 + (row * 37) % 800, &[]))
            .collect();
        let index = build(&records, None).unwrap();
        for case in 0..200 {
            let view = Viewport {
                start: f64::from(case * 13) + 0.25,
                end: f64::from(case * 13 + case % 53) + 0.75,
            };
            let visible = f64::from(case * 7) + 0.13..f64::from(case * 7 + 70) + 0.87;
            let anchor = view.start + view.width() * 0.5;
            let center = visible.start.midpoint(visible.end);
            let actual = index.activity(&records, 11, view, visible.clone(), anchor, center);
            let mut expected = Activity::default();
            let mut best = (f64::INFINITY, f64::INFINITY, usize::MAX);
            for (row, tx) in records.iter().enumerate() {
                if (tx.end as f64) < view.start || tx.begin as f64 > view.end {
                    continue;
                }
                let row = row + 11;
                if row as f64 + 1.0 <= visible.start {
                    expected.above += 1;
                    expected.nearest_above = Some(row);
                } else if row as f64 >= visible.end {
                    expected.below += 1;
                    expected.nearest_below.get_or_insert(row);
                } else {
                    expected.visible += 1;
                }
                let score = (
                    (tx.begin as f64 - anchor)
                        .max(anchor - tx.end as f64)
                        .max(0.0),
                    (row as f64 + 0.5 - center).abs(),
                    row,
                );
                if score < best {
                    best = score;
                    expected.target = Some(row);
                }
            }
            assert_eq!(
                (
                    actual.above,
                    actual.visible,
                    actual.below,
                    actual.nearest_above,
                    actual.nearest_below,
                    actual.target
                ),
                (
                    expected.above,
                    expected.visible,
                    expected.below,
                    expected.nearest_above,
                    expected.nearest_below,
                    expected.target
                ),
                "case {case}"
            );
        }
    }

    #[test]
    fn optional_admission_and_missing_unions_preserve_exact_output() {
        let records: Vec<_> = (0..100)
            .map(|row| tx(row, row, row + 10, &[(row, Some(row + 2))]))
            .collect();
        let budget = MemoryBudget::new(0);
        assert!(build(&records, Some(&budget)).is_none());
        let bytes =
            records.len().div_ceil(BLOCK).next_power_of_two() * 2 * std::mem::size_of::<Node>();
        budget.set_limit(bytes as u64);
        let index = build(&records, Some(&budget)).unwrap();
        assert!(index.spans.is_empty());
        assert_eq!(budget.used(), bytes as u64);
        let map = PixelMap::new(
            Rect::from_xywh(0.37, 0.23, 23.0, 9.0),
            Viewport {
                start: 0.0,
                end: 120.0,
            },
            RowView {
                top: 0.0,
                row_px: 0.05,
            },
            1.5,
        );
        let mut actual = map.mask();
        index.raster(&records, 0, &map, &mut actual);
        assert_eq!(actual, oracle(&records, 0, &map));
        drop(index);
        assert_eq!(budget.used(), 0);
    }

    struct CountingTable<'a> {
        records: &'a [Transaction],
        reads: std::cell::Cell<usize>,
    }

    impl TestRecords for CountingTable<'_> {
        fn records(&self) -> &[Transaction] {
            self.records
        }
        fn record(&self, i: usize) -> &Transaction {
            self.reads.set(self.reads.get() + 1);
            &self.records[i]
        }
    }

    #[test]
    fn panning_past_activity_skips_records_even_with_a_minimal_index() {
        let records: Vec<_> = (0..1000).map(|row| tx(row, row, row + 1, &[])).collect();
        let budget = MemoryBudget::new(2 * size_of::<Node>() as u64);
        let index = build(&records, Some(&budget)).unwrap();
        let table = CountingTable {
            records: &records,
            reads: Default::default(),
        };
        let view = Viewport {
            start: 2000.0,
            end: 3000.0,
        };
        let activity = index.activity(&table, 0, view, 0.0..1000.0, 2500.0, 500.0);
        assert_eq!(activity.target, None);
        assert_eq!(table.reads.get(), 0);
    }

    #[test]
    fn zoomed_out_cursor_jumps_find_activity_without_scanning_intervening_rows() {
        use super::super::stages::{StageAnchorFilter, StageVisibility};

        let records: Vec<_> = (0..10_000u64)
            .map(|row| {
                tx(
                    row,
                    row * 10,
                    row * 10 + 8,
                    &[(row * 10, Some(row * 10 + 8))],
                )
            })
            .collect();
        let index = build(&records, None).unwrap();
        let mut vis = StageVisibility::default();
        vis.toggle("stage".into());
        let filter = Some(StageAnchorFilter {
            visibility: &vis,
            primary_lane: "0",
        });

        let table = CountingTable {
            records: &records,
            reads: Default::default(),
        };
        let view = Viewport {
            start: 0.0,
            end: 100_000.0,
        };
        let odd_rows: Vec<_> = (1..10_000).step_by(2).collect();
        let focused = index.activity_mapped(
            &table,
            ActivityRows::Subset(&odd_rows),
            None,
            None,
            view,
            5000.0..6000.0,
            98_000.0,
            5500.0,
        );
        assert_eq!(focused.target, Some(9799));
        assert_eq!(focused.nearest_above, Some(4999));
        assert_eq!(focused.nearest_below, Some(6001));
        assert_eq!(
            (focused.above, focused.visible, focused.below),
            (2500, 500, 2000)
        );
        assert!(table.reads.get() < 512);

        for stage_filter in [None, filter] {
            for target in [5000, 9800, 100] {
                table.reads.set(0);
                let act = index.activity_mapped(
                    &table,
                    ActivityRows::All(0),
                    None,
                    stage_filter,
                    view,
                    0.0..10_000.0,
                    (target * 10) as f64,
                    5000.0,
                );
                assert_eq!(act.target, Some(target));
                assert_eq!(act.visible, 10_000);
                assert!(
                    table.reads.get() < 512,
                    "cursor jump to row {target} read {} of 10,000 rows",
                    table.reads.get()
                );
            }
        }
    }

    #[test]
    fn cancelling_index_construction_releases_its_private_reservation() {
        use std::{
            future::{Future, poll_fn},
            task::{Context, Poll, Waker},
        };
        let records: Vec<_> = (0..1000).map(|row| tx(row, row, row + 10, &[])).collect();
        let budget = MemoryBudget::new(INDEX_LIMIT as u64);
        let mut checkpoint = || poll_fn(|_| Poll::<()>::Pending);
        let mut future = Box::pin(RowIndex::build(&records, Some(&budget), &mut checkpoint));
        assert!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert!(budget.used() > 0);
        drop(future);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn placement_scales_geometry_and_lifetimes_with_the_source() {
        let mut records = vec![tx(0, 1, 4, &[(0, Some(2)), (9, None)]), tx(1, 3, 8, &[])];
        let mut index = build(&records, None).unwrap();
        index.scale_times(1000);
        for tx in &mut records {
            tx.begin *= 1000;
            tx.end *= 1000;
            for stage in &mut tx.stages {
                stage.begin *= 1000;
                stage.end = stage.end.map(|e| e * 1000);
            }
        }
        let map = PixelMap::new(
            Rect::from_xywh(0.37, 0.23, 23.0, 9.0),
            Viewport {
                start: 0.0,
                end: 10000.0,
            },
            RowView {
                top: 0.0,
                row_px: 0.13,
            },
            1.5,
        );
        let mut actual = map.mask();
        index.raster(&records, 0, &map, &mut actual);
        assert_eq!(actual, oracle(&records, 0, &map));
        let fresh = build(&records, None).unwrap();
        let activity = index.activity(
            &records,
            0,
            Viewport {
                start: 2000.0,
                end: 5000.0,
            },
            0.0..1.0,
            3000.0,
            0.5,
        );
        let expected = fresh.activity(
            &records,
            0,
            Viewport {
                start: 2000.0,
                end: 5000.0,
            },
            0.0..1.0,
            3000.0,
            0.5,
        );
        assert_eq!(
            (
                activity.above,
                activity.visible,
                activity.below,
                activity.target
            ),
            (
                expected.above,
                expected.visible,
                expected.below,
                expected.target
            )
        );
    }
}
