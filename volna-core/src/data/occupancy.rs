//! Exact concurrency integrals and a peak hierarchy over transaction boundaries.

use crate::data::admission::{PackedIndices, Storage};
use volna_trace::data::pipeline::Header;
use volna_trace::data::transactions::{Status, Transaction};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OccupancySample {
    pub average: f64,
    pub peak: usize,
    pub failed: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OccupancyBin {
    pub average: f64,
    pub failed: bool,
    pub has_points: bool,
}

// Keep integer differences exact so short bursts remain measurable after
// very large accumulated lifetimes.
#[derive(Clone, Copy, Default)]
struct Integral {
    whole: u128,
    fraction: f64,
}

impl Integral {
    fn at(time: f64, boundary: u64, count: usize, integral: u128) -> Self {
        let integer = time.max(0.0).floor() as u64;
        Self {
            whole: integral + u128::from(integer - boundary) * count as u128,
            fraction: (time.max(0.0) - integer as f64) * count as f64,
        }
    }

    fn since(self, start: Self) -> f64 {
        ((self.whole - start.whole) as f64 + self.fraction - start.fraction).max(0.0)
    }
}

#[derive(Clone, Copy, Default)]
struct ActivityPrefix {
    duration: Integral,
    failed_duration: Integral,
    points: usize,
    failed_points: usize,
}

impl ActivityPrefix {
    fn since(self, start: Self, width: f64) -> OccupancyBin {
        OccupancyBin {
            average: self.duration.since(start.duration) / width,
            failed: self.failed_duration.since(start.failed_duration) > 0.0
                || self.failed_points > start.failed_points,
            has_points: self.points > start.points,
        }
    }
}

// Only the two partial blocks at a query's edges require individual counts.
const BLOCK: usize = 32;

#[derive(Debug)]
enum Times {
    Relative { base: u64, offset: usize },
    Wide { offset: usize },
}

#[derive(Debug)]
struct Boundaries {
    groups: Vec<Times>,
    relative: Vec<u16>,
    wide: Vec<u64>,
}

impl Boundaries {
    fn new(storage: &mut Storage, unique: usize, relative: usize) -> anyhow::Result<Self> {
        Ok(Self {
            groups: storage.vec(unique.div_ceil(BLOCK))?,
            relative: storage.vec(relative)?,
            wide: storage.vec(unique - relative)?,
        })
    }
    fn len(&self) -> usize {
        self.relative.len() + self.wide.len()
    }
    fn push(&mut self, times: &[u64]) {
        let base = times[0];
        let last = *times.last().unwrap();
        if u16::try_from(last - base).is_ok() {
            self.groups.push(Times::Relative {
                base,
                offset: self.relative.len(),
            });
            self.relative
                .extend(times.iter().map(|&time| (time - base) as u16));
        } else {
            self.groups.push(Times::Wide {
                offset: self.wide.len(),
            });
            self.wide.extend_from_slice(times);
        }
    }
    fn get(&self, i: usize) -> u64 {
        let local = i % BLOCK;
        match self.groups[i / BLOCK] {
            Times::Relative { base, offset } => base + u64::from(self.relative[offset + local]),
            Times::Wide { offset } => self.wide[offset + local],
        }
    }
    fn partition_point(&self, before: impl Fn(u64) -> bool) -> usize {
        let next = self.groups.partition_point(|group| {
            before(match *group {
                Times::Relative { base, .. } => base,
                Times::Wide { offset } => self.wide[offset],
            })
        });
        if next == 0 {
            return 0;
        }
        let start = (next - 1) * BLOCK;
        let n = (self.len() - start).min(BLOCK);
        start
            + match self.groups[next - 1] {
                Times::Relative { base, offset } => self.relative[offset..offset + n]
                    .partition_point(|&dt| before(base + u64::from(dt))),
                Times::Wide { offset } => {
                    self.wide[offset..offset + n].partition_point(|&t| before(t))
                }
            }
    }
    fn bytes(&self) -> usize {
        self.groups.capacity() * size_of::<Times>()
            + self.relative.capacity() * size_of::<u16>()
            + self.wide.capacity() * size_of::<u64>()
    }
}

#[derive(Debug)]
pub struct Occupancy {
    times: Boundaries,
    counts: PackedIndices,
    integrals: Vec<u128>,
    peaks: PackedIndices,
    failures: Vec<bool>,
    leaves: usize,
    error_points: Vec<u64>,
    points: Vec<u64>,
    failed_counts: PackedIndices,
    failed_integrals: Vec<u128>,
    _reservation: Option<volna_trace::remote::memory::Reservation>,
}

impl Occupancy {
    pub fn build(
        records: &[Transaction],
        budget: Option<&volna_trace::remote::memory::MemoryBudget>,
    ) -> anyhow::Result<Self> {
        Self::build_records(records.iter().map(Header::from), budget)
    }

    pub(crate) fn build_sources(
        sources: &[std::sync::Arc<super::loaded_tracks::LoadedGenerator>],
        budget: &volna_trace::remote::memory::MemoryBudget,
    ) -> anyhow::Result<Self> {
        Self::build_records(sources.iter().flat_map(|s| s.headers()), Some(budget))
    }

    pub(crate) fn build_records(
        records: impl Iterator<Item = Header> + Clone,
        budget: Option<&volna_trace::remote::memory::MemoryBudget>,
    ) -> anyhow::Result<Self> {
        let mut storage = Storage::new("the occupancy summary", size_of::<Self>(), budget)?;
        let (mut spans, mut points, mut errors) = (0usize, 0usize, 0usize);
        let mut has_errors = false;
        for tx in records.clone() {
            if tx.begin < tx.end {
                spans += 1;
                has_errors |= tx.status == Status::Error;
            } else {
                points += 1;
                errors += usize::from(tx.status == Status::Error);
            }
        }
        let mut events = storage.vec(
            spans
                .checked_mul(2)
                .ok_or_else(|| anyhow::anyhow!("occupancy size overflow"))?,
        )?;
        let mut error_points = storage.vec(errors)?;
        let mut all_points = storage.vec(points)?;
        for tx in records {
            if tx.begin == tx.end {
                all_points.push(tx.begin);
            }
            if tx.begin < tx.end {
                let failed = i8::from(tx.status == Status::Error);
                events.push((tx.begin, 1i8, failed));
                events.push((tx.end, -1, -failed));
            } else if tx.status == Status::Error {
                error_points.push(tx.begin);
            }
        }
        error_points.sort_unstable();
        all_points.sort_unstable();
        events.sort_unstable_by_key(|event| event.0);
        let changes = || {
            events.chunk_by(|a, b| a.0 == b.0).filter_map(|group| {
                let (mut count, mut failed) = (0i64, 0i64);
                for &(_, delta, error) in group {
                    count += i64::from(delta);
                    failed += i64::from(error);
                }
                (count != 0 || failed != 0).then_some((group[0].0, count, failed))
            })
        };
        let mut unique = 0usize;
        let mut relative = 0;
        let mut base = 0;
        let mut maximum = 0;
        let mut count = 0i64;
        let mut last = 0;
        for (time, change, _) in changes() {
            if unique.is_multiple_of(BLOCK) {
                base = time;
            }
            unique += 1;
            if unique.is_multiple_of(BLOCK) && u16::try_from(time - base).is_ok() {
                relative += BLOCK;
            }
            last = time;
            count += change;
            maximum = maximum.max(count as usize);
        }
        if u16::try_from(last - base).is_ok() {
            relative += unique % BLOCK;
        }
        let blocks = unique.div_ceil(BLOCK);
        let leaves = blocks.max(1).next_power_of_two();
        let mut peaks = PackedIndices::new(&mut storage, 2 * leaves, maximum)?;
        for _ in 0..2 * leaves {
            peaks.push(0);
        }
        let mut failures = storage.vec(if has_errors { 2 * leaves } else { 0 })?;
        if has_errors {
            failures.resize(2 * leaves, false);
        }
        let mut times = Boundaries::new(&mut storage, unique, relative)?;
        let mut batch = Vec::with_capacity(BLOCK);
        let mut counts = PackedIndices::new(&mut storage, unique, maximum)?;
        let mut integrals = storage.vec(blocks)?;
        let mut failed_counts =
            PackedIndices::new(&mut storage, if has_errors { unique } else { 0 }, maximum)?;
        let mut failed_integrals = storage.vec(if has_errors { blocks } else { 0 })?;
        let mut failed_integral = 0u128;
        let (mut count, mut failed, mut integral, mut previous) = (0i64, 0i64, 0u128, 0);
        for (time, delta, error) in changes() {
            integral += u128::from(time - previous) * count as u128;
            failed_integral += u128::from(time - previous) * failed as u128;
            count += delta;
            failed += error;
            previous = time;
            let leaf = leaves + times.groups.len();
            peaks.set(leaf, peaks.get(leaf).max(count as usize));
            if has_errors {
                failures[leaf] |= failed > 0;
            }
            if batch.is_empty() {
                integrals.push(integral);
                if has_errors {
                    failed_integrals.push(failed_integral);
                }
            }
            batch.push(time);
            if batch.len() == BLOCK {
                times.push(&batch);
                batch.clear();
            }
            counts.push(count as usize);
            if has_errors {
                failed_counts.push(failed as usize);
            }
        }
        if !batch.is_empty() {
            times.push(&batch);
        }
        storage.release(events)?;
        for i in (1..leaves).rev() {
            peaks.set(i, peaks.get(2 * i).max(peaks.get(2 * i + 1)));
            if has_errors {
                failures[i] = failures[2 * i] || failures[2 * i + 1];
            }
        }

        Ok(Self {
            times,
            counts,
            integrals,
            peaks,
            failures,
            leaves,
            error_points,
            points: all_points,
            failed_counts,
            failed_integrals,
            _reservation: storage.finish(),
        })
    }

    #[must_use]
    pub fn at(&self, time: u64) -> (usize, bool) {
        let n = self.times.partition_point(|t| t <= time);
        let (count, failed) = n.checked_sub(1).map_or((0, false), |i| self.boundary(i));
        (
            count,
            failed || self.error_points.binary_search(&time).is_ok(),
        )
    }

    fn peak(&self, node: usize) -> (usize, bool) {
        (
            self.peaks.get(node),
            self.failures.get(node).copied().unwrap_or(false),
        )
    }

    fn boundary(&self, i: usize) -> (usize, bool) {
        (
            self.counts.get(i),
            !self.failed_integrals.is_empty() && self.failed_counts.get(i) > 0,
        )
    }

    #[must_use]
    pub fn maximum(&self) -> usize {
        self.peaks.get(1)
    }

    #[must_use]
    pub fn sample(&self, start: f64, end: f64) -> OccupancySample {
        if start >= end || end <= 0.0 {
            return OccupancySample::default();
        }
        let initial = self.times.partition_point(|t| at_or_before(t, start));
        let first = initial.saturating_sub(1);
        let last = self.times.partition_point(|t| before(t, end));
        if initial == last {
            let (count, failed) = initial
                .checked_sub(1)
                .map_or((0, false), |i| self.boundary(i));
            return OccupancySample {
                average: count as f64,
                peak: count,
                failed: failed || self.has_error_point(start, end),
            };
        }
        let mut peak = (0, false);
        let mut left = first;
        let mut right = last;
        while left < right && !left.is_multiple_of(BLOCK) {
            peak = combine(peak, self.boundary(left));
            left += 1;
        }
        while left < right && !right.is_multiple_of(BLOCK) {
            right -= 1;
            peak = combine(peak, self.boundary(right));
        }
        let (mut a, mut b) = (self.leaves + left / BLOCK, self.leaves + right / BLOCK);
        while a < b {
            if a % 2 == 1 {
                peak = combine(peak, self.peak(a));
                a += 1;
            }
            if b % 2 == 1 {
                b -= 1;
                peak = combine(peak, self.peak(b));
            }
            a /= 2;
            b /= 2;
        }
        OccupancySample {
            average: self
                .integral_at(end, last)
                .since(self.integral_at(start, initial))
                / (end - start),
            peak: peak.0,
            failed: peak.1 || self.has_error_point(start, end),
        }
    }

    /// Samples equal time bins without allocating or scanning transactions.
    /// Point records mark their bin without contributing to its average.
    /// Empty or non-finite windows yield no bins.
    pub fn bins(
        &self,
        start: f64,
        end: f64,
        count: usize,
    ) -> impl Iterator<Item = OccupancyBin> + '_ {
        let span = end - start;
        let count = if start.is_finite() && end.is_finite() && span.is_finite() && span > 0.0 {
            count
        } else {
            0
        };
        let step = span / count.max(1) as f64;
        let previous = (start, self.prefix_at(start));
        (0..count).scan(previous, move |(previous_time, previous), i| {
            let time = if i + 1 == count {
                end
            } else {
                start + (i + 1) as f64 * step
            };
            let next = self.prefix_at(time);
            let sample = if time > *previous_time {
                next.since(*previous, time - *previous_time)
            } else if time < 0.0 {
                OccupancyBin::default()
            } else {
                // Adjacent boundaries can coincide beyond f64's integer precision.
                let time = time.floor() as u64;
                let (count, failed) = self.at(time);
                OccupancyBin {
                    average: count as f64,
                    failed,
                    has_points: self.points.binary_search(&time).is_ok(),
                }
            };
            *previous = next;
            *previous_time = time;
            Some(sample)
        })
    }

    fn prefix_at(&self, time: f64) -> ActivityPrefix {
        let integer = time.max(0.0).floor() as u64;
        let index = self.times.partition_point(|t| t <= integer).checked_sub(1);
        let mut prefix = ActivityPrefix {
            points: self.points.partition_point(|&t| before(t, time)),
            failed_points: self.error_points.partition_point(|&t| before(t, time)),
            ..Default::default()
        };
        if let Some(i) = index {
            prefix.duration = self.integral(time, i, &self.counts, &self.integrals);
            if !self.failed_integrals.is_empty() {
                prefix.failed_duration =
                    self.integral(time, i, &self.failed_counts, &self.failed_integrals);
            }
        }
        prefix
    }

    fn integral(
        &self,
        time: f64,
        i: usize,
        counts: &PackedIndices,
        checkpoints: &[u128],
    ) -> Integral {
        let block = i / BLOCK;
        let mut value = checkpoints[block];
        for j in block * BLOCK..i {
            value += u128::from(self.times.get(j + 1) - self.times.get(j)) * counts.get(j) as u128;
        }
        Integral::at(time, self.times.get(i), counts.get(i), value)
    }

    fn has_error_point(&self, start: f64, end: f64) -> bool {
        self.error_points
            .get(self.error_points.partition_point(|&t| before(t, start)))
            .is_some_and(|&t| before(t, end))
    }

    fn integral_at(&self, time: f64, n: usize) -> Integral {
        n.checked_sub(1).map_or_else(Integral::default, |i| {
            self.integral(time, i, &self.counts, &self.integrals)
        })
    }

    pub(crate) fn bytes(&self) -> usize {
        self.times.bytes()
            + self.counts.bytes()
            + self.integrals.capacity() * size_of::<u128>()
            + self.peaks.bytes()
            + self.failures.capacity() * size_of::<bool>()
            + self.error_points.capacity() * size_of::<u64>()
            + self.points.capacity() * size_of::<u64>()
            + self.failed_counts.bytes()
            + self.failed_integrals.capacity() * size_of::<u128>()
    }
}

fn combine(a: (usize, bool), b: (usize, bool)) -> (usize, bool) {
    (a.0.max(b.0), a.1 || b.1)
}

fn at_or_before(time: u64, boundary: f64) -> bool {
    boundary >= 0.0 && (boundary >= u64::MAX as f64 || time <= boundary as u64)
}

fn before(time: u64, boundary: f64) -> bool {
    boundary > 0.0 && (boundary >= u64::MAX as f64 || time < boundary.ceil() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::loaded_tracks::LoadedGenerator;
    use std::sync::Arc;
    use volna_trace::{data::transactions::*, remote::memory::MemoryBudget};

    #[test]
    fn zooming_across_a_burst_keeps_fractional_averages_and_error_boundaries() {
        for burst in [2, 300] {
            let tx = |id, begin, end, status| Transaction {
                id: TransactionRef(id),
                generator: TrackRef(1),
                begin,
                end,
                status,
                kind: SpanKind::Unspecified,
                parent: None,
                attributes: Default::default(),
                events: vec![],
                stages: vec![],
            };
            let mut rows: Vec<_> = (0..100)
                .map(|i| tx(i, 2 * i, 2 * i + 1, Status::Ok))
                .collect();
            rows.extend((0..burst).map(|i| tx(100 + i, 65, 130, Status::Error)));
            let summary = Occupancy::build(&rows, None).unwrap();
            let sample = summary.sample(0.5, 199.5);
            assert_eq!(sample.average, (99.5 + 65. * burst as f64) / 199.);
            assert_eq!(sample.peak, burst as usize + 1);
            assert!(sample.failed);
            let bins: Vec<_> = summary.bins(64., 132., 68).collect();
            assert!(!bins[0].failed);
            assert!(bins[1..66].iter().all(|bin| bin.failed));
            assert_eq!(bins[64].average, burst as f64 + 1.);
            assert!(!bins[66].failed);
            assert_eq!(summary.at(130), (1, false));
        }
    }

    #[test]
    fn multiple_sources_merge_concurrency_and_order_point_markers() {
        let make = |generator, spans: &[(u64, u64)]| {
            Arc::new(
                LoadedGenerator::new(
                    TrackRef(generator),
                    spans
                        .iter()
                        .enumerate()
                        .map(|(id, &(begin, end))| Transaction {
                            id: TransactionRef(id as u64 + 1),
                            generator: TrackRef(generator),
                            begin,
                            end,
                            status: Status::Error,
                            kind: SpanKind::Unspecified,
                            parent: None,
                            attributes: Default::default(),
                            events: vec![],
                            stages: vec![],
                        })
                        .collect(),
                    Default::default(),
                    vec![],
                )
                .unwrap(),
            )
        };
        let sources = [
            make(1, &[(0, 4), (0, 4), (10, 10)]),
            make(2, &[(3, 7), (5, 7), (5, 7), (6, 6)]),
        ];
        let budget = MemoryBudget::new(1 << 20);
        let summary = Occupancy::build_sources(&sources, &budget).unwrap();
        assert_eq!(summary.maximum(), 3);
        for start in 0..12 {
            let count = sources
                .iter()
                .flat_map(|s| s.headers())
                .filter(|tx| tx.begin <= start && start < tx.end)
                .count();
            assert_eq!(summary.at(start).0, count);
            let sample = summary.sample(start as f64, start as f64 + 1.0);
            assert_eq!(sample.average, count as f64);
            assert_eq!(sample.peak, count);
        }
        let bins: Vec<_> = summary.bins(0.0, 12.0, 12).collect();
        assert!(bins[6].has_points);
        assert!(bins[10].has_points);
        assert!(!bins[9].has_points);
        assert_eq!(
            budget.used(),
            (size_of::<Occupancy>() + summary.bytes()) as u64
        );
        drop(summary);
        assert_eq!(budget.used(), 0);
    }
}
